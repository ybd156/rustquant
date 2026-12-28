//! 盘面接口实测工具（需要外网，不参与单测）。
//!
//! 用法：
//! ```text
//! cargo run -p qrealtime --example board_live -- [all|index|breadth|sectors|pool|rank|intraday]
//! ```
//! 默认 `all` 调 `fetch_board()` 并打印各子项摘要；其余参数只测单个子项（便于定位问题源）。

use qrealtime::board::*;

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_else(|| "all".to_string());
    match arg.as_str() {
        "index" => show_indices(),
        "breadth" => show_breadth(),
        "sectors" => show_sectors(),
        "pool" => show_pools(),
        "rank" => show_rank(),
        "intraday" => show_intraday(),
        "all" => show_board(),
        other => {
            eprintln!("未知参数: {other}（可用: all|index|breadth|sectors|pool|rank|intraday）");
            std::process::exit(2);
        }
    }
}

fn show_indices() {
    match fetch_index_quotes() {
        Ok(v) => {
            println!("[index] {} 条", v.len());
            for q in &v {
                println!(
                    "  {} {} price={:.2} change={:+.2} pct={:+.2}% amount={:.0} time={}",
                    q.code, q.name, q.price, q.change, q.pct, q.amount, q.time
                );
            }
        }
        Err(e) => println!("[index] 失败: {e}"),
    }
}

fn show_breadth() {
    match fetch_breadth() {
        Ok(b) => {
            println!(
                "[breadth] total={} up={} down={} flat={} limit_up={} limit_down={}",
                b.total, b.up, b.down, b.flat, b.limit_up, b.limit_down
            );
            for bucket in &b.buckets {
                println!("  {}: {}", bucket.label, bucket.count);
            }
        }
        Err(e) => println!("[breadth] 失败: {e}"),
    }
}

fn show_sectors() {
    match fetch_sectors() {
        Ok(v) => {
            println!("[sectors] {} 条", v.len());
            for s in v.iter().take(5) {
                println!(
                    "  {} {} pct={:+.2}% price={:.2} up={} down={} leader={} ({:+.2}%)",
                    s.code, s.name, s.pct, s.price, s.up, s.down, s.leader, s.leader_pct
                );
            }
            if let Some(last) = v.last() {
                println!("  ... 末位 {} {} pct={:+.2}%", last.code, last.name, last.pct);
            }
        }
        Err(e) => println!("[sectors] 失败: {e}"),
    }
}

fn show_pools() {
    for (name, r) in [
        ("limit_up", fetch_limit_up_pool()),
        ("limit_down", fetch_limit_down_pool()),
    ] {
        match r {
            Ok(v) => {
                println!("[{name}] {} 条", v.len());
                for s in v.iter().take(3) {
                    println!(
                        "  {} {} price={:.2} pct={:+.2}% amount={:.0} turnover={:.2} reason={} streak={} first={} last={}",
                        s.code, s.name, s.price, s.pct, s.amount, s.turnover, s.reason, s.streak, s.first_time, s.last_time
                    );
                }
            }
            Err(e) => println!("[{name}] 失败: {e}"),
        }
    }
}

fn show_rank() {
    for (name, r) in [
        ("leaders", fetch_leaders()),
        ("laggards", fetch_laggards()),
    ] {
        match r {
            Ok(v) => {
                println!("[{name}] {} 条", v.len());
                for s in v.iter().take(3) {
                    println!(
                        "  {} {} price={:.2} pct={:+.2}% amount={:.0} turnover={:.2}",
                        s.code, s.name, s.price, s.pct, s.amount, s.turnover
                    );
                }
            }
            Err(e) => println!("[{name}] 失败: {e}"),
        }
    }
}

fn show_intraday() {
    match fetch_sh_intraday() {
        Ok(v) => {
            println!("[intraday] {} 个点", v.len());
            for p in v.iter().take(3) {
                println!(
                    "  {} price={:.2} avg={:.2} volume={:.0} amount={:.0}",
                    p.time, p.price, p.avg, p.volume, p.amount
                );
            }
            if let Some(last) = v.last() {
                println!(
                    "  ... {} price={:.2} avg={:.2} volume={:.0} amount={:.0}",
                    last.time, last.price, last.avg, last.volume, last.amount
                );
            }
        }
        Err(e) => println!("[intraday] 失败: {e}"),
    }
}

fn show_board() {
    match fetch_board() {
        Ok(b) => {
            println!("[board] errors={:?}", b.errors);
            println!(
                "[board] indices={} breadth(total={} up={} down={} flat={} limit_up={} limit_down={}) sectors={} limit_up={} limit_down={} leaders={} laggards={} sh_intraday={}",
                b.indices.len(),
                b.breadth.total,
                b.breadth.up,
                b.breadth.down,
                b.breadth.flat,
                b.breadth.limit_up,
                b.breadth.limit_down,
                b.sectors.len(),
                b.limit_up.len(),
                b.limit_down.len(),
                b.leaders.len(),
                b.laggards.len(),
                b.sh_intraday.len()
            );
            for q in &b.indices {
                println!(
                    "  idx {} {} price={:.2} pct={:+.2}% time={}",
                    q.code, q.name, q.price, q.pct, q.time
                );
            }
            for bucket in &b.breadth.buckets {
                print!(" {}={}", bucket.label, bucket.count);
            }
            println!();
            if let Some(s) = b.sectors.first() {
                println!("  top sector: {} {} {:+.2}%", s.code, s.name, s.pct);
            }
            if let Some(s) = b.limit_up.first() {
                println!(
                    "  first limit_up: {} {} {:+.2}% streak={} reason={}",
                    s.code, s.name, s.pct, s.streak, s.reason
                );
            }
            if let Some(s) = b.limit_down.first() {
                println!("  first limit_down: {} {} {:+.2}%", s.code, s.name, s.pct);
            }
            if let Some(s) = b.leaders.first() {
                println!("  top leader: {} {} {:+.2}%", s.code, s.name, s.pct);
            }
            if let Some(s) = b.laggards.first() {
                println!("  top laggard: {} {} {:+.2}%", s.code, s.name, s.pct);
            }
            if let Some(p) = b.sh_intraday.last() {
                println!("  intraday last: {} price={:.2} avg={:.2}", p.time, p.price, p.avg);
            }
        }
        Err(e) => println!("[board] 失败: {e}"),
    }
}
