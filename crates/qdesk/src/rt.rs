//! 实时行情与资讯页（tab = 8）：自选股实时行情 + 财经快讯时间线 + 策略信号面板。
//!
//! 后端全部复用 `qrealtime`（免费公开源：行情 东方财富→腾讯→新浪 自动降级；快讯 财联社/东财/新浪 7x24），
//! 落库 `<workspace>/.cache/db/realtime.duckdb`（`RUSTQUANT_DB` 可覆盖）。桌面端只做旁路展示，
//! 不改变回测/选股使用的历史数据口径。
//!
//! 采集线程：交易时段（北京时间 09:15–15:05 工作日）约每 4 秒抓一次行情、非交易时段每 30 秒；
//! 快讯每 60 秒抓一次；每轮短暂打开实时库写入后立刻关闭，不长期持有写锁。
//! 设置持久化在 `<workspace>/.cache/settings.json` 的 `realtime` 段（与问财 Cookie 共用同一文件，
//! `qwencai::Settings` 用 `#[serde(flatten)]` 保留其它段）。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::text::LayoutJob;
use egui::{FontId, Margin, RichText, TextFormat, Vec2};
use qrealtime::time::{format_beijing, is_trading_session, market_session, now_unix};
use qrealtime::{
    default_watchlist, fetch_news_with, fetch_quotes_with, normalize_code, HttpClient, NewsItem,
    Quote, RealtimeStore,
};

use crate::auto_analysis::AutoState;
use crate::review::{collapse_title, news_body_paragraphs, news_key, news_title, toggle_expanded};
use crate::theme::*;

/// 同进程内串行化实时库（realtime.duckdb）的打开与读写：采集线程和自动分析线程若同时
/// 各自打开同一个 DuckDB 文件，会触发「另一个程序正在使用此文件」的进程内锁冲突，
/// 导致自动分析降级、界面出现红色告警。所有 `RealtimeStore::open_default` 调用都在此锁内。
pub(crate) static REALTIME_DB_LOCK: Mutex<()> = Mutex::new(());

/// 界面保留的新闻条数上限（来自实时库最新 N 条）。
const NEWS_LIMIT_DEFAULT: usize = 200;
/// 每轮向各新闻源请求的条数。
const NEWS_FETCH: usize = 60;
/// 新闻界面最多渲染的条数。
const NEWS_SHOW_MAX: usize = 120;
/// 实时快讯折叠态标题最多显示的字符数（展开后显示完整标题）。
const RT_NEWS_TITLE_COLLAPSED: usize = 56;
/// 实时快讯折叠态摘要最多显示的字符数（展开后显示完整正文）。
const RT_NEWS_SNIPPET_CHARS: usize = 96;

/// 策略信号行：由最近一次回测持仓 / 选股候选生成，可一键加入自选。
#[derive(Clone)]
pub struct SignalRow {
    pub code: String,
    pub label: String,
    pub detail: String,
}

enum RtMsg {
    Round {
        quotes: Option<Vec<Quote>>,
        news: Option<Vec<NewsItem>>,
        counts: Option<(i64, i64)>,
        secs: f32,
        at: i64,
        error: Option<String>,
    },
}

#[derive(Clone)]
struct RtConfig {
    watchlist: Vec<String>,
    auto_start: bool,
    news_limit: usize,
}

impl Default for RtConfig {
    fn default() -> Self {
        Self {
            watchlist: default_watchlist(),
            auto_start: true,
            news_limit: NEWS_LIMIT_DEFAULT,
        }
    }
}

fn settings_path() -> PathBuf {
    qcore::workspace_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("settings.json")
}

fn load_config() -> RtConfig {
    let mut cfg = RtConfig::default();
    let path = settings_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return cfg;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return cfg;
    };
    let Some(rt) = v.get("realtime") else {
        return cfg;
    };
    if let Some(arr) = rt.get("watchlist").and_then(|x| x.as_array()) {
        let list: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str())
            .filter_map(|s| normalize_code(s).ok())
            .collect();
        if !list.is_empty() {
            cfg.watchlist = list;
        }
    }
    if let Some(b) = rt.get("auto_start").and_then(|x| x.as_bool()) {
        cfg.auto_start = b;
    }
    if let Some(n) = rt.get("news_limit").and_then(|x| x.as_u64()) {
        cfg.news_limit = (n as usize).clamp(20, 500);
    }
    cfg
}

fn save_config(cfg: &RtConfig) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut root = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if !root.is_object() {
        root = serde_json::json!({});
    }
    if let Some(obj) = root.as_object_mut() {
        obj.insert(
            "realtime".to_string(),
            serde_json::json!({
                "watchlist": cfg.watchlist.clone(),
                "auto_start": cfg.auto_start,
                "news_limit": cfg.news_limit,
            }),
        );
    }
    if let Ok(text) = serde_json::to_string_pretty(&root) {
        let _ = std::fs::write(&path, text);
    }
}

/// 后台采集线程：交易时段 4s 抓行情、非交易时段 30s；新闻 60s；每轮短暂打开实时库后关闭。
fn collector_loop(
    tx: Sender<RtMsg>,
    codes: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    refresh: Arc<AtomicBool>,
    news_limit: usize,
    ctx: egui::Context,
) {
    let mut next_quote = Instant::now();
    let mut next_news = Instant::now();
    let client = HttpClient::default_client();
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let force = refresh.swap(false, Ordering::SeqCst);
        let now = Instant::now();
        let do_quote = force || now >= next_quote;
        let do_news = force || now >= next_news;
        if do_quote || do_news {
            let t0 = Instant::now();
            let cur = codes.lock().map(|g| g.clone()).unwrap_or_default();
            let mut quotes_out: Option<Vec<Quote>> = None;
            let mut news_out: Option<Vec<NewsItem>> = None;
            let mut counts: Option<(i64, i64)> = None;
            let mut errs: Vec<String> = Vec::new();
            // 网络抓取放在锁外，避免长时间持有实时库锁阻塞自动分析线程。
            let fetched_quotes: Result<Vec<Quote>, String> = if do_quote && !cur.is_empty() {
                fetch_quotes_with(&client, &cur).map_err(|e| format!("行情抓取失败：{e:#}"))
            } else {
                Ok(Vec::new())
            };
            let fetched_news: Result<Vec<NewsItem>, String> = if do_news {
                fetch_news_with(&client, NEWS_FETCH).map_err(|e| format!("新闻抓取失败：{e:#}"))
            } else {
                Ok(Vec::new())
            };
            {
                let _db_guard = REALTIME_DB_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match RealtimeStore::open_default() {
                    Ok(store) => {
                        if do_quote {
                            if cur.is_empty() {
                                if let Ok(q) = store.latest_quotes() {
                                    quotes_out = Some(q);
                                }
                            } else {
                                match fetched_quotes {
                                    Ok(q) => {
                                        if let Err(e) = store.upsert_quotes(&q) {
                                            errs.push(format!("行情写库失败：{e:#}"));
                                        }
                                        quotes_out = Some(store.latest_quotes().unwrap_or(q));
                                    }
                                    Err(e) => errs.push(e),
                                }
                            }
                        }
                        if do_news {
                            match fetched_news {
                                Ok(n) => {
                                    if let Err(e) = store.insert_news(&n) {
                                        errs.push(format!("新闻写库失败：{e:#}"));
                                    }
                                    news_out = Some(store.latest_news(news_limit).unwrap_or(n));
                                }
                                Err(e) => errs.push(e),
                            }
                        }
                        counts = store.counts().ok();
                    }
                    Err(e) => errs.push(format!("打开实时库失败：{e:#}")),
                }
            }
            let now_i = now_unix();
            let q_iv = if is_trading_session(now_i) { 4 } else { 30 };
            if do_quote {
                next_quote = Instant::now() + Duration::from_secs(q_iv);
            }
            if do_news {
                next_news = Instant::now() + Duration::from_secs(60);
            }
            let error = if errs.is_empty() {
                None
            } else {
                Some(errs.join("；"))
            };
            let _ = tx.send(RtMsg::Round {
                quotes: quotes_out,
                news: news_out,
                counts,
                secs: t0.elapsed().as_secs_f32(),
                at: now_i,
                error,
            });
            ctx.request_repaint();
        }
        // 可中断休眠：每 200ms 检查 stop / refresh，保证暂停与「立即刷新」及时响应。
        for _ in 0..6 {
            if stop.load(Ordering::SeqCst) || refresh.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// 实时行情与资讯页状态（与 `ths::ThsState` / `wq::WqState` 同构：后台线程 + mpsc，每帧 poll）。
pub struct RtState {
    ctx: egui::Context,
    rx: Receiver<RtMsg>,
    pub watchlist: Vec<String>,
    pub auto_start: bool,
    pub news_limit: usize,
    pub quotes: Vec<Quote>,
    pub news: Vec<NewsItem>,
    pub counts: (i64, i64),
    pub running: bool,
    pub last_update: Option<i64>,
    pub last_secs: Option<f32>,
    pub last_error: Option<String>,
    pub status_note: String,
    pub add_input: String,
    pub news_filter: usize,
    pub news_kw: String,
    /// 已展开全文的快讯（键为 [`crate::review::news_key`]；抓取轮次更新后自动清理不存在的键）。
    pub news_expanded: HashSet<String>,
    pub store_path: String,
    /// 自动分析管线 + 政策动态状态（tab = 8 内）。
    pub auto: AutoState,
    codes: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    refresh: Arc<AtomicBool>,
}

impl RtState {
    pub fn new(ctx: egui::Context) -> Self {
        let cfg = load_config();
        let (tx, rx) = mpsc::channel::<RtMsg>();
        // tx 由采集线程持有；这里保留一份仅用于类型占位（不发送）。
        drop(tx);
        let store_path = qrealtime::default_realtime_db_path()
            .to_string_lossy()
            .to_string();
        let mut quotes = Vec::new();
        let mut news = Vec::new();
        let mut policy = Vec::new();
        let mut counts = (0i64, 0i64);
        let mut status_note = "尚未开始采集".to_string();
        // 启动时尝试读取上次落库的缓存（短暂打开实时库后关闭；被其它进程占用时忽略）。
        {
            let _db_guard = REALTIME_DB_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match RealtimeStore::open_default() {
                Ok(store) => {
                    if let Ok(q) = store.latest_quotes() {
                        quotes = q;
                    }
                    if let Ok(n) = store.latest_news(cfg.news_limit) {
                        news = n;
                    }
                    if let Ok(p) = store.latest_policy(80) {
                        policy = p;
                    }
                    if let Ok(c) = store.counts() {
                        counts = c;
                    }
                    if !quotes.is_empty() || !news.is_empty() {
                        status_note = format!(
                            "已读取实时库缓存：行情 {} 条 · 快讯 {} 条",
                            quotes.len(),
                            news.len()
                        );
                    }
                }
                Err(e) => {
                    status_note = format!("读取实时库缓存失败（启动采集后会重试）：{e:#}");
                }
            }
        }
        let codes = Arc::new(Mutex::new(cfg.watchlist.clone()));
        let mut auto = AutoState::new(ctx.clone());
        auto.set_policy(policy);
        Self {
            ctx,
            rx,
            watchlist: cfg.watchlist,
            auto_start: cfg.auto_start,
            news_limit: cfg.news_limit,
            quotes,
            news,
            counts,
            running: false,
            last_update: None,
            last_secs: None,
            last_error: None,
            status_note,
            add_input: String::new(),
            news_filter: 0,
            news_kw: String::new(),
            news_expanded: HashSet::new(),
            store_path,
            auto,
            codes,
            stop: Arc::new(AtomicBool::new(true)),
            refresh: Arc::new(AtomicBool::new(false)),
        }
    }

    fn save(&self) {
        save_config(&RtConfig {
            watchlist: self.watchlist.clone(),
            auto_start: self.auto_start,
            news_limit: self.news_limit,
        });
    }

    /// 启动后台采集线程（若已在运行则无操作）。
    pub fn start(&mut self) {
        if self.running {
            return;
        }
        self.stop.store(true, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));
        let refresh = Arc::new(AtomicBool::new(false));
        let codes = Arc::new(Mutex::new(self.watchlist.clone()));
        let (tx, rx) = mpsc::channel::<RtMsg>();
        self.rx = rx;
        self.stop = stop.clone();
        self.refresh = refresh.clone();
        self.codes = codes.clone();
        self.running = true;
        self.last_error = None;
        self.status_note = "后台采集已启动：首轮抓取行情与快讯…".to_string();
        let limit = self.news_limit;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            collector_loop(tx, codes, stop, refresh, limit, ctx);
        });
    }

    /// 暂停后台采集（线程在下一次 200ms 检查时退出）。
    pub fn stop(&mut self) {
        if self.running {
            self.stop.store(true, Ordering::SeqCst);
            self.running = false;
            self.status_note = "已暂停采集（后台线程退出中，已抓取的数据保留在实时库）".to_string();
        }
    }

    pub fn refresh_now(&mut self) {
        if self.running {
            self.refresh.store(true, Ordering::SeqCst);
            self.status_note = "已请求立即刷新…".to_string();
        } else {
            self.start();
        }
    }

    /// 启动自动分析管线（后台线程；enabled 控制定时调度，关闭后仍可手动「立即分析」）。
    pub fn start_auto(&mut self, root: &str) {
        self.auto.set_root(root);
        self.auto.set_inputs(&self.watchlist, &[], self.running);
        self.auto.start_loop();
    }

    pub fn add_code(&mut self, raw: &str) -> Result<(), String> {
        let code = normalize_code(raw).map_err(|e| format!("{e:#}"))?;
        if self.watchlist.contains(&code) {
            return Ok(());
        }
        self.watchlist.push(code.clone());
        self.save();
        if let Ok(mut g) = self.codes.lock() {
            *g = self.watchlist.clone();
        }
        if self.running {
            self.refresh.store(true, Ordering::SeqCst);
        }
        self.status_note = format!("已加入自选：{code}");
        Ok(())
    }

    pub fn remove_code(&mut self, code: &str) {
        self.watchlist.retain(|c| c != code);
        self.save();
        if let Ok(mut g) = self.codes.lock() {
            *g = self.watchlist.clone();
        }
        self.status_note = format!("已从自选移除：{code}");
    }

    fn reset_default_watchlist(&mut self) {
        self.watchlist = default_watchlist();
        self.save();
        if let Ok(mut g) = self.codes.lock() {
            *g = self.watchlist.clone();
        }
        if self.running {
            self.refresh.store(true, Ordering::SeqCst);
        }
        self.status_note = "已恢复默认自选（常用指数 + 权重股）".to_string();
    }

    /// 收取后台线程结果（每帧由页面渲染前调用）。
    pub fn poll(&mut self) {
        let mut msgs = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            msgs.push(m);
        }
        for m in msgs {
            match m {
                RtMsg::Round {
                    quotes,
                    news,
                    counts,
                    secs,
                    at,
                    error,
                } => {
                    self.last_update = Some(at);
                    self.last_secs = Some(secs);
                    if let Some(q) = quotes {
                        self.quotes = q;
                    }
                    if let Some(n) = news {
                        let keys: HashSet<String> = n.iter().map(news_key).collect();
                        self.news_expanded.retain(|k| keys.contains(k));
                        self.news = n;
                    }
                    if let Some(c) = counts {
                        self.counts = c;
                    }
                    if error.is_none() {
                        self.last_error = None;
                        self.status_note = format!(
                            "本轮采集完成：耗时 {:.2}s · 行情 {} 条 · 快讯 {} 条",
                            secs,
                            self.quotes.len(),
                            self.news.len()
                        );
                    } else {
                        self.last_error = error;
                    }
                }
            }
        }
        self.auto.poll();
        if self.news.is_empty() {
            if let Some(out) = &self.auto.last {
                if !out.news.is_empty() {
                    self.news = out.news.clone();
                }
            }
        }
    }

    pub fn ready_for_shot(&self) -> bool {
        // 至少完成一轮采集（成功或失败都会产生 Round），且自动分析首轮完成（或未启用）再截图。
        self.last_update.is_some() && self.auto.ready_for_shot()
    }

    pub fn nav_badge(&self) -> Option<String> {
        if self.running {
            Some("实时".to_string())
        } else {
            None
        }
    }

    pub fn topbar_summary(&self) -> String {
        let state = if self.running { "采集中" } else { "已暂停" };
        match self.last_update {
            Some(t) => format!(
                "{} · 自选 {} 只 · 最近更新 {}",
                state,
                self.watchlist.len(),
                hms(t)
            ),
            None => format!("{} · 自选 {} 只 · 尚未采集", state, self.watchlist.len()),
        }
    }

    // ---------- 界面 ----------

    pub fn ui(&mut self, ui: &mut egui::Ui, signals: &[SignalRow]) {
        self.poll();
        self.auto.set_inputs(&self.watchlist, signals, self.running);
        self.status_card(ui);
        ui.add_space(10.0);
        self.watchlist_card(ui);
        ui.add_space(10.0);
        self.signal_card(ui, signals);
        ui.add_space(10.0);
        if let Some(code) = self.auto.ui(ui, &self.watchlist, signals) {
            let _ = self.add_code(&code);
        }
        ui.add_space(10.0);
        self.news_card(ui);
        ui.add_space(10.0);
        if let Some(code) = self.auto.policy_ui(ui, &self.watchlist) {
            let _ = self.add_code(&code);
        }
        ui.add_space(10.0);
        self.settings_card(ui);
    }

    fn status_card(&mut self, ui: &mut egui::Ui) {
        let mut toggle = false;
        let mut refresh = false;
        let running = self.running;
        let last_update = self.last_update;
        let last_secs = self.last_secs;
        let counts = self.counts;
        let n_quotes = self.quotes.len();
        let n_news = self.news.len();
        let error = self.last_error.clone();
        let note = self.status_note.clone();
        let store_path = self.store_path.clone();
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "实时行情与资讯（免费公开源 · 旁路展示，不改动回测口径）");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if running { "暂停采集" } else { "开始采集" };
                    if primary_button_sized(ui, label, true, 96.0, 30.0) {
                        toggle = true;
                    }
                    if ghost_button(ui, "立即刷新") {
                        refresh = true;
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                if running {
                    pill(ui, "● 采集中", ACCENT);
                } else {
                    pill(ui, "已暂停", MUTED);
                }
                let now_i = now_unix();
                let sess = match market_session(now_i) {
                    "morning" => "早盘交易时段（4s/轮）",
                    "afternoon" => "午盘交易时段（4s/轮）",
                    "lunch_break" => "午间休市（30s/轮）",
                    "pre_open" => "盘前（30s/轮）",
                    "closed" => "已收盘（30s/轮）",
                    "weekend" => "周末休市（30s/轮）",
                    _ => "休市（30s/轮）",
                };
                pill(ui, sess, MUTED);
                match last_update {
                    Some(t) => pill(ui, &format!("最近更新 {}", hms(t)), MUTED),
                    None => pill(ui, "尚未采集", MUTED),
                };
                if let Some(s) = last_secs {
                    pill(ui, &format!("本轮 {:.2}s", s), MUTED);
                }
                pill(ui, &format!("行情 {} 条（库 {}）", n_quotes, counts.0), MUTED);
                pill(ui, &format!("快讯 {} 条（库 {}）", n_news, counts.1), MUTED);
            });
            ui.add_space(2.0);
            if let Some(e) = &error {
                ui.label(RichText::new(format!("最近一轮错误：{e}")).size(FS_SMALL).color(UP));
            } else {
                ui.label(RichText::new(note.as_str()).size(FS_SMALL).color(MUTED));
            }
            ui.label(
                RichText::new(format!(
                    "实时库：{store_path} · 设置：<workspace>/.cache/settings.json 的 realtime 段",
                ))
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
        if toggle {
            if self.running {
                self.stop();
            } else {
                self.start();
            }
        }
        if refresh {
            self.refresh_now();
        }
    }

    fn watchlist_card(&mut self, ui: &mut egui::Ui) {
        let mut to_remove: Option<String> = None;
        let mut to_add: Option<String> = None;
        let mut reset = false;
        let watchlist = self.watchlist.clone();
        let quotes = self.quotes.clone();
        let running = self.running;
        let mut add_input = self.add_input.clone();
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                section_title(ui, "自选股行情");
                ui.add(
                    egui::TextEdit::singleline(&mut add_input)
                        .desired_width(150.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("代码 如 600519 / 000300"),
                );
                if primary_button_sized(ui, "添加", true, 64.0, 30.0) {
                    to_add = Some(add_input.trim().to_string());
                }
                if ghost_button(ui, "恢复默认自选") {
                    reset = true;
                }
                ui.label(
                    RichText::new(format!("共 {} 只 · 交易时段每 4s 刷新", watchlist.len()))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            ui.add_space(4.0);
            if watchlist.is_empty() {
                ui.label(
                    RichText::new("自选为空：在上方输入证券代码（如 600519 或 000300.SH）后点「添加」。")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            } else {
                let map: std::collections::HashMap<&str, &Quote> =
                    quotes.iter().map(|q| (q.code.as_str(), q)).collect();
                egui::ScrollArea::vertical()
                    .id_salt("rt_watch_scroll")
                    .max_height(260.0)
                    .show(ui, |ui| {
                        egui::Grid::new("rt_watch_grid")
                            .num_columns(7)
                            .striped(true)
                            .spacing([18.0, 6.0])
                            .show(ui, |ui| {
                                for h in ["证券代码", "名称", "最新价", "涨跌幅", "成交额", "行情时间", "操作"] {
                                    ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                                }
                                ui.end_row();
                                for code in &watchlist {
                                    let q = map.get(code.as_str()).copied();
                                    ui.label(mono(code.clone(), FS_SMALL, TEXT));
                                    if let Some(q) = q {
                                        let name = if q.name.is_empty() { "—" } else { q.name.as_str() };
                                        ui.label(RichText::new(name).size(FS_SMALL).color(TEXT));
                                        ui.label(mono(format!("{:.2}", q.price), FS_SMALL, TEXT));
                                        let pc = if q.pct > 0.0 {
                                            UP
                                        } else if q.pct < 0.0 {
                                            DOWN
                                        } else {
                                            MUTED
                                        };
                                        ui.label(mono(format!("{:+.2}%", q.pct), FS_SMALL, pc));
                                        ui.label(mono(fmt_money(q.amount), FS_SMALL, MUTED));
                                        ui.label(mono(hms(q.ts), FS_MICRO, MUTED));
                                    } else {
                                        for _ in 0..5 {
                                            ui.label(RichText::new("—").size(FS_SMALL).color(FAINT));
                                        }
                                    }
                                    if ghost_button(ui, "删除") {
                                        to_remove = Some(code.clone());
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                if !running && quotes.is_empty() {
                    ui.label(
                        RichText::new("提示：当前未采集，点上方「开始采集」后首轮行情约 1–3 秒到达。")
                            .size(FS_MICRO)
                            .color(FAINT),
                    );
                }
            }
        });
        self.add_input = add_input;
        if let Some(raw) = to_add {
            if !raw.is_empty() {
                if let Err(e) = self.add_code(&raw) {
                    self.last_error = Some(format!("代码无效：{e}"));
                } else {
                    self.add_input.clear();
                }
            }
        }
        if let Some(c) = to_remove {
            self.remove_code(&c);
        }
        if reset {
            self.reset_default_watchlist();
        }
    }

    fn signal_card(&mut self, ui: &mut egui::Ui, signals: &[SignalRow]) {
        let mut to_add: Option<String> = None;
        let quotes = self.quotes.clone();
        let watchlist = self.watchlist.clone();
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                section_title(ui, "策略信号（最近一次回测持仓 / 选股候选）");
                ui.label(
                    RichText::new("在回测工作台或选股扫描运行后自动出现在这里，可一键加入自选")
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            ui.add_space(4.0);
            if signals.is_empty() {
                ui.label(
                    RichText::new(
                        "暂无信号：先到「回测工作台」运行一次回测，或到「选股扫描」运行一次选股。",
                    )
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            } else {
                for s in signals.iter().take(12) {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                        ui.label(mono(s.code.clone(), FS_SMALL, TEXT));
                        if let Some(q) = quotes.iter().find(|q| q.code == s.code) {
                            let name = if q.name.is_empty() { "—" } else { q.name.as_str() };
                            ui.label(RichText::new(name).size(FS_SMALL).color(MUTED));
                            ui.label(mono(format!("{:.2}", q.price), FS_SMALL, TEXT));
                            let pc = if q.pct > 0.0 {
                                UP
                            } else if q.pct < 0.0 {
                                DOWN
                            } else {
                                MUTED
                            };
                            ui.label(mono(format!("{:+.2}%", q.pct), FS_SMALL, pc));
                        }
                        pill(ui, &s.label, ACCENT);
                        ui.label(RichText::new(s.detail.as_str()).size(FS_MICRO).color(MUTED));
                        if watchlist.contains(&s.code) {
                            pill(ui, "已在自选", FAINT);
                        } else if ghost_button(ui, "＋自选") {
                            to_add = Some(s.code.clone());
                        }
                    });
                }
            }
        });
        if let Some(c) = to_add {
            let _ = self.add_code(&c);
        }
    }

    fn news_card(&mut self, ui: &mut egui::Ui) {
        let mut to_add: Option<String> = None;
        let news = self.news.clone();
        let watchlist = self.watchlist.clone();
        let quotes = self.quotes.clone();
        let total_news = self.counts.1;
        let mut filter = self.news_filter;
        let mut kw_input = self.news_kw.clone();
        let mut expanded_set: HashSet<String> = self.news_expanded.clone();
        let mut toggled: Option<String> = None;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                section_title(ui, "实时财经快讯");
                for (i, name) in ["全部", "财联社", "东财", "新浪"].iter().enumerate() {
                    if chip_button(ui, name, filter == i) {
                        filter = i;
                    }
                }
                ui.add(
                    egui::TextEdit::singleline(&mut kw_input)
                        .desired_width(190.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("关键词筛选（如：央行 / 贵州茅台）"),
                );
                if !kw_input.is_empty() && ghost_button(ui, "清除") {
                    kw_input.clear();
                }
                ui.label(
                    RichText::new(format!(
                        "展示 {} 条（库内 {} 条）· 点击条目展开/收起全文",
                        news.len(),
                        total_news
                    ))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            ui.add_space(4.0);
            let kw = kw_input.trim().to_lowercase();
            let filtered: Vec<&NewsItem> = news
                .iter()
                .filter(|n| {
                    let src_ok = match filter {
                        0 => true,
                        1 => n.source == "cls",
                        2 => n.source == "eastmoney",
                        _ => n.source == "sina7x24",
                    };
                    let kw_ok = kw.is_empty()
                        || n.title.to_lowercase().contains(&kw)
                        || n.content.to_lowercase().contains(&kw);
                    src_ok && kw_ok
                })
                .collect();
            if filtered.is_empty() {
                ui.label(
                    RichText::new(if news.is_empty() {
                        "暂无快讯：点击「开始采集」后首轮约 1–3 秒拉取（财联社 / 东财 / 新浪 7x24）。"
                    } else {
                        "没有符合筛选条件的快讯。"
                    })
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("rt_news_scroll")
                    .max_height(460.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for n in filtered.iter().take(NEWS_SHOW_MAX) {
                            let key = news_key(n);
                            let expanded = expanded_set.contains(&key);
                            let full_title = news_title(n);
                            ui.push_id(("rt_news_item", key.as_str()), |ui| {
                                // ---- 头部：时间（精确到秒）· 来源 · 标题 · 展开/收起提示；整行可点击 ----
                                let header = ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                                    ui.label(mono(hms(n.ts), FS_MICRO, FAINT));
                                    pill(ui, source_label(&n.source), source_color(&n.source));
                                    let title_txt = if expanded {
                                        full_title.clone()
                                    } else {
                                        collapse_title(&full_title, RT_NEWS_TITLE_COLLAPSED)
                                    };
                                    if title_txt.is_empty() {
                                        ui.label(
                                            RichText::new("（无标题快讯）").size(FS_BODY).color(MUTED),
                                        );
                                    } else if kw.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&title_txt)
                                                    .size(FS_BODY)
                                                    .strong()
                                                    .color(TEXT),
                                            )
                                            .wrap(),
                                        );
                                    } else {
                                        ui.add(
                                            egui::Label::new(highlighted(
                                                &title_txt, &kw, TEXT, ACCENT, FS_BODY,
                                            ))
                                            .wrap(),
                                        );
                                    }
                                    ui.label(
                                        RichText::new(if expanded { "▾ 收起" } else { "▸ 展开" })
                                            .size(FS_MICRO)
                                            .color(ACCENT),
                                    );
                                });
                                let resp = header.response.interact(egui::Sense::click());
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    toggled = Some(key.clone());
                                }
                                // ---- 正文：折叠态为一行摘要；展开态为完整正文（逐段换行）+ 原文链接 ----
                                if expanded {
                                    let paras = news_body_paragraphs(&n.content);
                                    if paras.is_empty() {
                                        ui.label(
                                            RichText::new("（该条快讯没有正文，可查看原文链接）")
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                        );
                                    } else {
                                        for p in &paras {
                                            ui.add(
                                                egui::Label::new(highlighted(
                                                    p, &kw, MUTED, ACCENT, FS_SMALL,
                                                ))
                                                .wrap(),
                                            );
                                            ui.add_space(2.0);
                                        }
                                    }
                                    if !n.url.is_empty() {
                                        ui.hyperlink_to(
                                            RichText::new("查看原文 ↗").size(FS_MICRO).color(ACCENT),
                                            &n.url,
                                        );
                                    }
                                } else if !n.content.is_empty() {
                                    let content = clip(&n.content, RT_NEWS_SNIPPET_CHARS);
                                    ui.add(
                                        egui::Label::new(highlighted(
                                            &content, &kw, MUTED, ACCENT, FS_SMALL,
                                        ))
                                        .wrap(),
                                    );
                                }
                                let related = related_codes(n, &watchlist, &quotes);
                                if !related.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                        ui.label(RichText::new("关联").size(FS_MICRO).color(FAINT));
                                        for (code, name) in related {
                                            let label = if name.is_empty() {
                                                code.clone()
                                            } else {
                                                format!("{name} {code}")
                                            };
                                            if watchlist.contains(&code) {
                                                pill(ui, &label, MUTED);
                                            } else if ghost_button(ui, &format!("＋{label}")) {
                                                to_add = Some(code.clone());
                                            }
                                        }
                                    });
                                }
                                ui.add_space(4.0);
                                ui.separator();
                            });
                        }
                        if let Some(k) = toggled.take() {
                            toggle_expanded(&mut expanded_set, &k);
                        }
                    });
            }
        });
        self.news_filter = filter;
        self.news_kw = kw_input;
        self.news_expanded = expanded_set;
        if let Some(c) = to_add {
            let _ = self.add_code(&c);
        }
    }

    fn settings_card(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        let mut limit = self.news_limit;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "实时采集设置");
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
                if ui.checkbox(&mut self.auto_start, "启动桌面端时自动开始采集").changed() {
                    changed = true;
                }
                ui.label(RichText::new("界面保留快讯条数").size(FS_SMALL).color(MUTED));
                if ui
                    .add(
                        egui::DragValue::new(&mut limit)
                            .range(20..=500)
                            .speed(5.0)
                            .min_size(Vec2::new(64.0, 28.0)),
                    )
                    .changed()
                {
                    changed = true;
                }
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "采集频率：交易时段（工作日 09:15–15:05 北京时间）行情约 4s/轮、非交易时段 30s/轮；快讯每 60s 抓一次（财联社 / 东财 7x24 / 新浪 7x24，按内容哈希去重）。每轮写入后立即关闭实时库连接，不长期占用写锁。",
                )
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
        if changed {
            self.news_limit = limit;
            self.save();
        }
    }
}

// ---------- 小工具 ----------

fn hms(ts: i64) -> String {
    format_beijing(ts).chars().skip(11).collect::<String>()
}

fn source_label(src: &str) -> &'static str {
    match src {
        "cls" => "财联社",
        "eastmoney" => "东财",
        "sina7x24" => "新浪",
        _ => "快讯",
    }
}

fn source_color(src: &str) -> egui::Color32 {
    match src {
        "cls" => ACCENT,
        "eastmoney" => MA20,
        "sina7x24" => MUTED,
        _ => MUTED,
    }
}

fn clip(s: &str, max_chars: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max_chars {
        one
    } else {
        format!("{}…", one.chars().take(max_chars).collect::<String>())
    }
}

/// 带关键词高亮的文本布局（关键词用强调色）。
fn highlighted(text: &str, kw: &str, base: egui::Color32, accent: egui::Color32, size: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    let fmt = TextFormat::simple(FontId::proportional(size), base);
    if kw.is_empty() {
        job.append(text, 0.0, fmt);
        return job;
    }
    let lower = text.to_lowercase();
    let kwl = kw.to_lowercase();
    if lower.len() != text.len() || kwl.is_empty() {
        job.append(text, 0.0, fmt);
        return job;
    }
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find(&kwl) {
        let start = pos + idx;
        let end = start + kwl.len();
        if start > pos {
            job.append(&text[pos..start], 0.0, fmt.clone());
        }
        let mut hi = fmt.clone();
        hi.color = accent;
        job.append(&text[start..end], 0.0, hi);
        pos = end;
    }
    if pos < text.len() {
        job.append(&text[pos..], 0.0, fmt);
    }
    job
}

/// 新闻关联股票：先按自选股代码/名称匹配，再补正文里的 6 位代码（最多 4 个）。
fn related_codes(n: &NewsItem, watchlist: &[String], quotes: &[Quote]) -> Vec<(String, String)> {
    let text = format!("{} {}", n.title, n.content);
    let mut out: Vec<(String, String)> = Vec::new();
    let name_of = |code: &str| -> String {
        quotes
            .iter()
            .find(|q| q.code == code)
            .map(|q| q.name.clone())
            .unwrap_or_default()
    };
    for code in watchlist {
        let digits = code.split('.').next().unwrap_or("");
        let name = name_of(code);
        let hit = (!digits.is_empty() && text.contains(digits))
            || (name.chars().count() >= 2 && text.contains(&name));
        if hit && out.len() < 4 {
            out.push((code.clone(), name));
        }
    }
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 6 <= bytes.len() && out.len() < 4 {
        let boundary = (i == 0 || !bytes[i - 1].is_ascii_digit())
            && (i + 6 == bytes.len() || !bytes[i + 6].is_ascii_digit());
        if boundary && bytes[i..i + 6].iter().all(|b| b.is_ascii_digit()) {
            let seg = &text[i..i + 6];
            if matches!(seg.as_bytes()[0], b'0' | b'3' | b'6' | b'8' | b'4' | b'9') {
                if let Ok(code) = normalize_code(seg) {
                    if !out.iter().any(|(c, _)| *c == code) {
                        let name = name_of(&code);
                        out.push((code, name));
                    }
                }
            }
            i += 6;
            continue;
        }
        i += 1;
    }
    out
}
