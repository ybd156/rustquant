//! 滚动样本外验证（walk-forward）与「预测账本」。
//!
//! 口径（严格无未来函数）：
//! 1) **预测**：每个调仓日收盘后，只用当日及之前的数据（`StrategyKind::select_scored`）生成
//!    top N 名单、得分、所用参数与数据截止日，追加进账本。同一日期的预测只写一次，已存在
//!    的记录永远不被后续重算覆盖。
//! 2) **验证**：新交易日数据到位后，对已到期的预测自动结算：T+1 开盘买入（涨停视为买不进）、
//!    持有到下一调仓日开盘卖出（跌停/停牌顺延），记录实际收益、是否命中、横截面 Spearman IC、
//!    相对沪深 300 超额。评分只追加，不改写过去的预测。
//! 3) **改进**：每折只用训练窗口（截至 test_start 前最后一个交易日）评估候选参数网格，按
//!    Sharpe 选出训练期最优参数；该参数原样用于下一段未见过的测试窗口（样本外）。训练窗口
//!    包含上一折测试期的真实结果，因此「上一折参数在新一折表现如何」会被自然纳入改进。
//! 4) **版本**：账本按数据版本落盘为 `ledger_vNNNN.json`；重算只追加新版本（保留旧版本与
//!    旧预测/旧评分），不改写任何历史记录。

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use qcore::{format_date, parse_date, Date, FeeConfig, Metrics};
use qdata::ext::CbBar;
use qdata::Store;
use serde::{Deserialize, Serialize};

use crate::backtest::{run, run_with_selector, BacktestConfig};
use crate::market::{MarketData, Series};
use crate::selflearn::{
    learn_arms, update_weights, ArmPerf, LearnArm, LearnFoldStat, LearnSummary, LearnYearRow, Obs,
    WeightPolicy, WeightSnapshot,
};
use crate::strategy::{BoardFilter, SelectParams, StrategyKind};
use crate::strategy_b::{
    cb_select_at, load_ext_dates, parse_factors, run_cb_bars, BAll5Selector, CbConfig,
    DEFAULT_FACTORS,
};

pub const SCHEMA: &str = "rustquant.walkforward.v1";
pub const BENCH_CODE: &str = "000300.SH";
/// 结算口径版本：递增后 `advance_with` 会对已有账本按新口径重新结算（T+1 可买/可卖约束、
/// 卖出跌停/停牌顺延），并据此重算自学习权重与汇总。
pub const SETTLE_VERSION: u32 = 2;
/// 跌停/停牌无法卖出时最多顺延的交易日数（与 intraday 回撤口径一致）。
pub const SELL_DELAY_MAX_DAYS: usize = 5;

fn fin(x: f64) -> f64 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

fn opt_fin(x: f64) -> Option<f64> {
    if x.is_finite() {
        Some(x)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 配置
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WfConfig {
    /// 训练年数（默认 3）
    pub train_years: i32,
    /// 测试年数（默认 1）
    pub test_years: i32,
    /// 步长年数（默认 1）
    pub step_years: i32,
    /// 第一个测试窗口的起始年份（默认 2014）
    pub start_year: i32,
    /// 候选参数网格
    pub grid: Vec<Candidate>,
    /// 选股过滤
    pub board: String,
    pub min_amount: f64,
    pub min_list_days: i32,
    pub exclude_st: bool,
    /// 费用
    pub commission_rate: f64,
    pub stamp_duty_rate: f64,
    pub transfer_fee_rate: f64,
    pub slippage_bps: f64,
    /// 资金池标识（账本按 pool 区分；t14 虚拟资金池直接复用）
    #[serde(default = "default_pool_id")]
    pub pool_id: String,
    /// 资金池展示名
    #[serde(default = "default_pool_name")]
    pub pool_name: String,
    /// 资金池初始资金
    #[serde(default = "default_initial_capital")]
    pub initial_capital: f64,
    /// 是否把 B_all5 多因子与可转债低价轮动纳入候选网格与自学习臂（默认 true；
    /// 没有扩展数据时自动跳过）
    #[serde(default = "default_true")]
    pub include_ext: bool,
    /// 自学习权重规则（默认 Equal；EwmaExcess / EwmaIc 为 shadow 候选，需过晋升门）
    #[serde(default)]
    pub policy: WeightPolicy,
}

pub fn default_true() -> bool {
    true
}

pub fn default_pool_id() -> String {
    "walkforward".into()
}

pub fn default_pool_name() -> String {
    "滚动验证·预测账本".into()
}

pub fn default_initial_capital() -> f64 {
    1_000_000.0
}

impl Default for WfConfig {
    fn default() -> Self {
        Self {
            train_years: 3,
            test_years: 1,
            step_years: 1,
            start_year: 2014,
            grid: build_grid(10, false),
            board: "main".into(),
            min_amount: 50_000_000.0,
            min_list_days: 120,
            exclude_st: true,
            commission_rate: 0.0003,
            stamp_duty_rate: 0.0005,
            transfer_fee_rate: 0.00001,
            slippage_bps: 5.0,
            pool_id: default_pool_id(),
            pool_name: default_pool_name(),
            initial_capital: default_initial_capital(),
            include_ext: true,
            policy: WeightPolicy::Equal,
        }
    }
}

impl WfConfig {
    pub fn fee(&self) -> FeeConfig {
        FeeConfig {
            commission_rate: self.commission_rate,
            commission_min: 5.0,
            stamp_duty_rate: self.stamp_duty_rate,
            transfer_fee_rate: self.transfer_fee_rate,
            slippage_bps: self.slippage_bps,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    /// lowvol / microcap / momentum / reversal
    pub strategy: String,
    pub lookback: usize,
    pub top: usize,
    pub rebalance: usize,
}

impl Candidate {
    pub fn label(&self) -> String {
        format!("{} lb{} top{} rb{}", self.strategy, self.lookback, self.top, self.rebalance)
    }
}

impl Default for Candidate {
    fn default() -> Self {
        Self {
            strategy: "lowvol".into(),
            lookback: 120,
            top: 10,
            rebalance: 10,
        }
    }
}

// ---------------------------------------------------------------------------
// 资金池（t14 虚拟资金池复用）：按 pool_id 区分，所有事件只追加、不改写
// ---------------------------------------------------------------------------

/// 资金池静态描述：pool_id + 策略/参数 + 初始资金。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PoolInfo {
    pub pool_id: String,
    pub name: String,
    /// 策略标识：滚动选参池为 "walkforward"，虚拟资金池可填具体策略名
    pub strategy: String,
    /// 当前生效参数（最近一折选中的参数；无折时为网格首组）
    pub params: Candidate,
    pub initial_capital: f64,
    /// 建池时的数据日期
    pub created_date: String,
}

impl Default for PoolInfo {
    fn default() -> Self {
        Self {
            pool_id: String::new(),
            name: String::new(),
            strategy: String::new(),
            params: Candidate::default(),
            initial_capital: 0.0,
            created_date: String::new(),
        }
    }
}

/// 每日净值点（append-only，按日期唯一；只追加新日期，不改写旧点）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NavPoint {
    pub date: String,
    pub nav: f64,
    pub bench_nav: f64,
    /// 来源：walkforward | paper
    pub source: String,
}

/// 资金池委托（append-only；t13 不产生，t14 虚拟资金池追加）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PoolOrder {
    pub order_id: String,
    pub pool_id: String,
    pub date: String,
    pub symbol: String,
    /// buy | sell
    pub side: String,
    pub qty: f64,
    pub ref_price: f64,
    pub note: String,
}

/// 资金池成交（append-only；t13 不产生，t14 虚拟资金池追加）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PoolFill {
    pub order_id: String,
    pub pool_id: String,
    pub date: String,
    pub symbol: String,
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub fee: f64,
    pub note: String,
}

/// 候选参数网格：4 策略 × lookback{60,120,250} × top{10,20} × rebalance{5,10}。
/// `compact` 为 true 时裁剪为 4 策略 × lookback{120,250} × top{10,20} × rebalance{10}（16 组）。
pub fn build_grid(top: usize, compact: bool) -> Vec<Candidate> {
    let lookbacks: &[usize] = if compact { &[120, 250] } else { &[60, 120, 250] };
    let rebalances: &[usize] = if compact { &[10] } else { &[5, 10] };
    let tops: Vec<usize> = if compact {
        vec![top.max(1)]
    } else {
        let mut v = vec![10usize, 20usize];
        v.retain(|x| *x != top);
        v.insert(0, top.max(1));
        v.sort();
        v.dedup();
        v
    };
    let mut out = Vec::new();
    for strategy in ["lowvol", "microcap", "momentum", "reversal"] {
        for &lb in lookbacks {
            for &t in &tops {
                for &rb in rebalances {
                    out.push(Candidate {
                        strategy: strategy.to_string(),
                        lookback: lb,
                        top: t,
                        rebalance: rb,
                    });
                }
            }
        }
    }
    // 扩展候选（t23）：B_all5 多因子（top50 / 20 日调仓）与可转债低价轮动（top20 / 20 日调仓）
    out.push(Candidate {
        strategy: "ball5".into(),
        lookback: 0,
        top: 50,
        rebalance: 20,
    });
    out.push(Candidate {
        strategy: "cb_low".into(),
        lookback: 0,
        top: 20,
        rebalance: 20,
    });
    out
}

// ---------------------------------------------------------------------------
// 账本结构
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DataVersion {
    pub data_dir: String,
    pub last_date: String,
    pub n_days: usize,
    pub n_symbols: usize,
}

impl Default for DataVersion {
    fn default() -> Self {
        Self {
            data_dir: String::new(),
            last_date: String::new(),
            n_days: 0,
            n_symbols: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub rank: usize,
    pub symbol: String,
    pub score: f64,
    pub weight: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PickResult {
    pub symbol: String,
    pub score: f64,
    /// 实际收益（T+1 开盘买入 → 下一调仓日开盘卖出）；无法成交时为 null
    pub ret: Option<f64>,
    pub hit: Option<bool>,
    pub tradable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settlement {
    pub buy_date: String,
    pub sell_date: String,
    pub hold_days: usize,
    /// 组合平均收益
    pub ret: f64,
    pub bench_ret: f64,
    /// ret - bench_ret
    pub excess: f64,
    /// top N 中正收益占比
    pub hit_rate: f64,
    /// 预测得分与实际收益的 Spearman 秩相关（n<3 时为 null）
    pub ic: Option<f64>,
    pub n_picks: usize,
    pub n_valid: usize,
    pub n_tradable: usize,
    /// 实际参与收益/命中率/IC 聚合的股票数（可买可卖口径；无可用时退回全部有报价股票）
    #[serde(default)]
    pub n_used: usize,
    pub beat_bench: bool,
    /// 结算时所用的最新数据日
    pub settled_at_data_date: String,
    pub picks: Vec<PickResult>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prediction {
    /// 所属资金池（t14 复用：同一账本按 pool_id 区分）
    #[serde(default)]
    pub pool_id: String,
    pub predict_date: String,
    pub data_cutoff: String,
    pub fold_id: usize,
    pub params: Candidate,
    pub picks: Vec<Pick>,
    /// pending | settled
    pub status: String,
    pub settlement: Option<Settlement>,
    /// 自学习臂 id（t23：仅 `learn_predictions` 使用；折预测为空串）
    #[serde(default)]
    pub arm_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CandidateScore {
    pub candidate: Candidate,
    pub score: f64,
    pub total_return: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoldRecord {
    /// 所属资金池
    #[serde(default)]
    pub pool_id: String,
    pub fold_id: usize,
    pub train_start: String,
    pub train_end: String,
    pub test_start: String,
    pub test_end: String,
    pub selected: Candidate,
    pub train_score: f64,
    pub train_return: f64,
    pub train_sharpe: f64,
    pub train_max_drawdown: f64,
    pub candidates_tried: usize,
    pub top_candidates: Vec<CandidateScore>,
    /// 上一折选中的参数（用于参数演化）
    pub prev_selected: Option<Candidate>,
    /// 上一折参数在本折测试窗口的表现（样本外）
    pub prev_test_return: Option<f64>,
    pub prev_test_sharpe: Option<f64>,
    /// 本折选中参数在本折测试窗口的表现
    pub cur_test_return: Option<f64>,
    pub cur_test_sharpe: Option<f64>,
    /// 换参数后本折测试期收益是否高于上一折参数（改进是否有效）
    pub switch_improved: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CurvePoint {
    pub date: String,
    pub nav: f64,
    pub bench_nav: f64,
    /// 扣费净口径净值（未启用净口径的旧账本为 0）
    #[serde(default)]
    pub net_nav: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FoldStat {
    pub fold_id: usize,
    pub train_start: String,
    pub train_end: String,
    pub test_start: String,
    pub test_end: String,
    pub selected: Candidate,
    pub n_predictions: usize,
    pub n_settled: usize,
    pub total_return: f64,
    pub cagr: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
    pub bench_return: f64,
    pub excess: f64,
    pub hit_rate: f64,
    pub ic: Option<f64>,
    pub beat_bench: bool,
    pub beat_rate: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct YearRow {
    pub year: i32,
    pub ret: f64,
    pub bench_ret: f64,
    pub excess: f64,
    /// 扣费净口径年度收益
    #[serde(default)]
    pub net_ret: f64,
    /// 扣费净口径超额（净收益 − 基准收益）
    #[serde(default)]
    pub net_excess: f64,
    pub hit_rate: f64,
    pub ic: Option<f64>,
    pub n: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamEvolution {
    pub fold_id: usize,
    pub selected: Candidate,
    pub prev_selected: Option<Candidate>,
    pub prev_test_return: Option<f64>,
    pub prev_test_sharpe: Option<f64>,
    pub cur_test_return: Option<f64>,
    pub cur_test_sharpe: Option<f64>,
    pub switch_improved: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WfSummary {
    pub oos_start: Option<String>,
    pub oos_end: Option<String>,
    pub n_folds: usize,
    pub n_predictions: usize,
    pub n_settled: usize,
    pub n_pending: usize,
    pub total_return: f64,
    pub cagr: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
    pub calmar: f64,
    pub bench_total_return: f64,
    pub bench_cagr: f64,
    pub excess_total: f64,
    pub excess_cagr: f64,
    /// 胜基准比例（结算次数中跑赢沪深300的比例）
    pub beat_rate: f64,
    pub avg_hit_rate: f64,
    pub avg_ic: Option<f64>,
    /// 扣费净口径（每次预测按换手估算双边成本：佣金+过户费+印花税+滑点）
    #[serde(default)]
    pub net_total_return: f64,
    #[serde(default)]
    pub net_cagr: f64,
    #[serde(default)]
    pub net_sharpe: f64,
    #[serde(default)]
    pub net_max_drawdown: f64,
    #[serde(default)]
    pub net_calmar: f64,
    #[serde(default)]
    pub net_excess_total: f64,
    #[serde(default)]
    pub net_excess_cagr: f64,
    /// 年均费用拖累（毛年化 − 净年化）
    #[serde(default)]
    pub fee_drag_cagr: f64,
    /// 平均单期换手（单边权重变动之和，0..1）
    #[serde(default)]
    pub avg_turnover: f64,
    /// 参与 OOS 拼接的期数（折边界重叠已去重）
    #[serde(default)]
    pub n_periods: usize,
    /// 折边界重叠被截断（不计入重复覆盖）的期数
    #[serde(default)]
    pub n_overlap_truncated: usize,
    pub curve: Vec<CurvePoint>,
    pub yearly: Vec<YearRow>,
    pub fold_stats: Vec<FoldStat>,
    pub param_evolution: Vec<ParamEvolution>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    pub schema: String,
    pub version: u32,
    pub parent_version: Option<u32>,
    pub config: WfConfig,
    pub data_version: DataVersion,
    /// 资金池描述（pool_id + 策略/参数 + 初始资金）
    #[serde(default)]
    pub pool: PoolInfo,
    pub folds: Vec<FoldRecord>,
    pub predictions: Vec<Prediction>,
    /// 每日净值（append-only，只补新日期）
    #[serde(default)]
    pub pool_nav: Vec<NavPoint>,
    /// 委托记录（append-only；t14 虚拟资金池追加）
    #[serde(default)]
    pub orders: Vec<PoolOrder>,
    /// 成交记录（append-only；t14 虚拟资金池追加）
    #[serde(default)]
    pub fills: Vec<PoolFill>,
    pub summary: WfSummary,
    /// 自学习权重规则（t23；旧版本缺省为 Equal）
    #[serde(default)]
    pub policy: WeightPolicy,
    /// 自学习臂预测（append-only；t23）
    #[serde(default)]
    pub learn_predictions: Vec<Prediction>,
    /// 学习组合（共识信号）预测：`arm_id = "composite"` 为按权重合成，`"composite_eq"` 为
    /// 各核心臂等权的基线（append-only；t23）
    #[serde(default)]
    pub composite_predictions: Vec<Prediction>,
    /// 权重快照（append-only，只在权重变化时追加；t23）
    #[serde(default)]
    pub weights: Vec<WeightSnapshot>,
    /// 自学习闭环汇总（派生；t23）
    #[serde(default)]
    pub learn_summary: LearnSummary,
    /// 结算口径版本（旧账本缺省为 0，低版本会在 `advance_with` 中重新结算）
    #[serde(default)]
    pub settle_version: u32,
}

impl Ledger {
    pub fn new(cfg: &WfConfig, dv: &DataVersion) -> Self {
        let pool = PoolInfo {
            pool_id: cfg.pool_id.clone(),
            name: cfg.pool_name.clone(),
            strategy: "walkforward".into(),
            params: cfg.grid.first().cloned().unwrap_or_default(),
            initial_capital: cfg.initial_capital,
            created_date: String::new(),
        };
        Self {
            schema: SCHEMA.to_string(),
            version: 0,
            parent_version: None,
            config: cfg.clone(),
            data_version: dv.clone(),
            pool,
            folds: Vec::new(),
            predictions: Vec::new(),
            pool_nav: Vec::new(),
            orders: Vec::new(),
            fills: Vec::new(),
            summary: WfSummary::default(),
            policy: cfg.policy.clone(),
            learn_predictions: Vec::new(),
            composite_predictions: Vec::new(),
            weights: Vec::new(),
            learn_summary: LearnSummary::default(),
            settle_version: SETTLE_VERSION,
        }
    }
}

/// 两份账本是否存在会影响落盘的内容差异（忽略 version/parent_version；数据版本只比较
/// last_date/n_days/n_symbols，忽略 data_dir 写法；summary 变化也算变化，口径修复可落盘）。
pub fn ledger_changed(old: &Ledger, new: &Ledger) -> bool {
    let same_data = old.data_version.last_date == new.data_version.last_date
        && old.data_version.n_days == new.data_version.n_days
        && old.data_version.n_symbols == new.data_version.n_symbols;
    old.folds != new.folds
        || old.predictions != new.predictions
        || !same_data
        || old.config != new.config
        || old.pool != new.pool
        || old.pool_nav != new.pool_nav
        || old.orders != new.orders
        || old.fills != new.fills
        || old.summary != new.summary
        || old.policy != new.policy
        || old.learn_predictions != new.learn_predictions
        || old.composite_predictions != new.composite_predictions
        || old.weights != new.weights
        || old.learn_summary != new.learn_summary
        || old.settle_version != new.settle_version
    }

// ---------------------------------------------------------------------------
// 基础工具
// ---------------------------------------------------------------------------

fn calendar_of(md: &MarketData) -> Vec<Date> {
    md.day_symbols.keys().copied().collect()
}

fn index_close_on_or_before(md: &MarketData, code: &str, date: Date) -> Option<f64> {
    let s = md.index.get(code)?;
    let p = s.partition_point(|x| x.0 <= date);
    if p == 0 {
        None
    } else {
        Some(s[p - 1].1)
    }
}

fn adj_close_on_or_before(s: &Series, date: Date) -> Option<f64> {
    let idx = match s.dates.binary_search(&date) {
        Ok(i) => i,
        Err(0) => return None,
        Err(i) => i - 1,
    };
    s.adj_close
        .get(idx)
        .copied()
        .filter(|v| *v > 0.0)
        .or_else(|| s.close.get(idx).copied().filter(|v| *v > 0.0))
}

/// 平均秩（处理并列）。
fn ranks(v: &[f64]) -> Vec<f64> {
    let n = v.len();
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| v[a].partial_cmp(&v[b]).unwrap_or(std::cmp::Ordering::Equal));
    let mut r = vec![0.0; n];
    let mut i = 0usize;
    while i < n {
        let mut j = i + 1;
        while j < n && (v[idx[j]] - v[idx[i]]).abs() <= 1e-15 {
            j += 1;
        }
        let avg = ((i + 1) as f64 + j as f64) / 2.0;
        for k in i..j {
            r[idx[k]] = avg;
        }
        i = j;
    }
    r
}

/// Spearman 秩相关（对平均秩做 Pearson）。n < 3 或零方差返回 None。
pub fn spearman(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let n = xs.len().min(ys.len());
    if n < 3 {
        return None;
    }
    let rx = ranks(&xs[..n]);
    let ry = ranks(&ys[..n]);
    let mx = rx.iter().sum::<f64>() / n as f64;
    let my = ry.iter().sum::<f64>() / n as f64;
    let mut cov = 0.0;
    let mut vx = 0.0;
    let mut vy = 0.0;
    for i in 0..n {
        let dx = rx[i] - mx;
        let dy = ry[i] - my;
        cov += dx * dy;
        vx += dx * dx;
        vy += dy * dy;
    }
    if vx <= 1e-15 || vy <= 1e-15 {
        None
    } else {
        Some((cov / (vx.sqrt() * vy.sqrt())).clamp(-1.0, 1.0))
    }
}

fn select_params_for(cfg: &WfConfig, top: usize) -> SelectParams {
    SelectParams {
        top_k: top.max(1),
        board: BoardFilter::parse(&cfg.board),
        min_amount: cfg.min_amount,
        min_list_days: cfg.min_list_days,
        exclude_st: cfg.exclude_st,
    }
}

fn strategy_of(c: &Candidate) -> Option<StrategyKind> {
    StrategyKind::parse(&c.strategy, c.lookback)
}

fn bt_config(cfg: &WfConfig, cand: &Candidate, start: Date, end: Date) -> BacktestConfig {
    BacktestConfig {
        start,
        end,
        initial_cash: 1_000_000.0,
        rebalance_days: cand.rebalance.max(1),
        select: select_params_for(cfg, cand.top),
        fee: cfg.fee(),
        market_filter: None,
        exposure: None,
    }
}

/// 在 [start, end] 上跑一组候选参数，返回 (score, total_return, sharpe, max_drawdown)。
/// score 为 Sharpe（非有限值退化为 -1e9）；样本太短返回 None。
fn run_candidate(
    md: &MarketData,
    cfg: &WfConfig,
    cand: &Candidate,
    start: Date,
    end: Date,
) -> Option<(f64, f64, f64, f64)> {
    let strategy = strategy_of(cand)?;
    let res = run(md, &strategy, &bt_config(cfg, cand, start, end));
    metrics_score(&res.metrics)
}

fn metrics_score(m: &Metrics) -> Option<(f64, f64, f64, f64)> {
    if m.n_days < 20 {
        return None;
    }
    let score = if m.sharpe.is_finite() { m.sharpe } else { -1e9 };
    Some((
        score,
        fin(m.total_return),
        fin(m.sharpe),
        fin(m.max_drawdown),
    ))
}

/// 扩展数据上下文（t23）：B_all5 多因子与可转债低价轮动。
/// 仅在 `cfg.include_ext` 且提供 `Store` 时构建；任一数据缺失时对应候选/臂自动跳过。
pub struct ExtCtx {
    pub ball5: Option<BAll5Selector>,
    pub cb_bars: Vec<CbBar>,
    /// 日期 → 转债代码 → (开盘, 收盘, 成交量)
    pub cb_rows: HashMap<Date, HashMap<String, (f64, f64, f64)>>,
    /// 沪深 300 收盘序列（可转债回测基准）
    pub index_series: Vec<(Date, f64)>,
    pub cb_cfg: CbConfig,
}

/// walk-forward 里 B_all5 需要截面数据的信号日：每个训练窗口与测试窗口内
/// 按 20 日调仓相位（与 `run_with_selector` 的 `i % rebalance_days == 0` 一致）取日期。
fn ext_needed_dates(md: &MarketData, cfg: &WfConfig) -> HashSet<Date> {
    let calendar = calendar_of(md);
    let mut needed: HashSet<Date> = HashSet::new();
    let Some(&last_date) = calendar.last() else {
        return needed;
    };
    let step = cfg.step_years.max(1);
    let train_years = cfg.train_years.max(1);
    let test_years = cfg.test_years.max(1);
    let mut k = 0usize;
    loop {
        let fold_start_year = cfg.start_year + (k as i32) * step;
        let Some(test_start) = parse_date(&format!("{:04}-01-01", fold_start_year)) else {
            break;
        };
        if test_start > last_date {
            break;
        }
        k += 1;
        let Some(test_end) = parse_date(&format!("{:04}-12-31", fold_start_year + test_years - 1))
        else {
            break;
        };
        let test_window_end = test_end.min(last_date);
        let test_dates: Vec<Date> = calendar
            .iter()
            .copied()
            .filter(|d| *d >= test_start && *d <= test_window_end)
            .collect();
        for (i, d) in test_dates.iter().enumerate() {
            if i % 20 == 0 {
                needed.insert(*d);
            }
        }
        let Some(train_end) = calendar.iter().copied().take_while(|d| *d < test_start).last()
        else {
            continue;
        };
        let Some(train_start) = parse_date(&format!("{:04}-01-01", fold_start_year - train_years))
        else {
            continue;
        };
        let train_dates: Vec<Date> = calendar
            .iter()
            .copied()
            .filter(|d| *d >= train_start && *d <= train_end)
            .collect();
        for (i, d) in train_dates.iter().enumerate() {
            if i % 20 == 0 {
                needed.insert(*d);
            }
        }
    }
    needed
}

fn build_ext_ctx(md: &MarketData, cfg: &WfConfig, store: &Store) -> Option<ExtCtx> {
    let calendar = calendar_of(md);
    let (&first, &last) = (calendar.first()?, calendar.last()?);
    let needed = ext_needed_dates(md, cfg);
    let ball5 = load_ext_dates(md, store, first, last, &needed)
        .ok()
        .and_then(|ext| parse_factors(DEFAULT_FACTORS).ok().map(|f| BAll5Selector::new(ext, f)));
    let cb_bars = qdata::ext::read_cb_daily(store).unwrap_or_default();
    if ball5.is_none() && cb_bars.is_empty() {
        return None;
    }
    let mut cb_rows: HashMap<Date, HashMap<String, (f64, f64, f64)>> = HashMap::new();
    for b in &cb_bars {
        cb_rows
            .entry(b.date)
            .or_default()
            .insert(b.code.clone(), (b.open, b.close, b.volume));
    }
    let index_series = md.index.get(BENCH_CODE).cloned().unwrap_or_default();
    Some(ExtCtx {
        ball5,
        cb_bars,
        cb_rows,
        index_series,
        cb_cfg: CbConfig::default(),
    })
}

/// 在 [start, end] 上跑一组候选参数（含扩展候选 `ball5` / `cb_low`），
/// 返回 (score, total_return, sharpe, max_drawdown)；score 为 Sharpe。
fn run_candidate_any(
    md: &MarketData,
    cfg: &WfConfig,
    cand: &Candidate,
    start: Date,
    end: Date,
    ext: &mut Option<ExtCtx>,
) -> Option<(f64, f64, f64, f64)> {
    match cand.strategy.as_str() {
        "ball5" => {
            let e = ext.as_mut()?;
            let sel = e.ball5.as_mut()?;
            let bcfg = bt_config(cfg, cand, start, end);
            let res = run_with_selector(md, sel, &bcfg, None);
            metrics_score(&res.metrics)
        }
        "cb_low" => {
            let e = ext.as_mut()?;
            if e.cb_bars.is_empty() {
                return None;
            }
            let mut cc = e.cb_cfg.clone();
            cc.start = start;
            cc.end = end;
            cc.top_n = cand.top.max(1);
            cc.rebalance = cand.rebalance.max(1);
            let r = run_cb_bars(&e.cb_bars, &e.index_series, &cc).ok()?;
            metrics_score(&r.metrics)
        }
        _ => run_candidate(md, cfg, cand, start, end),
    }
}

fn select_best_any(
    md: &MarketData,
    cfg: &WfConfig,
    start: Date,
    end: Date,
    ext: &mut Option<ExtCtx>,
) -> (Candidate, f64, f64, f64, f64, Vec<CandidateScore>) {
    let mut scored: Vec<CandidateScore> = Vec::new();
    let mut best: Option<CandidateScore> = None;
    for cand in &cfg.grid {
        let Some((score, total, sharpe, mdd)) = run_candidate_any(md, cfg, cand, start, end, ext)
        else {
            continue;
        };
        let cs = CandidateScore {
            candidate: cand.clone(),
            score: fin(score),
            total_return: fin(total),
            sharpe: fin(sharpe),
            max_drawdown: fin(mdd),
        };
        let better = match &best {
            None => true,
            Some(b) => {
                cs.score > b.score + 1e-12
                    || ((cs.score - b.score).abs() <= 1e-12 && cs.total_return > b.total_return)
            }
        };
        if better {
            best = Some(cs.clone());
        }
        scored.push(cs);
    }
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.total_return
                    .partial_cmp(&a.total_return)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let top: Vec<CandidateScore> = scored.iter().take(5).cloned().collect();
    match best {
        Some(b) => (b.candidate, b.score, b.total_return, b.sharpe, b.max_drawdown, top),
        None => {
            let c = cfg.grid.first().cloned().unwrap_or(Candidate {
                strategy: "lowvol".into(),
                lookback: 250,
                top: 10,
                rebalance: 10,
            });
            (c, 0.0, 0.0, 0.0, 0.0, top)
        }
    }
}

fn eval_window(
    md: &MarketData,
    cfg: &WfConfig,
    cand: &Candidate,
    start: Date,
    end: Date,
    ext: &mut Option<ExtCtx>,
) -> Option<(f64, f64)> {
    let r = run_candidate_any(md, cfg, cand, start, end, ext)?;
    Some((fin(r.1), fin(r.2)))
}

/// 学习组合（共识信号）的固定口径（t23，对齐 `docs/self-learning-design.md` §3）：
/// 核心股票臂（lowvol / momentum / reversal × lookback + microcap，top20、10 日调仓）在信号日 T
/// 收盘各出一张全市场打分，做横截面百分位秩 `z_k(s) = (pct_rank − 0.5)/0.2887`，
/// 按当期权重合成 `SIG(s) = Σ_k w_k z_k(s) / Σ_k w_k`，取前 20 只，T+1 开盘买入、持有 10 日。
pub const COMPOSITE_ARM_POLICY: &str = "composite";
/// 等权基线：同一合成口径，但核心臂等权（`policy = Equal` 时与学习组合同分布）。
pub const COMPOSITE_ARM_EQUAL: &str = "composite_eq";
pub const COMPOSITE_TOP: usize = 20;
pub const COMPOSITE_REBALANCE: usize = 10;
const COMPOSITE_Z_DENOM: f64 = 0.2887;

/// 某核心股票臂在信号日收盘的全市场打分 → `(symbol, z 分数)`（不截断，保持得分降序）。
/// 百分位秩口径与 `strategy_b.rs` 一致：按原始得分降序排位、1 基平均秩（并列取平均），
/// `z = (rank / n − 0.5) / 0.2887`。
fn core_arm_zscores(
    md: &MarketData,
    cfg: &WfConfig,
    arm: &LearnArm,
    date: Date,
) -> Vec<(String, f64)> {
    let Some(kind) = strategy_of(&Candidate {
        strategy: arm.strategy.clone(),
        lookback: arm.lookback,
        top: arm.top,
        rebalance: arm.rebalance,
    }) else {
        return Vec::new();
    };
    let mut sp = select_params_for(cfg, arm.top);
    sp.top_k = usize::MAX;
    // select_scored 已按得分降序（并列按代码升序）返回全部候选
    let scored = kind.select_scored(md, date, &sp);
    let n = scored.len();
    if n == 0 {
        return Vec::new();
    }
    let scores: Vec<f64> = scored.iter().map(|x| x.1).collect();
    let zs = z_ranks(&scores);
    scored
        .iter()
        .zip(zs)
        .map(|((id, _), z)| (md.symbols[*id as usize].clone(), z))
        .collect()
}

/// 降序排列的得分 → 横截面 z 分数：1 基平均秩（并列取平均），`z = (rank / n − 0.5) / 0.2887`。
fn z_ranks(scores_desc: &[f64]) -> Vec<f64> {
    let n = scores_desc.len();
    let mut out = vec![0.0_f64; n];
    let mut k = 0usize;
    while k < n {
        let mut e = k + 1;
        while e < n && scores_desc[e] == scores_desc[k] {
            e += 1;
        }
        // 降序第 k..e 位 → 1 基升序秩为 n−k .. n−e+1，并列取平均
        let rank = n as f64 - (k + e - 1) as f64 / 2.0;
        let z = (rank / n as f64 - 0.5) / COMPOSITE_Z_DENOM;
        for j in k..e {
            out[j] = z;
        }
        k = e;
    }
    out
}

/// 学习组合（共识信号）预测名单：核心股票臂的 z 分数按 `weights` 加权合成，取前 20 只。
/// `weights` 为该信号日可用的权重（`as_of ≤ 信号日`，lag2）；只对当日有信号的臂求和。
/// 返回空表示当日无信号或权重全为 0。
fn composite_picks(
    md: &MarketData,
    cfg: &WfConfig,
    arms: &[LearnArm],
    date: Date,
    weights: &[(String, f64)],
) -> Vec<(String, f64)> {
    let core: Vec<&LearnArm> = arms.iter().filter(|a| a.kind == "core").collect();
    if core.is_empty() {
        return Vec::new();
    }
    let w_of = |arm: &str| -> f64 {
        weights
            .iter()
            .find(|(id, _)| id == arm)
            .map(|x| x.1)
            .unwrap_or(0.0)
    };
    let mut num: HashMap<String, f64> = HashMap::new();
    let mut den: HashMap<String, f64> = HashMap::new();
    for a in &core {
        let w = w_of(&a.arm_id);
        if w <= 0.0 {
            continue;
        }
        for (sym, z) in core_arm_zscores(md, cfg, a, date) {
            *num.entry(sym.clone()).or_insert(0.0) += w * z;
            *den.entry(sym).or_insert(0.0) += w;
        }
    }
    let mut sig: Vec<(String, f64)> = num
        .into_iter()
        .filter_map(|(sym, v)| {
            let d = den.get(&sym).copied().unwrap_or(0.0);
            if d > 1e-15 {
                Some((sym, v / d))
            } else {
                None
            }
        })
        .collect();
    sig.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    sig.truncate(COMPOSITE_TOP);
    sig
}

/// 核心臂当前权重是否近似相等（相等时学习组合与等权基线名单相同，只算一次）。
fn core_weights_equal(arms: &[LearnArm], weights: &[(String, f64)]) -> bool {
    let ws: Vec<f64> = arms
        .iter()
        .filter(|a| a.kind == "core")
        .map(|a| {
            weights
                .iter()
                .find(|(id, _)| id == &a.arm_id)
                .map(|x| x.1)
                .unwrap_or(0.0)
        })
        .collect();
    let Some(&first) = ws.first() else {
        return false;
    };
    first > 0.0 && ws.iter().all(|w| (w - first).abs() < 1e-12)
}

/// 某候选参数在信号日收盘后的预测名单 `(symbol, 得分)`，按得分降序。
/// 覆盖内置策略（`StrategyKind::select_scored`）与扩展候选（ball5 / cb_low）。
fn scored_for(
    md: &MarketData,
    cfg: &WfConfig,
    cand: &Candidate,
    date: Date,
    ext: &mut Option<ExtCtx>,
) -> Vec<(String, f64)> {
    let sp = select_params_for(cfg, cand.top);
    match cand.strategy.as_str() {
        "ball5" => {
            let Some(e) = ext.as_mut() else {
                return Vec::new();
            };
            let Some(sel) = e.ball5.as_mut() else {
                return Vec::new();
            };
            sel.select_scored_in(md, date, &sp, None)
                .into_iter()
                .map(|(id, sc)| (md.symbols[id as usize].clone(), sc))
                .collect()
        }
        "cb_low" => {
            let Some(e) = ext.as_mut() else {
                return Vec::new();
            };
            let mut cc = e.cb_cfg.clone();
            cc.top_n = cand.top.max(1);
            cb_select_at(&e.cb_bars, date, &cc)
        }
        _ => {
            let Some(strategy) = strategy_of(cand) else {
                return Vec::new();
            };
            strategy
                .select_scored(md, date, &sp)
                .into_iter()
                .map(|(id, sc)| (md.symbols[id as usize].clone(), sc))
                .collect()
        }
    }
}

/// 账本净值曲线的年化指标（按自然日年化）。
///
/// 账本曲线每个点是一次预测的持有期终点（约 5~10 个交易日一个点），不是逐日权益曲线，
/// 因此不能直接用按 252 交易日年化的 `qcore::compute_metrics`（否则年化收益/Sharpe 会被放大
/// 约 252/每年点数 倍）。这里用首尾日期跨度换算年数，并用「每年期数 = 期数 / 年数」年化波动与 Sharpe。
fn period_metrics(dates: &[Date], vals: &[f64]) -> Metrics {
    let mut m = Metrics::default();
    let n_pts = dates.len().min(vals.len());
    if n_pts == 0 {
        return m;
    }
    let dates = &dates[..n_pts];
    let vals = &vals[..n_pts];
    m.start = dates[0];
    m.end = dates[n_pts - 1];
    m.n_days = n_pts;
    let first = vals[0];
    let last = vals[n_pts - 1];
    m.final_equity = last;
    if first > 0.0 {
        m.total_return = last / first - 1.0;
    }
    let mut rets: Vec<f64> = Vec::with_capacity(n_pts);
    for w in vals.windows(2) {
        if w[0] > 0.0 {
            rets.push(w[1] / w[0] - 1.0);
        }
    }
    let n = rets.len();
    // qcore::Date 本身就是「自 1970-01-01 起的天数」，直接相减即自然日跨度
    let years = (((m.end - m.start) as f64) / 365.25).max(1.0 / 365.25);
    if n > 0 {
        let mean = rets.iter().sum::<f64>() / n as f64;
        let var = if n > 1 {
            rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1) as f64
        } else {
            0.0
        };
        let sd = var.sqrt();
        let ppy = (n as f64 / years).max(1.0);
        m.ann_vol = sd * ppy.sqrt();
        if sd > 1e-12 {
            m.sharpe = mean / sd * ppy.sqrt();
        }
        if first > 0.0 && last > 0.0 {
            m.cagr = (last / first).powf(1.0 / years) - 1.0;
        }
    }
    let mut peak = f64::MIN;
    let mut mdd = 0.0_f64;
    for v in vals {
        if *v > peak {
            peak = *v;
        }
        if peak > 0.0 {
            let dd = 1.0 - *v / peak;
            if dd > mdd {
                mdd = dd;
            }
        }
    }
    m.max_drawdown = mdd;
    if mdd > 1e-12 {
        m.calmar = m.cagr / mdd;
    }
    m
}

fn default_date() -> String {
    String::new()
}

/// 对一条预测按其持有期结算（纯函数，给定数据即可复现）：T+1 开盘买入 → 下一调仓日开盘卖出。
/// 股票沿用回测口径（涨跌停不可买、停牌不成交）；可转债按转债日线开盘价成交。
/// 数据不足（卖出日尚未到来 / 无有效价格）返回 None，预测保持 pending。
fn settle_prediction(
    md: &MarketData,
    calendar: &[Date],
    ext: Option<&ExtCtx>,
    p: &Prediction,
    last_date: Date,
) -> Option<Settlement> {
    let pi_date = parse_date(&p.predict_date)?;
    let pi = calendar.binary_search(&pi_date).ok()?;
    let r = p.params.rebalance.max(1);
    let buy_idx = pi + 1;
    let sell_idx = pi + 1 + r;
    if sell_idx >= calendar.len() {
        return None;
    }
    let buy_date = calendar[buy_idx];
    let sell_date = calendar[sell_idx];

    let is_cb = p.params.strategy == "cb_low";
    let mut results: Vec<PickResult> = Vec::with_capacity(p.picks.len());
    let mut n_valid = 0usize;
    let mut n_tradable = 0usize;
    // 可买可卖口径（主口径）与全部有报价口径（兜底，仅在没有任何可买可卖股票时使用）
    let mut used = Bucket::default();
    let mut fallback = Bucket::default();
    let mut max_sell_used: Option<Date> = None;
    let mut max_sell_all: Option<Date> = None;
    for pick in &p.picks {
        let mut ret: Option<f64> = None;
        let mut tradable = false;
        let mut pick_sell = sell_date;
        if is_cb {
            if let Some(e) = ext {
                let bo = e
                    .cb_rows
                    .get(&buy_date)
                    .and_then(|m| m.get(&pick.symbol))
                    .copied();
                let so = e
                    .cb_rows
                    .get(&sell_date)
                    .and_then(|m| m.get(&pick.symbol))
                    .copied();
                if let (Some((bo, _, _)), Some((so, sc, _))) = (bo, so) {
                    let sell_px = if so > 0.0 { so } else { sc };
                    if bo > 0.0 && sell_px > 0.0 {
                        ret = Some(sell_px / bo - 1.0);
                        tradable = true;
                    }
                }
            }
        } else if let Some(id) = md.id_of(&pick.symbol) {
            if let Some(Some(s)) = md.series.get(id as usize) {
                let buy_px = s.adj_open_at(buy_date);
                // 卖出：开盘跌停/停牌顺延（最多 SELL_DELAY_MAX_DAYS 个交易日），无法买入（T+1 一字涨停）不成交
                if let (Some(b), Some((sd, se))) =
                    (buy_px, stock_sell(md, s, &pick.symbol, calendar, sell_idx))
                {
                    if b > 0.0 && se > 0.0 {
                        ret = Some(se / b - 1.0);
                        pick_sell = sd;
                        let limit_up = match s.open_at(buy_date) {
                            Some(px) => md.is_limit_up(&pick.symbol, buy_date, px),
                            None => true,
                        };
                        tradable = !limit_up;
                    }
                }
            }
        }
        let hit = ret.map(|v| v > 0.0);
        if let Some(v) = ret {
            n_valid += 1;
            fallback.add(pick.score, v, hit.unwrap_or(false));
            if max_sell_all.map(|d| pick_sell > d).unwrap_or(true) {
                max_sell_all = Some(pick_sell);
            }
        }
        if tradable {
            n_tradable += 1;
            if let Some(v) = ret {
                used.add(pick.score, v, hit.unwrap_or(false));
                if max_sell_used.map(|d| pick_sell > d).unwrap_or(true) {
                    max_sell_used = Some(pick_sell);
                }
            }
        }
        results.push(PickResult {
            symbol: pick.symbol.clone(),
            score: pick.score,
            ret: ret.map(fin),
            hit,
            tradable,
        });
    }
    if n_valid == 0 {
        // 数据尚不足以结算（停牌等），保持 pending，等下一数据版本
        return None;
    }
    let (bucket, actual_sell, n_used) = if used.n > 0 {
        let n = used.n;
        (used, max_sell_used.unwrap_or(sell_date), n)
    } else {
        // 全部不可买（如一字涨停）：退回全部有报价股票，避免永久 pending
        let n = fallback.n;
        (fallback, max_sell_all.unwrap_or(sell_date), n)
    };
    let bench_buy = index_close_on_or_before(md, BENCH_CODE, buy_date);
    let bench_sell = index_close_on_or_before(md, BENCH_CODE, actual_sell);
    let bench_ret = match (bench_buy, bench_sell) {
        (Some(a), Some(b)) if a > 0.0 => b / a - 1.0,
        _ => 0.0,
    };
    let ret = bucket.sum_ret / bucket.n as f64;
    let hit_rate = bucket.n_hit as f64 / bucket.n as f64;
    let ic = spearman(&bucket.xs, &bucket.ys).map(fin);
    let excess = ret - bench_ret;
    let hold_days = calendar
        .binary_search(&actual_sell)
        .map(|i| i.saturating_sub(buy_idx))
        .unwrap_or(r)
        .max(1);
    Some(Settlement {
        buy_date: format_date(buy_date),
        sell_date: format_date(actual_sell),
        hold_days,
        ret: fin(ret),
        bench_ret: fin(bench_ret),
        excess: fin(excess),
        hit_rate: fin(hit_rate),
        ic,
        n_picks: p.picks.len(),
        n_valid,
        n_tradable,
        n_used,
        beat_bench: excess > 0.0,
        settled_at_data_date: format_date(last_date),
        picks: results,
    })
}

/// 一个聚合桶：可买可卖口径与兜底口径复用同一结构。
#[derive(Default)]
struct Bucket {
    xs: Vec<f64>,
    ys: Vec<f64>,
    sum_ret: f64,
    n_hit: usize,
    n: usize,
}

impl Bucket {
    fn add(&mut self, score: f64, ret: f64, hit: bool) {
        self.n += 1;
        self.sum_ret += ret;
        if hit {
            self.n_hit += 1;
        }
        self.xs.push(score);
        self.ys.push(ret);
    }
}

/// 股票卖出：从 `sell_idx` 起顺延（开盘跌停或停牌当日无法卖出），最多 `SELL_DELAY_MAX_DAYS` 个交易日；
/// 顺延窗口内仍无法卖出（且数据已完整覆盖窗口）则按窗口末交易日收盘估值。
/// 数据尚未覆盖整个窗口且未卖出 → 返回 None（保持 pending，等下一数据版本）。
fn stock_sell(
    md: &MarketData,
    s: &Series,
    symbol: &str,
    calendar: &[Date],
    sell_idx: usize,
) -> Option<(Date, f64)> {
    let last_idx = calendar.len().checked_sub(1)?;
    let want_idx = sell_idx.checked_add(SELL_DELAY_MAX_DAYS)?;
    let cap_idx = want_idx.min(last_idx);
    for k in sell_idx..=cap_idx {
        let d = calendar[k];
        let Some(raw) = s.open_at(d) else {
            continue; // 停牌
        };
        if md.is_limit_down(symbol, d, raw) {
            continue; // 跌停卖不出
        }
        if let Some(px) = s.adj_open_at(d).or_else(|| adj_close_on_or_before(s, d)) {
            if px > 0.0 {
                return Some((d, px));
            }
        }
    }
    if want_idx > last_idx {
        // 数据还没覆盖到顺延窗口末端：等下一数据版本再结算
        return None;
    }
    let d = calendar[cap_idx];
    let px = adj_close_on_or_before(s, d)?;
    if px > 0.0 {
        Some((d, px))
    } else {
        None
    }
}

/// 自学习权重更新所用的信号：`excess`（已结算超额）或 `ic`（已结算 IC）。
fn learn_signal(st: &Settlement, policy: &WeightPolicy) -> Option<f64> {
    if policy.signal() == "ic" {
        st.ic
    } else {
        Some(st.excess)
    }
}

// ---------------------------------------------------------------------------
// 主流程：预测 → 验证 → 改进
// ---------------------------------------------------------------------------

/// 在已有账本基础上推进一个数据版本：
/// 1) 为尚未生成预测的折追加预测（已有日期的预测永不改写）；
/// 2) 对已到期的预测追加结算评分（已有评分永不改写）；
/// 3) 自学习闭环（t23）：各臂预测 + 按已结算历史更新权重快照（lag2 规则）；
/// 4) 重算汇总（派生字段）。
pub fn advance(
    md: &MarketData,
    cfg: &WfConfig,
    existing: Option<Ledger>,
    dv: &DataVersion,
    progress: impl FnMut(&str),
) -> Ledger {
    advance_with(md, cfg, existing, dv, None, progress)
}

/// 同 [`advance`]，但可传入 `store` 以载入扩展数据（B_all5 多因子 / 可转债低价轮动）。
pub fn advance_with(
    md: &MarketData,
    cfg: &WfConfig,
    existing: Option<Ledger>,
    dv: &DataVersion,
    store: Option<&Store>,
    mut progress: impl FnMut(&str),
) -> Ledger {
    let calendar = calendar_of(md);
    let Some(&last_date) = calendar.last() else {
        return Ledger::new(cfg, dv);
    };
    let mut ledger = match existing {
        Some(mut l) if l.pool.pool_id.is_empty() || l.pool.pool_id == cfg.pool_id => {
            // 配置变化时重算折记录（旧预测/净值/委托/成交仍保留，append-only），旧版本文件保留在磁盘上
            if l.config != *cfg {
                l.folds.clear();
                l.config = cfg.clone();
            }
            l
        }
        // 不同 pool_id：账本按资金池隔离，从该池的空账本开始（不改写另一个池的历史）
        Some(_) => Ledger::new(cfg, dv),
        None => Ledger::new(cfg, dv),
    };
    ledger.config = cfg.clone();
    ledger.data_version = dv.clone();
    ledger.pool.pool_id = cfg.pool_id.clone();
    ledger.pool.name = cfg.pool_name.clone();
    ledger.pool.initial_capital = cfg.initial_capital;
    ledger.pool.strategy = "walkforward".into();
    if ledger.pool.created_date.is_empty() {
        ledger.pool.created_date = format_date(last_date);
    }
    // 权重规则变化时重算权重快照（快照是派生状态；历史臂预测仍只追加）
    if ledger.policy != cfg.policy {
        ledger.weights.clear();
        // 学习组合由权重合成，规则变化后按新权重重新生成（仅追加新预测，不覆盖已结算记录）
        ledger.composite_predictions.clear();
    }
    ledger.policy = cfg.policy.clone();

    // 扩展数据上下文（t23）：B_all5 多因子 / 可转债低价轮动
    let mut ext_ctx: Option<ExtCtx> = if cfg.include_ext {
        store.and_then(|s| build_ext_ctx(md, cfg, s))
    } else {
        None
    };
    if cfg.include_ext && store.is_some() && ext_ctx.is_none() {
        progress("未找到扩展数据（B_all5 多因子 / 可转债），ball5 / cb_low 候选已跳过");
    }

    // 结算口径升级（t35）：旧账本按当前口径重新结算已有预测，并重建权重快照/资金池净值
    if ledger.settle_version < SETTLE_VERSION {
        let old = ledger.settle_version;
        let (n, pending) = resettle_ledger(&mut ledger, md, &calendar, ext_ctx.as_ref(), last_date);
        ledger.composite_predictions.clear();
        ledger.pool_nav.clear();
        ledger.settle_version = SETTLE_VERSION;
        progress(&format!(
            "结算口径升级 v{} → v{}：重新结算 {} 条预测（{} 条待定）",
            old, SETTLE_VERSION, n, pending
        ));
    }

    let existing_dates: HashSet<String> =
        ledger.predictions.iter().map(|p| p.predict_date.clone()).collect();

    // ---- 1) 逐折：训练期选参（改进） + 测试期追加预测（预测） ----
    let step = cfg.step_years.max(1);
    let train_years = cfg.train_years.max(1);
    let test_years = cfg.test_years.max(1);
    let mut k = 0usize;
    loop {
        let fold_start_year = cfg.start_year + (k as i32) * step;
        let Some(test_start) = parse_date(&format!("{:04}-01-01", fold_start_year)) else {
            break;
        };
        if test_start > last_date {
            break;
        }
        let Some(test_end) = parse_date(&format!("{:04}-12-31", fold_start_year + test_years - 1))
        else {
            break;
        };
        let fold_id = k + 1;
        k += 1;
        let test_window_end = test_end.min(last_date);
        let fold_dates: Vec<Date> = calendar
            .iter()
            .copied()
            .filter(|d| *d >= test_start && *d <= test_window_end)
            .collect();
        if fold_dates.is_empty() {
            continue;
        }
        let Some(train_end) = calendar.iter().copied().take_while(|d| *d < test_start).last()
        else {
            continue;
        };
        let Some(train_start) = parse_date(&format!("{:04}-01-01", fold_start_year - train_years))
        else {
            continue;
        };
        let n_train_days = calendar
            .iter()
            .filter(|d| **d >= train_start && **d <= train_end)
            .count();
        if n_train_days < 120 {
            continue;
        }

        let fold_rec = if let Some(f) = ledger.folds.iter().find(|f| f.fold_id == fold_id) {
            f.clone()
        } else {
            progress(&format!(
                "折 {} 训练期 {} ~ {}：评估 {} 组候选参数…",
                fold_id,
                format_date(train_start),
                format_date(train_end),
                cfg.grid.len()
            ));
            let (selected, score, total, sharpe, mdd, top) =
                select_best_any(md, cfg, train_start, train_end, &mut ext_ctx);
            let prev = ledger.folds.last().cloned();
            let (prev_ret, prev_sharpe, cur_ret, cur_sharpe, improved) = match &prev {
                Some(p) => {
                    let pr = eval_window(
                        md,
                        cfg,
                        &p.selected,
                        test_start,
                        test_window_end,
                        &mut ext_ctx,
                    );
                    let cr = eval_window(
                        md,
                        cfg,
                        &selected,
                        test_start,
                        test_window_end,
                        &mut ext_ctx,
                    );
                    let prev_ret = pr.map(|x| x.0);
                    let prev_sharpe = pr.map(|x| x.1);
                    let cur_ret = cr.map(|x| x.0);
                    let cur_sharpe = cr.map(|x| x.1);
                    let improved = match (prev_ret, cur_ret) {
                        (Some(a), Some(b)) => Some(b > a),
                        _ => None,
                    };
                    (prev_ret, prev_sharpe, cur_ret, cur_sharpe, improved)
                }
                None => (None, None, None, None, None),
            };
            let f = FoldRecord {
                pool_id: cfg.pool_id.clone(),
                fold_id,
                train_start: format_date(train_start),
                train_end: format_date(train_end),
                test_start: format_date(test_start),
                test_end: format_date(test_end),
                selected,
                train_score: fin(score),
                train_return: fin(total),
                train_sharpe: fin(sharpe),
                train_max_drawdown: fin(mdd),
                candidates_tried: cfg.grid.len(),
                top_candidates: top,
                prev_selected: prev.as_ref().map(|p| p.selected.clone()),
                prev_test_return: prev_ret,
                prev_test_sharpe: prev_sharpe,
                cur_test_return: cur_ret,
                cur_test_sharpe: cur_sharpe,
                switch_improved: improved,
            };
            ledger.folds.push(f.clone());
            progress(&format!(
                "折 {} 选中参数 {}（训练 Sharpe {:.2}，测试期 {} ~ {}）",
                fold_id,
                f.selected.label(),
                f.train_score,
                format_date(test_start),
                format_date(test_end)
            ));
            f
        };

        let r = fold_rec.selected.rebalance.max(1);
        let mut added = 0usize;
        for (i, &d) in fold_dates.iter().enumerate() {
            if i % r != 0 {
                continue;
            }
            let ds = format_date(d);
            if existing_dates.contains(&ds) {
                continue;
            }
            let scored = scored_for(md, cfg, &fold_rec.selected, d, &mut ext_ctx);
            if scored.is_empty() {
                continue;
            }
            let n = scored.len();
            let picks: Vec<Pick> = scored
                .iter()
                .enumerate()
                .map(|(j, (symbol, sc))| Pick {
                    rank: j + 1,
                    symbol: symbol.clone(),
                    score: fin(*sc),
                    weight: 1.0 / n as f64,
                })
                .collect();
            ledger.predictions.push(Prediction {
                pool_id: cfg.pool_id.clone(),
                predict_date: ds,
                data_cutoff: format_date(d),
                fold_id,
                params: fold_rec.selected.clone(),
                picks,
                status: "pending".into(),
                settlement: None,
                arm_id: String::new(),
            });
            added += 1;
        }
        if added > 0 {
            progress(&format!(
                "折 {} 追加 {} 条预测（{}）",
                fold_id,
                added,
                fold_rec.selected.label()
            ));
        }
    }

    // ---- 2) 对到期预测追加评分（只追加，不改写已有评分） ----
    let mut settled_now = 0usize;
    for p in ledger.predictions.iter_mut() {
        if p.settlement.is_some() {
            continue;
        }
        if let Some(settlement) = settle_prediction(md, &calendar, ext_ctx.as_ref(), p, last_date) {
            p.status = "settled".into();
            p.settlement = Some(settlement);
            settled_now += 1;
        }
    }
    if settled_now > 0 {
        progress(&format!("结算到期预测 {} 条", settled_now));
    }

    // ---- 2.2) 自学习闭环（t23）：臂预测 + 权重快照（lag2：权重只引用卖出日 ≤ 信号日的已结算记录） ----
    let arms: Vec<LearnArm> = learn_arms(cfg.include_ext)
        .into_iter()
        .filter(|a| match a.kind.as_str() {
            "ball5" => ext_ctx.as_ref().map(|e| e.ball5.is_some()).unwrap_or(false),
            "cb_low" => ext_ctx
                .as_ref()
                .map(|e| !e.cb_bars.is_empty())
                .unwrap_or(false),
            _ => true,
        })
        .collect();
    if !arms.is_empty() {
        let arm_ids: Vec<String> = arms.iter().map(|a| a.arm_id.clone()).collect();
        // 历史观测：账本里已结算的自学习预测（已结算的永不改写）
        let mut obs: Vec<Obs> = Vec::new();
        for p in &ledger.learn_predictions {
            if let Some(st) = &p.settlement {
                if let Some(sig) = learn_signal(st, &cfg.policy) {
                    obs.push(Obs {
                        arm_id: p.arm_id.clone(),
                        sell_date: st.sell_date.clone(),
                        signal: sig,
                    });
                }
            }
        }
        let mut known_learn: HashSet<(String, String)> = ledger
            .learn_predictions
            .iter()
            .chain(ledger.composite_predictions.iter())
            .map(|p| (p.arm_id.clone(), p.predict_date.clone()))
            .collect();
        // 与折预测相同的测试窗口（按时间顺序遍历，obs 只累积历史，严格无未来函数）
        let step = cfg.step_years.max(1);
        let test_years = cfg.test_years.max(1);
        let mut k = 0usize;
        loop {
            let fold_start_year = cfg.start_year + (k as i32) * step;
            let Some(test_start) = parse_date(&format!("{:04}-01-01", fold_start_year)) else {
                break;
            };
            if test_start > last_date {
                break;
            }
            let Some(test_end) =
                parse_date(&format!("{:04}-12-31", fold_start_year + test_years - 1))
            else {
                break;
            };
            let fold_id = k + 1;
            k += 1;
            let test_window_end = test_end.min(last_date);
            let fold_dates: Vec<Date> = calendar
                .iter()
                .copied()
                .filter(|d| *d >= test_start && *d <= test_window_end)
                .collect();
            if fold_dates.is_empty() {
                continue;
            }
            let Some(train_end) = calendar.iter().copied().take_while(|d| *d < test_start).last()
            else {
                continue;
            };
            let Some(train_start) = parse_date(&format!("{:04}-01-01", fold_start_year - train_years))
            else {
                continue;
            };
            let n_train_days = calendar
                .iter()
                .filter(|d| **d >= train_start && **d <= train_end)
                .count();
            if n_train_days < 120 {
                continue;
            }
            for (i, &d) in fold_dates.iter().enumerate() {
                let ds = format_date(d);
                let mut todo: Vec<LearnArm> = Vec::new();
                for a in &arms {
                    if i % a.rebalance.max(1) != 0 {
                        continue;
                    }
                    if known_learn.contains(&(a.arm_id.clone(), ds.clone())) {
                        continue;
                    }
                    todo.push(a.clone());
                }
                let comp_due = i % COMPOSITE_REBALANCE == 0
                    && !known_learn.contains(&(COMPOSITE_ARM_POLICY.to_string(), ds.clone()));
                if todo.is_empty() && !comp_due {
                    continue;
                }
                // 权重快照：信号日 d 收盘，只引用 sell_date ≤ d 的已结算观测（update_weights 内部再过滤）
                if !todo.is_empty() {
                    let snap =
                        update_weights(ledger.weights.last(), &arm_ids, &obs, &cfg.policy, &ds);
                    if ledger.weights.is_empty() || snap.changed {
                        ledger.weights.push(snap);
                    }
                }
                let mut added = 0usize;
                for a in todo {
                    let cand = Candidate {
                        strategy: a.strategy.clone(),
                        lookback: a.lookback,
                        top: a.top,
                        rebalance: a.rebalance,
                    };
                    let scored = scored_for(md, cfg, &cand, d, &mut ext_ctx);
                    if scored.is_empty() {
                        continue;
                    }
                    let n = scored.len();
                    let picks: Vec<Pick> = scored
                        .iter()
                        .enumerate()
                        .map(|(j, (symbol, sc))| Pick {
                            rank: j + 1,
                            symbol: symbol.clone(),
                            score: fin(*sc),
                            weight: 1.0 / n as f64,
                        })
                        .collect();
                    let pred = Prediction {
                        pool_id: cfg.pool_id.clone(),
                        predict_date: ds.clone(),
                        data_cutoff: ds.clone(),
                        fold_id,
                        params: cand,
                        picks,
                        status: "pending".into(),
                        settlement: None,
                        arm_id: a.arm_id.clone(),
                    };
                    // 用当前数据即时结算，仅用于权重学习的历史观测（正式评分在下面统一追加）
                    if let Some(st) =
                        settle_prediction(md, &calendar, ext_ctx.as_ref(), &pred, last_date)
                    {
                        if let Some(sig) = learn_signal(&st, &cfg.policy) {
                            obs.push(Obs {
                                arm_id: pred.arm_id.clone(),
                                sell_date: st.sell_date.clone(),
                                signal: sig,
                            });
                        }
                    }
                    ledger.learn_predictions.push(pred);
                    known_learn.insert((a.arm_id.clone(), ds.clone()));
                    added += 1;
                }
                // 学习组合（共识信号）：核心股票臂横截面 z 按当期权重合成 → top 20；
                // 等权基线用同一合成口径但各核心臂等权（policy = Equal 时两者相同）。
                if comp_due {
                    let weights_at_ds: Vec<(String, f64)> = ledger
                        .weights
                        .iter()
                        .rev()
                        .find(|w| w.as_of.as_str() <= ds.as_str())
                        .map(|w| w.weights.clone())
                        .unwrap_or_else(|| {
                            arm_ids
                                .iter()
                                .map(|id| (id.clone(), 1.0 / arm_ids.len().max(1) as f64))
                                .collect()
                        });
                    let comp_sig = composite_picks(md, cfg, &arms, d, &weights_at_ds);
                    if !comp_sig.is_empty() {
                        let eq_sig = if core_weights_equal(&arms, &weights_at_ds) {
                            comp_sig.clone()
                        } else {
                            let eq_w: Vec<(String, f64)> = arms
                                .iter()
                                .filter(|a| a.kind == "core")
                                .map(|a| (a.arm_id.clone(), 1.0))
                                .collect();
                            composite_picks(md, cfg, &arms, d, &eq_w)
                        };
                        let cand = Candidate {
                            strategy: "composite".into(),
                            lookback: 0,
                            top: COMPOSITE_TOP,
                            rebalance: COMPOSITE_REBALANCE,
                        };
                        for (arm_id, sig) in [
                            (COMPOSITE_ARM_POLICY, Some(comp_sig)),
                            (COMPOSITE_ARM_EQUAL, Some(eq_sig)),
                        ] {
                            let Some(sig) = sig else { continue };
                            if sig.is_empty() {
                                continue;
                            }
                            let n = sig.len();
                            let picks: Vec<Pick> = sig
                                .iter()
                                .enumerate()
                                .map(|(j, (symbol, sc))| Pick {
                                    rank: j + 1,
                                    symbol: symbol.clone(),
                                    score: fin(*sc),
                                    weight: 1.0 / n as f64,
                                })
                                .collect();
                            ledger.composite_predictions.push(Prediction {
                                pool_id: cfg.pool_id.clone(),
                                predict_date: ds.clone(),
                                data_cutoff: ds.clone(),
                                fold_id,
                                params: cand.clone(),
                                picks,
                                status: "pending".into(),
                                settlement: None,
                                arm_id: arm_id.to_string(),
                            });
                            known_learn.insert((arm_id.to_string(), ds.clone()));
                            added += 1;
                        }
                    }
                }
                if added > 0 {
                    progress(&format!(
                        "折 {} 自学习臂 {} 新增 {} 条预测",
                        fold_id, ds, added
                    ));
                }
            }
        }
        // 统一结算自学习预测（与折预测同一纯函数口径；已结算的跳过）
        let mut settled_learn = 0usize;
        for p in ledger.learn_predictions.iter_mut() {
            if p.settlement.is_some() {
                continue;
            }
            if let Some(settlement) = settle_prediction(md, &calendar, ext_ctx.as_ref(), p, last_date)
            {
                p.status = "settled".into();
                p.settlement = Some(settlement);
                settled_learn += 1;
            }
        }
        for p in ledger.composite_predictions.iter_mut() {
            if p.settlement.is_some() {
                continue;
            }
            if let Some(settlement) = settle_prediction(md, &calendar, ext_ctx.as_ref(), p, last_date)
            {
                p.status = "settled".into();
                p.settlement = Some(settlement);
                settled_learn += 1;
            }
        }
        if settled_learn > 0 {
            progress(&format!("结算自学习预测 {} 条", settled_learn));
        }
        ledger.learn_summary = compute_learn_summary(&ledger, &arms, Some(md), ext_ctx.as_ref());
    }

    // ---- 2.5) 资金池：更新生效参数、追加每日净值（append-only，只补新日期） ----
    if let Some(last) = ledger.folds.last() {
        ledger.pool.params = last.selected.clone();
    }
    append_pool_nav(&mut ledger);

    // ---- 3) 汇总（只读派生） ----
    ledger.summary = compute_summary_with(&ledger, Some(md), ext_ctx.as_ref());
    ledger
}

/// 结算口径升级（t35）：对旧账本按当前口径重新结算已有预测（T+1 可买/可卖约束、
/// 卖出跌停/停牌顺延），并按重算后的观测与现有快照的 `as_of` 重建权重快照。
/// 返回 (重算条数, 变回 pending 的条数)。
fn resettle_ledger(
    ledger: &mut Ledger,
    md: &MarketData,
    calendar: &[Date],
    ext: Option<&ExtCtx>,
    last_date: Date,
) -> (usize, usize) {
    let mut changed = 0usize;
    let mut pending = 0usize;
    for list in [
        &mut ledger.predictions,
        &mut ledger.learn_predictions,
        &mut ledger.composite_predictions,
    ] {
        for p in list.iter_mut() {
            if p.settlement.is_none() {
                continue;
            }
            match settle_prediction(md, calendar, ext, p, last_date) {
                Some(st) => {
                    p.settlement = Some(st);
                    p.status = "settled".into();
                    changed += 1;
                }
                None => {
                    p.settlement = None;
                    p.status = "pending".into();
                    pending += 1;
                }
            }
        }
    }
    let arm_ids: Vec<String> = ledger
        .weights
        .first()
        .map(|w| w.weights.iter().map(|(k, _)| k.clone()).collect())
        .unwrap_or_default();
    if !arm_ids.is_empty() {
        let mut obs: Vec<Obs> = Vec::new();
        for p in &ledger.learn_predictions {
            if let Some(st) = &p.settlement {
                if let Some(sig) = learn_signal(st, &ledger.policy) {
                    obs.push(Obs {
                        arm_id: p.arm_id.clone(),
                        sell_date: st.sell_date.clone(),
                        signal: sig,
                    });
                }
            }
        }
        let policy = ledger.policy.clone();
        let mut rebuilt: Vec<WeightSnapshot> = Vec::new();
        for old in ledger.weights.iter() {
            let snap = update_weights(rebuilt.last(), &arm_ids, &obs, &policy, &old.as_of);
            if rebuilt.is_empty() || snap.changed {
                rebuilt.push(snap);
            }
        }
        ledger.weights = rebuilt;
    }
    (changed, pending)
}

/// 从已结算预测重建样本外净值序列，并把尚未记录的日期追加到 `pool_nav`。
/// 只追加、不改写：已存在的日期点原样保留。
fn append_pool_nav(ledger: &mut Ledger) {
    let mut settled: Vec<(String, f64, f64)> = ledger
        .predictions
        .iter()
        .filter_map(|p| {
            p.settlement
                .as_ref()
                .map(|s| (s.sell_date.clone(), s.ret, s.bench_ret))
        })
        .collect();
    if settled.is_empty() {
        return;
    }
    let first_buy = ledger
        .predictions
        .iter()
        .filter_map(|p| p.settlement.as_ref().map(|s| s.buy_date.clone()))
        .min()
        .unwrap_or_default();
    settled.sort_by(|a, b| a.0.cmp(&b.0));
    let mut known: HashSet<String> = ledger.pool_nav.iter().map(|p| p.date.clone()).collect();
    if !first_buy.is_empty() && known.insert(first_buy.clone()) {
        ledger.pool_nav.push(NavPoint {
            date: first_buy,
            nav: 1.0,
            bench_nav: 1.0,
            source: "walkforward".into(),
        });
    }
    let mut nav = 1.0_f64;
    let mut bnav = 1.0_f64;
    for (date, ret, bench_ret) in settled {
        nav *= 1.0 + ret;
        bnav *= 1.0 + bench_ret;
        if known.insert(date.clone()) {
            ledger.pool_nav.push(NavPoint {
                date,
                nav: fin(nav),
                bench_nav: fin(bnav),
                source: "walkforward".into(),
            });
        }
    }
}

#[derive(Default)]
struct YearAcc {
    nav: f64,
    net_nav: f64,
    bench_nav: f64,
    hit_sum: f64,
    n: usize,
    ic_sum: f64,
    ic_n: usize,
}

impl YearAcc {
    fn new() -> Self {
        Self {
            nav: 1.0,
            net_nav: 1.0,
            bench_nav: 1.0,
            hit_sum: 0.0,
            n: 0,
            ic_sum: 0.0,
            ic_n: 0,
        }
    }
}

fn fold_empty_stat(f: &FoldRecord) -> FoldStat {
    FoldStat {
        fold_id: f.fold_id,
        train_start: f.train_start.clone(),
        train_end: f.train_end.clone(),
        test_start: f.test_start.clone(),
        test_end: f.test_end.clone(),
        selected: f.selected.clone(),
        n_predictions: 0,
        n_settled: 0,
        total_return: 0.0,
        cagr: 0.0,
        sharpe: 0.0,
        max_drawdown: 0.0,
        bench_return: 0.0,
        excess: 0.0,
        hit_rate: 0.0,
        ic: None,
        beat_bench: false,
        beat_rate: 0.0,
    }
}

/// 由账本中的历史记录派生汇总（OOS 拼接曲线、逐折/逐年度表、平均命中率/IC、参数演化）。
///
/// 不带行情数据时无法重算折边界重叠期的截断收益，退化为「跳过与下一期重叠的周期」。
pub fn compute_summary(ledger: &Ledger) -> WfSummary {
    compute_summary_with(ledger, None, None)
}

/// 同 [`compute_summary`]，但可带行情/扩展数据：折边界重叠的周期按下一期买入日截断后重算收益
/// （t20 口径），并输出扣费净口径指标与净值。
pub fn compute_summary_with(
    ledger: &Ledger,
    md: Option<&MarketData>,
    ext: Option<&ExtCtx>,
) -> WfSummary {
    let mut s = WfSummary::default();
    s.n_folds = ledger.folds.len();
    s.n_predictions = ledger.predictions.len();
    s.n_pending = ledger
        .predictions
        .iter()
        .filter(|p| p.settlement.is_none())
        .count();
    s.param_evolution = ledger
        .folds
        .iter()
        .map(|f| ParamEvolution {
            fold_id: f.fold_id,
            selected: f.selected.clone(),
            prev_selected: f.prev_selected.clone(),
            prev_test_return: f.prev_test_return,
            prev_test_sharpe: f.prev_test_sharpe,
            cur_test_return: f.cur_test_return,
            cur_test_sharpe: f.cur_test_sharpe,
            switch_improved: f.switch_improved,
        })
        .collect();

    let mut settled: Vec<&Prediction> = ledger
        .predictions
        .iter()
        .filter(|p| p.settlement.is_some())
        .collect();
    settled.sort_by(|a, b| a.predict_date.cmp(&b.predict_date));
    s.n_settled = settled.len();
    if settled.is_empty() {
        s.fold_stats = ledger.folds.iter().map(fold_empty_stat).collect();
        return s;
    }

    // ---- 逐期有效收益（折边界/折内持仓重叠截断到下一期买入日，避免重叠区间复利两次） ----
    let (eff, n_trunc) = effective_periods(md, ext, &settled);

    // 费用口径（与 t20 去重口径一致：买入侧 佣金+过户费+滑点，卖出侧再加印花税）
    let cfg = &ledger.config;
    let slip = cfg.slippage_bps / 10000.0;
    let cost_buy = cfg.commission_rate + cfg.transfer_fee_rate + slip;
    let cost_sell = cfg.commission_rate + cfg.stamp_duty_rate + cfg.transfer_fee_rate + slip;

    let mut nav = 1.0_f64;
    let mut bnav = 1.0_f64;
    let mut net_nav = 1.0_f64;
    let mut excess_wins = 0usize;
    let mut hit_sum = 0.0;
    let mut ic_sum = 0.0;
    let mut ic_n = 0usize;
    let mut years: BTreeMap<i32, YearAcc> = BTreeMap::new();
    let mut n_periods = 0usize;
    let mut turn_sum = 0.0;
    let mut prev_w: HashMap<String, f64> = HashMap::new();

    let first_buy = settled[0]
        .settlement
        .as_ref()
        .map(|x| x.buy_date.clone())
        .unwrap_or_default();
    s.oos_start = Some(first_buy.clone());
    s.curve.push(CurvePoint {
        date: first_buy.clone(),
        nav: 1.0,
        bench_nav: 1.0,
        net_nav: 1.0,
    });
    let mut curve_dates: Vec<Date> = Vec::new();
    let mut curve_nav: Vec<f64> = Vec::new();
    let mut curve_bench: Vec<f64> = Vec::new();
    let mut curve_net: Vec<f64> = Vec::new();
    if let Some(d) = parse_date(&first_buy) {
        curve_dates.push(d);
        curve_nav.push(1.0);
        curve_bench.push(1.0);
        curve_net.push(1.0);
    }

    for i in 0..settled.len() {
        let Some(e) = eff[i].as_ref() else {
            continue;
        };
        let p = settled[i];
        let st = p.settlement.as_ref().unwrap();
        let eff_sell = e.eff_sell.clone();
        let r_g = e.r_g;
        let r_b = e.r_b;
        let hit = e.hit;
        let ic = e.ic;
        let beat = e.beat;
        // ---- 换手与费用（等价 t20 口径：权重按等权名单，turn = 0.5·Σ|Δw|，首期 turn = 1） ----
        let w: HashMap<String, f64> = pick_weights(st);
        let turn = if prev_w.is_empty() {
            1.0
        } else {
            let mut keys: HashSet<&String> = HashSet::new();
            keys.extend(w.keys());
            keys.extend(prev_w.keys());
            let mut diff = 0.0;
            for k in keys {
                diff += (w.get(k).copied().unwrap_or(0.0)
                    - prev_w.get(k).copied().unwrap_or(0.0))
                .abs();
            }
            0.5 * diff
        };
        prev_w = w;
        let cost = turn * (cost_buy + cost_sell);
        let r_n = (1.0 + r_g) * (1.0 - cost) - 1.0;
        turn_sum += turn;
        n_periods += 1;

        nav *= 1.0 + r_g;
        bnav *= 1.0 + r_b;
        net_nav *= 1.0 + r_n;
        s.curve.push(CurvePoint {
            date: eff_sell.clone(),
            nav: fin(nav),
            bench_nav: fin(bnav),
            net_nav: fin(net_nav),
        });
        if let Some(d) = parse_date(&eff_sell) {
            curve_dates.push(d);
            curve_nav.push(fin(nav));
            curve_bench.push(fin(bnav));
            curve_net.push(fin(net_nav));
        }
        if beat {
            excess_wins += 1;
        }
        hit_sum += hit;
        if let Some(x) = ic {
            ic_sum += x;
            ic_n += 1;
        }
        let year = eff_sell
            .get(0..4)
            .and_then(|x| x.parse::<i32>().ok())
            .unwrap_or(0);
        let acc = years.entry(year).or_insert_with(YearAcc::new);
        acc.nav *= 1.0 + r_g;
        acc.net_nav *= 1.0 + r_n;
        acc.bench_nav *= 1.0 + r_b;
        acc.hit_sum += hit;
        acc.n += 1;
        if let Some(x) = ic {
            acc.ic_sum += x;
            acc.ic_n += 1;
        }
    }
    s.oos_end = s.curve.last().map(|c| c.date.clone());

    let cm = period_metrics(&curve_dates, &curve_nav);
    let bm = period_metrics(&curve_dates, &curve_bench);
    let nm = period_metrics(&curve_dates, &curve_net);
    s.total_return = fin(cm.total_return);
    s.cagr = fin(cm.cagr);
    s.sharpe = fin(cm.sharpe);
    s.max_drawdown = fin(cm.max_drawdown);
    s.calmar = fin(cm.calmar);
    s.bench_total_return = fin(bm.total_return);
    s.bench_cagr = fin(bm.cagr);
    s.excess_total = fin(cm.total_return - bm.total_return);
    s.excess_cagr = fin(cm.cagr - bm.cagr);
    s.net_total_return = fin(nm.total_return);
    s.net_cagr = fin(nm.cagr);
    s.net_sharpe = fin(nm.sharpe);
    s.net_max_drawdown = fin(nm.max_drawdown);
    s.net_calmar = fin(nm.calmar);
    s.net_excess_total = fin(nm.total_return - bm.total_return);
    s.net_excess_cagr = fin(nm.cagr - bm.cagr);
    s.fee_drag_cagr = fin(cm.cagr - nm.cagr);
    s.avg_turnover = fin(if n_periods > 0 {
        turn_sum / n_periods as f64
    } else {
        0.0
    });
    s.n_periods = n_periods;
    s.n_overlap_truncated = n_trunc;
    s.beat_rate = fin(if n_periods > 0 {
        excess_wins as f64 / n_periods as f64
    } else {
        0.0
    });
    s.avg_hit_rate = fin(if n_periods > 0 {
        hit_sum / n_periods as f64
    } else {
        0.0
    });
    s.avg_ic = if ic_n > 0 {
        Some(fin(ic_sum / ic_n as f64))
    } else {
        None
    };

    for (year, acc) in years {
        s.yearly.push(YearRow {
            year,
            ret: fin(acc.nav - 1.0),
            bench_ret: fin(acc.bench_nav - 1.0),
            excess: fin(acc.nav - acc.bench_nav),
            net_ret: fin(acc.net_nav - 1.0),
            net_excess: fin(acc.net_nav - acc.bench_nav),
            hit_rate: fin(acc.hit_sum / acc.n.max(1) as f64),
            ic: if acc.ic_n > 0 {
                Some(fin(acc.ic_sum / acc.ic_n as f64))
            } else {
                None
            },
            n: acc.n,
        });
    }

    for f in &ledger.folds {
        let preds: Vec<&Prediction> = settled
            .iter()
            .copied()
            .filter(|p| p.fold_id == f.fold_id)
            .collect();
        let n_preds = ledger
            .predictions
            .iter()
            .filter(|p| p.fold_id == f.fold_id)
            .count();
        let n_settled = preds.len();
        if n_settled == 0 {
            let mut st = fold_empty_stat(f);
            st.n_predictions = n_preds;
            s.fold_stats.push(st);
            continue;
        }
        let mut fnav = 1.0_f64;
        let mut fbnav = 1.0_f64;
        let mut fdates: Vec<Date> = Vec::new();
        let mut fnavs: Vec<f64> = Vec::new();
        let mut fbenches: Vec<f64> = Vec::new();
        // 逐折统计与 OOS 曲线共用同一套「有效周期」（重叠期已截断/跳过），不再重复复利
        let fold_first_buy = settled
            .iter()
            .enumerate()
            .find(|(i, p)| p.fold_id == f.fold_id && eff[*i].is_some())
            .and_then(|(_, p)| {
                p.settlement
                    .as_ref()
                    .and_then(|st| parse_date(&st.buy_date))
            });
        if let Some(d) = fold_first_buy {
            fdates.push(d);
            fnavs.push(1.0);
            fbenches.push(1.0);
        }
        let mut fh = 0.0;
        let mut fic_sum = 0.0;
        let mut fic_n = 0usize;
        let mut wins = 0usize;
        let mut fcount = 0usize;
        for (i, p) in settled.iter().enumerate() {
            if p.fold_id != f.fold_id {
                continue;
            }
            let Some(e) = eff[i].as_ref() else {
                continue;
            };
            fnav *= 1.0 + e.r_g;
            fbnav *= 1.0 + e.r_b;
            if let Some(d) = parse_date(&e.eff_sell) {
                fdates.push(d);
                fnavs.push(fin(fnav));
                fbenches.push(fin(fbnav));
            }
            fh += e.hit;
            if let Some(ic) = e.ic {
                fic_sum += ic;
                fic_n += 1;
            }
            if e.beat {
                wins += 1;
            }
            fcount += 1;
        }
        let fm = period_metrics(&fdates, &fnavs);
        let fb = period_metrics(&fdates, &fbenches);
        let total_return = fin(fm.total_return);
        let bench_return = fin(fb.total_return);
        let excess = fin(total_return - bench_return);
        s.fold_stats.push(FoldStat {
            fold_id: f.fold_id,
            train_start: f.train_start.clone(),
            train_end: f.train_end.clone(),
            test_start: f.test_start.clone(),
            test_end: f.test_end.clone(),
            selected: f.selected.clone(),
            n_predictions: n_preds,
            n_settled,
            total_return,
            cagr: fin(fm.cagr),
            sharpe: fin(fm.sharpe),
            max_drawdown: fin(fm.max_drawdown),
            bench_return,
            excess,
            hit_rate: fin(fh / fcount.max(1) as f64),
            ic: if fic_n > 0 {
                Some(fin(fic_sum / fic_n as f64))
            } else {
                None
            },
            beat_bench: excess > 0.0,
            beat_rate: fin(wins as f64 / fcount.max(1) as f64),
        });
    }
    s
}

/// 一期预测的等权名单权重（可买可卖股票优先；没有时退回全部名单）。
fn pick_weights(st: &Settlement) -> HashMap<String, f64> {
    let used: Vec<&PickResult> = st
        .picks
        .iter()
        .filter(|x| x.tradable && x.ret.is_some())
        .collect();
    let src: Vec<&PickResult> = if used.is_empty() {
        st.picks.iter().collect()
    } else {
        used
    };
    if src.is_empty() {
        return HashMap::new();
    }
    let w = 1.0 / src.len() as f64;
    src.iter().map(|x| (x.symbol.clone(), w)).collect()
}

/// 折边界重叠期按截断日重算的组合/基准收益、命中率与 IC。
struct Recomp {
    ret: f64,
    bench_ret: f64,
    hit_rate: f64,
    ic: Option<f64>,
}

/// 把一期预测的持有期截断到 `trunc` 日（以 `trunc` 日开盘卖出，无开盘价则用当日收盘），
/// 重新计算组合收益（可买可卖股票口径）、基准收益、命中率与 Spearman IC。
fn recompute_period_until(
    md: &MarketData,
    ext: Option<&ExtCtx>,
    st: &Settlement,
    params: &Candidate,
    buy_date: Date,
    trunc: Date,
) -> Option<Recomp> {
    let is_cb = params.strategy == "cb_low";
    let mut used = Bucket::default();
    let mut fallback = Bucket::default();
    for pick in &st.picks {
        let mut ret: Option<f64> = None;
        let mut tradable = false;
        if is_cb {
            if let Some(e) = ext {
                let bo = e
                    .cb_rows
                    .get(&buy_date)
                    .and_then(|m| m.get(&pick.symbol))
                    .copied();
                let so = e
                    .cb_rows
                    .get(&trunc)
                    .and_then(|m| m.get(&pick.symbol))
                    .copied();
                if let (Some((bo, _, _)), Some((so, sc, _))) = (bo, so) {
                    let sell_px = if so > 0.0 { so } else { sc };
                    if bo > 0.0 && sell_px > 0.0 {
                        ret = Some(sell_px / bo - 1.0);
                        tradable = true;
                    }
                }
            }
        } else if let Some(id) = md.id_of(&pick.symbol) {
            if let Some(Some(s)) = md.series.get(id as usize) {
                let buy_px = s.adj_open_at(buy_date);
                let sell_px = s
                    .adj_open_at(trunc)
                    .or_else(|| adj_close_on_or_before(s, trunc));
                if let (Some(b), Some(se)) = (buy_px, sell_px) {
                    if b > 0.0 && se > 0.0 {
                        ret = Some(se / b - 1.0);
                        let limit_up = match s.open_at(buy_date) {
                            Some(px) => md.is_limit_up(&pick.symbol, buy_date, px),
                            None => true,
                        };
                        tradable = !limit_up;
                    }
                }
            }
        }
        if let Some(v) = ret {
            fallback.add(pick.score, v, v > 0.0);
            if tradable {
                used.add(pick.score, v, v > 0.0);
            }
        }
    }
    let b = if used.n > 0 { used } else { fallback };
    if b.n == 0 {
        return None;
    }
    let bench_buy = index_close_on_or_before(md, BENCH_CODE, buy_date);
    let bench_sell = index_close_on_or_before(md, BENCH_CODE, trunc);
    let bench_ret = match (bench_buy, bench_sell) {
        (Some(a), Some(x)) if a > 0.0 => x / a - 1.0,
        _ => 0.0,
    };
    Some(Recomp {
        ret: fin(b.sum_ret / b.n as f64),
        bench_ret: fin(bench_ret),
        hit_rate: fin(b.n_hit as f64 / b.n as f64),
        ic: spearman(&b.xs, &b.ys).map(fin),
    })
}

/// 单期有效收益（t35：持仓重叠时截断到下一期买入日，避免重叠区间被复利两次）。
struct EffPeriod {
    eff_sell: String,
    r_g: f64,
    r_b: f64,
    hit: f64,
    ic: Option<f64>,
    beat: bool,
}

/// 对一组按 `predict_date` 升序、已结算的预测逐期计算有效收益：
/// 若下一期买入日早于本期卖出日（折边界重叠、或跌停/停牌顺延导致的重叠），把本期
/// 卖出日截断到下一期买入日重算（需要行情数据）；无法重算（无行情数据）的周期返回
/// `None`（跳过，下一期已覆盖同一时段）。返回 `(有效周期列表, 被截断的周期数)`。
fn effective_periods(
    md: Option<&MarketData>,
    ext: Option<&ExtCtx>,
    preds: &[&Prediction],
) -> (Vec<Option<EffPeriod>>, usize) {
    let mut n_trunc = 0usize;
    let mut eff: Vec<Option<EffPeriod>> = Vec::with_capacity(preds.len());
    for i in 0..preds.len() {
        let p = preds[i];
        let Some(st) = p.settlement.as_ref() else {
            eff.push(None);
            continue;
        };
        let mut e = EffPeriod {
            eff_sell: st.sell_date.clone(),
            r_g: st.ret,
            r_b: st.bench_ret,
            hit: st.hit_rate,
            ic: st.ic,
            beat: st.beat_bench,
        };
        let next_buy = preds
            .get(i + 1)
            .and_then(|np| np.settlement.as_ref())
            .map(|x| x.buy_date.clone());
        if let Some(nb) = next_buy.as_ref() {
            if nb.as_str() < st.sell_date.as_str() {
                let rec = match (md, parse_date(&st.buy_date), parse_date(nb)) {
                    (Some(m), Some(buy), Some(trunc)) => {
                        recompute_period_until(m, ext, st, &p.params, buy, trunc)
                    }
                    _ => None,
                };
                match rec {
                    Some(x) => {
                        e.eff_sell = nb.clone();
                        e.r_g = x.ret;
                        e.r_b = x.bench_ret;
                        e.hit = x.hit_rate;
                        e.ic = x.ic;
                        e.beat = e.r_g > e.r_b;
                        n_trunc += 1;
                    }
                    None => {
                        eff.push(None);
                        continue;
                    }
                }
            }
        }
        eff.push(Some(e));
    }
    (eff, n_trunc)
}

// ---------------------------------------------------------------------------
// 自学习闭环汇总（t23，派生字段）
// ---------------------------------------------------------------------------

struct LearnYearAcc {
    nav: f64,
    equal_nav: f64,
    bench_nav: f64,
    pred_n: usize,
    hit_sum: f64,
    hit_n: usize,
    ic_sum: f64,
    ic_n: usize,
    beat_n: usize,
}

impl LearnYearAcc {
    fn new() -> Self {
        Self {
            nav: 1.0,
            equal_nav: 1.0,
            bench_nav: 1.0,
            pred_n: 0,
            hit_sum: 0.0,
            hit_n: 0,
            ic_sum: 0.0,
            ic_n: 0,
            beat_n: 0,
        }
    }
}

/// 由账本里的自学习臂预测、学习组合（共识信号）预测与权重快照派生「自学习闭环」汇总（t23）。
///
/// 口径（`docs/self-learning-design.md` §3）：
/// * **学习组合**：核心股票臂（10 臂）的加权共识。信号日 T 收盘，每个核心臂对全市场打分做
///   横截面百分位秩 `z_k(s) = (pct_rank − 0.5)/0.2887`，按当期权重合成
///   `SIG(s) = Σ_k w_k z_k(s) / Σ_k w_k`（只对当日有信号的臂求和），取前 20 只，
///   T+1 开盘买入、持有 10 个交易日；结果记在 `composite_predictions`（`arm_id = "composite"`）。
/// * **等权基线**：同一合成口径但核心臂等权（`arm_id = "composite_eq"`）；policy = Equal 时两者一致。
/// * **lag2**：`as_of = T` 的权重只引用卖出日 ≤ T 的已结算臂记录
///   （见 [`crate::selflearn::update_weights`]）。
/// * **逐臂表现**：各臂自己的 top N 预测结算（权重学习的观测来源）。
/// * 平均命中率 / 平均 IC / 胜基准比例取自学习组合（共识）的已结算预测。
pub fn compute_learn_summary(
    ledger: &Ledger,
    arms: &[LearnArm],
    md: Option<&MarketData>,
    ext: Option<&ExtCtx>,
) -> LearnSummary {
    let mut s = LearnSummary::default();
    s.policy = ledger.policy.clone();
    s.n_arms = arms.len();
    s.n_weight_updates = ledger.weights.len();
    s.n_predictions = ledger.learn_predictions.len();
    s.n_pending = ledger
        .learn_predictions
        .iter()
        .filter(|p| p.settlement.is_none())
        .count();
    if let Some(snap) = ledger.weights.last() {
        s.latest_weights_as_of = snap.as_of.clone();
        s.latest_weights = snap.weights.clone();
    }

    let mut settled: Vec<&Prediction> = ledger
        .learn_predictions
        .iter()
        .filter(|p| p.settlement.is_some())
        .collect();
    settled.sort_by(|a, b| {
        a.predict_date
            .cmp(&b.predict_date)
            .then_with(|| a.arm_id.cmp(&b.arm_id))
    });
    s.n_settled = settled.len();

    // ---- 学习组合（共识信号）与等权基线：只用已结算的 composite 预测 ----
    let mut comp: Vec<&Prediction> = ledger
        .composite_predictions
        .iter()
        .filter(|p| p.arm_id == COMPOSITE_ARM_POLICY)
        .collect();
    comp.sort_by(|a, b| a.predict_date.cmp(&b.predict_date));
    s.n_composite = comp.len();
    s.n_composite_settled = comp.iter().filter(|p| p.settlement.is_some()).count();
    s.n_composite_pending = s.n_composite - s.n_composite_settled;
    // t35：composite 周期同样可能因跌停/停牌顺延而重叠 → 截断到下一期买入日（与折口径一致）。
    let comp_settled_preds: Vec<&Prediction> = comp
        .iter()
        .filter(|p| p.settlement.is_some())
        .copied()
        .collect();
    let (comp_eff, _n_comp_trunc) = effective_periods(md, ext, &comp_settled_preds);
    let mut eq_preds: Vec<&Prediction> = ledger
        .composite_predictions
        .iter()
        .filter(|p| p.arm_id == COMPOSITE_ARM_EQUAL && p.settlement.is_some())
        .collect();
    eq_preds.sort_by(|a, b| a.predict_date.cmp(&b.predict_date));
    let (eq_eff, _) = effective_periods(md, ext, &eq_preds);
    let eq_map: HashMap<&str, &EffPeriod> = eq_preds
        .iter()
        .zip(eq_eff.iter())
        .filter_map(|(p, e)| e.as_ref().map(|x| (p.predict_date.as_str(), x)))
        .collect();
    let comp_settled: Vec<(&Prediction, &EffPeriod)> = comp_settled_preds
        .iter()
        .zip(comp_eff.iter())
        .filter_map(|(p, e)| e.as_ref().map(|x| (*p, x)))
        .collect();

    if let Some((first_pred, _)) = comp_settled.first() {
        let first_date = first_pred.predict_date.clone();
        s.oos_start = Some(first_date.clone());
        s.curve.push(CurvePoint {
            date: first_date.clone(),
            nav: 1.0,
            bench_nav: 1.0,
            net_nav: 0.0,
        });
        s.equal_curve.push(CurvePoint {
            date: first_date.clone(),
            nav: 1.0,
            bench_nav: 1.0,
            net_nav: 0.0,
        });
        let mut curve_dates: Vec<Date> = Vec::new();
        let mut curve_nav: Vec<f64> = Vec::new();
        let mut curve_bench: Vec<f64> = Vec::new();
        let mut curve_eq: Vec<f64> = Vec::new();
        if let Some(d) = parse_date(&first_date) {
            curve_dates.push(d);
            curve_nav.push(1.0);
            curve_bench.push(1.0);
            curve_eq.push(1.0);
        }
        let mut nav = 1.0_f64;
        let mut bnav = 1.0_f64;
        let mut eq_nav = 1.0_f64;
        let mut last_date = first_date.clone();
        let mut years: BTreeMap<i32, LearnYearAcc> = BTreeMap::new();
        let mut hit_sum = 0.0_f64;
        let mut ic_sum = 0.0_f64;
        let mut ic_n = 0usize;
        let mut wins = 0usize;
        for (p, e) in &comp_settled {
            let date = &p.predict_date;
            let r = e.r_g;
            let br = e.r_b;
            let er = eq_map.get(date.as_str()).map(|x| x.r_g).unwrap_or(r);
            nav *= 1.0 + r;
            bnav *= 1.0 + br;
            eq_nav *= 1.0 + er;
            s.curve.push(CurvePoint {
                date: date.to_string(),
                nav: fin(nav),
                bench_nav: fin(bnav),
                net_nav: 0.0,
            });
            s.equal_curve.push(CurvePoint {
                date: date.to_string(),
                nav: fin(eq_nav),
                bench_nav: fin(bnav),
                net_nav: 0.0,
            });
            if let Some(d) = parse_date(date) {
                curve_dates.push(d);
                curve_nav.push(fin(nav));
                curve_bench.push(fin(bnav));
                curve_eq.push(fin(eq_nav));
            }
            last_date = date.to_string();
            hit_sum += e.hit;
            if let Some(ic) = e.ic {
                ic_sum += ic;
                ic_n += 1;
            }
            if e.beat {
                wins += 1;
            }
            let year = date
                .get(0..4)
                .and_then(|x| x.parse::<i32>().ok())
                .unwrap_or(0);
            let acc = years.entry(year).or_insert_with(LearnYearAcc::new);
            acc.nav *= 1.0 + r;
            acc.equal_nav *= 1.0 + er;
            acc.bench_nav *= 1.0 + br;
            acc.pred_n += 1;
            acc.hit_sum += e.hit;
            acc.hit_n += 1;
            if let Some(ic) = e.ic {
                acc.ic_sum += ic;
                acc.ic_n += 1;
            }
            if e.beat {
                acc.beat_n += 1;
            }
        }
        s.oos_end = Some(last_date);

        let cm = period_metrics(&curve_dates, &curve_nav);
        let bm = period_metrics(&curve_dates, &curve_bench);
        let em = period_metrics(&curve_dates, &curve_eq);
        s.total_return = fin(cm.total_return);
        s.cagr = fin(cm.cagr);
        s.sharpe = fin(cm.sharpe);
        s.max_drawdown = fin(cm.max_drawdown);
        s.calmar = fin(cm.calmar);
        s.bench_total_return = fin(bm.total_return);
        s.bench_cagr = fin(bm.cagr);
        s.excess_total = fin(cm.total_return - bm.total_return);
        s.excess_cagr = fin(cm.cagr - bm.cagr);
        s.equal_total_return = fin(em.total_return);
        s.equal_cagr = fin(em.cagr);
        s.equal_sharpe = fin(em.sharpe);
        s.equal_max_drawdown = fin(em.max_drawdown);

        let n_set = comp_settled.len() as f64;
        s.avg_hit_rate = fin(hit_sum / n_set);
        s.avg_ic = if ic_n > 0 {
            Some(fin(ic_sum / ic_n as f64))
        } else {
            None
        };
        s.beat_rate = fin(wins as f64 / n_set);

        for (year, acc) in years {
            s.yearly.push(LearnYearRow {
                year,
                ret: fin(acc.nav - 1.0),
                equal_ret: fin(acc.equal_nav - 1.0),
                bench_ret: fin(acc.bench_nav - 1.0),
                excess: fin(acc.nav - acc.bench_nav),
                hit_rate: fin(acc.hit_sum / acc.hit_n.max(1) as f64),
                ic: if acc.ic_n > 0 {
                    Some(fin(acc.ic_sum / acc.ic_n as f64))
                } else {
                    None
                },
                n: acc.pred_n,
                beat_rate: fin(acc.beat_n as f64 / acc.pred_n.max(1) as f64),
            });
        }

        // ---- 逐折：学习组合 vs 等权基线 vs 沪深300 ----
        for f in &ledger.folds {
            let fs_settled: Vec<(&str, &EffPeriod)> = comp_settled
                .iter()
                .filter(|(p, _)| p.fold_id == f.fold_id)
                .map(|(p, e)| (p.predict_date.as_str(), *e))
                .collect();
            let mut fs = LearnFoldStat {
                fold_id: f.fold_id,
                test_start: f.test_start.clone(),
                test_end: f.test_end.clone(),
                ..Default::default()
            };
            fs.n_settled = fs_settled.len();
            fs.weights_start = ledger
                .weights
                .iter()
                .rev()
                .find(|w| w.as_of.as_str() < f.test_start.as_str())
                .or_else(|| ledger.weights.first())
                .map(|w| w.weights.clone())
                .unwrap_or_default();
            if fs_settled.is_empty() {
                s.fold_stats.push(fs);
                continue;
            }
            let mut fnav = 1.0_f64;
            let mut fbnav = 1.0_f64;
            let mut feq = 1.0_f64;
            let mut fdates: Vec<Date> = Vec::new();
            let mut fnv: Vec<f64> = Vec::new();
            let mut fbn: Vec<f64> = Vec::new();
            let mut feqv: Vec<f64> = Vec::new();
            if let Some(d) = parse_date(fs_settled[0].0) {
                fdates.push(d);
                fnv.push(1.0);
                fbn.push(1.0);
                feqv.push(1.0);
            }
            let mut fh = 0.0_f64;
            let mut fic = 0.0_f64;
            let mut ficn = 0usize;
            let mut fwins = 0usize;
            for (date, e) in &fs_settled {
                let er = eq_map.get(date).map(|x| x.r_g).unwrap_or(e.r_g);
                fnav *= 1.0 + e.r_g;
                fbnav *= 1.0 + e.r_b;
                feq *= 1.0 + er;
                if let Some(d) = parse_date(date) {
                    fdates.push(d);
                    fnv.push(fin(fnav));
                    fbn.push(fin(fbnav));
                    feqv.push(fin(feq));
                }
                fh += e.hit;
                if let Some(ic) = e.ic {
                    fic += ic;
                    ficn += 1;
                }
                if e.beat {
                    fwins += 1;
                }
            }
            let fm = period_metrics(&fdates, &fnv);
            let fb = period_metrics(&fdates, &fbn);
            let fe = period_metrics(&fdates, &feqv);
            fs.total_return = fin(fm.total_return);
            fs.cagr = fin(fm.cagr);
            fs.sharpe = fin(fm.sharpe);
            fs.max_drawdown = fin(fm.max_drawdown);
            fs.bench_return = fin(fb.total_return);
            fs.excess = fin(fs.total_return - fs.bench_return);
            fs.equal_return = fin(fe.total_return);
            fs.hit_rate = fin(fh / fs_settled.len() as f64);
            fs.ic = if ficn > 0 {
                Some(fin(fic / ficn as f64))
            } else {
                None
            };
            fs.beat_bench = fs.excess > 0.0;
            fs.beat_rate = fin(fwins as f64 / fs_settled.len() as f64);
            s.fold_stats.push(fs);
        }
    }

    // ---- 逐臂表现（各臂自己的 top N 预测结算 = 权重学习的观测来源） ----
    let last_snap = ledger.weights.last();
    for a in arms {
        let ps: Vec<&Prediction> = settled
            .iter()
            .copied()
            .filter(|p| p.arm_id == a.arm_id)
            .collect();
        let n_preds = ledger
            .learn_predictions
            .iter()
            .filter(|p| p.arm_id == a.arm_id)
            .count();
        let mut ap = ArmPerf {
            arm_id: a.arm_id.clone(),
            name: a.name.clone(),
            kind: a.kind.clone(),
            n_predictions: n_preds,
            n_settled: ps.len(),
            ..Default::default()
        };
        if let Some(snap) = last_snap {
            ap.weight = snap
                .weights
                .iter()
                .find(|(id, _)| id == &a.arm_id)
                .map(|x| x.1);
            if let Some(st) = snap.stats.iter().find(|x| x.arm_id == a.arm_id) {
                ap.n_obs = st.n_obs;
                ap.ewma = st.ewma;
            }
        }
        if !ps.is_empty() {
            // t35：逐臂周期同样做重叠截断（与折/学习组合口径一致）。
            let (peff, _) = effective_periods(md, ext, &ps);
            let mut adates: Vec<Date> = Vec::new();
            let mut anavs: Vec<f64> = Vec::new();
            let mut anav = 1.0_f64;
            if let Some(d) = parse_date(&ps[0].predict_date) {
                adates.push(d);
                anavs.push(1.0);
            }
            let mut sum_ret = 0.0;
            let mut sum_ex = 0.0;
            let mut sum_h = 0.0;
            let mut ic_s = 0.0;
            let mut ic_n = 0usize;
            let mut wins = 0usize;
            let mut n_used = 0usize;
            for (p, e) in ps.iter().zip(peff.iter()) {
                let Some(e) = e.as_ref() else {
                    continue;
                };
                n_used += 1;
                anav *= 1.0 + e.r_g;
                if let Some(d) = parse_date(&p.predict_date) {
                    adates.push(d);
                    anavs.push(fin(anav));
                }
                sum_ret += e.r_g;
                sum_ex += e.r_g - e.r_b;
                sum_h += e.hit;
                if let Some(ic) = e.ic {
                    ic_s += ic;
                    ic_n += 1;
                }
                if e.beat {
                    wins += 1;
                }
            }
            let am = period_metrics(&adates, &anavs);
            let n = n_used.max(1) as f64;
            ap.total_return = fin(am.total_return);
            ap.cagr = fin(am.cagr);
            ap.sharpe = fin(am.sharpe);
            ap.max_drawdown = fin(am.max_drawdown);
            ap.avg_ret = fin(sum_ret / n);
            ap.avg_excess = fin(sum_ex / n);
            ap.avg_hit_rate = fin(sum_h / n);
            ap.avg_ic = if ic_n > 0 {
                Some(fin(ic_s / ic_n as f64))
            } else {
                None
            };
            ap.beat_rate = fin(wins as f64 / n);
        }
        s.arm_stats.push(ap);
    }
    s
}

// ---------------------------------------------------------------------------
// 版本化落盘（append-only）
// ---------------------------------------------------------------------------

/// 默认账本目录（`<output>/walkforward`）。
pub fn default_ledger_dir() -> PathBuf {
    qcore::resolve_output_dir("walkforward")
}

/// 按资金池返回账本目录：默认池用 `walkforward/`，其他池用 `walkforward/pools/<pool_id>/`，
/// 不同资金池的 `ledger_vNNNN.json` 互不覆盖（t14 虚拟资金池可各自独立追加）。
pub fn ledger_dir_for(pool_id: &str) -> PathBuf {
    let base = default_ledger_dir();
    let id = pool_id.trim();
    if id.is_empty() || id == default_pool_id() {
        return base;
    }
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    base.join("pools").join(safe)
}

/// 列出目录内所有账本版本，按版本号升序。
pub fn ledger_versions(dir: &Path) -> Vec<(u32, PathBuf)> {
    let mut v = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(rest) = name.strip_prefix("ledger_v") {
                if let Some(num) = rest.strip_suffix(".json") {
                    if let Ok(n) = num.parse::<u32>() {
                        v.push((n, e.path()));
                    }
                }
            }
        }
    }
    v.sort_by_key(|x| x.0);
    v
}

/// 读取最新版本账本。
pub fn load_latest_ledger(dir: &Path) -> Option<(u32, Ledger)> {
    for (n, p) in ledger_versions(dir).into_iter().rev() {
        if let Ok(txt) = fs::read_to_string(&p) {
            if let Ok(mut l) = serde_json::from_str::<Ledger>(&txt) {
                l.version = n;
                return Some((n, l));
            }
        }
    }
    None
}

/// 以新版本落盘：`ledger_vNNNN.json`，`parent_version` 指向上一版本；旧版本文件不动。
pub fn save_new_version(dir: &Path, ledger: &mut Ledger) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let versions = ledger_versions(dir);
    let prev = versions.last().map(|x| x.0).unwrap_or(0);
    let next = prev + 1;
    ledger.version = next;
    ledger.parent_version = if prev > 0 { Some(prev) } else { None };
    let path = dir.join(format!("ledger_v{:04}.json", next));
    let txt = serde_json::to_string_pretty(ledger)?;
    fs::write(&path, txt)?;
    Ok(path)
}

pub fn ledger_to_json(ledger: &Ledger) -> Result<String> {
    Ok(serde_json::to_string_pretty(ledger)?)
}

pub fn load_ledger_file(path: &Path) -> Option<Ledger> {
    let txt = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Ledger>(&txt).ok()
}

#[allow(dead_code)]
fn _keep_default_date_used() -> String {
    default_date()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn period_metrics_annualizes_by_calendar_days() {
        // 2014-01-01 → 2015-01-01 恰好一年，净值 1.0 → 1.10：年化应≈10%
        // （旧口径按 252 个交易日/年会把仅 1 个点的曲线年化放大到离谱的量级）
        let d0 = parse_date("2014-01-01").unwrap();
        let d1 = parse_date("2015-01-01").unwrap();
        let m = period_metrics(&[d0, d1], &[1.0, 1.10]);
        assert!((m.total_return - 0.10).abs() < 1e-9, "total={}", m.total_return);
        assert!((m.cagr - 0.10).abs() < 1e-3, "cagr={}", m.cagr);
    }

    #[test]
    fn period_metrics_long_span_cagr_is_not_inflated() {
        // 约 13 年翻 2.4 倍：年化 ≈ 2.4^(1/13)-1 ≈ 6.9%（不是 53%）
        let d0 = parse_date("2014-01-03").unwrap();
        let d1 = parse_date("2026-12-17").unwrap();
        let m = period_metrics(&[d0, d1], &[1.0, 2.3976]);
        assert!(m.cagr > 0.05 && m.cagr < 0.09, "cagr={}", m.cagr);
        assert!((m.max_drawdown - 0.0).abs() < 1e-9);
    }

    #[test]
    fn json_float_roundtrip_is_bit_exact() {
        // serde_json 默认（未开 float_roundtrip）解析 16-17 位有效数字会差 1 ULP，
        // 这些是账本 summary 里真实出现过的值。
        let vals = [
            0.12035921407722716_f64,
            0.048512345286281455,
            1.0522476419925781,
            0.9624896159777963,
            0.3407854327681966,
            2.397607758992394,
        ];
        for v in vals {
            let s = serde_json::to_string(&v).unwrap();
            let back: f64 = serde_json::from_str(&s).unwrap();
            assert_eq!(back.to_bits(), v.to_bits(), "roundtrip mismatch for {s}");
        }
    }

    #[test]
    fn ledger_json_roundtrip_equals_and_is_not_changed() {
        // 回归：账本落盘后再读回，必须与内存中的账本完全相等，
        // 否则 ledger_changed 会误判为「有新变化」而每次运行都写新版本。
        let mut l = Ledger::new(&WfConfig::default(), &DataVersion::default());
        l.summary.total_return = 0.12035921407722716;
        l.summary.cagr = 0.06984342181873804;
        l.summary.bench_cagr = 0.048512345286281455;
        l.summary.max_drawdown = 0.3407854327681966;
        l.summary.curve.push(CurvePoint {
            date: "2014-01-10".into(),
            nav: 1.0522476419925781,
            bench_nav: 0.9624896159777963,
            net_nav: 0.0,
        });
        l.summary.curve.push(CurvePoint {
            date: "2026-12-17".into(),
            nav: 2.397607758992394,
            bench_nav: 1.8470747920722976,
            net_nav: 0.0,
        });
        let txt = serde_json::to_string_pretty(&l).unwrap();
        let back: Ledger = serde_json::from_str(&txt).unwrap();
        assert_eq!(back, l);
        assert!(!ledger_changed(&l, &back), "roundtripped ledger must not look changed");

        // 口径修复导致 summary 变化时，仍应判定为有变化
        let mut changed = back.clone();
        changed.summary.cagr += 0.01;
        assert!(ledger_changed(&l, &changed));
    }

    #[test]
    fn learn_summary_equal_policy_equals_equal_weight_baseline() {
        let cfg = WfConfig::default();
        let mut l = Ledger::new(&cfg, &DataVersion::default());
        let arms = learn_arms(false);
        let mk = |arm: &str, ret: f64, bench: f64, hit: f64, ic: f64| Prediction {
            pool_id: "walkforward".into(),
            predict_date: "2020-01-02".into(),
            data_cutoff: "2020-01-02".into(),
            fold_id: 1,
            params: Candidate::default(),
            picks: vec![],
            status: "settled".into(),
            settlement: Some(Settlement {
                buy_date: "2020-01-03".into(),
                sell_date: "2020-01-13".into(),
                hold_days: 10,
                ret,
                bench_ret: bench,
                excess: ret - bench,
                hit_rate: hit,
                ic: Some(ic),
                n_picks: 20,
                n_valid: 20,
                n_tradable: 20,
                n_used: 20,
                beat_bench: ret > bench,
                settled_at_data_date: "2020-01-13".into(),
                picks: vec![],
            }),
            arm_id: arm.into(),
        };
        l.policy = WeightPolicy::Equal;
        l.learn_predictions = vec![
            mk("microcap", 0.10, 0.01, 0.6, 0.3),
            mk("lowvol_lb120", 0.02, 0.01, 0.4, 0.1),
        ];
        // 学习组合（共识信号）与等权基线各一条（Equal 政策下同分布）
        let comp_params = Candidate {
            strategy: "composite".into(),
            lookback: 0,
            top: COMPOSITE_TOP,
            rebalance: COMPOSITE_REBALANCE,
        };
        let mk_c = |arm: &str, ret: f64, bench: f64, hit: f64, ic: f64| {
            let mut p = mk(arm, ret, bench, hit, ic);
            p.params = comp_params.clone();
            p
        };
        l.composite_predictions = vec![
            mk_c(COMPOSITE_ARM_POLICY, 0.06, 0.02, 0.55, 0.20),
            mk_c(COMPOSITE_ARM_EQUAL, 0.06, 0.02, 0.55, 0.20),
        ];
        let s = compute_learn_summary(&l, &arms, None, None);
        assert_eq!(s.policy, WeightPolicy::Equal);
        assert_eq!(s.n_arms, arms.len());
        assert_eq!(s.n_settled, 2);
        assert_eq!(s.n_pending, 0);
        assert_eq!(s.n_composite, 1);
        assert_eq!(s.n_composite_settled, 1);
        assert_eq!(s.n_composite_pending, 0);
        // 学习组合取共识信号结算：Equal 政策下与等权基线一致
        assert!((s.total_return - 0.06).abs() < 1e-9, "total={}", s.total_return);
        assert!((s.equal_total_return - 0.06).abs() < 1e-9);
        assert!((s.total_return - s.equal_total_return).abs() < 1e-12);
        assert!((s.avg_hit_rate - 0.55).abs() < 1e-9);
        assert!((s.avg_ic.unwrap() - 0.20).abs() < 1e-9);
        assert!((s.beat_rate - 1.0).abs() < 1e-9);
        assert_eq!(s.curve.len(), 2);
        assert_eq!(s.equal_curve.len(), 2);
        assert_eq!(s.arm_stats.len(), arms.len());
        // 逐臂统计仍来自各臂自己的预测（microcap 结算 1 条）
        let mc = s
            .arm_stats
            .iter()
            .find(|a| a.arm_id == "microcap")
            .expect("microcap arm stat");
        assert_eq!(mc.n_predictions, 1);
        assert_eq!(mc.n_settled, 1);
        assert!((mc.total_return - 0.10).abs() < 1e-9);
        assert_eq!(s.yearly.len(), 1);
        assert_eq!(s.yearly[0].n, 1);
    }

    #[test]
    fn z_ranks_uses_average_ties() {
        // 降序 [3.0, 2.0, 2.0, 1.0]：n=4，秩 4 / 2.5,2.5 / 1
        let z = z_ranks(&[3.0, 2.0, 2.0, 1.0]);
        assert_eq!(z.len(), 4);
        assert!((z[0] - (1.0 - 0.5) / 0.2887).abs() < 1e-12);
        assert!((z[1] - (0.625 - 0.5) / 0.2887).abs() < 1e-12);
        assert!((z[2] - z[1]).abs() < 1e-12);
        assert!((z[3] - (0.25 - 0.5) / 0.2887).abs() < 1e-12);
    }

    // ---- t35：折边界重叠去重 + 净口径 + T+1 可买/可卖约束 ----

    fn dt(s: &str) -> Date {
        parse_date(s).unwrap()
    }

    /// 合成行情：10 个交易日、2 只股票（AAA 每日 +1 元，BBB 每日 −1 元，前复权价=原始价）、
    /// 沪深 300 每日 +1%。无涨跌停约束（由测试自行插入）。
    fn build_overlap_md() -> (MarketData, Vec<Date>) {
        let cal: Vec<Date> = [
            "2023-12-25",
            "2023-12-26",
            "2023-12-27",
            "2023-12-28",
            "2023-12-29",
            "2024-01-02",
            "2024-01-03",
            "2024-01-04",
            "2024-01-05",
            "2024-01-08",
        ]
        .iter()
        .map(|s| dt(s))
        .collect();
        let mk = |base: f64, step: f64| -> Series {
            let mut s = Series::default();
            for (i, &d) in cal.iter().enumerate() {
                let px = base + step * i as f64;
                s.dates.push(d);
                s.open.push(px);
                s.high.push(px);
                s.low.push(px);
                s.close.push(px);
                s.volume.push(1e6);
                s.amount.push(1e8);
                s.adj_open.push(px);
                s.adj_close.push(px);
            }
            s
        };
        let mut day_symbols: BTreeMap<Date, Vec<u32>> = BTreeMap::new();
        for &d in &cal {
            day_symbols.insert(d, vec![0, 1]);
        }
        let mut idx = Vec::new();
        let mut lvl = 1000.0;
        for &d in &cal {
            idx.push((d, lvl));
            lvl *= 1.01;
        }
        let md = MarketData {
            symbols: vec!["AAA".into(), "BBB".into()],
            symbol_id: [("AAA".to_string(), 0u32), ("BBB".to_string(), 1u32)]
                .into_iter()
                .collect(),
            series: vec![Some(mk(10.0, 1.0)), Some(mk(20.0, -1.0))],
            day_symbols,
            limits: crate::market::FastMap::default(),
            st: HashMap::new(),
            mv: crate::market::FastMap::default(),
            list_dates: HashMap::new(),
            adj: HashMap::new(),
            index: [("000300.SH".to_string(), idx)].into_iter().collect(),
        };
        (md, cal)
    }

    fn overlap_pred(fold_id: usize, predict: &str, rebalance: usize) -> Prediction {
        Prediction {
            pool_id: "walkforward".into(),
            predict_date: predict.into(),
            data_cutoff: predict.into(),
            fold_id,
            params: Candidate {
                strategy: "microcap".into(),
                lookback: 60,
                top: 2,
                rebalance,
            },
            picks: vec![
                Pick {
                    rank: 1,
                    symbol: "AAA".into(),
                    score: 1.0,
                    weight: 0.5,
                },
                Pick {
                    rank: 2,
                    symbol: "BBB".into(),
                    score: 0.5,
                    weight: 0.5,
                },
            ],
            status: "pending".into(),
            settlement: None,
            arm_id: String::new(),
        }
    }

    #[test]
    fn oos_curve_dedups_fold_boundary_overlap_and_reports_net() {
        let (md, cal) = build_overlap_md();
        let last = *cal.last().unwrap();
        // 折 1：predict 2023-12-26（T+1 买入 12-27），rebalance=5 → 名义卖出 2024-01-04
        // 折 2：predict 2024-01-02（T+1 买入 01-03），rebalance=2 → 卖出 2024-01-05
        // → 折 2 买入日 01-03 早于折 1 卖出日 01-04：折 1 必须截断到 01-03 开盘，避免重叠区间复利两次
        let mut p1 = overlap_pred(1, "2023-12-26", 5);
        let mut p2 = overlap_pred(2, "2024-01-02", 2);
        p1.settlement = settle_prediction(&md, &cal, None, &p1, last);
        p2.settlement = settle_prediction(&md, &cal, None, &p2, last);
        let st1 = p1.settlement.clone().expect("p1 settled");
        let st2 = p2.settlement.clone().expect("p2 settled");
        assert_eq!(st1.buy_date, "2023-12-27");
        assert_eq!(st1.sell_date, "2024-01-04");
        assert_eq!(st2.buy_date, "2024-01-03");
        assert_eq!(st2.sell_date, "2024-01-05");
        assert!((st1.ret - (17.0 / 12.0 - 1.0 + 13.0 / 18.0 - 1.0) / 2.0).abs() < 1e-12);

        let cfg = WfConfig::default();
        let mut l = Ledger::new(&cfg, &DataVersion::default());
        l.predictions = vec![p1.clone(), p2.clone()];

        let s = compute_summary_with(&l, Some(&md), None);
        // 截断后的两期收益：折 1 = 12-27 开盘 → 01-03 开盘（AAA 16/12-1、BBB 14/18-1）
        let r1: f64 = ((16.0 / 12.0 - 1.0) + (14.0 / 18.0 - 1.0)) / 2.0; // 1/18
        let r2: f64 = ((18.0 / 16.0 - 1.0) + (12.0 / 14.0 - 1.0)) / 2.0; // -1/112
        assert!((r1 - 1.0 / 18.0).abs() < 1e-12);
        assert!((r2 + 1.0 / 112.0).abs() < 1e-12);
        let b1 = 1.01_f64.powi(4) - 1.0;
        let b2 = 1.01_f64.powi(2) - 1.0;
        let cost: f64 = 0.0003 + 0.00001 + 0.0005 + 0.0003 + 0.0005 + 0.00001 + 0.0005; // 0.00212
        assert!((cost - 0.00212).abs() < 1e-12);
        let gross = (1.0 + r1) * (1.0 + r2) - 1.0;
        let net = (1.0 + r1) * (1.0 - cost) * (1.0 + r2) - 1.0;
        let bench = (1.0 + b1) * (1.0 + b2) - 1.0;

        assert_eq!(s.n_settled, 2);
        assert_eq!(s.n_periods, 2, "两期都计入 OOS");
        assert_eq!(s.n_overlap_truncated, 1, "折边界重叠期被截断 1 次");
        // 曲线：起点（首期买入日）+ 截断日 01-03 + 第二期卖出日 01-05（不是 01-04）
        assert_eq!(s.curve.len(), 3);
        assert_eq!(s.curve[0].date, "2023-12-27");
        assert_eq!(s.curve[1].date, "2024-01-03");
        assert_eq!(s.curve[2].date, "2024-01-05");
        assert!((s.curve[1].nav - (1.0 + r1)).abs() < 1e-12);
        assert!((s.curve[2].nav - (1.0 + gross)).abs() < 1e-12);
        assert!((s.curve[1].net_nav - (1.0 + r1) * (1.0 - cost)).abs() < 1e-12);
        assert!((s.curve[2].net_nav - (1.0 + net)).abs() < 1e-12);
        assert!((s.total_return - gross).abs() < 1e-12);
        assert!((s.net_total_return - net).abs() < 1e-12);
        assert!((s.bench_total_return - bench).abs() < 1e-12);
        assert!((s.net_excess_total - (net - bench)).abs() < 1e-12);
        assert!((s.avg_turnover - 0.5).abs() < 1e-12, "首期换手 1、次期名单不变换手 0");
        assert!((s.beat_rate - 0.5).abs() < 1e-12);
        assert!((s.avg_hit_rate - 0.5).abs() < 1e-12);
        assert_eq!(s.yearly.len(), 1);
        assert_eq!(s.yearly[0].year, 2024);
        assert_eq!(s.yearly[0].n, 2);
        assert!((s.yearly[0].ret - gross).abs() < 1e-12);
        assert!((s.yearly[0].net_ret - net).abs() < 1e-12);
        assert!((s.yearly[0].bench_ret - bench).abs() < 1e-12);

        // 不带行情数据：无法重算截断收益 → 跳过重叠期（只计第 2 期），绝不重复计入
        let s0 = compute_summary(&l);
        assert_eq!(s0.n_periods, 1);
        assert_eq!(s0.curve.len(), 2);
        assert_eq!(s0.curve[1].date, "2024-01-05");
        assert!((s0.total_return - r2).abs() < 1e-12);
    }

    #[test]
    fn settle_excludes_unbuyable_pick_and_defers_limit_down_sell() {
        let (mut md, cal) = build_overlap_md();
        let last = *cal.last().unwrap();
        // AAA 在买入日 12-27 一字涨停（开盘 = 涨停价）→ 买不进，不计入收益/命中率/IC
        md.limits.insert(
            (0u32, dt("2023-12-27")),
            qcore::Limit {
                up: Some(12.0),
                down: None,
            },
        );
        // BBB 在名义卖出日 01-02 跌停（开盘 = 跌停价）→ 卖不出，顺延到下一交易日 01-03 开盘成交
        md.limits.insert(
            (1u32, dt("2024-01-02")),
            qcore::Limit {
                up: None,
                down: Some(15.0),
            },
        );
        // predict 12-26（T+1 买入 12-27），rebalance=3 → 名义卖出 01-02（idx 5）
        let mut p = overlap_pred(1, "2023-12-26", 3);
        let st = settle_prediction(&md, &cal, None, &p, last).expect("settled");
        assert_eq!(st.buy_date, "2023-12-27");
        assert!(!st.picks[0].tradable, "AAA 涨停买不进");
        assert!(st.picks[1].tradable);
        assert_eq!(st.n_valid, 2);
        assert_eq!(st.n_tradable, 1);
        assert_eq!(st.n_used, 1, "只有可买可卖的 BBB 参与聚合");
        // BBB：12-27 开盘 18 → 01-03 开盘 14（01-02 跌停顺延）
        let want = 14.0 / 18.0 - 1.0;
        assert!((st.ret - want).abs() < 1e-12, "ret={} want={}", st.ret, want);
        assert_eq!(st.hit_rate, 0.0);
        assert!(st.ic.is_none(), "n_used=1 时 IC 为 null");
        assert_eq!(st.sell_date, "2024-01-03", "卖出日顺延到 01-03");
        assert_eq!(st.hold_days, 4);
        // 基准按实际卖出日 01-03（idx 6）与买入日 12-27（idx 2）计
        let b = 1.01_f64.powi(4) - 1.0;
        assert!((st.bench_ret - b).abs() < 1e-12);
        p.settlement = Some(st);
        assert_eq!(p.status, "pending", "结算函数不改状态字段");
    }

}
