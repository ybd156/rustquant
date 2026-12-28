//! ETF 三资产（`etf3`）引擎 + 执行助手再平衡清单的合成数据测试（不依赖真实行情库）。
//!
//! 覆盖：250 交易日年度再平衡（调仓日收盘出信号 → 次日开盘成交）、100 份整数倍、
//! 免印花税/过户费、净值恒等式、幂等（同一交易日再执行不重复下单）、重开库账本仍在、
//! 份额拆分 ×5 时持仓与成本同步调整（净值不跳变）、执行助手清单（整手/现金约束/费用/CSV）。

use std::collections::HashMap;
use std::path::PathBuf;

use qcore::{format_date, parse_date, Date};
use qpaper::etf3::{self, Etf3Data, EtfQuote};
use qpaper::*;

fn next_weekday(d: Date) -> Date {
    let mut x = d + 1;
    loop {
        // 1970-01-01 为周四 → 周一=0 … 周六=5、周日=6
        let wd = (x + 3).rem_euclid(7);
        if wd < 5 {
            return x;
        }
        x += 1;
    }
}

fn weekdays(start: &str, n: usize) -> Vec<Date> {
    let mut v = vec![parse_date(start).unwrap()];
    while v.len() < n {
        let nxt = next_weekday(*v.last().unwrap());
        v.push(nxt);
    }
    v
}

fn tmp_store(tag: &str) -> (PaperStore, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "qpaper_t75_{}_{}.duckdb",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let store = PaperStore::open(&path).unwrap();
    (store, path)
}

/// 三只 ETF 的合成行情（开盘=收盘）：510300 慢涨、513100 慢跌（可选第 k 日起 ×5 拆分）、518880 震荡。
fn synth(dates: &[Date], split_at: Option<usize>) -> Etf3Data {
    let mut quotes: Vec<[Option<EtfQuote>; 3]> = Vec::new();
    for i in 0..dates.len() {
        let f = i as f64;
        let c0 = 4.0 + 0.01 * f;
        let mut c1 = 2.4 - 0.002 * f;
        if let Some(k) = split_at {
            if i >= k {
                c1 /= 5.0;
            }
        }
        let c2 = 7.4 + 0.3 * (f / 20.0).sin();
        quotes.push([
            Some(EtfQuote { open: c0, close: c0 }),
            Some(EtfQuote { open: c1, close: c1 }),
            Some(EtfQuote { open: c2, close: c2 }),
        ]);
    }
    Etf3Data::from_quotes(dates.to_vec(), quotes)
}

#[test]
fn etf3_template_and_model_validation() {
    let c = qpaper::etf3_template(10_000.0, "2025-01-02");
    assert!(c.is_etf3());
    let n = c.normalized();
    n.validate().unwrap();
    assert_eq!(n.rebalance, 250);
    assert_eq!(n.board, "all");
    assert_eq!(n.commission_rate, 0.0003);
    assert_eq!(n.commission_min, 5.0);
    assert_eq!(n.stamp_duty_rate, 0.0);
    assert_eq!(n.transfer_fee_rate, 0.0);
    assert_eq!(n.slippage_bps, 5.0);
    // 股票类参数被改乱也归一到三资产模板
    let mut weird = c.clone();
    weird.lookback = 3;
    weird.top = 99;
    weird.rebalance = 7;
    weird.board = "main".into();
    weird.market_filter = "bad".into();
    weird.regime_overlay = "hmm3_p50_zero".into();
    let wn = weird.normalized();
    wn.validate().unwrap();
    assert_eq!((wn.lookback, wn.top, wn.rebalance), (60, 3, 250));
    assert_eq!(wn.board, "all");
    assert!(wn.market_filter.is_empty());
    assert!(wn.regime_overlay.is_empty());
    assert_eq!(qpaper::strategy_display("etf3"), "ETF三资产 40/30/30");
    assert!(qpaper::STRATEGY_CHOICES.iter().any(|(k, _)| *k == "etf3"));
    assert!(c.label().contains("etf3"));
    // 资金下限沿用 1 万
    let mut low = c.clone();
    low.initial_capital = 5_000.0;
    assert!(low.normalized().validate().is_err());
    // 费用区间仍校验
    let mut bad_fee = c.clone();
    bad_fee.commission_rate = 0.5;
    assert!(bad_fee.validate().is_err());
}

#[test]
fn engine_rebalances_annually_and_is_idempotent() {
    let dates = weekdays("2020-01-02", 270);
    let data = synth(&dates, None);
    let (store, path) = tmp_store("engine");
    let cap = 100_000.0;
    let mut cfg = qpaper::etf3_template(cap, &format_date(dates[0]));
    cfg.name = "ETF 三资产测试".into();
    let pool = create_pool(&store, &cfg).unwrap();
    assert_eq!(pool.config.strategy, "etf3");
    let req = RunRequest {
        pool_ids: Some(vec![pool.pool_id.clone()]),
        end: None,
    };
    let rep = etf3::run_with_data(&store, &req, &data, "测试注入", 0.0).unwrap();
    assert_eq!(rep.reports.len(), 1);
    let r = &rep.reports[0];
    assert_eq!(r.days_processed, 270, "msg={}", r.message);
    assert!(r.message.contains("处理 270 个交易日"), "{}", r.message);
    assert!(r.n_orders >= 3, "orders={}", r.n_orders);
    assert_eq!(r.n_orders, r.n_filled + r.n_rejected);

    let navs = store.nav_rows(&pool.pool_id).unwrap();
    assert_eq!(navs.len(), 270);
    // 首日锚点只生成信号（收盘），未成交 → 净值 1.0
    assert!((navs[0].nav - 1.0).abs() < 1e-12);
    for n in &navs {
        assert!(
            (n.equity - (n.cash + n.market_value)).abs() < 0.02,
            "{} 净值恒等式不成立: equity={} cash={} mv={}",
            n.trade_date,
            n.equity,
            n.cash,
            n.market_value
        );
        assert!((n.nav - n.equity / cap).abs() < 1e-9);
    }
    // 次日开盘建仓：扣滑点与佣金后略低于 1，随后随行情上涨
    assert!(
        navs[1].nav < 1.0 && navs[1].nav > 0.99,
        "nav1={}",
        navs[1].nav
    );
    let last = navs.last().unwrap();
    assert!(last.nav > 1.05, "nav_last={}", last.nav);

    // 成交与委托一一对应：100 份整数倍、费用 = ETF 口径（免印花税/过户费）
    let trades = store.trades(&pool.pool_id, 100).unwrap();
    let orders = store.orders(&pool.pool_id, 100).unwrap();
    assert_eq!(trades.len(), orders.len());
    assert!(trades.len() >= 3);
    let fee = qpaper::etf3_fee();
    for t in &trades {
        assert_eq!(t.qty % 100, 0, "qty {} 不是 100 的整数倍", t.qty);
        assert!(t.qty > 0);
        let expect = if t.side == "sell" {
            fee.sell_fee(t.amount)
        } else {
            fee.buy_fee(t.amount)
        };
        assert!((t.fee - expect).abs() < 1e-6);
        assert!(t.trade_date > t.signal_date, "成交必须在信号次日：{} vs {}", t.trade_date, t.signal_date);
    }
    // 最终持有 3 只标的
    let pos = store.positions(&pool.pool_id).unwrap();
    assert_eq!(pos.len(), 3);
    for p in &pos {
        assert_eq!(p.qty % 100, 0);
        assert!(p.market_value > 0.0);
    }
    // 信号：锚点 di=0 与 di=250 两次，每次 40/30/30
    let s1 = store.signals(&pool.pool_id, &format_date(dates[0])).unwrap();
    assert_eq!(s1.len(), 3);
    assert!((s1.iter().map(|s| s.weight).sum::<f64>() - 1.0).abs() < 1e-9);
    let s2 = store.signals(&pool.pool_id, &format_date(dates[250])).unwrap();
    assert_eq!(s2.len(), 3);
    // 首个再平衡（di=251 开盘）：有委托成交
    let t251 = trades
        .iter()
        .filter(|t| t.signal_date == format_date(dates[250]))
        .count();
    assert!(t251 >= 1, "第二次再平衡没有成交");

    // 幂等：同一数据再跑 → 不重复下单、账本不变
    let rep2 = etf3::run_with_data(&store, &req, &data, "测试注入", 0.0).unwrap();
    assert_eq!(rep2.reports[0].days_processed, 0);
    assert_eq!(rep2.reports[0].n_orders, 0);
    assert_eq!(
        rep2.skipped_reason.as_deref(),
        Some("所有资金池均已是最新")
    );
    assert_eq!(store.nav_rows(&pool.pool_id).unwrap().len(), 270);
    assert_eq!(store.trades(&pool.pool_id, 100).unwrap().len(), trades.len());
    assert_eq!(store.orders(&pool.pool_id, 100).unwrap().len(), orders.len());
    assert_eq!(store.runs(&pool.pool_id, 500).unwrap().len(), 270);

    // 重开库（模拟重启应用）：账本仍在，净值一致
    drop(store);
    let store2 = PaperStore::open(&path).unwrap();
    assert_eq!(store2.nav_rows(&pool.pool_id).unwrap().len(), 270);
    assert_eq!(store2.trades(&pool.pool_id, 100).unwrap().len(), trades.len());
    let sum = store2.summary(&pool.pool_id).unwrap().unwrap();
    assert!((sum.total_equity - last.equity).abs() < 1e-6);
    // 重启后继续：池已是最新，不重复下单
    let rep3 = etf3::run_with_data(&store2, &req, &data, "测试注入", 0.0).unwrap();
    assert_eq!(rep3.reports[0].n_orders, 0);
    assert_eq!(store2.trades(&pool.pool_id, 100).unwrap().len(), trades.len());

    drop(store2);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn split_multiplies_shares_and_keeps_nav() {
    let dates = weekdays("2020-01-02", 40);
    // 第 15 个数据日 513100 份额拆分 ×5（2.4 → 0.48）
    let full = synth(&dates, Some(15));
    assert_eq!(full.splits, vec![(1, 15, 5)]);
    let (store, path) = tmp_store("split");
    let cap = 100_000.0;
    let mut cfg = qpaper::etf3_template(cap, &format_date(dates[0]));
    cfg.name = "拆分测试".into();
    let pool = create_pool(&store, &cfg).unwrap();
    let req = RunRequest {
        pool_ids: Some(vec![pool.pool_id.clone()]),
        end: None,
    };
    // 先跑到拆分前一日（游标 15）
    let pre = synth(&dates[..15], None);
    let rep1 = etf3::run_with_data(&store, &req, &pre, "测试注入", 0.0).unwrap();
    assert_eq!(rep1.reports[0].days_processed, 15);
    let qty_before = store
        .positions(&pool.pool_id)
        .unwrap()
        .into_iter()
        .find(|p| p.symbol == "513100")
        .expect("拆分前应持有 513100")
        .qty;
    let nav_before = store.nav_rows(&pool.pool_id).unwrap().last().unwrap().nav;

    // 再跑拆分日及之后
    let rep2 = etf3::run_with_data(&store, &req, &full, "测试注入", 0.0).unwrap();
    assert_eq!(rep2.reports[0].days_processed, 25, "msg={}", rep2.reports[0].message);
    let qty_after = store
        .positions(&pool.pool_id)
        .unwrap()
        .into_iter()
        .find(|p| p.symbol == "513100")
        .unwrap()
        .qty;
    assert_eq!(qty_after, qty_before * 5, "拆分后份额应 ×5");
    let navs = store.nav_rows(&pool.pool_id).unwrap();
    let nav_day15 = navs[15].nav;
    // 拆分前一日收盘价约 2.4×(1-…) → 拆分后 0.48：折算当日净值不应跳变（价格不变、份额×5、成本÷5）
    assert!(
        (nav_day15 / nav_before - 1.0).abs() < 0.02,
        "拆分日净值跳变: {nav_before} → {nav_day15}"
    );
    // 成本价同样 ÷5
    let cost_after = store
        .positions(&pool.pool_id)
        .unwrap()
        .into_iter()
        .find(|p| p.symbol == "513100")
        .unwrap()
        .avg_cost;
    // 成本价应接近拆分前成本的 1/5（< 0.6 元）
    assert!(cost_after < 0.6, "拆分后成本价应除以 5：{cost_after}");
    // 日志里写明拆分调整
    let has_log = rep2.reports[0].logs.iter().any(|l| l.contains("拆分"));
    assert!(has_log, "缺少拆分日志：{:?}", rep2.reports[0].logs);
    drop(store);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn plan_list_respects_lot_and_cash() {
    let dates = weekdays("2025-01-02", 30);
    let mut quotes: Vec<[Option<EtfQuote>; 3]> = Vec::new();
    for _ in &dates {
        quotes.push([
            Some(EtfQuote { open: 4.0, close: 3.978 }),
            Some(EtfQuote { open: 2.25, close: 2.249 }),
            Some(EtfQuote { open: 7.4, close: 7.407 }),
        ]);
    }
    let data = Etf3Data::from_quotes(dates.clone(), quotes.clone());
    let empty = HashMap::new();
    let p = etf3::plan(10_000.0, &empty, &data, Some(dates[0])).unwrap();
    let qty: Vec<i64> = p.legs.iter().map(|l| l.target_qty).collect();
    assert_eq!(qty, vec![1000, 1300, 400], "targets {:?}", qty);
    assert!(p.cash_after >= -1e-6, "cash_after={}", p.cash_after);
    assert!(p.cash_after < 500.0, "cash_after={}", p.cash_after);
    assert!((p.est_fee - 15.0).abs() < 1e-6, "fees={}", p.est_fee); // 3 笔 × 最低佣金 5 元
    assert!(p.legs.iter().all(|l| l.side == "buy" && l.delta_qty > 0));
    assert!((p.market_value - 0.0).abs() < 1e-9);
    assert!((p.cash - 10_000.0).abs() < 1e-6);
    assert_eq!(p.asof, format_date(dates[29]));
    assert!(p.next_signal.is_empty()); // 30 个交易日不够到下一个锚点，超出当前日历
    assert_eq!(p.next_signal_days, 221);
    // CSV
    let csv = etf3::plan_csv(&p);
    assert!(csv.starts_with('\u{feff}'));
    assert!(csv.contains("买入,513100,纳指ETF,1300"), "{csv}");
    assert!(csv.contains("买入,510300,沪深300ETF,1000"), "{csv}");
    assert!(csv.contains("买入,518880,黄金ETF,400"), "{csv}");

    // 持有超配：510300 3000 份（≈11934 元）→ 卖出一部分，剩余资金买另外两只
    let mut h = HashMap::new();
    h.insert("510300".to_string(), 3000i64);
    let p2 = etf3::plan(20_000.0, &h, &data, Some(dates[0])).unwrap();
    let l0 = p2.legs.iter().find(|l| l.symbol == "510300").unwrap();
    assert_eq!(l0.target_qty, 2000);
    assert_eq!(l0.delta_qty, -1000);
    assert_eq!(l0.side, "sell");
    assert!(p2.cash_after >= -1e-6, "cash_after={}", p2.cash_after);
    assert!((p2.sell_amount - 3976.01).abs() < 0.05, "sell_amount={}", p2.sell_amount);
    assert!(p2.legs.iter().filter(|l| l.side == "buy").count() == 2);
    // 资金不足（持仓市值 > 投入资金）与资金过小
    assert!(etf3::plan(5_000.0, &h, &data, None).is_err());
    assert!(etf3::plan(500.0, &empty, &data, None).is_err());
    // 文本摘要
    let txt = etf3::plan_text(&p);
    assert!(txt.contains("ETF 三资产 40/30/30 再平衡清单"));
    assert!(txt.contains("买入 513100"));

    // 最新数据日恰为锚点 → 今日为再平衡信号日
    let one = Etf3Data::from_quotes(vec![dates[0]], vec![quotes[0]]);
    let p3 = etf3::plan(10_000.0, &empty, &one, Some(dates[0])).unwrap();
    assert!(p3.signal_today);
    assert_eq!(p3.next_signal, format_date(dates[0]));
}
