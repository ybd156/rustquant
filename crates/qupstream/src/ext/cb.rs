//! 可转债估值：东财 `RPTA_WEB_KZZ_LS`（日频转股价值/溢价率）+ `RPT_BOND_CB_LIST`（当前转股价）。
//!
//! 回填 `ext_data/cb/cb_daily_panel.parquet` 的 4 个空列：
//! - `conv_value` ← `SWAPVALUE`（转股价值，元）
//! - `premium` ← `SWAPOR`（转股溢价率，百分数）
//! - `transfer_price` ← `ROUND(100 * stock_close / conv_value, 4)`（由转股价值反推的转股价）
//! - `dual_low` ← `ROUND(close + premium, 4)`
//!
//! 并刷新 `ext_data/cb/cb_list.parquet`（`TRANSFER_PRICE` ← 面板最新一日反推的转股价）。

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use super::*;

pub(crate) const CB_KZZ_COLUMNS: &[(&str, &str)] = &[
    ("date", "DATE"),
    ("code", "VARCHAR"),
    ("bond_close", "DOUBLE"),
    ("conv_value", "DOUBLE"),
    ("premium", "DOUBLE"),
    ("pure_bond_value", "DOUBLE"),
    ("pure_bond_premium", "DOUBLE"),
];

pub(crate) const CB_LIST_COLUMNS: &[(&str, &str)] = &[
    ("SECURITY_CODE", "VARCHAR"),
    ("SECUCODE", "VARCHAR"),
    ("SECURITY_NAME_ABBR", "VARCHAR"),
    ("LISTING_DATE", "DATE"),
    ("DELIST_DATE", "DATE"),
    ("CONVERT_STOCK_CODE", "VARCHAR"),
    ("TRANSFER_PRICE", "DOUBLE"),
    ("TRANSFER_VALUE", "DOUBLE"),
    ("INITIAL_TRANSFER_PRICE", "DOUBLE"),
    ("ISSUE_YEAR", "VARCHAR"),
    ("RATING", "VARCHAR"),
    ("ACTUAL_ISSUE_SCALE", "DOUBLE"),
    ("IS_REDEEM", "VARCHAR"),
    ("IS_SELLBACK", "VARCHAR"),
    ("REDEEM_TYPE", "VARCHAR"),
    ("TRADE_MARKET", "VARCHAR"),
    ("TRANSFER_START_DATE", "DATE"),
    ("EXECUTE_REASON_HS", "VARCHAR"),
    ("EXECUTE_PRICE_HS", "DOUBLE"),
    ("REDEEM_CLAUSE", "VARCHAR"),
    ("RESALE_CLAUSE", "VARCHAR"),
];

/// 刷新 `cb_list.parquet`（`RPT_BOND_CB_LIST` 全量）。返回写入行数。
pub(crate) fn fetch_cb_list(
    http: &dyn Http,
    cb_dir: &Path,
    interval: f64,
    progress: &mut dyn FnMut(&str),
) -> Result<i64, String> {
    let rows = dc_fetch_all(http, "RPT_BOND_CB_LIST", "", "PUBLIC_START_DATE", "-1", 500, interval, "cb_list", progress)?;
    let mut records: Vec<Value> = Vec::with_capacity(rows.len());
    for r in &rows {
        let mut rec = norm_row(r, CB_LIST_COLUMNS, &[]);
        if let Value::Object(m) = &mut rec {
            // 注：TRANSFER_VALUE 经实测等于 INITIAL_TRANSFER_PRICE（初始转股价，下修过的债不更新），
            // 不能当当前转股价；TRANSFER_PRICE 留给 merge 之后按面板最新一日反推值回填。
            m.insert("TRANSFER_VALUE".into(), to_float(r.get("TRANSFER_VALUE")).map(|x| json!(x)).unwrap_or(Value::Null));
            m.insert("LISTING_DATE".into(), date10_key(r, "LISTING_DATE").map(Value::String).unwrap_or(Value::Null));
            m.insert("DELIST_DATE".into(), date10_key(r, "DELIST_DATE").map(Value::String).unwrap_or(Value::Null));
            m.insert(
                "TRANSFER_START_DATE".into(),
                date10_key(r, "TRANSFER_START_DATE").map(Value::String).unwrap_or(Value::Null),
            );
        }
        records.push(rec);
    }
    let n = rows_to_parquet(&cb_dir.join("cb_list.parquet"), CB_LIST_COLUMNS, &records)?;
    let non_null = records
        .iter()
        .filter(|r| r.get("TRANSFER_VALUE").map(|v| !v.is_null()).unwrap_or(false))
        .count();
    log(progress, format!("cb_list 刷新：{n} 行（TRANSFER_VALUE 非空 {non_null}）"));
    Ok(n)
}

/// `RPTA_WEB_KZZ_LS` 按日期区间全量抓取（`date,zcode` 复合排序保证分页稳定）。
pub(crate) fn kzz_ls_fetch(
    http: &dyn Http,
    since: &str,
    until: &str,
    page_size: u32,
    interval: f64,
    label: &str,
    progress: &mut dyn FnMut(&str),
) -> Result<Vec<Value>, String> {
    let flt = format!("(date>='{since}')(date<='{until}')");
    let (rows, pages, count) = dc_page(http, "RPTA_WEB_KZZ_LS", &flt, 1, page_size, "date,zcode", "1,1", interval)?;
    let mut out = rows;
    if pages > 1 {
        for p in 2..=pages {
            let (r2, _, _) = dc_page(http, "RPTA_WEB_KZZ_LS", &flt, p, page_size, "date,zcode", "1,1", interval)?;
            out.extend(r2);
            if p % 10 == 0 || p == pages {
                log(progress, format!("  {label}: page {p}/{pages} rows={}", out.len()));
            }
        }
    }
    if count > 0 && out.len() as u64 != count {
        log(progress, format!("  {label}: 警告 抓到 {} 行 != 接口 count {count}", out.len()));
    }
    Ok(out)
}

fn cell_val(s: Option<&Option<String>>) -> Value {
    match s.and_then(|x| x.as_deref()) {
        None => Value::Null,
        Some(x) => match x.parse::<i64>() {
            Ok(n) => json!(n),
            Err(_) => Value::String(x.to_string()),
        },
    }
}

/// 把 KZZ_LS 估值回填进 `cb_daily_panel.parquet`（临时 DuckDB 文件做 UPDATE，原子替换）。
pub(crate) fn merge_cb_panel(panel: &Path, val_parquet: &Path) -> Result<Value, String> {
    let tmp_dir = panel.parent().map(|p| p.join("_tmp")).unwrap_or_else(|| PathBuf::from("_tmp"));
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let work = tmp_dir.join("_cb_merge.duckdb");
    let conn = open_work_db(&work)?;
    duck_exec(&conn, &format!("CREATE TABLE val AS SELECT DISTINCT ON (code, date) * FROM read_parquet({})", path_lit(val_parquet)))?;
    duck_exec(&conn, &format!("CREATE TABLE panel AS SELECT * FROM read_parquet({})", path_lit(panel)))?;
    let before = duck_query(&conn, "SELECT count(*), count(conv_value), count(premium), count(transfer_price), count(dual_low) FROM panel")?;
    let n_val = scalar_i64(&conn, "SELECT count(*) FROM val")?.unwrap_or(0);
    duck_exec(
        &conn,
        "UPDATE panel SET conv_value = v.conv_value, premium = v.premium \
         FROM val v WHERE panel.code = v.code AND CAST(panel.date AS DATE) = v.date",
    )?;
    let matched = scalar_i64(
        &conn,
        "SELECT count(*) FROM val v WHERE EXISTS (SELECT 1 FROM panel p WHERE p.code = v.code AND CAST(p.date AS DATE) = v.date)",
    )?
    .unwrap_or(0);
    duck_exec(
        &conn,
        "UPDATE panel SET transfer_price = ROUND(100.0 * stock_close / conv_value, 4) \
         WHERE conv_value IS NOT NULL AND conv_value > 0 AND stock_close IS NOT NULL AND stock_close > 0",
    )?;
    duck_exec(
        &conn,
        "UPDATE panel SET dual_low = ROUND(close + premium, 4) WHERE close IS NOT NULL AND premium IS NOT NULL",
    )?;
    let after = duck_query(
        &conn,
        "SELECT count(*), count(conv_value), count(premium), count(transfer_price), count(dual_low), \
         CAST(min(date) AS VARCHAR), CAST(max(date) AS VARCHAR) FROM panel",
    )?;
    let val_range = duck_query(
        &conn,
        "SELECT CAST(min(date) AS VARCHAR), CAST(max(date) AS VARCHAR) FROM panel WHERE conv_value IS NOT NULL",
    )?;
    let out_tmp = {
        let mut s = panel.as_os_str().to_os_string();
        s.push(".tmp");
        PathBuf::from(s)
    };
    duck_exec(&conn, &format!("COPY (SELECT * FROM panel) TO {} (FORMAT PARQUET)", path_lit(&out_tmp)))?;
    drop(conn);
    replace_file(&out_tmp, panel)?;
    remove_wal(&work);

    let before_row = before.first().cloned().unwrap_or_default();
    let after_row = after.first().cloned().unwrap_or_default();
    let vr = val_range.first().cloned().unwrap_or_default();
    let stats = json!({
        "panel_before": (0..5).map(|i| cell_val(before_row.get(i))).collect::<Vec<_>>(),
        "panel_after": (0..7).map(|i| cell_val(after_row.get(i))).collect::<Vec<_>>(),
        "val_rows": n_val,
        "val_matched_panel": matched,
        "conv_value_date_min": vr.first().cloned().flatten(),
        "conv_value_date_max": vr.get(1).cloned().flatten(),
    });
    Ok(stats)
}

/// 用面板最新一日反推的 transfer_price 回填 `cb_list.parquet` 的 `TRANSFER_PRICE`。返回非空行数。
pub(crate) fn update_cb_list_transfer_price(cb_dir: &Path) -> Result<i64, String> {
    let panel = cb_dir.join("cb_daily_panel.parquet");
    let cb_list = cb_dir.join("cb_list.parquet");
    let tmp_dir = cb_dir.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let work = tmp_dir.join("_cb_list_update.duckdb");
    let conn = open_work_db(&work)?;
    duck_exec(&conn, &format!("CREATE TABLE cl AS SELECT * FROM read_parquet({})", path_lit(&cb_list)))?;
    duck_exec(
        &conn,
        &format!(
            "CREATE TABLE lt AS SELECT code, arg_max(transfer_price, date) AS tp FROM read_parquet({}) WHERE transfer_price IS NOT NULL GROUP BY code",
            path_lit(&panel)
        ),
    )?;
    duck_exec(&conn, "UPDATE cl SET TRANSFER_PRICE = lt.tp FROM lt WHERE cl.SECURITY_CODE = lt.code")?;
    let n = scalar_i64(&conn, "SELECT count(*) FROM cl WHERE TRANSFER_PRICE IS NOT NULL")?.unwrap_or(0);
    let out_tmp = {
        let mut s = cb_list.as_os_str().to_os_string();
        s.push(".tmp");
        PathBuf::from(s)
    };
    duck_exec(&conn, &format!("COPY (SELECT * FROM cl) TO {} (FORMAT PARQUET)", path_lit(&out_tmp)))?;
    drop(conn);
    replace_file(&out_tmp, &cb_list)?;
    remove_wal(&work);
    Ok(n)
}

/// 可转债估值回填（对应原 `run_cb`）。
pub(crate) fn run_cb(
    http: &dyn Http,
    root: &Path,
    since: &str,
    until: &str,
    interval: f64,
    keep_jsonl: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let cb_dir = root.join("ext_data").join("cb");
    let panel = cb_dir.join("cb_daily_panel.parquet");
    if !panel.is_file() {
        return Err(format!("缺少 {}（需先有 cb_daily_panel.parquet 才能回填估值）", panel.display()));
    }
    let t0 = Instant::now();
    log(progress, "== cb：刷新 cb_list（东财 RPT_BOND_CB_LIST）");
    fetch_cb_list(http, &cb_dir, interval, progress)?;

    let since = if since.trim().is_empty() {
        let conn = duckdb::Connection::open_in_memory().map_err(db_err)?;
        let mx = scalar_str(
            &conn,
            &format!("SELECT CAST(max(date) AS VARCHAR) FROM read_parquet({}) WHERE conv_value IS NOT NULL", path_lit(&panel)),
        )?;
        match mx.filter(|s| !s.trim().is_empty()) {
            Some(s) => shift_days(&s.chars().take(10).collect::<String>(), -10).unwrap_or_else(today_str),
            None => shift_days(&today_str(), -365).unwrap_or_else(today_str),
        }
    } else {
        since.trim().to_string()
    };
    log(progress, format!("== cb：KZZ_LS 区间 {since} .. {until}"));

    let rows = kzz_ls_fetch(http, &since, until, 8000, interval, "kzz_ls", progress)?;
    let tmp_dir = cb_dir.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut val_rows: Vec<Value> = Vec::new();
    for r in &rows {
        let Some(d) = date10_key(r, "DATE") else { continue };
        let code = get_or_empty(r, "ZCODE");
        if code.is_empty() {
            continue;
        }
        let key = (code.clone(), d.clone());
        if seen.contains(&key) {
            continue;
        }
        let cv = to_float(r.get("SWAPVALUE"));
        let prem = to_float(r.get("SWAPOR"));
        if cv.is_none() && prem.is_none() {
            continue;
        }
        seen.insert(key);
        val_rows.push(json!({
            "date": d,
            "code": code,
            "bond_close": to_float(r.get("FCLOSE")),
            "conv_value": cv,
            "premium": prem,
            "pure_bond_value": to_float(r.get("PUREBONDVALUE")),
            "pure_bond_premium": to_float(r.get("PUREBONDOR")),
        }));
    }
    let n_written = val_rows.len();
    log(
        progress,
        format!("KZZ_LS 抓取完成：原始 {} 行，去重并剔除转股价值/溢价率同时为空后写入 {n_written} 行", rows.len()),
    );
    let val_parquet = tmp_dir.join("kzz_ls_vals.parquet");
    rows_to_parquet(&val_parquet, CB_KZZ_COLUMNS, &val_rows)?;
    let stats = merge_cb_panel(&panel, &val_parquet)?;
    log(progress, format!("cb 回填完成：{stats}"));
    let n_tp = update_cb_list_transfer_price(&cb_dir)?;
    log(progress, format!("cb_list TRANSFER_PRICE 回填：{n_tp} 行非空"));
    if !keep_jsonl {
        let _ = std::fs::remove_file(&val_parquet);
        let _ = std::fs::remove_dir(&tmp_dir);
    }
    log(progress, format!("cb 完成：耗时 {:.1}s", t0.elapsed().as_secs_f64()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::testutil::*;

    fn dc_url(report: &str, filt: &str, page: u32, page_size: u32, sort_cols: &str, sort_types: &str) -> String {
        let mut params: Vec<(&str, String)> = vec![
            ("reportName", report.to_string()),
            ("columns", "ALL".to_string()),
            ("pageNumber", page.to_string()),
            ("pageSize", page_size.to_string()),
            ("source", "WEB".to_string()),
            ("token", DC_TOKEN.to_string()),
        ];
        if !sort_cols.is_empty() {
            params.push(("sortColumns", sort_cols.to_string()));
            params.push(("sortTypes", sort_types.to_string()));
        }
        if !filt.is_empty() {
            params.push(("filter", filt.to_string()));
        }
        format!("{DC_URL}?{}", url_encode_params(&params))
    }

    fn make_panel(root: &Path) {
        let cb_dir = root.join("ext_data").join("cb");
        std::fs::create_dir_all(&cb_dir).unwrap();
        let conn = duckdb::Connection::open_in_memory().unwrap();
        duck_exec(
            &conn,
            &format!(
                "COPY (SELECT * FROM (VALUES \
                 (DATE '2025-12-01','113052',111.0,112.0,110.0,111.06,1000::BIGINT,'113052',20.6::DOUBLE,20.66::DOUBLE,NULL::DOUBLE,NULL::DOUBLE,NULL::DOUBLE,NULL::DOUBLE), \
                 (DATE '2025-12-02','113052',111.0,112.0,110.0,110.0,1200::BIGINT,'113052',20.4::DOUBLE,20.5::DOUBLE,NULL::DOUBLE,NULL::DOUBLE,NULL::DOUBLE,NULL::DOUBLE), \
                 (DATE '2025-12-02','127001',120.0,121.0,119.0,120.5,800::BIGINT,'000001',12.0::DOUBLE,12.1::DOUBLE,NULL::DOUBLE,NULL::DOUBLE,NULL::DOUBLE,NULL::DOUBLE) \
                 ) t(date, code, open, high, low, close, volume, conv_code, code_stock, stock_close, transfer_price, conv_value, premium, dual_low)) TO {} (FORMAT PARQUET)",
                path_lit(&cb_dir.join("cb_daily_panel.parquet"))
            ),
        )
        .unwrap();
    }

    #[test]
    fn run_cb_backfills_panel_and_cb_list() {
        let root = make_root("cb");
        make_panel(&root);
        let list_url = dc_url("RPT_BOND_CB_LIST", "", 1, 500, "PUBLIC_START_DATE", "-1");
        let list_body = r#"{"success":true,"result":{"pages":1,"count":2,"data":[
            {"SECURITY_CODE":"113052","SECUCODE":"113052.SH","SECURITY_NAME_ABBR":"兴业转债","LISTING_DATE":"2021-12-27 00:00:00","DELIST_DATE":null,"CONVERT_STOCK_CODE":"601166","TRANSFER_PRICE":null,"TRANSFER_VALUE":25.51,"INITIAL_TRANSFER_PRICE":25.51,"ISSUE_YEAR":"2021","RATING":"AAA","ACTUAL_ISSUE_SCALE":500.0,"IS_REDEEM":"否","TRADE_MARKET":"SH","TRANSFER_START_DATE":"2022-06-27 00:00:00"},
            {"SECURITY_CODE":"127001","SECUCODE":"127001.SZ","SECURITY_NAME_ABBR":"测试转债","LISTING_DATE":"2020-01-01 00:00:00","TRANSFER_VALUE":"10.5"}
        ]}}"#;
        let flt = "(date>='2025-11-20')(date<='2025-12-25')";
        let kzz_url = dc_url("RPTA_WEB_KZZ_LS", flt, 1, 8000, "date,zcode", "1,1");
        let kzz_body = r#"{"success":true,"result":{"pages":1,"count":5,"data":[
            {"DATE":"2025-12-01 00:00:00","ZCODE":"113052","FCLOSE":111.06,"SWAPVALUE":80.99,"SWAPOR":37.13168441,"PUREBONDVALUE":95.0,"PUREBONDOR":-1.0},
            {"DATE":"2025-12-01 00:00:00","ZCODE":"113052","FCLOSE":111.06,"SWAPVALUE":80.99,"SWAPOR":37.13168441},
            {"DATE":"2025-12-02 00:00:00","ZCODE":"113052","FCLOSE":110.0,"SWAPVALUE":80.4,"SWAPOR":37.82365188},
            {"DATE":"2025-12-02 00:00:00","ZCODE":"127001","FCLOSE":120.5,"SWAPVALUE":null,"SWAPOR":null},
            {"DATE":"2025-12-02 00:00:00","ZCODE":"113052","FCLOSE":110.0,"SWAPVALUE":81.0,"SWAPOR":null}
        ]}}"#;
        let http = FakeHttp::new()
            .with(&list_url, list_body)
            .with(&kzz_url, kzz_body);
        let mut lines = Vec::new();
        let mut prog = |l: &str| lines.push(l.to_string());
        run_cb(&http, &root, "2025-11-20", "2025-12-25", 0.0, false, &mut prog).unwrap();

        let panel = root.join("ext_data/cb/cb_daily_panel.parquet");
        let rows = query_file(&panel, "date, code, close, conv_value, premium, transfer_price, dual_low ORDER BY date, code");
        assert_eq!(rows.len(), 3);
        // 2025-12-01 113052
        assert_eq!(rows[0][0].as_deref(), Some("2025-12-01"));
        assert_eq!(rows[0][3].as_deref(), Some("80.99"));
        let tp: f64 = rows[0][5].as_deref().unwrap().parse().unwrap();
        assert!((tp - 25.5093).abs() < 1e-4, "transfer_price={tp}");
        let dl: f64 = rows[0][6].as_deref().unwrap().parse().unwrap();
        assert!((dl - 148.1917).abs() < 1e-4, "dual_low={dl}");
        // 2025-12-02 127001 无估值 → 仍为空
        assert_eq!(rows[2][1].as_deref(), Some("127001"));
        assert_eq!(rows[2][3], None);
        assert_eq!(rows[2][6], None);

        let cb_list = root.join("ext_data/cb/cb_list.parquet");
        let lr = query_file(&cb_list, "SECURITY_CODE, TRANSFER_PRICE, TRANSFER_VALUE, LISTING_DATE, ACTUAL_ISSUE_SCALE ORDER BY SECURITY_CODE");
        assert_eq!(lr.len(), 2);
        let tp_l: f64 = lr[0][1].as_deref().unwrap().parse().unwrap();
        assert!((tp_l - (100.0 * 20.5 / 80.4)).abs() < 1e-3, "cb_list transfer_price={tp_l}");
        assert_eq!(lr[0][3].as_deref(), Some("2021-12-27"));
        assert_eq!(lr[1][2].as_deref(), Some("10.5"));
        assert!(lines.iter().any(|l| l.contains("cb_list TRANSFER_PRICE 回填：1 行非空")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("KZZ_LS 抓取完成：原始 5 行") && l.contains("写入 2 行")), "{lines:?}");
    }

    #[test]
    fn run_cb_errors_when_panel_missing() {
        let root = make_root("cb_nopanel");
        let http = FakeHttp::new();
        let mut prog = |_: &str| {};
        let err = run_cb(&http, &root, "", "2025-12-25", 0.0, false, &mut prog).unwrap_err();
        assert!(err.contains("缺少") && err.contains("cb_daily_panel.parquet"), "{err}");
    }
}
