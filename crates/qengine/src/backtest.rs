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
        self.0.select_scored_in(md, date, p, universe)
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
