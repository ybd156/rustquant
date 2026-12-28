//! 龙虎榜：东财 4 张表（按年落 `ext_data/lhb/lhb_{detail,org,seat}_YYYY.parquet`）。
//!
//! 只落白名单字段：接口返回的 `D1..D30_CLOSE_ADJCHRATE` / `RISE_PROBABILITY_3DAY` / `TOTAL_*_3DAY`
//! 等未来函数字段一律丢弃（[`validate_lhb_columns`] 硬断言）。

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};

use super::*;

pub(crate) const LHB_DETAIL_COLUMNS: &[(&str, &str)] = &[
    ("TRADE_DATE", "DATE"),
    ("SECURITY_CODE", "VARCHAR"),
    ("SECUCODE", "VARCHAR"),
    ("SECURITY_NAME_ABBR", "VARCHAR"),
    ("CLOSE_PRICE", "DOUBLE"),
    ("CHANGE_RATE", "DOUBLE"),
    ("TURNOVERRATE", "DOUBLE"),
    ("BILLBOARD_BUY_AMT", "DOUBLE"),
    ("BILLBOARD_SELL_AMT", "DOUBLE"),
    ("BILLBOARD_NET_AMT", "DOUBLE"),
    ("BILLBOARD_DEAL_AMT", "DOUBLE"),
    ("ACCUM_AMOUNT", "DOUBLE"),
    ("DEAL_AMOUNT_RATIO", "DOUBLE"),
    ("DEAL_NET_RATIO", "DOUBLE"),
    ("EXPLANATION", "VARCHAR"),
    ("CHANGE_TYPE", "VARCHAR"),
    ("TRADE_ID", "BIGINT"),
    ("BUY_SEAT", "BIGINT"),
    ("SELL_SEAT", "BIGINT"),
    ("BUY_RATIO", "DOUBLE"),
    ("SELL_RATIO", "DOUBLE"),
    ("MARKET", "VARCHAR"),
    ("FREE_MARKET_CAP", "DOUBLE"),
    ("SUM_BUY_AMT", "DOUBLE"),
    ("SUM_SELL_AMT", "DOUBLE"),
    ("NET_BS_AMT", "DOUBLE"),
];

pub(crate) const LHB_ORG_COLUMNS: &[(&str, &str)] = &[
    ("TRADE_DATE", "DATE"),
    ("SECURITY_CODE", "VARCHAR"),
    ("SECUCODE", "VARCHAR"),
    ("SECURITY_NAME_ABBR", "VARCHAR"),
    ("CLOSE_PRICE", "DOUBLE"),
    ("CHANGE_RATE", "DOUBLE"),
    ("BUY_AMT", "DOUBLE"),
    ("SELL_AMT", "DOUBLE"),
    ("NET_BUY_AMT", "DOUBLE"),
    ("BUY_TIMES", "BIGINT"),
    ("SELL_TIMES", "BIGINT"),
    ("BUY_COUNT", "BIGINT"),
    ("SELL_COUNT", "BIGINT"),
    ("RATIO", "DOUBLE"),
    ("ACCUM_AMOUNT", "DOUBLE"),
    ("TURNOVERRATE", "DOUBLE"),
    ("FREECAP", "DOUBLE"),
    ("EXPLANATION", "VARCHAR"),
    ("MARKET", "VARCHAR"),
];

pub(crate) const LHB_SEAT_COLUMNS: &[(&str, &str)] = &[
    ("TRADE_DATE", "DATE"),
    ("SECURITY_CODE", "VARCHAR"),
    ("SECUCODE", "VARCHAR"),
    ("direction", "VARCHAR"),
    ("OPERATEDEPT_CODE", "VARCHAR"),
    ("OPERATEDEPT_NAME", "VARCHAR"),
    ("EXPLANATION", "VARCHAR"),
    ("CHANGE_RATE", "DOUBLE"),
    ("CLOSE_PRICE", "DOUBLE"),
    ("ACCUM_AMOUNT", "DOUBLE"),
    ("ACCUM_VOLUME", "DOUBLE"),
    ("BUY", "DOUBLE"),
    ("SELL", "DOUBLE"),
    ("NET", "DOUBLE"),
    ("CHANGE_TYPE", "VARCHAR"),
    ("TRADE_ID", "BIGINT"),
];

pub(crate) const LHB_FORBIDDEN: [&str; 3] = ["ADJCHRATE", "RISE_PROBABILITY", "3DAY"];
pub(crate) const LHB_DETAIL_KEY: [&str; 1] = ["TRADE_ID"];
pub(crate) const LHB_ORG_KEY: [&str; 3] = ["TRADE_DATE", "SECURITY_CODE", "EXPLANATION"];
pub(crate) const LHB_SEAT_KEY: [&str; 8] = [
    "TRADE_DATE",
    "SECURITY_CODE",
    "direction",
    "OPERATEDEPT_CODE",
    "EXPLANATION",
    "CHANGE_TYPE",
    "BUY",
    "SELL",
];

/// 未来函数字段硬断言：白名单列名不得包含 `ADJCHRATE` / `RISE_PROBABILITY` / `3DAY`。
pub(crate) fn validate_lhb_columns() -> Result<(), String> {
    for (name, cols) in [
        ("LHB_DETAIL_COLUMNS", LHB_DETAIL_COLUMNS),
        ("LHB_ORG_COLUMNS", LHB_ORG_COLUMNS),
        ("LHB_SEAT_COLUMNS", LHB_SEAT_COLUMNS),
    ] {
        for (c, _) in cols {
            let up = c.to_ascii_uppercase();
            if LHB_FORBIDDEN.iter().any(|t| up.contains(t)) {
                return Err(format!("{name} 白名单包含未来函数字段: {c}（禁止落库）"));
            }
        }
    }
    Ok(())
}

fn count_parquet(path: &Path) -> Result<i64, String> {
    let conn = duckdb::Connection::open_in_memory().map_err(db_err)?;
    Ok(scalar_i64(&conn, &format!("SELECT COUNT(*) FROM read_parquet({})", path_lit(path)))?.unwrap_or(0))
}

/// 把新抓分片按 `key` 去重合并进目标（同 key 新抓优先），原子替换并返回总行数。
pub(crate) fn merge_shard(
    new_parquet: &Path,
    target: &Path,
    columns: &[(&str, &str)],
    key: &[&str],
) -> Result<i64, String> {
    let cols_sql = columns.iter().map(|(c, _)| quote_ident(c)).collect::<Vec<_>>().join(", ");
    let key_sql = key.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ");
    let tmp_out = {
        let mut s = target.as_os_str().to_os_string();
        s.push(".tmp");
        PathBuf::from(s)
    };
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let tmp_dir = parent.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let stem = target.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let work = tmp_dir.join(format!("_merge_{stem}.duckdb"));
    let conn = open_work_db(&work)?;
    let news = format!("read_parquet({})", path_lit(new_parquet));
    if target.is_file() {
        duck_exec(&conn, &format!("CREATE TABLE n AS SELECT {cols_sql} FROM {news}"))?;
        duck_exec(&conn, &format!("CREATE TABLE o AS SELECT {cols_sql} FROM read_parquet({})", path_lit(target)))?;
        let sel = format!(
            "SELECT {cols_sql} FROM (SELECT {cols_sql}, row_number() OVER (PARTITION BY {key_sql} ORDER BY __pri) AS __rn FROM (SELECT {cols_sql}, 0 AS __pri FROM n UNION ALL SELECT {cols_sql}, 1 AS __pri FROM o)) WHERE __rn = 1 ORDER BY TRADE_DATE, SECURITY_CODE"
        );
        duck_exec(&conn, &format!("COPY ({sel}) TO {} (FORMAT PARQUET)", path_lit(&tmp_out)))?;
    } else {
        duck_exec(
            &conn,
            &format!("COPY (SELECT {cols_sql} FROM {news} ORDER BY TRADE_DATE, SECURITY_CODE) TO {} (FORMAT PARQUET)", path_lit(&tmp_out)),
        )?;
    }
    drop(conn);
    replace_file(&tmp_out, target)?;
    remove_wal(&work);
    count_parquet(target)
}

/// lhb 默认起始日：已有明细最大 `TRADE_DATE` 前推 3 天；无数据则回退 365 天。
pub(crate) fn lhb_auto_since(root: &Path) -> Result<String, String> {
    let lhb_dir = root.join("ext_data").join("lhb");
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&lhb_dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with("lhb_detail_") && n.ends_with(".parquet")
                    })
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    let fallback = shift_days(&today_str(), -365).unwrap_or_else(today_str);
    if files.is_empty() {
        return Ok(fallback);
    }
    let arr = files.iter().map(|f| path_lit(f)).collect::<Vec<_>>().join(", ");
    let conn = duckdb::Connection::open_in_memory().map_err(db_err)?;
    let mx = scalar_str(&conn, &format!("SELECT CAST(max(TRADE_DATE) AS VARCHAR) FROM read_parquet([{arr}])"))?;
    match mx.filter(|s| !s.trim().is_empty()) {
        Some(s) => Ok(shift_days(&s.chars().take(10).collect::<String>(), -3).unwrap_or(fallback)),
        None => Ok(fallback),
    }
}

/// 抓单个年份的龙虎榜表并合并进目标分片。
#[allow(clippy::too_many_arguments)]
pub(crate) fn lhb_fetch_year(
    http: &dyn Http,
    out_dir: &Path,
    tmp_dir: &Path,
    kind: &str,
    report: &str,
    columns: &[(&str, &str)],
    sort_cols: &str,
    sort_types: &str,
    key: &[&str],
    y: i32,
    since: &str,
    until: &str,
    interval: f64,
    extra: &[(&str, Value)],
    progress: &mut dyn FnMut(&str),
) -> Result<i64, String> {
    let y_lo = format!("{y}-01-01");
    let y_hi = format!("{y}-12-31");
    let y_from = std::cmp::max(since, y_lo.as_str()).to_string();
    let y_to = std::cmp::min(until, y_hi.as_str()).to_string();
    if y_from > y_to {
        return Ok(0);
    }
    let flt = format!("(TRADE_DATE>='{y_from}')(TRADE_DATE<='{y_to}')");
    let label = format!("{kind}/{y}");
    let raw = dc_fetch_all(http, report, &flt, sort_cols, sort_types, 500, interval, &label, progress)?;
    let mut recs: Vec<Value> = Vec::with_capacity(raw.len());
    for r in &raw {
        let rec = norm_row(r, columns, extra);
        if rec.get("TRADE_DATE").map(|v| v.is_null()).unwrap_or(true) {
            continue;
        }
        recs.push(rec);
    }
    let n = recs.len();
    let target = out_dir.join(format!("{kind}_{y}.parquet"));
    if recs.is_empty() {
        let total = if target.is_file() { count_parquet(&target)? } else { 0 };
        log(progress, format!("  {kind} {y}: 抓取 0 行 → {} 共 {total} 行", target.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()));
        return Ok(total);
    }
    let new_pq = tmp_dir.join(format!("{kind}_{y}.new.parquet"));
    rows_to_parquet(&new_pq, columns, &recs)?;
    let total = merge_shard(&new_pq, &target, columns, key)?;
    log(
        progress,
        format!(
            "  {kind} {y}: 抓取 {n} 行 → {} 共 {total} 行",
            target.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
        ),
    );
    Ok(total)
}

/// 龙虎榜采集（对应原 `run_lhb`）。
pub(crate) fn run_lhb(
    http: &dyn Http,
    root: &Path,
    since: &str,
    until: &str,
    interval: f64,
    keep_jsonl: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    validate_lhb_columns()?;
    let out_dir = root.join("ext_data").join("lhb");
    let tmp_dir = out_dir.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let t0 = Instant::now();
    let since = if since.trim().is_empty() {
        lhb_auto_since(root)?
    } else {
        since.trim().to_string()
    };
    let until = until.trim().to_string();
    if since > until {
        log(progress, format!("lhb：since {since} 晚于 until {until}，无需抓取"));
        return Ok(());
    }
    log(progress, format!("== lhb：区间 {since} .. {until}"));
    let y0: i32 = since.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(1970);
    let y1: i32 = until.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(y0);
    for y in y0..=y1 {
        lhb_fetch_year(
            http, &out_dir, &tmp_dir, "lhb_detail", "RPT_DAILYBILLBOARD_DETAILSNEW", LHB_DETAIL_COLUMNS,
            "TRADE_DATE,SECURITY_CODE,TRADE_ID", "1,1,1", &LHB_DETAIL_KEY, y, &since, &until, interval, &[], progress,
        )?;
        lhb_fetch_year(
            http, &out_dir, &tmp_dir, "lhb_org", "RPT_ORGANIZATION_TRADE_DETAILS", LHB_ORG_COLUMNS,
            "TRADE_DATE,SECURITY_CODE,EXPLANATION", "1,1,1", &LHB_ORG_KEY, y, &since, &until, interval, &[], progress,
        )?;
        // 营业部买卖两侧先合并到同一临时分片再落 shard（同 key 新抓优先）
        let seat_new = tmp_dir.join(format!("lhb_seat_{y}.new.parquet"));
        let seat_work = tmp_dir.join(format!("_seat_{y}.duckdb"));
        let y_lo = format!("{y}-01-01");
        let y_hi = format!("{y}-12-31");
        let y_from = std::cmp::max(since.as_str(), y_lo.as_str()).to_string();
        let y_to = std::cmp::min(until.as_str(), y_hi.as_str()).to_string();
        if y_from > y_to {
            continue;
        }
        let flt = format!("(TRADE_DATE>='{y_from}')(TRADE_DATE<='{y_to}')");
        let mut seat_parts: Vec<PathBuf> = Vec::new();
        let mut part_counts: Vec<usize> = Vec::new();
        for (direction, report) in [
            ("buy", "RPT_BILLBOARD_DAILYDETAILSBUY"),
            ("sell", "RPT_BILLBOARD_DAILYDETAILSSELL"),
        ] {
            let raw = dc_fetch_all(
                http, report, &flt,
                "TRADE_DATE,SECURITY_CODE,OPERATEDEPT_CODE,CHANGE_TYPE,EXPLANATION,BUY,SELL", "1,1,1,1,1,1,1",
                500, interval, &format!("lhb_seat_{direction}/{y}"), progress,
            )?;
            let mut recs: Vec<Value> = Vec::with_capacity(raw.len());
            for r in &raw {
                let rec = norm_row(r, LHB_SEAT_COLUMNS, &[("direction", json!(direction))]);
                if rec.get("TRADE_DATE").map(|v| v.is_null()).unwrap_or(true) {
                    continue;
                }
                recs.push(rec);
            }
            part_counts.push(recs.len());
            let pq = tmp_dir.join(format!("lhb_seat_{direction}_{y}.pq"));
            rows_to_parquet(&pq, LHB_SEAT_COLUMNS, &recs)?;
            if pq.is_file() {
                seat_parts.push(pq);
            }
        }
        let target = out_dir.join(format!("lhb_seat_{y}.parquet"));
        if seat_parts.is_empty() {
            let total = if target.is_file() { count_parquet(&target)? } else { 0 };
            log(
                progress,
                format!(
                    "  lhb_seat {y}: → {} 共 {total} 行",
                    target.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
                ),
            );
            continue;
        }
        let cols_sql = LHB_SEAT_COLUMNS.iter().map(|(c, _)| quote_ident(c)).collect::<Vec<_>>().join(", ");
        let union_sql = seat_parts
            .iter()
            .map(|p| format!("SELECT {cols_sql} FROM read_parquet({})", path_lit(p)))
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let conn = open_work_db(&seat_work)?;
        duck_exec(&conn, &format!("COPY ({union_sql}) TO {} (FORMAT PARQUET)", path_lit(&seat_new)))?;
        drop(conn);
        remove_wal(&seat_work);
        let total = merge_shard(&seat_new, &target, LHB_SEAT_COLUMNS, &LHB_SEAT_KEY)?;
        let _ = part_counts;
        log(
            progress,
            format!(
                "  lhb_seat {y}: → {} 共 {total} 行",
                target.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
            ),
        );
    }
    if !keep_jsonl {
        if let Ok(rd) = std::fs::read_dir(&tmp_dir) {
            for e in rd.flatten() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let _ = std::fs::remove_dir(&tmp_dir);
    }
    log(progress, format!("lhb 完成：耗时 {:.1}s", t0.elapsed().as_secs_f64()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::testutil::*;

    #[test]
    fn whitelist_has_no_future_fields() {
        validate_lhb_columns().unwrap();
        // 负控：往白名单塞一个前视字段必须被拒
        let bad: &[(&str, &str)] = &[("TRADE_DATE", "DATE"), ("RISE_PROBABILITY_3DAY", "DOUBLE")];
        let up = bad[1].0.to_ascii_uppercase();
        assert!(LHB_FORBIDDEN.iter().any(|t| up.contains(t)));
        let ok_names: Vec<String> = LHB_DETAIL_COLUMNS.iter().chain(LHB_ORG_COLUMNS).chain(LHB_SEAT_COLUMNS).map(|(c, _)| c.to_ascii_uppercase()).collect();
        for n in &ok_names {
            assert!(!n.contains("ADJCHRATE") && !n.contains("RISE_PROBABILITY") && !n.contains("3DAY"), "{n}");
        }
        assert_eq!(LHB_DETAIL_COLUMNS.len(), 26);
        assert_eq!(LHB_ORG_COLUMNS.len(), 19);
        assert_eq!(LHB_SEAT_COLUMNS.len(), 16);
    }

    #[test]
    fn norm_row_keeps_only_whitelist_and_drops_forward_fields() {
        let raw = json!({
            "TRADE_DATE": "2025-12-01 00:00:00",
            "SECURITY_CODE": "000001",
            "SECURITY_NAME_ABBR": "平安银行",
            "CLOSE_PRICE": "10.50",
            "CHANGE_RATE": 9.98,
            "TRADE_ID": "123456",
            "EXPLANATION": "日涨幅偏离值达7%",
            "D1_CLOSE_ADJCHRATE": 5.0,
            "RISE_PROBABILITY_3DAY": 80,
            "TOTAL_BUY_3DAY": 1.0
        });
        let rec = norm_row(&raw, LHB_DETAIL_COLUMNS, &[]);
        let m = rec.as_object().unwrap();
        assert_eq!(m.len(), 26);
        assert_eq!(m.get("TRADE_DATE").unwrap(), "2025-12-01");
        assert_eq!(m.get("CLOSE_PRICE").unwrap().as_f64(), Some(10.5));
        assert_eq!(m.get("TRADE_ID").unwrap().as_i64(), Some(123456));
        assert!(m.get("D1_CLOSE_ADJCHRATE").is_none());
        assert!(m.get("RISE_PROBABILITY_3DAY").is_none());
        assert!(m.get("TOTAL_BUY_3DAY").is_none());
        // 缺失列 → NULL
        assert!(m.get("SECUCODE").unwrap().is_null());

        let seat = norm_row(&raw, LHB_SEAT_COLUMNS, &[("direction", json!("buy"))]);
        assert_eq!(seat.get("direction").unwrap(), "buy");
        assert!(seat.get("OPERATEDEPT_CODE").unwrap().is_null());
    }

    #[test]
    fn merge_shard_prefers_new_rows_by_key() {
        let root = temp_dir("lhb_merge");
        // 旧目标：TRADE_ID=1 close=10；新分片：TRADE_ID=1 close=11（同 key 新抓优先）+ TRADE_ID=2 close=20
        let old = root.join("lhb_detail_2025.parquet");
        rows_to_parquet(
            &old,
            LHB_DETAIL_COLUMNS,
            &[
                norm_row(&json!({"TRADE_DATE":"2025-12-01","SECURITY_CODE":"000001","TRADE_ID":1,"CLOSE_PRICE":10.0}), LHB_DETAIL_COLUMNS, &[]),
            ],
        )
        .unwrap();
        let new_pq = root.join("new.parquet");
        rows_to_parquet(
            &new_pq,
            LHB_DETAIL_COLUMNS,
            &[
                norm_row(&json!({"TRADE_DATE":"2025-12-01","SECURITY_CODE":"000001","TRADE_ID":1,"CLOSE_PRICE":11.0}), LHB_DETAIL_COLUMNS, &[]),
                norm_row(&json!({"TRADE_DATE":"2025-12-02","SECURITY_CODE":"000002","TRADE_ID":2,"CLOSE_PRICE":20.0}), LHB_DETAIL_COLUMNS, &[]),
            ],
        )
        .unwrap();
        let total = merge_shard(&new_pq, &old, LHB_DETAIL_COLUMNS, &LHB_DETAIL_KEY).unwrap();
        assert_eq!(total, 2);
        let rows = query_file(&old, "TRADE_ID, CLOSE_PRICE ORDER BY TRADE_ID");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].as_deref(), Some("1"));
        assert_eq!(rows[0][1].as_deref(), Some("11.0"));
        assert_eq!(rows[1][0].as_deref(), Some("2"));

        // 目标不存在：直接写新分片
        let fresh = root.join("lhb_org_2025.parquet");
        let new2 = root.join("new2.parquet");
        rows_to_parquet(
            &new2,
            LHB_ORG_COLUMNS,
            &[norm_row(&json!({"TRADE_DATE":"2025-12-01","SECURITY_CODE":"000001","EXPLANATION":"x"}), LHB_ORG_COLUMNS, &[])],
        )
        .unwrap();
        let total2 = merge_shard(&new2, &fresh, LHB_ORG_COLUMNS, &LHB_ORG_KEY).unwrap();
        assert_eq!(total2, 1);
    }

    #[test]
    fn run_lhb_fetches_detail_org_and_both_seat_sides() {
        let root = make_root("lhb");
        let flt = "(TRADE_DATE>='2025-12-01')(TRADE_DATE<='2025-12-02')";
        let detail = r#"{"success":true,"result":{"pages":1,"count":1,"data":[{"TRADE_DATE":"2025-12-01 00:00:00","SECURITY_CODE":"000001","SECURITY_NAME_ABBR":"平安银行","CLOSE_PRICE":10.5,"CHANGE_RATE":9.98,"TRADE_ID":111,"EXPLANATION":"日涨幅偏离值达7%","D1_CLOSE_ADJCHRATE":1.0,"RISE_PROBABILITY_3DAY":60,"TOTAL_BUY_3DAY":0.5}]}}"#;
        let org = r#"{"success":true,"result":{"pages":1,"count":1,"data":[{"TRADE_DATE":"2025-12-01 00:00:00","SECURITY_CODE":"000001","EXPLANATION":"机构","BUY_AMT":1000,"SELL_AMT":200,"NET_BUY_AMT":800,"BUY_COUNT":2}]}}"#;
        let buy = r#"{"success":true,"result":{"pages":1,"count":1,"data":[{"TRADE_DATE":"2025-12-01 00:00:00","SECURITY_CODE":"000001","OPERATEDEPT_CODE":"1234","OPERATEDEPT_NAME":"某营业部","CHANGE_TYPE":"买一","EXPLANATION":"席位","BUY":500,"SELL":0,"NET":500}]}}"#;
        let sell = r#"{"success":true,"result":{"pages":1,"count":1,"data":[{"TRADE_DATE":"2025-12-02 00:00:00","SECURITY_CODE":"000002","OPERATEDEPT_CODE":"5678","CHANGE_TYPE":"卖一","EXPLANATION":"席位","BUY":0,"SELL":800,"NET":-800}]}}"#;
        let http = FakeHttp::new()
            .with(&dc_url("RPT_DAILYBILLBOARD_DETAILSNEW", flt, 1, 500, "TRADE_DATE,SECURITY_CODE,TRADE_ID", "1,1,1"), detail)
            .with(&dc_url("RPT_ORGANIZATION_TRADE_DETAILS", flt, 1, 500, "TRADE_DATE,SECURITY_CODE,EXPLANATION", "1,1,1"), org)
            .with(&dc_url("RPT_BILLBOARD_DAILYDETAILSBUY", flt, 1, 500, "TRADE_DATE,SECURITY_CODE,OPERATEDEPT_CODE,CHANGE_TYPE,EXPLANATION,BUY,SELL", "1,1,1,1,1,1,1"), buy)
            .with(&dc_url("RPT_BILLBOARD_DAILYDETAILSSELL", flt, 1, 500, "TRADE_DATE,SECURITY_CODE,OPERATEDEPT_CODE,CHANGE_TYPE,EXPLANATION,BUY,SELL", "1,1,1,1,1,1,1"), sell);
        let mut lines = Vec::new();
        let mut prog = |l: &str| lines.push(l.to_string());
        run_lhb(&http, &root, "2025-12-01", "2025-12-02", 0.0, false, &mut prog).unwrap();

        let d = root.join("ext_data/lhb/lhb_detail_2025.parquet");
        let cols = query_file(&d, "count(*)");
        assert_eq!(cols[0][0].as_deref(), Some("1"));
        let r = query_file(&d, "TRADE_DATE, TRADE_ID, CLOSE_PRICE, EXPLANATION");
        assert_eq!(r[0][0].as_deref(), Some("2025-12-01"));
        assert_eq!(r[0][1].as_deref(), Some("111"));
        // 前视列未落库（检查 parquet 列名）
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let cols_info = duck_query(&conn, &format!("SELECT column_name FROM (DESCRIBE SELECT * FROM read_parquet({}))", path_lit(&d))).unwrap();
        let colnames: Vec<String> = cols_info.iter().filter_map(|r| r[0].clone()).collect();
        assert_eq!(colnames.len(), 26);
        assert!(!colnames.iter().any(|c| c.to_ascii_uppercase().contains("ADJCHRATE") || c.contains("RISE_PROBABILITY") || c.contains("3DAY")), "{colnames:?}");

        let org_p = root.join("ext_data/lhb/lhb_org_2025.parquet");
        let orows = query_file(&org_p, "SECURITY_CODE, NET_BUY_AMT, BUY_COUNT");
        assert_eq!(orows[0][1].as_deref(), Some("800.0"));
        assert_eq!(orows[0][2].as_deref(), Some("2"));

        let seat_p = root.join("ext_data/lhb/lhb_seat_2025.parquet");
        let srows = query_file(&seat_p, "TRADE_DATE, SECURITY_CODE, direction, OPERATEDEPT_CODE, BUY, SELL ORDER BY TRADE_DATE, SECURITY_CODE");
        assert_eq!(srows.len(), 2);
        assert_eq!(srows[0][2].as_deref(), Some("buy"));
        assert_eq!(srows[0][3].as_deref(), Some("1234"));
        assert_eq!(srows[1][2].as_deref(), Some("sell"));
        assert_eq!(srows[1][5].as_deref(), Some("800.0"));
        assert!(lines.iter().any(|l| l.contains("lhb_seat 2025: → lhb_seat_2025.parquet 共 2 行")), "{lines:?}");
    }
}
