//! 扩展数据补采（原 `scripts/upstream_sync_ext.py`，t77 移植为 Rust）：
//! 可转债估值 `cb` / 可转债条款 `cb_terms` / 龙虎榜 `lhb` / 资金流 `moneyflow` / 北向 `north` / 关注度 `attention`。
//!
//! 用法（`qupstream ext --what cb|lhb|moneyflow|north|attention|cb_terms|all --data-root <DIR>`）：
//! - 数据落盘 `<data_root>/ext_data/` 下的 parquet（经 DuckDB `COPY ... (FORMAT PARQUET)` 写出，列类型显式声明）；
//! - 幂等增量：`cb` 从面板最大 `conv_value` 日期前推 10 天，`lhb` 从明细最大 `TRADE_DATE` 前推 3 天，
//!   `cb_terms` 的 adj_logs 只抓新债 / 下修中 / 超 7 天；
//! - 限速：新浪 0.3 s/请求（4 线程并发），东财 datacenter 0.6 s/请求（单线程），失败指数退避 2/4/8 s 共 3 次；
//! - 桌面端「数据管理 → 扩展数据源」直接调用 [`run_ext`]（后台线程 + 进度回调），不再依赖 Python。
//!
//! 本模块需要 `ddb` 特性（DuckDB 原生库，随 `qupstream` 默认特性编译）。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

pub mod attention;
pub mod cb;
pub mod cb_terms;
pub mod lhb;
pub mod moneyflow;
pub mod north;

pub(crate) use crate::ddb::value_ref_to_string;

pub(crate) const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) rustquant-ext-sync";
pub(crate) const DC_URL: &str = "https://datacenter-web.eastmoney.com/api/data/v1/get";
pub(crate) const DC_TOKEN: &str = "894050c76af8597a853f5b408b759f5d";
pub(crate) const EM_HEADERS: [(&str, &str); 2] = [
    ("Referer", "https://data.eastmoney.com/"),
    ("Accept", "application/json"),
];
pub(crate) const DEFAULT_BACKOFF: [f64; 3] = [2.0, 4.0, 8.0];
pub(crate) const DEFAULT_RETRIES: usize = 3;
pub(crate) const HTTP_TIMEOUT_SECS: u64 = 25;

/// 统一进度回调：每行形如 `[ext] ...`（与原 Python 脚本 stderr 输出一致）。
pub type Progress<'a> = &'a mut dyn FnMut(&str);

pub(crate) fn log(progress: &mut dyn FnMut(&str), msg: impl AsRef<str>) {
    progress(&format!("[ext] {}", msg.as_ref()));
}

// ==================== 采集选项 ====================

/// 采集范围（`--what`）：`all` / `cb` / `cb_terms` / `lhb` / `moneyflow` / `north` / `attention`。
pub fn normalize_what(s: &str) -> &'static str {
    match s.trim().to_ascii_lowercase().as_str() {
        "cb" => "cb",
        "cb_terms" => "cb_terms",
        "lhb" => "lhb",
        "moneyflow" => "moneyflow",
        "north" => "north",
        "attention" => "attention",
        _ => "all",
    }
}

#[derive(Clone, Debug)]
pub struct ExtOptions {
    pub what: String,
    pub data_root: PathBuf,
    pub since: String,
    pub until: String,
    pub workers: usize,
    pub interval: f64,
    pub dc_interval: f64,
    pub num: usize,
    pub max_pages: usize,
    pub limit: usize,
    pub snapshot_date: String,
    pub keep_jsonl: bool,
    pub full_adj: bool,
    pub adj_workers: usize,
}

impl ExtOptions {
    /// 与 Python argparse 默认值一致的选项（`what` + `data_root` 由调用方给定）。
    pub fn for_what(what: &str, data_root: PathBuf) -> Self {
        let today = today_str();
        Self {
            what: normalize_what(what).to_string(),
            data_root,
            since: String::new(),
            until: today.clone(),
            workers: 4,
            interval: 0.3,
            dc_interval: 0.6,
            num: 1000,
            max_pages: 6,
            limit: 0,
            snapshot_date: today,
            keep_jsonl: false,
            full_adj: false,
            adj_workers: 6,
        }
    }
}

/// 默认数据根：`RUSTQUANT_DATA_ROOT`，否则 `<workspace>/../行情/quant_data_v2`（原 `REPO.parent / 行情 / quant_data_v2`）。
pub fn default_data_root() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_DATA_ROOT") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    // 统一数据目录：数据根就是所选数据目录本身（.db_only 标记 + 分片库都在其中）。
    if let Some(data_dir) = qcore::unified_data_dir() {
        return data_dir;
    }
    let repo = qcore::workspace_root().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    repo.parent().map(|p| p.join("行情").join("quant_data_v2")).unwrap_or_else(|| PathBuf::from("行情/quant_data_v2"))
}

// ==================== 日期 ====================

/// 今日（东八区）`YYYY-MM-DD`。
pub fn today_str() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    qcore::format_date(qcore::ts_to_date((secs + 8 * 3600) * 1000))
}

/// `YYYY-MM-DD` 偏移 `delta` 天。
pub(crate) fn shift_days(date: &str, delta: i32) -> Option<String> {
    let d = qcore::parse_date(date)?;
    Some(qcore::format_date(d + delta))
}

/// `a - b` 的天数（解析失败返回 None）。
pub(crate) fn days_between(a: &str, b: &str) -> Option<i64> {
    Some((qcore::parse_date(a)? - qcore::parse_date(b)?) as i64)
}

// ==================== HTTP ====================

#[derive(Clone, Debug)]
pub struct HttpReq {
    pub post: bool,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout_secs: u64,
}

/// 可替换的 HTTP 传输层（生产用 [`ReqwestHttp`]，测试用内存假实现）。
pub trait Http: Sync {
    fn send(&self, req: &HttpReq) -> Result<Vec<u8>, String>;
}

/// reqwest blocking 实现。
pub struct ReqwestHttp {
    client: reqwest::blocking::Client,
}

impl ReqwestHttp {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?;
        Ok(Self { client })
    }
}

impl Http for ReqwestHttp {
    fn send(&self, req: &HttpReq) -> Result<Vec<u8>, String> {
        let mut b = if req.post {
            self.client.post(&req.url)
        } else {
            self.client.get(&req.url)
        };
        for (k, v) in &req.headers {
            b = b.header(k.as_str(), v.as_str());
        }
        if let Some(body) = &req.body {
            b = b.body(body.clone());
        }
        b = b.timeout(Duration::from_secs(req.timeout_secs.max(1)));
        let resp = b.send().map_err(|e| format!("网络错误：{e}"))?;
        let status = resp.status();
        let bytes = resp.bytes().map_err(|e| format!("读取响应失败：{e}"))?.to_vec();
        if !status.is_success() {
            let preview = truncate_chars(&String::from_utf8_lossy(&bytes), 160);
            return Err(format!("HTTP {}：{preview}", status.as_u16()));
        }
        Ok(bytes)
    }
}

/// 组装带默认头的请求（`User-Agent: UA`、`Accept: */*`，再覆盖调用方给出的头）。
pub(crate) fn build_req(url: &str, headers: &[(&str, &str)], body: Option<&[u8]>, timeout_secs: u64) -> HttpReq {
    let mut h: Vec<(String, String)> = vec![("User-Agent".into(), UA.into()), ("Accept".into(), "*/*".into())];
    for (k, v) in headers {
        if let Some(slot) = h.iter_mut().find(|(hk, _)| hk.eq_ignore_ascii_case(k)) {
            slot.1 = (*v).to_string();
        } else {
            h.push(((*k).to_string(), (*v).to_string()));
        }
    }
    HttpReq {
        post: body.is_some(),
        url: url.to_string(),
        headers: h,
        body: body.map(|b| b.to_vec()),
        timeout_secs,
    }
}

/// 带重试的字节请求：失败按 `backoff`（默认 2/4/8 s）指数退避，最多 `retries` 次。
pub fn http_bytes(http: &dyn Http, req: &HttpReq, retries: usize, backoff: &[f64]) -> Result<Vec<u8>, String> {
    let n = retries.max(1);
    let mut last = String::new();
    for attempt in 0..n {
        match http.send(req) {
            Ok(b) => return Ok(b),
            Err(e) => {
                last = e;
                if attempt + 1 < n {
                    let wait = backoff
                        .get(attempt)
                        .or_else(|| backoff.last())
                        .copied()
                        .unwrap_or(0.0);
                    if wait > 0.0 {
                        std::thread::sleep(Duration::from_secs_f64(wait));
                    }
                }
            }
        }
    }
    Err(format!("请求失败（{n} 次）{}: {last}", truncate_chars(&req.url, 160)))
}

/// 默认参数（25 s 超时、3 次重试、2/4/8 s 退避）的 GET/POST。
pub(crate) fn http_bytes_default(
    http: &dyn Http,
    url: &str,
    headers: &[(&str, &str)],
    data: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let req = build_req(url, headers, data, HTTP_TIMEOUT_SECS);
    http_bytes(http, &req, DEFAULT_RETRIES, &DEFAULT_BACKOFF)
}

pub(crate) fn parse_json(raw: &[u8]) -> Result<Value, String> {
    serde_json::from_str(&String::from_utf8_lossy(raw)).map_err(|e| format!("JSON 解析失败：{e}"))
}

pub(crate) fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect()
    }
}

/// 等价 Python `urllib.parse.urlencode`（unreserved 之外的字节全部 %XX 编码）。
pub(crate) fn url_encode_params(params: &[(&str, String)]) -> String {
    fn enc(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{:02X}", b)),
            }
        }
        out
    }
    params
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

pub(crate) fn sleep_secs(secs: f64) {
    if secs > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(secs));
    }
}

// ==================== JSON 值工具（对齐 Python 语义） ====================

pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `float(v)` 语义；None / "" / 不可解析 → None。
pub(crate) fn to_float(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Null => None,
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

/// Python `int(float(v))` 语义（NaN/inf → None）。
pub(crate) fn to_int(v: Option<&Value>) -> Option<i64> {
    let f = to_float(v)?;
    if !f.is_finite() {
        None
    } else {
        Some(f as i64)
    }
}

/// Python `str(v)`（null → None）。
pub(crate) fn py_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "True".into() } else { "False".into() }),
        other => Some(other.to_string()),
    }
}

/// Python `v or ""` 后 `str(...)`（null / "" / 0 / false → 空串）。
pub(crate) fn or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => py_str(Some(other)).unwrap_or_default(),
    }
}

/// Python `(r.get(key) or "")` 后再 `str`：等价于 [`or_empty`]。
pub(crate) fn get_or_empty(r: &Value, key: &str) -> String {
    or_empty(r.get(key))
}

/// Python `r.get(key)` 为真值才取 `str`，否则 None（`str(r.get(k) or "") or None`）。
pub(crate) fn or_empty_opt(r: &Value, key: &str) -> Option<String> {
    let s = get_or_empty(r, key);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Python `isinstance(v, str) and len(v) >= 10` → `v[:10]`。
pub(crate) fn date10(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if s.chars().count() >= 10 => Some(s.chars().take(10).collect()),
        _ => None,
    }
}

pub(crate) fn date10_key(r: &Value, key: &str) -> Option<String> {
    date10(r.get(key))
}

/// 集思录 `_num`：`'130%'` / `'15.340'` / `0.000` → float；空、`-`、`None`、`member` → None。
pub(crate) fn num(s: Option<&Value>) -> Option<f64> {
    let v = s?;
    let t = match v {
        Value::Null => return None,
        Value::String(x) => x.trim().replace('%', "").replace(',', ""),
        Value::Number(n) => n.to_string(),
        Value::Bool(_) => return None,
        other => other.to_string(),
    };
    if t.is_empty() || t == "-" || t == "None" || t == "member" {
        return None;
    }
    t.parse::<f64>().ok()
}

/// 按列类型把原始行规范化为白名单列（对应 Python `_norm_row`）。
pub(crate) fn norm_row(raw: &Value, columns: &[(&str, &str)], extra: &[(&str, Value)]) -> Value {
    let mut out = serde_json::Map::new();
    for (k, t) in columns {
        let v = raw.get(*k);
        let val = match *t {
            "DATE" => date10(v).map(Value::String).unwrap_or(Value::Null),
            "DOUBLE" => to_float(v).map(|x| serde_json::json!(x)).unwrap_or(Value::Null),
            "BIGINT" | "INTEGER" => to_int(v).map(|x| serde_json::json!(x)).unwrap_or(Value::Null),
            _ => match v {
                None | Some(Value::Null) => Value::Null,
                Some(other) => Value::String(py_str(Some(other)).unwrap_or_default()),
            },
        };
        out.insert((*k).to_string(), val);
    }
    for (k, v) in extra {
        out.insert((*k).to_string(), v.clone());
    }
    Value::Object(out)
}

pub(crate) fn empty_obj() -> Value {
    Value::Object(serde_json::Map::new())
}

// ==================== DuckDB 辅助 ====================

/// SQL 单引号字符串字面量。
pub(crate) fn sql_lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// 路径在 SQL 中的写法（反斜杠统一为 `/`，与原脚本 `_p()` 一致）。
pub(crate) fn p_sql(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

pub(crate) fn path_lit(path: &Path) -> String {
    sql_lit(&p_sql(path))
}

pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn db_err(e: duckdb::Error) -> String {
    format!("duckdb 错误：{e}")
}

/// 执行查询并把每行转成字符串列（NULL → None）。
pub(crate) fn duck_query(conn: &duckdb::Connection, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| format!("query failed: {e}"))?;
    let ncol = stmt.column_count();
    let mut rows = stmt.query([]).map_err(|e| format!("query failed: {e}"))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| format!("query failed: {e}"))? {
        let mut vals = Vec::with_capacity(ncol);
        for c in 0..ncol {
            let v = row.get_ref(c).map_err(|e| format!("读取第 {c} 列失败：{e}"))?;
            vals.push(value_ref_to_string(v));
        }
        out.push(vals);
    }
    Ok(out)
}

pub(crate) fn duck_exec(conn: &duckdb::Connection, sql: &str) -> Result<(), String> {
    conn.execute_batch(sql).map_err(|e| format!("query failed: {e}"))
}

/// 内存库中执行单值整数查询。
pub(crate) fn scalar_i64(conn: &duckdb::Connection, sql: &str) -> Result<Option<i64>, String> {
    let rows = duck_query(conn, sql)?;
    Ok(rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.as_deref())
        .and_then(|s| s.parse::<i64>().ok()))
}

pub(crate) fn scalar_str(conn: &duckdb::Connection, sql: &str) -> Result<Option<String>, String> {
    let rows = duck_query(conn, sql)?;
    Ok(rows.first().and_then(|r| r.first()).cloned().flatten())
}

fn append_tmp(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".tmp");
    PathBuf::from(s)
}

fn remove_wal(work: &Path) {
    let _ = std::fs::remove_file(work);
    let mut wal = work.as_os_str().to_os_string();
    wal.push(".wal");
    let _ = std::fs::remove_file(PathBuf::from(wal));
}

/// 原子替换：先写临时文件再改名（Windows 上先移除目标再改名，语义同 Python `os.replace`）。
pub(crate) fn replace_file(tmp: &Path, dest: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if dest.exists() {
            std::fs::remove_file(dest).map_err(|e| format!("替换 {} 失败（移除旧文件）：{e}", dest.display()))?;
        }
    }
    std::fs::rename(tmp, dest).map_err(|e| format!("替换 {} 失败：{e}", dest.display()))
}

/// 清洗并打开一个临时 DuckDB 工作库（先删除旧文件与 `.wal`）。
pub(crate) fn open_work_db(work: &Path) -> Result<duckdb::Connection, String> {
    remove_wal(work);
    if let Some(parent) = work.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
    }
    duckdb::Connection::open(work).map_err(|e| format!("打开临时库 {} 失败：{e}", work.display()))
}

pub(crate) fn close_work_db(conn: duckdb::Connection, work: &Path) {
    drop(conn);
    remove_wal(work);
}

fn sql_literal(ty: &str, v: &Value) -> String {
    if matches!(v, Value::Null) {
        return "NULL".into();
    }
    match ty {
        "DATE" => match date10(Some(v)) {
            Some(d) if qcore::parse_date(&d).is_some() => format!("DATE '{d}'"),
            _ => "NULL".into(),
        },
        "DOUBLE" => match to_float(Some(v)) {
            Some(x) if x.is_finite() => format!("{x:?}"),
            _ => "NULL".into(),
        },
        "BIGINT" | "INTEGER" => match to_int(Some(v)) {
            Some(x) => x.to_string(),
            None => "NULL".into(),
        },
        "BOOLEAN" => {
            if truthy(v) {
                "TRUE".into()
            } else {
                "FALSE".into()
            }
        }
        _ => match py_str(Some(v)) {
            Some(s) => sql_lit(&s),
            None => "NULL".into(),
        },
    }
}

/// 把行写成带显式列类型的 parquet（原子替换）；空行返回 0 且不创建文件。
/// 等价原 Python `jsonl_to_parquet`（JSONL → `read_json(columns={...})` → `COPY ... (FORMAT PARQUET)`）。
pub(crate) fn rows_to_parquet(parquet: &Path, columns: &[(&str, &str)], rows: &[Value]) -> Result<i64, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    if let Some(parent) = parquet.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
    }
    let conn = duckdb::Connection::open_in_memory().map_err(db_err)?;
    let cols_sql = columns
        .iter()
        .map(|(k, t)| format!("{} {}", quote_ident(k), t))
        .collect::<Vec<_>>()
        .join(", ");
    duck_exec(&conn, &format!("CREATE TABLE t ({cols_sql})"))?;
    for chunk in rows.chunks(200) {
        let vals = chunk
            .iter()
            .map(|r| {
                let cells: Vec<String> = columns
                    .iter()
                    .map(|(k, t)| sql_literal(t, r.get(*k).unwrap_or(&Value::Null)))
                    .collect();
                format!("({})", cells.join(","))
            })
            .collect::<Vec<_>>()
            .join(",");
        duck_exec(&conn, &format!("INSERT INTO t VALUES {vals}"))?;
    }
    let tmp = append_tmp(parquet);
    duck_exec(&conn, &format!("COPY t TO {} (FORMAT PARQUET)", path_lit(&tmp)))?;
    drop(conn);
    replace_file(&tmp, parquet)?;
    let conn2 = duckdb::Connection::open_in_memory().map_err(db_err)?;
    let n = scalar_i64(&conn2, &format!("SELECT COUNT(*) FROM read_parquet({})", path_lit(parquet)))?.unwrap_or(0);
    Ok(n)
}

/// 读取 parquet 表的所有行（按列名 → JSON 值，按列类型还原），用于读取旧 `cb_adjust_logs.parquet`。
pub(crate) fn read_parquet_rows(parquet: &Path, columns: &[(&str, &str)]) -> Result<Vec<Value>, String> {
    let conn = duckdb::Connection::open_in_memory().map_err(db_err)?;
    let cols_sql = columns.iter().map(|(c, _)| quote_ident(c)).collect::<Vec<_>>().join(", ");
    let rows = duck_query(&conn, &format!("SELECT {cols_sql} FROM read_parquet({})", path_lit(parquet)))?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let mut m = serde_json::Map::new();
        for (i, (k, t)) in columns.iter().enumerate() {
            let cell = r.get(i).and_then(|v| v.clone());
            let val = match (cell, *t) {
                (None, _) => Value::Null,
                (Some(s), "DOUBLE") => s.parse::<f64>().map(|x| serde_json::json!(x)).unwrap_or(Value::Null),
                (Some(s), "BIGINT") | (Some(s), "INTEGER") => s.parse::<i64>().map(|x| serde_json::json!(x)).unwrap_or(Value::Null),
                (Some(s), _) => Value::String(s),
            };
            m.insert((*k).to_string(), val);
        }
        out.push(Value::Object(m));
    }
    Ok(out)
}

/// 简单的 JSONL 分桶器（按 key 写 `<prefix>_<key>.jsonl`，供调试保留中间结果时使用）。
pub(crate) struct JsonlBuckets {
    tmp_dir: PathBuf,
    prefix: String,
    pub counts: BTreeMap<String, i64>,
}

impl JsonlBuckets {
    pub fn new(tmp_dir: &Path, prefix: &str) -> Result<Self, String> {
        std::fs::create_dir_all(tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
        Ok(Self {
            tmp_dir: tmp_dir.to_path_buf(),
            prefix: prefix.to_string(),
            counts: BTreeMap::new(),
        })
    }

    pub fn path(&self, key: &str) -> PathBuf {
        self.tmp_dir.join(format!("{}_{}.jsonl", self.prefix, key))
    }

    pub fn write(&mut self, key: &str, obj: &Value) -> Result<(), String> {
        let p = self.path(key);
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| format!("写 {} 失败：{e}", p.display()))?;
        writeln!(f, "{obj}").map_err(|e| format!("写 {} 失败：{e}", p.display()))?;
        *self.counts.entry(key.to_string()).or_insert(0) += 1;
        Ok(())
    }
}

// ==================== 证券主表 ====================

pub(crate) struct Master {
    /// `[(code, symbol, exchange)]`（已剔除北交所等非 A 股代码，见 `load_master`）。
    pub universe: Vec<(String, String, String)>,
    /// `code -> (symbol, name)`（含全部代码，不剔除）。
    pub by_code: BTreeMap<String, (String, String)>,
}

/// 读取 `reference/securities_master.parquet`（对应原 `load_master`）。
pub(crate) fn load_master(root: &Path) -> Result<Master, String> {
    let master = root.join("reference").join("securities_master.parquet");
    let conn = duckdb::Connection::open_in_memory().map_err(db_err)?;
    let rows = duck_query(
        &conn,
        &format!(
            "SELECT code, symbol, exchange, name_latest FROM read_parquet({}) ORDER BY symbol",
            path_lit(&master)
        ),
    )?;
    let mut universe = Vec::with_capacity(rows.len());
    let mut by_code = BTreeMap::new();
    for r in rows {
        let code = r.first().cloned().flatten().unwrap_or_default();
        let symbol = r.get(1).cloned().flatten().unwrap_or_default();
        let exchange = r.get(2).cloned().flatten().unwrap_or_default();
        let name = r.get(3).cloned().flatten().unwrap_or_default();
        by_code.insert(code.clone(), (symbol.clone(), name));
        if exchange != "XSHE" && code.starts_with("200") {
            continue;
        }
        universe.push((code, symbol, exchange));
    }
    Ok(Master { universe, by_code })
}

// ==================== 东财 datacenter ====================

/// 东财 datacenter 单页（原 `dc_page`）：返回 `(rows, pages, count)`；接口提示「为空」或 code=9201 视为无数据。
#[allow(clippy::too_many_arguments)]
pub(crate) fn dc_page(
    http: &dyn Http,
    report: &str,
    filt: &str,
    page: u32,
    page_size: u32,
    sort_cols: &str,
    sort_types: &str,
    interval: f64,
) -> Result<(Vec<Value>, u32, u64), String> {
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
    let url = format!("{DC_URL}?{}", url_encode_params(&params));
    let raw = http_bytes_default(http, &url, &EM_HEADERS, None)?;
    sleep_secs(interval);
    let d = parse_json(&raw)?;
    if !d.get("success").map(truthy).unwrap_or(false) {
        let msg = or_empty(d.get("message"));
        let code = d.get("code");
        let code_9201 = code.and_then(|v| v.as_i64()) == Some(9201);
        if msg.contains("为空") || code_9201 {
            return Ok((Vec::new(), 0, 0));
        }
        let code_text = py_str(code).unwrap_or_else(|| "None".into());
        return Err(format!("东财 {report} 查询失败: {msg} (code={code_text})"));
    }
    let result = d.get("result").cloned().unwrap_or(Value::Null);
    let data: Vec<Value> = result
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let pages = to_int(result.get("pages")).unwrap_or(0).max(0) as u32;
    let count = to_int(result.get("count")).unwrap_or(0).max(0) as u64;
    Ok((data, pages, count))
}

/// 东财 datacenter 全量分页（原 `dc_fetch_all`）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn dc_fetch_all(
    http: &dyn Http,
    report: &str,
    filt: &str,
    sort_cols: &str,
    sort_types: &str,
    page_size: u32,
    interval: f64,
    label: &str,
    progress: &mut dyn FnMut(&str),
) -> Result<Vec<Value>, String> {
    let (rows, pages, count) = dc_page(http, report, filt, 1, page_size, sort_cols, sort_types, interval)?;
    let mut out = rows;
    if pages > 1 {
        for p in 2..=pages {
            let (r2, _, _) = dc_page(http, report, filt, p, page_size, sort_cols, sort_types, interval)?;
            out.extend(r2);
            if p % 25 == 0 || p == pages {
                log(progress, format!("  {label}: page {p}/{pages} rows={}", out.len()));
            }
        }
    }
    if count > 0 && out.len() as u64 != count {
        log(
            progress,
            format!("  {label}: 警告 抓到 {} 行 != 接口 count {count}（抓取期间数据可能有更新）", out.len()),
        );
    }
    Ok(out)
}

/// 北向等接口用的固定排序单页查询（原 `dc_get`：不校验 success，由调用方读取 `result`）。
pub(crate) fn dc_get(http: &dyn Http, report: &str, filt: &str, page: u32) -> Result<Value, String> {
    let mut params: Vec<(&str, String)> = vec![
        ("reportName", report.to_string()),
        ("columns", "ALL".to_string()),
        ("pageNumber", page.to_string()),
        ("pageSize", "500".to_string()),
        ("sortColumns", "TRADE_DATE".to_string()),
        ("sortTypes", "-1".to_string()),
        ("source", "WEB".to_string()),
        ("token", DC_TOKEN.to_string()),
    ];
    if !filt.is_empty() {
        params.push(("filter", filt.to_string()));
    }
    let url = format!("{DC_URL}?{}", url_encode_params(&params));
    let raw = http_bytes_default(http, &url, &EM_HEADERS, None)?;
    parse_json(&raw)
}

// ==================== 入口 ====================

/// 执行扩展数据采集（生产 HTTP）。桌面端在后台线程调用，`progress` 逐行回调 `[ext] ...`。
pub fn run_ext(opts: &ExtOptions, progress: &mut dyn FnMut(&str)) -> Result<(), String> {
    let http = ReqwestHttp::new()?;
    run_ext_with(opts, &http, progress)
}

/// 可注入 HTTP 的执行入口（离线单测用）。
pub fn run_ext_with(opts: &ExtOptions, http: &dyn Http, progress: &mut dyn FnMut(&str)) -> Result<(), String> {
    let root = opts.data_root.clone();
    if !root.join("reference").join("securities_master.parquet").is_file() {
        return Err(format!(
            "数据根目录无效（缺 reference/securities_master.parquet）：{}",
            root.display()
        ));
    }
    let what = normalize_what(&opts.what);
    let since = opts.since.trim().to_string();
    let until = if opts.until.trim().is_empty() { today_str() } else { opts.until.trim().to_string() };
    let t0 = Instant::now();
    if what == "cb" || what == "all" {
        cb::run_cb(http, &root, &since, &until, opts.dc_interval, opts.keep_jsonl, progress)?;
    }
    if what == "cb_terms" || what == "all" {
        cb_terms::run_cb_terms(
            http,
            &root,
            &until,
            opts.dc_interval,
            opts.keep_jsonl,
            opts.full_adj,
            opts.adj_workers.max(1),
            progress,
        )?;
    }
    if what == "lhb" || what == "all" {
        lhb::run_lhb(http, &root, &since, &until, opts.dc_interval, opts.keep_jsonl, progress)?;
    }
    if what == "moneyflow" || what == "all" {
        let s = if since.is_empty() { "2025-12-01".to_string() } else { since.clone() };
        moneyflow::run_moneyflow(
            http,
            &root,
            &s,
            opts.num,
            opts.max_pages,
            opts.workers.max(1),
            opts.interval,
            opts.limit,
            opts.keep_jsonl,
            progress,
        )?;
    }
    if what == "north" || what == "all" {
        let s = if since.is_empty() { "2014-11-17".to_string() } else { since.clone() };
        north::run_north(http, &root, &s, opts.dc_interval, opts.keep_jsonl, progress)?;
    }
    if what == "attention" || what == "all" {
        let snap = if opts.snapshot_date.trim().is_empty() { today_str() } else { opts.snapshot_date.trim().to_string() };
        attention::run_attention(http, &root, &snap, opts.keep_jsonl, progress)?;
    }
    if what == "all" {
        log(progress, format!("all 完成：耗时 {:.1}s", t0.elapsed().as_secs_f64()));
    }
    Ok(())
}

fn usage() -> String {
    [
        "qupstream ext — ext_data 扩展数据补采（可转债估值 / 条款 / 龙虎榜 / 资金流 / 北向 / 关注度）",
        "",
        "用法：qupstream ext [--what cb|cb_terms|lhb|moneyflow|north|attention|all] [--data-root DIR]",
        "                    [--since YYYY-MM-DD] [--until YYYY-MM-DD] [--workers N] [--interval SEC]",
        "                    [--dc-interval SEC] [--num N] [--max-pages N] [--limit N]",
        "                    [--snapshot-date YYYY-MM-DD] [--keep-jsonl] [--full-adj] [--adj-workers N]",
    ]
    .join("\n")
}

fn parse_args(args: &[String]) -> Result<(ExtOptions, bool), String> {
    let mut o = ExtOptions::for_what("all", default_data_root());
    let mut help = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut take = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("参数 {name} 缺少取值"))
        };
        match a {
            "--what" => o.what = take(&mut i, a)?,
            "--data-root" => o.data_root = PathBuf::from(take(&mut i, a)?),
            "--since" => o.since = take(&mut i, a)?,
            "--until" => o.until = take(&mut i, a)?,
            "--workers" => o.workers = take(&mut i, a)?.parse().map_err(|_| format!("--workers 非整数"))?,
            "--interval" => o.interval = take(&mut i, a)?.parse().map_err(|_| format!("--interval 非数值"))?,
            "--dc-interval" => o.dc_interval = take(&mut i, a)?.parse().map_err(|_| format!("--dc-interval 非数值"))?,
            "--num" => o.num = take(&mut i, a)?.parse().map_err(|_| format!("--num 非整数"))?,
            "--max-pages" => o.max_pages = take(&mut i, a)?.parse().map_err(|_| format!("--max-pages 非整数"))?,
            "--limit" => o.limit = take(&mut i, a)?.parse().map_err(|_| format!("--limit 非整数"))?,
            "--snapshot-date" => o.snapshot_date = take(&mut i, a)?,
            "--keep-jsonl" => o.keep_jsonl = true,
            "--full-adj" => o.full_adj = true,
            "--adj-workers" => o.adj_workers = take(&mut i, a)?.parse().map_err(|_| format!("--adj-workers 非整数"))?,
            "--help" | "-h" => help = true,
            other => return Err(format!("未知参数 {other}")),
        }
        i += 1;
    }
    Ok((o, help))
}

/// CLI：`qupstream ext ...`。返回退出码（0 成功 / 2 参数错误或数据根目录无效），运行失败返回 Err（退出码 1）。
pub fn run_ext_cli(args: &[String]) -> Result<u8, String> {
    let mut progress = |line: &str| {
        let _ = writeln!(std::io::stderr(), "{line}");
    };
    let (opts, help) = match parse_args(args) {
        Ok(v) => v,
        Err(e) => {
            log(&mut progress, format!("参数错误：{e}"));
            return Ok(2);
        }
    };
    if help {
        log(&mut progress, usage());
        return Ok(0);
    }
    if !opts.data_root.join("reference").join("securities_master.parquet").is_file() {
        log(
            &mut progress,
            format!("数据根目录无效（缺 reference/securities_master.parquet）：{}", opts.data_root.display()),
        );
        return Ok(2);
    }
    log(&mut progress, format!("data_root={}", opts.data_root.display()));
    run_ext_with(&opts, &ReqwestHttp::new()?, &mut progress)?;
    Ok(0)
}

// ==================== 单测共用工具 ====================

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 内存假 HTTP：按完整 URL 精确匹配（POST 与 GET 共用同一张表）。
    pub struct FakeHttp {
        pub responses: HashMap<String, Result<Vec<u8>, String>>,
        pub calls: std::sync::Mutex<Vec<HttpReq>>,
    }

    impl FakeHttp {
        pub fn new() -> Self {
            Self {
                responses: HashMap::new(),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
        pub fn with(mut self, url: &str, body: &str) -> Self {
            self.responses.insert(url.to_string(), Ok(body.as_bytes().to_vec()));
            self
        }
        pub fn with_err(mut self, url: &str, err: &str) -> Self {
            self.responses.insert(url.to_string(), Err(err.to_string()));
            self
        }
        /// 以 URL 前缀匹配（用于带查询串的东财/新浪请求）。
        pub fn with_prefix(mut self, prefix: &str, body: &str) -> Self {
            self.responses.insert(format!("PREFIX:{prefix}"), Ok(body.as_bytes().to_vec()));
            self
        }
        pub fn calls(&self) -> Vec<HttpReq> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Http for FakeHttp {
        fn send(&self, req: &HttpReq) -> Result<Vec<u8>, String> {
            self.calls.lock().unwrap().push(req.clone());
            if let Some(r) = self.responses.get(&req.url) {
                return r.clone();
            }
            let mut best: Option<(&str, &Result<Vec<u8>, String>)> = None;
            for (k, v) in &self.responses {
                if let Some(prefix) = k.strip_prefix("PREFIX:") {
                    if req.url.starts_with(prefix) {
                        match best {
                            Some((bk, _)) if bk.len() >= prefix.len() => {}
                            _ => best = Some((prefix, v)),
                        }
                    }
                }
            }
            match best {
                Some((_, v)) => v.clone(),
                None => Err(format!("FakeHttp 未配置该 URL：{}", req.url)),
            }
        }
    }

    pub fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!(
            "qupstream_ext_{tag}_{}_{}",
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 建一个最小数据根（`reference/securities_master.parquet` + 若干目录）。
    pub fn make_root(tag: &str) -> PathBuf {
        let root = temp_dir(tag);
        std::fs::create_dir_all(root.join("reference")).unwrap();
        let conn = duckdb::Connection::open_in_memory().unwrap();
        duck_exec(
            &conn,
            &format!(
                "COPY (SELECT * FROM (VALUES ('000001','000001.XSHE','XSHE','平安银行'), ('600000','600000.XSHG','XSHG','浦发银行'), ('200011','200011.XSHE','XSHE','深物业B'), ('430047','430047.XBNQ','XBJ','诺思兰德'), ('113052','113052.XSHG','XSHG','兴业转债')) t(code, symbol, exchange, name_latest)) TO {} (FORMAT PARQUET)",
                path_lit(&root.join("reference").join("securities_master.parquet"))
            ),
        )
        .unwrap();
        root
    }

    pub fn query_file(parquet: &Path, sql_select: &str) -> Vec<Vec<Option<String>>> {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let sql = match sql_select.split_once(" ORDER BY ") {
            Some((cols, tail)) => {
                format!("SELECT {cols} FROM read_parquet({}) ORDER BY {tail}", path_lit(parquet))
            }
            None => format!("SELECT {sql_select} FROM read_parquet({})", path_lit(parquet)),
        };
        duck_query(&conn, &sql).unwrap()
    }

    /// 构造东财 datacenter 查询 URL（与 `dc_page` 完全一致，供假 HTTP 精确匹配）。
    #[allow(clippy::too_many_arguments)]
    pub fn dc_url(report: &str, filt: &str, page: u32, page_size: u32, sort_cols: &str, sort_types: &str) -> String {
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

    /// 构造北向等 `dc_get` 风格的 URL（固定排序 TRADE_DATE/-1、pageSize=500）。
    pub fn dc_get_url(report: &str, filt: &str, page: u32) -> String {
        let mut params: Vec<(&str, String)> = vec![
            ("reportName", report.to_string()),
            ("columns", "ALL".to_string()),
            ("pageNumber", page.to_string()),
            ("pageSize", "500".to_string()),
            ("sortColumns", "TRADE_DATE".to_string()),
            ("sortTypes", "-1".to_string()),
            ("source", "WEB".to_string()),
            ("token", DC_TOKEN.to_string()),
        ];
        if !filt.is_empty() {
            params.push(("filter", filt.to_string()));
        }
        format!("{DC_URL}?{}", url_encode_params(&params))
    }
}
