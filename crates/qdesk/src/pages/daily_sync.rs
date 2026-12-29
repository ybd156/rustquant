//! 数据管理 → 日线新鲜度检查与腾讯备用源增量同步（ext_data/spare_daily）。
//!
//! 设计要点：
//! - 备用源日线落在 `<data_root>/ext_data/spare_daily/daily_YYYYMMDD.parquet`，由腾讯行情快照
//!   （最新交易日，含成交额/涨跌停/股本市值）或腾讯 K 线（最近 N 日，OHLCV 估算）写入；
//! - 回测/选股载入行情时由 qengine 自动叠加备用源（覆盖同一交易日、追加新交易日），
//!   不依赖主数据（夸克网盘/上游）当日是否更新；
//! - 后台线程执行检查与拉取，界面永不阻塞；完成后置位 `need_refresh` 触发数据体检刷新；
//! - 自动补齐：`auto_sync` 开启且检查到本地日线滞后（Lag）时自动拉取腾讯快照，每日最多一次；
//! - 配置存放在 `<workspace>/.cache/settings.json` 的 `daily_sync` 段。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Color32, RichText, Vec2};

use qrealtime::daily::{
    backfill_kline, backfill_snapshot, check_freshness, DailyFreshness, FreshnessState,
};
use qrealtime::{HttpClient, HttpConfig};

use super::kv;
use crate::theme::*;

// ==================== DB 优先的新鲜度检查 ====================

/// DB 优先的本地日线最新交易日：从分片库 `daily` 分片取最近两年窗口的 `max(date)`。
/// 库未建立/无日线分片/读取失败时返回 `None`（调用方回退 qrealtime 的原始 parquet 结果）。
fn db_local_daily_last(root: &Path) -> Option<String> {
    let store = qdata::Store::new(root.to_path_buf());
    let db_path = store.db_dir();
    let db = qdata::db::Db::open_readonly(&db_path).ok()?;
    if !db.has_dataset("daily") {
        return None;
    }
    let today = qcore::parse_date(&super::quark::today_str())?;
    // 回看两年窗口（覆盖周末/长假/数据略滞后）；daily_range 按 date BETWEEN 过滤，开销很小。
    let d = db.daily_range(today - 730, today + 2).ok()?;
    let last = d.date.iter().copied().max()?;
    Some(qcore::format_date(last))
}

/// 交易日历 DB 优先（`Store::read_calendar`：分片库 `calendar` → 原始 parquet），
/// 转成 `qrealtime::TradeDay`（只保留交易日，`is_open=true`）。
fn db_trade_calendar(root: &Path) -> Option<Vec<qrealtime::TradeDay>> {
    let store = qdata::Store::new(root.to_path_buf());
    let days = store.read_calendar().ok()?;
    if days.is_empty() {
        return None;
    }
    Some(
        days.into_iter()
            .map(|d| qrealtime::TradeDay {
                date: qcore::format_date(d),
                is_open: true,
                ..Default::default()
            })
            .collect(),
    )
}

/// 日线新鲜度检查（DB 优先）：本地最新交易日与交易日历先取分片库，库不可用时保留
/// `qrealtime::daily::check_freshness` 的原始 parquet 口径；DB-only 下不再误报
/// 「未找到本地 stock/1d 日线」/「读取交易日历失败」。
fn check_freshness_db_first(root: &Path, now_ts: i64) -> DailyFreshness {
    let mut f = check_freshness(root, now_ts);
    let local_db = db_local_daily_last(root);
    let cal_db = db_trade_calendar(root);
    if local_db.is_none() && cal_db.is_none() {
        return f;
    }
    if let Some(local) = &local_db {
        f.local_last_date = Some(local.clone());
    }
    let local_ref = f.local_last_date.clone();
    if let Some(cal) = cal_db.as_deref() {
        let (expected, lag, state) =
            qrealtime::daily::freshness_from(local_ref.as_deref(), cal, now_ts);
        f.expected_last_date = expected;
        f.lag_trading_days = lag;
        f.state = state;
        f.note = match state {
            FreshnessState::Fresh => "本地日线已包含预期最新交易日".into(),
            FreshnessState::Lag => {
                format!("本地日线落后 {lag} 个交易日，可一键补齐（腾讯快照/K线）")
            }
            FreshnessState::Unknown => {
                if f.local_last_date.is_none() {
                    "分片库与原始 stock/1d 均未找到日线".into()
                } else {
                    "缺少交易日历或当前日期不在日历范围内".into()
                }
            }
        };
    } else if local_db.is_some()
        && f.state == FreshnessState::Unknown
        && f.note.contains("stock/1d")
    {
        f.note = "分片库有日线，但交易日历不可用，无法判断是否最新".into();
    }
    f
}

/// 供夸克自动调度使用：本地日线是否落后于预期最新交易日（DB 优先，DB-only 下也准确）。
pub(crate) fn is_data_lagging(root: &Path) -> bool {
    check_freshness_db_first(root, qrealtime::time::now_unix()).state == FreshnessState::Lag
}

/// 界面日志保留的最大行数。
const LOG_MAX: usize = 200;
/// 自动检查间隔（秒）。
const CHECK_INTERVAL_SECS: u64 = 30;
/// 自动检查节流：两次检查至少间隔（秒）。
const MIN_CHECK_GAP_SECS: u64 = 60;

// ==================== 配置（settings.json 的 daily_sync 段） ====================

#[derive(Clone)]
struct DailySyncCfg {
    auto_sync: bool,
    last_auto_date: String,
    last_run_at: String,
    last_summary: String,
}

impl Default for DailySyncCfg {
    fn default() -> Self {
        Self {
            auto_sync: true,
            last_auto_date: String::new(),
            last_run_at: String::new(),
            last_summary: String::new(),
        }
    }
}

fn load_cfg() -> DailySyncCfg {
    let mut cfg = DailySyncCfg::default();
    let Ok(text) = std::fs::read_to_string(super::quark::settings_path()) else {
        return cfg;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return cfg;
    };
    let Some(e) = v.get("daily_sync") else {
        return cfg;
    };
    if let Some(b) = e.get("auto_sync").and_then(|x| x.as_bool()) {
        cfg.auto_sync = b;
    }
    let s = |k: &str| e.get(k).and_then(|x| x.as_str()).map(|x| x.trim().to_string());
    if let Some(x) = s("last_auto_date") {
        cfg.last_auto_date = x;
    }
    if let Some(x) = s("last_run_at") {
        cfg.last_run_at = x;
    }
    if let Some(x) = s("last_summary") {
        cfg.last_summary = x;
    }
    cfg
}

/// 只改写 settings.json 的 `daily_sync` 段，保留其它段不动。
fn save_cfg(cfg: &DailySyncCfg) {
    let path = super::quark::settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut root = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let Some(obj) = root.as_object_mut() else {
        return;
    };
    obj.insert(
        "daily_sync".to_string(),
        serde_json::json!({
            "auto_sync": cfg.auto_sync,
            "last_auto_date": cfg.last_auto_date,
            "last_run_at": cfg.last_run_at,
            "last_summary": cfg.last_summary,
        }),
    );
    if let Ok(text) = serde_json::to_string_pretty(&root) {
        let _ = std::fs::write(&path, text);
    }
}

// ==================== 后台任务消息与状态 ====================

enum Msg {
    Log(String),
    Progress(usize, usize),
    Freshness(DailyFreshness),
    Done(Result<String, String>),
}

struct DailySyncState {
    ctx: egui::Context,
    cfg: DailySyncCfg,
    /// 正在执行的后台任务标签（None 表示空闲）。
    busy: Option<String>,
    scan_busy: bool,
    rx: Option<Receiver<Msg>>,
    log: Vec<String>,
    message: Option<(bool, String)>,
    freshness: Option<DailyFreshness>,
    checked_at: String,
    last_check: Option<Instant>,
    progress: (usize, usize),
    need_refresh: bool,
    root_hint: String,
}

impl DailySyncState {
    fn push_log(&mut self, text: String) {
        self.log.push(format!("{} {}", clock(), text));
        let len = self.log.len();
        if len > LOG_MAX {
            self.log.drain(0..len - LOG_MAX);
        }
    }

    fn root_path(&self) -> PathBuf {
        if self.root_hint.trim().is_empty() {
            qcore::resolve_data_root(None).path
        } else {
            PathBuf::from(self.root_hint.trim())
        }
    }

    fn is_busy(&self) -> bool {
        self.busy.is_some() || self.scan_busy
    }

    fn poll(&mut self) {
        let mut msgs = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(m) = rx.try_recv() {
                msgs.push(m);
            }
        }
        if msgs.is_empty() {
            return;
        }
        let mut auto_trigger = false;
        let mut rescan = false;
        for m in msgs {
            match m {
                Msg::Log(line) => self.push_log(line),
                Msg::Progress(done, total) => {
                    self.progress = (done, total);
                }
                Msg::Freshness(f) => {
                    self.scan_busy = false;
                    self.rx = None;
                    self.last_check = Some(Instant::now());
                    self.checked_at = super::quark::now_stamp();
                    let lag = f.state == FreshnessState::Lag;
                    self.freshness = Some(f);
                    if lag {
                        auto_trigger = true;
                    }
                }
                Msg::Done(res) => {
                    self.busy = None;
                    self.rx = None;
                    self.progress = (0, 0);
                    match res {
                        Ok(desc) => {
                            self.cfg.last_run_at = super::quark::now_stamp();
                            self.cfg.last_summary = desc.clone();
                            save_cfg(&self.cfg);
                            self.need_refresh = true;
                            let line = format!("补齐完成：{desc}");
                            self.push_log(line.clone());
                            self.message = Some((true, line));
                            rescan = true;
                        }
                        Err(e) => {
                            let line = format!("补齐失败：{e}");
                            self.push_log(line.clone());
                            self.message = Some((false, line));
                        }
                    }
                }
            }
        }
        if auto_trigger && self.cfg.auto_sync && !self.is_busy() {
            let today = super::quark::today_str();
            if self.cfg.last_auto_date != today {
                self.cfg.last_auto_date = today.clone();
                save_cfg(&self.cfg);
                let root = self.root_path();
                self.push_log(format!("检测到本地日线滞后，自动触发腾讯快照补齐（{today}）"));
                self.start_backfill(root, None, "自动");
            }
        }
        if rescan && !self.is_busy() {
            self.start_scan();
        }
    }

    fn start_scan(&mut self) {
        if self.is_busy() {
            return;
        }
        let root = self.root_path();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.scan_busy = true;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let f = check_freshness_db_first(&root, qrealtime::time::now_unix());
            let _ = tx.send(Msg::Freshness(f));
            ctx.request_repaint();
        });
    }

    /// `days = None`：腾讯快照补最新交易日；`Some(n)`：腾讯 K 线补最近 n 个交易日。
    fn start_backfill(&mut self, root: PathBuf, days: Option<usize>, reason: &str) {
        if self.is_busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let label = match days {
            None => "腾讯快照",
            Some(_) => "腾讯K线",
        };
        self.busy = Some(label.to_string());
        self.progress = (0, 0);
        self.message = None;
        self.log.clear();
        self.push_log(match days {
            None => format!("开始补齐最新日线（{reason}，腾讯快照）：{}", root.display()),
            Some(n) => format!(
                "开始补齐最近 {n} 个交易日（{reason}，腾讯 K 线，较慢）：{}",
                root.display()
            ),
        });
        let ctx = self.ctx.clone();
        let tx_log = tx.clone();
        std::thread::spawn(move || {
            let client = HttpClient::new(HttpConfig {
                timeout: Duration::from_secs(15),
                retries: 1,
                ..HttpConfig::default()
            })
            .unwrap_or_else(|_| HttpClient::default_client());
            let last_emit = AtomicUsize::new(0);
            let progress = |done: usize, total: usize| {
                // 进度节流：每 250 只或结束时发一次，避免消息风暴。
                let prev = last_emit.load(Ordering::Relaxed);
                if done >= total || done >= prev + 250 {
                    last_emit.store(done, Ordering::Relaxed);
                    let _ = tx.send(Msg::Progress(done, total));
                    ctx.request_repaint();
                }
            };
            let res = match days {
                None => backfill_snapshot(&root, &client, &progress),
                Some(n) => backfill_kline(&root, &client, n, &progress),
            };
            let out = match res {
                Ok(rep) => {
                    for note in &rep.notes {
                        let _ = tx_log.send(Msg::Log(note.clone()));
                    }
                    if rep.failed > 0 {
                        let _ = tx_log.send(Msg::Log(format!("失败 {} 批（已跳过）", rep.failed)));
                    }
                    for d in &rep.days {
                        let _ = tx_log.send(Msg::Log(format!(
                            "{} 写入 {} 行（{}，{}）",
                            d.date, d.rows, d.source, d.quality
                        )));
                    }
                    Ok(format!(
                        "{} 行 · {} 个交易日 · 最新 {} · 耗时 {:.1}s",
                        rep.rows,
                        rep.days.len(),
                        rep.latest_date.clone().unwrap_or_else(|| "-".into()),
                        rep.elapsed_secs
                    ))
                }
                Err(e) => Err(format!("{e:#}")),
            };
            let _ = tx.send(Msg::Done(out));
            ctx.request_repaint();
        });
    }
}

static DAILY: OnceLock<Mutex<DailySyncState>> = OnceLock::new();

fn state() -> Option<&'static Mutex<DailySyncState>> {
    DAILY.get()
}

fn scheduler_loop(ctx: egui::Context) {
    loop {
        std::thread::sleep(Duration::from_secs(CHECK_INTERVAL_SECS));
        auto_tick(&ctx);
    }
}

fn auto_tick(ctx: &egui::Context) {
    let Some(m) = state() else {
        return;
    };
    let Ok(mut st) = m.lock() else {
        return;
    };
    st.poll();
    let due = st
        .last_check
        .map(|t| t.elapsed().as_secs() >= MIN_CHECK_GAP_SECS)
        .unwrap_or(true);
    if !st.is_busy() && due {
        st.start_scan();
    }
    if st.is_busy() {
        ctx.request_repaint();
    }
}

// ==================== 对外接口 ====================

/// 启动日线新鲜度状态与后台调度线程（幂等；由 `quark::ensure_started` 在应用启动时调用一次）。
pub fn ensure_started(ctx: &egui::Context) {
    if DAILY.get().is_some() {
        return;
    }
    let st = DailySyncState {
        ctx: ctx.clone(),
        cfg: load_cfg(),
        busy: None,
        scan_busy: false,
        rx: None,
        log: Vec::new(),
        message: None,
        freshness: None,
        checked_at: String::new(),
        last_check: None,
        progress: (0, 0),
        need_refresh: false,
        root_hint: String::new(),
    };
    if DAILY.set(Mutex::new(st)).is_err() {
        return;
    }
    // 启动后立即检查一次新鲜度（后台线程），不必等 30 秒。
    if let Some(m) = DAILY.get() {
        if let Ok(mut st) = m.lock() {
            st.start_scan();
        }
    }
    let ctx2 = ctx.clone();
    std::thread::spawn(move || scheduler_loop(ctx2));
}

/// 补齐/刷新完成后是否需要重新体检数据（读取并清除标记）。
pub fn take_need_refresh() -> bool {
    match state() {
        Some(m) => match m.lock() {
            Ok(mut st) => {
                let v = st.need_refresh;
                st.need_refresh = false;
                v
            }
            Err(_) => false,
        },
        None => false,
    }
}

// ==================== 界面 ====================

/// 数据管理页的「日线新鲜度与备用源同步」卡片。
pub fn view(ui: &mut egui::Ui, root: &str, last_day: Option<i32>) {
    let Some(m) = state() else {
        return;
    };
    let Ok(mut st) = m.lock() else {
        return;
    };
    st.poll();
    if st.root_hint != root {
        st.root_hint = root.to_string();
    }
    if st.freshness.is_none() && !st.is_busy() {
        st.start_scan();
    }

    let mut do_snapshot = false;
    let mut do_kline = false;
    let mut do_scan = false;

    card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            section_title(ui, "日线新鲜度与备用源同步");
            ui.label(
                RichText::new("腾讯行情备用源 · ext_data/spare_daily（选股/回测增量补齐）")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            let (ptext, pcolor): (&str, Color32) = if let Some(b) = &st.busy {
                (b.as_str(), STATUS_BUSY)
            } else if st.scan_busy {
                ("检查中…", STATUS_BUSY)
            } else {
                match st.freshness.as_ref().map(|f| f.state) {
                    Some(FreshnessState::Fresh) => ("日线最新", ACCENT),
                    Some(FreshnessState::Lag) => ("日线滞后", UP),
                    _ => ("状态未知", FAINT),
                }
            };
            pill(ui, ptext, pcolor);
        });
        ui.add_space(6.0);

        match &st.freshness {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("正在检查本地日线最新交易日与备用源状态…")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                });
            }
            Some(f) => {
                let local = f.local_last_date.clone().unwrap_or_else(|| "-".into());
                let expected = f.expected_last_date.clone().unwrap_or_else(|| "-".into());
                let spare = f.spare_last_date.clone().unwrap_or_else(|| "-".into());
                let spare_desc = if f.spare_last_date.is_some() {
                    format!(
                        "{} · {} 行 · 上次 {}",
                        spare,
                        f.spare_rows,
                        if f.spare_updated_at.is_empty() {
                            "-"
                        } else {
                            f.spare_updated_at.as_str()
                        }
                    )
                } else {
                    "尚未同步".to_string()
                };
                kv(ui, "本地日线最新", &local);
                kv(ui, "预期最新交易日", &expected);
                kv(ui, "备用源最新", &spare_desc);
                kv(
                    ui,
                    "检查结果",
                    &format!(
                        "{}（滞后 {} 个交易日；检查于 {}）",
                        f.note,
                        f.lag_trading_days,
                        if st.checked_at.is_empty() {
                            "-"
                        } else {
                            st.checked_at.as_str()
                        }
                    ),
                );
                if let Some(ld) = last_day {
                    if local != "-" && local != qcore::format_date(ld) {
                        ui.label(
                            RichText::new(format!(
                                "数据体检最新交易日：{}（按指数/日线实际数据取）",
                                qcore::format_date(ld)
                            ))
                            .size(FS_MICRO)
                            .color(FAINT),
                        );
                    }
                }
                for note in f.spare_notes.iter().take(3) {
                    ui.label(RichText::new(note.as_str()).size(FS_MICRO).color(FAINT));
                }
            }
        }
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let mut on = st.cfg.auto_sync;
            if ui
                .checkbox(
                    &mut on,
                    RichText::new("自动补齐（本地日线滞后时自动拉取腾讯快照，每日一次）")
                        .size(FS_SMALL)
                        .color(TEXT),
                )
                .changed()
            {
                st.cfg.auto_sync = on;
                save_cfg(&st.cfg);
            }
        });
        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let busy = st.is_busy();
            let label = if st.busy.as_deref() == Some("腾讯快照") {
                "补齐中…"
            } else {
                "一键补最新日线（腾讯快照）"
            };
            if primary_button_sized(ui, label, !busy, 190.0, 30.0) {
                do_snapshot = true;
            }
            let klabel = if st.busy.as_deref() == Some("腾讯K线") {
                "补齐中…"
            } else {
                "补最近 3 日（腾讯K线，较慢）"
            };
            if ghost_button(ui, klabel) && !busy {
                do_kline = true;
            }
            let slabel = if st.scan_busy { "检查中…" } else { "重新检查" };
            if ghost_button(ui, slabel) && !busy {
                do_scan = true;
            }
            if let Some((ok, text)) = &st.message {
                let color = if *ok { ACCENT } else { UP };
                ui.label(RichText::new(text.as_str()).size(FS_SMALL).color(color));
            }
        });

        if st.busy.is_some() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                let (done, total) = st.progress;
                let text = if total > 0 {
                    format!("正在后台拉取腾讯行情（{done}/{total}），可继续其它操作…")
                } else {
                    "正在后台拉取腾讯行情，可继续其它操作…".to_string()
                };
                ui.label(RichText::new(text).size(FS_SMALL).color(ACCENT));
            });
        }

        if !st.log.is_empty() {
            ui.add_space(6.0);
            hairline_soft(ui);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("同步日志").size(FS_SMALL).color(MUTED));
                ui.label(
                    RichText::new(format!("最新在上 · 共 {} 行", st.log.len()))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            egui::ScrollArea::vertical()
                .id_salt("daily_sync_log")
                .max_height(140.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for line in st.log.iter().rev() {
                        ui.add(egui::Label::new(mono(line.as_str(), 11.0, TEXT)).wrap());
                    }
                });
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new("说明：备用源落库 <数据目录>/ext_data/spare_daily/daily_YYYYMMDD.parquet（腾讯快照含成交额/涨跌停/股本市值，K线为 OHLCV 估算）；回测/选股载入行情时自动叠加（覆盖同一交易日、追加新交易日），不依赖主数据当日更新。配置保存在 .cache/settings.json 的 daily_sync 段。")
                .size(FS_MICRO)
                .color(FAINT),
        );
    });

    if do_snapshot || do_kline {
        st.cfg.last_auto_date = super::quark::today_str();
        save_cfg(&st.cfg);
        let root_path = if root.trim().is_empty() {
            qcore::resolve_data_root(None).path
        } else {
            PathBuf::from(root)
        };
        if do_snapshot {
            st.start_backfill(root_path, None, "手动");
        } else {
            st.start_backfill(root_path, Some(3), "手动");
        }
    }
    if do_scan {
        st.start_scan();
    }
    if st.is_busy() {
        st.ctx.request_repaint_after(Duration::from_millis(250));
    }
}

// ==================== 单测 ====================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cfg_enables_auto_sync() {
        let c = DailySyncCfg::default();
        assert!(c.auto_sync);
        assert!(c.last_auto_date.is_empty());
    }
}
