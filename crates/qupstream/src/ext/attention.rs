//! 关注度快照：东财人气榜 Top100（`em_pop_YYYYMMDD.parquet`）+ 同花顺热榜（`ths_hot_YYYYMMDD.parquet`），仅前向积累。

use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use super::*;

pub(crate) const EM_POP_URL: &str = "https://emappdata.eastmoney.com/stockrank/getAllCurrentList";
pub(crate) const THS_HOT_URL: &str =
    "https://dq.10jqka.com.cn/fuyao/hot_list_data/out/hot_list/v1/stock?stock_type=a&type=hour&list_type=normal";

pub(crate) const EM_POP_COLUMNS: &[(&str, &str)] = &[
    ("date", "DATE"),
    ("rank", "INTEGER"),
    ("symbol", "VARCHAR"),
    ("code", "VARCHAR"),
    ("name", "VARCHAR"),
    ("rc", "INTEGER"),
    ("his_rc", "INTEGER"),
];

pub(crate) const THS_HOT_COLUMNS: &[(&str, &str)] = &[
    ("date", "DATE"),
    ("rank", "INTEGER"),
    ("symbol", "VARCHAR"),
    ("code", "VARCHAR"),
    ("name", "VARCHAR"),
    ("rate", "DOUBLE"),
    ("rise_and_fall", "DOUBLE"),
    ("hot_rank_chg", "INTEGER"),
    ("concept_tag", "VARCHAR"),
    ("popularity_tag", "VARCHAR"),
    ("analyse_title", "VARCHAR"),
];

/// 人气榜请求体（字段顺序与原 `EM_POP_BODY` 一致）。
pub(crate) fn em_pop_body() -> Vec<u8> {
    json!({
        "appId": "appId01",
        "globalId": "786e4c21-70dc-435a-93bb-38",
        "marketType": "",
        "pageNo": 1,
        "pageSize": 100,
    })
    .to_string()
    .into_bytes()
}

/// 把 `'SZ002212'` / `'002212'` 归一成 `(symbol, code)`（对应原 `_symbol_of`）。
pub(crate) fn symbol_of(sc: &str, by_code: &BTreeMap<String, (String, String)>) -> (String, String) {
    let s = sc.trim().to_ascii_uppercase();
    let bytes = s.as_bytes();
    if bytes.len() > 2 {
        let prefix = match &s[..2] {
            "SZ" => Some("XSHE"),
            "SH" => Some("XSHG"),
            "BJ" => Some("XBSE"),
            _ => None,
        };
        if let Some(p) = prefix {
            let code = s[2..].to_string();
            return (format!("{code}.{p}"), code);
        }
    }
    let code = s;
    let sym = by_code.get(&code).map(|(sym, _)| sym.clone()).unwrap_or_default();
    let sym = if sym.is_empty() { code.clone() } else { sym };
    (sym, code)
}

/// 关注度快照采集（对应原 `run_attention`）。
pub(crate) fn run_attention(
    http: &dyn Http,
    root: &Path,
    snap_date: &str,
    keep_jsonl: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let out_dir = root.join("ext_data").join("attention");
    let tmp_dir = out_dir.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let master = load_master(root)?;
    let by_code = &master.by_code;
    let stamp: String = snap_date.replace('-', "");
    let t0 = Instant::now();

    // 东财人气榜 Top100
    let body = em_pop_body();
    let raw = http_bytes_default(
        http,
        EM_POP_URL,
        &[("Content-Type", "application/json"), ("Referer", "https://guba.eastmoney.com/")],
        Some(&body),
    )?;
    let j = parse_json(&raw)?;
    let pop: Vec<Value> = j.get("data").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut pop_rows: Vec<Value> = Vec::with_capacity(pop.len());
    for it in &pop {
        let (symbol, code) = symbol_of(&get_or_empty(it, "sc"), by_code);
        let name = by_code.get(&code).map(|(_, n)| n.clone()).unwrap_or_default();
        pop_rows.push(json!({
            "date": snap_date,
            "rank": to_int(it.get("rk")),
            "symbol": symbol,
            "code": code,
            "name": name,
            "rc": to_int(it.get("rc")),
            "his_rc": to_int(it.get("hisRc")),
        }));
    }
    let em_parquet = out_dir.join(format!("em_pop_{stamp}.parquet"));
    let n_em = rows_to_parquet(&em_parquet, EM_POP_COLUMNS, &pop_rows)?;
    log(progress, format!("attention: 写入 em_pop_{stamp}.parquet 行={n_em}"));

    // 同花顺热榜快照
    let raw = http_bytes_default(http, THS_HOT_URL, &[("Referer", "https://eq.10jqka.com.cn/")], None)?;
    let j = parse_json(&raw)?;
    let items: Vec<Value> = j
        .get("data")
        .and_then(|d| d.get("stock_list"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut ths_rows: Vec<Value> = Vec::with_capacity(items.len());
    for it in &items {
        let code = get_or_empty(it, "code").trim().to_string();
        let symbol = by_code
            .get(&code)
            .map(|(sym, _)| sym.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| symbol_of(&code, by_code).0);
        let tag = it.get("tag").cloned().unwrap_or_else(empty_obj);
        let ct_text = match tag.get("concept_tag") {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|x| py_str(Some(x)).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(","),
            Some(Value::Null) | None => String::new(),
            Some(other) => py_str(Some(other)).unwrap_or_default(),
        };
        ths_rows.push(json!({
            "date": snap_date,
            "rank": to_int(it.get("order")),
            "symbol": symbol,
            "code": code,
            "name": or_empty(it.get("name")),
            "rate": to_float(it.get("rate")),
            "rise_and_fall": to_float(it.get("rise_and_fall")),
            "hot_rank_chg": to_int(it.get("hot_rank_chg")),
            "concept_tag": ct_text,
            "popularity_tag": or_empty(tag.get("popularity_tag")),
            "analyse_title": or_empty(it.get("analyse_title")),
        }));
    }
    let ths_parquet = out_dir.join(format!("ths_hot_{stamp}.parquet"));
    let n_ths = rows_to_parquet(&ths_parquet, THS_HOT_COLUMNS, &ths_rows)?;
    log(progress, format!("attention: 写入 ths_hot_{stamp}.parquet 行={n_ths}"));

    if !keep_jsonl {
        let _ = std::fs::remove_dir(&tmp_dir);
    }
    log(
        progress,
        format!(
            "attention 完成：em_pop {n_em} 行 + ths_hot {n_ths} 行 / 耗时 {:.1}s",
            t0.elapsed().as_secs_f64()
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::testutil::*;

    #[test]
    fn symbol_of_handles_prefixed_and_bare_codes() {
        let mut by = BTreeMap::new();
        by.insert("002212".to_string(), ("002212.XSHE".to_string(), "天融信".to_string()));
        assert_eq!(symbol_of("SZ002212", &by), ("002212.XSHE".into(), "002212".into()));
        assert_eq!(symbol_of("sh600000", &by), ("600000.XSHG".into(), "600000".into()));
        assert_eq!(symbol_of("BJ430047", &by), ("430047.XBSE".into(), "430047".into()));
        assert_eq!(symbol_of("002212", &by), ("002212.XSHE".into(), "002212".into()));
        assert_eq!(symbol_of("999999", &by), ("999999".into(), "999999".into()));
    }

    #[test]
    fn run_attention_writes_both_snapshots() {
        let root = make_root("att");
        let pop = r#"{"data":[{"sc":"SZ000001","rk":1,"rc":3,"hisRc":5},{"sc":"sh600000","rk":2,"rc":2,"hisRc":1}]}"#;
        let hot = r#"{"data":{"stock_list":[{"code":"000001","order":1,"name":"平安银行","rate":9.98,"rise_and_fall":10.02,"hot_rank_chg":2,"tag":{"concept_tag":["网络安全","信创"],"popularity_tag":"热度上升"},"analyse_title":"分析"},{"code":"600000","order":2,"name":"浦发银行","rate":1.2,"rise_and_fall":0.5,"hot_rank_chg":-1,"tag":{"concept_tag":"银行"},"analyse_title":null}]}}"#;
        let http = FakeHttp::new().with(EM_POP_URL, pop).with(THS_HOT_URL, hot);
        let mut lines = Vec::new();
        let mut prog = |l: &str| lines.push(l.to_string());
        run_attention(&http, &root, "2026-12-25", false, &mut prog).unwrap();

        let em = root.join("ext_data/attention/em_pop_20261225.parquet");
        let rows = query_file(&em, "date, rank, symbol, code, name, rc, his_rc");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].as_deref(), Some("2026-12-25"));
        assert_eq!(rows[0][1].as_deref(), Some("1"));
        assert_eq!(rows[0][2].as_deref(), Some("000001.XSHE"));
        assert_eq!(rows[0][4].as_deref(), Some("平安银行"));
        assert_eq!(rows[0][6].as_deref(), Some("5"));
        assert_eq!(rows[1][2].as_deref(), Some("600000.XSHG"));
        assert_eq!(rows[1][4].as_deref(), Some("浦发银行"));

        let ths = root.join("ext_data/attention/ths_hot_20261225.parquet");
        let rows = query_file(&ths, "date, rank, symbol, code, name, rate, rise_and_fall, hot_rank_chg, concept_tag, popularity_tag, analyse_title");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][2].as_deref(), Some("000001.XSHE"));
        assert_eq!(rows[0][5].as_deref(), Some("9.98"));
        assert_eq!(rows[0][6].as_deref(), Some("10.02"));
        assert_eq!(rows[0][8].as_deref(), Some("网络安全,信创"));
        assert_eq!(rows[0][9].as_deref(), Some("热度上升"));
        assert_eq!(rows[1][8].as_deref(), Some("银行"));
        // 空 analyse_title 统一落空串（与实现 or_empty 一致）
        assert_eq!(rows[1][10].as_deref(), Some(""));
        // POST 请求体与头
        let calls = http.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].post);
        let body = String::from_utf8(calls[0].body.clone().unwrap()).unwrap();
        assert!(body.contains("\"appId\":\"appId01\"") && body.contains("\"pageSize\":100"), "{body}");
        assert!(calls[0].headers.iter().any(|(k, v)| k == "Referer" && v == "https://guba.eastmoney.com/"));
        assert!(lines.iter().any(|l| l.contains("attention 完成：em_pop 2 行 + ths_hot 2 行")), "{lines:?}");
    }
}
