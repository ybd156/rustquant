//! 一致性测试：DuckDB 缓存路径 vs Parquet 直读路径。
//!
//! - `synthetic_store_paths_match`：用合成 Parquet 数据（不依赖本机数据，CI 也运行）
//!   逐笔比较两条路径的日线/涨跌停/市值/ST/复权/指数/择时结果，并覆盖窗口边界
//!   （跨年窗口、年文件里的邻年日期、涨跌停价全空占位行、窗口外行）。
//! - `db_matches_parquet`：需要本机存在 quant_data_v2 原始数据；CI 上没有数据时自动跳过。
//!
//! 运行：`cargo test --release -p qengine --test db_parity -- --nocapture`

use std::path::{Path, PathBuf};
use std::sync::Arc;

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

/// 逐笔比较两条路径载入的 `MarketData`（同一窗口、同一指数列表）。
fn compare_market_data(
    md_pq: &MarketData,
    md_db: &MarketData,
    start: i32,
    end: i32,
    index_codes: &[String],
    label: &str,
) {
    // 0) 防止「日期口径写错 → 窗口为空 → 测试空转通过」：窗口内必须有标的与交易日
    assert!(!md_db.symbols.is_empty(), "{label}: DB 路径窗口内 0 只标的（日期口径错？）");
    assert!(!md_pq.symbols.is_empty(), "{label}: Parquet 路径窗口内 0 只标的");
    assert!(!md_db.day_symbols.is_empty(), "{label}: DB 路径窗口内 0 个交易日");
    assert!(!md_pq.day_symbols.is_empty(), "{label}: Parquet 路径窗口内 0 个交易日");

    // 1) 标的集合一致
    let mut a: Vec<&String> = md_db.symbols.iter().collect();
    a.sort();
    let mut b: Vec<&String> = md_pq.symbols.iter().collect();
    b.sort();
    assert_eq!(a, b, "{label}: 标的集合不一致");
    assert_eq!(
        md_db.day_symbols.len(),
        md_pq.day_symbols.len(),
        "{label}: 交易日数不同"
    );
    assert_eq!(
        md_db.day_symbols.keys().collect::<Vec<_>>(),
        md_pq.day_symbols.keys().collect::<Vec<_>>(),
        "{label}: 交易日集合不同"
    );
    for d in md_db.day_symbols.keys() {
        assert!(
            *d >= start && *d <= end,
            "{label}: 交易日 {d} 越出窗口 [{start}, {end}]"
        );
    }

    // 2) 每只标的序列一致
    for sym in &md_pq.symbols {
        let id_pq = md_pq.id_of(sym).unwrap();
        let id_db = md_db.id_of(sym).unwrap();
        let s_pq = md_pq.series[id_pq as usize].as_ref().unwrap();
        let s_db = md_db.series[id_db as usize].as_ref().unwrap();
        assert_eq!(s_pq.dates, s_db.dates, "{label}: 日期序列 {sym}");
        assert_close(&s_pq.open, &s_db.open, &format!("{label}: {sym} open"));
        assert_close(&s_pq.high, &s_db.high, &format!("{label}: {sym} high"));
        assert_close(&s_pq.low, &s_db.low, &format!("{label}: {sym} low"));
        assert_close(&s_pq.close, &s_db.close, &format!("{label}: {sym} close"));
        assert_close(&s_pq.volume, &s_db.volume, &format!("{label}: {sym} volume"));
        assert_close(&s_pq.amount, &s_db.amount, &format!("{label}: {sym} amount"));
        assert_close(
            &s_pq.adj_open,
            &s_db.adj_open,
            &format!("{label}: {sym} adj_open"),
        );
        assert_close(
            &s_pq.adj_close,
            &s_db.adj_close,
            &format!("{label}: {sym} adj_close"),
        );

        // 上市日期
        assert_eq!(
            md_pq.list_dates.get(&id_pq),
            md_db.list_dates.get(&id_db),
            "{label}: 上市日期 {sym}"
        );

        // ST 区间
        let st_pq = md_pq.st.get(&id_pq);
        let st_db = md_db.st.get(&id_db);
        assert_eq!(
            st_pq.map(|v| v.len()),
            st_db.map(|v| v.len()),
            "{label}: ST 区间数 {sym}"
        );
        if let (Some(x), Some(y)) = (st_pq, st_db) {
            assert_eq!(x, y, "{label}: ST 区间 {sym}");
        }

        // 复权因子事件
        let adj_pq = md_pq.adj.get(&id_pq);
        let adj_db = md_db.adj.get(&id_db);
        assert_eq!(
            adj_pq.map(|v| v.len()),
            adj_db.map(|v| v.len()),
            "{label}: 复权事件数 {sym}"
        );
        if let (Some(x), Some(y)) = (adj_pq, adj_db) {
            for (i, (ex, ey)) in x.iter().zip(y.iter()).enumerate() {
                assert_eq!(ex.0, ey.0, "{label}: 复权日期 {sym}[{i}]");
                assert_close(&[ex.1], &[ey.1], &format!("{label}: 复权因子 {sym}[{i}]"));
            }
        }
    }

    // 3) 涨跌停：条数一致 + 双向逐笔一致（Parquet ⊂ DB 且 DB ⊂ Parquet）
    assert_eq!(
        md_pq.limits.len(),
        md_db.limits.len(),
        "{label}: 涨跌停条数不同"
    );
    for ((id, date), lim_pq) in &md_pq.limits {
        let sym = &md_pq.symbols[*id as usize];
        let id_db = md_db.id_of(sym).unwrap();
        let lim_db = md_db
            .limits
            .get(&(id_db, *date))
            .unwrap_or_else(|| panic!("{label}: DB 缺少涨跌停 {sym} {date}"));
        assert_eq!(lim_pq.up.is_some(), lim_db.up.is_some(), "{label}: 涨停 {sym} {date}");
        assert_eq!(
            lim_pq.down.is_some(),
            lim_db.down.is_some(),
            "{label}: 跌停 {sym} {date}"
        );
        if let (Some(x), Some(y)) = (lim_pq.up, lim_db.up) {
            assert_close(&[x], &[y], &format!("{label}: 涨停价 {sym} {date}"));
        }
        if let (Some(x), Some(y)) = (lim_pq.down, lim_db.down) {
            assert_close(&[x], &[y], &format!("{label}: 跌停价 {sym} {date}"));
        }
        assert!(
            *date >= start && *date <= end,
            "{label}: 涨跌停日期 {date} 越出窗口 [{start}, {end}]"
        );
    }
    for ((id_db, date), lim_db) in &md_db.limits {
        let sym = &md_db.symbols[*id_db as usize];
        let id_pq = md_pq.id_of(sym).unwrap();
        let lim_pq = md_pq
            .limits
            .get(&(id_pq, *date))
            .unwrap_or_else(|| panic!("{label}: Parquet 缺少涨跌停 {sym} {date}"));
        assert_eq!(lim_pq.up.is_some(), lim_db.up.is_some(), "{label}: 涨停 {sym} {date}");
        assert_eq!(
            lim_pq.down.is_some(),
            lim_db.down.is_some(),
            "{label}: 跌停 {sym} {date}"
        );
    }

    // 4) 总市值：条数一致 + 双向逐笔一致
    assert_eq!(md_pq.mv.len(), md_db.mv.len(), "{label}: 市值条数不同");
    for ((id, date), v_pq) in &md_pq.mv {
        let sym = &md_pq.symbols[*id as usize];
        let id_db = md_db.id_of(sym).unwrap();
        let v_db = md_db
            .mv
            .get(&(id_db, *date))
            .unwrap_or_else(|| panic!("{label}: DB 缺少市值 {sym} {date}"));
        assert_close(&[*v_pq], &[*v_db], &format!("{label}: 市值 {sym} {date}"));
        assert!(
            *date >= start && *date <= end,
            "{label}: 市值日期 {date} 越出窗口 [{start}, {end}]"
        );
    }
    for ((id_db, date), v_db) in &md_db.mv {
        let sym = &md_db.symbols[*id_db as usize];
        let id_pq = md_pq.id_of(sym).unwrap();
        let v_pq = md_pq
            .mv
            .get(&(id_pq, *date))
            .unwrap_or_else(|| panic!("{label}: Parquet 缺少市值 {sym} {date}"));
        assert_close(&[*v_pq], &[*v_db], &format!("{label}: 市值 {sym} {date}"));
    }

    // 5) 指数（Parquet 路径含 end 之后的数据，这里截断到 end 再比较）
    let idx_pq: Vec<(i32, f64)> = md_pq.index[&index_codes[0]]
        .iter()
        .copied()
        .filter(|(d, _)| *d <= end)
        .collect();
    let idx_db = &md_db.index[&index_codes[0]];
    assert_eq!(idx_pq.len(), idx_db.len(), "{label}: 指数条数不同");
    for i in 0..idx_pq.len() {
        assert_eq!(idx_pq[i].0, idx_db[i].0, "{label}: 指数日期[{i}]");
        assert_close(
            &[idx_pq[i].1],
            &[idx_db[i].1],
            &format!("{label}: 指数收盘[{i}]"),
        );
    }

    // 6) 择时判定一致（取窗口内首/中/末三个交易日）
    let days: Vec<i32> = md_db.day_symbols.keys().copied().collect();
    for d in [days[0], days[days.len() / 2], *days.last().unwrap()] {
        assert_eq!(
            md_pq.index_risk_on(&index_codes[0], d, 20),
            md_db.index_risk_on(&index_codes[0], d, 20),
            "{label}: index_risk_on {d}"
        );
    }
}

#[test]
fn db_matches_parquet() {
    let Some(store) = find_store() else {
        eprintln!("跳过 db_matches_parquet：未找到原始数据目录");
        return;
    };
    // 真实日期（days-from-civil）：旧写法 20250601 把 YYYYMMDD 当成 Date，窗口为空导致测试空转
    let windows = [
        (qcore::days_from_civil(2025, 6, 1), qcore::days_from_civil(2025, 6, 30)),
        // 跨年窗口：验证年文件里的邻年日期在两条路径上都被窗口正确截取
        (qcore::days_from_civil(2024, 12, 25), qcore::days_from_civil(2025, 1, 5)),
    ];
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
    for (start, end) in windows {
        let md_db = MarketData::load_from_db(&db, start, end, &index_codes)
            .expect("DuckDB 路径载入失败");
        let md_pq = MarketData::load_parquet(&store, start, end, &index_codes)
            .expect("Parquet 路径载入失败");
        let label = format!("真实数据 [{start}, {end}]");
        compare_market_data(&md_pq, &md_db, start, end, &index_codes, &label);
        eprintln!(
            "{label} 通过：{} 只标的，{} 个交易日，limits={} mv={} st={} adj={}",
            md_db.symbols.len(),
            md_db.day_symbols.len(),
            md_db.limits.len(),
            md_db.mv.len(),
            md_db.st.len(),
            md_db.adj.len()
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

// ---------------------------------------------------------------------------
// 合成数据回归测试（不依赖本机数据，CI 运行）
// ---------------------------------------------------------------------------

mod synthetic {
    use super::*;
    use arrow_array::{
        ArrayRef, BooleanArray, Date32Array, Float64Array, Int64Array, RecordBatch, StringArray,
    };
    use arrow_schema::{DataType, Field, Schema};
    use parquet::arrow::ArrowWriter;

    fn d(y: i32, m: u32, dd: u32) -> i32 {
        qcore::days_from_civil(y, m, dd)
    }

    fn write_parquet(path: &Path, fields: Vec<Field>, cols: Vec<ArrayRef>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), cols).unwrap();
        let file = std::fs::File::create(path).unwrap();
        let mut w = ArrowWriter::try_new(file, schema, None).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
    }

    fn s(v: &[&str]) -> ArrayRef {
        Arc::new(StringArray::from(v.iter().map(|x| x.to_string()).collect::<Vec<_>>()))
    }
    fn dates(v: &[i32]) -> ArrayRef {
        Arc::new(Date32Array::from(v.to_vec()))
    }
    fn dates_opt(v: &[Option<i32>]) -> ArrayRef {
        Arc::new(Date32Array::from(v.to_vec()))
    }
    fn f(v: &[f64]) -> ArrayRef {
        Arc::new(Float64Array::from(v.to_vec()))
    }
    fn f_opt(v: &[Option<f64>]) -> ArrayRef {
        Arc::new(Float64Array::from(v.to_vec()))
    }
    fn i64s(v: &[i64]) -> ArrayRef {
        Arc::new(Int64Array::from(v.to_vec()))
    }
    fn bools(v: &[bool]) -> ArrayRef {
        Arc::new(BooleanArray::from(v.to_vec()))
    }

    fn field(name: &str, dt: DataType, nullable: bool) -> Field {
        Field::new(name, dt, nullable)
    }

    /// 写一份迷你行情库：2 只标的、6 个交易日（2024-12-30 .. 2025-01-07），
    /// 覆盖跨年窗口、年文件里的邻年日期、涨跌停价全空占位行、窗口外行。
    fn build_store(root: &Path) {
        let a = "600000.XSHG";
        let b = "000001.XSHE";
        // d0=2024-12-30, d1=2024-12-31, d2=2025-01-02, d3=2025-01-03, d4=2025-01-06, d5=2025-01-07
        let days = [d(2024, 12, 30), d(2024, 12, 31), d(2025, 1, 2), d(2025, 1, 3), d(2025, 1, 6), d(2025, 1, 7)];

        // 日线：2024.parquet 含 d0,d1；2025.parquet 含 d2..d5
        let daily_fields = || {
            vec![
                field("ts", DataType::Int64, false),
                field("symbol", DataType::Utf8, false),
                field("open", DataType::Float64, false),
                field("high", DataType::Float64, false),
                field("low", DataType::Float64, false),
                field("close", DataType::Float64, false),
                field("volume", DataType::Float64, false),
                field("amount", DataType::Float64, false),
            ]
        };
        let closes_a = [10.0, 10.5, 11.0, 11.2, 11.5, 11.8];
        let closes_b = [20.0, 20.2, 20.5, 20.8, 21.0, 21.3];
        for (year, idxs) in [(2024, vec![0usize, 1]), (2025, vec![2, 3, 4, 5])] {
            let mut ts = Vec::new();
            let mut syms = Vec::new();
            let mut o = Vec::new();
            let mut h = Vec::new();
            let mut l = Vec::new();
            let mut c = Vec::new();
            let mut v = Vec::new();
            let mut amt = Vec::new();
            for &i in &idxs {
                for (sym, cs) in [(a, &closes_a), (b, &closes_b)] {
                    let close = cs[i];
                    let vol = 1000.0 * (i as f64 + 1.0);
                    ts.push(days[i] as i64 * 86_400_000);
                    syms.push(sym);
                    o.push(close - 0.1);
                    h.push(close + 0.2);
                    l.push(close - 0.3);
                    c.push(close);
                    v.push(vol);
                    amt.push(close * vol);
                }
            }
            write_parquet(
                &root.join(format!("stock/1d/{year}.parquet")),
                daily_fields(),
                vec![
                    i64s(&ts),
                    s(&syms),
                    f(&o),
                    f(&h),
                    f(&l),
                    f(&c),
                    f(&v),
                    f(&amt),
                ],
            );
        }

        // 涨跌停：年文件里故意放邻年日期（2024 文件含 d2、2025 文件含 d0）、
        // 全空占位行 (B,d1)、仅涨停 (B,d4)、窗口外行 (B,d5)
        let lim_fields = || {
            vec![
                field("symbol", DataType::Utf8, false),
                field("date", DataType::Date32, false),
                field("limit_up", DataType::Float64, true),
                field("limit_down", DataType::Float64, true),
            ]
        };
        write_parquet(
            &root.join("reference/price_limits/2024.parquet"),
            lim_fields(),
            vec![
                s(&[a, a, b, b]),
                dates(&[days[0], days[1], days[1], days[2]]),
                f_opt(&[Some(11.0), Some(11.55), None, Some(22.55)]),
                f_opt(&[Some(9.0), Some(9.45), None, Some(18.45)]),
            ],
        );
        write_parquet(
            &root.join("reference/price_limits/2025.parquet"),
            lim_fields(),
            vec![
                s(&[a, b, a, b, b, a]),
                dates(&[days[2], days[3], days[4], days[4], days[5], days[0]]),
                f_opt(&[Some(12.1), Some(22.88), Some(12.3), Some(23.1), Some(23.4), Some(11.0)]),
                f_opt(&[Some(9.9), Some(18.72), Some(10.0), None, Some(19.2), Some(9.0)]),
            ],
        );

        // 每日总市值：同样含邻年日期与窗口外行
        let mv_fields = || {
            vec![
                field("symbol", DataType::Utf8, false),
                field("date", DataType::Date32, false),
                field("total_mv", DataType::Float64, false),
            ]
        };
        write_parquet(
            &root.join("reference/share_capital_daily/2024.parquet"),
            mv_fields(),
            vec![
                s(&[a, a, b, b, b]),
                dates(&[days[0], days[1], days[0], days[1], days[2]]),
                f(&[100.0, 101.0, 200.0, 201.0, 202.0]),
            ],
        );
        write_parquet(
            &root.join("reference/share_capital_daily/2025.parquet"),
            mv_fields(),
            vec![
                s(&[a, b, a, b, a, a]),
                dates(&[days[2], days[3], days[4], days[4], days[5], days[0]]),
                f(&[102.0, 203.0, 104.0, 204.0, 105.0, 100.0]),
            ],
        );

        // 复权因子（.SH/.SZ 后缀，两条路径各自归一化到 .XSHG/.XSHE）
        let adj_fields = || {
            vec![
                field("symbol", DataType::Utf8, false),
                field("date", DataType::Date32, false),
                field("adj_factor", DataType::Float64, false),
            ]
        };
        write_parquet(
            &root.join("stock/adj_factor/2024.parquet"),
            adj_fields(),
            vec![
                s(&["600000.SH", "000001.SZ"]),
                dates(&[days[0], days[0]]),
                f(&[1.0, 1.0]),
            ],
        );
        write_parquet(
            &root.join("stock/adj_factor/2025.parquet"),
            adj_fields(),
            vec![
                s(&["600000.SH", "000001.SZ", "600000.SH"]),
                dates(&[days[2], days[3], days[5]]),
                f(&[2.0, 1.5, 4.0]),
            ],
        );

        // ST 区间（B 的 end 为空 → 至今 999999）
        write_parquet(
            &root.join("reference/st_history.parquet"),
            vec![
                field("symbol", DataType::Utf8, false),
                field("start_date", DataType::Date32, false),
                field("end_date", DataType::Date32, true),
            ],
            vec![
                s(&[a, b]),
                dates(&[days[0], days[2]]),
                dates_opt(&[Some(days[3]), None]),
            ],
        );

        // 证券主表
        write_parquet(
            &root.join("reference/securities_master.parquet"),
            vec![
                field("symbol", DataType::Utf8, false),
                field("list_date", DataType::Date32, true),
                field("delist_date", DataType::Date32, true),
            ],
            vec![
                s(&[a, b]),
                dates_opt(&[Some(d(2020, 1, 2)), Some(d(2010, 1, 4))]),
                dates_opt(&[None, None]),
            ],
        );

        // 交易日历
        write_parquet(
            &root.join("reference/trade_calendar.parquet"),
            vec![
                field("date", DataType::Date32, false),
                field("is_open", DataType::Boolean, false),
            ],
            vec![dates(&days), bools(&[true; 6])],
        );

        // 指数日线
        write_parquet(
            &root.join("index/1d/000300.SH.parquet"),
            vec![
                field("date", DataType::Date32, false),
                field("close", DataType::Float64, false),
            ],
            vec![dates(&days), f(&[3000.0, 3001.0, 3002.0, 3003.0, 3004.0, 3005.0])],
        );
    }

    #[test]
    fn synthetic_store_paths_match() {
        let tmp = std::env::temp_dir().join(format!(
            "rustquant-db-parity-synth-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let root = tmp.join("store");
        build_store(&root);
        let store = Store::new(&root);
        let db = qdata::db::Db::open(&tmp.join("db")).expect("分片库初始化失败");
        db.sync_datasets(
            &store,
            &["daily", "limits", "mv", "adj", "st", "master", "calendar", "index_daily"],
            |_| {},
        )
        .expect("分片库同步失败");

        let index_codes = vec!["000300.SH".to_string()];
        let d0 = d(2024, 12, 30);
        let d1 = d(2024, 12, 31);
        let d4 = d(2025, 1, 6);
        let d5 = d(2025, 1, 7);

        // 跨年窗口 [d1, d4]：应得到 A×3 + B×3 = 6 条涨跌停（占位行与窗口外行都被排除）
        let md_db = MarketData::load_from_db(&db, d1, d4, &index_codes).unwrap();
        let md_pq = MarketData::load_parquet(&store, d1, d4, &index_codes).unwrap();
        compare_market_data(&md_pq, &md_db, d1, d4, &index_codes, "合成 跨年窗口");
        assert_eq!(md_db.limits.len(), 6, "合成窗口涨跌停条数");
        assert_eq!(md_db.mv.len(), 7, "合成窗口市值条数");

        // 完整窗口 [d0, d5]：8 条唯一键有价行（占位行排除；A@d0 在两年文件各出现一次，去重为 1 条）
        let md_db_full = MarketData::load_from_db(&db, d0, d5, &index_codes).unwrap();
        let md_pq_full = MarketData::load_parquet(&store, d0, d5, &index_codes).unwrap();
        compare_market_data(&md_pq_full, &md_db_full, d0, d5, &index_codes, "合成 完整窗口");
        assert_eq!(md_db_full.limits.len(), 8, "合成完整窗口涨跌停条数");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
