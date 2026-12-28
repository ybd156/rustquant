//! 每日自动流程（t27）：数据更新检查 → 自动筛选候选名单 → 自动虚拟盘交易（幂等）→ 状态落盘。
//!
//! 触发时机：应用启动、数据同步完成、手动按钮、CLI `paper auto`。
//! 幂等保证：
//! - 池的自动执行只针对「运行中且尚未处理到最新交易日」的池（[`pools_needing_run`]）；
//! - 每日候选名单按 `(trade_date, strategy, symbol, pool_id)` 只追加（已存在忽略）；
//! - 自动任务运行记录 `paper_auto_runs` 只追加，同一交易日重复触发得到 `noop` 结果、不重复下单。

use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Result};
use qcore::{format_date, parse_date, Date};
use qengine::MarketData;
use serde::{Deserialize, Serialize};

use crate::engine::{
    latest_data_date_at, open_data_store_at, pools_needing_run, run_pools_at, run_with_md,
    RunRequest,
};
use crate::model::*;
use crate::store::PaperStore;

pub const TRIGGER_STARTUP: &str = "startup";
pub const TRIGGER_DATA_SYNC: &str = "data_sync";
pub const TRIGGER_MANUAL: &str = "manual";
pub const TRIGGER_CLI: &str = "cli";

/// 自动任务状态：`ok | noop | partial | error | disabled`。
pub const AUTO_OK: &str = "ok";
pub const AUTO_NOOP: &str = "noop";
pub const AUTO_PARTIAL: &str = "partial";
pub const AUTO_ERROR: &str = "error";
pub const AUTO_DISABLED: &str = "disabled";

/// 数据库文件被其它进程占用（并行 `data sync` 正在写库 / 桌面端持有 DuckDB 文件）时的
/// 短退避序列（毫秒）：最多重试 3 次，累计等待 4.5s。
pub const LOCK_RETRY_DELAYS_MS: [u64; 3] = [1000, 1500, 2000];

/// 判断错误链是否属于数据库文件锁冲突（DuckDB「另一个程序正在使用此文件」/锁获取失败等）。
/// 只匹配明确的锁冲突特征，避免把普通 IO 错误误判为占用。
pub fn is_db_lock_error(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}").to_lowercase();
    s.contains("另一个程序")
        || s.contains("使用此文件")
        || s.contains("could not set lock")
        || s.contains("conflicting lock")
        || s.contains("database is locked")
        || s.contains("os error 32")
}

/// 锁冲突短退避重试：`f` 失败且属于数据库锁冲突时，按 `delays_ms` 依次等待后重试；
/// 非锁错误或重试耗尽后返回最后一次错误。`on_retry(第几次, 等待毫秒, 错误)` 用于把重试写进日志。
pub fn retry_on_db_lock<T>(
    delays_ms: &[u64],
    mut f: impl FnMut() -> Result<T>,
    mut on_retry: impl FnMut(usize, u64, &anyhow::Error),
) -> Result<T> {
    let mut attempt = 0usize;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                if attempt >= delays_ms.len() || !is_db_lock_error(&e) {
                    return Err(e);
                }
                let wait = delays_ms[attempt];
                on_retry(attempt + 1, wait, &e);
                std::thread::sleep(std::time::Duration::from_millis(wait));
                attempt += 1;
            }
        }
    }
}

/// 把数据库锁冲突错误转成带处置建议的提示（已退避重试仍失败）；其它错误原样附原因。
pub fn describe_db_error(e: &anyhow::Error) -> String {
    if is_db_lock_error(e) {
        let total: u64 = LOCK_RETRY_DELAYS_MS.iter().sum();
        format!(
            "数据库文件被其它进程占用（多为并行 data sync 正在写库或桌面端正在运行），已退避重试 {} 次（累计 {:.1}s）仍失败，请稍后重试；原始错误：{e:#}",
            LOCK_RETRY_DELAYS_MS.len(),
            total as f64 / 1000.0
        )
    } else {
        format!("{e:#}")
    }
}

/// 待执行的池（运行中且尚未处理到最新交易日）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PendingPool {
    pub pool_id: String,
    pub name: String,
    pub strategy: String,
    pub last_date: String,
}

/// 每日自动任务状态汇总（桌面端「每日自动任务」卡片 / CLI `paper auto` 展示）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AutoStatus {
    pub state: AutoState,
    pub latest_data_date: String,
    pub pending_pools: Vec<PendingPool>,
    pub last_run: Option<AutoRunRow>,
    /// 最近的自动任务运行记录（最新在前）。
    pub runs: Vec<AutoRunRow>,
    /// 最新交易日的每日候选名单。
    pub candidate_date: String,
    pub candidates: Vec<CandidateRow>,
}

/// 一次每日自动执行的结果。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DailyReport {
    pub trigger: String,
    pub data_date: String,
    pub started_at: String,
    pub finished_at: String,
    pub secs: f64,
    /// ok | noop | partial | error | disabled
    pub status: String,
    pub message: String,
    pub pools_total: usize,
    pub pools_run: usize,
    pub pools_skipped: usize,
    pub n_candidates: usize,
    /// 本次新写入的候选名单（策略级 + 池级）。
    pub candidates: Vec<CandidateRow>,
    /// 池执行明细（未执行时为 None）。
    pub batch: Option<BatchReport>,
    pub logs: Vec<String>,
    pub data_source: String,
}

/// 待执行池（按各池自己的数据日历判断）：
/// - 股票池：`last_date` 早于股票数据最新交易日 `latest`；
/// - etf3 池：`last_date` 早于 ETF 分片库最新交易日（ETF 数据滞后于股票数据时不计为待执行，
///   起始日期晚于 ETF 最新交易日也不计为待执行）。
///
/// ETF 分片库打不开时退回 [`pools_needing_run`]，让错误在执行阶段暴露。
pub fn pending_pools(store: &PaperStore, latest: Date) -> Result<Vec<Pool>> {
    let need = pools_needing_run(store, latest)?;
    if !need.iter().any(|p| p.config.is_etf3()) {
        return Ok(need);
    }
    let etf_latest = match crate::etf3::Etf3Data::load() {
        Ok(d) => d.dates.last().copied(),
        Err(_) => return Ok(need),
    };
    Ok(need
        .into_iter()
        .filter(|p| {
            if !p.config.is_etf3() {
                return true;
            }
            let Some(etf_d) = etf_latest else {
                return false;
            };
            let start_ok = parse_date(&p.config.start_date)
                .map(|d| d <= etf_d)
                .unwrap_or(false);
            if !start_ok {
                return false;
            }
            match parse_date(&p.last_date) {
                Some(ld) if ld >= etf_d => false,
                _ => true,
            }
        })
        .collect())
}

/// 自动模式开关（持久化在 `paper_auto_state`）。
pub fn auto_enabled(store: &PaperStore) -> Result<bool> {
    Ok(store.auto_state()?.enabled)
}

/// 设置自动模式开关。
pub fn set_auto_enabled(store: &PaperStore, on: bool) -> Result<()> {
    let mut st = store.auto_state()?;
    st.enabled = on;
    st.updated_at = now_local();
    store.save_auto_state(&st)
}

/// 查询自动任务状态（不执行任何交易）。
pub fn daily_status(store: &PaperStore, data_root: Option<&Path>) -> Result<AutoStatus> {
    let state = store.auto_state()?;
    let mut latest: Option<Date> = None;
    let mut pending = Vec::new();
    if let Ok(d) = latest_data_date_at(data_root) {
        latest = Some(d);
        if let Ok(list) = pending_pools(store, d) {
            pending = list
                .into_iter()
                .map(|p| PendingPool {
                    pool_id: p.pool_id,
                    name: p.config.name,
                    strategy: p.config.strategy,
                    last_date: p.last_date,
                })
                .collect();
        }
    }
    let runs = store.auto_runs(12)?;
    let last_run = runs.first().cloned();
    let (candidate_date, candidates) = store.latest_candidates()?;
    Ok(AutoStatus {
        state,
        latest_data_date: latest.map(format_date).unwrap_or_default(),
        pending_pools: pending,
        last_run,
        runs,
        candidate_date,
        candidates,
    })
}

/// 自动模式入口：开关打开才执行（关闭时直接返回 `disabled`，不写运行记录）。
pub fn daily_auto_check(
    store: &PaperStore,
    data_root: Option<&Path>,
    trigger: &str,
) -> Result<DailyReport> {
    let st = store.auto_state()?;
    if !st.enabled {
        return Ok(DailyReport {
            trigger: trigger.to_string(),
            started_at: now_local(),
            finished_at: now_local(),
            status: AUTO_DISABLED.to_string(),
            message: "自动模式已关闭（在「虚拟资金池」页打开自动模式开关）".into(),
            ..Default::default()
        });
    }
    daily_tick(store, data_root, trigger)
}

/// 每日自动执行：检查数据 → 自动筛选候选 → 自动虚拟盘交易 → 写运行记录。
///
/// 同一交易日重复调用：不会重复下单（池已推进到最新 → `pools_needing_run` 为空），
/// 候选名单与账本记录均不重复，返回 `noop`。
pub fn daily_tick(store: &PaperStore, data_root: Option<&Path>, trigger: &str) -> Result<DailyReport> {
    let started_at = now_local();
    let t0 = Instant::now();
    let mut logs: Vec<String> = Vec::new();

    // 1) 数据更新检查：本地快照 / DuckDB 分片库的最新交易日（不回退 Parquet 直读）
    let latest = match retry_on_db_lock(
        &LOCK_RETRY_DELAYS_MS,
        || latest_data_date_at(data_root),
        |n, ms, _e| {
            logs.push(format!(
                "数据检查：本地数据库被其它进程占用，第 {n} 次重试前等待 {ms} ms"
            ));
        },
    ) {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("数据检查失败：{}", describe_db_error(&e));
            let _ = finish_tick(store, trigger, &started_at, t0, None, None, Vec::new(), None, Some(msg.clone()));
            return Err(anyhow!(msg));
        }
    };
    let data_date = format_date(latest);

    // 2) 待执行的池
    let pools = store.list_pools()?;
    let running_total = pools.iter().filter(|p| p.status == STATUS_RUNNING).count();
    let need = pending_pools(store, latest)?;
    let need_ids: Vec<String> = need.iter().map(|p| p.pool_id.clone()).collect();
    logs.push(format!(
        "数据检查：最新交易日 {data_date}（本地快照/DuckDB 分片库）；运行中池 {running_total} 个，待执行 {} 个",
        need_ids.len()
    ));

    // 3) 自动虚拟盘交易（仅待执行的池；引擎内按池幂等，同一交易日只执行一次）
    let mut batch: Option<BatchReport> = None;
    if !need_ids.is_empty() {
        let req = RunRequest {
            pool_ids: Some(need_ids),
            end: None,
        };
        match retry_on_db_lock(
            &LOCK_RETRY_DELAYS_MS,
            || run_pools_at(store, &req, data_root),
            |n, ms, _e| {
                logs.push(format!(
                    "自动交易：数据库被其它进程占用，第 {n} 次重试前等待 {ms} ms（退避重试后继续）"
                ));
            },
        ) {
            Ok(b) => {
                logs.push(format!(
                    "自动交易：执行 {} 个池 · 数据源 {} · 载入 {:.2}s · 执行 {:.2}s",
                    b.reports.len(),
                    b.data_source,
                    b.load_secs,
                    b.run_secs
                ));
                batch = Some(b);
            }
            Err(e) => {
                let msg = format!("自动交易执行失败：{}", describe_db_error(&e));
                let _ = finish_tick(store, trigger, &started_at, t0, Some(latest), None, logs, None, Some(msg.clone()));
                return Err(anyhow!(msg));
            }
        }
    }

    // 4) 自动筛选每日候选名单（策略级：walkforward 当前参数 + B_all5 + 可转债低价）
    let screened = if store.candidates(&data_date, None)?.is_empty() {
        let res = retry_on_db_lock(
            &LOCK_RETRY_DELAYS_MS,
            || screen_daily(data_root, latest),
            |n, ms, _e| {
                logs.push(format!(
                    "每日候选筛选：数据库被其它进程占用，第 {n} 次重试前等待 {ms} ms"
                ));
            },
        );
        match res {
            Ok((rows, note)) => {
                logs.push(note);
                Some(rows)
            }
            Err(e) => {
                logs.push(format!("每日候选筛选失败（不影响池交易）：{}", describe_db_error(&e)));
                None
            }
        }
    } else {
        logs.push(format!("每日候选名单（{data_date}）已存在，跳过重复筛选"));
        None
    };

    // 5) 汇总并落盘（候选 / 自动运行记录 / 状态）
    let rep = finish_tick(store, trigger, &started_at, t0, Some(latest), batch, logs, screened, None)?;
    Ok(rep)
}

/// 自动筛选每日候选名单：载入本地快照/DuckDB 缓存 → 三策略选股 → 返回候选行。
///
/// - `wf_current`：读 `walkforward/ledger_vNNNN.json` 最新版本的最后一折选中参数（无账本时用默认参数）；
/// - `b_all5`：Study B 多因子（主板、剔除 ST、上市 ≥120 日、20 日均额 ≥5000 万、Top 50）；
/// - `cb_low`：可转债低价（可转债日线面板，当日有成交，按收盘价升序 Top 20）。
pub fn screen_daily(data_root: Option<&Path>, latest: Date) -> Result<(Vec<CandidateRow>, String)> {
    let t0 = Instant::now();
    let data_store = open_data_store_at(data_root)?;
    // 预热窗口：覆盖 lowvol 250 日（约 400 自然日）与可转债面板
    let load_start = latest - 700;
    let md = MarketData::load_snapshot_or_db(&data_store, load_start, latest, &[BENCHMARK.to_string()])
        .map_err(|e| anyhow!("从本地快照/DuckDB 库载入行情失败（不回退 Parquet）: {e:#}"))?;
    let wf = wf_current_candidate();
    let ext = crate::ext::ExtData::load(&data_store, &md, load_start, latest)
        .map_err(|e| anyhow!("载入扩展数据（财务/市值/筹码）失败: {e:#}"))?;
    let cb_md = crate::screen::load_cb_market(&data_store, &md, load_start, latest)
        .map_err(|e| anyhow!("载入可转债日线面板失败: {e:#}"))?;
    let rows = screen_with_md(&md, cb_md.as_ref(), Some(&ext), latest, wf.as_ref())?;
    let mut counts: Vec<String> = Vec::new();
    for key in ["wf_current", "b_all5", "cb_low"] {
        let n = rows.iter().filter(|r| r.strategy == key).count();
        counts.push(format!("{key} {n}"));
    }
    let note = format!(
        "每日候选筛选：{}（{} 只）· 数据源 本地快照/DuckDB 分片库 · 耗时 {:.2}s",
        counts.join(" / "),
        rows.len(),
        t0.elapsed().as_secs_f64()
    );
    Ok((rows, note))
}

/// walkforward 当前已验证参数：最新账本最后一折的选中候选；读不到账本时返回 None（用默认参数）。
pub fn wf_current_candidate() -> Option<qengine::walkforward::Candidate> {
    let dir = qengine::walkforward::default_ledger_dir();
    let (_ver, ledger) = qengine::walkforward::load_latest_ledger(&dir)?;
    let last = ledger.folds.last()?;
    let c = &last.selected;
    if c.lookback == 0 || c.top == 0 || c.rebalance == 0 {
        return None;
    }
    Some(c.clone())
}

/// 三策略每日候选（纯计算，行情由调用方注入；供 [`screen_daily`] 与单元测试复用）。
pub fn screen_with_md(
    md: &MarketData,
    cb_md: Option<&MarketData>,
    ext: Option<&crate::ext::ExtData>,
    latest: Date,
    wf: Option<&qengine::walkforward::Candidate>,
) -> Result<Vec<CandidateRow>> {
    let trade_date = format_date(latest);
    let now = now_local();
    let mut rows: Vec<CandidateRow> = Vec::new();

    // ---- wf_current：walkforward 账本当前参数（无账本时用默认 lowvol lb120 top20 rb10）----
    let wf_cand = wf.cloned().unwrap_or_default();
    {
        let cfg = wf_pool_config(&wf_cand, &trade_date);
        let picks = select_for(md, cb_md, ext, latest, &cfg)?;
        let symbols: &MarketData = if cfg.is_cb() { cb_md.unwrap_or(md) } else { md };
        for (i, (sid, score)) in picks.iter().enumerate() {
            if let Some(sym) = symbols.symbols.get(*sid as usize) {
                rows.push(CandidateRow {
                    trade_date: trade_date.clone(),
                    strategy: "wf_current".into(),
                    symbol: sym.clone(),
                    rank: (i + 1) as i32,
                    score: *score,
                    pool_id: String::new(),
                    created_at: now.clone(),
                });
            }
        }
    }

    // ---- b_all5：Study B 多因子（主板 / 剔 ST / 上市≥120 日 / 20 日均额≥5000 万 / Top 50）----
    if let Some(e) = ext {
        let cfg = b_all5_pool_config(&trade_date);
        let picks = crate::screen::select_b_all5(md, latest, &cfg, e, None);
        for (i, (sid, score)) in picks.iter().enumerate() {
            if let Some(sym) = md.symbols.get(*sid as usize) {
                rows.push(CandidateRow {
                    trade_date: trade_date.clone(),
                    strategy: "b_all5".into(),
                    symbol: sym.clone(),
                    rank: (i + 1) as i32,
                    score: *score,
                    pool_id: String::new(),
                    created_at: now.clone(),
                });
            }
        }
    }

    // ---- cb_low：可转债低价（当日有成交，收盘价升序 Top 20）----
    if let Some(cm) = cb_md {
        let cfg = cb_low_pool_config(&trade_date);
        let picks = crate::screen::select_cb_low(cm, latest, &cfg, None);
        for (i, (sid, score)) in picks.iter().enumerate() {
            if let Some(sym) = cm.symbols.get(*sid as usize) {
                rows.push(CandidateRow {
                    trade_date: trade_date.clone(),
                    strategy: "cb_low".into(),
                    symbol: sym.clone(),
                    rank: (i + 1) as i32,
                    score: *score,
                    pool_id: String::new(),
                    created_at: now.clone(),
                });
            }
        }
    }
    Ok(rows)
}

/// walkforward 当前参数的选股配置（与 t13 的默认过滤口径一致）。
pub fn wf_pool_config(c: &qengine::walkforward::Candidate, start_date: &str) -> PoolConfig {
    let mut cfg = PoolConfig::default();
    cfg.name = format!("滚动验证·当前参数 {}", c.label());
    cfg.strategy = c.strategy.clone();
    cfg.lookback = c.lookback.max(2);
    cfg.top = c.top.max(1);
    cfg.rebalance = c.rebalance.max(1);
    cfg.start_date = start_date.to_string();
    cfg
}

/// B_all5 每日候选口径（Study B 评估口径）。
pub fn b_all5_pool_config(start_date: &str) -> PoolConfig {
    let mut cfg = PoolConfig::default();
    cfg.name = "B_all5 多因子 · Top50".into();
    cfg.strategy = "b_all5".into();
    cfg.lookback = 250;
    cfg.top = 50;
    cfg.rebalance = 20;
    cfg.board = "main".into();
    cfg.min_amount = 50_000_000.0;
    cfg.min_list_days = 120;
    cfg.exclude_st = true;
    cfg.start_date = start_date.to_string();
    cfg
}

/// 可转债低价每日候选口径。
pub fn cb_low_pool_config(start_date: &str) -> PoolConfig {
    let mut cfg = PoolConfig::default();
    cfg.name = "可转债低价 · Top20".into();
    cfg.strategy = "cb_low".into();
    cfg.lookback = 60;
    cfg.top = 20;
    cfg.rebalance = 10;
    cfg.board = "all".into();
    cfg.min_amount = 0.0;
    cfg.min_list_days = 0;
    cfg.exclude_st = false;
    cfg.start_date = start_date.to_string();
    cfg
}

/// 按策略类型选股（统一入口）。
fn select_for(
    md: &MarketData,
    cb_md: Option<&MarketData>,
    ext: Option<&crate::ext::ExtData>,
    d: Date,
    cfg: &PoolConfig,
) -> Result<Vec<(u32, f64)>> {
    if cfg.is_b_all5() {
        let Some(e) = ext else {
            return Ok(Vec::new());
        };
        let mut v = crate::screen::select_b_all5(md, d, cfg, e, None);
        v.truncate(cfg.top.max(1));
        return Ok(v);
    }
    if cfg.is_cb() {
        let Some(cm) = cb_md else {
            return Ok(Vec::new());
        };
        let mut v = crate::screen::select_cb_low(cm, d, cfg, None);
        v.truncate(cfg.top.max(1));
        return Ok(v);
    }
    let Some(kind) = cfg.strategy_kind() else {
        return Err(anyhow!("未知策略: {}", cfg.strategy));
    };
    let sp = cfg.select_params();
    let mut v = kind.select_scored_in(md, d, &sp, None);
    v.truncate(cfg.top.max(1));
    Ok(v)
}

/// 测试注入路径：用已载入行情执行一次每日自动流程（不读磁盘行情）。
pub fn daily_tick_with_md(
    store: &PaperStore,
    trigger: &str,
    latest: Date,
    md: &MarketData,
    cb_md: Option<&MarketData>,
    ext: Option<&crate::ext::ExtData>,
) -> Result<DailyReport> {
    let started_at = now_local();
    let t0 = Instant::now();
    let data_date = format_date(latest);
    let pools = store.list_pools()?;
    let running_total = pools.iter().filter(|p| p.status == STATUS_RUNNING).count();
    let need = pending_pools(store, latest)?;
    let need_ids: Vec<String> = need.iter().map(|p| p.pool_id.clone()).collect();
    let mut logs = vec![format!(
        "数据检查：最新交易日 {data_date}（注入行情）；运行中池 {running_total} 个，待执行 {} 个",
        need_ids.len()
    )];
    let mut batch: Option<BatchReport> = None;
    if !need_ids.is_empty() {
        let req = RunRequest {
            pool_ids: Some(need_ids),
            end: Some(latest),
        };
        let b = run_with_md(store, &req, md, "测试注入行情", 0.0)?;
        logs.push(format!("自动交易：执行 {} 个池", b.reports.len()));
        batch = Some(b);
    }
    let screened = if store.candidates(&data_date, None)?.is_empty() {
        let wf = wf_current_candidate();
        let rows = screen_with_md(md, cb_md, ext, latest, wf.as_ref())?;
        logs.push(format!("每日候选筛选：{} 只", rows.len()));
        Some(rows)
    } else {
        None
    };
    finish_tick(store, trigger, &started_at, t0, Some(latest), batch, logs, screened, None)
}

/// 收尾：写入候选名单（策略级 + 池级）、自动任务运行记录、自动状态，并生成报告。
#[allow(clippy::too_many_arguments)]
fn finish_tick(
    store: &PaperStore,
    trigger: &str,
    started_at: &str,
    t0: Instant,
    latest: Option<Date>,
    batch: Option<BatchReport>,
    mut logs: Vec<String>,
    screened: Option<Vec<CandidateRow>>,
    forced_error: Option<String>,
) -> Result<DailyReport> {
    let now = now_local();
    let data_date = latest.map(format_date).unwrap_or_default();
    let mut new_candidates: Vec<CandidateRow> = Vec::new();

    // 策略级候选（本次新筛选的）
    if let Some(rows) = screened {
        new_candidates.extend(rows);
    }
    // 池级候选（来自本次执行生成的预测名单 paper_signals）
    if let Some(b) = &batch {
        for r in &b.reports {
            if r.status == STATUS_RUNNING {
                if let Ok(p) = store.get_pool(&r.pool_id) {
                    if let Some(p) = p {
                        if !p.last_signal_date.is_empty() {
                            if let Ok(sigs) = store.signals(&p.pool_id, &p.last_signal_date) {
                                for s in sigs {
                                    new_candidates.push(CandidateRow {
                                        trade_date: s.signal_date.clone(),
                                        strategy: p.config.strategy.clone(),
                                        symbol: s.symbol.clone(),
                                        rank: s.rank_no,
                                        score: s.score,
                                        pool_id: p.pool_id.clone(),
                                        created_at: now.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // 去重后写库（INSERT OR IGNORE，已存在忽略）
    new_candidates.sort_by(|a, b| {
        (a.trade_date.as_str(), a.strategy.as_str(), a.pool_id.as_str(), a.rank, a.symbol.as_str())
            .cmp(&(b.trade_date.as_str(), b.strategy.as_str(), b.pool_id.as_str(), b.rank, b.symbol.as_str()))
    });
    new_candidates.dedup_by(|a, b| {
        a.trade_date == b.trade_date && a.strategy == b.strategy && a.symbol == b.symbol && a.pool_id == b.pool_id
    });
    let written = store.insert_candidates(&new_candidates)?;

    let pools_total = store.list_pools()?.iter().filter(|p| p.status == STATUS_RUNNING).count();
    let pools_run = batch
        .as_ref()
        .map(|b| b.reports.iter().filter(|r| r.status == STATUS_RUNNING).count())
        .unwrap_or(0);
    let pools_skipped = pools_total.saturating_sub(pools_run);
    let (status, message) = if let Some(err) = forced_error {
        (AUTO_ERROR.to_string(), err)
    } else {
        let mut errs: Vec<String> = Vec::new();
        if let Some(b) = &batch {
            for r in &b.reports {
                if r.status != STATUS_RUNNING || (r.days_processed == 0 && !r.message.is_empty()) {
                    errs.push(format!("{}: {}", r.pool_id, r.message));
                }
            }
            for l in &b.logs {
                logs.push(l.clone());
            }
        }
        let cand_note = format!("每日候选 {} 只（新增 {}）", new_candidates.len(), written);
        if !errs.is_empty() {
            (AUTO_PARTIAL.to_string(), format!("{} 个池未成功：{}；{}", errs.len(), errs.join("；"), cand_note))
        } else if pools_run == 0 && written == 0 {
            (AUTO_NOOP.to_string(), format!("已是最新：没有待执行的池，候选名单无新增（{data_date}）"))
        } else {
            (
                AUTO_OK.to_string(),
                format!("执行 {pools_run} 个池，{pools_skipped} 个已是最新；{cand_note}"),
            )
        }
    };

    let finished_at = now_local();
    let secs = t0.elapsed().as_secs_f64();
    let run_id = format!("auto-{}-{}", data_date.replace('-', ""), run_seq(store));
    let row = AutoRunRow {
        run_id,
        trigger: trigger.to_string(),
        data_date: data_date.clone(),
        started_at: started_at.to_string(),
        finished_at: finished_at.clone(),
        secs,
        pools_total: pools_total as i32,
        pools_run: pools_run as i32,
        pools_skipped: pools_skipped as i32,
        n_candidates: new_candidates.len() as i32,
        status: status.clone(),
        message: message.clone(),
        created_at: finished_at.clone(),
    };
    store.insert_auto_run(&row)?;

    // 自动状态（开关保持用户设置）
    let mut st = store.auto_state()?;
    st.last_check_at = started_at.to_string();
    st.last_data_date = data_date.clone();
    st.last_status = status.clone();
    st.last_message = message.clone();
    st.updated_at = finished_at.clone();
    store.save_auto_state(&st)?;

    Ok(DailyReport {
        trigger: trigger.to_string(),
        data_date,
        started_at: started_at.to_string(),
        finished_at,
        secs,
        status,
        message,
        pools_total,
        pools_run,
        pools_skipped,
        n_candidates: new_candidates.len(),
        candidates: new_candidates,
        batch,
        logs,
        data_source: "本地快照/DuckDB 分片库（不回退 Parquet）".into(),
    })
}

/// 运行记录序号（`auto-YYYYMMDD-0001`）。
fn run_seq(store: &PaperStore) -> usize {
    store
        .auto_runs(1000)
        .map(|v| v.len() + 1)
        .unwrap_or(1)
}

/// 供测试/调用方使用：解析日期。
pub fn parse_data_date(s: &str) -> Option<Date> {
    parse_date(s)
}
