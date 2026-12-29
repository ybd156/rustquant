//! 分片 DuckDB 本地列式缓存库（从原始 Parquet 派生，原始数据只读不写）。
//!
//! 设计：
//! - **分片**：每个分片是一个独立的 `.duckdb` 文件，单文件 ≤ 100 MiB（`MAX_SHARD_BYTES`）；
//!   大表按年份 / 月份 / 源文件切分，单个分片仍超限时再按行拆成 `__pNN` 多片。
//! - **元数据**：`meta.duckdb` 保存 schema 版本、源文件指纹、分片目录、符号表、证券主表。
//! - **可迁移**：整个缓存目录可整体拷贝；也可随时从原始 Parquet 增量重建。
//! - **增量**：按源文件 (size, mtime) 指纹只重导变化的分片。
//!
//! 默认目录：`<rustquant>/.cache/db`（可用环境变量 `RUSTQUANT_DB` 覆盖）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use duckdb::arrow::array::{Array, Float64Array, Int32Array};
use duckdb::arrow::record_batch::RecordBatch;
use duckdb::{AccessMode, Config, Connection};
use qcore::{Date, Limit};

use crate::Store;

/// 库结构版本；变化时整库重建。
pub const SCHEMA_VERSION: &str = "2";
/// 单个分片文件大小上限（100 MiB）。
pub const MAX_SHARD_BYTES: u64 = 100 * 1024 * 1024;
/// 回测 / 选股 / 桌面端自动同步所需的核心数据集（不含分钟线、新闻等大表）。
pub const CORE_DATASETS: &[&str] = &[
    "daily",
    "limits",
    "mv",
    "adj",
    "st",
    "master",
    "calendar",
    "index_daily",
];

const META_FILE: &str = "meta.duckdb";

/// 分钟线数据集体量大、按时间范围访问，使用按需读取的 ZSTD 压缩 Parquet 分片（而不是常驻 DuckDB 分片）。
fn is_parquet_minute_dataset(name: &str) -> bool {
    matches!(name, "stock_1m" | "index_1m")
}

const META_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS meta(k VARCHAR PRIMARY KEY, v VARCHAR);
CREATE TABLE IF NOT EXISTS source_files(rel VARCHAR PRIMARY KEY, size BIGINT, mtime BIGINT, dataset VARCHAR, part_key VARCHAR, shard VARCHAR);
CREATE TABLE IF NOT EXISTS shards(logical VARCHAR, part_name VARCHAR, dataset VARCHAR, part_key VARCHAR, row_count BIGINT, bytes BIGINT);
CREATE TABLE IF NOT EXISTS shard_sql_fp(logical VARCHAR PRIMARY KEY, fp VARCHAR);
CREATE TABLE IF NOT EXISTS symbols(sym INTEGER PRIMARY KEY, symbol VARCHAR);
CREATE TABLE IF NOT EXISTS master(symbol VARCHAR PRIMARY KEY, list_date INTEGER, delist_date INTEGER, name_latest VARCHAR, board VARCHAR);
"#;

/// 引入分片 SQL 指纹时的首次重建白名单：这些数据集的 `shard_sql` 在指纹机制之前已有实质修正，
/// 但旧库仅登记了源文件 (size, mtime) 指纹，不会自动重建它们的旧分片：
/// - `etf_daily`：`union_by_name` 兜底 + 从文件名注入 `code` 列；
/// - `cb_daily`：从文件名注入 `code` 列。
/// 其余数据集首次看到「无指纹」时只登记基线，不重建，避免整库重导（1699 个分片）。
const SQL_FP_BOOTSTRAP_REBUILD: &[&str] = &["cb_daily", "etf_daily"];

// ---------------------------------------------------------------------------
// 公共类型
// ---------------------------------------------------------------------------

/// 元数据库 + 分片文件所在目录。
pub struct Db {
    pub dir: PathBuf,
    meta: Connection,
}

/// 分片库状态（`rustquant data status`）。
#[derive(Clone, Debug)]
pub struct DbStatus {
    pub path: PathBuf,
    pub exists: bool,
    pub bytes: u64,
    pub shard_files: usize,
    pub max_shard_bytes: u64,
    pub schema_version: Option<String>,
    pub synced: bool,
    pub changed_files: usize,
    pub total_files: usize,
    pub raw_version: Option<String>,
    pub synced_at: Option<String>,
    pub rows: Vec<(String, i64)>,
}

/// 一次同步的结果。
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    pub total_files: usize,
    pub changed_files: usize,
    pub shards_rebuilt: usize,
    pub imported: Vec<String>,
    pub elapsed_ms: u128,
    pub db_bytes: u64,
    pub shard_files: usize,
    pub max_shard_bytes: u64,
}

/// 单个分片文件信息（`rustquant data shards`）。
#[derive(Clone, Debug)]
pub struct ShardInfo {
    pub logical: String,
    pub part: String,
    pub dataset: String,
    pub part_key: String,
    pub rows: i64,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct DbSymbol {
    pub sym: i32,
    pub symbol: String,
    pub list_date: Option<Date>,
    pub delist_date: Option<Date>,
}

#[derive(Clone, Debug, Default)]
pub struct DbDaily {
    pub sym: Vec<i32>,
    pub date: Vec<Date>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub amount: Vec<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct DbLimits {
    pub sym: Vec<i32>,
    pub date: Vec<Date>,
    pub up: Vec<f64>,
    pub down: Vec<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct DbMv {
    pub sym: Vec<i32>,
    pub date: Vec<Date>,
    pub mv: Vec<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct DbAdj {
    pub sym: Vec<i32>,
    pub date: Vec<Date>,
    pub factor: Vec<f64>,
}

/// 默认分片库目录：`<workspace>/.cache/db`。
pub fn default_db_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_DB") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    qcore::workspace_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("db")
}

/// 分片库是否已经建立（存在 meta.duckdb）。
pub fn exists(dir: &Path) -> bool {
    dir.join(META_FILE).is_file()
}

// ---------------------------------------------------------------------------
// 源文件清单
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ds {
    Daily,
    Limits,
    Mv,
    Adj,
    IndexDaily,
    Index1m,
    Stock1m,
    St,
    Master,
    Calendar,
    NameHistory,
    ShareCapital,
    Suspensions,
    ShareholderTrades,
    ShareUnlock,
    Chip,
    SwMember2014,
    SwMember2021,
    BseCodeMap,
    Gaps,
    CbDaily,
    /// 可转债日线估值面板（`ext_data/cb/cb_daily_panel.parquet`：转股价值/溢价率/纯债价值/双低/当前转股价）。
    CbValuation,
    EtfDaily,
    FinQuarterly,
    Moneyflow,
    Northbound,
    NorthboundHold,
    AttentionPop,
    AttentionHot,
    NewsFlash,
    NewsHeadlines,
    NewsAnnouncements,
    NewsCctv,
    /// 龙虎榜明细（东财 `RPT_DAILYBILLBOARD_DETAILSNEW`，按年分片，已剔除未来函数字段）。
    LhbDetail,
    /// 龙虎榜机构席位（`RPT_ORGANIZATION_TRADE_DETAILS`，按年分片）。
    LhbOrg,
    /// 龙虎榜营业部买卖席位（`RPT_BILLBOARD_DAILYDETAILSBUY/SELL`，按年分片，含 direction=buy/sell）。
    LhbSeat,
    /// 可转债条款快照（`ext_data/cb/cb_terms.parquet`：强赎/下修/回售/到期/剩余规模，asof_date=采集日）。
    CbTerms,
    /// 可转债下修历史（`ext_data/cb/cb_adjust_logs.parquet`，key=zcode+meeting_date）。
    CbAdjustLogs,
}

impl Ds {
    fn name(self) -> &'static str {
        match self {
            Ds::Daily => "daily",
            Ds::Limits => "limits",
            Ds::Mv => "mv",
            Ds::Adj => "adj",
            Ds::IndexDaily => "index_daily",
            Ds::Index1m => "index_1m",
            Ds::Stock1m => "stock_1m",
            Ds::St => "st",
            Ds::Master => "master",
            Ds::Calendar => "calendar",
            Ds::NameHistory => "name_history",
            Ds::ShareCapital => "share_capital",
            Ds::Suspensions => "suspensions",
            Ds::ShareholderTrades => "shareholder_trades",
            Ds::ShareUnlock => "share_unlock",
            Ds::Chip => "chip",
            Ds::SwMember2014 => "sw_member_2014",
            Ds::SwMember2021 => "sw_member_2021",
            Ds::BseCodeMap => "bse_code_map",
            Ds::Gaps => "gaps",
            Ds::CbDaily => "cb_daily",
            Ds::CbValuation => "cb_valuation",
            Ds::EtfDaily => "etf_daily",
            Ds::FinQuarterly => "fin_quarterly",
            Ds::Moneyflow => "moneyflow",
            Ds::Northbound => "northbound",
            Ds::NorthboundHold => "northbound_hold",
            Ds::AttentionPop => "attention_pop",
            Ds::AttentionHot => "attention_hot",
            Ds::NewsFlash => "news_flash",
            Ds::NewsHeadlines => "news_headlines",
            Ds::NewsAnnouncements => "news_announcements",
            Ds::NewsCctv => "news_cctv",
            Ds::LhbDetail => "lhb_detail",
            Ds::LhbOrg => "lhb_org",
            Ds::LhbSeat => "lhb_seat",
            Ds::CbTerms => "cb_terms",
            Ds::CbAdjustLogs => "cb_adjust_logs",
        }
    }

    fn needs_symbols(self) -> bool {
        matches!(self, Ds::Daily | Ds::Limits | Ds::Mv | Ds::Adj | Ds::St)
    }
}

#[derive(Clone, Debug)]
struct SrcFile {
    rel: String,
    ds: Ds,
    part_key: String,
    shard: String,
    path: PathBuf,
    size: i64,
    mtime: i64,
}

#[derive(Clone, Debug)]
struct PartInfo {
    stem: String,
    rows: i64,
    bytes: u64,
}

fn file_meta(path: &Path) -> Option<(i64, i64)> {
    let md = std::fs::metadata(path).ok()?;
    if !md.is_file() {
        return None;
    }
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some((md.len() as i64, mtime))
}

/// 列出目录下的 `*.parquet` 文件（文件名, 绝对路径），按文件名排序。
fn list_parquet(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".parquet") {
                out.push((name, e.path()));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn news_root(store: &Store) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RUSTQUANT_NEWS_ROOT") {
        let pb = PathBuf::from(p.trim());
        if !p.trim().is_empty() && pb.is_dir() {
            return Some(pb);
        }
    }
    let p = store.root.parent()?.join("A股财经新闻语料库");
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

fn collect_source_files(store: &Store) -> Vec<SrcFile> {
    let mut out: Vec<SrcFile> = Vec::new();
    let root = store.root.clone();
    {
        let mut push = |rel: String, ds: Ds, part_key: String, shard: String, path: PathBuf| {
            if let Some((size, mtime)) = file_meta(&path) {
                out.push(SrcFile {
                    rel,
                    ds,
                    part_key,
                    shard,
                    path,
                    size,
                    mtime,
                });
            }
        };

        // ---- quant_data_v2 ----
        for (name, path) in list_parquet(&root.join("stock/1d")) {
            if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                push(
                    format!("quant/stock/1d/{name}"),
                    Ds::Daily,
                    y.to_string(),
                    format!("daily__{y}"),
                    path,
                );
            }
        }
        for (name, path) in list_parquet(&root.join("reference/price_limits")) {
            if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                push(
                    format!("quant/reference/price_limits/{name}"),
                    Ds::Limits,
                    y.to_string(),
                    format!("limits__{y}"),
                    path,
                );
            }
        }
        for (name, path) in list_parquet(&root.join("reference/share_capital_daily")) {
            if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                push(
                    format!("quant/reference/share_capital_daily/{name}"),
                    Ds::Mv,
                    y.to_string(),
                    format!("mv__{y}"),
                    path,
                );
            }
        }
        for (name, path) in list_parquet(&root.join("stock/adj_factor")) {
            if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                push(
                    format!("quant/stock/adj_factor/{name}"),
                    Ds::Adj,
                    y.to_string(),
                    format!("adj__{y}"),
                    path,
                );
            }
        }
        for (name, path) in list_parquet(&root.join("index/1d")) {
            let code = name.trim_end_matches(".parquet").to_string();
            push(
                format!("quant/index/1d/{name}"),
                Ds::IndexDaily,
                code.clone(),
                "index_daily".to_string(),
                path,
            );
        }
        // index/1m/<code>/<year>.parquet
        let mut dirs: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(root.join("index/1m")) {
            for e in rd.flatten() {
                if e.path().is_dir() {
                    dirs.push((e.file_name().to_string_lossy().to_string(), e.path()));
                }
            }
        }
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (code, d) in dirs {
            for (name, path) in list_parquet(&d) {
                if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                    push(
                        format!("quant/index/1m/{code}/{name}"),
                        Ds::Index1m,
                        format!("{code}|{y}"),
                        format!("index_1m__{code}__{y}"),
                        path,
                    );
                }
            }
        }
        // stock/1m/<year>/<year>-<mm>.part-NN.parquet
        let mut dirs: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(root.join("stock/1m")) {
            for e in rd.flatten() {
                if e.path().is_dir() {
                    dirs.push((e.file_name().to_string_lossy().to_string(), e.path()));
                }
            }
        }
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (year, d) in dirs {
            for (name, path) in list_parquet(&d) {
                let stem = name.trim_end_matches(".parquet").to_string();
                let month = stem.split('.').next().unwrap_or("").to_string();
                push(
                    format!("quant/stock/1m/{year}/{name}"),
                    Ds::Stock1m,
                    month.clone(),
                    format!("stock_1m__{stem}"),
                    path,
                );
            }
        }
        // 单文件参考表
        for (rel, ds, shard) in [
            ("reference/st_history.parquet", Ds::St, "st"),
            ("reference/securities_master.parquet", Ds::Master, "master"),
            ("reference/trade_calendar.parquet", Ds::Calendar, "calendar"),
            ("reference/name_history.parquet", Ds::NameHistory, "name_history"),
            ("reference/share_capital.parquet", Ds::ShareCapital, "share_capital"),
            ("reference/suspensions.parquet", Ds::Suspensions, "suspensions"),
            (
                "reference/shareholder_trades.parquet",
                Ds::ShareholderTrades,
                "shareholder_trades",
            ),
            ("reference/sw_member_2014.parquet", Ds::SwMember2014, "sw_member_2014"),
            ("reference/sw_member_2021.parquet", Ds::SwMember2021, "sw_member_2021"),
            ("reference/bse_code_map.parquet", Ds::BseCodeMap, "bse_code_map"),
        ] {
            push(
                format!("quant/{rel}"),
                ds,
                String::new(),
                shard.to_string(),
                root.join(rel),
            );
        }
        // gaps：两个文件合并到一个分片
        for (name, path) in list_parquet(&root.join("reference")) {
            if name.starts_with("stock_1m_gaps") {
                push(
                    format!("quant/reference/{name}"),
                    Ds::Gaps,
                    String::new(),
                    "gaps".to_string(),
                    path,
                );
            }
        }
        for (name, path) in list_parquet(&root.join("reference/share_unlock_schedule")) {
            if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                push(
                    format!("quant/reference/share_unlock_schedule/{name}"),
                    Ds::ShareUnlock,
                    y.to_string(),
                    format!("share_unlock__{y}"),
                    path,
                );
            }
        }
        for (name, path) in list_parquet(&root.join("reference/chip_distribution_daily")) {
            if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                push(
                    format!("quant/reference/chip_distribution_daily/{name}"),
                    Ds::Chip,
                    y.to_string(),
                    format!("chip__{y}"),
                    path,
                );
            }
        }
        // ext_data
        for (name, path) in list_parquet(&root.join("ext_data/cb/1d")) {
            push(
                format!("quant/ext_data/cb/1d/{name}"),
                Ds::CbDaily,
                String::new(),
                "cb_daily".to_string(),
                path,
            );
        }
        push(
            "quant/ext_data/cb/cb_daily_panel.parquet".to_string(),
            Ds::CbValuation,
            String::new(),
            "cb_valuation".to_string(),
            root.join("ext_data/cb/cb_daily_panel.parquet"),
        );
        push(
            "quant/ext_data/cb/cb_terms.parquet".to_string(),
            Ds::CbTerms,
            String::new(),
            "cb_terms".to_string(),
            root.join("ext_data/cb/cb_terms.parquet"),
        );
        push(
            "quant/ext_data/cb/cb_adjust_logs.parquet".to_string(),
            Ds::CbAdjustLogs,
            String::new(),
            "cb_adjust_logs".to_string(),
            root.join("ext_data/cb/cb_adjust_logs.parquet"),
        );
        for (name, path) in list_parquet(&root.join("ext_data/lhb")) {
            if let Some((ds, y)) = parse_lhb_shard_name(&name) {
                push(
                    format!("quant/ext_data/lhb/{name}"),
                    ds,
                    y.to_string(),
                    format!("{}__{y}", ds.name()),
                    path,
                );
            }
        }
        for (name, path) in list_parquet(&root.join("ext_data/etf/1d")) {
            push(
                format!("quant/ext_data/etf/1d/{name}"),
                Ds::EtfDaily,
                String::new(),
                "etf_daily".to_string(),
                path,
            );
        }
        push(
            "quant/ext_data/fin/fin_quarterly.parquet".to_string(),
            Ds::FinQuarterly,
            String::new(),
            "fin_quarterly".to_string(),
            root.join("ext_data/fin/fin_quarterly.parquet"),
        );
        // ext_data：资金流历史（新浪，mf_daily_YYYY.parquet，按年一个逻辑分片）
        for (name, path) in list_parquet(&root.join("ext_data/moneyflow")) {
            if let Some(year) = name
                .strip_prefix("mf_daily_")
                .and_then(|s| s.strip_suffix(".parquet"))
            {
                push(
                    format!("quant/ext_data/moneyflow/{name}"),
                    Ds::Moneyflow,
                    year.to_string(),
                    format!("moneyflow_{year}"),
                    path,
                );
            }
        }
        // ext_data：北向成交历史（north_deal_YYYY）与季度持仓快照（north_hold_YYYYQq）
        for (name, path) in list_parquet(&root.join("ext_data/northbound")) {
            if let Some(year) = name
                .strip_prefix("north_deal_")
                .and_then(|s| s.strip_suffix(".parquet"))
            {
                push(
                    format!("quant/ext_data/northbound/{name}"),
                    Ds::Northbound,
                    year.to_string(),
                    format!("north_deal_{year}"),
                    path,
                );
            } else if let Some(q) = name
                .strip_prefix("north_hold_")
                .and_then(|s| s.strip_suffix(".parquet"))
            {
                push(
                    format!("quant/ext_data/northbound/{name}"),
                    Ds::NorthboundHold,
                    q.to_string(),
                    format!("north_hold_{q}"),
                    path,
                );
            }
        }
        // ext_data：关注度快照（em_pop_YYYYMMDD / ths_hot_YYYYMMDD，按年聚合为一个逻辑分片，逐日追加）
        for (name, path) in list_parquet(&root.join("ext_data/attention")) {
            if let Some(stamp) = name
                .strip_prefix("em_pop_")
                .and_then(|s| s.strip_suffix(".parquet"))
            {
                let year = stamp.get(..4).unwrap_or(stamp);
                push(
                    format!("quant/ext_data/attention/{name}"),
                    Ds::AttentionPop,
                    year.to_string(),
                    format!("attention_pop_{year}"),
                    path,
                );
            } else if let Some(stamp) = name
                .strip_prefix("ths_hot_")
                .and_then(|s| s.strip_suffix(".parquet"))
            {
                let year = stamp.get(..4).unwrap_or(stamp);
                push(
                    format!("quant/ext_data/attention/{name}"),
                    Ds::AttentionHot,
                    year.to_string(),
                    format!("attention_hot_{year}"),
                    path,
                );
            }
        }

        // ---- 新闻语料库 ----
        if let Some(nr) = news_root(store) {
            let mut dirs: Vec<(String, PathBuf)> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(nr.join("flash_news")) {
                for e in rd.flatten() {
                    if e.path().is_dir() {
                        dirs.push((e.file_name().to_string_lossy().to_string(), e.path()));
                    }
                }
            }
            dirs.sort_by(|a, b| a.0.cmp(&b.0));
            for (year, d) in dirs {
                for (name, path) in list_parquet(&d) {
                    let stem = name.trim_end_matches(".parquet").to_string();
                    push(
                        format!("news/flash_news/{year}/{name}"),
                        Ds::NewsFlash,
                        stem.clone(),
                        format!("news_flash__{stem}"),
                        path,
                    );
                }
            }
            for (sub, ds, prefix) in [
                ("headlines", Ds::NewsHeadlines, "news_headlines"),
                ("announcements", Ds::NewsAnnouncements, "news_announcements"),
                ("cctv_news", Ds::NewsCctv, "news_cctv"),
            ] {
                for (name, path) in list_parquet(&nr.join(sub)) {
                    if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
                        push(
                            format!("news/{sub}/{name}"),
                            ds,
                            y.to_string(),
                            format!("{prefix}__{y}"),
                            path,
                        );
                    }
                }
            }
        }
    }
    out
}

/// 识别 `ext_data/lhb/lhb_{detail,org,seat}_{yyyy}.parquet` 文件名 →（数据集, 年份）。
fn parse_lhb_shard_name(file_name: &str) -> Option<(Ds, i32)> {
    let stem = file_name.strip_suffix(".parquet")?;
    for (sub, ds) in [
        ("lhb_detail", Ds::LhbDetail),
        ("lhb_org", Ds::LhbOrg),
        ("lhb_seat", Ds::LhbSeat),
    ] {
        if let Some(rest) = stem.strip_prefix(sub).and_then(|r| r.strip_prefix('_')) {
            if rest.len() == 4 {
                if let Ok(y) = rest.parse::<i32>() {
                    return Some((ds, y));
                }
            }
        }
    }
    None
}

/// 只收集核心数据集（CORE_DATASETS）的源文件，跳过年份/分钟/新闻等大量无关目录，
/// 用于回测/选股启动时的核心同步与状态检查，避免每次全量扫描。
fn collect_core_source_files(store: &Store) -> Vec<SrcFile> {
    let mut out: Vec<SrcFile> = Vec::new();
    let root = store.root.clone();
    let mut push = |rel: String, ds: Ds, part_key: String, shard: String, path: PathBuf| {
        if let Some((size, mtime)) = file_meta(&path) {
            out.push(SrcFile {
                rel,
                ds,
                part_key,
                shard,
                path,
                size,
                mtime,
            });
        }
    };
    for (name, path) in list_parquet(&root.join("stock/1d")) {
        if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
            push(
                format!("quant/stock/1d/{name}"),
                Ds::Daily,
                y.to_string(),
                format!("daily__{y}"),
                path,
            );
        }
    }
    for (name, path) in list_parquet(&root.join("reference/price_limits")) {
        if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
            push(
                format!("quant/reference/price_limits/{name}"),
                Ds::Limits,
                y.to_string(),
                format!("limits__{y}"),
                path,
            );
        }
    }
    for (name, path) in list_parquet(&root.join("reference/share_capital_daily")) {
        if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
            push(
                format!("quant/reference/share_capital_daily/{name}"),
                Ds::Mv,
                y.to_string(),
                format!("mv__{y}"),
                path,
            );
        }
    }
    for (name, path) in list_parquet(&root.join("stock/adj_factor")) {
        if let Ok(y) = name.trim_end_matches(".parquet").parse::<i32>() {
            push(
                format!("quant/stock/adj_factor/{name}"),
                Ds::Adj,
                y.to_string(),
                format!("adj__{y}"),
                path,
            );
        }
    }
    for (name, path) in list_parquet(&root.join("index/1d")) {
        let code = name.trim_end_matches(".parquet").to_string();
        push(
            format!("quant/index/1d/{name}"),
            Ds::IndexDaily,
            code.clone(),
            "index_daily".to_string(),
            path,
        );
    }
    for (rel, ds, shard) in [
        ("reference/st_history.parquet", Ds::St, "st"),
        ("reference/securities_master.parquet", Ds::Master, "master"),
        ("reference/trade_calendar.parquet", Ds::Calendar, "calendar"),
    ] {
        push(
            format!("quant/{rel}"),
            ds,
            String::new(),
            shard.to_string(),
            root.join(rel),
        );
    }
    out
}

/// 核心源文件的轻量指纹（只列核心目录，不遍历整棵数据树）。
///
/// 这是「从原始文件重建」同步指纹的能力：`sync` 时算一次写进 `meta.core_sig`，
/// 之后读取方用 [`Db::sync_fingerprint`] 直接从 meta 读回即可（见 [`Db::is_fresh`]）。
pub(crate) fn core_source_sig(store: &Store) -> String {
    let mut files = collect_core_source_files(store);
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut h: u64 = 0xcbf29ce484222325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    };
    for f in &files {
        mix(f.rel.as_bytes());
        mix(b"|");
        mix(f.size.to_le_bytes().as_slice());
        mix(b"|");
        mix(f.mtime.to_le_bytes().as_slice());
        mix(b";");
    }
    format!("{:016x}:{}", h, files.len())
}

/// `shard_sql` 指纹是否要求重建该分片：
/// - 已登记指纹且不同 → 重建（协议/SQL 模板变更）；
/// - 旧库无指纹（`known = None`）→ 仅白名单数据集 `SQL_FP_BOOTSTRAP_REBUILD` 一次性重建，
///   其余只登记基线，不触发整库重导；
/// - `cur = None`（`Master` 等不生成分片 SQL）→ 不参与判定。
fn sql_fp_needs_rebuild(cur: Option<&str>, known: Option<&str>, ds_name: &str) -> bool {
    match (cur, known) {
        (Some(c), Some(k)) => c != k,
        (Some(_), None) => SQL_FP_BOOTSTRAP_REBUILD.contains(&ds_name),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// SQL 小工具
// ---------------------------------------------------------------------------

fn sql_str(s: &str) -> String {
    s.replace('\'', "''")
}

fn sql_path(p: &Path) -> String {
    sql_str(&p.to_string_lossy().replace('\\', "/"))
}

fn parquet_list(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        return format!("read_parquet('{}')", sql_path(&paths[0]));
    }
    let items: Vec<String> = paths.iter().map(|p| format!("'{}'", sql_path(p))).collect();
    format!("read_parquet([{}])", items.join(", "))
}

/// 同 [`parquet_list`]，但带 `union_by_name=true`：多文件列顺序/列集合有漂移时按列名合并
/// （缺的列补 NULL）。用于源文件来自不同批次、schema 未强制一致的直通数据集（如 `etf_daily`）。
fn parquet_list_union(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        return format!(
            "read_parquet('{}', union_by_name=true)",
            sql_path(&paths[0])
        );
    }
    let items: Vec<String> = paths.iter().map(|p| format!("'{}'", sql_path(p))).collect();
    format!("read_parquet([{}], union_by_name=true)", items.join(", "))
}

/// 源 parquet 是否包含某列（读文件元数据，不读数据；文件打不开/解析失败按「不含」处理）。
fn parquet_has_column(path: &Path, name: &str) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    match parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(file) {
        Ok(b) => b.schema().fields().iter().any(|f| f.name() == name),
        Err(_) => false,
    }
}

/// 同 [`parquet_list_union`]，额外带 `filename=true`：按标的拆文件的源（如 `ext_data/etf/1d/<代码>.parquet`）
/// 文件内没有 `code` 列，需要用文件名注入标的代码。
fn parquet_list_union_named(paths: &[PathBuf]) -> String {
    if paths.len() == 1 {
        return format!(
            "read_parquet('{}', union_by_name=true, filename=true)",
            sql_path(&paths[0])
        );
    }
    let items: Vec<String> = paths.iter().map(|p| format!("'{}'", sql_path(p))).collect();
    format!(
        "read_parquet([{}], union_by_name=true, filename=true)",
        items.join(", ")
    )
}

fn open_ro(path: &Path) -> Result<Connection> {
    open_with_retry(|| {
        let cfg = Config::default().access_mode(AccessMode::ReadOnly)?;
        Connection::open_with_flags(path, cfg)
            .with_context(|| format!("无法打开分片 {}", path.display()))
    })
}

/// 多进程锁竞争时的短退避重试间隔（毫秒）：最多重试 3 次，总等待 1.6s。
/// 只对锁竞争错误重试；文件不存在、格式错误等立即返回。
const LOCK_RETRY_DELAYS_MS: [u64; 3] = [300, 500, 800];

/// 判断 DuckDB 错误是否属于多进程文件锁竞争（可重试）。
pub fn is_lock_err_text(text: &str) -> bool {
    let s = text.to_lowercase();
    s.contains("lock")
        || s.contains("使用此文件")
        || s.contains("另一个程序")
        || s.contains("busy")
        || s.contains("conflict")
        || s.contains("sharing violation")
        || s.contains("拒绝访问")
}

/// 判断错误是否属于多进程锁竞争（可重试）。
pub fn is_lock_err(e: &anyhow::Error) -> bool {
    is_lock_err_text(&format!("{e:#}"))
}

fn open_with_retry<T>(f: impl FnMut() -> Result<T>) -> Result<T> {
    open_with_retry_delays(&LOCK_RETRY_DELAYS_MS, f)
}

/// 按给定退避表重试锁竞争错误：`delays` 的每一项对应一次重试前等待。
fn open_with_retry_delays<T>(delays: &[u64], mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut retries = 0usize;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if is_lock_err(&e) && retries < delays.len() => {
                let ms = delays[retries];
                retries += 1;
                eprintln!(
                    "[qdata] DuckDB 文件被其它进程占用，{}ms 后重试（{}/{}）: {e:#}",
                    ms, retries, delays.len()
                );
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            Err(e) => return Err(e),
        }
    }
}

/// 同 [`open_with_retry_delays`]，但重试过程静默（不向 stderr 打印），用于高频只读读取路径。
fn open_with_retry_delays_quiet<T>(delays: &[u64], mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut retries = 0usize;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if is_lock_err(&e) && retries < delays.len() => {
                let ms = delays[retries];
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            Err(e) => return Err(e),
        }
    }
}

/// 只读读取路径（`open_fresh_readonly`）遇短暂写锁占用时的退避表：总等待 1.6s。
const FRESH_READONLY_RETRY_DELAYS_MS: [u64; 4] = [150, 300, 450, 700];

/// 把数据库返回的日期文本规整为 `YYYY-MM-DD`（兼容 `YYYY-MM-DD...` 与 `YYYYMMDD`）。
fn norm_date_key(s: &str) -> Option<String> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() >= 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
    {
        return Some(s[..10].to_string());
    }
    if b.len() == 8 && b.iter().all(|c| c.is_ascii_digit()) {
        return Some(format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..8]));
    }
    None
}

fn count_rows(path: &Path) -> Result<i64> {
    let conn = open_ro(path)?;
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM data", [], |r| r.get(0))?;
    Ok(n)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn to_ymd(d: Date) -> i32 {
    let (y, m, dd) = qcore::civil_from_days(d);
    y * 10000 + m as i32 * 100 + dd as i32
}

fn from_ymd(v: i32) -> Date {
    let (y, m, d) = (v / 10000, (v / 100) % 100, v % 100);
    qcore::days_from_civil(y, m as u32, d as u32)
}

/// ST 区间的「至今」哨兵：999999 原样保留，其余按 YYYYMMDD 解析。
fn st_end(v: i32) -> Date {
    if v == 999999 {
        999999
    } else {
        from_ymd(v)
    }
}

fn col_i32(batch: &RecordBatch, name: &str) -> Result<Vec<i32>> {
    let col = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let arr = col
        .as_any()
        .downcast_ref::<Int32Array>()
        .ok_or_else(|| anyhow!("列 {name} 不是 Int32"))?;
    Ok((0..arr.len())
        .map(|i| if arr.is_null(i) { 0 } else { arr.value(i) })
        .collect())
}

fn extend_f64(batch: &RecordBatch, name: &str, out: &mut Vec<f64>) -> Result<()> {
    let col = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let arr = col
        .as_any()
        .downcast_ref::<Float64Array>()
        .ok_or_else(|| anyhow!("列 {name} 不是 Float64"))?;
    for i in 0..arr.len() {
        out.push(if arr.is_null(i) { f64::NAN } else { arr.value(i) });
    }
    Ok(())
}

fn col_f64(batch: &RecordBatch, name: &str) -> Result<Vec<f64>> {
    let mut v = Vec::new();
    extend_f64(batch, name, &mut v)?;
    Ok(v)
}

fn decode_daily(batch: &RecordBatch, out: &mut DbDaily) -> Result<()> {
    out.sym.extend_from_slice(&col_i32(batch, "sym")?);
    out.date.extend_from_slice(&col_i32(batch, "date")?);
    out.open.extend_from_slice(&col_f64(batch, "open")?);
    out.high.extend_from_slice(&col_f64(batch, "high")?);
    out.low.extend_from_slice(&col_f64(batch, "low")?);
    out.close.extend_from_slice(&col_f64(batch, "close")?);
    out.volume.extend_from_slice(&col_f64(batch, "volume")?);
    out.amount.extend_from_slice(&col_f64(batch, "amount")?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Db 实现
// ---------------------------------------------------------------------------

impl Db {
    /// 打开（必要时初始化）分片库目录。
    pub fn open(dir: &Path) -> Result<Db> {
        std::fs::create_dir_all(dir).with_context(|| format!("无法创建缓存目录 {}", dir.display()))?;
        let meta_path = dir.join(META_FILE);
        let conn = open_with_retry(|| {
            Connection::open(&meta_path)
                .with_context(|| format!("无法打开元数据库 {}", meta_path.display()))
        })?;
        conn.execute_batch("SET TimeZone='UTC';")?;
        let db = Db {
            dir: dir.to_path_buf(),
            meta: conn,
        };
        db.ensure_schema()?;
        db.ensure_master_columns()?;
        Ok(db)
    }

    /// 轻量迁移（不改 schema_version，避免整库重建）：`master` 表补 `name_latest`/`board` 两列，
    /// 供 `ext::read_stock_profile` 的 DB 优先路径读取（旧库这两列为 NULL，下次同步会重建 master 填充）。
    fn ensure_master_columns(&self) -> Result<()> {
        let cols: Vec<String> = {
            let mut stmt = self
                .meta
                .prepare("SELECT name FROM pragma_table_info('master')")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        if cols.is_empty() {
            return Ok(());
        }
        if !cols.iter().any(|c| c == "name_latest") {
            self.meta
                .execute_batch("ALTER TABLE master ADD COLUMN name_latest VARCHAR;")?;
        }
        if !cols.iter().any(|c| c == "board") {
            self.meta.execute_batch("ALTER TABLE master ADD COLUMN board VARCHAR;")?;
        }
        Ok(())
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join(META_FILE)
    }

    /// 只读打开已存在的分片库（不创建、不初始化、不持有写锁，支持多进程并发只读）。
    pub fn open_readonly(dir: &Path) -> Result<Db> {
        let meta_path = dir.join(META_FILE);
        if !meta_path.exists() {
            bail!("分片库尚未建立: {}", dir.display());
        }
        let conn = open_with_retry(|| {
            let cfg = Config::default().access_mode(AccessMode::ReadOnly)?;
            Connection::open_with_flags(&meta_path, cfg)
                .with_context(|| format!("无法只读打开元数据库 {}", meta_path.display()))
        })?;
        Ok(Db {
            dir: dir.to_path_buf(),
            meta: conn,
        })
    }

    /// 快速判断核心库是否需要同步：只比较库内记录的版本与 manifest 版本，不扫描源文件。
    pub fn needs_sync_fast(&self, store: &Store) -> bool {
        // DB 自足模式（无原始文件）：没有可同步的源文件，库内 meta 完整即视为最新。
        if store.is_db_only() {
            return !self.db_only_fresh(store);
        }
        if self.get_meta("schema_version").ok().flatten().as_deref() != Some(SCHEMA_VERSION) {
            return true;
        }
        // 旧版库没有 sync_state 状态文件（快照 key 依赖它）：补一次无变更同步把它落盘。
        if !self.dir.join("sync_state").exists() {
            return true;
        }
        let cur = match store.manifest_version() {
            Ok(v) => v,
            Err(_) => return true,
        };
        if self.get_meta("raw_version").ok().flatten().as_deref() != Some(cur.as_str()) {
            return true;
        }
        // 核心源文件指纹：只列核心目录，避免每次全量遍历；源文件变化但 manifest 未变也能发现
        let sig = core_source_sig(store);
        if self.get_meta("core_sig").ok().flatten().as_deref() != Some(sig.as_str()) {
            return true;
        }
        // 核心数据集的 shard_sql 模板指纹变化（分片 SQL 修正）也要触发一次同步重建
        self.core_sql_fp_changed(store)
    }

    /// DB 自足模式的新鲜度判定：完全不读取原始 Parquet，只信任库内 meta：
    /// - `schema_version == SCHEMA_VERSION`；
    /// - 完整同步标记：`complete == "1"`（仅全量 `sync` 成功后才写入），或 `complete` 键缺失
    ///   （t90 之前的旧库从未写过该键；新代码每次 `sync` 开始都会先写 `complete=0`，
    ///   因此缺键只可能来自旧库）。`complete == "0"` 或其他值一律不信任；
    /// - `raw_version` 非空且与 `Store::manifest_version()`（manifest.json → sync_state → 库内 meta）一致；
    /// - `synced_at` 非空；
    /// - `shard_sql_fp` 已登记且覆盖核心数据集的全部非 master 分片。
    fn db_only_fresh(&self, store: &Store) -> bool {
        if self.get_meta("schema_version").ok().flatten().as_deref() != Some(SCHEMA_VERSION) {
            return false;
        }
        match self.get_meta("complete").ok().flatten().as_deref() {
            // 全量 sync 成功后的显式完整标记。
            Some("1") => {}
            // 旧库兼容：t90 之前的库没有 complete 键；其余条件（schema_version、raw_version、
            // synced_at、shard_sql_fp 覆盖）仍全部满足才视为完整。
            None => {}
            // complete=0（同步中 / 仅部分数据集同步 / 同步失败）或其他值：不信任。
            Some(_) => return false,
        }
        let raw = match self.get_meta("raw_version").ok().flatten() {
            Some(v) if !v.trim().is_empty() => v,
            _ => return false,
        };
        match store.manifest_version() {
            Ok(cur) if cur == raw => {}
            _ => return false,
        }
        match self.get_meta("synced_at").ok().flatten() {
            Some(v) if !v.trim().is_empty() => {}
            _ => return false,
        }
        self.core_sql_fp_registered_complete()
    }

    /// DB 自足模式下检查 `shard_sql_fp` 已登记：至少一条记录，且核心数据集（除不生成分片 SQL 的
    /// `master`）中每个已存在的分片都有登记的 SQL 指纹。旧库缺表/缺行返回 false。
    fn core_sql_fp_registered_complete(&self) -> bool {
        let n: i64 = match self
            .meta
            .query_row("SELECT COUNT(*) FROM shard_sql_fp", [], |r| r.get(0))
        {
            Ok(n) => n,
            Err(_) => return false,
        };
        if n <= 0 {
            return false;
        }
        let core_list = CORE_DATASETS
            .iter()
            .map(|d| format!("'{}'", d))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT COUNT(*) FROM (SELECT DISTINCT logical FROM shards WHERE dataset IN ({core_list}) AND dataset <> 'master') s \
             WHERE NOT EXISTS (SELECT 1 FROM shard_sql_fp f WHERE f.logical = s.logical)"
        );
        match self.meta.query_row(&sql, [], |r| r.get::<_, i64>(0)) {
            Ok(missing) => missing == 0,
            Err(_) => false,
        }
    }

    /// 核心数据集的 `shard_sql` 模板指纹是否与已登记的不同。
    /// 旧库尚未建 `shard_sql_fp` 表时返回 true：触发一次同步登记基线（同步时对非白名单数据集不重建分片）。
    fn core_sql_fp_changed(&self, store: &Store) -> bool {
        let mut known_fp: HashMap<String, String> = HashMap::new();
        let Ok(mut stmt) = self.meta.prepare("SELECT logical, fp FROM shard_sql_fp") else {
            return true;
        };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        else {
            return true;
        };
        for r in rows.flatten() {
            known_fp.insert(r.0, r.1);
        }
        let mut groups: BTreeMap<String, Vec<SrcFile>> = BTreeMap::new();
        for f in collect_core_source_files(store) {
            groups.entry(f.shard.clone()).or_default().push(f);
        }
        for (shard, fs) in &groups {
            let ds = fs[0].ds;
            if ds == Ds::Master {
                continue;
            }
            let refs: Vec<&SrcFile> = fs.iter().collect();
            if let Some(cur) = self.shard_sql_fp(ds, &refs).ok().flatten() {
                if known_fp.get(shard).map(|s| s.as_str()) != Some(cur.as_str()) {
                    return true;
                }
            }
        }
        false
    }

    /// 取得只读连接：必要时短暂持有写锁同步核心数据集，同步完成后立即释放写锁，
    /// 最终返回只读连接供多进程并发载入。若其它进程正在同步则等待重试。
    pub fn open_core_readonly(
        store: &Store,
        dir: &Path,
        mut progress: impl FnMut(&str),
    ) -> Result<Db> {
        // 1) 优先只读打开（不持写锁，可多进程并发只读）。`open_readonly` 自带锁竞争短退避重试；
        //    若仍被其它进程占用，直接返回锁错误，让调用方快速回退（不在这里长时间空等）。
        let existing = match Db::open_readonly(dir) {
            Ok(db) => Some(db),
            Err(e) if is_lock_err(&e) => return Err(e),
            Err(_) => None, // 尚未建库
        };
        if let Some(db) = existing {
            if !db.needs_sync_fast(store) {
                return Ok(db);
            }
            drop(db); // 需要同步：先释放只读连接
        }
        // 2) 需要建库或同步：短暂持写锁（短退避重试），同步完成后立即释放，再只读打开。
        let db = open_with_retry(|| Db::open(dir))?;
        // DB 自足模式下原始目录只剩本次新到的暂存文件，按全量 sync 处理这些文件：
        // 这样成功后才会恢复 complete=1，避免核心同步把完整库永久标成「未完整同步」。
        let r = if store.is_db_only() {
            db.sync(store, |s| progress(s))
        } else {
            db.sync_datasets(store, CORE_DATASETS, |s| progress(s))
        };
        drop(db); // 释放写锁后再只读打开
        r?;
        open_with_retry(|| Db::open_readonly(dir))
    }

    fn ensure_schema(&self) -> Result<()> {
        let ver = self.get_meta("schema_version").unwrap_or(None);
        if ver.as_deref() != Some(SCHEMA_VERSION) {
            for t in ["meta", "source_files", "shards", "symbols", "master"] {
                self.meta.execute_batch(&format!("DROP TABLE IF EXISTS {t};"))?;
            }
            if let Ok(rd) = std::fs::read_dir(&self.dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name == META_FILE {
                        continue;
                    }
                    if name.ends_with(".duckdb")
                        || name.ends_with(".duckdb.wal")
                        || name.ends_with(".parquet")
                    {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
            self.meta.execute_batch(META_DDL)?;
            self.set_meta("schema_version", SCHEMA_VERSION)?;
        }
        Ok(())
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self.meta.prepare("SELECT v FROM meta WHERE k = ?")?;
        let mut rows = stmt.query([key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get::<_, String>(0)?))
        } else {
            Ok(None)
        }
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.meta
            .execute("INSERT OR REPLACE INTO meta(k, v) VALUES (?, ?)", duckdb::params![key, value])?;
        Ok(())
    }

    /// 单测用：直接执行任意 SQL 构造库内 fixture（仅 `cfg(test)` 编译）。
    #[cfg(test)]
    pub(crate) fn test_exec(&self, sql: &str) -> Result<()> {
        self.meta.execute_batch(sql).context("test_exec")?;
        Ok(())
    }

    /// 打开并同步：分片库缺失或与原始数据不一致时增量重建。
    pub fn open_synced(store: &Store, dir: &Path) -> Result<Db> {
        let db = Db::open(dir)?;
        db.sync(store, |_| {})?;
        Ok(db)
    }

    /// 增量同步：只重建源文件发生变化的分片。
    pub fn sync(&self, store: &Store, progress: impl FnMut(&str)) -> Result<SyncReport> {
        self.sync_impl(store, None, progress)
    }

    /// 只同步指定数据集（`Ds::name()`），用于测试或按需构建。
    pub fn sync_datasets(
        &self,
        store: &Store,
        datasets: &[&str],
        progress: impl FnMut(&str),
    ) -> Result<SyncReport> {
        self.sync_impl(store, Some(datasets), progress)
    }

    fn sync_impl(
        &self,
        store: &Store,
        filter: Option<&[&str]>,
        mut progress: impl FnMut(&str),
    ) -> Result<SyncReport> {
        let t0 = std::time::Instant::now();
        let db_only = store.is_db_only();
        // DB 自足模式下，若夸克/备用源又写回了新的原始 Parquet，则允许做增量入库：
        // 只重建「该分片登记的全部源文件都已在磁盘上」的分片；缺少兄弟文件的分片跳过，绝不删除旧分片。
        // 没有任何原始文件时在下方直接拒绝（不改动分片库与 complete 标记）。
        let allow = |ds: &str| filter.map(|f| f.contains(&ds)).unwrap_or(true);
        let files: Vec<SrcFile> = if filter == Some(CORE_DATASETS) {
            collect_core_source_files(store)
        } else {
            collect_source_files(store)
                .into_iter()
                .filter(|f| allow(f.ds.name()))
                .collect()
        };
        // 安全阀：原始源文件一个都找不到但库里已有分片时拒绝同步，避免把「原始文件缺失/被归档」
        // 误判成「源文件全部消失」而清空分片库。
        if files.is_empty() {
            let existing_shards: i64 = self
                .meta
                .query_row("SELECT COUNT(*) FROM shards", [], |r| r.get(0))
                .unwrap_or(0);
            if db_only {
                if existing_shards > 0 {
                    bail!(
                        "数据根处于 DB 自足模式（无原始 Parquet，{}），且未发现新到的原始文件，分片库保持不变",
                        store.root.display()
                    );
                }
            } else if existing_shards > 0 {
                bail!(
                    "未找到任何原始源文件（数据根 {} 可能已归档或原始文件缺失），拒绝清空现有分片库",
                    store.root.display()
                );
            }
        }
        // 同步开始先撤销完整标记：全量同步全部成功后才重新写入 complete=1；
        // 部分数据集同步（sync_datasets）或中途失败均保持非完整状态。
        self.set_meta("complete", "0")?;

        let mut groups: BTreeMap<String, Vec<&SrcFile>> = BTreeMap::new();
        for f in &files {
            groups.entry(f.shard.clone()).or_default().push(f);
        }

        // 已登记源文件指纹
        let mut known: HashMap<String, (i64, i64, String)> = HashMap::new();
        {
            let mut stmt = self
                .meta
                .prepare("SELECT rel, size, mtime, shard, dataset FROM source_files")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            for r in rows {
                let (rel, s, m, sh, ds) = r?;
                if allow(&ds) {
                    known.insert(rel, (s, m, sh));
                }
            }
        }
        // 分片 SQL 指纹（旧库补建表；schema 版本不变，避免整库重建）
        self.meta.execute_batch(
            "CREATE TABLE IF NOT EXISTS shard_sql_fp(logical VARCHAR PRIMARY KEY, fp VARCHAR);",
        )?;
        let mut known_fp: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = self.meta.prepare("SELECT logical, fp FROM shard_sql_fp")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows {
                let (logical, fp) = r?;
                known_fp.insert(logical, fp);
            }
        }
        // 已有分片（logical -> 物理 part_name 列表，供 DB-only 多文件分片按代码合并时读取旧数据）
        let mut existing: Vec<String> = Vec::new();
        let mut shard_parts: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut stmt = self
                .meta
                .prepare("SELECT logical, dataset, part_name FROM shards ORDER BY logical, part_name")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for r in rows {
                let (logical, ds, part) = r?;
                if allow(&ds) {
                    if !existing.iter().any(|x| x == &logical) {
                        existing.push(logical.clone());
                    }
                    shard_parts.entry(logical).or_default().push(part);
                }
            }
        }

        // 判定需要重建的分片
        let mut changed: Vec<String> = Vec::new();
        let mut cur_fps: HashMap<String, String> = HashMap::new();
        // DB-only 增量：index_daily / etf_daily / cb_daily 是一个逻辑分片对应多只标的文件，
        // 夸克只写回部分标的文件时，用旧分片里「未更新标的」的行 + 新文件的行合并重建。
        let mut partial_old_parts: HashMap<String, Vec<String>> = HashMap::new();
        for (shard, fs) in &groups {
            let ds = fs[0].ds;
            let refs: Vec<&SrcFile> = fs.iter().copied().collect();
            let cur_fp = self.shard_sql_fp(ds, &refs).ok().flatten();
            let sql_changed = sql_fp_needs_rebuild(
                cur_fp.as_deref(),
                known_fp.get(shard).map(|s| s.as_str()),
                ds.name(),
            );
            let any_changed = fs.iter().any(|f| match known.get(&f.rel) {
                Some((s, m, sh)) => *s != f.size || *m != f.mtime || sh != &f.shard,
                None => true,
            });
            let any_removed = known
                .iter()
                .any(|(rel, (_, _, sh))| sh == shard && !fs.iter().any(|f| &f.rel == rel));
            if db_only && any_removed {
                // 缺少兄弟源文件：若是按代码拆文件的多标的逻辑分片，则按代码合并旧数据；否则跳过该分片。
                let mergeable = matches!(ds, Ds::IndexDaily | Ds::EtfDaily | Ds::CbDaily);
                let old_parts = shard_parts.get(shard).cloned().unwrap_or_default();
                let old_ready = !old_parts.is_empty()
                    && old_parts
                        .iter()
                        .all(|p| self.dir.join(format!("{p}.duckdb")).is_file());
                if mergeable && old_ready && (any_changed || sql_changed) {
                    if let Some(fp) = cur_fp {
                        cur_fps.insert(shard.clone(), fp);
                    }
                    partial_old_parts.insert(shard.clone(), old_parts);
                    changed.push(shard.clone());
                }
                continue;
            }
            if let Some(fp) = cur_fp {
                cur_fps.insert(shard.clone(), fp);
            }
            if any_changed || any_removed || sql_changed {
                changed.push(shard.clone());
            }
        }
        // 旧库升级：master 表由旧版 3 列建出时 name_latest/board 为空，强制重建一次（不改 schema_version，不牵动其它分片）
        if groups.contains_key("master")
            && !changed.iter().any(|s| s == "master")
            && self.master_names_missing()
        {
            changed.push("master".to_string());
        }
        // DB-only 增量时原始目录本来就缺绝大多数文件：绝不能把未出现在磁盘上的旧分片当成「已消失」删除。
        let vanished: Vec<String> = if db_only {
            Vec::new()
        } else {
            existing
                .iter()
                .filter(|s| !groups.contains_key(*s))
                .cloned()
                .collect()
        };

        // 源文件变化数
        let changed_src = files
            .iter()
            .filter(|f| match known.get(&f.rel) {
                Some((s, m, sh)) => *s != f.size || *m != f.mtime || sh != &f.shard,
                None => true,
            })
            .count()
            + if db_only {
                0
            } else {
                known
                    .keys()
                    .filter(|rel| !files.iter().any(|f| &f.rel == *rel))
                    .count()
            };

        // 1) 先为新/变更的源文件补齐符号表（daily/limits/mv/adj/st 分片依赖它）
        for shard in &changed {
            let Some(fs) = groups.get(shard) else { continue };
            for f in fs {
                if f.ds.needs_symbols() {
                    self.ensure_symbols_from(&f.path)
                        .with_context(|| format!("登记符号失败 {}", f.rel))?;
                }
            }
        }

        // 2) 逐个分片重建
        let mut imported: Vec<String> = Vec::new();
        let mut rebuilt = 0usize;
        for shard in &changed {
            let Some(fs) = groups.get(shard) else { continue };
            let ds = fs[0].ds;
            progress(&format!("{shard}（{} 个源文件）", fs.len()));
            if ds == Ds::Master {
                self.rebuild_master(fs)?;
            } else {
                let old_parts = partial_old_parts.get(shard).map(|v| v.as_slice());
                let parts = self.build_shard(shard, ds, fs, old_parts)?;
                self.replace_catalog(shard, ds, &fs[0].part_key, &parts)?;
            }
            self.meta
                .execute("DELETE FROM source_files WHERE shard = ?", [shard.as_str()])?;
            for f in fs {
                self.meta.execute(
                    "INSERT INTO source_files(rel, size, mtime, dataset, part_key, shard) VALUES (?, ?, ?, ?, ?, ?)",
                    duckdb::params![
                        f.rel.as_str(),
                        f.size,
                        f.mtime,
                        ds.name(),
                        f.part_key.as_str(),
                        shard.as_str()
                    ],
                )?;
            }
            rebuilt += 1;
            imported.push(shard.clone());
        }

        // 3) 删除已消失的分片
        for shard in &vanished {
            self.drop_logical(shard)?;
            self.meta
                .execute("DELETE FROM source_files WHERE shard = ?", [shard.as_str()])?;
            imported.push(format!("-{shard}"));
        }

        if let Ok(v) = store.manifest_version() {
            self.set_meta("raw_version", &v)?;
        }
        // 4) 登记各分片当前 SQL 指纹（未重建的旧分片登记基线，供后续 shard_sql 变更自动重建），清理已消失分片
        for (shard, fp) in &cur_fps {
            if known_fp.get(shard) != Some(fp) {
                self.meta.execute(
                    "INSERT OR REPLACE INTO shard_sql_fp(logical, fp) VALUES (?, ?)",
                    duckdb::params![shard.as_str(), fp.as_str()],
                )?;
            }
        }
        for shard in &vanished {
            self.meta
                .execute("DELETE FROM shard_sql_fp WHERE logical = ?", [shard.as_str()])?;
        }
        let core_sig = core_source_sig(store);
        self.set_meta("core_sig", &core_sig)?;
        let synced_at = now_secs().to_string();
        self.set_meta("synced_at", &synced_at)?;
        // 完整同步标记：只有全量 sync（覆盖全部核心 + 扩展数据集）成功后才写。
        if filter.is_none() {
            self.set_meta("complete", "1")?;
        }
        let _ = self.meta.execute_batch("CHECKPOINT;");
        // 独立的轻量状态文件：供快照 key 在不打开 DuckDB 的情况下判断数据版本是否变化。
        let raw_ver = self
            .get_meta("raw_version")
            .ok()
            .flatten()
            .unwrap_or_default();
        let _ = std::fs::write(
            self.dir.join("sync_state"),
            format!("{raw_ver}|{core_sig}|{synced_at}"),
        );

        let (shard_files, db_bytes, max_shard) = self.dir_stats();
        Ok(SyncReport {
            total_files: files.len(),
            changed_files: changed_src,
            shards_rebuilt: rebuilt,
            imported,
            elapsed_ms: t0.elapsed().as_millis(),
            db_bytes,
            shard_files,
            max_shard_bytes: max_shard,
        })
    }

    /// 分片库状态（全部数据集）。
    pub fn status(&self, store: &Store) -> Result<DbStatus> {
        self.status_impl(store, None)
    }

    /// 只统计指定数据集的状态（如 `CORE_DATASETS`），用于桌面端显示核心数据是否最新。
    pub fn status_datasets(&self, store: &Store, datasets: &[&str]) -> Result<DbStatus> {
        self.status_impl(store, Some(datasets))
    }

    fn status_impl(&self, store: &Store, filter: Option<&[&str]>) -> Result<DbStatus> {
        let allow = |ds: &str| filter.map(|f| f.contains(&ds)).unwrap_or(true);
        let db_only = store.is_db_only();
        let files: Vec<SrcFile> = if db_only {
            Vec::new()
        } else if filter == Some(CORE_DATASETS) {
            collect_core_source_files(store)
        } else {
            collect_source_files(store)
                .into_iter()
                .filter(|f| allow(f.ds.name()))
                .collect()
        };
        let mut known: HashMap<String, (i64, i64)> = HashMap::new();
        {
            let mut stmt = self.meta.prepare("SELECT rel, size, mtime, dataset FROM source_files")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for r in rows {
                let (p, s, m, ds) = r?;
                if allow(&ds) {
                    known.insert(p, (s, m));
                }
            }
        }
        let (changed, total_files, synced) = if db_only {
            // DB 自足模式没有原始文件可扫描：以库内 meta / 分片登记判定是否最新。
            let total = known.len();
            (0usize, total, self.is_fresh(store))
        } else {
            let current: HashSet<&str> = files.iter().map(|f| f.rel.as_str()).collect();
            let removed = known.keys().filter(|p| !current.contains(p.as_str())).count();
            let changed = files
                .iter()
                .filter(|f| known.get(&f.rel) != Some(&(f.size, f.mtime)))
                .count()
                + removed;
            (changed, files.len(), changed == 0)
        };

        let (shard_files, bytes, max_shard) = self.dir_stats();

        let mut rows: Vec<(String, i64)> = Vec::new();
        {
            let mut stmt = self.meta.prepare(
                "SELECT dataset, COALESCE(SUM(row_count), 0) FROM shards GROUP BY dataset ORDER BY dataset",
            )?;
            let rs = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for r in rs {
                let (ds, n) = r?;
                if allow(&ds) {
                    rows.push((ds, n));
                }
            }
        }
        let n_symbols: i64 = self
            .meta
            .query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))
            .unwrap_or(0);
        let n_master: i64 = self
            .meta
            .query_row("SELECT COUNT(*) FROM master", [], |r| r.get(0))
            .unwrap_or(0);
        if allow("master") {
            rows.push(("symbols".to_string(), n_symbols));
            rows.push(("master".to_string(), n_master));
        }
        rows.sort();

        Ok(DbStatus {
            path: self.dir.clone(),
            exists: exists(&self.dir),
            bytes,
            shard_files,
            max_shard_bytes: max_shard,
            schema_version: self.get_meta("schema_version")?,
            synced,
            changed_files: changed,
            total_files,
            raw_version: self.get_meta("raw_version")?,
            synced_at: self.get_meta("synced_at")?,
            rows,
        })
    }

    /// 分片清单（按体积降序）。
    pub fn shard_list(&self) -> Result<Vec<ShardInfo>> {
        let mut stmt = self.meta.prepare(
            "SELECT logical, part_name, dataset, part_key, row_count, bytes FROM shards ORDER BY bytes DESC, part_name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ShardInfo {
                logical: r.get::<_, String>(0)?,
                part: r.get::<_, String>(1)?,
                dataset: r.get::<_, String>(2)?,
                part_key: r.get::<_, String>(3)?,
                rows: r.get::<_, i64>(4)?,
                bytes: r.get::<_, i64>(5)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    fn dir_stats(&self) -> (usize, u64, u64) {
        let mut n = 0usize;
        let mut bytes = 0u64;
        let mut max = 0u64;
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name == META_FILE || name.starts_with('.') {
                    continue;
                }
                if !name.ends_with(".duckdb") && !name.ends_with(".parquet") {
                    continue;
                }
                if let Ok(md) = e.metadata() {
                    let l = md.len();
                    n += 1;
                    bytes += l;
                    if l > max {
                        max = l;
                    }
                }
            }
        }
        (n, bytes, max)
    }

    fn ensure_symbols_from(&self, parquet: &Path) -> Result<()> {
        let sql = format!(
            "INSERT INTO symbols(sym, symbol) \
             SELECT COALESCE((SELECT MAX(sym) FROM symbols), 0) + ROW_NUMBER() OVER (ORDER BY symbol), symbol \
             FROM (SELECT DISTINCT symbol FROM read_parquet('{}') WHERE symbol IS NOT NULL AND symbol NOT IN (SELECT symbol FROM symbols))",
            sql_path(parquet)
        );
        self.meta.execute_batch(&sql)?;
        Ok(())
    }

    /// 旧库 master 表是否缺 `name_latest`/`board` 内容（需强制重建一次）。
    fn master_names_missing(&self) -> bool {
        let cols: Vec<String> = self
            .meta
            .prepare("SELECT name FROM pragma_table_info('master')")
            .and_then(|mut s| {
                let rows = s.query_map([], |r| r.get::<_, String>(0))?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default();
        if !cols.iter().any(|c| c == "name_latest") {
            return true;
        }
        self.meta
            .query_row("SELECT count(*) FROM master WHERE name_latest IS NOT NULL AND name_latest <> ''", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|n| n == 0)
            .unwrap_or(false)
    }

    /// 源 parquet 的列名（小写；`DESCRIBE` 只读表头）。
    fn parquet_columns(&self, list: &str) -> Vec<String> {
        let mut out = Vec::new();
        let sql = format!("SELECT column_name FROM (DESCRIBE SELECT * FROM {list})");
        if let Ok(mut stmt) = self.meta.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for r in rows.flatten() {
                    out.push(r.to_ascii_lowercase());
                }
            }
        }
        out
    }

    /// 重建 master 表（带列名 INSERT：`name_latest`/`board` 源 parquet 有则带上，供 `read_stock_profile` 的 DB 优先路径）。
    fn rebuild_master(&self, sources: &[&SrcFile]) -> Result<()> {
        let paths: Vec<PathBuf> = sources.iter().map(|f| f.path.clone()).collect();
        let list = parquet_list(&paths);
        self.meta.execute_batch("DELETE FROM master;")?;
        let cols = self.parquet_columns(&list);
        let has = |c: &str| cols.iter().any(|x| x == c);
        let name = if has("name_latest") { "name_latest" } else { "NULL" };
        let board = if has("board") { "board" } else { "NULL" };
        let ld = if has("list_date") {
            "CAST(strftime(list_date, '%Y%m%d') AS INTEGER)"
        } else {
            "NULL"
        };
        let dd = if has("delist_date") {
            "CAST(strftime(delist_date, '%Y%m%d') AS INTEGER)"
        } else {
            "NULL"
        };
        self.meta.execute_batch(&format!(
            "INSERT INTO master(symbol, list_date, delist_date, name_latest, board) \
             SELECT symbol, {ld}, {dd}, {name}, {board} FROM {list}"
        ))?;
        Ok(())
    }

    fn shard_sql(&self, ds: Ds, sources: &[&SrcFile]) -> Result<String> {
        let paths: Vec<PathBuf> = sources.iter().map(|f| f.path.clone()).collect();
        let list = parquet_list(&paths);
        let sql = match ds {
            Ds::Daily => format!(
                "CREATE TABLE data AS SELECT CAST(strftime(epoch_ms(d.ts), '%Y%m%d') AS INTEGER) AS date, \
                 s.sym, d.open, d.high, d.low, d.close, d.volume, d.amount \
                 FROM {list} d JOIN symbols s ON s.symbol = d.symbol ORDER BY 1, 2"
            ),
            Ds::Limits => format!(
                "CREATE TABLE data AS SELECT CAST(strftime(d.date, '%Y%m%d') AS INTEGER) AS date, \
                 s.sym, d.limit_up, d.limit_down \
                 FROM {list} d JOIN symbols s ON s.symbol = d.symbol \
                 WHERE d.limit_up IS NOT NULL OR d.limit_down IS NOT NULL ORDER BY 1, 2"
            ),
            Ds::Mv => {
                // 旧/合成源可能没有 turnover_rate_f 列：缺列时以 NULL 占位，保持分片可建、读取侧退化为 NaN。
                let has_turn = sources
                    .first()
                    .map(|f| parquet_has_column(&f.path, "turnover_rate_f"))
                    .unwrap_or(false);
                let turn = if has_turn {
                    "d.turnover_rate_f"
                } else {
                    "CAST(NULL AS DOUBLE)"
                };
                format!(
                    "CREATE TABLE data AS SELECT CAST(strftime(d.date, '%Y%m%d') AS INTEGER) AS date, \
                     s.sym, d.total_mv, {turn} AS turnover_rate_f \
                     FROM {list} d JOIN symbols s ON s.symbol = d.symbol \
                     WHERE d.total_mv IS NOT NULL AND NOT isnan(d.total_mv) AND NOT isinf(d.total_mv) ORDER BY 1, 2"
                )
            }
            Ds::Adj => format!(
                "CREATE TABLE data AS SELECT s.sym, CAST(strftime(d.date, '%Y%m%d') AS INTEGER) AS date, d.adj_factor AS factor \
                 FROM {list} d JOIN symbols s ON s.symbol = CASE \
                     WHEN d.symbol LIKE '%.SH' THEN replace(d.symbol, '.SH', '.XSHG') \
                     WHEN d.symbol LIKE '%.SZ' THEN replace(d.symbol, '.SZ', '.XSHE') \
                     WHEN d.symbol LIKE '%.BJ' THEN replace(d.symbol, '.BJ', '.XBSE') \
                     ELSE d.symbol END \
                 WHERE d.adj_factor IS NOT NULL AND d.adj_factor > 0 ORDER BY 2, 1"
            ),
            Ds::St => format!(
                "CREATE TABLE data AS SELECT s.sym, CAST(strftime(d.start_date, '%Y%m%d') AS INTEGER) AS start_date, \
                 COALESCE(CAST(strftime(d.end_date, '%Y%m%d') AS INTEGER), 999999) AS end_date \
                 FROM {list} d JOIN symbols s ON s.symbol = d.symbol \
                 WHERE d.start_date IS NOT NULL ORDER BY 1, 2"
            ),
            Ds::Calendar => format!(
                "CREATE TABLE data AS SELECT CAST(strftime(date, '%Y%m%d') AS INTEGER) AS date FROM {list} WHERE is_open ORDER BY 1"
            ),
            Ds::IndexDaily => {
                let mut parts: Vec<String> = Vec::new();
                for f in sources {
                    let code = f
                        .path
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    parts.push(format!(
                        "SELECT '{}' AS code, CAST(strftime(date, '%Y%m%d') AS INTEGER) AS date, close FROM read_parquet('{}') WHERE close IS NOT NULL",
                        sql_str(&code),
                        sql_path(&f.path)
                    ));
                }
                format!("CREATE TABLE data AS {} ORDER BY 2, 1", parts.join(" UNION ALL "))
            }
            Ds::Index1m
            | Ds::Stock1m
            | Ds::NameHistory
            | Ds::ShareCapital
            | Ds::Suspensions
            | Ds::ShareholderTrades
            | Ds::ShareUnlock
            | Ds::Chip
            | Ds::SwMember2014
            | Ds::SwMember2021
            | Ds::BseCodeMap
            | Ds::Gaps
            | Ds::CbValuation
            | Ds::FinQuarterly
            | Ds::Moneyflow
            | Ds::Northbound
            | Ds::NorthboundHold
            | Ds::AttentionPop
            | Ds::AttentionHot
            | Ds::NewsFlash
            | Ds::NewsHeadlines
            | Ds::NewsAnnouncements
            | Ds::NewsCctv
            | Ds::LhbDetail
            | Ds::LhbOrg
            | Ds::LhbSeat
            | Ds::CbTerms
            | Ds::CbAdjustLogs => format!("CREATE TABLE data AS SELECT * FROM {list}"),
            // ETF 日线：源文件按标的拆分（`<6位代码>.parquet`，文件本身无 code 列）→ 从 filename 注入 code；
            // 两批源文件列顺序/列名有漂移（旧批次 pct_chg,turnover；新批次 turn,pct_chg），按列名合并兜底，
            // 避免整库同步被一个文件阻断。
            Ds::EtfDaily => format!(
                "CREATE TABLE data AS SELECT regexp_extract(filename, '([0-9]{{6}})\\.parquet$', 1) AS code, * EXCLUDE (filename) \
                 FROM {} ORDER BY code, date",
                parquet_list_union_named(&paths)
            ),
            // 可转债日线：源文件按标的拆分（`ext_data/cb/1d/<6位代码>.parquet`，文件内只有行情列无 code）→
            // 与 etf_daily 同法从文件名注入 code，按列名合并兜底。
            Ds::CbDaily => format!(
                "CREATE TABLE data AS SELECT regexp_extract(filename, '([0-9]{{6}})\\.parquet$', 1) AS code, * EXCLUDE (filename) \
                 FROM {} ORDER BY code, date",
                parquet_list_union_named(&paths)
            ),
            Ds::Master => return Err(anyhow!("master 不生成分片文件")),
        };
        Ok(sql)
    }

    /// 分片 SQL 模板指纹：把源文件路径替换为占位符后做 FNV-1a 哈希，与数据目录位置无关；
    /// `shard_sql` 模板（列/过滤/合并方式）变化时指纹变化。`Master` 不生成分片 SQL，返回 `Ok(None)`。
    fn shard_sql_fp(&self, ds: Ds, sources: &[&SrcFile]) -> Result<Option<String>> {
        if ds == Ds::Master {
            return Ok(None);
        }
        let mut norm = self.shard_sql(ds, sources)?;
        for f in sources {
            norm = norm.replace(&sql_path(&f.path), "{F}");
        }
        let mut h: u64 = 0xcbf29ce484222325;
        for b in norm.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        Ok(Some(format!("{h:016x}")))
    }

    /// 构建一个逻辑分片（可能拆成多个 ≤100MiB 的文件）。
    ///
    /// 所有 ATTACH 都复用 `self.meta` 这一个连接：DuckDB 同一进程内不允许用不同配置
    /// 重复打开同一个库文件，因此不再另开连接去 ATTACH `meta.duckdb`。
    fn build_shard(
        &self,
        shard: &str,
        ds: Ds,
        sources: &[&SrcFile],
        old_parts: Option<&[String]>,
    ) -> Result<Vec<PartInfo>> {
        if is_parquet_minute_dataset(ds.name()) {
            return self.build_parquet_shard(shard, ds, sources);
        }
        let tmp = self.dir.join(format!(".tmp_{shard}.duckdb"));
        let _ = self.meta.execute_batch("DETACH build;");
        for i in 0..16 {
            let _ = self.meta.execute_batch(&format!("DETACH old{i};"));
        }
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(self.dir.join(format!(".tmp_{shard}.duckdb.wal")));
        let sql = self.shard_sql(ds, sources)?;
        let build_sql = sql.replacen("CREATE TABLE data AS", "CREATE TABLE build.data AS", 1);
        self.meta
            .execute_batch(&format!("ATTACH '{}' AS build;", sql_path(&tmp)))
            .with_context(|| format!("无法创建临时分片 {}", tmp.display()))?;
        if let Err(e) = self.meta.execute_batch(&build_sql) {
            let _ = self.meta.execute_batch("DETACH build;");
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("构建分片 {shard} 失败"));
        }
        if let Some(parts) = old_parts {
            // 旧分片（含拆分出的 __pNN 物理分片）里按 code 保留未被本次新文件覆盖的标的行。
            let mut attached = 0usize;
            let mut merge_err: Option<anyhow::Error> = None;
            for (i, part) in parts.iter().enumerate() {
                let old_path = self.dir.join(format!("{part}.duckdb"));
                let attach = format!(
                    "ATTACH '{}' AS old{i} (READ_ONLY);",
                    sql_path(&old_path)
                );
                if let Err(e) = self.meta.execute_batch(&attach) {
                    merge_err = Some(anyhow!("无法读取旧分片 {} 以做增量合并：{e}", old_path.display()));
                    break;
                }
                attached = i + 1;
            }
            if merge_err.is_none() {
                let old_union = (0..attached)
                    .map(|i| format!("SELECT * FROM old{i}.data"))
                    .collect::<Vec<_>>()
                    .join(" UNION ALL ");
                let merge_sql = format!(
                    "CREATE TABLE build.merged AS SELECT * FROM build.data                      UNION ALL SELECT * FROM ({old_union}) WHERE code NOT IN (SELECT DISTINCT code FROM build.data);                     DROP TABLE build.data;                     ALTER TABLE build.merged RENAME TO data;"
                );
                if let Err(e) = self.meta.execute_batch(&merge_sql) {
                    merge_err = Some(anyhow!("增量合并旧分片失败：{e}"));
                }
            }
            for i in 0..attached {
                let _ = self.meta.execute_batch(&format!("DETACH old{i};"));
            }
            if let Some(e) = merge_err {
                let _ = self.meta.execute_batch("DETACH build;");
                let _ = std::fs::remove_file(&tmp);
                return Err(e).with_context(|| format!("构建分片 {shard} 失败"));
            }
        }
        let _ = self.meta.execute_batch("CHECKPOINT build;");
        self.meta
            .execute_batch("DETACH build;")
            .with_context(|| format!("无法关闭临时分片 {shard}"))?;
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        if size <= MAX_SHARD_BYTES {
            let final_path = self.dir.join(format!("{shard}.duckdb"));
            std::fs::rename(&tmp, &final_path)
                .with_context(|| format!("无法落盘分片 {shard}"))?;
            let rows = count_rows(&final_path)?;
            Ok(vec![PartInfo {
                stem: shard.to_string(),
                rows,
                bytes: size,
            }])
        } else {
            let total_rows = count_rows(&tmp)?;
            let target = MAX_SHARD_BYTES * 85 / 100;
            let mut parts = ((size + target - 1) / target).max(2) as usize;
            let mut last_err: Option<anyhow::Error> = None;
            for _ in 0..8 {
                let res = self.split_shard(&tmp, shard, parts, total_rows)?;
                let max = res.iter().map(|p| p.bytes).max().unwrap_or(0);
                if max <= MAX_SHARD_BYTES {
                    let _ = std::fs::remove_file(&tmp);
                    return Ok(res);
                }
                for p in &res {
                    let _ = std::fs::remove_file(self.dir.join(format!("{}.duckdb", p.stem)));
                }
                parts *= 2;
                last_err = Some(anyhow!(
                    "{shard} 拆分后仍有分片 {max} 字节 > {MAX_SHARD_BYTES}"
                ));
            }
            let _ = std::fs::remove_file(&tmp);
            Err(last_err.unwrap_or_else(|| anyhow!("{shard} 无法拆分")))
        }
    }

    /// 构建分钟线 ZSTD 压缩 Parquet 分片（`stock_1m` / `index_1m`）。
    ///
    /// 直接从源 Parquet 流式写出 `{shard}.parquet`，不生成中间 DuckDB 文件；
    /// 超过 100MiB 时按行拆为 `{shard}__pNN.parquet`，与 DuckDB 分片拆分规则一致。
    fn build_parquet_shard(&self, shard: &str, ds: Ds, sources: &[&SrcFile]) -> Result<Vec<PartInfo>> {
        let tmp = self.dir.join(format!(".tmp_{shard}.parquet"));
        let _ = std::fs::remove_file(&tmp);
        let sql = self.shard_sql(ds, sources)?;
        let select = sql.strip_prefix("CREATE TABLE data AS ").unwrap_or(&sql);
        let copy_sql = format!(
            "COPY ({select}) TO '{}' (FORMAT PARQUET, COMPRESSION ZSTD);",
            sql_path(&tmp)
        );
        if let Err(e) = self.meta.execute_batch(&copy_sql) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("构建分钟线 Parquet 分片 {shard} 失败"));
        }
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        if size == 0 {
            let _ = std::fs::remove_file(&tmp);
            bail!("分钟线 Parquet 分片 {shard} 为空");
        }
        if size <= MAX_SHARD_BYTES {
            let final_path = self.dir.join(format!("{shard}.parquet"));
            std::fs::rename(&tmp, &final_path)
                .with_context(|| format!("无法落盘分钟线 Parquet 分片 {shard}"))?;
            let rows = self.count_parquet_rows(&final_path)?;
            return Ok(vec![PartInfo {
                stem: shard.to_string(),
                rows,
                bytes: size,
            }]);
        }
        let total_rows = self.count_parquet_rows(&tmp)?;
        let target = MAX_SHARD_BYTES * 85 / 100;
        let mut parts = ((size + target - 1) / target).max(2) as usize;
        let mut last_err: Option<anyhow::Error> = None;
        for _ in 0..8 {
            let rows_per = ((total_rows + parts as i64 - 1) / parts as i64).max(1);
            let mut res: Vec<PartInfo> = Vec::new();
            for i in 0..parts {
                let stem = format!("{shard}__p{i:02}");
                let path = self.dir.join(format!("{stem}.parquet"));
                let _ = std::fs::remove_file(&path);
                let off = i as i64 * rows_per;
                let part_sql = format!(
                    "COPY (SELECT * FROM read_parquet('{}') ORDER BY ALL LIMIT {rows_per} OFFSET {off}) \
                     TO '{}' (FORMAT PARQUET, COMPRESSION ZSTD);",
                    sql_path(&tmp),
                    sql_path(&path)
                );
                if let Err(e) = self.meta.execute_batch(&part_sql) {
                    let _ = std::fs::remove_file(&path);
                    for p in &res {
                        let _ = std::fs::remove_file(self.dir.join(format!("{}.parquet", p.stem)));
                    }
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e).with_context(|| format!("拆分分钟线 Parquet 分片 {shard} 第 {i} 片失败"));
                }
                let n = self.count_parquet_rows(&path).unwrap_or(0);
                let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if n == 0 {
                    let _ = std::fs::remove_file(&path);
                } else {
                    res.push(PartInfo { stem, rows: n, bytes });
                }
            }
            let max = res.iter().map(|p| p.bytes).max().unwrap_or(0);
            if max <= MAX_SHARD_BYTES {
                let _ = std::fs::remove_file(&tmp);
                return Ok(res);
            }
            for p in &res {
                let _ = std::fs::remove_file(self.dir.join(format!("{}.parquet", p.stem)));
            }
            parts *= 2;
            last_err = Some(anyhow!(
                "{shard} 拆分后仍有分片 {max} 字节 > {MAX_SHARD_BYTES}"
            ));
        }
        let _ = std::fs::remove_file(&tmp);
        Err(last_err.unwrap_or_else(|| anyhow!("{shard} 无法拆分")))
    }

    fn count_parquet_rows(&self, path: &Path) -> Result<i64> {
        let n: i64 = self.meta.query_row(
            &format!("SELECT COUNT(*) FROM read_parquet('{}')", sql_path(path)),
            [],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// 把超限分片按行拆成 `parts` 个 `__pNN` 文件（复用 `self.meta` 连接）。
    fn split_shard(
        &self,
        tmp: &Path,
        logical: &str,
        parts: usize,
        total_rows: i64,
    ) -> Result<Vec<PartInfo>> {
        let rows_per = ((total_rows + parts as i64 - 1) / parts as i64).max(1);
        let _ = self.meta.execute_batch("DETACH src;");
        self.meta
            .execute_batch(&format!("ATTACH '{}' AS src (READ_ONLY);", sql_path(tmp)))?;
        let mut out = Vec::new();
        let mut off = 0i64;
        for i in 0..parts {
            let stem = format!("{logical}__p{i:02}");
            let path = self.dir.join(format!("{stem}.duckdb"));
            let _ = self.meta.execute_batch("DETACH part;");
            let _ = std::fs::remove_file(&path);
            self.meta
                .execute_batch(&format!("ATTACH '{}' AS part;", sql_path(&path)))?;
            let res = self.meta.execute_batch(&format!(
                "CREATE TABLE part.data AS SELECT * FROM src.data ORDER BY ALL LIMIT {rows_per} OFFSET {off};"
            ));
            if let Err(e) = res {
                let _ = self.meta.execute_batch("DETACH part;");
                let _ = self.meta.execute_batch("DETACH src;");
                let _ = std::fs::remove_file(&path);
                return Err(e).with_context(|| format!("拆分分片 {logical} 第 {i} 片失败"));
            }
            let _ = self.meta.execute_batch("CHECKPOINT part;");
            let _ = self.meta.execute_batch("DETACH part;");
            let n = count_rows(&path).unwrap_or(0);
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if n == 0 {
                let _ = std::fs::remove_file(&path);
            } else {
                out.push(PartInfo {
                    stem,
                    rows: n,
                    bytes,
                });
            }
            off += rows_per;
        }
        let _ = self.meta.execute_batch("DETACH src;");
        Ok(out)
    }

    fn replace_catalog(&self, logical: &str, ds: Ds, part_key: &str, parts: &[PartInfo]) -> Result<()> {
        let mut old: Vec<String> = Vec::new();
        {
            let mut stmt = self.meta.prepare("SELECT part_name FROM shards WHERE logical = ?")?;
            let rows = stmt.query_map([logical], |r| r.get::<_, String>(0))?;
            for r in rows {
                old.push(r?);
            }
        }
        let new_stems: HashSet<&str> = parts.iter().map(|p| p.stem.as_str()).collect();
        for p in &old {
            if !new_stems.contains(p.as_str()) {
                self.remove_shard_files(p);
            }
        }
        if !new_stems.contains(logical) {
            self.remove_shard_files(logical);
        }
        self.meta
            .execute("DELETE FROM shards WHERE logical = ?", [logical])?;
        for p in parts {
            self.meta.execute(
                "INSERT INTO shards(logical, part_name, dataset, part_key, row_count, bytes) VALUES (?, ?, ?, ?, ?, ?)",
                duckdb::params![logical, p.stem.as_str(), ds.name(), part_key, p.rows, p.bytes as i64],
            )?;
        }
        Ok(())
    }

    fn drop_logical(&self, logical: &str) -> Result<()> {
        let mut old: Vec<String> = Vec::new();
        {
            let mut stmt = self.meta.prepare("SELECT part_name FROM shards WHERE logical = ?")?;
            let rows = stmt.query_map([logical], |r| r.get::<_, String>(0))?;
            for r in rows {
                old.push(r?);
            }
        }
        for p in &old {
            self.remove_shard_files(p);
        }
        self.remove_shard_files(logical);
        self.meta
            .execute("DELETE FROM shards WHERE logical = ?", [logical])?;
        Ok(())
    }

    /// 删除某个逻辑/物理分片名的两种物理格式（旧 DuckDB 与新分钟线 Parquet）。
    fn remove_shard_files(&self, stem: &str) {
        for ext in ["duckdb", "parquet"] {
            let _ = std::fs::remove_file(self.dir.join(format!("{stem}.{ext}")));
        }
    }

    /// 按数据集取分片（part_key, part_name 排序）。
    fn shard_parts(&self, dataset: &str) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self.meta.prepare(
            "SELECT logical, part_name, part_key FROM shards WHERE dataset = ? ORDER BY part_key, part_name",
        )?;
        let rows = stmt.query_map([dataset], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 按日期列聚合某数据集全部分片：返回 `(YYYY-MM-DD -> 行数, 成功读取分片数, 错误列表)`。
    /// 列名大小写不敏感；`require_non_null` 给定时只统计该列非空的行。
    /// 供扩展数据新鲜度（`qdata::ext::scan_ext_freshness`）在 DB 自足模式下读取，不触碰原始 Parquet。
    pub fn dataset_date_tally(
        &self,
        dataset: &str,
        date_col: &str,
        require_non_null: Option<&str>,
    ) -> Result<(BTreeMap<String, u64>, usize, Vec<String>)> {
        let mut out: BTreeMap<String, u64> = BTreeMap::new();
        let mut ok = 0usize;
        let mut errs: Vec<String> = Vec::new();
        for (_logical, part, _key) in self.shard_parts(dataset)? {
            let path = self.dir.join(format!("{part}.duckdb"));
            let conn = match open_ro(&path) {
                Ok(c) => c,
                Err(e) => {
                    errs.push(format!("{part}: {e:#}"));
                    continue;
                }
            };
            let cols: Vec<String> = {
                let mut stmt = match conn.prepare("SELECT name FROM pragma_table_info('data')") {
                    Ok(s) => s,
                    Err(e) => {
                        errs.push(format!("{part}: {e}"));
                        continue;
                    }
                };
                let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
                    Ok(r) => r,
                    Err(e) => {
                        errs.push(format!("{part}: {e}"));
                        continue;
                    }
                };
                rows.filter_map(|r| r.ok()).collect()
            };
            let find_col = |name: &str| -> Option<String> {
                cols.iter()
                    .find(|c| c.eq_ignore_ascii_case(name))
                    .cloned()
            };
            let Some(dcol) = find_col(date_col) else {
                errs.push(format!("{part}: 缺少日期列 {date_col}"));
                continue;
            };
            let rcol = match require_non_null {
                Some(rc) => match find_col(rc) {
                    Some(c) => Some(c),
                    None => {
                        errs.push(format!("{part}: 缺少过滤列 {rc}"));
                        continue;
                    }
                },
                None => None,
            };
            let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
            let mut sql = format!(
                "SELECT CAST({} AS VARCHAR) AS d, COUNT(*)::BIGINT FROM data WHERE {} IS NOT NULL",
                q(&dcol),
                q(&dcol)
            );
            if let Some(rc) = &rcol {
                sql.push_str(&format!(" AND {} IS NOT NULL", q(rc)));
            }
            sql.push_str(" GROUP BY 1");
            let mut stmt = match conn.prepare(&sql) {
                Ok(s) => s,
                Err(e) => {
                    errs.push(format!("{part}: {e}"));
                    continue;
                }
            };
            let rows = match stmt.query_map([], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
            }) {
                Ok(r) => r,
                Err(e) => {
                    errs.push(format!("{part}: {e}"));
                    continue;
                }
            };
            let mut part_ok = true;
            for r in rows {
                match r {
                    Ok((Some(d), n)) => {
                        if let Some(key) = norm_date_key(&d) {
                            *out.entry(key).or_insert(0) += n.max(0) as u64;
                        }
                    }
                    Ok((None, _)) => {}
                    Err(e) => {
                        errs.push(format!("{part}: {e}"));
                        part_ok = false;
                        break;
                    }
                }
            }
            if part_ok {
                ok += 1;
            }
        }
        Ok((out, ok, errs))
    }

    /// 某数据集全部分片登记的行数合计（`shards.row_count`）。
    pub fn dataset_rows(&self, dataset: &str) -> i64 {
        self.meta
            .query_row(
                "SELECT COALESCE(SUM(row_count), 0) FROM shards WHERE dataset = ?",
                [dataset],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
    }

    /// 某数据集在 `source_files` 中登记的源文件数（用于 ext 新鲜度的 `files` 字段）。
    pub fn dataset_source_files(&self, dataset: &str) -> usize {
        self.meta
            .query_row(
                "SELECT COUNT(*) FROM source_files WHERE dataset = ?",
                [dataset],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n.max(0) as usize)
            .unwrap_or(0)
    }

    /// 库内登记的全部源文件 (相对路径, 字节数)。DB 自足模式下原始 Parquet 已删除，
    /// 网盘增量同步可用它判断远端文件是否已入库，避免把全量核心文件重新下载一遍。
    pub fn source_file_sizes(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.meta.prepare("SELECT rel, size FROM source_files")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 某数据集的分片数。
    pub fn dataset_shards(&self, dataset: &str) -> usize {
        self.meta
            .query_row(
                "SELECT COUNT(DISTINCT logical) FROM shards WHERE dataset = ?",
                [dataset],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n.max(0) as usize)
            .unwrap_or(0)
    }

    // -----------------------------------------------------------------------
    // 查询接口
    // -----------------------------------------------------------------------

    pub fn symbols_with_master(&self) -> Result<Vec<DbSymbol>> {
        let mut stmt = self.meta.prepare(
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
        let (y0, _, _) = qcore::civil_from_days(start);
        let (y1, _, _) = qcore::civil_from_days(end);
        let mut out = DbDaily::default();
        for (_logical, part, key) in self.shard_parts("daily")? {
            let Some(y) = key.parse::<i32>().ok() else { continue };
            if y < y0 || y > y1 {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT sym, date, open, high, low, close, volume, amount FROM data WHERE date BETWEEN ? AND ? ORDER BY date, sym",
            )?;
            let stream = stmt.stream_arrow(duckdb::params![to_ymd(start), to_ymd(end)])?;
            for b in stream {
                let b = b?;
                decode_daily(&b, &mut out)?;
            }
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    pub fn limits_range(&self, start: Date, end: Date) -> Result<DbLimits> {
        let (y0, _, _) = qcore::civil_from_days(start);
        let (y1, _, _) = qcore::civil_from_days(end);
        let mut out = DbLimits::default();
        for (_logical, part, key) in self.shard_parts("limits")? {
            let Some(y) = key.parse::<i32>().ok() else { continue };
            if y < y0 || y > y1 {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT sym, date, limit_up, limit_down FROM data WHERE date BETWEEN ? AND ? ORDER BY date, sym",
            )?;
            let stream = stmt.stream_arrow(duckdb::params![to_ymd(start), to_ymd(end)])?;
            for b in stream {
                let b = b?;
                out.sym.extend_from_slice(&col_i32(&b, "sym")?);
                out.date.extend_from_slice(&col_i32(&b, "date")?);
                out.up.extend_from_slice(&col_f64(&b, "limit_up")?);
                out.down.extend_from_slice(&col_f64(&b, "limit_down")?);
            }
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    pub fn mv_range(&self, start: Date, end: Date) -> Result<DbMv> {
        let (y0, _, _) = qcore::civil_from_days(start);
        let (y1, _, _) = qcore::civil_from_days(end);
        let mut out = DbMv::default();
        for (_logical, part, key) in self.shard_parts("mv")? {
            let Some(y) = key.parse::<i32>().ok() else { continue };
            if y < y0 || y > y1 {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn
                .prepare("SELECT sym, date, total_mv FROM data WHERE date BETWEEN ? AND ? ORDER BY date, sym")?;
            let stream = stmt.stream_arrow(duckdb::params![to_ymd(start), to_ymd(end)])?;
            for b in stream {
                let b = b?;
                out.sym.extend_from_slice(&col_i32(&b, "sym")?);
                out.date.extend_from_slice(&col_i32(&b, "date")?);
                out.mv.extend_from_slice(&col_f64(&b, "total_mv")?);
            }
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    /// 全部 ST 区间：`(sym, start, end)`，`end == 999999` 表示至今。
    pub fn st_all(&self) -> Result<Vec<(i32, Date, Date)>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("st")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare("SELECT sym, start_date, end_date FROM data ORDER BY sym, start_date")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, i32>(2)?,
                ))
            })?;
            for r in rows {
                let (sym, s, e) = r?;
                out.push((sym, from_ymd(s), st_end(e)));
            }
        }
        Ok(out)
    }

    /// 截至 `end` 的复权因子事件：`(sym, date, factor)` 按日期升序。
    pub fn adj_upto(&self, end: Date) -> Result<DbAdj> {
        let (y1, _, _) = qcore::civil_from_days(end);
        let mut out = DbAdj::default();
        for (_logical, part, key) in self.shard_parts("adj")? {
            let y = key.parse::<i32>().unwrap_or(i32::MAX);
            if y > y1 {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare("SELECT sym, date, factor FROM data WHERE date <= ? ORDER BY date, sym")?;
            let stream = stmt.stream_arrow(duckdb::params![to_ymd(end)])?;
            for b in stream {
                let b = b?;
                out.sym.extend_from_slice(&col_i32(&b, "sym")?);
                out.date.extend_from_slice(&col_i32(&b, "date")?);
                extend_f64(&b, "factor", &mut out.factor)?;
            }
        }
        for d in &mut out.date {
            *d = from_ymd(*d);
        }
        Ok(out)
    }

    /// 全部复权因子事件（不按回测 `end` 截断）：`(sym, date, factor)` 按日期升序。
    ///
    /// 前复权锚点取「数据最新因子」，因此必须载入完整事件表；若按 `end` 截断，
    /// 窗口末日一变锚点就跟着变，同一根 bar 的复权价尺度会随回测区间漂移
    /// （分段续跑与一次跑完结果不一致、断点处假跳）。
    pub fn adj_all(&self) -> Result<DbAdj> {
        // 2200-01-01 之后的日期不会出现在数据里；走同一套查询，避免再写一份 SQL。
        self.adj_upto(qcore::days_from_civil(2200, 1, 1))
    }

    pub fn index_range(&self, code: &str, start: Date, end: Date) -> Result<Vec<(Date, f64)>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("index_daily")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT date, close FROM data WHERE code = ? AND date BETWEEN ? AND ? ORDER BY date",
            )?;
            let stream = stmt.stream_arrow(duckdb::params![code, to_ymd(start), to_ymd(end)])?;
            for b in stream {
                let b = b?;
                let date = col_i32(&b, "date")?;
                let close = col_f64(&b, "close")?;
                for i in 0..date.len() {
                    out.push((from_ymd(date[i]), close[i]));
                }
            }
        }
        out.sort_by_key(|x| x.0);
        Ok(out)
    }

    pub fn index_upto(&self, code: &str, end: Date) -> Result<Vec<(Date, f64)>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("index_daily")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare("SELECT date, close FROM data WHERE code = ? AND date <= ? ORDER BY date")?;
            let stream = stmt.stream_arrow(duckdb::params![code, to_ymd(end)])?;
            for b in stream {
                let b = b?;
                let date = col_i32(&b, "date")?;
                let close = col_f64(&b, "close")?;
                for i in 0..date.len() {
                    out.push((from_ymd(date[i]), close[i]));
                }
            }
        }
        out.sort_by_key(|x| x.0);
        Ok(out)
    }

    pub fn index_codes(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("index_daily")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare("SELECT DISTINCT code FROM data ORDER BY code")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                out.push(r?);
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // DB 优先读取（qdata `Store::read_*` / `ext` / `qengine::intraday` 的快速路径）
    // -----------------------------------------------------------------------

    /// 当前库记录的数据版本指纹：`raw_version|core_sig|synced_at`（与 `sync_state` 文件同格式）。
    /// 库未建立或缺字段时返回 `None`。
    pub fn sync_fingerprint(&self) -> Option<String> {
        let raw = self.get_meta("raw_version").ok().flatten()?;
        let sig = self.get_meta("core_sig").ok().flatten()?;
        let at = self.get_meta("synced_at").ok().flatten().unwrap_or_default();
        Some(format!("{raw}|{sig}|{at}"))
    }

    /// 读取库目录下的轻量状态文件 `sync_state`（不打开 DuckDB；库未建立/文件为空时返回 `None`）。
    pub fn read_sync_state(dir: &Path) -> Option<String> {
        std::fs::read_to_string(dir.join("sync_state"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// 只读读取分片库 `meta` 表中的单个键（库不存在/被写锁占用/表不存在时返回 `None`）。
    /// 只尝试一次、不做锁重试，适合 `Store::manifest_version` 这类轻量回退。
    pub fn read_meta(dir: &Path, key: &str) -> Option<String> {
        let meta_path = dir.join(META_FILE);
        if !meta_path.is_file() {
            return None;
        }
        let cfg = Config::default().access_mode(AccessMode::ReadOnly).ok()?;
        let conn = Connection::open_with_flags(&meta_path, cfg).ok()?;
        let mut stmt = conn.prepare("SELECT v FROM meta WHERE k = ?").ok()?;
        let mut rows = stmt.query([key]).ok()?;
        match rows.next().ok()? {
            Some(row) => row.get::<_, String>(0).ok(),
            None => None,
        }
    }

    /// 只读读取库内记录的原始数据版本（`meta.raw_version`，非空才返回）。
    /// 供 `Store::manifest_version` 在 `manifest.json` 与 `sync_state` 都缺失时回退。
    pub fn read_raw_version(dir: &Path) -> Option<String> {
        Self::read_meta(dir, "raw_version").filter(|s| !s.trim().is_empty())
    }

    /// 只读打开分片库，并确认它与当前原始数据一致（schema 版本、manifest 版本、核心源指纹、
    /// 分片 SQL 指纹全部吻合）。不一致 / 库不存在 / 被写锁占用时返回 `None`，调用方回退原始 Parquet。
    ///
    /// 分片库短暂写锁占用（其它进程正在同步）时做有限退避重试（总等待 1.6s），
    /// 正常无锁路径第一次尝试即成功、不引入额外等待；仍失败时返回 `None`（不 panic）。
    pub fn open_fresh_readonly(dir: &Path, store: &Store) -> Option<Db> {
        let meta_path = dir.join(META_FILE);
        if !meta_path.is_file() {
            return None;
        }
        let conn = open_with_retry_delays_quiet(&FRESH_READONLY_RETRY_DELAYS_MS, || {
            let cfg = Config::default().access_mode(AccessMode::ReadOnly)?;
            Connection::open_with_flags(&meta_path, cfg)
                .with_context(|| format!("无法只读打开元数据库 {}", meta_path.display()))
        })
        .ok()?;
        let db = Db {
            dir: dir.to_path_buf(),
            meta: conn,
        };
        if db.is_fresh(store) {
            Some(db)
        } else {
            None
        }
    }

    /// 库是否与当前原始数据一致（与 `needs_sync_fast` 同口径，只读）。
    pub fn is_fresh(&self, store: &Store) -> bool {
        // DB 自足模式：原始文件缺失，不读取任何原始 Parquet，只信任库内 meta + 完整同步标记。
        if store.is_db_only() {
            return self.db_only_fresh(store);
        }
        if self.get_meta("schema_version").ok().flatten().as_deref() != Some(SCHEMA_VERSION) {
            return false;
        }
        let Ok(cur) = store.manifest_version() else {
            return false;
        };
        if self.get_meta("raw_version").ok().flatten().as_deref() != Some(cur.as_str()) {
            return false;
        }
        if self.get_meta("core_sig").ok().flatten().as_deref() != Some(core_source_sig(store).as_str()) {
            return false;
        }
        !self.core_sql_fp_changed(store)
    }

    /// 数据集是否已有分片。
    pub fn has_dataset(&self, dataset: &str) -> bool {
        self.meta
            .query_row(
                "SELECT COUNT(*) FROM shards WHERE dataset = ?",
                [dataset],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    /// 某数据集分片 part_key 中可解析为年份的列表（升序去重；适用于 daily / mv / chip 等按年分片的数据集）。
    pub fn shard_years(&self, dataset: &str) -> Vec<i32> {
        let mut out = Vec::new();
        let Ok(mut stmt) = self
            .meta
            .prepare("SELECT DISTINCT part_key FROM shards WHERE dataset = ?")
        else {
            return out;
        };
        let Ok(rows) = stmt.query_map([dataset], |r| r.get::<_, String>(0)) else {
            return out;
        };
        for r in rows.flatten() {
            if let Ok(y) = r.parse::<i32>() {
                out.push(y);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// `sym -> symbol` 映射（symbols 表含 `.XSHG/.XSHE/.XBSE` 与 `.SH/.SZ/.BJ` 两套风格）。
    pub fn symbol_map(&self) -> Result<HashMap<i32, String>> {
        let mut stmt = self.meta.prepare("SELECT sym, symbol FROM symbols")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = HashMap::new();
        for r in rows {
            let (k, v) = r?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// 单个代码对应的 `sym`（找不到返回 `None`）。
    pub fn symbol_id(&self, symbol: &str) -> Result<Option<i32>> {
        let mut stmt = self.meta.prepare("SELECT sym FROM symbols WHERE symbol = ?")?;
        let mut rows = stmt.query([symbol])?;
        match rows.next()? {
            Some(r) => Ok(Some(r.get(0)?)),
            None => Ok(None),
        }
    }

    /// 交易日历（`calendar` 分片已只含开市日）。
    pub fn read_calendar(&self) -> Result<Vec<Date>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("calendar")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare("SELECT date FROM data ORDER BY date")?;
            let rows = stmt.query_map([], |r| r.get::<_, i32>(0))?;
            for r in rows {
                out.push(from_ymd(r?));
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// 某年日线（`daily__{year}` 分片，列式；`sym` 为整数符号 id，其余口径同
    /// `Store::read_daily_columns_year`）。
    pub fn read_daily_year(&self, year: i32) -> Result<DbDaily> {
        let start = from_ymd(year * 10000 + 101);
        let end = from_ymd(year * 10000 + 1231);
        self.daily_range(start, end)
    }

    /// 指数日线全量（`index_daily` 分片）：`(date, close)` 按日期升序。
    pub fn read_index_daily(&self, code: &str) -> Result<Vec<(Date, f64)>> {
        self.index_range(code, 0, qcore::days_from_civil(2200, 1, 1))
    }

    /// 某年涨跌停价（`limits__{year}` 分片）：`(symbol, date, Limit)`。
    pub fn read_price_limits_year(&self, year: i32) -> Result<Vec<(String, Date, Limit)>> {
        let start = from_ymd(year * 10000 + 101);
        let end = from_ymd(year * 10000 + 1231);
        let lim = self.limits_range(start, end)?;
        let map = self.symbol_map()?;
        let mut out = Vec::with_capacity(lim.sym.len());
        for i in 0..lim.sym.len() {
            let Some(sym) = map.get(&lim.sym[i]) else { continue };
            out.push((sym.clone(), lim.date[i], to_limit(lim.up[i], lim.down[i])));
        }
        Ok(out)
    }

    /// 某年总市值（`mv__{year}` 分片；仅保留 total_mv 有限的行，与 parquet 读法一致）。
    pub fn read_total_mv_year(&self, year: i32) -> Result<Vec<(String, Date, f64)>> {
        let start = from_ymd(year * 10000 + 101);
        let end = from_ymd(year * 10000 + 1231);
        let mv = self.mv_range(start, end)?;
        let map = self.symbol_map()?;
        let mut out = Vec::new();
        for i in 0..mv.sym.len() {
            if !mv.mv[i].is_finite() {
                continue;
            }
            let Some(sym) = map.get(&mv.sym[i]) else { continue };
            out.push((sym.clone(), mv.date[i], mv.mv[i]));
        }
        Ok(out)
    }

    /// 全部 ST 区间 `(symbol, start, end)`，`end == 999999` 表示至今。
    pub fn read_st_history(&self) -> Result<Vec<(String, Date, Date)>> {
        let map = self.symbol_map()?;
        let mut out = Vec::new();
        for (sym, s, e) in self.st_all()? {
            if let Some(name) = map.get(&sym) {
                out.push((name.clone(), s, e));
            }
        }
        Ok(out)
    }

    /// 证券主表（含 `name_latest`/`board`；旧库未重建时这两列为空串）。
    pub fn read_master_rows(&self) -> Result<Vec<MasterRow>> {
        let mut stmt = self.meta.prepare(
            "SELECT symbol, list_date, delist_date, COALESCE(name_latest, ''), COALESCE(board, '') \
             FROM master ORDER BY symbol",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(MasterRow {
                symbol: r.get::<_, String>(0)?,
                list_date: r.get::<_, Option<i32>>(1)?.map(from_ymd),
                delist_date: r.get::<_, Option<i32>>(2)?.map(from_ymd),
                name_latest: r.get::<_, String>(3)?,
                board: r.get::<_, String>(4)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 某年复权因子 `(symbol, date, factor)`（`adj__{year}` 分片；symbol 已是 `.XSHG/.XSHE/.XBSE` 风格）。
    pub fn read_adj_factors_year(&self, year: i32) -> Result<Vec<(String, Date, f64)>> {
        let map = self.symbol_map()?;
        let mut out = Vec::new();
        for (_logical, part, key) in self.shard_parts("adj")? {
            if key.parse::<i32>().ok() != Some(year) {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare("SELECT sym, date, factor FROM data ORDER BY date, sym")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
                ))
            })?;
            for r in rows {
                let (sym, d, f) = r?;
                let Some(name) = map.get(&sym) else { continue };
                if f.is_finite() && f > 0.0 {
                    out.push((name.clone(), from_ymd(d), f));
                }
            }
        }
        Ok(out)
    }

    /// 某年市值/换手 `(symbol, date, total_mv, turnover_rate_f)`（`mv__{year}` 分片）。
    pub fn read_cap_year(&self, year: i32) -> Result<Vec<(String, Date, f64, f64)>> {
        let map = self.symbol_map()?;
        let mut out = Vec::new();
        for (_logical, part, key) in self.shard_parts("mv")? {
            if key.parse::<i32>().ok() != Some(year) {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT sym, date, total_mv, turnover_rate_f FROM data ORDER BY date, sym",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(3)?.unwrap_or(f64::NAN),
                ))
            })?;
            for r in rows {
                let (sym, d, mv, turn) = r?;
                let Some(name) = map.get(&sym) else { continue };
                if !mv.is_finite() {
                    continue;
                }
                out.push((name.clone(), from_ymd(d), mv, turn));
            }
        }
        Ok(out)
    }

    /// 单只股票某年的市值/换手（`mv__{year}` 分片，SQL 侧按 sym 过滤）：`(date, total_mv, turnover_rate_f)`。
    pub fn read_cap_symbol_year(&self, symbol: &str, year: i32) -> Result<Vec<(Date, f64, f64)>> {
        let Some(sym_id) = self.symbol_id(symbol)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (_logical, part, key) in self.shard_parts("mv")? {
            if key.parse::<i32>().ok() != Some(year) {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT date, total_mv, turnover_rate_f FROM data WHERE sym = ? ORDER BY date",
            )?;
            let rows = stmt.query_map([sym_id], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, Option<f64>>(1)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
                ))
            })?;
            for r in rows {
                let (d, mv, turn) = r?;
                if mv.is_finite() {
                    out.push((from_ymd(d), mv, turn));
                }
            }
        }
        Ok(out)
    }

    /// 某年筹码 `(symbol, date, weight_avg)`（`chip__{year}` 分片）。
    pub fn read_chip_year(&self, year: i32) -> Result<Vec<(String, Date, f64)>> {
        let mut out = Vec::new();
        for (_logical, part, key) in self.shard_parts("chip")? {
            if key.parse::<i32>().ok() != Some(year) {
                continue;
            }
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT CAST(symbol AS VARCHAR), CAST(date AS VARCHAR), CAST(weight_avg AS DOUBLE) \
                 FROM data ORDER BY date, symbol",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
                ))
            })?;
            for r in rows {
                let (sym, d, w) = r?;
                let Some(d) = d.as_deref().and_then(date_from_text) else {
                    continue;
                };
                out.push((sym.trim().to_string(), d, w));
            }
        }
        Ok(out)
    }

    /// 季度财务（`fin_quarterly` 分片）：与 `ext::read_fin_quarterly` 同口径（REPORTDATE 为空的行跳过）。
    pub fn read_fin_quarterly(&self) -> Result<Vec<FinQuarterRow>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("fin_quarterly")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT CAST(SECURITY_CODE AS VARCHAR), CAST(REPORTDATE AS VARCHAR), CAST(NOTICE_DATE AS VARCHAR), \
                 CAST(BASIC_EPS AS DOUBLE), CAST(BPS AS DOUBLE), CAST(PARENT_NETPROFIT AS DOUBLE) FROM data",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<f64>>(3)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(4)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(5)?.unwrap_or(f64::NAN),
                ))
            })?;
            for r in rows {
                let (code, rep, notice, eps, bps, np) = r?;
                let Some(rd) = rep.as_deref().and_then(date_from_text) else {
                    continue;
                };
                out.push(FinQuarterRow {
                    code: code.trim().to_string(),
                    report_date: rd,
                    notice_date: notice.as_deref().and_then(date_from_text),
                    basic_eps: eps,
                    bps,
                    parent_netprofit: np,
                });
            }
        }
        Ok(out)
    }

    /// 单只股票的季度财务（`fin_quarterly` 分片按 SECURITY_CODE 过滤；口径同 `read_fin_quarterly`）。
    pub fn read_fin_symbol(&self, code: &str) -> Result<Vec<FinQuarterRow>> {
        let mut out = Vec::new();
        let code = code.trim();
        for (_logical, part, _key) in self.shard_parts("fin_quarterly")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT CAST(SECURITY_CODE AS VARCHAR), CAST(REPORTDATE AS VARCHAR), CAST(NOTICE_DATE AS VARCHAR), \\
                 CAST(BASIC_EPS AS DOUBLE), CAST(BPS AS DOUBLE), CAST(PARENT_NETPROFIT AS DOUBLE) FROM data \\
                 WHERE CAST(SECURITY_CODE AS VARCHAR) = ?",
            )?;
            let rows = stmt.query_map([code], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<f64>>(3)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(4)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(5)?.unwrap_or(f64::NAN),
                ))
            })?;
            for r in rows {
                let (code, rep, notice, eps, bps, np) = r?;
                let Some(rd) = rep.as_deref().and_then(date_from_text) else {
                    continue;
                };
                out.push(FinQuarterRow {
                    code: code.trim().to_string(),
                    report_date: rd,
                    notice_date: notice.as_deref().and_then(date_from_text),
                    basic_eps: eps,
                    bps,
                    parent_netprofit: np,
                });
            }
        }
        Ok(out)
    }

    /// 可转债日线（`cb_valuation` 分片 = `ext_data/cb/cb_daily_panel.parquet`）。
    pub fn read_cb_daily(&self) -> Result<Vec<CbDailyRow>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("cb_valuation")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT CAST(code AS VARCHAR), CAST(date AS VARCHAR), CAST(open AS DOUBLE), \
                 CAST(close AS DOUBLE), CAST(volume AS DOUBLE) FROM data ORDER BY code, date",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(3)?.unwrap_or(f64::NAN),
                    r.get::<_, Option<f64>>(4)?.unwrap_or(f64::NAN),
                ))
            })?;
            for r in rows {
                let (code, d, open, close, volume) = r?;
                let Some(d) = d.as_deref().and_then(date_from_text) else {
                    continue;
                };
                out.push(CbDailyRow {
                    date: d,
                    code: code.trim().to_string(),
                    open,
                    close,
                    volume,
                });
            }
        }
        Ok(out)
    }

    /// 申万 2021 成员（`sw_member_2021` 分片）：`(symbol, l1_name, in_date, out_date)`。
    pub fn read_sw_members(&self) -> Result<Vec<SwMemberRow>> {
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("sw_member_2021")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT CAST(symbol AS VARCHAR), CAST(l1_name AS VARCHAR), CAST(in_date AS VARCHAR), \
                 CAST(out_date AS VARCHAR) FROM data",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            for r in rows {
                let (sym, l1, ind, outd) = r?;
                out.push(SwMemberRow {
                    symbol: sym.trim().to_string(),
                    l1_name: l1.trim().to_string(),
                    in_date: ind.as_deref().and_then(date_from_text),
                    out_date: outd.as_deref().and_then(date_from_text),
                });
            }
        }
        Ok(out)
    }

    /// 单只股票日线（`daily` 分片，SQL 侧按 sym 过滤）：按日期升序。
    pub fn read_stock_daily(&self, symbol: &str) -> Result<Vec<DailyRow>> {
        let Some(sym_id) = self.symbol_id(symbol)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (_logical, part, _key) in self.shard_parts("daily")? {
            let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
            let mut stmt = conn.prepare(
                "SELECT date, open, high, low, close, volume, amount FROM data WHERE sym = ? ORDER BY date",
            )?;
            let rows = stmt.query_map([sym_id], |r| {
                Ok(DailyRow {
                    date: from_ymd(r.get::<_, i32>(0)?),
                    open: r.get::<_, Option<f64>>(1)?.unwrap_or(f64::NAN),
                    high: r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
                    low: r.get::<_, Option<f64>>(3)?.unwrap_or(f64::NAN),
                    close: r.get::<_, Option<f64>>(4)?.unwrap_or(f64::NAN),
                    volume: r.get::<_, Option<f64>>(5)?.unwrap_or(f64::NAN),
                    amount: r.get::<_, Option<f64>>(6)?.unwrap_or(f64::NAN),
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        out.sort_by_key(|x| x.date);
        out.dedup_by(|a, b| a.date == b.date);
        Ok(out)
    }

    /// 分钟线（`stock_1m` / `index_1m` 分片）：`[start_ms, end_ms)` 内按 `(symbol, ts)` 升序。
    ///
    /// `stock_1m` 的 part_key 为 `YYYY-MM`，先按月份粗过滤分片（±1 天缓冲覆盖时区边界）再按 ts 精确过滤；
    /// `symbols` 为 `Some` 时只取这些标的（`.XSHG/.XSHE/.XBSE` 形式）。
    pub fn read_minute_rows(
        &self,
        dataset: &str,
        start_ms: i64,
        end_ms: i64,
        symbols: Option<&[String]>,
    ) -> Result<Vec<MinuteRow>> {
        let (lo, hi) = month_bounds(start_ms, end_ms);
        let mut out = Vec::new();
        let mut sym_filter = String::new();
        if let Some(syms) = symbols {
            if !syms.is_empty() {
                let list = syms
                    .iter()
                    .map(|s| format!("'{}'", s.replace('\'', "''")))
                    .collect::<Vec<_>>()
                    .join(",");
                sym_filter.push_str(&format!(" AND symbol IN ({list})"));
            }
        }
        let mut parquet_conn: Option<Connection> = None;
        for (_logical, part, key) in self.shard_parts(dataset)? {
            if dataset == "stock_1m" {
                if let Ok(m) = key.replace('-', "").parse::<i32>() {
                    if m < lo || m > hi {
                        continue;
                    }
                }
            }
            let parquet_path = self.dir.join(format!("{part}.parquet"));
            if parquet_path.is_file() {
                // 分钟线分片为 ZSTD Parquet：按月份粗过滤后只打开命中月份的压缩文件，
                // 用 read_parquet 的谓词/行组下推按需读取，不把全库加载进内存。
                if parquet_conn.is_none() {
                    parquet_conn = Some(Connection::open_in_memory()?);
                }
                let conn = parquet_conn.as_ref().expect("in-memory connection");
                let from = format!("read_parquet('{}')", sql_path(&parquet_path));
                query_minute_rows(conn, &from, start_ms, end_ms, &sym_filter, &mut out)?;
            } else {
                // 兼容迁移前尚未转换的旧 DuckDB 分钟线分片；新构建/迁移后均走上面的 Parquet 路径。
                let conn = open_ro(&self.dir.join(format!("{part}.duckdb")))?;
                query_minute_rows(&conn, "data", start_ms, end_ms, &sym_filter, &mut out)?;
            }
        }
        // 跨分片合并后按 (symbol, ts) 排序，保证调用方按 (symbol, date) 分组时时间有序。
        out.sort_by(|a, b| a.symbol.cmp(&b.symbol).then(a.ts.cmp(&b.ts)));
        Ok(out)
    }
}

fn query_minute_rows(
    conn: &Connection,
    from_sql: &str,
    start_ms: i64,
    end_ms: i64,
    sym_filter: &str,
    out: &mut Vec<MinuteRow>,
) -> Result<()> {
    let sql = format!(
        "SELECT CAST(symbol AS VARCHAR) AS symbol, CAST(ts AS BIGINT) AS ts, CAST(open AS DOUBLE) AS open, \
         CAST(high AS DOUBLE) AS high, CAST(low AS DOUBLE) AS low, CAST(close AS DOUBLE) AS close, \
         CAST(volume AS DOUBLE) AS volume, CAST(amount AS DOUBLE) AS amount \
         FROM {from_sql} WHERE ts >= ? AND ts < ?{sym_filter} ORDER BY symbol, ts"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(duckdb::params![start_ms, end_ms], |r| {
        Ok(MinuteRow {
            symbol: r.get::<_, String>(0)?,
            ts: r.get::<_, i64>(1)?,
            open: r.get::<_, Option<f64>>(2)?.unwrap_or(f64::NAN),
            high: r.get::<_, Option<f64>>(3)?.unwrap_or(f64::NAN),
            low: r.get::<_, Option<f64>>(4)?.unwrap_or(f64::NAN),
            close: r.get::<_, Option<f64>>(5)?.unwrap_or(f64::NAN),
            volume: r.get::<_, Option<f64>>(6)?.unwrap_or(f64::NAN),
            amount: r.get::<_, Option<f64>>(7)?.unwrap_or(f64::NAN),
        })
    })?;
    for r in rows {
        out.push(r?);
    }
    Ok(())
}

/// SQL 文本日期（`YYYY-MM-DD` 或 `YYYY-MM-DD HH:MM:SS`）→ `Date`。
fn date_from_text(s: &str) -> Option<Date> {
    let t = s.trim();
    qcore::parse_date(t.get(..10)?)
}

/// `[start_ms, end_ms)` 覆盖的月份区间 `(YYYYMM, YYYYMM)`，两端各放宽 1 天覆盖时区边界。
fn month_bounds(start_ms: i64, end_ms: i64) -> (i32, i32) {
    let d0 = qcore::ts_to_date(start_ms - 86_400_000);
    let d1 = qcore::ts_to_date(end_ms + 86_400_000);
    let (y0, m0, _) = qcore::civil_from_days(d0);
    let (y1, m1, _) = qcore::civil_from_days(d1);
    (y0 * 100 + m0 as i32, y1 * 100 + m1 as i32)
}

/// 证券主表一行（`master` 表，含名称与板块）。
#[derive(Clone, Debug, Default)]
pub struct MasterRow {
    pub symbol: String,
    pub list_date: Option<Date>,
    pub delist_date: Option<Date>,
    pub name_latest: String,
    pub board: String,
}

/// 日线一行（`daily` 分片，按 sym 过滤）。
#[derive(Clone, Debug, Default)]
pub struct DailyRow {
    pub date: Date,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub amount: f64,
}

/// 季度财务一行（`fin_quarterly` 分片）。
#[derive(Clone, Debug)]
pub struct FinQuarterRow {
    pub code: String,
    pub report_date: Date,
    pub notice_date: Option<Date>,
    pub basic_eps: f64,
    pub bps: f64,
    pub parent_netprofit: f64,
}

/// 可转债日线一行（`cb_valuation` 分片）。
#[derive(Clone, Debug)]
pub struct CbDailyRow {
    pub date: Date,
    pub code: String,
    pub open: f64,
    pub close: f64,
    pub volume: f64,
}

/// 申万成员一行（`sw_member_2021` 分片）。
#[derive(Clone, Debug)]
pub struct SwMemberRow {
    pub symbol: String,
    pub l1_name: String,
    pub in_date: Option<Date>,
    pub out_date: Option<Date>,
}

/// 分钟线一行（`stock_1m` / `index_1m` 分片）。
#[derive(Clone, Debug)]
pub struct MinuteRow {
    pub symbol: String,
    pub ts: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub amount: f64,
}

/// 把 DB 里的涨跌停价转成引擎用的 `Limit`。
pub fn to_limit(up: f64, down: f64) -> Limit {
    Limit {
        up: if up.is_nan() || up <= 0.0 { None } else { Some(up) },
        down: if down.is_nan() || down <= 0.0 { None } else { Some(down) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ymd_roundtrip_matches_engine_date() {
        for ymd in [20200102, 20240229, 20250630, 20261225] {
            let d = from_ymd(ymd);
            assert_eq!(to_ymd(d), ymd);
        }
        assert_eq!(st_end(999999), 999999);
        assert_eq!(to_ymd(st_end(20250102)), 20250102);
    }

    #[test]
    fn p0_source_shard_names() {
        let d = parse_lhb_shard_name("lhb_detail_2026.parquet");
        assert!(matches!(d, Some((Ds::LhbDetail, 2026))));
        let o = parse_lhb_shard_name("lhb_org_2025.parquet");
        assert!(matches!(o, Some((Ds::LhbOrg, 2025))));
        let s = parse_lhb_shard_name("lhb_seat_2026.parquet");
        assert!(matches!(s, Some((Ds::LhbSeat, 2026))));
        assert!(parse_lhb_shard_name("lhb_detail_x.parquet").is_none());
        assert!(parse_lhb_shard_name("lhb_detail_20261.parquet").is_none());
        assert!(parse_lhb_shard_name("cb_list_2026.parquet").is_none());
        assert_eq!(Ds::LhbDetail.name(), "lhb_detail");
        assert_eq!(Ds::LhbOrg.name(), "lhb_org");
        assert_eq!(Ds::LhbSeat.name(), "lhb_seat");
        assert_eq!(Ds::CbValuation.name(), "cb_valuation");
        assert_eq!(Ds::CbTerms.name(), "cb_terms");
        assert_eq!(Ds::CbAdjustLogs.name(), "cb_adjust_logs");
        // 分片名与 shard_sql 直通臂一致：{ds.name()}__{year}
        let (ds, y) = parse_lhb_shard_name("lhb_org_2024.parquet").unwrap();
        assert_eq!(format!("{}__{y}", ds.name()), "lhb_org__2024");
    }

    #[test]
    fn etf_shard_sql_uses_union_by_name_for_drifted_files() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("rq_t61_etf_{}_{}", std::process::id(), stamp));
        std::fs::create_dir_all(&dir).unwrap();
        let writer = Connection::open_in_memory().unwrap();
        // 同一份数据两种 schema：旧批次列序（open,close,high,low,...,pct_chg,turnover）与新批次（open,high,low,close,...,turn,pct_chg）。
        writer
            .execute_batch(&format!(
                "COPY (SELECT DATE '2026-12-25' AS date, 1.0::DOUBLE AS open, 2.0::DOUBLE AS close, 2.5::DOUBLE AS high, 0.9::DOUBLE AS low, 100::BIGINT AS volume, 200.0::DOUBLE AS amount, 1.0::DOUBLE AS pct_chg, 0.5::DOUBLE AS turnover) TO '{}' (FORMAT PARQUET)",
                sql_path(&dir.join("510300.parquet"))
            ))
            .unwrap();
        writer
            .execute_batch(&format!(
                "COPY (SELECT DATE '2026-12-26' AS date, 2.0::DOUBLE AS open, 2.5::DOUBLE AS high, 0.9::DOUBLE AS low, 2.1::DOUBLE AS close, 1000::BIGINT AS volume, 2100.0::DOUBLE AS amount, 0.7::DOUBLE AS turn, 5.0::DOUBLE AS pct_chg) TO '{}' (FORMAT PARQUET)",
                sql_path(&dir.join("159915.parquet"))
            ))
            .unwrap();
        let mk = |name: &str, path: PathBuf| SrcFile {
            rel: format!("quant/ext_data/etf/1d/{name}"),
            ds: Ds::EtfDaily,
            part_key: String::new(),
            shard: "etf_daily".to_string(),
            path,
            size: 0,
            mtime: 0,
        };
        // 源文件名即 6 位标的代码（与 ext_data/etf/1d 实际命名一致）
        let s_old = mk("510300.parquet", dir.join("510300.parquet"));
        let s_new = mk("159915.parquet", dir.join("159915.parquet"));
        let db = Db {
            dir: dir.clone(),
            meta: Connection::open_in_memory().unwrap(),
        };
        let sql = db.shard_sql(Ds::EtfDaily, &[&s_old, &s_new]).unwrap();
        assert!(
            sql.contains("union_by_name=true"),
            "etf_daily shard_sql 必须带 union_by_name: {sql}"
        );
        assert!(
            sql.contains("EXCLUDE (filename)") && sql.contains("AS code"),
            "etf_daily shard_sql 必须从文件名注入 code 并剔除 filename 列: {sql}"
        );
        // 兜底 SQL 真能跑通：旧批次缺 turn、新批次缺 turnover，两边行都保留，缺失列补 NULL。
        let mem = Connection::open_in_memory().unwrap();
        mem.execute_batch(&sql).unwrap();
        let (n, n_turn, n_turnover): (i64, i64, i64) = mem
            .query_row("SELECT COUNT(*), COUNT(turn), COUNT(turnover) FROM data", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!((n, n_turn, n_turnover), (2, 1, 1));
        // code 从文件名注入，且不再残留 filename 列（同一张表里才能区分不同 ETF）。
        let mut stmt = mem
            .prepare("SELECT code, close FROM data ORDER BY code")
            .unwrap();
        let rows: Vec<(String, f64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        // 按列名（而非列位置）合并：新批次列序 open,high,low,close 与旧批次不同，若按位置读会把 high 当 close。
        assert_eq!(
            rows,
            vec![("159915".to_string(), 2.1), ("510300".to_string(), 2.0)]
        );
        let col_names: Vec<String> = mem
            .prepare("SELECT name FROM pragma_table_info('data')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(
            !col_names.iter().any(|c| c == "filename"),
            "data 不应残留 filename 列: {col_names:?}"
        );
        assert!(
            col_names.iter().any(|c| c == "turn") && col_names.iter().any(|c| c == "turnover"),
            "union_by_name 应并集出新旧两批列: {col_names:?}"
        );
        // 负控：不带 union_by_name 的旧写法无法合并列漂移——要么直接报错，要么只按首个文件 schema 建表，
        // 丢失新批次的 turn 列（t50 被 schema mismatch 阻断的根因）；不会像 union_by_name 那样两行都保真。
        let bad = format!(
            "CREATE TABLE old_style AS SELECT * FROM {}",
            parquet_list(&[s_old.path.clone(), s_new.path.clone()])
        );
        if mem.execute_batch(&bad).is_ok() {
            let old_cols: Vec<String> = mem
                .prepare("SELECT name FROM pragma_table_info('old_style')")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(
                !old_cols.iter().any(|c| c == "turn"),
                "负控失败：旧写法不应能合并出新批次的 turn 列: {old_cols:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cb_daily_shard_sql_injects_code_from_filename() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("rq_cb_daily_{}_{}", std::process::id(), stamp));
        std::fs::create_dir_all(&dir).unwrap();
        let writer = Connection::open_in_memory().unwrap();
        for (name, close) in [("113052", 111.06f64), ("127045", 118.5f64)] {
            writer
                .execute_batch(&format!(
                    "COPY (SELECT DATE '2026-12-25' AS date, 111.0::DOUBLE AS open, 112.0::DOUBLE AS high, 110.0::DOUBLE AS low, {close}::DOUBLE AS close, 1000::BIGINT AS volume) TO '{}' (FORMAT PARQUET)",
                    sql_path(&dir.join(format!("{name}.parquet")))
                ))
                .unwrap();
        }
        let mk = |name: &str| SrcFile {
            rel: format!("quant/ext_data/cb/1d/{name}.parquet"),
            ds: Ds::CbDaily,
            part_key: String::new(),
            shard: "cb_daily".to_string(),
            path: dir.join(format!("{name}.parquet")),
            size: 0,
            mtime: 0,
        };
        let s1 = mk("113052");
        let s2 = mk("127045");
        let db = Db {
            dir: dir.clone(),
            meta: Connection::open_in_memory().unwrap(),
        };
        let sql = db.shard_sql(Ds::CbDaily, &[&s1, &s2]).unwrap();
        assert!(
            sql.contains("union_by_name=true")
                && sql.contains("EXCLUDE (filename)")
                && sql.contains("AS code"),
            "cb_daily shard_sql 必须从文件名注入 code 并剔除 filename 列: {sql}"
        );
        let mem = Connection::open_in_memory().unwrap();
        mem.execute_batch(&sql).unwrap();
        let cols: Vec<String> = mem
            .prepare("SELECT name FROM pragma_table_info('data')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(cols, vec!["code", "date", "open", "high", "low", "close", "volume"]);
        let mut stmt = mem.prepare("SELECT code, close FROM data ORDER BY code").unwrap();
        let rows: Vec<(String, f64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(rows, vec![("113052".to_string(), 111.06), ("127045".to_string(), 118.5)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shard_sql_fp_ignores_data_root_and_tracks_template() {
        let mk = |root: &str, name: &str, ds: Ds| SrcFile {
            rel: format!("quant/ext_data/{name}.parquet"),
            ds,
            part_key: String::new(),
            shard: ds.name().to_string(),
            path: PathBuf::from(format!("{root}/{name}.parquet")),
            size: 0,
            mtime: 0,
        };
        let db = Db {
            dir: std::env::temp_dir(),
            meta: Connection::open_in_memory().unwrap(),
        };
        let a = mk("D:/data_a/ext_data/etf/1d", "510300", Ds::EtfDaily);
        let b = mk("E:/other_root/ext_data/etf/1d", "510300", Ds::EtfDaily);
        let fp_a = db.shard_sql_fp(Ds::EtfDaily, &[&a]).unwrap();
        let fp_b = db.shard_sql_fp(Ds::EtfDaily, &[&b]).unwrap();
        assert!(fp_a.is_some());
        assert_eq!(fp_a, fp_b, "指纹不应随数据根目录变化");
        // 不同 SQL 模板指纹不同（cb_valuation 为 SELECT * 直通，etf_daily 带 code 注入）
        let cb = mk("D:/data_a/ext_data/cb", "cb_daily_panel", Ds::CbValuation);
        let fp_cb = db.shard_sql_fp(Ds::CbValuation, &[&cb]).unwrap();
        assert_ne!(fp_a, fp_cb);
        // Master 不生成分片 SQL
        let m = mk("D:/data_a/stock", "master", Ds::Master);
        assert_eq!(db.shard_sql_fp(Ds::Master, &[&m]).unwrap(), None);
    }

    #[test]
    fn sql_fp_rebuild_rules_cover_change_and_bootstrap() {
        // 已登记：不同才重建
        assert!(!sql_fp_needs_rebuild(Some("a"), Some("a"), "daily"));
        assert!(sql_fp_needs_rebuild(Some("a"), Some("b"), "daily"));
        // 旧库无指纹：仅白名单数据集一次性重建，其余登记基线
        assert!(sql_fp_needs_rebuild(Some("a"), None, "cb_daily"));
        assert!(sql_fp_needs_rebuild(Some("a"), None, "etf_daily"));
        assert!(!sql_fp_needs_rebuild(Some("a"), None, "daily"));
        assert!(!sql_fp_needs_rebuild(Some("a"), None, "cb_valuation"));
        // 不生成 SQL 的分片不参与
        assert!(!sql_fp_needs_rebuild(None, Some("a"), "daily"));
        assert!(!sql_fp_needs_rebuild(None, None, "master"));
    }

    #[test]
    fn lock_err_text_matches_duckdb_and_windows_messages() {
        assert!(is_lock_err_text(
            "IO Error: Could not set lock on file \"meta.duckdb\": Conflicting lock is held in rustquant.exe"
        ));
        assert!(is_lock_err_text(
            "无法只读打开元数据库 meta.duckdb: 另一个程序正在使用此文件，进程无法访问。"
        ));
        assert!(!is_lock_err_text("分片库尚未建立: .cache/db"));
        assert!(!is_lock_err_text("Parser Error: syntax error"));
    }

    #[test]
    fn retry_succeeds_after_transient_lock_conflicts() {
        let mut calls = 0;
        let r: Result<u32> = open_with_retry_delays(&[0, 0, 0], || {
            calls += 1;
            if calls < 3 {
                Err(anyhow!("另一个程序正在使用此文件"))
            } else {
                Ok(42)
            }
        });
        assert_eq!(r.unwrap(), 42);
        assert_eq!(calls, 3);
    }

    #[test]
    fn retry_gives_up_after_delay_budget() {
        let mut calls = 0;
        let r: Result<u32> = open_with_retry_delays(&[0, 0, 0], || {
            calls += 1;
            Err(anyhow!("Conflicting lock is held"))
        });
        assert!(r.is_err());
        assert_eq!(calls, 4); // 首次尝试 + 3 次退避重试
    }

    #[test]
    fn retry_does_not_retry_non_lock_errors() {
        let mut calls = 0;
        let r: Result<u32> = open_with_retry_delays(&[0, 0, 0], || {
            calls += 1;
            Err(anyhow!("Parser Error: syntax error"))
        });
        assert!(r.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn mv_shard_sql_tolerates_missing_turnover_rate_f() {
        let dir = std::env::temp_dir().join(format!("rq_t89_mv_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let con = Connection::open_in_memory().unwrap();
        let p_old = sql_path(&dir.join("old.parquet"));
        let p_new = sql_path(&dir.join("new.parquet"));
        // 旧/合成源：只有 symbol/date/total_mv；新源：带 turnover_rate_f。
        con.execute_batch(&format!(
            "COPY (SELECT '600000.SH' AS symbol, DATE '2024-12-30' AS date, 100.0::DOUBLE AS total_mv) TO '{p_old}' (FORMAT PARQUET);\
             COPY (SELECT '600000.SH' AS symbol, DATE '2024-12-31' AS date, 101.0::DOUBLE AS total_mv, 0.5::DOUBLE AS turnover_rate_f) TO '{p_new}' (FORMAT PARQUET);"
        ))
        .unwrap();
        let mk = |name: &str, path: PathBuf| SrcFile {
            rel: format!("quant/reference/share_capital_daily/{name}"),
            ds: Ds::Mv,
            part_key: "2024".to_string(),
            shard: "mv__2024".to_string(),
            path,
            size: 0,
            mtime: 0,
        };
        let db = Db {
            dir: dir.clone(),
            meta: Connection::open_in_memory().unwrap(),
        };
        let mem = || {
            let m = Connection::open_in_memory().unwrap();
            m.execute_batch("CREATE TABLE symbols(symbol VARCHAR, sym INTEGER); INSERT INTO symbols VALUES ('600000.SH', 1);")
                .unwrap();
            m
        };
        // 缺列：以 NULL 占位，分片 SQL 可执行，行仍保留。
        let s_old = mk("2024.parquet", dir.join("old.parquet"));
        let sql_old = db.shard_sql(Ds::Mv, &[&s_old]).unwrap();
        assert!(!sql_old.contains("d.turnover_rate_f"), "{sql_old}");
        let m = mem();
        m.execute_batch(&sql_old).unwrap();
        let (n, n_turn): (i64, i64) = m
            .query_row("SELECT COUNT(*), COUNT(turnover_rate_f) FROM data", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((n, n_turn), (1, 0));
        // 有列：正常取 turnover_rate_f。
        let s_new = mk("2024.parquet", dir.join("new.parquet"));
        let sql_new = db.shard_sql(Ds::Mv, &[&s_new]).unwrap();
        assert!(sql_new.contains("d.turnover_rate_f"), "{sql_new}");
        let m = mem();
        m.execute_batch(&sql_new).unwrap();
        let (n, n_turn): (i64, i64) = m
            .query_row("SELECT COUNT(*), COUNT(turnover_rate_f) FROM data", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((n, n_turn), (1, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_manifest_version_falls_back_to_sync_state() {
        let dir = std::env::temp_dir().join(format!("rq_t89_manifest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_dir = dir.join(".cache/db");
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::write(db_dir.join("sync_state"), "v2.20261228.180438|core|v2\n").unwrap();
        let store = crate::Store::new(&dir).with_db_path(db_dir.clone());
        // manifest.json 缺失 → 回退 meta 的 raw_version（sync_state 首段）。
        assert_eq!(store.manifest_version().unwrap(), "v2.20261228.180438");
        // manifest.json 存在 → 以 manifest 为准。
        std::fs::write(dir.join("manifest.json"), "{\"manifest_version\": \"v9.9\"}").unwrap();
        assert_eq!(store.manifest_version().unwrap(), "v9.9");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_manifest_version_falls_back_to_db_meta() {
        let dir = std::env::temp_dir().join(format!("rq_t90_manifest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("quant_data_v2");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".db_only"), "{\"db_only\":true}").unwrap();
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("raw_version", "v2.from.db").unwrap();
        }
        let store = crate::Store::new(&root).with_db_path(db_dir.clone());
        // manifest.json 与 sync_state 都缺失 → 回退 DB meta.raw_version。
        assert!(store.is_db_only());
        assert_eq!(store.manifest_version().unwrap(), "v2.from.db");
        // sync_state 存在 → 优先于 DB meta。
        std::fs::write(db_dir.join("sync_state"), "v2.from.sync|sig|1").unwrap();
        assert_eq!(store.manifest_version().unwrap(), "v2.from.sync");
        // manifest.json 存在 → 最优先。
        std::fs::write(root.join("manifest.json"), "{\"manifest_version\": \"v2.from.manifest\"}").unwrap();
        assert_eq!(store.manifest_version().unwrap(), "v2.from.manifest");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn db_only_fresh_uses_meta_and_complete_marker() {
        let dir = std::env::temp_dir().join(format!("rq_t90_dbonly_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("quant_data_v2");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".db_only"), "{\"db_only\":true}").unwrap();
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("raw_version", "v2.20261229.010101").unwrap();
            db.set_meta("synced_at", "1767000000").unwrap();
            db.set_meta("complete", "1").unwrap();
            db.meta
                .execute_batch(
                    "INSERT INTO shards(logical, part_name, dataset, part_key, row_count, bytes) \
                     VALUES ('daily__2026','daily__2026','daily','2026',10,100), \
                            ('calendar','calendar','calendar','',5,50);\
                     INSERT INTO shard_sql_fp(logical, fp) VALUES ('daily__2026','fp1'), ('calendar','fp2');",
                )
                .unwrap();
        }
        let store = crate::Store::new(&root).with_db_path(db_dir.clone());
        assert!(store.is_db_only());
        assert_eq!(store.manifest_version().unwrap(), "v2.20261229.010101");
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(db.is_fresh(&store));
        assert!(!db.needs_sync_fast(&store));
        assert!(Db::open_fresh_readonly(&db_dir, &store).is_some());
        drop(db);
        // 缺完整同步标记 → 不新鲜，且需要同步。
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("complete", "0").unwrap();
        }
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(!db.is_fresh(&store));
        assert!(db.needs_sync_fast(&store));
        assert!(Db::open_fresh_readonly(&db_dir, &store).is_none());
        drop(db);
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("complete", "1").unwrap();
            db.meta
                .execute_batch("DELETE FROM shard_sql_fp WHERE logical = 'calendar';")
                .unwrap();
        }
        // 核心分片缺 shard_sql_fp 登记 → 不新鲜。
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(!db.is_fresh(&store));
        drop(db);
        {
            let db = Db::open(&db_dir).unwrap();
            db.meta
                .execute_batch("INSERT INTO shard_sql_fp(logical, fp) VALUES ('calendar','fp2');")
                .unwrap();
        }
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(db.is_fresh(&store));
        drop(db);
        // manifest.json 与库内 raw_version 不一致 → 不新鲜（.db_only 标记仍在，仍走 DB 自足判定）。
        std::fs::write(root.join("manifest.json"), "{\"manifest_version\": \"v9\"}").unwrap();
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(!db.is_fresh(&store));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧库兼容：t90 之前同步的库没有 `complete` 键（只有 core_sig/raw_version/schema_version/
    /// synced_at 与完整登记的 shard_sql_fp），DB 自足模式下仍应判为新鲜；但一旦 `complete=0`
    /// （新代码同步开始/部分同步/失败）或 raw_version 不一致就必须不新鲜。
    #[test]
    fn db_only_legacy_library_without_complete_key_is_fresh() {
        let dir = std::env::temp_dir().join(format!("rq_t90_legacy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("quant_data_v2");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".db_only"), "{\"db_only\":true}").unwrap();
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("raw_version", "v2.legacy.20261228").unwrap();
            db.set_meta("synced_at", "1798510547").unwrap();
            db.set_meta("core_sig", "0123456789abcdef:7").unwrap();
            db.meta
                .execute_batch(
                    "INSERT INTO shards(logical, part_name, dataset, part_key, row_count, bytes) \
                     VALUES ('daily__2026','daily__2026','daily','2026',10,100), \
                            ('calendar','calendar','calendar','',5,50);\
                     INSERT INTO shard_sql_fp(logical, fp) VALUES ('daily__2026','fp1'), ('calendar','fp2');",
                )
                .unwrap();
            // 模拟旧库：meta 表里根本没有 complete 键。
            db.meta.execute("DELETE FROM meta WHERE k = 'complete'", []).unwrap();
            assert_eq!(db.get_meta("complete").unwrap(), None);
        }
        let store = crate::Store::new(&root).with_db_path(db_dir.clone());
        assert!(store.is_db_only());
        assert_eq!(store.manifest_version().unwrap(), "v2.legacy.20261228");
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(db.is_fresh(&store), "legacy library without complete key must be fresh");
        assert!(!db.needs_sync_fast(&store));
        assert!(Db::open_fresh_readonly(&db_dir, &store).is_some());
        drop(db);
        // complete=0 → 不新鲜（同步中/部分同步/失败）。
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("complete", "0").unwrap();
        }
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(!db.is_fresh(&store));
        assert!(db.needs_sync_fast(&store));
        assert!(Db::open_fresh_readonly(&db_dir, &store).is_none());
        drop(db);
        // 恢复 legacy 形态，但 manifest.json 的 raw_version 与库内不一致 → 不新鲜。
        {
            let db = Db::open(&db_dir).unwrap();
            db.meta.execute("DELETE FROM meta WHERE k = 'complete'", []).unwrap();
        }
        std::fs::write(root.join("manifest.json"), "{\"manifest_version\": \"v9\"}").unwrap();
        let db = Db::open_readonly(&db_dir).unwrap();
        assert!(!db.is_fresh(&store));
        assert!(db.needs_sync_fast(&store));
        assert!(Db::open_fresh_readonly(&db_dir, &store).is_none());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn db_only_sync_is_noop_and_keeps_shards() {
        let dir = std::env::temp_dir().join(format!("rq_t90_noop_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("quant_data_v2");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".db_only"), "{\"db_only\":true}").unwrap();
        let store = crate::Store::new(&root).with_db_path(db_dir.clone());
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("raw_version", "v2.keep").unwrap();
            db.meta
                .execute_batch(
                    "INSERT INTO shards(logical, part_name, dataset, part_key, row_count, bytes) \
                     VALUES ('daily__2026','daily__2026','daily','2026',10,100);",
                )
                .unwrap();
            // DB 自足模式没有原始文件：sync 报错且不得把现有分片当作「已消失」删除。
            let err = db.sync(&store, |_| {}).unwrap_err().to_string();
            assert!(err.contains("DB 自足模式"), "{err}");
            let n: i64 = db
                .meta
                .query_row("SELECT COUNT(*) FROM shards", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 1);
            let st = db.status(&store).unwrap();
            assert_eq!(st.total_files, 0);
            assert_eq!(st.changed_files, 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn db_only_sync_incrementally_imports_new_raw_and_keeps_other_shards() {
        let dir = std::env::temp_dir().join(format!("rq_dbonly_inc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("quant_data_v2");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(root.join("reference")).unwrap();
        std::fs::write(root.join(".db_only"), "{\"db_only\":true}").unwrap();
        let store = crate::Store::new(&root).with_db_path(db_dir.clone());
        {
            let db = Db::open(&db_dir).unwrap();
            db.set_meta("raw_version", "v2.keep").unwrap();
            db.set_meta("complete", "1").unwrap();
            db.meta
                .execute_batch(
                    "INSERT INTO shards(logical, part_name, dataset, part_key, row_count, bytes) \
                     VALUES ('daily__2026','daily__2026','daily','2026',10,100);",
                )
                .unwrap();
        }
        // 夸克写回了一个新的原始文件（交易日历）：DB-only 下应增量入库。
        let p = sql_path(&root.join("reference/trade_calendar.parquet"));
        let con = Connection::open_in_memory().unwrap();
        con.execute_batch(&format!(
            "COPY (SELECT DATE '2026-12-30' AS date, true AS is_open) TO '{p}' (FORMAT PARQUET);"
        ))
        .unwrap();
        let db = Db::open(&db_dir).unwrap();
        let rep = db.sync(&store, |_| {}).unwrap();
        assert_eq!(rep.total_files, 1);
        assert_eq!(rep.changed_files, 1);
        assert!(rep.shards_rebuilt >= 1);
        // 未出现在磁盘上的旧分片 daily__2026 不得被当作「已消失」删除。
        let n_daily: i64 = db
            .meta
            .query_row(
                "SELECT COUNT(*) FROM shards WHERE logical = 'daily__2026'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n_daily, 1);
        let n_cal: i64 = db
            .meta
            .query_row(
                "SELECT COUNT(*) FROM shards WHERE logical = 'calendar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n_cal, 1);
        assert_eq!(db.get_meta("complete").unwrap().as_deref(), Some("1"));
        let rows: i64 = db
            .meta
            .query_row(
                "SELECT row_count FROM shards WHERE logical = 'calendar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 1);
        drop(db);
        // 删除写回的原始文件后再次 sync：应报 DB 自足模式且保持分片库不变。
        std::fs::remove_file(&p).unwrap();
        let db = Db::open(&db_dir).unwrap();
        let err = db.sync(&store, |_| {}).unwrap_err().to_string();
        assert!(err.contains("DB 自足模式"), "{err}");
        let n: i64 = db
            .meta
            .query_row("SELECT COUNT(*) FROM shards", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_refuses_to_wipe_shards_when_raw_files_missing() {
        let dir = std::env::temp_dir().join(format!("rq_t90_guard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("quant_data_v2");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&root).unwrap();
        // manifest.json 还在（未打 .db_only），但原始文件全部缺失：不得把现有分片当「已消失」删除。
        std::fs::write(root.join("manifest.json"), "{\"manifest_version\": \"v2.raw\"}").unwrap();
        let store = crate::Store::new(&root).with_db_path(db_dir.clone());
        assert!(!store.is_db_only());
        let db = Db::open(&db_dir).unwrap();
        db.meta
            .execute_batch(
                "INSERT INTO shards(logical, part_name, dataset, part_key, row_count, bytes) \
                 VALUES ('daily__2026','daily__2026','daily','2026',10,100);",
            )
            .unwrap();
        let err = db.sync(&store, |_| {}).unwrap_err().to_string();
        assert!(err.contains("未找到任何原始源文件"), "{err}");
        let n: i64 = db
            .meta
            .query_row("SELECT COUNT(*) FROM shards", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_source_change_makes_db_stale_and_partial_sync_not_complete() {
        let dir = std::env::temp_dir().join(format!("rq_t90_raw_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("quant_data_v2");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(root.join("reference")).unwrap();
        std::fs::write(
            root.join("manifest.json"),
            "{\"manifest_version\": \"v2.raw.1\"}",
        )
        .unwrap();
        let p = sql_path(&root.join("reference/trade_calendar.parquet"));
        let con = Connection::open_in_memory().unwrap();
        con.execute_batch(&format!(
            "COPY (SELECT DATE '2026-12-25' AS date, true AS is_open) TO '{p}' (FORMAT PARQUET);"
        ))
        .unwrap();
        let store = crate::Store::new(&root).with_db_path(db_dir.clone());
        assert!(!store.is_db_only());
        let db = Db::open(&db_dir).unwrap();
        // 只同步核心数据集（部分同步）不得写完整标记。
        db.sync_datasets(&store, CORE_DATASETS, |_| {}).unwrap();
        assert_eq!(db.get_meta("complete").unwrap().as_deref(), Some("0"));
        // 全量 sync 成功后才写 complete=1。
        db.sync(&store, |_| {}).unwrap();
        assert_eq!(db.get_meta("complete").unwrap().as_deref(), Some("1"));
        assert!(db.is_fresh(&store));
        assert!(!db.needs_sync_fast(&store));
        // 原始文件变化（大小变化）→ core_source_sig 变化 → stale。
        con.execute_batch(&format!(
            "COPY (SELECT DATE '2026-12-25' AS date, true AS is_open \
             UNION ALL SELECT DATE '2026-12-24', true) TO '{p}' (FORMAT PARQUET);"
        ))
        .unwrap();
        assert!(!db.is_fresh(&store));
        assert!(db.needs_sync_fast(&store));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_readonly_retry_handles_transient_locks_and_missing_db() {
        let total: u64 = FRESH_READONLY_RETRY_DELAYS_MS.iter().sum();
        assert!((1500..=2000).contains(&total), "总退避应约 1.5-2s: {total}");
        let mut calls = 0;
        let r: Result<u32> = open_with_retry_delays_quiet(&[0, 0, 0], || {
            calls += 1;
            if calls < 3 {
                Err(anyhow!("Conflicting lock is held"))
            } else {
                Ok(7)
            }
        });
        assert_eq!(r.unwrap(), 7);
        assert_eq!(calls, 3);
        let mut calls2 = 0;
        let r2: Result<u32> = open_with_retry_delays_quiet(&[0, 0, 0], || {
            calls2 += 1;
            Err(anyhow!("Parser Error: syntax error"))
        });
        assert!(r2.is_err());
        assert_eq!(calls2, 1, "非锁错误不重试");
        // 缺库时 open_fresh_readonly 返回 None（不 panic）。
        let tmp = std::env::temp_dir().join(format!("rq_t90_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let store = crate::Store::new(&tmp).with_db_path(tmp.join("db"));
        assert!(Db::open_fresh_readonly(&tmp.join("db"), &store).is_none());
    }
}
