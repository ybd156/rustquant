//! Regime 降仓叠加层（默认关闭）：HMM3 高波动状态概率 φ_t > 0.5 时，在调仓日把目标仓位降到
//! 0（空仓，`hmm3_p50_zero`）或 0.5（半仓，`hmm3_p50_half`）。
//!
//! - 研究来源：`docs/regime-hedge.md` §9；参数 `crates/qpaper/data/hmm3_params.json`
//!   （与 `backtest_results/t41/hmm3_params.json` 同一份，内嵌进二进制）。
//! - 滤波是因果的：`a_0 = normalize(pi ⊙ B_0)`，`a_t = normalize((a_{t-1} A) ⊙ B_t)`，
//!   `B_t = N(r_t | mu_k, var_k)`，`r_t = close_t / close_{t-1} - 1`（窗口首日 r=0），
//!   从 2011-01-04 起全量递推；`phi_t = a_t[2]`（状态按方差升序，状态 2 = 高波动）。
//! - 数据不足（000300.SH 起始晚于 2011-01-04）→ 叠加层不生效，等同关闭。
//! - 默认关闭时 `signal()` 仍给出参考概率（`state = "off"`、`target_exposure = 1.0`），
//!   便于事后对比「若开启会怎样」；不改变任何选股/成交行为。

use anyhow::{anyhow, Result};
use qcore::{format_date, parse_date, Date};
use qengine::MarketData;
use serde::Deserialize;

/// 关闭（默认）。
pub const OVERLAY_OFF: &str = "";
/// 高波概率 > 0.5 时调仓日目标空仓。
pub const OVERLAY_ZERO: &str = "hmm3_p50_zero";
/// 高波概率 > 0.5 时调仓日目标半仓。
pub const OVERLAY_HALF: &str = "hmm3_p50_half";
/// 状态判定阈值（φ_t > 0.5）。
pub const OVERLAY_THRESHOLD: f64 = 0.5;
/// 滤波起点：000300.SH 必须覆盖该日。
pub const FILTER_START: &str = "2011-01-04";
/// Regime 输入指数。
pub const INDEX_CODE: &str = "000300.SH";

/// 内嵌参数（与 `backtest_results/t41/hmm3_params.json` 一致）。
const HMM3_JSON: &str = include_str!("../data/hmm3_params.json");

/// 下拉选项：(值, 标签, 说明)。
pub const OVERLAY_CHOICES: [(&str, &str, &str); 3] = [
    (
        OVERLAY_OFF,
        "关闭（默认）",
        "不读取 Regime：行为与基础回测逐笔一致",
    ),
    (
        OVERLAY_ZERO,
        "HMM3 高波概率>0.5 → 空仓",
        "边缘级风险叠加层：调仓日高波概率 > 0.5 时目标仓位为 0",
    ),
    (
        OVERLAY_HALF,
        "HMM3 高波概率>0.5 → 半仓",
        "边缘级风险叠加层：调仓日高波概率 > 0.5 时目标仓位减半",
    ),
];

/// 合法值："" / "hmm3_p50_zero" / "hmm3_p50_half"。
pub fn overlay_valid(s: &str) -> bool {
    OVERLAY_CHOICES.iter().any(|(k, _, _)| *k == s)
}

/// 展示名：关闭 → "关闭"，其余原样（`hmm3_p50_zero` / `hmm3_p50_half`）。
pub fn overlay_label(s: &str) -> &str {
    if s.is_empty() {
        "关闭"
    } else {
        s
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Hmm3Params {
    pi: Vec<f64>,
    #[serde(rename = "A")]
    a: Vec<Vec<f64>>,
    mu: Vec<f64>,
    var: Vec<f64>,
}

impl Hmm3Params {
    fn load() -> Result<Self> {
        let p: Hmm3Params =
            serde_json::from_str(HMM3_JSON).map_err(|e| anyhow!("解析 hmm3_params.json 失败: {e}"))?;
        if p.pi.len() != 3 || p.mu.len() != 3 || p.var.len() != 3 || p.a.len() != 3 {
            return Err(anyhow!("hmm3_params.json 形状非法：需要 K=3"));
        }
        if p.a.iter().any(|row| row.len() != 3) {
            return Err(anyhow!("hmm3_params.json 的转移矩阵 A 不是 3x3"));
        }
        if p.var.iter().any(|v| !(*v > 0.0) || !v.is_finite())
            || p.mu.iter().any(|v| !v.is_finite())
            || p.pi.iter().any(|v| !(*v > 0.0) || !v.is_finite())
        {
            return Err(anyhow!("hmm3_params.json 数值非法（pi/mu/var）"));
        }
        Ok(p)
    }
}

fn log_emission(r: f64, mu: f64, var: f64) -> f64 {
    let d = r - mu;
    -0.5 * (d * d / var) - 0.5 * (2.0 * std::f64::consts::PI * var).ln()
}

/// 把 3 个对数概率归一化为概率（减最大值保证数值稳定）。
fn normalize_log(v: &[f64; 3]) -> [f64; 3] {
    let m = v[0].max(v[1]).max(v[2]);
    if !m.is_finite() {
        return [1.0 / 3.0; 3];
    }
    let e = [(v[0] - m).exp(), (v[1] - m).exp(), (v[2] - m).exp()];
    let s = e[0] + e[1] + e[2];
    if !(s > 0.0) || !s.is_finite() {
        return [1.0 / 3.0; 3];
    }
    [e[0] / s, e[1] / s, e[2] / s]
}

fn log_sum_exp3(a: f64, b: f64, c: f64) -> f64 {
    let m = a.max(b).max(c);
    if !m.is_finite() {
        return f64::NEG_INFINITY;
    }
    m + ((a - m).exp() + (b - m).exp() + (c - m).exp()).ln()
}

/// HMM3 因果滤波：输入 000300.SH 日收盘（可含 2011-01-04 之前的历史，仅用于判断覆盖），
/// 输出从 2011-01-04 起每个交易日的 φ_t = P(状态 2 高波动 | r_0..r_t)。
///
/// 数据未覆盖 2011-01-04、或参数异常时返回 `None`。
pub fn filter_hmm3(closes: &[(Date, f64)]) -> Option<Vec<(Date, f64)>> {
    let start = parse_date(FILTER_START)?;
    let params = Hmm3Params::load().ok()?;
    let first = closes.first()?.0;
    if first > start {
        return None;
    }

    // 对数域递推：log_a_t[k] = log a_t[k]（归一化后）。
    let mut out: Vec<(Date, f64)> = Vec::new();
    let mut prev_phi: Option<[f64; 3]> = None;
    let mut prev_close: Option<f64> = None;
    for &(d, c) in closes {
        if d < start {
            // 起点之前的数据只用于提供上一日收盘（若序列恰好从 2011-01-04 起，首日 r_0 = 0）。
            if c.is_finite() && c > 0.0 {
                prev_close = Some(c);
            }
            continue;
        }
        if !c.is_finite() || c <= 0.0 {
            continue;
        }
        let r = if out.is_empty() {
            0.0
        } else {
            match prev_close {
                Some(pc) if pc > 0.0 => c / pc - 1.0,
                _ => 0.0,
            }
        };
        prev_close = Some(c);

        let log_b = [
            log_emission(r, params.mu[0], params.var[0]),
            log_emission(r, params.mu[1], params.var[1]),
            log_emission(r, params.mu[2], params.var[2]),
        ];
        let phi = match prev_phi {
            None => {
                let log_a = [
                    params.pi[0].ln() + log_b[0],
                    params.pi[1].ln() + log_b[1],
                    params.pi[2].ln() + log_b[2],
                ];
                normalize_log(&log_a)
            }
            Some(a) => {
                let la = [a[0].ln(), a[1].ln(), a[2].ln()];
                let ltrans = |j: usize| -> [f64; 3] {
                    [
                        la[j] + params.a[j][0].ln(),
                        la[j] + params.a[j][1].ln(),
                        la[j] + params.a[j][2].ln(),
                    ]
                };
                let t0 = ltrans(0);
                let t1 = ltrans(1);
                let t2 = ltrans(2);
                let mut log_a = [0.0f64; 3];
                for k in 0..3 {
                    log_a[k] = log_sum_exp3(t0[k], t1[k], t2[k]) + log_b[k];
                }
                normalize_log(&log_a)
            }
        };
        prev_phi = Some(phi);
        out.push((d, phi[2]));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// 当日 Regime 信号（每日运行记录 `paper_runs` 的 regime_* 字段来源）。
#[derive(Clone, Debug, PartialEq)]
pub struct RegimeSignal {
    /// off（关闭）| risk_on（φ ≤ 0.5）| risk_off（φ > 0.5）
    pub state: &'static str,
    /// 当日高波状态概率（3 位小数）。
    pub p_high: f64,
    /// 概率所用交易日 YYYY-MM-DD；无数据时为空。
    pub asof: String,
    /// 当日目标仓位系数：1.0 / 0.5 / 0.0（关闭或数据不足时恒为 1.0）。
    pub target_exposure: f64,
    /// 展示说明。
    pub note: String,
}

/// 某个资金池（或一次回测）的 Regime 序列。
#[derive(Clone, Debug, Default)]
pub struct RegimeSeries {
    overlay: String,
    /// φ_t（日期升序，2011-01-04 起）；数据不足时为空。
    phi: Vec<(Date, f64)>,
    available: bool,
}

impl RegimeSeries {
    /// 从 000300.SH 收盘序列构造（任意顺序；会排序去重）。
    pub fn from_index(index_closes: &[(Date, f64)], overlay: &str) -> Self {
        let overlay = if overlay_valid(overlay) {
            overlay.to_string()
        } else {
            OVERLAY_OFF.to_string()
        };
        let mut closes: Vec<(Date, f64)> = index_closes
            .iter()
            .copied()
            .filter(|(_, c)| c.is_finite() && *c > 0.0)
            .collect();
        closes.sort_by_key(|x| x.0);
        closes.dedup_by_key(|x| x.0);
        let phi = filter_hmm3(&closes).unwrap_or_default();
        let available = !phi.is_empty();
        Self {
            overlay,
            phi,
            available,
        }
    }

    /// 从行情面板的指数序列构造（`md.index["000300.SH"]`）。
    pub fn from_market(md: &MarketData, overlay: &str) -> Self {
        let closes = md.index.get(INDEX_CODE).cloned().unwrap_or_default();
        Self::from_index(&closes, overlay)
    }

    pub fn overlay(&self) -> &str {
        &self.overlay
    }

    /// 滤波是否可用（数据覆盖 2011-01-04）。
    pub fn available(&self) -> bool {
        self.available
    }

    /// 叠加层是否真正生效：已选策略且数据可用。
    pub fn is_active(&self) -> bool {
        !self.overlay.is_empty() && self.available
    }

    /// 最后一个不晚于 `d` 的 φ 值。
    pub fn phi_at(&self, d: Date) -> Option<(Date, f64)> {
        let i = self.phi.partition_point(|(x, _)| *x <= d);
        if i == 0 {
            None
        } else {
            Some(self.phi[i - 1])
        }
    }

    fn off_exposure(&self) -> f64 {
        if self.overlay == OVERLAY_HALF {
            0.5
        } else {
            0.0
        }
    }

    /// 组合层目标仓位系数：叠加层开启且可用、且 φ > 0.5 时为 0.0/0.5，否则 1.0。
    pub fn exposure_at(&self, d: Date) -> f64 {
        if !self.is_active() {
            return 1.0;
        }
        match self.phi_at(d) {
            Some((_, p)) if p > OVERLAY_THRESHOLD => self.off_exposure(),
            _ => 1.0,
        }
    }

    /// 对齐面板交易日（长度 = dates.len()，取值 ∈ {1.0, 0.5, 0.0}），供 qengine `exposure`。
    pub fn exposure_series(&self, dates: &[Date]) -> Vec<f64> {
        dates.iter().map(|d| self.exposure_at(*d)).collect()
    }

    /// 当日信号（每日运行记录 / 界面展示）。
    pub fn signal(&self, d: Date) -> RegimeSignal {
        let cur = self.phi_at(d);
        let (asof, p_high) = match cur {
            Some((ad, p)) => (format_date(ad), round3(p)),
            None => (String::new(), 0.0),
        };
        if !self.is_active() {
            let note = if self.overlay.is_empty() {
                format!(
                    "叠加层关闭（默认）［{}］",
                    if cur.is_some() {
                        format!("HMM3 高波概率 {p_high:.3}")
                    } else {
                        "无 Regime 数据".to_string()
                    }
                )
            } else {
                "数据不足，未启用".to_string()
            };
            return RegimeSignal {
                state: "off",
                p_high,
                asof,
                target_exposure: 1.0,
                note,
            };
        }
        let Some((_, raw)) = cur else {
            return RegimeSignal {
                state: "off",
                p_high: 0.0,
                asof: String::new(),
                target_exposure: 1.0,
                note: "数据不足，未启用".to_string(),
            };
        };
        if raw > OVERLAY_THRESHOLD {
            let exp = self.off_exposure();
            RegimeSignal {
                state: "risk_off",
                p_high,
                asof,
                target_exposure: exp,
                note: format!(
                    "{}：HMM3 高波概率 {:.3} > 0.5 → 目标仓位 {}",
                    self.overlay,
                    p_high,
                    fmt_exposure(exp)
                ),
            }
        } else {
            RegimeSignal {
                state: "risk_on",
                p_high,
                asof,
                target_exposure: 1.0,
                note: format!(
                    "{}：HMM3 高波概率 {:.3} ≤ 0.5 → 目标仓位 1",
                    self.overlay, p_high
                ),
            }
        }
    }
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn fmt_exposure(e: f64) -> &'static str {
    if e <= 0.0 {
        "0"
    } else if e < 1.0 {
        "0.5"
    } else {
        "1"
    }
}

/// 选项标签（供 CLI / 桌面端提示）。
pub fn overlay_choices_text() -> String {
    OVERLAY_CHOICES
        .iter()
        .map(|(k, label, _)| format!("{}={label}", if k.is_empty() { "关闭" } else { k }))
        .collect::<Vec<_>>()
        .join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 金标：000300.SH 收盘 + 研究脚本（scripts/research/t41_regime_hedge.py）的 φ_t，
    /// 与 backtest_results/t41/regime_inputs.csv 一致（随仓库内嵌，CI 无真实数据也能跑）。
    fn golden() -> Vec<(Date, f64, f64)> {
        let text = include_str!("../tests/data/hmm3_golden.csv");
        let mut out = Vec::new();
        for line in text.lines().skip(1) {
            let mut it = line.split(',');
            let d = parse_date(it.next().unwrap().trim()).unwrap();
            let c: f64 = it.next().unwrap().trim().parse().unwrap();
            let p: f64 = it.next().unwrap().trim().parse().unwrap();
            out.push((d, c, p));
        }
        out
    }

    #[test]
    fn filter_matches_research_golden() {
        let g = golden();
        assert_eq!(g.len(), 3882, "金标应有 3882 个交易日（2011-01-04..2026-12-25）");
        let closes: Vec<(Date, f64)> = g.iter().map(|(d, c, _)| (*d, *c)).collect();
        let got = filter_hmm3(&closes).expect("滤波应成功");
        assert_eq!(got.len(), g.len());
        let mut max_diff = 0.0f64;
        for (i, (g_row, (d, p))) in g.iter().zip(got.iter()).enumerate() {
            let (gd, gp) = (g_row.0, g_row.2);
            assert_eq!(gd, *d, "第 {i} 行日期不一致");
            let diff = (gp - p).abs();
            if diff > max_diff {
                max_diff = diff;
            }
        }
        assert!(
            max_diff < 1e-12,
            "滤波与研究金标最大偏差 {max_diff:e} 超过 1e-12"
        );
        // 论文/报告里点名的几个值
        let at = |ds: &str| {
            let want = parse_date(ds).unwrap();
            *got.iter().find(|(d, _)| *d == want).unwrap()
        };
        assert!((at("2011-01-04").1 - 6.889882183320618e-30).abs() < 1e-40);
        assert!((at("2011-01-05").1 - 0.4249201796621018).abs() < 1e-12);
        assert!((at("2019-03-25").1 - 0.9481120858478219).abs() < 1e-12);
        assert!((at("2026-12-25").1 - 0.33685371610546627).abs() < 1e-12);
        // 高波日（φ > 0.5）数量
        let n_high = got.iter().filter(|(_, p)| *p > 0.5).count();
        assert_eq!(n_high, 805, "φ>0.5 的交易日数应为 805");
    }

    #[test]
    fn filter_requires_coverage_from_2011() {
        let g = golden();
        // 截掉 2011-01-04 之后的若干天：起点晚于 2011-01-04 → 不可用
        let late: Vec<(Date, f64)> = g.iter().skip(30).map(|(d, c, _)| (*d, *c)).collect();
        assert!(filter_hmm3(&late).is_none());
        let s = RegimeSeries::from_index(&late, OVERLAY_ZERO);
        assert!(!s.available() && !s.is_active());
        let sig = s.signal(late.last().unwrap().0);
        assert_eq!(sig.state, "off");
        assert_eq!(sig.target_exposure, 1.0);
        assert_eq!(sig.note, "数据不足，未启用");
        // 序列带 2011 之前的历史（如 2010-12-31）仍可用
        let start = parse_date(FILTER_START).unwrap();
        let mut with_prev = vec![(start - 4, 3100.0)];
        with_prev.extend(g.iter().map(|(d, c, _)| (*d, *c)));
        let got = filter_hmm3(&with_prev).unwrap();
        assert!((got[0].1 - 6.889882183320618e-30).abs() < 1e-40, "r_0 必须为 0");
    }

    #[test]
    fn overlay_semantics_zero_half_off() {
        let g = golden();
        let closes: Vec<(Date, f64)> = g.iter().map(|(d, c, _)| (*d, *c)).collect();
        let high = parse_date("2019-03-25").unwrap(); // φ ≈ 0.948
        let low = parse_date("2011-04-01").unwrap(); // φ ≈ 0.289
        let zero = RegimeSeries::from_index(&closes, OVERLAY_ZERO);
        let half = RegimeSeries::from_index(&closes, OVERLAY_HALF);
        let off = RegimeSeries::from_index(&closes, OVERLAY_OFF);
        assert!(zero.is_active() && half.is_active() && !off.is_active());

        let s = zero.signal(high);
        assert_eq!(s.state, "risk_off");
        assert_eq!(s.target_exposure, 0.0);
        assert_eq!(s.p_high, 0.948);
        assert_eq!(s.asof, "2019-03-25");
        assert!(s.note.contains("> 0.5") && s.note.ends_with("目标仓位 0"), "{}", s.note);
        assert_eq!(half.signal(high).target_exposure, 0.5);
        assert_eq!(half.signal(high).state, "risk_off");
        assert_eq!(zero.exposure_at(high), 0.0);
        assert_eq!(half.exposure_at(high), 0.5);

        let s = zero.signal(low);
        assert_eq!(s.state, "risk_on");
        assert_eq!(s.target_exposure, 1.0);
        assert!(s.note.contains("≤ 0.5"), "{}", s.note);
        assert_eq!(zero.exposure_at(low), 1.0);

        // 关闭：仍给参考概率，但 target_exposure=1.0、state=off、exposure 恒为 1.0
        let s = off.signal(high);
        assert_eq!(s.state, "off");
        assert_eq!(s.target_exposure, 1.0);
        assert_eq!(s.p_high, 0.948);
        assert_eq!(s.asof, "2019-03-25");
        assert_eq!(off.exposure_at(high), 1.0);

        // 非法值按关闭处理
        let bad = RegimeSeries::from_index(&closes, "hmm3_p99");
        assert_eq!(bad.overlay(), OVERLAY_OFF);
        assert!(!bad.is_active());
        assert_eq!(bad.signal(high).state, "off");

        // 对齐面板：与 dates 等长，取值只能是 0/0.5/1
        let dates: Vec<Date> = closes.iter().map(|(d, _)| *d).collect();
        let arr = zero.exposure_series(&dates);
        assert_eq!(arr.len(), dates.len());
        assert!(arr.iter().all(|e| [0.0, 0.5, 1.0].contains(e)));
        assert_eq!(arr.iter().filter(|e| **e == 0.0).count(), 805);
        let arr_half = half.exposure_series(&dates);
        assert_eq!(arr_half.iter().filter(|e| **e == 0.5).count(), 805);
        assert!(arr_half.iter().all(|e| *e >= 0.5));
        // 阈值边界：恰好 0.5 不算高波，0.5001 算
        let d0 = parse_date("2019-03-25").unwrap();
        let mut edge = zero.clone();
        edge.phi = vec![(d0, 0.5)];
        assert_eq!(edge.signal(d0).state, "risk_on");
        assert_eq!(edge.signal(d0).target_exposure, 1.0);
        edge.phi = vec![(d0, 0.5001)];
        assert_eq!(edge.signal(d0).state, "risk_off");
        assert_eq!(edge.signal(d0).target_exposure, 0.0);
        assert_eq!(edge.exposure_at(d0), 0.0);
        // 信号日之前（早于 2011-01-04）无数据 → 关闭/不生效、仓位 1.0
        let before = parse_date("2010-12-31").unwrap();
        assert_eq!(zero.signal(before).state, "off");
        assert_eq!(zero.exposure_at(before), 1.0);
        assert_eq!(zero.signal(before).note, "数据不足，未启用");
    }

    #[test]
    fn label_and_choices() {
        assert_eq!(overlay_label(""), "关闭");
        assert_eq!(overlay_label(OVERLAY_ZERO), "hmm3_p50_zero");
        assert_eq!(overlay_label(OVERLAY_HALF), "hmm3_p50_half");
        assert!(overlay_valid(""));
        assert!(overlay_valid(OVERLAY_ZERO));
        assert!(overlay_valid(OVERLAY_HALF));
        assert!(!overlay_valid("hmm3"));
        assert!(overlay_choices_text().contains("hmm3_p50_zero"));
    }
}
