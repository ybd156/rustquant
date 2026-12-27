//! DuckDB 存储：`wencai_snapshots`（选股快照，只追加）与 `wencai_pools`（用户选股池）。
//!
//! 默认库：`<workspace>/.cache/db/wencai.duckdb`（可用环境变量 `RUSTQUANT_DB` 覆盖目录）。

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use duckdb::{params, Connection};

use crate::model::{NewSnapshot, WencaiPool, WencaiSnapshot};
use crate::parse;

/// 问财库文件名。
pub const WENCAI_DB_FILE: &str = "wencai.duckdb";

/// 建表 SQL（幂等）。
pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS wencai_snapshots (
    id            BIGINT PRIMARY KEY,
    query         VARCHAR NOT NULL,
    query_type    VARCHAR,
    fetched_at    BIGINT NOT NULL,
    data_date     VARCHAR,
    row_count     BIGINT,
    columns_json  VARCHAR,
    rows_json     VARCHAR
);
CREATE TABLE IF NOT EXISTS wencai_pools (
    name          VARCHAR PRIMARY KEY,
    query         VARCHAR NOT NULL,
    created_at    BIGINT NOT NULL,
    updated_at    BIGINT NOT NULL
);
"#;

/// 默认问财库路径。
pub fn default_wencai_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_DB") {
        if !p.trim().is_empty() {
            return PathBuf::from(p).join(WENCAI_DB_FILE);
        }
    }
    qcore::workspace_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("db")
        .join(WENCAI_DB_FILE)
}

/// 问财 DuckDB 存储。
pub struct WencaiStore {
    conn: Connection,
}

impl WencaiStore {
    /// 打开（或创建）库并建表。
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建问财库目录失败: {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("打开问财库失败: {}", path.display()))?;
        let s = Self { conn };
        s.init_schema()?;
        Ok(s)
    }

    /// 只读打开（库不存在时 DuckDB 会报错，适合查询界面）。
    pub fn open_readonly(path: &Path) -> Result<Self> {
        let cfg = duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .context("设置 DuckDB 只读模式失败")?;
        let conn = Connection::open_with_flags(path, cfg)
            .with_context(|| format!("只读打开问财库失败: {}", path.display()))?;
        Ok(Self { conn })
    }

    /// 内存库（测试用）。
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("打开内存问财库失败")?;
        let s = Self { conn };
        s.init_schema()?;
        Ok(s)
    }

    /// 打开默认路径。
    pub fn open_default() -> Result<Self> {
        Self::open(&default_wencai_db_path())
    }

    /// 底层连接（高级查询用）。
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    fn init_schema(&self) -> Result<()> {
        self.conn
            .execute_batch(SCHEMA_SQL)
            .context("初始化问财表结构失败")?;
        Ok(())
    }

    /// 追加一条快照，返回快照 id（自增，`MAX(id)+1`）。
    pub fn insert_snapshot(&self, snap: &NewSnapshot) -> Result<i64> {
        let columns_json = serde_json::to_string(&snap.columns).context("序列化 columns 失败")?;
        let rows_json = serde_json::to_string(&snap.rows).context("序列化 rows 失败")?;
        let next_id: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(MAX(id), 0) + 1 FROM wencai_snapshots",
                [],
                |r| r.get(0),
            )
            .context("分配快照 id 失败")?;
        self.conn
            .execute(
                "INSERT INTO wencai_snapshots (id, query, query_type, fetched_at, data_date, row_count, columns_json, rows_json) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    next_id,
                    snap.query,
                    snap.query_type,
                    snap.fetched_at,
                    snap.data_date,
                    snap.row_count,
                    columns_json,
                    rows_json
                ],
            )
            .context("写入问财快照失败")?;
        Ok(next_id)
    }

    /// 某个问句的最新快照。
    pub fn latest_snapshot(&self, query: &str) -> Result<Option<WencaiSnapshot>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, query, query_type, fetched_at, data_date, row_count, columns_json, rows_json \
             FROM wencai_snapshots WHERE query = ? ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![query], row_to_snapshot)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// 按 id 取快照。
    pub fn snapshot_by_id(&self, id: i64) -> Result<Option<WencaiSnapshot>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, query, query_type, fetched_at, data_date, row_count, columns_json, rows_json \
             FROM wencai_snapshots WHERE id = ?",
        )?;
        let mut rows = stmt.query_map(params![id], row_to_snapshot)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// 最近 N 条快照（按 id 倒序）。
    pub fn list_snapshots(&self, limit: usize) -> Result<Vec<WencaiSnapshot>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, query, query_type, fetched_at, data_date, row_count, columns_json, rows_json \
             FROM wencai_snapshots ORDER BY id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_snapshot)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 新增或更新选股池（`created_at` 保留首次创建时间，`updated_at` 刷新）。
    pub fn upsert_pool(&self, name: &str, query: &str, now: i64) -> Result<()> {
        let name = name.trim();
        let query = query.trim();
        if name.is_empty() {
            bail!("选股池名称不能为空");
        }
        if query.is_empty() {
            bail!("选股池的问财查询语句不能为空");
        }
        let created_at: Option<i64> = self
            .conn
            .query_row(
                "SELECT created_at FROM wencai_pools WHERE name = ?",
                params![name],
                |r| r.get(0),
            )
            .ok();
        let created_at = created_at.unwrap_or(now);
        self.conn
            .execute(
                "INSERT INTO wencai_pools (name, query, created_at, updated_at) VALUES (?, ?, ?, ?) \
                 ON CONFLICT (name) DO UPDATE SET query = excluded.query, updated_at = excluded.updated_at",
                params![name, query, created_at, now],
            )
            .context("写入选股池失败")?;
        Ok(())
    }

    /// 删除选股池，返回删除行数。
    pub fn delete_pool(&self, name: &str) -> Result<usize> {
        let n = self
            .conn
            .execute("DELETE FROM wencai_pools WHERE name = ?", params![name])
            .context("删除选股池失败")?;
        Ok(n)
    }

    /// 列出全部选股池（按更新时间倒序），并用最新快照回填 `codes` / `data_date` / `row_count`。
    pub fn list_pools(&self) -> Result<Vec<WencaiPool>> {
        let mut out: Vec<WencaiPool> = {
            let mut stmt = self.conn.prepare(
                "SELECT name, query, created_at, updated_at FROM wencai_pools \
                 ORDER BY updated_at DESC, name ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(WencaiPool {
                    name: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    query: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    created_at: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    updated_at: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    ..Default::default()
                })
            })?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };
        for p in out.iter_mut() {
            if let Some(s) = self.latest_snapshot(&p.query)? {
                p.latest_snapshot_id = Some(s.id);
                p.data_date = s.data_date.clone();
                p.row_count = s.rows.len();
                p.codes = parse::extract_codes(&s.columns, &s.rows);
            }
        }
        Ok(out)
    }

    /// 取某个选股池的最新代码列表（回测/选股用）。
    pub fn pool_codes(&self, name: &str) -> Result<Vec<String>> {
        let query: Option<String> = self
            .conn
            .query_row(
                "SELECT query FROM wencai_pools WHERE name = ?",
                params![name],
                |r| r.get(0),
            )
            .ok();
        let Some(query) = query else {
            bail!("选股池不存在：{name}");
        };
        match self.latest_snapshot(&query)? {
            Some(s) => Ok(parse::extract_codes(&s.columns, &s.rows)),
            None => Ok(Vec::new()),
        }
    }
}

fn row_to_snapshot(row: &duckdb::Row<'_>) -> duckdb::Result<WencaiSnapshot> {
    let columns_json: Option<String> = row.get(6)?;
    let rows_json: Option<String> = row.get(7)?;
    let columns: Vec<String> = columns_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let rows: Vec<Vec<String>> = rows_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Ok(WencaiSnapshot {
        id: row.get::<_, Option<i64>>(0)?.unwrap_or(0),
        query: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        query_type: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
        fetched_at: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
        data_date: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        row_count: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
        columns,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(query: &str, date: &str, codes: &[&str]) -> NewSnapshot {
        NewSnapshot {
            query: query.to_string(),
            query_type: "stock".to_string(),
            fetched_at: 1_700_000_000,
            data_date: date.to_string(),
            row_count: codes.len() as i64,
            columns: vec!["股票代码".to_string(), "股票简称".to_string()],
            rows: codes
                .iter()
                .map(|c| vec![c.to_string(), format!("名{c}")])
                .collect(),
        }
    }

    #[test]
    fn snapshot_insert_and_latest() {
        let st = WencaiStore::open_in_memory().unwrap();
        assert!(st.latest_snapshot("沪深300成分股").unwrap().is_none());
        let id1 = st
            .insert_snapshot(&snap("沪深300成分股", "2026-12-26", &["000001.SZ", "600000.SH"]))
            .unwrap();
        let id2 = st
            .insert_snapshot(&snap("沪深300成分股", "2026-12-27", &["000001.SZ", "600000.SH", "300750.SZ"]))
            .unwrap();
        let _ = st.insert_snapshot(&snap("低位放量", "2026-12-27", &["000002.SZ"])).unwrap();
        assert!(id2 > id1);
        let latest = st.latest_snapshot("沪深300成分股").unwrap().unwrap();
        assert_eq!(latest.id, id2);
        assert_eq!(latest.data_date, "2026-12-27");
        assert_eq!(latest.rows.len(), 3);
        assert_eq!(latest.columns, vec!["股票代码", "股票简称"]);
        assert_eq!(latest.rows[0][1], "名000001.SZ");
        // 另一问句互不干扰
        let other = st.latest_snapshot("低位放量").unwrap().unwrap();
        assert_eq!(other.rows.len(), 1);
        // 按 id 取 + 最近 N 条
        assert_eq!(st.snapshot_by_id(id1).unwrap().unwrap().rows.len(), 2);
        let list = st.list_snapshots(2).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, id2 + 1);
        assert_eq!(st.list_snapshots(10).unwrap().len(), 3);
    }

    #[test]
    fn pool_upsert_and_codes() {
        let st = WencaiStore::open_in_memory().unwrap();
        st.upsert_pool("核心池", "沪深300成分股", 100).unwrap();
        st.upsert_pool("低位", "低位放量", 100).unwrap();
        st.insert_snapshot(&snap("沪深300成分股", "2026-12-27", &["000001.SZ", "600000.SH"]))
            .unwrap();
        // 更新同名池：保留 created_at、刷新 updated_at 与 query
        st.upsert_pool("核心池", "沪深300成分股", 200).unwrap();
        let pools = st.list_pools().unwrap();
        assert_eq!(pools.len(), 2);
        let core = pools.iter().find(|p| p.name == "核心池").unwrap();
        assert_eq!(core.created_at, 100);
        assert_eq!(core.updated_at, 200);
        assert_eq!(core.codes, vec!["000001.SZ", "600000.SH"]);
        assert_eq!(core.data_date, "2026-12-27");
        assert_eq!(core.row_count, 2);
        assert!(core.latest_snapshot_id.is_some());
        // 无快照的池：codes 为空
        let low = pools.iter().find(|p| p.name == "低位").unwrap();
        assert!(low.codes.is_empty());
        assert!(low.latest_snapshot_id.is_none());

        assert_eq!(st.pool_codes("核心池").unwrap(), vec!["000001.SZ", "600000.SH"]);
        assert!(st.pool_codes("不存在").is_err());
        assert_eq!(st.delete_pool("低位").unwrap(), 1);
        assert_eq!(st.list_pools().unwrap().len(), 1);
        // 校验空名/空语句
        assert!(st.upsert_pool("  ", "x", 1).is_err());
        assert!(st.upsert_pool("x", "  ", 1).is_err());
    }

    #[test]
    fn snapshot_with_json_heavy_rows() {
        let st = WencaiStore::open_in_memory().unwrap();
        let mut s = snap("复杂列", "2026-12-27", &["000001.SZ"]);
        s.columns.push("概念".to_string());
        s.rows[0].push("[\"银行\",\"金融\"]".to_string());
        let id = st.insert_snapshot(&s).unwrap();
        let back = st.snapshot_by_id(id).unwrap().unwrap();
        assert_eq!(back.columns.len(), 3);
        assert_eq!(back.rows[0][2], "[\"银行\",\"金融\"]");
    }

    #[test]
    fn file_store_reopen_keeps_data() {
        let dir = std::env::temp_dir().join(format!("qwencai-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("wencai.duckdb");
        {
            let st = WencaiStore::open(&path).unwrap();
            st.insert_snapshot(&snap("沪深300成分股", "2026-12-27", &["000001.SZ"]))
                .unwrap();
            st.upsert_pool("核心池", "沪深300成分股", 1).unwrap();
        }
        {
            let st = WencaiStore::open(&path).unwrap();
            assert_eq!(st.list_snapshots(5).unwrap().len(), 1);
            assert_eq!(st.pool_codes("核心池").unwrap(), vec!["000001.SZ"]);
        }
        {
            let st = WencaiStore::open_readonly(&path).unwrap();
            assert_eq!(st.list_snapshots(5).unwrap().len(), 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
