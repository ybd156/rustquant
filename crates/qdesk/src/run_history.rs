//! 运行记录（回测 / 选股）的持久化：跨会话历史与最近一次回测结果快照。
//!
//! - `.cache/run_history.json`：最近 [`MAX_HISTORY`] 条运行记录（最新在前）。每条含时间
//!   （精确到秒）、类型、策略 / 参数快照、耗时、关键指标、状态，以及运行记录卡片展开
//!   所需的净值曲线（降采样）、最近往返交易 / 成交 / 选股结果；
//! - `.cache/last_backtest.json`：最近一次回测的完整结果快照（不含个股 K 线，避免文件过大）。
//!   启动时若当前回测参数与快照一致，直接恢复报告页展示，无需重新计算。
//!
//! 缓存目录优先 `qcore::workspace_root()/.cache`，可用 `RUSTQUANT_CACHE_DIR` 覆盖（测试用）。
//! 任何读写失败都只降级为「本次会话内存记录」，绝不影响回测 / 选股主流程。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use qcore::{format_date, Date, Metrics};
use serde_json::{json, Value};

use crate::analysis::{Analytics, RoundTrip, SymbolChart};
use crate::params::{BtOutcome, BtParams, ScreenOutcome, ScreenParams, ScreenRow, TradeRow};
use crate::HistEntry;

pub const HISTORY_FILE: &str = "run_history.json";
pub const LAST_BACKTEST_FILE: &str = "last_backtest.json";
pub const HISTORY_VERSION: u32 = 1;
/// 运行记录最多保留条数（与界面原有的 40 条上限一致）。
pub const MAX_HISTORY: usize = 40;
/// 历史记录里保存的净值曲线点数上限（降采样，仅用于卡片展开的小图）。
const NAV_POINTS: usize = 240;
/// 历史记录里保存的最近往返交易条数上限。
const ROUND_TRIPS_SAVED: usize = 20;
/// 历史记录里保存的最近成交条数上限。
const TRADES_SAVED: usize = 30;
/// 历史记录里保存的选股结果行数上限。
const SCREEN_ROWS_SAVED: usize = 30;

// ==================== 启动自动动作 ====================

/// 启动时的自动动作（仅 `--autorun` 或 `--screenshot` 生效；普通双击启动恒为 [`StartupAuto::None`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupAuto {
    None,
    Bt,
    Screen,
    WalkForward,
    Ths,
    Wq,
    Board,
    Review,
}

/// 根据启动参数决定是否自动执行任务。**普通启动（`autorun == false`，即双击 / 无 `--autorun` /
/// 无 `--screenshot`）任何页签都不会自动回测或自动选股**；`--autorun` 与截屏模式保留原有行为。
pub fn startup_auto(tab: usize, autorun: bool) -> StartupAuto {
    if !autorun {
        return StartupAuto::None;
    }
    match tab {
        1 => StartupAuto::Screen,
        4 => StartupAuto::Bt,
        5 => StartupAuto::WalkForward,
        6 => StartupAuto::Ths,
        7 => StartupAuto::Wq,
        14 => StartupAuto::Board,
        18 => StartupAuto::Review,
        // 8 实时页由 rt.auto_start 控制；10 虚拟资金池 / 2,3,9,12,13,15,16,17 不自动跑任务
        8 | 10 | 2 | 3 | 9 | 12 | 13 | 15 | 16 | 17 => StartupAuto::None,
        // 默认（含 0 回测工作台、4 之外的未知页签）沿用旧行为：自动回测
        _ => StartupAuto::Bt,
    }
}

// ==================== 时间与缓存目录 ====================

/// 把 Unix 秒格式化为东八区 `YYYY-MM-DD HH:MM:SS`（与 `theme::clock` 的时区口径一致）。
pub fn format_local_datetime(unix_secs: u64) -> String {
    let local = (unix_secs as i64) + 8 * 3600;
    let days = local.div_euclid(86400) as Date;
    let rem = local.rem_euclid(86400);
    let (h, m, s) = (rem / 3600, (rem / 60) % 60, rem % 60);
    format!("{} {:02}:{:02}:{:02}", format_date(days), h, m, s)
}

/// 当前东八区时间：`(Date, "YYYY-MM-DD HH:MM:SS")`。
pub fn now_local_datetime() -> (Date, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let local = (secs as i64) + 8 * 3600;
    (local.div_euclid(86400) as Date, format_local_datetime(secs))
}

/// 运行记录缓存目录：`RUSTQUANT_CACHE_DIR` → `qcore::workspace_root()/.cache` → `<数据根>/.cache`。
pub fn cache_dir(root: &str) -> PathBuf {
    if let Some(d) = std::env::var_os("RUSTQUANT_CACHE_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Some(ws) = qcore::workspace_root() {
        return ws.join(".cache");
    }
    Path::new(root).join(".cache")
}

// ==================== 持久化数据结构 ====================

/// 回测关键指标摘要（历史卡片展示用；完整结果见 `.cache/last_backtest.json`）。
#[derive(Clone, Debug, Default)]
pub struct SavedSummary {
    pub total_return: f64,
    pub cagr: f64,
    pub max_drawdown: f64,
    pub sharpe: f64,
    pub win_rate: f64,
    pub bench_total: f64,
    pub excess: f64,
    pub n_symbols: usize,
    pub n_days: usize,
    pub n_trades: usize,
    pub n_round_trips: usize,
    pub turnover: f64,
    pub total_fees: f64,
    pub final_equity: f64,
    pub start: Date,
    pub end: Date,
    pub initial_cash: f64,
}

#[derive(Clone, Debug)]
pub struct SavedRoundTrip {
    pub symbol: String,
    pub buy_date: Date,
    pub sell_date: Date,
    pub qty: i64,
    pub buy_price: f64,
    pub sell_price: f64,
    pub pnl: f64,
    pub ret: f64,
    pub hold_days: usize,
}

#[derive(Clone, Debug)]
pub struct SavedTrade {
    pub date: Date,
    pub symbol: String,
    pub buy: bool,
    pub qty: i64,
    pub price: f64,
    pub amount: f64,
}

#[derive(Clone, Debug)]
pub struct SavedScreenRow {
    pub rank: usize,
    pub symbol: String,
    pub weight: f64,
    pub close: f64,
    pub amount: f64,
    pub ret: f64,
}

/// 一条运行记录的可持久化内容（`HistEntry` 去掉内存里的 `Arc<BtOutcome>` 后剩下的部分）。
#[derive(Clone, Debug, Default)]
pub struct SavedRun {
    /// "ok"（预留失败态扩展）。
    pub status: String,
    /// 回测摘要（选股为 None）。
    pub summary: Option<SavedSummary>,
    /// 净值曲线（降采样）：日期、归一化净值（起点 1.0）、对齐基准净值（NaN 缺失）。
    pub nav_dates: Vec<Date>,
    pub nav: Vec<f64>,
    pub nav_bench: Vec<f64>,
    /// 最近往返交易（按时间正序）。
    pub round_trips: Vec<SavedRoundTrip>,
    /// 最近成交（按时间正序）。
    pub trades: Vec<SavedTrade>,
    /// 选股结果（前 N 行）。
    pub rows: Vec<SavedScreenRow>,
    /// 运行时的最新交易日（数据版本）。
    pub data_version: String,
}

/// 落盘的一条运行记录。
#[derive(Clone, Debug)]
pub struct PersistedRun {
    pub id: u32,
    pub kind: u8,
    pub label: String,
    pub detail: String,
    pub metric: String,
    pub short: String,
    /// `YYYY-MM-DD HH:MM:SS`（东八区）。
    pub time: String,
    pub secs: f64,
    pub status: String,
    pub bt: Option<BtParams>,
    pub sc: Option<ScreenParams>,
    pub saved: SavedRun,
}

// ==================== 从运行结果构造 SavedRun ====================

/// 从回测结果提取持久化内容：摘要 + 降采样净值曲线 + 最近往返交易 / 成交。
pub fn saved_from_bt(o: &BtOutcome, data_version: &str) -> SavedRun {
    let base = o.equity.first().copied().filter(|v| *v > 0.0).unwrap_or(1.0);
    let n = o.dates.len();
    let mut nav_dates = Vec::new();
    let mut nav = Vec::new();
    let mut nav_bench = Vec::new();
    if n > 0 {
        let step = if n > NAV_POINTS { n.div_ceil(NAV_POINTS) } else { 1 };
        let mut idx = 0;
        while idx < n {
            nav_dates.push(o.dates[idx]);
            nav.push(o.equity[idx] / base);
            nav_bench.push(o.analytics.bench_nav.get(idx).copied().unwrap_or(f64::NAN));
            idx += step;
        }
        if nav_dates.last().copied() != Some(o.dates[n - 1]) {
            nav_dates.push(o.dates[n - 1]);
            nav.push(o.equity[n - 1] / base);
            nav_bench.push(o.analytics.bench_nav.get(n - 1).copied().unwrap_or(f64::NAN));
        }
    }
    let rt_start = o.analytics.round_trips.len().saturating_sub(ROUND_TRIPS_SAVED);
    let round_trips: Vec<SavedRoundTrip> = o.analytics.round_trips[rt_start..]
        .iter()
        .map(|t| SavedRoundTrip {
            symbol: t.symbol.clone(),
            buy_date: t.buy_date,
            sell_date: t.sell_date,
            qty: t.qty,
            buy_price: t.buy_price,
            sell_price: t.sell_price,
            pnl: t.pnl,
            ret: t.ret,
            hold_days: t.hold_days,
        })
        .collect();
    let tr_start = o.trades.len().saturating_sub(TRADES_SAVED);
    let trades: Vec<SavedTrade> = o.trades[tr_start..]
        .iter()
        .map(|t| SavedTrade {
            date: t.date,
            symbol: t.symbol.clone(),
            buy: t.buy,
            qty: t.qty,
            price: t.price,
            amount: t.amount,
        })
        .collect();
    let summary = SavedSummary {
        total_return: o.metrics.total_return,
        cagr: o.metrics.cagr,
        max_drawdown: o.metrics.max_drawdown,
        sharpe: o.metrics.sharpe,
        win_rate: o.analytics.win_rate,
        bench_total: o.analytics.bench_total,
        excess: o.analytics.excess,
        n_symbols: o.n_symbols,
        n_days: o.n_days,
        n_trades: o.metrics.n_trades,
        n_round_trips: o.analytics.n_round_trips,
        turnover: o.metrics.turnover,
        total_fees: o.metrics.total_fees,
        final_equity: o.metrics.final_equity,
        start: o.start,
        end: o.end,
        initial_cash: o.initial_cash,
    };
    SavedRun {
        status: "ok".into(),
        summary: Some(summary),
        nav_dates,
        nav,
        nav_bench,
        round_trips,
        trades,
        rows: Vec::new(),
        data_version: data_version.to_string(),
    }
}

/// 从选股结果提取持久化内容：前 N 行入选名单（无净值曲线）。
pub fn saved_from_screen(o: &ScreenOutcome, data_version: &str) -> SavedRun {
    let rows: Vec<SavedScreenRow> = o
        .rows
        .iter()
        .take(SCREEN_ROWS_SAVED)
        .map(|r| SavedScreenRow {
            rank: r.rank,
            symbol: r.symbol.clone(),
            weight: r.weight,
            close: r.close,
            amount: r.amount,
            ret: r.ret,
        })
        .collect();
    SavedRun {
        status: "ok".into(),
        summary: None,
        nav_dates: Vec::new(),
        nav: Vec::new(),
        nav_bench: Vec::new(),
        round_trips: Vec::new(),
        trades: Vec::new(),
        rows,
        data_version: data_version.to_string(),
    }
}

// ==================== 参数快照 JSON ====================

fn u(v: &Value, k: &str) -> usize {
    v.get(k).and_then(|x| x.as_u64()).unwrap_or(0) as usize
}
fn i64v(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(|x| x.as_i64()).unwrap_or(0)
}
fn i32v(v: &Value, k: &str) -> Date {
    i64v(v, k) as Date
}
/// 可能为 NaN 的浮点：JSON null / 缺失 → NaN。
fn f_nan(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(|x| x.as_f64()).unwrap_or(f64::NAN)
}
fn f0(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0)
}
fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
}
fn b(v: &Value, k: &str) -> bool {
    v.get(k).and_then(|x| x.as_bool()).unwrap_or(false)
}
fn str_vec(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}
fn i32_vec(v: Option<&Value>) -> Vec<Date> {
    v.and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|e| e.as_i64()).map(|e| e as Date).collect())
        .unwrap_or_default()
}
/// 有限浮点数组（缺失 / null → 0.0）。
fn f64_vec(v: Option<&Value>) -> Vec<f64> {
    v.and_then(|x| x.as_array())
        .map(|a| a.iter().map(|e| e.as_f64().unwrap_or(0.0)).collect())
        .unwrap_or_default()
}
/// 可含 NaN 的浮点数组（JSON null → NaN）。
fn f64_vec_nan(v: Option<&Value>) -> Vec<f64> {
    v.and_then(|x| x.as_array())
        .map(|a| a.iter().map(|e| e.as_f64().unwrap_or(f64::NAN)).collect())
        .unwrap_or_default()
}

pub fn bt_params_to_json(p: &BtParams) -> Value {
    json!({
        "strategy": p.strategy,
        "lookback": p.lookback,
        "top": p.top,
        "rebalance": p.rebalance,
        "start": p.start,
        "end": p.end,
        "cash_text": p.cash_text,
        "commission_wan": p.commission_wan,
        "commission_min": p.commission_min,
        "stamp_qian": p.stamp_qian,
        "slippage_bps": p.slippage_bps,
        "min_amount_wan": p.min_amount_wan,
        "board_all": p.board_all,
        "filter": p.filter,
        "pool": p.pool,
        "pool_codes": p.pool_codes,
    })
}

pub fn bt_params_from_json(v: &Value) -> Option<BtParams> {
    v.as_object()?;
    Some(BtParams {
        strategy: u(v, "strategy"),
        lookback: u(v, "lookback").max(1),
        top: u(v, "top").max(1),
        rebalance: u(v, "rebalance").max(1),
        start: s(v, "start"),
        end: s(v, "end"),
        cash_text: s(v, "cash_text"),
        commission_wan: f0(v, "commission_wan"),
        commission_min: f0(v, "commission_min"),
        stamp_qian: f0(v, "stamp_qian"),
        slippage_bps: f0(v, "slippage_bps"),
        min_amount_wan: f0(v, "min_amount_wan"),
        board_all: b(v, "board_all"),
        filter: u(v, "filter"),
        pool: s(v, "pool"),
        pool_codes: str_vec(v, "pool_codes"),
    })
}

pub fn screen_params_to_json(p: &ScreenParams) -> Value {
    json!({
        "strategy": p.strategy,
        "lookback": p.lookback,
        "top": p.top,
        "date": p.date,
        "board_all": p.board_all,
        "min_amount_wan": p.min_amount_wan,
        "pool": p.pool,
        "pool_codes": p.pool_codes,
    })
}

pub fn screen_params_from_json(v: &Value) -> Option<ScreenParams> {
    v.as_object()?;
    Some(ScreenParams {
        strategy: u(v, "strategy"),
        lookback: u(v, "lookback").max(1),
        top: u(v, "top").max(1),
        date: s(v, "date"),
        board_all: b(v, "board_all"),
        min_amount_wan: f0(v, "min_amount_wan"),
        pool: s(v, "pool"),
        pool_codes: str_vec(v, "pool_codes"),
    })
}

// ==================== SavedRun / PersistedRun JSON ====================

fn summary_to_json(m: &SavedSummary) -> Value {
    json!({
        "total_return": m.total_return,
        "cagr": m.cagr,
        "max_drawdown": m.max_drawdown,
        "sharpe": m.sharpe,
        "win_rate": m.win_rate,
        "bench_total": m.bench_total,
        "excess": m.excess,
        "n_symbols": m.n_symbols,
        "n_days": m.n_days,
        "n_trades": m.n_trades,
        "n_round_trips": m.n_round_trips,
        "turnover": m.turnover,
        "total_fees": m.total_fees,
        "final_equity": m.final_equity,
        "start": m.start,
        "end": m.end,
        "initial_cash": m.initial_cash,
    })
}

fn summary_from_json(v: &Value) -> Option<SavedSummary> {
    v.as_object()?;
    Some(SavedSummary {
        total_return: f_nan(v, "total_return"),
        cagr: f_nan(v, "cagr"),
        max_drawdown: f_nan(v, "max_drawdown"),
        sharpe: f_nan(v, "sharpe"),
        win_rate: f_nan(v, "win_rate"),
        bench_total: f_nan(v, "bench_total"),
        excess: f_nan(v, "excess"),
        n_symbols: u(v, "n_symbols"),
        n_days: u(v, "n_days"),
        n_trades: u(v, "n_trades"),
        n_round_trips: u(v, "n_round_trips"),
        turnover: f_nan(v, "turnover"),
        total_fees: f_nan(v, "total_fees"),
        final_equity: f_nan(v, "final_equity"),
        start: i32v(v, "start"),
        end: i32v(v, "end"),
        initial_cash: f_nan(v, "initial_cash"),
    })
}

fn saved_to_json(x: &SavedRun) -> Value {
    let round_trips: Vec<Value> = x
        .round_trips
        .iter()
        .map(|t| {
            json!({
                "symbol": t.symbol, "buy_date": t.buy_date, "sell_date": t.sell_date,
                "qty": t.qty, "buy_price": t.buy_price, "sell_price": t.sell_price,
                "pnl": t.pnl, "ret": t.ret, "hold_days": t.hold_days,
            })
        })
        .collect();
    let trades: Vec<Value> = x
        .trades
        .iter()
        .map(|t| {
            json!({
                "date": t.date, "symbol": t.symbol, "buy": t.buy,
                "qty": t.qty, "price": t.price, "amount": t.amount,
            })
        })
        .collect();
    let rows: Vec<Value> = x
        .rows
        .iter()
        .map(|r| {
            json!({
                "rank": r.rank, "symbol": r.symbol, "weight": r.weight,
                "close": r.close, "amount": r.amount, "ret": r.ret,
            })
        })
        .collect();
    json!({
        "status": x.status,
        "summary": x.summary.as_ref().map(summary_to_json),
        "nav_dates": x.nav_dates,
        "nav": x.nav,
        "nav_bench": x.nav_bench,
        "round_trips": round_trips,
        "trades": trades,
        "rows": rows,
        "data_version": x.data_version,
    })
}

fn saved_from_json(v: &Value) -> SavedRun {
    let arr = |k: &str| v.get(k).and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let round_trips = arr("round_trips")
        .iter()
        .map(|t| SavedRoundTrip {
            symbol: s(t, "symbol"),
            buy_date: i32v(t, "buy_date"),
            sell_date: i32v(t, "sell_date"),
            qty: i64v(t, "qty"),
            buy_price: f0(t, "buy_price"),
            sell_price: f0(t, "sell_price"),
            pnl: f0(t, "pnl"),
            ret: f0(t, "ret"),
            hold_days: u(t, "hold_days"),
        })
        .collect();
    let trades = arr("trades")
        .iter()
        .map(|t| SavedTrade {
            date: i32v(t, "date"),
            symbol: s(t, "symbol"),
            buy: b(t, "buy"),
            qty: i64v(t, "qty"),
            price: f0(t, "price"),
            amount: f0(t, "amount"),
        })
        .collect();
    let rows = arr("rows")
        .iter()
        .map(|r| SavedScreenRow {
            rank: u(r, "rank"),
            symbol: s(r, "symbol"),
            weight: f0(r, "weight"),
            close: f0(r, "close"),
            amount: f0(r, "amount"),
            ret: f0(r, "ret"),
        })
        .collect();
    SavedRun {
        status: {
            let st = s(v, "status");
            if st.is_empty() { "ok".into() } else { st }
        },
        summary: v.get("summary").and_then(summary_from_json),
        nav_dates: i32_vec(v.get("nav_dates")),
        nav: f64_vec_nan(v.get("nav")),
        nav_bench: f64_vec_nan(v.get("nav_bench")),
        round_trips,
        trades,
        rows,
        data_version: s(v, "data_version"),
    }
}

fn persisted_to_json(p: &PersistedRun) -> Value {
    json!({
        "id": p.id,
        "kind": p.kind,
        "label": p.label,
        "detail": p.detail,
        "metric": p.metric,
        "short": p.short,
        "time": p.time,
        "secs": p.secs,
        "status": p.status,
        "bt": p.bt.as_ref().map(bt_params_to_json),
        "sc": p.sc.as_ref().map(screen_params_to_json),
        "saved": saved_to_json(&p.saved),
    })
}

fn persisted_from_json(v: &Value) -> Option<PersistedRun> {
    v.as_object()?;
    let saved = v.get("saved").map(saved_from_json).unwrap_or_default();
    let status = {
        let st = s(v, "status");
        if st.is_empty() { saved.status.clone() } else { st }
    };
    Some(PersistedRun {
        id: v.get("id").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        kind: v.get("kind").and_then(|x| x.as_u64()).unwrap_or(0) as u8,
        label: s(v, "label"),
        detail: s(v, "detail"),
        metric: s(v, "metric"),
        short: s(v, "short"),
        time: s(v, "time"),
        secs: f0(v, "secs"),
        status,
        bt: v.get("bt").and_then(bt_params_from_json),
        sc: v.get("sc").and_then(screen_params_from_json),
        saved,
    })
}

/// `HistEntry`（内存表示）→ 落盘记录。内存里有完整 `BtOutcome` 时优先用它现算 `SavedRun`。
pub fn to_persisted(h: &HistEntry) -> PersistedRun {
    let saved = match (&h.saved, &h.out) {
        (Some(s), _) => s.clone(),
        (None, Some(o)) => saved_from_bt(o, ""),
        (None, None) => SavedRun {
            status: "ok".into(),
            ..Default::default()
        },
    };
    let status = if saved.status.is_empty() {
        "ok".to_string()
    } else {
        saved.status.clone()
    };
    PersistedRun {
        id: h.id,
        kind: h.kind,
        label: h.label.clone(),
        detail: h.detail.clone(),
        metric: h.metric.clone(),
        short: h.short.clone(),
        time: h.time.clone(),
        secs: h.secs,
        status,
        bt: h.bt.clone(),
        sc: h.sc.clone(),
        saved,
    }
}

/// 落盘记录 → `HistEntry`（`out` 为 None，展开卡片改用 `saved` 里的摘要 / 净值 / 交易渲染）。
pub fn to_hist_entry(p: PersistedRun) -> HistEntry {
    HistEntry {
        id: p.id,
        kind: p.kind,
        label: p.label,
        detail: p.detail,
        metric: p.metric,
        short: p.short,
        time: p.time,
        secs: p.secs,
        out: None,
        bt: p.bt,
        sc: p.sc,
        saved: Some(p.saved),
    }
}

// ==================== 文件读写 ====================

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("创建目录失败 {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(|e| format!("写入失败 {}: {e}", tmp.display()))?;
    if fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    // Windows 上 rename 不能覆盖已存在文件：先删旧文件再改名。
    let _ = fs::remove_file(path);
    fs::rename(&tmp, path).map_err(|e| format!("替换失败 {}: {e}", path.display()))
}

/// 读取 `.cache/run_history.json`；文件不存在 / 损坏时返回空列表（不影响启动）。
pub fn load_history(dir: &Path) -> Vec<PersistedRun> {
    let path = dir.join(HISTORY_FILE);
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let mut runs: Vec<PersistedRun> = v
        .get("runs")
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(persisted_from_json).collect())
        .unwrap_or_default();
    runs.truncate(MAX_HISTORY);
    runs
}

/// 把当前内存里的运行记录（最新在前）整体写回 `.cache/run_history.json`。
pub fn save_from_entries(dir: &Path, entries: &[HistEntry]) -> Result<(), String> {
    let runs: Vec<PersistedRun> = entries.iter().take(MAX_HISTORY).map(to_persisted).collect();
    let (_, now) = now_local_datetime();
    let runs_json: Vec<Value> = runs.iter().map(persisted_to_json).collect();
    let v = json!({
        "version": HISTORY_VERSION,
        "updated_at": now,
        "runs": runs_json,
    });
    let text = serde_json::to_string_pretty(&v).map_err(|e| format!("序列化运行记录失败: {e}"))?;
    write_atomic(&dir.join(HISTORY_FILE), &text)
}

/// 清空持久化历史：写入空记录并删除最近一次回测快照。
pub fn clear_all(dir: &Path) -> Result<(), String> {
    let (_, now) = now_local_datetime();
    let v = json!({ "version": HISTORY_VERSION, "updated_at": now, "runs": [] });
    let text = serde_json::to_string_pretty(&v).map_err(|e| format!("序列化运行记录失败: {e}"))?;
    write_atomic(&dir.join(HISTORY_FILE), &text)?;
    let _ = fs::remove_file(dir.join(LAST_BACKTEST_FILE));
    Ok(())
}

// ==================== 最近一次回测结果快照 ====================

fn metrics_to_json(m: &Metrics) -> Value {
    json!({
        "start": m.start, "end": m.end, "n_days": m.n_days,
        "final_equity": m.final_equity, "total_return": m.total_return,
        "cagr": m.cagr, "ann_vol": m.ann_vol, "sharpe": m.sharpe,
        "max_drawdown": m.max_drawdown, "calmar": m.calmar,
        "total_fees": m.total_fees, "turnover": m.turnover, "n_trades": m.n_trades,
    })
}

fn metrics_from_json(v: &Value) -> Metrics {
    Metrics {
        start: i32v(v, "start"),
        end: i32v(v, "end"),
        n_days: u(v, "n_days"),
        final_equity: f_nan(v, "final_equity"),
        total_return: f_nan(v, "total_return"),
        cagr: f_nan(v, "cagr"),
        ann_vol: f_nan(v, "ann_vol"),
        sharpe: f_nan(v, "sharpe"),
        max_drawdown: f_nan(v, "max_drawdown"),
        calmar: f_nan(v, "calmar"),
        total_fees: f_nan(v, "total_fees"),
        turnover: f_nan(v, "turnover"),
        n_trades: u(v, "n_trades"),
    }
}

fn trades_to_json(trades: &[TradeRow]) -> Vec<Value> {
    trades
        .iter()
        .map(|t| {
            json!({
                "date": t.date, "symbol": t.symbol, "buy": t.buy, "qty": t.qty,
                "price": t.price, "amount": t.amount, "fee": t.fee,
            })
        })
        .collect()
}

fn trades_from_json(v: Option<&Value>) -> Vec<TradeRow> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .map(|t| TradeRow {
                    date: i32v(t, "date"),
                    symbol: s(t, "symbol"),
                    buy: b(t, "buy"),
                    qty: i64v(t, "qty"),
                    price: f0(t, "price"),
                    amount: f0(t, "amount"),
                    fee: f0(t, "fee"),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn round_trips_to_json(rts: &[RoundTrip]) -> Vec<Value> {
    rts.iter()
        .map(|t| {
            json!({
                "symbol": t.symbol, "buy_date": t.buy_date, "sell_date": t.sell_date,
                "qty": t.qty, "buy_price": t.buy_price, "sell_price": t.sell_price,
                "pnl": t.pnl, "ret": t.ret, "hold_days": t.hold_days,
            })
        })
        .collect()
}

fn round_trips_from_json(v: Option<&Value>) -> Vec<RoundTrip> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .map(|t| RoundTrip {
                    symbol: s(t, "symbol"),
                    buy_date: i32v(t, "buy_date"),
                    sell_date: i32v(t, "sell_date"),
                    qty: i64v(t, "qty"),
                    buy_price: f0(t, "buy_price"),
                    sell_price: f0(t, "sell_price"),
                    pnl: f0(t, "pnl"),
                    ret: f0(t, "ret"),
                    hold_days: u(t, "hold_days"),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn positions_to_json(pos: &[(String, i64, f64, f64)]) -> Vec<Value> {
    pos.iter()
        .map(|(sym, qty, price, mv)| json!([sym, qty, price, mv]))
        .collect()
}

fn positions_from_json(v: Option<&Value>) -> Vec<(String, i64, f64, f64)> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    let arr = e.as_array()?;
                    let sym = arr.first()?.as_str()?.to_string();
                    let qty = arr.get(1)?.as_i64().unwrap_or(0);
                    let price = arr.get(2)?.as_f64().unwrap_or(0.0);
                    let mv = arr.get(3)?.as_f64().unwrap_or(0.0);
                    Some((sym, qty, price, mv))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn analytics_to_json(an: &Analytics) -> Value {
    json!({
        "bench_nav": an.bench_nav,
        "bench_total": an.bench_total,
        "bench_cagr": an.bench_cagr,
        "alpha": an.alpha,
        "beta": an.beta,
        "excess": an.excess,
        "tracking_error": an.tracking_error,
        "information_ratio": an.information_ratio,
        "monthly_win_rate": an.monthly_win_rate,
        "drawdown": an.drawdown,
        "max_dd_idx": an.max_dd_idx,
        "daily_pnl": an.daily_pnl,
        "daily_ret": an.daily_ret,
        "buy_amt": an.buy_amt,
        "sell_amt": an.sell_amt,
        "win_rate": an.win_rate,
        "profit_factor": an.profit_factor,
        "n_round_trips": an.n_round_trips,
        "max_win_streak": an.max_win_streak,
        "max_loss_streak": an.max_loss_streak,
        "best_trade": an.best_trade,
        "worst_trade": an.worst_trade,
        "sortino": an.sortino,
        "round_trips": round_trips_to_json(&an.round_trips),
        "positions": positions_to_json(&an.positions),
        "n_charts": an.charts.len(),
    })
}

fn analytics_from_json(v: &Value) -> Analytics {
    Analytics {
        bench_nav: f64_vec_nan(v.get("bench_nav")),
        bench_total: f_nan(v, "bench_total"),
        bench_cagr: f_nan(v, "bench_cagr"),
        alpha: f_nan(v, "alpha"),
        beta: f_nan(v, "beta"),
        excess: f_nan(v, "excess"),
        tracking_error: f_nan(v, "tracking_error"),
        information_ratio: f_nan(v, "information_ratio"),
        monthly_win_rate: f_nan(v, "monthly_win_rate"),
        drawdown: f64_vec(v.get("drawdown")),
        max_dd_idx: u(v, "max_dd_idx"),
        daily_pnl: f64_vec(v.get("daily_pnl")),
        daily_ret: f64_vec(v.get("daily_ret")),
        buy_amt: f64_vec(v.get("buy_amt")),
        sell_amt: f64_vec(v.get("sell_amt")),
        win_rate: f_nan(v, "win_rate"),
        profit_factor: f_nan(v, "profit_factor"),
        n_round_trips: u(v, "n_round_trips"),
        max_win_streak: u(v, "max_win_streak"),
        max_loss_streak: u(v, "max_loss_streak"),
        best_trade: f_nan(v, "best_trade"),
        worst_trade: f_nan(v, "worst_trade"),
        sortino: f_nan(v, "sortino"),
        round_trips: round_trips_from_json(v.get("round_trips")),
        // 个股 K 线（charts）体积大、可由 DB 重新计算，快照不落盘；恢复后该子页签为空。
        charts: Vec::<SymbolChart>::new(),
        positions: positions_from_json(v.get("positions")),
    }
}

/// 回测结果 → JSON（不含个股 K 线；保留报告页所需的全部指标、净值、回撤、成交与往返交易）。
pub fn outcome_to_json(o: &BtOutcome) -> Value {
    let logs: Vec<Value> = o.logs.iter().map(|(l, t)| json!([l, t])).collect();
    json!({
        "dates": o.dates,
        "equity": o.equity,
        "metrics": metrics_to_json(&o.metrics),
        "trades": trades_to_json(&o.trades),
        "analytics": analytics_to_json(&o.analytics),
        "load_secs": o.load_secs,
        "bt_secs": o.bt_secs,
        "n_symbols": o.n_symbols,
        "n_days": o.n_days,
        "cached": o.cached,
        "label": o.label,
        "strategy_disp": o.strategy_disp,
        "start": o.start,
        "end": o.end,
        "initial_cash": o.initial_cash,
        "commission_rate": o.commission_rate,
        "stamp_duty_rate": o.stamp_duty_rate,
        "slippage_bps": o.slippage_bps,
        "logs": logs,
    })
}

/// JSON → 回测结果（恢复展示用；`charts` 为空、`lock_fallback=false`、`retry_range=None`）。
pub fn outcome_from_json(v: &Value) -> Option<BtOutcome> {
    v.as_object()?;
    let logs: Vec<(u8, String)> = v
        .get("logs")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    let arr = e.as_array()?;
                    let l = arr.first()?.as_u64()? as u8;
                    let t = arr.get(1)?.as_str()?.to_string();
                    Some((l, t))
                })
                .collect()
        })
        .unwrap_or_default();
    let metrics = v
        .get("metrics")
        .map(metrics_from_json)
        .unwrap_or_default();
    let analytics = v
        .get("analytics")
        .map(analytics_from_json)
        .unwrap_or_else(|| analytics_from_json(&json!({})));
    Some(BtOutcome {
        dates: i32_vec(v.get("dates")),
        equity: f64_vec(v.get("equity")),
        metrics,
        trades: trades_from_json(v.get("trades")),
        analytics,
        load_secs: f0(v, "load_secs"),
        bt_secs: f0(v, "bt_secs"),
        n_symbols: u(v, "n_symbols"),
        n_days: u(v, "n_days"),
        cached: b(v, "cached"),
        label: s(v, "label"),
        strategy_disp: s(v, "strategy_disp"),
        start: i32v(v, "start"),
        end: i32v(v, "end"),
        initial_cash: f0(v, "initial_cash"),
        commission_rate: f0(v, "commission_rate"),
        stamp_duty_rate: f0(v, "stamp_duty_rate"),
        slippage_bps: f0(v, "slippage_bps"),
        logs,
        lock_fallback: false,
        retry_range: None,
    })
}

/// 保存最近一次回测快照：`{ version, saved_at, params, outcome }`。
pub fn save_last_backtest(
    dir: &Path,
    saved_at: &str,
    params: &BtParams,
    outcome: &BtOutcome,
) -> Result<(), String> {
    let v = json!({
        "version": HISTORY_VERSION,
        "saved_at": saved_at,
        "params": bt_params_to_json(params),
        "outcome": outcome_to_json(outcome),
    });
    let text = serde_json::to_string(&v).map_err(|e| format!("序列化回测快照失败: {e}"))?;
    write_atomic(&dir.join(LAST_BACKTEST_FILE), &text)
}

/// 读取最近一次回测快照：`(saved_at, params, outcome)`；缺失 / 损坏返回 None。
pub fn load_last_backtest(dir: &Path) -> Option<(String, BtParams, BtOutcome)> {
    let text = fs::read_to_string(dir.join(LAST_BACKTEST_FILE)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let params = v.get("params").and_then(bt_params_from_json)?;
    let outcome = v.get("outcome").and_then(outcome_from_json)?;
    let saved_at = s(&v, "saved_at");
    Some((saved_at, params, outcome))
}

// ==================== 测试 ====================

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "rq_t97_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn startup_auto_plain_launch_never_runs_anything() {
        for tab in 0..=19usize {
            assert_eq!(
                startup_auto(tab, false),
                StartupAuto::None,
                "普通启动 tab={tab} 不应自动执行任务"
            );
        }
    }

    #[test]
    fn startup_auto_flag_and_screenshot_behaviour_preserved() {
        // --autorun（以及 main 中 --screenshot 隐含 autorun=true）保持原有页签映射
        assert_eq!(startup_auto(0, true), StartupAuto::Bt);
        assert_eq!(startup_auto(4, true), StartupAuto::Bt);
        assert_eq!(startup_auto(1, true), StartupAuto::Screen);
        assert_eq!(startup_auto(5, true), StartupAuto::WalkForward);
        assert_eq!(startup_auto(6, true), StartupAuto::Ths);
        assert_eq!(startup_auto(7, true), StartupAuto::Wq);
        assert_eq!(startup_auto(14, true), StartupAuto::Board);
        assert_eq!(startup_auto(18, true), StartupAuto::Review);
        assert_eq!(startup_auto(8, true), StartupAuto::None);
        assert_eq!(startup_auto(2, true), StartupAuto::None);
        assert_eq!(startup_auto(16, true), StartupAuto::None);
        // 未知页签沿用旧行为 _ => start_bt()
        assert_eq!(startup_auto(99, true), StartupAuto::Bt);
    }

    #[test]
    fn format_local_datetime_is_beijing_time_to_seconds() {
        // 2026-12-30 00:00:00 UTC = 2026-12-30 08:00:00 (+08)
        let secs = 1_798_588_800u64;
        assert_eq!(format_local_datetime(secs), "2026-12-30 08:00:00");
        assert_eq!(format_local_datetime(secs + 3661), "2026-12-30 09:01:01");
        // 跨日：UTC 16:30:05 → 东八区次日 00:30:05
        assert_eq!(format_local_datetime(secs + 16 * 3600 + 30 * 60 + 5), "2026-12-31 00:30:05");
        let (_, now) = now_local_datetime();
        assert_eq!(now.len(), 19, "YYYY-MM-DD HH:MM:SS 应精确到秒: {now}");
        assert!(now.as_bytes()[10] == b' ');
    }

    fn sample_params() -> BtParams {
        BtParams {
            strategy: 1,
            lookback: 120,
            top: 8,
            rebalance: 5,
            start: "2022-01-04".into(),
            end: "2026-12-29".into(),
            cash_text: "500000".into(),
            commission_wan: 2.5,
            commission_min: 5.0,
            stamp_qian: 0.5,
            slippage_bps: 3.0,
            min_amount_wan: 3000.0,
            board_all: true,
            filter: 2,
            pool: "测试池".into(),
            pool_codes: vec!["600519.SH".into(), "000001.SZ".into()],
        }
    }

    fn sample_outcome() -> BtOutcome {
        let dates: Vec<Date> = (0..600).map(|i| 19000 + i).collect();
        let equity: Vec<f64> = (0..600).map(|i| 1_000_000.0 * (1.0 + 0.0005 * i as f64)).collect();
        let trades: Vec<TradeRow> = (0..40)
            .map(|i| TradeRow {
                date: 19000 + i * 5,
                symbol: format!("60000{i}.SH"),
                buy: i % 2 == 0,
                qty: 100 * (i as i64 + 1),
                price: 10.0 + i as f64 * 0.1,
                amount: 1000.0 * (i as f64 + 1.0),
                fee: 5.0 + i as f64,
            })
            .collect();
        let rts: Vec<RoundTrip> = (0..25)
            .map(|i| RoundTrip {
                symbol: format!("60000{i}.SH"),
                buy_date: 19000 + i * 4,
                sell_date: 19003 + i * 4,
                qty: 100,
                buy_price: 10.0 + i as f64 * 0.1,
                sell_price: 10.5 + i as f64 * 0.1,
                pnl: 50.0 + i as f64,
                ret: 0.05,
                hold_days: 3,
            })
            .collect();
        let mut bench_nav = vec![f64::NAN; 600];
        for (i, v) in bench_nav.iter_mut().enumerate().skip(10) {
            *v = 1.0 + i as f64 * 0.0002;
        }
        let analytics = Analytics {
            bench_nav,
            bench_total: 0.123,
            bench_cagr: 0.05,
            alpha: 0.02,
            beta: 0.9,
            excess: 0.3,
            tracking_error: 0.1,
            information_ratio: 1.2,
            monthly_win_rate: 0.6,
            drawdown: (0..600).map(|i| -(i as f64 / 6000.0)).collect(),
            max_dd_idx: 300,
            daily_pnl: (0..600).map(|i| (i as f64 - 300.0) * 10.0).collect(),
            daily_ret: vec![0.001; 600],
            buy_amt: vec![1000.0; 600],
            sell_amt: vec![900.0; 600],
            win_rate: 0.58,
            profit_factor: 1.7,
            n_round_trips: 25,
            max_win_streak: 4,
            max_loss_streak: 2,
            best_trade: 900.0,
            worst_trade: -300.0,
            sortino: 1.1,
            round_trips: rts,
            charts: Vec::new(),
            positions: vec![("600519.SH".into(), 100, 1500.0, 150000.0)],
        };
        BtOutcome {
            dates,
            equity,
            metrics: Metrics {
                start: 19000,
                end: 19599,
                n_days: 600,
                final_equity: 1_299_500.0,
                total_return: 0.2995,
                cagr: 0.12,
                ann_vol: 0.2,
                sharpe: 1.3,
                max_drawdown: -0.1,
                calmar: 1.2,
                total_fees: 500.0,
                turnover: 3.5,
                n_trades: 40,
            },
            trades,
            analytics,
            load_secs: 1.2,
            bt_secs: 2.3,
            n_symbols: 5000,
            n_days: 600,
            cached: false,
            label: "反转 Reversal · 2022-01-04 ~ 2026-12-29".into(),
            strategy_disp: "反转 Reversal".into(),
            start: 19000,
            end: 19599,
            initial_cash: 1_000_000.0,
            commission_rate: 0.00025,
            stamp_duty_rate: 0.0005,
            slippage_bps: 3.0,
            logs: vec![(0, "载入完成".into()), (1, "回测完成".into())],
            lock_fallback: false,
            retry_range: None,
        }
    }

    #[test]
    fn bt_params_json_round_trip() {
        let p = sample_params();
        let back = bt_params_from_json(&bt_params_to_json(&p)).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn saved_from_bt_downsamples_nav_and_keeps_recent_trades() {
        let o = sample_outcome();
        let s = saved_from_bt(&o, "2026-12-29");
        assert_eq!(s.status, "ok");
        assert!(s.nav.len() <= NAV_POINTS + 1, "净值降采样后不应超过上限: {}", s.nav.len());
        assert_eq!(s.nav.len(), s.nav_dates.len());
        assert_eq!(s.nav.len(), s.nav_bench.len());
        assert_eq!(s.nav_dates.last().copied(), o.dates.last().copied());
        assert!((s.nav[0] - 1.0).abs() < 1e-12);
        assert_eq!(s.round_trips.len(), ROUND_TRIPS_SAVED);
        // 保留的是最近 20 条（正序）
        assert_eq!(s.round_trips[0].symbol, o.analytics.round_trips[5].symbol);
        assert_eq!(s.round_trips.last().unwrap().symbol, o.analytics.round_trips[24].symbol);
        assert_eq!(s.trades.len(), TRADES_SAVED);
        assert_eq!(s.trades.last().unwrap().date, o.trades.last().unwrap().date);
        let sm = s.summary.unwrap();
        assert!((sm.total_return - 0.2995).abs() < 1e-12);
        assert!((sm.win_rate - 0.58).abs() < 1e-12);
        assert_eq!(sm.n_symbols, 5000);
        assert_eq!(sm.n_round_trips, 25);
        assert_eq!(sm.start, 19000);
        assert_eq!(sm.end, 19599);
    }

    #[test]
    fn saved_run_json_round_trip_keeps_nan_bench() {
        let s = saved_from_bt(&sample_outcome(), "2026-12-29");
        let back = saved_from_json(&saved_to_json(&s));
        assert_eq!(back.nav.len(), s.nav.len());
        assert_eq!(back.nav_dates, s.nav_dates);
        assert!(back.nav_bench[0].is_nan(), "缺失基准应恢复为 NaN");
        assert!((back.nav_bench[100] - s.nav_bench[100]).abs() < 1e-12);
        assert_eq!(back.round_trips.len(), s.round_trips.len());
        assert_eq!(back.round_trips[3].symbol, s.round_trips[3].symbol);
        assert_eq!(back.trades.len(), s.trades.len());
        let sm = back.summary.unwrap();
        assert!((sm.cagr - 0.12).abs() < 1e-12);
        assert_eq!(sm.n_trades, 40);
    }

    #[test]
    fn last_backtest_snapshot_round_trip_restores_report_fields() {
        let dir = tmp_dir("last");
        let o = sample_outcome();
        let p = sample_params();
        save_last_backtest(&dir, "2026-12-30 09:00:01", &p, &o).unwrap();
        let (saved_at, back_p, back) = load_last_backtest(&dir).unwrap();
        assert_eq!(saved_at, "2026-12-30 09:00:01");
        assert_eq!(back_p, p);
        assert_eq!(back.dates, o.dates);
        assert_eq!(back.equity.len(), o.equity.len());
        assert_eq!(back.metrics.total_return, o.metrics.total_return);
        assert_eq!(back.metrics.n_trades, o.metrics.n_trades);
        assert_eq!(back.trades.len(), o.trades.len());
        assert_eq!(back.trades[7].symbol, o.trades[7].symbol);
        assert_eq!(back.analytics.round_trips.len(), o.analytics.round_trips.len());
        assert!((back.analytics.bench_total - 0.123).abs() < 1e-12);
        assert_eq!(back.analytics.max_dd_idx, 300);
        assert_eq!(back.analytics.positions, o.analytics.positions);
        assert!(back.analytics.bench_nav[0].is_nan());
        assert!(back.analytics.charts.is_empty(), "快照不含个股 K 线");
        assert_eq!(back.logs, o.logs);
        assert_eq!(back.label, o.label);
        assert_eq!(back.n_symbols, 5000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_file_round_trip_and_cap() {
        let dir = tmp_dir("hist");
        let saved = saved_from_bt(&sample_outcome(), "2026-12-29");
        let mut entries = Vec::new();
        for i in 0..(MAX_HISTORY + 5) {
            entries.push(HistEntry {
                id: 100 - i as u32,
                kind: 0,
                label: format!("策略{i}"),
                detail: "5000 只标的 · 600 个交易日".into(),
                metric: "收益 +29.95% · 回撤 -10.00% · 夏普 1.30".into(),
                short: "收益 +29.95%".into(),
                time: format!("2026-12-30 09:{:02}:{:02}", i / 60, i % 60),
                secs: 2.5,
                out: None,
                bt: Some(sample_params()),
                sc: None,
                saved: Some(saved.clone()),
            });
        }
        save_from_entries(&dir, &entries).unwrap();
        let back = load_history(&dir);
        assert_eq!(back.len(), MAX_HISTORY);
        assert_eq!(back[0].id, 100);
        assert_eq!(back[0].time, "2026-12-30 09:00:00");
        assert_eq!(back[0].status, "ok");
        assert_eq!(back[0].bt.as_ref().unwrap(), &sample_params());
        assert!(back[0].saved.summary.is_some());
        let h = to_hist_entry(back[0].clone());
        assert!(h.out.is_none());
        assert!(h.saved.is_some());
        // 清空
        clear_all(&dir).unwrap();
        assert!(load_history(&dir).is_empty());
        assert!(load_last_backtest(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn screen_saved_rows_round_trip() {
        let o = ScreenOutcome {
            date: 19599,
            rows: (0..35)
                .map(|i| ScreenRow {
                    rank: i + 1,
                    symbol: format!("30000{i}.SZ"),
                    weight: 0.05,
                    close: 12.3 + i as f64,
                    amount: 1e8,
                    mv: 5e9,
                    ret: 0.01 * i as f64,
                })
                .collect(),
            secs: 1.5,
            cached: false,
            label: "低波动 LowVol · 2026-12-29".into(),
            logs: vec![],
            lock_fallback: false,
            retry_range: None,
        };
        let s = saved_from_screen(&o, "2026-12-29");
        assert!(s.summary.is_none());
        assert_eq!(s.rows.len(), SCREEN_ROWS_SAVED);
        let back = saved_from_json(&saved_to_json(&s));
        assert_eq!(back.rows.len(), SCREEN_ROWS_SAVED);
        assert_eq!(back.rows[0].symbol, "300000.SZ");
        assert_eq!(back.data_version, "2026-12-29");
    }

    #[test]
    fn corrupt_or_missing_files_degrade_silently() {
        let dir = tmp_dir("bad");
        assert!(load_history(&dir).is_empty());
        assert!(load_last_backtest(&dir).is_none());
        fs::write(dir.join(HISTORY_FILE), "{ not json").unwrap();
        fs::write(dir.join(LAST_BACKTEST_FILE), "null").unwrap();
        assert!(load_history(&dir).is_empty());
        assert!(load_last_backtest(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
