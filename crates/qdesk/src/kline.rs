//! 个股 K 线详情页（tab = 16）：日 K 线（蜡烛 + MA5/20/60 + 成交量）+ 区间统计 + 基础信息。
//!
//! 数据全部来自现有 `quant_data_v2`（qdata::ext，直接读 parquet，不依赖 DuckDB 分片库锁）：
//! - `stock/1d/<YYYY>.parquet`：单只股票日线（原始价，成交量单位股、成交额单位元）；
//! - `reference/securities_master.parquet`：简称 / 板块 / 上市日；
//! - `reference/sw_member_2021.parquet`：申万一级行业；
//! - `reference/share_capital_daily/<YYYY>.parquet`：总市值 + 自由流通换手率（取最近 2 个年度）；
//! - `ext_data/fin/fin_quarterly.parquet`：季度 EPS / BPS（按 6 位代码过滤，算 PE(TTM) / PB）。
//!
//! 所有读取都在后台线程执行；缺数据（未找到代码、无日线、无财务）降级为页面提示，不崩溃。
//! 支持 `RUSTQUANT_KLINE_SYMBOL` / `RUSTQUANT_KLINE_RANGE`（0..3）环境变量做截屏辅助。

use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui;
use egui::{
    Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Shape, Stroke, Vec2,
};
use qcore::{format_date, Bar, Date};
use qdata::Store;

use crate::theme::*;

const DEFAULT_SYMBOL: &str = "600519";
const MA60_COLOR: Color32 = Color32::from_rgb(0x4A, 0x6F, 0xA5);

/// 快捷点选标的（6 位代码, 显示名）。
const QUICK: [(&str, &str); 6] = [
    ("600519", "贵州茅台"),
    ("000001", "平安银行"),
    ("300750", "宁德时代"),
    ("601318", "中国平安"),
    ("000858", "五粮液"),
    ("688981", "中芯国际"),
];

/// 区间切换：显示名 + 交易日根数（0 = 全部）。
const RANGES: [(&str, usize); 4] = [
    ("近60日", 60),
    ("近120日", 120),
    ("近250日", 250),
    ("全部", 0),
];

/// 页面状态。
pub struct KlineState {
    ctx: egui::Context,
    tx: Sender<KMsg>,
    rx: Receiver<KMsg>,
    /// 输入框里的股票代码。
    pub input: String,
    /// 当前已加载的 symbol（行情库格式，如 600519.XSHG）。
    loaded_symbol: String,
    data: Option<KlineData>,
    loading: bool,
    error: Option<String>,
    /// 当前区间下标（RANGES）。
    range: usize,
    /// 是否已自动触发首次加载。
    auto: bool,
    /// 请求序号：慢请求回来时丢弃过期结果。
    seq: u64,
}

enum KMsg {
    Done(u64, Result<KlineData, String>),
}

/// 页面数据（一次加载，区间切换只做切片，不重新读盘）。
pub struct KlineData {
    code: String,
    symbol: String,
    name: String,
    industry: String,
    board: String,
    list_date: Option<Date>,
    bars: Vec<Bar>,
    /// 与 bars 对齐的简单移动平均（不足窗口为 NaN）。
    ma5: Vec<f64>,
    ma20: Vec<f64>,
    ma60: Vec<f64>,
    /// 市值 / 换手（最近 2 个年度，按日期升序）。
    cap_dates: Vec<Date>,
    cap_mv: Vec<f64>,
    cap_turn: Vec<f64>,
    fin_report: Option<Date>,
    eps_ttm: Option<f64>,
    bps: Option<f64>,
    fin_note: String,
    load_secs: f64,
}

impl KlineState {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let symbol = std::env::var("RUSTQUANT_KLINE_SYMBOL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_SYMBOL.to_string());
        let range = std::env::var("RUSTQUANT_KLINE_RANGE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|i| i.min(RANGES.len() - 1))
            .unwrap_or(1);
        Self {
            ctx,
            tx,
            rx,
            input: symbol,
            loaded_symbol: String::new(),
            data: None,
            loading: false,
            error: None,
            range,
            auto: false,
            seq: 0,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.loading
    }

    pub fn nav_badge(&self) -> Option<String> {
        None
    }

    pub fn ready_for_shot(&self) -> bool {
        !self.loading && (self.data.is_some() || self.error.is_some())
    }

    pub fn topbar_summary(&self) -> String {
        if self.loading {
            return format!("加载 {} …", self.input.trim());
        }
        match &self.data {
            Some(d) => {
                let n = d.bars.len();
                let last = &d.bars[n - 1];
                let chg = if n >= 2 && d.bars[n - 2].close > 0.0 {
                    Some((last.close / d.bars[n - 2].close - 1.0) * 100.0)
                } else {
                    None
                };
                format!(
                    "{} {} · {} · 最新 {:.2}{}",
                    d.code,
                    d.name,
                    d.symbol,
                    last.close,
                    chg.map(|v| format!("（{v:+.2}%）")).unwrap_or_default()
                )
            }
            None => match &self.error {
                Some(_) => format!("{} · 未找到数据", self.input.trim()),
                None => "输入或点选股票代码，查看日 K 线、均线、成交量与区间统计".to_string(),
            },
        }
    }

    /// 首次进入页面时自动加载默认标的（只触发一次）。
    fn ensure_loaded(&mut self, root: &str) {
        if !self.auto {
            self.auto = true;
            if self.data.is_none() && self.error.is_none() && !self.loading {
                self.start(root);
            }
        }
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                KMsg::Done(seq, res) => {
                    if seq != self.seq {
                        continue;
                    }
                    self.loading = false;
                    match res {
                        Ok(d) => {
                            self.loaded_symbol = d.symbol.clone();
                            self.data = Some(d);
                            self.error = None;
                        }
                        Err(e) => {
                            self.data = None;
                            self.loaded_symbol.clear();
                            self.error = Some(e);
                        }
                    }
                }
            }
        }
    }

    fn start(&mut self, root: &str) {
        if self.loading {
            return;
        }
        let input = self.input.trim().to_string();
        let root = root.to_string();
        self.loading = true;
        self.error = None;
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = load_kline(&root, &input);
            let _ = tx.send(KMsg::Done(seq, res));
            ctx.request_repaint();
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, root: &str) {
        self.poll();
        self.ensure_loaded(root);

        // ---------- 参数条：代码输入 + 快捷标的 + 区间切换 ----------
        let mut go: Option<String> = None;
        let mut range_new: Option<usize> = None;
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                field_label(ui, "股票代码");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.input)
                        .desired_width(130.0)
                        .margin(egui::Margin::symmetric(8, 6))
                        .hint_text("600519 / 600519.XSHG"),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    go = Some(self.input.clone());
                }
                if primary_button_sized(ui, "查看", !self.loading, 62.0, 30.0) {
                    go = Some(self.input.clone());
                }
                vline(ui, 22.0);
                for (i, (label, _)) in RANGES.iter().enumerate() {
                    if chip_button(ui, label, self.range == i) {
                        range_new = Some(i);
                    }
                }
                if self.loading {
                    ui.label(RichText::new("加载中…").size(FS_SMALL).color(MUTED));
                }
            });
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                field_label(ui, "快捷标的");
                for (code, name) in QUICK.iter() {
                    let active = self.loaded_symbol.starts_with(code);
                    if chip_button(ui, &format!("{name} {code}"), active) {
                        go = Some((*code).to_string());
                    }
                }
            });
        });
        if let Some(r) = range_new {
            self.range = r;
        }
        if let Some(sym) = go {
            self.input = sym.trim().to_string();
            self.start(root);
        }

        ui.add_space(10.0);

        // ---------- 错误 / 缺数据降级提示 ----------
        if let Some(err) = self.error.clone() {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    pill(ui, "未找到数据", UP);
                    ui.label(RichText::new(err).size(FS_BODY).color(TEXT));
                });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "可换一个代码重试（支持 600519 / 000001 / 300750 / 430047，或带 .XSHG/.XSHE/.XBSE 后缀）。\
                         若代码无误，请到「数据管理」页同步行情数据；财务估值缺失时 PE/PB 显示「—」。",
                    )
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            return;
        }

        let Some(d) = self.data.as_ref() else {
            if self.loading {
                ui.add_space(20.0);
                strip_frame().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("正在加载 {} 的日 K 线…", self.input.trim())).size(FS_BODY).color(MUTED));
                    });
                });
            }
            return;
        };

        // ---------- 区间统计 ----------
        let st = stats(d, self.range);
        let pct = |v: Option<f64>| -> String {
            match v {
                Some(x) if x.is_finite() => format!("{:+.2}%", x * 100.0),
                _ => "—".to_string(),
            }
        };
        let ret_col = st.ret.map(sign_color).unwrap_or(MUTED);
        let ret20_col = st.ret20.map(sign_color).unwrap_or(MUTED);
        let total_mv = d.cap_mv.last().copied().filter(|v| v.is_finite() && *v > 0.0);
        let latest_turn = d.cap_turn.last().copied().filter(|v| v.is_finite() && *v >= 0.0);
        let anchor_note = if st.start > 0 { "前收基准" } else { "首日开盘基准" };
        let short_date = |d: Date| -> String {
            let s = format_date(d);
            if s.len() >= 10 {
                s[5..].to_string()
            } else {
                s
            }
        };
        let turnover_sub = match st.turnover {
            Some(_) if st.turn_cover < st.win_len => {
                format!("自由流通 · 覆盖 {}/{} 日", st.turn_cover, st.win_len)
            }
            Some(_) => "自由流通口径 · 区间累计".to_string(),
            None => "该区间无换手数据".to_string(),
        };
        ui.columns(5, |cols| {
            kpi_card_h(
                &mut cols[0],
                "区间涨跌幅",
                &pct(st.ret),
                ret_col,
                &format!(
                    "{}→{} · {} 日 · {}",
                    short_date(st.first_date),
                    short_date(st.last_date),
                    st.win_len,
                    anchor_note
                ),
                76.0,
            );
            kpi_card_h(
                &mut cols[1],
                "最近 20 日涨跌幅",
                &pct(st.ret20),
                ret20_col,
                if d.bars.len() >= 21 {
                    format!("{}→{}", short_date(d.bars[d.bars.len() - 21].date), short_date(st.last_date))
                } else {
                    "上市不足 21 日".to_string()
                }
                .as_str(),
                76.0,
            );
            kpi_card_h(
                &mut cols[2],
                "区间振幅",
                &st.amp.map(|v| format!("{:.2}%", v * 100.0)).unwrap_or_else(|| "—".into()),
                TEXT,
                &format!("最高 {:.2} · 最低 {:.2}", st.hi, st.lo),
                76.0,
            );
            kpi_card_h(
                &mut cols[3],
                "区间换手（累计）",
                &st.turnover.map(|v| format!("{:.1}%", v)).unwrap_or_else(|| "—".into()),
                TEXT,
                &turnover_sub,
                76.0,
            );
            kpi_card_h(
                &mut cols[4],
                "总市值",
                &total_mv.map(fmt_money).unwrap_or_else(|| "—".into()),
                TEXT,
                &format!(
                    "最新换手 {} · 收 {:.2}",
                    latest_turn.map(|v| format!("{:.2}%", v)).unwrap_or_else(|| "—".into()),
                    st.latest
                ),
                76.0,
            );
        });

        // ---------- 日 K 线图 ----------
        ui.add_space(8.0);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "日 K 线 · 均线 · 成交量");
                ui.add_space(8.0);
                let name = if d.name.is_empty() || d.name == "—" {
                    String::new()
                } else {
                    format!(" · {}", d.name)
                };
                ui.label(
                    RichText::new(format!(
                        "{} ({}){}",
                        d.code,
                        d.symbol,
                        name
                    ))
                    .size(FS_SMALL)
                    .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} ~ {} · {} 根 · 原始价（未复权） · 载入 {:.2}s",
                            format_date(st.first_date),
                            format_date(st.last_date),
                            st.win_len,
                            d.load_secs
                        ))
                        .size(FS_MICRO)
                        .color(FAINT),
                    );
                });
            });
            ui.add_space(3.0);
            // 均线图例（取区间最后一根的 MA 值）
            let last_idx = d.bars.len() - 1;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                for (label, vals, color) in [
                    ("MA5", &d.ma5, CURVE),
                    ("MA20", &d.ma20, MA20),
                    ("MA60", &d.ma60, MA60_COLOR),
                ] {
                    let v = vals[last_idx];
                    let txt = if v.is_finite() {
                        format!("{} {:.2}", label, v)
                    } else {
                        format!("{} —", label)
                    };
                    ui.label(mono(txt, FS_SMALL, color));
                }
                ui.label(
                    RichText::new("（简单移动平均 · 含区间前历史数据计算）")
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            ui.add_space(2.0);
            let hov = paint_kline(ui, d, st.start);
            // 悬停（或最后一根）K 线明细
            let shown = hov.unwrap_or(st.win_len - 1);
            let gi = st.start + shown;
            let b = &d.bars[gi];
            let prev = if gi > 0 { Some(d.bars[gi - 1].close) } else { None };
            let chg = prev
                .filter(|p| *p > 0.0)
                .map(|p| (b.close / p - 1.0) * 100.0)
                .map(|v| format!("{v:+.2}%"))
                .unwrap_or_else(|| "—".into());
            let tag = if hov.is_some() { "悬停" } else { "最新" };
            ui.add_space(3.0);
            ui.label(
                RichText::new(format!(
                    "{tag} {} · 开 {:.2} · 高 {:.2} · 低 {:.2} · 收 {:.2} · 涨跌 {} · 成交量 {} · 成交额 {}",
                    format_date(b.date),
                    b.open,
                    b.high,
                    b.low,
                    b.close,
                    chg,
                    fmt_shares(b.volume),
                    fmt_money(b.amount)
                ))
                .size(FS_SMALL)
                .color(MUTED),
            );
        });

        // ---------- 基础信息与估值 ----------
        ui.add_space(8.0);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "基础信息与估值");
            ui.add_space(6.0);
            let last_close = st.latest;
            let pairs: Vec<(&str, String)> = vec![
                ("证券简称", if d.name.is_empty() { "—".into() } else { d.name.clone() }),
                ("证券代码", format!("{}（{}）", d.code, d.symbol)),
                (
                    "申万一级行业",
                    if d.industry.is_empty() { "—".into() } else { d.industry.clone() },
                ),
                ("板块", board_cn(&d.board)),
                (
                    "上市日期",
                    d.list_date.map(format_date).unwrap_or_else(|| "—".into()),
                ),
                (
                    "数据区间",
                    format!(
                        "{} ~ {}（{} 个交易日）",
                        format_date(d.bars[0].date),
                        format_date(d.bars[d.bars.len() - 1].date),
                        d.bars.len()
                    ),
                ),
                (
                    "总市值",
                    total_mv.map(fmt_money).unwrap_or_else(|| "—".into()),
                ),
                (
                    "最新换手（自由流通）",
                    latest_turn.map(|v| format!("{:.2}%", v)).unwrap_or_else(|| "—".into()),
                ),
                ("PE（TTM）", fmt_pe(d.eps_ttm, last_close)),
                (
                    "PB（最新报告期）",
                    d.bps
                        .filter(|b| b.is_finite() && *b > 0.0)
                        .map(|b| format!("{:.2}", last_close / b))
                        .unwrap_or_else(|| "—".into()),
                ),
                (
                    "每股收益(TTM) / 每股净资产",
                    format!(
                        "{} / {}",
                        d.eps_ttm.map(|v| format!("{:.3}", v)).unwrap_or_else(|| "—".into()),
                        d.bps.map(|v| format!("{:.3}", v)).unwrap_or_else(|| "—".into())
                    ),
                ),
                (
                    "最新报告期",
                    d.fin_report.map(format_date).unwrap_or_else(|| "—".into()),
                ),
            ];
            egui::Grid::new("kline_profile_grid")
                .num_columns(4)
                .spacing([18.0, 7.0])
                .show(ui, |ui| {
                    for chunk in pairs.chunks(2) {
                        for (label, value) in chunk {
                            ui.label(RichText::new(*label).size(FS_SMALL).color(MUTED));
                            ui.label(RichText::new(value).size(FS_BODY).color(TEXT));
                        }
                        if chunk.len() == 1 {
                            ui.label("");
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
            if !d.fin_note.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(&d.fin_note).size(FS_MICRO).color(FAINT));
            }
        });

        // ---------- 口径说明 ----------
        ui.add_space(8.0);
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(
                    "口径说明：日线为不复权原始价（stock/1d；成交量单位股、成交额单位元），跨除权除息日的区间收益存在跳空偏差；\
                     MA 为简单移动平均；区间涨跌幅以区间前一日收盘为基准（全部区间取首日开盘）；区间振幅 =（区间最高 − 区间最低）/ 基准；\
                     区间换手为换手率（自由流通）日值累计，市值/换手仅最近 2 个年度有数据；\
                     PE(TTM) = 最新价 / 最近四个季度每股收益之和（按累计 EPS 差分推算），PB = 最新价 / 最新报告期每股净资产；\
                     财务或市值缺失时显示「—」。",
                )
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
    }
}

// ==================== 数据加载 ====================

fn sma(v: &[f64], w: usize) -> Vec<f64> {
    let n = v.len();
    let mut out = vec![f64::NAN; n];
    if w == 0 || n < w {
        return out;
    }
    let mut sum = 0.0;
    for i in 0..n {
        sum += v[i];
        if i >= w {
            sum -= v[i - w];
        }
        if i + 1 >= w {
            out[i] = sum / w as f64;
        }
    }
    out
}

fn load_kline(root: &str, input: &str) -> Result<KlineData, String> {
    let t0 = std::time::Instant::now();
    let store = Store::new(root);
    let sym = qdata::ext::normalize_symbol(input);
    if sym.is_empty() {
        return Err("请输入股票代码（如 600519 或 600519.XSHG）".to_string());
    }
    let bars = qdata::ext::read_stock_daily(&store, &sym).map_err(|e| format!("{e:#}"))?;
    let code = sym.split('.').next().unwrap_or("").to_string();
    let profile = qdata::ext::read_stock_profile(&store, &sym);
    let closes: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let ma5 = sma(&closes, 5);
    let ma20 = sma(&closes, 20);
    let ma60 = sma(&closes, 60);

    // 市值 / 换手：最近 2 个年度
    let mut cy = qdata::ext::cap_years(&store);
    cy.sort_unstable();
    let take: Vec<i32> = cy.iter().rev().take(2).rev().copied().collect();
    let cap = qdata::ext::read_stock_cap(&store, &sym, &take);
    let mut cap_dates = Vec::with_capacity(cap.len());
    let mut cap_mv = Vec::with_capacity(cap.len());
    let mut cap_turn = Vec::with_capacity(cap.len());
    for (d, mv, t) in cap {
        cap_dates.push(d);
        cap_mv.push(mv);
        cap_turn.push(t);
    }

    // 财务：PE(TTM) / PB
    let mut eps_ttm: Option<f64> = None;
    let mut bps: Option<f64> = None;
    let mut fin_report: Option<Date> = None;
    let mut fin_note = String::new();
    match qdata::ext::read_stock_fin(&store, &code) {
        Ok(fin) => {
            if let Some(last) = fin
                .iter()
                .rev()
                .find(|q| q.basic_eps.is_finite() || (q.bps.is_finite() && q.bps > 0.0))
            {
                fin_report = Some(last.report_date);
                if last.bps.is_finite() && last.bps > 0.0 {
                    bps = Some(last.bps);
                }
                // Date 是「1970-01-01 起的天数」，不能直接按 yyyymmdd 做整数除法；
                // 用 civil_from_days 还原 (年, 月, 日) 再找上年年报 / 上年同期。
                let (ry, month, _) = qcore::civil_from_days(last.report_date);
                if month == 12 {
                    if last.basic_eps.is_finite() {
                        eps_ttm = Some(last.basic_eps);
                    }
                } else if last.basic_eps.is_finite() {
                    let prev_annual = fin.iter().rev().find(|q| {
                        let (y, m, _) = qcore::civil_from_days(q.report_date);
                        y == ry - 1 && m == 12
                    });
                    let prev_same = fin.iter().rev().find(|q| {
                        let (y, m, _) = qcore::civil_from_days(q.report_date);
                        y == ry - 1 && m == month
                    });
                    if let (Some(a), Some(b)) = (prev_annual, prev_same) {
                        if a.basic_eps.is_finite()
                            && b.basic_eps.is_finite()
                            && a.basic_eps > -1e10
                        {
                            eps_ttm = Some(last.basic_eps + a.basic_eps - b.basic_eps);
                        }
                    }
                    if eps_ttm.is_none() {
                        fin_note =
                            "提示：缺少上年同期 / 上年年报数据，PE(TTM) 暂不可算，PB 仍可用最近报告期每股净资产。"
                                .to_string();
                    }
                }
            } else {
                fin_note = "提示：该股票暂无季度财务数据，PE/PB 不可用。".to_string();
            }
        }
        Err(e) => {
            fin_note = format!("提示：财务数据不可用（{e:#}），PE/PB 不可用。");
        }
    }

    let name = profile
        .as_ref()
        .map(|p| p.name.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let industry = profile
        .as_ref()
        .map(|p| p.industry.trim().to_string())
        .unwrap_or_default();
    let board = profile
        .as_ref()
        .map(|p| p.board.trim().to_string())
        .unwrap_or_default();
    let list_date = profile.as_ref().and_then(|p| p.list_date);

    Ok(KlineData {
        code,
        symbol: sym,
        name,
        industry,
        board,
        list_date,
        bars,
        ma5,
        ma20,
        ma60,
        cap_dates,
        cap_mv,
        cap_turn,
        fin_report,
        eps_ttm,
        bps,
        fin_note,
        load_secs: t0.elapsed().as_secs_f64(),
    })
}

// ==================== 区间统计 ====================

struct Stats {
    start: usize,
    win_len: usize,
    ret: Option<f64>,
    amp: Option<f64>,
    hi: f64,
    lo: f64,
    turnover: Option<f64>,
    turn_cover: usize,
    ret20: Option<f64>,
    latest: f64,
    first_date: Date,
    last_date: Date,
}

fn stats(d: &KlineData, range: usize) -> Stats {
    let total = d.bars.len();
    let want = RANGES.get(range).map(|r| r.1).unwrap_or(0);
    let start = if want == 0 || want >= total { 0 } else { total - want };
    let win = &d.bars[start..];
    let last = &win[win.len() - 1];
    let anchor = if start > 0 {
        Some(d.bars[start - 1].close)
    } else if win[0].open.is_finite() && win[0].open > 0.0 {
        Some(win[0].open)
    } else {
        Some(win[0].close)
    };
    let ret = anchor
        .filter(|a| *a > 0.0)
        .map(|a| last.close / a - 1.0)
        .filter(|v| v.is_finite());
    let mut hi = f64::NEG_INFINITY;
    let mut lo = f64::INFINITY;
    for b in win {
        if b.high.is_finite() && b.high > 0.0 {
            hi = hi.max(b.high);
        }
        if b.low.is_finite() && b.low > 0.0 {
            lo = lo.min(b.low);
        }
    }
    let amp = anchor
        .filter(|a| *a > 0.0 && hi.is_finite() && lo.is_finite())
        .map(|a| (hi - lo) / a);
    let (d0, d1) = (win[0].date, last.date);
    let mut sum = 0.0;
    let mut cover = 0usize;
    for i in 0..d.cap_dates.len() {
        let dt = d.cap_dates[i];
        if dt >= d0 && dt <= d1 {
            let t = d.cap_turn[i];
            if t.is_finite() && t >= 0.0 {
                sum += t;
                cover += 1;
            }
        }
    }
    let turnover = if cover > 0 { Some(sum) } else { None };
    let ret20 = if total >= 21 {
        let base = d.bars[total - 21].close;
        if base > 0.0 {
            Some(last.close / base - 1.0).filter(|v| v.is_finite())
        } else {
            None
        }
    } else {
        None
    };
    Stats {
        start,
        win_len: win.len(),
        ret,
        amp,
        hi: if hi.is_finite() { hi } else { last.close },
        lo: if lo.is_finite() { lo } else { last.close },
        turnover,
        turn_cover: cover,
        ret20,
        latest: last.close,
        first_date: win[0].date,
        last_date: last.date,
    }
}

// ==================== 绘制 ====================

/// 绘制日 K 线（蜡烛 + MA5/20/60 + 成交量）；返回鼠标悬停的窗口内下标。
fn paint_kline(ui: &mut egui::Ui, d: &KlineData, start: usize) -> Option<usize> {
    let bars = &d.bars[start..];
    let n = bars.len();
    let width = ui.available_width().max(320.0);
    let height = 360.0f32;
    let (resp, painter) = ui.allocate_painter(Vec2::new(width, height), Sense::hover());
    let rect = resp.rect;
    painter.rect_filled(rect, CornerRadius::same(R_CARD), CARD);
    painter.rect_stroke(
        rect,
        CornerRadius::same(R_CARD),
        Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );
    if n == 0 {
        return None;
    }
    let vol_h = 76.0f32;
    let plot_left = rect.left() + 60.0;
    let plot_right = rect.right() - 12.0;
    let price_plot = Rect::from_min_max(
        Pos2::new(plot_left, rect.top() + 12.0),
        Pos2::new(plot_right, rect.bottom() - 22.0 - vol_h - 12.0),
    );
    let vol_plot = Rect::from_min_max(
        Pos2::new(plot_left, price_plot.bottom() + 12.0),
        Pos2::new(plot_right, rect.bottom() - 22.0),
    );

    // 价格范围（含均线）
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for i in 0..n {
        let idx = start + i;
        let b = &bars[i];
        for v in [b.low, b.high, d.ma5[idx], d.ma20[idx], d.ma60[idx]] {
            if v.is_finite() && v > 0.0 {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
    }
    if !lo.is_finite() || !hi.is_finite() {
        return None;
    }
    if !(hi > lo) {
        hi = lo + 1.0;
    }
    let pad = (hi - lo) * 0.06;
    // 价格为正时下沿不越过 0（避免低价区间出现负价格刻度）。
    let lo = (lo - pad).max(0.0);
    let hi = hi + pad;
    let span = hi - lo;

    let step = price_plot.width() / n as f32;
    let x_of = |i: usize| price_plot.left() + step * (i as f32 + 0.5);
    let y_of = |v: f64| price_plot.bottom() - price_plot.height() * ((v - lo) / span) as f32;

    // 横向网格 + 价格刻度
    for k in 0..=4 {
        let v = lo + span * k as f64 / 4.0;
        let y = y_of(v);
        painter.hline(price_plot.x_range(), y, Stroke::new(1.0, GRID));
        painter.text(
            Pos2::new(price_plot.left() - 6.0, y),
            Align2::RIGHT_CENTER,
            format!("{:.2}", v),
            FontId::proportional(10.5),
            MUTED,
        );
    }
    // 纵向网格 + 日期刻度（最多 6 个，首尾贴边）
    let ticks = 6.min(n);
    for k in 0..ticks {
        let i = if ticks <= 1 {
            0
        } else {
            k * (n - 1) / (ticks - 1)
        };
        let x = x_of(i);
        if k > 0 && k + 1 < ticks {
            painter.vline(x, price_plot.y_range(), Stroke::new(1.0, GRID));
            painter.vline(x, vol_plot.y_range(), Stroke::new(1.0, GRID));
        }
        let ds = format_date(bars[i].date);
        let short = if ds.len() >= 10 { ds[5..].to_string() } else { ds };
        let (pos, align) = if k == 0 {
            (Pos2::new(price_plot.left(), rect.bottom() - 10.0), Align2::LEFT_CENTER)
        } else if k + 1 == ticks {
            (Pos2::new(price_plot.right(), rect.bottom() - 10.0), Align2::RIGHT_CENTER)
        } else {
            (Pos2::new(x, rect.bottom() - 10.0), Align2::CENTER_CENTER)
        };
        painter.text(pos, align, short, FontId::proportional(10.0), MUTED);
    }

    // 蜡烛
    let body_w = (step * 0.62).clamp(1.2, 9.0);
    for i in 0..n {
        let b = &bars[i];
        let x = x_of(i);
        let up = b.close >= b.open;
        let color = if up { UP } else { DOWN };
        let yh = y_of(b.high);
        let yl = y_of(b.low);
        painter.line_segment([Pos2::new(x, yh), Pos2::new(x, yl)], Stroke::new(1.0, color));
        let yo = y_of(b.open);
        let yc = y_of(b.close);
        let (top, bot) = (yo.min(yc), yo.max(yc));
        let body = Rect::from_min_max(
            Pos2::new(x - body_w * 0.5, top),
            Pos2::new(x + body_w * 0.5, bot.max(top + 1.0)),
        );
        painter.rect_filled(body, CornerRadius::same(0), color);
    }

    // 均线
    for (vals, color) in [
        (&d.ma5, CURVE),
        (&d.ma20, MA20),
        (&d.ma60, MA60_COLOR),
    ] {
        let mut seg: Vec<Pos2> = Vec::new();
        for i in 0..n {
            let v = vals[start + i];
            if v.is_finite() {
                seg.push(Pos2::new(x_of(i), y_of(v)));
            } else {
                if seg.len() >= 2 {
                    painter.add(Shape::line(std::mem::take(&mut seg), Stroke::new(1.3, color)));
                } else {
                    seg.clear();
                }
            }
        }
        if seg.len() >= 2 {
            painter.add(Shape::line(seg, Stroke::new(1.3, color)));
        }
    }

    // 成交量
    let max_vol = bars
        .iter()
        .map(|b| if b.volume.is_finite() && b.volume > 0.0 { b.volume } else { 0.0 })
        .fold(0.0f64, f64::max)
        .max(1.0);
    painter.hline(vol_plot.x_range(), vol_plot.top(), Stroke::new(1.0, GRID));
    painter.hline(vol_plot.x_range(), vol_plot.center().y, Stroke::new(1.0, GRID));
    painter.text(
        Pos2::new(price_plot.left() - 6.0, vol_plot.top() + 2.0),
        Align2::RIGHT_TOP,
        fmt_shares(max_vol),
        FontId::proportional(9.5),
        FAINT,
    );
    painter.text(
        Pos2::new(price_plot.left() - 6.0, vol_plot.bottom()),
        Align2::RIGHT_BOTTOM,
        "成交量",
        FontId::proportional(9.5),
        FAINT,
    );
    for i in 0..n {
        let b = &bars[i];
        let x = x_of(i);
        let up = b.close >= b.open;
        let color = if up { tint(UP, 150) } else { tint(DOWN, 150) };
        let v = if b.volume.is_finite() && b.volume > 0.0 { b.volume } else { 0.0 };
        let h = (vol_plot.height() * (v / max_vol) as f32).max(0.5);
        let r = Rect::from_min_max(
            Pos2::new(x - body_w * 0.5, vol_plot.bottom() - h),
            Pos2::new(x + body_w * 0.5, vol_plot.bottom()),
        );
        painter.rect_filled(r, CornerRadius::same(0), color);
    }

    // 悬停十字线
    let mut hovered: Option<usize> = None;
    if let Some(pos) = resp.hover_pos() {
        if pos.x >= price_plot.left() && pos.x <= price_plot.right() {
            let i = (((pos.x - price_plot.left()) / step).floor() as isize)
                .clamp(0, n as isize - 1) as usize;
            hovered = Some(i);
            let x = x_of(i);
            painter.vline(x, price_plot.top()..=vol_plot.bottom(), Stroke::new(1.0, CROSSHAIR));
            if pos.y >= price_plot.top() && pos.y <= price_plot.bottom() {
                let v = lo + span * ((price_plot.bottom() - pos.y) / price_plot.height()) as f64;
                painter.hline(price_plot.x_range(), pos.y, Stroke::new(1.0, CROSSHAIR));
                let label = format!("{:.2}", v);
                painter.text(
                    Pos2::new(price_plot.left() + 4.0, pos.y - 8.0),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::monospace(10.0),
                    TEXT,
                );
            }
        }
    }
    hovered
}

fn fmt_shares(v: f64) -> String {
    if !v.is_finite() {
        return "—".to_string();
    }
    if v >= 1e8 {
        format!("{:.2}亿股", v / 1e8)
    } else if v >= 1e4 {
        format!("{:.2}万股", v / 1e4)
    } else {
        format!("{:.0}股", v)
    }
}

fn fmt_pe(eps_ttm: Option<f64>, price: f64) -> String {
    match eps_ttm {
        Some(e) if e.is_finite() && e > 0.0 && price > 0.0 => format!("{:.2}", price / e),
        Some(e) if e.is_finite() && e < 0.0 => "亏损".to_string(),
        _ => "—".to_string(),
    }
}

fn board_cn(board: &str) -> String {
    match board.trim().to_ascii_lowercase().as_str() {
        "main" => "主板".to_string(),
        "gem" | "chinext" | "cyb" => "创业板".to_string(),
        "star" | "kcb" => "科创板".to_string(),
        "bse" | "bj" => "北交所".to_string(),
        "" => "—".to_string(),
        other => other.to_string(),
    }
}
