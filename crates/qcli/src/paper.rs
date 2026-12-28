//! `rustquant paper` —— 虚拟资金池 CLI（桌面端「虚拟资金池」页为主，这里保留同能力的命令行入口）。
//!
//! 子命令：list / create / run / show / auto / start / stop / archive / restore / reset / edit / delete

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use qpaper::{
    archive_pool, create_pool, daily_auto_check, daily_status, daily_tick,
    reset_pool, restore_pool, run_pools_at, set_auto_enabled, start_pool, stop_pool,
    update_pool_config, PaperStore, PoolConfig, PoolSummary, RunRequest,
};

use crate::opt;

/// 已支持的 `paper` 子命令（用于识别 `paper <子命令> help` 这种无横线的帮助写法）。
const PAPER_SUBCOMMANDS: &[&str] = &[
    "list", "ls", "create", "new", "run", "exec", "auto", "daily", "plan", "rebalance", "show", "detail", "start",
    "stop", "archive", "restore", "reset", "edit", "delete", "rm", "help",
];

/// 是否属于帮助请求：
/// - `--help` / `-h` 出现在任意位置；
/// - `paper help ...`；
/// - `paper <子命令> help`（`help` 紧跟子命令且子命令已知；作为参数值出现如 `--name help` 不算）。
pub fn is_help_request(args: &[String]) -> bool {
    let rest: Vec<&str> = args.iter().skip(2).map(String::as_str).collect();
    if rest.iter().any(|a| *a == "--help" || *a == "-h") {
        return true;
    }
    match rest.as_slice() {
        ["help", ..] => true,
        [sub, "help", ..] => PAPER_SUBCOMMANDS.contains(sub),
        _ => false,
    }
}

pub fn cmd_paper(args: &[String]) -> Result<()> {
    let sub = args.get(2).map(String::as_str).unwrap_or("list");
    // `--help` / `-h`（以及 `paper help` / `paper <子命令> help`）只打印帮助：
    // 不能落到 create/run 等子命令去做真实操作（曾实测 `paper create help` 会建池）。
    if is_help_request(args) {
        print_paper_help();
        return Ok(());
    }
    match sub {
        "list" | "ls" => cmd_list(args),
        "create" | "new" => cmd_create(args),
        "run" | "exec" => cmd_run(args),
        "auto" | "daily" => cmd_auto(args),
        "plan" | "rebalance" => cmd_plan(args),
        "show" | "detail" => cmd_show(args),
        "start" => cmd_set_status(args, "start"),
        "stop" => cmd_set_status(args, "stop"),
        "archive" => cmd_set_status(args, "archive"),
        "restore" => cmd_set_status(args, "restore"),
        "reset" => cmd_reset(args),
        "edit" => cmd_edit(args),
        "delete" | "rm" => cmd_delete(args),
        "help" | "--help" | "-h" => {
            print_paper_help();
            Ok(())
        }
        other => Err(anyhow!(
            "未知 paper 子命令: {other}（可用: list | create | run | show | auto | plan | start | stop | archive | restore | reset | edit | delete）"
        )),
    }
}

pub fn print_paper_help() {
    println!(
        r#"虚拟资金池（每个策略实例一个独立资金池 + 自动虚拟交易，只追加账本）

用法:
  rustquant paper [list]   [--db PATH]                                 列出全部资金池（状态/初始资金/总资产/收益率/今日盈亏）
  rustquant paper create   [--db PATH] --name NAME --strategy lowvol|microcap|momentum|reversal|b_all5|cb_low|etf3
                           [--lookback 250] [--top 10] [--rebalance 10]
                           [--capital 1000000] [--start YYYY-MM-DD]
                           [--market-filter 000300.SH:20] [--board main|all]
                           [--regime-overlay ""|hmm3_p50_zero|hmm3_p50_half]   默认关闭；高波概率>0.5 时空仓/半仓
                           [--min-amount 50000000] [--min-list-days 120] [--exclude-st true|false]
                           [--universe 600000.SH,600036.SH]   自选股票池（逗号分隔，留空=全市场按 board）
                           [--commission 0.0003] [--commission-min 5] [--stamp 0.0005]
                           [--transfer 0.00001] [--slippage-bps 5]
                           etf3 = ETF 三资产 40/30/30（510300/513100/518880，250 交易日再平衡，万 3 佣金/最低 5 元/免印花税/免过户费/滑点 5bp）；
                           未显式给出的参数套用 etf3 模板，起始日默认 2014-01-01 可改。
  rustquant paper run      [--db PATH] [--pool pool-001[,pool-002]] [--end YYYY-MM-DD] [--data-root PATH] [--json true|false]
                           把池推进到最新交易日（调仓日收盘选股→次日开盘撮合；同一交易日只执行一次）
  rustquant paper show     [--db PATH] --pool POOL [--nav 10] [--orders 15] [--trades 15] [--json true|false]
  rustquant paper edit     [--db PATH] --pool POOL [同 create 的参数，只改给出的项]
  rustquant paper auto     [--db PATH] [--data-root PATH] [--force true|false] [--enable true|false]
                           [--status true|false] [--json true|false]
                           每日自动任务：检查数据是否推进到新交易日 → 推进待执行池 → 生成三策略每日候选名单
                           （walkforward 当前参数 / B_all5 多因子 / 可转债低价）→ 写运行记录；同一交易日幂等。
                           --force 忽略自动开关强制执行；--enable 修改自动模式开关；--status 只看状态不执行。
  rustquant paper plan     [--capital 10000] [--held 510300=0,513100=0,518880=0] [--start YYYY-MM-DD]
                           [--csv PATH] [--json true|false]
                           实盘执行助手：按最新收盘价给出 ETF 三资产 40/30/30 的目标份额与调仓清单（100 股整手，
                           买入费用不超预算、现金不为负；--start 为年度再平衡锚点，可省略）。只读 ETF 分片库。
  rustquant paper start|stop|archive|restore|reset|delete [--db PATH] --pool POOL

说明:
  - 账本存 DuckDB 文件（默认 <数据根>/.cache/paper.duckdb，可用 --db 指定）；表：
    paper_pools / paper_signals / paper_orders / paper_trades / paper_positions / paper_nav / paper_runs，
    以及每日自动任务表 paper_auto_state（自动开关/上次运行）、paper_auto_runs（运行记录，只追加）、
    paper_candidates（每日候选名单，主键 trade_date+strategy+symbol+pool_id，INSERT OR IGNORE 不改写）。
  - 调仓日（起始日起第 di % rebalance == 0 个交易日）收盘用截至当日的数据选股 → 生成委托 → 次日开盘成交；
    涨停不买、跌停不卖、停牌不成交；T+1；买入 100 股整数倍；佣金/最低佣金/印花税/过户费/滑点按池参数。
  - 同一交易日只执行一次（paper_runs 主键 pool_id+trade_date，整日单事务）；已发生记录不可改写。
  - 行情只从本地缓存（快照 / DuckDB 分片库）载入，不回退 Parquet 直读；执行日志记录数据源与耗时。
  - edit：已有交易记录后起始日期与初始资金锁定（需 reset 或新建）；reset 清空该池账本并恢复初始资金；
    archive 保留历史并停止执行；delete 只允许删除没有账本记录的池。"#
    );
}

fn open_store(args: &[String]) -> Result<PaperStore> {
    match opt(args, "--db") {
        Some(p) => PaperStore::open(Path::new(&p)),
        None => PaperStore::open_default(),
    }
}

/// 打开虚拟资金池账本（paper.duckdb）；文件被桌面端 / 并行任务占用时短退避重试
/// （3 次共 4.5s），仍失败给出带处置建议的提示。
fn open_store_retry(args: &[String]) -> Result<PaperStore> {
    let delays = qpaper::daily::LOCK_RETRY_DELAYS_MS;
    qpaper::daily::retry_on_db_lock(&delays, || open_store(args), |n, ms, _e| {
        eprintln!("虚拟资金池账本被其它进程占用，第 {n} 次重试前等待 {ms} ms…");
    })
    .map_err(|e| {
        if qpaper::daily::is_db_lock_error(&e) {
            anyhow!("{}", qpaper::daily::describe_db_error(&e))
        } else {
            e
        }
    })
}

fn root_opt(args: &[String]) -> Option<PathBuf> {
    opt(args, "--data-root").map(PathBuf::from)
}

fn need_pool(args: &[String]) -> Result<String> {
    opt(args, "--pool").ok_or_else(|| anyhow!("缺少 --pool <pool-001>（可先 `rustquant paper list` 查看）"))
}

fn opt_bool(args: &[String], name: &str, default: bool) -> Result<bool> {
    match opt(args, name) {
        None => Ok(default),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" => Ok(true),
            "false" | "0" | "no" | "n" | "off" => Ok(false),
            other => Err(anyhow!("参数 {name} 需为 true|false: {other}")),
        },
    }
}

fn parse_num<T: std::str::FromStr>(args: &[String], name: &str, cur: T) -> Result<T> {
    match opt(args, name) {
        None => Ok(cur),
        Some(v) => v
            .replace(',', "")
            .parse::<T>()
            .map_err(|_| anyhow!("参数 {name} 不是有效数字: {v}")),
    }
}

/// 把命令行里给出的参数覆盖到 `base` 配置上（未给出的保持原值）。
fn apply_args(mut c: PoolConfig, args: &[String]) -> Result<PoolConfig> {
    if let Some(v) = opt(args, "--name") {
        c.name = v;
    }
    if let Some(v) = opt(args, "--strategy") {
        c.strategy = v;
    }
    c.lookback = parse_num(args, "--lookback", c.lookback)?;
    c.top = parse_num(args, "--top", c.top)?;
    c.rebalance = parse_num(args, "--rebalance", c.rebalance)?;
    if let Some(v) = opt(args, "--market-filter") {
        c.market_filter = v;
    }
    if let Some(v) = opt(args, "--regime-overlay") {
        c.regime_overlay = v.trim().to_ascii_lowercase();
    }
    if let Some(v) = opt(args, "--board") {
        c.board = v;
    }
    c.min_amount = parse_num(args, "--min-amount", c.min_amount)?;
    c.min_list_days = parse_num(args, "--min-list-days", c.min_list_days)?;
    c.exclude_st = opt_bool(args, "--exclude-st", c.exclude_st)?;
    if let Some(v) = opt(args, "--universe") {
        c.universe_codes = v
            .split(|ch: char| ch == ',' || ch == ';' || ch == ' ' || ch == '，')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    c.commission_rate = parse_num(args, "--commission", c.commission_rate)?;
    c.commission_min = parse_num(args, "--commission-min", c.commission_min)?;
    c.stamp_duty_rate = parse_num(args, "--stamp", c.stamp_duty_rate)?;
    c.transfer_fee_rate = parse_num(args, "--transfer", c.transfer_fee_rate)?;
    c.slippage_bps = parse_num(args, "--slippage-bps", c.slippage_bps)?;
    c.initial_capital = parse_num(args, "--capital", c.initial_capital)?;
    if let Some(v) = opt(args, "--start") {
        if qcore::parse_date(&v).is_none() {
            return Err(anyhow!("--start 需为 YYYY-MM-DD: {v}"));
        }
        c.start_date = v;
    }
    Ok(c)
}

fn status_cn(s: &str) -> &str {
    match s {
        "running" => "运行中",
        "stopped" => "已停止",
        "archived" => "已归档",
        _ => s,
    }
}

fn strategy_desc(c: &PoolConfig) -> String {
    let mut s = format!(
        "{}(lookback={}, top={}, rebalance={}",
        c.strategy, c.lookback, c.top, c.rebalance
    );
    if !c.market_filter.is_empty() {
        s.push_str(&format!(", 择时={}", c.market_filter));
    }
    if !c.regime_overlay.is_empty() {
        s.push_str(&format!(", Regime={}", c.regime_overlay));
    }
    if c.universe_codes.is_empty() {
        s.push_str(&format!(", 股票池=全市场({})", c.board));
    } else {
        s.push_str(&format!(", 股票池=自选{}只", c.universe_codes.len()));
    }
    s.push_str(&format!(", 最小日均成交额={:.0}万", c.min_amount / 1e4));
    if !c.exclude_st {
        s.push_str(", 含ST");
    }
    s.push_str(&format!(
        ", 佣金{}/最低{:.0}元/印花税{}/过户费{}/滑点{}bp)",
        c.commission_rate, c.commission_min, c.stamp_duty_rate, c.transfer_fee_rate, c.slippage_bps
    ));
    s
}

fn print_summary(s: &PoolSummary) {
    let p = &s.pool;
    let bench = if p.config.is_etf3() { "510300" } else { "沪深300" };
    println!(
        "[{}] {} · {}",
        p.pool_id,
        p.config.name,
        status_cn(&p.status)
    );
    println!("  策略 {}", strategy_desc(&p.config));
    println!(
        "  初始资金 {:.2} | 现金 {:.2} | 总资产 {:.2} | 净值 {:.4} | 收益率 {:+.2}% | 今日盈亏 {:+.2} | 较{} {:+.2}%",
        p.config.initial_capital,
        p.cash,
        s.total_equity,
        s.nav,
        s.total_return * 100.0,
        s.today_pnl,
        bench,
        s.excess_return * 100.0
    );
    println!(
        "  起始 {} | 最新净值日 {} | 持仓 {} 只 | 账本 委托 {} / 成交 {} / 净值 {} 天",
        p.config.start_date,
        if s.latest_nav_date.is_empty() { "-" } else { &s.latest_nav_date },
        s.n_positions,
        s.n_orders,
        s.n_trades,
        s.n_nav
    );
}

fn cmd_list(args: &[String]) -> Result<()> {
    let store = open_store(args)?;
    let sums = store.list_summaries()?;
    println!("账本数据库: {}", store.path().display());
    if sums.is_empty() {
        println!(
            "暂无资金池。新建示例: rustquant paper create --name 低波核心 --strategy lowvol --lookback 250 --top 10 --rebalance 10 --capital 1000000 --start 2024-01-02"
        );
        return Ok(());
    }
    println!("共 {} 个资金池", sums.len());
    for s in &sums {
        print_summary(s);
    }
    Ok(())
}

fn cmd_create(args: &[String]) -> Result<()> {
    let store = open_store(args)?;
    let etf3 = opt(args, "--strategy").map(|s| s == "etf3").unwrap_or(false);
    let mut base = if etf3 {
        qpaper::etf3_template(1_000_000.0, &qpaper::default_start_date())
    } else {
        PoolConfig::default()
    };
    if opt(args, "--start").is_none() && !etf3 {
        base.start_date = qpaper::default_start_date();
    }
    if opt(args, "--name").is_none() && !etf3 {
        base.name = "虚拟资金池".to_string();
    }
    let cfg = apply_args(base, args)?;
    let pool = create_pool(&store, &cfg)?;
    println!("已创建资金池 {}（{}）", pool.pool_id, pool.config.name);
    println!("  策略 {}", strategy_desc(&pool.config));
    println!(
        "  初始资金 {:.2} | 起始 {} | 状态 {}",
        pool.config.initial_capital,
        pool.config.start_date,
        status_cn(&pool.status)
    );
    println!("  账本数据库: {}", store.path().display());
    println!("下一步: rustquant paper run --pool {}", pool.pool_id);
    Ok(())
}

/// `rustquant paper plan`：实盘执行助手 —— 1 万元 ETF 三资产 40/30/30 再平衡清单（只读 ETF 分片库，不写账本）。
fn cmd_plan(args: &[String]) -> Result<()> {
    let data = qpaper::Etf3Data::load()?;
    let capital: f64 = match opt(args, "--capital") {
        Some(v) => v
            .replace(',', "")
            .trim()
            .parse()
            .map_err(|_| anyhow!("--capital 不是有效数字: {v}"))?,
        None => 10000.0,
    };
    let mut holdings = std::collections::HashMap::new();
    for (sym, _, _) in qpaper::etf3::ETF3_TARGET.iter() {
        holdings.insert((*sym).to_string(), 0i64);
    }
    if let Some(v) = opt(args, "--held") {
        for part in v.split(|c: char| c == ',' || c == ';' || c == ' ' || c == '，') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (sym, q) = part
                .split_once('=')
                .ok_or_else(|| anyhow!("--held 格式应为 510300=1000,513100=0,518880=0: {part}"))?;
            let qty: i64 = q
                .trim()
                .parse()
                .map_err(|_| anyhow!("--held 份额不是整数: {q}"))?;
            holdings.insert(sym.trim().to_string(), qty);
        }
    }
    let start = match opt(args, "--start") {
        Some(v) => Some(
            qcore::parse_date(&v).ok_or_else(|| anyhow!("--start 需为 YYYY-MM-DD: {v}"))?,
        ),
        None => None,
    };
    let p = qpaper::etf3::plan(capital, &holdings, &data, start)?;
    if let Some(path) = opt(args, "--csv") {
        std::fs::write(&path, qpaper::etf3::plan_csv(&p))
            .with_context(|| format!("写 CSV 失败: {path}"))?;
        if !opt_bool(args, "--json", false)? {
            println!("已导出 CSV: {path}");
        }
    }
    if opt_bool(args, "--json", false)? {
        let legs: Vec<serde_json::Value> = p
            .legs
            .iter()
            .map(|l| {
                serde_json::json!({
                    "symbol": l.symbol, "name": l.name, "weight": l.weight, "price": l.price,
                    "held_qty": l.held_qty, "target_qty": l.target_qty, "delta_qty": l.delta_qty,
                    "side": l.side, "amount": l.amount, "fee": l.fee,
                    "drift_before": l.drift_before, "drift_after": l.drift_after,
                })
            })
            .collect();
        let v = serde_json::json!({
            "capital": p.capital, "asof": p.asof, "cash": p.cash, "market_value": p.market_value,
            "legs": legs, "sell_amount": p.sell_amount, "sell_fee": p.sell_fee,
            "buy_amount": p.buy_amount, "buy_fee": p.buy_fee, "est_fee": p.est_fee,
            "cash_after": p.cash_after, "next_signal": p.next_signal,
            "next_signal_days": p.next_signal_days, "signal_today": p.signal_today,
            "note": p.note, "data_source": data.source,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        print!("{}", qpaper::etf3::plan_text(&p));
        println!("数据源: {}（只读 DuckDB，未回退 Parquet）", data.source);
    }
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<()> {
    let store = open_store(args)?;
    let req = RunRequest {
        pool_ids: {
            // `--pool` 可重复给出（`--pool pool-001 --pool pool-002`），每个值也可逗号分隔
            let vals = crate::opt_all(args, "--pool");
            if vals.is_empty() {
                None
            } else {
                Some(
                    vals.iter()
                        .flat_map(|p| p.split(','))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                )
            }
        },
        end: match opt(args, "--end").or_else(|| opt(args, "--as-of")) {
            Some(v) => Some(
                qcore::parse_date(&v).ok_or_else(|| anyhow!("--end 需为 YYYY-MM-DD: {v}"))?,
            ),
            None => None,
        },
    };
    let root = root_opt(args);
    let rep = run_pools_at(&store, &req, root.as_deref())?;
    if opt_bool(args, "--json", false)? {
        println!("{}", serde_json::to_string_pretty(&rep)?);
        return Ok(());
    }
    println!("数据源: {}", rep.data_source);
    if !rep.latest_data_date.is_empty() {
        println!(
            "最新交易日: {} | 行情载入 {:.2}s | 执行 {:.2}s",
            rep.latest_data_date, rep.load_secs, rep.run_secs
        );
    }
    if let Some(reason) = &rep.skipped_reason {
        println!("未执行: {reason}");
    }
    if rep.reports.is_empty() {
        if let Some(reason) = &rep.skipped_reason {
            println!("（{reason}）");
        } else {
            println!("没有需要执行的资金池（运行中的池均已推进到最新交易日）。");
        }
    }
    for r in &rep.reports {
        println!("[{}] {} · {}", r.pool_id, r.name, r.strategy);
        if r.days_processed > 0 {
            println!(
                "  推进 {} 个交易日（{} → {}）| 委托 {} | 成交 {} | 未成交 {}",
                r.days_processed, r.from_date, r.to_date, r.n_orders, r.n_filled, r.n_rejected
            );
        } else {
            println!("  未推进新交易日");
        }
        println!(
            "  净值 {:.4} | 总资产 {:.2} | 现金 {:.2} | 收益率 {:+.2}% | 今日盈亏 {:+.2} | 最新 {}",
            r.nav,
            r.equity,
            r.cash,
            r.total_return * 100.0,
            r.today_pnl,
            if r.latest_date.is_empty() { "-" } else { &r.latest_date }
        );
        if !r.message.is_empty() {
            println!("  说明: {}", r.message);
        }
        for l in &r.logs {
            println!("  · {l}");
        }
    }
    for l in &rep.logs {
        println!("· {l}");
    }
    Ok(())
}

/// `rustquant paper auto`：每日自动任务（检查数据更新 → 推进待执行池 → 三策略每日候选名单 → 运行记录）。
fn cmd_auto(args: &[String]) -> Result<()> {
    let store = open_store_retry(args)?;
    let root = root_opt(args);
    if let Some(v) = opt(args, "--enable") {
        let on = opt_bool(args, "--enable", true)?;
        set_auto_enabled(&store, on)?;
        if !opt_bool(args, "--json", false)? {
            println!("自动模式已{}（{}）", if on { "开启" } else { "关闭" }, v);
        }
        if opt_bool(args, "--status-only", false)? {
            return Ok(());
        }
    }
    if opt_bool(args, "--status", false)? {
        let st = daily_status(&store, root.as_deref())?;
        if opt_bool(args, "--json", false)? {
            println!("{}", serde_json::to_string_pretty(&st)?);
            return Ok(());
        }
        println!(
            "自动模式: {} | 最新数据日: {} | 待执行池: {} | 最新候选日: {}（{} 只）",
            if st.state.enabled { "开启" } else { "关闭" },
            if st.latest_data_date.is_empty() { "-" } else { &st.latest_data_date },
            st.pending_pools.len(),
            if st.candidate_date.is_empty() { "-" } else { &st.candidate_date },
            st.candidates.len()
        );
        for p in &st.pending_pools {
            println!("  待执行: [{}] {} · {}（上次处理到 {}）", p.pool_id, p.name, p.strategy, if p.last_date.is_empty() { "-" } else { &p.last_date });
        }
        if let Some(r) = &st.last_run {
            println!(
                "上次运行: {} · {} · {}（{} → {}，{:.2}s）{}",
                r.run_id, r.status, r.trigger, r.started_at, r.finished_at, r.secs,
                if r.message.is_empty() { String::new() } else { format!(" · {}", r.message) }
            );
        } else {
            println!("上次运行: 无");
        }
        for r in st.runs.iter().take(5) {
            println!("  记录: {} | {} | {} | 池 {}/{} | 候选 {} | {}", r.run_id, r.data_date, r.status, r.pools_run, r.pools_total, r.n_candidates, r.message);
        }
        return Ok(());
    }

    let force = opt_bool(args, "--force", false)?;
    let rep = if force {
        daily_tick(&store, root.as_deref(), qpaper::daily::TRIGGER_CLI)?
    } else {
        daily_auto_check(&store, root.as_deref(), qpaper::daily::TRIGGER_CLI)?
    };
    if opt_bool(args, "--json", false)? {
        println!("{}", serde_json::to_string_pretty(&rep)?);
        return Ok(());
    }
    println!("每日自动任务: {} | 状态: {}", rep.trigger, rep.status);
    println!(
        "数据日: {} | 耗时 {:.2}s | 池 {}/{} 执行（{} 个已是最新）| 候选 {} 只",
        if rep.data_date.is_empty() { "-" } else { &rep.data_date },
        rep.secs,
        rep.pools_run,
        rep.pools_total,
        rep.pools_skipped,
        rep.n_candidates
    );
    println!("说明: {}", rep.message);
    if !rep.data_source.is_empty() {
        println!("数据源: {}", rep.data_source);
    }
    if let Some(b) = &rep.batch {
        println!(
            "行情: 最新交易日 {} | 载入 {:.2}s | 执行 {:.2}s | {}",
            b.latest_data_date, b.load_secs, b.run_secs, b.data_source
        );
        for r in &b.reports {
            println!(
                "  [{}] {} · {} | 推进 {} 日 | 委托 {} 成交 {} 拒绝 {} | 净值 {:.4} 总资产 {:.2} | {}",
                r.pool_id, r.name, r.strategy, r.days_processed, r.n_orders, r.n_filled, r.n_rejected, r.nav, r.equity, r.message
            );
        }
    }
    for l in &rep.logs {
        println!("· {l}");
    }
    Ok(())
}

fn cmd_show(args: &[String]) -> Result<()> {
    let store = open_store(args)?;
    let id = need_pool(args)?;
    let Some(d) = store.detail(&id)? else {
        return Err(anyhow!("资金池不存在: {id}"));
    };
    if opt_bool(args, "--json", false)? {
        println!("{}", serde_json::to_string_pretty(&d)?);
        return Ok(());
    }
    let nav_n = parse_num::<usize>(args, "--nav", 10)?;
    let orders_n = parse_num::<usize>(args, "--orders", 15)?;
    let trades_n = parse_num::<usize>(args, "--trades", 15)?;

    print_summary(&d.summary);
    let c = &d.summary.pool.config;
    let bench = if c.is_etf3() { "510300（沪深300ETF 收盘价归一）" } else { "000300.SH" };
    println!(
        "  参数 起始 {} | 初始资金 {:.2} | 最小上市天数 {} | Regime {} | 基准 {}",
        c.start_date,
        c.initial_capital,
        c.min_list_days,
        qpaper::overlay_label(&c.regime_overlay),
        bench
    );

    if nav_n > 0 && !d.nav.is_empty() {
        println!("\n净值（最近 {} 天，共 {} 天）:", nav_n.min(d.nav.len()), d.nav.len());
        println!("  日期          净值     基准净值   总资产        现金        持仓市值      日盈亏");
        let start = d.nav.len().saturating_sub(nav_n);
        for n in &d.nav[start..] {
            println!(
                "  {}  {:.4}  {:.4}  {:>12.2}  {:>12.2}  {:>12.2}  {:>+10.2}",
                n.trade_date, n.nav, n.bench_nav, n.equity, n.cash, n.market_value, n.daily_pnl
            );
        }
    }

    println!("\n当前持仓（{} 只）:", d.positions.len());
    if d.positions.is_empty() {
        println!("  （空仓）");
    } else {
        println!("  代码          数量    可卖    成本      现价      市值          浮盈");
        for p in &d.positions {
            println!(
                "  {:<12} {:>6}  {:>6}  {:>7.3}  {:>7.3}  {:>11.2}  {:>+10.2}",
                p.symbol, p.qty, p.available, p.avg_cost, p.last_price, p.market_value, p.unrealized_pnl
            );
        }
    }

    if !d.signals.is_empty() {
        println!("\n最新信号（{}）:", d.signals[0].signal_date);
        for s in &d.signals {
            println!(
                "  #{} {} 得分 {:.4} 权重 {:.4} 收盘 {:.2}",
                s.rank_no, s.symbol, s.score, s.weight, s.close_price
            );
        }
    }

    if orders_n > 0 && !d.orders.is_empty() {
        println!("\n委托流水（最新 {} / 共 {}）:", orders_n.min(d.orders.len()), d.summary.n_orders);
        for o in d.orders.iter().take(orders_n) {
            println!(
                "  {} {} {} {} 股 @参考 {:.2} · {}",
                o.signal_date, o.order_id, o.side, o.qty, o.ref_price, o.reason
            );
        }
    }

    if trades_n > 0 && !d.trades.is_empty() {
        println!("\n成交流水（最新 {} / 共 {}）:", trades_n.min(d.trades.len()), d.summary.n_trades);
        for t in d.trades.iter().take(trades_n) {
            println!(
                "  {} {} {} {} {} 股 @ {:.3} 金额 {:.2} 费用 {:.2} · {} {}",
                t.trade_date, t.trade_id, t.side, t.symbol, t.qty, t.price, t.amount, t.fee, t.status, t.note
            );
        }
    }

    if !d.runs.is_empty() {
        println!("\n执行记录（最新 {} 条）:", d.runs.len().min(8));
        for r in d.runs.iter().take(8) {
            println!(
                "  {} 信号 {}→{} 委托{} 成交{} 未成交{} 净值{:.4} 权益{:.2} {:.3}s Regime[{} φ={:.3} 仓位{}] {}",
                r.trade_date,
                if r.executed_signal_date.is_empty() { "-" } else { &r.executed_signal_date },
                if r.new_signal_date.is_empty() { "-" } else { &r.new_signal_date },
                r.n_orders,
                r.n_filled,
                r.n_rejected,
                r.nav,
                r.equity,
                r.secs,
                r.regime_state,
                r.regime_p_high,
                if r.target_exposure <= 0.0 { "0" } else if r.target_exposure < 1.0 { "0.5" } else { "1" },
                r.regime_note
            );
        }
    }
    println!("\n账本数据库: {}", store.path().display());
    Ok(())
}

fn cmd_set_status(args: &[String], action: &str) -> Result<()> {
    let store = open_store(args)?;
    let id = need_pool(args)?;
    match action {
        "start" => start_pool(&store, &id)?,
        "stop" => stop_pool(&store, &id)?,
        "archive" => archive_pool(&store, &id)?,
        "restore" => restore_pool(&store, &id)?,
        _ => unreachable!(),
    }
    let p = store.get_pool(&id)?.ok_or_else(|| anyhow!("资金池不存在: {id}"))?;
    println!(
        "资金池 {} 状态: {}（{}）",
        p.pool_id,
        status_cn(&p.status),
        p.status
    );
    Ok(())
}

fn cmd_reset(args: &[String]) -> Result<()> {
    let store = open_store(args)?;
    let id = need_pool(args)?;
    reset_pool(&store, &id)?;
    let p = store.get_pool(&id)?.ok_or_else(|| anyhow!("资金池不存在: {id}"))?;
    println!(
        "已重置资金池 {}：账本清空，现金恢复为初始资金 {:.2}，状态 {}，下次执行从起始日 {} 开始。",
        p.pool_id,
        p.cash,
        status_cn(&p.status),
        p.config.start_date
    );
    Ok(())
}

fn cmd_edit(args: &[String]) -> Result<()> {
    let store = open_store(args)?;
    let id = need_pool(args)?;
    let Some(p) = store.get_pool(&id)? else {
        return Err(anyhow!("资金池不存在: {id}"));
    };
    let cfg = apply_args(p.config.clone(), args)?;
    let p2 = update_pool_config(&store, &id, &cfg)?;
    println!(
        "已更新资金池 {}（{}，{}）",
        p2.pool_id,
        p2.config.name,
        status_cn(&p2.status)
    );
    println!("  策略 {}", strategy_desc(&p2.config));
    println!(
        "  初始资金 {:.2} | 起始 {} | 现金 {:.2}",
        p2.config.initial_capital, p2.config.start_date, p2.cash
    );
    Ok(())
}

fn cmd_delete(args: &[String]) -> Result<()> {
    let store = open_store(args)?;
    let id = need_pool(args)?;
    store.delete_pool(&id)?;
    println!("已删除资金池 {}（其账本记录一并删除）", id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn is_help_request_matrix() {
        for a in [
            vec!["rustquant", "paper", "--help"],
            vec!["rustquant", "paper", "-h"],
            vec!["rustquant", "paper", "help"],
            vec!["rustquant", "paper", "create", "--help"],
            vec!["rustquant", "paper", "create", "-h"],
            vec!["rustquant", "paper", "create", "help"],
            vec!["rustquant", "paper", "run", "help"],
            vec!["rustquant", "paper", "auto", "-h"],
        ] {
            assert!(is_help_request(&args(&a)), "应识别为帮助请求: {a:?}");
        }
        // 参数值恰好是 "help" 不能当帮助请求，否则 create 会被静默忽略
        for a in [
            vec!["rustquant", "paper"],
            vec!["rustquant", "paper", "create", "--name", "help"],
            vec!["rustquant", "paper", "create", "--name", "虚拟资金池"],
            vec!["rustquant", "paper", "run", "--pool", "help"],
            vec!["rustquant", "paper", "show", "--pool", "pool-001"],
        ] {
            assert!(!is_help_request(&args(&a)), "不应识别为帮助请求: {a:?}");
        }
    }

    #[test]
    fn help_forms_never_create_pool() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("qcli_paper_help_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("paper.duckdb");
        let db_s = db.to_string_lossy().to_string();

        for form in [
            vec!["rustquant", "paper", "create", "--help", "--db", db_s.as_str()],
            vec!["rustquant", "paper", "create", "-h", "--db", db_s.as_str()],
            vec!["rustquant", "paper", "create", "help", "--db", db_s.as_str()],
            vec!["rustquant", "paper", "help", "--db", db_s.as_str()],
        ] {
            cmd_paper(&args(&form)).unwrap_or_else(|e| panic!("{form:?} 应只打印帮助: {e:#}"));
            assert!(!db.exists(), "帮助请求不应创建账本文件: {form:?}");
        }

        // 正向对照：同一入口的正常 create 必须真的建库并写入 pool-001（证明上面的断言有判别力）
        cmd_paper(&args(&[
            "rustquant", "paper", "create", "--db", db_s.as_str(),
            "--name", "帮助对照", "--strategy", "lowvol", "--start", "2026-01-05",
        ]))
        .expect("正常 create 应成功");
        assert!(db.exists(), "正常 create 应创建账本文件");
        let store = PaperStore::open(&db).expect("打开账本");
        let pools = store.list_pools().expect("列池");
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].pool_id, "pool-001");
        assert_eq!(pools[0].config.name, "帮助对照");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
