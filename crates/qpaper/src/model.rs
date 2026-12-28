//! 虚拟资金池：数据模型与参数。
//!
//! 每个资金池 = 策略类型 + 参数（lookback/top/rebalance/择时/股票池/费用）+ 初始资金 + 起始日期 + 状态。
//! 账本表（paper_signals / paper_orders / paper_trades / paper_nav / paper_runs）只追加，
//! 已发生的预测、委托、成交、每日净值永不改写；paper_positions 是当前持仓快照。

use serde::{Deserialize, Serialize};

use qcore::FeeConfig;
use qengine::{BoardFilter, SelectParams, StrategyKind};

/// 基准指数（沪深300）。
pub const BENCHMARK: &str = "000300.SH";

/// 池状态。
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_STOPPED: &str = "stopped";
pub const STATUS_ARCHIVED: &str = "archived";

/// 策略选项（名称, 中文显示）。
/// 前 4 个是技术指标/风格策略（`qengine::StrategyKind`）；后 2 个是研究落地选股：
/// `b_all5`（Study B 多因子）与 `cb_low`（可转债低价），由 `qpaper::screen` 打分。
pub const STRATEGY_CHOICES: [(&str, &str); 7] = [
    ("lowvol", "低波动"),
    ("microcap", "微盘"),
    ("momentum", "动量"),
    ("reversal", "反转"),
    ("b_all5", "B_all5 多因子"),
    ("cb_low", "可转债低价"),
    ("etf3", "ETF三资产 40/30/30"),
];

/// 策略中文名。
pub fn strategy_display(name: &str) -> &'static str {
    STRATEGY_CHOICES
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, v)| *v)
        .unwrap_or("未知")
}

/// 状态中文名。
pub fn status_display(s: &str) -> &'static str {
    match s {
        STATUS_RUNNING => "运行中",
        STATUS_STOPPED => "已停止",
        STATUS_ARCHIVED => "已归档",
        _ => "未知",
    }
}

/// 一个资金池的全部策略与费用参数（用户可编辑；起始日期在有历史后锁定）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PoolConfig {
    pub name: String,
    /// lowvol | microcap | momentum | reversal
    pub strategy: String,
    pub lookback: usize,
    pub top: usize,
    /// 调仓周期（交易日）：每 N 个交易日收盘选股，次日开盘撮合。
    pub rebalance: usize,
    /// 指数择时，如 "000300.SH:20"（指数收盘 < SMA20 时空仓）；空 = 不择时。
    pub market_filter: String,
    /// main | all
    pub board: String,
    pub min_amount: f64,
    pub min_list_days: i32,
    pub exclude_st: bool,
    /// 股票池（行情库 symbol 或 6 位代码，逗号/空白分隔）；空 = 全市场按板块过滤。
    pub universe_codes: Vec<String>,
    pub commission_rate: f64,
    pub commission_min: f64,
    pub stamp_duty_rate: f64,
    pub transfer_fee_rate: f64,
    pub slippage_bps: f64,
    /// 初始资金（元），用户自由输入。
    pub initial_capital: f64,
    /// 起始日期 YYYY-MM-DD：只处理该日及之后的交易日。
    pub start_date: String,
    /// Regime 降仓叠加层（默认关闭）："" = 关闭；"hmm3_p50_zero" = 高波概率>0.5 调仓日空仓；
    /// "hmm3_p50_half" = 高波概率>0.5 调仓日半仓。仅调仓日读取，不改变选股与成交约束。
    pub regime_overlay: String,
}

impl Default for PoolConfig {
    fn default() -> Self {
        let f = FeeConfig::default();
        Self {
            name: "低波 250 · Top10 · 10日调仓".into(),
            strategy: "lowvol".into(),
            lookback: 250,
            top: 10,
            rebalance: 10,
            market_filter: String::new(),
            board: "main".into(),
            min_amount: 50_000_000.0,
            min_list_days: 120,
            exclude_st: true,
            universe_codes: Vec::new(),
            commission_rate: f.commission_rate,
            commission_min: f.commission_min,
            stamp_duty_rate: f.stamp_duty_rate,
            transfer_fee_rate: f.transfer_fee_rate,
            slippage_bps: f.slippage_bps,
            initial_capital: 1_000_000.0,
            start_date: String::new(),
            regime_overlay: String::new(),
        }
    }
}

impl PoolConfig {
    /// 费用模型。
    pub fn fee(&self) -> FeeConfig {
        FeeConfig {
            commission_rate: self.commission_rate,
            commission_min: self.commission_min,
            stamp_duty_rate: self.stamp_duty_rate,
            transfer_fee_rate: self.transfer_fee_rate,
            slippage_bps: self.slippage_bps,
        }
    }

    /// 策略枚举。
    pub fn strategy_kind(&self) -> Option<StrategyKind> {
        StrategyKind::parse(&self.strategy, self.lookback.max(1))
    }

    /// B_all5 多因子选股（`qpaper::screen::select_b_all5`）。
    pub fn is_b_all5(&self) -> bool {
        self.strategy == "b_all5"
    }

    /// 可转债低价（独立行情面板，`qpaper::screen::select_cb_low`）。
    pub fn is_cb(&self) -> bool {
        self.strategy == "cb_low"
    }

    /// ETF 三资产年度再平衡（独立 ETF 分片库，`qpaper::etf3`；不选股、250 交易日再平衡）。
    pub fn is_etf3(&self) -> bool {
        self.strategy == "etf3"
    }

    /// 选股参数。
    pub fn select_params(&self) -> SelectParams {
        SelectParams {
            top_k: self.top.max(1),
            board: BoardFilter::parse(&self.board),
            min_amount: self.min_amount.max(0.0),
            min_list_days: self.min_list_days.max(0),
            exclude_st: self.exclude_st,
        }
    }

    /// 解析指数择时 "code:window"（容忍纯代码，默认 20 日）。
    pub fn market_filter_parsed(&self) -> Option<(String, usize)> {
        let s = self.market_filter.trim();
        if s.is_empty() {
            return None;
        }
        let (code, win) = match s.split_once(':') {
            Some((c, w)) => (c.trim(), w.trim().parse::<usize>().unwrap_or(20)),
            None => (s, 20),
        };
        if code.is_empty() {
            return None;
        }
        Some((code.to_ascii_uppercase(), win.max(2)))
    }

    /// 股票池代码（去空、去重，保持输入顺序）。
    pub fn universe_list(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in &self.universe_codes {
            let c = c.trim();
            if !c.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                out.push(c.to_string());
            }
        }
        out
    }

    /// 一行参数摘要。
    pub fn label(&self) -> String {
        if self.is_etf3() {
            return "etf3 510300 40% / 513100 30% / 518880 30% · 250 交易日再平衡".into();
        }
        let mut s = format!(
            "{} lb{} top{} rb{}",
            self.strategy, self.lookback, self.top, self.rebalance
        );
        if let Some((code, win)) = self.market_filter_parsed() {
            s.push_str(&format!(" 择时{}:{}", code, win));
        }
        if !self.universe_list().is_empty() {
            s.push_str(&format!(" 股票池{}只", self.universe_list().len()));
        }
        if !self.regime_overlay.is_empty() {
            s.push_str(&format!(" regime={}", self.regime_overlay));
        }
        s
    }

    /// 参数校验；返回第一条错误。
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("资金池名称不能为空".into());
        }
        if name.chars().count() > 40 {
            return Err("资金池名称不能超过 40 个字符".into());
        }
        if !STRATEGY_CHOICES.iter().any(|(k, _)| *k == self.strategy) {
            let keys: Vec<&str> = STRATEGY_CHOICES.iter().map(|(k, _)| *k).collect();
            return Err(format!(
                "未知策略 {}（可选: {}）",
                self.strategy,
                keys.join(" | ")
            ));
        }
        // ETF 三资产池不选股：lookback/top/rebalance/择时/股票池/板块等参数不适用（normalized 固定为模板值）
        if !self.is_etf3() {
            if self.lookback < 2 || self.lookback > 500 {
                return Err("回看窗口 lookback 需在 2 ~ 500 之间".into());
            }
            if self.top < 1 || self.top > 100 {
                return Err("持股数 top 需在 1 ~ 100 之间".into());
            }
            if self.rebalance < 1 || self.rebalance > 60 {
                return Err("调仓周期 rebalance 需在 1 ~ 60 之间".into());
            }
        }
        if !self.initial_capital.is_finite()
            || self.initial_capital < 10_000.0
            || self.initial_capital > 1e12
        {
            return Err("初始资金需在 1 万 ~ 1 万亿之间".into());
        }
        if qcore::parse_date(self.start_date.trim()).is_none() {
            return Err(format!("起始日期非法（需 YYYY-MM-DD）: {}", self.start_date));
        }
        if !self.is_etf3() {
            if !self.market_filter.trim().is_empty() {
                let s = self.market_filter.trim();
                let (code, win) = match s.split_once(':') {
                    Some((c, w)) => (c.trim(), w.trim().parse::<usize>()),
                    None => (s, Ok(20)),
                };
                if code.is_empty() {
                    return Err("指数择时格式应为 代码:窗口，如 000300.SH:20".into());
                }
                match win {
                    Ok(w) if (2..=250).contains(&w) => {}
                    _ => return Err("指数择时窗口需在 2 ~ 250 之间（格式 代码:窗口）".into()),
                }
            }
            if self.board != "main" && self.board != "all" {
                return Err("板块过滤 board 只能是 main 或 all".into());
            }
            if !crate::regime::overlay_valid(&self.regime_overlay) {
                return Err(format!(
                    "Regime 降仓取值非法: {}（可选: 空 = 关闭 | hmm3_p50_zero | hmm3_p50_half）",
                    self.regime_overlay
                ));
            }
            if !self.min_amount.is_finite() || self.min_amount < 0.0 {
                return Err("最小日均成交额不能为负".into());
            }
            if self.min_list_days < 0 || self.min_list_days > 2000 {
                return Err("最小上市天数需在 0 ~ 2000 之间".into());
            }
        }
        let checks: [(&str, f64, f64, f64); 5] = [
            ("佣金费率", self.commission_rate, 0.0, 0.01),
            ("最低佣金", self.commission_min, 0.0, 100.0),
            ("印花税率", self.stamp_duty_rate, 0.0, 0.01),
            ("过户费率", self.transfer_fee_rate, 0.0, 0.01),
            ("滑点(bp)", self.slippage_bps, 0.0, 200.0),
        ];
        for (label, v, lo, hi) in checks {
            if !v.is_finite() || v < lo || v > hi {
                return Err(format!("{label} 需在 {lo} ~ {hi} 之间"));
            }
        }
        Ok(())
    }

    /// 规范化：去空白、代码大写、起始日期 trim。
    pub fn normalized(&self) -> PoolConfig {
        let mut c = self.clone();
        c.name = c.name.trim().to_string();
        c.strategy = c.strategy.trim().to_ascii_lowercase();
        c.market_filter = c.market_filter.trim().to_string();
        c.board = c.board.trim().to_ascii_lowercase();
        c.start_date = c.start_date.trim().to_string();
        c.regime_overlay = c.regime_overlay.trim().to_ascii_lowercase();
        c.universe_codes = c.universe_list();
        if c.is_etf3() {
            // ETF 三资产池：固定为三资产模板（不选股、不做择时/板块/股票池过滤）
            c.lookback = 60;
            c.top = 3;
            c.rebalance = crate::etf3::ETF3_REBALANCE_DAYS;
            c.board = "all".into();
            c.market_filter = String::new();
            c.regime_overlay = String::new();
            c.min_amount = 0.0;
            c.min_list_days = 0;
            c.exclude_st = false;
            c.universe_codes = Vec::new();
        }
        c
    }
}

/// 资金池（运行状态 + 现金 + 已处理到的交易日序号）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    pub pool_id: String,
    pub config: PoolConfig,
    /// running | stopped | archived
    pub status: String,
    /// 已处理的交易日个数（对「起始日期起 md.day_symbols 的交易日序列」的下标）。
    pub day_index: i64,
    /// 最后一个已处理交易日 YYYY-MM-DD；空 = 尚未执行。
    pub last_date: String,
    /// 最近一次生成调仓信号的交易日。
    pub last_signal_date: String,
    /// 已生成委托、等待次日开盘撮合的调仓信号日；空 = 无待执行委托。
    pub pending_signal_date: String,
    /// 收盘后的现金。
    pub cash: f64,
    pub created_at: String,
    pub updated_at: String,
}

/// 预测/目标名单（调仓日收盘）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SignalRow {
    pub pool_id: String,
    pub signal_date: String,
    pub rank_no: i32,
    pub symbol: String,
    pub score: f64,
    pub weight: f64,
    pub close_price: f64,
    pub created_at: String,
}

/// 委托（调仓日收盘生成，次日开盘撮合）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrderRow {
    pub order_id: String,
    pub pool_id: String,
    pub signal_date: String,
    pub symbol: String,
    pub side: String, // buy | sell
    pub qty: i64,
    pub ref_price: f64,
    pub reason: String,
    pub created_at: String,
}

/// 成交/拒绝回报（每笔委托恰好一条，只追加）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TradeRow {
    pub trade_id: String,
    pub order_id: String,
    pub pool_id: String,
    pub signal_date: String,
    pub trade_date: String,
    pub symbol: String,
    pub side: String,
    pub qty: i64,
    pub price: f64,
    pub amount: f64,
    pub fee: f64,
    pub status: String, // filled | rejected
    pub note: String,
    pub created_at: String,
}

/// 当前持仓快照（可整体替换，不属于只追加账本）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PositionRow {
    pub pool_id: String,
    pub symbol: String,
    pub qty: i64,
    pub available: i64,
    pub avg_cost: f64,
    pub last_price: f64,
    pub market_value: f64,
    pub unrealized_pnl: f64,
    pub updated_date: String,
}

/// 每日净值（只追加）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NavRow {
    pub pool_id: String,
    pub trade_date: String,
    pub nav: f64,
    pub bench_nav: f64,
    pub equity: f64,
    pub cash: f64,
    pub market_value: f64,
    pub daily_pnl: f64,
    pub benchmark_close: f64,
    pub created_at: String,
}

/// 每日执行记录（只追加，同时是「同一交易日只执行一次」的幂等凭据）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRow {
    pub pool_id: String,
    pub trade_date: String,
    pub executed_signal_date: String,
    pub new_signal_date: String,
    pub n_orders: i32,
    pub n_filled: i32,
    pub n_rejected: i32,
    pub nav: f64,
    pub equity: f64,
    pub cash: f64,
    pub secs: f64,
    pub data_source: String,
    pub created_at: String,
    /// Regime 降仓当日状态：off（关闭）| risk_on（φ ≤ 0.5）| risk_off（φ > 0.5）。
    pub regime_state: String,
    /// 当日 HMM3 高波状态概率 φ_t（3 位小数）；关闭时也存（便于事后对比），无数据为 0。
    pub regime_p_high: f64,
    /// 概率所用交易日 YYYY-MM-DD。
    pub regime_asof: String,
    /// 当日目标仓位系数：1.0 / 0.5 / 0.0（关闭或无数据恒为 1.0）。
    pub target_exposure: f64,
    /// 展示说明（如 "hmm3_p50_zero：HMM3 高波概率 0.948 > 0.5 → 目标仓位 0"）。
    pub regime_note: String,
}

/// 池列表/详情共用的汇总。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PoolSummary {
    pub pool: Pool,
    pub total_equity: f64,
    pub nav: f64,
    pub total_return: f64,
    pub today_pnl: f64,
    pub today_pnl_pct: f64,
    pub bench_nav: f64,
    pub excess_return: f64,
    pub n_positions: usize,
    pub n_orders: usize,
    pub n_trades: usize,
    pub n_nav: usize,
    pub latest_nav_date: String,
}

/// 单个池的完整详情。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PoolDetail {
    pub summary: PoolSummary,
    pub nav: Vec<NavRow>,
    pub positions: Vec<PositionRow>,
    /// 最新在前（最多 300 条）。
    pub orders: Vec<OrderRow>,
    /// 最新在前（最多 300 条）。
    pub trades: Vec<TradeRow>,
    /// 最近一个信号日的目标名单。
    pub signals: Vec<SignalRow>,
    /// 最新在前（最多 40 条）。
    pub runs: Vec<RunRow>,
}

/// 单个池一次执行的结果。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PoolRunReport {
    pub pool_id: String,
    pub name: String,
    pub strategy: String,
    pub status: String,
    pub days_processed: usize,
    pub from_date: String,
    pub to_date: String,
    pub n_orders: usize,
    pub n_filled: usize,
    pub n_rejected: usize,
    pub nav: f64,
    pub equity: f64,
    pub cash: f64,
    pub total_return: f64,
    pub today_pnl: f64,
    pub latest_date: String,
    pub up_to_date: bool,
    pub message: String,
    pub logs: Vec<String>,
    // —— 最新交易日的 Regime 降仓输出（`regime_overlay` 关闭时 state=off、target_exposure=1.0） ——
    pub regime_state: String,
    pub regime_p_high: f64,
    pub regime_asof: String,
    pub target_exposure: f64,
    pub regime_note: String,
}

/// 一次批量执行（所有运行中的池）的结果。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BatchReport {
    /// 数据源说明（快照 / DuckDB 缓存，不回退 Parquet）。
    pub data_source: String,
    pub latest_data_date: String,
    /// 行情载入耗时（秒）；未载入时为 0。
    pub load_secs: f64,
    /// 执行耗时（秒）。
    pub run_secs: f64,
    pub reports: Vec<PoolRunReport>,
    pub logs: Vec<String>,
    /// 无需执行时的原因（如「已是最新」）。
    pub skipped_reason: Option<String>,
}

/// 当前本地时间（东八区，与桌面端一致）`YYYY-MM-DD HH:MM:SS`。
pub fn now_local() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local = secs + 8 * 3600;
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let (y, m, d) = qcore::civil_from_days(days as i32);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y,
        m,
        d,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// 今天（东八区）的日期。
pub fn today_local() -> qcore::Date {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    ((secs + 8 * 3600).div_euclid(86_400)) as qcore::Date
}

/// 自动模式状态（`paper_auto_state` 单行）：开关 + 上次检查时间 / 数据日期 / 结果。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoState {
    /// 自动模式开关：应用启动 / 数据同步后自动检查并执行。
    pub enabled: bool,
    /// 上次自动检查时间（本地时间）。
    pub last_check_at: String,
    /// 上次自动检查时看到的最新数据交易日。
    pub last_data_date: String,
    /// ok | noop | partial | error | disabled
    pub last_status: String,
    pub last_message: String,
    pub updated_at: String,
}

impl Default for AutoState {
    fn default() -> Self {
        Self {
            enabled: true,
            last_check_at: String::new(),
            last_data_date: String::new(),
            last_status: String::new(),
            last_message: String::new(),
            updated_at: String::new(),
        }
    }
}

/// 每日自动任务运行记录（`paper_auto_runs`，只追加）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoRunRow {
    pub run_id: String,
    /// startup | data_sync | manual | cli
    pub trigger: String,
    /// 本次检查看到的最新数据交易日。
    pub data_date: String,
    pub started_at: String,
    pub finished_at: String,
    pub secs: f64,
    pub pools_total: i32,
    pub pools_run: i32,
    pub pools_skipped: i32,
    pub n_candidates: i32,
    /// ok | noop | partial | error | disabled
    pub status: String,
    pub message: String,
    pub created_at: String,
}

/// 每日候选名单一行（`paper_candidates`，按交易日 + 策略只追加）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateRow {
    pub trade_date: String,
    /// 策略键：lowvol | microcap | momentum | reversal | b_all5 | cb_low | wf_current
    pub strategy: String,
    pub symbol: String,
    pub rank: i32,
    pub score: f64,
    /// 来源资金池（为空表示策略级每日候选）
    pub pool_id: String,
    pub created_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_valid() {
        let mut c = PoolConfig::default();
        c.start_date = "2024-01-02".into();
        assert!(c.validate().is_ok(), "{:?}", c.validate());
    }

    #[test]
    fn validate_rejects_bad_inputs() {
        let mut c = PoolConfig::default();
        c.start_date = "2024-01-02".into();
        c.initial_capital = 100.0;
        assert!(c.validate().is_err());
        c.initial_capital = 100_000.0;
        c.strategy = "foo".into();
        assert!(c.validate().is_err());
        c.strategy = "lowvol".into();
        c.start_date = "2024/01/02".into();
        assert!(c.validate().is_err());
        c.start_date = "2024-01-02".into();
        c.market_filter = "000300.SH:1".into();
        assert!(c.validate().is_err());
        c.market_filter = "000300.SH:20".into();
        assert_eq!(c.market_filter_parsed(), Some(("000300.SH".into(), 20)));
        assert!(c.validate().is_ok());
    }
}
