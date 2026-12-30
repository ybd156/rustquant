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
                ui.columns(5, |cols| {
                    kpi_card(
                        &mut cols[0],
                        "总资产(元)",
                        &fmt_money(s.total_equity),
                        TEXT,
                        &format!("现金 {}", fmt_money(p.cash)),
                    );
                    kpi_card(
                        &mut cols[1],
                        "收益率",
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
                        "净值",
                        &fmt_num(s.nav, 4),
                        TEXT,
                        &format!("{} {}", bench_name, fmt_num(s.bench_nav, 4)),
                    );
                    kpi_card(
                        &mut cols[4],
                        "持仓 / 账本",
                        &format!("{} 只", s.n_positions),
                        TEXT,
                        &format!(
                            "委托 {} · 成交 {} · 净值 {} 日",
                            s.n_orders, s.n_trades, s.n_nav
                        ),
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
                        if d.positions.is_empty() {
                            ui.label(
                                RichText::new("当前空仓（尚未建仓，或指数择时触发空仓）。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            let mut total_mv = 0.0;
                            let mut total_pnl = 0.0;
                            egui::Grid::new("paper_pos_grid")
                                .num_columns(8)
                                .spacing([14.0, 6.0])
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
                                        "更新日",
                                    ] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for pos in &d.positions {
                                        total_mv += pos.market_value;
                                        total_pnl += pos.unrealized_pnl;
                                        let pct = if pos.avg_cost > 0.0 && pos.qty > 0 {
                                            pos.unrealized_pnl / (pos.avg_cost * pos.qty as f64)
                                        } else {
                                            0.0
                                        };
                                        ui.label(mono(&pos.symbol, FS_SMALL, TEXT));
                                        ui.label(mono(format!("{}", pos.qty), FS_SMALL, TEXT));
                                        ui.label(mono(format!("{}", pos.available), FS_SMALL, MUTED));
                                        ui.label(mono(fmt_num(pos.avg_cost, 3), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_num(pos.last_price, 3), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_yuan(pos.market_value), FS_SMALL, TEXT));
                                        ui.label(mono(
                                            format!(
                                                "{} ({})",
                                                fmt_signed_money(pos.unrealized_pnl),
                                                fmt_pct(pct)
                                            ),
                                            FS_SMALL,
                                            sign_color(pos.unrealized_pnl),
                                        ));
                                        ui.label(mono(&pos.updated_date, FS_MICRO, FAINT));
                                        ui.end_row();
                                    }
                                });
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!(
                                    "合计市值 {} 元 · 浮动盈亏 {} 元",
                                    fmt_yuan(total_mv),
                                    fmt_signed_money(total_pnl)
                                ))
                                .size(FS_SMALL)
                                .color(MUTED),
                            );
                        }
                    }
                    1 => {
                        if d.orders.is_empty() {
                            ui.label(
                                RichText::new("尚无委托：调仓日收盘后会按目标名单生成委托，次日开盘撮合。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            let tmap: HashMap<&str, &qpaper::TradeRow> = d
                                .trades
                                .iter()
                                .map(|t| (t.order_id.as_str(), t))
                                .collect();
                            egui::Grid::new("paper_orders_grid")
                                .num_columns(7)
                                .spacing([12.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        "信号日",
                                        "代码",
                                        "方向",
                                        "数量(股)",
                                        "参考价",
                                        "状态",
                                        "原因",
                                    ] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for o in &d.orders {
                                        let (st, col) = match tmap.get(o.order_id.as_str()) {
                                            Some(t) if t.status == "filled" => (
                                                format!("已成交 @{}", fmt_num(t.price, 3)),
                                                sign_color(1.0),
                                            ),
                                            Some(t) => (
                                                format!(
                                                    "未成交{}",
                                                    if t.note.is_empty() {
                                                        String::new()
                                                    } else {
                                                        format!("：{}", t.note)
                                                    }
                                                ),
                                                UP,
                                            ),
                                            None => ("待撮合".to_string(), MUTED),
                                        };
                                        ui.label(mono(&o.signal_date, FS_SMALL, MUTED));
                                        ui.label(mono(&o.symbol, FS_SMALL, TEXT));
                                        ui.label(RichText::new(side_cn(&o.side)).size(FS_SMALL).color(if o.side == "buy" { UP } else { DOWN }));
                                        ui.label(mono(format!("{}", o.qty), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_num(o.ref_price, 3), FS_SMALL, MUTED));
                                        ui.label(RichText::new(st).size(FS_SMALL).color(col));
                                        ui.label(RichText::new(&o.reason).size(FS_MICRO).color(MUTED));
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
                            egui::Grid::new("paper_trades_grid")
                                .num_columns(9)
                                .spacing([12.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in [
                                        "成交日",
                                        "信号日",
                                        "代码",
                                        "方向",
                                        "数量(股)",
                                        "价格",
                                        "金额(元)",
                                        "费用(元)",
                                        "状态",
                                    ] {
                                        th(ui, h);
                                    }
                                    ui.end_row();
                                    for t in &d.trades {
                                        let filled = t.status == "filled";
                                        ui.label(mono(&t.trade_date, FS_SMALL, MUTED));
                                        ui.label(mono(&t.signal_date, FS_MICRO, FAINT));
                                        ui.label(mono(&t.symbol, FS_SMALL, TEXT));
                                        ui.label(RichText::new(side_cn(&t.side)).size(FS_SMALL).color(if t.side == "buy" { UP } else { DOWN }));
                                        ui.label(mono(format!("{}", t.qty), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_num(t.price, 3), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_yuan(t.amount), FS_SMALL, TEXT));
                                        ui.label(mono(fmt_yuan(t.fee), FS_SMALL, MUTED));
                                        ui.label(
                                            RichText::new(if filled {
                                                "已成交".to_string()
                                            } else {
                                                format!("未成交：{}", t.note)
                                            })
                                            .size(FS_SMALL)
                                            .color(if filled { TEXT } else { UP }),
                                        );
                                        ui.end_row();
                                    }
                                });
                        }
                    }
                    3 => {
                        if d.signals.is_empty() {
                            ui.label(
                                RichText::new("尚无信号：调仓日收盘后按当时可得数据打分，生成等权目标名单（权重 = 1/top）。")
                                    .size(FS_SMALL)
                                    .color(MUTED),
                            );
                        } else {
                            ui.label(
                                RichText::new(format!(
                                    "最近信号日 {} 的目标名单（等权）；若「待撮合信号」非空，将在下一交易日开盘按名单撮合。",
                                    d.signals[0].signal_date
                                ))
                                .size(FS_SMALL)
                                .color(MUTED),
                            );
                            ui.add_space(6.0);
                            egui::Grid::new("paper_sig_grid")
                                .num_columns(6)
                                .spacing([14.0, 6.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in ["信号日", "排名", "代码", "得分", "权重", "收盘价"] {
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
