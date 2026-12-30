//! # qrealtime — 实时行情 + 实时新闻采集后端
//!
//! 独立于桌面端 UI 的 Rust crate：抓取免费公开源 → 解析 → 去重 → 写入 DuckDB（`realtime.duckdb`）。
//!
//! ## 公开 API
//!
//! ```text
//! // 行情（东方财富 → 腾讯 → 新浪 三源自动降级；支持批量代码）
//! qrealtime::fetch_quotes(&codes) -> anyhow::Result<Vec<Quote>>
//! qrealtime::fetch_quotes_with(&client, &codes) -> anyhow::Result<Vec<Quote>>
//! qrealtime::fetch_quotes_from(&client, QuoteSource::Tencent, &codes) -> anyhow::Result<Vec<Quote>>
//! qrealtime::parse_eastmoney / parse_tencent / parse_sina (text, fetched_at) -> Result<Vec<Quote>>
//!
//! // 新闻（财联社电报 + 东方财富快讯 + 新浪财经7x24；按内容哈希去重）
//! qrealtime::fetch_news(limit) -> anyhow::Result<Vec<NewsItem>>
//! qrealtime::fetch_news_with(&client, limit) -> anyhow::Result<Vec<NewsItem>>
//! qrealtime::fetch_news_from(&client, NewsSource::Cls, limit) -> anyhow::Result<Vec<NewsItem>>
//!
//! // 存储（DuckDB：<workspace>/.cache/db/realtime.duckdb，RUSTQUANT_DB 可覆盖目录）
//! let store = qrealtime::RealtimeStore::open_default()?; // 或 ::open(path) / ::open_in_memory()
//! store.upsert_quotes(&quotes)?;   // 主键 (code, ts)，覆盖更新
//! store.insert_news(&news)?;       // 主键 hash，幂等忽略重复
//! store.latest_quotes()?;          // 每个代码最新一条
//! store.quote_history("600000.SH", 20)?;
//! store.latest_news(50)?;          // 最近 N 条（ts 倒序）
//! store.counts()?;                 // (行情行数, 新闻行数)
//!
//! // 组合：采集一轮并落库（行情/新闻错误隔离）
//! let report = qrealtime::sync_once(&store, &client, &codes, 50);
//!
//! // 政策 / 官方资讯（国务院、证监会、央行、发改委、财政部、沪深交易所、东方财富宏观、财联社）
//! qrealtime::fetch_policy(30) -> anyhow::Result<Vec<PolicyItem>>   // 分类/标签/关联股/情绪/重要度
//! qrealtime::fetch_policy_from(&client, PolicySource::GovCn, 30)
//! qrealtime::classify_item(source, title, content) -> Classification // 规则分类（纯函数）
//! store.insert_policy(&items)?;   // 主键 hash，幂等忽略重复
//! store.latest_policy(30)?;       // 最近 N 条（ts 倒序）
//! store.policy_by_category(Category::Policy, 20)?;
//! store.policy_by_tag("货币政策", 20)?;
//! store.policy_by_stock("600519", 20)?;  // 代码归一化后整词匹配
//! let rep = qrealtime::sync_policy_once(&store, &client, 30);  // 采集一轮政策并落库
//!
//! // 财经日历（t31）：交易日历（本地 parquet）+ 东财数据中心 5 类事件（并发 + 错误隔离）
//! qrealtime::fetch_trade_calendar()?;            // Vec<TradeDay>（date/is_open/prev_open/next_open）
//! qrealtime::calendar::is_trading_date(&days, "2026-12-28");
//! let snap = qrealtime::fetch_calendar("2026-12-01", "2026-12-31"); // CalendarSnapshot
//! snap.ok(); snap.total();
//! for day in snap.days() { /* CalendarDay { date, econ, ipos, unlocks, earnings, dividends } */ }
//! snap.day("2026-12-31").earnings;  // Vec<CalendarEvent { title, detail, tag, .. }>
//! qrealtime::fetch_econ_calendar("2026-12-28", "2027-01-05")?; // 单类抓取（另有 ipo/unlocks/earnings/dividends）
//! ```
//!
//! 详细接口实测记录见 crate 内 `README.md`；`time` 模块提供北京时间、交易日/交易时段判断
//! （09:15–15:05 工作日，含 2026 年节假日表）。
//!
//! 设计约束：抓取带超时（默认 5s）、UA、重试 2 次（指数退避）、错误隔离（单源失败自动降级/跳过）；
//! 解析函数为纯函数，单元测试用 `tests/data/` 固定样例，不依赖网络。

#![forbid(unsafe_code)]

pub mod board;
pub mod calendar;
pub mod crypto;
pub mod daily;
pub mod classify;
pub mod http;
pub mod market_snapshot;
pub mod model;
pub mod news;
pub mod policy;
pub mod quotes;
pub mod store;
pub mod time;

pub use classify::{
    classify_category, classify_item, extract_tags, match_stocks, score_importance, score_sentiment,
    Category, Classification, CATEGORIES, MAX_TAGS,
};
pub use http::{HttpClient, HttpConfig};
pub use market_snapshot::{
    fetch_market_snapshot, fetch_market_snapshot_with, fetch_market_snapshot_with_concurrency,
    format_snapshot_trade_time, normalize_snapshot_code, parse_em_snapshot_page,
    parse_sina_snapshot_page, parse_sina_snapshot_count, MarketSnapshot, MarketSnapshotRow,
    SINA_SNAPSHOT_CONCURRENCY,
};
pub use calendar::{
    fetch_calendar, fetch_calendar_with, fetch_dividends, fetch_earnings_appoints,
    fetch_econ_calendar, fetch_ipo_applies, fetch_trade_calendar, fetch_trade_calendar_from,
    fetch_unlocks, CalendarDay, CalendarEvent, CalendarKind, CalendarSnapshot, DividendEvent,
    EarningsAppoint, EconEvent, IpoApply, TradeDay, UnlockEvent,
};
pub use daily::{
    active_stock_symbols, backfill_kline, backfill_snapshot, check_freshness, read_spare_range,
    spare_latest_date, DailyFreshness, FreshnessState, SpareBar,
};
pub use model::{content_hash, default_watchlist, normalize_code, NewsItem, Quote, DEFAULT_WATCHLIST};
pub use news::{
    fetch_news, fetch_news_from, fetch_news_with, parse_cls, parse_eastmoney_news, parse_sina_news,
    NewsSource, NEWS_SOURCES,
};
pub use policy::{
    dedupe_policy, fetch_policy, fetch_policy_from, fetch_policy_with, parse_csrc_list,
    parse_csrc_policy_list, parse_eastmoney_policy, parse_govcn_policy, parse_mof_list,
    parse_ndrc_list, parse_pbc_list, parse_sse_list, parse_szse_list, PolicyItem, PolicySource,
    POLICY_SOURCES,
};
pub use quotes::{
    fetch_quotes, fetch_quotes_from, fetch_quotes_with, parse_eastmoney, parse_sina, parse_tencent,
    QuoteSource, QUOTE_SOURCE_CHAIN,
};
pub use store::{default_realtime_db_path, RealtimeStore};
pub use time::{is_trading_day, is_trading_session, market_session};

/// 一轮采集的结果摘要（`sync_once` 返回）。
#[derive(Debug, Default, Clone)]
pub struct SyncReport {
    /// 本次抓取到的行情条数。
    pub quotes_fetched: usize,
    /// 成功写入实时库的行情行数（覆盖更新也计数）。
    pub quotes_written: usize,
    /// 本次抓取到的新闻条数（已去重）。
    pub news_fetched: usize,
    /// 新增写入实时库的新闻行数（重复 hash 不计）。
    pub news_written: usize,
    /// 行情链路错误（若有；不影响新闻写入）。
    pub quotes_error: Option<String>,
    /// 新闻链路错误（若有；不影响行情写入）。
    pub news_error: Option<String>,
}

impl SyncReport {
    /// 是否两条链路都成功。
    pub fn ok(&self) -> bool {
        self.quotes_error.is_none() && self.news_error.is_none()
    }
}

/// 一轮政策采集的结果摘要（`sync_policy_once` 返回）。
#[derive(Debug, Default, Clone)]
pub struct PolicySyncReport {
    /// 本次抓取到的政策资讯条数（已去重）。
    pub fetched: usize,
    /// 新增写入实时库的政策行数（重复 hash 不计）。
    pub written: usize,
    /// 抓取或写入错误（若有）。
    pub error: Option<String>,
}

impl PolicySyncReport {
    /// 是否成功（无错误）。
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
}

/// 采集一轮政策资讯 → 增量写入 `store`（错误不 panic，记录在 `PolicySyncReport::error`）。
pub fn sync_policy_once(store: &RealtimeStore, client: &HttpClient, limit: usize) -> PolicySyncReport {
    let mut rep = PolicySyncReport::default();
    match fetch_policy_with(client, limit) {
        Ok(items) => {
            rep.fetched = items.len();
            match store.insert_policy(&items) {
                Ok(n) => rep.written = n,
                Err(e) => rep.error = Some(format!("写入政策失败: {e:#}")),
            }
        }
        Err(e) => rep.error = Some(format!("抓取政策失败: {e:#}")),
    }
    rep
}

/// 采集一轮：批量行情 + 实时新闻 → 增量写入 `store`。行情与新闻错误互相隔离。
pub fn sync_once(
    store: &RealtimeStore,
    client: &HttpClient,
    codes: &[String],
    news_limit: usize,
) -> SyncReport {
    let mut rep = SyncReport::default();

    match fetch_quotes_with(client, codes) {
        Ok(quotes) => {
            rep.quotes_fetched = quotes.len();
            match store.upsert_quotes(&quotes) {
                Ok(n) => rep.quotes_written = n,
                Err(e) => rep.quotes_error = Some(format!("写入行情失败: {e:#}")),
            }
        }
        Err(e) => rep.quotes_error = Some(format!("抓取行情失败: {e:#}")),
    }

    match fetch_news_with(client, news_limit) {
        Ok(items) => {
            rep.news_fetched = items.len();
            match store.insert_news(&items) {
                Ok(n) => rep.news_written = n,
                Err(e) => rep.news_error = Some(format!("写入新闻失败: {e:#}")),
            }
        }
        Err(e) => rep.news_error = Some(format!("抓取新闻失败: {e:#}")),
    }

    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_report_ok_flag() {
        let mut r = SyncReport::default();
        assert!(r.ok());
        r.news_error = Some("x".into());
        assert!(!r.ok());
    }

    #[test]
    fn default_watchlist_is_re_exported() {
        let codes = default_watchlist();
        assert!(codes.contains(&"000300.SH".to_string()));
        assert!(codes.contains(&"399006.SZ".to_string()));
        assert_eq!(codes.len(), DEFAULT_WATCHLIST.len());
    }

    #[test]
    fn policy_sync_report_ok_flag() {
        let mut r = PolicySyncReport::default();
        assert!(r.ok());
        r.error = Some("x".into());
        assert!(!r.ok());
    }

    #[test]
    fn policy_and_classify_are_re_exported() {
        let c = classify_item("govcn", "国务院常务会议研究部署", "");
        assert_eq!(c.category, Category::Policy);
        assert!(POLICY_SOURCES.contains(&PolicySource::GovCn));
        assert!(CATEGORIES.contains(&Category::Macro));
        assert_eq!(MAX_TAGS, 5);
        // sync_policy_once 在网络不可用（1ms 超时、0 重试）时不 panic：错误被记录在报告中
        let client = HttpClient::new(HttpConfig {
            timeout: std::time::Duration::from_millis(1),
            retries: 0,
            backoff: std::time::Duration::from_millis(1),
            ..HttpConfig::default()
        })
        .unwrap();
        let store = RealtimeStore::open_in_memory().unwrap();
        let rep = sync_policy_once(&store, &client, 5);
        assert!(!rep.ok());
        assert_eq!(rep.fetched, 0);
        assert_eq!(rep.written, 0);
        assert_eq!(store.policy_count().unwrap(), 0);
    }
}
