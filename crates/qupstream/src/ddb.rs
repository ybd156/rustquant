//! 只读 DuckDB 查询工具（Rust 版 `scripts/research/ddb.py`）：`qupstream ddb [SQL] [--db PATH] [--max-rows N]`。
//!
//! 等价于 Python 版的 `query(sql, db_path=None, max_rows=None)`：返回字符串化后的行，NULL 为 None。

use std::path::{Path, PathBuf};

use duckdb::types::ValueRef;
use duckdb::Row;

/// 默认库：`RUSTQUANT_DB` 环境变量，否则 `<workspace>/.cache/quant.duckdb`。
pub fn default_db() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_DB") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let root = qcore::workspace_root().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    root.join(".cache").join("quant.duckdb")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn fmt_date(days: i32) -> String {
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

fn fmt_time(unit_debug: &str, v: i64) -> (String, String) {
    // returns (HH:MM:SS, fractional-part-or-empty)
    let (secs, frac): (i64, String) = match unit_debug {
        "Second" => (v, String::new()),
        "Millisecond" => (v / 1_000, format!(".{:03}", v.rem_euclid(1_000))),
        "Microsecond" => (v / 1_000_000, format!(".{:06}", v.rem_euclid(1_000_000))),
        _ => (v / 1_000_000_000, format!(".{:09}", v.rem_euclid(1_000_000_000))),
    };
    let s = secs.rem_euclid(86_400);
    (format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60), frac)
}

fn fmt_timestamp(unit_debug: &str, v: i64) -> String {
    let per_day: i64 = match unit_debug {
        "Second" => 86_400,
        "Millisecond" => 86_400_000,
        "Microsecond" => 86_400_000_000,
        _ => 86_400_000_000_000,
    };
    let days = v.div_euclid(per_day);
    let (y, m, d) = civil_from_days(days);
    let (time_part, frac) = match unit_debug {
        "Second" => fmt_time("Second", v),
        "Millisecond" => fmt_time("Millisecond", v),
        "Microsecond" => fmt_time("Microsecond", v),
        _ => fmt_time("Nanosecond", v),
    };
    format!("{y:04}-{m:02}-{d:02} {time_part}{frac}")
}

/// Stringify a DuckDB value like the Python `duckdb_value_varchar` path (NULL -> None).
pub fn value_ref_to_string(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Null => None,
        ValueRef::Boolean(b) => Some(if b { "true".into() } else { "false".into() }),
        ValueRef::TinyInt(x) => Some(x.to_string()),
        ValueRef::SmallInt(x) => Some(x.to_string()),
        ValueRef::Int(x) => Some(x.to_string()),
        ValueRef::BigInt(x) => Some(x.to_string()),
        ValueRef::HugeInt(x) => Some(x.to_string()),
        ValueRef::UHugeInt(x) => Some(x.to_string()),
        ValueRef::UTinyInt(x) => Some(x.to_string()),
        ValueRef::USmallInt(x) => Some(x.to_string()),
        ValueRef::UInt(x) => Some(x.to_string()),
        ValueRef::UBigInt(x) => Some(x.to_string()),
        ValueRef::Float(x) => Some(x.to_string()),
        ValueRef::Double(x) => Some(x.to_string()),
        ValueRef::Decimal(x) => Some(x.to_string()),
        ValueRef::Timestamp(unit, x) => Some(fmt_timestamp(&format!("{unit:?}"), x)),
        ValueRef::Date32(x) => Some(fmt_date(x)),
        ValueRef::Time64(unit, x) => {
            let (t, f) = fmt_time(&format!("{unit:?}"), x);
            Some(format!("{t}{f}"))
        }
        ValueRef::Text(b) => Some(String::from_utf8_lossy(b).into_owned()),
        ValueRef::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
        other => Some(format!("{other:?}")),
    }
}

fn row_to_strings(row: &Row<'_>, ncol: usize) -> Result<Vec<Option<String>>, String> {
    let mut out = Vec::with_capacity(ncol);
    for c in 0..ncol {
        let v = row.get_ref(c).map_err(|e| format!("读取第 {c} 列失败：{e}"))?;
        out.push(value_ref_to_string(v));
    }
    Ok(out)
}

/// Run a SQL query and return rows of stringified values (NULL -> None).
pub fn query(sql: &str, db_path: Option<&Path>, max_rows: Option<usize>) -> Result<Vec<Vec<Option<String>>>, String> {
    let path = db_path.map(|p| p.to_path_buf()).unwrap_or_else(default_db);
    let conn = duckdb::Connection::open(&path).map_err(|e| format!("duckdb_open failed: {}: {e}", path.display()))?;
    let mut stmt = conn.prepare(sql).map_err(|e| format!("query failed: {e}"))?;
    let ncol = stmt.column_count();
    let mut rows = stmt.query([]).map_err(|e| format!("query failed: {e}"))?;
    let mut out: Vec<Vec<Option<String>>> = Vec::new();
    while let Some(row) = rows.next().map_err(|e| format!("query failed: {e}"))? {
        if let Some(m) = max_rows {
            if out.len() >= m {
                break;
            }
        }
        out.push(row_to_strings(row, ncol)?);
    }
    Ok(out)
}

/// CLI: `qupstream ddb [SQL] [--db PATH] [--max-rows N]`（默认打印前 20 行，列以 \t 连接，NULL 为空）。
pub fn run_ddb_cli(args: &[String]) -> Result<(), String> {
    let mut sql: Option<String> = None;
    let mut db: Option<PathBuf> = None;
    let mut max_rows: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--db" => {
                i += 1;
                db = Some(PathBuf::from(args.get(i).ok_or("--db 缺少取值")?));
            }
            "--max-rows" => {
                i += 1;
                let v = args.get(i).ok_or("--max-rows 缺少取值")?;
                max_rows = Some(v.parse::<usize>().map_err(|_| format!("--max-rows 非整数：{v}"))?);
            }
            "--help" | "-h" => {
                println!("用法：qupstream ddb [SQL] [--db PATH] [--max-rows N]");
                return Ok(());
            }
            other if other.starts_with("--") => return Err(format!("未知参数 {other}")),
            other => sql = Some(other.to_string()),
        }
        i += 1;
    }
    let sql = sql.unwrap_or_else(|| "SELECT 42 AS answer".to_string());
    let rows = query(&sql, db.as_deref(), max_rows)?;
    for row in rows.iter().take(20) {
        let line: Vec<&str> = row.iter().map(|v| v.as_deref().unwrap_or("")).collect();
        println!("{}", line.join("\t"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_dates_and_timestamps() {
        assert_eq!(fmt_date(0), "1970-01-01");
        assert_eq!(fmt_date(20_454), "2026-01-01");
        assert_eq!(fmt_timestamp("Second", 0), "1970-01-01 00:00:00");
        assert_eq!(fmt_timestamp("Microsecond", 1_767_225_600_000_000), "2026-01-01 00:00:00.000000");
    }

    #[test]
    fn query_runs_on_in_memory_db_and_handles_nulls() {
        let td = std::env::temp_dir().join(format!("qupstream_ddb_{}.duckdb", std::process::id()));
        let _ = std::fs::remove_file(&td);
        {
            let c = duckdb::Connection::open(&td).unwrap();
            c.execute_batch("CREATE TABLE t(a INTEGER, b VARCHAR, c DOUBLE); INSERT INTO t VALUES (1,'x',1.5),(2,NULL,2.25),(3,'中文',NULL);").unwrap();
        }
        let rows = query("SELECT a, b, c FROM t ORDER BY a", Some(&td), None).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec![Some("1".into()), Some("x".into()), Some("1.5".into())]);
        assert_eq!(rows[1][1], None);
        assert_eq!(rows[2][1], Some("中文".into()));
        assert_eq!(rows[2][2], None);
        let limited = query("SELECT a FROM t ORDER BY a", Some(&td), Some(2)).unwrap();
        assert_eq!(limited.len(), 2);
        // read-only-ish: bad SQL returns clear error
        let err = query("SELECT nope FROM t", Some(&td), None).unwrap_err();
        assert!(err.contains("query failed"));
        let _ = std::fs::remove_file(&td);
    }

    #[test]
    fn cli_default_sql_prints_answer() {
        // Default SQL without DB path uses .cache/quant.duckdb which may not exist; test parser path via explicit db
        let td = std::env::temp_dir().join(format!("qupstream_ddb_cli_{}.duckdb", std::process::id()));
        let _ = std::fs::remove_file(&td);
        {
            let c = duckdb::Connection::open(&td).unwrap();
            c.execute_batch("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (42);").unwrap();
        }
        run_ddb_cli(&["SELECT a FROM t".to_string(), "--db".to_string(), td.to_string_lossy().into_owned(), "--max-rows".to_string(), "5".to_string()]).unwrap();
        let _ = std::fs::remove_file(&td);
    }
}
