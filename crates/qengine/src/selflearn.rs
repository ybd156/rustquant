//! 自学习闭环（t23）：账本驱动的在线权重更新（规格见 `docs/self-learning-design.md` §3–§5）。
//!
//! 口径：
//! - 每个「臂」（策略/因子组合）在信号日 T 收盘后给出预测名单，之后按 T+1 开盘成交验证得到
//!   实际收益 / 相对沪深 300 超额 / IC；
//! - **lag 规则（硬性）**：信号日 T 的权重只能引用「卖出日 ≤ T」的已结算记录（卖出发生在 T 日或
//!   更早的开盘，T 日收盘前已知），在 10 日调仓下等价于 lag=2；
//! - **冷启动**：可用结算 < `min_obs` 时权重 = 等权（不得出现「单因子 100%」）；
//! - **惯性**：权重与上一快照差 < `WEIGHT_TOL` 时沿用上一快照；
//! - **默认 policy = Equal**（等权，「学不动」先验）；`EwmaExcess` / `EwmaIc` 为 shadow 候选，
//!   需过晋升门才能上线（A6）；
//! - **确定性**：按 `arm_id` 排序累加，无随机数。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 权重与上一快照差小于该值则沿用上一快照。
pub const WEIGHT_TOL: f64 = 1e-4;
/// 默认权重上下限（wmin, wmax）。
pub const DEFAULT_CLIP: [f64; 2] = [0.01, 0.30];
/// 冷启动最少可用结算数。
pub const DEFAULT_MIN_OBS: usize = 20;
pub const DEFAULT_LAM: f64 = 0.9;
pub const DEFAULT_ETA: f64 = 1.0;
pub const DEFAULT_SHRINK: f64 = 0.6;

/// 权重规则。默认 `Equal`（等价 η=0 或 shrink=1）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WeightPolicy {
    /// 等权（默认，「学不动」先验）。
    Equal,
    /// 按「已结算超额收益」的 EWMA 定权（shadow 候选，需过晋升门）。
    EwmaExcess {
        lam: f64,
        eta: f64,
        shrink: f64,
        clip: [f64; 2],
        min_obs: usize,
    },
    /// 按「已结算 IC」的 EWMA 定权（证据为负，仅作对照，不推荐上线）。
    EwmaIc {
        lam: f64,
        eta: f64,
        shrink: f64,
        clip: [f64; 2],
        min_obs: usize,
    },
}

impl Default for WeightPolicy {
    fn default() -> Self {
        WeightPolicy::Equal
    }
}

impl WeightPolicy {
    /// CLI 名称：`equal` / `ewma_excess` / `ewma_ic`（解析时连字符别名 `ewma-excess` / `ewma-ic` 等价）。
    pub fn kind_name(&self) -> &'static str {
        match self {
            WeightPolicy::Equal => "equal",
            WeightPolicy::EwmaExcess { .. } => "ewma_excess",
            WeightPolicy::EwmaIc { .. } => "ewma_ic",
        }
    }

    /// 展示标签（含参数）。
    pub fn label(&self) -> String {
        match self {
            WeightPolicy::Equal => "Equal（等权，默认）".into(),
            WeightPolicy::EwmaExcess {
                lam,
                eta,
                shrink,
                clip,
                min_obs,
            } => format!(
                "EwmaExcess(λ{lam}, η{eta}, shrink{shrink}, clip[{:.2},{:.2}], min_obs {min_obs})",
                clip[0], clip[1]
            ),
            WeightPolicy::EwmaIc {
                lam,
                eta,
                shrink,
                clip,
                min_obs,
            } => format!(
                "EwmaIc(λ{lam}, η{eta}, shrink{shrink}, clip[{:.2},{:.2}], min_obs {min_obs})",
                clip[0], clip[1]
            ),
        }
    }

    /// 解析策略名（默认参数取设计文档 §3.3 的已验证/候选配置）。
    /// 连字符与下划线写法均接受：`ewma-excess` ≡ `ewma_excess`，`ewma-ic` ≡ `ewma_ic`。
    pub fn parse(s: &str) -> Option<Self> {
        let norm = s.trim().to_ascii_lowercase().replace('-', "_");
        match norm.as_str() {
            "equal" | "eq" | "" => Some(WeightPolicy::Equal),
            "ewma_excess" | "excess" | "ewma" => Some(WeightPolicy::EwmaExcess {
                lam: DEFAULT_LAM,
                eta: DEFAULT_ETA,
                shrink: DEFAULT_SHRINK,
                clip: DEFAULT_CLIP,
                min_obs: DEFAULT_MIN_OBS,
            }),
            "ewma_ic" | "ic" => Some(WeightPolicy::EwmaIc {
                lam: DEFAULT_LAM,
                eta: 0.5,
                shrink: DEFAULT_SHRINK,
                clip: DEFAULT_CLIP,
                min_obs: DEFAULT_MIN_OBS,
            }),
            _ => None,
        }
    }

    pub fn is_equal(&self) -> bool {
        matches!(self, WeightPolicy::Equal)
    }

    /// 冷启动阈值。
    pub fn min_obs(&self) -> usize {
        match self {
            WeightPolicy::Equal => DEFAULT_MIN_OBS,
            WeightPolicy::EwmaExcess { min_obs, .. } | WeightPolicy::EwmaIc { min_obs, .. } => {
                *min_obs
            }
        }
    }

    /// 权重信号：`excess`（已结算超额收益）或 `ic`（已结算 IC）。
    pub fn signal(&self) -> &'static str {
        match self {
            WeightPolicy::Equal | WeightPolicy::EwmaExcess { .. } => "excess",
            WeightPolicy::EwmaIc { .. } => "ic",
        }
    }
}

/// 单个臂的在线统计（EWMA 均值/方差）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ArmStat {
    pub arm_id: String,
    pub n_obs: u32,
    pub ewma: f64,
    pub ewma_var: f64,
}

/// 权重快照（随账本版本递增保存，旧快照保留做审计）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeightSnapshot {
    /// 信号日（`as_of = T`，权重只引用 sell_date ≤ T 的结算）。
    pub as_of: String,
    pub policy: WeightPolicy,
    /// 按 arm_id 升序的权重（Σ = 1）。
    pub weights: Vec<(String, f64)>,
    pub stats: Vec<ArmStat>,
    /// 可用结算条数（sell_date ≤ as_of）。
    #[serde(default)]
    pub n_usable: u32,
    /// 权重相对上一快照是否变化。
    #[serde(default)]
    pub changed: bool,
    /// 说明（冷启动 / 惯性 / 更新）。
    #[serde(default)]
    pub note: String,
}

/// 一条可用于权重更新的已结算观测。
#[derive(Clone, Debug, PartialEq)]
pub struct Obs {
    pub arm_id: String,
    /// 卖出日（`sell_date ≤ as_of` 才可用）。
    pub sell_date: String,
    /// 信号值：超额收益（`excess`）或 IC。
    pub signal: f64,
}

fn clip(x: f64, lo: f64, hi: f64) -> f64 {
    if x < lo {
        lo
    } else if x > hi {
        hi
    } else {
        x
    }
}

fn fin(x: f64) -> f64 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

/// 按设计文档 §3.3 更新权重。
///
/// * `prev`：上一快照（冷启动为 `None`）；
/// * `arms`：臂 id 列表（内部排序去重，权重按升序输出）；
/// * `obs`：全部已结算观测（内部只取 `sell_date ≤ as_of` 且信号有限的记录，即 lag2 规则）；
/// * `policy`：权重规则（Equal ⇒ 1/K）；
/// * `as_of`：信号日 T（ISO 日期字符串）。
pub fn update_weights(
    prev: Option<&WeightSnapshot>,
    arms: &[String],
    obs: &[Obs],
    policy: &WeightPolicy,
    as_of: &str,
) -> WeightSnapshot {
    let mut ids: Vec<String> = arms.to_vec();
    ids.sort();
    ids.dedup();
    let k = ids.len();
    if k == 0 {
        return WeightSnapshot {
            as_of: as_of.to_string(),
            policy: policy.clone(),
            weights: Vec::new(),
            stats: Vec::new(),
            n_usable: 0,
            changed: false,
            note: "无可用臂".into(),
        };
    }
    let equal_w = 1.0 / k as f64;

    // lag2 硬性规则：只引用卖出日 ≤ 信号日的已结算观测；按 (sell_date, arm_id) 排序保证确定性
    let mut usable: Vec<&Obs> = obs
        .iter()
        .filter(|o| o.sell_date.as_str() <= as_of && o.signal.is_finite())
        .filter(|o| ids.binary_search(&o.arm_id).is_ok())
        .collect();
    usable.sort_by(|a, b| {
        a.sell_date
            .cmp(&b.sell_date)
            .then_with(|| a.arm_id.cmp(&b.arm_id))
    });
    let n_usable = usable.len();

    // 逐臂 EWMA 统计
    let (lam, eta, shrink, clip_lo, clip_hi) = match policy {
        WeightPolicy::Equal => (0.0, 0.0, 1.0, 0.0, 1.0),
        WeightPolicy::EwmaExcess {
            lam,
            eta,
            shrink,
            clip,
            ..
        }
        | WeightPolicy::EwmaIc {
            lam,
            eta,
            shrink,
            clip,
            ..
        } => (
            *lam,
            *eta,
            *shrink,
            clip[0].max(0.0),
            clip[1].max(clip[0].max(0.0)),
        ),
    };

    let mut stats: Vec<ArmStat> = Vec::with_capacity(k);
    let mut zs: Vec<f64> = Vec::with_capacity(k);
    for id in &ids {
        let xs: Vec<f64> = usable
            .iter()
            .filter(|o| &o.arm_id == id)
            .map(|o| o.signal)
            .collect();
        let n = xs.len();
        let (mut e, mut v) = (0.0_f64, 0.0_f64);
        if n > 0 {
            e = xs[0];
            for &x in xs.iter().skip(1) {
                let e_new = lam * e + (1.0 - lam) * x;
                v = lam * v + (1.0 - lam) * (x - e_new).powi(2);
                e = e_new;
            }
        }
        let sd = v.max(1e-12).sqrt();
        let z = if n > 0 {
            clip(e / sd, -3.0, 3.0)
        } else {
            0.0
        };
        stats.push(ArmStat {
            arm_id: id.clone(),
            n_obs: n as u32,
            ewma: fin(e),
            ewma_var: fin(v),
        });
        zs.push(z);
    }

    let mut weights: Vec<f64> = vec![equal_w; k];
    let mut note;
    if policy.is_equal() {
        note = format!("等权（policy=Equal，K={k}）");
    } else if n_usable < policy.min_obs().max(1) {
        // 冷启动：可用结算不足，权重 = 等权（不得出现单因子 100%）
        note = format!(
            "冷启动：可用结算 {n_usable} < min_obs {}，权重 = 等权",
            policy.min_obs()
        );
    } else {
        // w_k ∝ exp(η·z_k)
        let mut raw = vec![0.0_f64; k];
        for i in 0..k {
            raw[i] = (eta * zs[i]).exp();
        }
        let sum: f64 = raw.iter().sum();
        if sum > 0.0 && sum.is_finite() {
            for i in 0..k {
                weights[i] = raw[i] / sum;
            }
        }
        // 收缩到等权：w ← (1−s)·w + s/K
        let sh = clip(shrink, 0.0, 1.0);
        for i in 0..k {
            weights[i] = (1.0 - sh) * weights[i] + sh * equal_w;
        }
        // clip 到 [wmin, wmax] 后归一（迭代至稳定）
        for _ in 0..20 {
            let mut clipped = false;
            for w in weights.iter_mut() {
                let c = clip(*w, clip_lo, clip_hi);
                if (c - *w).abs() > 1e-15 {
                    clipped = true;
                }
                *w = c;
            }
            let s: f64 = weights.iter().sum();
            if s > 0.0 {
                for w in weights.iter_mut() {
                    *w /= s;
                }
            }
            if !clipped {
                break;
            }
        }
        note = format!("按 {}({}) EWMA 更新（可用结算 {n_usable}）", policy.kind_name(), policy.signal());
    }

    // 惯性：权重与上一快照差 < tol 时沿用上一快照权重
    let mut changed = true;
    if let Some(p) = prev {
        if p.weights.len() == k {
            let mut max_diff = 0.0_f64;
            for i in 0..k {
                if p.weights[i].0 != ids[i] {
                    max_diff = f64::INFINITY;
                    break;
                }
                max_diff = max_diff.max((p.weights[i].1 - weights[i]).abs());
            }
            if max_diff < WEIGHT_TOL {
                weights = p.weights.iter().map(|(_, w)| *w).collect();
                changed = false;
                note = format!("权重与上一快照差 < {WEIGHT_TOL}，沿用上一快照（{n_usable} 条可用结算）");
            }
        }
    }

    // 归一化保证 Σ=1
    let s: f64 = weights.iter().sum();
    if s > 0.0 {
        for w in weights.iter_mut() {
            *w = fin(*w / s);
        }
    }
    let weights: Vec<(String, f64)> = ids.into_iter().zip(weights).collect();

    WeightSnapshot {
        as_of: as_of.to_string(),
        policy: policy.clone(),
        weights,
        stats,
        n_usable: n_usable as u32,
        changed,
        note,
    }
}

// ---------------------------------------------------------------------------
// 候选「臂」：核心策略 10 臂 + 扩展（B_all5 多因子 / 可转债低价轮动）
// ---------------------------------------------------------------------------

/// 自学习候选臂。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LearnArm {
    /// 臂 id（排序/落盘键），如 `lowvol_lb120`、`microcap`、`ball5`、`cb_low`
    pub arm_id: String,
    /// 展示名
    pub name: String,
    /// 策略：lowvol / microcap / momentum / reversal / ball5 / cb_low
    pub strategy: String,
    pub lookback: usize,
    pub top: usize,
    pub rebalance: usize,
    /// core = 4 策略×lookback（10 臂）；ball5 = B_all5 多因子；cb_low = 可转债低价轮动
    pub kind: String,
}

/// 候选臂列表（按 arm_id 升序，确定性）。
///
/// * 核心 10 臂（设计文档 §2.2）：microcap + lowvol/momentum/reversal × lookback{60,120,250}，
///   top20 / 10 日调仓；
/// * `include_ext` 时追加 B_all5 多因子（top50 / 20 日调仓）与可转债低价轮动（top20 / 20 日调仓）。
pub fn learn_arms(include_ext: bool) -> Vec<LearnArm> {
    let mut arms: Vec<LearnArm> = Vec::new();
    for (st, lb, id) in [
        ("lowvol", 60, "lowvol_lb60"),
        ("lowvol", 120, "lowvol_lb120"),
        ("lowvol", 250, "lowvol_lb250"),
        ("momentum", 60, "momentum_lb60"),
        ("momentum", 120, "momentum_lb120"),
        ("momentum", 250, "momentum_lb250"),
        ("reversal", 60, "reversal_lb60"),
        ("reversal", 120, "reversal_lb120"),
        ("reversal", 250, "reversal_lb250"),
    ] {
        arms.push(LearnArm {
            arm_id: id.into(),
            name: format!("{st} lb{lb}"),
            strategy: st.into(),
            lookback: lb,
            top: 20,
            rebalance: 10,
            kind: "core".into(),
        });
    }
    arms.push(LearnArm {
        arm_id: "microcap".into(),
        name: "microcap".into(),
        strategy: "microcap".into(),
        lookback: 0,
        top: 20,
        rebalance: 10,
        kind: "core".into(),
    });
    if include_ext {
        arms.push(LearnArm {
            arm_id: "ball5".into(),
            name: "B_all5 多因子".into(),
            strategy: "ball5".into(),
            lookback: 0,
            top: 50,
            rebalance: 20,
            kind: "ball5".into(),
        });
        arms.push(LearnArm {
            arm_id: "cb_low".into(),
            name: "可转债低价轮动".into(),
            strategy: "cb_low".into(),
            lookback: 0,
            top: 20,
            rebalance: 20,
            kind: "cb_low".into(),
        });
    }
    arms.sort_by(|a, b| a.arm_id.cmp(&b.arm_id));
    arms
}

// ---------------------------------------------------------------------------
// 自学习汇总（派生字段，随账本落盘；桌面端/CLI 读取展示「学习轨迹」）
// ---------------------------------------------------------------------------

/// 单臂表现（由已结算的自学习预测派生）。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ArmPerf {
    pub arm_id: String,
    pub name: String,
    pub kind: String,
    pub n_predictions: usize,
    pub n_settled: usize,
    /// 链式净值收益（按卖出日排序连乘）
    pub total_return: f64,
    pub cagr: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
    pub avg_ret: f64,
    pub avg_excess: f64,
    pub avg_hit_rate: f64,
    pub avg_ic: Option<f64>,
    pub beat_rate: f64,
    /// 最新权重（最近一次权重快照）
    pub weight: Option<f64>,
    pub n_obs: u32,
    pub ewma: f64,
}

/// 逐年度：学习组合 / 等权基线 / 沪深300 与预测准确度。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LearnYearRow {
    pub year: i32,
    pub ret: f64,
    pub equal_ret: f64,
    pub bench_ret: f64,
    pub excess: f64,
    pub hit_rate: f64,
    pub ic: Option<f64>,
    pub n: usize,
    pub beat_rate: f64,
}

/// 逐折（按测试年）：学习组合 vs 等权基线 vs 沪深300。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LearnFoldStat {
    pub fold_id: usize,
    pub test_start: String,
    pub test_end: String,
    pub total_return: f64,
    pub cagr: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
    pub bench_return: f64,
    pub excess: f64,
    pub equal_return: f64,
    pub hit_rate: f64,
    pub ic: Option<f64>,
    pub beat_bench: bool,
    pub beat_rate: f64,
    pub n_settled: usize,
    /// 该折起点的权重（最近一次 as_of < test_start 的快照，或首条）
    pub weights_start: Vec<(String, f64)>,
}

/// 自学习闭环汇总（`Ledger::learn_summary`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LearnSummary {
    pub policy: WeightPolicy,
    pub n_arms: usize,
    pub n_predictions: usize,
    pub n_settled: usize,
    pub n_pending: usize,
    /// 学习组合（共识信号）预测条数 / 已结算 / 待验证（t23）
    #[serde(default)]
    pub n_composite: usize,
    #[serde(default)]
    pub n_composite_settled: usize,
    #[serde(default)]
    pub n_composite_pending: usize,
    pub n_weight_updates: usize,
    pub oos_start: Option<String>,
    pub oos_end: Option<String>,
    pub total_return: f64,
    pub cagr: f64,
    pub sharpe: f64,
    pub max_drawdown: f64,
    pub calmar: f64,
    pub bench_total_return: f64,
    pub bench_cagr: f64,
    pub excess_total: f64,
    pub excess_cagr: f64,
    pub beat_rate: f64,
    pub avg_hit_rate: f64,
    pub avg_ic: Option<f64>,
    /// 等权基线（同一组臂等权）
    pub equal_total_return: f64,
    pub equal_cagr: f64,
    pub equal_sharpe: f64,
    pub equal_max_drawdown: f64,
    /// 学习组合净值（与基准）
    pub curve: Vec<crate::walkforward::CurvePoint>,
    /// 等权基线净值
    pub equal_curve: Vec<crate::walkforward::CurvePoint>,
    pub yearly: Vec<LearnYearRow>,
    pub fold_stats: Vec<LearnFoldStat>,
    pub arm_stats: Vec<ArmPerf>,
    /// 最新权重快照（arm_id, w）
    pub latest_weights: Vec<(String, f64)>,
    /// 最新权重快照的信号日
    pub latest_weights_as_of: String,
}

impl Default for LearnSummary {
    fn default() -> Self {
        Self {
            policy: WeightPolicy::Equal,
            n_arms: 0,
            n_predictions: 0,
            n_settled: 0,
            n_pending: 0,
            n_composite: 0,
            n_composite_settled: 0,
            n_composite_pending: 0,
            n_weight_updates: 0,
            oos_start: None,
            oos_end: None,
            total_return: 0.0,
            cagr: 0.0,
            sharpe: 0.0,
            max_drawdown: 0.0,
            calmar: 0.0,
            bench_total_return: 0.0,
            bench_cagr: 0.0,
            excess_total: 0.0,
            excess_cagr: 0.0,
            beat_rate: 0.0,
            avg_hit_rate: 0.0,
            avg_ic: None,
            equal_total_return: 0.0,
            equal_cagr: 0.0,
            equal_sharpe: 0.0,
            equal_max_drawdown: 0.0,
            curve: Vec::new(),
            equal_curve: Vec::new(),
            yearly: Vec::new(),
            fold_stats: Vec::new(),
            arm_stats: Vec::new(),
            latest_weights: Vec::new(),
            latest_weights_as_of: String::new(),
        }
    }
}

/// 把快照权重转成 map（展示用）。
pub fn weights_map(snap: &WeightSnapshot) -> BTreeMap<String, f64> {
    snap.weights.iter().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arms(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("arm{i:02}")).collect()
    }

    fn obs(arm: &str, sell: &str, signal: f64) -> Obs {
        Obs {
            arm_id: arm.into(),
            sell_date: sell.into(),
            signal,
        }
    }

    fn ewma() -> WeightPolicy {
        WeightPolicy::EwmaExcess {
            lam: DEFAULT_LAM,
            eta: DEFAULT_ETA,
            shrink: DEFAULT_SHRINK,
            clip: DEFAULT_CLIP,
            min_obs: 5,
        }
    }

    fn ids10() -> Vec<String> {
        (0..10).map(|i| format!("arm{i:02}")).collect()
    }

    /// 10 臂确定性信号：臂序号越大越好，带 ±0.005 的逐日波动（保证 EWMA 方差 > 0，
    /// z 不因常数信号退化到 ±3 饱和）。默认 clip=[0.01,0.30] 面向 K=10（等权 0.1 在区间内）。
    fn obs10(k: usize, day: usize, extra: f64) -> Obs {
        let base = 0.02 * (k as f64 - 4.5) / 4.5;
        let wiggle = 0.01 * ((day % 2) as f64 - 0.5);
        Obs {
            arm_id: format!("arm{k:02}"),
            sell_date: format!("2020-06-{:02}", 10 + day),
            signal: base + wiggle + extra,
        }
    }

    #[test]
    fn equal_policy_is_exactly_equal_weight() {
        // A4：Equal ⇒ w_k = 1/K（误差 < 1e-12）
        let ids = arms(7);
        let mut os = Vec::new();
        for i in 0..30 {
            os.push(obs(&ids[i % 7], "2020-01-02", if i % 2 == 0 { 0.05 } else { -0.02 }));
        }
        let snap = update_weights(None, &ids, &os, &WeightPolicy::Equal, "2021-01-01");
        assert_eq!(snap.weights.len(), 7);
        for (_, w) in &snap.weights {
            assert!((w - 1.0 / 7.0).abs() < 1e-12, "w={w}");
        }
        let s: f64 = snap.weights.iter().map(|x| x.1).sum();
        assert!((s - 1.0).abs() < 1e-12);
        assert!(snap.changed);
    }

    #[test]
    fn cold_start_never_puts_all_weight_on_one_arm() {
        // A8：可用结算 < min_obs ⇒ 等权（复现 v1「单因子 100%」缺陷）
        let ids = arms(4);
        let mut os = vec![obs("arm00", "2020-01-02", 0.10)];
        os.push(obs("arm00", "2020-02-03", 0.10));
        let snap = update_weights(None, &ids, &os, &ewma(), "2020-03-01");
        for (_, w) in &snap.weights {
            assert!((w - 0.25).abs() < 1e-12, "cold start must be equal: {w}");
        }
        assert!(snap.note.contains("冷启动"), "note={}", snap.note);
    }

    #[test]
    fn lag_rule_excludes_settlements_sold_after_signal_date() {
        // A2：sell_date = T+1 的结算不得进入 T 日权重；到 T+1 才可用
        let ids = ids10();
        let mut os = Vec::new();
        for day in 0..5 {
            for k in 0..10 {
                os.push(obs10(k, day, 0.0));
            }
        }
        let snap_t = update_weights(None, &ids, &os, &ewma(), "2020-06-30");
        let w_t = weights_map(&snap_t);
        assert_eq!(snap_t.n_usable, 50);
        // 再加 sell_date=T+1（2020-07-01）的极端观测，as_of 仍为 T：权重必须与上面逐位一致
        os.push(obs("arm00", "2020-07-01", 0.50));
        os.push(obs("arm01", "2020-07-01", -0.50));
        let snap_t2 = update_weights(None, &ids, &os, &ewma(), "2020-06-30");
        let w_t2 = weights_map(&snap_t2);
        assert_eq!(snap_t2.n_usable, 50);
        for k in &ids {
            assert_eq!(w_t[k].to_bits(), w_t2[k].to_bits(), "T+1 观测不得进入 T 日权重");
        }
        // 到 T+1 时该观测才可用
        let snap_t1 = update_weights(None, &ids, &os, &ewma(), "2020-07-01");
        assert_eq!(snap_t1.n_usable, 52);
        assert_ne!(weights_map(&snap_t1)["arm00"], w_t["arm00"]);
        // 极端观测让 arm00 权重高于 arm01；clip 上限（0.30）与下限（0.01）都生效
        let w1 = weights_map(&snap_t1);
        assert!(w1["arm00"] > w1["arm01"]);
        assert!(w1["arm00"] <= 0.30 + 1e-12, "clip wmax: {}", w1["arm00"]);
        for (id, w) in &w1 {
            assert!(*w >= 0.01 - 1e-12, "clip wmin: {id}={w}");
        }
    }

    #[test]
    fn ewma_favours_better_arm_and_respects_clip_and_shrink() {
        let ids = ids10();
        let mut os = Vec::new();
        for i in 0..10 {
            for k in 0..10 {
                os.push(obs10(k, i, 0.0));
            }
        }
        let snap = update_weights(None, &ids, &os, &ewma(), "2020-06-30");
        let w = weights_map(&snap);
        // 信号越好权重越大（obs10 中 arm09 最好、arm00 最差、arm04 居中）
        assert!(w["arm09"] > w["arm04"] && w["arm04"] > w["arm00"], "{w:?}");
        assert!(w["arm09"] <= 0.30 + 1e-12);
        assert!(w["arm00"] >= 0.01 - 1e-12);
        let s: f64 = w.values().sum();
        assert!((s - 1.0).abs() < 1e-12);
        // eta=0 ⇒ 纯等权（exp(0)=1 → 归一 1/K → shrink 后仍 1/K）
        let p0 = WeightPolicy::EwmaExcess {
            lam: DEFAULT_LAM,
            eta: 0.0,
            shrink: DEFAULT_SHRINK,
            clip: DEFAULT_CLIP,
            min_obs: 5,
        };
        let snap0 = update_weights(None, &ids, &os, &p0, "2020-06-30");
        for (_, ww) in &snap0.weights {
            assert!((ww - 1.0 / 10.0).abs() < 1e-12);
        }
    }

    #[test]
    fn update_is_deterministic() {
        // A3：同输入两次重算，权重逐位一致（按 arm_id 排序累加，无随机数）
        let ids = arms(10);
        let mut os = Vec::new();
        for i in 0..60 {
            os.push(obs(&ids[(i * 7) % 10], &format!("2020-{:02}-{:02}", 1 + i / 28, 1 + i % 28), (i as f64 * 0.013).sin() * 0.05));
        }
        let a = update_weights(None, &ids, &os, &ewma(), "2020-12-31");
        let b = update_weights(None, &ids, &os, &ewma(), "2020-12-31");
        assert_eq!(a.weights, b.weights);
        // 打乱 obs 顺序结果不变
        let mut rev = os.clone();
        rev.reverse();
        let c = update_weights(None, &ids, &rev, &ewma(), "2020-12-31");
        assert_eq!(a.weights, c.weights);
        // 臂输入顺序无关
        let mut rev_ids = ids.clone();
        rev_ids.reverse();
        let d = update_weights(None, &rev_ids, &os, &ewma(), "2020-12-31");
        assert_eq!(a.weights, d.weights);
    }

    #[test]
    fn inertia_keeps_previous_weights_when_change_below_tol() {
        let ids = arms(2);
        let mut os = Vec::new();
        for i in 0..6 {
            os.push(obs("arm00", &format!("2020-01-{:02}", 2 + i), 0.05));
            os.push(obs("arm01", &format!("2020-01-{:02}", 2 + i), -0.05));
        }
        let first = update_weights(None, &ids, &os, &ewma(), "2020-06-30");
        // 再加一条观测但卖出于 as_of 之后：权重不变 → changed=false，沿用上一快照
        let mut os2 = os.clone();
        os2.push(obs("arm00", "2020-03-02", 0.50));
        let second = update_weights(Some(&first), &ids, &os2, &ewma(), "2020-02-01");
        assert!(!second.changed);
        assert_eq!(first.weights, second.weights);
        assert!(second.note.contains("沿用"), "note={}", second.note);
    }

    #[test]
    fn policy_parse_and_labels() {
        assert_eq!(WeightPolicy::parse("equal"), Some(WeightPolicy::Equal));
        assert!(WeightPolicy::parse("ewma_excess").unwrap().is_equal() == false);
        assert_eq!(WeightPolicy::parse("ewma_excess").unwrap().kind_name(), "ewma_excess");
        assert_eq!(WeightPolicy::parse("ewma_ic").unwrap().signal(), "ic");
        // 连字符别名与下划线等价（CLI 帮助文本写 ewma-excess / ewma-ic）
        assert_eq!(
            WeightPolicy::parse("ewma-excess"),
            WeightPolicy::parse("ewma_excess")
        );
        assert_eq!(WeightPolicy::parse("ewma-ic"), WeightPolicy::parse("ewma_ic"));
        assert_eq!(WeightPolicy::parse(" EWMA-EXCESS ").unwrap().kind_name(), "ewma_excess");
        assert_eq!(WeightPolicy::parse("ewma-ic").unwrap().kind_name(), "ewma_ic");
        assert_eq!(WeightPolicy::parse("ewma-ic").unwrap().signal(), "ic");
        assert!(WeightPolicy::parse("ewma-unknown").is_none());
        assert!(WeightPolicy::parse("ewma_excess_extra").is_none());
        assert!(WeightPolicy::parse("nope").is_none());
        assert!(WeightPolicy::default().is_equal());
        // serde tag roundtrip
        let p = WeightPolicy::parse("ewma_excess").unwrap();
        let js = serde_json::to_string(&p).unwrap();
        assert!(js.contains("\"kind\":\"ewma_excess\""), "{js}");
        let back: WeightPolicy = serde_json::from_str(&js).unwrap();
        assert_eq!(p, back);
        assert_eq!(
            serde_json::from_str::<WeightPolicy>("{\"kind\":\"equal\"}").unwrap(),
            WeightPolicy::Equal
        );
    }

    #[test]
    fn learn_arms_are_sorted_and_extendable() {
        let core = learn_arms(false);
        assert_eq!(core.len(), 10);
        let ext = learn_arms(true);
        assert_eq!(ext.len(), 12);
        assert!(ext.iter().any(|a| a.arm_id == "ball5" && a.top == 50 && a.rebalance == 20));
        assert!(ext.iter().any(|a| a.arm_id == "cb_low" && a.top == 20 && a.rebalance == 20));
        let mut sorted = ext.clone();
        sorted.sort_by(|a, b| a.arm_id.cmp(&b.arm_id));
        assert_eq!(ext, sorted);
        assert_eq!(core.iter().filter(|a| a.strategy == "microcap").count(), 1);
        assert_eq!(core.iter().filter(|a| a.strategy == "lowvol").count(), 3);
    }
}
