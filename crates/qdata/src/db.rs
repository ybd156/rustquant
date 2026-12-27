//! DuckDB 本地列式缓存库（从 quant_data_v2 原始 Parquet 派生，原始数据只读不写）。
//!
//! 设计目标：
//! - 性能：向量化扫描 + Arrow 零拷贝导出，载入全市场 4~5 年日线约 1 秒内；
//! - 占用少：列式 + 压缩（date/sym 排序后压缩率很高），单文件；
//! - 容易迁移：单个 `.duckdb` 文件，可整体拷贝；也可随时从原始 Parquet 重建（几秒）；
//! - 增量：按源文件 (size, mtime) 指纹只重导变化的年份/表。
//!
//! 默认路径：`<rustquant>/.cache/quant.duckdb`（可用环境变量 `RUSTQUANT_DB` 覆盖）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use duckdb::arrow::array::{Array, Float64Array, Int32Array};
use duckdb::arrow::record_batch::RecordBatch;
use duckdb::Connection;
use qcore::{Date, Limit};

use crate::Store;

/// 库结构版本；变化时整库重建。
pub const SCHEMA_VERSION: &str = "1";

const TABLES: &[&str] = &[
    "meta",
    "source_files",
    "symbols",
    "master",
    "daily",
    "limits",
    "mv",
    "st",
    "adj",
    "index_daily",
    "calendar",
];

const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS meta(k VARCHAR PRIMARY KEY, v VARCHAR);
CREATE TABLE IF NOT EXISTS source_files(path VARCHAR PRIMARY KEY, size BIGINT, mtime BIGINT);
CREATE TABLE IF NOT EXISTS symbols(sym INTEGER PRIMARY KEY, symbol VARCHAR);
CREATE TABLE IF NOT EXISTS master(symbol VARCHAR PRIMARY KEY, list_date INTEGER, delist_date INTEGER);
CREATE TABLE IF NOT EXISTS daily(date INTEGER, sym INTEGER, open DOUBLE, high DOUBLE, low DOUBLE, close DOUBLE, volume DOUBLE, amount DOUBLE);
CREATE TABLE IF NOT EXISTS limits(date INTEGER, sym INTEGER, up DOUBLE, down DOUBLE);
CREATE TABLE IF NOT EXISTS mv(date INTEGER, sym INTEGER, total_mv DOUBLE);
CREATE TABLE IF NOT EXISTS st(sym INTEGER, start_date INTEGER, end_date INTEGER);
CREATE TABLE IF NOT EXISTS adj(sym INTEGER, date INTEGER, factor DOUBLE);
CREATE TABLE IF NOT EXISTS index_daily(code VARCHAR, date INTEGER, close DOUBLE);
CREATE TABLE IF NOT EXISTS calendar(date INTEGER);
"#;

/// 默认数据库路径（`RUSTQUANT_DB` 优先）。
///
/// 与启动目录无关：只要能从工作目录、程序目录或数据目录定位到 rustquant 工作区，
/// 缓存库就固定落在 `<工作区>/.cache/quant.duckdb`，避免双击 exe 时另建一份缓存。
pub fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_DB") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(ws) = qcore::workspace_root() {
        return ws.join(".cache").join("quant.duckdb");
    }
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("RustQuant").join("quant.duckdb");
    }
    std::env::temp_dir().join("rustquant").join("quant.duckdb")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Daily,
    Limits,
    Mv,
    Adj,
    Index,
    St,
    Master,
    Calendar,
}

#[derive(Clone, Debug)]
struct SrcFile {
    rel: String,
    kind: Kind,
    year: Option<i32>,
    code: Option<String>,
    size: i64,
    mtime: i64,
    path: PathBuf,
}

fn file_meta(path: &Path) -> Option<(i64, i64)> {
    let md = std::fs::metadata(path).ok()?;
    let size = md.len() as i64;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some((size, mtime))
}

fn list_parquet(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".parquet") && !name.contains('(') {
                out.push((name, e.path()));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn collect_source_files(store: &Store) -> Vec<SrcFile> {
    let mut out = Vec::new();
    let mut push = |rel: String, kind: Kind, year: Option<i32>, code: Option<String>, path: PathBuf| {
        if let Some((size, mtime)) = file_meta(&path) {
            out.push(SrcFile {
                rel,
                kind,
                year,
                code,
                size,
                mtime,
                path,
            });
        }
    };

    let root = &store.root;
    for (name, path) in list_parquet(&root.join("stock/1d")) {
        let year = name.trim_end_matches(".parquet").parse::<i32>().ok();
        if year.is_some() {
            push(format!("stock/1d/{name}"), Kind::Daily, year, None, path);
        }
    }
    for (name, path) in list_parquet(&root.join("reference/price_limits")) {
        let year = name.trim_end_matches(".parquet").parse::<i32>().ok();
        if year.is_some() {
            push(format!("reference/price_limits/{name}"), Kind::Limits, year, None, path);
        }
    }
    for (name, path) in list_parquet(&root.join("reference/share_capital_daily")) {
        let year = name.trim_end_matches(".parquet").parse::<i32>().ok();
        if year.is_some() {
            push(format!("reference/share_capital_daily/{name}"), Kind::Mv, year, None, path);
        }
    }
    for (name, path) in list_parquet(&root.join("stock/adj_factor")) {
        let year = name.trim_end_matches(".parquet").parse::<i32>().ok();
        if year.is_some() {
            push(format!("stock/adj_factor/{name}"), Kind::Adj, year, None, path);
        }
    }
    for (name, path) in list_parquet(&root.join("index/1d")) {
        let code = name.trim_end_matches(".parquet").to_string();
        push(format!("index/1d/{name}"), Kind::Index, None, Some(code), path);
    }
    for (rel, kind) in [
        ("reference/st_history.parquet", Kind::St),
        ("reference/securities_master.parquet", Kind::Master),
        ("reference/trade_calendar.parquet", Kind::Calendar),
    ] {
        push(rel.to_string(), kind, None, None, root.join(rel));
    }
    out
}

/// 日线列式批次（sym 为库内整数 id）。
#[derive(Default, Debug)]
pub struct DbDaily {
    pub sym: Vec<i32>,
    pub date: Vec<i32>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub amount: Vec<f64>,
}

#[derive(Default, Debug)]
pub struct DbLimits {
    pub sym: Vec<i32>,
    pub date: Vec<i32>,
    /// NaN 表示空。
    pub up: Vec<f64>,
    pub down: Vec<f64>,
}

#[derive(Default, Debug)]
pub struct DbMv {
    pub sym: Vec<i32>,
    pub date: Vec<i32>,
    pub mv: Vec<f64>,
}

#[derive(Default, Debug)]
pub struct DbAdj {
    pub sym: Vec<i32>,
    pub date: Vec<i32>,
    pub factor: Vec<f64>,
}

#[derive(Clone, Debug)]
pub struct DbSymbol {
    pub sym: i32,
    pub symbol: String,
    pub list_date: Option<Date>,
    pub delist_date: Option<Date>,
}

#[derive(Clone, Debug)]
pub struct DbStatus {
    pub path: PathBuf,
    pub exists: bool,
    pub bytes: u64,
    pub schema_version: Option<String>,
    pub synced: bool,
    pub changed_files: usize,
    pub total_files: usize,
    pub raw_version: Option<String>,
    pub synced_at: Option<String>,
    pub rows: Vec<(String, i64)>,
}

#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    pub total_files: usize,
    pub changed_files: usize,
    pub imported: Vec<String>,
    pub elapsed_ms: u128,
    pub db_bytes: u64,
}

pub struct Db {
    conn: Connection,
    pub path: PathBuf,
}

impl Db {
    /// 打开（不存在则创建）并确保表结构就绪。
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建缓存目录 {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("无法打开 DuckDB 库 {}", path.display()))?;
        conn.execute_batch("SET TimeZone='UTC';")?;
        let db = Db {
            conn,
            path: path.to_path_buf(),
        };
        db.ensure_schema()?;
        Ok(db)
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare("SELECT v FROM meta WHERE k = ?")?;
        let mut rows = stmt.query_map([key], |r| r.get::<_, String>(0))?;
        match rows.next() {
            Some(v) => Ok(Some(v?)),
            None => Ok(None),
        }
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute("DELETE FROM meta WHERE k = ?", [key])?;
        self.conn.execute("INSERT INTO meta(k, v) VALUES (?, ?)", [key, value])?;
        Ok(())
    }

    fn ensure_schema(&self) -> Result<()> {
        // 全新库没有 meta 表：查询失败按“无版本”处理，走建表分支。
        let ver = self.get_meta("schema_version").unwrap_or(None);
        if ver.as_deref() != Some(SCHEMA_VERSION) {
            if ver.is_some() {
                // 结构版本变化：整库重建
                for t in TABLES {
                    self.conn.execute_batch(&format!("DROP TABLE IF EXISTS {t};"))?;
                }
            }
            self.conn.execute_batch(DDL)?;
            self.set_meta("schema_version", SCHEMA_VERSION)?;
        }
        Ok(())
    }

    /// 增量同步：只重导指纹（size, mtime）变化的源文件。
    pub fn sync(&self, store: &Store, mut progress: impl FnMut(&str)) -> Result<SyncReport> {
        let t0 = std::time::Instant::now();
        let files = collect_source_files(store);
        let mut known: HashMap<String, (i64, i64)> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT path, size, mtime FROM source_files")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for r in rows {
                let (p, s, m) = r?;
                known.insert(p, (s, m));
            }
        }

        let current: HashSet<&str> = files.iter().map(|f| f.rel.as_str()).collect();
        let removed: Vec<String> = known
            .keys()
            .filter(|p| !current.contains(p.as_str()))
            .cloned()
            .collect();
        let changed: Vec<&SrcFile> = files
            .iter()
            .filter(|f| known.get(&f.rel) != Some(&(f.size, f.mtime)))
            .collect();

        if changed.is_empty() && removed.is_empty() {
            return Ok(SyncReport {
                total_files: files.len(),
                changed_files: 0,
                imported: Vec::new(),
                elapsed_ms: t0.elapsed().as_millis(),
                db_bytes: file_meta(&self.path).map(|x| x.0 as u64).unwrap_or(0),
            });
        }

        // 是否需要重排 daily（改动了较早年份 → 行序不再按 date 全局有序）
        let max_daily_year: Option<i32> = {
            let mut stmt = self
                .conn
                .prepare("SELECT MAX(date) / 10000 FROM daily")?;
            let mut rows = stmt.query_map([], |r| r.get::<_, Option<i32>>(0))?;
            rows.next().and_then(|x| x.ok()).flatten()
        };

        self.conn.execute_batch("BEGIN TRANSACTION;")?;
        let mut imported = Vec::new();
        let mut need_reorder = false;

        // 删除已消失的源文件对应的数据
        for rel in &removed {
            if let Some(kind) = kind_of_rel(rel) {
                if let Err(e) = self.purge_by_rel(rel, kind) {
                    let _ = self.conn.execute_batch("ROLLBACK;");
                    return Err(e);
                }
                self.conn
                    .execute("DELETE FROM source_files WHERE path = ?", [rel.as_str()])?;
            }
        }

        let mut changed_sorted = changed.clone();
        changed_sorted.sort_by_key(|f| {
            (
                match f.kind {
                    Kind::Daily => 0,
                    Kind::Limits => 1,
                    Kind::Mv => 2,
                    Kind::Adj => 3,
                    Kind::Index => 4,
                    Kind::St => 5,
                    Kind::Master => 6,
                    Kind::Calendar => 7,
                },
                f.year.unwrap_or(0),
                f.rel.clone(),
            )
        });

        for f in changed_sorted {
            progress(&f.rel);
            if f.kind == Kind::Daily {
                if let Some(y) = f.year {
                    if max_daily_year.map(|m| y < m).unwrap_or(false) {
                        need_reorder = true;
                    }
                }
            }
            if let Err(e) = self.import_file(f) {
                let _ = self.conn.execute_batch("ROLLBACK;");
                return Err(e).with_context(|| format!("导入 {} 失败", f.rel));
            }
            self.conn
                .execute("DELETE FROM source_files WHERE path = ?", [f.rel.as_str()])?;
            self.conn.execute(
                "INSERT INTO source_files(path, size, mtime) VALUES (?, ?, ?)",
                duckdb::params![f.rel.as_str(), f.size, f.mtime],
            )?;
            imported.push(f.rel.clone());
        }

        if need_reorder {
            self.conn
                .execute_batch("CREATE OR REPLACE TABLE daily AS SELECT * FROM daily ORDER BY date, sym;")?;
        }

        // meta
        if let Ok(v) = store.manifest_version() {
            self.set_meta("raw_version", &v)?;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.set_meta("synced_at", &now.to_string())?;

        self.conn.execute_batch("COMMIT;")?;
        // 落盘合并 WAL，保持单文件形态
        let _ = self.conn.execute_batch("CHECKPOINT;");

        let report = SyncReport {
            total_files: files.len(),
            changed_files: changed.len() + removed.len(),
            imported,
            elapsed_ms: t0.elapsed().as_millis(),
            db_bytes: file_meta(&self.path).map(|x| x.0 as u64).unwrap_or(0),
        };
        Ok(report)
    }

    fn purge_by_rel(&self, rel: &str, kind: Kind) -> Result<()> {
        match kind {
            Kind::Daily | Kind::Limits | Kind::Mv | Kind::Adj => {
                let stem = rel.rsplit('/').next().unwrap_or("");
                if let Ok(y) = stem.trim_end_matches(".parquet").parse::<i32>() {
                    let (table, col) = match kind {
                        Kind::Daily => ("daily", "date"),
                        Kind::Limits => ("limits", "date"),
                        Kind::Mv => ("mv", "date"),
                        _ => ("adj", "date"),
                    };
                    self.conn.execute(
                        &format!("DELETE FROM {table} WHERE {col} >= ? AND {col} < ?"),
                        [y * 10000, (y + 1) * 10000],
                    )?;
                }
            }
            Kind::Index => {
                if let Some(code) = index_code_of(rel) {
                    self.conn
                        .execute("DELETE FROM index_daily WHERE code = ?", [code])?;
                }
            }
            Kind::St => {
                self.conn.execute_batch("DELETE FROM st;")?;
            }
            Kind::Master => {
                self.conn.execute_batch("DELETE FROM master;")?;
            }
            Kind::Calendar => {
                self.conn.execute_batch("DELETE FROM calendar;")?;
            }
        }
        Ok(())
    }

    fn ensure_symbols_from(&self, path: &Path) -> Result<()> {
        let p = path.to_string_lossy().to_string();
        self.conn.execute(
            "INSERT INTO symbols(sym, symbol) \
             SELECT COALESCE((SELECT MAX(sym) FROM symbols), 0) + ROW_NUMBER() OVER (ORDER BY symbol), symbol \
             FROM (SELECT DISTINCT symbol FROM read_parquet(?) WHERE symbol IS NOT NULL \
                   AND symbol NOT IN (SELECT symbol FROM symbols))",
            [p.as_str()],
        )?;
        Ok(())
    }

    fn import_file(&self, f: &SrcFile) -> Result<()> {
        let p = f.path.to_string_lossy().to_string();
        match f.kind {
            Kind::Daily => {
                let y = f.year.ok_or_else(|| anyhow!("日线文件名缺年份"))?;
                self.ensure_symbols_from(&f.path)?;
                self.conn.execute(
                    "DELETE FROM daily WHERE date >= ? AND date < ?",
                    [y * 10000, (y + 1) * 10000],
                )?;
                self.conn.execute(
                    "INSERT INTO daily(date, sym, open, high, low, close, volume, amount) \
                     SELECT CAST(strftime(epoch_ms(d.ts), '%Y%m%d') AS INTEGER) AS dt, s.sym, \
                            d.open, d.high, d.low, d.close, d.volume, d.amount \
                     FROM read_parquet(?) d JOIN symbols s ON s.symbol = d.symbol \
                     ORDER BY 1, 2",
                    [p.as_str()],
                )?;
            }
            Kind::Limits => {
                let y = f.year.ok_or_else(|| anyhow!("涨跌停文件名缺年份"))?;
                self.ensure_symbols_from(&f.path)?;
                self.conn.execute(
                    "DELETE FROM limits WHERE date >= ? AND date < ?",
                    [y * 10000, (y + 1) * 10000],
                )?;
                self.conn.execute(
                    "INSERT INTO limits(date, sym, up, down) \
                     SELECT CAST(strftime(d.date, '%Y%m%d') AS INTEGER) AS dt, s.sym, d.limit_up, d.limit_down \
                     FROM read_parquet(?) d JOIN symbols s ON s.symbol = d.symbol \
                     WHERE d.limit_up IS NOT NULL OR d.limit_down IS NOT NULL \
                     ORDER BY 1, 2",
                    [p.as_str()],
                )?;
            }
            Kind::Mv => {
                let y = f.year.ok_or_else(|| anyhow!("市值文件名缺年份"))?;
                self.ensure_symbols_from(&f.path)?;
                self.conn.execute(
                    "DELETE FROM mv WHERE date >= ? AND date < ?",
                    [y * 10000, (y + 1) * 10000],
                )?;
                self.conn.execute(
                    "INSERT INTO mv(date, sym, total_mv) \
                     SELECT CAST(strftime(d.date, '%Y%m%d') AS INTEGER) AS dt, s.sym, d.total_mv \
                     FROM read_parquet(?) d JOIN symbols s ON s.symbol = d.symbol \
                     WHERE d.total_mv IS NOT NULL AND NOT isnan(d.total_mv) AND NOT isinf(d.total_mv) \
                     ORDER BY 1, 2",
                    [p.as_str()],
                )?;
            }
            Kind::Adj => {
                let y = f.year.ok_or_else(|| anyhow!("复权因子文件名缺年份"))?;
                self.conn.execute(
                    "DELETE FROM adj WHERE date >= ? AND date < ?",
                    [y * 10000, (y + 1) * 10000],
                )?;
                self.conn.execute(
                    "INSERT INTO adj \
                     SELECT s.sym, CAST(strftime(d.date, '%Y%m%d') AS INTEGER) AS dt, d.adj_factor \
                     FROM (SELECT CASE WHEN right(symbol, 3) = '.SH' THEN replace(symbol, '.SH', '.XSHG') \
                                       WHEN right(symbol, 3) = '.SZ' THEN replace(symbol, '.SZ', '.XSHE') \
                                       WHEN right(symbol, 3) = '.BJ' THEN replace(symbol, '.BJ', '.XBSE') \
                                  END AS symbol, date, adj_factor \
                           FROM read_parquet(?)) d \
                     JOIN symbols s ON s.symbol = d.symbol \
                     WHERE d.adj_factor IS NOT NULL AND d.adj_factor > 0 \
                       AND NOT isnan(d.adj_factor) AND NOT isinf(d.adj_factor) \
                     ORDER BY 2, 1",
                    [p.as_str()],
                )?;
            }
            Kind::Index => {
                let code = f.code.clone().unwrap_or_default();
                self.conn
                    .execute("DELETE FROM index_daily WHERE code = ?", [code.as_str()])?;
                self.conn.execute(
                    "INSERT INTO index_daily \
                     SELECT ?, CAST(strftime(d.date, '%Y%m%d') AS INTEGER), d.close \
                     FROM read_parquet(?) d WHERE d.close IS NOT NULL ORDER BY 2",
                    duckdb::params![code.as_str(), p.as_str()],
                )?;
            }
            Kind::St => {
                self.conn.execute_batch("DELETE FROM st;")?;
                self.conn.execute(
                    "INSERT INTO st \
                     SELECT s.sym, CAST(strftime(d.start_date, '%Y%m%d') AS INTEGER), \
                            COALESCE(CAST(strftime(d.end_date, '%Y%m%d') AS INTEGER), 999999) \
                     FROM read_parquet(?) d JOIN symbols s ON s.symbol = d.symbol \
                     WHERE d.start_date IS NOT NULL",
                    [p.as_str()],
                )?;
            }
            Kind::Master => {
                self.conn.execute_batch("DELETE FROM master;")?;
                self.conn.execute(
                    "INSERT INTO master \
                     SELECT symbol, CAST(strftime(list_date, '%Y%m%d') AS INTEGER), \
                            CAST(strftime(delist_date, '%Y%m%d') AS INTEGER) \
                     FROM read_parquet(?)",
                    [p.as_str()],
                )?;
            }
            Kind::Calendar => {
                self.conn.execute_batch("DELETE FROM calendar;")?;
                self.conn.execute(
                    "INSERT INTO calendar \
                     SELECT CAST(strftime(date, '%Y%m%d') AS INTEGER) FROM read_parquet(?) \
                     WHERE is_open ORDER BY 1",
                    [p.as_str()],
                )?;
            }
        }
        Ok(())
    }

    pub fn status(&self, store: &Store) -> Result<DbStatus> {
        let files = collect_source_files(store);
        let mut known: HashMap<String, (i64, i64)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare("SELECT path, size, mtime FROM source_files")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
            })?;
            for r in rows {
                let (p, s, m) = r?;
                known.insert(p, (s, m));
            }
        }
        let current: HashSet<&str> = files.iter().map(|f| f.rel.as_str()).collect();
        let removed = known.keys().filter(|p| !current.contains(p.as_str())).count();
        let changed = files
            .iter()
            .filter(|f| known.get(&f.rel) != Some(&(f.size, f.mtime)))
            .count()
            + removed;
        let mut rows = Vec::new();
        for t in ["daily", "limits", "mv", "adj", "st", "master", "symbols", "index_daily", "calendar"] {
            let n: i64 = self
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                .unwrap_or(-1);
            rows.push((t.to_string(), n));
        }
        Ok(DbStatus {
            path: self.path.clone(),
            exists: self.path.is_file(),
            bytes: file_meta(&self.path).map(|x| x.0 as u64).unwrap_or(0),
            schema_version: self.get_meta("schema_version")?,
            synced: changed == 0,
            changed_files: changed,
            total_files: files.len(),
            raw_version: self.get_meta("raw_version")?,
            synced_at: self.get_meta("synced_at")?,
            rows,
        })
    }

    /// 打开数据库（若需要则增量同步）。读路径失败时由调用方回退 Parquet。
    pub fn open_synced(store: &Store, path: &Path) -> Result<Db> {
        let db = Db::open(path)?;
        db.sync(store, |_| {})?;
        Ok(db)
    }

    // ---------- 查询（Arrow 列式导出） ----------

    pub fn symbols_with_master(&self) -> Result<Vec<DbSymbol>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.sym, s.symbol, m.list_date, m.delist_date \
             FROM symbols s LEFT JOIN master m ON m.symbol = s.symbol ORDER BY s.sym",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DbSymbol {
                sym: r.get::<_, i32>(0)?,
                symbol: r.get::<_, String>(1)?,
                list_date: r.get::<_, Option<i32>>(2)?.map(from_ymd),
                delist_date: r.get::<_, Option<i32>>(3)?.map(from_ymd),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn daily_range(&self, start: Date, end: Date) -> Result<DbDaily> {
        let mut stmt = self.conn.prepare(
            "SELECT sym, date, open, high, low, close, volume, amount \
             FROM daily WHERE date BETWEEN ? AND ?",
        )?;
        let stream = stmt.stream_arrow(duckdb::params![to_ymd(start), to_ymd(end)])?;
        let mut out = DbDaily::default();
        for b in stream {
            let b = b?;
            decode_daily(&b, &mut out)?;
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    pub fn limits_range(&self, start: Date, end: Date) -> Result<DbLimits> {
        let mut stmt = self.conn.prepare(
            "SELECT sym, date, up, down FROM limits WHERE date BETWEEN ? AND ?",
        )?;
        let stream = stmt.stream_arrow(duckdb::params![to_ymd(start), to_ymd(end)])?;
        let mut out = DbLimits::default();
        for b in stream {
            let b = b?;
            let sym = col_i32(&b, "sym")?;
            let date = col_i32(&b, "date")?;
            out.sym.extend_from_slice(&sym);
            out.date.extend_from_slice(&date);
            extend_f64(&b, "up", &mut out.up)?;
            extend_f64(&b, "down", &mut out.down)?;
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    pub fn mv_range(&self, start: Date, end: Date) -> Result<DbMv> {
        let mut stmt = self.conn.prepare(
            "SELECT sym, date, total_mv FROM mv WHERE date BETWEEN ? AND ?",
        )?;
        let stream = stmt.stream_arrow(duckdb::params![to_ymd(start), to_ymd(end)])?;
        let mut out = DbMv::default();
        for b in stream {
            let b = b?;
            let sym = col_i32(&b, "sym")?;
            let date = col_i32(&b, "date")?;
            out.sym.extend_from_slice(&sym);
            out.date.extend_from_slice(&date);
            extend_f64(&b, "total_mv", &mut out.mv)?;
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    pub fn st_all(&self) -> Result<Vec<(i32, Date, Date)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT sym, start_date, end_date FROM st ORDER BY sym, start_date")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i32>(0)?,
                r.get::<_, i32>(1)?,
                r.get::<_, i32>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (sym, s, e) = r?;
            out.push((sym, from_ymd(s), st_end(e)));
        }
        Ok(out)
    }

    pub fn adj_upto(&self, end: Date) -> Result<DbAdj> {
        let mut stmt = self
            .conn
            .prepare("SELECT sym, date, factor FROM adj WHERE date <= ?")?;
        let stream = stmt.stream_arrow(duckdb::params![to_ymd(end)])?;
        let mut out = DbAdj::default();
        for b in stream {
            let b = b?;
            let sym = col_i32(&b, "sym")?;
            let date = col_i32(&b, "date")?;
            out.sym.extend_from_slice(&sym);
            out.date.extend_from_slice(&date);
            extend_f64(&b, "factor", &mut out.factor)?;
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    pub fn index_range(&self, code: &str, start: Date, end: Date) -> Result<Vec<(Date, f64)>> {
        let all = self.index_upto(code, end)?;
        Ok(all.into_iter().filter(|(d, _)| *d >= start).collect())
    }

    /// 指数全量历史（截至 end），与 Parquet 路径 `read_index_daily` 语义一致。
    pub fn index_upto(&self, code: &str, end: Date) -> Result<Vec<(Date, f64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT date, close FROM index_daily WHERE code = ? AND date <= ? ORDER BY date",
        )?;
        let stream = stmt.stream_arrow(duckdb::params![code, to_ymd(end)])?;
        let mut out = Vec::new();
        for b in stream {
            let b = b?;
            let date = col_i32(&b, "date")?;
            let close = col_f64(&b, "close")?;
            for i in 0..date.len() {
                out.push((from_ymd(date[i]), close[i]));
            }
        }
        Ok(out)
    }

    pub fn index_codes(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT code FROM index_daily ORDER BY code")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

fn kind_of_rel(rel: &str) -> Option<Kind> {
    if rel.starts_with("stock/1d/") {
        Some(Kind::Daily)
    } else if rel.starts_with("reference/price_limits/") {
        Some(Kind::Limits)
    } else if rel.starts_with("reference/share_capital_daily/") {
        Some(Kind::Mv)
    } else if rel.starts_with("stock/adj_factor/") {
        Some(Kind::Adj)
    } else if rel.starts_with("index/1d/") {
        Some(Kind::Index)
    } else if rel == "reference/st_history.parquet" {
        Some(Kind::St)
    } else if rel == "reference/securities_master.parquet" {
        Some(Kind::Master)
    } else if rel == "reference/trade_calendar.parquet" {
        Some(Kind::Calendar)
    } else {
        None
    }
}

fn index_code_of(rel: &str) -> Option<String> {
    rel.strip_prefix("index/1d/")
        .and_then(|s| s.strip_suffix(".parquet"))
        .map(|s| s.to_string())
}

fn col_i32(b: &RecordBatch, name: &str) -> Result<Vec<i32>> {
    let c = b
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let a = c
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| anyhow!("列 {name} 不是 INT32"))?;
    let mut out = Vec::with_capacity(a.len());
    if a.null_count() == 0 {
        out.extend_from_slice(a.values());
    } else {
        for i in 0..a.len() {
            out.push(if a.is_null(i) { 0 } else { a.value(i) });
        }
    }
    Ok(out)
}

fn extend_f64(b: &RecordBatch, name: &str, out: &mut Vec<f64>) -> Result<()> {
    let c = b
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let a = c
        .as_any()
        .downcast_ref::<Float64Array>()
        .ok_or_else(|| anyhow!("列 {name} 不是 DOUBLE"))?;
    if a.null_count() == 0 {
        out.extend_from_slice(a.values());
    } else {
        for i in 0..a.len() {
            out.push(if a.is_null(i) { f64::NAN } else { a.value(i) });
        }
    }
    Ok(())
}

fn col_f64(b: &RecordBatch, name: &str) -> Result<Vec<f64>> {
    let mut out = Vec::new();
    extend_f64(b, name, &mut out)?;
    Ok(out)
}

fn decode_daily(b: &RecordBatch, out: &mut DbDaily) -> Result<()> {
    let sym = col_i32(b, "sym")?;
    let date = col_i32(b, "date")?;
    out.sym.extend_from_slice(&sym);
    out.date.extend_from_slice(&date);
    extend_f64(b, "open", &mut out.open)?;
    extend_f64(b, "high", &mut out.high)?;
    extend_f64(b, "low", &mut out.low)?;
    extend_f64(b, "close", &mut out.close)?;
    extend_f64(b, "volume", &mut out.volume)?;
    extend_f64(b, "amount", &mut out.amount)?;
    Ok(())
}

/// 引擎 `Date`（自 1970-01-01 起的天数）→ 库内日期整数 `YYYYMMDD`。
fn to_ymd(d: Date) -> i32 {
    let (y, m, dd) = qcore::civil_from_days(d);
    y * 10000 + m as i32 * 100 + dd as i32
}

/// 库内日期整数 `YYYYMMDD` → 引擎 `Date`。
fn from_ymd(v: i32) -> Date {
    qcore::days_from_civil(v / 10000, ((v / 100) % 100) as u32, (v % 100) as u32)
}

/// ST 区间终点：999999 表示「仍处于 ST」，不转日期。
fn st_end(v: i32) -> Date {
    if v == 999_999 {
        v
    } else {
        from_ymd(v)
    }
}

/// 供引擎使用：把 DB 里的 sym 映射到 Limit 的辅助（up/down NaN → None）。
pub fn to_limit(up: f64, down: f64) -> Limit {
    Limit {
        up: if up.is_finite() && up > 0.0 { Some(up) } else { None },
        down: if down.is_finite() && down > 0.0 {
            Some(down)
        } else {
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qcore::parse_date;

    #[test]
    fn ymd_roundtrip_matches_engine_date() {
        let d = parse_date("2021-01-04").unwrap();
        assert_eq!(to_ymd(d), 20210104);
        assert_eq!(from_ymd(20210104), d);
        let d2 = parse_date("2026-12-25").unwrap();
        assert_eq!(from_ymd(to_ymd(d2)), d2);
        assert_eq!(st_end(999999), 999999);
        assert_eq!(st_end(20210301), parse_date("2021-03-01").unwrap());
    }
}
