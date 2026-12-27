//! DuckDB 存储：实时行情与新闻的增量写入与查询。
//!
//! 默认库文件：`<workspace>/.cache/db/realtime.duckdb`（与 qdata 的 `meta.duckdb` 同目录；
//! 环境变量 `RUSTQUANT_DB` 可覆盖目录）。表结构：
//!
//! - `realtime_quotes(ts, code, name, price, pct, volume, amount, prev_close, open, high, low, source, fetched_at)`
//!   ，主键 `(code, ts)`，同一代码同一时间戳重复写入覆盖更新（`INSERT OR REPLACE`）。
//! - `news(ts, source, id, title, content, url, hash)`，主键 `hash`（FNV-1a 64 内容哈希），
//!   重复内容 `INSERT OR IGNORE` 幂等忽略。
//! - `policy(ts, id, source, title, content, url, hash, category, tags, stocks, sentiment,
//!   sentiment_label, importance, fetched_at)`，主键 `hash`（标题+正文哈希），重复内容幂等忽略；
//!   `tags` / `stocks` 为逗号分隔字符串（`货币政策,财政政策` / `600519.SH,000858.SZ`）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use duckdb::{params, Connection};

use crate::classify::Category;
use crate::model::{normalize_code, NewsItem, Quote};
use crate::policy::PolicyItem;

pub const REALTIME_DB_FILE: &str = "realtime.duckdb";

/// 逗号分隔字符串 → Vec（过滤空项）。
fn split_csv(s: Option<&str>) -> Vec<String> {
    s.map(|v| {
        v.split(',')
            .map(|x| x.trim())
            .filter(|x| !x.is_empty())
            .map(|x| x.to_string())
            .collect()
    })
    .unwrap_or_default()
}

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS realtime_quotes (
    ts          BIGINT NOT NULL,
    code        VARCHAR NOT NULL,
    name        VARCHAR,
    price       DOUBLE,
    pct         DOUBLE,
    volume      DOUBLE,
    amount      DOUBLE,
    prev_close  DOUBLE,
    open        DOUBLE,
    high        DOUBLE,
    low         DOUBLE,
    source      VARCHAR,
    fetched_at  BIGINT,
    PRIMARY KEY (code, ts)
);
CREATE TABLE IF NOT EXISTS news (
    ts          BIGINT NOT NULL,
    source      VARCHAR NOT NULL,
    id          VARCHAR NOT NULL,
    title       VARCHAR,
    content     VARCHAR,
    url         VARCHAR,
    hash        VARCHAR PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS policy (
    ts              BIGINT NOT NULL,
    id              VARCHAR NOT NULL,
    source          VARCHAR NOT NULL,
    title           VARCHAR,
    content         VARCHAR,
    url             VARCHAR,
    hash            VARCHAR PRIMARY KEY,
    category        VARCHAR,
    tags            VARCHAR,
    stocks          VARCHAR,
    sentiment       DOUBLE,
    sentiment_label VARCHAR,
    importance      INTEGER,
    fetched_at      BIGINT
);
"#;

/// 默认实时库路径：`$RUSTQUANT_DB/realtime.duckdb` 或 `<workspace>/.cache/db/realtime.duckdb`。
pub fn default_realtime_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_DB") {
        if !p.trim().is_empty() {
            return PathBuf::from(p).join(REALTIME_DB_FILE);
        }
    }
    qcore::workspace_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("db")
        .join(REALTIME_DB_FILE)
}

pub struct RealtimeStore {
    conn: Connection,
}

impl RealtimeStore {
    /// 打开（必要时创建）指定路径的实时库并确保表结构存在。
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败: {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("打开 DuckDB 失败: {}", path.display()))?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    /// 内存库（测试用，不落盘）。
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    /// 打开默认路径（`default_realtime_db_path()`）。
    pub fn open_default() -> Result<Self> {
        Self::open(&default_realtime_db_path())
    }

    fn init_schema(&self) -> Result<()> {
        self.conn
            .execute_batch(SCHEMA_SQL)
            .context("初始化 realtime 表结构失败")?;
        Ok(())
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// 增量写入行情：同一 `(code, ts)` 覆盖更新；整批事务化，失败回滚。返回写入行数。
    pub fn upsert_quotes(&self, quotes: &[Quote]) -> Result<usize> {
        if quotes.is_empty() {
            return Ok(0);
        }
        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let result = (|| -> Result<usize> {
            let mut stmt = self.conn.prepare(
                "INSERT OR REPLACE INTO realtime_quotes \
                 (ts, code, name, price, pct, volume, amount, prev_close, open, high, low, source, fetched_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?;
            let mut n = 0usize;
            for q in quotes {
                stmt.execute(params![
                    q.ts,
                    q.code,
                    q.name,
                    q.price,
                    q.pct,
                    q.volume,
                    q.amount,
                    q.prev_close,
                    q.open,
                    q.high,
                    q.low,
                    q.source,
                    q.fetched_at
                ])?;
                n += 1;
            }
            Ok(n)
        })();
        match result {
            Ok(n) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(n)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    /// 增量写入新闻：按 `hash` 主键幂等忽略重复；整批事务化。返回新增行数（被忽略的重复不计）。
    ///
    /// 新增行数用提交前后的 `COUNT(*)` 差值计算，不依赖驱动对 `INSERT OR IGNORE` 的 rows-changed 语义。
    pub fn insert_news(&self, items: &[NewsItem]) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let before: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM news", [], |r| r.get(0))?;
        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let result = (|| -> Result<()> {
            let mut stmt = self
                .conn
                .prepare("INSERT OR IGNORE INTO news (ts, source, id, title, content, url, hash) VALUES (?, ?, ?, ?, ?, ?, ?)")?;
            for it in items {
                stmt.execute(params![
                    it.ts,
                    it.source,
                    it.id,
                    it.title,
                    it.content,
                    it.url,
                    it.hash
                ])?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                let after: i64 = self
                    .conn
                    .query_row("SELECT COUNT(*) FROM news", [], |r| r.get(0))?;
                Ok((after - before).max(0) as usize)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn row_to_quote(row: &duckdb::Row<'_>) -> duckdb::Result<Quote> {
        Ok(Quote {
            ts: row.get(0)?,
            code: row.get(1)?,
            name: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            price: row.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
            pct: row.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
            volume: row.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
            amount: row.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
            prev_close: row.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
            open: row.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
            high: row.get::<_, Option<f64>>(9)?.unwrap_or(0.0),
            low: row.get::<_, Option<f64>>(10)?.unwrap_or(0.0),
            source: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
            fetched_at: row.get::<_, Option<i64>>(12)?.unwrap_or(0),
        })
    }

    /// 增量写入政策 / 官方资讯：按 `hash` 主键幂等忽略重复；整批事务化。返回新增行数。
    ///
    /// 与 `insert_news` 一致：新增行数用提交前后的 `COUNT(*)` 差值计算。
    pub fn insert_policy(&self, items: &[PolicyItem]) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let before: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM policy", [], |r| r.get(0))?;
        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let result = (|| -> Result<()> {
            let mut stmt = self.conn.prepare(
                "INSERT OR IGNORE INTO policy \
                 (ts, id, source, title, content, url, hash, category, tags, stocks, sentiment, sentiment_label, importance, fetched_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?;
            for it in items {
                stmt.execute(params![
                    it.ts,
                    it.id,
                    it.source,
                    it.title,
                    it.content,
                    it.url,
                    it.hash,
                    it.category.name(),
                    it.tags.join(","),
                    it.stocks.join(","),
                    it.sentiment,
                    it.sentiment_label,
                    it.importance as i32,
                    it.fetched_at
                ])?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                let after: i64 = self
                    .conn
                    .query_row("SELECT COUNT(*) FROM policy", [], |r| r.get(0))?;
                Ok((after - before).max(0) as usize)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    const POLICY_COLS: &'static str = "ts, id, source, title, content, url, hash, category, tags, stocks, sentiment, sentiment_label, importance, fetched_at";

    fn row_to_policy(row: &duckdb::Row<'_>) -> duckdb::Result<PolicyItem> {
        let category: Option<String> = row.get(7)?;
        let tags: Option<String> = row.get(8)?;
        let stocks: Option<String> = row.get(9)?;
        Ok(PolicyItem {
            ts: row.get(0)?,
            id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            source: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            title: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            content: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            url: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            hash: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            category: category
                .as_deref()
                .and_then(Category::parse)
                .unwrap_or(Category::Other),
            tags: split_csv(tags.as_deref()),
            stocks: split_csv(stocks.as_deref()),
            sentiment: row.get::<_, Option<f64>>(10)?.unwrap_or(0.0),
            sentiment_label: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
            importance: row.get::<_, Option<i32>>(12)?.unwrap_or(0).clamp(0, 100) as u8,
            fetched_at: row.get::<_, Option<i64>>(13)?.unwrap_or(0),
        })
    }

    /// 最近 `limit` 条政策资讯（按时间倒序，同时间按 id 倒序）。
    pub fn latest_policy(&self, limit: usize) -> Result<Vec<PolicyItem>> {
        let sql = format!(
            "SELECT {} FROM policy ORDER BY ts DESC, id DESC LIMIT ?",
            Self::POLICY_COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![limit as i64], Self::row_to_policy)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 按分类取最近 `limit` 条。
    pub fn policy_by_category(&self, category: Category, limit: usize) -> Result<Vec<PolicyItem>> {
        let sql = format!(
            "SELECT {} FROM policy WHERE category = ? ORDER BY ts DESC, id DESC LIMIT ?",
            Self::POLICY_COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![category.name(), limit as i64], Self::row_to_policy)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 按主题标签取最近 `limit` 条（`tags` 为逗号分隔列表，整词匹配）。
    pub fn policy_by_tag(&self, tag: &str, limit: usize) -> Result<Vec<PolicyItem>> {
        let sql = format!(
            "SELECT {} FROM policy WHERE ',' || COALESCE(tags, '') || ',' LIKE '%,' || ? || ',%' \
             ORDER BY ts DESC, id DESC LIMIT ?",
            Self::POLICY_COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![tag, limit as i64], Self::row_to_policy)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 按关联股票取最近 `limit` 条（代码先归一化，如 `600519` → `600519.SH`）。
    pub fn policy_by_stock(&self, code: &str, limit: usize) -> Result<Vec<PolicyItem>> {
        let code = normalize_code(code).unwrap_or_else(|_| code.trim().to_string());
        let sql = format!(
            "SELECT {} FROM policy WHERE ',' || COALESCE(stocks, '') || ',' LIKE '%,' || ? || ',%' \
             ORDER BY ts DESC, id DESC LIMIT ?",
            Self::POLICY_COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![code, limit as i64], Self::row_to_policy)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 政策表总行数。
    pub fn policy_count(&self) -> Result<i64> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM policy", [], |r| r.get(0))?;
        Ok(n)
    }

    /// 各分类条数（按条数倒序，同数按分类名升序）。
    pub fn policy_counts_by_category(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT COALESCE(category, '其他'), COUNT(*) AS n FROM policy GROUP BY 1 ORDER BY 2 DESC, 1")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 每个代码最新的一条行情（按代码升序）。
    pub fn latest_quotes(&self) -> Result<Vec<Quote>> {
        let mut stmt = self.conn.prepare(
            "SELECT ts, code, name, price, pct, volume, amount, prev_close, open, high, low, source, fetched_at \
             FROM realtime_quotes q \
             WHERE ts = (SELECT MAX(ts) FROM realtime_quotes WHERE code = q.code) \
             ORDER BY code",
        )?;
        let rows = stmt.query_map([], Self::row_to_quote)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 单个代码的历史行情（按时间倒序取最近 `limit` 条）。
    pub fn quote_history(&self, code: &str, limit: usize) -> Result<Vec<Quote>> {
        let code = normalize_code(code).unwrap_or_else(|_| code.trim().to_string());
        let mut stmt = self.conn.prepare(
            "SELECT ts, code, name, price, pct, volume, amount, prev_close, open, high, low, source, fetched_at \
             FROM realtime_quotes WHERE code = ? ORDER BY ts DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![code, limit as i64], Self::row_to_quote)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 最近 `limit` 条新闻（按时间倒序）。
    pub fn latest_news(&self, limit: usize) -> Result<Vec<NewsItem>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, ts, source, title, content, url, hash FROM news ORDER BY ts DESC, id DESC LIMIT ?")?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(NewsItem {
                id: row.get(0)?,
                ts: row.get(1)?,
                source: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                title: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                content: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                url: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                hash: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 返回 (行情行数, 新闻行数)。
    pub fn counts(&self) -> Result<(i64, i64)> {
        let quotes: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM realtime_quotes", [], |r| r.get(0))?;
        let news: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM news", [], |r| r.get(0))?;
        Ok((quotes, news))
    }

    /// 清理 N 天前的行情快照（保留最新一条/代码不受影响由调用方决定）。
    pub fn prune_quotes_before(&self, cutoff_ts: i64) -> Result<usize> {
        let n = self
            .conn
            .execute("DELETE FROM realtime_quotes WHERE ts < ?", params![cutoff_ts])?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::content_hash;

    fn quote(code: &str, ts: i64, price: f64) -> Quote {
        Quote {
            ts,
            code: code.to_string(),
            name: "测试".to_string(),
            price,
            pct: 1.5,
            volume: 1000.0,
            amount: 10000.0,
            prev_close: price - 1.0,
            open: price - 0.5,
            high: price + 1.0,
            low: price - 1.0,
            source: "eastmoney".to_string(),
            fetched_at: ts + 5,
        }
    }

    fn news(id: &str, source: &str, ts: i64, title: &str, content: &str) -> NewsItem {
        NewsItem {
            id: id.to_string(),
            ts,
            source: source.to_string(),
            title: title.to_string(),
            content: content.to_string(),
            url: format!("https://example.com/{id}"),
            hash: content_hash(title, content),
        }
    }

    fn policy(
        id: &str,
        source: &str,
        ts: i64,
        title: &str,
        category: Category,
        tags: &[&str],
        stocks: &[&str],
    ) -> PolicyItem {
        PolicyItem {
            id: id.to_string(),
            ts,
            source: source.to_string(),
            title: title.to_string(),
            content: format!("{title}的正文"),
            url: format!("https://example.com/{id}"),
            hash: content_hash(title, &format!("{title}的正文")),
            category,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            stocks: stocks.iter().map(|s| s.to_string()).collect(),
            sentiment: 0.5,
            sentiment_label: "利好".to_string(),
            importance: 70,
            fetched_at: ts + 10,
        }
    }

    #[test]
    fn policy_insert_is_idempotent_and_orders_desc() {
        let store = RealtimeStore::open_in_memory().unwrap();
        let a = policy("a", "govcn", 100, "政策A", Category::Policy, &["货币政策"], &[]);
        let b = policy("b", "pbc", 300, "政策B", Category::Macro, &["货币政策", "财政政策"], &["600519.SH"]);
        let c = policy("c", "eastmoney", 200, "政策C", Category::Industry, &["人工智能"], &["000858.SZ"]);
        assert_eq!(store.insert_policy(&[a.clone(), b.clone(), c.clone()]).unwrap(), 3);
        assert_eq!(store.policy_count().unwrap(), 3);

        // 重复写入（同 hash）被忽略
        assert_eq!(store.insert_policy(&[a.clone(), b.clone()]).unwrap(), 0);
        assert_eq!(store.policy_count().unwrap(), 3);

        // 同内容不同 id/来源（哈希相同）也被忽略
        let dup = policy("z", "other", 999, "政策A", Category::Policy, &[], &[]);
        assert_eq!(store.insert_policy(&[dup]).unwrap(), 0);

        let latest = store.latest_policy(10).unwrap();
        assert_eq!(latest.len(), 3);
        assert_eq!(latest[0].ts, 300);
        assert_eq!(latest[1].ts, 200);
        assert_eq!(latest[2].ts, 100);
        assert_eq!(latest[0].id, "b");
        assert_eq!(latest[0].source, "pbc");
        assert_eq!(latest[0].category, Category::Macro);
        assert_eq!(latest[0].tags, vec!["货币政策".to_string(), "财政政策".to_string()]);
        assert_eq!(latest[0].stocks, vec!["600519.SH".to_string()]);
        assert_eq!(latest[0].sentiment, 0.5);
        assert_eq!(latest[0].sentiment_label, "利好");
        assert_eq!(latest[0].importance, 70);
        assert_eq!(latest[0].fetched_at, 310);
        assert_eq!(latest[0].hash, b.hash);

        let top2 = store.latest_policy(2).unwrap();
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].ts, 300);
        assert_eq!(top2[1].ts, 200);
    }

    #[test]
    fn policy_filters_by_category_tag_stock() {
        let store = RealtimeStore::open_in_memory().unwrap();
        let a = policy("a", "govcn", 100, "政策A", Category::Policy, &["货币政策"], &["600519.SH"]);
        let b = policy("b", "pbc", 300, "政策B", Category::Macro, &["货币政策", "财政政策"], &["600519.SH", "000858.SZ"]);
        let c = policy("c", "eastmoney", 200, "政策C", Category::Industry, &["人工智能"], &["000858.SZ"]);
        store.insert_policy(&[a, b, c]).unwrap();

        let pol = store.policy_by_category(Category::Policy, 10).unwrap();
        assert_eq!(pol.len(), 1);
        assert_eq!(pol[0].id, "a");
        let ind = store.policy_by_category(Category::Industry, 10).unwrap();
        assert_eq!(ind.len(), 1);
        assert_eq!(ind[0].id, "c");
        assert!(store.policy_by_category(Category::Company, 10).unwrap().is_empty());

        // 标签整词匹配："货币政策" 命中 a、b；"财政政策" 只命中 b；"货币" 不算命中
        let m = store.policy_by_tag("货币政策", 10).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].id, "b");
        assert_eq!(m[1].id, "a");
        let f = store.policy_by_tag("财政政策", 10).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].id, "b");
        assert!(store.policy_by_tag("货币", 10).unwrap().is_empty());
        assert!(store.policy_by_tag("不存在", 10).unwrap().is_empty());

        // 股票：归一化 600519 → 600519.SH 命中 a、b
        let s = store.policy_by_stock("600519", 10).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].id, "b");
        assert_eq!(s[1].id, "a");
        let s2 = store.policy_by_stock("sz000858", 10).unwrap();
        assert_eq!(s2.len(), 2);
        assert_eq!(s2[0].id, "b");
        assert_eq!(s2[1].id, "c");
        assert!(store.policy_by_stock("601318", 10).unwrap().is_empty());

        let counts = store.policy_counts_by_category().unwrap();
        assert_eq!(counts.len(), 3);
        assert_eq!(counts[0].1, 1);
        assert!(counts.iter().any(|(c, n)| c == "政策" && *n == 1));
        assert!(counts.iter().any(|(c, n)| c == "宏观" && *n == 1));
        assert!(counts.iter().any(|(c, n)| c == "行业" && *n == 1));
    }

    #[test]
    fn policy_empty_writes_are_noops() {
        let store = RealtimeStore::open_in_memory().unwrap();
        assert_eq!(store.insert_policy(&[]).unwrap(), 0);
        assert_eq!(store.policy_count().unwrap(), 0);
        assert!(store.latest_policy(5).unwrap().is_empty());
        assert!(store.policy_by_category(Category::Policy, 5).unwrap().is_empty());
        assert!(store.policy_by_tag("货币政策", 5).unwrap().is_empty());
        assert!(store.policy_by_stock("600519", 5).unwrap().is_empty());
        assert!(store.policy_counts_by_category().unwrap().is_empty());
    }

    #[test]
    fn quotes_upsert_and_latest() {
        let store = RealtimeStore::open_in_memory().unwrap();
        let n = store
            .upsert_quotes(&[quote("600000.SH", 100, 10.0), quote("000300.SH", 100, 3900.0)])
            .unwrap();
        assert_eq!(n, 2);
        assert_eq!(store.counts().unwrap(), (2, 0));

        // 同 (code, ts) 覆盖更新
        store.upsert_quotes(&[quote("600000.SH", 100, 10.5)]).unwrap();
        assert_eq!(store.counts().unwrap().0, 2);

        // 新时间戳 → 追加
        store.upsert_quotes(&[quote("600000.SH", 200, 11.0)]).unwrap();
        assert_eq!(store.counts().unwrap().0, 3);

        let latest = store.latest_quotes().unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].code, "000300.SH");
        assert_eq!(latest[0].price, 3900.0);
        assert_eq!(latest[1].code, "600000.SH");
        assert_eq!(latest[1].ts, 200);
        assert_eq!(latest[1].price, 11.0);
        assert_eq!(latest[1].name, "测试");
        assert_eq!(latest[1].source, "eastmoney");

        let hist = store.quote_history("600000.SH", 10).unwrap();
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].ts, 200);
        assert_eq!(hist[1].ts, 100);
        assert_eq!(hist[1].price, 10.5); // 被覆盖后的值
        let hist1 = store.quote_history("sh600000", 1).unwrap();
        assert_eq!(hist1.len(), 1);
        assert_eq!(hist1[0].ts, 200);
    }

    #[test]
    fn quotes_prune() {
        let store = RealtimeStore::open_in_memory().unwrap();
        store
            .upsert_quotes(&[quote("600000.SH", 100, 10.0), quote("600000.SH", 200, 11.0)])
            .unwrap();
        let removed = store.prune_quotes_before(150).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(store.counts().unwrap().0, 1);
        assert_eq!(store.latest_quotes().unwrap()[0].ts, 200);
    }

    #[test]
    fn news_insert_is_idempotent_and_orders_desc() {
        let store = RealtimeStore::open_in_memory().unwrap();
        let a = news("1", "cls", 100, "标题A", "正文A");
        let b = news("2", "eastmoney", 300, "标题B", "正文B");
        let c = news("3", "sina7x24", 200, "标题C", "正文C");
        let inserted = store.insert_news(&[a.clone(), b.clone(), c.clone()]).unwrap();
        assert_eq!(inserted, 3);
        assert_eq!(store.counts().unwrap(), (0, 3));

        // 重复写入（同 hash）被忽略
        let inserted_again = store.insert_news(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(inserted_again, 0);
        assert_eq!(store.counts().unwrap(), (0, 3));

        // 同内容不同 id/来源（哈希相同）也被忽略
        let dup = news("9", "other", 999, "标题A", "正文A");
        assert_eq!(store.insert_news(&[dup]).unwrap(), 0);

        // 新内容追加
        let d = news("4", "cls", 400, "标题D", "正文D");
        assert_eq!(store.insert_news(&[d]).unwrap(), 1);
        assert_eq!(store.counts().unwrap(), (0, 4));

        let latest = store.latest_news(10).unwrap();
        assert_eq!(latest.len(), 4);
        assert_eq!(latest[0].ts, 400);
        assert_eq!(latest[1].ts, 300);
        assert_eq!(latest[2].ts, 200);
        assert_eq!(latest[3].ts, 100);
        assert_eq!(latest[1].title, "标题B");
        assert_eq!(latest[1].url, "https://example.com/2");
        assert_eq!(latest[1].hash, content_hash("标题B", "正文B"));

        let top2 = store.latest_news(2).unwrap();
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].ts, 400);
        assert_eq!(top2[1].ts, 300);
    }

    #[test]
    fn empty_writes_are_noops() {
        let store = RealtimeStore::open_in_memory().unwrap();
        assert_eq!(store.upsert_quotes(&[]).unwrap(), 0);
        assert_eq!(store.insert_news(&[]).unwrap(), 0);
        assert!(store.latest_quotes().unwrap().is_empty());
        assert!(store.latest_news(5).unwrap().is_empty());
    }

    #[test]
    fn open_file_creates_directory_and_schema() {
        let dir = std::env::temp_dir().join(format!("qrealtime_test_{}", std::process::id()));
        let path = dir.join("nested").join("realtime.duckdb");
        let _ = std::fs::remove_dir_all(&dir);
        {
            let store = RealtimeStore::open(&path).unwrap();
            store.upsert_quotes(&[quote("600000.SH", 1, 10.0)]).unwrap();
            assert_eq!(store.counts().unwrap().0, 1);
        }
        assert!(path.is_file());
        // 重新打开：表已存在（CREATE TABLE IF NOT EXISTS 幂等），数据仍在
        {
            let store = RealtimeStore::open(&path).unwrap();
            assert_eq!(store.counts().unwrap().0, 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_path_uses_realtime_file_name() {
        assert!(default_realtime_db_path().ends_with("realtime.duckdb"));
    }
}
