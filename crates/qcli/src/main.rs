//! rustquant —— A 股量化研究平台 CLI。
//!
//! 子命令：data-check / backtest / screen / serve

mod server;

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{anyhow, Result};
use qcore::{format_date, parse_date, Date, FeeConfig};
use qdata::Store;
use qengine::{
    run, BacktestConfig, BacktestResult, BoardFilter, MarketData, SelectParams, StrategyKind,
};

const DEFAULT_INDEX: &str = "000300.SH";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
        return;
    }
    let res = match args[1].as_str() {
        "data-check" => cmd_data_check(&args),
        "data" => cmd_data(&args),
        "backtest" => cmd_backtest(&args),
        "screen" => cmd_screen(&args),
        "serve" => cmd_serve(&args),
        "help" | "--help" | "-h" => {
            usage();
            Ok(())
        }
        other => Err(anyhow!(
            "未知子命令: {other}（可用: data-check | data sync|status | backtest | screen | serve）"
        )),
    };
    if let Err(e) = res {
        eprintln!("错误: {e:#}");
        std::process::exit(1);
    }
}

fn usage() {
    println!(
        r#"rustquant —— A 股量化研究平台

用法:
  rustquant data-check [--data-root PATH]
  rustquant data sync  [--data-root PATH] [--db PATH]   增量同步到本地 DuckDB 缓存库
  rustquant data status[--data-root PATH] [--db PATH]   查看缓存库状态
  rustquant backtest   [--data-root PATH] --strategy momentum|reversal|lowvol|microcap
                       [--lookback 60] [--top 10] [--rebalance 5]
                       [--start 2021-01-01] [--end 2026-12-24]
                       [--cash 1000000] [--min-amount 50000000]
                       [--board main|all] [--exclude-st true|false]
                       [--min-list-days 120]
                       [--commission 0.0003] [--stamp 0.0005] [--slippage-bps 5]
                       [--market-filter 000300.SH:20] [--out report.json]
  rustquant screen     [--data-root PATH] [--strategy ...] [--lookback 60]
                       [--top 20] [--date YYYY-MM-DD] [--board main|all]
                       [--min-amount 50000000]
  rustquant serve      [--data-root PATH] [--port 8787]

默认数据根目录: 自动定位（--data-root → RUSTQUANT_DATA_ROOT → 工作目录向上 → 程序目录向上）
策略:
  momentum  N 日动量（后复权），取前 top 只等权持有
  reversal  N 日反转（后复权跌得最多），取前 top 只等权持有
  lowvol    过去 N 日收益率标准差最小，取前 top 只等权持有
  microcap  总市值最小，取前 top 只等权持有

回测规则:
  收盘出信号 → 次日开盘成交；T+1；开盘涨停不买、跌停不卖、停牌不交易；
  买入按 100 股整数倍；佣金万0.3(最低5元)、卖出印花税0.05%、过户费0.001%、单边滑点5bp。"#
    );
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub fn num(x: f64) -> String {
    if x.is_finite() {
        format!("{:.6}", x)
    } else {
        "null".to_string()
    }
}

pub fn result_json(
    res: &BacktestResult,
    cfg: &BacktestConfig,
    strategy: &str,
    lookback: usize,
) -> String {
    let m = &res.metrics;
    let mut s = String::new();
    s.push('{');
    s.push_str(&format!(
        "\"ok\":true,\"strategy\":\"{}\",\"lookback\":{},\"start\":\"{}\",\"end\":\"{}\",",
        json_escape(strategy),
        lookback,
        format_date(cfg.start),
        format_date(cfg.end)
    ));
    s.push_str(&format!(
        "\"metrics\":{{\"final_equity\":{},\"total_return\":{},\"cagr\":{},\"ann_vol\":{},\"sharpe\":{},\"max_drawdown\":{},\"calmar\":{},\"total_fees\":{},\"turnover\":{},\"n_trades\":{},\"n_days\":{}}},",
        num(m.final_equity),
        num(m.total_return),
        num(m.cagr),
        num(m.ann_vol),
        num(m.sharpe),
        num(m.max_drawdown),
        num(m.calmar),
        num(m.total_fees),
        num(m.turnover),
        m.n_trades,
        m.n_days
    ));
    s.push_str("\"dates\":[");
    for (i, d) in res.dates.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("\"{}\"", format_date(*d)));
    }
    s.push_str("],\"equity\":[");
    for (i, e) in res.equity.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&num(*e));
    }
    s.push_str("],\"trades\":[");
    let cap = 20_000usize.min(res.trades.len());
    for (i, t) in res.trades.iter().take(cap).enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"date\":\"{}\",\"symbol\":\"{}\",\"side\":\"{}\",\"qty\":{},\"price\":{},\"amount\":{},\"fee\":{}}}",
            format_date(t.date),
            json_escape(&t.symbol),
            t.side.as_str(),
            t.qty,
            num(t.price),
            num(t.amount),
            num(t.fee)
        ));
    }
    s.push_str("],\"final_positions\":[");
    for (i, (sym, q, px)) in res.final_positions.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"symbol\":\"{}\",\"qty\":{},\"last\":{}}}",
            json_escape(sym),
            q,
            num(*px)
        ));
    }
    s.push_str("]}");
    s
}

fn opt(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

fn opt_or(args: &[String], name: &str, default: &str) -> String {
    opt(args, name).unwrap_or_else(|| default.to_string())
}

/// 解析数据根目录：`--data-root` → `RUSTQUANT_DATA_ROOT` → 工作目录向上 → 程序目录向上。
fn data_root(args: &[String]) -> Result<PathBuf> {
    let explicit = opt(args, "--data-root");
    let r = qcore::resolve_data_root(explicit.as_deref());
    if !r.found {
        return Err(anyhow!(
            "未找到行情数据目录 {}（来源: {}；已搜索: {}）。请用 --data-root 或环境变量 RUSTQUANT_DATA_ROOT 指定 quant_data_v2 目录",
            r.path.display(),
            r.source,
            r.searched.join("；")
        ));
    }
    Ok(r.path)
}

fn opt_f64(args: &[String], name: &str, default: f64) -> Result<f64> {
    match opt(args, name) {
        None => Ok(default),
        Some(v) => v
            .parse::<f64>()
            .map_err(|_| anyhow!("参数 {name} 不是数字: {v}")),
    }
}

fn opt_usize(args: &[String], name: &str, default: usize) -> Result<usize> {
    match opt(args, name) {
        None => Ok(default),
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| anyhow!("参数 {name} 不是非负整数: {v}")),
    }
}

fn cmd_data_check(args: &[String]) -> Result<()> {
    let root = data_root(args)?;
    println!("数据根目录: {}", root.display());
    let store = Store::new(root);
    let ver = store.manifest_version()?;
    println!("manifest_version: {ver}");

    let years = store.daily_years();
    println!("日线年份: {:?}", years);
    if years.is_empty() {
        return Err(anyhow!("stock/1d 下没有找到任何年份文件"));
    }

    let cal = store.read_calendar()?;
    if cal.is_empty() {
        println!("交易日历: 空");
    } else {
        println!(
            "交易日历: {} 天 ({} .. {})",
            cal.len(),
            format_date(cal[0]),
            format_date(*cal.last().unwrap())
        );
    }

    let last_year = *years.last().unwrap();
    let t0 = Instant::now();
    let dy = store.read_daily_columns_year(last_year)?;
    println!(
        "{last_year} 日线: {} 行，读取 {:.2}s",
        dy.len(),
        t0.elapsed().as_secs_f64()
    );
    if !dy.is_empty() {
        println!(
            "  首行 {} {} close={:.2} | 末行 {} {} close={:.2}",
            format_date(dy.dates[0]),
            dy.symbols[0],
            dy.close[0],
            format_date(*dy.dates.last().unwrap()),
            dy.symbols.last().unwrap(),
            dy.close.last().unwrap()
        );
    }

    let master = store.read_securities_master()?;
    println!("证券主表: {} 只", master.len());
    let st = store.read_st_history()?;
    println!("ST 区间: {} 条", st.len());
    let lim = store.read_price_limits_year(last_year)?;
    println!("{last_year} 涨跌停: {} 条", lim.len());
    let mv = store.read_total_mv_year(last_year)?;
    println!("{last_year} 市值: {} 条", mv.len());
    let idx = store.read_index_daily(DEFAULT_INDEX)?;
    if let (Some(f), Some(l)) = (idx.first(), idx.last()) {
        println!(
            "指数 {DEFAULT_INDEX}: {} 天 ({} .. {})",
            idx.len(),
            format_date(f.date),
            format_date(l.date)
        );
    }
    // 本地 DuckDB 缓存库状态
    let db_path = opt(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(qdata::db::default_db_path);
    if db_path.is_file() {
        match qdata::db::Db::open(&db_path).and_then(|db| db.status(&store)) {
            Ok(st) => {
                println!(
                    "DuckDB 缓存: {} ({:.1} MB, schema v{}, {})",
                    st.path.display(),
                    st.bytes as f64 / 1_048_576.0,
                    st.schema_version.unwrap_or_default(),
                    if st.synced {
                        "已同步".to_string()
                    } else {
                        format!(
                            "有 {} 个源文件变更，运行 `rustquant data sync` 更新",
                            st.changed_files
                        )
                    }
                );
                let rows: Vec<String> = st
                    .rows
                    .iter()
                    .filter(|(t, _)| t != "symbols" && t != "master" && t != "calendar")
                    .map(|(t, n)| format!("{t}={n}"))
                    .collect();
                println!("  表行数: {}", rows.join(" "));
            }
            Err(e) => println!("DuckDB 缓存: 打开失败 ({e})"),
        }
    } else {
        println!(
            "DuckDB 缓存: 未创建（运行 `rustquant data sync` 构建，路径 {}）",
            db_path.display()
        );
    }
    println!("数据检查完成 ✓");
    Ok(())
}

fn cmd_data(args: &[String]) -> Result<()> {
    let sub = args.get(2).map(|s| s.as_str()).unwrap_or("");
    let root = data_root(args)?;
    let store = Store::new(root);
    let db_path = opt(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(qdata::db::default_db_path);
    match sub {
        "sync" => {
            println!("数据库: {}", db_path.display());
            let t0 = Instant::now();
            let db = qdata::db::Db::open(&db_path)?;
            let rep = db.sync(&store, |p| println!("  同步 {p}"))?;
            println!(
                "源文件 {} 个，变更 {} 个，本次导入 {} 个，用时 {:.2}s，库大小 {:.1} MB",
                rep.total_files,
                rep.changed_files,
                rep.imported.len(),
                t0.elapsed().as_secs_f64(),
                rep.db_bytes as f64 / 1_048_576.0
            );
            let st = db.status(&store)?;
            for (t, n) in &st.rows {
                println!("  {t:<12} {n:>10} 行");
            }
            println!("同步完成 ✓");
            Ok(())
        }
        "status" => {
            if !db_path.is_file() {
                println!(
                    "数据库尚未创建: {}（运行 `rustquant data sync` 构建）",
                    db_path.display()
                );
                return Ok(());
            }
            let db = qdata::db::Db::open(&db_path)?;
            let st = db.status(&store)?;
            println!("数据库: {}", st.path.display());
            println!(
                "大小: {:.1} MB | schema v{} | 原始数据版本 {} | 上次同步时间戳 {}",
                st.bytes as f64 / 1_048_576.0,
                st.schema_version.unwrap_or_default(),
                st.raw_version.unwrap_or_else(|| "-".into()),
                st.synced_at.unwrap_or_else(|| "-".into())
            );
            println!(
                "源文件 {} 个，未同步变更 {} 个 → {}",
                st.total_files,
                st.changed_files,
                if st.synced { "已最新" } else { "需要同步" }
            );
            for (t, n) in &st.rows {
                println!("  {t:<12} {n:>10} 行");
            }
            Ok(())
        }
        _ => Err(anyhow!(
            "用法: rustquant data sync|status [--data-root PATH] [--db PATH]"
        )),
    }
}

fn latest_date(store: &Store) -> Option<Date> {
    store
        .read_index_daily(DEFAULT_INDEX)
        .ok()
        .and_then(|v| v.last().map(|b| b.date))
}

fn cmd_backtest(args: &[String]) -> Result<()> {
    let root = data_root(args)?;
    let strategy_name = opt_or(args, "--strategy", "momentum");
    let lookback = opt_usize(args, "--lookback", 60)?;
    let strategy = StrategyKind::parse(&strategy_name, lookback)
        .ok_or_else(|| anyhow!("未知策略 {strategy_name}（momentum|reversal|lowvol|microcap）"))?;
    let top_k = opt_usize(args, "--top", 10)?;
    let rebalance_days = opt_usize(args, "--rebalance", 5)?.max(1);

    let store = Store::new(root);
    let end_default = latest_date(&store).unwrap_or_else(|| parse_date("2026-12-24").unwrap());
    let start = parse_date(&opt_or(args, "--start", "2021-01-01"))
        .ok_or_else(|| anyhow!("--start 需为 YYYY-MM-DD"))?;
    let end = parse_date(&opt_or(args, "--end", &format_date(end_default)))
        .ok_or_else(|| anyhow!("--end 需为 YYYY-MM-DD"))?;
    if end < start {
        return Err(anyhow!("--end 早于 --start"));
    }

    let cash = opt_f64(args, "--cash", 1_000_000.0)?;
    let min_amount = opt_f64(args, "--min-amount", 50_000_000.0)?;
    let board = BoardFilter::parse(&opt_or(args, "--board", "main"));
    let exclude_st = opt_or(args, "--exclude-st", "true") != "false";
    let min_list_days = opt_usize(args, "--min-list-days", 120)? as i32;
    let d = FeeConfig::default();
    let fee = FeeConfig {
        commission_rate: opt_f64(args, "--commission", d.commission_rate)?,
        stamp_duty_rate: opt_f64(args, "--stamp", d.stamp_duty_rate)?,
        slippage_bps: opt_f64(args, "--slippage-bps", d.slippage_bps)?,
        ..d
    };
    let mf = opt(args, "--market-filter").map(|s| {
        let mut it = s.split(':');
        let code = it
            .next()
            .filter(|c| !c.is_empty())
            .unwrap_or(DEFAULT_INDEX)
            .to_string();
        let win = it.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(20);
        (code, win)
    });
    let mut index_codes: Vec<String> = vec![DEFAULT_INDEX.to_string()];
    if let Some((code, _)) = &mf {
        if !index_codes.contains(code) {
            index_codes.push(code.clone());
        }
    }

    let t0 = Instant::now();
    // 预热 400 个自然日，保证起始日就有 lookback / 均额 / 因子等历史
    let load_start = start - 400;
    let md = MarketData::load(&store, load_start, end, &index_codes)?;
    println!(
        "载入 {} 只标的、{} 个交易日，用时 {:.2}s",
        md.symbols.len(),
        md.day_symbols.len(),
        t0.elapsed().as_secs_f64()
    );

    let cfg = BacktestConfig {
        start,
        end,
        initial_cash: cash,
        rebalance_days,
        select: SelectParams {
            top_k,
            board,
            min_amount,
            min_list_days,
            exclude_st,
        },
        fee,
        market_filter: mf,
    };
    let t1 = Instant::now();
    let res = run(&md, &strategy, &cfg);
    println!("回测用时 {:.2}s", t1.elapsed().as_secs_f64());

    let m = &res.metrics;
    println!("========== 回测结果 ==========");
    println!(
        "策略: {} lookback={} top={} 调仓间隔={}日 区间: {} ~ {}",
        strategy_name,
        lookback,
        top_k,
        rebalance_days,
        format_date(start),
        format_date(end)
    );
    println!("初始资金: {:.2}  期末权益: {:.2}", cash, m.final_equity);
    println!(
        "总收益: {:.2}%  年化(CAGR): {:.2}%  年化波动: {:.2}%",
        m.total_return * 100.0,
        m.cagr * 100.0,
        m.ann_vol * 100.0
    );
    println!(
        "Sharpe: {:.2}  最大回撤: {:.2}%  Calmar: {:.2}",
        m.sharpe,
        m.max_drawdown * 100.0,
        m.calmar
    );
    println!(
        "成交笔数: {}  总费用: {:.2}  换手(总成交/平均权益): {:.2}x",
        m.n_trades, m.total_fees, m.turnover
    );
    println!("期末持仓 {} 只:", res.final_positions.len());
    for (s, q, px) in &res.final_positions {
        println!("  {s}  {q} 股  最新价 {px:.2}");
    }

    if let Some(out) = opt(args, "--out") {
        let json = result_json(&res, &cfg, &strategy_name, lookback);
        fs::write(&out, json)?;
        println!("已写出 {out}");
    }
    Ok(())
}

fn cmd_screen(args: &[String]) -> Result<()> {
    let root = data_root(args)?;
    let strategy_name = opt_or(args, "--strategy", "momentum");
    let lookback = opt_usize(args, "--lookback", 60)?;
    let strategy = StrategyKind::parse(&strategy_name, lookback)
        .ok_or_else(|| anyhow!("未知策略 {strategy_name}"))?;
    let top_k = opt_usize(args, "--top", 20)?;
    let store = Store::new(root);
    let date = match opt(args, "--date") {
        Some(s) => parse_date(&s).ok_or_else(|| anyhow!("--date 需为 YYYY-MM-DD"))?,
        None => latest_date(&store).ok_or_else(|| anyhow!("无法确定最新交易日，请用 --date 指定"))?,
    };
    let start = date - 500; // 载入约 1.5 年历史用于回看
    let md = MarketData::load(&store, start, date, &[])?;
    let sp = SelectParams {
        top_k,
        board: BoardFilter::parse(&opt_or(args, "--board", "main")),
        min_amount: opt_f64(args, "--min-amount", 50_000_000.0)?,
        min_list_days: 120,
        exclude_st: true,
    };
    let targets = strategy.select(&md, date, &sp);
    println!("选股日 {} · 策略 {} · 共 {} 只入选", format_date(date), strategy_name, targets.len());
    for (i, (id, w)) in targets.iter().enumerate() {
        let sym = &md.symbols[*id as usize];
        let s = md.series[*id as usize].as_ref();
        let close = s.and_then(|s| s.close_at(date)).unwrap_or(f64::NAN);
        let amt = s.and_then(|s| s.avg_amount(date, 20)).unwrap_or(f64::NAN);
        let mv = md.mv.get(&(*id, date)).copied().unwrap_or(f64::NAN);
        println!(
            "{:2}. {:<12} 权重={:.4} 收盘={:.2} 20日均额={:.2}亿 总市值={:.2}亿",
            i + 1,
            sym,
            w,
            close,
            amt / 1e8,
            mv / 1e8
        );
    }
    Ok(())
}

fn cmd_serve(args: &[String]) -> Result<()> {
    let root = data_root(args)?;
    let port = opt_usize(args, "--port", 8787)? as u16;
    server::serve(root.to_string_lossy().into_owned(), port)
}
