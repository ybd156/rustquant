//! 「虚拟资金池」页面（左导航 tab 10）：池列表、新建/编辑表单、选中池详情
//! （净值曲线 vs 沪深300、当前持仓与浮盈、委托/成交流水、参数、执行记录）、
//! 一键「立即执行今日调仓」（后台线程）与自动模式开关。

use std::collections::HashMap;

use eframe::egui;
use egui::{Align, Color32, Layout, RichText, Vec2};
use qcore::{parse_date, Date};
use qpaper::daily::AutoStatus;
use qpaper::{
    status_display, strategy_display, PoolConfig, PoolDetail, PoolSummary, STATUS_ARCHIVED,
    STATUS_RUNNING, STRATEGY_CHOICES,
};

use crate::charts;
use crate::pages::busy_view;
use crate::params::Job;
use crate::theme::*;

// ==================== 后台任务与结果 ====================

/// 资金池管理操作（在后台线程里对 DuckDB 账本执行）。
#[derive(Clone, Debug)]
pub enum PaperOp {
    Create(PoolConfig),
    Edit { pool_id: String, cfg: PoolConfig },
    Start,
    Stop,
    Archive,
    Restore,
    Reset,
    Delete,
}

/// 后台任务：刷新 / 执行 / 自动检查 / 管理操作。
#[derive(Clone, Debug)]
pub enum PaperJob {
    /// 只读刷新：池列表 + 指定池详情（`pool_id` 为空或不存在时选第一个池）。
    Refresh { pool_id: String },
    /// 执行：`pool_ids=None` = 全部运行中池；`Some(ids)` = 指定池。执行后返回 `pool_id` 的详情。
    Run {
        pool_ids: Option<Vec<String>>,
        pool_id: String,
    },
    /// 自动模式：仅当运行中的池落后于最新交易日时执行（`trigger` 记录启动/数据同步）。
    Auto { pool_id: String, trigger: &'static str },
    /// 每日自动任务（手动触发，忽略自动开关）：数据更新检查 → 推进待执行池 → 三策略每日候选 → 运行记录。
    Daily { pool_id: String },
    /// 设置自动模式开关（写入账本库 paper_auto_state，并同步 `.cache/paper.auto`）。
    SetAuto { on: bool, pool_id: String },
    /// 管理操作：create / edit / start / stop / archive / restore / reset / delete。
    Op { op: PaperOp, pool_id: String },
}

/// 一次后台任务的结果（回传界面线程）。
#[derive(Clone, Debug, Default)]
pub struct PaperOutcome {
    pub summaries: Vec<PoolSummary>,
    pub detail: Option<PoolDetail>,
    pub selected: String,
    pub db_path: String,
    pub message: String,
    pub logs: Vec<String>,
    pub data_source: String,
    pub secs: f64,
    pub load_secs: f64,
    pub latest_data_date: String,
    /// 本次是否推进了交易日（有池 `days_processed > 0`）。
    pub ran: bool,
    /// 账本库中的自动模式开关（`paper_auto_state.enabled`）。
    pub auto: Option<bool>,
    /// 每日自动任务状态（上次运行、运行记录、最新候选名单）。
    pub daily: Option<AutoStatus>,
}

// ==================== 页面状态 ====================

pub struct PaperState {
    pub loaded: bool,
    pub busy: bool,
    pub summaries: Vec<PoolSummary>,
    pub detail: Option<PoolDetail>,
    pub selected: String,
    pub db_path: String,
    pub message: String,
    pub logs: Vec<String>,
    pub data_source: String,
    pub secs: f64,
    pub load_secs: f64,
    pub latest_data_date: String,
    /// 自动模式开关（持久化在 `.cache/paper.auto`）。
    pub auto: bool,
    /// 每日自动任务状态（最近一次刷新时从账本库读取）。
    pub daily: Option<AutoStatus>,
    /// 数据同步完成后待触发的自动检查。
    pub auto_pending: bool,
    pub show_form: bool,
    pub editing: bool,
    pub editing_id: String,
    pub f_name: String,
    pub f_strategy: usize,
    pub f_lookback: String,
    pub f_top: String,
    pub f_rebalance: String,
    pub f_capital: String,
    pub f_start: String,
    pub f_market_filter: String,
    pub f_board: usize,
    /// Regime 降仓叠加层：0=关闭（默认） 1=hmm3_p50_zero（>0.5 空仓） 2=hmm3_p50_half（>0.5 半仓）。
    pub f_regime_overlay: usize,
    pub f_min_amount: String,
    pub f_min_list_days: String,
    pub f_exclude_st: bool,
    pub f_universe: String,
    pub f_commission: String,
    pub f_commission_min: String,
    pub f_stamp: String,
    pub f_transfer: String,
    pub f_slippage: String,
    pub form_error: Option<String>,
    pub detail_tab: usize,
    pub confirm_reset: Option<String>,
    pub confirm_delete: Option<String>,
}

impl Default for PaperState {
    fn default() -> Self {
        Self {
            loaded: false,
            busy: false,
            summaries: Vec::new(),
            detail: None,
            selected: String::new(),
            db_path: String::new(),
            message: String::new(),
            logs: Vec::new(),
            data_source: String::new(),
            secs: 0.0,
            load_secs: 0.0,
            latest_data_date: String::new(),
            auto: false,
            daily: None,
            auto_pending: false,
            show_form: false,
            editing: false,
            editing_id: String::new(),
            f_name: String::new(),
            f_strategy: 0,
            f_lookback: "250".into(),
            f_top: "10".into(),
            f_rebalance: "10".into(),
            f_capital: "1000000".into(),
            f_start: String::new(),
            f_market_filter: String::new(),
            f_board: 0,
            f_regime_overlay: 0,
            f_min_amount: "5000".into(),
            f_min_list_days: "120".into(),
            f_exclude_st: true,
            f_universe: String::new(),
            f_commission: "3".into(),
            f_commission_min: "5".into(),
            f_stamp: "0.5".into(),
            f_transfer: "0.1".into(),
            f_slippage: "5".into(),
            form_error: None,
            detail_tab: 0,
            confirm_reset: None,
            confirm_delete: None,
        }
    }
}

impl PaperState {
    pub fn new() -> Self {
        let mut s = Self::default();
        let mut cfg = PoolConfig::default();
        cfg.start_date = qpaper::default_start_date();
        s.form_from_config(&cfg);
        s
    }

    /// 把资金池参数填入表单（用户友好单位：佣金万分之、印花税千分之、成交额万元）。
    pub fn form_from_config(&mut self, c: &PoolConfig) {
        self.f_name = c.name.clone();
        self.f_strategy = STRATEGY_CHOICES
            .iter()
            .position(|(k, _)| *k == c.strategy)
            .unwrap_or(0);
        self.f_lookback = c.lookback.to_string();
        self.f_top = c.top.to_string();
        self.f_rebalance = c.rebalance.to_string();
        self.f_capital = fmt_plain(c.initial_capital);
        self.f_start = c.start_date.clone();
        self.f_market_filter = c.market_filter.clone();
        self.f_board = if c.board == "all" { 1 } else { 0 };
        self.f_regime_overlay = match c.regime_overlay.as_str() {
            "hmm3_p50_zero" => 1,
            "hmm3_p50_half" => 2,
            _ => 0,
        };
        self.f_min_amount = fmt_plain(c.min_amount / 10000.0);
        self.f_min_list_days = c.min_list_days.to_string();
        self.f_exclude_st = c.exclude_st;
        self.f_universe = c.universe_codes.join(",");
        self.f_commission = fmt_plain(c.commission_rate * 10000.0);
        self.f_commission_min = fmt_plain(c.commission_min);
        self.f_stamp = fmt_plain(c.stamp_duty_rate * 1000.0);
        self.f_transfer = fmt_plain(c.transfer_fee_rate * 10000.0);
        self.f_slippage = fmt_plain(c.slippage_bps);
        self.form_error = None;
    }

    /// 选择「ETF 三资产 40/30/30」策略时套用模板：万 3 佣金 / 最低 5 元 / 免印花税 / 免过户费 / 滑点 5bp、
    /// 250 交易日再平衡、Top3、无择时；名称留空（或仍是默认名）时填默认名，起始日期与资金保持用户输入。
    pub fn apply_etf3_template(&mut self) {
        let t = qpaper::etf3_template(1000.0, "");
        if self.f_name.trim().is_empty()
            || self.f_name == "虚拟资金池"
            || self.f_name == "未命名资金池"
        {
            self.f_name = t.name.clone();
        }
        self.f_lookback = t.lookback.to_string();
        self.f_top = t.top.to_string();
        self.f_rebalance = t.rebalance.to_string();
        self.f_market_filter.clear();
        self.f_board = 1;
        self.f_regime_overlay = 0;
        self.f_min_amount = "0".into();
        self.f_min_list_days = "0".into();
        self.f_exclude_st = false;
        self.f_universe.clear();
        self.f_commission = fmt_plain(t.commission_rate * 10000.0);
        self.f_commission_min = fmt_plain(t.commission_min);
        self.f_stamp = fmt_plain(t.stamp_duty_rate * 1000.0);
        self.f_transfer = fmt_plain(t.transfer_fee_rate * 10000.0);
        self.f_slippage = fmt_plain(t.slippage_bps);
    }

    /// 表单 → 池参数（校验失败返回第一条错误）。
    pub fn config_from_form(&self) -> Result<PoolConfig, String> {
        let strategy = STRATEGY_CHOICES
            .get(self.f_strategy)
            .map(|(k, _)| k.to_string())
            .unwrap_or_else(|| "lowvol".into());
        let lookback = parse_u(&self.f_lookback, "回看窗口")?;
        let top = parse_u(&self.f_top, "持仓数 Top N")?;
        let rebalance = parse_u(&self.f_rebalance, "调仓周期")?;
        let capital = parse_f(&self.f_capital, "初始资金")?;
        let min_amount_wan = parse_f(&self.f_min_amount, "日均成交额下限")?;
        let min_list_days = parse_i(&self.f_min_list_days, "上市天数下限")?;
        let commission_wan = parse_f(&self.f_commission, "佣金")?;
        let commission_min = parse_f(&self.f_commission_min, "最低佣金")?;
        let stamp_qian = parse_f(&self.f_stamp, "印花税")?;
        let transfer_wan = parse_f(&self.f_transfer, "过户费")?;
        let slippage_bps = parse_f(&self.f_slippage, "滑点")?;
        let universe: Vec<String> = self
            .f_universe
            .split(|c: char| {
                c == ','
                    || c == '，'
                    || c == ';'
                    || c == '；'
                    || c == '、'
                    || c.is_whitespace()
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let name = self.f_name.trim();
        let cfg = PoolConfig {
            name: if name.is_empty() {
                "未命名资金池".into()
            } else {
                name.to_string()
            },
            strategy,
            lookback,
            top,
            rebalance,
            market_filter: self.f_market_filter.trim().to_string(),
            board: if self.f_board == 1 { "all".into() } else { "main".into() },
            regime_overlay: match self.f_regime_overlay {
                1 => "hmm3_p50_zero".into(),
                2 => "hmm3_p50_half".into(),
                _ => String::new(),
            },
            min_amount: min_amount_wan * 10000.0,
            min_list_days,
            exclude_st: self.f_exclude_st,
            universe_codes: universe,
            commission_rate: commission_wan / 10000.0,
            commission_min,
            stamp_duty_rate: stamp_qian / 1000.0,
            transfer_fee_rate: transfer_wan / 10000.0,
            slippage_bps,
            initial_capital: capital,
            start_date: self.f_start.trim().to_string(),
        };
        let cfg = cfg.normalized();
        cfg.validate().map_err(|e| format!("参数校验失败：{e}"))?;
        Ok(cfg)
    }
}

// ==================== 自动模式开关持久化 ====================

fn auto_flag_path() -> std::path::PathBuf {
    qpaper::default_db_path().with_extension("auto")
}

/// 读取自动模式开关：以账本库 `paper_auto_state.enabled` 为准（默认开），读不到库时回退 `.cache/paper.auto` 文件。
pub fn load_auto_flag() -> bool {
    if let Ok(store) = qpaper::PaperStore::open_default() {
        if let Ok(st) = store.auto_state() {
            return st.enabled;
        }
    }
    std::fs::read_to_string(auto_flag_path())
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// 写入自动模式开关（`.cache/paper.auto`，与账本同目录）。
pub fn save_auto_flag(on: bool) {
    let p = auto_flag_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, if on { "1\n" } else { "0\n" });
}

// ==================== 小工具 ====================

fn fmt_signed_money(v: f64) -> String {
    if !v.is_finite() {
        return "-".into();
    }
    format!("{}{}", if v >= 0.0 { "+" } else { "-" }, fmt_money(v.abs()))
}

/// 数值 → 表单文本（去掉多余的尾零）。
fn fmt_plain(v: f64) -> String {
    if !v.is_finite() {
        return String::new();
    }
    let s = format!("{:.6}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".into()
    } else {
        s.to_string()
    }
}

fn parse_f(s: &str, label: &str) -> Result<f64, String> {
    let t = s
        .trim()
        .replace(',', "")
        .replace('，', "")
        .replace('_', "")
        .replace(' ', "");
    if t.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    t.parse::<f64>()
        .map_err(|_| format!("{label}格式不正确：{}", s.trim()))
}

fn parse_u(s: &str, label: &str) -> Result<usize, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    t.parse::<usize>()
        .map_err(|_| format!("{label}需为非负整数：{}", t))
}

fn parse_i(s: &str, label: &str) -> Result<i32, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    t.parse::<i32>()
        .map_err(|_| format!("{label}需为整数：{}", t))
}

fn status_color(s: &str) -> Color32 {
    match s {
        STATUS_RUNNING => ACCENT,
        "stopped" => MUTED,
        _ => FAINT,
    }
}

fn th(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(FS_MICRO).color(FAINT));
}

fn form_field(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new(label).size(FS_MICRO).color(FAINT));
        add(ui);
    });
}

fn text_input(ui: &mut egui::Ui, s: &mut String, width: f32, hint: &str) {
    ui.add(
        egui::TextEdit::singleline(s)
            .desired_width(width)
            .margin(egui::Margin::symmetric(8, 6))
            .hint_text(hint),
    );
}

// ==================== App 启动/收尾方法 ====================

impl crate::App {
    pub fn start_paper_refresh(&mut self) {
        if self.paper.busy {
            return;
        }
        self.paper.busy = true;
        self.error = None;
        self.status = "正在读取虚拟资金池账本…".into();
        self.log(0, "虚拟资金池 · 读取账本与池列表");
        if self
            .job_tx
            .send(Job::Paper(PaperJob::Refresh {
                pool_id: self.paper.selected.clone(),
            }))
            .is_err()
        {
            self.paper.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    pub fn start_paper_select(&mut self, pool_id: String) {
        if self.paper.busy {
            return;
        }
        self.paper.busy = true;
        self.error = None;
        self.status = format!("正在读取资金池 {pool_id} …");
        if self
            .job_tx
            .send(Job::Paper(PaperJob::Refresh {
                pool_id: pool_id.clone(),
            }))
            .is_err()
        {
            self.paper.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    pub fn start_paper_run(&mut self, pool_ids: Option<Vec<String>>) {
        if self.paper.busy {
            return;
        }
        self.paper.busy = true;
        self.error = None;
        self.status = "正在执行虚拟调仓（收盘选股 → 次日开盘撮合 → 更新净值）…".into();
        self.log(0, "虚拟资金池 · 立即执行今日调仓");
        if self
            .job_tx
            .send(Job::Paper(PaperJob::Run {
                pool_ids,
                pool_id: self.paper.selected.clone(),
            }))
            .is_err()
        {
            self.paper.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    pub fn start_paper_auto(&mut self, trigger: &'static str) {
        if self.paper.busy {
            return;
        }
        self.paper.busy = true;
        self.error = None;
        self.status = "自动模式 · 检查数据更新、筛选每日候选并执行虚拟调仓…".into();
        self.log(0, "虚拟资金池 · 自动模式检查");
        if self
            .job_tx
            .send(Job::Paper(PaperJob::Auto {
                pool_id: self.paper.selected.clone(),
                trigger,
            }))
            .is_err()
        {
            self.paper.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    /// 手动触发每日自动任务（忽略自动开关）：数据检查 → 推进待执行池 → 三策略候选名单 → 运行记录。
    pub fn start_paper_daily(&mut self) {
        if self.paper.busy {
            return;
        }
        self.paper.busy = true;
        self.error = None;
        self.status = "每日自动任务 · 检查数据更新、筛选候选并执行虚拟调仓…".into();
        self.log(0, "虚拟资金池 · 立即执行每日自动任务");
        if self
            .job_tx
            .send(Job::Paper(PaperJob::Daily {
                pool_id: self.paper.selected.clone(),
            }))
            .is_err()
        {
            self.paper.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    /// 切换自动模式开关（后台写入账本库 `paper_auto_state`，同时同步 `.cache/paper.auto`）。
    pub fn start_paper_set_auto(&mut self, on: bool) {
        self.error = None;
        self.log(
            0,
            if on {
                "虚拟资金池 · 开启自动模式（应用启动/数据同步后自动检查并执行每日任务）"
            } else {
                "虚拟资金池 · 关闭自动模式"
            },
        );
        if self
            .job_tx
            .send(Job::Paper(PaperJob::SetAuto {
                on,
                pool_id: self.paper.selected.clone(),
            }))
            .is_err()
        {
            self.error = Some("后台线程已退出".into());
        }
    }

    pub fn start_paper_op(&mut self, op: PaperOp, pool_id: String) {
        if self.paper.busy {
            return;
        }
        self.paper.busy = true;
        self.error = None;
        self.status = "正在更新虚拟资金池…".into();
        if self
            .job_tx
            .send(Job::Paper(PaperJob::Op { op, pool_id }))
            .is_err()
        {
            self.paper.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    /// 后台任务返回：更新页面状态、日志与底栏状态（写明数据源与耗时）。
    pub fn apply_paper_outcome(
        &mut self,
        ctx: &egui::Context,
        res: Result<PaperOutcome, String>,
    ) {
        self.paper.busy = false;
        match res {
            Ok(o) => {
                self.paper.loaded = true;
                self.paper.summaries = o.summaries;
                self.paper.detail = o.detail;
                self.paper.selected = o.selected;
                self.paper.db_path = o.db_path;
                self.paper.message = o.message.clone();
                self.paper.logs = o.logs.clone();
                self.paper.data_source = o.data_source.clone();
                self.paper.secs = o.secs;
                self.paper.load_secs = o.load_secs;
                self.paper.latest_data_date = o.latest_data_date.clone();
                if let Some(on) = o.auto {
                    self.paper.auto = on;
                }
                if let Some(d) = o.daily {
                    self.paper.daily = Some(d);
                }
                for l in &o.logs {
                    self.log(0, format!("虚拟资金池 · {l}"));
                }
                self.error = None;
                let mut st = if o.message.is_empty() {
                    "虚拟资金池已刷新".to_string()
                } else {
                    o.message.clone()
                };
                if !o.data_source.is_empty() {
                    st.push_str(&format!(" · 数据源 {}", o.data_source));
                }
                if o.secs > 0.0 {
                    st.push_str(&format!(" · 耗时 {:.2}s", o.secs));
                }
                self.status = st;
            }
            Err(e) => {
                if !self.note_lock_conflict(ctx, "虚拟资金池", &e) {
                    self.log(2, format!("虚拟资金池失败: {e}"));
                    self.error = Some(e);
                    self.status = "虚拟资金池操作失败".into();
                }
            }
        }
    }

    // ==================== 页面 ====================

    pub fn paper_view(&mut self, ui: &mut egui::Ui) {
        // 首次进入：懒加载账本
        if !self.paper.loaded && !self.paper.busy {
            self.start_paper_refresh();
        }
        if self.paper.busy && !self.paper.loaded {
            busy_view(
                ui,
                "正在读取虚拟资金池账本…",
                "从 .cache/paper.duckdb 读取资金池、持仓、净值与委托/成交流水",
            );
            return;
        }

        let mut op: Option<(PaperOp, String)> = None;
        let mut run_req: Option<Option<Vec<String>>> = None;
        let mut refresh = false;
        let mut select: Option<String> = None;
        let mut new_form = false;
        let mut auto_new: Option<bool> = None;
        let mut daily_run = false;
        let mut do_save = false;
        let mut cancel_form = false;

        // ---------- 顶部：说明 + 全局操作 + 自动模式 ----------
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    serif(
                        "虚拟资金池：每个策略一份独立资金，数据更新后自动虚拟交易",
                        FS_H2 + 2.0,
                        TEXT,
                    )
                    .strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary_button_sized(ui, "＋ 新建资金池", true, 116.0, 30.0) {
                        new_form = true;
                    }
                    ui.add_space(6.0);
                    if ghost_button(ui, "刷新") {
                        refresh = true;
                    }
                    ui.add_space(6.0);
                    if ghost_button(ui, "执行全部运行中池") {
                        run_req = Some(None);
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let on = self.paper.auto;
                let label = if on {
                    "自动模式：开（应用启动/数据同步后自动筛选并调仓）"
                } else {
                    "自动模式：关（点击开启）"
                };
                if chip_button(ui, label, on) {
                    auto_new = Some(!on);
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "口径：调仓日收盘按当时可得数据选股 → 次日开盘撮合（涨停不买、跌停不卖、停牌不成交）；T+1、100 股整数倍；佣金/最低佣金/印花税/过户费/滑点按池参数；账本只追加，同一交易日只执行一次。",
                    )
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if self.paper.busy {
                    ui.spinner();
                    ui.label(RichText::new("后台执行中…").size(FS_SMALL).color(ACCENT));
                }
                if !self.paper.message.is_empty() {
                    ui.label(RichText::new(&self.paper.message).size(FS_SMALL).color(TEXT));
                }
                if !self.paper.data_source.is_empty() {
                    pill_info(ui, "数据源", &self.paper.data_source);
                }
                if !self.paper.latest_data_date.is_empty() {
                    pill_info(ui, "行情最新日", &self.paper.latest_data_date);
                }
                if self.paper.secs > 0.0 {
                    pill_info(ui, "耗时", &format!("{:.2}s", self.paper.secs));
                }
                if !self.paper.db_path.is_empty() {
                    pill_info(ui, "账本", &self.paper.db_path);
                }
            });
        });
        ui.add_space(10.0);

        // ---------- 每日自动任务（t27）：上次运行 / 结果 / 错误 / 最新候选名单 ----------
        {
            let d = self.paper.daily.clone();
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "每日自动任务");
                    ui.label(
                        RichText::new("数据版本推进到新交易日时自动检查：筛选每日候选 → 推进待执行池 → 写运行记录（同一交易日幂等）")
                            .size(FS_MICRO)
                            .color(FAINT),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if primary_button_sized(ui, "立即执行每日自动任务", true, 150.0, 28.0) {
                            daily_run = true;
                        }
                    });
                });
                ui.add_space(6.0);
                let Some(d) = d else {
                    ui.label(RichText::new("正在读取每日自动任务状态…").size(FS_SMALL).color(MUTED));
                    return;
                };
                ui.horizontal_wrapped(|ui| {
                    pill_info(ui, "自动模式", if d.state.enabled { "开" } else { "关" });
                    pill_info(
                        ui,
                        "最新数据日",
                        if d.latest_data_date.is_empty() { "-" } else { d.latest_data_date.as_str() },
                    );
                    pill_info(ui, "待执行池", &d.pending_pools.len().to_string());
                    pill_info(
                        ui,
                        "最新候选日",
                        if d.candidate_date.is_empty() { "-" } else { d.candidate_date.as_str() },
                    );
                    pill_info(ui, "候选", &format!("{} 只", d.candidates.len()));
                });
                ui.add_space(4.0);
                match &d.last_run {
                    Some(r) => {
                        let color = match r.status.as_str() {
                            "ok" => DOWN,
                            "error" => UP,
                            "partial" => UP,
                            _ => MUTED,
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("上次运行：").size(FS_SMALL).color(MUTED));
                            ui.label(mono(&r.finished_at, FS_SMALL, TEXT));
                            ui.label(
                                RichText::new(format!(
                                    "触发 {} · 状态 {} · 池 {}/{} 执行 · 候选 {} 只 · 耗时 {:.2}s",
                                    trigger_cn(&r.trigger),
                                    r.status,
                                    r.pools_run,
                                    r.pools_total,
                                    r.n_candidates,
                                    r.secs
                                ))
                                .size(FS_SMALL)
                                .color(color),
                            );
                        });
                        if !r.message.is_empty() {
                            ui.label(RichText::new(&r.message).size(FS_SMALL).color(if r.status == "error" { UP } else { TEXT }));
                        }
                    }
                    None => {
                        ui.label(
                            RichText::new("尚未运行过每日自动任务：点击右上角「立即执行每日自动任务」，或开启自动模式后重启应用/同步数据。")
                                .size(FS_SMALL)
                                .color(MUTED),
                        );
                    }
                }
                if !d.pending_pools.is_empty() {
                    let text = d
                        .pending_pools
                        .iter()
                        .take(8)
                        .map(|p| format!("[{}] {}（{}，上次 {}）", p.pool_id, p.name, p.strategy, if p.last_date.is_empty() { "-" } else { p.last_date.as_str() }))
                        .collect::<Vec<_>>()
                        .join("；");
                    ui.label(RichText::new(format!("待执行池：{text}")).size(FS_MICRO).color(MUTED));
                }
                ui.add_space(6.0);
                ui.label(RichText::new("最新每日候选名单（策略级，按综合分/低价排序）").size(FS_SMALL).color(TEXT).strong());
                for (key, label) in [
                    ("wf_current", "滚动验证·当前参数"),
                    ("b_all5", "B_all5 多因子"),
                    ("cb_low", "可转债低价"),
                ] {
                    let rows: Vec<&qpaper::CandidateRow> =
                        d.candidates.iter().filter(|c| c.strategy == key && c.pool_id.is_empty()).collect();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("{label}（{} 只）：", rows.len())).size(FS_MICRO).color(MUTED));
                        if rows.is_empty() {
                            ui.label(RichText::new("暂无（数据不足或该策略未产生候选）").size(FS_MICRO).color(FAINT));
                        } else {
                            let text = rows
                                .iter()
                                .take(12)
                                .map(|c| format!("{} {:.4}", c.symbol, c.score))
                                .collect::<Vec<_>>()
                                .join(" · ");
                            ui.label(mono(&text, FS_MICRO, TEXT));
                            if rows.len() > 12 {
                                ui.label(RichText::new(format!("… 共 {} 只", rows.len())).size(FS_MICRO).color(FAINT));
                            }
                        }
                    });
                }
                let pool_cands = d.candidates.iter().filter(|c| !c.pool_id.is_empty()).count();
                if pool_cands > 0 {
                    ui.label(
                        RichText::new(format!("池级候选：{pool_cands} 条（来自各运行池本次预测名单，已写入 paper_candidates）"))
                            .size(FS_MICRO)
                            .color(MUTED),
                    );
                }
                if !d.runs.is_empty() {
                    ui.add_space(6.0);
                    egui::Grid::new("paper_auto_runs_grid")
                        .num_columns(7)
                        .spacing([10.0, 5.0])
                        .striped(true)
                        .show(ui, |ui| {
                            for h in ["完成时间", "触发", "状态", "数据日", "池(执行/总)", "候选", "说明"] {
                                th(ui, h);
                            }
                            ui.end_row();
                            for r in d.runs.iter().take(6) {
                                ui.label(mono(&r.finished_at, FS_MICRO, MUTED));
                                ui.label(RichText::new(trigger_cn(&r.trigger)).size(FS_MICRO).color(MUTED));
                                let color = match r.status.as_str() {
                                    "ok" => DOWN,
                                    "error" | "partial" => UP,
                                    _ => MUTED,
                                };
                                ui.label(RichText::new(&r.status).size(FS_MICRO).color(color));
                                ui.label(mono(if r.data_date.is_empty() { "-" } else { r.data_date.as_str() }, FS_MICRO, MUTED));
                                ui.label(mono(format!("{}/{}", r.pools_run, r.pools_total), FS_MICRO, MUTED));
                                ui.label(mono(format!("{}", r.n_candidates), FS_MICRO, MUTED));
                                ui.label(RichText::new(&r.message).size(FS_MICRO).color(MUTED));
                                ui.end_row();
                            }
                        });
                }
            });
            ui.add_space(10.0);
        }

        // ---------- 确认条（重置 / 删除） ----------
        if let Some(cid) = self.paper.confirm_reset.clone() {
            soft_card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "确认重置 {cid}？将清空该池全部账本（预测/委托/成交/持仓/净值/执行记录），现金恢复初始资金，不可恢复。"
                        ))
                        .size(FS_SMALL)
                        .color(UP),
                    );
                    if primary_button_sized(ui, "确认重置", true, 84.0, 26.0) {
                        op = Some((PaperOp::Reset, cid.clone()));
                    }
                    if ghost_button(ui, "取消") {
                        self.paper.confirm_reset = None;
                    }
                });
            });
            ui.add_space(8.0);
        }
        if let Some(cid) = self.paper.confirm_delete.clone() {
            soft_card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "确认删除 {cid}？仅当该池尚无任何账本记录时允许删除；已有历史请改用「归档」（保留历史）。"
                        ))
                        .size(FS_SMALL)
                        .color(UP),
                    );
                    if primary_button_sized(ui, "确认删除", true, 84.0, 26.0) {
                        op = Some((PaperOp::Delete, cid.clone()));
                    }
                    if ghost_button(ui, "取消") {
                        self.paper.confirm_delete = None;
                    }
                });
            });
            ui.add_space(8.0);
        }

        // ---------- 新建 / 编辑表单 ----------
        if self.paper.show_form {
            let editing = self.paper.editing;
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, if editing { "编辑资金池参数" } else { "新建资金池" });
                    ui.label(
                        RichText::new(if editing {
                            "起始日期与初始资金在已有历史后由后台锁定（其余参数可改）"
                        } else {
                            "每个池独立资金、独立参数、独立账本；起始日期只处理该日及之后的交易日"
                        })
                        .size(FS_MICRO)
                        .color(FAINT),
                    );
                });
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
                    form_field(ui, "名称", |ui| {
                        text_input(ui, &mut self.paper.f_name, 170.0, "如 低波 Top10 · 10万");
                    });
                    form_field(ui, "策略", |ui| {
                        let cur = STRATEGY_CHOICES
                            .get(self.paper.f_strategy)
                            .map(|(_, d)| *d)
                            .unwrap_or("低波动");
                        egui::ComboBox::from_id_salt("paper_f_strategy")
                            .width(96.0)
                            .selected_text(cur)
                            .show_ui(ui, |ui| {
                                for (i, (k, d)) in STRATEGY_CHOICES.iter().enumerate() {
                                    if ui.selectable_value(&mut self.paper.f_strategy, i, *d).clicked()
                                        && *k == "etf3"
                                    {
                                        self.paper.apply_etf3_template();
                                    }
                                }
                            });
                    });
                    form_field(ui, "初始资金(元)", |ui| {
                        text_input(ui, &mut self.paper.f_capital, 120.0, "任意正数，如 100000");
                    });
                    form_field(ui, "起始日期", |ui| {
                        text_input(ui, &mut self.paper.f_start, 100.0, "YYYY-MM-DD");
                    });
                    form_field(ui, "回看窗口(日)", |ui| {
                        text_input(ui, &mut self.paper.f_lookback, 52.0, "2~500");
                    });
                    form_field(ui, "持仓数 Top N", |ui| {
                        text_input(ui, &mut self.paper.f_top, 46.0, "1~100");
                    });
                    form_field(ui, "调仓周期(交易日)", |ui| {
                        text_input(ui, &mut self.paper.f_rebalance, 46.0, "1~60");
                    });
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
                    form_field(ui, "指数择时（代码:窗口，空=不择时）", |ui| {
                        text_input(ui, &mut self.paper.f_market_filter, 130.0, "如 000300.SH:20");
                    });
                    form_field(ui, "板块", |ui| {
                        let cur = if self.paper.f_board == 1 { "全部A股" } else { "主板" };
                        egui::ComboBox::from_id_salt("paper_f_board")
                            .width(88.0)
                            .selected_text(cur)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.paper.f_board, 0, "主板");
                                ui.selectable_value(&mut self.paper.f_board, 1, "全部A股");
                            });
                    });
                    form_field(ui, "Regime 降仓叠加层", |ui| {
                        let cur = match self.paper.f_regime_overlay {
                            1 => "高波概率>0.5 → 空仓",
                            2 => "高波概率>0.5 → 半仓",
                            _ => "关闭（默认）",
                        };
                        egui::ComboBox::from_id_salt("paper_f_regime_overlay")
                            .width(150.0)
                            .selected_text(cur)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.paper.f_regime_overlay,
                                    0,
                                    "关闭（默认）",
                                );
                                ui.selectable_value(
                                    &mut self.paper.f_regime_overlay,
                                    1,
                                    "高波概率>0.5 → 空仓",
                                );
                                ui.selectable_value(
                                    &mut self.paper.f_regime_overlay,
                                    2,
                                    "高波概率>0.5 → 半仓",
                                );
                            });
                    });
                    form_field(ui, "日均成交额下限(万元)", |ui| {
                        text_input(ui, &mut self.paper.f_min_amount, 66.0, "万元");
                    });
                    form_field(ui, "上市天数下限", |ui| {
                        text_input(ui, &mut self.paper.f_min_list_days, 52.0, "日");
                    });
                    form_field(ui, "ST", |ui| {
                        ui.add_space(4.0);
                        ui.checkbox(
                            &mut self.paper.f_exclude_st,
                            RichText::new("剔除 ST").size(FS_SMALL),
                        );
                    });
                    form_field(ui, "股票池（逗号/空格分隔，空=按板块全市场）", |ui| {
                        text_input(ui, &mut self.paper.f_universe, 240.0, "如 600000.SH,000001.SZ");
                    });
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
                    form_field(ui, "佣金(万分之)", |ui| {
                        text_input(ui, &mut self.paper.f_commission, 56.0, "万三=3");
                    });
                    form_field(ui, "最低佣金(元)", |ui| {
                        text_input(ui, &mut self.paper.f_commission_min, 52.0, "元");
                    });
                    form_field(ui, "印花税(千分之，卖出)", |ui| {
                        text_input(ui, &mut self.paper.f_stamp, 56.0, "千0.5=0.5");
                    });
                    form_field(ui, "过户费(万分之)", |ui| {
                        text_input(ui, &mut self.paper.f_transfer, 52.0, "万0.1=0.1");
                    });
                    form_field(ui, "滑点(基点)", |ui| {
                        text_input(ui, &mut self.paper.f_slippage, 52.0, "bp");
                    });
                });
                ui.add_space(8.0);
                if let Some(e) = &self.paper.form_error {
                    ui.label(RichText::new(e).size(FS_SMALL).color(UP));
                    ui.add_space(4.0);
                }
                ui.horizontal(|ui| {
                    let label = if editing { "保存修改" } else { "创建资金池" };
                    if primary_button_sized(ui, label, !self.paper.busy, 112.0, 30.0) {
                        do_save = true;
                    }
                    ui.add_space(6.0);
                    if ghost_button(ui, "取消") {
                        cancel_form = true;
                    }
                });
            });
            ui.add_space(10.0);
        }

        // ---------- 资金池列表 ----------
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "资金池");
                ui.label(mono(format!("{} 个", self.paper.summaries.len()), FS_MICRO, FAINT));
            });
            ui.add_space(6.0);
            if self.paper.summaries.is_empty() {
                ui.label(
                    RichText::new(
                        "还没有资金池：点击右上角「＋ 新建资金池」，为每个策略单独设置初始资金与参数；数据更新后点击「立即执行今日调仓」或开启自动模式。",
                    )
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            } else {
                egui::Grid::new("paper_pools_grid")
                    .num_columns(9)
                    .spacing([16.0, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for h in [
                            "名称", "策略", "初始资金", "总资产", "收益率", "超额vs基准", "今日盈亏",
                            "状态", "",
                        ] {
                            th(ui, h);
                        }
                        ui.end_row();
                        for s in &self.paper.summaries {
                            let p = &s.pool;
                            let c = &p.config;
                            let is_sel = p.pool_id == self.paper.selected;
                            ui.horizontal(|ui| {
                                ui.label(mono(&p.pool_id, FS_MICRO, FAINT));
                                let resp = ui.selectable_label(
                                    is_sel,
                                    RichText::new(&c.name)
                                        .size(FS_SMALL)
                                        .color(if is_sel { ACCENT } else { TEXT })
                                        .strong(),
                                );
                                if resp.clicked() {
                                    select = Some(p.pool_id.clone());
                                }
                            });
                            ui.label(
                                RichText::new(format!(
                                    "{} {}日·Top{}·{}日",
                                    strategy_display(&c.strategy),
                                    c.lookback,
                                    c.top,
                                    c.rebalance
                                ))
                                .size(FS_SMALL)
                                .color(MUTED),
                            );
                            ui.label(mono(fmt_money(c.initial_capital), FS_SMALL, TEXT));
                            ui.label(mono(fmt_money(s.total_equity), FS_SMALL, TEXT));
                            ui.label(mono(
                                fmt_pct(s.total_return),
                                FS_SMALL,
                                sign_color(s.total_return),
                            ));
                            ui.label(mono(
                                fmt_pct(s.excess_return),
                                FS_SMALL,
                                sign_color(s.excess_return),
                            ));
                            ui.label(mono(
                                fmt_signed_money(s.today_pnl),
                                FS_SMALL,
                                sign_color(s.today_pnl),
                            ));
                            pill(ui, status_display(&p.status), status_color(&p.status));
                            if ui.selectable_label(is_sel, "查看").clicked() {
                                select = Some(p.pool_id.clone());
                            }
                            ui.end_row();
                        }
                    });
            }
        });
        ui.add_space(10.0);

        // ---------- 选中池详情 ----------
        let detail: Option<PoolDetail> = self.paper.detail.clone();
        if let Some(d) = &detail {
            let s = &d.summary;
            let p = &s.pool;
            let c = &p.config;
            let pid = p.pool_id.clone();
            let running = p.status == STATUS_RUNNING;
            let archived = p.status == STATUS_ARCHIVED;
            // 基准名：etf3 池的账本基准是 510300（沪深300ETF）收盘价归一，其余池为沪深300指数
            let bench_name = if c.is_etf3() { "510300" } else { "沪深300" };
            let mut act: Option<PaperOp> = None;
            let mut run_this = false;
            let mut edit_this = false;
            let mut reset_this = false;
            let mut delete_this = false;
            let mut exec_fill = false;
            let insight = pool_insight(d);

            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        serif(format!("{} · {}", p.pool_id, c.name), FS_H1, TEXT).strong(),
                    );
                    pill(ui, status_display(&p.status), status_color(&p.status));
                    ui.label(mono(
                        format!(
                            "{} · {}日 / Top{} / {}日调仓",
                            strategy_display(&c.strategy),
                            c.lookback,
                            c.top,
                            c.rebalance
                        ),
                        FS_MICRO,
                        MUTED,
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if primary_button_sized(ui, "立即执行今日调仓", !archived, 128.0, 28.0) {
                            run_this = true;
                        }
                        ui.add_space(4.0);
                        if archived {
                            if ghost_button(ui, "恢复") {
                                act = Some(PaperOp::Restore);
                            }
                        } else if ghost_button(ui, if running { "停止" } else { "启动" }) {
                            act = Some(if running {
                                PaperOp::Stop
                            } else {
                                PaperOp::Start
                            });
                        }
                        if ghost_button(ui, "重置") {
                            reset_this = true;
                        }
                        if !archived && ghost_button(ui, "归档") {
                            act = Some(PaperOp::Archive);
                        }
                        if ghost_button(ui, "编辑参数") {
                            edit_this = true;
                        }
                        if ghost_button(ui, "删除") {
                            delete_this = true;
                        }
                        if c.is_etf3() && ghost_button(ui, "填入执行助手") {
                            exec_fill = true;
                        }
                    });
                });
                ui.add_space(10.0);
                ui.columns(6, |cols| {
                    kpi_card(
                        &mut cols[0],
                        "总资产(元)",
                        &fmt_money(s.total_equity),
                        TEXT,
                        &format!("现金 {} · 持仓市值 {}", fmt_money(p.cash), fmt_money(insight.market_value)),
                    );
                    kpi_card(
                        &mut cols[1],
                        "总收益率",
                        &fmt_pct(s.total_return),
                        sign_color(s.total_return),
                        &format!("超额 vs {} {}", bench_name, fmt_pct(s.excess_return)),
                    );
                    kpi_card(
                        &mut cols[2],
                        "今日盈亏",
                        &fmt_signed_money(s.today_pnl),
                        sign_color(s.today_pnl),
                        &fmt_pct(s.today_pnl_pct),
                    );
                    kpi_card(
                        &mut cols[3],
                        "持仓浮动盈亏",
                        &fmt_signed_money(insight.unrealized_pnl),
                        sign_color(insight.unrealized_pnl),
                        &format!("{} 只持仓 · 市值 {}", s.n_positions, fmt_money(insight.market_value)),
                    );
                    kpi_card(
                        &mut cols[4],
                        "已实现盈亏",
                        &fmt_signed_money(insight.stats.realized_pnl),
                        sign_color(insight.stats.realized_pnl),
                        &format!("累计费用 {} · 成交 {} 笔", fmt_yuan(insight.stats.fees), insight.stats.n_filled),
                    );
                    kpi_card(
                        &mut cols[5],
                        "净值",
                        &fmt_num(s.nav, 4),
                        TEXT,
                        &format!("{} {} · 委托 {} 成交 {}", bench_name, fmt_num(s.bench_nav, 4), s.n_orders, s.n_trades),
                    );
                });
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    pill_info(
                        ui,
                        "最新净值日",
                        if s.latest_nav_date.is_empty() {
                            "-"
                        } else {
                            &s.latest_nav_date
                        },
                    );
                    pill_info(
                        ui,
                        "已处理到",
                        if p.last_date.is_empty() {
                            "-"
                        } else {
                            p.last_date.as_str()
                        },
                    );
                    pill_info(
                        ui,
                        "待撮合信号",
                        if p.pending_signal_date.is_empty() {
                            "-"
                        } else {
                            p.pending_signal_date.as_str()
                        },
                    );
                    pill_info(ui, "起始日期", &c.start_date);
                    pill_info(
                        ui,
                        "初始资金",
                        &format!("{} 元", fmt_yuan(c.initial_capital)),
                    );
                });
            });
            if exec_fill {
                let mut held = [0i64; 3];
                for pos in &d.positions {
                    for (j, (sym, _, _)) in qpaper::etf3::ETF3_TARGET.iter().enumerate() {
                        if pos.symbol == *sym {
                            held[j] = pos.qty;
                        }
                    }
                }
                let start = c.start_date.clone();
                let capital = c.initial_capital;
                self.exec.fill_from_pool(&pid, capital, &start, held);
                self.tab = 17;
            }
            ui.add_space(10.0);

            // ---------- 最近一次调仓结果（醒目：买了什么/没买什么/为什么/买多少） ----------
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    section_title(ui, "最近一次调仓结果");
                    ui.label(mono(
                        format!(
                            "{} · 每 {} 个交易日调仓（收盘选股 → 次日开盘撮合）· 信号日 {} · 最近执行日 {}",
                            strategy_display(&c.strategy),
                            c.rebalance,
                            if insight.latest_signal_date.is_empty() { "-" } else { insight.latest_signal_date.as_str() },
                            if insight.latest_execute_date.is_empty() { "-" } else { insight.latest_execute_date.as_str() },
                        ),
                        FS_MICRO,
                        FAINT,
                    ));
                });
                ui.add_space(4.0);
                ui.label(RichText::new(strategy_basis(c)).size(FS_SMALL).color(TEXT));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&insight.headline)
                        .size(FS_BODY)
                        .color(if insight.actions.iter().any(|a| a.kind.is_bought()) { sign_color(1.0) } else { TEXT })
                        .strong(),
                );
                if !insight.actions.is_empty() {
                    ui.add_space(6.0);
                    egui::Grid::new("paper_latest_actions_grid")
                        .num_columns(10)
                        .spacing([10.0, 6.0])
                        .striped(true)
                        .show(ui, |ui| {
                            for h in [
                                "排名", "代码", "得分", "目标权重", "状态", "成交/委托(股)", "成交价", "成交金额(元)", "占池%", "依据与原因",
                            ] {
                                th(ui, h);
                            }
                            ui.end_row();
                            for a in &insight.actions {
                                ui.label(mono(format!("{}", a.rank_no), FS_SMALL, MUTED));
                                ui.label(mono(&a.symbol, FS_SMALL, TEXT));
                                let score = d.signals.iter().find(|s| s.symbol == a.symbol).map(|s| s.score).unwrap_or(0.0);
                                ui.label(mono(fmt_num(score, 4), FS_SMALL, TEXT));
                                ui.label(mono(fmt_pct_plain(a.weight_pct), FS_SMALL, MUTED));
                                ui.label(RichText::new(a.kind.label()).size(FS_SMALL).color(a.kind.color()).strong());
                                if a.qty > 0 {
                                    ui.label(mono(format!("成交 {} / 委托 {}", a.qty, a.order_qty), FS_SMALL, TEXT));
                                } else if a.order_qty > 0 {
                                    ui.label(mono(format!("委托 {}", a.order_qty), FS_SMALL, MUTED));
                                } else {
                                    ui.label(mono("—", FS_SMALL, FAINT));
                                }
                                ui.label(mono(if a.qty > 0 { fmt_num(a.price, 3) } else { "—".into() }, FS_SMALL, TEXT));
                                ui.label(mono(if a.amount > 0.0 { fmt_yuan(a.amount) } else { "—".into() }, FS_SMALL, TEXT));
                                ui.label(mono(if a.amount > 0.0 { fmt_pct_plain(a.actual_pct) } else { "—".into() }, FS_SMALL, MUTED));
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(&a.basis).size(FS_MICRO).color(FAINT));
                                    if !a.reason.is_empty() {
                                        ui.label(RichText::new(&a.reason).size(FS_MICRO).color(if a.kind.is_not_bought() { UP } else { MUTED }));
                                    }
                                });
                                ui.end_row();
                            }
                        });
                }
                if !insight.sells.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("最近信号日卖出动作（{} 笔）", insight.sells.len())).size(FS_SMALL).color(MUTED));
                    egui::Grid::new("paper_latest_sells_grid")
                        .num_columns(8)
                        .spacing([10.0, 6.0])
                        .striped(true)
                        .show(ui, |ui| {
                            for h in ["代码", "方向", "状态", "成交/委托(股)", "成交价", "成交金额(元)", "占池%", "依据与原因"] {
                                th(ui, h);
                            }
                            ui.end_row();
                            for a in &insight.sells {
                                ui.label(mono(&a.symbol, FS_SMALL, TEXT));
                                ui.label(RichText::new(side_cn(&a.side)).size(FS_SMALL).color(DOWN));
                                ui.label(RichText::new(a.kind.label()).size(FS_SMALL).color(a.kind.color()).strong());
                                ui.label(mono(if a.qty > 0 { format!("成交 {} / 委托 {}", a.qty, a.order_qty) } else { format!("委托 {}", a.order_qty) }, FS_SMALL, TEXT));
                                ui.label(mono(if a.qty > 0 { fmt_num(a.price, 3) } else { "—".into() }, FS_SMALL, TEXT));
                                ui.label(mono(if a.amount > 0.0 { fmt_yuan(a.amount) } else { "—".into() }, FS_SMALL, TEXT));
                                ui.label(mono(if a.amount > 0.0 { fmt_pct_plain(a.actual_pct) } else { "—".into() }, FS_SMALL, MUTED));
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(&a.basis).size(FS_MICRO).color(FAINT));
                                    if !a.reason.is_empty() {
                                        ui.label(RichText::new(&a.reason).size(FS_MICRO).color(MUTED));
                                    }
                                });
                                ui.end_row();
                            }
                        });
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new("说明：目标权重 = 可用仓位 / TopN（等权）；买入按次日开盘价并受 100 股最小手数、资金、涨跌停、停牌、T+1 约束；未买入原因逐只列在上表。")
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            ui.add_space(10.0);

            // ---------- 样本外跟踪 ----------
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "样本外跟踪");
                    ui.label(mono(
                        format!(
                            "自 {} 起 · 净值截至 {}",
                            c.start_date,
                            if s.latest_nav_date.is_empty() {
                                "-"
                            } else {
                                s.latest_nav_date.as_str()
                            }
                        ),
                        FS_MICRO,
                        FAINT,
                    ));
                });
                ui.add_space(6.0);
                let bench_ret = s.bench_nav - 1.0;
                let days = d.nav.len();
                ui.columns(4, |cols| {
                    kpi_card(
                        &mut cols[0],
                        "已运行交易日",
                        &format!("{days}"),
                        TEXT,
                        &format!(
                            "已处理到 {}",
                            if p.last_date.is_empty() {
                                "-"
                            } else {
                                p.last_date.as_str()
                            }
                        ),
                    );
                    kpi_card(
                        &mut cols[1],
                        "累计收益",
                        &fmt_pct(s.total_return),
                        sign_color(s.total_return),
                        &format!("净值 {}", fmt_num(s.nav, 4)),
                    );
                    kpi_card(
                        &mut cols[2],
                        &format!("同期{}", bench_name),
                        &fmt_pct(bench_ret),
                        sign_color(bench_ret),
                        &format!("基准净值 {}", fmt_num(s.bench_nav, 4)),
                    );
                    kpi_card(
                        &mut cols[3],
                        "累计超额",
                        &fmt_pct(s.excess_return),
                        sign_color(s.excess_return),
                        &format!("池净值 − {} 净值", bench_name),
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "样本外 = 池起始日期之后的虚拟盘记录：调仓日收盘选股 → 次日开盘撮合，账本只追加；数据更新到新交易日后由自动任务（或「立即执行今日调仓」）推进。",
                    )
                    .size(FS_MICRO)
                    .color(FAINT),
                );
            });
            ui.add_space(10.0);

            // 净值曲线 vs 基准
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, &format!("净值曲线 vs {}", bench_name));
                    ui.label(mono(
                        format!("{} 个交易日 · 起始净值 1.0000", d.nav.len()),
                        FS_MICRO,
                        FAINT,
                    ));
                });
                ui.add_space(6.0);
                if d.nav.len() >= 2 {
                    let dates: Vec<Date> = d
                        .nav
                        .iter()
                        .map(|r| parse_date(&r.trade_date).unwrap_or(0))
                        .collect();
                    let navs: Vec<f64> = d.nav.iter().map(|r| r.nav).collect();
                    let bench: Vec<f64> = d.nav.iter().map(|r| r.bench_nav).collect();
                    let _ = charts::draw_nav(ui, &dates, &navs, &bench, 220.0);
                } else {
                    ui.label(
                        RichText::new(
                            "尚无净值记录：点击「立即执行今日调仓」，后台按池策略用本地行情库（快照/DuckDB 缓存）推进到最新交易日，并逐日记录净值与沪深300基准。",
                        )
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                }
            });
            ui.add_space(10.0);

            // 明细 tabs
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let tabs = ["当前持仓", "委托", "成交", "信号名单", "参数", "执行记录"];
                    for (i, t) in tabs.iter().enumerate() {
                        if sub_tab(ui, t, self.paper.detail_tab == i) {
                            self.paper.detail_tab = i;
                        }
                    }
                });
                ui.add_space(8.0);
                match self.paper.detail_tab {
                    0 => {
                        if insight.positions.is_empty() {
                            ui.label(
                                RichText::new("当前空仓（尚未建仓，或指数择时/Regime 触发空仓）。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            let mut total_mv = 0.0;
                            let mut total_pnl = 0.0;
                            egui::Grid::new("paper_pos_grid")
                                .num_columns(11)
                                .spacing([12.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        "代码",
                                        "持仓(股)",
                                        "可卖(股)",
                                        "成本价",
                                        "最新价",
                                        "市值(元)",
                                        "浮动盈亏(元)",
                                        "收益率",
                                        "占池%",
                                        "买入日期 / 成交",
                                        "买入依据",
                                    ] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for pv in &insight.positions {
                                        total_mv += pv.market_value;
                                        total_pnl += pv.unrealized_pnl;
                                        ui.label(mono(&pv.symbol, FS_SMALL, TEXT));
                                        ui.label(mono(format!("{}", pv.qty), FS_SMALL, TEXT));
                                        ui.label(mono(format!("{}", pv.available), FS_SMALL, MUTED));
                                        ui.label(mono(fmt_num(pv.avg_cost, 3), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_num(pv.last_price, 3), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_yuan(pv.market_value), FS_SMALL, TEXT));
                                        ui.label(mono(
                                            format!(
                                                "{} ({})",
                                                fmt_signed_money(pv.unrealized_pnl),
                                                fmt_pct(pv.pnl_pct)
                                            ),
                                            FS_SMALL,
                                            sign_color(pv.unrealized_pnl),
                                        ));
                                        ui.label(mono(fmt_pct(pv.pnl_pct), FS_SMALL, sign_color(pv.pnl_pct)));
                                        ui.label(mono(fmt_pct_plain(pv.weight_pct), FS_SMALL, MUTED));
                                        ui.vertical(|ui| {
                                            ui.label(RichText::new(&pv.buy_info).size(FS_MICRO).color(TEXT));
                                            ui.label(RichText::new(format!("持仓更新 {}", pv.updated_date)).size(FS_MICRO).color(FAINT));
                                        });
                                        ui.label(RichText::new(&pv.basis).size(FS_MICRO).color(MUTED));
                                        ui.end_row();
                                    }
                                });
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!(
                                    "合计市值 {} 元 · 浮动盈亏 {} 元 · 占池 {} · 已实现盈亏 {} 元（累计费用 {} 元）",
                                    fmt_yuan(total_mv),
                                    fmt_signed_money(total_pnl),
                                    fmt_pct_plain(if insight.total_equity > 0.0 { total_mv / insight.total_equity } else { 0.0 }),
                                    fmt_signed_money(insight.stats.realized_pnl),
                                    fmt_yuan(insight.stats.fees)
                                ))
                                .size(FS_SMALL)
                                .color(MUTED),
                            );
                        }
                    }
                    1 => {
                        let order_actions = order_action_rows(d);
                        if order_actions.is_empty() {
                            ui.label(
                                RichText::new("尚无委托：调仓日收盘后会按目标名单生成委托，次日开盘撮合。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            egui::Grid::new("paper_orders_grid")
                                .num_columns(10)
                                .spacing([12.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        "信号日",
                                        "执行日",
                                        "代码",
                                        "方向",
                                        "委托(股)",
                                        "成交(股)",
                                        "成交价",
                                        "金额(元)",
                                        "状态",
                                        "依据与原因",
                                    ] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for a in &order_actions {
                                        ui.label(mono(&a.signal_date, FS_SMALL, MUTED));
                                        ui.label(mono(if a.execute_date.is_empty() { "-" } else { a.execute_date.as_str() }, FS_SMALL, MUTED));
                                        ui.label(mono(&a.symbol, FS_SMALL, TEXT));
                                        ui.label(RichText::new(side_cn(&a.side)).size(FS_SMALL).color(if a.side == "buy" { UP } else { DOWN }));
                                        ui.label(mono(format!("{}", a.order_qty), FS_SMALL, TEXT));
                                        ui.label(mono(if a.qty > 0 { format!("{}", a.qty) } else { "0".into() }, FS_SMALL, if a.qty > 0 { TEXT } else { FAINT }));
                                        ui.label(mono(if a.qty > 0 { fmt_num(a.price, 3) } else { "—".into() }, FS_SMALL, TEXT));
                                        ui.label(mono(if a.amount > 0.0 { fmt_yuan(a.amount) } else { "—".into() }, FS_SMALL, TEXT));
                                        ui.label(RichText::new(a.kind.label()).size(FS_SMALL).color(a.kind.color()).strong());
                                        ui.vertical(|ui| {
                                            ui.label(RichText::new(&a.basis).size(FS_MICRO).color(FAINT));
                                            if !a.reason.is_empty() {
                                                ui.label(RichText::new(&a.reason).size(FS_MICRO).color(if a.kind.is_not_bought() || a.kind == ActionKind::SellRejected { UP } else { MUTED }));
                                            }
                                        });
                                        ui.end_row();
                                    }
                                });
                        }
                    }
                    2 => {
                        if d.trades.is_empty() {
                            ui.label(
                                RichText::new("尚无成交：次日开盘按池费用参数（佣金/最低佣金/印花税/过户费/滑点）撮合后写入只追加账本。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            let eq = if insight.total_equity > 0.0 { insight.total_equity } else { c.initial_capital };
                            egui::Grid::new("paper_trades_grid")
                                .num_columns(11)
                                .spacing([12.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        "成交日",
                                        "记账时间",
                                        "信号日",
                                        "代码",
                                        "方向",
                                        "数量(股)",
                                        "价格",
                                        "金额(元)",
                                        "费用(元)",
                                        "占池%",
                                        "状态与原因",
                                    ] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for t in &d.trades {
                                        let filled = t.status == "filled";
                                        ui.label(mono(&t.trade_date, FS_SMALL, MUTED));
                                        ui.label(mono(&t.created_at, FS_MICRO, FAINT));
                                        ui.label(mono(&t.signal_date, FS_MICRO, FAINT));
                                        ui.label(mono(&t.symbol, FS_SMALL, TEXT));
                                        ui.label(RichText::new(side_cn(&t.side)).size(FS_SMALL).color(if t.side == "buy" { UP } else { DOWN }));
                                        ui.label(mono(format!("{}", t.qty), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_num(t.price, 3), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_yuan(t.amount), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_yuan(t.fee), FS_SMALL, MUTED));
                                        ui.label(mono(if eq > 0.0 { fmt_pct_plain(t.amount / eq) } else { "—".into() }, FS_SMALL, MUTED));
                                        ui.label(
                                            RichText::new(if filled {
                                                format!("已{}", side_cn(&t.side))
                                            } else {
                                                format!("未{}：{}", side_cn(&t.side), if t.note.is_empty() { "无回报说明" } else { t.note.as_str() })
                                            })
                                            .size(FS_SMALL)
                                            .color(if filled { sign_color(1.0) } else { UP }),
                                        );
                                        ui.end_row();
                                    }
                                });
                        }
                    }
                    3 => {
                        if d.signals.is_empty() {
                            ui.label(
                                RichText::new("尚无信号：调仓日收盘后按当时可得数据打分，生成等权目标名单（权重 = 可用仓位 / top）。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            ui.label(
                                RichText::new(format!(
                                    "最近信号日 {} 的目标名单（等权，权重 = 可用仓位 / Top{}）；「状态与原因」显示是否已买入、成交多少及未买入原因。",
                                    d.signals[0].signal_date, c.top
                                ))
                                .size(FS_SMALL)
                                .color(MUTED),
                            );
                            ui.add_space(6.0);
                            let amap: HashMap<&str, &ActionRow> = insight.actions.iter().map(|a| (a.symbol.as_str(), a)).collect();
                            egui::Grid::new("paper_sig_grid")
                                .num_columns(7)
                                .spacing([14.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in ["信号日", "排名", "代码", "得分", "权重", "收盘价", "状态与原因"] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for sg in &d.signals {
                                        ui.label(mono(&sg.signal_date, FS_SMALL, MUTED));
                                        ui.label(mono(format!("{}", sg.rank_no), FS_SMALL, TEXT));
                                        ui.label(mono(&sg.symbol, FS_SMALL, TEXT));
                                        ui.label(mono(fmt_num(sg.score, 4), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_pct_plain(sg.weight), FS_SMALL, MUTED));
                                        ui.label(mono(fmt_num(sg.close_price, 3), FS_SMALL, MUTED));
                                        if let Some(a) = amap.get(sg.symbol.as_str()) {
                                            ui.vertical(|ui| {
                                                ui.label(RichText::new(a.kind.label()).size(FS_SMALL).color(a.kind.color()).strong());
                                                ui.label(RichText::new(&a.reason).size(FS_MICRO).color(if a.kind.is_not_bought() { UP } else { MUTED }));
                                            });
                                        } else {
                                            ui.label(RichText::new("未买入（详情窗口未覆盖）").size(FS_SMALL).color(FAINT));
                                        }
                                        ui.end_row();
                                    }
                                });
                        }
                    }
                    4 => {
                        let rows: Vec<(&str, String)> = vec![
                            ("资金池 ID", pid.clone()),
                            ("名称", c.name.clone()),
                            ("状态", status_display(&p.status).to_string()),
                            ("策略", strategy_display(&c.strategy).to_string()),
                            ("回看窗口", format!("{} 个交易日", c.lookback)),
                            ("持仓数 Top N", format!("{} 只", c.top)),
                            (
                                "调仓周期",
                                format!("每 {} 个交易日（收盘选股 → 次日开盘撮合）", c.rebalance),
                            ),
                            ("策略买入依据", strategy_basis(c)),
                            (
                                "最近信号日",
                                if insight.latest_signal_date.is_empty() { "-".to_string() } else { insight.latest_signal_date.clone() },
                            ),
                            (
                                "最近执行日",
                                if insight.latest_execute_date.is_empty() { "-".to_string() } else { insight.latest_execute_date.clone() },
                            ),
                            (
                                "指数择时",
                                if c.market_filter.trim().is_empty() {
                                    "不择时".to_string()
                                } else {
                                    format!("{}（指数收盘 < SMA 时空仓）", c.market_filter)
                                },
                            ),
                            (
                                "Regime 降仓",
                                match c.regime_overlay.as_str() {
                                    "hmm3_p50_zero" => {
                                        "hmm3_p50_zero（HMM3 高波概率>0.5 → 调仓日空仓）".to_string()
                                    }
                                    "hmm3_p50_half" => {
                                        "hmm3_p50_half（HMM3 高波概率>0.5 → 调仓日半仓）".to_string()
                                    }
                                    _ => "关闭（默认）".to_string(),
                                },
                            ),
                            (
                                "板块",
                                if c.board == "all" {
                                    "全部A股".to_string()
                                } else {
                                    "主板".to_string()
                                },
                            ),
                            (
                                "最小日均成交额",
                                format!("{} 万元", fmt_num(c.min_amount / 10000.0, 0)),
                            ),
                            ("最小上市天数", format!("{} 日", c.min_list_days)),
                            ("剔除 ST", if c.exclude_st { "是" } else { "否" }.to_string()),
                            (
                                "股票池",
                                if c.universe_codes.is_empty() {
                                    "全市场（按板块过滤）".to_string()
                                } else {
                                    format!(
                                        "{} 只：{}",
                                        c.universe_codes.len(),
                                        c.universe_codes.join(" ")
                                    )
                                },
                            ),
                            (
                                "佣金",
                                format!("万分之 {}", fmt_num(c.commission_rate * 10000.0, 2)),
                            ),
                            ("最低佣金", format!("{} 元", fmt_num(c.commission_min, 2))),
                            (
                                "印花税(卖出)",
                                format!("千分之 {}", fmt_num(c.stamp_duty_rate * 1000.0, 2)),
                            ),
                            (
                                "过户费",
                                format!("万分之 {}", fmt_num(c.transfer_fee_rate * 10000.0, 2)),
                            ),
                            ("滑点", format!("{} 基点", fmt_num(c.slippage_bps, 2))),
                            (
                                "初始资金",
                                format!("{} 元", fmt_yuan(c.initial_capital)),
                            ),
                            ("起始日期", c.start_date.clone()),
                            ("创建时间", p.created_at.clone()),
                            ("更新时间", p.updated_at.clone()),
                        ];
                        egui::Grid::new("paper_params_grid")
                            .num_columns(2)
                            .spacing([18.0, 5.0])
                            .striped(true)
                            .show(ui, |ui| {
                                for (k, v) in &rows {
                                    ui.label(RichText::new(*k).size(FS_SMALL).color(MUTED));
                                    ui.label(mono(v, FS_SMALL, TEXT));
                                    ui.end_row();
                                }
                            });
                    }
                    _ => {
                        if d.runs.is_empty() {
                            ui.label(
                                RichText::new("尚无执行记录：每次执行会在此追加一行（同一交易日只执行一次，幂等）。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            ui.label(RichText::new(&insight.headline).size(FS_SMALL).color(TEXT));
                            ui.add_space(6.0);
                            egui::Grid::new("paper_runs_grid")
                                .num_columns(11)
                                .spacing([10.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        "交易日",
                                        "执行信号日",
                                        "新信号日",
                                        "委托",
                                        "成交",
                                        "未成交",
                                        "净值",
                                        "Regime（φ / 仓位）",
                                        "耗时",
                                        "数据源",
                                        "时间",
                                    ] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for r in &d.runs {
                                        ui.label(mono(&r.trade_date, FS_SMALL, TEXT));
                                        ui.label(mono(if r.executed_signal_date.is_empty() { "-" } else { r.executed_signal_date.as_str() }, FS_MICRO, MUTED));
                                        ui.label(mono(if r.new_signal_date.is_empty() { "-" } else { r.new_signal_date.as_str() }, FS_MICRO, MUTED));
                                        ui.label(mono(format!("{}", r.n_orders), FS_SMALL, TEXT));
                                        ui.label(mono(format!("{}", r.n_filled), FS_SMALL, TEXT));
                                        ui.label(mono(format!("{}", r.n_rejected), FS_SMALL, MUTED));
                                        ui.label(mono(fmt_num(r.nav, 4), FS_SMALL, TEXT));
                                        let exp_txt = if r.target_exposure <= 0.0 {
                                            "0"
                                        } else if r.target_exposure < 1.0 {
                                            "0.5"
                                        } else {
                                            "1"
                                        };
                                        ui.label(
                                            RichText::new(format!(
                                                "{} φ={:.3} 仓位{}",
                                                r.regime_state, r.regime_p_high, exp_txt
                                            ))
                                            .size(FS_MICRO)
                                            .color(if r.regime_state == "risk_off" {
                                                UP
                                            } else {
                                                FAINT
                                            }),
                                        );
                                        ui.label(mono(format!("{:.2}s", r.secs), FS_MICRO, FAINT));
                                        ui.label(RichText::new(&r.data_source).size(FS_MICRO).color(FAINT));
                                        ui.label(mono(&r.created_at, FS_MICRO, FAINT));
                                        ui.end_row();
                                    }
                                });
                            // 最近一次执行的 Regime 说明（完整 note 文本）
                            if let Some(r) = d.runs.first() {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!(
                                        "最近 Regime：{}（state={}, 高波概率 {:.3}, 截至 {}）",
                                        r.regime_note,
                                        r.regime_state,
                                        r.regime_p_high,
                                        if r.regime_asof.is_empty() { "—" } else { r.regime_asof.as_str() }
                                    ))
                                    .size(FS_MICRO)
                                    .color(MUTED),
                                );
                            }
                        }
                    }
                }
            });
            ui.add_space(10.0);

            // 明细卡关闭后统一处理动作
            if let Some(a) = act {
                op = Some((a, pid.clone()));
            }
            if run_this {
                run_req = Some(Some(vec![pid.clone()]));
            }
            if edit_this {
                let cfg = c.clone();
                self.paper.form_from_config(&cfg);
                self.paper.editing = true;
                self.paper.editing_id = pid.clone();
                self.paper.show_form = true;
                self.paper.form_error = None;
            }
            if reset_this {
                self.paper.confirm_reset = Some(pid.clone());
                self.paper.confirm_delete = None;
            }
            if delete_this {
                self.paper.confirm_delete = Some(pid.clone());
                self.paper.confirm_reset = None;
            }
        }

        // ---------- 最近执行日志 ----------
        if !self.paper.logs.is_empty() {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                section_title(ui, "最近执行日志");
                ui.add_space(4.0);
                let n = self.paper.logs.len();
                for l in self.paper.logs.iter().skip(n.saturating_sub(20)) {
                    ui.label(mono(l, FS_MICRO, MUTED));
                }
            });
        }

        // ---------- 表单保存 / 取消 ----------
        if do_save {
            match self.paper.config_from_form() {
                Ok(cfg) => {
                    let editing = self.paper.editing;
                    let pid = self.paper.editing_id.clone();
                    let o = if editing {
                        PaperOp::Edit { pool_id: pid.clone(), cfg }
                    } else {
                        PaperOp::Create(cfg)
                    };
                    self.paper.show_form = false;
                    self.paper.form_error = None;
                    self.start_paper_op(o, pid);
                }
                Err(e) => {
                    self.paper.form_error = Some(e);
                }
            }
        }
        if cancel_form {
            self.paper.show_form = false;
            self.paper.form_error = None;
        }
        if new_form {
            let mut cfg = PoolConfig::default();
            cfg.start_date = qpaper::default_start_date();
            self.paper.form_from_config(&cfg);
            self.paper.editing = false;
            self.paper.editing_id.clear();
            self.paper.show_form = true;
            self.paper.form_error = None;
        }

        // ---------- 统一派发后台任务 ----------
        if refresh {
            self.start_paper_refresh();
        }
        if let Some(pid) = select {
            if pid != self.paper.selected {
                self.start_paper_select(pid);
            }
        }
        if let Some(v) = auto_new {
            self.start_paper_set_auto(v);
        }
        if daily_run {
            self.start_paper_daily();
        }
        if let Some(ids) = run_req {
            self.start_paper_run(ids);
        }
        if let Some((a, pid)) = op {
            self.paper.confirm_reset = None;
            self.paper.confirm_delete = None;
            self.start_paper_op(a, pid);
        }
    }
}

// ==================== 页面可读性纯函数（单测覆盖） ====================

/// 成交账本统计：已实现盈亏（移动加权成本，含买卖费用）、费用、买卖金额。
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TradeStats {
    pub realized_pnl: f64,
    pub fees: f64,
    pub buy_amount: f64,
    pub sell_amount: f64,
    pub n_filled: usize,
    pub n_rejected: usize,
}

/// 按时间顺序回放已成交记录，计算移动加权成本下的已实现盈亏（卖出净额 − 卖出部分成本）。
pub(crate) fn trade_stats(trades: &[qpaper::TradeRow]) -> TradeStats {
    let mut sorted: Vec<&qpaper::TradeRow> = trades.iter().collect();
    sorted.sort_by(|a, b| {
        (a.trade_date.as_str(), a.trade_id.as_str()).cmp(&(b.trade_date.as_str(), b.trade_id.as_str()))
    });
    let mut st = TradeStats::default();
    let mut qty: HashMap<String, f64> = HashMap::new();
    let mut avg: HashMap<String, f64> = HashMap::new();
    for t in sorted {
        if t.status != "filled" {
            st.n_rejected += 1;
            continue;
        }
        if t.qty <= 0 {
            continue;
        }
        st.n_filled += 1;
        st.fees += t.fee;
        let q0 = *qty.get(&t.symbol).unwrap_or(&0.0);
        let a0 = *avg.get(&t.symbol).unwrap_or(&0.0);
        if t.side == "buy" {
            st.buy_amount += t.amount;
            let nq = q0 + t.qty as f64;
            let na = if nq > 0.0 { (q0 * a0 + t.amount + t.fee) / nq } else { 0.0 };
            qty.insert(t.symbol.clone(), nq);
            avg.insert(t.symbol.clone(), na);
        } else if t.side == "sell" {
            st.sell_amount += t.amount;
            let sold = (t.qty as f64).min(q0);
            st.realized_pnl += (t.amount - t.fee) - a0 * sold;
            let nq = (q0 - sold).max(0.0);
            qty.insert(t.symbol.clone(), nq);
            if nq <= 0.0 {
                avg.insert(t.symbol.clone(), 0.0);
            }
        }
    }
    st
}

/// 持仓可读视图：浮动盈亏率、占池比例、买入依据与买入日期时间。
#[derive(Clone, Debug)]
pub(crate) struct PositionView {
    pub symbol: String,
    pub qty: i64,
    pub available: i64,
    pub avg_cost: f64,
    pub last_price: f64,
    pub market_value: f64,
    pub unrealized_pnl: f64,
    pub pnl_pct: f64,
    pub weight_pct: f64,
    pub updated_date: String,
    pub buy_info: String,
    pub basis: String,
}

pub(crate) fn position_views(d: &PoolDetail) -> Vec<PositionView> {
    let equity = if d.summary.total_equity > 0.0 {
        d.summary.total_equity
    } else {
        d.summary.pool.config.initial_capital
    };
    let c = &d.summary.pool.config;
    let sig_map: HashMap<&str, &qpaper::SignalRow> =
        d.signals.iter().map(|s| (s.symbol.as_str(), s)).collect();
    let mut trades: Vec<&qpaper::TradeRow> = d.trades.iter().collect();
    trades.sort_by(|a, b| {
        (a.trade_date.as_str(), a.trade_id.as_str()).cmp(&(b.trade_date.as_str(), b.trade_id.as_str()))
    });
    let mut last_buy: HashMap<&str, &qpaper::TradeRow> = HashMap::new();
    for t in trades {
        if t.status == "filled" && t.side == "buy" && t.qty > 0 {
            last_buy.insert(t.symbol.as_str(), t);
        }
    }
    let mut out: Vec<PositionView> = d
        .positions
        .iter()
        .map(|p| {
            let cost = p.avg_cost * p.qty as f64;
            let pnl_pct = if cost > 0.0 {
                p.unrealized_pnl / cost
            } else {
                0.0
            };
            let weight_pct = if equity > 0.0 {
                p.market_value / equity
            } else {
                0.0
            };
            let basis = match sig_map.get(p.symbol.as_str()) {
                Some(sg) => format!(
                    "{} · 信号日 {} · 排名 {} · 得分 {:.4} · 目标权重 {} · 收盘 {}",
                    strategy_display(&c.strategy),
                    sg.signal_date,
                    sg.rank_no,
                    sg.score,
                    fmt_pct_plain(sg.weight),
                    fmt_num(sg.close_price, 3)
                ),
                None => format!(
                    "{} · 原目标名单（不在最近信号日名单，可能为后续调仓日选入）",
                    strategy_display(&c.strategy)
                ),
            };
            let buy_info = match last_buy.get(p.symbol.as_str()) {
                Some(t) => format!(
                    "{} 买入 @{} · {} 股 · {} 元（费用 {} 元）",
                    t.trade_date,
                    fmt_num(t.price, 3),
                    t.qty,
                    fmt_yuan(t.amount),
                    fmt_yuan(t.fee)
                ),
                None => format!("持仓自 {}（成交明细窗口已截断）", p.updated_date),
            };
            PositionView {
                symbol: p.symbol.clone(),
                qty: p.qty,
                available: p.available,
                avg_cost: p.avg_cost,
                last_price: p.last_price,
                market_value: p.market_value,
                unrealized_pnl: p.unrealized_pnl,
                pnl_pct,
                weight_pct,
                updated_date: p.updated_date.clone(),
                buy_info,
                basis,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.market_value
            .partial_cmp(&a.market_value)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionKind {
    Bought,
    PartialBought,
    Rejected,
    Pending,
    AlreadyHeld,
    BelowLot,
    NoPrice,
    NoTarget,
    NoOrder,
    Sold,
    PartialSold,
    SellRejected,
    SellPending,
}

impl ActionKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            ActionKind::Bought => "已买入",
            ActionKind::PartialBought => "部分买入",
            ActionKind::Rejected => "未买入",
            ActionKind::Pending => "待撮合",
            ActionKind::AlreadyHeld => "未买入（已持有）",
            ActionKind::BelowLot => "未买入（低于最小手数）",
            ActionKind::NoPrice => "未买入（无价格）",
            ActionKind::NoTarget => "未买入（目标为空）",
            ActionKind::NoOrder => "未买入",
            ActionKind::Sold => "已卖出",
            ActionKind::PartialSold => "部分卖出",
            ActionKind::SellRejected => "未卖出",
            ActionKind::SellPending => "待撮合",
        }
    }
    pub(crate) fn color(self) -> Color32 {
        match self {
            ActionKind::Bought | ActionKind::PartialBought | ActionKind::Sold | ActionKind::PartialSold => sign_color(1.0),
            ActionKind::Pending | ActionKind::SellPending => MUTED,
            ActionKind::AlreadyHeld => MUTED,
            ActionKind::Rejected | ActionKind::SellRejected => UP,
            _ => FAINT,
        }
    }
    pub(crate) fn is_bought(self) -> bool {
        matches!(self, ActionKind::Bought | ActionKind::PartialBought)
    }
    pub(crate) fn is_not_bought(self) -> bool {
        matches!(
            self,
            ActionKind::Rejected
                | ActionKind::AlreadyHeld
                | ActionKind::BelowLot
                | ActionKind::NoPrice
                | ActionKind::NoTarget
                | ActionKind::NoOrder
        )
    }
}

/// 一行「候选 / 委托」动作，供最新调仓卡、委托表、信号名单状态列共用。
#[derive(Clone, Debug)]
pub(crate) struct ActionRow {
    pub signal_date: String,
    pub execute_date: String,
    pub rank_no: i32,
    pub symbol: String,
    pub side: String,
    pub kind: ActionKind,
    pub qty: i64,
    pub order_qty: i64,
    pub price: f64,
    pub amount: f64,
    pub fee: f64,
    pub weight_pct: f64,
    pub actual_pct: f64,
    pub basis: String,
    pub reason: String,
    pub trade_time: String,
}

fn order_action_row(
    d: &PoolDetail,
    o: &qpaper::OrderRow,
    tmap: &HashMap<&str, &qpaper::TradeRow>,
    equity: f64,
) -> ActionRow {
    let c = &d.summary.pool.config;
    let pending = !d.summary.pool.pending_signal_date.is_empty();
    let is_buy = o.side == "buy";
    let mut row = ActionRow {
        signal_date: o.signal_date.clone(),
        execute_date: if pending { "待下一交易日开盘".into() } else { "待撮合".into() },
        rank_no: 0,
        symbol: o.symbol.clone(),
        side: o.side.clone(),
        kind: if is_buy { ActionKind::Pending } else { ActionKind::SellPending },
        qty: 0,
        order_qty: o.qty,
        price: o.ref_price,
        amount: 0.0,
        fee: 0.0,
        weight_pct: 0.0,
        actual_pct: 0.0,
        basis: format!("{} · 委托依据：{}", strategy_display(&c.strategy), o.reason),
        reason: String::new(),
        trade_time: String::new(),
    };
    match tmap.get(o.order_id.as_str()) {
        Some(t) if t.status == "filled" && t.qty > 0 => {
            let partial = t.qty < o.qty || t.note.contains("部分成交");
            row.kind = match (is_buy, partial) {
                (true, false) => ActionKind::Bought,
                (true, true) => ActionKind::PartialBought,
                (false, false) => ActionKind::Sold,
                (false, true) => ActionKind::PartialSold,
            };
            row.qty = t.qty;
            row.price = t.price;
            row.amount = t.amount;
            row.fee = t.fee;
            row.actual_pct = if equity > 0.0 { t.amount / equity } else { 0.0 };
            row.weight_pct = row.actual_pct;
            row.execute_date = t.trade_date.clone();
            row.trade_time = t.created_at.clone();
            let core = format!(
                "成交 {} 股 @{}，金额 {} 元（费用 {} 元），占池 {}",
                t.qty,
                fmt_num(t.price, 3),
                fmt_yuan(t.amount),
                fmt_yuan(t.fee),
                fmt_pct_plain(row.actual_pct)
            );
            row.reason = if t.note.is_empty() {
                core
            } else {
                format!("{}；{}", t.note, core)
            };
        }
        Some(t) if t.status == "rejected" => {
            row.kind = if is_buy { ActionKind::Rejected } else { ActionKind::SellRejected };
            if t.price > 0.0 {
                row.price = t.price;
            }
            row.execute_date = t.trade_date.clone();
            row.trade_time = t.created_at.clone();
            row.reason = if t.note.is_empty() {
                "委托未成交（无回报说明）".into()
            } else {
                t.note.clone()
            };
        }
        Some(t) => {
            row.kind = if is_buy { ActionKind::Rejected } else { ActionKind::SellRejected };
            row.execute_date = t.trade_date.clone();
            row.trade_time = t.created_at.clone();
            row.reason = if t.note.is_empty() {
                format!("回报状态：{}", t.status)
            } else {
                t.note.clone()
            };
        }
        None => {
            row.reason = format!(
                "已生成委托 {} 股 @参考价 {}，等待下一交易日开盘撮合",
                o.qty,
                fmt_num(o.ref_price, 3)
            );
        }
    }
    row
}

/// 全部委托 → 动作行（保持最新在前，与 `d.orders` 一致）。
pub(crate) fn order_action_rows(d: &PoolDetail) -> Vec<ActionRow> {
    let equity = if d.summary.total_equity > 0.0 {
        d.summary.total_equity
    } else {
        d.summary.pool.config.initial_capital
    };
    let tmap: HashMap<&str, &qpaper::TradeRow> =
        d.trades.iter().map(|t| (t.order_id.as_str(), t)).collect();
    d.orders
        .iter()
        .map(|o| order_action_row(d, o, &tmap, equity))
        .collect()
}

/// 最近信号日（优先 `d.signals`，否则从 runs 的新信号日回退）。
pub(crate) fn latest_signal_date(d: &PoolDetail) -> String {
    if let Some(s) = d.signals.first() {
        return s.signal_date.clone();
    }
    d.runs
        .iter()
        .find(|r| !r.new_signal_date.is_empty())
        .map(|r| r.new_signal_date.clone())
        .unwrap_or_default()
}

/// 最近信号日的卖出动作（清仓 / 超配减仓）。
pub(crate) fn sell_actions(d: &PoolDetail) -> Vec<ActionRow> {
    let sdate = latest_signal_date(d);
    if sdate.is_empty() {
        return Vec::new();
    }
    order_action_rows(d)
        .into_iter()
        .filter(|r| r.side == "sell" && r.signal_date == sdate)
        .collect()
}

/// 最近信号日候选名单逐只给出：已买入 / 未买入（及原因） / 待撮合，并解释买入依据。
pub(crate) fn candidate_actions(d: &PoolDetail) -> Vec<ActionRow> {
    if d.signals.is_empty() {
        return Vec::new();
    }
    let c = &d.summary.pool.config;
    let sdate = d.signals[0].signal_date.clone();
    let equity = if d.summary.total_equity > 0.0 {
        d.summary.total_equity
    } else {
        c.initial_capital
    };
    let tmap: HashMap<&str, &qpaper::TradeRow> =
        d.trades.iter().map(|t| (t.order_id.as_str(), t)).collect();
    let orders: Vec<&qpaper::OrderRow> = d
        .orders
        .iter()
        .filter(|o| o.side == "buy" && o.signal_date == sdate)
        .collect();
    let mut held: HashMap<&str, i64> = HashMap::new();
    for p in &d.positions {
        held.insert(p.symbol.as_str(), p.qty);
    }
    let comm = c.commission_rate.max(0.0);
    let mut out = Vec::with_capacity(d.signals.len());
    for sg in &d.signals {
        let cur_qty = *held.get(sg.symbol.as_str()).unwrap_or(&0);
        let target_val = sg.weight * equity;
        let basis = format!(
            "{} · 排名 {} · 得分 {:.4} · 目标权重 {} · 收盘 {}",
            strategy_display(&c.strategy),
            sg.rank_no,
            sg.score,
            fmt_pct_plain(sg.weight),
            fmt_num(sg.close_price, 3)
        );
        let mut row = ActionRow {
            signal_date: sdate.clone(),
            execute_date: "-".into(),
            rank_no: sg.rank_no,
            symbol: sg.symbol.clone(),
            side: "buy".into(),
            kind: ActionKind::NoOrder,
            qty: 0,
            order_qty: 0,
            price: sg.close_price,
            amount: 0.0,
            fee: 0.0,
            weight_pct: sg.weight,
            actual_pct: 0.0,
            basis: basis.clone(),
            reason: String::new(),
            trade_time: String::new(),
        };
        if let Some(o) = orders.iter().find(|o| o.symbol == sg.symbol) {
            let mut act = order_action_row(d, o, &tmap, equity);
            act.signal_date = sdate.clone();
            act.rank_no = sg.rank_no;
            act.weight_pct = sg.weight;
            act.basis = format!("{} · 委托依据：{}", basis, o.reason);
            out.push(act);
            continue;
        }
        if sg.close_price <= 0.0 {
            row.kind = ActionKind::NoPrice;
            row.reason = "停牌/无收盘价，无法计算目标股数，未生成委托".into();
        } else if cur_qty > 0 {
            let cur_val = cur_qty as f64 * sg.close_price;
            let per = sg.close_price * (1.0 + comm);
            let diff = (target_val - cur_val).max(0.0);
            let lots = ((diff / per) / 100.0).floor() as i64 * 100;
            if target_val <= 0.0 || cur_val >= target_val {
                row.kind = ActionKind::AlreadyHeld;
                row.reason = format!(
                    "已持有 {} 股（市值约 {} 元），已达到/超过目标 {} 元，无需加仓",
                    cur_qty,
                    fmt_yuan(cur_val),
                    fmt_yuan(target_val)
                );
            } else if lots < 100 {
                row.kind = ActionKind::BelowLot;
                row.reason = format!(
                    "已持有 {} 股但补仓不足最小手数：目标 {} 元 − 现市值约 {} 元 = {} 元，买不起 100 股（1 手约需 {} 元，含佣金）",
                    cur_qty,
                    fmt_yuan(target_val),
                    fmt_yuan(cur_val),
                    fmt_yuan(diff),
                    fmt_yuan(per * 100.0)
                );
            } else {
                row.kind = ActionKind::NoOrder;
                row.reason = format!(
                    "已持有 {} 股，理论可补 {} 股，但未生成买入委托（资金不足或现有调仓逻辑未触发）",
                    cur_qty, lots
                );
            }
        } else if target_val <= 0.0 {
            row.kind = ActionKind::NoTarget;
            row.reason = "目标权重/仓位为 0（Regime 降仓或空仓），未生成委托".into();
        } else {
            let per = sg.close_price * (1.0 + comm);
            let lots = ((target_val / per) / 100.0).floor() as i64 * 100;
            if lots < 100 {
                row.kind = ActionKind::BelowLot;
                row.reason = format!(
                    "低于最小手数：目标金额 {} 元（权重 {} × 总资产 {} 元）买不起 100 股（1 手约需 {} 元，含佣金），故未生成委托",
                    fmt_yuan(target_val),
                    fmt_pct_plain(sg.weight),
                    fmt_yuan(equity),
                    fmt_yuan(per * 100.0)
                );
            } else {
                row.kind = ActionKind::NoOrder;
                row.reason = format!(
                    "目标金额 {} 元，理论可买 {} 股，但未生成委托（资金不足或现有逻辑未触发）",
                    fmt_yuan(target_val),
                    lots
                );
            }
        }
        out.push(row);
    }
    out
}

/// 策略购买依据说明（固定规则来自 qpaper 引擎，不改变交易逻辑）。
pub(crate) fn strategy_basis(c: &PoolConfig) -> String {
    let filter = if c.market_filter.trim().is_empty() {
        "不择时".to_string()
    } else {
        format!("指数择时 {}（指数收盘 < SMA 时空仓）", c.market_filter)
    };
    let regime = match c.regime_overlay.as_str() {
        "hmm3_p50_zero" => "；HMM3 高波概率>0.5 时调仓日空仓",
        "hmm3_p50_half" => "；HMM3 高波概率>0.5 时调仓日半仓",
        _ => "",
    };
    let base = match c.strategy.as_str() {
        "b_all5" => format!(
            "B_all5 多因子打分（回看 {} 日，Top{}）：综合得分 = 5 因子加权，按得分从高到低取前 {} 只，等权目标权重 = 可用仓位 / {}",
            c.lookback, c.top, c.top, c.top
        ),
        "etf3" => format!(
            "ETF 三资产 40/30/30：沪深300ETF/中证500ETF/红利ETF 固定目标权重，每 {} 个交易日检查偏离并再平衡（{}）",
            c.rebalance, filter
        ),
        "cb_low" => format!(
            "可转债低价：按低价/溢价等规则打分取 Top{}，等权目标权重 = 可用仓位 / {}（每 {} 个交易日调仓）",
            c.top, c.top, c.rebalance
        ),
        "lowvol" | "microcap" | "momentum" | "reversal" => format!(
            "{}（回看 {} 日）：按策略因子排序取 Top{}，等权目标权重 = 可用仓位 / {}（每 {} 个交易日调仓）",
            strategy_display(&c.strategy),
            c.lookback,
            c.top,
            c.top,
            c.rebalance
        ),
        _ => format!("{}：取 Top{}，等权 / 可用仓位", strategy_display(&c.strategy), c.top),
    };
    format!(
        "{}；{}；{}；费用：佣金 {} / 最低 {} 元 / 印花税 {}（卖出）/ 过户费 {} / 滑点 {}bp。",
        base,
        filter,
        regime.trim_start_matches('；'),
        format!("万分之 {}", fmt_num(c.commission_rate * 10000.0, 2)),
        fmt_num(c.commission_min, 2),
        format!("千分之 {}", fmt_num(c.stamp_duty_rate * 1000.0, 2)),
        format!("万分之 {}", fmt_num(c.transfer_fee_rate * 10000.0, 2)),
        fmt_num(c.slippage_bps, 2)
    )
}

/// 从成交/未成交说明中提取原因类别（单测覆盖，页面用于分组摘要）。
pub(crate) fn reason_category(note: &str) -> &'static str {
    if note.contains("停牌") || note.contains("无开盘价") {
        "停牌/无开盘价"
    } else if note.contains("涨停") {
        "涨停不买"
    } else if note.contains("跌停") {
        "跌停不卖"
    } else if note.contains("T+1") || note.contains("可卖数量为 0") {
        "T+1 不可卖"
    } else if note.contains("资金不足") {
        "资金不足"
    } else if note.contains("最小手数") || note.contains("买不起 100 股") {
        "低于最小手数"
    } else if note.contains("已持有") || note.contains("已达到/超过目标") {
        "已持有达标"
    } else if note.contains("不在目标名单") || note.contains("清仓") {
        "调出名单清仓"
    } else if note.contains("超配") || note.contains("减仓") {
        "超配减仓"
    } else if note.contains("目标权重") || note.contains("目标金额") {
        "目标权重买入"
    } else if note.is_empty() {
        "未成交"
    } else {
        "其他原因"
    }
}

/// 页面聚合结果：KPI、最新调仓结果与各表共用，避免重复计算。
#[derive(Clone, Debug, Default)]
pub(crate) struct PoolInsight {
    pub stats: TradeStats,
    pub unrealized_pnl: f64,
    pub market_value: f64,
    pub total_equity: f64,
    pub total_return: f64,
    pub today_pnl: f64,
    pub latest_signal_date: String,
    pub latest_execute_date: String,
    pub headline: String,
    pub actions: Vec<ActionRow>,
    pub sells: Vec<ActionRow>,
    pub positions: Vec<PositionView>,
}

fn rebalance_headline(d: &PoolDetail, actions: &[ActionRow], sells: &[ActionRow]) -> String {
    let c = &d.summary.pool.config;
    if actions.is_empty() {
        if let Some(r) = d.runs.first() {
            let mut s = format!("最近执行日 {}：", r.trade_date);
            if !r.executed_signal_date.is_empty() {
                s.push_str(&format!("按信号日 {} 撮合，", r.executed_signal_date));
            }
            s.push_str(&format!(
                "委托 {} 笔、成交 {} 笔、未成交 {} 笔。",
                r.n_orders, r.n_filled, r.n_rejected
            ));
            if !r.new_signal_date.is_empty() {
                s.push_str(&format!(
                    "生成新信号 {}（详情窗口仅保留最近信号日名单，当前名单为空）。",
                    r.new_signal_date
                ));
            } else {
                s.push_str(&format!(
                    "非调仓日（每 {} 个交易日调仓：收盘选股 → 次日开盘撮合），无新信号。",
                    c.rebalance
                ));
            }
            return s;
        }
        return format!(
            "尚无调仓记录：将在起始日后的调仓日收盘选股（Top{}），次日开盘撮合。",
            c.top
        );
    }
    let sig_date = &actions[0].signal_date;
    let exec_date = actions
        .iter()
        .find(|a| !a.execute_date.is_empty() && a.execute_date != "-" && !a.execute_date.starts_with("待"))
        .map(|a| a.execute_date.clone())
        .unwrap_or_else(|| {
            if d.summary.pool.pending_signal_date == *sig_date {
                "下一交易日开盘（待撮合）".to_string()
            } else {
                "-".to_string()
            }
        });
    let n = actions.len();
    let bought: Vec<&ActionRow> = actions.iter().filter(|a| a.kind.is_bought()).collect();
    let pending = actions.iter().filter(|a| a.kind == ActionKind::Pending).count();
    let mut cats: Vec<(&'static str, usize)> = Vec::new();
    for a in actions.iter().filter(|a| a.kind.is_not_bought()) {
        let cat = reason_category(&a.reason);
        if let Some(e) = cats.iter_mut().find(|e| e.0 == cat) {
            e.1 += 1;
        } else {
            cats.push((cat, 1));
        }
    }
    cats.sort_by(|a, b| b.1.cmp(&a.1));
    let bought_amt: f64 = bought.iter().map(|a| a.amount).sum();
    let mut s = format!(
        "信号日 {}（收盘选股）→ 执行日 {}：目标 {} 只；已买入 {} 只（{} 只成交，合计 {} 元，占池 {}），未买入 {} 只，待撮合 {} 只。",
        sig_date,
        exec_date,
        n,
        bought.len(),
        bought.iter().filter(|a| a.kind == ActionKind::Bought).count(),
        fmt_yuan(bought_amt),
        fmt_pct_plain(if d.summary.total_equity > 0.0 { bought_amt / d.summary.total_equity } else { 0.0 }),
        actions.iter().filter(|a| a.kind.is_not_bought()).count(),
        pending
    );
    if !cats.is_empty() {
        s.push_str("未买入原因：");
        for (i, (cat, cnt)) in cats.iter().enumerate() {
            if i > 0 {
                s.push_str("、");
            }
            s.push_str(&format!("{} {} 只", cat, cnt));
        }
        s.push('。');
    }
    if !sells.is_empty() {
        let sold = sells.iter().filter(|a| matches!(a.kind, ActionKind::Sold | ActionKind::PartialSold)).count();
        s.push_str(&format!("另有卖出动作 {} 笔（成交 {} 笔）。", sells.len(), sold));
    }
    s
}

pub(crate) fn pool_insight(d: &PoolDetail) -> PoolInsight {
    let s = &d.summary;
    let stats = trade_stats(&d.trades);
    let unrealized_pnl: f64 = d.positions.iter().map(|p| p.unrealized_pnl).sum();
    let market_value: f64 = d.positions.iter().map(|p| p.market_value).sum();
    let actions = candidate_actions(d);
    let sells = sell_actions(d);
    let headline = rebalance_headline(d, &actions, &sells);
    let latest_execute_date = d
        .runs
        .first()
        .map(|r| r.trade_date.clone())
        .unwrap_or_default();
    PoolInsight {
        stats,
        unrealized_pnl,
        market_value,
        total_equity: s.total_equity,
        total_return: s.total_return,
        today_pnl: s.today_pnl,
        latest_signal_date: latest_signal_date(d),
        latest_execute_date,
        headline,
        actions,
        sells,
        positions: position_views(d),
    }
}

fn side_cn(side: &str) -> &'static str {
    if side == "buy" {
        "买入"
    } else {
        "卖出"
    }
}

fn trigger_cn(t: &str) -> &str {
    match t {
        "startup" => "启动",
        "data_sync" => "数据同步",
        "manual" => "手动",
        "cli" => "CLI",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool_detail() -> PoolDetail {
        let mut cfg = qpaper::PoolConfig::default();
        cfg.strategy = "b_all5".into();
        cfg.top = 2;
        cfg.lookback = 250;
        cfg.rebalance = 5;
        cfg.initial_capital = 10_000.0;
        let pool = qpaper::Pool {
            pool_id: "pool-001".into(),
            config: cfg,
            status: "running".into(),
            day_index: 2,
            last_date: "2026-12-29".into(),
            last_signal_date: "2026-12-28".into(),
            pending_signal_date: String::new(),
            cash: 9824.92,
            created_at: "2026-12-28 09:00:00".into(),
            updated_at: "2026-12-30 06:43:14".into(),
        };
        let mut s = qpaper::PoolSummary::default();
        s.pool = pool;
        s.total_equity = 9994.92;
        s.nav = 0.999492;
        s.total_return = -0.000508;
        s.today_pnl = -5.08;
        s.latest_nav_date = "2026-12-29".into();
        let sig = |rank: i32, symbol: &str, score: f64, weight: f64, close: f64| qpaper::SignalRow {
            pool_id: "pool-001".into(),
            signal_date: "2026-12-28".into(),
            rank_no: rank,
            symbol: symbol.into(),
            score,
            weight,
            close_price: close,
            created_at: "2026-12-28 15:00:00".into(),
        };
        let order = |id: &str, symbol: &str, side: &str, qty: i64, ref_price: f64, reason: &str| qpaper::OrderRow {
            order_id: id.into(),
            pool_id: "pool-001".into(),
            signal_date: "2026-12-28".into(),
            symbol: symbol.into(),
            side: side.into(),
            qty,
            ref_price,
            reason: reason.into(),
            created_at: "2026-12-28 15:01:00".into(),
        };
        let trade = |id: &str, oid: &str, symbol: &str, side: &str, qty: i64, price: f64, amount: f64, fee: f64, status: &str, note: &str| qpaper::TradeRow {
            trade_id: id.into(),
            order_id: oid.into(),
            pool_id: "pool-001".into(),
            signal_date: "2026-12-28".into(),
            trade_date: "2026-12-29".into(),
            symbol: symbol.into(),
            side: side.into(),
            qty,
            price,
            amount,
            fee,
            status: status.into(),
            note: note.into(),
            created_at: "2026-12-29 09:30:00".into(),
        };
        PoolDetail {
            summary: s,
            nav: vec![],
            positions: vec![qpaper::PositionRow {
                pool_id: "pool-001".into(),
                symbol: "002936.XSHE".into(),
                qty: 100,
                available: 100,
                avg_cost: 1.75085,
                last_price: 1.70,
                market_value: 170.0,
                unrealized_pnl: -5.08,
                updated_date: "2026-12-29".into(),
            }],
            orders: vec![
                order("o1", "002936.XSHE", "buy", 100, 1.70, "目标权重 2.0%（200 元）"),
                order("o2", "000589.XSHE", "buy", 100, 3.92, "目标权重 2.0%（200 元）"),
                order("o3", "600000.XSHG", "buy", 200, 10.0, "目标权重 20.0%（2000 元）"),
                order("o4", "000001.XSHE", "sell", 100, 11.0, "调出目标名单，清仓"),
            ],
            trades: vec![
                trade("t1", "o1", "002936.XSHE", "buy", 100, 1.70085, 170.085, 5.0, "filled", ""),
                trade("t2", "o3", "600000.XSHG", "buy", 100, 10.0, 1000.0, 5.0, "filled", "资金不足，部分成交 100 / 200 股"),
                trade("t3", "o4", "000001.XSHE", "sell", 0, 11.0, 0.0, 0.0, "rejected", "跌停不卖（开盘价 11.00）"),
            ],
            signals: vec![
                sig(1, "002936.XSHE", 1.2298, 0.02, 1.70),
                sig(2, "000589.XSHE", 1.35699, 0.02, 3.92),
                sig(3, "000001.XSHE", 1.2, 0.01, 1.70),
            ],
            runs: vec![qpaper::RunRow {
                pool_id: "pool-001".into(),
                trade_date: "2026-12-29".into(),
                executed_signal_date: "2026-12-28".into(),
                new_signal_date: String::new(),
                n_orders: 1,
                n_filled: 1,
                n_rejected: 0,
                nav: 0.999492,
                equity: 9994.92,
                cash: 9824.92,
                secs: 0.1,
                data_source: "db".into(),
                created_at: "2026-12-30 06:43:14".into(),
                regime_state: "off".into(),
                regime_p_high: 0.0,
                regime_asof: String::new(),
                target_exposure: 1.0,
                regime_note: String::new(),
            }],
        }
    }

    #[test]
    fn trade_stats_tracks_cost_realized_and_fees() {
        let d = pool_detail();
        let s = trade_stats(&d.trades);
        assert_eq!(s.n_filled, 2);
        assert_eq!(s.n_rejected, 1);
        assert!((s.fees - 10.0).abs() < 1e-9);
        assert!((s.buy_amount - 1170.085).abs() < 1e-6);
        // 卖出 100@2.0 金额 200、费 5：已实现 = (200-5) - 1.75085*100 = 19.915
        let mut trades = d.trades.clone();
        trades.push(qpaper::TradeRow {
            trade_id: "t9".into(),
            order_id: "o9".into(),
            pool_id: "pool-001".into(),
            signal_date: "2026-12-28".into(),
            trade_date: "2026-12-30".into(),
            symbol: "002936.XSHE".into(),
            side: "sell".into(),
            qty: 100,
            price: 2.0,
            amount: 200.0,
            fee: 5.0,
            status: "filled".into(),
            note: String::new(),
            created_at: "2026-12-30 09:30:00".into(),
        });
        let s = trade_stats(&trades);
        assert!((s.realized_pnl - 19.915).abs() < 1e-6);
        assert!((s.fees - 15.0).abs() < 1e-9);
    }

    #[test]
    fn candidate_actions_cover_bought_below_lot_and_held() {
        let d = pool_detail();
        let rows = candidate_actions(&d);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].symbol, "002936.XSHE");
        assert_eq!(rows[0].kind, ActionKind::Bought);
        assert_eq!(rows[0].kind.label(), "已买入");
        assert!((rows[0].amount - 170.085).abs() < 1e-6);
        assert!(rows[0].basis.contains("B_all5 多因子"));
        assert!(rows[0].basis.contains("目标权重 2.00%"));
        assert_eq!(rows[1].symbol, "000589.XSHE");
        assert_eq!(rows[1].kind, ActionKind::Pending);
        assert_eq!(rows[1].kind.label(), "待撮合");
        assert!(rows[1].reason.contains("待下一交易日开盘"));
        assert_eq!(rows[2].symbol, "000001.XSHE");
        assert_eq!(rows[2].kind, ActionKind::BelowLot);
        assert!(rows[2].kind.label().contains("未买入"));
        assert!(rows[2].reason.contains("低于最小手数"));
        assert!(rows[2].reason.contains("100 股"));
        // 000001.XSHE 已持仓 100 股？该池持仓只有 002936；改为把信号换成 002936 权重 1% 验证已持有。
        let mut d2 = d.clone();
        d2.orders.clear();
        d2.trades.clear();
        d2.signals[0].weight = 0.01;
        let rows = candidate_actions(&d2);
        assert_eq!(rows[0].kind, ActionKind::AlreadyHeld);
        assert_eq!(rows[0].kind.label(), "未买入（已持有）");
        assert!(rows[0].reason.contains("已持有 100 股"));
    }

    #[test]
    fn candidate_actions_explain_pending_and_no_target() {
        let mut d = pool_detail();
        d.orders.clear();
        d.trades.clear();
        d.summary.pool.pending_signal_date = "2026-12-28".into();
        d.signals[2].weight = 0.0;
        let rows = candidate_actions(&d);
        assert_eq!(rows[0].kind, ActionKind::BelowLot);
        assert_eq!(rows[2].kind, ActionKind::NoTarget);
        assert!(rows[2].reason.contains("目标权重/仓位为 0"));
    }

    #[test]
    fn order_and_sell_actions_explain_status() {
        let d = pool_detail();
        let rows = order_action_rows(&d);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].kind, ActionKind::Bought);
        assert_eq!(rows[0].execute_date, "2026-12-29");
        assert_eq!(rows[1].kind, ActionKind::Pending); // 已报委托但尚未撮合
        assert_eq!(rows[2].kind, ActionKind::PartialBought);
        assert_eq!(rows[2].kind.label(), "部分买入");
        assert!(rows[2].reason.contains("部分成交"));
        assert_eq!(rows[3].kind, ActionKind::SellRejected);
        assert_eq!(rows[3].kind.label(), "未卖出");
        assert!(rows[3].reason.contains("跌停不卖"));
        let sells = sell_actions(&d);
        assert_eq!(sells.len(), 1);
        assert_eq!(sells[0].symbol, "000001.XSHE");
    }

    #[test]
    fn strategy_basis_and_reason_category_cover_known_cases() {
        let d = pool_detail();
        let basis = strategy_basis(&d.summary.pool.config);
        assert!(basis.contains("B_all5 多因子"));
        assert!(basis.contains("Top2"));
        let mut c = qpaper::PoolConfig::default();
        c.strategy = "etf3".into();
        assert!(strategy_basis(&c).contains("ETF 三资产"));
        assert_eq!(reason_category("涨停不买（开盘价 11.00）"), "涨停不买");
        assert_eq!(reason_category("停牌/无开盘价，无法成交"), "停牌/无开盘价");
        assert_eq!(reason_category("资金不足，部分成交 100 / 200 股"), "资金不足");
        assert_eq!(reason_category("目标权重 2.0%（200 元）"), "目标权重买入");
        assert_eq!(reason_category("调出目标名单，清仓"), "调出名单清仓");
        assert_eq!(reason_category(""), "未成交");
        assert_eq!(reason_category("未知说明"), "其他原因");
    }

    #[test]
    fn position_views_show_cost_basis_and_trade() {
        let d = pool_detail();
        let views = position_views(&d);
        assert_eq!(views.len(), 1);
        let v = &views[0];
        assert_eq!(v.symbol, "002936.XSHE");
        assert_eq!(v.qty, 100);
        assert!((v.market_value - 170.0).abs() < 1e-9);
        assert!((v.unrealized_pnl + 5.08).abs() < 1e-9);
        assert!((v.pnl_pct + 5.08 / 175.085).abs() < 1e-9);
        assert!((v.weight_pct - 170.0 / 9994.92).abs() < 1e-9);
        assert!(v.buy_info.contains("买入 @1.701"));
        assert!(v.buy_info.contains("100 股"));
        assert!(v.basis.contains("排名 1"));
    }
}
