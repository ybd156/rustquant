//! 每日自动流程（t27）的合成行情测试：幂等、重启持久化、自动开关、三策略候选名单。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use qcore::{format_date, parse_date, Date};
use qengine::walkforward::Candidate;
use qengine::MarketData;
use qpaper::ext::{CapDay, ExtData, FinRec};
use qpaper::screen::CbBar;
use qpaper::daily::{daily_tick_with_md, screen_with_md};
use qpaper::*;

const HIST: usize = 30;
const SYMS: [&str; 4] = ["600001.XSHG", "600002.XSHG", "600003.XSHG", "600004.XSHG"];
const BENCH: &str = "000300.SH";

fn base() -> Date {
    parse_date("2023-11-01").unwrap()
}

fn tday(i: usize) -> Date {
    base() + (HIST + i) as i32
}

fn closes(sym_idx: usize) -> Vec<f64> {
    let trading: [f64; 12] = match sym_idx {
        0 => [10.0, 10.2, 10.5, 10.8, 11.0, 11.3, 11.6, 12.4, 12.8, 13.1, 13.4, 13.7],
        1 => [20.0, 20.2, 20.5, 20.8, 21.0, 21.3, 21.6, 21.9, 22.2, 22.5, 22.8, 23.1],
        2 => [30.0, 29.8, 29.5, 29.2, 29.0, 28.7, 28.4, 30.5, 31.5, 32.5, 33.5, 34.5],
        _ => [40.0; 12],
    };
    let mut v = vec![trading[0]; HIST];
    v.extend_from_slice(&trading);
    v
}

fn build_md(n: usize) -> MarketData {
    let total = HIST + n;
    let dates: Vec<Date> = (0..total).map(|i| base() + i as i32).collect();
    let mut md = MarketData {
        symbols: SYMS.iter().map(|s| s.to_string()).collect(),
        symbol_id: SYMS.iter().enumerate().map(|(i, s)| (s.to_string(), i as u32)).collect(),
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
            let c = cl[k.min(11)];
            let o = if k == 0 { c } else { cl[(k - 1).min(11)] };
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
    let bench: Vec<(Date, f64)> = dates.iter().enumerate().map(|(i, d)| (*d, 3000.0 + i as f64)).collect();
    md.index.insert(BENCH.to_string(), bench);
    md
}

fn cfg(start: Date) -> PoolConfig {
    PoolConfig {
        name: "自动测试池".into(),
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
    let p = std::env::temp_dir().join(format!("qpaper_daily_{}_{}.duckdb", tag, std::process::id()));
    for suffix in ["", ".wal"] {
        let _ = std::fs::remove_file(format!("{}{}", p.display(), suffix));
    }
    p
}

fn count(store: &PaperStore, table: &str) -> i64 {
    store
        .with_conn(|conn| {
            let n: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
            Ok(n)
        })
        .unwrap()
}

#[test]
fn daily_tick_runs_once_per_trading_day_and_persists_across_restart() {
    let db = tmp_db("idem");
    let store = PaperStore::open(&db).unwrap();
    let pool = create_pool(&store, &cfg(tday(3))).unwrap();
    let md = build_md(5); // D0..D4，起始日 D3

    // 第一次：执行池 + 写候选名单 + 写运行记录
    let r1 = daily_tick_with_md(&store, "startup", tday(4), &md, None, None).unwrap();
    assert_eq!(r1.status, "ok", "{}", r1.message);
    assert_eq!(r1.pools_run, 1);
    let b = r1.batch.as_ref().expect("应执行池");
    assert_eq!(b.reports[0].n_orders, 2, "{}", b.reports[0].message);
    assert_eq!(b.reports[0].n_filled, 2, "{}", b.reports[0].message);
    assert!(r1.n_candidates > 0, "应生成候选名单: {}", r1.message);
    // 池级候选（来自本次执行生成的预测名单 paper_signals）
    let p_now = store.get_pool(&pool.pool_id).unwrap().unwrap();
    let sig_date = p_now.last_signal_date.clone();
    assert!(!sig_date.is_empty(), "本次执行应产生预测名单");
    let cands = store.candidates(&sig_date, Some("momentum")).unwrap();
    assert!(!cands.is_empty(), "应写入池级候选（signal_date={sig_date}）");
    assert!(cands.iter().all(|c| c.pool_id == pool.pool_id));
    let orders_1 = count(&store, "paper_orders");
    let trades_1 = count(&store, "paper_trades");
    let nav_1 = count(&store, "paper_nav");
    let cands_1 = count(&store, "paper_candidates");
    let runs_1 = count(&store, "paper_auto_runs");
    assert_eq!(orders_1, 2);
    assert_eq!(trades_1, 2);
    assert_eq!(runs_1, 1);

    // 第二次（同一交易日、同一数据）：幂等 noop，不重复下单 / 不重复写候选 / 不重复写净值
    let r2 = daily_tick_with_md(&store, "startup", tday(4), &md, None, None).unwrap();
    assert_eq!(r2.status, "noop", "{}", r2.message);
    assert_eq!(r2.pools_run, 0);
    assert!(r2.batch.is_none());
    assert_eq!(count(&store, "paper_orders"), orders_1, "不得重复下单");
    assert_eq!(count(&store, "paper_trades"), trades_1);
    assert_eq!(count(&store, "paper_nav"), nav_1);
    assert_eq!(count(&store, "paper_candidates"), cands_1, "候选名单不得重复写入");
    assert_eq!(count(&store, "paper_auto_runs"), 2, "运行记录只追加");
    let runs = store.auto_runs(10).unwrap();
    assert_eq!(runs[0].status, "noop");
    assert_eq!(runs[1].status, "ok");

    // 模拟重启应用：重开数据库后账本 / 状态仍在
    drop(store);
    let store = PaperStore::open(&db).unwrap();
    let p = store.get_pool(&pool.pool_id).unwrap().unwrap();
    assert_eq!(p.last_date, format_date(tday(4)));
    assert_eq!(count(&store, "paper_orders"), orders_1);
    assert_eq!(count(&store, "paper_candidates"), cands_1);
    let st = store.auto_state().unwrap();
    assert!(st.enabled, "自动模式默认开启");
    assert_eq!(st.last_data_date, format_date(tday(4)));
    assert_eq!(st.last_status, "noop");
    let status = daily_status(&store, None).unwrap();
    assert_eq!(status.runs.len(), 2);
    assert_eq!(status.candidate_date, sig_date, "候选名单日期=最近一次信号日");

    // 新交易日数据到位（D5）：自动推进一天，再跑一次又幂等
    let md2 = build_md(6);
    let r3 = daily_tick_with_md(&store, "data_sync", tday(5), &md2, None, None).unwrap();
    assert_eq!(r3.status, "ok", "{}", r3.message);
    assert_eq!(r3.pools_run, 1);
    let b3 = r3.batch.as_ref().unwrap();
    assert_eq!(b3.reports[0].days_processed, 1, "{}", b3.reports[0].message);
    let cands_new = store.candidates(&format_date(tday(5)), None).unwrap();
    assert!(!cands_new.is_empty(), "新交易日应有候选名单");
    assert_eq!(count(&store, "paper_auto_runs"), 3);
    let orders_3 = count(&store, "paper_orders");
    let r4 = daily_tick_with_md(&store, "data_sync", tday(5), &md2, None, None).unwrap();
    assert_eq!(r4.status, "noop");
    assert_eq!(count(&store, "paper_orders"), orders_3);
    let _ = std::fs::remove_file(&db);
}

#[test]
fn auto_switch_off_blocks_execution_and_persists() {
    let db = tmp_db("switch");
    let store = PaperStore::open(&db).unwrap();
    let pool = create_pool(&store, &cfg(tday(3))).unwrap();
    let md = build_md(5);

    assert!(auto_enabled(&store).unwrap(), "默认开启");
    set_auto_enabled(&store, false).unwrap();
    // 关闭时 daily_auto_check 直接返回 disabled（不读行情、不交易）
    let r = daily_auto_check(&store, None, "startup").unwrap();
    assert_eq!(r.status, "disabled");
    assert_eq!(count(&store, "paper_orders"), 0);
    assert_eq!(count(&store, "paper_auto_runs"), 0);
    assert_eq!(store.get_pool(&pool.pool_id).unwrap().unwrap().last_date, "");

    // 重开后开关保持关闭
    drop(store);
    let store = PaperStore::open(&db).unwrap();
    assert!(!auto_enabled(&store).unwrap());
    set_auto_enabled(&store, true).unwrap();
    let r2 = daily_tick_with_md(&store, "manual", tday(4), &md, None, None).unwrap();
    assert_eq!(r2.status, "ok", "{}", r2.message);
    assert!(count(&store, "paper_orders") > 0);
    let _ = std::fs::remove_file(&db);
}

#[test]
fn screen_with_md_generates_wf_b_all5_and_cb_low_candidates() {
    let md = build_md(5);
    let latest = tday(4);

    // 扩展数据：财务（Q4 报告，eps 直接作 TTM）、市值/换手、筹码成本
    let mut ext = ExtData::default();
    for (i, sym) in SYMS.iter().enumerate() {
        let code6 = &sym[..6];
        ext.fin.insert(
            code6.to_string(),
            vec![FinRec {
                report_date: parse_date("2022-12-31").unwrap(),
                notice_date: tday(0),
                eps: 1.0 + i as f64 * 0.5,
                bps: 10.0 + i as f64,
                netprofit: 1.0e9 * (i as f64 + 1.0),
            }],
        );
        let mut cap = Vec::new();
        for k in 0..(HIST + 5) {
            cap.push((
                base() + k as i32,
                CapDay {
                    total_mv: 5.0e9 * (i as f64 + 1.0),
                    turnover: 2.0 + i as f64,
                },
            ));
        }
        ext.cap.insert(sym.to_string(), cap);
        let mut chip = Vec::new();
        for k in 0..(HIST + 5) {
            chip.push((base() + k as i32, closes(i)[k.min(11)] * 1.1));
        }
        ext.chip.insert(sym.to_string(), chip);
    }

    // 可转债日线面板：3 只，最新日收盘价 100 / 95 / 90
    let cb_bars: Vec<CbBar> = vec![
        CbBar { date: latest, code: *b"113001", open: 100.0, close: 100.0, volume: 1000.0 },
        CbBar { date: latest, code: *b"113002", open: 95.0, close: 95.0, volume: 1000.0 },
        CbBar { date: latest, code: *b"123001", open: 90.0, close: 90.0, volume: 1000.0 },
        // 停牌（无成交）不入选
        CbBar { date: latest, code: *b"123002", open: 80.0, close: 80.0, volume: 0.0 },
    ];
    let cb_md = qpaper::screen::cb_market_from_bars(&cb_bars, md.index.clone());
    let wf = Candidate { strategy: "b_all5".into(), lookback: 3, top: 2, rebalance: 2 };

    let rows = screen_with_md(&md, Some(&cb_md), Some(&ext), latest, Some(&wf)).unwrap();
    let td = format_date(latest);

    let wf_rows: Vec<_> = rows.iter().filter(|r| r.strategy == "wf_current").collect();
    assert_eq!(wf_rows.len(), 2, "wf_current top=2");
    assert!(wf_rows.iter().all(|r| r.trade_date == td && r.pool_id.is_empty()));

    let b_rows: Vec<_> = rows.iter().filter(|r| r.strategy == "b_all5").collect();
    // B_all5 口径 top=50，合成行情只有 4 只标的 → 全部入选（4 行），按综合分降序
    assert_eq!(b_rows.len(), 4, "b_all5 应产出全部 4 只");
    assert_eq!(b_rows[0].rank, 1);
    for w in b_rows.windows(2) {
        assert!(w[0].score >= w[1].score, "按综合分降序: {:?}", b_rows.iter().map(|r| (r.rank, r.score)).collect::<Vec<_>>());
    }

    let cb_rows: Vec<_> = rows.iter().filter(|r| r.strategy == "cb_low").collect();
    assert_eq!(cb_rows.len(), 3, "停牌债不入选: {:?}", cb_rows.iter().map(|r| &r.symbol).collect::<Vec<_>>());
    assert_eq!(cb_rows[0].symbol, "123001.XSHE", "低价优先");
    assert_eq!(cb_rows[1].symbol, "113002.XSHG");
    assert_eq!(cb_rows[2].symbol, "113001.XSHG");
    assert!(cb_rows[0].score >= cb_rows[2].score, "score = -close，低价得分更高");

    // 无扩展数据时 b_all5 不产生候选（不报错）
    let rows2 = screen_with_md(&md, None, None, latest, Some(&wf)).unwrap();
    assert!(rows2.iter().all(|r| r.strategy != "b_all5"));
    assert!(rows2.iter().all(|r| r.strategy != "cb_low"));
}

#[test]
fn candidates_insert_is_append_only_and_idempotent() {
    let db = tmp_db("cand");
    let store = PaperStore::open(&db).unwrap();
    let row = CandidateRow {
        trade_date: "2024-01-02".into(),
        strategy: "b_all5".into(),
        symbol: "600001.SH".into(),
        rank: 1,
        score: 1.5,
        pool_id: String::new(),
        created_at: "2024-01-02 15:30:00".into(),
    };
    assert_eq!(store.insert_candidates(&[row.clone()]).unwrap(), 1);
    assert_eq!(store.insert_candidates(&[row.clone()]).unwrap(), 0, "重复写入应忽略");
    // 不改写历史：同键不同分数不覆盖
    let mut changed = row.clone();
    changed.score = 9.9;
    store.insert_candidates(&[changed]).unwrap();
    let got = store.candidates("2024-01-02", Some("b_all5")).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].score, 1.5);
    let (d, all) = store.latest_candidates().unwrap();
    assert_eq!(d, "2024-01-02");
    assert_eq!(all.len(), 1);
    let _ = std::fs::remove_file(&db);
}
