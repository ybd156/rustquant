//! rustquant —— A 股量化研究平台 CLI。
//!
//! 子命令：data-check / backtest / screen / serve

mod server;
mod paper;

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{anyhow, Result};
use qcore::{civil_from_days, format_date, parse_date, Date, FeeConfig, Side, TradeRecord};
use qdata::Store;
use qengine::{
    align_index, compare_bench, load_ext, parse_factors, run, run_cb, run_with_selector_ref,
    BacktestConfig, BacktestResult, BAll5Selector, BoardFilter, CbConfig, MarketData, SelectParams,
    StrategyKind, DEFAULT_FACTORS,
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
        "walkforward" => cmd_walkforward(&args),
        "multifactor" => cmd_multifactor(&args),
        "cb" => cmd_cb(&args),
        "paper" => paper::cmd_paper(&args),
        "serve" => cmd_serve(&args),
        "help" | "--help" | "-h" => {
            usage();
            Ok(())
        }
        other => Err(anyhow!(
            "未知子命令: {other}（可用: data-check | data sync|status|shards | backtest | screen | walkforward | multifactor | cb | paper | serve）"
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
  rustquant data sync  [--data-root PATH] [--db DIR]    增量同步到本地分片 DuckDB 库（单分片 ≤100MB）
  rustquant data status[--data-root PATH] [--db DIR]    查看分片库状态
  rustquant data shards[--data-root PATH] [--db DIR]    列出分片文件与大小
  rustquant data ext   [--data-root PATH]                查看扩展数据源新鲜度（ext_data：可转债估值/可转债条款/龙虎榜/资金流/北向/关注度）
  rustquant backtest   [--data-root PATH] --strategy lowvol|microcap|momentum|reversal
                       [--lookback 250] [--top 10] [--rebalance 10]
                       [--start 2021-01-01] [--end 2026-12-24]
                       [--cash 1000000] [--min-amount 50000000]
                       [--board main|all] [--exclude-st true|false]
                       [--min-list-days 120]
                       [--commission 0.0003] [--commission-min 5] [--stamp 0.0005] [--slippage-bps 5]
                       [--market-filter 000300.SH:20] [--out report.json]
  rustquant screen     [--data-root PATH] [--strategy lowvol] [--lookback 250]
                       [--top 10] [--date YYYY-MM-DD] [--board main|all]
                       [--min-amount 50000000]
  rustquant multifactor [--data-root PATH] [--top 50] [--rebalance 20]
                       [--start 2011-01-04] [--end YYYY-MM-DD] [--cash 1000000]
                       [--min-amount 50000000] [--min-list-days 120] [--board main|all]
                       [--exclude-st true|false] [--factors ep,cfp,bp,lowvol_250,turn20_low,chip_dev,size]
                       [--commission 0.0003] [--commission-min 5] [--stamp 0.0005] [--slippage-bps 5]
                       [--out report.json]
                       B_all5 多因子（docs/all-data-strategies.md §5.3）：7 因子横截面百分位秩等权合成，
                       财务 PIT（notice_date 次一交易日生效）+ TTM 递推，T+1 开盘成交规则同 backtest。
  rustquant cb         [--data-root PATH] [--top 20] [--rebalance 20]
                       [--start 2018-01-04] [--end YYYY-MM-DD] [--min-price 0] [--max-price 130]
                       [--fee 0.0002] [--slippage-bps 5] [--out report.json]
                       可转债低价轮动（§5.5，已按准出门槛否决，仅研究复现）：收盘价升序取 top N，
                       每 rebalance 个交易日调仓、次日开盘先卖后买，基准 000300.SH。
  rustquant walkforward [--data-root PATH] [--train-years 3] [--test-years 1]
                       [--step-years 1] [--start-year 2014] [--top 10]
                       [--compact true|false] [--board main|all] [--min-amount 50000000]
                       [--include-ext true|false] [--policy equal|ewma-excess|ewma-ic]
                       [--out walkforward.json] [--ledger-dir PATH] [--fresh true|false]
                       [--pool-id walkforward] [--pool-name NAME] [--initial-capital 1000000]
                       预测账本：每个调仓日追加预测（top N+得分+参数+数据截止日），到期自动结算
                       （T+1开盘买入→下一调仓日开盘卖出、命中率、Spearman IC、相对沪深300超额），
                       每折仅用训练窗口选参（改进）后原样跑未见过的测试窗口；账本按数据版本追加
                       新版本 ledger_vNNNN.json，旧版本与历史预测/评分永不改写。账本按 pool_id
                       区分资金池（pool + pool_nav/orders/fills 只追加）；行情只从 DuckDB 库载入，
                       不回落 Parquet 直读。--include-ext 把 B_all5 多因子与可转债低价轮动纳入候选
                       网格与自学习臂；自学习闭环按已结算预测（超额/IC，严格 lag2）更新各臂权重，
                       默认 --policy equal（等权先验），ewma-excess / ewma-ic 为 shadow 候选（下划线写法 ewma_excess / ewma_ic 同样接受）。
  rustquant serve      [--data-root PATH] [--port 8787]
  rustquant paper      [list | create | run | show | start | stop | archive | restore | reset | edit | delete]
                       虚拟资金池：每个策略实例一个独立资金池（策略/参数/初始资金/起始日期/状态），
                       自动虚拟交易（调仓日收盘选股 → 次日开盘撮合、涨停不买跌停不卖、T+1、100 股整数倍、
                       费用按池参数），预测/委托/成交/持仓/每日净值写入 DuckDB 只追加账本，同一交易日只执行一次。
                       详见: rustquant paper help

默认数据根目录: 自动定位（--data-root → RUSTQUANT_DATA_ROOT → 工作目录向上 → 程序目录向上）
策略:
  momentum  N 日动量（后复权），取前 top 只等权持有
  reversal  N 日反转（后复权跌得最多），取前 top 只等权持有
  lowvol    过去 N 日收益率标准差最小，取前 top 只等权持有
  microcap  总市值最小，取前 top 只等权持有

回测规则:
  收盘出信号 → 次日开盘成交；T+1；开盘涨停不买、跌停不卖、停牌不交易；
  买入按 100 股整数倍；佣金万0.3(最低5元)、卖出印花税0.05%、过户费0.001%、单边滑点5bp。

研究推荐（docs/strategy-research.md，均扣费后）:
  核心 lowvol:  --strategy lowvol --lookback 250 --top 10 --rebalance 10
                可选增强: --min-amount 200000000
  卫星 microcap: --strategy microcap --top 10 --rebalance 10 --market-filter 399006.SZ:20
                高回撤、容量小，建议小仓位（≤20–30%）；不推荐 momentum / reversal。
  backtest 输出基准(沪深300)对比、超额、IR、跟踪误差、月度/交易胜率与分年度收益。"#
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

/// 基准（沪深300）对比与超额/风险调整指标。
#[derive(Clone, Debug)]
pub struct BenchStats {
    pub code: String,
    pub total: f64,
    pub cagr: f64,
    pub max_dd: f64,
    pub sharpe: f64,
    pub excess_total: f64,
    pub excess_cagr: f64,
    pub tracking_error: f64,
    pub ir: f64,
    pub monthly_win_rate: f64,
    pub trade_win_rate: f64,
    pub yearly: Vec<(i32, f64, f64)>,
}

impl Default for BenchStats {
    fn default() -> Self {
        let nan = f64::NAN;
        Self {
            code: DEFAULT_INDEX.to_string(),
            total: nan,
            cagr: nan,
            max_dd: nan,
            sharpe: nan,
            excess_total: nan,
            excess_cagr: nan,
            tracking_error: nan,
            ir: nan,
            monthly_win_rate: nan,
            trade_win_rate: nan,
            yearly: Vec::new(),
        }
    }
}

/// FIFO 往返交易胜率（含双边费用），与桌面端口径一致。
fn trade_win_rate(trades: &[TradeRecord]) -> f64 {
    let mut lots: HashMap<&str, VecDeque<(f64, f64, f64)>> = HashMap::new();
    let mut total = 0usize;
    let mut wins = 0usize;
    for t in trades {
        let qty = if t.qty_f > 0.0 {
            t.qty_f
        } else {
            t.qty.max(1) as f64
        };
        match t.side {
            Side::Buy => {
                lots.entry(t.symbol.as_str())
                    .or_default()
                    .push_back((qty, t.price, t.fee / qty));
            }
            Side::Sell => {
                let sell_fee_ps = t.fee / qty;
                let mut remain = qty;
                let q = lots.entry(t.symbol.as_str()).or_default();
                while remain > 1e-12 {
                    let Some(lot) = q.front_mut() else { break };
                    let take = remain.min(lot.0);
                    let pnl = (t.price - lot.1) * take - lot.2 * take - sell_fee_ps * take;
                    total += 1;
                    if pnl > 0.0 {
                        wins += 1;
                    }
                    lot.0 -= take;
                    remain -= take;
                    if lot.0 <= 1e-12 {
                        q.pop_front();
                    }
                }
            }
        }
    }
    if total > 0 {
        wins as f64 / total as f64
    } else {
        f64::NAN
    }
}

pub fn analyze_benchmark(md: &MarketData, res: &BacktestResult) -> BenchStats {
    let mut b = BenchStats::default();
    let n = res.dates.len();
    if n == 0 {
        return b;
    }
    let Some(series) = md.index.get(DEFAULT_INDEX) else {
        return b;
    };
    let map: HashMap<Date, f64> = series.iter().copied().collect();
    let mut nav = vec![f64::NAN; n];
    let mut close = vec![f64::NAN; n];
    let mut first: Option<f64> = None;
    let mut prev: Option<f64> = None;
    for (i, d) in res.dates.iter().enumerate() {
        let c = map.get(d).copied().or(prev);
        if let Some(c) = c {
            prev = Some(c);
            let f = *first.get_or_insert(c);
            if f > 0.0 {
                nav[i] = c / f;
                close[i] = c;
            }
        }
    }
    let (Some(f), Some(last)) = (
        close.iter().copied().find(|v| v.is_finite()),
        close.iter().rev().copied().find(|v| v.is_finite()),
    ) else {
        return b;
    };
    if f > 0.0 {
        b.total = last / f - 1.0;
        if n > 0 {
            b.cagr = (1.0 + b.total).powf(252.0 / n as f64) - 1.0;
        }
    }
    // 基准日收益 / 波动 / 夏普 / 最大回撤
    let mut brets = Vec::new();
    for i in 1..n {
        if nav[i - 1].is_finite() && nav[i].is_finite() && nav[i - 1] > 0.0 {
            brets.push(nav[i] / nav[i - 1] - 1.0);
        }
    }
    if brets.len() > 1 {
        let m = brets.len() as f64;
        let mean = brets.iter().sum::<f64>() / m;
        let var = brets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (m - 1.0);
        let sd = var.sqrt();
        if sd > 1e-12 {
            b.sharpe = mean / sd * 252f64.sqrt();
        }
    }
    let mut peak = f64::MIN;
    let mut mdd: f64 = 0.0;
    for v in nav.iter().filter(|v| v.is_finite()) {
        if *v > peak {
            peak = *v;
        }
        if peak > 0.0 {
            mdd = mdd.max(1.0 - *v / peak);
        }
    }
    b.max_dd = mdd;

    // 超额与信息比率
    let sm = &res.metrics;
    if b.total.is_finite() {
        b.excess_total = sm.total_return - b.total;
    }
    if b.cagr.is_finite() {
        b.excess_cagr = sm.cagr - b.cagr;
    }
    let mut active = Vec::new();
    for i in 1..n {
        if nav[i - 1].is_finite()
            && nav[i].is_finite()
            && nav[i - 1] > 0.0
            && res.equity[i - 1] > 0.0
        {
            let sr = res.equity[i] / res.equity[i - 1] - 1.0;
            let br = nav[i] / nav[i - 1] - 1.0;
            active.push(sr - br);
        }
    }
    if active.len() > 1 {
        let m = active.len() as f64;
        let mean = active.iter().sum::<f64>() / m;
        let var = active.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (m - 1.0);
        let sd = var.sqrt();
        b.tracking_error = sd * 252f64.sqrt();
        if sd > 1e-12 {
            b.ir = mean / sd * 252f64.sqrt();
        }
    }

    // 月度胜率（策略月收益 > 基准月收益的月份占比；跳过首个不完整月）
    let mut last_eq: Option<f64> = None;
    let mut last_b: Option<f64> = None;
    let mut months = 0usize;
    let mut wins = 0usize;
    let mut i = 0usize;
    while i < n {
        let (y, m, _) = civil_from_days(res.dates[i]);
        let mut j = i;
        while j + 1 < n {
            let (y2, m2, _) = civil_from_days(res.dates[j + 1]);
            if y2 == y && m2 == m {
                j += 1;
            } else {
                break;
            }
        }
        let eq = res.equity[j];
        let bn = nav[j];
        if let (Some(pe), Some(pb)) = (last_eq, last_b) {
            if eq > 0.0 && pe > 0.0 && bn.is_finite() && pb > 0.0 {
                months += 1;
                if eq / pe - 1.0 > bn / pb - 1.0 {
                    wins += 1;
                }
            }
        }
        if eq > 0.0 {
            last_eq = Some(eq);
        }
        if bn.is_finite() {
            last_b = Some(bn);
        }
        i = j + 1;
    }
    if months > 0 {
        b.monthly_win_rate = wins as f64 / months as f64;
    }

    // 年度收益（年末权益/上年末权益 - 1）
    let mut last_eq: Option<f64> = None;
    let mut last_b: Option<f64> = None;
    let mut i = 0usize;
    while i < n {
        let (y, _, _) = civil_from_days(res.dates[i]);
        let mut j = i;
        while j + 1 < n {
            let (y2, _, _) = civil_from_days(res.dates[j + 1]);
            if y2 == y {
                j += 1;
            } else {
                break;
            }
        }
        let eq = res.equity[j];
        let bn = nav[j];
        // 首年以初始净值（首日权益、基准 1.0）为基准，与参考实现一致包含首年。
        let sr = match last_eq {
            Some(pe) if pe > 0.0 && eq > 0.0 => Some(eq / pe - 1.0),
            None if eq > 0.0 && res.equity[0] > 0.0 => Some(eq / res.equity[0] - 1.0),
            _ => None,
        };
        let br = match last_b {
            Some(pb) if pb > 0.0 && bn.is_finite() => Some(bn / pb - 1.0),
            None if bn.is_finite() => Some(bn - 1.0),
            _ => None,
        };
        if let (Some(sr), Some(br)) = (sr, br) {
            b.yearly.push((y, sr, br));
        }
        if eq > 0.0 {
            last_eq = Some(eq);
        }
        if bn.is_finite() {
            last_b = Some(bn);
        }
        i = j + 1;
    }

    b.trade_win_rate = trade_win_rate(&res.trades);
    b
}

pub fn result_json(
    res: &BacktestResult,
    cfg: &BacktestConfig,
    strategy: &str,
    lookback: usize,
    bench: &BenchStats,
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
    s.push_str(&format!(
        "\"benchmark\":{{\"code\":\"{}\",\"total_return\":{},\"cagr\":{},\"max_drawdown\":{},\"sharpe\":{}}},",
        json_escape(&bench.code),
        num(bench.total),
        num(bench.cagr),
        num(bench.max_dd),
        num(bench.sharpe)
    ));
    s.push_str(&format!(
        "\"excess_total\":{},\"excess_cagr\":{},\"tracking_error\":{},\"information_ratio\":{},\"monthly_win_rate\":{},\"trade_win_rate\":{},\"yearly_returns\":[",
        num(bench.excess_total),
        num(bench.excess_cagr),
        num(bench.tracking_error),
        num(bench.ir),
        num(bench.monthly_win_rate),
        num(bench.trade_win_rate)
    ));
    for (i, (y, sr, br)) in bench.yearly.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"year\":{},\"strategy\":{},\"benchmark\":{}}}",
            y,
            num(*sr),
            num(*br)
        ));
    }
    s.push_str("],");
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

pub(crate) fn opt(args: &[String], name: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == name).map(|w| w[1].clone())
}

/// 同一选项重复出现时按出现顺序收集全部取值（如 `--pool a --pool b`）。
pub(crate) fn opt_all(args: &[String], name: &str) -> Vec<String> {
    args.windows(2)
        .filter(|w| w[0] == name)
        .map(|w| w[1].clone())
        .collect()
}

fn opt_or(args: &[String], name: &str, default: &str) -> String {
    opt(args, name).unwrap_or_else(|| default.to_string())
}

/// 解析数据根目录：`--data-root` → `RUSTQUANT_DATA_ROOT` → 工作目录向上 → 程序目录向上。
fn data_root(args: &[String]) -> Result<PathBuf> {
    let explicit = opt(args, "--data-root");
    let r = qcore::resolve_data_root(explicit.as_deref());
    // DB 自足模式：数据根下存在 `.db_only` 标记即视为合法数据根（即使 manifest.json/stock/ 已归档）。
    if !r.found && !r.path.join(".db_only").is_file() {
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
    // 分片库目录：`--db` → 默认 `.cache/db`。Store 的 DB 优先读取与下方状态检查都使用这个目录。
    let db_path = opt(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(qdata::db::default_db_path);
    let store = Store::new(root).with_db_path(db_path.clone());
    let db_only = store.is_db_only();
    if db_only && !qdata::db::exists(&db_path) {
        return Err(anyhow!(
            "数据根处于 DB 自足模式（无原始 Parquet，{}），且分片库尚未建立（{}）；请恢复原始数据或指定正确的 --db/--data-root",
            store.root.display(),
            db_path.display()
        ));
    }
    let ver = store.manifest_version()?;
    println!("manifest_version: {ver}");
    // 读取路径：DB 优先（分片库存在且与原始数据一致），否则回退 Parquet 直读。
    let fresh_db = qdata::db::Db::open_fresh_readonly(&db_path, &store);
    println!(
        "读取路径: {}",
        if fresh_db.is_some() {
            if db_only {
                format!("分片数据库（DB 自足 · 无原始文件）（{}）", db_path.display())
            } else {
                format!("分片数据库 DB 优先（{}）", db_path.display())
            }
        } else if db_only {
            format!(
                "无可用分片库（DB 自足模式：{} 缺失、未完整同步或校验失败；无原始 Parquet 可回退）",
                db_path.display()
            )
        } else if qdata::db::exists(&db_path) {
            format!(
                "Parquet 回退（分片库 {} 过期或元数据不一致，运行 `rustquant data sync` 更新）",
                db_path.display()
            )
        } else {
            format!("Parquet 直读（分片库 {} 未创建）", db_path.display())
        }
    );
    drop(fresh_db);

    let years = store.daily_years();
    println!("日线年份: {:?}", years);
    if years.is_empty() {
        return Err(if db_only {
            anyhow!("分片库中没有可用的日线数据（DB 自足模式，无原始 stock/1d 文件）")
        } else {
            anyhow!("stock/1d 下没有找到任何年份文件")
        });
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
    // 本地分片 DuckDB 库状态
    if qdata::db::exists(&db_path) {
        match qdata::db::Db::open_readonly(&db_path).and_then(|db| db.status(&store)) {
            Ok(st) => {
                println!(
                    "分片数据库: {} ({} 个分片, {:.1} MB, 最大分片 {:.1} MB, schema v{}, {})",
                    st.path.display(),
                    st.shard_files,
                    st.bytes as f64 / 1_048_576.0,
                    st.max_shard_bytes as f64 / 1_048_576.0,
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
            Err(e) => println!("分片数据库: 打开失败 ({e})"),
        }
    } else {
        println!(
            "分片数据库: 未创建（运行 `rustquant data sync` 构建，目录 {}）",
            db_path.display()
        );
    }
    println!("数据检查完成 ✓");
    Ok(())
}

fn cmd_data(args: &[String]) -> Result<()> {
    let sub = args.get(2).map(|s| s.as_str()).unwrap_or("");
    let root = data_root(args)?;
    let db_path = opt(args, "--db")
        .map(PathBuf::from)
        .unwrap_or_else(qdata::db::default_db_path);
    let store = Store::new(root).with_db_path(db_path.clone());
    match sub {
        "sync" => {
            println!("分片库目录: {}", db_path.display());
            let t0 = Instant::now();
            if store.is_db_only() {
                if !qdata::db::exists(&db_path) {
                    return Err(anyhow!(
                        "数据根处于 DB 自足模式（无原始 Parquet，{}），且分片库尚未建立（{}），无法从原始文件构建；请恢复原始数据或指定正确的 --db/--data-root",
                        store.root.display(),
                        db_path.display()
                    ));
                }
                let db = qdata::db::Db::open(&db_path)?;
                // DB 自足模式：夸克/备用源若写回了新的原始 Parquet，则增量入库；否则幂等 no-op。
                let rep = match db.sync(&store, |p| println!("  重建 {p}")) {
                    Ok(rep) => rep,
                    Err(e) if e.to_string().contains("DB 自足模式") => {
                        let st = db.status(&store)?;
                        println!(
                            "数据根处于 DB 自足模式（无原始 Parquet，未发现新到的原始文件）：分片库保持不变（幂等 no-op）"
                        );
                        println!(
                            "分片文件 {} 个 | 库大小 {:.1} MB | schema v{} | 原始数据版本 {} | 上次同步 {}",
                            st.shard_files,
                            st.bytes as f64 / 1_048_576.0,
                            st.schema_version.unwrap_or_default(),
                            st.raw_version.unwrap_or_else(|| "-".into()),
                            st.synced_at.unwrap_or_else(|| "-".into())
                        );
                        for (t, n) in &st.rows {
                            println!("  {t:<16} {n:>10} 行");
                        }
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                };
                println!(
                    "DB 自足模式增量入库：扫描到原始文件 {} 个（新写回的原始文件或既有外部语料），变更 {} 个，重建分片 {} 个，用时 {:.2}s，库大小 {:.1} MB",
                    rep.total_files,
                    rep.changed_files,
                    rep.shards_rebuilt,
                    t0.elapsed().as_secs_f64(),
                    rep.db_bytes as f64 / 1_048_576.0
                );
                let st = db.status(&store)?;
                for (t, n) in &st.rows {
                    println!("  {t:<16} {n:>10} 行");
                }
                println!("同步完成 ✓");
                return Ok(());
            }
            let db = qdata::db::Db::open(&db_path)?;
            let rep = db.sync(&store, |p| println!("  重建 {p}"))?;
            println!(
                "源文件 {} 个，变更 {} 个，重建分片 {} 个，用时 {:.2}s，分片文件 {} 个，库大小 {:.1} MB，最大分片 {:.1} MB",
                rep.total_files,
                rep.changed_files,
                rep.shards_rebuilt,
                t0.elapsed().as_secs_f64(),
                rep.shard_files,
                rep.db_bytes as f64 / 1_048_576.0,
                rep.max_shard_bytes as f64 / 1_048_576.0
            );
            let st = db.status(&store)?;
            for (t, n) in &st.rows {
                println!("  {t:<16} {n:>10} 行");
            }
            println!("同步完成 ✓");
            Ok(())
        }
        "status" => {
            if !qdata::db::exists(&db_path) {
                println!(
                    "分片库尚未创建: {}（运行 `rustquant data sync` 构建）",
                    db_path.display()
                );
                return Ok(());
            }
            let db = qdata::db::Db::open_readonly(&db_path)?;
            let st = db.status(&store)?;
            println!("分片库目录: {}", st.path.display());
            println!(
                "分片文件 {} 个 | 库大小 {:.1} MB | 最大分片 {:.1} MB（上限 {} MB）",
                st.shard_files,
                st.bytes as f64 / 1_048_576.0,
                st.max_shard_bytes as f64 / 1_048_576.0,
                qdata::db::MAX_SHARD_BYTES / 1_048_576
            );
            println!(
                "schema v{} | 原始数据版本 {} | 上次同步时间戳 {}",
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
                println!("  {t:<16} {n:>10} 行");
            }
            Ok(())
        }
        "shards" => {
            if !qdata::db::exists(&db_path) {
                println!("分片库尚未创建: {}", db_path.display());
                return Ok(());
            }
            let db = qdata::db::Db::open_readonly(&db_path)?;
            let list = db.shard_list()?;
            let over = list
                .iter()
                .filter(|s| s.bytes > qdata::db::MAX_SHARD_BYTES)
                .count();
            let total: u64 = list.iter().map(|s| s.bytes).sum();
            println!(
                "分片 {} 个，合计 {:.1} MB，最大 {:.1} MB，超限 {} 个（上限 {} MB）",
                list.len(),
                total as f64 / 1_048_576.0,
                list.first().map(|s| s.bytes).unwrap_or(0) as f64 / 1_048_576.0,
                over,
                qdata::db::MAX_SHARD_BYTES / 1_048_576
            );
            for s in list.iter().take(20) {
                println!(
                    "  {:>8.2} MB  {:>10} 行  {:<16} {}",
                    s.bytes as f64 / 1_048_576.0,
                    s.rows,
                    s.dataset,
                    s.part
                );
            }
            Ok(())
        }
        "ext" => {
            let list = qdata::ext::scan_ext_freshness_for(&store);
            println!("扩展数据源新鲜度（分片数据库优先，DB 不可用时回退只读 <data-root>/ext_data/*.parquet）");
            println!("数据目录: {}", store.root.display());
            println!(
                "{:<10} {:<12} {:<12} {:>12} {:>12} {:>6}  {}",
                "数据源", "最新日期", "起始日期", "最新日条数", "累计条数", "文件", "说明"
            );
            let mut any = false;
            let mut errors = 0usize;
            for f in &list {
                if f.files > 0 {
                    any = true;
                }
                if f.error.is_some() {
                    errors += 1;
                }
                let mut note = f.note.clone();
                if let Some(e) = &f.error {
                    note.push_str(&format!(" · 读取失败: {e}"));
                }
                println!(
                    "{:<10} {:<12} {:<12} {:>12} {:>12} {:>6}  {}",
                    f.label,
                    f.latest_date.as_deref().unwrap_or("-"),
                    f.first_date.as_deref().unwrap_or("-"),
                    qdata::ext::fmt_count(f.latest_rows),
                    qdata::ext::fmt_count(f.total_rows),
                    f.files,
                    note
                );
            }
            if !any {
                println!("（尚未采集：数据目录下没有 ext_data 文件；桌面端数据管理页可一键采集，或运行 `qupstream ext --what all --data-root <DIR>`）");
            }
            if errors > 0 {
                return Err(anyhow!("{errors} 个扩展数据源读取失败"));
            }
            Ok(())
        }
        _ => Err(anyhow!(
            "用法: rustquant data sync|status|shards|ext [--data-root PATH] [--db PATH]"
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
    let strategy_name = opt_or(args, "--strategy", "lowvol");
    let lookback = opt_usize(args, "--lookback", 250)?;
    let strategy = StrategyKind::parse(&strategy_name, lookback)
        .ok_or_else(|| anyhow!("未知策略 {strategy_name}（momentum|reversal|lowvol|microcap）"))?;
    let top_k = opt_usize(args, "--top", 10)?;
    let rebalance_days = opt_usize(args, "--rebalance", 10)?.max(1);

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
        commission_min: opt_f64(args, "--commission-min", d.commission_min)?,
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

    // 预热 400 个自然日，保证起始日就有 lookback / 均额 / 因子等历史
    let load_start = start - 400;
    let (md, info) = MarketData::load_with_info(&store, load_start, end, &index_codes)?;
    println!(
        "载入 {} 只标的、{} 个交易日，来源：{}（{}），用时 {:.2}s",
        md.symbols.len(),
        md.day_symbols.len(),
        info.source,
        info.detail,
        info.secs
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
        exposure: None,
    };
    let t1 = Instant::now();
    let res = run(&md, &strategy, &cfg);
    println!("回测用时 {:.2}s", t1.elapsed().as_secs_f64());
    let bench = analyze_benchmark(&md, &res);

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
    println!(
        "基准({}): 总收益 {:.2}%  年化 {:.2}%  最大回撤 {:.2}%  Sharpe {:.2}",
        bench.code,
        bench.total * 100.0,
        bench.cagr * 100.0,
        bench.max_dd * 100.0,
        bench.sharpe
    );
    println!(
        "超额: 总 {:.2}%  年化 {:.2}%  跟踪误差 {:.2}%  信息比率(IR) {:.2}  月度胜率 {:.2}%  交易胜率 {:.2}%",
        bench.excess_total * 100.0,
        bench.excess_cagr * 100.0,
        bench.tracking_error * 100.0,
        bench.ir,
        bench.monthly_win_rate * 100.0,
        bench.trade_win_rate * 100.0
    );
    if !bench.yearly.is_empty() {
        let rows: Vec<String> = bench
            .yearly
            .iter()
            .map(|(y, sr, br)| format!("{y}: 策略 {:.1}% / 基准 {:.1}%", sr * 100.0, br * 100.0))
            .collect();
        println!("分年度: {}", rows.join(" | "));
    }
    println!("期末持仓 {} 只:", res.final_positions.len());
    for (s, q, px) in &res.final_positions {
        println!("  {s}  {q} 股  最新价 {px:.2}");
    }

    if let Some(out) = opt(args, "--out") {
        let json = result_json(&res, &cfg, &strategy_name, lookback, &bench);
        fs::write(&out, json)?;
        println!("已写出 {out}");
    }
    Ok(())
}

fn cmd_screen(args: &[String]) -> Result<()> {
    let root = data_root(args)?;
    let strategy_name = opt_or(args, "--strategy", "lowvol");
    let lookback = opt_usize(args, "--lookback", 250)?;
    let strategy = StrategyKind::parse(&strategy_name, lookback)
        .ok_or_else(|| anyhow!("未知策略 {strategy_name}"))?;
    let top_k = opt_usize(args, "--top", 10)?;
    let store = Store::new(root);
    let date = match opt(args, "--date") {
        Some(s) => parse_date(&s).ok_or_else(|| anyhow!("--date 需为 YYYY-MM-DD"))?,
        None => latest_date(&store).ok_or_else(|| anyhow!("无法确定最新交易日，请用 --date 指定"))?,
    };
    let start = date - 500; // 载入约 1.5 年历史用于回看
    let (md, info) = MarketData::load_with_info(&store, start, date, &[])?;
    println!("行情载入：来源 {}，用时 {:.2}s", info.source, info.secs);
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

// ==================== 扩展策略：B_all5 多因子 / 可转债低价轮动 ====================

fn metrics_json(m: &qcore::Metrics) -> String {
    format!(
        "{{\"final_equity\":{},\"total_return\":{},\"cagr\":{},\"ann_vol\":{},\"sharpe\":{},\"max_drawdown\":{},\"calmar\":{},\"total_fees\":{},\"turnover\":{},\"n_trades\":{},\"n_days\":{}}}",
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
    )
}

fn yearly_json(yearly: &[(i32, f64, f64)]) -> String {
    let mut s = String::from("[");
    for (i, (y, sr, br)) in yearly.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"year\":{},\"strategy\":{},\"benchmark\":{}}}",
            y,
            num(*sr),
            num(*br)
        ));
    }
    s.push(']');
    s
}

fn curve_json(dates: &[Date], equity: &[f64], bench: &[f64]) -> String {
    let mut s = String::from("\"dates\":[");
    for (i, d) in dates.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("\"{}\"", format_date(*d)));
    }
    s.push_str("],\"equity\":[");
    for (i, e) in equity.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&num(*e));
    }
    s.push_str("],\"benchmark_nav\":[");
    for (i, e) in bench.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&num(*e));
    }
    s.push(']');
    s
}

fn cmd_multifactor(args: &[String]) -> Result<()> {
    let root = data_root(args)?;
    let store = Store::new(root);
    let end_default = latest_date(&store).unwrap_or_else(|| parse_date("2026-12-24").unwrap());
    let start = parse_date(&opt_or(args, "--start", "2011-01-04"))
        .ok_or_else(|| anyhow!("--start 需为 YYYY-MM-DD"))?;
    let end = parse_date(&opt_or(args, "--end", &format_date(end_default)))
        .ok_or_else(|| anyhow!("--end 需为 YYYY-MM-DD"))?;
    if end < start {
        return Err(anyhow!("--end 早于 --start"));
    }
    let top_k = opt_usize(args, "--top", 50)?;
    let rebalance_days = opt_usize(args, "--rebalance", 20)?.max(1);
    let min_amount = opt_f64(args, "--min-amount", 50_000_000.0)?;
    let min_list_days = opt_usize(args, "--min-list-days", 120)? as i32;
    let board = BoardFilter::parse(&opt_or(args, "--board", "main"));
    let exclude_st = opt_or(args, "--exclude-st", "true") != "false";
    let factors = parse_factors(&opt_or(args, "--factors", DEFAULT_FACTORS))?;
    let cash = opt_f64(args, "--cash", 1_000_000.0)?;
    let d = FeeConfig::default();
    let fee = FeeConfig {
        commission_rate: opt_f64(args, "--commission", d.commission_rate)?,
        commission_min: opt_f64(args, "--commission-min", d.commission_min)?,
        stamp_duty_rate: opt_f64(args, "--stamp", d.stamp_duty_rate)?,
        slippage_bps: opt_f64(args, "--slippage-bps", d.slippage_bps)?,
        ..d
    };
    let index_codes = vec![DEFAULT_INDEX.to_string()];
    let load_start = start - 500;
    let (md, info) = MarketData::load_with_info(&store, load_start, end, &index_codes)?;
    println!(
        "载入 {} 只标的、{} 个交易日，来源：{}（{}），用时 {:.2}s",
        md.symbols.len(),
        md.day_symbols.len(),
        info.source,
        info.detail,
        info.secs
    );
    let t0 = Instant::now();
    let ext = load_ext(&md, &store, start, end, rebalance_days)?;
    println!(
        "扩展数据：调仓日截面 {} 个、PIT 财务 {} 条，用时 {:.2}s",
        ext.cap.len(),
        ext.fin.iter().map(|v| v.len()).sum::<usize>(),
        t0.elapsed().as_secs_f64()
    );
    let mut sel = BAll5Selector::new(ext, factors.clone());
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
        market_filter: None,
        exposure: None,
    };
    let t1 = Instant::now();
    let res = run_with_selector_ref(&md, &mut sel, &cfg, None);
    println!("回测用时 {:.2}s", t1.elapsed().as_secs_f64());
    let bench = analyze_benchmark(&md, &res);
    let m = &res.metrics;
    let factor_names: Vec<&str> = factors.iter().map(|f| f.name()).collect();
    println!("========== B_all5 多因子回测 ==========");
    println!(
        "策略: multifactor 因子=[{}] top={} 调仓间隔={}日 区间: {} ~ {}",
        factor_names.join(","),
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
    println!(
        "基准({}): 总收益 {:.2}%  年化 {:.2}%  最大回撤 {:.2}%  Sharpe {:.2}",
        bench.code,
        bench.total * 100.0,
        bench.cagr * 100.0,
        bench.max_dd * 100.0,
        bench.sharpe
    );
    println!(
        "超额: 总 {:.2}%  年化 {:.2}%  跟踪误差 {:.2}%  IR {:.2}  月度胜率 {:.2}%",
        bench.excess_total * 100.0,
        bench.excess_cagr * 100.0,
        bench.tracking_error * 100.0,
        bench.ir,
        bench.monthly_win_rate * 100.0
    );
    if !bench.yearly.is_empty() {
        let rows: Vec<String> = bench
            .yearly
            .iter()
            .map(|(y, sr, br)| format!("{y}: 策略 {:.1}% / 基准 {:.1}%", sr * 100.0, br * 100.0))
            .collect();
        println!("分年度: {}", rows.join(" | "));
    }

    if let Some(out) = opt(args, "--out") {
        let base = res
            .equity
            .first()
            .copied()
            .filter(|v| *v > 0.0)
            .unwrap_or(1.0);
        let nav: Vec<f64> = res.equity.iter().map(|e| e / base).collect();
        let bnav = align_index(&md, DEFAULT_INDEX, &res.dates);
        let mut s = String::new();
        s.push('{');
        s.push_str("\"ok\":true,\"strategy\":\"multifactor\",\"name\":\"B_all5 多因子\",");
        s.push_str(&format!(
            "\"start\":\"{}\",\"end\":\"{}\",",
            format_date(start),
            format_date(end)
        ));
        s.push_str(&format!(
            "\"params\":{{\"top\":{},\"rebalance\":{},\"min_amount\":{},\"min_list_days\":{},\"board\":\"{}\",\"exclude_st\":{},\"factors\":[",
            top_k,
            rebalance_days,
            num(min_amount),
            min_list_days,
            board.as_str(),
            exclude_st
        ));
        for (i, f) in factor_names.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("\"{}\"", f));
        }
        s.push_str("]},");
        s.push_str(&format!("\"metrics\":{},", metrics_json(m)));
        s.push_str(&format!(
            "\"benchmark\":{{\"code\":\"{}\",\"total_return\":{},\"cagr\":{},\"max_drawdown\":{},\"sharpe\":{}}},",
            json_escape(&bench.code),
            num(bench.total),
            num(bench.cagr),
            num(bench.max_dd),
            num(bench.sharpe)
        ));
        s.push_str(&format!(
            "\"excess_total\":{},\"excess_cagr\":{},\"tracking_error\":{},\"information_ratio\":{},\"monthly_win_rate\":{},\"trade_win_rate\":{},",
            num(bench.excess_total),
            num(bench.excess_cagr),
            num(bench.tracking_error),
            num(bench.ir),
            num(bench.monthly_win_rate),
            num(bench.trade_win_rate)
        ));
        s.push_str(&format!("\"yearly_returns\":{},", yearly_json(&bench.yearly)));
        s.push_str(&curve_json(&res.dates, &nav, &bnav));
        s.push(',');
        s.push_str(&format!("\"n_days\":{},", res.dates.len()));
        s.push_str("\"final_positions\":[");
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
        fs::write(&out, s)?;
        println!("已写出 {out}");
    }
    Ok(())
}

fn cmd_cb(args: &[String]) -> Result<()> {
    let root = data_root(args)?;
    let store = Store::new(root);
    let end_default = latest_date(&store).unwrap_or_else(|| parse_date("2026-12-24").unwrap());
    let start = parse_date(&opt_or(args, "--start", "2018-01-04"))
        .ok_or_else(|| anyhow!("--start 需为 YYYY-MM-DD"))?;
    let end = parse_date(&opt_or(args, "--end", &format_date(end_default)))
        .ok_or_else(|| anyhow!("--end 需为 YYYY-MM-DD"))?;
    if end < start {
        return Err(anyhow!("--end 早于 --start"));
    }
    let cfg = CbConfig {
        start,
        end,
        top_n: opt_usize(args, "--top", 20)?,
        rebalance: opt_usize(args, "--rebalance", 20)?.max(1),
        min_price: opt_f64(args, "--min-price", 0.0)?,
        max_price: opt_f64(args, "--max-price", 130.0)?,
        fee: opt_f64(args, "--fee", 0.0002)?,
        slip: opt_f64(args, "--slippage-bps", 5.0)? / 10_000.0,
    };
    let t0 = Instant::now();
    let r = run_cb(&store, &cfg)?;
    println!("可转债低价轮动回测用时 {:.2}s", t0.elapsed().as_secs_f64());
    let m = &r.metrics;
    let cmp = compare_bench(&r.dates, &r.equity, &r.bench);
    println!("========== 可转债低价轮动 ==========");
    println!(
        "策略: cb top={} 调仓间隔={}日 价格区间=[{:.0}, {:.0}] 区间: {} ~ {}",
        cfg.top_n,
        cfg.rebalance,
        cfg.min_price,
        cfg.max_price,
        format_date(start),
        format_date(end)
    );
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
    println!("成交笔数: {}  总费用: {:.4}", r.trades, r.fee_paid);
    println!(
        "基准(000300.SH): 总收益 {:.2}%  年化 {:.2}%",
        cmp.bench_total * 100.0,
        cmp.bench_cagr * 100.0
    );
    println!(
        "超额: 总 {:.2}%  年化 {:.2}%  Beta {:.2}  Alpha(年化) {:.2}%",
        cmp.excess_total * 100.0,
        cmp.excess_cagr * 100.0,
        cmp.beta,
        cmp.alpha * 100.0
    );
    if !r.yearly.is_empty() {
        let rows: Vec<String> = r
            .yearly
            .iter()
            .map(|(y, sr, br)| format!("{y}: 策略 {:.1}% / 基准 {:.1}%", sr * 100.0, br * 100.0))
            .collect();
        println!("分年度: {}", rows.join(" | "));
    }
    println!("期末持仓 {} 只:", r.final_positions.len());
    if let Some(out) = opt(args, "--out") {
        let mut s = String::new();
        s.push('{');
        s.push_str("\"ok\":true,\"strategy\":\"cb\",\"name\":\"可转债低价轮动\",");
        s.push_str(&format!(
            "\"start\":\"{}\",\"end\":\"{}\",",
            format_date(start),
            format_date(end)
        ));
        s.push_str(&format!(
            "\"params\":{{\"top\":{},\"rebalance\":{},\"min_price\":{},\"max_price\":{},\"fee\":{},\"slip\":{}}},",
            cfg.top_n,
            cfg.rebalance,
            num(cfg.min_price),
            num(cfg.max_price),
            num(cfg.fee),
            num(cfg.slip)
        ));
        s.push_str(&format!("\"metrics\":{},", metrics_json(m)));
        s.push_str(&format!(
            "\"benchmark\":{{\"code\":\"{}\",\"total_return\":{},\"cagr\":{}}},\"excess_total\":{},\"excess_cagr\":{},\"beta\":{},\"alpha\":{},",
            DEFAULT_INDEX,
            num(cmp.bench_total),
            num(cmp.bench_cagr),
            num(cmp.excess_total),
            num(cmp.excess_cagr),
            num(cmp.beta),
            num(cmp.alpha)
        ));
        s.push_str(&format!("\"yearly_returns\":{},", yearly_json(&r.yearly)));
        s.push_str(&curve_json(&r.dates, &r.equity, &r.bench));
        s.push(',');
        s.push_str("\"final_positions\":[");
        for (i, (code, q, px)) in r.final_positions.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(
                "{{\"code\":\"{}\",\"qty\":{},\"last\":{}}}",
                json_escape(code),
                num(*q),
                num(*px)
            ));
        }
        s.push_str("]}");
        fs::write(&out, s)?;
        println!("已写出 {out}");
    }
    Ok(())
}

fn cmd_walkforward(args: &[String]) -> Result<()> {
    use qengine::walkforward::{
        advance_with, build_grid, ledger_changed, ledger_dir_for, ledger_to_json,
        load_latest_ledger, save_new_version, DataVersion, WfConfig,
    };
    use qengine::selflearn::WeightPolicy;

    let root = data_root(args)?;
    let train_years = opt_usize(args, "--train-years", 3)?.max(1) as i32;
    let test_years = opt_usize(args, "--test-years", 1)?.max(1) as i32;
    let step_years = opt_usize(args, "--step-years", 1)?.max(1) as i32;
    let start_year = opt_usize(args, "--start-year", 2014)? as i32;
    let top = opt_usize(args, "--top", 10)?.max(1);
    let compact = opt_or(args, "--compact", "false") != "false";
    let d = FeeConfig::default();
    let cfg = WfConfig {
        train_years,
        test_years,
        step_years,
        start_year,
        grid: build_grid(top, compact),
        board: opt_or(args, "--board", "main"),
        min_amount: opt_f64(args, "--min-amount", 50_000_000.0)?,
        min_list_days: opt_usize(args, "--min-list-days", 120)? as i32,
        exclude_st: opt_or(args, "--exclude-st", "true") != "false",
        commission_rate: opt_f64(args, "--commission", d.commission_rate)?,
        stamp_duty_rate: opt_f64(args, "--stamp", d.stamp_duty_rate)?,
        transfer_fee_rate: opt_f64(args, "--transfer", d.transfer_fee_rate)?,
        slippage_bps: opt_f64(args, "--slippage-bps", d.slippage_bps)?,
        pool_id: opt_or(args, "--pool-id", "walkforward"),
        pool_name: opt_or(args, "--pool-name", "滚动验证·预测账本"),
        initial_capital: opt_f64(args, "--initial-capital", 1_000_000.0)?,
        include_ext: opt_or(args, "--include-ext", "true") != "false",
        policy: {
            let s = opt_or(args, "--policy", "equal");
            WeightPolicy::parse(&s)
                .ok_or_else(|| {
                    anyhow!(
                        "未知 --policy: {s}（可用: equal | ewma-excess | ewma-ic；也接受 ewma_excess | ewma_ic）"
                    )
                })?
        },
    };

    let store = Store::new(root.clone());
    let end = latest_date(&store).unwrap_or_else(|| parse_date("2026-12-24").unwrap());
    let train_start_year = start_year - train_years;
    let train_start = parse_date(&format!("{:04}-01-01", train_start_year))
        .ok_or_else(|| anyhow!("起始年份非法"))?;
    // 预热 400 个自然日，保证训练期首日就有 lookback / 均额 / 因子历史
    let load_start = train_start - 400;
    let t0 = Instant::now();
    // 引擎数据只从快照 / DuckDB 库载入（不回落慢速 Parquet 直读）
    let md = MarketData::load_snapshot_or_db(&store, load_start, end, &[DEFAULT_INDEX.to_string()])
        .map_err(|e| anyhow!("从快照/DuckDB 库载入行情失败（不回退 Parquet）: {e:#}"))?;
    println!(
        "载入 {} 只标的、{} 个交易日（{} ~ {}），用时 {:.2}s",
        md.symbols.len(),
        md.day_symbols.len(),
        format_date(load_start),
        format_date(end),
        t0.elapsed().as_secs_f64()
    );
    let dv = DataVersion {
        data_dir: root.display().to_string(),
        last_date: format_date(end),
        n_days: md.day_symbols.len(),
        n_symbols: md.symbols.len(),
    };

    let ledger_dir = match opt(args, "--ledger-dir") {
        Some(p) => PathBuf::from(p),
        None => ledger_dir_for(&cfg.pool_id),
    };
    let fresh = opt_or(args, "--fresh", "false") != "false";
    let existing = if fresh {
        None
    } else {
        load_latest_ledger(&ledger_dir).map(|(_, l)| l)
    };
    println!(
        "候选参数 {} 组；训练 {} 年 / 测试 {} 年 / 步长 {} 年，起始年 {}；账本目录 {}",
        cfg.grid.len(),
        train_years,
        test_years,
        step_years,
        start_year,
        ledger_dir.display()
    );
    let t1 = Instant::now();
    let mut ledger = advance_with(&md, &cfg, existing.clone(), &dv, Some(&store), |msg| {
        println!("  · {msg}")
    });
    println!("推进用时 {:.2}s", t1.elapsed().as_secs_f64());

    let changed = match &existing {
        Some(old) => ledger_changed(old, &ledger),
        None => true,
    };
    if changed {
        let path = save_new_version(&ledger_dir, &mut ledger)?;
        println!(
            "账本新版本: {} (v{}, parent={:?})",
            path.display(),
            ledger.version,
            ledger.parent_version
        );
    } else {
        println!(
            "数据未推进：账本保持 v{} 不变（{}），历史预测/评分未被改写",
            ledger.version,
            ledger_dir.display()
        );
    }
    let out = opt_or(args, "--out", "walkforward.json");
    fs::write(&out, ledger_to_json(&ledger)?)?;
    println!("已写出 {out}");

    let s = &ledger.summary;
    println!("========== 滚动样本外验证（walk-forward） ==========");
    println!(
        "折数 {}  预测 {} 条（已结算 {} / 待验证 {}）  样本外区间: {} ~ {}",
        s.n_folds,
        s.n_predictions,
        s.n_settled,
        s.n_pending,
        s.oos_start.clone().unwrap_or_default(),
        s.oos_end.clone().unwrap_or_default()
    );
    println!(
        "OOS 总收益 {:.2}%  年化 {:.2}%  Sharpe {:.2}  最大回撤 {:.2}%  Calmar {:.2}",
        s.total_return * 100.0,
        s.cagr * 100.0,
        s.sharpe,
        s.max_drawdown * 100.0,
        s.calmar
    );
    println!(
        "基准(沪深300) 总收益 {:.2}%  年化 {:.2}%  超额 总 {:.2}% / 年化 {:.2}%",
        s.bench_total_return * 100.0,
        s.bench_cagr * 100.0,
        s.excess_total * 100.0,
        s.excess_cagr * 100.0
    );
    println!(
        "平均命中率 {:.1}%  平均IC {}  胜基准比例 {:.1}%",
        s.avg_hit_rate * 100.0,
        s.avg_ic
            .map(|x| format!("{:.3}", x))
            .unwrap_or_else(|| "-".into()),
        s.beat_rate * 100.0
    );
    println!("逐折:");
    for f in &s.fold_stats {
        println!(
            "  折{} 训练 {}~{} 选 {} | 测试 {}~{} 预测{}/结算{} 收益 {:.2}% 超额 {:.2}% Sharpe {:.2} 回撤 {:.2}% 命中率 {:.1}% IC {} {}",
            f.fold_id,
            f.train_start,
            f.train_end,
            f.selected.label(),
            f.test_start,
            f.test_end,
            f.n_predictions,
            f.n_settled,
            f.total_return * 100.0,
            f.excess * 100.0,
            f.sharpe,
            f.max_drawdown * 100.0,
            f.hit_rate * 100.0,
            f.ic.map(|x| format!("{:.3}", x)).unwrap_or_else(|| "-".into()),
            if f.beat_bench { "胜基准" } else { "跑输基准" }
        );
    }
    if !s.yearly.is_empty() {
        println!("逐年度:");
        for y in &s.yearly {
            println!(
                "  {} 策略 {:.2}% 基准 {:.2}% 超额 {:.2}% 命中率 {:.1}% IC {} (n={})",
                y.year,
                y.ret * 100.0,
                y.bench_ret * 100.0,
                y.excess * 100.0,
                y.hit_rate * 100.0,
                y.ic.map(|x| format!("{:.3}", x)).unwrap_or_else(|| "-".into()),
                y.n
            );
        }
    }
    println!("参数演化:");
    for e in &s.param_evolution {
        let prev = e
            .prev_selected
            .as_ref()
            .map(|c| c.label())
            .unwrap_or_else(|| "-".into());
        println!(
            "  折{} 上折 {} → 本折 {} | 上折参数本折测试期 {} vs 本折参数 {}（{}）",
            e.fold_id,
            prev,
            e.selected.label(),
            e.prev_test_return
                .map(|x| format!("{:.2}%", x * 100.0))
                .unwrap_or_else(|| "-".into()),
            e.cur_test_return
                .map(|x| format!("{:.2}%", x * 100.0))
                .unwrap_or_else(|| "-".into()),
            match e.switch_improved {
                Some(true) => "改进有效",
                Some(false) => "改进未提升",
                None => "无法比较",
            }
        );
    }
    // ---- 自学习闭环（t23）：权重快照 / 学习组合 / 逐臂表现 ----
    let ls = &ledger.learn_summary;
    println!("========== 自学习闭环（policy = {}） ==========", ledger.policy.label());
    if ls.n_arms == 0 {
        println!("  无自学习臂");
    } else {
        println!(
            "臂 {} 个  臂预测 {} 条（已结算 {} / 待验证 {}）  学习组合预测 {} 条（已结算 {} / 待验证 {}）  权重快照 {} 次  区间 {} ~ {}",
            ls.n_arms,
            ls.n_predictions,
            ls.n_settled,
            ls.n_pending,
            ls.n_composite,
            ls.n_composite_settled,
            ls.n_composite_pending,
            ls.n_weight_updates,
            ls.oos_start.clone().unwrap_or_default(),
            ls.oos_end.clone().unwrap_or_default()
        );
        println!(
            "口径：学习组合 = 10 个核心股票臂横截面 z 按当期权重合成 → top20（10 日调仓，T+1 开盘成交）；等权基线 = 同一合成口径各核心臂等权；权重只用卖出日 ≤ 信号日的已结算预测（lag2）。"
        );
        println!(
            "学习组合 总收益 {:.2}%  年化 {:.2}%  Sharpe {:.2}  回撤 {:.2}%  Calmar {:.2}",
            ls.total_return * 100.0,
            ls.cagr * 100.0,
            ls.sharpe,
            ls.max_drawdown * 100.0,
            ls.calmar
        );
        println!(
            "等权基线 总收益 {:.2}%  年化 {:.2}%  Sharpe {:.2}  回撤 {:.2}%  |  基准(沪深300) 总收益 {:.2}%  超额 {:.2}%",
            ls.equal_total_return * 100.0,
            ls.equal_cagr * 100.0,
            ls.equal_sharpe,
            ls.equal_max_drawdown * 100.0,
            ls.bench_total_return * 100.0,
            ls.excess_total * 100.0
        );
        println!(
            "平均命中率 {:.1}%  平均IC {}  胜基准比例 {:.1}%  最近权重快照 {}",
            ls.avg_hit_rate * 100.0,
            ls.avg_ic
                .map(|x| format!("{:.3}", x))
                .unwrap_or_else(|| "-".into()),
            ls.beat_rate * 100.0,
            ls.latest_weights_as_of
        );
        println!("逐臂:");
        for a in &ls.arm_stats {
            println!(
                "  {:<22} 预测{} 结算{} 收益 {:>8.2}% 超额 {:>7.2}% Sharpe {:>6.2} 命中率 {:>5.1}% IC {} 权重 {}",
                a.arm_id,
                a.n_predictions,
                a.n_settled,
                a.total_return * 100.0,
                a.avg_excess * 100.0,
                a.sharpe,
                a.avg_hit_rate * 100.0,
                a.avg_ic
                    .map(|x| format!("{:.3}", x))
                    .unwrap_or_else(|| "-".into()),
                a.weight
                    .map(|w| format!("{:.3}", w))
                    .unwrap_or_else(|| "-".into())
            );
        }
        if !ls.fold_stats.is_empty() {
            println!("逐折（学习组合）:");
            for f in &ls.fold_stats {
                println!(
                    "  折{} {}~{} 收益 {:>8.2}% 超额 {:>7.2}% 等权 {:>8.2}% Sharpe {:>6.2} 回撤 {:>6.2}% 命中率 {:>5.1}% IC {} 结算{} {}",
                    f.fold_id,
                    f.test_start,
                    f.test_end,
                    f.total_return * 100.0,
                    f.excess * 100.0,
                    f.equal_return * 100.0,
                    f.sharpe,
                    f.max_drawdown * 100.0,
                    f.hit_rate * 100.0,
                    f.ic.map(|x| format!("{:.3}", x)).unwrap_or_else(|| "-".into()),
                    f.n_settled,
                    if f.beat_bench { "胜基准" } else { "跑输基准" }
                );
            }
        }
        if !ls.yearly.is_empty() {
            println!("逐年度（学习组合）:");
            for y in &ls.yearly {
                println!(
                    "  {} 学习 {:>8.2}% 等权 {:>8.2}% 基准 {:>8.2}% 超额 {:>7.2}% 命中率 {:>5.1}% IC {} (n={})",
                    y.year,
                    y.ret * 100.0,
                    y.equal_ret * 100.0,
                    y.bench_ret * 100.0,
                    y.excess * 100.0,
                    y.hit_rate * 100.0,
                    y.ic.map(|x| format!("{:.3}", x)).unwrap_or_else(|| "-".into()),
                    y.n
                );
            }
        }
    }
    Ok(())
}
