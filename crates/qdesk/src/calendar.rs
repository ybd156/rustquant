//! 日历页（tab = 12）：月历网格（交易日高亮 / 今天标记 / 选中日）+ 当日事件 + 本月事件列表。
//!
//! 交易日历直接读取本地行情数据 `reference/trade_calendar.parquet`（`qdata::Store::read_calendar`）；
//! 财经日历 / 新股申购 / 限售解禁 / 财报预约 / 分红除权按 `qrealtime` 日历接口契约接入
//! （后端落地前显示空态说明，不阻塞页面）。数据加载失败只显示错误提示，不影响界面交互。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use eframe::egui;
use egui::{Align2, CornerRadius, FontId, Pos2, RichText, Sense, Stroke, Vec2};
use qcore::{days_from_civil, format_date, weekday, Date};
use qrealtime::time::{beijing_parts, now_unix};

use crate::theme::*;

/// 单条日历事件（与具体数据源解耦，qrealtime 日历后端接入后映射到此结构）。
#[derive(Clone, Default)]
pub struct EventItem {
    pub title: String,
    pub detail: String,
    pub tag: String,
}

/// 某一日期的事件集合（5 类）。
#[derive(Clone, Default)]
pub struct DayEvents {
    pub date: String,
    pub econ: Vec<EventItem>,
    pub ipos: Vec<EventItem>,
    pub unlocks: Vec<EventItem>,
    pub earnings: Vec<EventItem>,
    pub dividends: Vec<EventItem>,
}

impl DayEvents {
    fn total(&self) -> usize {
        self.econ.len() + self.ipos.len() + self.unlocks.len() + self.earnings.len() + self.dividends.len()
    }
}

fn event_item(e: qrealtime::CalendarEvent) -> EventItem {
    EventItem {
        title: e.title,
        detail: e.detail,
        tag: e.tag,
    }
}

fn day_events_from_calendar(d: qrealtime::CalendarDay) -> DayEvents {
    DayEvents {
        date: d.date,
        econ: d.econ.into_iter().map(event_item).collect(),
        ipos: d.ipos.into_iter().map(event_item).collect(),
        unlocks: d.unlocks.into_iter().map(event_item).collect(),
        earnings: d.earnings.into_iter().map(event_item).collect(),
        dividends: d.dividends.into_iter().map(event_item).collect(),
    }
}

enum CalMsg {
    Trading(Result<Vec<Date>, String>),
    Events {
        req: u64,
        year: i32,
        month: u32,
        days: Vec<DayEvents>,
        warnings: Vec<String>,
        elapsed_ms: u64,
    },
}

pub struct CalendarState {
    ctx: egui::Context,
    tx: Sender<CalMsg>,
    rx: Receiver<CalMsg>,
    pub year: i32,
    pub month: u32,
    pub today: Date,
    pub selected: Date,
    pub trading: HashSet<Date>,
    pub loading: bool,
    pub loaded: bool,
    pub error: Option<String>,
    pub events: Vec<DayEvents>,
    pub events_loading: bool,
    pub events_loaded: bool,
    pub events_month: Option<(i32, u32)>,
    pub events_pending: Option<(i32, u32)>,
    pub events_elapsed_ms: Option<u64>,
    pub events_total: usize,
    pub events_error: Option<String>,
    events_req: u64,
}

impl CalendarState {
    pub fn new(ctx: egui::Context) -> Self {
        let (y, m, d, _, _, _) = beijing_parts(now_unix());
        let today = days_from_civil(y as i32, m, d);
        let (tx, rx) = mpsc::channel::<CalMsg>();
        Self {
            ctx,
            tx,
            rx,
            year: y as i32,
            month: m,
            today,
            selected: today,
            trading: HashSet::new(),
            loading: false,
            loaded: false,
            error: None,
            events: Vec::new(),
            events_loading: false,
            events_loaded: false,
            events_month: None,
            events_pending: None,
            events_elapsed_ms: None,
            events_total: 0,
            events_error: None,
            events_req: 0,
        }
    }

    pub fn ready_for_shot(&self) -> bool {
        let trade_ready = self.loaded || self.error.is_some();
        let events_ready = self.events_loaded || self.events_error.is_some();
        trade_ready && events_ready
    }

    pub fn nav_badge(&self) -> Option<String> {
        if self.loading {
            Some("载入".to_string())
        } else {
            None
        }
    }

    pub fn topbar_summary(&self) -> String {
        if let Some(e) = &self.error {
            return format!("交易日历加载失败：{}", e);
        }
        if !self.loaded {
            return "正在读取本地交易日历…".to_string();
        }
        let sel = format_date(self.selected);
        let tag = if self.trading.contains(&self.selected) {
            "交易日"
        } else {
            "非交易日"
        };
        if self.events_loading {
            format!(
                "交易日历 {} 天 · 事件加载中… · 已选 {}（{}）",
                self.trading.len(),
                sel,
                tag
            )
        } else {
            format!(
                "交易日历 {} 天 · 事件 {} 条 · 已选 {}（{}）",
                self.trading.len(),
                self.events_total,
                sel,
                tag
            )
        }
    }

    /// 首次进入页面时后台读取本地交易日历（不阻塞 UI）。
    pub fn ensure_loaded(&mut self, root: &str) {
        if self.loaded || self.loading {
            return;
        }
        self.start_load(root);
    }

    /// 当前月份的事件若未加载（或月份已切换），后台抓取 qrealtime 5 类事件。
    fn ensure_events(&mut self) {
        let key = (self.year, self.month);
        if self.events_loaded && self.events_month == Some(key) {
            return;
        }
        if self.events_loading && self.events_pending == Some(key) {
            return;
        }
        self.start_events(key);
    }

    fn start_events(&mut self, key: (i32, u32)) {
        let (start, end) = match qrealtime::calendar::month_range(key.0, key.1) {
            Ok(r) => r,
            Err(e) => {
                self.events_loading = false;
                self.events_pending = None;
                self.events_loaded = true;
                self.events_month = Some(key);
                self.events_error = Some(e);
                return;
            }
        };
        if self.events_month != Some(key) {
            self.events.clear();
            self.events_total = 0;
        }
        self.events_req = self.events_req.wrapping_add(1);
        let req = self.events_req;
        self.events_loading = true;
        self.events_pending = Some(key);
        self.events_elapsed_ms = None;
        self.events_error = None;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let snap = qrealtime::fetch_calendar(&start, &end);
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            let warnings = snap.errors.clone();
            let days: Vec<DayEvents> = snap
                .days()
                .into_iter()
                .map(day_events_from_calendar)
                .collect();
            let _ = tx.send(CalMsg::Events {
                req,
                year: key.0,
                month: key.1,
                days,
                warnings,
                elapsed_ms,
            });
            ctx.request_repaint();
        });
    }

    fn start_load(&mut self, root: &str) {
        self.loading = true;
        self.error = None;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let root = root.to_string();
        std::thread::spawn(move || {
            let res = (|| -> Result<Vec<Date>, String> {
                if root.trim().is_empty() {
                    return Err("未找到行情数据目录".to_string());
                }
                let store = qdata::Store {
                    root: PathBuf::from(&root),
                };
                store
                    .read_calendar()
                    .map_err(|e| format!("读取 reference/trade_calendar.parquet 失败: {e:#}"))
            })();
            let _ = tx.send(CalMsg::Trading(res));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                CalMsg::Trading(res) => {
                    self.loading = false;
                    self.loaded = true;
                    match res {
                        Ok(days) => {
                            self.trading = days.into_iter().collect();
                            self.error = None;
                        }
                        Err(e) => {
                            self.error = Some(e);
                        }
                    }
                }
                CalMsg::Events {
                    req,
                    year,
                    month,
                    days,
                    warnings,
                    elapsed_ms,
                } => {
                    if req != self.events_req {
                        continue;
                    }
                    self.events_loading = false;
                    self.events_pending = None;
                    self.events_loaded = true;
                    self.events_month = Some((year, month));
                    self.events_elapsed_ms = Some(elapsed_ms);
                    self.events_total = days.iter().map(|d| d.total()).sum();
                    self.events = days;
                    if warnings.is_empty() {
                        self.events_error = None;
                    } else if self.events_total == 0 {
                        self.events_error =
                            Some(format!("5 类事件抓取失败：{}", warnings.join("；")));
                    } else {
                        self.events_error =
                            Some(format!("部分数据源失败：{}", warnings.join("；")));
                    }
                }
            }
        }
    }

    fn prev_month(&mut self) {
        if self.month == 1 {
            self.month = 12;
            self.year -= 1;
        } else {
            self.month -= 1;
        }
        self.on_month_changed();
    }

    fn next_month(&mut self) {
        if self.month == 12 {
            self.month = 1;
            self.year += 1;
        } else {
            self.month += 1;
        }
        self.on_month_changed();
    }

    fn on_month_changed(&mut self) {
        let first = days_from_civil(self.year, self.month, 1);
        let last = days_from_civil(self.year, self.month, days_in_month(self.year, self.month));
        if self.selected < first || self.selected > last {
            self.selected = first;
        }
    }

    fn go_today(&mut self) {
        let (y, m, _) = qcore::civil_from_days(self.today);
        self.year = y;
        self.month = m;
        self.selected = self.today;
    }

    fn event_for(&self, date: Date) -> Option<&DayEvents> {
        let s = format_date(date);
        self.events.iter().find(|e| e.date == s)
    }

    fn event_count(&self, date: Date) -> usize {
        self.event_for(date).map(|e| e.total()).unwrap_or(0)
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, root: &str) {
        self.ensure_loaded(root);
        self.ensure_events();
        self.poll();

        let mut reload = false;
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "日历");
                ui.label(
                    RichText::new("交易日历 · 财经日历 · 新股申购 · 限售解禁 · 财报预约 · 分红除权")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_button_sized(ui, "刷新", !self.loading, 62.0, 28.0) {
                        reload = true;
                    }
                    if ghost_button(ui, "今天") {
                        self.go_today();
                    }
                    if ghost_button(ui, "▶") {
                        self.next_month();
                    }
                    ui.label(
                        RichText::new(format!("{:04} 年 {:02} 月", self.year, self.month))
                            .size(FS_H2)
                            .strong()
                            .color(TEXT),
                    );
                    if ghost_button(ui, "◀") {
                        self.prev_month();
                    }
                });
            });
            if let Some(e) = &self.error {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("交易日历加载失败：{e}"))
                        .size(FS_SMALL)
                        .color(UP),
                );
            } else if self.loading {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("正在读取本地交易日历（后台线程）…")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                });
            }
        });
        if reload {
            self.loaded = false;
            self.loading = false;
            self.events_loaded = false;
            self.events_month = None;
            self.events_error = None;
            self.start_load(root);
            let key = (self.year, self.month);
            self.start_events(key);
        }

        let mut retry_events = false;
        ui.add_space(8.0);
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                if self.events_loading {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!(
                            "正在后台抓取 {:04} 年 {:02} 月 财经日历 / 新股申购 / 限售解禁 / 财报预约 / 分红除权…",
                            self.year, self.month
                        ))
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                } else if let Some(e) = &self.events_error {
                    ui.label(
                        RichText::new(format!("日历事件加载失败：{e}"))
                            .size(FS_SMALL)
                            .color(UP),
                    );
                    if ghost_button(ui, "重试") {
                        retry_events = true;
                    }
                } else if self.events_loaded {
                    let ms = self.events_elapsed_ms.unwrap_or(0);
                    ui.label(
                        RichText::new(format!(
                            "数据源：qrealtime 日历（东财数据中心 5 类事件）+ 本地交易日历 · {:04} 年 {:02} 月事件 {} 条 · 加载 {:.2}s",
                            self.year,
                            self.month,
                            self.events_total,
                            ms as f64 / 1000.0
                        ))
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ghost_button(ui, "重试") {
                            retry_events = true;
                        }
                    });
                } else {
                    ui.label(
                        RichText::new("等待加载本月日历事件…")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                }
            });
        });
        if retry_events {
            let key = (self.year, self.month);
            self.start_events(key);
        }

        ui.add_space(10.0);
        ui.columns(2, |cols| {
            self.month_card(&mut cols[0]);
            self.selected_card(&mut cols[1]);
        });

        ui.add_space(10.0);
        self.month_list_card(ui);
    }

    fn month_card(&mut self, ui: &mut egui::Ui) {
        let mut clicked: Option<Date> = None;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "月历");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    legend_dot(ui, ACCENT, "交易日");
                    legend_dot(ui, MUTED, "休市");
                });
            });
            ui.add_space(6.0);
            let spacing = 5.0;
            let cell_w = ((ui.available_width() - spacing * 6.0) / 7.0).max(44.0);
            let cell_h = 72.0;
            let headers = ["一", "二", "三", "四", "五", "六", "日"];
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = spacing;
                for h in headers {
                    let (rect, _) = ui.allocate_exact_size(Vec2::new(cell_w, 18.0), Sense::hover());
                    ui.painter().text(
                        Pos2::new(rect.center().x, rect.center().y),
                        Align2::CENTER_CENTER,
                        h,
                        FontId::proportional(11.0),
                        MUTED,
                    );
                }
            });
            ui.add_space(2.0);

            let first = days_from_civil(self.year, self.month, 1);
            let lead = weekday(first) as usize; // 0 = 周一
            let ndays = days_in_month(self.year, self.month) as i32;
            let prev_ndays = if self.month == 1 {
                days_in_month(self.year - 1, 12) as i32
            } else {
                days_in_month(self.year, self.month - 1) as i32
            };
            let cells = lead + ndays as usize;
            let rows = (cells + 6) / 7;
            for row in 0..rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for col in 0..7 {
                        let idx = row * 7 + col;
                        let (day, in_month, date) = if idx < lead {
                            let d = prev_ndays - (lead as i32 - idx as i32) + 1;
                            let (y, m) = if self.month == 1 {
                                (self.year - 1, 12)
                            } else {
                                (self.year, self.month - 1)
                            };
                            (d, false, days_from_civil(y, m, d as u32))
                        } else if idx < lead + ndays as usize {
                            let d = (idx - lead + 1) as u32;
                            (d as i32, true, days_from_civil(self.year, self.month, d))
                        } else {
                            let d = (idx - lead - ndays as usize + 1) as i32;
                            let (y, m) = if self.month == 12 {
                                (self.year + 1, 1)
                            } else {
                                (self.year, self.month + 1)
                            };
                            (d, false, days_from_civil(y, m, d as u32))
                        };
                        let is_today = date == self.today;
                        let is_selected = date == self.selected;
                        let is_trading = self.trading.contains(&date);
                        let ev_n = if in_month { self.event_count(date) } else { 0 };
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(cell_w, cell_h), Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() {
                            clicked = Some(date);
                        }
                        let p = ui.painter_at(rect);
                        let bg = if is_selected {
                            ACCENT_DIM
                        } else if resp.hovered() {
                            CARD_HI
                        } else {
                            CARD
                        };
                        p.rect_filled(rect, CornerRadius::same(6), bg);
                        p.rect_stroke(
                            rect,
                            CornerRadius::same(6),
                            Stroke::new(
                                if is_today { 1.6 } else { 1.0 },
                                if is_today { ACCENT } else { BORDER },
                            ),
                            egui::StrokeKind::Inside,
                        );
                        let num_col = if !in_month {
                            FAINT
                        } else if is_selected {
                            ACCENT
                        } else if is_trading {
                            TEXT
                        } else {
                            MUTED
                        };
                        p.text(
                            Pos2::new(rect.left() + 7.0, rect.top() + 5.0),
                            Align2::LEFT_TOP,
                            format!("{day}"),
                            FontId::monospace(15.0),
                            num_col,
                        );
                        if is_today {
                            p.text(
                                Pos2::new(rect.right() - 5.0, rect.top() + 6.0),
                                Align2::RIGHT_TOP,
                                "今天",
                                FontId::proportional(9.5),
                                ACCENT,
                            );
                        }
                        if in_month {
                            if is_trading {
                                p.circle_filled(
                                    Pos2::new(rect.left() + 10.0, rect.bottom() - 11.0),
                                    2.4,
                                    ACCENT,
                                );
                                p.text(
                                    Pos2::new(rect.left() + 16.0, rect.bottom() - 11.0),
                                    Align2::LEFT_CENTER,
                                    "交易",
                                    FontId::proportional(9.5),
                                    MUTED,
                                );
                            } else {
                                p.text(
                                    Pos2::new(rect.left() + 7.0, rect.bottom() - 11.0),
                                    Align2::LEFT_CENTER,
                                    "休市",
                                    FontId::proportional(9.5),
                                    FAINT,
                                );
                            }
                            if ev_n > 0 {
                                let g = p.layout_no_wrap(
                                    format!("{ev_n} 事件"),
                                    FontId::proportional(9.5),
                                    ACCENT,
                                );
                                let tx = rect.right() - 5.0 - g.size().x;
                                p.circle_filled(
                                    Pos2::new(tx - 5.0, rect.bottom() - 11.0),
                                    2.2,
                                    ACCENT,
                                );
                                p.galley(
                                    Pos2::new(tx, rect.bottom() - 11.0 - g.size().y * 0.5),
                                    g,
                                    ACCENT,
                                );
                            }
                        }
                    }
                });
                ui.add_space(spacing);
            }
        });
        if let Some(date) = clicked {
            self.selected = date;
            let (y, m, _) = qcore::civil_from_days(date);
            if y != self.year || m != self.month {
                self.year = y;
                self.month = m;
            }
        }
    }

    fn selected_card(&self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "当日事件");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.selected == self.today {
                        pill(ui, "今天", ACCENT);
                    }
                    if self.trading.contains(&self.selected) {
                        pill(ui, "交易日", ACCENT);
                    } else {
                        pill(ui, "非交易日", MUTED);
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "{} {}",
                    format_date(self.selected),
                    weekday_name(self.selected)
                ))
                .size(FS_H1)
                .strong()
                .color(TEXT),
            );
            ui.add_space(6.0);

            let empty = DayEvents::default();
            let ev = self.event_for(self.selected).unwrap_or(&empty);
            event_section(ui, "财经日历", &ev.econ, "重要经济数据 / 会议 / 政策窗口");
            event_section(ui, "新股申购", &ev.ipos, "申购日 / 发行价 / 上市日");
            event_section(ui, "限售解禁", &ev.unlocks, "解禁日 / 解禁数量 / 占比");
            event_section(ui, "财报预约", &ev.earnings, "预约披露日 / 公司");
            event_section(ui, "分红除权", &ev.dividends, "除权除息日 / 股权登记日 / 方案");
        });
    }

    fn month_list_card(&self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "本月事件");
                ui.label(
                    RichText::new(format!(
                        "{:04} 年 {:02} 月 · 按日期分组",
                        self.year, self.month
                    ))
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            ui.add_space(6.0);
            let mut rows: Vec<&DayEvents> = self
                .events
                .iter()
                .filter(|e| {
                    e.total() > 0
                        && qcore::parse_date(&e.date)
                            .map(|d| {
                                let (y, m, _) = qcore::civil_from_days(d);
                                y == self.year && m == self.month
                            })
                            .unwrap_or(false)
                })
                .collect();
            rows.sort_by(|a, b| a.date.cmp(&b.date));
            if rows.is_empty() {
                let msg = if self.events_loading {
                    "正在加载本月事件…"
                } else if self.events_loaded {
                    "本月暂无事件数据。"
                } else {
                    "等待加载本月事件…"
                };
                ui.label(
                    RichText::new(msg).size(FS_SMALL).color(MUTED),
                );
                return;
            }
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for ev in rows {
                        let date = qcore::parse_date(&ev.date).unwrap_or(self.selected);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} {}",
                                    ev.date,
                                    weekday_name(date)
                                ))
                                .size(FS_BODY)
                                .strong()
                                .color(TEXT),
                            );
                            if self.trading.contains(&date) {
                                pill_plain(ui, "交易日");
                            }
                        });
                        for (title, items) in [
                            ("财经", &ev.econ),
                            ("新股", &ev.ipos),
                            ("解禁", &ev.unlocks),
                            ("财报", &ev.earnings),
                            ("分红", &ev.dividends),
                        ] {
                            for it in items {
                                ui.horizontal_wrapped(|ui| {
                                    pill_plain(ui, title);
                                    ui.label(
                                        RichText::new(&it.title).size(FS_SMALL).color(TEXT),
                                    );
                                    if !it.detail.is_empty() {
                                        ui.label(
                                            RichText::new(&it.detail)
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                        );
                                    }
                                });
                            }
                        }
                        hairline_soft(ui);
                    }
                });
        });
    }
}

fn days_in_month(y: i32, m: u32) -> u32 {
    let first = days_from_civil(y, m, 1);
    let next = if m == 12 {
        days_from_civil(y + 1, 1, 1)
    } else {
        days_from_civil(y, m + 1, 1)
    };
    (next - first) as u32
}

fn weekday_name(d: Date) -> &'static str {
    const NAMES: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
    NAMES[(weekday(d) as usize).min(6)]
}

fn legend_dot(ui: &mut egui::Ui, color: egui::Color32, text: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), 2.6, color);
    ui.label(RichText::new(text).size(FS_MICRO).color(MUTED));
}

fn event_section(ui: &mut egui::Ui, title: &str, items: &[EventItem], hint: &str) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(title)
                .size(FS_BODY)
                .strong()
                .color(TEXT),
        );
        ui.label(
            RichText::new(format!("{} 条", items.len()))
                .size(FS_MICRO)
                .color(FAINT),
        );
    });
    if items.is_empty() {
        ui.label(
            RichText::new(format!("暂无（{hint}）"))
                .size(FS_SMALL)
                .color(FAINT),
        );
    } else {
        for it in items {
            ui.horizontal_wrapped(|ui| {
                if !it.tag.is_empty() {
                    pill_plain(ui, &it.tag);
                }
                ui.label(RichText::new(&it.title).size(FS_SMALL).color(TEXT));
                if !it.detail.is_empty() {
                    ui.label(RichText::new(&it.detail).size(FS_SMALL).color(MUTED));
                }
            });
        }
    }
    hairline_soft(ui);
}
