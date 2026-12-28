//! 前复权锚点「窗口无关」回归测试（t42）。
//!
//! 缺陷：`fill_adj_prices` 曾以本次载入窗口最后一根 bar 的因子为锚点
//! （`k = factor(date) / factor(window_last_bar)`）。窗口末端随 `end` 推进 →
//! 同一根 bar 的复权价尺度漂移 → 虚拟资金池分段续跑与一次跑完净值不一致、断点假跳。
//!
//! 修复后锚点 = 该标的**全部已载入复权事件的最新因子**（数据最新交易日），与窗口无关。

use std::collections::{BTreeMap, HashMap};

use qcore::{days_from_civil, Date};
use qengine::{MarketData, Series};

fn base() -> Date {
    days_from_civil(2024, 1, 2)
}

fn all_dates() -> Vec<Date> {
    (0..8).map(|i| base() + i as Date).collect()
}

/// 窗口只含 `all_dates()[..n]`；复权事件表恒为全量（d0: 1.0、d4: 1.25），
/// 与 `MarketData::load_from_db` / `load_parquet` 修复后的载入口径一致。
fn md_window(n: usize) -> MarketData {
    let all = all_dates();
    let win: Vec<Date> = all[..n].to_vec();
    let mut md = MarketData {
        symbols: vec!["600001.SH".to_string()],
        symbol_id: HashMap::from([("600001.SH".to_string(), 0u32)]),
        series: Vec::new(),
        day_symbols: BTreeMap::new(),
        limits: Default::default(),
        st: HashMap::new(),
        mv: Default::default(),
        list_dates: HashMap::new(),
        adj: HashMap::from([(0u32, vec![(all[0], 1.0), (all[4], 1.25)])]),
        index: HashMap::new(),
    };
    let mut s = Series::default();
    for (i, d) in win.iter().enumerate() {
        s.dates.push(*d);
        let px = 10.0 + i as f64;
        s.open.push(px);
        s.high.push(px);
        s.low.push(px);
        s.close.push(px);
        s.volume.push(1_000_000.0);
        s.amount.push(100_000_000.0);
    }
    md.series.push(Some(s));
    for d in &win {
        md.day_symbols.insert(*d, vec![0]);
    }
    md.fill_adj_prices();
    md
}

#[test]
fn adj_anchor_does_not_depend_on_window_end() {
    // 窗口截至 d3：d4 的除权事件不在窗口内，但事件表是全量载入的
    let md_short = md_window(4);
    // 窗口截至 d7：包含 d4 的除权事件
    let md_long = md_window(8);
    let a = md_short.series[0].as_ref().unwrap();
    let b = md_long.series[0].as_ref().unwrap();

    // 1) 共有的 bar（d0..d3）复权价逐项一致：锚点不随窗口末端变化
    for i in 0..4 {
        assert!(
            (a.adj_close[i] - b.adj_close[i]).abs() < 1e-12,
            "adj_close[{i}] 随窗口变了: {} vs {}",
            a.adj_close[i],
            b.adj_close[i]
        );
        assert!((a.adj_open[i] - b.adj_open[i]).abs() < 1e-12, "adj_open[{i}]");
    }

    // 2) 锚点 = 事件表最新因子 1.25（而不是窗口末日的 1.0）：d0 复权价 = 10 / 1.25 = 8
    assert!(
        (a.adj_close[0] - 8.0).abs() < 1e-12,
        "d0 adj_close = {}，应锚定最新因子 1.25",
        a.adj_close[0]
    );
    // d4 起因子 1.25 → 复权价 = 原始价（14.0）
    assert!((b.adj_close[4] - 14.0).abs() < 1e-12, "d4 adj_close = {}", b.adj_close[4]);

    // 3) factor_at 仍是阶梯函数（锚点改的只是归一化常数）
    let all = all_dates();
    assert_eq!(md_long.factor_at(0, all[3]), 1.0);
    assert_eq!(md_long.factor_at(0, all[4]), 1.25);
}

#[test]
fn no_adj_events_means_raw_prices() {
    let mut md = md_window(4);
    md.adj.clear();
    md.fill_adj_prices();
    let s = md.series[0].as_ref().unwrap();
    for i in 0..4 {
        assert!((s.adj_close[i] - s.close[i]).abs() < 1e-12);
    }
}
