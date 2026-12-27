//! 回测结果的二次分析：基准对齐、回撤、每日盈亏、交易统计、个股 K 线数据。

use std::collections::{HashMap, VecDeque};

use qcore::{Date, Metrics, Side, TradeRecord};
use qengine::MarketData;

pub const BENCH_CODE: &str = "000300.SH";

#[derive(Clone)]
pub struct RoundTrip {
    pub symbol: String,
    pub buy_date: Date,
    pub sell_date: Date,
    pub qty: i64,
    pub buy_price: f64,
    pub sell_price: f64,
    pub pnl: f64,
    pub ret: f64,
    pub hold_days: usize,
}

#[derive(Clone)]
pub struct ChartTrade {
    pub idx: usize,
    pub date: Date,
    pub buy: bool,
    pub price: f64,
    pub qty: i64,
}

#[derive(Clone)]
pub struct SymbolChart {
    pub symbol: String,
    pub dates: Vec<Date>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub trades: Vec<ChartTrade>,
    pub realized_pnl: f64,
    pub n_trades: usize,
    pub win_rate: f64,
}

#[derive(Clone)]
pub struct Analytics {
    pub bench_nav: Vec<f64>, // NaN 表示缺失
    pub bench_total: f64,
    pub bench_cagr: f64,
    pub alpha: f64,
    pub beta: f64,
    pub excess: f64,
    pub tracking_error: f64,
    pub information_ratio: f64,
    pub monthly_win_rate: f64,
    pub drawdown: Vec<f64>, // <= 0
    pub max_dd_idx: usize,
    pub daily_pnl: Vec<f64>,
    pub daily_ret: Vec<f64>,
    pub buy_amt: Vec<f64>,
    pub sell_amt: Vec<f64>,
    pub win_rate: f64,
    pub profit_factor: f64,
    pub n_round_trips: usize,
    pub max_win_streak: usize,
    pub max_loss_streak: usize,
    pub best_trade: f64,
    pub worst_trade: f64,
    pub sortino: f64,
    pub round_trips: Vec<RoundTrip>,
    pub charts: Vec<SymbolChart>,
    pub positions: Vec<(String, i64, f64, f64)>, // 代码, 股数, 最新价, 市值
}

struct Lot {
    qty: i64,
    price: f64,
    fee_per_share: f64,
    date: Date,
    day_idx: usize,
}

pub fn build(
    md: &MarketData,
    dates: &[Date],
    equity: &[f64],
    trades: &[TradeRecord],
    final_positions: Vec<(String, i64, f64)>,
    metrics: &Metrics,
) -> Analytics {
    let n = dates.len();
    let date_idx: HashMap<Date, usize> = dates.iter().enumerate().map(|(i, d)| (*d, i)).collect();

    // ---- 策略净值 ----
    let base = equity.first().copied().filter(|v| *v > 0.0).unwrap_or(1.0);
    let _nav: Vec<f64> = equity.iter().map(|e| e / base).collect();

    // ---- 基准对齐 ----
    let mut bench_nav = vec![f64::NAN; n];
    let mut bench_total = f64::NAN;
    let mut bench_cagr = f64::NAN;
    if let Some(series) = md.index.get(BENCH_CODE) {
        let map: HashMap<Date, f64> = series.iter().copied().collect();
        let mut first: Option<f64> = None;
        let mut last: Option<f64> = None;
        let mut prev: Option<f64> = None;
        for (i, d) in dates.iter().enumerate() {
            let c = map.get(d).copied().or(prev);
            if let Some(c) = c {
                prev = Some(c);
                let f = *first.get_or_insert(c);
                if f > 0.0 {
                    bench_nav[i] = c / f;
                }
                last = Some(c);
            }
        }
        if let (Some(f), Some(l)) = (first, last) {
            if f > 0.0 {
                bench_total = l / f - 1.0;
                if n > 0 {
                    bench_cagr = (1.0 + bench_total).powf(252.0 / n as f64) - 1.0;
                }
            }
        }
    }
    let excess = if bench_total.is_finite() {
        metrics.total_return - bench_total
    } else {
        f64::NAN
    };

    // ---- 每日收益 / 回撤 / 每日盈亏 ----
    let mut daily_ret = vec![0.0; n];
    let mut daily_pnl = vec![0.0; n];
    let mut drawdown = vec![0.0; n];
    let mut peak = f64::NEG_INFINITY;
    let mut max_dd = 0.0;
    let mut max_dd_idx = 0usize;
    for i in 0..n {
        if i > 0 {
            daily_pnl[i] = equity[i] - equity[i - 1];
            if equity[i - 1] > 0.0 {
                daily_ret[i] = equity[i] / equity[i - 1] - 1.0;
            }
        }
        if equity[i] > peak {
            peak = equity[i];
        }
        if peak > 0.0 {
            drawdown[i] = equity[i] / peak - 1.0;
        }
        if drawdown[i] < max_dd {
            max_dd = drawdown[i];
            max_dd_idx = i;
        }
    }

    // ---- 索提诺 ----
    let mean_r = daily_ret.iter().sum::<f64>() / n.max(1) as f64;
    let down: f64 = daily_ret
        .iter()
        .map(|r| if *r < 0.0 { r * r } else { 0.0 })
        .sum::<f64>()
        / n.max(1) as f64;
    let down_dev = down.sqrt();
    let sortino = if down_dev > 1e-12 {
        mean_r * 252.0 / (down_dev * 252f64.sqrt())
    } else {
        f64::NAN
    };

    // ---- Alpha / Beta ----
    let mut alpha = f64::NAN;
    let mut beta = f64::NAN;
    let mut tracking_error = f64::NAN;
    let mut information_ratio = f64::NAN;
    {
        let mut xs = Vec::new(); // 基准日收益
        let mut ys = Vec::new(); // 策略日收益
        for i in 1..n {
            let b0 = bench_nav[i - 1];
            let b1 = bench_nav[i];
            if b0.is_finite() && b1.is_finite() && b0 > 0.0 {
                xs.push(b1 / b0 - 1.0);
                ys.push(daily_ret[i]);
            }
        }
        let m = xs.len();
        if m > 2 {
            let mx = xs.iter().sum::<f64>() / m as f64;
            let my = ys.iter().sum::<f64>() / m as f64;
            let mut cov = 0.0;
            let mut var = 0.0;
            for k in 0..m {
                cov += (xs[k] - mx) * (ys[k] - my);
                var += (xs[k] - mx) * (xs[k] - mx);
            }
            if var > 1e-18 {
                beta = cov / var;
                alpha = (my - beta * mx) * 252.0;
            }
            let mut active = Vec::with_capacity(m);
            let mut mean_a = 0.0;
            for k in 0..m {
                let a = ys[k] - xs[k];
                active.push(a);
                mean_a += a;
            }
            mean_a /= m as f64;
            let var_a = active
                .iter()
                .map(|a| (a - mean_a).powi(2))
                .sum::<f64>()
                / (m - 1) as f64;
            let sd_a = var_a.sqrt();
            tracking_error = sd_a * 252f64.sqrt();
            if sd_a > 1e-12 {
                information_ratio = mean_a / sd_a * 252f64.sqrt();
            }
        }
    }

    // ---- 月度胜率（策略月收益 > 基准月收益的月份占比；跳过首个不完整月） ----
    let mut monthly_win_rate = f64::NAN;
    {
        let mut months = 0usize;
        let mut wins = 0usize;
        let mut last_eq: Option<f64> = None;
        let mut last_b: Option<f64> = None;
        let mut i = 0usize;
        while i < n {
            let (y, m, _) = qcore::civil_from_days(dates[i]);
            let mut j = i;
            while j + 1 < n {
                let (y2, m2, _) = qcore::civil_from_days(dates[j + 1]);
                if y2 == y && m2 == m {
                    j += 1;
                } else {
                    break;
                }
            }
            let eq = equity[j];
            let bn = bench_nav[j];
            if let (Some(pe), Some(pb)) = (last_eq, last_b) {
                if eq > 0.0 && pe > 0.0 && bn.is_finite() && pb > 0.0 {
                    months += 1;
                    if eq / pe - 1.0 > bn / pb - 1.0 {
                        wins += 1;
                    }
                }
            }
            if eq > 0.0 {
                last_eq = Some(eq);
            }
            if bn.is_finite() {
                last_b = Some(bn);
            }
            i = j + 1;
        }
        if months > 0 {
            monthly_win_rate = wins as f64 / months as f64;
        }
    }

    // ---- 买卖金额按日汇总 ----
    let mut buy_amt = vec![0.0; n];
    let mut sell_amt = vec![0.0; n];
    for t in trades {
        if let Some(&i) = date_idx.get(&t.date) {
            match t.side {
                Side::Buy => buy_amt[i] += t.amount,
                Side::Sell => sell_amt[i] += t.amount,
            }
        }
    }

    // ---- 往返交易（先进先出） ----
    let mut lots: HashMap<String, VecDeque<Lot>> = HashMap::new();
    let mut round_trips: Vec<RoundTrip> = Vec::new();
    let mut per_symbol_pnl: HashMap<String, (f64, usize, usize)> = HashMap::new();
    for t in trades {
        let day_idx = date_idx.get(&t.date).copied().unwrap_or(0);
        match t.side {
            Side::Buy => {
                let qty = t.qty.max(1);
                lots.entry(t.symbol.clone()).or_default().push_back(Lot {
                    qty,
                    price: t.price,
                    fee_per_share: t.fee / qty as f64,
                    date: t.date,
                    day_idx,
                });
            }
            Side::Sell => {
                let mut remain = t.qty.max(1);
                let sell_fee_ps = t.fee / t.qty.max(1) as f64;
                let q = lots.entry(t.symbol.clone()).or_default();
                while remain > 0 {
                    let Some(lot) = q.front_mut() else { break };
                    let take = remain.min(lot.qty);
                    let pnl = (t.price - lot.price) * take as f64
                        - lot.fee_per_share * take as f64
                        - sell_fee_ps * take as f64;
                    let cost = lot.price * take as f64;
                    round_trips.push(RoundTrip {
                        symbol: t.symbol.clone(),
                        buy_date: lot.date,
                        sell_date: t.date,
                        qty: take,
                        buy_price: lot.price,
                        sell_price: t.price,
                        pnl,
                        ret: if cost > 0.0 { pnl / cost } else { 0.0 },
                        hold_days: day_idx.saturating_sub(lot.day_idx),
                    });
                    let e = per_symbol_pnl.entry(t.symbol.clone()).or_insert((0.0, 0, 0));
                    e.0 += pnl;
                    e.1 += 1;
                    if pnl > 0.0 {
                        e.2 += 1;
                    }
                    lot.qty -= take;
                    remain -= take;
                    if lot.qty <= 0 {
                        q.pop_front();
                    }
                }
            }
        }
    }
    let n_round_trips = round_trips.len();
    let wins = round_trips.iter().filter(|r| r.pnl > 0.0).count();
    let win_rate = if n_round_trips > 0 {
        wins as f64 / n_round_trips as f64
    } else {
        f64::NAN
    };
    let gross_win: f64 = round_trips.iter().filter(|r| r.pnl > 0.0).map(|r| r.pnl).sum();
    let gross_loss: f64 = round_trips.iter().filter(|r| r.pnl < 0.0).map(|r| r.pnl).sum();
    let profit_factor = if gross_loss < 0.0 {
        gross_win / -gross_loss
    } else if gross_win > 0.0 {
        f64::INFINITY
    } else {
        f64::NAN
    };
    let best_trade = round_trips
        .iter()
        .map(|r| r.pnl)
        .fold(f64::NAN, |a, b| if a.is_nan() { b } else { a.max(b) });
    let worst_trade = round_trips
        .iter()
        .map(|r| r.pnl)
        .fold(f64::NAN, |a, b| if a.is_nan() { b } else { a.min(b) });

    // ---- 连续盈利 / 亏损天数 ----
    let mut max_win_streak = 0usize;
    let mut max_loss_streak = 0usize;
    let (mut ws, mut ls) = (0usize, 0usize);
    for &p in daily_pnl.iter().skip(1) {
        if p > 0.0 {
            ws += 1;
            ls = 0;
            max_win_streak = max_win_streak.max(ws);
        } else if p < 0.0 {
            ls += 1;
            ws = 0;
            max_loss_streak = max_loss_streak.max(ls);
        } else {
            ws = 0;
            ls = 0;
        }
    }

    // ---- 期末持仓 ----
    let positions: Vec<(String, i64, f64, f64)> = final_positions
        .into_iter()
        .map(|(sym, qty, price)| {
            let value = qty as f64 * price;
            (sym, qty, price, value)
        })
        .collect();

    // ---- 个股 K 线（前复权口径与撮合一致） ----
    let mut traded_symbols: Vec<(String, usize)> = {
        let mut cnt: HashMap<&str, usize> = HashMap::new();
        for t in trades {
            *cnt.entry(t.symbol.as_str()).or_insert(0) += 1;
        }
        cnt.into_iter().map(|(s, c)| (s.to_string(), c)).collect()
    };
    traded_symbols.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut charts: Vec<SymbolChart> = Vec::new();
    for (sym, _) in traded_symbols {
        let Some(&id) = md.symbol_id.get(&sym) else { continue };
        let Some(Some(s)) = md.series.get(id as usize) else { continue };
        let len = s.dates.len();
        if len == 0 {
            continue;
        }
        // 前复权系数：k = adj_close / close
        let k: Vec<f64> = (0..len)
            .map(|i| {
                let c = s.close.get(i).copied().unwrap_or(0.0);
                let a = s.adj_close.get(i).copied().unwrap_or(0.0);
                if c > 0.0 && a > 0.0 {
                    a / c
                } else {
                    1.0
                }
            })
            .collect();
        let sym_trades: Vec<&TradeRecord> = trades.iter().filter(|t| t.symbol == sym).collect();
        let mut first_idx = usize::MAX;
        let mut last_idx = 0usize;
        for t in &sym_trades {
            if let Some(i) = s.idx_at(t.date) {
                first_idx = first_idx.min(i);
                last_idx = last_idx.max(i);
            }
        }
        if first_idx == usize::MAX {
            continue;
        }
        let lo = first_idx.saturating_sub(30);
        let hi = (last_idx + 12).min(len);
        let dates_s = s.dates[lo..hi].to_vec();
        let open: Vec<f64> = (lo..hi)
            .map(|i| s.adj_open.get(i).copied().unwrap_or(s.open[i]) )
            .collect();
        let close: Vec<f64> = (lo..hi).map(|i| s.adj_close.get(i).copied().unwrap_or(s.close[i])).collect();
        let high: Vec<f64> = (lo..hi).map(|i| s.high[i] * k[i]).collect();
        let low: Vec<f64> = (lo..hi).map(|i| s.low[i] * k[i]).collect();
        let volume: Vec<f64> = (lo..hi).map(|i| s.volume[i]).collect();
        let mut ct: Vec<ChartTrade> = Vec::new();
        for t in &sym_trades {
            if let Some(i) = s.idx_at(t.date) {
                if i >= lo && i < hi {
                    ct.push(ChartTrade {
                        idx: i - lo,
                        date: t.date,
                        buy: matches!(t.side, Side::Buy),
                        price: t.price,
                        qty: t.qty,
                    });
                }
            }
        }
        let (pnl, ntr, wins) = per_symbol_pnl
            .get(&sym)
            .copied()
            .unwrap_or((0.0, 0, 0));
        charts.push(SymbolChart {
            symbol: sym.clone(),
            dates: dates_s,
            open,
            high,
            low,
            close,
            volume,
            trades: ct,
            realized_pnl: pnl,
            n_trades: ntr,
            win_rate: if ntr > 0 {
                wins as f64 / ntr as f64
            } else {
                f64::NAN
            },
        });
    }

    Analytics {
        bench_nav,
        bench_total,
        bench_cagr,
        alpha,
        beta,
        excess,
        tracking_error,
        information_ratio,
        monthly_win_rate,
        drawdown,
        max_dd_idx,
        daily_pnl,
        daily_ret,
        buy_amt,
        sell_amt,
        win_rate,
        profit_factor,
        n_round_trips,
        max_win_streak,
        max_loss_streak,
        best_trade,
        worst_trade,
        sortino,
        round_trips,
        charts,
        positions,
    }
}
