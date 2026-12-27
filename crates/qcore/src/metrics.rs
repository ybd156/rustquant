//! 绩效指标：总收益、年化（CAGR 几何口径）、年化波动、Sharpe、最大回撤、Calmar。

use crate::date::Date;

#[derive(Clone, Debug, Default)]
pub struct Metrics {
    pub start: Date,
    pub end: Date,
    pub n_days: usize,
    pub final_equity: f64,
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

/// 由逐日权益曲线计算指标。`risk_free` 为年化无风险利率（默认 0）。
pub fn compute_metrics(curve: &[(Date, f64)], risk_free: f64) -> Metrics {
    let mut m = Metrics::default();
    if curve.is_empty() {
        return m;
    }
    m.start = curve[0].0;
    m.end = curve[curve.len() - 1].0;
    m.n_days = curve.len();
    let first = curve[0].1;
    let last = curve[curve.len() - 1].1;
    m.final_equity = last;
    if first > 0.0 {
        m.total_return = last / first - 1.0;
    }

    // 日收益序列
    let mut rets: Vec<f64> = Vec::with_capacity(curve.len());
    for w in curve.windows(2) {
        let prev = w[0].1;
        if prev > 0.0 {
            rets.push(w[1].1 / prev - 1.0);
        }
    }
    let n = rets.len();
    if n > 0 {
        let mean = rets.iter().sum::<f64>() / n as f64;
        let var = if n > 1 {
            rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1) as f64
        } else {
            0.0
        };
        let sd = var.sqrt();
        m.ann_vol = sd * (252.0_f64).sqrt();
        let rf_daily = risk_free / 252.0;
        if sd > 1e-12 {
            m.sharpe = (mean - rf_daily) / sd * (252.0_f64).sqrt();
        }
        // 几何年化：以首尾权益计算，年数按 252 交易日/年
        if first > 0.0 && last > 0.0 {
            let years = n as f64 / 252.0;
            if years > 0.0 {
                m.cagr = (last / first).powf(1.0 / years) - 1.0;
            }
        }
    }

    // 最大回撤
    let mut peak = f64::MIN;
    let mut mdd = 0.0_f64;
    for (_, eq) in curve {
        if *eq > peak {
            peak = *eq;
        }
        if peak > 0.0 {
            let dd = 1.0 - *eq / peak;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_basic() {
        let curve: Vec<(Date, f64)> = vec![(0, 1.0), (1, 1.1), (2, 1.0), (3, 1.2)];
        let m = compute_metrics(&curve, 0.0);
        assert!((m.total_return - 0.2).abs() < 1e-9);
        assert!((m.max_drawdown - (1.0 - 1.0 / 1.1)).abs() < 1e-9);
        assert!(m.final_equity > 1.19);
    }
}
