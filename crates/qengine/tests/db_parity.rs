//! 一致性测试：DuckDB 缓存路径 vs Parquet 直读路径。
//!
//! 需要本机存在 quant_data_v2 原始数据；CI 上没有数据时自动跳过（不失败）。
//! 运行：`cargo test --release -p qengine --test db_parity -- --nocapture`

use std::path::PathBuf;

use qdata::Store;
use qengine::MarketData;

fn find_store() -> Option<Store> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("RUSTQUANT_DATA_ROOT") {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(PathBuf::from("../行情/quant_data_v2"));
    candidates.push(PathBuf::from("../../行情/quant_data_v2"));
    candidates.push(PathBuf::from("D:/Documents/量化学习/行情/quant_data_v2"));
    for c in candidates {
        if c.join("stock/1d").is_dir() {
            return Some(Store::new(c));
        }
    }
    None
}

fn assert_close(a: &[f64], b: &[f64], what: &str) {
    assert_eq!(a.len(), b.len(), "{what} 长度不同");
    for i in 0..a.len() {
        let (x, y) = (a[i], b[i]);
        if x.is_nan() && y.is_nan() {
            continue;
        }
        assert!(
            (x - y).abs() <= 1e-9 * x.abs().max(1.0),
            "{what}[{i}] 不一致: {x} vs {y}"
        );
    }
}

#[test]
fn db_matches_parquet() {
    let Some(store) = find_store() else {
        eprintln!("跳过 db_matches_parquet：未找到原始数据目录");
        return;
    };
    let start = 20250601;
    let end = 20250630;
    let index_codes = vec!["000300.SH".to_string()];

    let tmp = std::env::temp_dir().join(format!("rustquant-db-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let db = qdata::db::Db::open(&tmp).expect("分片库初始化失败");
    db.sync_datasets(
        &store,
        &["daily", "limits", "mv", "adj", "st", "master", "calendar", "index_daily"],
        |_| {},
    )
    .expect("分片库同步失败");
    let md_db = MarketData::load_from_db(&db, start, end, &index_codes)
        .expect("DuckDB 路径载入失败");
    let md_pq = MarketData::load_parquet(&store, start, end, &index_codes)
        .expect("Parquet 路径载入失败");

    // 1) 标的集合一致
    let mut a: Vec<&String> = md_db.symbols.iter().collect();
    a.sort();
    let mut b: Vec<&String> = md_pq.symbols.iter().collect();
    b.sort();
    assert_eq!(a, b, "标的集合不一致");
    assert_eq!(md_db.day_symbols.len(), md_pq.day_symbols.len(), "交易日数不同");

    // 2) 每只标的序列一致
    for sym in &md_pq.symbols {
        let id_pq = md_pq.id_of(sym).unwrap();
        let id_db = md_db.id_of(sym).unwrap();
        let s_pq = md_pq.series[id_pq as usize].as_ref().unwrap();
        let s_db = md_db.series[id_db as usize].as_ref().unwrap();
        assert_eq!(s_pq.dates, s_db.dates, "日期序列 {sym}");
        assert_close(&s_pq.open, &s_db.open, &format!("{sym} open"));
        assert_close(&s_pq.high, &s_db.high, &format!("{sym} high"));
        assert_close(&s_pq.low, &s_db.low, &format!("{sym} low"));
        assert_close(&s_pq.close, &s_db.close, &format!("{sym} close"));
        assert_close(&s_pq.volume, &s_db.volume, &format!("{sym} volume"));
        assert_close(&s_pq.amount, &s_db.amount, &format!("{sym} amount"));
        assert_close(&s_pq.adj_open, &s_db.adj_open, &format!("{sym} adj_open"));
        assert_close(&s_pq.adj_close, &s_db.adj_close, &format!("{sym} adj_close"));

        // 上市日期
        assert_eq!(
            md_pq.list_dates.get(&id_pq),
            md_db.list_dates.get(&id_db),
            "上市日期 {sym}"
        );

        // ST 区间
        let st_pq = md_pq.st.get(&id_pq);
        let st_db = md_db.st.get(&id_db);
        assert_eq!(st_pq.map(|v| v.len()), st_db.map(|v| v.len()), "ST 区间数 {sym}");
        if let (Some(x), Some(y)) = (st_pq, st_db) {
            assert_eq!(x, y, "ST 区间 {sym}");
        }

        // 复权因子事件
        let adj_pq = md_pq.adj.get(&id_pq);
        let adj_db = md_db.adj.get(&id_db);
        assert_eq!(adj_pq.map(|v| v.len()), adj_db.map(|v| v.len()), "复权事件数 {sym}");
        if let (Some(x), Some(y)) = (adj_pq, adj_db) {
            assert_eq!(x.len(), y.len(), "复权事件 {sym}");
            for (i, (ex, ey)) in x.iter().zip(y.iter()).enumerate() {
                assert_eq!(ex.0, ey.0, "复权日期 {sym}[{i}]");
                assert_close(&[ex.1], &[ey.1], &format!("复权因子 {sym}[{i}]"));
            }
        }
    }

    // 3) 涨跌停
    assert_eq!(md_pq.limits.len(), md_db.limits.len(), "涨跌停条数不同");
    for ((id, date), lim_pq) in &md_pq.limits {
        let sym = &md_pq.symbols[*id as usize];
        let id_db = md_db.id_of(sym).unwrap();
        let lim_db = md_db
            .limits
            .get(&(id_db, *date))
            .unwrap_or_else(|| panic!("DB 缺少涨跌停 {sym} {date}"));
        assert_eq!(lim_pq.up.is_some(), lim_db.up.is_some(), "涨停 {sym} {date}");
        assert_eq!(lim_pq.down.is_some(), lim_db.down.is_some(), "跌停 {sym} {date}");
        if let (Some(x), Some(y)) = (lim_pq.up, lim_db.up) {
            assert_close(&[x], &[y], &format!("涨停价 {sym} {date}"));
        }
        if let (Some(x), Some(y)) = (lim_pq.down, lim_db.down) {
            assert_close(&[x], &[y], &format!("跌停价 {sym} {date}"));
        }
    }

    // 4) 总市值
    assert_eq!(md_pq.mv.len(), md_db.mv.len(), "市值条数不同");
    for ((id, date), v_pq) in &md_pq.mv {
        let sym = &md_pq.symbols[*id as usize];
        let id_db = md_db.id_of(sym).unwrap();
        let v_db = md_db
            .mv
            .get(&(id_db, *date))
            .unwrap_or_else(|| panic!("DB 缺少市值 {sym} {date}"));
        assert_close(&[*v_pq], &[*v_db], &format!("市值 {sym} {date}"));
    }

    // 5) 指数（Parquet 路径含 end 之后的数据，这里截断到 end 再比较）
    let idx_pq: Vec<(i32, f64)> = md_pq.index[&index_codes[0]]
        .iter()
        .copied()
        .filter(|(d, _)| *d <= end)
        .collect();
    let idx_db = &md_db.index[&index_codes[0]];
    assert_eq!(idx_pq.len(), idx_db.len(), "指数条数不同");
    for i in 0..idx_pq.len() {
        assert_eq!(idx_pq[i].0, idx_db[i].0, "指数日期[{i}]");
        assert_close(&[idx_pq[i].1], &[idx_db[i].1], &format!("指数收盘[{i}]"));
    }

    // 6) 择时判定一致
    for d in [20250603, 20250610, 20250620, 20250630] {
        assert_eq!(
            md_pq.index_risk_on(&index_codes[0], d, 20),
            md_db.index_risk_on(&index_codes[0], d, 20),
            "index_risk_on {d}"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
    eprintln!(
        "db_matches_parquet 通过：{} 只标的，{} 个交易日",
        md_db.symbols.len(),
        md_db.day_symbols.len()
    );
}
