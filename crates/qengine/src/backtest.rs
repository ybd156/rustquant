//! 日频回测引擎：收盘出信号 → 次日开盘撮合；T+1、涨跌停、停牌、费用与滑点。

use std::collections::{HashMap, HashSet};

use qcore::{compute_metrics, Date, FeeConfig, Metrics, Portfolio, Side, TradeRecord};

use crate::market::MarketData;
use crate::strategy::{SelectParams, StrategyKind};

#[derive(Clone, Debug)]
pub struct BacktestConfig {
    pub start: Date,
    pub end: Date,
    pub initial_cash: f64,
    pub rebalance_days: usize,
    pub select: SelectParams,
    pub fee: FeeConfig,
    /// 指数择时：当指数收盘 < SMA(window) 时空仓。
    pub market_filter: Option<(String, usize)>,
    /// Regime 降仓叠加层（默认 `None`，行为与不加时逐笔一致）：
    /// 长度 = 全量面板交易日（`md.day_symbols.keys()` 升序，与策略/研究侧对齐），
    /// 取值 ∈ {1.0, 0.5, 0.0}。**只在调仓日收盘读取**（读取信号日 d 的值）：
    /// - 0 → 目标清仓（空仓）；0.5 → 目标权重整体乘 0.5（其余留现金）；1 → 不变；
    /// - 与 `market_filter` 叠加：择时已空仓则保持空仓，半仓再乘 e；
    /// - 越界/非有限值按 1.0 处理。
    pub exposure: Option<Vec<f64>>,
}

pub struct BacktestResult {
    pub dates: Vec<Date>,
    pub equity: Vec<f64>,
    pub metrics: Metrics,
    pub trades: Vec<TradeRecord>,
    pub final_positions: Vec<(String, i64, f64)>,
}

pub fn run(md: &MarketData, strategy: &StrategyKind, cfg: &BacktestConfig) -> BacktestResult {
    run_with_universe(md, strategy, cfg, None)
}

/// 选股器抽象：内置策略与扩展策略（如 `strategy_b::BAll5Selector`）共用同一套回测与成交规则。
pub trait Selector {
    /// 收盘后生成目标组合 `(symbol_id, 目标权重)`（权重按归一化后计算，次日开盘执行）。
    fn select_in(
        &mut self,
        md: &MarketData,
        date: Date,
        p: &SelectParams,
        universe: Option<&HashSet<u32>>,
    ) -> Vec<(u32, f64)>;
}

struct KindSelector<'a>(&'a StrategyKind);

impl Selector for KindSelector<'_> {
    fn select_in(
        &mut self,
        md: &MarketData,
        date: Date,
        p: &SelectParams,
        universe: Option<&HashSet<u32>>,
    ) -> Vec<(u32, f64)> {
        self.0.select_in(md, date, p, universe)
    }
}

/// 同 [`run`]，但可限定选股池：`universe = Some(ids)` 时每个调仓日只在这些 symbol_id 里选股
/// （问财等外部选股池），`None` 等价于 `run`。
pub fn run_with_universe(
    md: &MarketData,
    strategy: &StrategyKind,
    cfg: &BacktestConfig,
    universe: Option<&HashSet<u32>>,
) -> BacktestResult {
    let mut sel = KindSelector(strategy);
    run_with_selector(md, &mut sel, cfg, universe)
}

/// 同 [`run`]，但用自定义 [`Selector`] 选股（多因子等需要额外数据的策略）。
pub fn run_with_selector(
    md: &MarketData,
    selector: &mut dyn Selector,
    cfg: &BacktestConfig,
    universe: Option<&HashSet<u32>>,
) -> BacktestResult {
    let mut pf = Portfolio::new(cfg.initial_cash, cfg.fee);
    let dates: Vec<Date> = md
        .day_symbols
        .keys()
        .copied()
        .filter(|d| *d >= cfg.start && *d <= cfg.end)
        .collect();
    let mut pending: Option<Vec<(u32, f64)>> = None;
    let mut curve: Vec<(Date, f64)> = Vec::with_capacity(dates.len());
    let rebalance_days = cfg.rebalance_days.max(1);
    // 全量面板交易日（与策略/研究侧 exposure 对齐）：exposure[i] 对应 panel_dates[i]。
    let panel_dates: Vec<Date> = md.day_symbols.keys().copied().collect();
    let panel_pos: HashMap<Date, usize> = panel_dates
        .iter()
        .enumerate()
        .map(|(i, d)| (*d, i))
        .collect();

    for (i, &d) in dates.iter().enumerate() {
        // 1) 开盘：执行上一交易日收盘生成的调仓单
        if let Some(targets) = pending.take() {
            execute_rebalance(&mut pf, md, d, &targets, cfg);
        }
        // 2) 收盘：按当日收盘价标记
        if let Some(ids) = md.day_symbols.get(&d) {
            for &id in ids {
                if let Some(Some(s)) = md.series.get(id as usize) {
                    if let Some(c) = s.adj_close_at(d) {
                        pf.mark(&md.symbols[id as usize], c);
                    }
                }
            }
        }
        // 3) 日终释放 T+1
        pf.release_t1();
        curve.push((d, pf.equity()));

        // 4) 收盘后：调仓日生成目标组合（次日开盘执行）
        if i % rebalance_days == 0 {
            let mut targets = selector.select_in(md, d, &cfg.select, universe);
            if let Some((code, win)) = &cfg.market_filter {
                if md.index_risk_on(code, d, *win) == Some(false) {
                    targets.clear();
                }
            }
            // Regime 降仓叠加层（默认 None）：调仓日按面板交易日读取目标仓位系数。
            // 0 → 目标清仓（空仓）；0 < e < 1 → 目标权重整体乘 e（其余留现金）；1/非法 → 不变。
            if let Some(exp) = &cfg.exposure {
                let e = panel_pos
                    .get(&d)
                    .and_then(|i| exp.get(*i))
                    .copied()
                    .filter(|x| x.is_finite())
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0);
                if e <= 0.0 {
                    targets.clear();
                } else if e < 1.0 {
                    for t in targets.iter_mut() {
                        t.1 *= e;
                    }
                }
            }
            pending = Some(targets);
        }
    }

    let mut metrics = compute_metrics(&curve, 0.0);
    metrics.total_fees = pf.total_fees;
    metrics.n_trades = pf.trades.len();
    let avg_eq = if curve.is_empty() {
        1.0
    } else {
        curve.iter().map(|x| x.1).sum::<f64>() / curve.len() as f64
    };
    metrics.turnover = if avg_eq > 0.0 {
        pf.total_turnover / avg_eq
    } else {
        0.0
    };

    let final_positions = pf
        .positions
        .iter()
        .map(|(s, p)| (s.clone(), p.qty, p.last))
        .collect();

    BacktestResult {
        dates: curve.iter().map(|x| x.0).collect(),
        equity: curve.iter().map(|x| x.1).collect(),
        metrics,
        trades: pf.trades,
        final_positions,
    }
}

// ==================== 参考口径执行器（B_all5 对齐 Python 独立参考） ====================

fn ref_adj_asof(md: &MarketData, id: u32, date: Date) -> f64 {
    match md.adj.get(&id) {
        Some(v) if !v.is_empty() => {
            let p = v.partition_point(|x| x.0 <= date);
            if p == 0 {
                1.0
            } else {
                let f = v[p - 1].1;
                if f.is_finite() {
                    f
                } else {
                    1.0
                }
            }
        }
        _ => 1.0,
    }
}

fn ref_open_h(md: &MarketData, id: u32, date: Date) -> f64 {
    let Some(s) = md.series.get(id as usize).and_then(|x| x.as_ref()) else {
        return f64::NAN;
    };
    let Some(i) = s.idx_at(date) else {
        return f64::NAN;
    };
    let o = s.open[i];
    if !o.is_finite() {
        return f64::NAN;
    }
    o * ref_adj_asof(md, id, date)
}

fn ref_raw_open(md: &MarketData, id: u32, date: Date) -> f64 {
    md.series
        .get(id as usize)
        .and_then(|x| x.as_ref())
        .and_then(|s| s.idx_at(date).map(|i| s.open[i]))
        .unwrap_or(f64::NAN)
}

/// close_h 沿交易日历前向填充（NaN 转 0），与参考实现 `close_h_ff` / `ch0` 一致。
fn ref_close_h_ff(md: &MarketData, id: u32, date: Date) -> f64 {
    let Some(s) = md.series.get(id as usize).and_then(|x| x.as_ref()) else {
        return 0.0;
    };
    let mut p = s.dates.partition_point(|x| *x <= date);
    while p > 0 {
        let k = p - 1;
        let c = s.close[k];
        if c.is_finite() {
            let v = c * ref_adj_asof(md, id, s.dates[k]);
            if v.is_finite() {
                return v;
            }
        }
        p -= 1;
    }
    0.0
}

fn ref_open_px(md: &MarketData, id: u32, date: Date, prev: Option<Date>) -> f64 {
    let o = ref_open_h(md, id, date);
    if o.is_finite() {
        o
    } else if let Some(pd) = prev {
        ref_close_h_ff(md, id, pd)
    } else {
        ref_close_h_ff(md, id, date)
    }
}

fn ref_limits(md: &MarketData, id: u32, date: Date) -> (Option<f64>, Option<f64>) {
    match md.limits.get(&(id, date)) {
        Some(l) => (l.up, l.down),
        None => (None, None),
    }
}

/// 与 `scripts/research/t56_b_all5_ref.py::backtest` 逐条对齐的执行器：
/// 分数股（归一化资金 1.0）、无整手/无 round2、卖前卖后各算一次 `eq_open`、
/// 买卖 2% 偏离阈值、涨跌停阈值 `ld*1.0005` / `lu*0.9995`、最低佣金 `commission_min/1e6`。
pub fn run_with_selector_ref(
    md: &MarketData,
    selector: &mut dyn Selector,
    cfg: &BacktestConfig,
    universe: Option<&HashSet<u32>>,
) -> BacktestResult {
    let initial = if cfg.initial_cash > 0.0 {
        cfg.initial_cash
    } else {
        1.0
    };
    let ns = md.symbols.len();
    let panel_dates: Vec<Date> = md.day_symbols.keys().copied().collect();
    let panel_pos: HashMap<Date, usize> = panel_dates
        .iter()
        .enumerate()
        .map(|(i, d)| (*d, i))
        .collect();
    let dates: Vec<Date> = panel_dates
        .iter()
        .copied()
        .filter(|d| *d >= cfg.start && *d <= cfg.end)
        .collect();
    let rebalance_days = cfg.rebalance_days.max(1);
    let comm = cfg.fee.commission_rate;
    let stamp = cfg.fee.stamp_duty_rate;
    let transfer = cfg.fee.transfer_fee_rate;
    let slip = cfg.fee.slippage_bps / 10_000.0;
    let min_comm = cfg.fee.commission_min / 1_000_000.0;

    let mut shares = vec![0.0f64; ns];
    let mut cash = 1.0f64;
    let mut pending: Option<Vec<(u32, f64)>> = None;
    let mut curve: Vec<(Date, f64)> = Vec::with_capacity(dates.len());
    let mut trades: Vec<TradeRecord> = Vec::new();
    let mut total_turn = 0.0f64;
    let mut total_fees = 0.0f64;

    for (idx, &d) in dates.iter().enumerate() {
        let prev_panel = panel_pos
            .get(&d)
            .and_then(|p| if *p > 0 { panel_dates.get(p - 1).copied() } else { None });
        let mut sold_today: Vec<u32> = Vec::new();
        if let Some(targets) = pending.take() {
            // ---- 开盘：先按卖前权益计算目标市值，执行卖出 ----
            let mut eq_open = cash;
            for id in 0..ns {
                if shares[id] > 0.0 {
                    eq_open += shares[id] * ref_open_px(md, id as u32, d, prev_panel);
                }
            }
            let tw: HashMap<u32, f64> = targets.iter().copied().collect();
            for id in 0..ns {
                if shares[id] <= 0.0 {
                    continue;
                }
                let idu = id as u32;
                let px = ref_open_px(md, idu, d, prev_panel);
                let cur_val = shares[id] * px;
                let tv = eq_open * tw.get(&idu).copied().unwrap_or(0.0);
                let sell_qty = if tv <= 0.0 {
                    shares[id]
                } else if cur_val > tv * 1.02 {
                    shares[id] - tv / px
                } else {
                    continue;
                };
                if sell_qty <= 0.0 {
                    continue;
                }
                if !ref_open_h(md, idu, d).is_finite() {
                    continue;
                }
                let raw = ref_raw_open(md, idu, d);
                let (_, ld) = ref_limits(md, idu, d);
                if let Some(ld) = ld {
                    if raw <= ld * 1.0005 {
                        continue;
                    }
                }
                let price = px * (1.0 - slip);
                let val = sell_qty * price;
                let fee_amt = (val * comm).max(min_comm) + val * stamp + val * transfer;
                cash += val - fee_amt;
                shares[id] -= sell_qty;
                if shares[id] < 1e-12 {
                    shares[id] = 0.0;
                }
                total_turn += val;
                total_fees += fee_amt;
                let qf = sell_qty * initial;
                trades.push(TradeRecord {
                    date: d,
                    symbol: md.symbols[id].clone(),
                    side: Side::Sell,
                    qty: qf.round() as i64,
                    qty_f: qf,
                    price,
                    amount: val * initial,
                    fee: fee_amt * initial,
                    cash_after: cash * initial,
                });
                sold_today.push(idu);
            }
            // ---- 开盘：卖出后重算权益，再执行买入 ----
            let mut eq_open = cash;
            for id in 0..ns {
                if shares[id] > 0.0 {
                    eq_open += shares[id] * ref_open_px(md, id as u32, d, prev_panel);
                }
            }
            for &(idu, weight) in &targets {
                let id = idu as usize;
                if sold_today.contains(&idu) {
                    continue;
                }
                if !ref_open_h(md, idu, d).is_finite() {
                    continue;
                }
                let raw = ref_raw_open(md, idu, d);
                let (lu, _) = ref_limits(md, idu, d);
                if let Some(lu) = lu {
                    if raw >= lu * 0.9995 {
                        continue;
                    }
                }
                let px = ref_open_px(md, idu, d, prev_panel);
                let tv = eq_open * weight;
                let cur_val = shares[id] * px;
                if cur_val >= tv * 0.98 {
                    continue;
                }
                let budget = (tv - cur_val).min(cash);
                if budget <= 1e-9 {
                    continue;
                }
                let price = px * (1.0 + slip);
                let mut qty = budget / (price * (1.0 + comm + transfer));
                let mut cost = qty * price;
                let mut fee_amt = (cost * comm).max(min_comm) + cost * transfer;
                if cost + fee_amt > cash {
                    qty = if cash > fee_amt {
                        (cash - fee_amt) / price
                    } else {
                        0.0
                    };
                    cost = qty * price;
                    fee_amt = (cost * comm).max(min_comm) + cost * transfer;
                    if cost + fee_amt > cash {
                        // 现金被一单买满时的浮点尾差（1e-18 量级）：参考实现因求积顺序
                        // 常表现为刚好可买，这里把超出容差内的部分从数量中扣除后再判定。
                        let excess = cost + fee_amt - cash;
                        if excess <= 1e-12 {
                            for _ in 0..2 {
                                // 1 ULP 级尾差小于 cost 自身的 ULP，按相对 1e-12 缩量才能真正跨过边界。
                                qty *= 1.0 - 1e-12;
                                cost = qty * price;
                                fee_amt = (cost * comm).max(min_comm) + cost * transfer;
                                if cost + fee_amt <= cash {
                                    break;
                                }
                            }
                        }
                        if cost + fee_amt > cash {
                            continue;
                        }
                    }
                }
                cash -= cost + fee_amt;
                shares[id] += qty;
                total_turn += cost;
                total_fees += fee_amt;
                let qf = qty * initial;
                trades.push(TradeRecord {
                    date: d,
                    symbol: md.symbols[id].clone(),
                    side: Side::Buy,
                    qty: qf.round() as i64,
                    qty_f: qf,
                    price,
                    amount: cost * initial,
                    fee: fee_amt * initial,
                    cash_after: cash * initial,
                });
            }
        }
        // ---- 收盘：按 close_h_ff 盯市 ----
        let mut eq = cash;
        for id in 0..ns {
            if shares[id] > 0.0 {
                eq += shares[id] * ref_close_h_ff(md, id as u32, d);
            }
        }
        curve.push((d, eq * initial));
        // ---- 收盘：调仓日生成目标组合（次日开盘执行） ----
        if idx % rebalance_days == 0 && idx + 1 < dates.len() {
            let mut targets = selector.select_in(md, d, &cfg.select, universe);
            if let Some((code, win)) = &cfg.market_filter {
                if md.index_risk_on(code, d, *win) == Some(false) {
                    targets.clear();
                }
            }
            if let Some(exp) = &cfg.exposure {
                let e = panel_pos
                    .get(&d)
                    .and_then(|i| exp.get(*i))
                    .copied()
                    .filter(|x| x.is_finite())
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0);
                if e <= 0.0 {
                    targets.clear();
                } else if e < 1.0 {
                    for t in targets.iter_mut() {
                        t.1 *= e;
                    }
                }
            }
            pending = Some(targets);
        }
    }

    let mut metrics = compute_metrics(&curve, 0.0);
    metrics.total_fees = total_fees * initial;
    metrics.n_trades = trades.len();
    let avg_eq = if curve.is_empty() {
        1.0
    } else {
        curve.iter().map(|x| x.1 / initial).sum::<f64>() / curve.len() as f64
    };
    metrics.turnover = if avg_eq > 0.0 {
        total_turn / avg_eq
    } else {
        0.0
    };
    let last_d = dates.last().copied();
    let final_positions: Vec<(String, i64, f64)> = (0..ns)
        .filter(|&id| shares[id] > 0.0)
        .map(|id| {
            let px = last_d
                .map(|d| ref_close_h_ff(md, id as u32, d))
                .unwrap_or(0.0);
            (
                md.symbols[id].clone(),
                (shares[id] * initial).round() as i64,
                px,
            )
        })
        .collect();
    BacktestResult {
        dates: curve.iter().map(|x| x.0).collect(),
        equity: curve.iter().map(|x| x.1).collect(),
        metrics,
        trades,
        final_positions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::market::Series;
    use crate::strategy::BoardFilter;
    use qcore::{parse_date, Date, FeeConfig};
    use std::collections::BTreeMap;

    const SYMS: [&str; 4] = ["600001.SH", "600002.SH", "600003.SH", "600004.SH"];
    const N: usize = 30;

    fn base() -> Date {
        parse_date("2023-01-01").unwrap()
    }

    fn closes(i: usize) -> Vec<f64> {
        (0..N)
            .map(|k| {
                let drift = match i {
                    0 => 0.20,
                    1 => 0.10,
                    2 => 0.05,
                    _ => 0.0,
                };
                let wob = if k % 2 == 0 { 1.0 } else { 0.995 };
                (10.0 + i as f64 * 10.0) * (1.0 + drift * k as f64 / 10.0) * wob
            })
            .collect()
    }

    fn build_md() -> MarketData {
        let dates: Vec<Date> = (0..N).map(|i| base() + i as i32).collect();
        let mut md = MarketData {
            symbols: SYMS.iter().map(|s| s.to_string()).collect(),
            symbol_id: SYMS
                .iter()
                .enumerate()
                .map(|(i, s)| (s.to_string(), i as u32))
                .collect(),
            series: Vec::new(),
            day_symbols: BTreeMap::new(),
            limits: Default::default(),
            st: HashMap::new(),
            mv: Default::default(),
            list_dates: HashMap::new(),
            adj: HashMap::new(),
            index: HashMap::new(),
        };
        for i in 0..SYMS.len() {
            let cl = closes(i);
            let mut s = Series::default();
            s.dates = dates.clone();
            for k in 0..N {
                let c = cl[k];
                let o = if k == 0 { c } else { cl[k - 1] };
                s.open.push(o);
                s.high.push(o.max(c));
                s.low.push(o.min(c));
                s.close.push(c);
                s.volume.push(1_000_000.0);
                s.amount.push(1_000_000_000.0);
                s.adj_open.push(o);
                s.adj_close.push(c);
            }
            md.series.push(Some(s));
        }
        for d in dates.iter() {
            md.day_symbols.insert(*d, (0..SYMS.len() as u32).collect());
        }
        md
    }

    fn cfg(exposure: Option<Vec<f64>>) -> BacktestConfig {
        BacktestConfig {
            start: base(),
            end: base() + (N as i32 - 1),
            initial_cash: 100_000.0,
            rebalance_days: 5,
            select: SelectParams {
                top_k: 2,
                board: BoardFilter::All,
                min_amount: 0.0,
                min_list_days: 0,
                exclude_st: false,
            },
            fee: FeeConfig::default(),
            market_filter: None,
            exposure,
        }
    }

    #[test]
    fn exposure_none_equals_all_ones() {
        let md = build_md();
        let strat = StrategyKind::Momentum { lookback: 3 };
        let base_res = run(&md, &strat, &cfg(None));
        let ones = run(&md, &strat, &cfg(Some(vec![1.0; N])));
        assert!(!base_res.trades.is_empty(), "基准必须有成交");
        assert_eq!(base_res.equity.len(), ones.equity.len());
        for (a, b) in base_res.equity.iter().zip(ones.equity.iter()) {
            assert!((a - b).abs() < 1e-9, "equity {a} vs {b}");
        }
        assert_eq!(base_res.trades.len(), ones.trades.len());
        for (a, b) in base_res.trades.iter().zip(ones.trades.iter()) {
            assert_eq!(a.symbol, b.symbol);
            assert_eq!(a.qty, b.qty);
            assert!((a.price - b.price).abs() < 1e-12);
        }
        assert_eq!(base_res.final_positions, ones.final_positions);

        // 长度不足 / 非有限值：越界与非法值按 1.0 处理，与不加 exposure 一致
        let bad = run(&md, &strat, &cfg(Some(vec![f64::NAN; 3])));
        assert_eq!(base_res.trades.len(), bad.trades.len());
        for (a, b) in base_res.equity.iter().zip(bad.equity.iter()) {
            assert!((a - b).abs() < 1e-9);
        }
    }

    #[test]
    fn exposure_zero_clears_targets_and_half_halves_weights() {
        let md = build_md();
        let strat = StrategyKind::Momentum { lookback: 3 };
        let base_res = run(&md, &strat, &cfg(Some(vec![1.0; N])));
        assert!(!base_res.final_positions.is_empty());

        // 全 0：每个调仓日目标清仓 → 没有任何成交，净值恒为初始资金
        let zero = run(&md, &strat, &cfg(Some(vec![0.0; N])));
        assert!(zero.trades.is_empty(), "exposure=0 不应有任何成交: {:?}", zero.trades.len());
        assert!(zero.final_positions.is_empty());
        for e in zero.equity.iter() {
            assert!((e - 100_000.0).abs() < 1e-9, "equity {e}");
        }

        // 全 0.5：目标权重整体减半（2 只各 0.25），持仓股数约为基准的一半（按 100 股取整）
        let half = run(&md, &strat, &cfg(Some(vec![0.5; N])));
        let base_qty: i64 = base_res.final_positions.iter().map(|p| p.1).sum();
        let half_qty: i64 = half.final_positions.iter().map(|p| p.1).sum();
        assert!(base_qty > 0 && half_qty > 0, "base={base_qty} half={half_qty}");
        let ratio = half_qty as f64 / base_qty as f64;
        assert!(ratio > 0.42 && ratio < 0.58, "半仓持仓应为基准约一半: {half_qty}/{base_qty}={ratio:.3}");
        // 半仓现金多于基准
        let last_base = base_res.equity.last().copied().unwrap();
        let last_half = half.equity.last().copied().unwrap();
        assert!(last_half < last_base, "半仓应更保守: {last_half} vs {last_base}");
    }

    #[test]
    fn exposure_toggle_by_date_only_acts_on_rebalance_days() {
        let md = build_md();
        let strat = StrategyKind::Momentum { lookback: 3 };
        // 只在第 0 个交易日（调仓日）给 0，其余给 1 → 首次调仓清仓（无成交），之后照常买入
        let mut exp = vec![1.0; N];
        exp[0] = 0.0;
        let res = run(&md, &strat, &cfg(Some(exp)));
        assert!(!res.trades.is_empty(), "后续调仓日应照常成交");
        let first_trade_date = res.trades.iter().map(|t| t.date).min().unwrap();
        assert!(first_trade_date > base(), "第 0 日被清零后首笔成交应在下一调仓周期");
    }
}

fn equity_at_open(pf: &Portfolio, md: &MarketData, d: Date) -> f64 {
    let mut eq = pf.cash;
    for (sym, pos) in pf.positions.iter() {
        let px = md.adj_open_price(sym, d).unwrap_or(pos.last);
        eq += pos.qty as f64 * px;
    }
    eq
}

fn execute_rebalance(
    pf: &mut Portfolio,
    md: &MarketData,
    d: Date,
    targets: &[(u32, f64)],
    cfg: &BacktestConfig,
) {
    let target_w: HashMap<u32, f64> = targets.iter().map(|(id, w)| (*id, *w)).collect();

    // 先卖：不在目标组合的清仓，超出目标 2% 的减仓
    let held: Vec<String> = pf.positions.keys().cloned().collect();
    for sym in held {
        let Some(id) = md.id_of(&sym) else { continue };
        let qty = pf.position_qty(&sym);
        if qty <= 0 {
            continue;
        }
        let Some(raw_open) = md.open_price(&sym, d) else { continue }; // 停牌：无 bar，不交易
        let open = md.adj_open_price(&sym, d).unwrap_or(raw_open);
        let equity = equity_at_open(pf, md, d);
        let target_value = target_w.get(&id).map(|w| equity * *w).unwrap_or(0.0);
        let cur_value = qty as f64 * open;
        let sell_qty = if target_value <= 0.0 {
            qty
        } else if cur_value > target_value * 1.02 {
            (((cur_value - target_value) / open / 100.0).floor() as i64) * 100
        } else {
            0
        };
        if sell_qty <= 0 {
            continue;
        }
        if md.is_limit_down(&sym, d, raw_open) {
            continue; // 跌停（开盘即跌停价）卖不出
        }
        let price = cfg.fee.slip(Side::Sell, open);
        pf.sell(d, &sym, price, sell_qty);
    }

    // 再买：按目标权重补足
    let equity = equity_at_open(pf, md, d);
    for (id, w) in targets {
        let sym = &md.symbols[*id as usize];
        let Some(raw_open) = md.open_price(sym, d) else { continue };
        let open = md.adj_open_price(sym, d).unwrap_or(raw_open);
        if md.is_limit_up(sym, d, raw_open) {
            continue; // 涨停（开盘即涨停价）买不到
        }
        let cur_qty = pf.position_qty(sym);
        let target_value = equity * *w;
        let cur_value = cur_qty as f64 * open;
        if cur_value >= target_value * 0.98 {
            continue;
        }
        let budget = (target_value - cur_value).min(pf.cash);
        if budget <= 0.0 {
            continue;
        }
        let price = cfg.fee.slip(Side::Buy, open);
        let qty = ((budget / (price * (1.0 + cfg.fee.commission_rate)) / 100.0).floor() as i64) * 100;
        if qty <= 0 {
            continue;
        }
        pf.buy(d, sym, price, qty);
    }
}
