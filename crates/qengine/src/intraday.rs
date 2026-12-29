//! 盘中分钟级因子、实时预测与分钟级回测（t24）。
//!
//! 数据口径：
//! - 分钟线位于 `<data>/stock/1m/<YYYY>/<YYYY-MM>.part-NN.parquet`，列 `ts`（bar 结束时刻 UTC ms）、
//!   `symbol`（`600000.XSHG` 形式）、OHLC/volume/amount；按 `(symbol, ts)` 排序，241 根/日
//!   （09:30 集合竞价 bar + 09:31–11:30 + 13:01–15:00，无 13:00 bar）。
//! - 北京日期 = `(ts + 8h) / 86400000`（与日线 `Date` 口径一致）；`sec_of_day` 返回北京秒。
//!
//! 因子依据 t12 分钟因子研究（scripts/research/t12_dir1_minute*.py）：`rv / range / min_lr / max_lr /
//! gap / v_first30 / v_last30` 对次日开盘到再下一日开盘（fwd_oo）有横截面预测力（IC 显著但多头超额弱，
//! 扣费后不足以单独作为主策略），因此本模块只做**盘中择时/信号**：横截面排序打分 + 置信度 + 说明，
//! 并提供分钟级执行回测（A 股 T+1、涨跌停、交易时段、佣金/印花税/滑点）用于诚实评估。
//!
//! 实时行情可叠加在最近一个完整分钟日因子上（`apply_tick`），或从零用 `factors_from_tick` 降级计算。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use qcore::{
    civil_from_days, compute_metrics, format_date, year_of, Date, FeeConfig, Limit, Metrics, Side,
};
use qdata::Store;

/// 集合竞价 / 开盘 bar 的北京秒（09:30）。
pub const AUCTION_SEC: i32 = 34200;
/// 上午收盘（11:30）。
pub const AM_CLOSE_SEC: i32 = 41400;
/// 下午开盘（13:00，数据无 13:00 bar，第一根是 13:01）。
pub const PM_OPEN_SEC: i32 = 46800;
/// 默认信号时点：14:30（尾盘前）。
pub const SIGNAL_SEC: i32 = 52200;
/// 收盘（15:00）。
pub const CLOSE_SEC: i32 = 54000;
/// 默认候选池大小（按近 5 日成交额排序）。
pub const DEFAULT_POOL: usize = 160;
/// 默认每日选出的预测名单数量。
pub const DEFAULT_TOP_N: usize = 20;
/// 默认信号前至少需要的分钟 bar 数（约 60 分钟）。
pub const DEFAULT_MIN_BARS: usize = 60;
/// 跌停/停牌无法卖出时最多顺延的交易日数。
pub const MAX_DELAY_DAYS: u32 = 5;
/// 初始资金（回测内部记账）。
pub const INITIAL_CAPITAL: f64 = 1_000_000.0;

// ---------------------------------------------------------------------------
// 时间辅助
// ---------------------------------------------------------------------------

/// 北京时间的日内秒（0..86400）。
pub fn sec_of_day(ts_ms: i64) -> i32 {
    let bj = ts_ms + 8 * 3_600_000;
    (bj.rem_euclid(86_400_000) / 1000) as i32
}

/// bar 时间戳（UTC ms）对应的北京交易日。
pub fn date_of_ts_ms(ts_ms: i64) -> Date {
    ((ts_ms + 8 * 3_600_000).div_euclid(86_400_000)) as Date
}

/// 北京交易日某秒对应的时间戳（UTC ms）。
pub fn ts_of(date: Date, sec: i32) -> i64 {
    date as i64 * 86_400_000 - 28_800_000 + sec as i64 * 1000
}

/// 是否在 A 股连续竞价/集合竞价时段内（09:30–11:30、13:00–15:00）。
pub fn in_session(sec: i32) -> bool {
    (AUCTION_SEC..=AM_CLOSE_SEC).contains(&sec) || (PM_OPEN_SEC..=CLOSE_SEC).contains(&sec)
}

/// 标准交易分钟序列（241 个：09:30、09:31..11:30、13:01..15:00）。
pub fn session_secs() -> Vec<i32> {
    let mut v = Vec::with_capacity(241);
    v.push(AUCTION_SEC);
    v.extend(((AUCTION_SEC + 60)..=AM_CLOSE_SEC).step_by(60));
    v.extend(((PM_OPEN_SEC + 60)..=CLOSE_SEC).step_by(60));
    v
}

// ---------------------------------------------------------------------------
// 数据结构
// ---------------------------------------------------------------------------

/// 单根分钟 bar。
#[derive(Clone, Copy, Debug, Default)]
pub struct MinuteBar {
    /// bar 结束时刻（UTC ms）。
    pub ts: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub amount: f64,
}

/// 某标的某交易日的全部分钟 bar。
#[derive(Clone, Debug)]
pub struct MinuteSeries {
    pub symbol: String,
    pub date: Date,
    pub bars: Vec<MinuteBar>,
}

/// 实时行情快照（由 qdesk 从 qrealtime::Quote 转换，避免 qengine 依赖 qrealtime）。
#[derive(Clone, Debug, Default)]
pub struct LiveTick {
    pub price: f64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub prev_close: f64,
    pub volume: f64,
    pub amount: f64,
    /// Unix 秒。
    pub ts: i64,
}

/// 分钟因子（单标的单日截面输入）。
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct MinuteFactors {
    pub n_bars: usize,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub amount: f64,
    pub prev_close: Option<f64>,
    /// 日内已实现波动：sqrt(sum(逐分钟对数收益^2))。
    pub rv: f64,
    /// 日内振幅：(high - low) / open。
    pub range: f64,
    /// 最大单分钟涨幅（对数收益最大值）。
    pub max_lr: f64,
    /// 最小单分钟涨幅（对数收益最小值，通常为负）。
    pub min_lr: f64,
    /// 开盘前 30 分钟成交额占比（09:30–10:00）。
    pub v_first30: f64,
    /// 最后 30 根 bar 成交额占比（完整日为 14:30–15:00；盘中为最近 30 分钟）。
    pub v_last30: f64,
    /// open / prev_close - 1。
    pub gap: f64,
    /// 最近 30 分钟涨幅（或实时价格相对开盘涨幅）。
    pub mom30: f64,
    /// 收盘位置：(close - low) / (high - low)，0..1。
    pub close_pos: f64,
    /// 最后一根 bar 的北京秒。
    pub last_sec: i32,
    /// 最后一根 bar 的 UTC ms（实时叠加时为行情时间戳）。
    pub last_ts: i64,
    /// 因子来源说明：分钟线 / 分钟线+实时行情 / 实时行情(无分钟线)。
    pub data_source: String,
    /// 是否由实时行情叠加/降级得到。
    pub live: bool,
    /// 是否缺分钟线、仅用实时行情降级计算。
    pub degraded: bool,
}

/// 单因子对得分的贡献。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FactorContribution {
    pub key: String,
    pub label: String,
    pub value: f64,
    /// 标准化贡献，[-1, 1]；正为有利。
    pub contribution: f64,
    pub favorable: bool,
}

/// 预测名单的一行。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntradayPrediction {
    pub symbol: String,
    pub name: String,
    /// 0..100，50 为中性；>50 偏多。
    pub score: f64,
    /// 0..1 置信度。
    pub confidence: f64,
    pub confidence_label: String,
    /// 偏多 / 中性 / 偏空。
    pub direction: String,
    /// 经验映射：±1% 对应 score 0/100；不是收益承诺。
    pub expected_ret: f64,
    pub price: f64,
    /// 相对昨收涨跌幅。
    pub pct_chg: f64,
    pub factors: MinuteFactors,
    pub contribs: Vec<FactorContribution>,
    pub reason: String,
    pub data_source: String,
    pub live: bool,
}

/// 因子定义：key、中文标签、方向符号（+1 值越大越好，-1 值越小越好）。
/// 依据 t12：`[-rv, -range, -max_lr, +min_lr, +gap, +v_last30, -v_first30]`。
pub const FACTORS: [(&str, &str, f64); 7] = [
    ("rv", "波动率 rv", -1.0),
    ("range", "振幅 range", -1.0),
    ("max_lr", "最大单分钟涨幅", -1.0),
    ("min_lr", "最大单分钟跌幅", 1.0),
    ("gap", "跳空 gap", 1.0),
    ("v_last30", "尾盘放量", 1.0),
    ("v_first30", "早盘放量", -1.0),
];

fn factor_value(f: &MinuteFactors, key: &str) -> f64 {
    match key {
        "rv" => f.rv,
        "range" => f.range,
        "max_lr" => f.max_lr,
        "min_lr" => f.min_lr,
        "gap" => f.gap,
        "v_last30" => f.v_last30,
        "v_first30" => f.v_first30,
        _ => 0.0,
    }
}

// ---------------------------------------------------------------------------
// 因子计算
// ---------------------------------------------------------------------------

/// 对一组分钟 bar（按时间升序）计算分钟因子。
///
/// - `bars` 中非交易时段或价格非法的 bar 会被忽略；少于 2 根有效 bar 返回 `None`。
/// - `prev_close` 为昨收（用于 gap）；缺失时 gap=0。
/// - `v_last30` 取最后 30 根有效 bar 的成交额占比，盘中部分数据同样可用。
pub fn compute_factors(bars: &[MinuteBar], prev_close: Option<f64>) -> Option<MinuteFactors> {
    let mut valid: Vec<MinuteBar> = bars
        .iter()
        .copied()
        .filter(|b| {
            b.close > 0.0
                && b.open > 0.0
                && b.high > 0.0
                && b.low > 0.0
                && in_session(sec_of_day(b.ts))
        })
        .collect();
    valid.sort_by_key(|b| b.ts);
    if valid.len() < 2 {
        return None;
    }
    let open = valid[0].open;
    let close = valid[valid.len() - 1].close;
    let mut high = f64::MIN;
    let mut low = f64::MAX;
    let mut amount = 0.0;
    let mut volume = 0.0;
    let mut amount_first = 0.0;
    let mut lr_sum_sq = 0.0;
    let mut max_lr = 0.0_f64;
    let mut min_lr = 0.0_f64;
    let mut prev_c = open;
    for b in &valid {
        high = high.max(b.high);
        low = low.min(b.low);
        amount += b.amount;
        volume += b.volume;
        let s = sec_of_day(b.ts);
        if s <= AUCTION_SEC + 1800 {
            amount_first += b.amount;
        }
        if prev_c > 0.0 && b.close > 0.0 {
            let lr = (b.close / prev_c).ln();
            lr_sum_sq += lr * lr;
            if lr > max_lr {
                max_lr = lr;
            }
            if lr < min_lr {
                min_lr = lr;
            }
        }
        prev_c = b.close;
    }
    if high == f64::MIN || low == f64::MAX || open <= 0.0 {
        return None;
    }
    let n = valid.len();
    let tail_start = n.saturating_sub(30);
    let amount_last: f64 = valid[tail_start..].iter().map(|b| b.amount).sum();
    let v_first30 = if amount > 0.0 {
        amount_first / amount
    } else {
        0.0
    };
    let v_last30 = if amount > 0.0 {
        amount_last / amount
    } else {
        0.0
    };
    let base_idx = if n > 30 { n - 31 } else { 0 };
    let base_c = valid[base_idx].close;
    let mom30 = if base_c > 0.0 {
        close / base_c - 1.0
    } else {
        0.0
    };
    let gap = match prev_close {
        Some(pc) if pc > 0.0 => open / pc - 1.0,
        _ => 0.0,
    };
    let range = (high - low) / open;
    let close_pos = if high > low {
        (close - low) / (high - low)
    } else {
        0.5
    };
    let last = valid[n - 1];
    Some(MinuteFactors {
        n_bars: n,
        open,
        high,
        low,
        close,
        volume,
        amount,
        prev_close: prev_close.filter(|x| *x > 0.0),
        rv: lr_sum_sq.sqrt(),
        range,
        max_lr,
        min_lr,
        v_first30,
        v_last30,
        gap,
        mom30,
        close_pos,
        last_sec: sec_of_day(last.ts),
        last_ts: last.ts,
        data_source: "分钟线".to_string(),
        live: false,
        degraded: false,
    })
}

/// 从单个实时行情快照降级计算因子（无分钟线时使用）。
/// 不可得的分钟因子（rv / max_lr / min_lr / 量能占比）取中性常数，避免在横截面上被错误奖惩。
pub fn factors_from_tick(t: &LiveTick) -> Option<MinuteFactors> {
    if t.price <= 0.0 || t.open <= 0.0 {
        return None;
    }
    let prev = if t.prev_close > 0.0 {
        t.prev_close
    } else {
        t.open
    };
    let high = if t.high > 0.0 {
        t.high.max(t.price)
    } else {
        t.price
    };
    let low = if t.low > 0.0 {
        t.low.min(t.price)
    } else {
        t.price
    };
    let range = (high - low) / t.open;
    let gap = t.open / prev - 1.0;
    let ts_ms = t.ts * 1000;
    Some(MinuteFactors {
        n_bars: 0,
        open: t.open,
        high,
        low,
        close: t.price,
        volume: t.volume,
        amount: t.amount,
        prev_close: Some(prev),
        rv: 0.02,
        range,
        max_lr: 0.0,
        min_lr: 0.0,
        v_first30: 0.5,
        v_last30: 0.5,
        gap,
        mom30: t.price / t.open - 1.0,
        close_pos: if high > low {
            (t.price - low) / (high - low)
        } else {
            0.5
        },
        last_sec: sec_of_day(ts_ms),
        last_ts: ts_ms,
        data_source: "实时行情(无分钟线)".to_string(),
        live: true,
        degraded: true,
    })
}

/// 把实时行情叠加到最近一个完整分钟日的因子上：
/// 用实时价更新 close / high / low / gap / range / close_pos / mom30，保留前一交易日的
/// rv / max_lr / min_lr / 量能占比（并标注来源为「分钟线+实时行情」）。
pub fn apply_tick(base: &MinuteFactors, t: &LiveTick) -> MinuteFactors {
    if t.price <= 0.0 {
        return base.clone();
    }
    let prev = if t.prev_close > 0.0 {
        t.prev_close
    } else {
        base.close
    };
    let open = if t.open > 0.0 { t.open } else { base.open };
    if open <= 0.0 || prev <= 0.0 {
        return base.clone();
    }
    let mut f = base.clone();
    let high = if t.high > 0.0 {
        t.high.max(t.price)
    } else {
        t.price
    };
    let low = if t.low > 0.0 {
        t.low.min(t.price)
    } else {
        t.price
    };
    f.open = open;
    f.high = high;
    f.low = low;
    f.close = t.price;
    f.prev_close = Some(prev);
    f.gap = open / prev - 1.0;
    f.range = (high - low) / open;
    f.close_pos = if high > low {
        (t.price - low) / (high - low)
    } else {
        0.5
    };
    f.mom30 = t.price / open - 1.0;
    if t.volume > 0.0 {
        f.volume = t.volume;
    }
    if t.amount > 0.0 {
        f.amount = t.amount;
    }
    let ts_ms = if t.ts > 0 { t.ts * 1000 } else { f.last_ts };
    f.last_ts = ts_ms;
    if ts_ms > 0 {
        f.last_sec = sec_of_day(ts_ms);
    }
    f.live = true;
    f.degraded = false;
    f.data_source = "分钟线+实时行情".to_string();
    f
}

// ---------------------------------------------------------------------------
// 横截面打分与预测
// ---------------------------------------------------------------------------

/// 平均秩（并列取平均），归一化到 (0, 1]。
fn avg_ranks(values: &[f64]) -> Vec<f64> {
    let n = values.len();
    if n == 0 {
        return Vec::new();
    }
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| {
        values[a]
            .partial_cmp(&values[b])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut ranks = vec![0.0; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && (values[idx[j]] - values[idx[i]]).abs() <= 1e-12 {
            j += 1;
        }
        let avg = ((i + j - 1) as f64) / 2.0 + 1.0;
        for k in i..j {
            ranks[idx[k]] = avg;
        }
        i = j;
    }
    ranks.into_iter().map(|r| r / n as f64).collect()
}

/// 预测输入。
#[derive(Clone, Debug)]
pub struct PredictionInput {
    pub symbol: String,
    pub name: String,
    pub factors: MinuteFactors,
}

fn factor_phrase(key: &str, favorable: bool) -> &'static str {
    match (key, favorable) {
        ("rv", true) => "低波动",
        ("rv", false) => "高波动",
        ("range", true) => "低振幅",
        ("range", false) => "高振幅",
        ("max_lr", true) => "无极端拉升",
        ("max_lr", false) => "盘中急拉",
        ("min_lr", true) => "急跌后有承接",
        ("min_lr", false) => "盘中深跌",
        ("gap", true) => "高开",
        ("gap", false) => "低开",
        ("v_last30", true) => "尾盘放量",
        ("v_last30", false) => "尾盘缩量",
        ("v_first30", true) => "早盘缩量",
        ("v_first30", false) => "早盘放量",
        _ => "其他",
    }
}

fn build_reason(contribs: &[FactorContribution]) -> String {
    let mut pos: Vec<&FactorContribution> =
        contribs.iter().filter(|c| c.contribution > 0.0).collect();
    pos.sort_by(|a, b| {
        b.contribution
            .partial_cmp(&a.contribution)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut neg: Vec<&FactorContribution> =
        contribs.iter().filter(|c| c.contribution < 0.0).collect();
    neg.sort_by(|a, b| {
        a.contribution
            .partial_cmp(&b.contribution)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut parts: Vec<String> = Vec::new();
    let up: Vec<&str> = pos
        .iter()
        .take(2)
        .map(|c| factor_phrase(&c.key, true))
        .collect();
    if !up.is_empty() {
        parts.push(format!("{}占优", up.join("+")));
    }
    if let Some(w) = neg.first() {
        parts.push(format!("{}拖累", factor_phrase(&w.key, false)));
    }
    if parts.is_empty() {
        "因子中性，无明显方向".to_string()
    } else {
        parts.join("；")
    }
}

/// 横截面打分：每个因子做平均秩（并列取平均），按方向符号转为 [-1,1] 贡献，
/// 等权平均映射到 0..100 分。返回按 score 降序（同分按 symbol 升序）的全部标的。
pub fn predict_cross_section(inputs: &[PredictionInput]) -> Vec<IntradayPrediction> {
    let n = inputs.len();
    if n == 0 {
        return Vec::new();
    }
    let mut ranks_by_factor: Vec<Vec<f64>> = Vec::with_capacity(FACTORS.len());
    for (key, _, _) in FACTORS.iter() {
        let vals: Vec<f64> = inputs
            .iter()
            .map(|x| factor_value(&x.factors, key))
            .collect();
        ranks_by_factor.push(avg_ranks(&vals));
    }
    let mut out = Vec::with_capacity(n);
    for (i, inp) in inputs.iter().enumerate() {
        let mut contribs = Vec::with_capacity(FACTORS.len());
        let mut sum = 0.0;
        let mut favorable = 0usize;
        for (fi, (key, label, sign)) in FACTORS.iter().enumerate() {
            let r = ranks_by_factor[fi][i];
            let c = sign * (r - 0.5) * 2.0;
            let fav = c > 0.0;
            if fav {
                favorable += 1;
            }
            sum += c;
            contribs.push(FactorContribution {
                key: (*key).to_string(),
                label: (*label).to_string(),
                value: factor_value(&inp.factors, key),
                contribution: c,
                favorable: fav,
            });
        }
        let raw = sum / FACTORS.len() as f64;
        let score = (50.0 + 50.0 * raw).clamp(0.0, 100.0);
        let agreement = favorable as f64 / FACTORS.len() as f64;
        let strength = ((score - 50.0).abs() / 50.0).min(1.0);
        let f = &inp.factors;
        let coverage = if f.degraded { 0.4 } else { 1.0 };
        let mut conf = 0.30 * coverage + 0.45 * (2.0 * agreement - 1.0).max(0.0) + 0.25 * strength;
        if f.degraded {
            conf *= 0.7;
        } else {
            let completeness = (f.n_bars as f64 / 120.0).min(1.0);
            conf *= 0.7 + 0.3 * completeness;
        }
        let confidence = conf.clamp(0.0, 1.0);
        let confidence_label = if confidence >= 0.65 {
            "高"
        } else if confidence >= 0.45 {
            "中"
        } else {
            "低"
        }
        .to_string();
        let direction = if score >= 58.0 {
            "偏多"
        } else if score <= 42.0 {
            "偏空"
        } else {
            "中性"
        }
        .to_string();
        let expected_ret = (score - 50.0) / 50.0 * 0.01;
        let pct_chg = match f.prev_close {
            Some(pc) if pc > 0.0 => f.close / pc - 1.0,
            _ => 0.0,
        };
        let reason = build_reason(&contribs);
        out.push(IntradayPrediction {
            symbol: inp.symbol.clone(),
            name: inp.name.clone(),
            score,
            confidence,
            confidence_label,
            direction,
            expected_ret,
            price: f.close,
            pct_chg,
            factors: f.clone(),
            contribs,
            reason,
            data_source: f.data_source.clone(),
            live: f.live,
        });
    }
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.symbol.cmp(&b.symbol))
    });
    out
}

/// 便捷函数：取前 `top_n` 名。
pub fn top_predictions(inputs: &[PredictionInput], top_n: usize) -> Vec<IntradayPrediction> {
    let mut all = predict_cross_section(inputs);
    all.truncate(top_n);
    all
}

/// 截至 `date`（不含当日）各标的最近一个交易日的日线收盘价。
pub fn prev_closes(root: &Path, date: Date, symbols: &[String]) -> HashMap<String, f64> {
    let store = Store::new(root);
    let wanted: HashSet<String> = symbols.iter().cloned().collect();
    let y0 = (year_of(date) - 1).max(1990);
    let y1 = year_of(date);
    let mut best: HashMap<String, (Date, f64)> = HashMap::new();
    for y in y0..=y1 {
        if let Ok(dc) = store.read_daily_columns_year(y) {
            for i in 0..dc.len() {
                let s = &dc.symbols[i];
                if wanted.contains(s) && dc.dates[i] < date && dc.close[i] > 0.0 {
                    let d = dc.dates[i];
                    let c = dc.close[i];
                    let e = best.entry(s.clone()).or_insert((d, c));
                    if d > e.0 {
                        *e = (d, c);
                    }
                }
            }
        }
    }
    best.into_iter().map(|(s, (_, c))| (s, c)).collect()
}

/// 盘中预测快照（桌面端一次刷新所需的结果）。
#[derive(Clone, Debug, Default)]
pub struct PredictionSnapshot {
    /// 预测对应的交易日（分钟线最新日期）。
    pub date: Date,
    /// 候选池大小。
    pub pool_size: usize,
    /// 成功计算因子并参与打分的标的数。
    pub scored: usize,
    /// 因分钟线不足无法打分的标的数。
    pub skipped: usize,
    /// 叠加了实时行情的标的数。
    pub live_overlay: usize,
    /// 使用降级因子（仅实时快照）的标的数。
    pub degraded: usize,
    /// 前 `top_n` 名预测（按分数降序）。
    pub predictions: Vec<IntradayPrediction>,
    /// 数据源说明（分钟线 / 分钟线+实时行情）。
    pub source_note: String,
}

/// 取最新有分钟线的交易日，做横截面预测。
///
/// `live_ticks` 为可选的实时行情快照（代码需与分钟线代码一致，如 `600519.XSHG`），
/// 仅当 tick 时间不早于该交易日最后一根分钟线时才叠加，避免用旧快照覆盖收盘数据。
pub fn predict_latest(
    root: &Path,
    universe_size: usize,
    top_n: usize,
    live_ticks: &[(String, LiveTick)],
) -> Result<PredictionSnapshot> {
    if !has_minute_data(root) {
        bail!("缺少分钟线数据：{}（stock/1m 不存在）", root.display());
    }
    let date = match latest_minute_date(root) {
        Some(d) => d,
        None => latest_daily_date(root).context("无法确定最新交易日（缺少分钟线与日线数据）")?,
    };
    let store = Store::new(root);
    let pool = pick_pool(&store, date, universe_size.max(1))?;
    if pool.is_empty() {
        bail!("候选池为空：缺少日线数据（stock/1d）");
    }
    let series = load_minute_days(root, date, date, Some(&pool))?;
    let prev = prev_closes(root, date, &pool);
    let live_map: HashMap<&str, &LiveTick> =
        live_ticks.iter().map(|(s, t)| (s.as_str(), t)).collect();
    let mut inputs: Vec<PredictionInput> = Vec::new();
    let mut skipped = 0usize;
    let mut live_overlay = 0usize;
    for s in &series {
        let pc = prev.get(&s.symbol).copied();
        let Some(mut f) = compute_factors(&s.bars, pc) else {
            skipped += 1;
            continue;
        };
        if let Some(t) = live_map.get(s.symbol.as_str()) {
            // 仅当实时 tick 确实属于该交易日（或晚于最后一根分钟线）才叠加
            let tick_ms = t.ts * 1000;
            if t.ts <= 0 || t.price <= 0.0 {
                inputs.push(PredictionInput {
                    symbol: s.symbol.clone(),
                    name: String::new(),
                    factors: f,
                });
                continue;
            }
            let tick_date = date_of_ts_ms(tick_ms);
            let last_ms = f.last_ts;
            if tick_date == date && (last_ms == 0 || tick_ms >= last_ms || f.n_bars < 241) {
                f = apply_tick(&f, t);
                live_overlay += 1;
            }
        }
        inputs.push(PredictionInput {
            symbol: s.symbol.clone(),
            name: String::new(),
            factors: f,
        });
    }
    if inputs.is_empty() {
        bail!(
            "{} 没有可打分的分钟线标的（候选池 {}，跳过 {}）",
            format_date(date),
            pool.len(),
            skipped
        );
    }
    let degraded = inputs.iter().filter(|x| x.factors.degraded).count();
    let predictions = top_predictions(&inputs, top_n.max(1));
    let source_note = if live_overlay > 0 {
        format!("分钟线 + 实时行情（{} 只叠加）", live_overlay)
    } else {
        "分钟线".to_string()
    };
    Ok(PredictionSnapshot {
        date,
        pool_size: pool.len(),
        scored: inputs.len(),
        skipped,
        live_overlay,
        degraded,
        predictions,
        source_note,
    })
}

// ---------------------------------------------------------------------------
// 分钟线读取（DuckDB 只读扫描 parquet）
// ---------------------------------------------------------------------------

/// DB 优先：分片库存在且与原始数据一致时返回只读连接（不一致/缺失/被锁时 `None`，调用方回退 Parquet）。
fn db_fresh(root: &Path) -> Option<qdata::db::Db> {
    let store = Store::new(root);
    qdata::db::Db::open_fresh_readonly(&qdata::db::default_db_path(), &store)
}

/// 是否具备分钟线数据：DB 优先（`stock_1m` 分片），回退 `stock/1m` 目录。
pub fn has_minute_data(root: &Path) -> bool {
    if let Some(db) = db_fresh(root) {
        if db.has_dataset("stock_1m") {
            return true;
        }
    }
    root.join("stock").join("1m").is_dir()
}

/// 列出覆盖 [start, end] 的分钟线 parquet 文件（按年月排序）。
pub fn minute_files(root: &Path, start: Date, end: Date) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if start > end {
        return out;
    }
    let (mut y, mut m, _) = civil_from_days(start);
    let (ey, em, _) = civil_from_days(end);
    loop {
        let dir = root.join("stock").join("1m").join(y.to_string());
        let prefix = format!("{:04}-{:02}", y, m);
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut files: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension().and_then(|s| s.to_str()) == Some("parquet")
                        && p.file_name()
                            .and_then(|s| s.to_str())
                            .map(|s| s.starts_with(&prefix))
                            .unwrap_or(false)
                })
                .collect();
            files.sort();
            out.extend(files);
        }
        if y == ey && m == em {
            break;
        }
        m += 1;
        if m > 12 {
            m = 1;
            y += 1;
        }
    }
    out
}

/// 读取 [start, end] 的分钟线，返回按 (symbol, date) 分组、时间升序的序列。
/// `symbols` 为 `Some` 时只读取这些标的（`600000.XSHG` 形式）。
/// DB 优先（`stock_1m` 分片，按 ts 范围 + symbols 过滤），DB 不可用或该区间无数据时回退 `stock/1m` Parquet。
pub fn load_minute_days(
    root: &Path,
    start: Date,
    end: Date,
    symbols: Option<&[String]>,
) -> Result<Vec<MinuteSeries>> {
    if let Some(db) = db_fresh(root) {
        if db.has_dataset("stock_1m") {
            let start_ms = ts_of(start, 0);
            let end_ms = ts_of(end + 1, 0);
            if let Ok(rows) = db.read_minute_rows("stock_1m", start_ms, end_ms, symbols) {
                if !rows.is_empty() {
                    let mut map: BTreeMap<(String, Date), Vec<MinuteBar>> = BTreeMap::new();
                    for r in rows {
                        let date = date_of_ts_ms(r.ts);
                        map.entry((r.symbol, date)).or_default().push(MinuteBar {
                            ts: r.ts,
                            open: r.open,
                            high: r.high,
                            low: r.low,
                            close: r.close,
                            volume: r.volume,
                            amount: r.amount,
                        });
                    }
                    let mut out = Vec::with_capacity(map.len());
                    for ((symbol, date), bars) in map {
                        out.push(MinuteSeries { symbol, date, bars });
                    }
                    return Ok(out);
                }
            }
        }
    }
    let files = minute_files(root, start, end);
    if files.is_empty() {
        bail!(
            "分钟线数据缺失：{} 下找不到 {}..{} 的 parquet",
            root.join("stock/1m").display(),
            format_date(start),
            format_date(end)
        );
    }
    let list = files
        .iter()
        .map(|p| {
            format!(
                "'{}'",
                p.to_string_lossy().replace('\\', "/").replace('\'', "''")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let start_ms = ts_of(start, 0);
    let end_ms = ts_of(end + 1, 0);
    let mut sql = format!(
        "SELECT symbol, CAST(ts AS BIGINT), CAST(open AS DOUBLE), CAST(high AS DOUBLE), \
         CAST(low AS DOUBLE), CAST(close AS DOUBLE), CAST(volume AS DOUBLE), CAST(amount AS DOUBLE) \
         FROM read_parquet([{list}], union_by_name=true) \
         WHERE ts >= {start_ms} AND ts < {end_ms}"
    );
    if let Some(syms) = symbols {
        if !syms.is_empty() {
            let in_list = syms
                .iter()
                .map(|s| format!("'{}'", s.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            sql.push_str(&format!(" AND symbol IN ({in_list})"));
        }
    }
    sql.push_str(" ORDER BY symbol, ts");
    let conn = duckdb::Connection::open_in_memory().context("无法创建 DuckDB 内存连接")?;
    let mut stmt = conn.prepare(&sql).context("准备分钟线查询失败")?;
    let mut rows = stmt.query([]).context("执行分钟线查询失败")?;
    let mut map: BTreeMap<(String, Date), Vec<MinuteBar>> = BTreeMap::new();
    while let Some(row) = rows.next().context("读取分钟线行失败")? {
        let symbol: String = row.get(0)?;
        let ts: i64 = row.get(1)?;
        let open: f64 = row.get(2)?;
        let high: f64 = row.get(3)?;
        let low: f64 = row.get(4)?;
        let close: f64 = row.get(5)?;
        let volume: f64 = row.get(6)?;
        let amount: f64 = row.get(7)?;
        let date = date_of_ts_ms(ts);
        map.entry((symbol, date)).or_default().push(MinuteBar {
            ts,
            open,
            high,
            low,
            close,
            volume,
            amount,
        });
    }
    let mut out = Vec::with_capacity(map.len());
    for ((symbol, date), bars) in map {
        out.push(MinuteSeries { symbol, date, bars });
    }
    Ok(out)
}

/// 选候选池：截至 `end` 最近 5 个有日线的交易日，按日均成交额降序取前 `size` 只。
pub fn pick_pool(store: &Store, end: Date, size: usize) -> Result<Vec<String>> {
    let y = year_of(end);
    let mut by_date: BTreeMap<Date, Vec<(String, f64)>> = BTreeMap::new();
    for yy in (y - 1)..=y {
        let Ok(dc) = store.read_daily_columns_year(yy) else {
            continue;
        };
        for i in 0..dc.len() {
            if dc.dates[i] <= end && dc.close[i] > 0.0 && dc.amount[i] > 0.0 {
                by_date
                    .entry(dc.dates[i])
                    .or_default()
                    .push((dc.symbols[i].clone(), dc.amount[i]));
            }
        }
    }
    let recent: Vec<Date> = by_date.keys().rev().take(5).copied().collect();
    if recent.is_empty() {
        return Ok(Vec::new());
    }
    let mut sum: HashMap<String, f64> = HashMap::new();
    for d in &recent {
        if let Some(v) = by_date.get(d) {
            for (s, a) in v {
                *sum.entry(s.clone()).or_insert(0.0) += *a;
            }
        }
    }
    let mut ranked: Vec<(String, f64)> = sum.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    Ok(ranked.into_iter().take(size).map(|(s, _)| s).collect())
}

/// 最近一个有日线的交易日（用于桌面端默认预测时点）。
pub fn latest_daily_date(root: &Path) -> Result<Date> {
    let store = Store::new(root);
    let years = store.daily_years();
    let Some(&y) = years.iter().max() else {
        bail!("没有日线数据");
    };
    let dc = store.read_daily_columns_year(y)?;
    dc.dates.iter().copied().max().context("日线为空")
}

// ---------------------------------------------------------------------------
// 分钟级回测
// ---------------------------------------------------------------------------

/// 分钟级回测配置。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntradayConfig {
    pub start: Date,
    pub end: Date,
    pub universe_size: usize,
    pub top_n: usize,
    /// 信号计算时点（北京秒），默认 14:30。
    pub signal_sec: i32,
    /// 卖出时点（北京秒），默认次日开盘 09:30（T+1 最早可卖时点）。
    pub exit_sec: i32,
    /// 计算因子前至少需要的分钟 bar 数。
    pub min_bars: usize,
    #[serde(skip, default)]
    pub fee: FeeConfig,
}

impl Default for IntradayConfig {
    fn default() -> Self {
        Self {
            start: 0,
            end: 0,
            universe_size: DEFAULT_POOL,
            top_n: DEFAULT_TOP_N,
            signal_sec: SIGNAL_SEC,
            exit_sec: AUCTION_SEC,
            min_bars: DEFAULT_MIN_BARS,
            fee: FeeConfig::default(),
        }
    }
}

/// 回测所需的市场环境（可由真实数据构建，也可在单测中合成）。
#[derive(Clone, Debug, Default)]
pub struct BacktestEnv {
    /// 交易日（升序）。
    pub days: Vec<Date>,
    /// (symbol, date) -> 分钟 bar。
    pub bars: HashMap<(String, Date), Vec<MinuteBar>>,
    /// (symbol, date) -> 涨跌停价。
    pub limits: HashMap<(String, Date), Limit>,
    /// (symbol, date) 是否 ST。
    pub st: HashSet<(String, Date)>,
    /// (symbol, date) -> 日线收盘价（用于昨收与等权基准）。
    pub daily_close: HashMap<(String, Date), f64>,
    /// 候选池。
    pub pool: Vec<String>,
}

/// 单笔分钟级成交记录。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntradayTrade {
    pub symbol: String,
    pub signal_date: Date,
    pub buy_date: Date,
    pub buy_sec: i32,
    pub buy_price: f64,
    pub sell_date: Date,
    pub sell_sec: i32,
    pub sell_price: f64,
    pub qty: u32,
    /// 扣费后净收益率（相对买入总成本）。
    pub ret_net: f64,
    pub hold_minutes: i64,
    /// 持仓期间最大有利偏移（相对买入价）。
    pub mfe: f64,
    /// 持仓期间最大不利偏移（相对买入价）。
    pub mae: f64,
    pub exit_reason: String,
    pub score: f64,
    pub confidence: f64,
}

/// 可序列化的绩效指标视图。
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct MetricsView {
    pub n_days: usize,
    pub total_return: f64,
    pub cagr: f64,
    pub ann_vol: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
    pub calmar: f64,
    pub total_fees: f64,
    pub turnover: f64,
    pub n_trades: usize,
}

impl MetricsView {
    fn from_metrics(m: &Metrics, total_fees: f64, turnover: f64, n_trades: usize) -> Self {
        Self {
            n_days: m.n_days,
            total_return: m.total_return,
            cagr: m.cagr,
            ann_vol: m.ann_vol,
            sharpe: m.sharpe,
            max_drawdown: m.max_drawdown,
            calmar: m.calmar,
            total_fees,
            turnover,
            n_trades,
        }
    }
}

/// 分钟级回测结果。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntradayBacktest {
    pub config: IntradayConfig,
    /// 策略归一化净值曲线（初始 1.0）。
    pub curve: Vec<(Date, f64)>,
    /// 日频基准（候选池等权每日再平衡）归一化净值曲线。
    pub bench_curve: Vec<(Date, f64)>,
    pub metrics: MetricsView,
    pub bench_metrics: MetricsView,
    pub trades: Vec<IntradayTrade>,
    pub n_signals: usize,
    pub blocked_limit_up: usize,
    pub delayed_limit_down: usize,
    pub skipped_st: usize,
    pub skipped_no_bar: usize,
    pub avg_hold_minutes: f64,
    pub avg_mfe: f64,
    pub avg_mae: f64,
    pub note: String,
}

#[derive(Clone)]
struct Pick {
    symbol: String,
    score: f64,
    confidence: f64,
}

struct Position {
    symbol: String,
    qty: u32,
    buy_date: Date,
    buy_ts: i64,
    buy_price: f64,
    cost: f64,
    signal_date: Date,
    score: f64,
    confidence: f64,
    delay_days: u32,
    last_mark: f64,
    mfe: f64,
    mae: f64,
}

fn get_bars<'a>(env: &'a BacktestEnv, sym: &str, date: Date) -> Option<&'a [MinuteBar]> {
    env.bars.get(&(sym.to_string(), date)).map(|v| v.as_slice())
}

fn is_limit_up(env: &BacktestEnv, sym: &str, date: Date, price: f64) -> bool {
    env.limits
        .get(&(sym.to_string(), date))
        .and_then(|l| l.up)
        .map(|u| price >= u - 1e-6)
        .unwrap_or(false)
}

fn is_limit_down(env: &BacktestEnv, sym: &str, date: Date, price: f64) -> bool {
    env.limits
        .get(&(sym.to_string(), date))
        .and_then(|l| l.down)
        .map(|d| price <= d + 1e-6)
        .unwrap_or(false)
}

/// 入场 bar：当日第一根交易时段 bar（09:30 集合竞价 bar），价格取 open。
fn entry_bar(bars: &[MinuteBar]) -> Option<(i32, f64, i64)> {
    bars.iter()
        .find(|b| in_session(sec_of_day(b.ts)) && b.open > 0.0)
        .map(|b| (sec_of_day(b.ts), b.open, b.ts))
}

/// 卖出 bar：时间 <= exit_sec 的最后一根交易时段 bar；09:30 用 open，其余用 close。
fn exit_bar(bars: &[MinuteBar], exit_sec: i32) -> Option<(i32, f64, i64)> {
    bars.iter()
        .rev()
        .find(|b| {
            let s = sec_of_day(b.ts);
            in_session(s) && s <= exit_sec && b.open > 0.0 && b.close > 0.0
        })
        .map(|b| {
            let s = sec_of_day(b.ts);
            let px = if s <= AUCTION_SEC { b.open } else { b.close };
            (s, px, b.ts)
        })
}

/// 某交易日之前最近一个有日线收盘价的交易日收盘价。
///
/// 先在回测区间的交易日序列里向前找；找不到（例如区间第一天）时，回退到
/// 额外载入的区间前日线收盘价里取日期最近的一条。
fn prev_close(env: &BacktestEnv, sym: &str, date: Date) -> Option<f64> {
    if let Ok(idx) = env.days.binary_search(&date) {
        for j in (0..idx).rev() {
            if let Some(c) = env.daily_close.get(&(sym.to_string(), env.days[j])) {
                if *c > 0.0 {
                    return Some(*c);
                }
            }
        }
    }
    let mut best: Option<(Date, f64)> = None;
    for ((s, d), c) in &env.daily_close {
        if s == sym && *d < date && *c > 0.0 {
            if best.map(|(bd, _)| *d > bd).unwrap_or(true) {
                best = Some((*d, *c));
            }
        }
    }
    best.map(|(_, c)| c)
}

/// 读取指定区间并运行分钟级回测。
pub fn run_intraday_backtest(root: &Path, cfg: &IntradayConfig) -> Result<IntradayBacktest> {
    if cfg.start > cfg.end {
        bail!(
            "回测区间无效：{} > {}",
            format_date(cfg.start),
            format_date(cfg.end)
        );
    }
    if !has_minute_data(root) {
        bail!(
            "缺少分钟线数据：{}（stock/1m 不存在），无法运行分钟级回测",
            root.display()
        );
    }
    let store = Store::new(root);
    let cal = store.read_calendar().unwrap_or_default();
    let mut days: Vec<Date> = cal
        .into_iter()
        .filter(|d| *d >= cfg.start && *d <= cfg.end)
        .collect();
    days.sort();
    days.dedup();
    if days.is_empty() {
        // 日历缺失时退回用日线日期
        let y0 = year_of(cfg.start);
        let y1 = year_of(cfg.end);
        for y in y0..=y1 {
            if let Ok(dc) = store.read_daily_columns_year(y) {
                for d in dc.dates {
                    if d >= cfg.start && d <= cfg.end {
                        days.push(d);
                    }
                }
            }
        }
        days.sort();
        days.dedup();
    }
    if days.is_empty() {
        bail!(
            "{}..{} 区间内没有交易日",
            format_date(cfg.start),
            format_date(cfg.end)
        );
    }
    let pool = pick_pool(&store, cfg.end, cfg.universe_size)?;
    if pool.is_empty() {
        bail!("候选池为空：缺少日线数据（stock/1d）");
    }
    let first = days[0];
    let last = *days.last().unwrap();
    let series = load_minute_days(root, first, last, Some(&pool))?;
    if series.is_empty() {
        bail!(
            "{}..{} 区间内没有分钟线数据",
            format_date(first),
            format_date(last)
        );
    }
    let pool_set: HashSet<String> = pool.iter().cloned().collect();
    let mut env = BacktestEnv {
        days,
        pool,
        ..Default::default()
    };
    for s in series {
        env.bars.insert((s.symbol, s.date), s.bars);
    }
    let y0 = year_of(first);
    let y1 = year_of(last);
    // 多读一年日线，供区间第一天的前收盘/涨跌幅计算
    for y in (y0 - 1).max(1990)..=y1 {
        if let Ok(ls) = store.read_price_limits_year(y) {
            for (sym, d, lim) in ls {
                if pool_set.contains(&sym) && d >= first && d <= last {
                    env.limits.insert((sym, d), lim);
                }
            }
        }
        if let Ok(dc) = store.read_daily_columns_year(y) {
            for i in 0..dc.len() {
                let d = dc.dates[i];
                if d <= last && pool_set.contains(&dc.symbols[i]) {
                    env.daily_close
                        .insert((dc.symbols[i].clone(), d), dc.close[i]);
                }
            }
        }
    }
    if let Ok(sts) = store.read_st_history() {
        for (sym, s, e) in sts {
            if !pool_set.contains(&sym) {
                continue;
            }
            for d in &env.days {
                if *d >= s && *d <= e {
                    env.st.insert((sym.clone(), *d));
                }
            }
        }
    }
    run_backtest_core(&env, cfg)
}

/// 在给定市场环境上执行分钟级回测（纯函数，便于单测）。
///
/// 规则：
/// - 每个信号日 `d` 用截至 `signal_sec` 的分钟线计算因子，横截面打分取前 `top_n`；
/// - 次日（下一交易日）开盘第一根 bar 的 open 买入，涨停/ST/无 bar 则跳过；
/// - A 股 T+1：买入当日不可卖，最早次日按 `exit_sec` 卖出；跌停/停牌顺延最多 `MAX_DELAY_DAYS` 日；
/// - 双边佣金（含最低 5 元）、卖出印花税、过户费与单边滑点均按 `FeeConfig` 扣除；
/// - 基准为候选池等权每日再平衡（日频收盘价），用于对照。
pub fn run_backtest_core(env: &BacktestEnv, cfg: &IntradayConfig) -> Result<IntradayBacktest> {
    if env.days.is_empty() {
        bail!("没有交易日");
    }
    if cfg.top_n == 0 || env.pool.is_empty() {
        bail!("top_n 与候选池不能为空");
    }
    let mut cash = INITIAL_CAPITAL;
    let mut positions: Vec<Position> = Vec::new();
    let mut pending: Vec<Pick> = Vec::new();
    let mut trades: Vec<IntradayTrade> = Vec::new();
    let mut curve: Vec<(Date, f64)> = Vec::with_capacity(env.days.len());
    let mut bench_curve: Vec<(Date, f64)> = Vec::with_capacity(env.days.len());
    let mut total_fees = 0.0;
    let mut total_buy_amt = 0.0;
    let mut n_signals = 0usize;
    let mut blocked_limit_up = 0usize;
    let mut delayed_limit_down = 0usize;
    let mut skipped_st = 0usize;
    let mut skipped_no_bar = 0usize;
    let mut bench_eq = 1.0_f64;
    let mut prev_day: Option<Date> = None;

    for &date in &env.days {
        // 1) 卖出（T+1：buy_date < date 才可卖）
        let mut still_holding: Vec<Position> = Vec::new();
        for mut pos in positions.drain(..) {
            if pos.buy_date >= date {
                still_holding.push(pos);
                continue;
            }
            let bars = get_bars(env, &pos.symbol, date);
            let Some(bars) = bars else {
                // 停牌无 bar：顺延
                pos.delay_days += 1;
                if pos.delay_days > MAX_DELAY_DAYS {
                    let raw = pos.last_mark;
                    let proceeds = pos.qty as f64 * cfg.fee.slip(Side::Sell, raw);
                    let fee = cfg.fee.sell_fee(proceeds);
                    cash += proceeds - fee;
                    total_fees += fee;
                    trades.push(IntradayTrade {
                        symbol: pos.symbol.clone(),
                        signal_date: pos.signal_date,
                        buy_date: pos.buy_date,
                        buy_sec: sec_of_day(pos.buy_ts),
                        buy_price: pos.buy_price,
                        sell_date: date,
                        sell_sec: 0,
                        sell_price: raw,
                        qty: pos.qty,
                        ret_net: (proceeds - fee - pos.cost) / pos.cost,
                        hold_minutes: 0,
                        mfe: pos.mfe,
                        mae: pos.mae,
                        exit_reason: "停牌超期按最新价结算".to_string(),
                        score: pos.score,
                        confidence: pos.confidence,
                    });
                } else {
                    still_holding.push(pos);
                }
                continue;
            };
            let Some((sec, raw, ts)) = exit_bar(bars, cfg.exit_sec) else {
                pos.delay_days += 1;
                if pos.delay_days > MAX_DELAY_DAYS {
                    let raw = pos.last_mark;
                    let proceeds = pos.qty as f64 * cfg.fee.slip(Side::Sell, raw);
                    let fee = cfg.fee.sell_fee(proceeds);
                    cash += proceeds - fee;
                    total_fees += fee;
                    trades.push(IntradayTrade {
                        symbol: pos.symbol.clone(),
                        signal_date: pos.signal_date,
                        buy_date: pos.buy_date,
                        buy_sec: sec_of_day(pos.buy_ts),
                        buy_price: pos.buy_price,
                        sell_date: date,
                        sell_sec: 0,
                        sell_price: raw,
                        qty: pos.qty,
                        ret_net: (proceeds - fee - pos.cost) / pos.cost,
                        hold_minutes: 0,
                        mfe: pos.mfe,
                        mae: pos.mae,
                        exit_reason: "无成交bar超期按最新价结算".to_string(),
                        score: pos.score,
                        confidence: pos.confidence,
                    });
                } else {
                    still_holding.push(pos);
                }
                continue;
            };
            if is_limit_down(env, &pos.symbol, date, raw) && pos.delay_days < MAX_DELAY_DAYS {
                // 跌停卖不出：顺延到下一交易日
                pos.delay_days += 1;
                delayed_limit_down += 1;
                still_holding.push(pos);
                continue;
            }
            let px = cfg.fee.slip(Side::Sell, raw);
            let proceeds = pos.qty as f64 * px;
            let fee = cfg.fee.sell_fee(proceeds);
            cash += proceeds - fee;
            total_fees += fee;
            let reason = if pos.delay_days > 0 {
                format!("跌停顺延{}日后卖出", pos.delay_days)
            } else {
                "按计划卖出".to_string()
            };
            trades.push(IntradayTrade {
                symbol: pos.symbol.clone(),
                signal_date: pos.signal_date,
                buy_date: pos.buy_date,
                buy_sec: sec_of_day(pos.buy_ts),
                buy_price: pos.buy_price,
                sell_date: date,
                sell_sec: sec,
                sell_price: raw,
                qty: pos.qty,
                ret_net: (proceeds - fee - pos.cost) / pos.cost,
                hold_minutes: (ts - pos.buy_ts) / 60_000,
                mfe: pos.mfe,
                mae: pos.mae,
                exit_reason: reason,
                score: pos.score,
                confidence: pos.confidence,
            });
        }
        positions = still_holding;

        // 2) 买入（昨日信号，今日开盘第一根 bar 的 open）
        let picks = std::mem::take(&mut pending);
        if !picks.is_empty() {
            let n = picks.len() as f64;
            let budget = cash / n;
            for pk in &picks {
                if env.st.contains(&(pk.symbol.clone(), date)) {
                    skipped_st += 1;
                    continue;
                }
                let bars = get_bars(env, &pk.symbol, date);
                let Some(bars) = bars else {
                    skipped_no_bar += 1;
                    continue;
                };
                let Some((_sec, raw, ts)) = entry_bar(bars) else {
                    skipped_no_bar += 1;
                    continue;
                };
                if is_limit_up(env, &pk.symbol, date, raw) {
                    blocked_limit_up += 1;
                    continue;
                }
                let px = cfg.fee.slip(Side::Buy, raw);
                let mut qty = ((budget / (px * 100.0)).floor() as u32) * 100;
                while qty > 0 {
                    let cost = qty as f64 * px;
                    let fee = cfg.fee.buy_fee(cost);
                    if cost + fee <= cash {
                        cash -= cost + fee;
                        total_fees += fee;
                        total_buy_amt += cost;
                        positions.push(Position {
                            symbol: pk.symbol.clone(),
                            qty,
                            buy_date: date,
                            buy_ts: ts,
                            buy_price: px,
                            cost: cost + fee,
                            signal_date: prev_day.unwrap_or(date),
                            score: pk.score,
                            confidence: pk.confidence,
                            delay_days: 0,
                            last_mark: raw,
                            mfe: 0.0,
                            mae: 0.0,
                        });
                        break;
                    }
                    qty -= 100;
                }
            }
        }

        // 3) 逐日盯市 + MFE/MAE
        for pos in positions.iter_mut() {
            if let Some(bars) = get_bars(env, &pos.symbol, date) {
                let mut hi = f64::MIN;
                let mut lo = f64::MAX;
                let mut last_close = None;
                for b in bars {
                    if b.ts < pos.buy_ts {
                        continue;
                    }
                    if b.high > 0.0 {
                        hi = hi.max(b.high);
                    }
                    if b.low > 0.0 {
                        lo = lo.min(b.low);
                    }
                    if b.close > 0.0 {
                        last_close = Some(b.close);
                    }
                }
                if hi > f64::MIN && pos.buy_price > 0.0 {
                    pos.mfe = pos.mfe.max(hi / pos.buy_price - 1.0);
                }
                if lo < f64::MAX && pos.buy_price > 0.0 {
                    pos.mae = pos.mae.min(lo / pos.buy_price - 1.0);
                }
                if let Some(c) = last_close {
                    pos.last_mark = c;
                }
            }
        }
        let holdings: f64 = positions.iter().map(|p| p.qty as f64 * p.last_mark).sum();
        let equity = (cash + holdings) / INITIAL_CAPITAL;
        curve.push((date, equity));

        // 4) 基准：候选池等权每日再平衡（日频收盘价）
        if let Some(pd) = prev_day {
            let mut sum = 0.0;
            let mut cnt = 0usize;
            for sym in &env.pool {
                let key = (sym.clone(), date);
                if let Some(c1) = env.daily_close.get(&key) {
                    if let Some(c0) = env.daily_close.get(&(sym.clone(), pd)) {
                        if *c0 > 0.0 && *c1 > 0.0 {
                            sum += c1 / c0 - 1.0;
                            cnt += 1;
                        }
                    }
                }
            }
            if cnt > 0 {
                bench_eq *= 1.0 + sum / cnt as f64;
            }
        }
        bench_curve.push((date, bench_eq));
        prev_day = Some(date);

        // 5) 生成次日信号
        let mut inputs: Vec<PredictionInput> = Vec::new();
        for sym in &env.pool {
            let Some(bars) = get_bars(env, sym, date) else {
                continue;
            };
            let cut: Vec<MinuteBar> = bars
                .iter()
                .copied()
                .filter(|b| {
                    let s = sec_of_day(b.ts);
                    in_session(s) && s <= cfg.signal_sec
                })
                .collect();
            if cut.len() < cfg.min_bars {
                continue;
            }
            let pc = prev_close(env, sym, date);
            if let Some(f) = compute_factors(&cut, pc) {
                inputs.push(PredictionInput {
                    symbol: sym.clone(),
                    name: String::new(),
                    factors: f,
                });
            }
        }
        let preds = predict_cross_section(&inputs);
        n_signals += preds.len().min(cfg.top_n);
        pending = preds
            .into_iter()
            .take(cfg.top_n)
            .map(|p| Pick {
                symbol: p.symbol,
                score: p.score,
                confidence: p.confidence,
            })
            .collect();
    }

    let m = compute_metrics(&curve, 0.0);
    let bm = compute_metrics(&bench_curve, 0.0);
    let turnover = if m.n_days > 0 {
        (total_buy_amt * 2.0 / INITIAL_CAPITAL) / m.n_days as f64
    } else {
        0.0
    };
    let n_trades = trades.len();
    let avg_hold_minutes = if n_trades > 0 {
        trades.iter().map(|t| t.hold_minutes as f64).sum::<f64>() / n_trades as f64
    } else {
        0.0
    };
    let avg_mfe = if n_trades > 0 {
        trades.iter().map(|t| t.mfe).sum::<f64>() / n_trades as f64
    } else {
        0.0
    };
    let avg_mae = if n_trades > 0 {
        trades.iter().map(|t| t.mae).sum::<f64>() / n_trades as f64
    } else {
        0.0
    };
    let note = format!(
        "信号时点 {}，卖出时点 {}，候选池 {} 只（截至 {} 近5日成交额），每日选 {} 只；\
         T+1、涨跌停、ST、交易时段与费用（佣金{:.3}% 最低{}元 / 印花税{:.3}% / 过户费{:.4}% / 滑点{:.1}bp）已计入。\
         分钟因子多头超额有限（t12 结论），结果仅供研究参考，不构成收益承诺。",
        hhmmss(cfg.signal_sec),
        hhmmss(cfg.exit_sec),
        env.pool.len(),
        format_date(cfg.end),
        cfg.top_n,
        cfg.fee.commission_rate * 100.0,
        cfg.fee.commission_min,
        cfg.fee.stamp_duty_rate * 100.0,
        cfg.fee.transfer_fee_rate * 100.0,
        cfg.fee.slippage_bps,
    );
    Ok(IntradayBacktest {
        config: cfg.clone(),
        curve,
        bench_curve,
        metrics: MetricsView::from_metrics(&m, total_fees, turnover, n_trades),
        bench_metrics: MetricsView::from_metrics(&bm, 0.0, 0.0, 0),
        trades,
        n_signals,
        blocked_limit_up,
        delayed_limit_down,
        skipped_st,
        skipped_no_bar,
        avg_hold_minutes,
        avg_mfe,
        avg_mae,
        note,
    })
}

/// 把北京日内秒格式化为 HH:MM。
pub fn hhmmss(sec: i32) -> String {
    let h = (sec / 3600) % 24;
    let m = (sec % 3600) / 60;
    format!("{:02}:{:02}", h, m)
}

/// 给桌面端用：构造最近 `n` 个交易日的回测默认区间（返回 (start, end)）。
pub fn default_backtest_range(root: &Path, n: usize) -> Option<(Date, Date)> {
    let store = Store::new(root);
    let end = latest_daily_date(root).ok()?;
    let mut cal: Vec<Date> = store
        .read_calendar()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| *d <= end)
        .collect();
    if cal.is_empty() {
        let y = year_of(end);
        if let Ok(dc) = store.read_daily_columns_year(y) {
            cal = dc.dates.into_iter().filter(|d| *d <= end).collect();
            cal.sort();
            cal.dedup();
        }
    }
    if cal.is_empty() {
        return None;
    }
    // 信号需要次日/再下一日分钟线，区间回退到分钟线覆盖的最后一天
    let last_min = latest_minute_date(root).unwrap_or(end);
    let cal: Vec<Date> = cal.into_iter().filter(|d| *d <= last_min).collect();
    if cal.is_empty() {
        return None;
    }
    let end_use = *cal.last().unwrap();
    let start_idx = cal.len().saturating_sub(n.max(2));
    Some((cal[start_idx], end_use))
}

/// 最近一个有分钟线数据（通过文件名/日历推断）的交易日：用日线日历中最后一个存在分钟线目录
/// 且不晚于日线最新日期的日期近似（读取分钟文件头成本较高，这里用日历与日线最新日期的较小值）。
pub fn latest_minute_date(root: &Path) -> Option<Date> {
    let store = Store::new(root);
    let cal = store.read_calendar().ok()?;
    let last_daily = latest_daily_date(root).ok()?;
    // 分片库可用时以 stock_1m 的实际最大交易日为准（日线可能比分钟线更新）。
    if let Some(db) = db_fresh(root) {
        if db.has_dataset("stock_1m") {
            for back in 0..16 {
                let d = last_daily - back;
                if let Ok(rows) = db.read_minute_rows("stock_1m", ts_of(d, 0), ts_of(d + 1, 0), None) {
                    if let Some(max_ts) = rows.iter().map(|r| r.ts).max() {
                        return Some(date_of_ts_ms(max_ts));
                    }
                }
            }
            return None;
        }
    }
    // 原始 Parquet 回退：日历中不晚于日线最新日的最后一天（原近似行为）。
    let mut cand: Vec<Date> = cal.into_iter().filter(|d| *d <= last_daily).collect();
    cand.sort();
    cand.dedup();
    cand.last().copied()
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use qcore::days_from_civil;

    fn day(y: i32, m: u32, d: u32) -> Date {
        days_from_civil(y, m, d)
    }

    fn mk_bars(date: Date, open: f64, close: f64, high: f64, low: f64) -> Vec<MinuteBar> {
        let secs = session_secs();
        let n = secs.len();
        secs.iter()
            .enumerate()
            .map(|(i, &sec)| {
                let c = open + (close - open) * (i as f64 / (n - 1) as f64);
                let o = if i == 0 {
                    open
                } else {
                    open + (close - open) * ((i - 1) as f64 / (n - 1) as f64)
                };
                let mut hi = o.max(c) * 1.0005;
                let mut lo = o.min(c) * 0.9995;
                if i == 10 {
                    hi = hi.max(high);
                    lo = lo.min(low);
                }
                let ts = ts_of(date, sec);
                MinuteBar {
                    ts,
                    open: o,
                    high: hi,
                    low: lo,
                    close: c,
                    volume: 1000.0,
                    amount: if i < 30 { 2_000_000.0 } else { 1_000_000.0 },
                }
            })
            .collect()
    }

    #[test]
    fn time_helpers_beijing() {
        let d = day(2026, 12, 25);
        let ts = ts_of(d, AUCTION_SEC);
        assert_eq!(date_of_ts_ms(ts), d);
        assert_eq!(sec_of_day(ts), AUCTION_SEC);
        let close_ts = ts_of(d, CLOSE_SEC);
        assert_eq!(sec_of_day(close_ts), CLOSE_SEC);
        assert_eq!(date_of_ts_ms(close_ts), d);
        let secs = session_secs();
        assert_eq!(secs.len(), 241);
        assert_eq!(*secs.first().unwrap(), AUCTION_SEC);
        assert_eq!(*secs.last().unwrap(), CLOSE_SEC);
        assert!(in_session(AUCTION_SEC) && in_session(CLOSE_SEC));
        assert!(!in_session(12 * 3600));
    }

    #[test]
    fn compute_factors_basic() {
        let d = day(2026, 12, 25);
        let bars = mk_bars(d, 10.0, 11.0, 11.2, 9.8);
        let f = compute_factors(&bars, Some(9.5)).expect("factors");
        assert_eq!(f.n_bars, 241);
        assert!((f.open - 10.0).abs() < 1e-9);
        assert!((f.close - 11.0).abs() < 1e-9);
        assert!((f.high - 11.2).abs() < 1e-9);
        assert!((f.low - 9.8).abs() < 1e-9);
        assert!((f.gap - (10.0 / 9.5 - 1.0)).abs() < 1e-9);
        assert!(f.range > 0.1 && f.range < 0.2, "range={}", f.range);
        assert!(f.rv > 0.0);
        assert!(
            f.v_first30 > f.v_last30,
            "first={} last={}",
            f.v_first30,
            f.v_last30
        );
        // 前 30 根(x<30)每根 2M + 第 31 根 1M = 61M；总成交 30*2+211*1 = 271M
        assert!(
            (f.v_first30 - 61.0 / 271.0).abs() < 1e-9,
            "first={}",
            f.v_first30
        );
        assert!(
            (f.v_last30 - 30.0 / 271.0).abs() < 1e-9,
            "last={}",
            f.v_last30
        );
        assert!(f.close_pos > 0.0 && f.close_pos <= 1.0);
        assert_eq!(f.data_source, "分钟线");
        assert!(!f.degraded && !f.live);
        // 少于 2 根返回 None
        assert!(compute_factors(&bars[..1], Some(9.5)).is_none());
    }

    #[test]
    fn compute_factors_partial_day_tail_share() {
        let d = day(2026, 12, 25);
        let bars = mk_bars(d, 10.0, 10.5, 10.6, 9.9);
        // 10:00 之前：90 根（09:30 + 09:31..10:00 共 31 根更准确，这里取 61 根到 10:30）
        let partial = &bars[..61];
        let f = compute_factors(partial, Some(10.0)).expect("partial");
        assert_eq!(f.n_bars, 61);
        assert!(f.v_last30 > 0.0 && f.v_last30 <= 1.0);
        assert!(f.last_sec <= 10 * 3600 + 30 * 60);
    }

    #[test]
    fn apply_tick_updates_live_fields() {
        let d = day(2026, 12, 25);
        let bars = mk_bars(d, 10.0, 10.4, 10.5, 9.9);
        let base = compute_factors(&bars, Some(9.8)).unwrap();
        let tick = LiveTick {
            price: 10.8,
            open: 10.1,
            high: 10.9,
            low: 10.0,
            prev_close: 9.8,
            volume: 5000.0,
            amount: 50_000_000.0,
            ts: 1_800_000_000,
        };
        let f = apply_tick(&base, &tick);
        assert!(f.live && !f.degraded);
        assert_eq!(f.data_source, "分钟线+实时行情");
        assert!((f.close - 10.8).abs() < 1e-9);
        assert!((f.gap - (10.1 / 9.8 - 1.0)).abs() < 1e-9);
        assert!((f.close_pos - (10.8 - 10.0) / (10.9 - 10.0)).abs() < 1e-9);
        // 昨日的分钟 rv 保留
        assert!((f.rv - base.rv).abs() < 1e-12);
    }

    #[test]
    fn factors_from_tick_degraded() {
        let tick = LiveTick {
            price: 10.5,
            open: 10.0,
            high: 10.6,
            low: 9.9,
            prev_close: 9.8,
            volume: 1000.0,
            amount: 1e6,
            ts: 1_800_000_000,
        };
        let f = factors_from_tick(&tick).expect("degraded");
        assert!(f.degraded && f.live);
        assert_eq!(f.n_bars, 0);
        assert!((f.gap - (10.0 / 9.8 - 1.0)).abs() < 1e-9);
        assert!(factors_from_tick(&LiveTick::default()).is_none());
    }

    #[test]
    fn cross_section_low_vol_preferred() {
        let base = |rv: f64, range: f64, max_lr: f64, min_lr: f64, gap: f64, vl: f64, vf: f64| {
            let mut f = MinuteFactors::default();
            f.n_bars = 241;
            f.close = 10.0;
            f.prev_close = Some(10.0);
            f.rv = rv;
            f.range = range;
            f.max_lr = max_lr;
            f.min_lr = min_lr;
            f.gap = gap;
            f.v_last30 = vl;
            f.v_first30 = vf;
            f.data_source = "分钟线".into();
            f
        };
        let inputs = vec![
            PredictionInput {
                symbol: "A".into(),
                name: "低波".into(),
                factors: base(0.01, 0.02, 0.002, 0.0, 0.01, 0.25, 0.2),
            },
            PredictionInput {
                symbol: "B".into(),
                name: "中".into(),
                factors: base(0.03, 0.05, 0.01, -0.005, 0.0, 0.2, 0.25),
            },
            PredictionInput {
                symbol: "C".into(),
                name: "高波".into(),
                factors: base(0.09, 0.12, 0.05, -0.03, -0.02, 0.1, 0.4),
            },
        ];
        let preds = predict_cross_section(&inputs);
        assert_eq!(preds.len(), 3);
        assert_eq!(preds[0].symbol, "A");
        assert_eq!(preds[2].symbol, "C");
        assert!(preds[0].score > preds[1].score && preds[1].score > preds[2].score);
        for p in &preds {
            assert!(p.confidence >= 0.0 && p.confidence <= 1.0);
            assert!(!p.reason.is_empty());
            assert_eq!(p.contribs.len(), FACTORS.len());
        }
        assert_eq!(preds[0].contribs.len(), 7);
        assert!(preds[0].score >= 58.0);
        assert_eq!(preds[0].direction, "偏多");
        assert!(preds[2].score <= 42.0);
        assert_eq!(preds[2].direction, "偏空");
        // 置信度：排序第一高于最后
        assert!(preds[0].confidence > preds[2].confidence);
    }

    #[test]
    fn degraded_confidence_lower_than_full() {
        let mk = |degraded: bool, rv: f64| {
            let mut f = MinuteFactors::default();
            f.n_bars = if degraded { 0 } else { 241 };
            f.close = 10.0;
            f.prev_close = Some(10.0);
            f.rv = rv;
            f.range = rv;
            f.min_lr = -rv * 0.2;
            f.max_lr = rv * 0.2;
            f.gap = 0.01;
            f.v_last30 = 0.2;
            f.v_first30 = 0.2;
            f.degraded = degraded;
            f.live = degraded;
            f
        };
        let full = vec![
            PredictionInput {
                symbol: "A".into(),
                name: String::new(),
                factors: mk(false, 0.01),
            },
            PredictionInput {
                symbol: "B".into(),
                name: String::new(),
                factors: mk(false, 0.08),
            },
        ];
        let deg = vec![
            PredictionInput {
                symbol: "A".into(),
                name: String::new(),
                factors: mk(true, 0.01),
            },
            PredictionInput {
                symbol: "B".into(),
                name: String::new(),
                factors: mk(true, 0.08),
            },
        ];
        let pf = predict_cross_section(&full);
        let pd = predict_cross_section(&deg);
        assert_eq!(pf[0].symbol, "A");
        assert_eq!(pd[0].symbol, "A");
        assert!(pf[0].confidence > pd[0].confidence);
        assert!(pd[0].data_source.is_empty() || pd[0].data_source == "");
    }

    fn env_two_symbols() -> BacktestEnv {
        let d0 = day(2026, 12, 21);
        let d1 = day(2026, 12, 22);
        let d2 = day(2026, 12, 23);
        let d3 = day(2026, 12, 24);
        let days = vec![d0, d1, d2, d3];
        let a = "600000.XSHG";
        let b = "600001.XSHG";
        let mut env = BacktestEnv {
            days: days.clone(),
            pool: vec![a.to_string(), b.to_string()],
            ..Default::default()
        };
        // A 低波动缓慢上涨（因子优）；B 高波动（因子差）
        let a_path = [
            (10.0, 10.1, 10.05, 9.98),
            (10.1, 10.3, 10.2, 10.05),
            (10.2, 10.4, 10.3, 10.15),
            (10.3, 10.5, 10.4, 10.25),
        ];
        let b_path = [
            (10.0, 10.9, 9.4, 9.0),
            (9.0, 9.5, 9.2, 8.8),
            (9.2, 9.4, 8.9, 8.5),
            (8.9, 9.3, 9.1, 8.7),
        ];
        for (i, &d) in days.iter().enumerate() {
            let (ao, ah, ac, al) = a_path[i];
            env.bars
                .insert((a.to_string(), d), mk_bars(d, ao, ac, ah, al));
            let (bo, bh, bc, bl) = b_path[i];
            env.bars
                .insert((b.to_string(), d), mk_bars(d, bo, bc, bh, bl));
            env.daily_close.insert((a.to_string(), d), ac);
            env.daily_close.insert((b.to_string(), d), bc);
            // 昨收用于 gap
        }
        env
    }

    #[test]
    fn backtest_t_plus_1_fees_and_minute_execution() {
        let env = env_two_symbols();
        let d0 = env.days[0];
        let d1 = env.days[1];
        let d2 = env.days[2];
        let mut cfg = IntradayConfig::default();
        cfg.start = env.days[0];
        cfg.end = *env.days.last().unwrap();
        cfg.top_n = 1;
        cfg.min_bars = 60;
        cfg.exit_sec = AUCTION_SEC;
        let res = run_backtest_core(&env, &cfg).expect("backtest");
        assert!(!res.trades.is_empty(), "应有成交");
        let t0 = &res.trades[0];
        assert_eq!(t0.symbol, "600000.XSHG", "低波动 A 应入选");
        assert!(t0.buy_date > t0.signal_date, "信号次日买入");
        assert!(t0.sell_date > t0.buy_date, "T+1：买入日不可卖");
        assert_eq!(t0.buy_sec, AUCTION_SEC);
        assert_eq!(t0.sell_sec, AUCTION_SEC);
        assert_eq!(t0.signal_date, d0);
        assert_eq!(t0.buy_date, d1);
        assert_eq!(t0.sell_date, d2);
        // 买入价含滑点高于原始开盘价；卖出价含滑点低于原始开盘价
        let raw_buy = env.bars[&("600000.XSHG".to_string(), d1)][0].open;
        assert!(t0.buy_price > raw_buy);
        assert!(t0.buy_price < raw_buy * 1.001);
        assert!(t0.ret_net < 0.0 || t0.ret_net.is_finite());
        assert!(res.metrics.total_fees > 0.0);
        assert!(res.metrics.n_trades >= 1);
        assert_eq!(res.curve.len(), env.days.len());
        assert_eq!(res.bench_curve.len(), env.days.len());
        assert!(res.metrics.max_drawdown >= 0.0);
        // 持仓分钟数为整夜（从 d1 09:30 到 d2 09:30 = 1440 分钟）
        assert_eq!(t0.hold_minutes, 1440);
        assert!(res.avg_hold_minutes >= 1440.0);
        // 基准为候选池等权每日再平衡
        assert_eq!(res.bench_metrics.n_days, env.days.len());
        assert!(res.bench_metrics.total_return.is_finite());
        assert!(res.bench_curve.iter().all(|(_, v)| *v > 0.0));
    }

    #[test]
    fn backtest_limit_up_blocked_and_limit_down_delayed() {
        let mut env = env_two_symbols();
        let d1 = env.days[1];
        let d2 = env.days[2];
        // d1 一字涨停：买入被阻止
        env.limits.insert(
            ("600000.XSHG".to_string(), d1),
            Limit {
                up: Some(9.0),
                down: Some(8.0),
            },
        );
        let mut cfg = IntradayConfig::default();
        cfg.start = env.days[0];
        cfg.end = *env.days.last().unwrap();
        cfg.top_n = 1;
        cfg.exit_sec = AUCTION_SEC;
        let res = run_backtest_core(&env, &cfg).expect("bt");
        assert_eq!(res.blocked_limit_up, 1, "d1 涨停应阻止买入");
        assert!(res
            .trades
            .iter()
            .all(|t| !(t.buy_date == d1 && t.symbol == "600000.XSHG")));

        // 再测跌停顺延：d2 A 跌停 → 卖出顺延到 d3
        let mut env2 = env_two_symbols();
        env2.limits.insert(
            ("600000.XSHG".to_string(), d2),
            Limit {
                up: Some(20.0),
                down: Some(20.0),
            },
        );
        let res2 = run_backtest_core(&env2, &cfg).expect("bt2");
        assert!(res2.delayed_limit_down >= 1, "d2 跌停应顺延卖出");
        let first = &res2.trades[0];
        assert_eq!(first.symbol, "600000.XSHG");
        assert!(first.sell_date > d2, "跌停日未卖出");
        assert!(first.exit_reason.contains("跌停顺延"));
    }

    #[test]
    fn backtest_st_skipped() {
        let mut env = env_two_symbols();
        let d1 = env.days[1];
        env.st.insert(("600000.XSHG".to_string(), d1));
        let mut cfg = IntradayConfig::default();
        cfg.start = env.days[0];
        cfg.end = *env.days.last().unwrap();
        cfg.top_n = 1;
        cfg.exit_sec = AUCTION_SEC;
        let res = run_backtest_core(&env, &cfg).expect("bt");
        assert!(res.skipped_st >= 1);
        assert!(res.trades.iter().all(|t| t.buy_date != d1));
    }

    #[test]
    fn minute_files_and_missing_data() {
        let tmp =
            std::env::temp_dir().join(format!("qengine_intraday_test_{}", std::process::id()));
        let d = day(2026, 12, 25);
        assert!(minute_files(&tmp, d, d).is_empty());
        assert!(!has_minute_data(&tmp));
        let err = load_minute_days(&tmp, d, d, None).unwrap_err();
        assert!(err.to_string().contains("分钟线数据缺失"), "err={err}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    #[ignore = "需要本机 quant_data_v2 分钟线数据（约 38GB），CI 不跑"]
    fn real_data_smoke() {
        let root = std::env::var("RUSTQUANT_DATA_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("D:/Documents/量化学习/行情/quant_data_v2"));
        if !has_minute_data(&root) {
            eprintln!("skip: 无分钟线数据 {}", root.display());
            return;
        }
        let last = latest_daily_date(&root).expect("latest daily");
        let (start, end) = default_backtest_range(&root, 10).expect("range");
        eprintln!(
            "latest_daily={} range={}..{}",
            format_date(last),
            format_date(start),
            format_date(end)
        );
        let t0 = std::time::Instant::now();
        let mut cfg = IntradayConfig::default();
        cfg.start = start;
        cfg.end = end;
        cfg.universe_size = 100;
        cfg.top_n = 10;
        let res = run_intraday_backtest(&root, &cfg).expect("real backtest");
        eprintln!(
            "signals={} trades={} blocked_up={} delayed_down={} elapsed={:.2}s",
            res.n_signals,
            res.trades.len(),
            res.blocked_limit_up,
            res.delayed_limit_down,
            t0.elapsed().as_secs_f32()
        );
        eprintln!(
            "strategy: ret={:.2}% mdd={:.2}% sharpe={:.2} fees={:.2} avg_hold={:.0}min avg_mfe={:.2}% avg_mae={:.2}%",
            res.metrics.total_return * 100.0,
            res.metrics.max_drawdown * 100.0,
            res.metrics.sharpe,
            res.metrics.total_fees,
            res.avg_hold_minutes,
            res.avg_mfe * 100.0,
            res.avg_mae * 100.0
        );
        eprintln!(
            "bench(等权池日频): ret={:.2}% mdd={:.2}% sharpe={:.2}",
            res.bench_metrics.total_return * 100.0,
            res.bench_metrics.max_drawdown * 100.0,
            res.bench_metrics.sharpe
        );
        assert!(res.curve.len() >= 5);
        assert!(res.n_signals > 0);
        // 预测快速验证（最新交易日截面）
        let store = Store::new(&root);
        let pool = pick_pool(&store, end, 60).expect("pool");
        let t1 = std::time::Instant::now();
        let series = load_minute_days(&root, end, end, Some(&pool)).expect("load");
        eprintln!(
            "loaded {} series for {} in {:.2}s",
            series.len(),
            format_date(end),
            t1.elapsed().as_secs_f32()
        );
        let mut inputs = Vec::new();
        for s in &series {
            if let Some(f) = compute_factors(&s.bars, None) {
                inputs.push(PredictionInput {
                    symbol: s.symbol.clone(),
                    name: String::new(),
                    factors: f,
                });
            }
        }
        let preds = top_predictions(&inputs, 10);
        eprintln!(
            "date={} universe={} top={}",
            format_date(end),
            inputs.len(),
            preds.len()
        );
        for p in preds.iter().take(5) {
            eprintln!(
                "{} score={:.1} conf={:.2}({}) {} pct={:.2}% [{}] src={}",
                p.symbol,
                p.score,
                p.confidence,
                p.confidence_label,
                p.direction,
                p.pct_chg * 100.0,
                p.reason,
                p.data_source
            );
        }
        assert!(!preds.is_empty());
    }
}
