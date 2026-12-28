//! 实时盘面页（tab = 14）：指数卡片 + 全A涨跌分布 + 涨跌停池 + 行业板块榜 + 领涨领跌 + 上证分时。
//!
//! 数据全部经 `qrealtime::board` 抓取（兜底链：指数 腾讯→东财、全A涨跌分布 新浪→东财 clist、
//! 行业板块 东财→腾讯、领涨/领跌 东财→新浪、上证分时 东财→腾讯）。各子项并发、错误隔离：
//! 单块失败只显示该块错误，其余照常展示。本文件只负责抓取调度、适配为 UI 模型与绘制。
//! 交易时段（09:15–15:05 工作日）每 10 秒自动刷新轻量块；涨跌分布 / 板块 / 领涨领跌 60 秒降频刷新。

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, RichText, Sense, Vec2};
use qrealtime::board as qb;
use qrealtime::http::{HttpClient, HttpConfig};
use qrealtime::time::{
    beijing_parts, format_beijing, is_trading_session, market_session, now_unix,
};

use crate::theme::*;

const REFRESH_SECS: u64 = 10;
/// 涨跌分布（新浪全A ~55 页）、行业板块（东财 clist）、领涨/领跌属重数据，降频刷新。
const FULL_REFRESH_SECS: u64 = 60;

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct IndexQuote {
    pub name: String,
    pub price: f64,
    pub change: f64,
    pub pct: f64,
    pub amount: f64,
}

#[derive(Clone, Default)]
pub struct Bucket {
    pub label: String,
    pub count: usize,
}

#[derive(Clone, Default)]
pub struct StockRow {
    pub code: String,
    pub name: String,
    pub price: f64,
    pub pct: f64,
    pub amount: f64,
}

#[derive(Clone, Default)]
pub struct LimitStock {
    pub code: String,
    pub name: String,
    pub price: f64,
    pub pct: f64,
    pub turnover: f64,
    pub industry: String,
    pub streak: u32,
    pub first_time: String,
}

#[derive(Clone, Default)]
pub struct SectorQuote {
    pub code: String,
    pub name: String,
    pub pct: f64,
    pub up: usize,
    pub down: usize,
    pub leader: String,
    pub leader_pct: f64,
}

#[derive(Clone, Default)]
pub struct MinutePoint {
    pub time: String,
    pub price: f64,
    pub avg: f64,
}

#[derive(Clone, Default)]
pub struct Breadth {
    pub up: usize,
    pub down: usize,
    pub flat: usize,
    pub total: usize,
    pub limit_up: usize,
    pub limit_down: usize,
    /// true = 头部涨跌停家数已用涨跌停池长度校正（精确）；false = 与桶同口径的近似值。
    pub limit_from_pool: bool,
    pub buckets: Vec<Bucket>,
    pub gainers: Vec<StockRow>,
    pub losers: Vec<StockRow>,
}

#[derive(Clone, Default)]
pub struct BoardData {
    pub indices: Vec<IndexQuote>,
    pub breadth: Breadth,
    pub limit_up: Vec<LimitStock>,
    pub limit_down: Vec<LimitStock>,
    pub limit_date: String,
    pub sectors: Vec<SectorQuote>,
    pub intraday: Vec<MinutePoint>,
    pub prev_close: f64,
    pub updated_at: String,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------------------
// 抓取（qrealtime::board）与适配
// ---------------------------------------------------------------------------

/// 把请求错误压成一句可读原因（去掉 URL、reqwest 文档链接等噪声）。
pub fn short_err(e: &str) -> String {
    let low = e.to_lowercase();
    let what = if low.contains("peer closed connection") || low.contains("unexpected-eof") {
        "连接被服务端断开（疑似限流）"
    } else if low.contains("timed out") || low.contains("timeout") {
        "请求超时"
    } else if low.contains("dns") || low.contains("resolve") {
        "域名解析失败"
    } else if low.contains("json") {
        "响应解析失败"
    } else {
        e.split(" for url")
            .next()
            .unwrap_or(e)
            .split("https://")
            .next()
            .unwrap_or(e)
            .trim()
    };
    what.chars().take(48).collect()
}

fn join_thread<T>(r: std::thread::Result<Result<T, String>>, what: &str) -> Result<T, String> {
    match r {
        Ok(v) => v,
        Err(_) => Err(format!("{what}抓取线程异常")),
    }
}

fn from_qindex(q: &qb::IndexQuote) -> IndexQuote {
    IndexQuote {
        name: q.name.clone(),
        price: q.price,
        change: q.change,
        pct: q.pct,
        amount: q.amount,
    }
}

fn from_qlimit(s: &qb::LimitStock) -> LimitStock {
    LimitStock {
        code: s.code.clone(),
        name: s.name.clone(),
        price: s.price,
        pct: s.pct,
        turnover: s.turnover,
        industry: s.reason.clone(),
        streak: s.streak,
        first_time: s.first_time.clone(),
    }
}

fn from_qstock(s: &qb::LimitStock) -> StockRow {
    StockRow {
        code: s.code.clone(),
        name: s.name.clone(),
        price: s.price,
        pct: s.pct,
        amount: s.amount,
    }
}

fn from_qsector(s: &qb::SectorQuote) -> SectorQuote {
    SectorQuote {
        code: s.code.clone(),
        name: s.name.clone(),
        pct: s.pct,
        up: s.up,
        down: s.down,
        leader: s.leader.clone(),
        leader_pct: s.leader_pct,
    }
}

/// qrealtime 市场宽度 → UI 模型（附上来自领涨 / 领跌榜的 gainers / losers）。
fn breadth_from(b: &qb::MarketBreadth, gainers: Vec<StockRow>, losers: Vec<StockRow>) -> Breadth {
    Breadth {
        up: b.up,
        down: b.down,
        flat: b.flat,
        total: b.total,
        limit_up: b.limit_up,
        limit_down: b.limit_down,
        limit_from_pool: false,
        buckets: b
            .buckets
            .iter()
            .map(|x| Bucket {
                label: x.label.clone(),
                count: x.count,
            })
            .collect(),
        gainers,
        losers,
    }
}

/// 抓取盘面。`heavy = false` 时只刷新轻量块（指数 / 涨跌停池 / 分时），
/// 涨跌分布、行业板块、领涨 / 领跌沿用 `prev`（60s 降频）；首轮（`prev = None`）总是全量。
/// 各子项并发、错误隔离：失败块保留 `prev` 数据，并在 `errors` 里记一句原因。
pub fn fetch_board(prev: Option<&BoardData>, heavy: bool) -> BoardData {
    let do_heavy = heavy || prev.is_none();
    let now = now_unix();
    let mut out = BoardData {
        updated_at: format_beijing(now),
        ..BoardData::default()
    };
    let (y, mo, d, _, _, _) = beijing_parts(now);
    out.limit_date = format!("{y}-{mo:02}-{d:02}");

    let cfg = HttpConfig {
        timeout: Duration::from_secs(8),
        retries: 2,
        backoff: Duration::from_millis(200),
        ..HttpConfig::default()
    };
    let client = match HttpClient::new(cfg) {
        Ok(c) => c,
        Err(e) => {
            out.errors
                .push(format!("HTTP 初始化: {}", short_err(&format!("{e:#}"))));
            return out;
        }
    };

    let (idx, br, sec, lu, ld, lead, lag, intra) = std::thread::scope(|s| {
        let h_idx = s.spawn(|| qb::fetch_index_quotes_with(&client));
        let h_br = do_heavy.then(|| s.spawn(|| qb::fetch_breadth_with(&client)));
        let h_sec = do_heavy.then(|| s.spawn(|| qb::fetch_sectors_with(&client)));
        let h_lu = s.spawn(|| qb::fetch_limit_pool_with(&client, true));
        let h_ld = s.spawn(|| qb::fetch_limit_pool_with(&client, false));
        let h_lead = do_heavy.then(|| s.spawn(|| qb::fetch_leaders_with(&client)));
        let h_lag = do_heavy.then(|| s.spawn(|| qb::fetch_laggards_with(&client)));
        let h_intra = s.spawn(|| qb::fetch_sh_intraday_with(&client));
        (
            h_idx.join(),
            h_br.map(|h| h.join()),
            h_sec.map(|h| h.join()),
            h_lu.join(),
            h_ld.join(),
            h_lead.map(|h| h.join()),
            h_lag.map(|h| h.join()),
            h_intra.join(),
        )
    });

    // 指数（腾讯主 → 东财兜底在 qrealtime 内）
    match join_thread(idx, "指数") {
        Ok(v) => out.indices = v.iter().map(from_qindex).collect(),
        Err(e) => out.errors.push(format!("指数: {}", short_err(&e))),
    }

    // 涨跌停池
    match join_thread(lu, "涨停池") {
        Ok(v) => out.limit_up = v.iter().map(from_qlimit).collect(),
        Err(e) => out.errors.push(format!("涨停池: {}", short_err(&e))),
    }
    match join_thread(ld, "跌停池") {
        Ok(v) => out.limit_down = v.iter().map(from_qlimit).collect(),
        Err(e) => out.errors.push(format!("跌停池: {}", short_err(&e))),
    }

    // 领涨 / 领跌（重数据）
    let mut leaders: Option<Vec<StockRow>> = None;
    let mut laggers: Option<Vec<StockRow>> = None;
    if let Some(h) = lead {
        match join_thread(h, "领涨股") {
            Ok(v) => leaders = Some(v.iter().map(from_qstock).collect()),
            Err(e) => out.errors.push(format!("领涨股: {}", short_err(&e))),
        }
    }
    if let Some(h) = lag {
        match join_thread(h, "领跌股") {
            Ok(v) => laggers = Some(v.iter().map(from_qstock).collect()),
            Err(e) => out.errors.push(format!("领跌股: {}", short_err(&e))),
        }
    }

    // 涨跌分布（重数据；失败沿用上一轮）。新浪全A约 56 页、任一页失败即整次失败，
    // 因此失败后隔 300ms 原地再试一次。
    let mut breadth: Option<Breadth> = None;
    if let Some(h) = br {
        let mut res = join_thread(h, "涨跌分布");
        if res.is_err() {
            std::thread::sleep(Duration::from_millis(300));
            res = qb::fetch_breadth_with(&client);
        }
        match res {
            Ok(b) => {
                let g = leaders
                    .clone()
                    .or_else(|| prev.map(|p| p.breadth.gainers.clone()))
                    .unwrap_or_default();
                let l = laggers
                    .clone()
                    .or_else(|| prev.map(|p| p.breadth.losers.clone()))
                    .unwrap_or_default();
                breadth = Some(breadth_from(&b, g, l));
            }
            Err(e) => out.errors.push(format!("涨跌分布: {}", short_err(&e))),
        }
    }
    out.breadth = match breadth {
        Some(b) => b,
        None => prev.map(|p| p.breadth.clone()).unwrap_or_default(),
    };

    // 行业板块（重数据；失败沿用上一轮）
    if let Some(h) = sec {
        match join_thread(h, "行业板块") {
            Ok(v) => out.sectors = v.iter().map(from_qsector).collect(),
            Err(e) => {
                out.errors.push(format!("行业板块: {}", short_err(&e)));
                out.sectors = prev.map(|p| p.sectors.clone()).unwrap_or_default();
            }
        }
    } else {
        out.sectors = prev.map(|p| p.sectors.clone()).unwrap_or_default();
    }

    // 上证分时（东财主 → 腾讯兜底）；盘前为空不算错误
    match join_thread(intra, "分时") {
        Ok(v) => {
            out.intraday = v
                .iter()
                .map(|p| MinutePoint {
                    time: p.time.clone(),
                    price: p.price,
                    avg: p.avg,
                })
                .collect();
        }
        Err(e) if e.contains("为空") || e.contains("暂无") => {}
        Err(e) => out.errors.push(format!("分时: {}", short_err(&e))),
    }

    // 涨跌停家数用池子长度校正
    if !out.limit_up.is_empty() {
        out.breadth.limit_up = out.limit_up.len();
        out.breadth.limit_from_pool = true;
    }
    if !out.limit_down.is_empty() {
        out.breadth.limit_down = out.limit_down.len();
        out.breadth.limit_from_pool = true;
    }

    // 昨收 = 上证指数现价 − 涨跌额（指数列表首位固定为上证指数）
    out.prev_close = out
        .indices
        .first()
        .map(|q| q.price - q.change)
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| prev.map(|p| p.prev_close))
        .unwrap_or(0.0);

    out
}

// ---------------------------------------------------------------------------
// 状态与刷新调度
// ---------------------------------------------------------------------------

enum BoardMsg {
    Done(Box<BoardData>),
}

pub struct BoardState {
    ctx: egui::Context,
    tx: Sender<BoardMsg>,
    rx: Receiver<BoardMsg>,
    pub data: Option<BoardData>,
    pub loading: bool,
    pub last_attempt: Option<Instant>,
    pub last_full: Option<Instant>,
    pub last_error: Option<String>,
    pub auto: bool,
    pub limit_tab: usize,
}

impl BoardState {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            ctx,
            tx,
            rx,
            data: None,
            loading: false,
            last_attempt: None,
            last_full: None,
            last_error: None,
            auto: true,
            limit_tab: 0,
        }
    }

    pub fn start_refresh(&mut self) {
        self.start_refresh_mode(true);
    }

    fn start_refresh_mode(&mut self, heavy: bool) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.last_attempt = Some(Instant::now());
        if heavy {
            self.last_full = Some(Instant::now());
        }
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let prev = self.data.clone();
        std::thread::spawn(move || {
            let d = fetch_board(prev.as_ref(), heavy);
            let _ = tx.send(BoardMsg::Done(Box::new(d)));
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BoardMsg::Done(d) => {
                    self.loading = false;
                    let d = *d;
                    if d.indices.is_empty()
                        && d.breadth.total == 0
                        && d.sectors.is_empty()
                        && d.intraday.is_empty()
                    {
                        self.last_error = Some(if d.errors.is_empty() {
                            "全部数据源为空".to_string()
                        } else {
                            d.errors.join("；")
                        });
                    } else {
                        self.last_error = None;
                    }
                    self.data = Some(d);
                }
            }
        }
    }

    /// 每帧调用：消费结果 + 交易时段定时刷新。
    pub fn tick(&mut self) {
        self.poll();
        let now = Instant::now();
        let due = self
            .last_attempt
            .map(|t| now.duration_since(t) >= Duration::from_secs(REFRESH_SECS))
            .unwrap_or(true);
        if self.auto && is_trading_session(now_unix()) && !self.loading && due {
            let heavy = self
                .last_full
                .map(|t| now.duration_since(t) >= Duration::from_secs(FULL_REFRESH_SECS))
                .unwrap_or(true);
            self.start_refresh_mode(heavy);
        }
        self.ctx.request_repaint_after(Duration::from_millis(500));
    }

    /// 首轮抓取完成（成功或失败）才视为可截图。
    pub fn ready_for_shot(&self) -> bool {
        self.data.is_some() || (!self.loading && self.last_error.is_some())
    }

    pub fn nav_badge(&self) -> Option<String> {
        if self.loading {
            Some("刷新".to_string())
        } else {
            None
        }
    }

    pub fn topbar_summary(&self) -> String {
        match &self.data {
            Some(d) => format!(
                "更新 {} · 涨 {} 跌 {}",
                d.updated_at, d.breadth.up, d.breadth.down
            ),
            None => "未加载".to_string(),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.tick();
        self.header(ui);
        ui.add_space(10.0);
        if let Some(err) = &self.last_error {
            strip_frame().show(ui, |ui| {
                ui.label(
                    RichText::new(format!("刷新失败：{err}（已保留上次数据）"))
                        .size(FS_SMALL)
                        .color(UP),
                );
            });
            ui.add_space(8.0);
        }
        let data = self.data.take();
        match &data {
            Some(d) => self.body(ui, d),
            None => self.empty_state(ui),
        }
        self.data = data;
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        strip_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "实时盘面");
                ui.label(
                    RichText::new("指数 · 涨跌分布 · 涨跌停池 · 行业板块 · 分时")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if self.loading {
                        "刷新中…"
                    } else {
                        "刷新"
                    };
                    if primary_button_sized(ui, label, !self.loading, 76.0, 28.0) {
                        self.start_refresh();
                    }
                    if chip_button(ui, "自动刷新 10s", self.auto) {
                        self.auto = !self.auto;
                    }
                    let (label, color) = session_label(market_session(now_unix()));
                    pill(ui, label, color);
                    if let Some(d) = &self.data {
                        pill_info(ui, "更新", &d.updated_at);
                    }
                });
            });
        });
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                if self.loading {
                    ui.spinner();
                    ui.label(
                        RichText::new("正在抓取盘面数据…")
                            .size(FS_BODY)
                            .color(MUTED),
                    );
                } else {
                    ui.label(RichText::new("暂无盘面数据").size(FS_BODY).color(MUTED));
                    ui.label(
                        RichText::new("数据源为东方财富/新浪公开行情接口，需联网；点击刷新重试")
                            .size(FS_SMALL)
                            .color(FAINT),
                    );
                    ui.add_space(6.0);
                    if primary_button_sized(ui, "立即刷新", true, 96.0, 30.0) {
                        self.start_refresh();
                    }
                }
                ui.add_space(24.0);
            });
        });
    }

    fn body(&mut self, ui: &mut egui::Ui, data: &BoardData) {
        if !data.errors.is_empty() {
            strip_frame().show(ui, |ui| {
                ui.label(
                    RichText::new(format!("部分数据源失败：{}", data.errors.join("；")))
                        .size(FS_SMALL)
                        .color(UP),
                );
            });
            ui.add_space(8.0);
        }

        if !data.indices.is_empty() {
            let n = data.indices.len().min(6);
            ui.columns(n, |cols| {
                for (i, q) in data.indices.iter().take(n).enumerate() {
                    index_card(&mut cols[i], q);
                }
            });
            ui.add_space(10.0);
        }

        ui.columns(2, |cols| {
            breadth_card(&mut cols[0], &data.breadth);
            limits_card(&mut cols[1], &mut self.limit_tab, data);
        });
        ui.add_space(10.0);

        ui.columns(2, |cols| {
            sectors_card(&mut cols[0], &data.sectors);
            leaders_card(&mut cols[1], &data.breadth);
        });
        ui.add_space(10.0);

        intraday_card(ui, data);
    }
}

fn session_label(sess: &str) -> (&'static str, Color32) {
    match sess {
        "morning" => ("交易中 · 上午", UP),
        "afternoon" => ("交易中 · 下午", UP),
        "lunch_break" => ("午间休市", MUTED),
        "pre_open" => ("盘前", MUTED),
        "closed" => ("已收盘", MUTED),
        "holiday" => ("节假日休市", MUTED),
        _ => ("周末休市", MUTED),
    }
}

fn fmt_num(v: f64, d: usize) -> String {
    if v.is_finite() {
        format!("{v:.d$}")
    } else {
        "-".to_string()
    }
}

/// 金额（元）→ 亿 / 万亿。
fn fmt_amt(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "-".to_string();
    }
    if v >= 1e12 {
        format!("{:.2} 万亿", v / 1e12)
    } else if v >= 1e8 {
        format!("{:.1} 亿", v / 1e8)
    } else {
        format!("{:.0} 万", v / 1e4)
    }
}

// ---------------------------------------------------------------------------
// 卡片绘制
// ---------------------------------------------------------------------------

fn index_card(ui: &mut egui::Ui, q: &IndexQuote) {
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(&q.name).size(FS_SMALL).color(MUTED));
        ui.label(mono(fmt_num(q.price, 2), 19.0, sign_color(q.pct)));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(mono(format!("{:+.2}%", q.pct), FS_SMALL, sign_color(q.pct)));
            ui.label(mono(
                format!("{:+.2}", q.change),
                FS_MICRO,
                sign_color(q.pct),
            ));
        });
        ui.label(
            RichText::new(format!("成交 {}", fmt_amt(q.amount)))
                .size(FS_MICRO)
                .color(FAINT),
        );
    });
}

fn draw_bars(ui: &mut egui::Ui, buckets: &[Bucket], height: f32) {
    let n = buckets.len();
    if n == 0 {
        return;
    }
    let width = ui.available_width().max(200.0);
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let p = ui.painter_at(rect);
    let max = buckets.iter().map(|b| b.count).max().unwrap_or(1).max(1) as f32;
    let label_h = 16.0;
    let plot = egui::Rect::from_min_max(
        Pos2::new(rect.left(), rect.top() + 14.0),
        Pos2::new(rect.right(), rect.bottom() - label_h),
    );
    let gap = 6.0;
    let bw = ((plot.width() - gap * (n as f32 - 1.0)) / n as f32).max(6.0);
    for (i, b) in buckets.iter().enumerate() {
        let x0 = plot.left() + i as f32 * (bw + gap);
        let h = (plot.height() * (b.count as f32 / max)).max(if b.count > 0 { 2.0 } else { 0.0 });
        let bar = egui::Rect::from_min_max(
            Pos2::new(x0, plot.bottom() - h),
            Pos2::new(x0 + bw, plot.bottom()),
        );
        let color = if i < 5 {
            DOWN
        } else if i == 5 {
            FAINT
        } else {
            UP
        };
        p.rect_filled(bar, CornerRadius::same(2), tint(color, 200));
        p.text(
            Pos2::new(x0 + bw / 2.0, plot.bottom() - h - 2.0),
            Align2::CENTER_BOTTOM,
            format!("{}", b.count),
            FontId::monospace(10.0),
            color,
        );
        p.text(
            Pos2::new(x0 + bw / 2.0, rect.bottom() - label_h / 2.0),
            Align2::CENTER_CENTER,
            bucket_display_label(&b.label),
            FontId::proportional(10.0),
            MUTED,
        );
    }
}

/// 柱状图两端桶标签改写：qrealtime 的「涨停 / 跌停」桶按全A涨跌幅 ±9.8% 近似统计，
/// 与涨跌停池家数不是同一口径，轴上直接写阈值，避免与头部「涨停 N / 跌停 N」混淆。
fn bucket_display_label(label: &str) -> &str {
    match label {
        "涨停" => "≥9.8%",
        "跌停" => "≤-9.8%",
        _ => label,
    }
}

/// 全A涨跌分布卡片的口径说明（按头部涨跌停是否来自涨跌停池校正切换）。
fn breadth_note(limit_from_pool: bool) -> &'static str {
    if limit_from_pool {
        "注：头部涨停/跌停家数按东财涨跌停池校正（精确家数）；柱状图两端「≥9.8% / ≤-9.8%」桶为全A涨跌幅近似统计（含 20cm/30cm 等未封板个股），两者口径不同，桶计数通常大于头部家数。"
    } else {
        "注：本轮未取到涨跌停池，头部涨停/跌停与柱状图两端桶同为全A涨跌幅 ≥9.8% / ≤-9.8% 的近似口径（含 20cm/30cm 等未封板个股）。"
    }
}

fn breadth_card(ui: &mut egui::Ui, b: &Breadth) {
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            section_title(ui, "全A涨跌分布");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("共 {} 只", b.total))
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            });
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            ui.label(mono(format!("上涨 {}", b.up), FS_SMALL, UP));
            ui.label(mono(format!("平盘 {}", b.flat), FS_SMALL, MUTED));
            ui.label(mono(format!("下跌 {}", b.down), FS_SMALL, DOWN));
            ui.label(mono(format!("涨停 {}", b.limit_up), FS_SMALL, UP));
            ui.label(mono(format!("跌停 {}", b.limit_down), FS_SMALL, DOWN));
        });
        ui.add_space(4.0);
        draw_bars(ui, &b.buckets, 132.0);
        ui.add_space(2.0);
        ui.label(RichText::new(breadth_note(b.limit_from_pool)).size(FS_MICRO).color(FAINT));
    });
}

fn limits_card(ui: &mut egui::Ui, tab: &mut usize, data: &BoardData) {
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            section_title(ui, "涨跌停池");
            if !data.limit_date.is_empty() {
                ui.label(
                    RichText::new(format!("交易日 {}", data.limit_date))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if chip_button(ui, &format!("跌停 {}", data.limit_down.len()), *tab == 1) {
                    *tab = 1;
                }
                if chip_button(ui, &format!("涨停 {}", data.limit_up.len()), *tab == 0) {
                    *tab = 0;
                }
            });
        });
        ui.add_space(4.0);
        let up = *tab == 0;
        let rows = if up { &data.limit_up } else { &data.limit_down };
        if rows.is_empty() {
            ui.label(
                RichText::new("暂无数据（非交易日或未开盘）")
                    .size(FS_SMALL)
                    .color(FAINT),
            );
            return;
        }
        let w = ui.available_width();
        limit_header(ui, w, up);
        hairline_soft(ui);
        egui::ScrollArea::vertical()
            .max_height(214.0)
            .auto_shrink([false, true])
            .id_salt("limit_pool")
            .show(ui, |ui| {
                for s in rows {
                    limit_row(ui, w, s, up);
                }
            });
    });
}

fn limit_header(ui: &mut egui::Ui, w: f32, up: bool) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.30).max(70.0), 16.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| ui.label(RichText::new("名称").size(FS_MICRO).color(FAINT)),
        );
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.14).max(44.0), 16.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| ui.label(RichText::new("涨幅").size(FS_MICRO).color(FAINT)),
        );
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.14).max(36.0), 16.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(
                    RichText::new(if up { "连板" } else { "天数" })
                        .size(FS_MICRO)
                        .color(FAINT),
                )
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.20).max(48.0), 16.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| ui.label(RichText::new("换手").size(FS_MICRO).color(FAINT)),
        );
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width().max(20.0), 16.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(
                    RichText::new(if up { "首封" } else { "行业" })
                        .size(FS_MICRO)
                        .color(FAINT),
                )
            },
        );
    });
}

fn limit_row(ui: &mut egui::Ui, w: f32, s: &LimitStock, up: bool) {
    let color = if up { UP } else { DOWN };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.30).max(70.0), 18.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(RichText::new(&s.name).size(FS_BODY).color(TEXT)).truncate(),
                );
                ui.label(RichText::new(&s.code).size(FS_MICRO).color(FAINT));
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.14).max(44.0), 18.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(mono(format!("{:+.2}%", s.pct), FS_SMALL, color));
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.14).max(36.0), 18.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if up {
                    ui.label(mono(format!("{}板", s.streak.max(1)), FS_MICRO, ACCENT));
                } else {
                    ui.label(mono(format!("{}天", s.streak.max(1)), FS_MICRO, FAINT));
                }
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new((w * 0.20).max(48.0), 18.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(mono(format!("{:.1}%", s.turnover), FS_MICRO, MUTED));
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width().max(20.0), 18.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if up {
                    ui.label(mono(s.first_time.as_str(), FS_MICRO, FAINT));
                } else {
                    ui.add(
                        egui::Label::new(RichText::new(&s.industry).size(FS_MICRO).color(FAINT))
                            .truncate(),
                    );
                }
            },
        );
    });
}

fn sectors_card(ui: &mut egui::Ui, sectors: &[SectorQuote]) {
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            section_title(ui, "行业板块 · 涨幅榜");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{} 个板块", sectors.len()))
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            });
        });
        ui.add_space(4.0);
        if sectors.is_empty() {
            ui.label(
                RichText::new(
                    "暂无板块数据（东财 clist 接口被限流时需等待数分钟，60s 后自动重试）",
                )
                .size(FS_SMALL)
                .color(FAINT),
            );
            return;
        }
        let w = ui.available_width();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.allocate_ui_with_layout(
                Vec2::new((w * 0.34).max(70.0), 16.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| ui.label(RichText::new("板块").size(FS_MICRO).color(FAINT)),
            );
            ui.allocate_ui_with_layout(
                Vec2::new((w * 0.13).max(44.0), 16.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| ui.label(RichText::new("涨幅").size(FS_MICRO).color(FAINT)),
            );
            ui.allocate_ui_with_layout(
                Vec2::new((w * 0.16).max(48.0), 16.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| ui.label(RichText::new("涨/跌").size(FS_MICRO).color(FAINT)),
            );
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width().max(20.0), 16.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| ui.label(RichText::new("领涨股").size(FS_MICRO).color(FAINT)),
            );
        });
        hairline_soft(ui);
        egui::ScrollArea::vertical()
            .max_height(280.0)
            .auto_shrink([false, true])
            .id_salt("sector_list")
            .show(ui, |ui| {
                for s in sectors {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.allocate_ui_with_layout(
                            Vec2::new((w * 0.34).max(70.0), 18.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&s.name).size(FS_BODY).color(TEXT),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                        ui.allocate_ui_with_layout(
                            Vec2::new((w * 0.13).max(44.0), 18.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(mono(
                                    format!("{:+.2}%", s.pct),
                                    FS_SMALL,
                                    sign_color(s.pct),
                                ));
                            },
                        );
                        ui.allocate_ui_with_layout(
                            Vec2::new((w * 0.16).max(48.0), 18.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(mono(format!("{}/{}", s.up, s.down), FS_MICRO, MUTED));
                            },
                        );
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width().max(20.0), 18.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(mono(
                                    format!("{:+.2}%", s.leader_pct),
                                    FS_MICRO,
                                    sign_color(s.leader_pct),
                                ));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&s.leader).size(FS_SMALL).color(MUTED),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                    });
                }
            });
    });
}

fn leaders_card(ui: &mut egui::Ui, b: &Breadth) {
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            section_title(ui, "领涨 / 领跌股");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new("按涨跌幅排序前 10 / 后 10")
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
        });
        ui.add_space(4.0);
        if b.gainers.is_empty() && b.losers.is_empty() {
            ui.label(RichText::new("暂无个股数据").size(FS_SMALL).color(FAINT));
            return;
        }
        ui.columns(2, |cols| {
            leader_list(&mut cols[0], "领涨", &b.gainers, UP);
            leader_list(&mut cols[1], "领跌", &b.losers, DOWN);
        });
    });
}

fn leader_list(ui: &mut egui::Ui, title: &str, rows: &[StockRow], color: Color32) {
    ui.label(RichText::new(title).size(FS_SMALL).color(color));
    for (i, r) in rows.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(mono(format!("{:>2}", i + 1), FS_MICRO, FAINT));
            ui.add(egui::Label::new(RichText::new(&r.name).size(FS_SMALL).color(TEXT)).truncate());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(mono(format!("{:+.2}%", r.pct), FS_SMALL, color));
                ui.label(mono(fmt_num(r.price, 2), FS_MICRO, MUTED));
            });
        });
    }
}

fn intraday_card(ui: &mut egui::Ui, data: &BoardData) {
    card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            section_title(ui, "上证指数 · 分时");
            if let Some(p) = data.intraday.last() {
                let pct = if data.prev_close.is_finite() && data.prev_close > 0.0 {
                    (p.price / data.prev_close - 1.0) * 100.0
                } else {
                    f64::NAN
                };
                ui.label(mono(format!("{:.2}", p.price), FS_H2, sign_color(pct)));
                ui.label(mono(format!("{:+.2}%", pct), FS_SMALL, sign_color(pct)));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if data.prev_close.is_finite() {
                    ui.label(mono(
                        format!("昨收 {:.2}", data.prev_close),
                        FS_MICRO,
                        FAINT,
                    ));
                }
            });
        });
        ui.add_space(4.0);
        if data.intraday.is_empty() {
            ui.label(RichText::new("暂无分时数据").size(FS_SMALL).color(FAINT));
            return;
        }
        let times: Vec<String> = data.intraday.iter().map(|p| p.time.clone()).collect();
        let prices: Vec<f64> = data.intraday.iter().map(|p| p.price).collect();
        let avg: Vec<f64> = data.intraday.iter().map(|p| p.avg).collect();
        let pc = if data.prev_close.is_finite() {
            Some(data.prev_close)
        } else {
            None
        };
        let _ = crate::charts::draw_intraday(ui, &times, &prices, &avg, pc, 220.0);
    });
}

// ---------------------------------------------------------------------------
// 单测（纯解析逻辑，不联网）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_err_squashes_transport_noise() {
        let e = "error sending request for url (https://push2.eastmoney.com/api/qt/clist/get?pn=1): client error (SendRequest): connection error: peer closed connection without sending TLS close_notify: https://docs.rs/rustls/latest/rustls/manual/_03_howto/index.html#unexpected-eof";
        assert_eq!(short_err(e), "连接被服务端断开（疑似限流）");
        assert_eq!(short_err("operation timed out"), "请求超时");
        assert_eq!(short_err("bad json body"), "响应解析失败");
    }

    fn sample_limit() -> qb::LimitStock {
        qb::LimitStock {
            code: "600001".into(),
            name: "甲".into(),
            price: 11.0,
            pct: 10.0,
            amount: 1.5e8,
            turnover: 2.2,
            reason: "电子".into(),
            streak: 3,
            first_time: "09:25:00".into(),
            last_time: "14:30:00".into(),
        }
    }

    #[test]
    fn breadth_and_limit_adapt() {
        let b = qb::MarketBreadth {
            up: 1500,
            down: 3700,
            flat: 120,
            limit_up: 19,
            limit_down: 28,
            total: 5320,
            buckets: vec![
                qb::BreadthBucket {
                    label: "跌停".into(),
                    count: 28,
                },
                qb::BreadthBucket {
                    label: ">7%".into(),
                    count: 12,
                },
            ],
        };
        let gain = vec![from_qstock(&sample_limit())];
        let m = breadth_from(&b, gain, vec![]);
        assert_eq!(m.total, 5320);
        assert_eq!(m.limit_up, 19);
        assert!(!m.limit_from_pool, "未经涨跌停池校正时不应标记为池口径");
        assert_eq!(m.buckets.len(), 2);
        assert_eq!(m.buckets[0].label, "跌停");
        assert_eq!(m.buckets[0].count, 28);
        assert_eq!(m.gainers.len(), 1);
        assert_eq!(m.gainers[0].name, "甲");
        assert!((m.gainers[0].amount - 1.5e8).abs() < 1.0);

        let l = from_qlimit(&sample_limit());
        assert_eq!(l.industry, "电子");
        assert!((l.turnover - 2.2).abs() < 1e-9);
        assert_eq!(l.first_time, "09:25:00");
        assert_eq!(l.streak, 3);

        let s = from_qsector(&qb::SectorQuote {
            code: "BK0475".into(),
            name: "银行".into(),
            pct: 1.25,
            change: 10.0,
            price: 800.0,
            amount: 1.0e10,
            up: 30,
            down: 5,
            leader: "工商银行".into(),
            leader_pct: 3.1,
        });
        assert_eq!(s.name, "银行");
        assert_eq!(s.up, 30);
        assert_eq!(s.leader, "工商银行");
    }

    #[test]
    fn bucket_labels_disambiguate_limit_buckets() {
        // 两端桶改写成涨跌幅阈值，避免与头部「涨停 N / 跌停 N」的池口径家数混淆
        assert_eq!(bucket_display_label("涨停"), "≥9.8%");
        assert_eq!(bucket_display_label("跌停"), "≤-9.8%");
        assert_eq!(bucket_display_label(">7%"), ">7%");
        assert_eq!(bucket_display_label("平"), "平");
    }

    #[test]
    fn breadth_note_switches_with_pool_source() {
        let pool = breadth_note(true);
        let approx = breadth_note(false);
        assert_ne!(pool, approx);
        assert!(pool.contains("涨跌停池") && pool.contains("≥9.8%"));
        assert!(pool.contains("口径不同"));
        assert!(approx.contains("未取到涨跌停池") && approx.contains("同为"));
    }
}
