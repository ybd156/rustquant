//! 今日复盘页（tab = 18）：一屏汇总「最新每日总结报告 + 自选股实时行情 + 财经快讯 + 策略信号 + 虚拟盘」。
//!
//! 数据来源：
//! - 报告：`docs/daily/index.json` → `latest` → `docs/daily/daily/{date}.json`（t88_daily_summary.py / t28 生成，含
//!   market / board / signals / attention / events / virtual / verdict / pending / risks）；
//! - 实时：`qrealtime`（自选股行情 + 7x24 快讯；自选列表来自 `.cache/settings.json` 的 `realtime.watchlist`）；
//! - 虚拟盘：报告 JSON 的 `virtual.pools`（paper.duckdb 的只读快照，由报告生成脚本读取）。
//!
//! 「一键刷新」= 重读报告 + 重抓自选行情与快讯；此外每 15 秒检查报告文件 mtime，变化时自动重读，
//! 交易时段每 30 秒自动重抓一次行情（非交易时段不自动抓）。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use egui::RichText;
use qrealtime::board::{fetch_board_with, MarketBoard};
use qrealtime::time::{format_beijing, is_trading_session, now_unix};
use qrealtime::{
    default_watchlist, fetch_news_with, fetch_quotes_with, normalize_code, HttpClient, NewsItem,
    Quote,
};

use crate::theme::*;

enum Msg {
    Report(Result<(serde_json::Value, String, String), String>),
    Live(Result<(Vec<Quote>, Vec<NewsItem>), String>),
    Market(Result<LiveMarket, String>),
}

/// 今日复盘「市场概况」的实时盘面（6 大指数 + 全 A 涨跌家数 + 行业板块 + 涨跌停）。
#[derive(Clone, Default)]
struct LiveMarket {
    board: MarketBoard,
    fetched_at: i64,
}

pub struct ReviewState {
    ctx: egui::Context,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    report: Option<serde_json::Value>,
    report_date: String,
    report_path: String,
    report_mtime: Option<SystemTime>,
    quotes: Vec<Quote>,
    news: Vec<NewsItem>,
    watchlist: Vec<String>,
    loading_report: bool,
    loading_live: bool,
    loaded: bool,
    error: Option<String>,
    live_error: Option<String>,
    last_update: Option<i64>,
    last_check: Instant,
    last_live_fetch: Option<Instant>,
    live_market: Option<LiveMarket>,
    loading_market: bool,
    market_error: Option<String>,
    last_market_fetch: Option<Instant>,
    refreshes: u32,
    /// 已展开全文的快讯集合（键为 [`news_key`]，跨刷新稳定；列表重抓后自动清理不存在的键）。
    expanded: HashSet<String>,
}

fn settings_path() -> PathBuf {
    qcore::workspace_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("settings.json")
}

fn load_watchlist() -> Vec<String> {
    let path = settings_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            for key in ["realtime", "rt"] {
                if let Some(arr) = v.get(key).and_then(|x| x.get("watchlist")).and_then(|x| x.as_array())
                {
                    let list: Vec<String> = arr
                        .iter()
                        .filter_map(|x| x.as_str())
                        .filter_map(|s| normalize_code(s).ok())
                        .collect();
                    if !list.is_empty() {
                        return list;
                    }
                }
            }
        }
    }
    default_watchlist()
}

fn docs_daily_dir() -> PathBuf {
    let (dir, _) = crate::daily::resolve_docs_dir();
    dir
}

fn file_mtime(p: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(p).ok().and_then(|m| m.modified().ok())
}

fn load_report() -> Result<(serde_json::Value, String, String), String> {
    let dir = docs_daily_dir();
    let idx_path = dir.join("index.json");
    let text = std::fs::read_to_string(&idx_path)
        .map_err(|e| format!("读取 {} 失败：{e}", idx_path.display()))?;
    let idx: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 index.json 失败：{e}"))?;
    let latest = idx
        .get("latest")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if latest.is_empty() {
        return Err("index.json 中 latest 为空（尚未生成每日报告）".to_string());
    }
    let jpath = dir.join(format!("{latest}.json"));
    let jtext = std::fs::read_to_string(&jpath)
        .map_err(|e| format!("读取 {} 失败：{e}", jpath.display()))?;
    let rep: serde_json::Value =
        serde_json::from_str(&jtext).map_err(|e| format!("解析 {}.json 失败：{e}", latest))?;
    Ok((rep, latest, jpath.display().to_string()))
}

fn jstr(v: &serde_json::Value, k: &str) -> String {
    v.get(k)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn jf(v: &serde_json::Value, k: &str) -> Option<f64> {
    v.get(k).and_then(|x| x.as_f64())
}

fn ji(v: &serde_json::Value, k: &str) -> Option<i64> {
    v.get(k).and_then(|x| x.as_i64())
}

fn jarr<'a>(v: &'a serde_json::Value, k: &str) -> &'a [serde_json::Value] {
    v.get(k).and_then(|x| x.as_array()).map(|a| a.as_slice()).unwrap_or(&[])
}

fn pct(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{:+.2}%", x * 100.0),
        None => "—".to_string(),
    }
}

fn num(v: Option<f64>, dec: usize) -> String {
    match v {
        Some(x) => format!("{x:.dec$}"),
        None => "—".to_string(),
    }
}

// ==================== 虚拟盘复盘摘要（纯函数，单测覆盖） ====================

#[derive(Clone, Debug)]
struct ReviewAction {
    trade_date: String,
    symbol: String,
    side: String,
    qty: i64,
    price: f64,
    amount: f64,
    fee: f64,
    status_text: String,
    reason: String,
    category: String,
}

fn review_trade_action(t: &serde_json::Value) -> Option<ReviewAction> {
    let symbol = jstr(t, "symbol");
    if symbol.is_empty() {
        return None;
    }
    let side = jstr(t, "side");
    let qty = ji(t, "qty").unwrap_or(0);
    let price = jf(t, "price").unwrap_or(0.0);
    let amount = jf(t, "amount").unwrap_or(0.0);
    let fee = jf(t, "fee").unwrap_or(0.0);
    let status = jstr(t, "status");
    let note = jstr(t, "note");
    let filled = status == "filled";
    let side_cn = if side == "buy" { "买入" } else { "卖出" };
    let status_text = if filled {
        format!("已{}", side_cn)
    } else {
        format!(
            "未{}：{}",
            side_cn,
            if note.is_empty() { "无回报说明".to_string() } else { note.clone() }
        )
    };
    Some(ReviewAction {
        trade_date: jstr(t, "trade_date"),
        symbol,
        side,
        qty,
        price,
        amount,
        fee,
        status_text,
        reason: note.clone(),
        category: crate::paper::reason_category(&note).to_string(),
    })
}

fn review_pool_actions(p: &serde_json::Value) -> Vec<ReviewAction> {
    jarr(p, "recent_trades").iter().filter_map(review_trade_action).collect()
}

fn review_pool_return(p: &serde_json::Value) -> Option<f64> {
    jf(p, "cum_ret").or_else(|| jf(p, "nav").map(|n| n - 1.0))
}

#[derive(Clone, Debug)]
struct ReviewPositionRow {
    symbol: String,
    qty: i64,
    last_price: Option<f64>,
    last_trade_date: String,
    action: String,
}

fn review_positions(p: &serde_json::Value) -> Vec<ReviewPositionRow> {
    let trades = jarr(p, "recent_trades");
    jarr(p, "positions")
        .iter()
        .map(|pos| {
            let symbol = jstr(pos, "symbol");
            let qty = ji(pos, "qty").unwrap_or(0);
            let tr = trades
                .iter()
                .find(|t| jstr(t, "symbol") == symbol && jstr(t, "status") == "filled");
            let last_price = tr.and_then(|t| jf(t, "price"));
            let last_trade_date = tr.map(|t| jstr(t, "trade_date")).unwrap_or_default();
            let action = tr
                .map(|t| {
                    format!(
                        "{} {} 股 @{}",
                        if jstr(t, "side") == "buy" { "买入" } else { "卖出" },
                        ji(t, "qty").unwrap_or(0),
                        num(jf(t, "price"), 3)
                    )
                })
                .unwrap_or_else(|| "—".to_string());
            ReviewPositionRow { symbol, qty, last_price, last_trade_date, action }
        })
        .collect()
}

fn review_latest_run(p: &serde_json::Value) -> Option<(String, i64, i64, i64)> {
    let r = jarr(p, "recent_runs").first()?;
    Some((
        jstr(r, "trade_date"),
        ji(r, "n_orders").unwrap_or(0),
        ji(r, "n_filled").unwrap_or(0),
        ji(r, "n_rejected").unwrap_or(0),
    ))
}

impl ReviewState {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel::<Msg>();
        Self {
            ctx,
            tx,
            rx,
            report: None,
            report_date: String::new(),
            report_path: String::new(),
            report_mtime: None,
            quotes: Vec::new(),
            news: Vec::new(),
            watchlist: load_watchlist(),
            loading_report: false,
            loading_live: false,
            loaded: false,
            error: None,
            live_error: None,
            last_update: None,
            last_check: Instant::now(),
            last_live_fetch: None,
            live_market: None,
            loading_market: false,
            market_error: None,
            last_market_fetch: None,
            refreshes: 0,
            expanded: HashSet::new(),
        }
    }

    pub fn is_loading(&self) -> bool {
        self.loading_report || self.loading_live || self.loading_market
    }

    pub fn ready_for_shot(&self) -> bool {
        self.loaded && !self.is_loading()
    }

    pub fn nav_badge(&self) -> Option<String> {
        if self.is_loading() {
            Some("载入".to_string())
        } else {
            if self.report_date.len() >= 10 {
                Some(self.report_date[5..10].to_string())
            } else {
                None
            }
        }
    }

    pub fn topbar_summary(&self) -> String {
        if let Some(e) = &self.error {
            return format!("今日复盘加载失败：{e}");
        }
        if self.report_date.is_empty() {
            return "最新每日报告 + 自选行情 + 快讯 + 策略信号 + 虚拟盘".to_string();
        }
        format!(
            "报告 {} · 自选 {} 只 · 快讯 {} 条",
            self.report_date,
            self.quotes.len(),
            self.news.len()
        )
    }

    fn start_load_report(&mut self) {
        if self.loading_report {
            return;
        }
        self.loading_report = true;
        self.error = None;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = load_report();
            let _ = tx.send(Msg::Report(res));
            ctx.request_repaint();
        });
    }

    fn start_load_live(&mut self) {
        if self.loading_live {
            return;
        }
        self.loading_live = true;
        self.live_error = None;
        self.watchlist = load_watchlist();
        let codes = self.watchlist.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let client = HttpClient::default_client();
            let mut errs: Vec<String> = Vec::new();
            let quotes = if codes.is_empty() {
                Vec::new()
            } else {
                match fetch_quotes_with(&client, &codes) {
                    Ok(q) => q,
                    Err(e) => {
                        errs.push(format!("行情：{e:#}"));
                        Vec::new()
                    }
                }
            };
            let news = match fetch_news_with(&client, NEWS_FETCH) {
                Ok(n) => n,
                Err(e) => {
                    errs.push(format!("快讯：{e:#}"));
                    Vec::new()
                }
            };
            let res = if quotes.is_empty() && news.is_empty() && !errs.is_empty() {
                Err(errs.join("；"))
            } else {
                Ok((quotes, news))
            };
            let _ = tx.send(Msg::Live(res));
            ctx.request_repaint();
        });
    }

    /// 抓取全市场实时盘面（6 大指数 + 全 A 涨跌家数 + 行业板块 + 涨跌停）。
    fn start_load_market(&mut self) {
        if self.loading_market {
            return;
        }
        self.loading_market = true;
        self.market_error = None;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let client = HttpClient::default_client();
            let res = fetch_board_with(&client)
                .map(|board| LiveMarket {
                    board,
                    fetched_at: now_unix(),
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Market(res));
            ctx.request_repaint();
        });
    }

    /// 一键刷新：重读报告 + 重抓自选行情、快讯与实时盘面。
    pub fn refresh(&mut self) {
        self.refreshes = self.refreshes.saturating_add(1);
        self.last_live_fetch = Some(Instant::now());
        self.last_market_fetch = Some(Instant::now());
        self.start_load_report();
        self.start_load_live();
        self.start_load_market();
    }

    fn ensure_loaded(&mut self) {
        if self.loaded || self.loading_report {
            return;
        }
        self.last_live_fetch = Some(Instant::now());
        self.last_market_fetch = Some(Instant::now());
        self.start_load_report();
        self.start_load_live();
        self.start_load_market();
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Report(Ok((rep, date, path))) => {
                    self.loading_report = false;
                    self.loaded = true;
                    self.error = None;
                    self.report = Some(rep);
                    self.report_date = date;
                    self.report_path = path.clone();
                    self.report_mtime = file_mtime(std::path::Path::new(&path));
                }
                Msg::Report(Err(e)) => {
                    self.loading_report = false;
                    self.loaded = true;
                    self.error = Some(e);
                }
                Msg::Live(Ok((quotes, news))) => {
                    self.loading_live = false;
                    self.live_error = None;
                    if !quotes.is_empty() {
                        self.quotes = quotes;
                    }
                    if !news.is_empty() {
                        let keys: HashSet<String> = news.iter().map(news_key).collect();
                        self.expanded.retain(|k| keys.contains(k));
                        self.news = news;
                    }
                    self.last_update = Some(now_unix());
                }
                Msg::Live(Err(e)) => {
                    self.loading_live = false;
                    self.live_error = Some(e);
                }
                Msg::Market(Ok(m)) => {
                    self.loading_market = false;
                    self.market_error = None;
                    self.live_market = Some(m);
                }
                Msg::Market(Err(e)) => {
                    self.loading_market = false;
                    self.market_error = Some(e);
                }
            }
        }
    }

    /// 自动刷新：每 5 秒检查报告 mtime（变化即重读）；交易时段每 15 秒重抓实时盘面/自选行情与快讯。
    fn auto_check(&mut self) {
        if self.last_check.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.last_check = Instant::now();
        let cur = file_mtime(std::path::Path::new(&self.report_path));
        if cur.is_some() && cur != self.report_mtime {
            self.report_mtime = cur;
            self.start_load_report();
        }
        if is_trading_session(now_unix()) {
            let market_due = self
                .last_market_fetch
                .map(|t| t.elapsed() >= Duration::from_secs(15))
                .unwrap_or(true);
            if market_due && !self.loading_market {
                self.last_market_fetch = Some(Instant::now());
                self.start_load_market();
            }
            let due = self
                .last_live_fetch
                .map(|t| t.elapsed() >= Duration::from_secs(15))
                .unwrap_or(true);
            if due && !self.loading_live {
                self.last_live_fetch = Some(Instant::now());
                self.start_load_live();
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, market_latest: &str) {
        self.ensure_loaded();
        self.poll();
        self.auto_check();

        strip_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "盘后复盘");
                ui.label(
                    RichText::new("市场概况 · 自选实时行情 · 策略信号 · 虚拟盘 · 关注度与事件 · 快讯")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if self.is_loading() { "刷新中…" } else { "一键刷新" };
                    if primary_button_sized(ui, label, !self.is_loading(), 86.0, 28.0) {
                        self.refresh();
                    }
                    if let Some(ts) = self.last_update {
                        let hms: String = format_beijing(ts).chars().skip(11).take(8).collect();
                        pill_info(ui, "更新", &hms);
                    }
                    if !self.report_date.is_empty() {
                        pill_info(ui, "报告", &self.report_date);
                    }
                    pill(
                        ui,
                        if is_trading_session(now_unix()) {
                            "交易时段自动刷新 15s"
                        } else {
                            "非交易时段 · 可手动刷新"
                        },
                        ACCENT,
                    );
                });
            });
        });
        ui.add_space(8.0);
        if !market_latest.is_empty()
            && !self.report_date.is_empty()
            && self.report_date.as_str() < market_latest
        {
            egui::Frame::new()
                .fill(tint(MA20, 14))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "日期说明：本页文字报告日期为 {}（早于本地 A 股行情 {}）；「自选实时行情」为当前实时数据，其余模块以各自标注的日期为准。",
                            self.report_date, market_latest
                        ))
                        .size(FS_SMALL)
                        .color(MA20),
                    );
                });
            ui.add_space(8.0);
        }

        if let Some(e) = &self.error {
            strip_frame().show(ui, |ui| {
                ui.label(
                    RichText::new(format!("报告加载失败：{e}（可点『一键刷新』重试）"))
                        .size(FS_SMALL)
                        .color(UP),
                );
            });
            ui.add_space(8.0);
        }

        let report = self.report.clone();
        let quotes = self.quotes.clone();
        let news = self.news.clone();
        let live_error = self.live_error.clone();
        let loading = self.is_loading();

        // 滚动由 main.rs 的 main_scroll 统一处理（避免嵌套 ScrollArea 导致内容被裁剪）。
        {
                let Some(rep) = report.as_ref() else {
                    card().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            ui.add_space(24.0);
                            if loading {
                                ui.spinner();
                                ui.label(RichText::new("正在加载最新每日报告…").size(FS_H2).color(MUTED));
                            } else {
                                ui.label(RichText::new("尚无每日报告").size(FS_H2).color(TEXT));
                            }
                            ui.add_space(24.0);
                        });
                    });
                    return;
                };
                self.market_section(ui, rep);
                ui.add_space(8.0);
                self.quotes_section(ui, &quotes, live_error.as_deref(), loading);
                ui.add_space(8.0);
                self.signals_section(ui, rep);
                ui.add_space(8.0);
                self.paper_section(ui, rep);
                ui.add_space(8.0);
                self.attention_section(ui, rep);
                ui.add_space(8.0);
                self.news_section(ui, &news, rep);
                ui.add_space(16.0);
        }
    }

    fn section_header(ui: &mut egui::Ui, title: &str, sub: &str) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).size(FS_H2).strong().color(TEXT));
            if !sub.is_empty() {
                ui.label(RichText::new(sub).size(FS_MICRO).color(FAINT));
            }
        });
        ui.add_space(4.0);
    }

    fn market_section(&self, ui: &mut egui::Ui, rep: &serde_json::Value) {
        if let Some(lm) = &self.live_market {
            if !lm.board.indices.is_empty() || lm.board.breadth.total > 0 {
                self.live_market_section(ui, lm);
                return;
            }
        }
        self.static_market_section(ui, rep);
    }

    /// 实时市场概况：6 大指数、全市场成交、涨跌家数、涨停/跌停、行业领涨领跌，时间精确到秒。
    fn live_market_section(&self, ui: &mut egui::Ui, lm: &LiveMarket) {
        let b = &lm.board;
        let br = &b.breadth;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let quote_time = b
                .indices
                .iter()
                .map(|q| q.time.as_str())
                .filter(|s| !s.is_empty())
                .max()
                .unwrap_or("");
            let fetched = format_beijing(lm.fetched_at);
            let trading = is_trading_session(now_unix());
            let status = if trading {
                "交易时段 · 每 15 秒自动刷新"
            } else {
                "非交易时段 · 收盘快照 · 可点一键刷新"
            };
            let qt = if quote_time.is_empty() { fetched.as_str() } else { quote_time };
            Self::section_header(
                ui,
                "市场概况",
                &format!("实时行情 · 行情时间 {qt} · 抓取 {fetched} · {status}"),
            );
            ui.columns(5, |cols| {
                let sh = b.indices.iter().find(|q| q.code == "sh000001");
                let (v, c, sub) = match sh {
                    Some(q) => (
                        format!("{:.2}", q.price),
                        sign_color(q.pct),
                        format!("{:+.2}%", q.pct),
                    ),
                    None => ("—".to_string(), MUTED, "—".to_string()),
                };
                kpi_card(&mut cols[0], "上证指数", &v, c, &sub);
                let hs = b.indices.iter().find(|q| q.code == "sh000300");
                let (v, c, sub) = match hs {
                    Some(q) => (
                        format!("{:.2}", q.price),
                        sign_color(q.pct),
                        format!("{:+.2}%", q.pct),
                    ),
                    None => ("—".to_string(), MUTED, "—".to_string()),
                };
                kpi_card(&mut cols[1], "沪深300", &v, c, &sub);
                let total_amount: f64 = b
                    .indices
                    .iter()
                    .filter(|q| q.code == "sh000001" || q.code == "sz399001")
                    .map(|q| q.amount.max(0.0))
                    .sum();
                kpi_card(
                    &mut cols[2],
                    "全市场成交",
                    &fmt_yi(total_amount),
                    TEXT,
                    "沪深两市实时成交额",
                );
                let ratio = if br.total > 0 {
                    br.up as f64 / br.total as f64 * 100.0
                } else {
                    0.0
                };
                kpi_card(
                    &mut cols[3],
                    "涨 / 跌",
                    &format!("{} / {}", br.up, br.down),
                    TEXT,
                    &format!("平 {} · 上涨占比 {:.1}%", br.flat, ratio),
                );
                kpi_card(
                    &mut cols[4],
                    "涨停 / 跌停",
                    &format!("{} / {}", br.limit_up, br.limit_down),
                    TEXT,
                    &format!("全 A 共 {} 只", br.total),
                );
            });
            ui.add_space(8.0);
            if !b.indices.is_empty() {
                egui::Grid::new("review_idx_grid_live")
                    .num_columns(5)
                    .spacing([18.0, 4.0])
                    .show(ui, |ui| {
                        for h in ["指数", "现价", "涨跌幅", "成交额", "行情时间"] {
                            ui.label(RichText::new(h).size(FS_MICRO).color(FAINT));
                        }
                        ui.end_row();
                        for q in &b.indices {
                            ui.label(RichText::new(&q.name).size(FS_SMALL).color(TEXT));
                            ui.label(
                                RichText::new(format!("{:.2}", q.price))
                                    .size(FS_SMALL)
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(format!("{:+.2}%", q.pct))
                                    .size(FS_SMALL)
                                    .color(sign_color(q.pct)),
                            );
                            ui.label(
                                RichText::new(fmt_yi(q.amount)).size(FS_SMALL).color(MUTED),
                            );
                            ui.label(
                                RichText::new(if q.time.is_empty() { "—" } else { q.time.as_str() })
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                            ui.end_row();
                        }
                    });
            }
            if !b.sectors.is_empty() {
                let mut secs = b.sectors.clone();
                secs.sort_by(|a, b| b.pct.partial_cmp(&a.pct).unwrap_or(std::cmp::Ordering::Equal));
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new("行业领涨").size(FS_MICRO).color(FAINT));
                    for s in secs.iter().take(4) {
                        pill(
                            ui,
                            &format!("{} {:+.2}%", s.name, s.pct),
                            sign_color(s.pct),
                        );
                    }
                    ui.label(RichText::new("领跌").size(FS_MICRO).color(FAINT));
                    for s in secs.iter().rev().take(4) {
                        pill(
                            ui,
                            &format!("{} {:+.2}%", s.name, s.pct),
                            sign_color(s.pct),
                        );
                    }
                });
            }
            if !b.errors.is_empty() {
                ui.add_space(4.0);
                let msg: String = b.errors.join("；").chars().take(140).collect();
                ui.label(
                    RichText::new(format!("部分实时子项失败（其余仍为实时）：{msg}"))
                        .size(FS_MICRO)
                        .color(MUTED),
                );
            }
        });
    }

    /// 静态报告回退：实时盘面尚未返回或全部失败时展示最新每日报告里的市场概况。
    fn static_market_section(&self, ui: &mut egui::Ui, rep: &serde_json::Value) {
        let m = rep.get("market").unwrap_or(&serde_json::Value::Null);
        let b = m.get("breadth").unwrap_or(&serde_json::Value::Null);
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let date = jstr(m, "date");
            let note = if self.loading_market {
                "实时行情加载中…".to_string()
            } else if let Some(e) = &self.market_error {
                format!("实时行情失败：{}", e.chars().take(60).collect::<String>())
            } else {
                "实时行情准备中".to_string()
            };
            Self::section_header(ui, "市场概况", &format!("静态报告 {date} · {note}"));
            ui.columns(5, |cols| {
                let sh = jarr(m, "indices")
                    .iter()
                    .find(|i| jstr(i, "symbol") == "000001.SH");
                let p = sh.and_then(|x| jf(x, "pct"));
                kpi_card(
                    &mut cols[0],
                    "上证指数",
                    &num(sh.and_then(|x| jf(x, "close")), 2),
                    p.map(sign_color).unwrap_or(MUTED),
                    &pct(p),
                );
                let hs = jarr(m, "indices")
                    .iter()
                    .find(|i| jstr(i, "symbol") == "000300.SH");
                let p = hs.and_then(|x| jf(x, "pct"));
                kpi_card(
                    &mut cols[1],
                    "沪深300",
                    &num(hs.and_then(|x| jf(x, "close")), 2),
                    p.map(sign_color).unwrap_or(MUTED),
                    &pct(p),
                );
                kpi_card(
                    &mut cols[2],
                    "全市场成交",
                    &format!("{:.0} 亿", jf(m, "amount_yi").unwrap_or(0.0)),
                    TEXT,
                    &format!("较前日 {}", pct(jf(m, "amount_chg"))),
                );
                kpi_card(
                    &mut cols[3],
                    "涨 / 跌",
                    &format!("{} / {}", ji(b, "up").unwrap_or(0), ji(b, "down").unwrap_or(0)),
                    TEXT,
                    &format!(
                        "平 {} · 上涨占比 {:.1}%",
                        ji(b, "flat").unwrap_or(0),
                        jf(b, "up_ratio").unwrap_or(0.0) * 100.0
                    ),
                );
                kpi_card(
                    &mut cols[4],
                    "涨停 / 跌停",
                    &format!(
                        "{} / {}",
                        ji(b, "limit_up").unwrap_or(0),
                        ji(b, "limit_down").unwrap_or(0)
                    ),
                    TEXT,
                    &format!("炸板 {}", ji(b, "touched_up").unwrap_or(0)),
                );
            });
            ui.add_space(8.0);
            let idx = jarr(m, "indices");
            if !idx.is_empty() {
                egui::Grid::new("review_idx_grid")
                    .num_columns(5)
                    .spacing([18.0, 4.0])
                    .show(ui, |ui| {
                        for h in ["指数", "收盘", "涨跌", "近5日", "近20日"] {
                            ui.label(RichText::new(h).size(FS_MICRO).color(FAINT));
                        }
                        ui.end_row();
                        for it in idx {
                            ui.label(RichText::new(jstr(it, "name")).size(FS_SMALL).color(TEXT));
                            ui.label(RichText::new(num(jf(it, "close"), 2)).size(FS_SMALL).color(TEXT));
                            let p = jf(it, "pct");
                            ui.label(
                                RichText::new(pct(p))
                                    .size(FS_SMALL)
                                    .color(p.map(sign_color).unwrap_or(MUTED)),
                            );
                            let r5 = jf(it, "ret5");
                            ui.label(
                                RichText::new(pct(r5))
                                    .size(FS_SMALL)
                                    .color(r5.map(sign_color).unwrap_or(MUTED)),
                            );
                            let r20 = jf(it, "ret20");
                            ui.label(
                                RichText::new(pct(r20))
                                    .size(FS_SMALL)
                                    .color(r20.map(sign_color).unwrap_or(MUTED)),
                            );
                            ui.end_row();
                        }
                    });
            }
            let sec = m.get("sectors").unwrap_or(&serde_json::Value::Null);
            let top = jarr(sec, "top");
            let bottom = jarr(sec, "bottom");
            if !top.is_empty() || !bottom.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new("行业领涨").size(FS_MICRO).color(FAINT));
                    for s in top.iter().take(4) {
                        let p = jf(s, "pct");
                        pill(ui, &format!("{} {}", jstr(s, "name"), pct(p)), p.map(sign_color).unwrap_or(MUTED));
                    }
                    ui.label(RichText::new("领跌").size(FS_MICRO).color(FAINT));
                    for s in bottom.iter().take(4) {
                        let p = jf(s, "pct");
                        pill(ui, &format!("{} {}", jstr(s, "name"), pct(p)), p.map(sign_color).unwrap_or(MUTED));
                    }
                });
            }
        });
    }

    fn quotes_section(
        &self,
        ui: &mut egui::Ui,
        quotes: &[Quote],
        live_error: Option<&str>,
        loading: bool,
    ) {
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::section_header(ui, "自选股实时行情", &format!("{} 只 · 来源 qrealtime（东财→腾讯→新浪）", self.watchlist.len()));
            if let Some(e) = live_error {
                ui.label(RichText::new(format!("实时抓取失败：{e}")).size(FS_SMALL).color(UP));
            }
            if quotes.is_empty() {
                ui.label(
                    RichText::new(if loading {
                        "正在抓取自选行情…"
                    } else {
                        "暂无行情，点击右上角『一键刷新』"
                    })
                    .size(FS_SMALL)
                    .color(MUTED),
                );
                return;
            }
            egui::Grid::new("review_quotes_grid")
                .num_columns(6)
                .spacing([18.0, 4.0])
                .show(ui, |ui| {
                    for h in ["代码", "名称", "现价", "涨跌", "成交额(亿)", "时间"] {
                        ui.label(RichText::new(h).size(FS_MICRO).color(FAINT));
                    }
                    ui.end_row();
                    for q in quotes {
                        ui.label(RichText::new(&q.code).size(FS_SMALL).color(TEXT));
                        ui.label(RichText::new(&q.name).size(FS_SMALL).color(TEXT));
                        ui.label(RichText::new(format!("{:.2}", q.price)).size(FS_SMALL).color(TEXT));
                        ui.label(
                            RichText::new(format!("{:+.2}%", q.pct))
                                .size(FS_SMALL)
                                .color(sign_color(q.pct)),
                        );
                        ui.label(
                            RichText::new(format!("{:.2}", q.amount / 1e8))
                                .size(FS_SMALL)
                                .color(MUTED),
                        );
                        let hm: String = format_beijing(q.ts).chars().skip(11).take(5).collect();
                        ui.label(RichText::new(hm).size(FS_MICRO).color(FAINT));
                        ui.end_row();
                    }
                });
        });
    }

    fn signals_section(&self, ui: &mut egui::Ui, rep: &serde_json::Value) {
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::section_header(ui, "策略信号与候选", "来自最新每日报告（paper_candidates / walkforward）");
            let v = rep.get("verdict").unwrap_or(&serde_json::Value::Null);
            if jstr(v, "sell_date") != "" {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new(format!(
                            "最新已结算 {} → {}",
                            jstr(v, "buy_date"),
                            jstr(v, "sell_date")
                        ))
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                    let r = jf(v, "ret");
                    ui.label(RichText::new(format!("组合 {}", pct(r))).size(FS_SMALL).color(r.map(sign_color).unwrap_or(TEXT)));
                    let ex = jf(v, "excess");
                    ui.label(RichText::new(format!("超额 {}", pct(ex))).size(FS_SMALL).color(ex.map(sign_color).unwrap_or(TEXT)));
                    ui.label(
                        RichText::new(format!(
                            "命中 {:.0}% · IC {}",
                            jf(v, "hit_rate").unwrap_or(0.0) * 100.0,
                            num(jf(v, "ic"), 2)
                        ))
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                });
            }
            let pd = rep.get("pending").unwrap_or(&serde_json::Value::Null);
            if jstr(pd, "buy_date") != "" {
                let r = jf(pd, "avg_ret_since_buy");
                ui.label(
                    RichText::new(format!(
                        "在途 {} 只（{} 买入，预计 {} 结算）：浮动 {}",
                        ji(pd, "n_picks").unwrap_or(0),
                        jstr(pd, "buy_date"),
                        jstr(pd, "expected_sell_date"),
                        pct(r)
                    ))
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            }
            let sig = rep.get("signals").unwrap_or(&serde_json::Value::Null);
            let td = jstr(sig, "trade_date");
            let counts = sig.get("counts").and_then(|c| c.as_object());
            if let Some(c) = counts {
                let parts: Vec<String> = c.iter().map(|(k, v)| format!("{k} {}", v.as_i64().unwrap_or(0))).collect();
                ui.label(
                    RichText::new(format!("候选（{}）：{}", td, parts.join(" · ")))
                        .size(FS_SMALL)
                        .color(TEXT),
                );
            }
            let b5 = jarr(sig, "b_all5");
            if !b5.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new("b_all5 Top10").size(FS_MICRO).color(FAINT));
                egui::Grid::new("review_b5_grid")
                    .num_columns(6)
                    .spacing([18.0, 4.0])
                    .show(ui, |ui| {
                        for h in ["排名", "代码", "名称", "评分", "收盘", "当日"] {
                            ui.label(RichText::new(h).size(FS_MICRO).color(FAINT));
                        }
                        ui.end_row();
                        for x in b5.iter().take(10) {
                            ui.label(RichText::new(ji(x, "rank").map(|r| r.to_string()).unwrap_or_default()).size(FS_SMALL).color(MUTED));
                            ui.label(RichText::new(jstr(x, "code")).size(FS_SMALL).color(TEXT));
                            ui.label(RichText::new(jstr(x, "name")).size(FS_SMALL).color(TEXT));
                            ui.label(RichText::new(num(jf(x, "score"), 4)).size(FS_SMALL).color(TEXT));
                            ui.label(RichText::new(num(jf(x, "close"), 2)).size(FS_SMALL).color(TEXT));
                            let p = jf(x, "pct");
                            ui.label(RichText::new(pct(p)).size(FS_SMALL).color(p.map(sign_color).unwrap_or(MUTED)));
                            ui.end_row();
                        }
                    });
            }
            let wf = jarr(sig, "wf_current");
            if !wf.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new("wf_current Top5").size(FS_MICRO).color(FAINT));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for x in wf.iter().take(5) {
                        let p = jf(x, "pct");
                        pill(
                            ui,
                            &format!("{} {} {}", jstr(x, "code"), jstr(x, "name"), pct(p)),
                            p.map(sign_color).unwrap_or(MUTED),
                        );
                    }
                });
            }
        });
    }

    fn paper_section(&self, ui: &mut egui::Ui, rep: &serde_json::Value) {
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let vt = rep.get("virtual").unwrap_or(&serde_json::Value::Null);
            let pools = jarr(vt, "pools");
            Self::section_header(ui, "虚拟资金池", &format!("{} 个池 · 只追加账本 · 收益与调仓动作", pools.len()));
            let st = rep.get("paper_auto").and_then(|p| p.get("state")).unwrap_or(&serde_json::Value::Null);
            if jstr(st, "last_status") != "" {
                ui.label(
                    RichText::new(format!(
                        "每日自动任务：{} · 上次检查 {} · 数据日 {} · {}",
                        jstr(st, "last_status"),
                        jstr(st, "last_check_at"),
                        jstr(st, "last_data_date"),
                        jstr(st, "last_message")
                    ))
                    .size(FS_MICRO)
                    .color(MUTED),
                );
            }
            if pools.is_empty() {
                ui.label(RichText::new("尚无虚拟资金池（在『虚拟资金池』页创建）").size(FS_SMALL).color(MUTED));
                return;
            }
            ui.add_space(6.0);
            for p in pools {
                let pool_id = jstr(p, "pool_id");
                let name = jstr(p, "name");
                let strat = jstr(p, "strategy");
                let equity = jf(p, "equity").unwrap_or(0.0);
                let cash = jf(p, "cash").unwrap_or(0.0);
                let mv = jf(p, "market_value").unwrap_or(0.0);
                let daily = jf(p, "daily_pnl");
                let nav = jf(p, "nav");
                let ret = review_pool_return(p);
                let npos = ji(p, "n_positions").unwrap_or(0);
                let nav_date = jstr(p, "nav_date");
                let actions = review_pool_actions(p);
                let positions = review_positions(p);
                let latest_run = review_latest_run(p);
                soft_card().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("{} · {}", pool_id, name)).size(FS_H2).color(TEXT).strong());
                        ui.label(RichText::new(qpaper::strategy_display(&strat)).size(FS_MICRO).color(ACCENT));
                        ui.label(
                            RichText::new(format!("净值日 {} · 持仓 {} 只", if nav_date.is_empty() { "—" } else { nav_date.as_str() }, npos))
                                .size(FS_MICRO)
                                .color(FAINT),
                        );
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("总资产 {}", fmt_yuan(equity))).size(FS_SMALL).color(TEXT).strong());
                        ui.label(
                            RichText::new(format!("总收益 {}", pct(ret)))
                                .size(FS_SMALL)
                                .color(ret.map(sign_color).unwrap_or(MUTED))
                                .strong(),
                        );
                        ui.label(
                            RichText::new(format!("今日盈亏 {}", daily.map(fmt_yuan).unwrap_or_else(|| "—".into())))
                                .size(FS_SMALL)
                                .color(daily.map(sign_color).unwrap_or(MUTED)),
                        );
                        ui.label(RichText::new(format!("持仓市值 {}", fmt_yuan(mv))).size(FS_SMALL).color(MUTED));
                        ui.label(RichText::new(format!("现金 {}", fmt_yuan(cash))).size(FS_SMALL).color(MUTED));
                        ui.label(RichText::new(format!("净值 {}", num(nav, 4))).size(FS_SMALL).color(TEXT));
                    });
                    ui.add_space(4.0);
                    let action_head = if actions.is_empty() {
                        match &latest_run {
                            Some((d, no, nf, nr)) => format!(
                                "最新调仓：{} 委托 {} 笔 · 成交 {} 笔 · 未成交 {} 笔（暂无成交明细）",
                                d, no, nf, nr
                            ),
                            None => "最新调仓：尚无调仓记录".to_string(),
                        }
                    } else {
                        let mut parts: Vec<String> = Vec::new();
                        for a in actions.iter().take(5) {
                            parts.push(format!(
                                "{} {} {} {} 股 @{}（{}）",
                                a.trade_date,
                                if a.side == "buy" { "买入" } else { "卖出" },
                                a.symbol,
                                a.qty,
                                num(Some(a.price), 3),
                                a.status_text
                            ));
                        }
                        let mut s = format!("最新调仓动作（{} 笔）：{}", actions.len(), parts.join("；"));
                        if let Some((d, no, nf, nr)) = &latest_run {
                            s.push_str(&format!(" ｜ 最近执行 {}：委托 {} 成交 {} 未成交 {}", d, no, nf, nr));
                        }
                        s
                    };
                    ui.label(RichText::new(action_head).size(FS_SMALL).color(TEXT));
                    let reasons: Vec<String> = actions
                        .iter()
                        .filter(|a| !a.reason.is_empty() || a.status_text.starts_with("未"))
                        .map(|a| format!("{} {}：{}", a.symbol, a.category, if a.reason.is_empty() { a.status_text.as_str() } else { a.reason.as_str() }))
                        .collect();
                    if !reasons.is_empty() {
                        ui.label(RichText::new(format!("动作原因：{}", reasons.join("；"))).size(FS_MICRO).color(UP));
                    }
                    if !positions.is_empty() {
                        ui.add_space(3.0);
                        ui.label(RichText::new("持仓简表").size(FS_MICRO).color(MUTED));
                        egui::Grid::new(format!("review_pool_positions_{}", pool_id))
                            .num_columns(5)
                            .spacing([14.0, 3.0])
                            .show(ui, |ui| {
                                for h in ["代码", "持仓(股)", "最近成交价", "最近成交日", "最近动作"] {
                                    ui.label(RichText::new(h).size(FS_MICRO).color(FAINT));
                                }
                                ui.end_row();
                                for row in &positions {
                                    ui.label(RichText::new(&row.symbol).size(FS_SMALL).color(TEXT));
                                    ui.label(RichText::new(format!("{}", row.qty)).size(FS_SMALL).color(TEXT));
                                    ui.label(RichText::new(num(row.last_price, 3)).size(FS_SMALL).color(MUTED));
                                    ui.label(RichText::new(if row.last_trade_date.is_empty() { "—" } else { row.last_trade_date.as_str() }).size(FS_SMALL).color(FAINT));
                                    ui.label(RichText::new(&row.action).size(FS_MICRO).color(MUTED));
                                    ui.end_row();
                                }
                            });
                    } else if npos == 0 {
                        ui.label(RichText::new("持仓简表：当前空仓").size(FS_MICRO).color(FAINT));
                    }
                });
                ui.add_space(6.0);
            }
        });
    }

    fn attention_section(&self, ui: &mut egui::Ui, rep: &serde_json::Value) {
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let at = rep.get("attention").unwrap_or(&serde_json::Value::Null);
            Self::section_header(ui, "关注度与事件", &jstr(at, "date"));
            ui.columns(2, |cols| {
                for (ci, key, title) in [
                    (0usize, "em", "东方财富人气榜 Top5"),
                    (1usize, "ths", "同花顺热榜 Top5"),
                ] {
                    let col = &mut cols[ci];
                    col.label(RichText::new(title).size(FS_MICRO).color(FAINT));
                    let rows = jarr(at, key);
                    if rows.is_empty() {
                        col.label(RichText::new("暂无数据").size(FS_SMALL).color(FAINT));
                    }
                    for x in rows.iter().take(5) {
                        let p = jf(x, "pct");
                        col.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{}. {} {}",
                                    ji(x, "rank").unwrap_or(0),
                                    jstr(x, "code"),
                                    jstr(x, "name")
                                ))
                                .size(FS_SMALL)
                                .color(TEXT),
                            );
                            ui.label(RichText::new(pct(p)).size(FS_SMALL).color(p.map(sign_color).unwrap_or(MUTED)));
                        });
                    }
                }
            });
            let ev = rep.get("events").unwrap_or(&serde_json::Value::Null);
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "名单相关：解禁 {} 条 · 龙虎榜 {} 条 · 公告 {} 条 · 央视新闻 {} 条",
                    ji(ev, "unlocks_relevant_count").unwrap_or(0),
                    jarr(ev, "lhb").len(),
                    ji(ev, "announcements_picks").unwrap_or(0),
                    ji(ev, "cctv").unwrap_or(0)
                ))
                .size(FS_SMALL)
                .color(MUTED),
            );
            let risks = jarr(rep, "risks");
            if !risks.is_empty() {
                ui.add_space(4.0);
                for r in risks.iter().take(5) {
                    let lvl = jstr(r, "level");
                    let color = if lvl == "warn" || lvl == "high" { UP } else { MUTED };
                    ui.label(RichText::new(format!("• {}", jstr(r, "text"))).size(FS_SMALL).color(color));
                }
            }
        });
    }

    /// 财经快讯：每条可点击展开/收起。
    /// - 折叠态：时间（精确到秒）· 来源 · 标题（过长以 … 截断）· 右侧「▸ 展开」提示；
    /// - 展开态：完整标题 + 完整正文（按换行/多段逐段渲染、自动换行）+ 可选原文链接；
    /// - 展开集合以 [`news_key`] 为键存放在 `self.expanded`，重抓/滚动/刷新后保持稳定；
    /// - 卡片内自带限高滚动区（最多显示 [`NEWS_SHOW_MAX`] 条），不影响主页面的整页滚动。
    fn news_section(&mut self, ui: &mut egui::Ui, news: &[NewsItem], rep: &serde_json::Value) {
        let mut toggled: Option<String> = None;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let nw = rep.get("news").unwrap_or(&serde_json::Value::Null);
            let cutoff = jstr(nw, "cutoff");
            let items = visible_news(news, NEWS_SHOW_MAX);
            let expanded_n = items
                .iter()
                .filter(|n| self.expanded.contains(&news_key(n)))
                .count();
            let expanded_note = if expanded_n > 0 {
                format!(" · 已展开 {expanded_n} 条")
            } else {
                String::new()
            };
            Self::section_header(
                ui,
                "财经快讯",
                &format!(
                    "实时抓取 {} 条 · 显示 {} 条{} · 点击条目展开/收起全文 · 报告统计截至 {}",
                    news.len(),
                    items.len(),
                    expanded_note,
                    if cutoff.is_empty() { "—" } else { &cutoff }
                ),
            );
            if items.is_empty() {
                ui.label(RichText::new("暂无快讯，点击右上角『一键刷新』").size(FS_SMALL).color(MUTED));
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("review_news_scroll")
                .max_height(560.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    for (i, n) in items.iter().enumerate() {
                        let key = news_key(n);
                        let expanded = self.expanded.contains(&key);
                        let full_title = news_title(n);
                        ui.push_id(("review_news_item", key.as_str()), |ui| {
                            // ---- 折叠态头部（整行可点击） ----
                            let row = ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(mono(news_time_hms(n.ts), FS_MICRO, FAINT));
                                ui.label(
                                    RichText::new(news_source_label(&n.source))
                                        .size(FS_MICRO)
                                        .color(ACCENT),
                                );
                                let shown_title = if expanded {
                                    full_title.clone()
                                } else {
                                    collapse_title(&full_title, NEWS_TITLE_COLLAPSED_CHARS)
                                };
                                let title_color = if expanded { ACCENT } else { TEXT };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(shown_title)
                                            .size(FS_SMALL)
                                            .strong()
                                            .color(title_color),
                                    )
                                    .wrap(),
                                );
                                let hint = if expanded { "▾ 收起" } else { "▸ 展开" };
                                let reserve = 52.0;
                                let gap = (ui.available_width() - reserve).max(0.0);
                                ui.add_space(gap);
                                ui.label(RichText::new(hint).size(FS_MICRO).color(ACCENT));
                            });
                            let resp = row.response.interact(egui::Sense::click());
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                toggled = Some(key.clone());
                            }
                            // ---- 展开态：完整标题 + 完整正文（多段/长文换行）+ 原文链接 ----
                            if expanded {
                                ui.add_space(4.0);
                                ui.indent(("review_news_body", key.as_str()), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&full_title)
                                                .size(FS_BODY)
                                                .strong()
                                                .color(TEXT),
                                        )
                                        .wrap(),
                                    );
                                    ui.add_space(3.0);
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
                                                egui::Label::new(
                                                    RichText::new(p).size(FS_SMALL).color(MUTED),
                                                )
                                                .wrap(),
                                            );
                                            ui.add_space(3.0);
                                        }
                                    }
                                    let url = n.url.trim();
                                    if !url.is_empty() {
                                        ui.add_space(2.0);
                                        ui.hyperlink_to(
                                            RichText::new("查看原文 ↗").size(FS_MICRO).color(ACCENT),
                                            url,
                                        );
                                    }
                                });
                            }
                            if i + 1 < items.len() {
                                ui.add_space(4.0);
                                hairline_soft(ui);
                                ui.add_space(4.0);
                            }
                        });
                    }
                });
        });
        if let Some(k) = toggled {
            toggle_expanded(&mut self.expanded, &k);
        }
    }
}

fn fmt_yi(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        "—".to_string()
    } else if v >= 1e12 {
        format!("{:.2} 万亿", v / 1e12)
    } else {
        format!("{:.0} 亿", v / 1e8)
    }
}

// ---------- 财经快讯：展开/收起与截断（纯函数，便于测试） ----------

/// 单次向各新闻源请求的条数（`qrealtime::fetch_news_with` 的 clamp 上限为 50）。
pub(crate) const NEWS_FETCH: usize = 50;
/// 卡片内最多展示的条数（超出由卡片内滚动区承载，不再只显示 12 条）。
pub(crate) const NEWS_SHOW_MAX: usize = 50;
/// 折叠态标题最多显示的字符数（超出以 … 截断，展开后显示完整标题）。
pub(crate) const NEWS_TITLE_COLLAPSED_CHARS: usize = 44;

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 快讯的稳定键：展开集合与 egui 控件 id 都用它（优先内容哈希，其次 来源+id+时间，最后 来源+时间+标题）。
pub(crate) fn news_key(n: &NewsItem) -> String {
    let h = n.hash.trim();
    if !h.is_empty() {
        return format!("h:{h}");
    }
    let id = n.id.trim();
    if !id.is_empty() {
        return format!("{}:{}:{}", n.source, id, n.ts);
    }
    format!("{}:{}:{}", n.source, n.ts, n.title.trim())
}

/// 完整标题：优先 `title`；为空时退化为正文前 60 字；都为空返回空串（该条不展示）。
pub(crate) fn news_title(n: &NewsItem) -> String {
    let t = n.title.trim();
    if !t.is_empty() {
        return t.to_string();
    }
    one_line(&n.content).chars().take(60).collect()
}

/// 折叠态标题：压成单行；超过 `max_chars` 个字符则截断并追加 `…`。
pub(crate) fn collapse_title(title: &str, max_chars: usize) -> String {
    let one = one_line(title);
    if one.chars().count() <= max_chars {
        return one;
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = one.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// 正文按换行拆成非空段落（统一 \r\n / \r，逐段 trim，不丢任何文字）。
pub(crate) fn news_body_paragraphs(content: &str) -> Vec<String> {
    content
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 展开/收起切换；返回切换后是否处于展开态。
pub(crate) fn toggle_expanded(set: &mut HashSet<String>, key: &str) -> bool {
    if set.remove(key) {
        false
    } else {
        set.insert(key.to_string());
        true
    }
}

/// 快讯时间，精确到秒（北京时间 HH:MM:SS）。
pub(crate) fn news_time_hms(ts: i64) -> String {
    format_beijing(ts).chars().skip(11).take(8).collect()
}

/// 来源中文名（未知来源保留原始标识，空则显示「快讯」）。
pub(crate) fn news_source_label(src: &str) -> String {
    match src.trim() {
        "cls" => "财联社".to_string(),
        "eastmoney" => "东财".to_string(),
        "sina7x24" => "新浪".to_string(),
        "" => "快讯".to_string(),
        other => other.to_string(),
    }
}

/// 可展示的快讯（标题与正文都为空则跳过），最多 `limit` 条。
pub(crate) fn visible_news(news: &[NewsItem], limit: usize) -> Vec<&NewsItem> {
    news.iter()
        .filter(|n| !news_title(n).trim().is_empty())
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        collapse_title, jarr, jf, ji, jstr, news_body_paragraphs, news_key, news_source_label,
        news_time_hms, news_title, num, pct, review_pool_actions, review_pool_return,
        review_positions, review_trade_action, toggle_expanded, visible_news, NewsItem,
        NEWS_SHOW_MAX, NEWS_TITLE_COLLAPSED_CHARS,
    };
    use std::collections::HashSet;

    fn item(id: &str, ts: i64, source: &str, title: &str, content: &str) -> NewsItem {
        NewsItem {
            id: id.to_string(),
            ts,
            source: source.to_string(),
            title: title.to_string(),
            content: content.to_string(),
            url: format!("https://example.com/{id}"),
            hash: format!("h{id}"),
        }
    }


    #[test]
    fn pct_and_num_format_missing_as_dash() {
        assert_eq!(pct(Some(0.0123)), "+1.23%");
        assert_eq!(pct(Some(-0.05)), "-5.00%");
        assert_eq!(pct(None), "—");
        assert_eq!(num(Some(3553.671), 2), "3553.67");
        assert_eq!(num(None, 2), "—");
    }

    #[test]
    fn json_accessors_handle_missing_and_wrong_type() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"s":"abc","n":1.5,"i":7,"a":[1,2],"bad":null}"#,
        )
        .unwrap();
        assert_eq!(jstr(&v, "s"), "abc");
        assert_eq!(jstr(&v, "missing"), "");
        assert_eq!(jstr(&v, "n"), "");
        assert_eq!(jf(&v, "n"), Some(1.5));
        assert_eq!(jf(&v, "i"), Some(7.0));
        assert_eq!(jf(&v, "s"), None);
        assert_eq!(ji(&v, "i"), Some(7));
        assert_eq!(ji(&v, "n"), None);
        assert_eq!(jarr(&v, "a").len(), 2);
        assert_eq!(jarr(&v, "missing").len(), 0);
        assert_eq!(jarr(&v, "s").len(), 0);
    }

    #[test]
    fn review_trade_action_classifies_filled_and_rejected() {
        let filled: serde_json::Value = serde_json::from_str(
            r#"{"trade_date":"2026-12-29","symbol":"002936.XSHE","side":"buy","qty":100,"price":1.70085,"amount":170.08,"fee":5.0,"status":"filled","note":""}"#,
        )
        .unwrap();
        let a = review_trade_action(&filled).unwrap();
        assert_eq!(a.status_text, "已买入");
        assert_eq!(a.category, "未成交");
        assert_eq!(a.qty, 100);

        let rej: serde_json::Value = serde_json::from_str(
            r#"{"trade_date":"2026-12-29","symbol":"000589.XSHE","side":"buy","qty":100,"price":0,"amount":0,"fee":0,"status":"rejected","note":"涨停不买（开盘价 4.31）"}"#,
        )
        .unwrap();
        let b = review_trade_action(&rej).unwrap();
        assert_eq!(b.status_text, "未买入：涨停不买（开盘价 4.31）");
        assert_eq!(b.category, "涨停不买");
        assert_eq!(b.reason, "涨停不买（开盘价 4.31）");

        let sell: serde_json::Value = serde_json::from_str(
            r#"{"trade_date":"2026-12-29","symbol":"000001.XSHE","side":"sell","qty":100,"price":10.0,"amount":1000.0,"fee":5.0,"status":"rejected","note":"跌停不卖（开盘价 9.00）"}"#,
        )
        .unwrap();
        let c = review_trade_action(&sell).unwrap();
        assert_eq!(c.status_text, "未卖出：跌停不卖（开盘价 9.00）");
        assert_eq!(c.category, "跌停不卖");
    }

    #[test]
    fn review_pool_summary_reads_returns_actions_and_positions() {
        let pool: serde_json::Value = serde_json::from_str(
            r#"{"pool_id":"pool-001","strategy":"b_all5","nav":0.999492,"cum_ret":-0.000508,"equity":9994.92,"cash":9824.92,"market_value":170,"daily_pnl":-5.08,"n_positions":1,"nav_date":"2026-12-29","positions":[{"symbol":"002936.XSHE","qty":100}],"recent_trades":[{"trade_date":"2026-12-29","symbol":"002936.XSHE","side":"buy","qty":100,"price":1.70085,"amount":170.08,"fee":5.0,"status":"filled","note":""}],"recent_runs":[{"trade_date":"2026-12-29","n_orders":1,"n_filled":1,"n_rejected":0}]}"#,
        )
        .unwrap();
        assert!((review_pool_return(&pool).unwrap() + 0.000508).abs() < 1e-9);
        let acts = review_pool_actions(&pool);
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].symbol, "002936.XSHE");
        assert_eq!(acts[0].status_text, "已买入");
        let pos = review_positions(&pool);
        assert_eq!(pos.len(), 1);
        assert_eq!(pos[0].qty, 100);
        assert_eq!(pos[0].last_price, Some(1.70085));
        assert_eq!(pos[0].action, "买入 100 股 @1.701");
    }

    #[test]
    fn review_pool_return_falls_back_to_nav_and_handles_empty_pool() {
        let pool: serde_json::Value = serde_json::from_str(
            r#"{"pool_id":"pool-002","nav":1.01,"positions":[],"recent_trades":[],"recent_runs":[]}"#,
        )
        .unwrap();
        assert!((review_pool_return(&pool).unwrap() - 0.01).abs() < 1e-9);
        assert!(review_pool_actions(&pool).is_empty());
        assert!(review_positions(&pool).is_empty());
        let empty: serde_json::Value = serde_json::from_str("{}").unwrap();
        assert_eq!(review_pool_return(&empty), None);
    }

    fn collapse_title_truncates_long_titles_and_flattens_whitespace() {
        // 不超过上限：原样单行显示。
        let short = "央行开展 5000 亿元\n逆回购操作";
        assert_eq!(collapse_title(short, 44), "央行开展 5000 亿元 逆回购操作");
        // 恰好等于上限：不截断、不加省略号。
        let exact: String = "字".repeat(NEWS_TITLE_COLLAPSED_CHARS);
        assert_eq!(collapse_title(&exact, NEWS_TITLE_COLLAPSED_CHARS), exact);
        // 超过上限：截到上限个字符 + …。
        let long: String = "财".repeat(NEWS_TITLE_COLLAPSED_CHARS + 10);
        let out = collapse_title(&long, NEWS_TITLE_COLLAPSED_CHARS);
        assert_eq!(out.chars().count(), NEWS_TITLE_COLLAPSED_CHARS + 1);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().filter(|c| *c == '…').count(), 1);
        // 上限为 0：返回空串而不是只输出省略号。
        assert_eq!(collapse_title("abc", 0), "");
        // 多字节字符（emoji/生僻字）按字符而非字节截断，不产生非法 UTF-8。
        let emoji = "📈📉".repeat(30);
        let cut = collapse_title(&emoji, 10);
        assert_eq!(cut.chars().count(), 11);
    }

    #[test]
    fn news_title_prefers_title_and_falls_back_to_content() {
        let with_title = item("1", 1, "cls", "  标题 A  ", "正文");
        assert_eq!(news_title(&with_title), "标题 A");
        let no_title = item("2", 1, "sina7x24", "  ", "第一行\n第二行 内容");
        assert_eq!(news_title(&no_title), "第一行 第二行 内容");
        let very_long = item("3", 1, "cls", "", &"长".repeat(100));
        assert_eq!(news_title(&very_long).chars().count(), 60);
        let empty = item("4", 1, "cls", "", "  \n ");
        assert_eq!(news_title(&empty), "");
    }

    #[test]
    fn toggle_expanded_adds_and_removes_stable_keys() {
        let a = item("1", 100, "cls", "A", "正文");
        let b = item("2", 100, "cls", "B", "正文");
        let mut set: HashSet<String> = HashSet::new();
        let ka = news_key(&a);
        let kb = news_key(&b);
        assert_eq!(ka, "h:h1");
        assert_ne!(ka, kb);
        // 同内容（hash 相同）重新抓取后 key 不变，展开态得以保留。
        assert_eq!(ka, news_key(&item("1", 999, "eastmoney", "A 改", "正文改")));
        // 展开 → 再点收起。
        assert!(toggle_expanded(&mut set, &ka));
        assert!(set.contains(&ka));
        assert!(!set.contains(&kb));
        assert!(toggle_expanded(&mut set, &kb));
        assert_eq!(set.len(), 2);
        assert!(!toggle_expanded(&mut set, &ka));
        assert!(!set.contains(&ka));
        assert!(set.contains(&kb));
        // 列表重抓后清理已消失的条目：b 保留、过期键移除。
        let fresh: HashSet<String> = [b.clone()].iter().map(news_key).collect();
        set.retain(|k| fresh.contains(k));
        assert_eq!(set.len(), 1);
        assert!(set.contains(&kb));
        // 无 hash 时退化为 来源:id:ts，再退化为 来源:ts:标题。
        let mut no_hash = item("7", 123, "cls", "T", "C");
        no_hash.hash.clear();
        assert_eq!(news_key(&no_hash), "cls:7:123");
        no_hash.id.clear();
        assert_eq!(news_key(&no_hash), "cls:123:T");
    }

    #[test]
    fn news_body_paragraphs_keeps_full_multiline_content() {
        let body = "第一段：央行公告。\n\n第二段：市场解读，\r\n第三行含 空格\r末行";
        assert_eq!(
            news_body_paragraphs(body),
            vec![
                "第一段：央行公告。".to_string(),
                "第二段：市场解读，".to_string(),
                "第三行含 空格".to_string(),
                "末行".to_string(),
            ]
        );
        // 不丢字：所有段落拼回去等于原文去掉空白行。
        let joined: String = news_body_paragraphs(body).concat();
        assert!(joined.contains("第一段：央行公告。") && joined.contains("末行"));
        assert!(news_body_paragraphs("   \n\n  ").is_empty());
        assert_eq!(news_body_paragraphs("单段无换行"), vec!["单段无换行".to_string()]);
    }

    #[test]
    fn news_time_hms_is_second_precision_beijing() {
        let ts = qrealtime::time::unix_from_beijing(2026, 12, 28, 9, 31, 5);
        assert_eq!(news_time_hms(ts), "09:31:05");
        let ts2 = qrealtime::time::unix_from_beijing(2026, 12, 28, 23, 59, 59);
        assert_eq!(news_time_hms(ts2), "23:59:59");
        // 同一分钟内相差 1 秒的两条快讯显示不同时间（旧实现只到分钟）。
        assert_ne!(news_time_hms(ts), news_time_hms(ts + 1));
        assert_eq!(news_time_hms(ts + 1), "09:31:06");
    }

    #[test]
    fn visible_news_skips_empty_items_and_shows_up_to_limit() {
        let mut list: Vec<NewsItem> = (0..60)
            .map(|i| item(&i.to_string(), 1000 + i, "cls", &format!("标题{i}"), "正文"))
            .collect();
        list.insert(1, item("e1", 5, "cls", "", " "));
        list.push(item("e2", 6, "cls", "", ""));
        // 50 条上限（不再只显示 12 条），空标题空正文被跳过。
        let shown = visible_news(&list, NEWS_SHOW_MAX);
        assert_eq!(NEWS_SHOW_MAX, 50);
        assert_eq!(shown.len(), 50);
        assert!(shown.iter().all(|n| !news_title(n).is_empty()));
        assert_eq!(visible_news(&list, 12).len(), 12);
        assert!(visible_news(&[], 50).is_empty());
    }

    #[test]
    fn news_source_labels_are_localized() {
        assert_eq!(news_source_label("cls"), "财联社");
        assert_eq!(news_source_label("eastmoney"), "东财");
        assert_eq!(news_source_label("sina7x24"), "新浪");
        assert_eq!(news_source_label(""), "快讯");
        assert_eq!(news_source_label("other"), "other");
    }
}
