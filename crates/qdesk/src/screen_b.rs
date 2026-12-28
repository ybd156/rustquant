//! 多因子 / 可转债研究页（tab = 15）。
//!
//! 两个子页签：
//! * 多因子 B_all5：7 因子（ep / cfp / bp / lowvol_250 / turn20_low / chip_dev / size）
//!   横截面秩 z 等权合成，主板、剔除 ST、上市 ≥120 日、20 日均成交额 ≥ 5000 万，
//!   top 50 只等权、20 日调仓（qengine::load_ext + BAll5Selector + run_with_selector_ref，撮合口径对齐 Python 参考）；
//! * 可转债低价轮动：按前收盘价升序取最便宜的 20 只（≤130 元）、20 日调仓、开盘换仓
//!   （qengine::run_cb）。
//!
//! 计算都在后台线程里做，页面只读结果渲染，不卡 UI。

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use eframe::egui;
use egui::{Align, FontId, Layout, Pos2, RichText, Sense, Stroke, Vec2};
use qcore::{format_date, parse_date, Date, FeeConfig, Metrics};
use qdata::Store;
use qengine::{
    align_index, compare_bench, load_ext, parse_factors, run_cb, run_with_selector_ref,
    yearly_returns, BAll5Selector, BacktestConfig, BoardFilter, CbConfig, MarketData,
    SelectParams, DEFAULT_FACTORS, DEFAULT_INDEX_CODE,
};

use crate::charts;
use crate::theme::*;

/// 侧栏与顶栏里的页签编号（tab = 15）。
pub const TAB: usize = 15;

const KPI_H: f32 = 92.0;

/// 多因子默认参数（与 CLI `multifactor` 默认口径一致）。
const MF_START: &str = "2011-01-04";
const MF_TOP_K: usize = 50;
const MF_REBALANCE: usize = 20;
const MF_MIN_AMOUNT: f64 = 50_000_000.0;
const MF_MIN_LIST_DAYS: i32 = 120;

/// 可转债默认参数（与 CLI `cb` 默认口径一致）。
const CB_START: &str = "2018-01-04";
const CB_TOP_N: usize = 20;
const CB_REBALANCE: usize = 20;
const CB_MAX_PRICE: f64 = 130.0;

struct BOutcome {
    /// 0 = 多因子 B_all5，1 = 可转债低价轮动。
    kind: u8,
    start: Date,
    end: Date,
    dates: Vec<Date>,
    /// 归一化净值（首日 = 1）。
    nav: Vec<f64>,
    /// 归一化沪深300（首日 = 1）。
    bench: Vec<f64>,
    metrics: Metrics,
    bench_total: f64,
    bench_cagr: f64,
    excess_total: f64,
    excess_cagr: f64,
    n_trades: usize,
    fee_paid: f64,
    yearly: Vec<(i32, f64, f64)>,
    /// 期末持仓：(代码, 数量, 最新价)。
    positions: Vec<(String, f64, f64)>,
    subtitle: String,
    secs: f64,
    source: String,
}

enum BMsg {
    Done(u8, Result<BOutcome, String>),
}

pub struct ScreenBState {
    ctx: egui::Context,
    tx: Sender<BMsg>,
    rx: Receiver<BMsg>,
    /// 当前子页签：0 = 多因子 B_all5，1 = 可转债低价轮动。
    pub sub: u8,
    pub loading: bool,
    pub error: Option<String>,
    pub mf: Option<BOutcome>,
    pub cb: Option<BOutcome>,
    auto: bool,
}

impl ScreenBState {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel::<BMsg>();
        let sub = match std::env::var("RUSTQUANT_BS_SUB").ok().as_deref() {
            Some("1") | Some("cb") => 1,
            _ => 0,
        };
        Self {
            ctx,
            tx,
            rx,
            sub,
            loading: false,
            error: None,
            mf: None,
            cb: None,
            auto: false,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.loading
    }

    pub fn ready_for_shot(&self) -> bool {
        if self.loading {
            return false;
        }
        if self.error.is_some() {
            return true;
        }
        match self.sub {
            0 => self.mf.is_some(),
            _ => self.cb.is_some(),
        }
    }

    pub fn nav_badge(&self) -> Option<String> {
        let o = match self.sub {
            0 => self.mf.as_ref(),
            _ => self.cb.as_ref(),
        }?;
        Some(format!("{:.1}%", o.metrics.cagr * 100.0))
    }

    pub fn topbar_summary(&self) -> String {
        let o = match self.sub {
            0 => self.mf.as_ref(),
            _ => self.cb.as_ref(),
        };
        match o {
            Some(o) => format!(
                "{} · {} ~ {} · 年化 {} · 最大回撤 {}",
                o.subtitle,
                format_date(o.start),
                format_date(o.end),
                fmt_pct(o.metrics.cagr),
                fmt_pct_plain(o.metrics.max_drawdown)
            ),
            None => "多因子 B_all5 与可转债低价轮动 · 全市场历史回测".to_string(),
        }
    }

    pub fn ensure_loaded(&mut self, root: &str) {
        if !self.auto {
            self.auto = true;
            self.start(root, self.sub);
        }
    }

    pub fn start(&mut self, root: &str, kind: u8) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.error = None;
        let root = root.to_string();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = run_task(&root, kind);
            let _ = tx.send(BMsg::Done(kind, res));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BMsg::Done(kind, res) => {
                    self.loading = false;
                    match res {
                        Ok(o) => {
                            self.error = None;
                            if kind == 0 {
                                self.mf = Some(o);
                            } else {
                                self.cb = Some(o);
                            }
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, root: &str) {
        self.ensure_loaded(root);
        self.poll();

        let mut rerun = false;
        let mut switch_to: Option<u8> = None;
        let loading = self.loading;
        let sub = self.sub;
        let err = self.error.clone();
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "全市场历史回测");
                ui.label(
                    RichText::new("多因子 B_all5 七因子选股 · 可转债低价轮动")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary_button_sized(ui, "重新运行", !loading, 88.0, 28.0) {
                        rerun = true;
                    }
                    if sub_tab(ui, "可转债低价轮动", sub == 1) {
                        switch_to = Some(1);
                    }
                    if sub_tab(ui, "多因子 B_all5", sub == 0) {
                        switch_to = Some(0);
                    }
                });
            });
            if let Some(e) = &err {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("计算失败：{e}"))
                        .size(FS_SMALL)
                        .color(UP),
                );
            } else if loading {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(
                            "正在后台计算（首次需读取市值 / 筹码 / 财务 / 转债数据，约 10–40 秒）…",
                        )
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                });
            }
        });
        if let Some(k) = switch_to {
            if k != sub {
                self.sub = k;
                let missing = match k {
                    0 => self.mf.is_none(),
                    _ => self.cb.is_none(),
                };
                if missing {
                    self.start(root, k);
                }
            }
        }
        if rerun {
            self.start(root, self.sub);
        }

        let outcome = match self.sub {
            0 => self.mf.as_ref(),
            _ => self.cb.as_ref(),
        };
        let Some(o) = outcome else {
            ui.add_space(10.0);
            strip_frame().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(
                        "点击右上角「重新运行」开始计算；结果缓存在本页，切换子页签不会重复计算。",
                    )
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            return;
        };

        ui.add_space(10.0);

        // ---- 口径说明 ----
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                pill(ui, "历史回测 · 全样本", ACCENT);
                ui.label(
                    RichText::new(format!(
                        "{} · 区间 {} ~ {}",
                        o.subtitle,
                        format_date(o.start),
                        format_date(o.end)
                    ))
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(if o.kind == 0 {
                        "口径：① 每 20 个交易日调仓一次，调仓日收盘后计算 7 个因子的横截面秩，z=(rank−0.5)/0.2887，等权合成（缺失因子按有效因子数重新归一）；② 过滤主板、剔除 ST、上市 ≥120 个交易日、近 20 日日均成交额 ≥ 5000 万，取综合得分前 50 只等权持有；③ 次一交易日开盘按参考口径撮合：按目标权重比例成交（零股）、偏离目标 2% 才调仓、涨跌停价 ±0.05% 阈值不可成交、停牌不成交，佣金万三（最低 5 元/百万基数）+ 卖出印花税千一 + 过户费 + 5bp 滑点；④ 财务数据按公告日次一交易日生效（PIT，TTM 递推），不引入未来信息。"
                    } else {
                        "口径：① 每 20 个交易日调仓一次，调仓日按前一交易日收盘价升序取最便宜的 20 只可转债（价格上限 130 元、前一日有成交）；② 调仓日开盘先全部卖出、再等权买入新名单，开盘无价则不买；③ 单边费率 2bp + 5bp 滑点；④ 每日按最近有效收盘价估值。"
                    })
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            ui.add_space(4.0);
            ui.label(mono(
                format!(
                    "数据源 {} · 后台计算 {:.1}s · 区间 {} ~ {}",
                    o.source,
                    o.secs,
                    format_date(o.start),
                    format_date(o.end)
                ),
                FS_MICRO,
                FAINT,
            ));
        });
        ui.add_space(10.0);

        // ---- 总览 KPI ----
        let m = &o.metrics;
        let kpis: Vec<(String, String, egui::Color32, String)> = vec![
            (
                "年化收益".into(),
                fmt_pct(m.cagr),
                sign_color(m.cagr),
                format!("基准年化 {}", fmt_pct(o.bench_cagr)),
            ),
            (
                "夏普".into(),
                fmt_num(m.sharpe, 2),
                sign_color(m.sharpe),
                format!("Calmar {}", fmt_num(m.calmar, 2)),
            ),
            (
                "最大回撤".into(),
                fmt_pct_plain(m.max_drawdown),
                sign_color(m.max_drawdown),
                format!("年化波动 {}", fmt_pct_plain(m.ann_vol)),
            ),
            (
                "超额年化".into(),
                fmt_pct(o.excess_cagr),
                sign_color(o.excess_cagr),
                "相对沪深300".into(),
            ),
            (
                "成交笔数".into(),
                format!("{}", o.n_trades),
                TEXT,
                if o.kind == 0 {
                    format!("换手 {}x", fmt_num(m.turnover, 1))
                } else {
                    "每 20 个交易日调仓".into()
                },
            ),
            (
                "总费用".into(),
                fmt_money(o.fee_paid),
                TEXT,
                format!("初始资金 {}", fmt_money(1_000_000.0)),
            ),
        ];
        let total_cards = kpis.len() + 1;
        let avail = ui.available_width();
        let per_row: usize = if avail >= 820.0 {
            4
        } else if avail >= 540.0 {
            3
        } else {
            2
        };
        let gap = 10.0_f32;
        let card_w = ((avail - gap * (per_row - 1) as f32) / per_row as f32).max(96.0);
        let kpi_min_h = KPI_H - 22.0;
        let rows = (total_cards + per_row - 1) / per_row;
        let mut idx = 0usize;
        for _ in 0..rows {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for _ in 0..per_row {
                    if idx >= total_cards {
                        break;
                    }
                    ui.allocate_ui_with_layout(
                        Vec2::new(card_w, KPI_H),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            if idx == 0 {
                                kpi_card_lead(
                                    ui,
                                    "总收益",
                                    &fmt_pct(m.total_return),
                                    INK,
                                    &[
                                        format!("基准 沪深300 {}", fmt_pct(o.bench_total)),
                                        format!("超额 {}", fmt_pct(o.excess_total)),
                                    ],
                                    kpi_min_h,
                                );
                            } else {
                                let (label, value, color, sub_txt) = &kpis[idx - 1];
                                kpi_card_h(ui, label, value, *color, sub_txt, kpi_min_h);
                            }
                        },
                    );
                    idx += 1;
                }
            });
            ui.add_space(gap);
        }

        // ---- 净值曲线 ----
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "净值曲线（策略 vs 沪深300）");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("沪深300").size(FS_MICRO).color(BENCH));
                    let (r, p) = ui.allocate_painter(Vec2::new(10.0, 10.0), Sense::hover());
                    p.circle_filled(r.rect.center(), 3.5, BENCH);
                    ui.add_space(4.0);
                    ui.label(RichText::new("策略净值").size(FS_MICRO).color(CURVE));
                    let (r, p) = ui.allocate_painter(Vec2::new(10.0, 10.0), Sense::hover());
                    p.circle_filled(r.rect.center(), 3.5, CURVE);
                });
            });
            ui.add_space(6.0);
            if o.dates.len() >= 2 && o.dates.len() == o.nav.len() && o.dates.len() == o.bench.len()
            {
                charts::draw_nav(ui, &o.dates, &o.nav, &o.bench, 280.0);
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "{} ~ {} · 共 {} 个交易日 · 起点净值 1.00 · 沪深300 同期 {}",
                        format_date(o.start),
                        format_date(o.end),
                        o.dates.len(),
                        fmt_pct(o.bench_total)
                    ))
                    .size(FS_MICRO)
                    .color(FAINT),
                );
            } else {
                dashed_hint(ui, "暂无足够的净值数据，无法绘制曲线。");
            }
        });
        ui.add_space(10.0);

        // ---- 逐年度收益 ----
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "逐年度收益（策略 vs 沪深300）");
            ui.add_space(6.0);
            if o.yearly.is_empty() {
                dashed_hint(ui, "暂无年度数据。");
            } else {
                egui::Grid::new("b_yearly_grid")
                    .num_columns(4)
                    .striped(true)
                    .spacing([22.0, 5.0])
                    .show(ui, |ui| {
                        for h in ["年度", "策略收益", "沪深300", "超额"] {
                            ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                        }
                        ui.end_row();
                        for &(year, ret, bench_ret) in &o.yearly {
                            let excess = ret - bench_ret;
                            ui.label(mono(format!("{year}"), 12.0, TEXT));
                            ui.label(mono(fmt_pct(ret), 12.0, sign_color(ret)).strong());
                            ui.label(mono(fmt_pct(bench_ret), 12.0, sign_color(bench_ret)));
                            ui.label(mono(fmt_pct(excess), 12.0, sign_color(excess)).strong());
                            ui.end_row();
                        }
                    });
            }
        });
        ui.add_space(10.0);

        // ---- 期末持仓 ----
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "期末持仓（前 10 大）");
            ui.add_space(6.0);
            if o.positions.is_empty() {
                dashed_hint(ui, "期末无持仓。");
            } else {
                let mut ps: Vec<(String, f64, f64)> = o.positions.clone();
                ps.sort_by(|a, b| {
                    (b.1 * b.2)
                        .partial_cmp(&(a.1 * a.2))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let total: f64 = ps.iter().map(|p| p.1 * p.2).sum::<f64>().max(1e-9);
                egui::Grid::new("b_pos_grid")
                    .num_columns(5)
                    .striped(true)
                    .spacing([22.0, 5.0])
                    .show(ui, |ui| {
                        for h in ["代码", "数量", "最新价", "市值", "权重"] {
                            ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                        }
                        ui.end_row();
                        for (sym, qty, last) in ps.iter().take(10) {
                            let val = qty * last;
                            ui.label(mono(sym.clone(), 12.0, TEXT));
                            ui.label(mono(
                                if o.kind == 0 {
                                    format!("{:.0}", qty)
                                } else {
                                    format!("{:.1}", qty)
                                },
                                12.0,
                                MUTED,
                            ));
                            ui.label(mono(format!("{:.2}", last), 12.0, MUTED));
                            ui.label(mono(fmt_money(val), 12.0, TEXT));
                            ui.label(mono(fmt_pct_plain(val / total), 12.0, MUTED));
                            ui.end_row();
                        }
                    });
            }
        });
        ui.add_space(10.0);

        // ---- 复现命令 ----
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(if o.kind == 0 {
                    "命令行复现：rustquant multifactor --start 2011-01-04 --top 50 --rebalance 20 --min-amount 50000000 --min-list-days 120 --board main --exclude-st true --factors ep,cfp,bp,lowvol_250,turn20_low,chip_dev,size --out multifactor.json"
                } else {
                    "命令行复现：rustquant cb --start 2018-01-04 --top 20 --rebalance 20 --max-price 130 --out cb.json"
                })
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
    }
}

// ==================== 后台计算 ====================

fn run_task(root: &str, kind: u8) -> Result<BOutcome, String> {
    let t0 = Instant::now();
    let store = Store::new(root);
    let end = store
        .read_index_daily(DEFAULT_INDEX_CODE)
        .ok()
        .and_then(|v| v.last().map(|b| b.date))
        .ok_or_else(|| "无法读取基准指数日线，找不到最新交易日".to_string())?;

    if kind == 1 {
        let start = parse_date(CB_START).ok_or_else(|| "CB_START 日期非法".to_string())?;
        let cfg = CbConfig {
            start,
            end,
            top_n: CB_TOP_N,
            rebalance: CB_REBALANCE,
            min_price: 0.0,
            max_price: CB_MAX_PRICE,
            ..CbConfig::default()
        };
        let r = run_cb(&store, &cfg).map_err(|e| format!("可转债回测失败: {e:#}"))?;
        let cmp = compare_bench(&r.dates, &r.equity, &r.bench);
        // run_cb 的 fee_paid 是「净值占比」，这里折算成 100 万初始资金下的金额（与多因子页同口径显示）
        let fee_paid = r.fee_paid * 1_000_000.0;
        let mut positions: Vec<(String, f64, f64)> = r.final_positions.clone();
        positions.sort_by(|a, b| a.0.cmp(&b.0));
        return Ok(BOutcome {
            kind: 1,
            start,
            end: *r.dates.last().unwrap_or(&end),
            dates: r.dates,
            nav: r.equity,
            bench: r.bench,
            metrics: r.metrics,
            bench_total: cmp.bench_total,
            bench_cagr: cmp.bench_cagr,
            excess_total: cmp.excess_total,
            excess_cagr: cmp.excess_cagr,
            n_trades: r.trades,
            fee_paid,
            yearly: r.yearly,
            positions,
            subtitle: format!("可转债低价轮动 · top {CB_TOP_N} · 上限 {:.0} 元 · {CB_REBALANCE} 日调仓", CB_MAX_PRICE),
            secs: t0.elapsed().as_secs_f64(),
            source: "DuckDB / 快照".into(),
        });
    }

    // ---- 多因子 B_all5 ----
    let start = parse_date(MF_START).ok_or_else(|| "MF_START 日期非法".to_string())?;
    let index_codes = vec![DEFAULT_INDEX_CODE.to_string()];
    let load_start = start - 500;
    let (md, source): (MarketData, String) =
        match MarketData::load_snapshot_or_db(&store, load_start, end, &index_codes) {
            Ok(md) => (md, "快照/DuckDB 库".to_string()),
            Err(_) => {
                let (md, info) = MarketData::load_with_info(&store, load_start, end, &index_codes)
                    .map_err(|e| format!("载入行情失败: {e:#}"))?;
                let src = if info.source == "Parquet 直读" {
                    "Parquet 直读".to_string()
                } else {
                    info.source.to_string()
                };
                (md, src)
            }
        };
    let ext = load_ext(&md, &store, start, end, MF_REBALANCE)
        .map_err(|e| format!("加载扩展数据（市值 / 筹码 / 财务）失败: {e:#}"))?;
    let factors = parse_factors(DEFAULT_FACTORS).map_err(|e| format!("因子解析失败: {e:#}"))?;
    let mut sel = BAll5Selector::new(ext, factors);
    let cfg = BacktestConfig {
        start,
        end,
        initial_cash: 1_000_000.0,
        rebalance_days: MF_REBALANCE,
        select: SelectParams {
            top_k: MF_TOP_K,
            board: BoardFilter::parse("main"),
            min_amount: MF_MIN_AMOUNT,
            min_list_days: MF_MIN_LIST_DAYS,
            exclude_st: true,
        },
        fee: FeeConfig::default(),
        market_filter: None,
        exposure: None,
    };
    let res = run_with_selector_ref(&md, &mut sel, &cfg, None);
    if res.dates.len() < 2 {
        return Err("回测区间内交易日不足，无法计算".into());
    }
    let bench = align_index(&md, DEFAULT_INDEX_CODE, &res.dates);
    let cmp = compare_bench(&res.dates, &res.equity, &bench);
    let c0 = res.equity[0];
    let nav: Vec<f64> = res
        .equity
        .iter()
        .map(|v| if c0 > 0.0 { v / c0 } else { 1.0 })
        .collect();
    let sy = yearly_returns(&res.dates, &res.equity);
    let by = yearly_returns(&res.dates, &bench);
    let yearly: Vec<(i32, f64, f64)> = sy
        .iter()
        .map(|&(y, r)| {
            let br = by
                .iter()
                .find(|x| x.0 == y)
                .map(|x| x.1)
                .unwrap_or(f64::NAN);
            (y, r, br)
        })
        .collect();
    let positions: Vec<(String, f64, f64)> = res
        .final_positions
        .iter()
        .map(|(s, q, p)| (s.clone(), *q as f64, *p))
        .collect();
    let metrics = res.metrics;
    let n_trades = metrics.n_trades;
    let fee_paid = metrics.total_fees;
    Ok(BOutcome {
        kind: 0,
        start,
        end: *res.dates.last().unwrap_or(&end),
        dates: res.dates,
        nav,
        bench,
        metrics,
        bench_total: cmp.bench_total,
        bench_cagr: cmp.bench_cagr,
        excess_total: cmp.excess_total,
        excess_cagr: cmp.excess_cagr,
        n_trades,
        fee_paid,
        yearly,
        positions,
        subtitle: format!(
            "多因子 B_all5 · 7 因子等权 · top {MF_TOP_K} · {MF_REBALANCE} 日调仓"
        ),
        secs: t0.elapsed().as_secs_f64(),
        source,
    })
}

// ==================== 小工具 ====================

/// 虚线提示框（与 pages.rs 同款，本模块自用）。
fn dashed_hint(ui: &mut egui::Ui, text: &str) {
    let w = ui.available_width().max(80.0);
    let galley = ui
        .painter()
        .layout(text.to_owned(), FontId::proportional(FS_SMALL), MUTED, w - 20.0);
    let h = galley.size().y + 18.0;
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let p = ui.painter();
    let stroke = Stroke::new(1.0, BORDER_HI);
    let dash = 4.0_f32;
    let gap = 3.0_f32;
    let mut x = rect.left();
    while x < rect.right() {
        let x2 = (x + dash).min(rect.right());
        p.line_segment([Pos2::new(x, rect.top()), Pos2::new(x2, rect.top())], stroke);
        p.line_segment([Pos2::new(x, rect.bottom()), Pos2::new(x2, rect.bottom())], stroke);
        x += dash + gap;
    }
    let mut y = rect.top();
    while y < rect.bottom() {
        let y2 = (y + dash).min(rect.bottom());
        p.line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.left(), y2)], stroke);
        p.line_segment([Pos2::new(rect.right(), y), Pos2::new(rect.right(), y2)], stroke);
        y += dash + gap;
    }
    p.galley(Pos2::new(rect.left() + 10.0, rect.top() + 9.0), galley, MUTED);
}
