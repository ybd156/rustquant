//! 参数、后台任务与结果数据结构。

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui;
use qcore::{format_date, parse_date, Date, FeeConfig, Metrics, Side};
use qdata::Store;
use qdata::db::{DbStatus, ShardInfo};
use qengine::{
    run, run_with_universe, universe_ids, BacktestConfig, BoardFilter, MarketData, SelectParams,
    StrategyKind,
};
use qengine::walkforward::{
    advance_with, ledger_changed, ledger_dir_for, load_latest_ledger, save_new_version,
    DataVersion, Ledger, WfConfig,
};

use crate::analysis::{self, Analytics, BENCH_CODE};

pub const STRATEGIES: [(&str, &str); 4] = [
    ("momentum", "动量 Momentum"),
    ("reversal", "反转 Reversal"),
    ("lowvol", "低波动 LowVol"),
    ("microcap", "微盘 Microcap"),
];

#[derive(Clone, PartialEq, Debug)]
pub struct BtParams {
    pub strategy: usize,
    pub lookback: usize,
    pub top: usize,
    pub rebalance: usize,
    pub start: String,
    pub end: String,
    /// 初始资金（元），自由文本输入，由 `parse_cash` 校验为正数。
    pub cash_text: String,
    /// 佣金，万分之几（3.0 = 万三）
    pub commission_wan: f64,
    /// 单笔最低佣金（元）
    pub commission_min: f64,
    /// 卖出印花税，千分之几（0.5 = 0.05%）
    pub stamp_qian: f64,
    /// 单边滑点（基点）
    pub slippage_bps: f64,
    pub min_amount_wan: f64,
    pub board_all: bool,
    pub filter: usize,
    /// 问财选股池名称（空 = 不使用问财池，按 `board_all` 全市场/主板）。
    pub pool: String,
    /// 问财选股池代码（派发任务时由 UI 从 `WqState` 回填；非空即启用池内 universe）。
    pub pool_codes: Vec<String>,
}

impl BtParams {
    pub fn default_with_end(end: &str) -> Self {
        Self {
            strategy: 2, // lowvol
            lookback: 250,
            top: 10,
            rebalance: 10,
            start: "2021-01-01".into(),
            end: end.to_string(),
            cash_text: "1000000".into(),
            commission_wan: 3.0,
            commission_min: 5.0,
            stamp_qian: 0.5,
            slippage_bps: 5.0,
            min_amount_wan: 5000.0,
            board_all: false,
            filter: 0,
            pool: String::new(),
            pool_codes: Vec::new(),
        }
    }

    pub fn fee(&self) -> FeeConfig {
        FeeConfig {
            commission_rate: self.commission_wan / 10_000.0,
            commission_min: self.commission_min.max(0.0),
            stamp_duty_rate: self.stamp_qian / 1_000.0,
            transfer_fee_rate: 0.00001,
            slippage_bps: self.slippage_bps.max(0.0),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct ScreenParams {
    pub strategy: usize,
    pub lookback: usize,
    pub top: usize,
    pub date: String,
    pub board_all: bool,
    pub min_amount_wan: f64,
    /// 问财选股池名称（空 = 不使用问财池）。
    pub pool: String,
    /// 问财选股池代码（派发任务时由 UI 回填）。
    pub pool_codes: Vec<String>,
}

impl ScreenParams {
    pub fn default_with_date(date: &str) -> Self {
        Self {
            strategy: 2,
            lookback: 250,
            top: 10,
            date: date.to_string(),
            board_all: false,
            min_amount_wan: 5000.0,
            pool: String::new(),
            pool_codes: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct TradeRow {
    pub date: Date,
    pub symbol: String,
    pub buy: bool,
    pub qty: i64,
    pub price: f64,
    pub amount: f64,
    pub fee: f64,
}

#[derive(Clone)]
pub struct BtOutcome {
    pub dates: Vec<Date>,
    pub equity: Vec<f64>,
    pub metrics: Metrics,
    pub trades: Vec<TradeRow>,
    pub analytics: Analytics,
    pub load_secs: f64,
    pub bt_secs: f64,
    pub n_symbols: usize,
    pub n_days: usize,
    pub cached: bool,
    pub label: String,
    pub strategy_disp: String,
    pub start: Date,
    pub end: Date,
    pub initial_cash: f64,
    pub commission_rate: f64,
    pub stamp_duty_rate: f64,
    pub slippage_bps: f64,
    pub logs: Vec<(u8, String)>,
    /// 本次行情是否因数据库被其它进程占用而回退 Parquet 直读。
    pub lock_fallback: bool,
    /// 若发生锁竞争回退：后台重试成功后可重建快照的载入区间（start, end, index_codes）。
    pub retry_range: Option<(Date, Date, Vec<String>)>,
}

pub struct ScreenRow {
    pub rank: usize,
    pub symbol: String,
    pub weight: f64,
    pub close: f64,
    pub amount: f64,
    pub mv: f64,
    pub ret: f64,
}

pub struct ScreenOutcome {
    pub date: Date,
    pub rows: Vec<ScreenRow>,
    pub secs: f64,
    pub cached: bool,
    pub label: String,
    pub logs: Vec<(u8, String)>,
    /// 本次行情是否因数据库被其它进程占用而回退 Parquet 直读。
    pub lock_fallback: bool,
    /// 若发生锁竞争回退：后台重试成功后可重建快照的载入区间（start, end, index_codes）。
    pub retry_range: Option<(Date, Date, Vec<String>)>,
}

pub struct DataInfo {
    pub root: String,
    pub version: String,
    pub years: Vec<i32>,
    pub n_days: usize,
    pub first_day: Option<Date>,
    pub last_day: Option<Date>,
    pub n_securities: usize,
    pub n_st: usize,
    pub index_info: Vec<(String, usize, Option<Date>)>,
    pub secs: f64,
    pub error: Option<String>,
    pub logs: Vec<(u8, String)>,
}

/// 解析用户输入的初始资金（单位：元），接受任意正数（如 5000、123456.78）。
pub fn parse_cash(text: &str) -> Result<f64, String> {
    let cleaned: String = text
        .trim()
        .chars()
        .filter(|c| !matches!(c, ',' | '，' | '_' | ' ' | '¥' | '￥'))
        .collect();
    if cleaned.is_empty() {
        return Err("初始资金不能为空（单位：元）".into());
    }
    let v: f64 = cleaned
        .parse()
        .map_err(|_| format!("初始资金格式不正确（单位：元，应为正数）：{}", text.trim()))?;
    if !v.is_finite() || v <= 0.0 {
        return Err(format!("初始资金必须大于 0（单位：元）：{}", text.trim()));
    }
    Ok(v)
}

/// 桌面端数据库缓存区块的状态快照。
pub struct DbOutcome {
    pub db_path: std::path::PathBuf,
    pub exists: bool,
    pub core: Option<DbStatus>,
    pub all: Option<DbStatus>,
    pub shards: Vec<ShardInfo>,
    pub message: String,
    pub elapsed_secs: f64,
    /// 本次是否为真正的数据同步（`Job::DbSync`）；只读刷新 / 启动检查为 false。
    pub synced: bool,
    /// 分片库被其它进程占用（锁竞争）：非错误，调用方显示非红色提示并后台重试。
    pub lock_busy: bool,
    /// 因锁竞争未完成的同步请求（Some(all)）：锁释放后自动补做。
    pub lock_retry_sync: Option<bool>,
}

pub enum Job {
    Bt(BtParams),
    Screen(ScreenParams),
    Info,
    WalkForward,
    DbRefresh,
    DbSync { all: bool },
    DbAutoCore,
    /// 虚拟资金池：刷新 / 执行 / 自动检查 / 池管理操作。
    Paper(crate::paper::PaperJob),
}

pub enum Msg {
    Bt(Result<BtOutcome, String>),
    Screen(Result<ScreenOutcome, String>),
    Info(DataInfo),
    WalkForward(Result<WfOutcome, String>),
    DbProgress(String),
    Db(Result<DbOutcome, String>),
    Paper(Result<crate::paper::PaperOutcome, String>),
}

/// 滚动验证（预测 → 验证 → 改进）结果：账本 + 本次推进日志。
pub struct WfOutcome {
    pub ledger: Ledger,
    pub ledger_dir: String,
    pub version: u32,
    pub parent: Option<u32>,
    pub changed: bool,
    pub logs: Vec<(u8, String)>,
    pub secs: f64,
    pub cached: bool,
    pub load_secs: f64,
}

pub type Cache = Option<(Date, Date, Arc<MarketData>)>;

pub fn spawn_worker(root: String, ctx: egui::Context) -> (Sender<Job>, Receiver<Msg>) {
    let (job_tx, job_rx) = channel::<Job>();
    let (msg_tx, msg_rx) = channel::<Msg>();
    thread::spawn(move || {
        let store = Store::new(&root);
        let mut cache: Cache = None;
        while let Ok(job) = job_rx.recv() {
            let msg = match job {
                Job::Bt(p) => Msg::Bt(do_backtest(&store, &mut cache, &p)),
                Job::Screen(p) => Msg::Screen(do_screen(&store, &mut cache, &p)),
                Job::Info => Msg::Info(build_info(&store, &root)),
                Job::WalkForward => Msg::WalkForward(do_walkforward(&store, &mut cache, &root)),
                Job::DbRefresh => Msg::Db(do_db_refresh(&store)),
                Job::DbSync { all } => Msg::Db(do_db_sync(&store, all, &msg_tx, &ctx)),
                Job::DbAutoCore => Msg::Db(do_db_auto_core(&store, &msg_tx, &ctx)),
                Job::Paper(pj) => Msg::Paper(do_paper(pj, &root)),
            };
            if msg_tx.send(msg).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });
    (job_tx, msg_rx)
}

fn db_refresh_state(
    db: &qdata::db::Db,
    store: &Store,
    with_all: bool,
) -> Result<(DbStatus, Option<DbStatus>, Vec<ShardInfo>), String> {
    let core = db
        .status_datasets(store, qdata::db::CORE_DATASETS)
        .map_err(|e| format!("读取核心数据集状态失败: {e:#}"))?;
    let all = if with_all {
        Some(
            db.status(store)
                .map_err(|e| format!("读取全部数据集状态失败: {e:#}"))?,
        )
    } else {
        None
    };
    let shards = db
        .shard_list()
        .map_err(|e| format!("读取分片清单失败: {e:#}"))?;
    Ok((core, all, shards))
}

fn do_db_refresh(store: &Store) -> Result<DbOutcome, String> {
    let t0 = Instant::now();
    let path = qdata::db::default_db_path();
    if !qdata::db::exists(&path) {
        return Ok(DbOutcome {
            db_path: path,
            exists: false,
            core: None,
            all: None,
            shards: Vec::new(),
            message: "分片库尚未建立".into(),
            elapsed_secs: t0.elapsed().as_secs_f64(),
            synced: false,
            lock_busy: false,
            lock_retry_sync: None,
        });
    }
    let db = match qdata::db::Db::open_readonly(&path) {
        Ok(db) => db,
        Err(e) if qdata::db::is_lock_err(&e) => {
            return Ok(DbOutcome {
                db_path: path,
                exists: true,
                core: None,
                all: None,
                shards: Vec::new(),
                message: "数据库正被其他任务占用，暂时无法读取状态；稍后自动重试".into(),
                elapsed_secs: t0.elapsed().as_secs_f64(),
                synced: false,
                lock_busy: true,
                lock_retry_sync: None,
            });
        }
        Err(e) => return Err(format!("只读打开分片库失败: {e:#}")),
    };
    let (core, all, shards) = db_refresh_state(&db, store, true)?;
    Ok(DbOutcome {
        db_path: path,
        exists: true,
        core: Some(core),
        all,
        shards,
        message: "状态已刷新".into(),
        elapsed_secs: t0.elapsed().as_secs_f64(),
        synced: false,
        lock_busy: false,
        lock_retry_sync: None,
    })
}

fn do_db_sync(
    store: &Store,
    all: bool,
    msg_tx: &Sender<Msg>,
    ctx: &egui::Context,
) -> Result<DbOutcome, String> {
    let t0 = Instant::now();
    let path = qdata::db::default_db_path();
    let db = match qdata::db::Db::open(&path) {
        Ok(db) => db,
        Err(e) if qdata::db::is_lock_err(&e) => {
            return Ok(DbOutcome {
                db_path: path,
                exists: true,
                core: None,
                all: None,
                shards: Vec::new(),
                message: "数据库正被其他任务占用，暂未执行同步；请稍后重试或等待后台自动重试".into(),
                elapsed_secs: t0.elapsed().as_secs_f64(),
                synced: false,
                lock_busy: true,
                lock_retry_sync: Some(all),
            });
        }
        Err(e) => return Err(format!("打开分片库失败: {e:#}")),
    };
    let label = if all { "同步全部数据" } else { "同步核心数据" };
    // DB 自足模式下原始目录只暂存了本次夸克/备用源新下载的文件，没有可变/缺失的旧文件；
    // 走全量 `sync` 只重建这些新分片，并会在成功后写入 complete=1（核心同步若走
    // `sync_datasets(CORE_DATASETS)` 会始终把库判成「未完整同步」→ data-check/回测全部判 stale）。
    let rep_res = if all || store.is_db_only() {
        db.sync(store, |p| {
            let _ = msg_tx.send(Msg::DbProgress(format!("{label}: {p}")));
            ctx.request_repaint();
        })
    } else {
        db.sync_datasets(store, qdata::db::CORE_DATASETS, |p| {
            let _ = msg_tx.send(Msg::DbProgress(format!("{label}: {p}")));
            ctx.request_repaint();
        })
    };
    let rep = match rep_res {
        Ok(r) => r,
        Err(e) if qdata::db::is_lock_err(&e) => {
            return Ok(DbOutcome {
                db_path: path,
                exists: true,
                core: None,
                all: None,
                shards: Vec::new(),
                message: "数据库正被其他任务占用，同步未完成；稍后自动重试".into(),
                elapsed_secs: t0.elapsed().as_secs_f64(),
                synced: false,
                lock_busy: true,
                lock_retry_sync: Some(all),
            });
        }
        Err(e) => {
            let msg = format!("{e:#}");
            if store.is_db_only() && msg.contains("未发现新到的原始文件") {
                // 夸克同步完成但远端核心文件没有新增/变化（或已全部在库内）：属于正常的已是最新状态。
                let (core, all_status, shards) = db_refresh_state(&db, store, true)?;
                return Ok(DbOutcome {
                    db_path: path,
                    exists: true,
                    core: Some(core),
                    all: all_status,
                    shards,
                    message: "DB 自足模式：没有新到的原始文件，分片库已是最新".into(),
                    elapsed_secs: t0.elapsed().as_secs_f64(),
                    synced: false,
                    lock_busy: false,
                    lock_retry_sync: None,
                });
            }
            return Err(format!("{label}失败: {msg}"));
        }
    };
    if store.is_db_only() {
        // 暂存到原始目录的新文件已入库：立即删除，保持 DB 自足目录干净（仅 .db_only + manifest.json）。
        for rel in crate::pages::quark::take_staged_downloads() {
            if rel.is_empty() || rel.contains("..") || rel.starts_with('/') {
                continue;
            }
            let p = store.root.join(&rel);
            if p.is_file() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    let (core, all_status, shards) = db_refresh_state(&db, store, true)?;
    Ok(DbOutcome {
        db_path: path,
        exists: true,
        core: Some(core),
        all: all_status,
        shards,
        message: format!(
            "{label}完成：重建 {} 个分片（{} 个源文件变更），用时 {:.1}s",
            rep.shards_rebuilt,
            rep.changed_files,
            rep.elapsed_ms as f64 / 1000.0
        ),
        elapsed_secs: t0.elapsed().as_secs_f64(),
        synced: true,
        lock_busy: false,
        lock_retry_sync: None,
    })
}

fn do_db_auto_core(
    store: &Store,
    _msg_tx: &Sender<Msg>,
    _ctx: &egui::Context,
) -> Result<DbOutcome, String> {
    let t0 = Instant::now();
    let path = qdata::db::default_db_path();
    if !qdata::db::exists(&path) {
        return Ok(DbOutcome {
            db_path: path,
            exists: false,
            core: None,
            all: None,
            shards: Vec::new(),
            message: "分片库尚未建立，可点击「同步核心数据」或在回测/选股载入时自动建库".into(),
            elapsed_secs: t0.elapsed().as_secs_f64(),
            synced: false,
            lock_busy: false,
            lock_retry_sync: None,
        });
    }
    // 启动时只做只读检查，不抢写锁（避免与并行回测/CLI 进程争用数据库）
    let ro = match qdata::db::Db::open_readonly(&path) {
        Ok(db) => db,
        Err(e) if qdata::db::is_lock_err(&e) => {
            return Ok(DbOutcome {
                db_path: path,
                exists: true,
                core: None,
                all: None,
                shards: Vec::new(),
                message: "数据库正被其他任务占用，暂时无法读取状态；稍后自动重试".into(),
                elapsed_secs: t0.elapsed().as_secs_f64(),
                synced: false,
                lock_busy: true,
                lock_retry_sync: None,
            });
        }
        Err(e) => return Err(format!("只读打开分片库失败: {e:#}")),
    };
    let (core, all, shards) = db_refresh_state(&ro, store, false)?;
    let message = if core.synced {
        "核心数据集已是最新".to_string()
    } else {
        format!(
            "核心数据集有 {} 个源文件变更，将在回测/选股载入时或点击「同步核心数据」时更新",
            core.changed_files
        )
    };
    Ok(DbOutcome {
        db_path: path,
        exists: true,
        core: Some(core),
        all,
        shards,
        message,
        elapsed_secs: t0.elapsed().as_secs_f64(),
        synced: false,
        lock_busy: false,
        lock_retry_sync: None,
    })
}

fn ensure_data(
    store: &Store,
    cache: &mut Cache,
    load_start: Date,
    end: Date,
    index_codes: &[String],
    db_only: bool,
) -> Result<(Arc<MarketData>, bool, f64, String, bool), String> {
    if let Some((cs, ce, md)) = cache.as_ref() {
        if load_start >= *cs
            && end <= *ce
            && index_codes.iter().all(|c| md.index.contains_key(c))
        {
            return Ok((md.clone(), true, 0.0, "内存缓存".to_string(), false));
        }
    }
    let t0 = Instant::now();
    let (md, secs, source, lock_fallback) = if db_only {
        // 滚动验证等引擎任务：只从快照 / DuckDB 库载入，不回落慢速 Parquet 直读
        let md = MarketData::load_snapshot_or_db(store, load_start, end, index_codes)
            .map_err(|e| format!("从快照/DuckDB 库载入行情失败（不回退 Parquet）: {e:#}"))?;
        let secs = t0.elapsed().as_secs_f64();
        (
            md,
            secs,
            "快照/DuckDB 库（不回退 Parquet）".to_string(),
            false,
        )
    } else {
        let (md, info) = MarketData::load_with_info(store, load_start, end, index_codes)
            .map_err(|e| format!("载入行情失败: {e:#}"))?;
        let secs = info.secs;
        let source = if info.source == "Parquet 直读" {
            format!("Parquet 直读（{}）", info.detail)
        } else {
            info.source.to_string()
        };
        (md, secs, source, info.lock_conflict)
    };
    let arc = Arc::new(md);
    *cache = Some((load_start, end, arc.clone()));
    Ok((arc, false, secs, source, lock_fallback))
}

fn do_backtest(store: &Store, cache: &mut Cache, p: &BtParams) -> Result<BtOutcome, String> {
    let mut logs: Vec<(u8, String)> = Vec::new();
    let start = parse_date(&p.start)
        .ok_or_else(|| format!("开始日期格式应为 YYYY-MM-DD：{}", p.start))?;
    let end = parse_date(&p.end)
        .ok_or_else(|| format!("结束日期格式应为 YYYY-MM-DD：{}", p.end))?;
    if start >= end {
        return Err("开始日期必须早于结束日期".into());
    }
    if p.lookback < 2 {
        return Err("回看天数至少为 2".into());
    }
    if p.top == 0 {
        return Err("持仓数至少为 1".into());
    }
    let cash = parse_cash(&p.cash_text)?;
    let (name, disp) = STRATEGIES[p.strategy];
    let strategy =
        StrategyKind::parse(name, p.lookback).ok_or_else(|| format!("未知策略 {name}"))?;
    let filter = match p.filter {
        1 => Some((BENCH_CODE.to_string(), 20)),
        2 => Some((BENCH_CODE.to_string(), 60)),
        3 => Some(("399006.SZ".to_string(), 20)),
        _ => None,
    };
    let mut index_codes = vec![BENCH_CODE.to_string()];
    if let Some((code, _)) = &filter {
        if code.as_str() != BENCH_CODE {
            index_codes.push(code.clone());
        }
    }
    logs.push((
        0,
        format!(
            "回测初始化：策略 {} · 区间 {} ~ {} · 初始资金 {} 元",
            disp,
            format_date(start),
            format_date(end),
            p.cash_text.trim()
        ),
    ));
    logs.push((0, format!("载入行情数据（含 400 个自然日预热）…")));
    let (md, cached, load_secs, load_source, lock_fallback) =
        ensure_data(store, cache, start - 400, end, &index_codes, false)?;
    logs.push((
        0,
        format!(
            "行情载入完成：{} 只标的，{} 个交易日，来源：{}，用时 {:.2}s",
            md.symbols.len(),
            md.day_symbols
                .keys()
                .filter(|d| **d >= start && **d <= end)
                .count(),
            load_source,
            load_secs
        ),
    ));
    if lock_fallback {
        logs.push((
            1,
            format!(
                "数据库正被其他任务占用，本次已回退 Parquet 直读（载入 {:.2}s，数据为最新本地数据）；后台将自动重试并切回数据库",
                load_secs
            ),
        ));
    }
    logs.push((
        0,
        match &filter {
            Some((code, win)) => format!(
                "基准指数 {} 已载入（收益对比）；择时指数 {} · {} 日均线",
                BENCH_CODE, code, win
            ),
            None => format!("基准指数 {} 已载入（收益对比）", BENCH_CODE),
        },
    ));
    // 问财选股池（外部 universe）：每个调仓日只在该池代码里按策略打分；池内不套用板块/成交额/上市天数/ST 过滤。
    let mut pool_note = String::new();
    let universe: Option<std::collections::HashSet<u32>> = if p.pool_codes.is_empty() {
        None
    } else {
        let u = universe_ids(&md, &p.pool_codes);
        if u.is_empty() {
            return Err(format!(
                "问财选股池「{}」的 {} 个代码在行情库中均无匹配（请检查问财查询结果是否含 A 股代码列，或到「问财选股」页重新查询）",
                p.pool,
                p.pool_codes.len()
            ));
        }
        logs.push((
            0,
            format!(
                "问财选股池「{}」：{} 个代码，行情库匹配 {} 只；每个调仓日只在该池内按策略打分取前 {}",
                p.pool,
                p.pool_codes.len(),
                u.len(),
                p.top
            ),
        ));
        pool_note = format!(" · 问财池:{}", p.pool);
        Some(u)
    };
    let pool_mode = universe.is_some();
    let fee = p.fee();
    let cfg = BacktestConfig {
        start,
        end,
        initial_cash: cash,
        rebalance_days: p.rebalance.max(1),
        select: SelectParams {
            top_k: p.top,
            board: if pool_mode || p.board_all {
                BoardFilter::All
            } else {
                BoardFilter::MainOnly
            },
            min_amount: if pool_mode { 0.0 } else { p.min_amount_wan * 10_000.0 },
            min_list_days: if pool_mode { 0 } else { 120 },
            exclude_st: !pool_mode,
        },
        fee,
        market_filter: filter,
        exposure: None,
    };
    let t0 = Instant::now();
    let res = match &universe {
        Some(u) => run_with_universe(&md, &strategy, &cfg, Some(u)),
        None => run(&md, &strategy, &cfg),
    };
    let bt_secs = t0.elapsed().as_secs_f64();
    let n_symbols = md.symbols.len();
    let n_days = res.dates.len();
    logs.push((
        0,
        format!("撮合完成：{} 个交易日，{} 笔成交，用时 {:.2}s", n_days, res.trades.len(), bt_secs),
    ));
    let trades = res
        .trades
        .iter()
        .map(|t| TradeRow {
            date: t.date,
            symbol: t.symbol.clone(),
            buy: matches!(t.side, Side::Buy),
            qty: t.qty,
            price: t.price,
            amount: t.amount,
            fee: t.fee,
        })
        .collect();
    let an = analysis::build(
        &md,
        &res.dates,
        &res.equity,
        &res.trades,
        res.final_positions.clone(),
        &res.metrics,
    );
    logs.push((
        0,
        format!(
            "分析完成：{} 笔往返交易，基准 {} 已对齐，个股K线 {} 只",
            an.n_round_trips,
            BENCH_CODE,
            an.charts.len()
        ),
    ));
    logs.push((
        1,
        format!(
            "回测完成 · 总收益 {} · 最大回撤 {}",
            crate::theme::fmt_pct(res.metrics.total_return),
            crate::theme::fmt_pct_plain(res.metrics.max_drawdown)
        ),
    ));
    Ok(BtOutcome {
        dates: res.dates,
        equity: res.equity,
        metrics: res.metrics,
        trades,
        analytics: an,
        load_secs,
        bt_secs,
        n_symbols,
        n_days,
        cached,
        label: format!(
            "{} · 回看{}日 · Top{} · {}日调仓{}{}",
            disp,
            p.lookback,
            p.top,
            p.rebalance,
            match p.filter {
                1 => " · 沪深300:20",
                2 => " · 沪深300:60",
                3 => " · 创业板指:20",
                _ => "",
            },
            pool_note
        ),
        strategy_disp: disp.to_string(),
        start,
        end,
        initial_cash: cash,
        commission_rate: fee.commission_rate,
        stamp_duty_rate: fee.stamp_duty_rate,
        slippage_bps: fee.slippage_bps,
        logs,
        lock_fallback,
        retry_range: if lock_fallback {
            Some((start - 400, end, index_codes.clone()))
        } else {
            None
        },
    })
}

fn do_screen(store: &Store, cache: &mut Cache, p: &ScreenParams) -> Result<ScreenOutcome, String> {
    let mut logs: Vec<(u8, String)> = Vec::new();
    let date = if p.date.trim().is_empty() {
        store
            .read_index_daily(BENCH_CODE)
            .ok()
            .and_then(|v| v.last().map(|b| b.date))
            .ok_or_else(|| "无法确定最新交易日，请填写选股日".to_string())?
    } else {
        parse_date(&p.date)
            .ok_or_else(|| format!("选股日格式应为 YYYY-MM-DD：{}", p.date))?
    };
    let (name, disp) = STRATEGIES[p.strategy];
    let strategy =
        StrategyKind::parse(name, p.lookback).ok_or_else(|| format!("未知策略 {name}"))?;
    logs.push((0, format!("选股扫描：{} · 选股日 {} · Top{}", disp, format_date(date), p.top)));
    let (md, cached, load_secs, load_source, lock_fallback) =
        ensure_data(store, cache, date - 500, date, &[], false)?;
    logs.push((
        0,
        format!(
            "行情载入完成：{} 只标的，来源：{}，用时 {:.2}s",
            md.symbols.len(),
            load_source,
            load_secs
        ),
    ));
    if lock_fallback {
        logs.push((
            1,
            format!(
                "数据库正被其他任务占用，本次已回退 Parquet 直读（载入 {:.2}s，数据为最新本地数据）；后台将自动重试并切回数据库",
                load_secs
            ),
        ));
    }
    let pool_mode = !p.pool_codes.is_empty();
    let universe: Option<std::collections::HashSet<u32>> = if pool_mode {
        let u = universe_ids(&md, &p.pool_codes);
        if u.is_empty() {
            return Err(format!(
                "问财选股池「{}」的 {} 个代码在行情库中均无匹配",
                p.pool,
                p.pool_codes.len()
            ));
        }
        logs.push((
            0,
            format!(
                "问财选股池「{}」：{} 个代码，行情库匹配 {} 只",
                p.pool,
                p.pool_codes.len(),
                u.len()
            ),
        ));
        Some(u)
    } else {
        None
    };
    let sp = SelectParams {
        top_k: p.top.max(1),
        board: if pool_mode || p.board_all {
            BoardFilter::All
        } else {
            BoardFilter::MainOnly
        },
        min_amount: if pool_mode { 0.0 } else { p.min_amount_wan * 10_000.0 },
        min_list_days: if pool_mode { 0 } else { 120 },
        exclude_st: !pool_mode,
    };
    let targets = strategy.select_in(&md, date, &sp, universe.as_ref());
    let rows = targets
        .iter()
        .enumerate()
        .map(|(i, (id, w))| {
            let sym = md.symbols[*id as usize].clone();
            let s = md.series[*id as usize].as_ref();
            let close = s.and_then(|s| s.close_at(date)).unwrap_or(f64::NAN);
            let amount = s.and_then(|s| s.avg_amount(date, 20)).unwrap_or(f64::NAN);
            let mv = md.mv.get(&(*id, date)).copied().unwrap_or(f64::NAN);
            let ret = s
                .map(|s| {
                    let lb = p.lookback.max(1) as usize;
                    s.ret(date, lb).unwrap_or(f64::NAN)
                })
                .unwrap_or(f64::NAN);
            ScreenRow {
                rank: i + 1,
                symbol: sym,
                weight: *w,
                close,
                amount,
                mv,
                ret,
            }
        })
        .collect::<Vec<_>>();
    logs.push((1, format!("选股完成：{} 只入选，等权目标权重", rows.len())));
    Ok(ScreenOutcome {
        date,
        rows,
        secs: load_secs,
        cached,
        label: format!(
            "{} · 回看{}日 · Top{}{}",
            disp,
            p.lookback,
            p.top,
            if pool_mode {
                format!(" · 问财池:{}", p.pool)
            } else {
                String::new()
            }
        ),
        logs,
        lock_fallback,
        retry_range: if lock_fallback {
            Some((date - 500, date, Vec::new()))
        } else {
            None
        },
    })
}

fn build_info(store: &Store, root: &str) -> DataInfo {
    let t0 = Instant::now();
    let mut logs: Vec<(u8, String)> = Vec::new();
    logs.push((0, format!("数据体检：{}", root)));
    let mut info = DataInfo {
        root: root.to_string(),
        version: "-".into(),
        years: Vec::new(),
        n_days: 0,
        first_day: None,
        last_day: None,
        n_securities: 0,
        n_st: 0,
        index_info: Vec::new(),
        secs: 0.0,
        error: None,
        logs: Vec::new(),
    };
    info.version = store.manifest_version().unwrap_or_else(|e| format!("读取失败: {e:#}"));
    info.years = store.daily_years();
    for code in [BENCH_CODE, "000905.SH", "000001.SH", "399001.SZ", "399006.SZ"] {
        if let Ok(v) = store.read_index_daily(code) {
            if !v.is_empty() {
                info.index_info.push((code.to_string(), v.len(), v.last().map(|b| b.date)));
            }
        }
    }
    // 最新交易日以实际行情为准：优先基准指数最后一根日线，否则取各指数中最晚的日期。
    // trade_calendar.parquet 可能预置了未来日期（如 2027-12-31），不能直接取 cal.last()。
    let data_last = info
        .index_info
        .iter()
        .find(|(code, _, _)| code == BENCH_CODE)
        .and_then(|(_, _, d)| *d)
        .or_else(|| info.index_info.iter().filter_map(|(_, _, d)| *d).max());
    // 备用源（ext_data/spare_daily，t85）可能已补到比主数据更晚的交易日，体检日期取二者较新者。
    let spare_last = qrealtime::daily::spare_latest_date(std::path::Path::new(root))
        .as_deref()
        .and_then(qcore::parse_date);
    if let Some(sp) = spare_last {
        if data_last.map(|d| sp > d).unwrap_or(true) {
            logs.push((
                1,
                format!(
                    "备用源 ext_data/spare_daily 已补至 {}（晚于主数据，最新交易日按备用源取）",
                    format_date(sp)
                ),
            ));
        }
    }
    let data_last = match (data_last, spare_last) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (None, Some(b)) => Some(b),
        (a, _) => a,
    };
    match store.read_calendar() {
        Ok(cal) => {
            info.first_day = cal.first().copied();
            match data_last {
                Some(last) => {
                    info.last_day = Some(last);
                    info.n_days = cal.iter().filter(|d| **d <= last).count();
                    if let Some(&cal_last) = cal.last() {
                        if cal_last > last {
                            logs.push((
                                1,
                                format!(
                                    "交易日历预置至 {}，最新交易日按实际行情取 {}（{} 个交易日）",
                                    format_date(cal_last),
                                    format_date(last),
                                    info.n_days
                                ),
                            ));
                        }
                    }
                }
                None => {
                    info.last_day = cal.last().copied();
                    info.n_days = cal.len();
                }
            }
        }
        Err(e) => {
            info.error = Some(format!("读取交易日历失败: {e:#}"));
            info.last_day = data_last;
        }
    }
    match store.read_securities_master() {
        Ok(v) => info.n_securities = v.len(),
        Err(e) => {
            if info.error.is_none() {
                info.error = Some(format!("读取证券主表失败: {e:#}"));
            }
        }
    }
    match store.read_st_history() {
        Ok(v) => info.n_st = v.len(),
        Err(_) => {}
    }
    info.secs = t0.elapsed().as_secs_f64();
    logs.push((1, format!("数据体检完成，用时 {:.2}s", info.secs)));
    info.logs = logs;
    info
}

/// 启动时后台自动推进预测账本（独立线程调用；与手动滚动验证共用同一逻辑，不写历史）。
pub fn walkforward_auto(root: &str) -> Result<WfOutcome, String> {
    let store = Store::new(root);
    let mut cache: Cache = None;
    do_walkforward(&store, &mut cache, root)
}

/// 滚动验证（walk-forward）：读取最新数据版本，按「当时信息预测 → 后续验证 → 据此改进」
/// 推进预测账本；数据未推进时不写新版本，历史预测与评分永不改写。
fn do_walkforward(store: &Store, cache: &mut Cache, root: &str) -> Result<WfOutcome, String> {
    let mut logs: Vec<(u8, String)> = Vec::new();
    let end = store
        .read_index_daily(BENCH_CODE)
        .ok()
        .and_then(|v| v.last().map(|b| b.date))
        .ok_or_else(|| "未能读取基准指数日线，无法确定最新交易日".to_string())?;
    let cfg = WfConfig::default();
    let train_start = parse_date(&format!("{:04}-01-01", cfg.start_year - cfg.train_years))
        .ok_or_else(|| "起始年份非法".to_string())?;
    let load_start = train_start - 400;
    logs.push((
        0,
        format!(
            "预测账本推进：样本数据截至 {} · 候选参数 {} 组 · 训练{}年 / 测试{}年 / 步长{}年 · 起始年 {}",
            format_date(end),
            cfg.grid.len(),
            cfg.train_years,
            cfg.test_years,
            cfg.step_years,
            cfg.start_year
        ),
    ));
    let (md, cached, load_secs, load_source, _lock_fallback) =
        ensure_data(store, cache, load_start, end, &[BENCH_CODE.to_string()], true)?;
    logs.push((
        0,
        format!(
            "行情载入：{} 只标的 · {} 个交易日 · {} · {:.2}s",
            md.symbols.len(),
            md.day_symbols.len(),
            if cached { "命中内存缓存" } else { load_source.as_str() },
            load_secs
        ),
    ));
    let dv = DataVersion {
        data_dir: root.to_string(),
        last_date: format_date(end),
        n_days: md.day_symbols.len(),
        n_symbols: md.symbols.len(),
    };
    let ledger_dir = ledger_dir_for(&cfg.pool_id);
    let existing = load_latest_ledger(&ledger_dir).map(|(_, l)| l);
    let t0 = Instant::now();
    let mut ledger = advance_with(&md, &cfg, existing.clone(), &dv, Some(store), |msg| {
        logs.push((0, msg.to_string()))
    });
    let secs = t0.elapsed().as_secs_f64();
    let changed = match &existing {
        Some(old) => ledger_changed(old, &ledger),
        None => true,
    };
    if changed {
        let path = save_new_version(&ledger_dir, &mut ledger)
            .map_err(|e| format!("写入预测账本失败: {e:#}"))?;
        logs.push((
            1,
            format!(
                "账本新版本 v{}（parent={:?}）→ {}；旧版本、历史预测与评分均未改动",
                ledger.version,
                ledger.parent_version,
                path.display()
            ),
        ));
    } else {
        logs.push((
            0,
            format!(
                "数据未推进：账本保持 v{}，历史预测与评分未被改写",
                ledger.version
            ),
        ));
    }
    let s = &ledger.summary;
    logs.push((
        1,
        format!(
            "预测 {} 条（已结算 {} / 待验证 {}）· OOS {} ~ {} · OOS 总收益 {:+.2}% · 超额 {:+.2}%",
            s.n_predictions,
            s.n_settled,
            s.n_pending,
            s.oos_start.clone().unwrap_or_else(|| "-".into()),
            s.oos_end.clone().unwrap_or_else(|| "-".into()),
            s.total_return * 100.0,
            s.excess_total * 100.0
        ),
    ));
    let version = ledger.version;
    let parent = ledger.parent_version;
    Ok(WfOutcome {
        ledger,
        ledger_dir: ledger_dir.display().to_string(),
        version,
        parent,
        changed,
        logs,
        secs,
        cached,
        load_secs,
    })
}

// ==================== 虚拟资金池后台任务 ====================

/// 虚拟资金池后台任务：全部走 `qpaper` 的 DuckDB 账本（`.cache/paper.duckdb`），
/// 行情用本地快照 / DuckDB 分片库缓存（`open_data_store_at` → `load_snapshot_or_db`，不回退 Parquet）。
fn do_paper(job: crate::paper::PaperJob, root: &str) -> Result<crate::paper::PaperOutcome, String> {
    use crate::paper::{PaperJob, PaperOp, PaperOutcome};
    use qpaper::{
        create_pool, restore_pool, run_pools_at,
        update_pool_config, PaperStore, RunRequest,
    };
    use std::path::Path;

    let t0 = Instant::now();
    let store = PaperStore::open_default().map_err(|e| format!("打开虚拟资金池账本失败: {e:#}"))?;
    let data_root = if root.trim().is_empty() {
        None
    } else {
        Some(Path::new(root))
    };
    let mut out = PaperOutcome {
        db_path: store.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut want_pool = String::new();

    match job {
        PaperJob::Refresh { pool_id } => {
            want_pool = pool_id;
            out.message = "已刷新（账本只追加，不重写历史）".into();
        }
        PaperJob::Run { pool_ids, pool_id } => {
            let req = RunRequest {
                pool_ids,
                end: None,
            };
            let rep = run_pools_at(&store, &req, data_root)
                .map_err(|e| format!("执行虚拟调仓失败: {e:#}"))?;
            paper_absorb(&rep, &mut out);
            out.message = if let Some(reason) = &rep.skipped_reason {
                format!("未执行：{reason}")
            } else if out.ran {
                format!(
                    "已执行 {} 个池 · 推进到 {} · 数据源 {} · 行情载入 {:.2}s · 执行 {:.2}s",
                    rep.reports.len(),
                    rep.latest_data_date,
                    rep.data_source,
                    rep.load_secs,
                    rep.run_secs
                )
            } else {
                format!(
                    "已是最新（{}），无新交易日可推进（幂等，不重复下单）",
                    rep.latest_data_date
                )
            };
            want_pool = pool_id;
        }
        PaperJob::Auto { pool_id, trigger } => {
            // 自动模式入口：开关打开才执行（读取账本库 paper_auto_state）；同一交易日幂等。
            let rep = qpaper::daily_auto_check(&store, data_root, trigger)
                .map_err(|e| format!("每日自动任务失败: {e:#}"))?;
            paper_absorb_daily(&rep, &mut out);
            want_pool = pool_id;
        }
        PaperJob::Daily { pool_id } => {
            // 手动触发每日自动任务（忽略自动开关）。
            let rep = qpaper::daily_tick(&store, data_root, qpaper::daily::TRIGGER_MANUAL)
                .map_err(|e| format!("每日自动任务失败: {e:#}"))?;
            paper_absorb_daily(&rep, &mut out);
            want_pool = pool_id;
        }
        PaperJob::SetAuto { on, pool_id } => {
            qpaper::set_auto_enabled(&store, on)
                .map_err(|e| format!("保存自动模式开关失败: {e:#}"))?;
            crate::paper::save_auto_flag(on);
            out.auto = Some(on);
            out.message = if on {
                "自动模式已开启：应用启动/数据同步后自动检查数据更新并执行每日自动任务".into()
            } else {
                "自动模式已关闭：仍可手动执行每日自动任务".into()
            };
            want_pool = pool_id;
        }
        PaperJob::Op { op, pool_id } => {
            let res: Result<String, String> = match op {
                PaperOp::Create(cfg) => create_pool(&store, &cfg)
                    .map(|p| {
                        want_pool = p.pool_id.clone();
                        format!(
                            "已创建资金池 {}（{}）· 初始资金 {} 元",
                            p.pool_id,
                            p.config.name,
                            crate::theme::fmt_yuan(p.config.initial_capital)
                        )
                    })
                    .map_err(|e| format!("{e:#}")),
                PaperOp::Edit { pool_id, cfg } => update_pool_config(&store, &pool_id, &cfg)
                    .map(|p| format!("已更新资金池 {}（{}）", p.pool_id, p.config.name))
                    .map_err(|e| format!("{e:#}")),
                PaperOp::Start => qpaper::start_pool(&store, &pool_id)
                    .map(|_| format!("资金池 {pool_id} 已启动（数据更新后自动调仓）"))
                    .map_err(|e| format!("{e:#}")),
                PaperOp::Stop => qpaper::stop_pool(&store, &pool_id)
                    .map(|_| format!("资金池 {pool_id} 已停止"))
                    .map_err(|e| format!("{e:#}")),
                PaperOp::Archive => qpaper::archive_pool(&store, &pool_id)
                    .map(|_| format!("资金池 {pool_id} 已归档（历史账本保留）"))
                    .map_err(|e| format!("{e:#}")),
                PaperOp::Restore => restore_pool(&store, &pool_id)
                    .map(|_| format!("资金池 {pool_id} 已恢复为已停止"))
                    .map_err(|e| format!("{e:#}")),
                PaperOp::Reset => qpaper::reset_pool(&store, &pool_id)
                    .map(|_| format!("资金池 {pool_id} 已重置（账本清空，现金恢复初始资金）"))
                    .map_err(|e| format!("{e:#}")),
                PaperOp::Delete => store
                    .delete_pool(&pool_id)
                    .map(|_| format!("资金池 {pool_id} 已删除"))
                    .map_err(|e| format!("{e:#}")),
            };
            out.message = res?;
            if want_pool.is_empty() {
                want_pool = pool_id;
            }
        }
    }

    out.summaries = store
        .list_summaries()
        .map_err(|e| format!("读取资金池列表失败: {e:#}"))?;
    if want_pool.is_empty() || !out.summaries.iter().any(|s| s.pool.pool_id == want_pool) {
        want_pool = out
            .summaries
            .first()
            .map(|s| s.pool.pool_id.clone())
            .unwrap_or_default();
    }
    out.selected = want_pool.clone();
    if !want_pool.is_empty() {
        out.detail = store
            .detail(&want_pool)
            .map_err(|e| format!("读取资金池详情失败: {e:#}"))?;
    }
    out.secs = t0.elapsed().as_secs_f64();
    out.auto = store.auto_state().ok().map(|s| s.enabled);
    out.daily = qpaper::daily::daily_status(&store, data_root).ok();
    Ok(out)
}

/// 把每日自动任务结果写入回传结构：状态 / 说明 / 日志 / 数据源 / 候选名单，以及池执行明细。
fn paper_absorb_daily(rep: &qpaper::DailyReport, out: &mut crate::paper::PaperOutcome) {
    out.latest_data_date = rep.data_date.clone();
    out.secs = rep.secs;
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "每日自动任务（{}）· 状态 {} · 数据日 {} · 池 {}/{} 执行 · 候选 {} 只 · 耗时 {:.2}s",
        rep.trigger,
        rep.status,
        if rep.data_date.is_empty() { "-" } else { &rep.data_date },
        rep.pools_run,
        rep.pools_total,
        rep.n_candidates,
        rep.secs
    ));
    if let Some(b) = &rep.batch {
        paper_absorb(b, out);
        lines.extend(out.logs.iter().cloned());
        out.ran = true;
    } else {
        out.logs = lines.clone();
    }
    lines.extend(rep.logs.iter().cloned());
    out.logs = lines;
    out.message = if rep.message.is_empty() {
        format!("每日自动任务：{}（{}）", rep.status, rep.trigger)
    } else {
        format!("每日自动任务[{}]：{}", rep.status, rep.message)
    };
    if !rep.data_source.is_empty() {
        out.data_source = rep.data_source.clone();
    }
}

/// 把批量执行结果写入回传结构：数据源 / 耗时 / 逐池明细行 + 日志。
fn paper_absorb(rep: &qpaper::BatchReport, out: &mut crate::paper::PaperOutcome) {
    out.data_source = rep.data_source.clone();
    out.load_secs = rep.load_secs;
    out.latest_data_date = rep.latest_data_date.clone();
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "数据源 {} · 最新交易日 {} · 行情载入 {:.2}s · 执行 {:.2}s",
        rep.data_source, rep.latest_data_date, rep.load_secs, rep.run_secs
    ));
    for r in &rep.reports {
        lines.push(format!(
            "[{}] {} · 推进 {} 日（{} → {}）· 委托 {} / 成交 {} / 未成交 {} · 净值 {:.4} · 收益 {:+.2}% · {}",
            r.pool_id,
            r.name,
            r.days_processed,
            if r.from_date.is_empty() { "-" } else { &r.from_date },
            if r.to_date.is_empty() { "-" } else { &r.to_date },
            r.n_orders,
            r.n_filled,
            r.n_rejected,
            r.nav,
            r.total_return * 100.0,
            r.message
        ));
        out.ran = out.ran || r.days_processed > 0;
    }
    for l in &rep.logs {
        lines.push(l.clone());
    }
    out.logs = lines;
}
