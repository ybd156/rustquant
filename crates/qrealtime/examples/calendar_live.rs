//! 财经日历接口实测工具（需要外网，不参与单测）。
//!
//! 用法：
//! ```text
//! cargo run -p qrealtime --example calendar_live -- [all|trade|econ|ipo|unlock|earnings|dividend]
//! cargo run -p qrealtime --example calendar_live -- range 2026-12-28 2027-01-05
//! ```
//!
//! 默认 `all`：读本地交易日历 + 并发抓 5 类事件（当前北京自然月范围）并打印按日期分组的摘要。

use qrealtime::calendar::*;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("all");
    let today = today_beijing();
    let (y, m) = (
        today[0..4].parse::<i32>().unwrap_or(2026),
        today[5..7].parse::<u32>().unwrap_or(12),
    );
    let (mstart, mend) = month_range(y, m).unwrap_or_else(|_| (today.clone(), today.clone()));
    match cmd {
        "all" => {
            show_trade(&today);
            show_range(&mstart, &mend);
        }
        "trade" => show_trade(&today),
        "econ" => show_single("econ", &mstart, &mend),
        "ipo" => show_single("ipo", &mstart, &mend),
        "unlock" => show_single("unlock", &mstart, &mend),
        "earnings" => show_single("earnings", &mstart, &mend),
        "dividend" => show_single("dividend", &mstart, &mend),
        "range" => {
            let start = args.get(1).cloned().unwrap_or_else(|| today.clone());
            let end = args.get(2).cloned().unwrap_or_else(|| today.clone());
            show_range(&start, &end);
        }
        other => {
            eprintln!(
                "未知参数: {other}（可用: all|trade|econ|ipo|unlock|earnings|dividend|range <start> <end>）"
            );
            std::process::exit(2);
        }
    }
}

fn show_trade(today: &str) {
    match fetch_trade_calendar() {
        Ok(days) => {
            let open = days.iter().filter(|d| d.is_open).count();
            let first = days.first().map(|d| d.date.as_str()).unwrap_or("");
            let last = days.last().map(|d| d.date.as_str()).unwrap_or("");
            let latest = latest_trading_date(&days, today).unwrap_or_default();
            println!(
                "[trade] {} 行（交易日 {open}），范围 {first} ~ {last}；today={today} is_trading_date={} latest_trading_date={latest}",
                days.len(),
                is_trading_date(&days, today)
            );
            if let Some(d) = days.iter().find(|d| d.date == today) {
                println!(
                    "  today: date={} is_open={} prev_open={} next_open={}",
                    d.date, d.is_open, d.prev_open, d.next_open
                );
            }
        }
        Err(e) => println!("[trade] 失败: {e}"),
    }
}

fn show_range(start: &str, end: &str) {
    println!("== fetch_calendar({start}, {end})");
    let t0 = std::time::Instant::now();
    let snap = fetch_calendar(start, end);
    println!(
        "  ok={} total={} (econ={} ipo={} unlock={} earnings={} dividend={}) 耗时 {:?}",
        snap.ok(),
        snap.total(),
        snap.econ.len(),
        snap.ipos.len(),
        snap.unlocks.len(),
        snap.earnings.len(),
        snap.dividends.len(),
        t0.elapsed()
    );
    for e in &snap.errors {
        println!("  error: {e}");
    }
    let days = snap.days();
    println!("  days={}", days.len());
    for d in days.iter().take(40) {
        println!(
            "  {}  econ={} ipo={} unlock={} earn={} div={} total={}",
            d.date,
            d.econ.len(),
            d.ipos.len(),
            d.unlocks.len(),
            d.earnings.len(),
            d.dividends.len(),
            d.total()
        );
    }
    if let Some(d) = days.iter().find(|d| d.total() > 0) {
        println!("  示例（{}）:", d.date);
        for ev in d.all().into_iter().take(8) {
            println!("    [{}] {} | {} | {}", ev.tag, ev.title, ev.detail, ev.kind_name());
        }
    }
}

fn show_single(kind: &str, start: &str, end: &str) {
    match kind {
        "econ" => match fetch_econ_calendar(start, end) {
            Ok(v) => {
                println!("[econ] {} 条 ({start} ~ {end})", v.len());
                for e in v.iter().take(10) {
                    println!("  {} {} [{}] {} {}", e.date, e.time, e.kind, e.title, e.city);
                }
            }
            Err(e) => println!("[econ] 失败: {e}"),
        },
        "ipo" => match fetch_ipo_applies(start, end) {
            Ok(v) => {
                println!("[ipo] {} 条 ({start} ~ {end})", v.len());
                for e in &v {
                    println!(
                        "  {} {} {} 申购代码={} 发行价={:?} 申购上限={:?} 发行={:?} 万股 市场={}",
                        e.apply_date, e.code, e.name, e.apply_code, e.issue_price,
                        e.online_apply_upper, e.issue_num, e.market
                    );
                }
            }
            Err(e) => println!("[ipo] 失败: {e}"),
        },
        "unlock" => match fetch_unlocks(start, end) {
            Ok(v) => {
                println!("[unlock] {} 条 ({start} ~ {end})", v.len());
                for e in v.iter().take(10) {
                    println!(
                        "  {} {} {} 解禁 {:.2} 万股 市值 {:.2} 万元 {} 股东={:?} 市场={}",
                        e.free_date, e.code, e.name, e.free_shares, e.lift_market_cap,
                        e.shares_type, e.holder_num, e.market
                    );
                }
            }
            Err(e) => println!("[unlock] 失败: {e}"),
        },
        "earnings" => match fetch_earnings_appoints(start, end) {
            Ok(v) => {
                println!("[earnings] {} 条 ({start} ~ {end})", v.len());
                for e in v.iter().take(10) {
                    println!(
                        "  {} {} {} {} 首次预约={} 已披露={} 变更={} {:?} 天",
                        e.appoint_date, e.code, e.name, e.report_name, e.first_appoint_date,
                        e.published, e.change, e.change_days
                    );
                }
            }
            Err(e) => println!("[earnings] 失败: {e}"),
        },
        "dividend" => match fetch_dividends(start, end) {
            Ok(v) => {
                println!("[dividend] {} 条 ({start} ~ {end})", v.len());
                for e in v.iter().take(10) {
                    println!(
                        "  {} {} {} 登记={} 派息={:?} 元/10股 股息率={:?} {} {}",
                        e.ex_date, e.code, e.name, e.record_date, e.cash_rmb,
                        e.dividend_ratio, e.progress, e.plan
                    );
                }
            }
            Err(e) => println!("[dividend] 失败: {e}"),
        },
        other => println!("未知类别: {other}"),
    }
}
