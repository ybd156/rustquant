//! 虚拟资金池引擎：按交易日推进、自动虚拟交易、只追加账本。
//!
//! 每个交易日（对该池的交易日序列下标 `di`，起始日期起算）：
//! 1) 开盘：撮合上一调仓日收盘生成的委托（先卖后买；涨停不买、跌停不卖、停牌不成交、T+1、100 股整数倍、
//!    佣金/最低佣金/印花税/过户费/滑点按池参数）；
//! 2) 收盘：按复权收盘价标记持仓，计算权益/净值（对比沪深300）/当日盈亏，写入 `paper_nav`；
//! 3) 释放 T+1 可卖数量；
//! 4) 若 `di % rebalance == 0`：用截至当日收盘的可得数据选股（可叠加指数择时 / 股票池），
//!    写入 `paper_signals`（预测）并生成 `paper_orders`（委托，次日开盘撮合）。
//!
//! 每个交易日的全部写入（回报/净值/预测/委托/持仓快照/执行记录/池游标）在同一事务内完成；
//! `paper_runs` 以 (pool_id, trade_date) 为主键，同一交易日只执行一次（幂等）。
//! 已写入的账本行永不改写。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Result};
use qcore::{format_date, parse_date, round2, Date, FeeConfig, Portfolio, Position, Side};
use qengine::MarketData;

use crate::model::*;
use crate::store::{self, in_tx, PaperStore};

/// 运行请求。
#[derive(Clone, Debug, Default)]
pub struct RunRequest {
    /// None = 全部运行中的池；Some = 指定池（已停止的池不会被手动执行，已归档的池忽略）。
    pub pool_ids: Option<Vec<String>>,
    /// 数据截止日（默认今天）。
    pub end: Option<Date>,
}

/// 池的运行时状态。
struct Live {
    pool: Pool,
    pf: Portfolio,
    /// 已生成、待次日开盘撮合的委托。
    pending: Vec<OrderRow>,
    bench_base: Option<f64>,
    last_equity: f64,
}

fn clone_pf(p: &Portfolio) -> Portfolio {
    Portfolio {
        cash: p.cash,
        positions: p.positions.clone(),
        fee_cfg: p.fee_cfg,
        realized_pnl: p.realized_pnl,
        total_fees: p.total_fees,
        total_turnover: p.total_turnover,
        trades: Vec::new(),
    }
}

/// 打开行情数据根目录的 Store（`--data-root` 未指定时走环境变量 / 工作目录向上）。
pub fn open_data_store() -> Result<qdata::Store> {
    open_data_store_at(None)
}

/// 同 [`open_data_store`]，可显式指定行情数据根目录（CLI `--data-root`）。
pub fn open_data_store_at(root: Option<&Path>) -> Result<qdata::Store> {
    let root_str = root.map(|p| p.to_string_lossy().into_owned());
    let r = qcore::resolve_data_root(root_str.as_deref());
    if !r.found {
        return Err(anyhow!(
            "未找到行情数据目录 {}（来源: {}；已搜索: {}）。请用环境变量 RUSTQUANT_DATA_ROOT 指定 quant_data_v2 目录",
            r.path.display(),
            r.source,
            r.searched.join("；")
        ));
    }
    Ok(qdata::Store::new(r.path))
}

/// 行情库（指数日线）里最新的交易日。
pub fn latest_data_date() -> Result<Date> {
    latest_data_date_at(None)
}

/// 同 [`latest_data_date`]，可显式指定行情数据根目录。
pub fn latest_data_date_at(root: Option<&Path>) -> Result<Date> {
    let store = open_data_store_at(root)?;
    let idx = store.read_index_daily(BENCHMARK)?;
    idx.last()
        .map(|b| b.date)
        .ok_or_else(|| anyhow!("指数 {BENCHMARK} 无数据"))
}

/// 需要自动执行的池：运行中、起始日期不晚于最新交易日、且尚未处理到最新交易日。
pub fn pools_needing_run(store: &PaperStore, latest: Date) -> Result<Vec<Pool>> {
    let pools = store.list_pools()?;
    let mut out = Vec::new();
    for p in pools {
        if p.status != STATUS_RUNNING {
            continue;
        }
        let Some(sd) = parse_date(&p.config.start_date) else {
            continue;
        };
        if sd > latest {
            continue;
        }
        let last = if p.last_date.is_empty() {
            None
        } else {
            parse_date(&p.last_date)
        };
        match last {
            Some(d) if d >= latest => {}
            _ => out.push(p),
        }
    }
    Ok(out)
}

/// 基准（沪深300）在 date 当日或之前最近一个收盘价。
fn bench_close_at(md: &MarketData, date: Date) -> Option<f64> {
    let series = md.index.get(BENCHMARK)?;
    let p = series.partition_point(|x| x.0 <= date);
    if p == 0 {
        None
    } else {
        Some(series[p - 1].1)
    }
}

fn last_price_at(md: &MarketData, symbol: &str, date: Date) -> Option<f64> {
    let id = md.id_of(symbol)?;
    md.series
        .get(id as usize)
        .and_then(|x| x.as_ref())
        .and_then(|s| s.adj_close_at(date))
}

fn load_live(store: &PaperStore, pool: Pool) -> Result<Live> {
    store.with_conn(|conn| {
        let mut pf = Portfolio::new(pool.cash, pool.config.fee());
        for pos in store::positions_conn(conn, &pool.pool_id)? {
            if pos.qty <= 0 {
                continue;
            }
            pf.positions.insert(
                pos.symbol.clone(),
                Position {
                    qty: pos.qty,
                    available: pos.available,
                    avg_cost: pos.avg_cost,
                    last: pos.last_price,
                },
            );
        }
        let mut pending = Vec::new();
        if !pool.pending_signal_date.is_empty() {
            let orders =
                store::orders_for_signal_conn(conn, &pool.pool_id, &pool.pending_signal_date)?;
            let traded = store::traded_order_ids_conn(conn, &pool.pool_id)?;
            pending = orders
                .into_iter()
                .filter(|o| !traded.contains(&o.order_id))
                .collect();
        }
        let navs = store::nav_conn(conn, &pool.pool_id)?;
        let bench_base = navs
            .first()
            .map(|n| n.benchmark_close)
            .filter(|v| *v > 0.0);
        let last_equity = navs
            .last()
            .map(|n| n.equity)
            .unwrap_or(pool.config.initial_capital);
        Ok(Live {
            pool,
            pf,
            pending,
            bench_base,
            last_equity,
        })
    })
}

/// 单日结果（用于汇总报告）。
#[derive(Clone, Debug, Default)]
struct DayOutcome {
    n_orders: usize,
    n_filled: usize,
    n_rejected: usize,
    logs: Vec<String>,
    /// 当日 Regime 信号（`paper_runs.regime_*` 同源）。
    regime: Option<crate::regime::RegimeSignal>,
}

/// 撮合单笔委托：返回 (status, qty, price, fee_paid, note)。
fn execute_order(
    pf: &mut Portfolio,
    md: &MarketData,
    o: &OrderRow,
    d: Date,
    fee: &FeeConfig,
) -> (&'static str, i64, f64, f64, String) {
    let Some(raw_open) = md.open_price(&o.symbol, d) else {
        return ("rejected", 0, 0.0, 0.0, "停牌/无开盘价，无法成交".to_string());
    };
    let Some(adj_open) = md.adj_open_price(&o.symbol, d) else {
        return ("rejected", 0, 0.0, 0.0, "停牌/无开盘价，无法成交".to_string());
    };
    if o.side == "buy" {
        if md.is_limit_up(&o.symbol, d, raw_open) {
            return (
                "rejected",
                0,
                0.0,
                0.0,
                format!("涨停不买（开盘价 {:.2}）", raw_open),
            );
        }
        let price = fee.slip(Side::Buy, adj_open);
        let filled = pf.buy(d, &o.symbol, price, o.qty);
        if filled <= 0 {
            return ("rejected", 0, price, 0.0, "资金不足，未成交".to_string());
        }
        let amount = round2(price * filled as f64);
        let fee_paid = pf.fee_cfg.buy_fee(amount);
        let note = if filled < o.qty {
            format!("资金不足，部分成交 {} / {} 股", filled, o.qty)
        } else {
            String::new()
        };
        ("filled", filled, price, fee_paid, note)
    } else {
        if md.is_limit_down(&o.symbol, d, raw_open) {
            return (
                "rejected",
                0,
                0.0,
                0.0,
                format!("跌停不卖（开盘价 {:.2}）", raw_open),
            );
        }
        let price = fee.slip(Side::Sell, adj_open);
        let filled = pf.sell(d, &o.symbol, price, o.qty);
        if filled <= 0 {
            return (
                "rejected",
                0,
                price,
                0.0,
                "可卖数量为 0（T+1 或已无持仓）".to_string(),
            );
        }
        let amount = round2(price * filled as f64);
        let fee_paid = pf.fee_cfg.sell_fee(amount);
        let note = if filled < o.qty {
            format!("可卖不足，部分成交 {} / {} 股", filled, o.qty)
        } else {
            String::new()
        };
        ("filled", filled, price, fee_paid, note)
    }
}

/// 处理某池的单个交易日；已执行过则返回 None（幂等）。
fn process_day(
    store: &PaperStore,
    live: &mut Live,
    md: &MarketData,
    d: Date,
    di: usize,
    data_source: &str,
    ext: Option<&crate::ext::ExtData>,
    regime: &crate::regime::RegimeSeries,
) -> Result<Option<DayOutcome>> {
    let ds = format_date(d);
    let pool_id = live.pool.pool_id.clone();
    // 幂等：该交易日已有执行记录 → 只推进游标，不重复下单
    if store.with_conn(|conn| store::run_exists_conn(conn, &pool_id, &ds))? {
        if live.pool.day_index <= di as i64 {
            live.pool.day_index = (di + 1) as i64;
            live.pool.updated_at = now_local();
            store.update_pool(&live.pool)?;
        }
        return Ok(None);
    }

    let t0 = Instant::now();
    let now = now_local();
    let cfg = live.pool.config.clone();
    let fee = cfg.fee();
    let initial = cfg.initial_capital.max(1e-9);
    // 当日 Regime 降仓信号（φ_t 取最后一个不晚于 d 的滤波值；默认关闭时 state=off、仓位 1.0）。
    // 调仓日用它决定目标仓位（0 → 空仓，0.5 → 半仓，1 → 不变）；非调仓日只记录不交易。
    let sig = regime.signal(d);
    let mut pf = clone_pf(&live.pf);
    let mut logs: Vec<String> = Vec::new();
    let mut trades: Vec<TradeRow> = Vec::new();
    let mut n_filled = 0usize;
    let mut n_rejected = 0usize;

    // 1) 开盘：撮合待执行委托（先卖后买）
    let executed_signal = live.pool.pending_signal_date.clone();
    let n_orders_today = live.pending.len();
    if !live.pending.is_empty() {
        let mut ordered: Vec<OrderRow> = live.pending.clone();
        ordered.sort_by_key(|o| if o.side == "sell" { 0 } else { 1 });
        for o in &ordered {
            let (status, qty, price, fee_paid, note) = execute_order(&mut pf, md, o, d, &fee);
            if status == "filled" {
                n_filled += 1;
            } else {
                n_rejected += 1;
            }
            trades.push(TradeRow {
                trade_id: format!("{}T", o.order_id),
                order_id: o.order_id.clone(),
                pool_id: pool_id.clone(),
                signal_date: o.signal_date.clone(),
                trade_date: ds.clone(),
                symbol: o.symbol.clone(),
                side: o.side.clone(),
                qty,
                price,
                amount: if qty > 0 { round2(price * qty as f64) } else { 0.0 },
                fee: fee_paid,
                status: status.to_string(),
                note: note.clone(),
                created_at: now.clone(),
            });
        }
        logs.push(format!(
            "{} 开盘撮合 {} 笔委托：成交 {}，拒绝 {}",
            ds, n_orders_today, n_filled, n_rejected
        ));
    }

    // 2) 收盘：按复权收盘价标记持仓
    for (sym, pos) in pf.positions.iter_mut() {
        if pos.qty <= 0 {
            continue;
        }
        if let Some(c) = last_price_at(md, sym, d) {
            if c > 0.0 {
                pos.last = c;
            }
        }
    }
    let equity = pf.equity();
    let nav = equity / initial;
    let bench_close = bench_close_at(md, d).unwrap_or(0.0);
    if live.bench_base.is_none() && bench_close > 0.0 {
        live.bench_base = Some(bench_close);
    }
    let bench_nav = match live.bench_base {
        Some(base) if base > 0.0 && bench_close > 0.0 => bench_close / base,
        _ => 1.0,
    };
    let daily_pnl = equity - live.last_equity;

    // 3) 释放 T+1
    pf.release_t1();

    // 4) 调仓日：选股 → 预测 + 委托（次日开盘撮合）
    let mut signal_rows: Vec<SignalRow> = Vec::new();
    let mut order_rows: Vec<OrderRow> = Vec::new();
    let mut new_signal = String::new();
    if di % cfg.rebalance.max(1) == 0 {
        new_signal = ds.clone();
        let sp = cfg.select_params();
        let universe_list = cfg.universe_list();
        let uni: Option<HashSet<u32>> = if universe_list.is_empty() {
            None
        } else if cfg.is_cb() {
            Some(crate::screen::cb_universe_ids(md, &universe_list))
        } else {
            Some(qengine::universe_ids(md, &universe_list))
        };
        let (risk_on, filter_note) = match cfg.market_filter_parsed() {
            Some((code, win)) => match md.index_risk_on(&code, d, win) {
                Some(v) => (v, format!("择时 {code}:{win} → {}", if v { "risk-on" } else { "risk-off 空仓" })),
                None => (true, format!("择时 {code}:{win} 数据不足，按 risk-on 处理")),
            },
            None => (true, String::new()),
        };
        let mut targets: Vec<(u32, f64)> = if risk_on {
            let mut scored: Vec<(u32, f64)> = if cfg.is_b_all5() {
                match ext {
                    Some(e) => crate::screen::select_b_all5(md, d, &cfg, e, uni.as_ref()),
                    None => {
                        logs.push(format!(
                            "{ds} 选股跳过：缺少扩展数据（财务/市值/筹码），无法计算 B_all5"
                        ));
                        Vec::new()
                    }
                }
            } else if cfg.is_cb() {
                crate::screen::select_cb_low(md, d, &cfg, uni.as_ref())
            } else {
                let strategy = cfg
                    .strategy_kind()
                    .ok_or_else(|| anyhow!("未知策略: {}", cfg.strategy))?;
                strategy.select_scored_in(md, d, &sp, uni.as_ref())
            };
            scored.truncate(sp.top_k.max(1));
            scored
        } else {
            Vec::new()
        };
        targets.retain(|(id, _)| {
            md.series
                .get(*id as usize)
                .and_then(|x| x.as_ref())
                .and_then(|s| s.adj_close_at(d))
                .map(|c| c > 0.0)
                .unwrap_or(false)
        });
        // Regime 降仓叠加层（默认关闭 → exposure = 1.0，行为与不加时逐笔一致）：
        // 调仓日读取当日目标仓位系数；0 → 空仓（清空目标、全部生成卖出委托），
        // 0.5 → 每只目标权重整体 × 0.5（其余留现金），1 → 不变。
        let exposure = sig.target_exposure.clamp(0.0, 1.0);
        if exposure <= 0.0 {
            targets.clear();
        }
        let n = targets.len();
        let weight = if n > 0 { exposure / n as f64 } else { 0.0 };
        for (i, (id, score)) in targets.iter().enumerate() {
            let sym = md.symbols[*id as usize].clone();
            let close = last_price_at(md, &sym, d).unwrap_or(0.0);
            signal_rows.push(SignalRow {
                pool_id: pool_id.clone(),
                signal_date: ds.clone(),
                rank_no: (i + 1) as i32,
                symbol: sym,
                score: *score,
                weight,
                close_price: close,
                created_at: now.clone(),
            });
        }
        let target_syms: HashSet<&str> = signal_rows.iter().map(|s| s.symbol.as_str()).collect();
        let mut seq = 0usize;
        let mut mk_order = |side: &str, symbol: &str, qty: i64, ref_price: f64, reason: String| {
            seq += 1;
            let tag = if side == "buy" { "B" } else { "S" };
            OrderRow {
                order_id: format!("{}-{}-{:03}-{}-{}", pool_id, ds, seq, tag, symbol),
                pool_id: pool_id.clone(),
                signal_date: ds.clone(),
                symbol: symbol.to_string(),
                side: side.to_string(),
                qty,
                ref_price: round2(ref_price),
                reason,
                created_at: now.clone(),
            }
        };
        // 卖出：不在目标名单的清仓；超配（>2% 容差）的减仓到目标
        let held: Vec<(String, i64)> = pf
            .positions
            .iter()
            .filter(|(_, p)| p.qty > 0)
            .map(|(s, p)| (s.clone(), p.qty))
            .collect();
        for (sym, qty) in &held {
            if !target_syms.contains(sym.as_str()) {
                let px = last_price_at(md, sym, d).unwrap_or(0.0);
                order_rows.push(mk_order("sell", sym, *qty, px, "不在目标名单，清仓".into()));
            }
        }
        for (sym, qty) in &held {
            if !target_syms.contains(sym.as_str()) {
                continue;
            }
            let px = last_price_at(md, sym, d).unwrap_or(0.0);
            if px <= 0.0 {
                continue;
            }
            let target_val = weight * equity;
            let cur_val = *qty as f64 * px;
            if cur_val > target_val * 1.02 {
                let excess = cur_val - target_val;
                let lots = ((excess / px) / 100.0).floor() as i64 * 100;
                if lots >= 100 {
                    order_rows.push(mk_order(
                        "sell",
                        sym,
                        lots.min(*qty),
                        px,
                        format!("超配减仓（目标 {:.0} 元）", target_val),
                    ));
                }
            }
        }
        // 买入：目标市值 - 当前市值，按收盘价折 100 股整数倍（次日开盘按可用现金再裁剪）
        let held_map: HashMap<&str, i64> =
            held.iter().map(|(s, q)| (s.as_str(), *q)).collect();
        for s in &signal_rows {
            if s.close_price <= 0.0 {
                continue;
            }
            let qty_held = held_map.get(s.symbol.as_str()).copied().unwrap_or(0);
            let target_val = s.weight * equity;
            let cur_val = qty_held as f64 * s.close_price;
            let budget = target_val - cur_val;
            if budget <= 0.0 {
                continue;
            }
            let per = s.close_price * (1.0 + cfg.commission_rate);
            let lots = ((budget / per) / 100.0).floor() as i64 * 100;
            if lots >= 100 {
                order_rows.push(mk_order(
                    "buy",
                    &s.symbol,
                    lots,
                    s.close_price,
                    format!("目标权重 {:.1}%（{:.0} 元）", s.weight * 100.0, target_val),
                ));
            }
        }
        let n_sell = order_rows.iter().filter(|o| o.side == "sell").count();
        let n_buy = order_rows.len() - n_sell;
        logs.push(format!(
            "{} 调仓信号：目标 {} 只{}，生成委托 {} 笔（卖 {} / 买 {}），次日开盘撮合",
            ds,
            n,
            if filter_note.is_empty() { String::new() } else { format!("（{filter_note}）") },
            order_rows.len(),
            n_sell,
            n_buy
        ));
        logs.push(format!(
            "{ds} Regime：{} [state={}, 高波概率 {:.3}, 截至 {}, 目标仓位 {}]",
            sig.note,
            sig.state,
            sig.p_high,
            if sig.asof.is_empty() { "—" } else { sig.asof.as_str() },
            if exposure <= 0.0 {
                "0"
            } else if exposure < 1.0 {
                "0.5"
            } else {
                "1"
            }
        ));
    }

    // 5) 单事务写入（回报/净值/预测/委托/持仓快照/执行记录/池游标）
    let new_pending = new_signal.clone();
    let new_last_signal = if new_signal.is_empty() {
        live.pool.last_signal_date.clone()
    } else {
        new_signal.clone()
    };
    let nav_row = NavRow {
        pool_id: pool_id.clone(),
        trade_date: ds.clone(),
        nav,
        bench_nav,
        equity,
        cash: pf.cash,
        market_value: equity - pf.cash,
        daily_pnl,
        benchmark_close: bench_close,
        created_at: now.clone(),
    };
    let pos_rows: Vec<PositionRow> = pf
        .positions
        .iter()
        .filter(|(_, p)| p.qty > 0)
        .map(|(sym, p)| PositionRow {
            pool_id: pool_id.clone(),
            symbol: sym.clone(),
            qty: p.qty,
            available: p.available,
            avg_cost: p.avg_cost,
            last_price: p.last,
            market_value: p.qty as f64 * p.last,
            unrealized_pnl: (p.last - p.avg_cost) * p.qty as f64,
            updated_date: ds.clone(),
        })
        .collect();
    let secs = t0.elapsed().as_secs_f64();
    let run_row = RunRow {
        pool_id: pool_id.clone(),
        trade_date: ds.clone(),
        executed_signal_date: executed_signal.clone(),
        new_signal_date: new_signal.clone(),
        n_orders: n_orders_today as i32,
        n_filled: n_filled as i32,
        n_rejected: n_rejected as i32,
        nav,
        equity,
        cash: pf.cash,
        secs,
        data_source: data_source.to_string(),
        created_at: now.clone(),
        regime_state: sig.state.to_string(),
        regime_p_high: sig.p_high,
        regime_asof: sig.asof.clone(),
        target_exposure: sig.target_exposure,
        regime_note: sig.note.clone(),
    };
    let mut new_pool = live.pool.clone();
    new_pool.day_index = (di + 1) as i64;
    new_pool.last_date = ds.clone();
    new_pool.last_signal_date = new_last_signal;
    new_pool.pending_signal_date = new_pending;
    new_pool.cash = pf.cash;
    new_pool.updated_at = now.clone();

    store.with_conn(|conn| {
        in_tx(conn, |c| {
            if store::run_exists_conn(c, &pool_id, &ds)? {
                return Err(anyhow!("{} 已执行过（幂等）", ds));
            }
            for t in &trades {
                store::insert_trade_conn(c, t)?;
            }
            store::insert_nav_conn(c, &nav_row)?;
            for s in &signal_rows {
                store::insert_signal_conn(c, s)?;
            }
            for o in &order_rows {
                store::insert_order_conn(c, o)?;
            }
            store::replace_positions_conn(c, &pool_id, &pos_rows)?;
            store::insert_run_conn(c, &run_row)?;
            store::update_pool_conn(c, &new_pool)?;
            Ok(())
        })
    })?;

    // 提交成功后才更新内存状态
    live.pf = pf;
    live.pending = order_rows;
    live.last_equity = equity;
    live.pool = new_pool;

    Ok(Some(DayOutcome {
        n_orders: n_orders_today,
        n_filled,
        n_rejected,
        logs,
        regime: Some(sig),
    }))
}

/// 把当日 Regime 信号写入池执行报告（列表/详情展示）。
fn fill_regime(rep: &mut PoolRunReport, sig: &crate::regime::RegimeSignal) {
    rep.regime_state = sig.state.to_string();
    rep.regime_p_high = sig.p_high;
    rep.regime_asof = sig.asof.clone();
    rep.target_exposure = sig.target_exposure;
    rep.regime_note = sig.note.clone();
}


/// 选中要执行的池：指定 pool_ids 时按 id 选（含已停止/归档，逐个给出提示）；否则选全部运行中的池。
pub(crate) fn select_pools(
    store: &PaperStore,
    req: &RunRequest,
    report: &mut BatchReport,
) -> Result<Vec<Pool>> {
    let all = store.list_pools()?;
    if all.is_empty() {
        report.data_source = "—".into();
        report.skipped_reason = Some("尚未创建资金池".into());
        return Ok(Vec::new());
    }
    let selected: Vec<Pool> = match &req.pool_ids {
        Some(ids) => all
            .iter()
            .filter(|p| ids.iter().any(|x| x == &p.pool_id))
            .cloned()
            .collect(),
        None => all
            .iter()
            .filter(|p| p.status == STATUS_RUNNING)
            .cloned()
            .collect(),
    };
    if selected.is_empty() {
        report.data_source = "—".into();
        report.skipped_reason = Some(match &req.pool_ids {
            Some(_) => "未找到指定的资金池".into(),
            None => "没有运行中的资金池（已停止或已归档）".into(),
        });
    }
    Ok(selected)
}

/// 批量执行：对选中的运行中资金池，把数据推进到最新交易日（或 `end`）。
/// 行情只从本地快照 / DuckDB 分片库载入（不回退慢速 Parquet 直读）。
pub fn run_pools(store: &PaperStore, req: &RunRequest) -> Result<BatchReport> {
    run_pools_at(store, req, None)
}

/// 同 [`run_pools`]，可显式指定行情数据根目录（CLI `--data-root`）。
pub fn run_pools_at(
    store: &PaperStore,
    req: &RunRequest,
    data_root: Option<&Path>,
) -> Result<BatchReport> {
    let mut report = BatchReport::default();
    let selected = select_pools(store, req, &mut report)?;
    if selected.is_empty() {
        return Ok(report);
    }
    // ETF 三资产池（etf3）：走独立 ETF 分片库引擎（不做股票选股）；与股票池混选时分开执行再合并报告
    let has_etf3 = selected.iter().any(|p| p.config.is_etf3());
    let has_stock = selected.iter().any(|p| !p.config.is_etf3());
    if has_etf3 && !has_stock {
        return crate::etf3::run_pools(store, req);
    }
    if has_etf3 && has_stock {
        let etf_ids: Vec<String> = selected
            .iter()
            .filter(|p| p.config.is_etf3())
            .map(|p| p.pool_id.clone())
            .collect();
        let stock_ids: Vec<String> = selected
            .iter()
            .filter(|p| !p.config.is_etf3())
            .map(|p| p.pool_id.clone())
            .collect();
        let mut a = crate::etf3::run_pools(
            store,
            &RunRequest {
                pool_ids: Some(etf_ids),
                end: req.end,
            },
        )?;
        let mut b = run_pools_at(
            store,
            &RunRequest {
                pool_ids: Some(stock_ids),
                end: req.end,
            },
            data_root,
        )?;
        a.reports.append(&mut b.reports);
        a.logs.append(&mut b.logs);
        a.run_secs += b.run_secs;
        a.load_secs += b.load_secs;
        a.data_source = format!("{} + {}", a.data_source, b.data_source);
        if a.skipped_reason.is_none() {
            a.skipped_reason = b.skipped_reason;
        }
        return Ok(a);
    }

    // 数据窗口：最早起始日期 - 预热（覆盖最大 lookback 与择时窗口）
    let mut earliest: Option<Date> = None;
    let mut max_lookback = 0usize;
    for p in &selected {
        if let Some(sd) = parse_date(&p.config.start_date) {
            earliest = Some(match earliest {
                Some(e) => e.min(sd),
                None => sd,
            });
        }
        max_lookback = max_lookback.max(p.config.lookback);
    }
    let Some(earliest) = earliest else {
        return Err(anyhow!("没有可执行的资金池（起始日期非法）"));
    };
    let load_start = earliest - (max_lookback as i32) * 2 - 80;
    let end = req.end.unwrap_or_else(today_local);
    let mut idx_codes = vec![BENCHMARK.to_string()];
    for p in &selected {
        if let Some((code, _)) = p.config.market_filter_parsed() {
            if !idx_codes.iter().any(|c| c == &code) {
                idx_codes.push(code);
            }
        }
    }

    let data_store = open_data_store_at(data_root)?;
    let t_load = Instant::now();
    // 只从本地快照 / DuckDB 分片库载入（不回落慢速 Parquet 直读）
    let md = MarketData::load_snapshot_or_db(&data_store, load_start, end, &idx_codes)
        .map_err(|e| anyhow!("从本地快照/DuckDB 库载入行情失败（不回退 Parquet）: {e:#}"))?;
    let load_secs = t_load.elapsed().as_secs_f64();
    let data_source = "本地缓存（快照/DuckDB 分片库，不回退 Parquet）";
    // 研究落地选股所需的扩展数据（仅当选中池里有对应策略才载入）
    let ext = if selected.iter().any(|p| p.config.is_b_all5()) {
        Some(
            crate::ext::ExtData::load(&data_store, &md, load_start, end)
                .map_err(|e| anyhow!("载入扩展数据（财务/市值/筹码）失败: {e:#}"))?,
        )
    } else {
        None
    };
    let cb_md = if selected.iter().any(|p| p.config.is_cb()) {
        crate::screen::load_cb_market(&data_store, &md, load_start, end)
            .map_err(|e| anyhow!("载入可转债日线面板失败: {e:#}"))?
    } else {
        None
    };
    execute_selected(
        store,
        &selected,
        &md,
        data_source,
        load_secs,
        &mut report,
        ext.as_ref(),
        cb_md.as_ref(),
    )?;
    Ok(report)
}

/// 用已载入的行情执行选中的池（供单元测试注入合成行情；也供 `run_pools` 复用）。
pub fn run_with_md(
    store: &PaperStore,
    req: &RunRequest,
    md: &MarketData,
    data_source: &str,
    load_secs: f64,
) -> Result<BatchReport> {
    let mut report = BatchReport::default();
    let selected = select_pools(store, req, &mut report)?;
    if selected.is_empty() {
        return Ok(report);
    }
    execute_selected(
        store,
        &selected,
        md,
        data_source,
        load_secs,
        &mut report,
        None,
        None,
    )?;
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn execute_selected(
    store: &PaperStore,
    selected: &[Pool],
    md: &MarketData,
    data_source: &str,
    load_secs: f64,
    report: &mut BatchReport,
    ext: Option<&crate::ext::ExtData>,
    cb_md: Option<&MarketData>,
) -> Result<()> {
    let t_run = Instant::now();
    let first_day = md.day_symbols.keys().next().cloned();
    let last_day = md.day_symbols.keys().next_back().cloned();
    report.data_source = data_source.to_string();
    report.load_secs = load_secs;
    report.latest_data_date = last_day.map(format_date).unwrap_or_default();
    report.logs.push(format!(
        "载入 {} 只标的、{} 个交易日（{} ~ {}），用时 {:.2}s；数据源：{}",
        md.symbols.len(),
        md.day_symbols.len(),
        first_day.map(format_date).unwrap_or_default(),
        report.latest_data_date,
        load_secs,
        data_source
    ));

    for pool in selected {
        let mut rep = PoolRunReport {
            pool_id: pool.pool_id.clone(),
            name: pool.config.name.clone(),
            strategy: pool.config.strategy.clone(),
            status: pool.status.clone(),
            ..Default::default()
        };
        if pool.status == STATUS_ARCHIVED {
            rep.message = "已归档，不参与执行".into();
            rep.latest_date = pool.last_date.clone();
            report.reports.push(rep);
            continue;
        }
        if pool.status == STATUS_STOPPED {
            rep.message = "已停止，未执行（启动后再执行）".into();
            rep.latest_date = pool.last_date.clone();
            report.reports.push(rep);
            continue;
        }
        if pool.config.is_etf3() {
            rep.message =
                "ETF 三资产池需通过 run_pools / etf3 引擎执行（本入口为股票行情注入）".into();
            rep.latest_date = pool.last_date.clone();
            report.reports.push(rep);
            continue;
        }
        let Some(start) = parse_date(&pool.config.start_date) else {
            rep.message = format!("起始日期非法: {}", pool.config.start_date);
            report.reports.push(rep);
            continue;
        };
        // 可转债池用独立行情面板（无涨跌停/复权因子/ST；指数序列沿用股票市场，供择时使用）
        let md: &MarketData = if pool.config.is_cb() {
            match cb_md {
                Some(cm) => cm,
                None => {
                    rep.message =
                        "缺少可转债日线面板（分片库 cb_valuation 数据集或原始 ext_data/cb/cb_daily_panel.parquet），未执行".into();
                    rep.latest_date = pool.last_date.clone();
                    report.reports.push(rep);
                    continue;
                }
            }
        } else {
            md
        };
        // 该池的交易日序列：起始日期起的全部交易日（截至数据截止日）
        let days: Vec<Date> = md
            .day_symbols
            .keys()
            .filter(|d| **d >= start)
            .cloned()
            .collect();
        // 该池的 Regime 降仓叠加层（默认关闭）：指数 000300.SH 由行情载入器按「截至 end 的全量历史」
        // 载入（与 load_start 无关，覆盖 2011-01-04 起），按池的 regime_overlay 计算目标仓位系数。
        let regime = crate::regime::RegimeSeries::from_market(md, &pool.config.regime_overlay);
        let mut live = load_live(store, pool.clone())?;
        let mut di = live.pool.day_index.max(0) as usize;
        if di > days.len() {
            // 数据窗口比游标短（数据被回退）：不推进，仅提示
            rep.message = format!(
                "数据交易日数（{}）少于已处理游标（{}），未执行",
                days.len(),
                di
            );
            rep.latest_date = live.pool.last_date.clone();
            rep.nav = live.pool.cash / pool.config.initial_capital.max(1e-9);
            rep.equity = live.pool.cash;
            rep.cash = live.pool.cash;
            report.reports.push(rep);
            continue;
        }
        if di == days.len() {
            let sum = store.summary(&pool.pool_id)?.unwrap_or_default();
            rep.message = "已是最新，无需执行".into();
            rep.up_to_date = true;
            rep.nav = sum.nav;
            rep.equity = sum.total_equity;
            rep.cash = sum.pool.cash;
            rep.total_return = sum.total_return;
            rep.today_pnl = sum.today_pnl;
            rep.latest_date = sum.latest_nav_date;
            if let Some(last) = days.last() {
                fill_regime(&mut rep, &regime.signal(*last));
            }
            report.reports.push(rep);
            continue;
        }
        let first = days[di];
        let mut n_orders = 0usize;
        let mut n_filled = 0usize;
        let mut n_rejected = 0usize;
        let mut last_sig: Option<crate::regime::RegimeSignal> = None;
        while di < days.len() {
            let d = days[di];
            if let Some(out) = process_day(store, &mut live, md, d, di, data_source, ext, &regime)? {
                n_orders += out.n_orders;
                n_filled += out.n_filled;
                n_rejected += out.n_rejected;
                if let Some(s) = &out.regime {
                    last_sig = Some(s.clone());
                }
                rep.logs.extend(out.logs.iter().cloned());
                report.logs.extend(
                    out.logs
                        .iter()
                        .map(|l| format!("[{}] {}", pool.config.name, l)),
                );
                rep.days_processed += 1;
            }
            // process_day 成功时已把 day_index 推进到 di+1；这里以库内游标为准
            let next = live.pool.day_index.max(0) as usize;
            di = next.max(di + 1);
        }
        let sum = store.summary(&pool.pool_id)?.unwrap_or_default();
        rep.n_orders = n_orders;
        rep.n_filled = n_filled;
        rep.n_rejected = n_rejected;
        rep.nav = sum.nav;
        rep.equity = sum.total_equity;
        rep.cash = sum.pool.cash;
        rep.total_return = sum.total_return;
        rep.today_pnl = sum.today_pnl;
        rep.latest_date = sum.latest_nav_date.clone();
        rep.from_date = format_date(first);
        rep.to_date = live.pool.last_date.clone();
        rep.up_to_date = true;
        rep.status = sum.pool.status.clone();
        match &last_sig {
            Some(s) => fill_regime(&mut rep, s),
            None => {
                if let Some(last) = days.last() {
                    fill_regime(&mut rep, &regime.signal(*last));
                }
            }
        }
        if rep.days_processed == 0 {
            rep.message = "已是最新，无需执行".into();
            rep.up_to_date = true;
        } else {
            let mut msg = format!(
                "处理 {} 个交易日（{} ~ {}），委托 {} 笔：成交 {} / 拒绝 {}",
                rep.days_processed, rep.from_date, rep.to_date, n_orders, n_filled, n_rejected
            );
            if !sum.pool.pending_signal_date.is_empty() {
                msg.push_str(&format!(
                    "；已生成 {} 调仓委托，等待下一交易日开盘撮合",
                    sum.pool.pending_signal_date
                ));
            }
            rep.message = msg;
        }
        report.reports.push(rep);
    }

    report.run_secs = t_run.elapsed().as_secs_f64();
    report.logs.push(format!(
        "执行完成：{} 个资金池，用时 {:.2}s（其中行情载入 {:.2}s）",
        report.reports.len(),
        report.run_secs,
        load_secs
    ));
    if report.reports.iter().all(|r| r.days_processed == 0) && !report.reports.is_empty() {
        report.skipped_reason = Some("所有资金池均已是最新".into());
    }
    Ok(())
}

/// 手动执行单个池（运行中才可执行）。
pub fn run_one(store: &PaperStore, pool_id: &str) -> Result<BatchReport> {
    let Some(pool) = store.get_pool(pool_id)? else {
        return Err(anyhow!("资金池不存在: {pool_id}"));
    };
    if pool.status == STATUS_ARCHIVED {
        return Err(anyhow!("该池已归档，不能执行"));
    }
    if pool.status == STATUS_STOPPED {
        return Err(anyhow!("该池已停止，请先点击「启动」再执行"));
    }
    if pool.config.is_etf3() {
        return crate::etf3::run_one(store, pool_id);
    }
    run_pools(
        store,
        &RunRequest {
            pool_ids: Some(vec![pool_id.to_string()]),
            end: None,
        },
    )
}
