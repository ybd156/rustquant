//! 北向历史：东财 `RPT_MUTUAL_DEAL_HISTORY`（沪股通/深股通日频）+ `RPT_MUTUAL_HOLDSTOCKNORTH_STA`（季度持股快照）。

use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use super::*;

pub(crate) const NORTH_DEAL_COLUMNS: &[(&str, &str)] = &[
    ("date", "DATE"),
    ("mutual_type", "VARCHAR"),
    ("net_deal_amt", "DOUBLE"),
    ("buy_amt", "DOUBLE"),
    ("sell_amt", "DOUBLE"),
    ("deal_amt", "DOUBLE"),
    ("accum_deal_amt", "DOUBLE"),
    ("hold_market_cap", "DOUBLE"),
    ("deal_num", "BIGINT"),
    ("lead_stock_code", "VARCHAR"),
    ("lead_stock_name", "VARCHAR"),
    ("index_close_price", "DOUBLE"),
    ("index_change_rate", "DOUBLE"),
    ("ls_change_rate", "DOUBLE"),
    ("quota_balance_text", "VARCHAR"),
];

pub(crate) const NORTH_HOLD_COLUMNS: &[(&str, &str)] = &[
    ("date", "DATE"),
    ("code", "VARCHAR"),
    ("secucode", "VARCHAR"),
    ("name", "VARCHAR"),
    ("mutual_type", "VARCHAR"),
    ("close", "DOUBLE"),
    ("change_rate", "DOUBLE"),
    ("hold_shares", "DOUBLE"),
    ("hold_market_cap", "DOUBLE"),
    ("a_shares_ratio", "DOUBLE"),
    ("hold_shares_ratio", "DOUBLE"),
    ("free_shares_ratio", "DOUBLE"),
    ("total_shares_ratio", "DOUBLE"),
    ("hold_mktcap_chg1", "DOUBLE"),
    ("hold_mktcap_chg5", "DOUBLE"),
    ("hold_mktcap_chg10", "DOUBLE"),
];

/// 北向资金补采（对应原 `run_north`）。
pub(crate) fn run_north(
    http: &dyn Http,
    root: &Path,
    since: &str,
    interval: f64,
    keep_jsonl: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let out_dir = root.join("ext_data").join("northbound");
    let tmp_dir = out_dir.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let t0 = Instant::now();
    let mut total = 0usize;
    let mut deal_buckets: BTreeMap<String, Vec<Value>> = BTreeMap::new();

    for mt in ["001", "003"] {
        let mut page = 1u32;
        let mut pages = 0u32;
        loop {
            let j = dc_get(http, "RPT_MUTUAL_DEAL_HISTORY", &format!("(MUTUAL_TYPE=\"{mt}\")"), page)?;
            let result = j.get("result").cloned().unwrap_or(Value::Null);
            let data: Vec<Value> = result.get("data").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            pages = to_int(result.get("pages")).unwrap_or(0).max(0) as u32;
            if data.is_empty() {
                break;
            }
            for r in &data {
                let d = date10_key(r, "TRADE_DATE").unwrap_or_default();
                if d.is_empty() || d.as_str() < since {
                    continue;
                }
                let row = json!({
                    "date": d,
                    "mutual_type": r.get("MUTUAL_TYPE").cloned().unwrap_or(Value::Null),
                    "net_deal_amt": to_float(r.get("NET_DEAL_AMT")),
                    "buy_amt": to_float(r.get("BUY_AMT")),
                    "sell_amt": to_float(r.get("SELL_AMT")),
                    "deal_amt": to_float(r.get("DEAL_AMT")),
                    "accum_deal_amt": to_float(r.get("ACCUM_DEAL_AMT")),
                    "hold_market_cap": to_float(r.get("HOLD_MARKET_CAP")),
                    "deal_num": to_int(r.get("DEAL_NUM")),
                    "lead_stock_code": r.get("LEAD_STOCKS_CODE").cloned().unwrap_or(Value::Null),
                    "lead_stock_name": r.get("LEAD_STOCKS_NAME").cloned().unwrap_or(Value::Null),
                    "index_close_price": to_float(r.get("INDEX_CLOSE_PRICE")),
                    "index_change_rate": to_float(r.get("INDEX_CHANGE_RATE")),
                    "ls_change_rate": to_float(r.get("LS_CHANGE_RATE")),
                    "quota_balance_text": r.get("QUOTA_BALANCE_TEXT").cloned().unwrap_or(Value::Null),
                });
                let key: String = d.chars().take(4).collect();
                deal_buckets.entry(key).or_default().push(row);
                total += 1;
            }
            if page >= pages {
                break;
            }
            page += 1;
            sleep_secs(interval);
        }
        sleep_secs(interval);
        log(progress, format!("north deal mutual_type={mt}: 累计 {total} 行（{pages} 页）"));
    }

    for (key, rows) in &deal_buckets {
        let parquet = out_dir.join(format!("north_deal_{key}.parquet"));
        let n = rows_to_parquet(&parquet, NORTH_DEAL_COLUMNS, rows)?;
        log(
            progress,
            format!("north: 写入 {} 行={n}", parquet.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()),
        );
    }
    if !keep_jsonl {
        if let Ok(rd) = std::fs::read_dir(&tmp_dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.file_name().map(|n| n.to_string_lossy().starts_with("north_deal_")).unwrap_or(false) {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
    }

    // 季度持仓快照（北向逐股持股仅季度披露）
    let mut hold_rows: Vec<Value> = Vec::new();
    let mut page = 1u32;
    let mut pages = 1u32;
    let mut snap_date = String::new();
    while page <= pages {
        let j = dc_get(http, "RPT_MUTUAL_HOLDSTOCKNORTH_STA", "", page)?;
        let result = j.get("result").cloned().unwrap_or(Value::Null);
        let data: Vec<Value> = result.get("data").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        pages = to_int(result.get("pages")).unwrap_or(0).max(0) as u32;
        if data.is_empty() {
            break;
        }
        for r in &data {
            let d = date10_key(r, "TRADE_DATE").unwrap_or_default();
            if d.is_empty() {
                continue;
            }
            if snap_date.is_empty() {
                snap_date = d.clone();
            }
            hold_rows.push(json!({
                "date": d,
                "code": get_or_empty(r, "SECURITY_CODE"),
                "secucode": r.get("SECUCODE").cloned().unwrap_or(Value::Null),
                "name": r.get("SECURITY_NAME").cloned().unwrap_or(Value::Null),
                "mutual_type": r.get("MUTUAL_TYPE").cloned().unwrap_or(Value::Null),
                "close": to_float(r.get("CLOSE_PRICE")),
                "change_rate": to_float(r.get("CHANGE_RATE")),
                "hold_shares": to_float(r.get("HOLD_SHARES")),
                "hold_market_cap": to_float(r.get("HOLD_MARKET_CAP")),
                "a_shares_ratio": to_float(r.get("A_SHARES_RATIO")),
                "hold_shares_ratio": to_float(r.get("HOLD_SHARES_RATIO")),
                "free_shares_ratio": to_float(r.get("FREE_SHARES_RATIO")),
                "total_shares_ratio": to_float(r.get("TOTAL_SHARES_RATIO")),
                "hold_mktcap_chg1": to_float(r.get("HOLD_MARKETCAP_CHG1")),
                "hold_mktcap_chg5": to_float(r.get("HOLD_MARKETCAP_CHG5")),
                "hold_mktcap_chg10": to_float(r.get("HOLD_MARKETCAP_CHG10")),
            }));
        }
        page += 1;
        sleep_secs(interval);
    }
    if !hold_rows.is_empty() {
        if snap_date.is_empty() {
            snap_date = hold_rows[0].get("date").and_then(|v| v.as_str()).unwrap_or("").to_string();
        }
        let y: i32 = snap_date.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(1970);
        let m: i32 = snap_date.get(5..7).and_then(|s| s.parse().ok()).unwrap_or(1);
        let quarter = format!("{y}Q{}", (m - 1) / 3 + 1);
        let parquet = out_dir.join(format!("north_hold_{quarter}.parquet"));
        let n = rows_to_parquet(&parquet, NORTH_HOLD_COLUMNS, &hold_rows)?;
        log(
            progress,
            format!(
                "north: 写入 {} 行={n}（快照日 {snap_date}）",
                parquet.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
            ),
        );
    }
    if !keep_jsonl {
        let _ = std::fs::remove_dir(&tmp_dir);
    }
    log(
        progress,
        format!(
            "north 完成：deal {total} 行 + hold {} 行 / 耗时 {:.0}s",
            hold_rows.len(),
            t0.elapsed().as_secs_f64()
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::testutil::*;

    fn deal_body(rows: &str, pages: u32) -> String {
        format!(r#"{{"success":true,"result":{{"data":[{rows}],"pages":{pages},"count":{pages}}}}}"#)
    }

    #[test]
    fn run_north_writes_deal_and_hold_parquets() {
        let root = make_root("north");
        // 每次 dc_get 的 URL 带 pageNumber/filter；用前缀匹配返回不同页（只建 1 页，另一条 mt 返回空）
        let page1 = deal_body(
            r#"{"TRADE_DATE":"2024-08-16 00:00:00","MUTUAL_TYPE":"001","NET_DEAL_AMT":123.45,"DEAL_AMT":1000,"DEAL_NUM":"20000","LEAD_STOCKS_CODE":"600000","LEAD_STOCKS_NAME":"浦发银行","INDEX_CLOSE_PRICE":3200.5}"#,
            1,
        );
        let empty = r#"{"success":true,"result":{"data":[],"pages":0,"count":0}}"#.to_string();
        let hold = r#"{"success":true,"result":{"data":[{"TRADE_DATE":"2025-03-31 00:00:00","SECURITY_CODE":"000001","SECUCODE":"000001.SZ","SECURITY_NAME":"平安银行","MUTUAL_TYPE":"001","CLOSE_PRICE":11.2,"HOLD_SHARES":100000000,"HOLD_MARKET_CAP":1120000000,"HOLD_MARKETCAP_CHG1":1.5}],"pages":1,"count":1}}"#.to_string();
        let http = FakeHttp::new()
            .with(&dc_get_url("RPT_MUTUAL_DEAL_HISTORY", "(MUTUAL_TYPE=\"001\")", 1), &page1)
            .with(&dc_get_url("RPT_MUTUAL_DEAL_HISTORY", "(MUTUAL_TYPE=\"003\")", 1), &empty)
            .with(&dc_get_url("RPT_MUTUAL_HOLDSTOCKNORTH_STA", "", 1), &hold);
        let mut lines = Vec::new();
        let mut prog = |l: &str| lines.push(l.to_string());
        run_north(&http, &root, "2014-11-17", 0.0, false, &mut prog).unwrap();

        let deal = root.join("ext_data/northbound/north_deal_2024.parquet");
        assert!(deal.is_file());
        let rows = query_file(&deal, "date, mutual_type, net_deal_amt, deal_amt, deal_num, lead_stock_code, index_close_price");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].as_deref(), Some("2024-08-16"));
        assert_eq!(rows[0][1].as_deref(), Some("001"));
        assert_eq!(rows[0][2].as_deref(), Some("123.45"));
        assert_eq!(rows[0][4].as_deref(), Some("20000"));
        assert_eq!(rows[0][5].as_deref(), Some("600000"));
        let hold_p = root.join("ext_data/northbound/north_hold_2025Q1.parquet");
        assert!(hold_p.is_file());
        let hr = query_file(&hold_p, "date, code, name, close, hold_mktcap_chg1, hold_mktcap_chg5");
        assert_eq!(hr.len(), 1);
        assert_eq!(hr[0][0].as_deref(), Some("2025-03-31"));
        assert_eq!(hr[0][1].as_deref(), Some("000001"));
        assert_eq!(hr[0][3].as_deref(), Some("11.2"));
        assert_eq!(hr[0][5], None);
        assert!(lines.iter().any(|l| l.contains("north 完成：deal 1 行 + hold 1 行")), "{lines:?}");
    }

    #[test]
    fn url_encoding_matches_python_quote_plus() {
        assert_eq!(
            url_encode_params(&[("filter", "(MUTUAL_TYPE=\"001\")".into())]),
            "filter=%28MUTUAL_TYPE%3D%22001%22%29"
        );
        assert_eq!(url_encode_params(&[("a b", "c d".into())]), "a+b=c+d");
    }
}
