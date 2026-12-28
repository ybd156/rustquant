//! 虚拟资金池引擎的合成行情测试（不依赖真实行情库）。
//! 覆盖：调仓日收盘选股 → 次日开盘撮合、T+1、涨停不买/跌停不卖、费用、
//! 幂等（同一交易日只执行一次）、重启后账本延续、停止/归档不执行。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use qcore::{format_date, parse_date, Date, Limit};
use qengine::MarketData;
use qpaper::*;

const HIST: usize = 30;
const NT: usize = 12;
const SYMS: [&str; 4] = ["600001.SH", "600002.SH", "600003.SH", "600004.SH"];
const BENCH: &str = "000300.SH";

fn base() -> Date {
    parse_date("2023-11-01").unwrap()
}

/// 第 i 个交易日（i=0..NT）的日期。
fn tday(i: usize) -> Date {
    base() + (HIST + i) as i32
}

fn closes(sym_idx: usize) -> Vec<f64> {
    let trading: [f64; NT] = match sym_idx {
        0 => [10.0, 10.2, 10.5, 10.8, 11.0, 11.3, 11.6, 12.4, 12.8, 13.1, 13.4, 13.7],
        1 => [20.0, 20.2, 20.5, 20.8, 21.0, 21.3, 21.6, 21.9, 22.2, 22.5, 22.8, 23.1],
        2 => [30.0, 29.8, 29.5, 29.2, 29.0, 28.7, 28.4, 30.5, 31.5, 32.5, 33.5, 34.5],
        _ => [40.0; NT],
    };
    let mut v = vec![trading[0]; HIST];
    v.extend_from_slice(&trading);
    v
}

/// 构造 n 个交易日（D0..D(n-1)）+ 30 天历史的合成行情；开盘价 = 前一日收盘价。
fn build_md(n: usize) -> MarketData {
    let total = HIST + n;
    let dates: Vec<Date> = (0..total).map(|i| base() + i as i32).collect();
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
        let mut s = qengine::Series::default();
        s.dates = dates.clone();
        for k in 0..total {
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
    let bench: Vec<(Date, f64)> = dates
        .iter()
        .enumerate()
        .map(|(i, d)| (*d, 3000.0 + i as f64))
        .collect();
    md.index.insert(BENCH.to_string(), bench);
    md
}

fn cfg(start: Date) -> PoolConfig {
    PoolConfig {
        name: "合成测试池".into(),
        strategy: "momentum".into(),
        lookback: 3,
        top: 2,
        rebalance: 2,
        market_filter: String::new(),
        board: "all".into(),
        min_amount: 0.0,
        min_list_days: 0,
        exclude_st: false,
        universe_codes: vec![],
        commission_rate: 0.0003,
        commission_min: 5.0,
        stamp_duty_rate: 0.0005,
        transfer_fee_rate: 0.00001,
        slippage_bps: 0.0,
        initial_capital: 120_000.0,
        start_date: format_date(start),
        regime_overlay: String::new(),
    }
}

fn tmp_db(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("qpaper_sim_{}_{}.duckdb", tag, std::process::id()));
    for suffix in ["", ".wal"] {
        let _ = std::fs::remove_file(format!("{}{}", p.display(), suffix));
    }
    p
}

fn req(pool_id: &str) -> RunRequest {
    RunRequest {
        pool_ids: Some(vec![pool_id.to_string()]),
        end: None,
    }
}

#[test]
fn buys_fill_at_next_open_t_plus_1_and_second_run_is_idempotent() {
    let db = tmp_db("t1");
    let store = PaperStore::open(&db).unwrap();
    let pool = create_pool(&store, &cfg(tday(3))).unwrap();
    let md = build_md(5); // D0..D4：起始日 D3（di=0）收盘出信号，D4（di=1）开盘成交

    let rep = run_with_md(&store, &req(&pool.pool_id), &md, "合成行情", 0.0).unwrap();
    let pr = &rep.reports[0];
    assert_eq!(pr.days_processed, 2, "{}", pr.message);
    assert_eq!(pr.n_orders, 2, "调仓日应生成 2 笔买单: {}", pr.message);
    assert_eq!(pr.n_filled, 2, "{}", pr.message);
    assert_eq!(pr.n_rejected, 0, "{}", pr.message);

    // 持仓：A(D3 收盘 10.8 → 目标 6 万 → 5500 股)、B(20.8 → 2800 股)
    let pos = store.positions(&pool.pool_id).unwrap();
    assert_eq!(pos.len(), 2);
    let pa = pos.iter().find(|p| p.symbol == SYMS[0]).unwrap();
    let pb = pos.iter().find(|p| p.symbol == SYMS[1]).unwrap();
    assert_eq!(pa.qty, 5500);
    assert_eq!(pb.qty, 2800);
    // T+1：D4 收盘后已释放，可卖 = 持仓
    assert_eq!(pa.available, 5500);
    assert_eq!(pb.available, 2800);

    // 现金 = 120000 - 5500*10.8 - buy_fee(59400) - 2800*20.8 - buy_fee(58240)
    let fee = cfg(tday(3)).fee();
    let exp_cash = 120_000.0 - 5500.0 * 10.8 - fee.buy_fee(59400.0) - 2800.0 * 20.8
        - fee.buy_fee(58240.0);
    let p_now = store.get_pool(&pool.pool_id).unwrap().unwrap();
    assert!((p_now.cash - exp_cash).abs() < 0.05, "cash {} vs {}", p_now.cash, exp_cash);
    assert_eq!(p_now.last_date, format_date(tday(4)));

    // 成交记录：2 笔 filled，成交价 = 次日开盘价（含 0 滑点）
    let trades = store.trades(&pool.pool_id, 50).unwrap();
    assert_eq!(trades.len(), 2);
    assert!(trades.iter().all(|t| t.status == "filled" && t.side == "buy"));
    let ta = trades.iter().find(|t| t.symbol == SYMS[0]).unwrap();
    assert_eq!(ta.trade_date, format_date(tday(4)));
    assert_eq!(ta.price, 10.8);
    assert_eq!(ta.qty, 5500);
    assert_eq!(ta.amount, 59400.0);
    assert!((ta.fee - fee.buy_fee(59400.0)).abs() < 0.01);

    // 净值序列 2 条（D3、D4），基准净值同起点
    let navs = store.nav_rows(&pool.pool_id).unwrap();
    assert_eq!(navs.len(), 2);
    assert!((navs[0].nav - 1.0).abs() < 1e-9);
    assert!((navs[1].bench_nav - 1.0).abs() > 1e-6, "基准应随指数上涨");

    // 幂等：再跑一次（同一行情）→ 不处理任何交易日、不下新单
    let rep2 = run_with_md(&store, &req(&pool.pool_id), &md, "合成行情", 0.0).unwrap();
    assert_eq!(rep2.reports[0].days_processed, 0);
    assert!(rep2.reports[0].message.contains("已是最新"), "{}", rep2.reports[0].message);
    assert_eq!(store.orders(&pool.pool_id, 100).unwrap().len(), 2);
    assert_eq!(store.trades(&pool.pool_id, 100).unwrap().len(), 2);
    assert_eq!(store.nav_rows(&pool.pool_id).unwrap().len(), 2);
    assert_eq!(store.runs(&pool.pool_id, 100).unwrap().len(), 2);

    // 重启（重新打开同一 DuckDB 文件）后账本仍在，且继续推进到新交易日
    drop(store);
    let store2 = PaperStore::open(&db).unwrap();
    let p_re = store2.get_pool(&pool.pool_id).unwrap().unwrap();
    assert_eq!(p_re.day_index, 2);
    assert!((p_re.cash - exp_cash).abs() < 0.05);
    assert_eq!(store2.positions(&pool.pool_id).unwrap().len(), 2);
    assert_eq!(store2.nav_rows(&pool.pool_id).unwrap().len(), 2);

    // 推进到 D8：D5 信号（A/B 仍居前，B 欠配 1 手 → 买 B 100 股），D7 信号换入 C（卖 B、减 A、买 C）
    let md2 = build_md(9); // D0..D8
    let rep3 = run_with_md(&store2, &req(&pool.pool_id), &md2, "合成行情", 0.0).unwrap();
    let pr3 = &rep3.reports[0];
    assert_eq!(pr3.days_processed, 4, "{}", pr3.message); // D5..D8
    // D7 收盘信号：卖 B 2800（清仓）+ 卖 A 100（超配减仓）+ 买 C 2100
    let orders = store2.orders(&pool.pool_id, 100).unwrap();
    let sig = store2
        .signals(&pool.pool_id, &format_date(tday(7)))
        .unwrap();
    let sig_syms: Vec<&str> = sig.iter().map(|s| s.symbol.as_str()).collect();
    assert!(sig_syms.contains(&SYMS[0]) && sig_syms.contains(&SYMS[2]), "{:?}", sig_syms);
    assert!(!sig_syms.contains(&SYMS[1]), "B 应跌出目标名单: {:?}", sig_syms);
    let o7: Vec<_> = orders
        .iter()
        .filter(|o| o.signal_date == format_date(tday(7)))
        .collect();
    assert_eq!(o7.len(), 3, "D7 应生成 3 笔委托: {:?}", o7.iter().map(|o| (&o.side, &o.symbol, o.qty)).collect::<Vec<_>>());
    let sell_b = o7.iter().find(|o| o.side == "sell" && o.symbol == SYMS[1]).unwrap();
    assert_eq!(sell_b.qty, 2900);
    let sell_a = o7.iter().find(|o| o.side == "sell" && o.symbol == SYMS[0]).unwrap();
    assert_eq!(sell_a.qty, 100);
    let buy_c = o7.iter().find(|o| o.side == "buy" && o.symbol == SYMS[2]).unwrap();
    assert_eq!(buy_c.qty, 2100);

    // D8 开盘：先卖后买。B 成交价 21.9（=D8 开盘）、A 12.4、C 30.5，三笔全部成交
    let tr = store2.trades(&pool.pool_id, 100).unwrap();
    let tb = tr
        .iter()
        .find(|t| t.trade_date == format_date(tday(8)) && t.symbol == SYMS[1])
        .unwrap();
    assert_eq!(tb.status, "filled");
    assert_eq!(tb.price, 21.9);
    assert_eq!(tb.qty, 2900);
    assert!((tb.fee - fee.sell_fee(2900.0 * 21.9)).abs() < 0.01);
    let ta8 = tr
        .iter()
        .find(|t| t.trade_date == format_date(tday(8)) && t.symbol == SYMS[0])
        .unwrap();
    assert_eq!(ta8.side, "sell");
    assert_eq!(ta8.qty, 100);
    assert_eq!(ta8.price, 12.4);
    let tc = tr
        .iter()
        .find(|t| t.trade_date == format_date(tday(8)) && t.symbol == SYMS[2])
        .unwrap();
    assert_eq!(tc.status, "filled");
    assert_eq!(tc.price, 30.5);
    assert_eq!(tc.qty, 2100);
    let pos2 = store2.positions(&pool.pool_id).unwrap();
    assert!(pos2.iter().all(|p| p.symbol != SYMS[1]), "B 应已清仓");
    assert_eq!(pos2.iter().find(|p| p.symbol == SYMS[2]).unwrap().qty, 2100);
    assert_eq!(pos2.iter().find(|p| p.symbol == SYMS[0]).unwrap().qty, 5400);
    // 每天一条执行记录
    assert_eq!(store2.runs(&pool.pool_id, 100).unwrap().len(), 6);
    let _ = std::fs::remove_file(&db);
}

#[test]
fn limit_up_blocks_buy_and_limit_down_blocks_sell() {
    let db = tmp_db("t2");
    let store = PaperStore::open(&db).unwrap();
    let pool = create_pool(&store, &cfg(tday(3))).unwrap();
    let mut md = build_md(5);
    // D4 开盘（D3 信号的执行日）：A 开盘 10.8 涨停价设 10.8 → 涨停不买；B 正常
    md.limits.insert(
        (0u32, tday(4)),
        Limit {
            up: Some(10.8),
            down: None,
        },
    );
    let rep = run_with_md(&store, &req(&pool.pool_id), &md, "合成行情", 0.0).unwrap();
    let pr = &rep.reports[0];
    assert_eq!(pr.n_orders, 2);
    assert_eq!(pr.n_filled, 1, "{}", pr.message);
    assert_eq!(pr.n_rejected, 1, "{}", pr.message);
    let tr = store.trades(&pool.pool_id, 100).unwrap();
    let ta = tr.iter().find(|t| t.symbol == SYMS[0]).unwrap();
    assert_eq!(ta.status, "rejected");
    assert!(ta.note.contains("涨停不买"), "{}", ta.note);
    assert_eq!(ta.qty, 0);
    let pos = store.positions(&pool.pool_id).unwrap();
    assert_eq!(pos.len(), 1);
    assert_eq!(pos[0].symbol, SYMS[1]);

    // 跌停不卖：把 D8 开盘 B 的开盘价 21.9 设为跌停 → 卖 B 被拒，持仓保留
    let md2 = build_md(9);
    let mut md2 = md2;
    md2.limits.insert(
        (1u32, tday(8)),
        Limit {
            up: None,
            down: Some(21.9),
        },
    );
    let rep2 = run_with_md(&store, &req(&pool.pool_id), &md2, "合成行情", 0.0).unwrap();
    let tr2 = store.trades(&pool.pool_id, 100).unwrap();
    let tb = tr2
        .iter()
        .find(|t| t.trade_date == format_date(tday(8)) && t.symbol == SYMS[1])
        .unwrap();
    assert_eq!(tb.status, "rejected");
    assert!(tb.note.contains("跌停不卖"), "{}", tb.note);
    let pos2 = store.positions(&pool.pool_id).unwrap();
    assert!(pos2.iter().any(|p| p.symbol == SYMS[1]), "跌停未卖出，B 应仍在持仓");
    assert!(rep2.reports[0].n_rejected >= 1);
    let _ = std::fs::remove_file(&db);
}

#[test]
fn stopped_and_archived_pools_do_not_run_and_archive_keeps_history() {
    let db = tmp_db("t3");
    let store = PaperStore::open(&db).unwrap();
    let pool = create_pool(&store, &cfg(tday(0))).unwrap();
    let md = build_md(2);
    run_with_md(&store, &req(&pool.pool_id), &md, "合成行情", 0.0).unwrap();
    assert_eq!(store.nav_rows(&pool.pool_id).unwrap().len(), 2);

    // 停止后不执行
    stop_pool(&store, &pool.pool_id).unwrap();
    let md2 = build_md(5);
    let rep = run_with_md(&store, &req(&pool.pool_id), &md2, "合成行情", 0.0).unwrap();
    assert_eq!(rep.reports[0].days_processed, 0);
    assert!(rep.reports[0].message.contains("已停止"), "{}", rep.reports[0].message);
    assert!(run_one(&store, &pool.pool_id).is_err());

    // 归档保留历史
    archive_pool(&store, &pool.pool_id).unwrap();
    assert_eq!(store.get_pool(&pool.pool_id).unwrap().unwrap().status, "archived");
    assert_eq!(store.nav_rows(&pool.pool_id).unwrap().len(), 2);
    assert!(store.delete_pool(&pool.pool_id).is_err(), "有账本的池禁止物理删除");
    // 恢复为停止态后可继续执行
    restore_pool(&store, &pool.pool_id).unwrap();
    start_pool(&store, &pool.pool_id).unwrap();
    let rep2 = run_with_md(&store, &req(&pool.pool_id), &md2, "合成行情", 0.0).unwrap();
    assert_eq!(rep2.reports[0].days_processed, 3, "{}", rep2.reports[0].message);

    // 重置：清空账本、回到初始资金
    reset_pool(&store, &pool.pool_id).unwrap();
    assert_eq!(store.nav_rows(&pool.pool_id).unwrap().len(), 0);
    assert_eq!(store.positions(&pool.pool_id).unwrap().len(), 0);
    let p = store.get_pool(&pool.pool_id).unwrap().unwrap();
    assert_eq!(p.cash, 120_000.0);
    assert_eq!(p.day_index, 0);
    let _ = std::fs::remove_file(&db);
}

/// 带复权事件的合成行情：tday(7) 起因子 1.0 → 1.25（除权日原始价按 1/1.25 下调，前复权价连续）。
/// 事件表恒为全量（与修复后的 `load_from_db` / `load_parquet` 口径一致），窗口只到 tday(upto)。
fn build_md_adj(upto: usize) -> MarketData {
    let mut md = build_md(upto + 1);
    for i in 0..SYMS.len() {
        let s = md.series[i].as_mut().unwrap();
        let n = s.dates.len();
        for k in 0..n {
            if s.dates[k] >= tday(7) {
                s.open[k] *= 0.8;
                s.high[k] *= 0.8;
                s.low[k] *= 0.8;
                s.close[k] *= 0.8;
                s.adj_open[k] *= 0.8;
                s.adj_close[k] *= 0.8;
            }
        }
    }
    for id in 0..SYMS.len() as u32 {
        md.adj.insert(id, vec![(base(), 1.0), (tday(7), 1.25)]);
    }
    md.fill_adj_prices();
    md
}

/// t42 回归：含复权事件时「一次跑完」与「分段续跑（第一段窗口末日在除权日之前）」必须逐日一致。
/// 旧实现以「窗口末日因子」为锚点：第一段窗口末日 tday(6) 因子 1.0、第二段窗口末日因子 1.25
/// → 同一根 bar 的复权价整体缩放 0.8 → 断点次日假跳、净值与一次跑完不一致。
#[test]
fn oneshot_equals_resumed_run_with_adj_events() {
    let c = cfg(tday(3));
    let nav = |s: &PaperStore, id: &str| -> Vec<(String, f64, f64, f64)> {
        s.nav_rows(id)
            .unwrap()
            .into_iter()
            .map(|n| (n.trade_date, n.nav, n.equity, n.cash))
            .collect()
    };
    let tr = |s: &PaperStore, id: &str| -> Vec<(String, String, String, i64, f64)> {
        s.trades(id, 10_000)
            .unwrap()
            .into_iter()
            .map(|t| (t.trade_date, t.symbol, t.side, t.qty, t.price))
            .collect()
    };

    // 一次跑完：D3..D11
    let db1 = tmp_db("adj_oneshot");
    let s1 = PaperStore::open(&db1).unwrap();
    let p1 = create_pool(&s1, &c).unwrap();
    let r1 = run_with_md(&s1, &req(&p1.pool_id), &build_md_adj(11), "合成行情", 0.0).unwrap();
    assert_eq!(r1.reports[0].days_processed, 9, "{}", r1.reports[0].message);

    // 分段续跑：先到 D6（窗口末日因子仍是 1.0，除权事件在 D7），再到 D11
    let db2 = tmp_db("adj_resume");
    let s2 = PaperStore::open(&db2).unwrap();
    let p2 = create_pool(&s2, &c).unwrap();
    let ra = run_with_md(&s2, &req(&p2.pool_id), &build_md_adj(6), "合成行情", 0.0).unwrap();
    assert_eq!(ra.reports[0].days_processed, 4, "{}", ra.reports[0].message);
    let rb = run_with_md(&s2, &req(&p2.pool_id), &build_md_adj(11), "合成行情", 0.0).unwrap();
    assert_eq!(rb.reports[0].days_processed, 5, "{}", rb.reports[0].message);

    let n1 = nav(&s1, &p1.pool_id);
    let n2 = nav(&s2, &p2.pool_id);
    assert_eq!(n1.len(), 9);
    assert_eq!(n2.len(), 9);
    for (a, b) in n1.iter().zip(&n2) {
        assert_eq!(a.0, b.0);
        assert!((a.1 - b.1).abs() < 1e-12, "{} nav {} vs {}", a.0, a.1, b.1);
        assert!((a.2 - b.2).abs() < 1e-12, "{} equity {} vs {}", a.0, a.2, b.2);
        assert!((a.3 - b.3).abs() < 1e-9, "{} cash {} vs {}", a.0, a.3, b.3);
    }
    let t1 = tr(&s1, &p1.pool_id);
    let t2 = tr(&s2, &p2.pool_id);
    assert_eq!(t1.len(), t2.len());
    assert_eq!(t1, t2);
    // 断点前后都有成交，确保测试真的跨过了除权日
    let d8 = format_date(tday(8));
    assert!(t1.iter().any(|t| t.0.as_str() < d8.as_str()), "断点前应有成交: {t1:?}");
    assert!(t1.iter().any(|t| t.0.as_str() >= d8.as_str()), "断点后应有成交: {t1:?}");
    // 除权日 D6→D7 的前复权价连续：断点次日净值变化在单日涨跌停内（合成行情最大 |涨跌| < 10%）
    let i7 = n1.iter().position(|r| r.0 == format_date(tday(7))).unwrap();
    let r = n1[i7].1 / n1[i7 - 1].1 - 1.0;
    assert!(r.abs() < 0.10, "断点次日净值跳变 {:.2}%", r * 100.0);
    let _ = std::fs::remove_file(&db1);
    let _ = std::fs::remove_file(&db2);
}

#[test]
fn regime_overlay_default_off_fallback_and_persisted_fields() {
    let db = tmp_db("t4");
    let store = PaperStore::open(&db).unwrap();

    // 参数校验：默认空字符串合法；非法 overlay 被拒绝
    assert!(cfg(tday(3)).validate().is_ok());
    let mut bad = cfg(tday(3));
    bad.regime_overlay = "hmm3_p99".into();
    assert!(bad.validate().is_err(), "非法 regime_overlay 应被 validate 拒绝");

    // 合成行情的指数只覆盖 35 天（起始晚于 2011-01-04）→ 叠加层数据不足 → 等同关闭
    let pool0 = create_pool(&store, &cfg(tday(3))).unwrap();
    let mut cz = cfg(tday(3));
    cz.name = "Regime 数据不足回退".into();
    cz.regime_overlay = OVERLAY_ZERO.into();
    assert!(cz.validate().is_ok());
    let poolz = create_pool(&store, &cz).unwrap();
    assert_eq!(
        store.get_pool(&poolz.pool_id).unwrap().unwrap().config.regime_overlay,
        OVERLAY_ZERO,
        "新建池应持久化 regime_overlay"
    );

    let md = build_md(5);
    let r0 = run_with_md(&store, &req(&pool0.pool_id), &md, "合成行情", 0.0).unwrap();
    let rz = run_with_md(&store, &req(&poolz.pool_id), &md, "合成行情", 0.0).unwrap();
    let p0 = &r0.reports[0];
    let pz = &rz.reports[0];
    assert_eq!(pz.regime_state, "off");
    assert_eq!(pz.target_exposure, 1.0);
    assert_eq!(pz.regime_p_high, 0.0);
    assert!(pz.regime_note.contains("数据不足"), "{}", pz.regime_note);
    assert_eq!(p0.regime_state, "off");
    assert_eq!(p0.target_exposure, 1.0);
    // 数据不足回退 → 与关闭池逐笔一致（委托/成交/净值/持仓）
    assert_eq!(p0.n_orders, pz.n_orders);
    assert_eq!(p0.n_filled, pz.n_filled);
    assert_eq!(p0.n_rejected, pz.n_rejected);
    assert!((p0.nav - pz.nav).abs() < 1e-12);
    assert!((p0.cash - pz.cash).abs() < 1e-9);
    let pos0 = store.positions(&pool0.pool_id).unwrap();
    let posz = store.positions(&poolz.pool_id).unwrap();
    assert_eq!(pos0.len(), posz.len());
    for (a, b) in pos0.iter().zip(posz.iter()) {
        assert_eq!(a.symbol, b.symbol);
        assert_eq!(a.qty, b.qty);
    }

    // 重开 DB：池配置与 paper_runs 的 5 个 regime 字段都还在
    drop(store);
    let store2 = PaperStore::open(&db).unwrap();
    let pz_cfg = store2.get_pool(&poolz.pool_id).unwrap().unwrap().config;
    assert_eq!(pz_cfg.regime_overlay, OVERLAY_ZERO);
    let runs = store2.runs(&poolz.pool_id, 10).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter().all(|r| r.regime_state == "off"
            && (r.target_exposure - 1.0).abs() < 1e-12
            && r.regime_p_high == 0.0
            && r.regime_asof.is_empty()
            && r.regime_note.contains("数据不足")),
        "paper_runs regime 字段落库异常: {:?}",
        runs.iter()
            .map(|r| (&r.regime_state, r.target_exposure, &r.regime_note))
            .collect::<Vec<_>>()
    );

    // 编辑池：开启半仓叠加层 → 持久化；label 含 regime
    let mut edited = pz_cfg.clone();
    edited.regime_overlay = OVERLAY_HALF.into();
    let up = update_pool_config(&store2, &poolz.pool_id, &edited).unwrap();
    assert_eq!(up.config.regime_overlay, OVERLAY_HALF);
    assert_eq!(
        store2.get_pool(&poolz.pool_id).unwrap().unwrap().config.regime_overlay,
        OVERLAY_HALF
    );
    assert!(edited.label().contains("regime=hmm3_p50_half"), "{}", edited.label());
    // 已有交易记录后，起始日期与初始资金仍锁定（回归）
    let mut lock = edited.clone();
    lock.initial_capital = 999_999.0;
    assert!(update_pool_config(&store2, &poolz.pool_id, &lock).is_err());
    let _ = std::fs::remove_file(&db);
}
