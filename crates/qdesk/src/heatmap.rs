//! 市场热力图页（tab = 19）：本地全 A 日线 + 申万一级行业 + 总市值权重的矩形树图。
//!
//! 交互参考开源项目 wenyuanw/a-share-heatmap（MIT）：行业分组、面积代表市值权重、颜色代表涨跌幅；
//! 这里用 Rust/egui 原生重写并直接读本地分片库，不依赖浏览器或外部网络。
//! 数据口径：最新交易日有成交的 A 股；涨跌幅用不复权收盘价计算；总市值取 share_capital_daily 最新一条。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};

use eframe::egui;
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use qcore::{format_date, Date};
use qdata::ext::{cap_years, read_cap_year, read_security_directory};
use qdata::Store;

use crate::theme::*;

const CANVAS_BG: Color32 = Color32::from_rgb(0x15, 0x17, 0x19);
const NEUTRAL: Color32 = Color32::from_rgb(0x3A, 0x3E, 0x40);
const HOT_UP: Color32 = Color32::from_rgb(0xE8, 0x43, 0x3A);
const HOT_DOWN: Color32 = Color32::from_rgb(0x1E, 0xA8, 0x6A);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Period {
    Day1,
    Day5,
    Day20,
    Ytd,
}

impl Period {
    const ALL: [Period; 4] = [Period::Day1, Period::Day5, Period::Day20, Period::Ytd];
    fn label(self) -> &'static str {
        match self {
            Period::Day1 => "当日",
            Period::Day5 => "近 5 日",
            Period::Day20 => "近 20 日",
            Period::Ytd => "今年以来",
        }
    }
    fn idx(self) -> usize {
        match self {
            Period::Day1 => 0,
            Period::Day5 => 1,
            Period::Day20 => 2,
            Period::Ytd => 3,
        }
    }
}

#[derive(Clone)]
struct StockTile {
    code: String,
    name: String,
    industry: String,
    /// [当日, 近5日, 近20日, 今年以来] 涨跌幅（小数）。
    chg: [f64; 4],
    close: f64,
    total_mv: f64,
    amount: f64,
}

pub struct HeatmapData {
    date: Date,
    prev_date: Date,
    stocks: Vec<StockTile>,
    /// (行业名, 总市值合计)，按市值降序。
    industries: Vec<(String, f64)>,
}

impl HeatmapData {
    fn group_weight(&self, sector: Option<&str>, idx: usize) -> f64 {
        self.stocks
            .iter()
            .filter(|s| sector.map(|x| s.industry == x).unwrap_or(true))
            .filter(|s| s.chg[idx].is_finite())
            .map(|s| s.total_mv.max(1.0))
            .sum()
    }
    fn summary(&self, sector: Option<&str>, idx: usize) -> (usize, usize, usize, f64, f64, f64) {
        let mut up = 0usize;
        let mut down = 0usize;
        let mut flat = 0usize;
        let mut amount = 0.0;
        let mut w_sum = 0.0;
        let mut w_chg = 0.0;
        for s in self.stocks.iter().filter(|s| sector.map(|x| s.industry == x).unwrap_or(true)) {
            // 停牌/新股上市首日等没有可比基准的证券按平盘计入家数，避免涨跌平之和小于总数。
            let raw = s.chg[idx];
            let c = if raw.is_finite() { raw } else { 0.0 };
            if c > 0.0001 {
                up += 1;
            } else if c < -0.0001 {
                down += 1;
            } else {
                flat += 1;
            }
            amount += s.amount.max(0.0);
            w_sum += s.total_mv.max(1.0);
            w_chg += c * s.total_mv.max(1.0);
        }
        let avg = if w_sum > 0.0 { w_chg / w_sum } else { f64::NAN };
        (up, down, flat, amount, avg, w_sum)
    }
}

pub struct HeatmapState {
    tx: Option<Receiver<Result<HeatmapData, String>>>,
    data: Option<HeatmapData>,
    loading: bool,
    err: Option<String>,
    period: Period,
    sector: Option<String>,
    selected: Option<usize>,
    hover_cache: Option<usize>,
    started: bool,
}

impl HeatmapState {
    pub fn new() -> Self {
        Self {
            tx: None,
            data: None,
            loading: false,
            err: None,
            period: Period::Day1,
            sector: None,
            selected: None,
            hover_cache: None,
            started: false,
        }
    }

    pub fn ready_for_shot(&self) -> bool {
        self.data.is_some() || (!self.loading && self.err.is_some())
    }

    pub fn topbar_summary(&self) -> String {
        match &self.data {
            Some(d) => {
                let (up, down, flat, _, avg, _) = d.summary(self.sector.as_deref(), self.period.idx());
                format!(
                    "{} · 涨 {} 跌 {} 平/无数据 {} · 市值加权 {:+.2}%",
                    format_date(d.date),
                    up,
                    down,
                    flat,
                    avg * 100.0
                )
            }
            None => "本地全 A 日线 · 申万一级行业 · 总市值权重".to_string(),
        }
    }

    fn start(&mut self, root: &str) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.err = None;
        let (tx, rx) = mpsc::channel();
        self.tx = Some(rx);
        let root = root.to_string();
        std::thread::spawn(move || {
            let _ = tx.send(load_heatmap(&root));
        });
    }

    fn tick(&mut self) {
        let Some(rx) = &self.tx else { return };
        match rx.try_recv() {
            Ok(Ok(d)) => {
                self.data = Some(d);
                self.loading = false;
                self.selected = None;
                self.tx = None;
            }
            Ok(Err(e)) => {
                self.err = Some(e);
                self.loading = false;
                self.tx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                if self.loading {
                    self.err = Some("加载线程异常退出".to_string());
                }
                self.loading = false;
                self.tx = None;
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, root: &str) {
        if !self.started {
            self.started = true;
            self.start(root);
        }
        self.tick();

        // 顶部分析条
        strip_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "市场热力图");
                ui.label(
                    RichText::new("面积 = 总市值 · 颜色 = 涨跌幅 · 行业分组")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if chip_button(ui, "刷新", false) && !self.loading {
                        self.start(root);
                    }
                    for p in Period::ALL.iter().rev() {
                        if chip_button(ui, p.label(), self.period == *p) {
                            self.period = *p;
                        }
                    }
                });
            });
        });
        ui.add_space(8.0);

        if self.loading && self.data.is_none() {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(48.0);
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(RichText::new("正在读取本地日线与市值，首次加载约需数秒…").size(FS_SMALL).color(MUTED));
                    ui.add_space(48.0);
                });
            });
            return;
        }
        if let Some(e) = &self.err {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(format!("热力图加载失败：{e}")).size(FS_SMALL).color(UP));
            });
            ui.add_space(8.0);
            if self.data.is_none() {
                return;
            }
        }
        let Some(data) = self.data.as_ref() else { return };
        let idx = self.period.idx();

        // 市场概览
        let (up, down, flat, amount, avg, _w) = data.summary(self.sector.as_deref(), idx);
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                kpi(ui, "上涨家数", &up.to_string(), HOT_UP);
                kpi(ui, "下跌家数", &down.to_string(), HOT_DOWN);
                kpi(ui, "平/无数据", &flat.to_string(), MUTED);
                kpi(ui, "成交额", &fmt_amount(amount), TEXT);
                kpi(ui, "市值加权涨跌", &format!("{:+.2}%", avg * 100.0), sign_color(avg));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("数据口径").size(FS_MICRO).color(FAINT));
                        ui.label(
                            RichText::new(format!(
                                "{} 收盘 · 上一交易日 {} · 申万一级 · 总市值权重",
                                format_date(data.date),
                                format_date(data.prev_date)
                            ))
                            .size(FS_SMALL)
                            .color(MUTED),
                        );
                    });
                });
            });
        });
        ui.add_space(8.0);

        // 行业筛选 + 图例 + 悬停/选中详情
        strip_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("行业").size(FS_SMALL).color(MUTED));
                let cur = self.sector.clone().unwrap_or_else(|| "全部行业".to_string());
                egui::ComboBox::from_id_salt("heatmap_sector")
                    .width(150.0)
                    .selected_text(RichText::new(cur).size(FS_SMALL))
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(self.sector.is_none(), "全部行业").clicked() {
                            self.sector = None;
                            self.selected = None;
                        }
                        for (name, _) in &data.industries {
                            let sel = self.sector.as_deref() == Some(name.as_str());
                            if ui.selectable_label(sel, name).clicked() {
                                self.sector = Some(name.clone());
                                self.selected = None;
                            }
                        }
                    });
                ui.add_space(8.0);
                let info_idx = self.selected.or(self.hover_cache);
                if let Some(i) = info_idx {
                    if let Some(s) = data.stocks.get(i) {
                        let c = s.chg[idx];
                        ui.label(
                            RichText::new(format!(
                                "{} {} · {} · {:+.2}% · 收盘 {:.2} · 总市值 {} · 成交额 {}",
                                s.name,
                                s.code,
                                s.industry,
                                c * 100.0,
                                s.close,
                                fmt_mv(s.total_mv),
                                fmt_amount(s.amount)
                            ))
                            .size(FS_SMALL)
                            .color(sign_color(c)),
                        );
                    }
                } else {
                    ui.label(RichText::new("悬停个股查看详情，点击固定").size(FS_MICRO).color(FAINT));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    legend(ui);
                });
            });
        });
        ui.add_space(8.0);

        // 树图画布
        let w = ui.available_width().max(320.0);
        let h = 540.0f32;
        let (rect, response) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(R_CARD), CANVAS_BG);
        let inner = rect.shrink(6.0);

        let mut hits: Vec<(Rect, usize)> = Vec::new();
        let mut hovered: Option<usize> = None;

        let sectors: Vec<(String, f64)> = match &self.sector {
            Some(sec) => data
                .industries
                .iter()
                .filter(|(n, _)| n == sec)
                .cloned()
                .collect(),
            None => data.industries.clone(),
        };
        let sector_items: Vec<(usize, f64)> = sectors
            .iter()
            .enumerate()
            .filter(|(_, (_, w))| *w > 0.0)
            .map(|(i, (_, w))| (i, *w))
            .collect();
        let sector_rects = squarify(&sector_items, inner, 0.0);

        for (si, srect) in sector_rects {
            let (sec_name, _) = &sectors[si];
            let mut stocks: Vec<(usize, f64)> = data
                .stocks
                .iter()
                .enumerate()
                .filter(|(_, s)| s.industry == *sec_name && s.chg[idx].is_finite())
                .map(|(i, s)| (i, s.total_mv.max(1.0)))
                .collect();
            stocks.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
            let sr = srect.shrink(1.0);
            if sr.width() < 1.0 || sr.height() < 1.0 {
                continue;
            }
            // 行业标题条
            let show_head = sr.width() > 44.0 && sr.height() > 34.0;
            let head_h = if show_head { 17.0f32 } else { 0.0 };
            painter.rect_filled(sr, CornerRadius::same(2), Color32::from_rgb(0x20, 0x23, 0x26));
            if show_head {
                let gchg = weighted_chg(data, &stocks, idx);
                let head_rect = Rect::from_min_size(sr.min, Vec2::new(sr.width(), head_h));
                painter.rect_filled(head_rect, CornerRadius::same(2), Color32::from_rgb(0x2A, 0x2E, 0x31));
                let txt = format!("{}  {:+.2}%", sec_name, gchg * 100.0);
                painter.text(
                    Pos2::new(head_rect.left() + 5.0, head_rect.center().y),
                    Align2::LEFT_CENTER,
                    txt,
                    FontId::proportional(11.0),
                    Color32::from_rgb(0xE9, 0xE5, 0xDC),
                );
            }
            let body = Rect::from_min_max(
                Pos2::new(sr.left(), sr.top() + head_h),
                sr.max,
            );
            let tiles = squarify(&stocks, body, 0.0);
            for (stock_i, trect) in tiles {
                let r = trect.shrink(0.45);
                if r.width() < 0.8 || r.height() < 0.8 {
                    continue;
                }
                let s = &data.stocks[stock_i];
                let c = s.chg[idx];
                let color = pct_color(c);
                painter.rect_filled(r, CornerRadius::same(1), color);
                if r.width() > 30.0 && r.height() > 24.0 {
                    let name = truncate_name(&s.name, r.width(), 11.0);
                    if r.height() > 34.0 {
                        let cy = r.center().y;
                        painter.text(
                            Pos2::new(r.center().x, cy - 6.0),
                            Align2::CENTER_CENTER,
                            name,
                            FontId::proportional(if r.height() > 46.0 { 12.0 } else { 10.5 }),
                            Color32::from_rgb(0xFF, 0xFF, 0xFF),
                        );
                        painter.text(
                            Pos2::new(r.center().x, cy + 8.0),
                            Align2::CENTER_CENTER,
                            format!("{:+.2}%", c * 100.0),
                            FontId::proportional(if r.height() > 46.0 { 11.0 } else { 9.5 }),
                            Color32::from_rgb(0xF3, 0xF1, 0xEA),
                        );
                    } else {
                        painter.text(
                            Pos2::new(r.center().x, r.center().y),
                            Align2::CENTER_CENTER,
                            name,
                            FontId::proportional(10.0),
                            Color32::from_rgb(0xFF, 0xFF, 0xFF),
                        );
                    }
                }
                hits.push((r, stock_i));
            }
        }

        if let Some(pos) = response.hover_pos() {
            if let Some((_, i)) = hits.iter().rev().find(|(r, _)| r.contains(pos)) {
                hovered = Some(*i);
            }
        }
        self.hover_cache = hovered;
        if let Some(i) = hovered {
            if let Some((r, _)) = hits.iter().find(|(_, j)| *j == i) {
                painter.rect_stroke(
                    *r,
                    CornerRadius::same(1),
                    Stroke::new(1.6, Color32::from_rgb(0xFF, 0xFF, 0xFF)),
                    egui::StrokeKind::Inside,
                );
            }
            if let Some(pos) = response.hover_pos() {
                draw_tooltip(&painter, rect, pos, &data.stocks[i], self.period, idx);
            }
        }
        if let Some(i) = self.selected {
            if let Some((r, _)) = hits.iter().find(|(_, j)| *j == i) {
                painter.rect_stroke(
                    *r,
                    CornerRadius::same(1),
                    Stroke::new(2.0, Color32::from_rgb(0xFF, 0xD2, 0x4D)),
                    egui::StrokeKind::Inside,
                );
            }
        }
        if response.clicked() {
            if let Some(i) = hovered {
                self.selected = if self.selected == Some(i) { None } else { Some(i) };
            }
        }
    }

}

impl Default for HeatmapState {
    fn default() -> Self {
        Self::new()
    }
}

fn load_heatmap(root: &str) -> Result<HeatmapData, String> {
    let store = Store::new(root);
    let mut years = store.daily_years();
    years.sort_unstable();
    if years.is_empty() {
        return Err("本地没有日线分片（stock/1d）".to_string());
    }
    years.dedup();
    let recent: Vec<i32> = years.iter().rev().take(2).copied().collect();

    // 收集最近两年的日线，按证券聚合。
    let mut by_sym: HashMap<String, Vec<(Date, f64, f64)>> = HashMap::new();
    for y in recent {
        let bars = store
            .read_daily_year(y)
            .map_err(|e| format!("读取 {y} 年日线失败：{e:#}"))?;
        for b in bars {
            if !b.close.is_finite() || b.close <= 0.0 {
                continue;
            }
            by_sym
                .entry(b.symbol.trim().to_uppercase())
                .or_default()
                .push((b.date, b.close, if b.amount.is_finite() { b.amount } else { 0.0 }));
        }
    }
    let mut latest: Option<Date> = None;
    let mut prev: Option<Date> = None;
    for rows in by_sym.values() {
        for &(d, _, _) in rows {
            if latest.map(|x| d > x).unwrap_or(true) {
                prev = latest;
                latest = Some(d);
            } else if d != latest.unwrap() && prev.map(|x| d > x).unwrap_or(true) {
                prev = Some(d);
            }
        }
    }
    let Some(latest) = latest else {
        return Err("日线数据为空".to_string());
    };
    let prev_date = prev.unwrap_or(latest);
    let (latest_year, _, _) = qcore::civil_from_days(latest);

    // 市值：取最新可得年度分片，每只证券取 <= 最新交易日的最近一条。
    let mut caps: HashMap<String, (Date, f64)> = HashMap::new();
    let mut cap_years_all = cap_years(&store);
    cap_years_all.sort_unstable();
    if let Some(cy) = cap_years_all.iter().rev().find(|y| **y <= latest_year).copied() {
        if let Ok(rows) = read_cap_year(&store, cy) {
            for r in rows {
                if r.date > latest || !r.total_mv.is_finite() || r.total_mv <= 0.0 {
                    continue;
                }
                let sym = r.symbol.trim().to_uppercase();
                if caps.get(&sym).map(|x| r.date >= x.0).unwrap_or(true) {
                    caps.insert(sym, (r.date, r.total_mv));
                }
            }
        }
    }

    let directory = read_security_directory(&store);
    let mut stocks: Vec<StockTile> = Vec::with_capacity(by_sym.len());
    for (sym, mut rows) in by_sym {
        rows.sort_by_key(|x| x.0);
        rows.dedup_by_key(|x| x.0);
        let Some(&(last_date, last_close, last_amount)) = rows.last() else {
            continue;
        };
        if last_date != latest {
            // 最新交易日停牌/退市：不纳入当日热力图。
            continue;
        }
        let n = rows.len();
        let chg = [
            if n >= 2 { last_close / rows[n - 2].1 - 1.0 } else { f64::NAN },
            if n >= 6 { last_close / rows[n - 6].1 - 1.0 } else { f64::NAN },
            if n >= 21 { last_close / rows[n - 21].1 - 1.0 } else { f64::NAN },
            {
                let base = rows
                    .iter()
                    .rev()
                    .find(|(d, _, _)| qcore::civil_from_days(*d).0 < latest_year)
                    .map(|x| x.1)
                    .or_else(|| {
                        rows.iter()
                            .find(|(d, _, _)| qcore::civil_from_days(*d).0 == latest_year)
                            .map(|x| x.1)
                    });
                match base {
                    Some(b) if b > 0.0 => last_close / b - 1.0,
                    _ => f64::NAN,
                }
            },
        ];
        let code = sym.split('.').next().unwrap_or(&sym).to_string();
        let dir = directory.get(&sym);
        let name = dir
            .map(|d| d.name.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| code.clone());
        let industry = dir
            .map(|d| d.industry.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "未分类".to_string());
        let total_mv = caps
            .get(&sym)
            .map(|x| x.1)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or_else(|| last_amount.max(1.0));
        stocks.push(StockTile {
            code,
            name,
            industry,
            chg,
            close: last_close,
            total_mv,
            amount: last_amount,
        });
    }
    if stocks.is_empty() {
        return Err(format!("{} 没有可用的个股日线", format_date(latest)));
    }
    // 行业汇总
    let mut groups: HashMap<String, f64> = HashMap::new();
    for s in &stocks {
        *groups.entry(s.industry.clone()).or_insert(0.0) += s.total_mv.max(1.0);
    }
    let mut industries: Vec<(String, f64)> = groups.into_iter().collect();
    industries.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
    Ok(HeatmapData {
        date: latest,
        prev_date,
        stocks,
        industries,
    })
}

fn weighted_chg(data: &HeatmapData, members: &[(usize, f64)], idx: usize) -> f64 {
    let mut sw = 0.0;
    let mut sc = 0.0;
    for &(i, w) in members {
        let c = data.stocks[i].chg[idx];
        if c.is_finite() {
            sw += w;
            sc += c * w;
        }
    }
    if sw > 0.0 { sc / sw } else { 0.0 }
}

/// squarified treemap：items = (index, weight)，返回每项的矩形。
fn squarify(items: &[(usize, f64)], rect: Rect, gap: f32) -> Vec<(usize, Rect)> {
    let mut out = Vec::with_capacity(items.len());
    let total: f64 = items.iter().map(|x| x.1).filter(|w| w.is_finite() && *w > 0.0).sum();
    if total <= 0.0 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return out;
    }
    let scale = (rect.width() as f64) * (rect.height() as f64) / total;
    let mut remaining = rect;
    let mut start = 0usize;
    let n = items.len();
    while start < n {
        if remaining.width() <= 0.5 || remaining.height() <= 0.5 {
            break;
        }
        let short = remaining.width().min(remaining.height()) as f64;
        let mut end = start;
        let mut row_sum = 0.0f64;
        let mut best = f64::INFINITY;
        while end < n {
            let w = items[end].1.max(0.0);
            let a = w * scale;
            let new_sum = row_sum + a;
            let new_best = worst_ratio(items, start, end + 1, scale, short);
            if end == start || new_best <= best {
                best = new_best;
                row_sum = new_sum;
                end += 1;
            } else {
                break;
            }
        }
        if end == start {
            end = start + 1;
        }
        if row_sum <= 0.0 {
            start = end;
            continue;
        }
        if remaining.width() >= remaining.height() {
            let col_w = (row_sum / remaining.height() as f64) as f32;
            let mut y = remaining.top();
            for (idx, w) in &items[start..end] {
                let h = if row_sum > 0.0 {
                    (*w * scale / col_w as f64) as f32
                } else {
                    0.0
                };
                out.push((*idx, Rect::from_min_size(Pos2::new(remaining.left(), y), Vec2::new(col_w, h))));
                y += h;
            }
            remaining.min.x += col_w;
        } else {
            let row_h = (row_sum / remaining.width() as f64) as f32;
            let mut x = remaining.left();
            for (idx, w) in &items[start..end] {
                let wpx = if row_sum > 0.0 {
                    (*w * scale / row_h as f64) as f32
                } else {
                    0.0
                };
                out.push((*idx, Rect::from_min_size(Pos2::new(x, remaining.top()), Vec2::new(wpx, row_h))));
                x += wpx;
            }
            remaining.min.y += row_h;
        }
        start = end;
    }
    let _ = gap;
    out
}

fn worst_ratio(items: &[(usize, f64)], start: usize, end: usize, scale: f64, short: f64) -> f64 {
    let mut sum = 0.0f64;
    let mut max = 0.0f64;
    let mut min = f64::INFINITY;
    for (_, w) in &items[start..end] {
        let a = w.max(0.0) * scale;
        if a <= 0.0 {
            continue;
        }
        sum += a;
        if a > max {
            max = a;
        }
        if a < min {
            min = a;
        }
    }
    if sum <= 0.0 || !min.is_finite() {
        return f64::INFINITY;
    }
    let s2 = short * short;
    let sum2 = sum * sum;
    (s2 * max / sum2).max(sum2 / (s2 * min))
}

fn pct_color(c: f64) -> Color32 {
    if !c.is_finite() {
        return NEUTRAL;
    }
    let t = (c.abs() / 0.10).clamp(0.0, 1.0) as f32;
    if c > 0.0001 {
        lerp_color(NEUTRAL, HOT_UP, 0.30 + 0.70 * t)
    } else if c < -0.0001 {
        lerp_color(NEUTRAL, HOT_DOWN, 0.30 + 0.70 * t)
    } else {
        NEUTRAL
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

fn truncate_name(name: &str, width: f32, font: f32) -> String {
    let max_chars = ((width - 6.0) / font).max(1.0) as usize;
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max_chars {
        name.to_string()
    } else if max_chars <= 1 {
        chars.first().map(|c| c.to_string()).unwrap_or_default()
    } else {
        let mut s: String = chars.iter().take(max_chars - 1).collect();
        s.push('…');
        s
    }
}

fn fmt_amount(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        "—".to_string()
    } else if v >= 1e12 {
        format!("{:.2} 万亿", v / 1e12)
    } else if v >= 1e8 {
        format!("{:.0} 亿", v / 1e8)
    } else if v >= 1e4 {
        format!("{:.0} 万", v / 1e4)
    } else {
        format!("{:.0} 元", v)
    }
}

fn fmt_mv(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        "—".to_string()
    } else if v >= 1e12 {
        format!("{:.2} 万亿", v / 1e12)
    } else {
        format!("{:.0} 亿", v / 1e8)
    }
}

fn kpi(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) {
    ui.vertical(|ui| {
        ui.label(RichText::new(label).size(FS_MICRO).color(FAINT));
        ui.label(RichText::new(value).size(FS_H2).strong().color(color));
    });
    ui.add_space(18.0);
}

fn legend(ui: &mut egui::Ui) {
    // 右侧图例：从右到左布局，所以先画涨端文字。
    let (rect, _) = ui.allocate_exact_size(Vec2::new(150.0, 16.0), Sense::hover());
    let p = ui.painter_at(rect);
    let steps = 24;
    let w = rect.width() / steps as f32;
    for i in 0..steps {
        let t = i as f64 / (steps - 1) as f64; // 0 = -10%, 1 = +10%
        let c = if t < 0.5 {
            let k = (0.5 - t) / 0.5;
            lerp_color(NEUTRAL, HOT_DOWN, 0.30 + 0.70 * k as f32)
        } else {
            let k = (t - 0.5) / 0.5;
            lerp_color(NEUTRAL, HOT_UP, 0.30 + 0.70 * k as f32)
        };
        let r = Rect::from_min_size(Pos2::new(rect.left() + i as f32 * w, rect.top()), Vec2::new(w + 0.5, rect.height()));
        p.rect_filled(r, CornerRadius::same(0), c);
    }
    ui.label(RichText::new("+10%").size(FS_MICRO).color(HOT_UP));
    ui.label(RichText::new("0").size(FS_MICRO).color(FAINT));
    ui.label(RichText::new("-10%").size(FS_MICRO).color(HOT_DOWN));
}

fn draw_tooltip(painter: &egui::Painter, bounds: Rect, pos: Pos2, s: &StockTile, period: Period, idx: usize) {
    let lines = [
        format!("{}  {}", s.name, s.code),
        format!("行业：{}", s.industry),
        format!("{}：{:+.2}%", period.label(), s.chg[idx] * 100.0),
        format!("收盘：{:.2}", s.close),
        format!("总市值：{}", fmt_mv(s.total_mv)),
        format!("成交额：{}", fmt_amount(s.amount)),
    ];
    let w = 210.0f32;
    let line_h = 18.0f32;
    let h = line_h * lines.len() as f32 + 14.0;
    let mut x = pos.x + 16.0;
    let mut y = pos.y + 14.0;
    if x + w > bounds.right() - 4.0 {
        x = pos.x - w - 12.0;
    }
    if y + h > bounds.bottom() - 4.0 {
        y = pos.y - h - 12.0;
    }
    x = x.clamp(bounds.left() + 4.0, (bounds.right() - w - 4.0).max(bounds.left() + 4.0));
    y = y.clamp(bounds.top() + 4.0, (bounds.bottom() - h - 4.0).max(bounds.top() + 4.0));
    let r = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h));
    painter.rect_filled(r, CornerRadius::same(6), Color32::from_rgba_unmultiplied(18, 20, 22, 244));
    painter.rect_stroke(
        r,
        CornerRadius::same(6),
        Stroke::new(1.0, Color32::from_rgb(0x5A, 0x5E, 0x60)),
        egui::StrokeKind::Inside,
    );
    for (i, line) in lines.iter().enumerate() {
        let color = if i == 2 {
            if s.chg[idx] >= 0.0 { Color32::from_rgb(0xFF, 0x8A, 0x80) } else { Color32::from_rgb(0x6F, 0xDC, 0xA8) }
        } else if i == 0 {
            Color32::from_rgb(0xFF, 0xFF, 0xFF)
        } else {
            Color32::from_rgb(0xD5, 0xD2, 0xC8)
        };
        painter.text(
            Pos2::new(r.left() + 10.0, r.top() + 7.0 + i as f32 * line_h + line_h * 0.5),
            Align2::LEFT_CENTER,
            line,
            FontId::proportional(if i == 0 { 12.5 } else { 11.0 }),
            color,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squarify_covers_rect_without_overlap() {
        let items = vec![(0usize, 50.0), (1, 30.0), (2, 12.0), (3, 5.0), (4, 3.0)];
        let rect = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(400.0, 300.0));
        let tiles = squarify(&items, rect, 0.0);
        assert_eq!(tiles.len(), items.len());
        let total_area: f32 = tiles.iter().map(|(_, r)| r.width() * r.height()).sum();
        assert!((total_area - 120000.0).abs() / 120000.0 < 0.02, "area={total_area}");
        for i in 0..tiles.len() {
            let a = tiles[i].1;
            assert!(a.min.x >= -0.01 && a.min.y >= -0.01 && a.max.x <= 400.01 && a.max.y <= 300.01);
            for j in i + 1..tiles.len() {
                let b = tiles[j].1;
                let overlap_w = (a.max.x.min(b.max.x) - a.min.x.max(b.min.x)).max(0.0);
                let overlap_h = (a.max.y.min(b.max.y) - a.min.y.max(b.min.y)).max(0.0);
                assert!(overlap_w * overlap_h < 0.5, "overlap {overlap_w}x{overlap_h}");
            }
        }
    }

    #[test]
    fn pct_color_is_red_for_up_green_for_down() {
        let up = pct_color(0.05);
        let down = pct_color(-0.05);
        assert!(up.r() > up.g());
        assert!(down.g() > down.r());
        assert_eq!(pct_color(0.0), NEUTRAL);
    }
}
