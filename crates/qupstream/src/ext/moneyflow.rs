//! 资金流历史：新浪 `MoneyFlow.ssl_qsfx_zjlrqs`（按年落 `ext_data/moneyflow/mf_daily_YYYY.parquet`）。

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Instant;

use serde_json::{json, Value};

use super::*;

pub(crate) const MF_COLUMNS: &[(&str, &str)] = &[
    ("date", "DATE"),
    ("code", "VARCHAR"),
    ("symbol", "VARCHAR"),
    ("close", "DOUBLE"),
    ("pct_chg", "DOUBLE"),
    ("turnover", "DOUBLE"),
    ("netamount", "DOUBLE"),
    ("ratioamount", "DOUBLE"),
    ("r0_net", "DOUBLE"),
    ("r0_ratio", "DOUBLE"),
    ("r0x_ratio", "DOUBLE"),
    ("cnt_r0x_ratio", "DOUBLE"),
    ("cate_ra", "DOUBLE"),
    ("cate_na", "DOUBLE"),
];

pub(crate) fn sina_mf_url(page: usize, num: usize, daima: &str) -> String {
    format!(
        "https://vip.stock.finance.sina.com.cn/quotes_service/api/json_v2.php/MoneyFlow.ssl_qsfx_zjlrqs?page={page}&num={num}&sort=opendate&asc=0&daima={daima}"
    )
}

/// 交易所前缀 → 新浪代码前缀（`XSHG`→sh、`XSHE`→sz、`XBSE`→bj）。
pub(crate) fn sina_daima(exchange: &str, code: &str) -> Option<String> {
    let prefix = match exchange {
        "XSHG" => "sh",
        "XSHE" => "sz",
        "XBSE" => "bj",
        _ => return None,
    };
    Some(format!("{prefix}{code}"))
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// 抓单只股票的资金流（对应原 `fetch_moneyflow_one`）：按页拉取，直到遇到早于 `since` 的行或不足一页。
#[allow(clippy::too_many_arguments)]
pub(crate) fn fetch_moneyflow_one(
    http: &dyn Http,
    code: &str,
    symbol: &str,
    exchange: &str,
    since: &str,
    num: usize,
    max_pages: usize,
    interval: f64,
) -> Result<Vec<Value>, String> {
    let Some(daima) = sina_daima(exchange, code) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for page in 1..=max_pages {
        let url = sina_mf_url(page, num, &daima);
        let raw = http_bytes_default(http, &url, &[], None)?;
        let text = String::from_utf8_lossy(&raw).trim().to_string();
        if text.is_empty() || text == "null" || text == "[]" {
            break;
        }
        let rows_val: Value = serde_json::from_str(&text).map_err(|e| format!("新浪资金流 JSON 解析失败（{symbol} p{page}）：{e}"))?;
        let Some(rows) = rows_val.as_array() else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        let mut reached_since = false;
        for r in rows {
            let d = py_str(r.get("opendate")).unwrap_or_default();
            if d.is_empty() || d.as_str() < since {
                reached_since = true;
                continue;
            }
            let chg = to_float(r.get("changeratio"));
            out.push(json!({
                "date": d,
                "code": code,
                "symbol": symbol,
                "close": to_float(r.get("trade")),
                "pct_chg": chg.map(|c| round6(c * 100.0)),
                "turnover": to_float(r.get("turnover")),
                "netamount": to_float(r.get("netamount")),
                "ratioamount": to_float(r.get("ratioamount")),
                "r0_net": to_float(r.get("r0_net")),
                "r0_ratio": to_float(r.get("r0_ratio")),
                "r0x_ratio": to_float(r.get("r0x_ratio")),
                "cnt_r0x_ratio": to_float(r.get("cnt_r0x_ratio")),
                "cate_ra": to_float(r.get("cate_ra")),
                "cate_na": to_float(r.get("cate_na")),
            }));
        }
        if reached_since || rows.len() < num {
            break;
        }
        sleep_secs(interval);
    }
    sleep_secs(interval);
    Ok(out)
}

/// 全市场资金流补采（对应原 `run_moneyflow`）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_moneyflow(
    http: &dyn Http,
    root: &Path,
    since: &str,
    num: usize,
    max_pages: usize,
    workers: usize,
    interval: f64,
    limit: usize,
    keep_jsonl: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let out_dir = root.join("ext_data").join("moneyflow");
    let tmp_dir = out_dir.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let master = load_master(root)?;
    let mut targets: Vec<(String, String, String)> = master
        .universe
        .into_iter()
        .filter(|(_, _, e)| e == "XSHG" || e == "XSHE" || e == "XBSE")
        .collect();
    if limit > 0 && targets.len() > limit {
        targets.truncate(limit);
    }
    log(
        progress,
        format!("moneyflow: {} 只（since={since} num={num} workers={workers}）", targets.len()),
    );
    let t0 = Instant::now();
    let total = targets.len();

    type Buckets = BTreeMap<String, Vec<Value>>;
    let (buckets, rows_total, failed): (Buckets, usize, Vec<(String, String)>) = if targets.is_empty() {
        (BTreeMap::new(), 0, Vec::new())
    } else {
        let idx = AtomicUsize::new(0);
        let (tx, rx) = mpsc::channel::<(String, Result<Vec<Value>, String>)>();
        let n_threads = workers.max(1).min(targets.len());
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                let tx = tx.clone();
                let targets_ref = &targets;
                let idx_ref = &idx;
                s.spawn(move || loop {
                    let i = idx_ref.fetch_add(1, Ordering::SeqCst);
                    if i >= targets_ref.len() {
                        break;
                    }
                    let (c, sy, ex) = &targets_ref[i];
                    let res = fetch_moneyflow_one(http, c, sy, ex, since, num, max_pages, interval);
                    if tx.send((sy.clone(), res)).is_err() {
                        break;
                    }
                });
            }
            drop(tx);
            let mut buckets: Buckets = BTreeMap::new();
            let mut rows_total = 0usize;
            let mut failed: Vec<(String, String)> = Vec::new();
            let mut done = 0usize;
            let mut last_log = Instant::now();
            for (symbol, res) in rx {
                match res {
                    Ok(recs) => {
                        for rec in recs {
                            let date = rec.get("date").and_then(|v| v.as_str()).unwrap_or("");
                            let key: String = date.chars().take(4).collect();
                            buckets.entry(key).or_default().push(rec);
                            rows_total += 1;
                        }
                    }
                    Err(e) => failed.push((symbol, truncate_chars(&e, 200))),
                }
                done += 1;
                if done % 250 == 0 || done == total {
                    let el = t0.elapsed().as_secs_f64();
                    log(
                        progress,
                        format!(
                            "moneyflow: {done}/{total} 行={rows_total} 失败={} 耗时={el:.0}s ({:.1} 只/s)",
                            failed.len(),
                            done as f64 / el.max(1e-9)
                        ),
                    );
                    last_log = Instant::now();
                }
            }
            let _ = last_log;
            (buckets, rows_total, failed)
        })
    };

    let mut files = 0usize;
    for (key, recs) in &buckets {
        let parquet = out_dir.join(format!("mf_daily_{key}.parquet"));
        let n = rows_to_parquet(&parquet, MF_COLUMNS, recs)?;
        files += 1;
        log(
            progress,
            format!("moneyflow: 写入 {} 行={n}", parquet.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()),
        );
    }
    if failed.is_empty() || !keep_jsonl {
        // 与 Python 一致：不保留中间 JSONL 时清理 _tmp（本实现直接写 parquet，不产生 jsonl）。
        if let Ok(rd) = std::fs::read_dir(&tmp_dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "jsonl").unwrap_or(false) {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let _ = std::fs::remove_dir(&tmp_dir);
    }
    log(
        progress,
        format!(
            "moneyflow 完成：{} 只 / {rows_total} 行 / {files} 个年文件 / 失败 {} / 耗时 {:.0}s",
            total,
            failed.len(),
            t0.elapsed().as_secs_f64()
        ),
    );
    if !failed.is_empty() {
        std::fs::create_dir_all(&out_dir).map_err(|e| format!("创建目录 {} 失败：{e}", out_dir.display()))?;
        let arr: Vec<Value> = failed
            .iter()
            .map(|(s, e)| json!({"symbol": s, "error": e}))
            .collect();
        let text = serde_json::to_string_pretty(&Value::Array(arr)).map_err(|e| e.to_string())?;
        std::fs::write(out_dir.join("mf_fails.json"), text).map_err(|e| format!("写 mf_fails.json 失败：{e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::testutil::*;

    #[test]
    fn daima_maps_exchanges() {
        assert_eq!(sina_daima("XSHG", "600000").as_deref(), Some("sh600000"));
        assert_eq!(sina_daima("XSHE", "000001").as_deref(), Some("sz000001"));
        assert_eq!(sina_daima("XBSE", "430047").as_deref(), Some("bj430047"));
        assert_eq!(sina_daima("XBJ", "430047"), None);
    }

    #[test]
    fn fetch_one_parses_rows_rounds_pct_and_stops_on_since() {
        let body = r#"[
            {"opendate":"2025-12-02","trade":"10.50","changeratio":0.00832562,"turnover":"0.0123","netamount":"82964400.69","ratioamount":"0.189199","r0_net":"123.4","r0_ratio":"0.5","r0x_ratio":"0.25","cnt_r0x_ratio":"0.1","cate_ra":"0.3","cate_na":"0.4"},
            {"opendate":"2025-11-01","trade":"9.00","changeratio":"-0.01"}
        ]"#;
        let http = FakeHttp::new().with(&sina_mf_url(1, 1000, "sz000001"), body);
        let recs = fetch_moneyflow_one(&http, "000001", "000001.XSHE", "XSHE", "2025-12-01", 1000, 6, 0.0).unwrap();
        assert_eq!(recs.len(), 1, "早于 since 的行应被丢弃");
        let r = &recs[0];
        assert_eq!(r["date"], "2025-12-02");
        assert_eq!(r["symbol"], "000001.XSHE");
        assert_eq!(r["code"], "000001");
        assert_eq!(r["close"].as_f64(), Some(10.5));
        assert_eq!(r["pct_chg"].as_f64(), Some(0.832562));
        assert_eq!(r["netamount"].as_f64(), Some(82964400.69));
        assert_eq!(r["r0_net"].as_f64(), Some(123.4));
        // 不足一页 + 遇到 since → 只请求 1 次
        assert_eq!(http.calls().len(), 1);
    }

    #[test]
    fn fetch_one_paginates_until_short_page_or_empty() {
        let p1 = r#"[{"opendate":"2025-12-02","trade":"10.5"},{"opendate":"2025-12-01","trade":"10.4"}]"#;
        let p2 = r#"[{"opendate":"2025-11-28","trade":"10.3"}]"#;
        let http = FakeHttp::new()
            .with(&sina_mf_url(1, 2, "sh600000"), p1)
            .with(&sina_mf_url(2, 2, "sh600000"), p2);
        // num=2：第 1 页满页且未触达 since → 翻第 2 页；第 2 页命中 since → 停止
        let recs = fetch_moneyflow_one(&http, "600000", "600000.XSHG", "XSHG", "2025-12-01", 2, 6, 0.0).unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(http.calls().len(), 2);

        // 第 2 页返回 [] → 停止并保留第 1 页结果
        let http2 = FakeHttp::new()
            .with(&sina_mf_url(1, 2, "sh600000"), p1)
            .with(&sina_mf_url(2, 2, "sh600000"), "[]");
        let recs2 = fetch_moneyflow_one(&http2, "600000", "600000.XSHG", "XSHG", "2025-01-01", 2, 6, 0.0).unwrap();
        assert_eq!(recs2.len(), 2);
        assert_eq!(http2.calls().len(), 2);

        // 网络错误：重试 3 次后返回 Err
        let http3 = FakeHttp::new().with_err(&sina_mf_url(1, 2, "sh600000"), "boom");
        // 用 0 退避避免测试等待
        let req = build_req(&sina_mf_url(1, 2, "sh600000"), &[], None, 25);
        let err = http_bytes(&http3, &req, 3, &[0.0, 0.0, 0.0]).unwrap_err();
        assert!(err.contains("请求失败（3 次）"), "{err}");
        assert_eq!(http3.calls().len(), 3, "应重试 3 次");
    }

    #[test]
    fn run_moneyflow_writes_year_parquet_and_failures() {
        let root = make_root("mf");
        // 按 symbol 排序后 XSHG/XSHE/XBSE 共 3 只（000001.XSHE、113052.XSHG、600000.XSHG）；limit=2 → 000001、113052
        let u1 = sina_mf_url(1, 1000, "sz000001");
        let u2 = sina_mf_url(1, 1000, "sh113052");
        let body1 = r#"[{"opendate":"2025-12-02","trade":"10.5","changeratio":0.01}]"#;
        let body2 = r#"[{"opendate":"2024-06-03","trade":"8.1","changeratio":-0.02}]"#;
        let http = FakeHttp::new()
            .with(&u1, body1)
            .with_prefix(&u2, body2);
        let mut lines: Vec<String> = Vec::new();
        let mut prog = |l: &str| lines.push(l.to_string());
        run_moneyflow(&http, &root, "2024-01-01", 1000, 6, 2, 0.0, 2, false, &mut prog).unwrap();
        let p2025 = root.join("ext_data/moneyflow/mf_daily_2025.parquet");
        let p2024 = root.join("ext_data/moneyflow/mf_daily_2024.parquet");
        assert!(p2025.is_file());
        assert!(p2024.is_file());
        let r = query_file(&p2025, "date, code, symbol, close, pct_chg");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0][0].as_deref(), Some("2025-12-02"));
        assert_eq!(r[0][1].as_deref(), Some("000001"));
        assert_eq!(r[0][3].as_deref(), Some("10.5"));
        assert_eq!(r[0][4].as_deref(), Some("1"));
        let r2 = query_file(&p2024, "date, code, pct_chg");
        assert_eq!(r2[0][0].as_deref(), Some("2024-06-03"));
        assert_eq!(r2[0][1].as_deref(), Some("113052"));
        assert_eq!(r2[0][2].as_deref(), Some("-2"));
        assert!(lines.iter().any(|l| l.contains("moneyflow 完成：2 只 / 2 行 / 2 个年文件")), "{lines:?}");
        // 无失败 → 不写 mf_fails.json
        assert!(!root.join("ext_data/moneyflow/mf_fails.json").exists());

        // 失败路径：写 mf_fails.json
        let root2 = make_root("mf2");
        let http2 = FakeHttp::new();
        let mut prog2 = |_: &str| {};
        run_moneyflow(&http2, &root2, "2025-01-01", 1000, 6, 1, 0.0, 1, false, &mut prog2).unwrap();
        let fails = std::fs::read_to_string(root2.join("ext_data/moneyflow/mf_fails.json")).unwrap();
        assert!(fails.contains("000001.XSHE") && fails.contains("FakeHttp"), "{fails}");
    }
}
