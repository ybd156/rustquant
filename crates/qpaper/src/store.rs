//! 虚拟资金池持久化（DuckDB，独立文件 `.cache/paper.duckdb`）。
//!
//! 表：
//! - paper_pools      资金池（参数、状态、现金、已处理交易日游标）
//! - paper_signals    调仓预测（只追加）
//! - paper_orders     委托（只追加）
//! - paper_trades     成交/拒绝回报（只追加）
//! - paper_nav        每日净值（只追加）
//! - paper_runs       每日执行记录（只追加；同一池同一交易日唯一 → 幂等）
//! - paper_positions  当前持仓快照（可整体替换）
//!
//! 账本表只做 INSERT，不提供 UPDATE/DELETE；重置池时才整池清空。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use duckdb::{params, Connection};

use crate::model::*;

const POOL_COLS: &str = "pool_id, name, strategy, lookback, top_n, rebalance, market_filter, board, min_amount, min_list_days, exclude_st, universe_codes, commission_rate, commission_min, stamp_duty_rate, transfer_fee_rate, slippage_bps, initial_capital, start_date, status, day_index, last_date, last_signal_date, pending_signal_date, cash, created_at, updated_at, regime_overlay";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS paper_pools (
    pool_id VARCHAR PRIMARY KEY,
    name VARCHAR,
    strategy VARCHAR,
    lookback INTEGER,
    top_n INTEGER,
    rebalance INTEGER,
    market_filter VARCHAR,
    board VARCHAR,
    min_amount DOUBLE,
    min_list_days INTEGER,
    exclude_st BOOLEAN,
    universe_codes VARCHAR,
    commission_rate DOUBLE,
    commission_min DOUBLE,
    stamp_duty_rate DOUBLE,
    transfer_fee_rate DOUBLE,
    slippage_bps DOUBLE,
    initial_capital DOUBLE,
    start_date VARCHAR,
    status VARCHAR,
    day_index BIGINT,
    last_date VARCHAR,
    last_signal_date VARCHAR,
    pending_signal_date VARCHAR,
    cash DOUBLE,
    created_at VARCHAR,
    updated_at VARCHAR,
    regime_overlay VARCHAR DEFAULT ''
);
CREATE TABLE IF NOT EXISTS paper_signals (
    pool_id VARCHAR,
    signal_date VARCHAR,
    rank_no INTEGER,
    symbol VARCHAR,
    score DOUBLE,
    weight DOUBLE,
    close_price DOUBLE,
    created_at VARCHAR,
    PRIMARY KEY (pool_id, signal_date, rank_no)
);
CREATE TABLE IF NOT EXISTS paper_orders (
    order_id VARCHAR PRIMARY KEY,
    pool_id VARCHAR,
    signal_date VARCHAR,
    symbol VARCHAR,
    side VARCHAR,
    qty BIGINT,
    ref_price DOUBLE,
    reason VARCHAR,
    created_at VARCHAR
);
CREATE TABLE IF NOT EXISTS paper_trades (
    trade_id VARCHAR PRIMARY KEY,
    order_id VARCHAR,
    pool_id VARCHAR,
    signal_date VARCHAR,
    trade_date VARCHAR,
    symbol VARCHAR,
    side VARCHAR,
    qty BIGINT,
    price DOUBLE,
    amount DOUBLE,
    fee DOUBLE,
    status VARCHAR,
    note VARCHAR,
    created_at VARCHAR
);
CREATE TABLE IF NOT EXISTS paper_positions (
    pool_id VARCHAR,
    symbol VARCHAR,
    qty BIGINT,
    available BIGINT,
    avg_cost DOUBLE,
    last_price DOUBLE,
    market_value DOUBLE,
    unrealized_pnl DOUBLE,
    updated_date VARCHAR,
    PRIMARY KEY (pool_id, symbol)
);
CREATE TABLE IF NOT EXISTS paper_nav (
    pool_id VARCHAR,
    trade_date VARCHAR,
    nav DOUBLE,
    bench_nav DOUBLE,
    equity DOUBLE,
    cash DOUBLE,
    market_value DOUBLE,
    daily_pnl DOUBLE,
    benchmark_close DOUBLE,
    created_at VARCHAR,
    PRIMARY KEY (pool_id, trade_date)
);
CREATE TABLE IF NOT EXISTS paper_runs (
    pool_id VARCHAR,
    trade_date VARCHAR,
    executed_signal_date VARCHAR,
    new_signal_date VARCHAR,
    n_orders INTEGER,
    n_filled INTEGER,
    n_rejected INTEGER,
    nav DOUBLE,
    equity DOUBLE,
    cash DOUBLE,
    secs DOUBLE,
    data_source VARCHAR,
    created_at VARCHAR,
    regime_state VARCHAR DEFAULT 'off',
    regime_p_high DOUBLE DEFAULT 0.0,
    regime_asof VARCHAR DEFAULT '',
    target_exposure DOUBLE DEFAULT 1.0,
    regime_note VARCHAR DEFAULT '',
    PRIMARY KEY (pool_id, trade_date)
);
CREATE TABLE IF NOT EXISTS paper_auto_state (
    id INTEGER PRIMARY KEY,
    enabled BOOLEAN,
    last_check_at VARCHAR,
    last_data_date VARCHAR,
    last_status VARCHAR,
    last_message VARCHAR,
    updated_at VARCHAR
);
CREATE TABLE IF NOT EXISTS paper_auto_runs (
    run_id VARCHAR,
    trigger VARCHAR,
    data_date VARCHAR,
    started_at VARCHAR,
    finished_at VARCHAR,
    secs DOUBLE,
    pools_total INTEGER,
    pools_run INTEGER,
    pools_skipped INTEGER,
    n_candidates INTEGER,
    status VARCHAR,
    message VARCHAR,
    created_at VARCHAR
);
CREATE TABLE IF NOT EXISTS paper_candidates (
    trade_date VARCHAR,
    strategy VARCHAR,
    symbol VARCHAR,
    rank INTEGER,
    score DOUBLE,
    pool_id VARCHAR,
    created_at VARCHAR,
    PRIMARY KEY (trade_date, strategy, symbol, pool_id)
);
"#;

/// 旧库迁移：`CREATE TABLE IF NOT EXISTS` 不会给已存在的表加列，这里按列存在性补列。
/// - `paper_pools.regime_overlay`（Regime 降仓叠加层，默认 ''）
/// - `paper_runs.regime_state / regime_p_high / regime_asof / target_exposure / regime_note`
fn migrate_conn(conn: &Connection) -> Result<()> {
    let adds: [(&str, &str, &str); 6] = [
        ("paper_pools", "regime_overlay", "VARCHAR DEFAULT ''"),
        ("paper_runs", "regime_state", "VARCHAR DEFAULT 'off'"),
        ("paper_runs", "regime_p_high", "DOUBLE DEFAULT 0.0"),
        ("paper_runs", "regime_asof", "VARCHAR DEFAULT ''"),
        ("paper_runs", "target_exposure", "DOUBLE DEFAULT 1.0"),
        ("paper_runs", "regime_note", "VARCHAR DEFAULT ''"),
    ];
    for (table, col, ddl) in adds {
        if !column_exists(conn, table, col)? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {ddl}"))
                .with_context(|| format!("迁移旧库失败：{table} 增加列 {col}"))?;
        }
    }
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM information_schema.columns WHERE table_name = ? AND column_name = ?",
        params![table, col],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// 默认数据库路径：`RUSTQUANT_PAPER_DB` 环境变量，否则 `<workspace>/.cache/paper.duckdb`。
pub fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_PAPER_DB") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    match qcore::workspace_root() {
        Some(root) => root.join(".cache").join("paper.duckdb"),
        None => PathBuf::from(".cache").join("paper.duckdb"),
    }
}

/// 资金池存储（DuckDB 单连接 + 互斥锁；桌面端后台线程与界面共用）。
#[derive(Clone)]
pub struct PaperStore {
    conn: Arc<Mutex<Connection>>,
    path: Arc<PathBuf>,
}

impl PaperStore {
    /// 打开（或创建）数据库文件并确保表结构存在。
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败: {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("打开虚拟资金池数据库失败: {}", path.display()))?;
        conn.execute_batch("SET TimeZone='UTC';")?;
        conn.execute_batch(SCHEMA)
            .context("初始化虚拟资金池表结构失败")?;
        migrate_conn(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Arc::new(path.to_path_buf()),
        })
    }

    /// 打开默认数据库（`.cache/paper.duckdb`）。
    pub fn open_default() -> Result<Self> {
        Self::open(&default_db_path())
    }

    /// 数据库文件路径。
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// 在锁内访问底层连接（引擎用它在单事务里写账本）。
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| anyhow!("虚拟资金池数据库锁已失效"))?;
        f(&guard)
    }

    // ---------- 池 ----------

    /// 所有池（按创建时间）。
    pub fn list_pools(&self) -> Result<Vec<Pool>> {
        self.with_conn(|conn| {
            let sql = format!("SELECT {POOL_COLS} FROM paper_pools ORDER BY created_at, pool_id");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| Ok(row_to_pool(r)))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r??);
            }
            Ok(out)
        })
    }

    /// 取单个池。
    pub fn get_pool(&self, pool_id: &str) -> Result<Option<Pool>> {
        self.with_conn(|conn| get_pool_conn(conn, pool_id))
    }

    /// 新建池。
    pub fn insert_pool(&self, p: &Pool) -> Result<()> {
        self.with_conn(|conn| insert_pool_conn(conn, p))
    }

    /// 更新池（参数 + 运行状态 + 现金 + 游标）。
    pub fn update_pool(&self, p: &Pool) -> Result<()> {
        self.with_conn(|conn| update_pool_conn(conn, p))
    }

    /// 修改状态（running / stopped / archived）。
    pub fn set_status(&self, pool_id: &str, status: &str) -> Result<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE paper_pools SET status = ?, updated_at = ? WHERE pool_id = ?",
                params![status, now_local(), pool_id],
            )?;
            if n == 0 {
                return Err(anyhow!("资金池不存在: {pool_id}"));
            }
            Ok(())
        })
    }

    /// 删除一个从未执行过的池；已有账本的池只能归档。
    pub fn delete_pool(&self, pool_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM paper_runs WHERE pool_id = ?",
                params![pool_id],
                |r| r.get(0),
            )?;
            if n > 0 {
                return Err(anyhow!("该池已有交易记录，不能删除；请改用「归档」保留历史"));
            }
            let m: i64 = conn.query_row(
                "SELECT COUNT(*) FROM paper_orders WHERE pool_id = ?",
                params![pool_id],
                |r| r.get(0),
            )?;
            if m > 0 {
                return Err(anyhow!("该池已有委托记录，不能删除；请改用「归档」保留历史"));
            }
            conn.execute("DELETE FROM paper_pools WHERE pool_id = ?", params![pool_id])?;
            Ok(())
        })
    }

    /// 重置池：清空该池全部账本与持仓，游标归零，现金恢复为初始资金，状态置为 running。
    pub fn reset_pool(&self, pool_id: &str) -> Result<()> {
        self.with_conn(|conn| {
            let Some(mut p) = get_pool_conn(conn, pool_id)? else {
                return Err(anyhow!("资金池不存在: {pool_id}"));
            };
            in_tx(conn, |c| {
                for t in [
                    "paper_signals",
                    "paper_orders",
                    "paper_trades",
                    "paper_positions",
                    "paper_nav",
                    "paper_runs",
                ] {
                    c.execute(&format!("DELETE FROM {t} WHERE pool_id = ?"), params![pool_id])?;
                }
                p.day_index = 0;
                p.last_date.clear();
                p.last_signal_date.clear();
                p.pending_signal_date.clear();
                p.cash = p.config.initial_capital;
                p.status = STATUS_RUNNING.to_string();
                p.updated_at = now_local();
                update_pool_conn(c, &p)
            })
        })
    }

    // ---------- 查询（界面） ----------

    /// 所有池的汇总。
    pub fn list_summaries(&self) -> Result<Vec<PoolSummary>> {
        self.with_conn(|conn| {
            let pools = list_pools_conn(conn)?;
            let mut out = Vec::new();
            for p in pools {
                out.push(summary_conn(conn, p)?);
            }
            Ok(out)
        })
    }

    /// 单个池的汇总。
    pub fn summary(&self, pool_id: &str) -> Result<Option<PoolSummary>> {
        self.with_conn(|conn| {
            match get_pool_conn(conn, pool_id)? {
                Some(p) => Ok(Some(summary_conn(conn, p)?)),
                None => Ok(None),
            }
        })
    }

    /// 单个池的完整详情。
    pub fn detail(&self, pool_id: &str) -> Result<Option<PoolDetail>> {
        self.with_conn(|conn| {
            let Some(p) = get_pool_conn(conn, pool_id)? else {
                return Ok(None);
            };
            let summary = summary_conn(conn, p)?;
            let nav = nav_conn(conn, pool_id)?;
            let positions = positions_conn(conn, pool_id)?;
            let orders = orders_conn(conn, pool_id, 300)?;
            let trades = trades_conn(conn, pool_id, 300)?;
            let signals = match nav.last() {
                Some(n) => signals_conn(conn, pool_id, &n.trade_date)?,
                None => Vec::new(),
            };
            let runs = runs_conn(conn, pool_id, 40)?;
            Ok(Some(PoolDetail {
                summary,
                nav,
                positions,
                orders,
                trades,
                signals,
                runs,
            }))
        })
    }

    /// 某池每日净值（按日期升序）。
    pub fn nav_rows(&self, pool_id: &str) -> Result<Vec<NavRow>> {
        self.with_conn(|conn| nav_conn(conn, pool_id))
    }

    /// 某池当前持仓。
    pub fn positions(&self, pool_id: &str) -> Result<Vec<PositionRow>> {
        self.with_conn(|conn| positions_conn(conn, pool_id))
    }

    /// 某池委托（最新在前）。
    pub fn orders(&self, pool_id: &str, limit: usize) -> Result<Vec<OrderRow>> {
        self.with_conn(|conn| orders_conn(conn, pool_id, limit))
    }

    /// 某池成交/拒绝回报（最新在前）。
    pub fn trades(&self, pool_id: &str, limit: usize) -> Result<Vec<TradeRow>> {
        self.with_conn(|conn| trades_conn(conn, pool_id, limit))
    }

    /// 某池某信号日的预测名单（按排名）。
    pub fn signals(&self, pool_id: &str, signal_date: &str) -> Result<Vec<SignalRow>> {
        self.with_conn(|conn| signals_conn(conn, pool_id, signal_date))
    }

    /// 某池执行记录（最新在前）。
    pub fn runs(&self, pool_id: &str, limit: usize) -> Result<Vec<RunRow>> {
        self.with_conn(|conn| runs_conn(conn, pool_id, limit))
    }

    /// 某池最近一次执行记录。
    pub fn latest_run(&self, pool_id: &str) -> Result<Option<RunRow>> {
        self.with_conn(|conn| {
            let mut v = runs_conn(conn, pool_id, 1)?;
            Ok(v.pop())
        })
    }

    // ---------- 每日自动任务 ----------

    /// 自动模式状态（不存在时返回默认：开启、无历史）。
    pub fn auto_state(&self) -> Result<AutoState> {
        self.with_conn(|conn| auto_state_conn(conn))
    }

    /// 保存自动模式状态（单行 upsert）。
    pub fn save_auto_state(&self, s: &AutoState) -> Result<()> {
        self.with_conn(|conn| save_auto_state_conn(conn, s))
    }

    /// 追加一条自动任务运行记录。
    pub fn insert_auto_run(&self, r: &AutoRunRow) -> Result<()> {
        self.with_conn(|conn| insert_auto_run_conn(conn, r))
    }

    /// 最近的自动任务运行记录（最新在前）。
    pub fn auto_runs(&self, limit: usize) -> Result<Vec<AutoRunRow>> {
        self.with_conn(|conn| auto_runs_conn(conn, limit))
    }

    /// 写入每日候选名单（已存在的行忽略 → 幂等、不改写历史）。
    pub fn insert_candidates(&self, rows: &[CandidateRow]) -> Result<usize> {
        self.with_conn(|conn| insert_candidates_conn(conn, rows))
    }

    /// 某交易日候选名单（可按策略过滤；按策略、rank 排序）。
    pub fn candidates(&self, trade_date: &str, strategy: Option<&str>) -> Result<Vec<CandidateRow>> {
        self.with_conn(|conn| candidates_conn(conn, trade_date, strategy))
    }

    /// 最新交易日的候选名单（返回交易日 + 行）。
    pub fn latest_candidates(&self) -> Result<(String, Vec<CandidateRow>)> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT MAX(trade_date) FROM paper_candidates")?;
            let mut rows = stmt.query([])?;
            let d: Option<String> = match rows.next()? {
                Some(r) => r.get(0)?,
                None => None,
            };
            let Some(d) = d else {
                return Ok((String::new(), Vec::new()));
            };
            let list = candidates_conn(conn, &d, None)?;
            Ok((d, list))
        })
    }
}

// ---------- 事务 ----------

/// 在单个事务里执行；出错回滚。
pub fn in_tx<T>(conn: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    conn.execute_batch("BEGIN TRANSACTION")?;
    match f(conn) {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

// ---------- 池读写 ----------

fn row_to_pool(r: &duckdb::Row) -> duckdb::Result<Pool> {
    let codes: String = r.get(11)?;
    let universe_codes = if codes.trim().is_empty() {
        Vec::new()
    } else {
        codes.split(',').map(|s| s.trim().to_string()).collect()
    };
    Ok(Pool {
        pool_id: r.get(0)?,
        config: PoolConfig {
            name: r.get(1)?,
            strategy: r.get(2)?,
            lookback: r.get::<_, i32>(3)?.max(1) as usize,
            top: r.get::<_, i32>(4)?.max(1) as usize,
            rebalance: r.get::<_, i32>(5)?.max(1) as usize,
            market_filter: r.get(6)?,
            board: r.get(7)?,
            min_amount: r.get(8)?,
            min_list_days: r.get(9)?,
            exclude_st: r.get(10)?,
            universe_codes,
            commission_rate: r.get(12)?,
            commission_min: r.get(13)?,
            stamp_duty_rate: r.get(14)?,
            transfer_fee_rate: r.get(15)?,
            slippage_bps: r.get(16)?,
            initial_capital: r.get(17)?,
            start_date: r.get(18)?,
            regime_overlay: r.get(27)?,
        },
        status: r.get(19)?,
        day_index: r.get(20)?,
        last_date: r.get(21)?,
        last_signal_date: r.get(22)?,
        pending_signal_date: r.get(23)?,
        cash: r.get(24)?,
        created_at: r.get(25)?,
        updated_at: r.get(26)?,
    })
}

fn pool_universe_string(p: &Pool) -> String {
    p.config.universe_list().join(",")
}

pub fn get_pool_conn(conn: &Connection, pool_id: &str) -> Result<Option<Pool>> {
    let sql = format!("SELECT {POOL_COLS} FROM paper_pools WHERE pool_id = ?");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params![pool_id])?;
    match rows.next()? {
        Some(r) => Ok(Some(row_to_pool(r)?)),
        None => Ok(None),
    }
}

pub fn list_pools_conn(conn: &Connection) -> Result<Vec<Pool>> {
    let sql = format!("SELECT {POOL_COLS} FROM paper_pools ORDER BY created_at, pool_id");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| Ok(row_to_pool(r)))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r??);
    }
    Ok(out)
}

pub fn insert_pool_conn(conn: &Connection, p: &Pool) -> Result<()> {
    let c = &p.config;
    let sql = format!(
        "INSERT INTO paper_pools ({POOL_COLS}) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
    );
    conn.execute(
        &sql,
        params![
            p.pool_id,
            c.name,
            c.strategy,
            c.lookback as i32,
            c.top as i32,
            c.rebalance as i32,
            c.market_filter,
            c.board,
            c.min_amount,
            c.min_list_days,
            c.exclude_st,
            pool_universe_string(p),
            c.commission_rate,
            c.commission_min,
            c.stamp_duty_rate,
            c.transfer_fee_rate,
            c.slippage_bps,
            c.initial_capital,
            c.start_date,
            p.status,
            p.day_index,
            p.last_date,
            p.last_signal_date,
            p.pending_signal_date,
            p.cash,
            p.created_at,
            p.updated_at,
            c.regime_overlay,
        ],
    )?;
    Ok(())
}

pub fn update_pool_conn(conn: &Connection, p: &Pool) -> Result<()> {
    let c = &p.config;
    conn.execute(
        "UPDATE paper_pools SET name=?, strategy=?, lookback=?, top_n=?, rebalance=?, market_filter=?, board=?, min_amount=?, min_list_days=?, exclude_st=?, universe_codes=?, commission_rate=?, commission_min=?, stamp_duty_rate=?, transfer_fee_rate=?, slippage_bps=?, initial_capital=?, start_date=?, status=?, day_index=?, last_date=?, last_signal_date=?, pending_signal_date=?, cash=?, updated_at=?, regime_overlay=? WHERE pool_id=?",
        params![
            c.name,
            c.strategy,
            c.lookback as i32,
            c.top as i32,
            c.rebalance as i32,
            c.market_filter,
            c.board,
            c.min_amount,
            c.min_list_days,
            c.exclude_st,
            pool_universe_string(p),
            c.commission_rate,
            c.commission_min,
            c.stamp_duty_rate,
            c.transfer_fee_rate,
            c.slippage_bps,
            c.initial_capital,
            c.start_date,
            p.status,
            p.day_index,
            p.last_date,
            p.last_signal_date,
            p.pending_signal_date,
            p.cash,
            p.updated_at,
            c.regime_overlay,
            p.pool_id,
        ],
    )?;
    Ok(())
}

// ---------- 只追加账本 ----------

pub fn insert_signal_conn(conn: &Connection, s: &SignalRow) -> Result<()> {
    conn.execute(
        "INSERT INTO paper_signals (pool_id, signal_date, rank_no, symbol, score, weight, close_price, created_at) VALUES (?,?,?,?,?,?,?,?)",
        params![
            s.pool_id,
            s.signal_date,
            s.rank_no,
            s.symbol,
            s.score,
            s.weight,
            s.close_price,
            s.created_at
        ],
    )?;
    Ok(())
}

pub fn insert_order_conn(conn: &Connection, o: &OrderRow) -> Result<()> {
    conn.execute(
        "INSERT INTO paper_orders (order_id, pool_id, signal_date, symbol, side, qty, ref_price, reason, created_at) VALUES (?,?,?,?,?,?,?,?,?)",
        params![
            o.order_id,
            o.pool_id,
            o.signal_date,
            o.symbol,
            o.side,
            o.qty,
            o.ref_price,
            o.reason,
            o.created_at
        ],
    )?;
    Ok(())
}

pub fn insert_trade_conn(conn: &Connection, t: &TradeRow) -> Result<()> {
    conn.execute(
        "INSERT INTO paper_trades (trade_id, order_id, pool_id, signal_date, trade_date, symbol, side, qty, price, amount, fee, status, note, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            t.trade_id,
            t.order_id,
            t.pool_id,
            t.signal_date,
            t.trade_date,
            t.symbol,
            t.side,
            t.qty,
            t.price,
            t.amount,
            t.fee,
            t.status,
            t.note,
            t.created_at
        ],
    )?;
    Ok(())
}

pub fn insert_nav_conn(conn: &Connection, n: &NavRow) -> Result<()> {
    conn.execute(
        "INSERT INTO paper_nav (pool_id, trade_date, nav, bench_nav, equity, cash, market_value, daily_pnl, benchmark_close, created_at) VALUES (?,?,?,?,?,?,?,?,?,?)",
        params![
            n.pool_id,
            n.trade_date,
            n.nav,
            n.bench_nav,
            n.equity,
            n.cash,
            n.market_value,
            n.daily_pnl,
            n.benchmark_close,
            n.created_at
        ],
    )?;
    Ok(())
}

pub fn insert_run_conn(conn: &Connection, r: &RunRow) -> Result<()> {
    conn.execute(
        "INSERT INTO paper_runs (pool_id, trade_date, executed_signal_date, new_signal_date, n_orders, n_filled, n_rejected, nav, equity, cash, secs, data_source, created_at, regime_state, regime_p_high, regime_asof, target_exposure, regime_note) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            r.pool_id,
            r.trade_date,
            r.executed_signal_date,
            r.new_signal_date,
            r.n_orders,
            r.n_filled,
            r.n_rejected,
            r.nav,
            r.equity,
            r.cash,
            r.secs,
            r.data_source,
            r.created_at,
            r.regime_state,
            r.regime_p_high,
            r.regime_asof,
            r.target_exposure,
            r.regime_note
        ],
    )?;
    Ok(())
}

/// 某池某交易日是否已有执行记录（幂等凭据）。
pub fn run_exists_conn(conn: &Connection, pool_id: &str, trade_date: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM paper_runs WHERE pool_id = ? AND trade_date = ?",
        params![pool_id, trade_date],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// 整体替换某池的持仓快照。
pub fn replace_positions_conn(
    conn: &Connection,
    pool_id: &str,
    rows: &[PositionRow],
) -> Result<()> {
    conn.execute("DELETE FROM paper_positions WHERE pool_id = ?", params![pool_id])?;
    for p in rows {
        if p.qty <= 0 {
            continue;
        }
        conn.execute(
            "INSERT INTO paper_positions (pool_id, symbol, qty, available, avg_cost, last_price, market_value, unrealized_pnl, updated_date) VALUES (?,?,?,?,?,?,?,?,?)",
            params![
                p.pool_id,
                p.symbol,
                p.qty,
                p.available,
                p.avg_cost,
                p.last_price,
                p.market_value,
                p.unrealized_pnl,
                p.updated_date
            ],
        )?;
    }
    Ok(())
}

// ---------- 账本查询 ----------

/// 某池每日净值（按日期升序）。
pub fn nav_conn(conn: &Connection, pool_id: &str) -> Result<Vec<NavRow>> {
    let mut stmt = conn.prepare(
        "SELECT pool_id, trade_date, nav, bench_nav, equity, cash, market_value, daily_pnl, benchmark_close, created_at FROM paper_nav WHERE pool_id = ? ORDER BY trade_date",
    )?;
    let rows = stmt.query_map(params![pool_id], |r| {
        Ok(NavRow {
            pool_id: r.get(0)?,
            trade_date: r.get(1)?,
            nav: r.get(2)?,
            bench_nav: r.get(3)?,
            equity: r.get(4)?,
            cash: r.get(5)?,
            market_value: r.get(6)?,
            daily_pnl: r.get(7)?,
            benchmark_close: r.get(8)?,
            created_at: r.get(9)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 某池当前持仓（按市值降序）。
pub fn positions_conn(conn: &Connection, pool_id: &str) -> Result<Vec<PositionRow>> {
    let mut stmt = conn.prepare(
        "SELECT pool_id, symbol, qty, available, avg_cost, last_price, market_value, unrealized_pnl, updated_date FROM paper_positions WHERE pool_id = ? ORDER BY market_value DESC, symbol",
    )?;
    let rows = stmt.query_map(params![pool_id], |r| {
        Ok(PositionRow {
            pool_id: r.get(0)?,
            symbol: r.get(1)?,
            qty: r.get(2)?,
            available: r.get(3)?,
            avg_cost: r.get(4)?,
            last_price: r.get(5)?,
            market_value: r.get(6)?,
            unrealized_pnl: r.get(7)?,
            updated_date: r.get(8)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn orders_conn(conn: &Connection, pool_id: &str, limit: usize) -> Result<Vec<OrderRow>> {
    let mut stmt = conn.prepare(
        "SELECT order_id, pool_id, signal_date, symbol, side, qty, ref_price, reason, created_at FROM paper_orders WHERE pool_id = ? ORDER BY signal_date DESC, order_id DESC LIMIT ?",
    )?;
    let rows = stmt.query_map(params![pool_id, limit as i64], |r| {
        Ok(OrderRow {
            order_id: r.get(0)?,
            pool_id: r.get(1)?,
            signal_date: r.get(2)?,
            symbol: r.get(3)?,
            side: r.get(4)?,
            qty: r.get(5)?,
            ref_price: r.get(6)?,
            reason: r.get(7)?,
            created_at: r.get(8)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 某池某信号日的全部委托（按 order_id）。
pub fn orders_for_signal_conn(
    conn: &Connection,
    pool_id: &str,
    signal_date: &str,
) -> Result<Vec<OrderRow>> {
    let mut stmt = conn.prepare(
        "SELECT order_id, pool_id, signal_date, symbol, side, qty, ref_price, reason, created_at FROM paper_orders WHERE pool_id = ? AND signal_date = ? ORDER BY order_id",
    )?;
    let rows = stmt.query_map(params![pool_id, signal_date], |r| {
        Ok(OrderRow {
            order_id: r.get(0)?,
            pool_id: r.get(1)?,
            signal_date: r.get(2)?,
            symbol: r.get(3)?,
            side: r.get(4)?,
            qty: r.get(5)?,
            ref_price: r.get(6)?,
            reason: r.get(7)?,
            created_at: r.get(8)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 某池已产生回报（成交/拒绝）的委托号集合。
pub fn traded_order_ids_conn(conn: &Connection, pool_id: &str) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare("SELECT order_id FROM paper_trades WHERE pool_id = ?")?;
    let rows = stmt.query_map(params![pool_id], |r| r.get::<_, String>(0))?;
    let mut out = std::collections::HashSet::new();
    for r in rows {
        out.insert(r?);
    }
    Ok(out)
}

fn trades_conn(conn: &Connection, pool_id: &str, limit: usize) -> Result<Vec<TradeRow>> {
    let mut stmt = conn.prepare(
        "SELECT trade_id, order_id, pool_id, signal_date, trade_date, symbol, side, qty, price, amount, fee, status, note, created_at FROM paper_trades WHERE pool_id = ? ORDER BY trade_date DESC, trade_id DESC LIMIT ?",
    )?;
    let rows = stmt.query_map(params![pool_id, limit as i64], |r| {
        Ok(TradeRow {
            trade_id: r.get(0)?,
            order_id: r.get(1)?,
            pool_id: r.get(2)?,
            signal_date: r.get(3)?,
            trade_date: r.get(4)?,
            symbol: r.get(5)?,
            side: r.get(6)?,
            qty: r.get(7)?,
            price: r.get(8)?,
            amount: r.get(9)?,
            fee: r.get(10)?,
            status: r.get(11)?,
            note: r.get(12)?,
            created_at: r.get(13)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn signals_conn(conn: &Connection, pool_id: &str, signal_date: &str) -> Result<Vec<SignalRow>> {
    let mut stmt = conn.prepare(
        "SELECT pool_id, signal_date, rank_no, symbol, score, weight, close_price, created_at FROM paper_signals WHERE pool_id = ? AND signal_date = ? ORDER BY rank_no",
    )?;
    let rows = stmt.query_map(params![pool_id, signal_date], |r| {
        Ok(SignalRow {
            pool_id: r.get(0)?,
            signal_date: r.get(1)?,
            rank_no: r.get(2)?,
            symbol: r.get(3)?,
            score: r.get(4)?,
            weight: r.get(5)?,
            close_price: r.get(6)?,
            created_at: r.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn runs_conn(conn: &Connection, pool_id: &str, limit: usize) -> Result<Vec<RunRow>> {
    let mut stmt = conn.prepare(
        "SELECT pool_id, trade_date, executed_signal_date, new_signal_date, n_orders, n_filled, n_rejected, nav, equity, cash, secs, data_source, created_at, regime_state, regime_p_high, regime_asof, target_exposure, regime_note FROM paper_runs WHERE pool_id = ? ORDER BY trade_date DESC LIMIT ?",
    )?;
    let rows = stmt.query_map(params![pool_id, limit as i64], |r| {
        Ok(RunRow {
            pool_id: r.get(0)?,
            trade_date: r.get(1)?,
            executed_signal_date: r.get(2)?,
            new_signal_date: r.get(3)?,
            n_orders: r.get(4)?,
            n_filled: r.get(5)?,
            n_rejected: r.get(6)?,
            nav: r.get(7)?,
            equity: r.get(8)?,
            cash: r.get(9)?,
            secs: r.get(10)?,
            data_source: r.get(11)?,
            created_at: r.get(12)?,
            regime_state: r.get(13)?,
            regime_p_high: r.get(14)?,
            regime_asof: r.get(15)?,
            target_exposure: r.get(16)?,
            regime_note: r.get(17)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn count_conn(conn: &Connection, table: &str, pool_id: &str) -> Result<i64> {
    let n: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE pool_id = ?"),
        params![pool_id],
        |r| r.get(0),
    )?;
    Ok(n)
}

fn summary_conn(conn: &Connection, p: Pool) -> Result<PoolSummary> {
    let nav = nav_conn(conn, &p.pool_id)?;
    let last = nav.last();
    let initial = p.config.initial_capital.max(1e-9);
    let equity = last.map(|n| n.equity).unwrap_or(p.cash);
    let nav_v = equity / initial;
    let bench_nav = last.map(|n| n.bench_nav).unwrap_or(1.0);
    let today_pnl = last.map(|n| n.daily_pnl).unwrap_or(0.0);
    let prev_equity = equity - today_pnl;
    let today_pnl_pct = if prev_equity > 1e-9 {
        today_pnl / prev_equity
    } else {
        0.0
    };
    let n_positions: i64 = conn.query_row(
        "SELECT COUNT(*) FROM paper_positions WHERE pool_id = ? AND qty > 0",
        params![p.pool_id],
        |r| r.get(0),
    )?;
    Ok(PoolSummary {
        pool: p.clone(),
        total_equity: equity,
        nav: nav_v,
        total_return: nav_v - 1.0,
        today_pnl,
        today_pnl_pct,
        bench_nav,
        excess_return: nav_v - bench_nav,
        n_positions: n_positions.max(0) as usize,
        n_orders: count_conn(conn, "paper_orders", &p.pool_id)? as usize,
        n_trades: count_conn(conn, "paper_trades", &p.pool_id)? as usize,
        n_nav: nav.len(),
        latest_nav_date: last.map(|n| n.trade_date.clone()).unwrap_or_default(),
    })
}

// ---------- 每日自动任务（连接级） ----------

pub fn auto_state_conn(conn: &Connection) -> Result<AutoState> {
    let mut stmt = conn.prepare(
        "SELECT enabled, last_check_at, last_data_date, last_status, last_message, updated_at FROM paper_auto_state WHERE id = 1",
    )?;
    let mut rows = stmt.query([])?;
    match rows.next()? {
        Some(r) => Ok(AutoState {
            enabled: r.get(0)?,
            last_check_at: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            last_data_date: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            last_status: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            last_message: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            updated_at: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        }),
        None => Ok(AutoState::default()),
    }
}

pub fn save_auto_state_conn(conn: &Connection, s: &AutoState) -> Result<()> {
    conn.execute(
        "INSERT INTO paper_auto_state (id, enabled, last_check_at, last_data_date, last_status, last_message, updated_at) VALUES (1,?,?,?,?,?,?) ON CONFLICT (id) DO UPDATE SET enabled = excluded.enabled, last_check_at = excluded.last_check_at, last_data_date = excluded.last_data_date, last_status = excluded.last_status, last_message = excluded.last_message, updated_at = excluded.updated_at",
        params![
            s.enabled,
            s.last_check_at,
            s.last_data_date,
            s.last_status,
            s.last_message,
            s.updated_at
        ],
    )?;
    Ok(())
}

pub fn insert_auto_run_conn(conn: &Connection, r: &AutoRunRow) -> Result<()> {
    conn.execute(
        "INSERT INTO paper_auto_runs (run_id, trigger, data_date, started_at, finished_at, secs, pools_total, pools_run, pools_skipped, n_candidates, status, message, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            r.run_id,
            r.trigger,
            r.data_date,
            r.started_at,
            r.finished_at,
            r.secs,
            r.pools_total,
            r.pools_run,
            r.pools_skipped,
            r.n_candidates,
            r.status,
            r.message,
            r.created_at
        ],
    )?;
    Ok(())
}

pub fn auto_runs_conn(conn: &Connection, limit: usize) -> Result<Vec<AutoRunRow>> {
    let mut stmt = conn.prepare(
        "SELECT run_id, trigger, data_date, started_at, finished_at, secs, pools_total, pools_run, pools_skipped, n_candidates, status, message, created_at FROM paper_auto_runs ORDER BY created_at DESC, run_id DESC LIMIT ?",
    )?;
    let rows = stmt.query_map(params![limit as i64], |r| {
        Ok(AutoRunRow {
            run_id: r.get(0)?,
            trigger: r.get(1)?,
            data_date: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            started_at: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            finished_at: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            secs: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
            pools_total: r.get::<_, Option<i32>>(6)?.unwrap_or(0),
            pools_run: r.get::<_, Option<i32>>(7)?.unwrap_or(0),
            pools_skipped: r.get::<_, Option<i32>>(8)?.unwrap_or(0),
            n_candidates: r.get::<_, Option<i32>>(9)?.unwrap_or(0),
            status: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
            message: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
            created_at: r.get::<_, Option<String>>(12)?.unwrap_or_default(),
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 只追加：同一 (trade_date, strategy, symbol, pool_id) 已存在时忽略（不改写历史）。
pub fn insert_candidates_conn(conn: &Connection, rows: &[CandidateRow]) -> Result<usize> {
    if rows.is_empty() {
        return Ok(0);
    }
    in_tx(conn, |conn| {
        let mut n = 0usize;
        let mut stmt = conn.prepare(
            "INSERT OR IGNORE INTO paper_candidates (trade_date, strategy, symbol, rank, score, pool_id, created_at) VALUES (?,?,?,?,?,?,?)",
        )?;
        for r in rows {
            n += stmt.execute(params![
                r.trade_date,
                r.strategy,
                r.symbol,
                r.rank,
                r.score,
                r.pool_id,
                r.created_at
            ])?;
        }
        Ok(n)
    })
}

pub fn candidates_conn(
    conn: &Connection,
    trade_date: &str,
    strategy: Option<&str>,
) -> Result<Vec<CandidateRow>> {
    let mut out = Vec::new();
    let map_row = |r: &duckdb::Row| -> duckdb::Result<CandidateRow> {
        Ok(CandidateRow {
            trade_date: r.get(0)?,
            strategy: r.get(1)?,
            symbol: r.get(2)?,
            rank: r.get(3)?,
            score: r.get(4)?,
            pool_id: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            created_at: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        })
    };
    match strategy {
        Some(s) => {
            let mut stmt = conn.prepare(
                "SELECT trade_date, strategy, symbol, rank, score, pool_id, created_at FROM paper_candidates WHERE trade_date = ? AND strategy = ? ORDER BY strategy, pool_id, rank, symbol",
            )?;
            let rows = stmt.query_map(params![trade_date, s], map_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT trade_date, strategy, symbol, rank, score, pool_id, created_at FROM paper_candidates WHERE trade_date = ? ORDER BY strategy, pool_id, rank, symbol",
            )?;
            let rows = stmt.query_map(params![trade_date], map_row)?;
            for r in rows {
                out.push(r?);
            }
        }
    }
    Ok(out)
}
