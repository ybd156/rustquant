//! 盘中预测页（tab = 11）：分钟线 7 因子横截面打分 → 次日开盘（T+1）回测。
//!
//! 数据流：`qengine::predict_latest`（读取 `行情/quant_data_v2/stock/1m` 分钟线 + 日线前收盘，
//! 可选叠加实时库最新行情）→ 预测名单；`qengine::run_intraday_backtest` → 分钟级 T+1 回测。
//! 后台线程执行，每帧 `poll` 取结果；页面每 60 秒自动刷新（可关闭）。

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use egui::{Align2, Color32, CornerRadius, FontId, Frame, RichText, Sense, Stroke, Vec2};
use qcore::format_date;
use qengine::{
    default_backtest_range, has_minute_data, load_minute_days, run_intraday_backtest,
    IntradayBacktest, IntradayConfig, IntradayPrediction, MinuteBar, PredictionSnapshot,
};

use crate::theme::*;

const AUTO_REFRESH_SECS: i64 = 60;

enum Msg {
    Predicted {
        result: Result<PredictionSnapshot, String>,
        secs: f32,
        at: i64,
    },
    Backtested {
        result: Result<IntradayBacktest, String>,
        secs: f32,
    },
}

pub struct IntradayUiState {
    ctx: egui::Context,
    rx: Receiver<Msg>,
    loaded_root: Option<String>,
    // 配置
    pub universe: usize,
    pub top_n: usize,
    pub auto_refresh: bool,
    pub live_overlay: bool,
    pub bt_days: usize,
    // 状态
    pub snap: Option<PredictionSnapshot>,
    pub load_secs: Option<f32>,
    pub last_update: Option<i64>,
    pub busy: Option<&'static str>,
    pub error: Option<String>,
    pub unavailable: bool,
    pub bt: Option<IntradayBacktest>,
    pub bt_secs: Option<f32>,
    pub bt_error: Option<String>,
    pub selected: Option<String>,
    chart_symbol: Option<String>,
    chart_bars: Vec<MinuteBar>,
    chart_prev: Option<f64>,
}

impl IntradayUiState {
    pub fn new(ctx: egui::Context) -> Self {
        let (_tx, rx) = mpsc::channel::<Msg>();
        drop(_tx);
        Self {
            ctx,
            rx,
            loaded_root: None,
            universe: 160,
            top_n: 20,
            auto_refresh: true,
            live_overlay: true,
            bt_days: 5,
            snap: None,
            load_secs: None,
            last_update: None,
            busy: None,
            error: None,
            unavailable: false,
            bt: None,
            bt_secs: None,
            bt_error: None,
            selected: None,
            chart_symbol: None,
            chart_bars: Vec::new(),
            chart_prev: None,
        }
    }

    pub fn poll(&mut self) {
        let mut msgs = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            msgs.push(m);
        }
        for m in msgs {
            match m {
                Msg::Predicted { result, secs, at } => {
                    self.busy = None;
                    self.last_update = Some(at);
                    self.load_secs = Some(secs);
                    match result {
                        Ok(s) => {
                            self.error = None;
                            self.unavailable = false;
                            self.snap = Some(s);
                        }
                        Err(e) => {
                            self.error = Some(format!("预测失败：{e}"));
                        }
                    }
                }
                Msg::Backtested { result, secs } => {
                    self.busy = None;
                    self.bt_secs = Some(secs);
                    match result {
                        Ok(r) => {
                            self.bt_error = None;
                            self.bt = Some(r);
                        }
                        Err(e) => {
                            self.bt = None;
                            self.bt_error = Some(format!("回测失败：{e}"));
                        }
                    }
                }
            }
        }
    }

    pub fn ready_for_shot(&self) -> bool {
        self.snap.is_some()
            || self.error.is_some()
            || self.unavailable
            || self.bt.is_some()
            || self.bt_error.is_some()
    }

    pub fn nav_badge(&self) -> Option<String> {
        self.snap
            .as_ref()
            .map(|s| format!("{}只", s.predictions.len()))
    }

    /// 顶栏「刷新预测」按钮：重新检测分钟线数据并立即刷新。
    pub fn refresh(&mut self, root: &str) {
        self.unavailable = !has_minute_data(Path::new(root));
        if !self.unavailable {
            self.start_predict(root);
        }
    }

    pub fn topbar_summary(&self) -> String {
        if self.unavailable {
            return "未检测到分钟线数据（分片库 stock_1m 与 stock/1m parquet 均不可用）".to_string();
        }
        if let Some(s) = &self.snap {
            let secs = self
                .load_secs
                .map(|v| format!(" · 载入 {:.2}s", v))
                .unwrap_or_default();
            return format!(
                "{} · 打分 {} 只 · 来源 {}{}",
                format_date(s.date),
                s.scored,
                s.source_note,
                secs
            );
        }
        if let Some(e) = &self.error {
            return format!("加载失败：{}", first_line(e, 48));
        }
        "分钟线因子打分 · 次日开盘卖出（T+1）".to_string()
    }

    /// 每帧渲染前调用：处理结果、首次进入自动加载、定时刷新。
    fn tick(&mut self, root: &str) {
        self.poll();
        if self.loaded_root.as_deref() != Some(root) {
            self.loaded_root = Some(root.to_string());
            self.snap = None;
            self.error = None;
            self.bt = None;
            self.bt_error = None;
            self.bt_secs = None;
            self.load_secs = None;
            self.last_update = None;
            self.selected = None;
            self.chart_symbol = None;
            self.chart_bars.clear();
            self.busy = None;
            self.unavailable = !has_minute_data(Path::new(root));
            if !self.unavailable {
                self.start_predict(root);
            }
        }
        if self.unavailable {
            return;
        }
        if self.auto_refresh && self.busy.is_none() {
            let now = now_secs();
            if now - self.last_update.unwrap_or(0) >= AUTO_REFRESH_SECS {
                self.start_predict(root);
            }
        }
    }

    fn start_predict(&mut self, root: &str) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some("predict");
        let root = root.to_string();
        let universe = self.universe.max(20);
        let top_n = self.top_n.max(5);
        let overlay = self.live_overlay;
        let (tx, rx) = mpsc::channel::<Msg>();
        self.rx = rx;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let ticks = if overlay {
                collect_live_ticks()
            } else {
                Vec::new()
            };
            let result = qengine::predict_latest(Path::new(&root), universe, top_n, &ticks)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Msg::Predicted {
                result,
                secs: t0.elapsed().as_secs_f32(),
                at: now_secs(),
            });
            ctx.request_repaint();
        });
    }

    fn start_backtest(&mut self, root: &str) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some("backtest");
        self.bt_error = None;
        let root = root.to_string();
        let universe = self.universe.max(20);
        let top_n = self.top_n.max(5);
        let days = self.bt_days.max(1);
        let (tx, rx) = mpsc::channel::<Msg>();
        self.rx = rx;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let result = (|| -> Result<IntradayBacktest, String> {
                let Some((start, end)) = default_backtest_range(Path::new(&root), days) else {
                    return Err("无法确定回测区间（缺少日线/日历数据）".to_string());
                };
                let mut cfg = IntradayConfig::default();
                cfg.start = start;
                cfg.end = end;
                cfg.universe_size = universe;
                cfg.top_n = top_n;
                run_intraday_backtest(Path::new(&root), &cfg).map_err(|e| format!("{e:#}"))
            })();
            let _ = tx.send(Msg::Backtested {
                result,
                secs: t0.elapsed().as_secs_f32(),
            });
            ctx.request_repaint();
        });
    }

    fn load_chart(&mut self, root: &str, date: i32, symbol: &str) {
        if self.chart_symbol.as_deref() == Some(symbol) && self.chart_symbol.is_some() {
            return;
        }
        self.chart_symbol = Some(symbol.to_string());
        self.chart_bars.clear();
        self.chart_prev = None;
        let syms = vec![symbol.to_string()];
        if let Ok(series) = load_minute_days(Path::new(root), date, date, Some(&syms)) {
            if let Some(s) = series.into_iter().next() {
                self.chart_bars = s.bars;
            }
        }
        let prevs = qengine::prev_closes(Path::new(root), date, &syms);
        self.chart_prev = prevs.get(symbol).copied();
    }

    // ==================== 界面 ====================

    pub fn ui(&mut self, ui: &mut egui::Ui, root: &str) {
        self.tick(root);
        self.poll();
        self.header_card(ui, root);
        if self.unavailable {
            ui.add_space(10.0);
            self.unavailable_card(ui, root);
            return;
        }
        if let Some(e) = self.error.clone() {
            ui.add_space(10.0);
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("预测加载失败").size(FS_H2).strong().color(UP));
                ui.label(RichText::new(e.as_str()).size(FS_SMALL).color(MUTED));
                let mut retry = false;
                if primary_button_sized(ui, "重试", self.busy.is_none(), 80.0, 30.0) {
                    retry = true;
                }
                if retry {
                    self.start_predict(root);
                }
            });
        }

        let snap = self.snap.clone();
        if let Some(snap) = &snap {
            if self.selected.is_none()
                || !snap
                    .predictions
                    .iter()
                    .any(|p| Some(&p.symbol) == self.selected.as_ref())
            {
                self.selected = snap.predictions.first().map(|p| p.symbol.clone());
            }
            ui.add_space(10.0);
            self.prediction_card(ui, snap, root);
            ui.add_space(10.0);
            self.detail_card(ui, snap, root);
        } else if self.busy == Some("predict") {
            ui.add_space(10.0);
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("正在读取分钟线并计算横截面因子（后台线程）…")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                });
            });
        }

        ui.add_space(10.0);
        let bt = self.bt.clone();
        self.backtest_card(ui, root, bt.as_ref());
    }

    fn header_card(&mut self, ui: &mut egui::Ui, root: &str) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "盘中预测（分钟线 7 因子横截面打分）");
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                ui.label(RichText::new("候选池").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::DragValue::new(&mut self.universe)
                        .range(20..=600)
                        .speed(10.0)
                        .min_size(Vec2::new(56.0, 28.0)),
                );
                ui.label(RichText::new("预测只数").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::DragValue::new(&mut self.top_n)
                        .range(5..=50)
                        .speed(1.0)
                        .min_size(Vec2::new(52.0, 28.0)),
                );
                let mut auto_changed = false;
                let before = self.auto_refresh;
                ui.checkbox(&mut self.auto_refresh, "自动刷新（60s）");
                auto_changed |= before != self.auto_refresh;
                if auto_changed && self.auto_refresh {
                    self.last_update = None;
                }
                ui.checkbox(&mut self.live_overlay, "叠加实时行情");
                let busy = self.busy.is_some();
                let label = if self.unavailable {
                    "重新检测"
                } else if self.busy == Some("predict") {
                    "加载中…"
                } else {
                    "刷新预测"
                };
                if primary_button_sized(ui, label, !busy, 92.0, 30.0) {
                    self.refresh(root);
                }
                if let Some(b) = self.busy {
                    pill(
                        ui,
                        if b == "predict" { "计算中" } else { "回测中" },
                        STATUS_BUSY,
                    );
                } else if self.snap.is_some() {
                    pill(ui, "已更新", ACCENT);
                }
            });
            if let Some(s) = &self.snap {
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                    pill_info(ui, "交易日", &format_date(s.date));
                    pill_info(ui, "候选池", &format!("{} 只", s.pool_size));
                    pill_info(ui, "参与打分", &format!("{} 只", s.scored));
                    pill_info(ui, "跳过", &format!("{} 只", s.skipped));
                    pill_info(ui, "数据源", &s.source_note);
                    if s.live_overlay > 0 {
                        pill_info(ui, "实时叠加", &format!("{} 只", s.live_overlay));
                    }
                    if s.degraded > 0 {
                        pill_info(ui, "降级因子", &format!("{} 只", s.degraded));
                    }
                    if let Some(secs) = self.load_secs {
                        pill_info(ui, "载入耗时", &format!("{:.2}s", secs));
                    }
                    if let Some(t) = self.last_update {
                        pill_info(ui, "更新于", &hms(t));
                    }
                });
            }
            if self.busy == Some("predict") {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(
                            "读取分钟线（分片库 stock_1m 优先，回退 stock/1m parquet）+ 日线前收盘，计算低波动/低振幅/急跌承接/尾盘量能等 7 因子并横截面排序…",
                        )
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                });
            }
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "模型：7 因子等权横截面打分（0–100，>50 偏多）；置信度衡量因子方向一致性与强度。仅反映当日盘面特征，不构成收益承诺；实盘需考虑滑点、涨跌停与流动性。",
                )
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
    }

    fn unavailable_card(&mut self, ui: &mut egui::Ui, root: &str) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "未检测到分钟线数据");
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "缺少分钟线数据：分片库无 stock_1m 分片，且 {} 下未找到 stock/1m 的 parquet 分钟线（请先运行 rustquant data sync 构建分片库，或同步分钟线数据）",
                    root
                ))
                .size(FS_SMALL)
                .color(UP),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "盘中预测与分钟级回测均依赖分钟线数据。请先在「数据管理」同步分钟线数据，或在「设置」页切换数据目录后重新进入本页。",
                )
                .size(FS_SMALL)
                .color(MUTED),
            );
        });
    }

    fn prediction_card(&mut self, ui: &mut egui::Ui, snap: &PredictionSnapshot, _root: &str) {
        let mut clicked: Option<String> = None;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "预测名单");
                ui.label(
                    RichText::new(format!(
                        "{} · 按得分降序 · 次日开盘（T+1）卖出 · 列出 {} 只（候选池 {} 只）",
                        format_date(snap.date),
                        snap.predictions.len(),
                        snap.pool_size
                    ))
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            ui.add_space(4.0);
            if snap.predictions.is_empty() {
                ui.label(
                    RichText::new("没有可打分的标的")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("idt_pred_table")
                .max_height(380.0)
                .show(ui, |ui| {
                    egui::Grid::new("idt_pred_grid")
                        .num_columns(9)
                        .spacing([14.0, 6.0])
                        .show(ui, |ui| {
                            for h in [
                                "#",
                                "代码",
                                "方向",
                                "得分",
                                "置信度",
                                "现价",
                                "涨跌幅",
                                "数据源",
                                "理由",
                            ] {
                                ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                            }
                            ui.end_row();
                            for (i, p) in snap.predictions.iter().enumerate() {
                                let sel = self.selected.as_deref() == Some(p.symbol.as_str());
                                let rank = format!("{}", i + 1);
                                if ui
                                    .selectable_label(
                                        sel,
                                        RichText::new(rank).size(FS_SMALL).color(MUTED),
                                    )
                                    .clicked()
                                {
                                    clicked = Some(p.symbol.clone());
                                }
                                if ui
                                    .selectable_label(sel, mono(p.symbol.as_str(), FS_SMALL, TEXT))
                                    .clicked()
                                {
                                    clicked = Some(p.symbol.clone());
                                }
                                let dcolor = direction_color(p);
                                if ui
                                    .selectable_label(
                                        sel,
                                        RichText::new(p.direction.as_str())
                                            .size(FS_SMALL)
                                            .strong()
                                            .color(dcolor),
                                    )
                                    .clicked()
                                {
                                    clicked = Some(p.symbol.clone());
                                }
                                ui.label(
                                    mono(format!("{:.1}", p.score), FS_SMALL, dcolor).strong(),
                                );
                                let c = match p.confidence_label.as_str() {
                                    "高" => ACCENT,
                                    "中" => MA20,
                                    _ => FAINT,
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "{:.2} ({})",
                                        p.confidence, p.confidence_label
                                    ))
                                    .size(FS_SMALL)
                                    .color(c),
                                );
                                ui.label(mono(format!("{:.2}", p.price), FS_SMALL, TEXT));
                                ui.label(mono(
                                    format!("{:+.2}%", p.pct_chg * 100.0),
                                    FS_SMALL,
                                    sign_color(p.pct_chg),
                                ));
                                let src_color = if p.live {
                                    ACCENT_HI
                                } else if p.data_source.contains("实时") {
                                    MA20
                                } else {
                                    FAINT
                                };
                                ui.label(
                                    RichText::new(p.data_source.as_str())
                                        .size(FS_MICRO)
                                        .color(src_color),
                                );
                                ui.label(
                                    RichText::new(p.reason.as_str()).size(FS_SMALL).color(MUTED),
                                );
                                ui.end_row();
                            }
                        });
                });
            ui.add_space(2.0);
            ui.label(
                RichText::new("点击任意一行可在下方查看该标的分时走势与因子贡献。")
                    .size(FS_MICRO)
                    .color(FAINT),
            );
        });
        if let Some(sym) = clicked {
            self.selected = Some(sym);
        }
    }

    fn detail_card(&mut self, ui: &mut egui::Ui, snap: &PredictionSnapshot, root: &str) {
        let Some(sel) = self.selected.clone() else {
            return;
        };
        let Some(p) = snap.predictions.iter().find(|p| p.symbol == sel).cloned() else {
            return;
        };
        self.load_chart(root, snap.date, &sel);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, &format!("{} · 分时走势与因子贡献", p.symbol));
                pill(ui, &p.direction, direction_color(&p));
                ui.label(mono(format!("得分 {:.1}", p.score), FS_H2, TEXT).strong());
                ui.label(
                    RichText::new(format!(
                        "置信度 {:.2}（{}） · 现价 {:.2} · 涨跌 {:+.2}% · 来源 {}",
                        p.confidence,
                        p.confidence_label,
                        p.price,
                        p.pct_chg * 100.0,
                        p.data_source
                    ))
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            ui.add_space(4.0);
            minute_chart(ui, &self.chart_bars, self.chart_prev, &p);
            ui.add_space(6.0);
            egui::ScrollArea::horizontal()
                .id_salt("idt_factor_scroll")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                        for c in &p.contribs {
                            let col = if c.contribution >= 0.0 { UP } else { DOWN };
                            Frame::new()
                                .fill(CARD_HI)
                                .corner_radius(R_CTRL)
                                .inner_margin(egui::Margin::symmetric(10, 6))
                                .stroke(Stroke::new(1.0, BORDER))
                                .show(ui, |ui| {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.label(
                                            RichText::new(c.label.as_str())
                                                .size(FS_MICRO)
                                                .color(MUTED),
                                        );
                                        ui.label(mono(format!("{:.3}", c.value), FS_BODY, TEXT));
                                        ui.label(mono(
                                            format!("{:+.2}", c.contribution),
                                            FS_SMALL,
                                            col,
                                        ));
                                    });
                                });
                        }
                    });
                });
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "因子方向：正贡献为有利。{} · 经验映射次日收益（非承诺）：{:+.2}%",
                    p.reason,
                    p.expected_ret * 100.0
                ))
                .size(FS_SMALL)
                .color(MUTED),
            );
            if p.live {
                ui.label(
                    RichText::new(
                        "已叠加实时行情快照；未完成全天交易时尾盘量能占比为最近 30 分钟占比。",
                    )
                    .size(FS_MICRO)
                    .color(FAINT),
                );
            }
        });
    }

    fn backtest_card(&mut self, ui: &mut egui::Ui, root: &str, bt: Option<&IntradayBacktest>) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "分钟级回测（信号日 14:30 打分 → 次日 09:30 开盘买入 → T+1 开盘卖出）");
                ui.label(RichText::new("近").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::DragValue::new(&mut self.bt_days)
                        .range(1..=60)
                        .speed(1.0)
                        .min_size(Vec2::new(48.0, 28.0)),
                );
                ui.label(RichText::new("个交易日").size(FS_SMALL).color(MUTED));
                let busy = self.busy.is_some();
                let label = if self.busy == Some("backtest") {
                    "回测中…"
                } else {
                    "开始回测"
                };
                if primary_button_sized(ui, label, !busy, 92.0, 30.0) {
                    self.start_backtest(root);
                }
                if let Some(secs) = self.bt_secs {
                    if self.busy != Some("backtest") {
                        pill_info(ui, "回测耗时", &format!("{:.2}s", secs));
                    }
                }
                if self.busy == Some("backtest") {
                    ui.spinner();
                }
            });
            if let Some(e) = self.bt_error.clone() {
                ui.add_space(4.0);
                ui.label(RichText::new(e.as_str()).size(FS_SMALL).color(UP));
            }
            let Some(res) = bt else {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "说明：按得分取前 N 名（信号日 14:30 截面），次日开盘买入，T+1 最早次日开盘卖出；涨停买不进、ST 跳过、跌停/停牌顺延（≤5 日）；含双边佣金（万三、最低 5 元）、印花税（卖出万五）、过户费与 5bp 滑点。基准为候选池等权日频再平衡。",
                    )
                    .size(FS_MICRO)
                    .color(FAINT),
                );
                return;
            };
            let m = &res.metrics;
            let b = &res.bench_metrics;
            let wins = res.trades.iter().filter(|t| t.ret_net > 0.0).count();
            let win_rate = if res.trades.is_empty() {
                0.0
            } else {
                wins as f64 / res.trades.len() as f64
            };
            ui.add_space(8.0);
            let per_row = 4;
            let tiles = vec![
                (
                    "策略总收益".to_string(),
                    fmt_pct(m.total_return),
                    sign_color(m.total_return),
                    format!("基准等权池 {}", fmt_pct(b.total_return)),
                ),
                (
                    "最大回撤".to_string(),
                    fmt_pct(-m.max_drawdown),
                    DOWN,
                    format!("基准 {}", fmt_pct(-b.max_drawdown)),
                ),
                (
                    "年化夏普".to_string(),
                    fmt_num(m.sharpe, 2),
                    if m.sharpe >= 0.0 { ACCENT } else { UP },
                    format!("基准 {}", fmt_num(b.sharpe, 2)),
                ),
                (
                    "Calmar".to_string(),
                    fmt_num(m.calmar, 2),
                    TEXT,
                    format!("年化 {}", fmt_pct(m.cagr)),
                ),
                (
                    "交易笔数".to_string(),
                    format!("{}", m.n_trades),
                    TEXT,
                    format!("信号 {} · 胜率 {}", res.n_signals, fmt_pct_plain(win_rate)),
                ),
                (
                    "总费用".to_string(),
                    format!("{:.0} 元", m.total_fees),
                    TEXT,
                    format!("换手 {:.1}x", m.turnover),
                ),
                (
                    "平均持有".to_string(),
                    format!("{:.0} 分钟", res.avg_hold_minutes),
                    TEXT,
                    format!("平均 MFE {:+.2}% · MAE {:+.2}%", res.avg_mfe * 100.0, res.avg_mae * 100.0),
                ),
                (
                    "过滤".to_string(),
                    format!("{} 信号", res.trades.len() + res.skipped_no_bar),
                    TEXT,
                    format!(
                        "涨停未买 {} · ST 跳过 {} · 跌停顺延 {}",
                        res.blocked_limit_up, res.skipped_st, res.delayed_limit_down
                    ),
                ),
            ];
            for chunk in tiles.chunks(per_row) {
                ui.columns(per_row, |cols| {
                    for (i, (label, value, color, sub)) in chunk.iter().enumerate() {
                        kpi_card_h(&mut cols[i], label, value, *color, sub, 64.0);
                    }
                });
                ui.add_space(6.0);
            }
            ui.label(
                RichText::new(format!(
                    "区间 {} → {} · 候选池 {} 只 · 每日持有 {} 只 · {}",
                    format_date(res.config.start),
                    format_date(res.config.end),
                    res.config.universe_size,
                    res.config.top_n,
                    res.note
                ))
                .size(FS_MICRO)
                .color(FAINT),
            );
            if !res.trades.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("最近交易明细").size(FS_SMALL).strong().color(TEXT));
                egui::ScrollArea::vertical()
                    .id_salt("idt_trade_table")
                    .max_height(240.0)
                    .show(ui, |ui| {
                        egui::Grid::new("idt_trade_grid")
                            .num_columns(9)
                            .spacing([12.0, 5.0])
                            .show(ui, |ui| {
                                for h in [
                                    "信号日", "代码", "买入日/时", "买入价", "卖出日/时", "卖出价",
                                    "净收益", "持有", "退出",
                                ] {
                                    ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                                }
                                ui.end_row();
                                for t in res.trades.iter().rev().take(60) {
                                    ui.label(mono(format_date(t.signal_date), FS_SMALL, MUTED));
                                    ui.label(mono(t.symbol.as_str(), FS_SMALL, TEXT));
                                    ui.label(mono(
                                        format!("{} {}", format_date(t.buy_date), sec_hhmm(t.buy_sec)),
                                        FS_SMALL,
                                        TEXT,
                                    ));
                                    ui.label(mono(format!("{:.2}", t.buy_price), FS_SMALL, TEXT));
                                    ui.label(mono(
                                        format!("{} {}", format_date(t.sell_date), sec_hhmm(t.sell_sec)),
                                        FS_SMALL,
                                        TEXT,
                                    ));
                                    ui.label(mono(format!("{:.2}", t.sell_price), FS_SMALL, TEXT));
                                    ui.label(mono(
                                        fmt_pct(t.ret_net),
                                        FS_SMALL,
                                        sign_color(t.ret_net),
                                    ));
                                    ui.label(mono(
                                        format!("{}分", t.hold_minutes),
                                        FS_SMALL,
                                        MUTED,
                                    ));
                                    ui.label(
                                        RichText::new(t.exit_reason.as_str())
                                            .size(FS_MICRO)
                                            .color(MUTED),
                                    );
                                    ui.end_row();
                                }
                            });
                    });
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "回测不代表未来收益。分钟线回测假设能以开盘第一根分钟 bar 成交；实盘集合竞价与滑点可能偏离。",
                )
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
    }
}

// ==================== 辅助 ====================

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn hms(ts: i64) -> String {
    let local = ts + 8 * 3600;
    format!(
        "{:02}:{:02}:{:02}",
        (local / 3600) % 24,
        (local / 60) % 60,
        local % 60
    )
}

fn sec_hhmm(sec: i32) -> String {
    format!("{:02}:{:02}", (sec / 3600) % 24, (sec / 60) % 60)
}

fn first_line(s: &str, max_chars: usize) -> String {
    let line = s.lines().next().unwrap_or(s);
    if line.chars().count() <= max_chars {
        line.to_string()
    } else {
        let mut out: String = line.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn direction_color(p: &IntradayPrediction) -> Color32 {
    if p.score >= 58.0 {
        UP
    } else if p.score <= 42.0 {
        DOWN
    } else {
        MUTED
    }
}

/// 把 qrealtime 归一化代码（600000.SH / 000001.SZ）转成 qdata 代码（600000.XSHG / 000001.XSHE）。
fn qdata_symbol(code: &str) -> Option<String> {
    let (num, mkt) = code.rsplit_once('.')?;
    let suffix = match mkt.to_ascii_uppercase().as_str() {
        "SH" | "XSHG" | "SS" => "XSHG",
        "SZ" | "XSHE" => "XSHE",
        "BJ" => "BJ",
        _ => return None,
    };
    Some(format!("{num}.{suffix}"))
}

/// 读取实时库最新行情快照（只读；库不存在/被占用时返回空）。
fn collect_live_ticks() -> Vec<(String, qengine::LiveTick)> {
    let Ok(store) = qrealtime::RealtimeStore::open_default() else {
        return Vec::new();
    };
    let Ok(quotes) = store.latest_quotes() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for q in quotes {
        let Some(sym) = qdata_symbol(&q.code) else {
            continue;
        };
        out.push((
            sym,
            qengine::LiveTick {
                price: q.price,
                open: q.open,
                high: q.high,
                low: q.low,
                prev_close: q.prev_close,
                volume: q.volume,
                amount: q.amount,
                ts: q.ts,
            },
        ));
    }
    out
}

/// 分时走势：收盘价折线 + 昨收虚线 + 成交量柱，附关键价位/时间标注。
fn minute_chart(
    ui: &mut egui::Ui,
    bars: &[MinuteBar],
    prev_close: Option<f64>,
    p: &IntradayPrediction,
) {
    let width = ui.available_width().max(320.0);
    let height = 220.0;
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    painter.rect_filled(rect, CornerRadius::same(R_CARD), CARD_HI);
    painter.rect_stroke(
        rect,
        CornerRadius::same(R_CARD),
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );
    if bars.is_empty() || p.price <= 0.0 {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "无该标的分钟线数据",
            FontId::new(FS_SMALL, egui::FontFamily::Proportional),
            MUTED,
        );
        return;
    }
    let left = 10.0;
    let right = 10.0;
    let top = 28.0;
    let bottom = 22.0;
    let plot_w = (rect.width() - left - right).max(10.0);
    let plot_h = (rect.height() - top - bottom).max(10.0);
    let x_of = |sec: i32| -> f32 {
        let t = ((sec - 34200) as f32 / 19800.0).clamp(0.0, 1.0);
        rect.left() + left + t * plot_w
    };
    let mut lo = f64::MAX;
    let mut hi = f64::MIN;
    let mut max_vol = 0.0f64;
    for b in bars {
        if b.close <= 0.0 {
            continue;
        }
        lo = lo.min(b.low.min(b.close));
        hi = hi.max(b.high.max(b.close));
        max_vol = max_vol.max(b.volume);
    }
    if let Some(pc) = prev_close {
        if pc > 0.0 {
            lo = lo.min(pc);
            hi = hi.max(pc);
        }
    }
    if !lo.is_finite() || !hi.is_finite() || hi <= lo {
        hi = lo + 1.0;
    }
    let pad = (hi - lo) * 0.06;
    lo -= pad;
    hi += pad;
    let y_of = |v: f64| -> f32 {
        let t = ((v - lo) / (hi - lo)) as f32;
        rect.bottom() - bottom - t * plot_h
    };
    // 昨收虚线
    if let Some(pc) = prev_close {
        if pc > 0.0 {
            let y = y_of(pc);
            let mut x = rect.left() + left;
            let end = rect.right() - right;
            while x < end {
                let x2 = (x + 4.0).min(end);
                painter.line_segment(
                    [egui::pos2(x, y), egui::pos2(x2, y)],
                    Stroke::new(1.0, BENCH),
                );
                x += 8.0;
            }
        }
    }
    // 成交量柱（底部 28px）
    if max_vol > 0.0 {
        let vh = 26.0f32;
        for b in bars {
            let x = x_of(sec_of(b.ts));
            let h = ((b.volume / max_vol) * vh as f64) as f32;
            painter.line_segment(
                [
                    egui::pos2(x, rect.bottom() - bottom + 2.0),
                    egui::pos2(x, rect.bottom() - bottom + 2.0 - h),
                ],
                Stroke::new(1.0, tint(CURVE, 90)),
            );
        }
    }
    // 价格折线
    let pts: Vec<egui::Pos2> = bars
        .iter()
        .filter(|b| b.close > 0.0)
        .map(|b| egui::pos2(x_of(sec_of(b.ts)), y_of(b.close)))
        .collect();
    if pts.len() >= 2 {
        painter.add(egui::Shape::line(pts.clone(), Stroke::new(1.6, CURVE)));
    }
    if let Some(last) = pts.last() {
        painter.circle_filled(*last, 3.0, CURVE);
    }
    // 标注
    let tint_c = sign_color(p.pct_chg);
    painter.text(
        rect.left_top() + Vec2::new(10.0, 6.0),
        Align2::LEFT_TOP,
        format!(
            "{}  最新 {:.2}  {:+.2}%  开 {:.2}  高 {:.2}  低 {:.2}",
            p.symbol,
            p.price,
            p.pct_chg * 100.0,
            p.factors.open,
            p.factors.high,
            p.factors.low
        ),
        FontId::monospace(11.0),
        TEXT,
    );
    painter.text(
        rect.left_top() + Vec2::new(10.0, 19.0),
        Align2::LEFT_TOP,
        format!(
            "昨收 {} · 涨跌色 {}",
            prev_close
                .map(|v| format!("{:.2}", v))
                .unwrap_or_else(|| "-".into()),
            if p.pct_chg >= 0.0 { "+" } else { "-" }
        ),
        FontId::proportional(10.0),
        tint_c,
    );
    painter.text(
        egui::pos2(rect.left() + left, rect.bottom() - 4.0),
        Align2::LEFT_BOTTOM,
        "09:30",
        FontId::monospace(9.5),
        FAINT,
    );
    painter.text(
        egui::pos2(rect.left() + left + plot_w * 0.5, rect.bottom() - 4.0),
        Align2::CENTER_BOTTOM,
        "11:30/13:00",
        FontId::monospace(9.5),
        FAINT,
    );
    painter.text(
        egui::pos2(rect.right() - right, rect.bottom() - 4.0),
        Align2::RIGHT_BOTTOM,
        "15:00",
        FontId::monospace(9.5),
        FAINT,
    );
    painter.text(
        egui::pos2(rect.right() - right, rect.top() + top - 2.0),
        Align2::RIGHT_BOTTOM,
        format!("{:.2}", hi),
        FontId::monospace(9.5),
        FAINT,
    );
    painter.text(
        egui::pos2(rect.right() - right, rect.bottom() - bottom + 2.0),
        Align2::RIGHT_BOTTOM,
        format!("{:.2}", lo),
        FontId::monospace(9.5),
        FAINT,
    );
}

/// 分钟 bar 的北京日内秒（ts 为 bar 结束时刻 UTC ms）。
fn sec_of(ts_ms: i64) -> i32 {
    let beijing = ts_ms / 1000 + 8 * 3600;
    (beijing.rem_euclid(86400)) as i32
}
