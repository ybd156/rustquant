//! 财经日历（t31）：交易日历（本地 parquet）+ 东方财富数据中心 5 类事件。
//!
//! 数据源与 2026-12-28 10:1x–10:2x 北京时间实测（fixture 见 `crates/qrealtime/tests/data/calendar_*`）：
//!
//! | 类别 | 东财 `reportName` | 日期字段 | 实测（2026-12-28 ~ 2027-01-05，必要时外扩） |
//! |------|-------------------|----------|--------------------------------------------|
//! | 财经日历 | `RPT_CPH_FECALENDAR` | `START_DATE` | 72 条（含 04:30 / 16:30 / 23:00 等分时事件） |
//! | 新股申购 | `RPTA_APP_IPOAPPLY` | `APPLY_DATE` | 5 条（2026-12-22 ~ 12-31 申购） |
//! | 限售解禁 | `RPT_LIFT_STAGE` | `FREE_DATE` | 75 条（2026-12-28 ~ 2027-01-08） |
//! | 财报预约 | `RPT_PUBLIC_BS_APPOIN` | `APPOINT_PUBLISH_DATE` | 1 条（奥精医疗 2026 三季报 延后至 12-31） |
//! | 分红送转 | `RPT_SHAREBONUS_DET` | `EX_DIVIDEND_DATE` | 16 条（12-28 ~ 2027-01-06） |
//!
//! 接口：`https://datacenter-web.eastmoney.com/api/data/v1/get?reportName=..&columns=ALL&pageNumber=..&pageSize=100&sortColumns=..&sortTypes=1&filter=..&source=WEB&client=WEB`，
//! 需带 `Referer: https://data.eastmoney.com/` 与浏览器 UA（`HttpClient` 默认带 UA / 超时 / 重试）。
//!
//! 实测要点：
//! - `filter` 必须 URL 编码，形式 `(FIELD>='2026-12-28 00:00:00')(FIELD<='2027-01-05 23:59:59')`；
//!   **上界必须带 `23:59:59`**：只写 `<= '2026-12-28'` 会把当天 04:30 等分时记录过滤掉（实测 3 条 vs 9 条）；
//! - 空结果不是 HTTP 错误：返回 `{"result":null,"success":false,"code":9201,"message":"返回数据为空"}`，
//!   解析为 `Ok(vec![])`；其它 `success=false` 才是错误。实测偶发一次 9201（重试即恢复），故 9201 时重试 1 次；
//! - 响应字段有的是数字有的是字符串（`BATCH_HOLDER_NUM: 1`、`ISSUE_STATE: "1"`、`IS_PUBLISH: "0"`），解析时都兼容；
//! - 单位（东财原始口径，未换算）：`CURRENT_FREE_SHARES` 万股、`LIFT_MARKET_CAP` 万元、`ISSUE_NUM` 万股、
//!   `ONLINE_APPLY_UPPER` 股、`PRETAX_BONUS_RMB` 元/10 股、`DIVIDENT_RATIO` 为小数（0.0044 = 0.44%）；
//! - 交易日历直接读本地 parquet `reference/trade_calendar.parquet`（列 `date, is_open, prev_open, next_open`），
//!   经 `qcore::resolve_data_root(None)` 定位数据根（`RUSTQUANT_DATA_ROOT` / cwd 向上查找），用 DuckDB `read_parquet` 读取。
//!
//! 约定：公开函数失败返回 `Err(String)`，不 panic；`fetch_calendar` 并发抓 5 源并做错误隔离（`CalendarSnapshot::errors`）；
//! `CalendarSnapshot::days()` 按日期分组（升序）映射为可直接渲染的 `CalendarDay` / `CalendarEvent`（title / detail / tag）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::{parallel_map, HttpClient};
use crate::time::{beijing_parts, now_unix};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 交易日历相对数据根的路径。
pub const TRADE_CALENDAR_RELPATH: &str = "reference/trade_calendar.parquet";

/// 东财数据中心统一查询入口。
pub const EM_DATACENTER_URL: &str = "https://datacenter-web.eastmoney.com/api/data/v1/get";
const EM_REFERER: &str = "https://data.eastmoney.com/";

/// 财经日历（宏观/事件）。
pub const REPORT_ECON: &str = "RPT_CPH_FECALENDAR";
/// 新股申购。
pub const REPORT_IPO: &str = "RPTA_APP_IPOAPPLY";
/// 限售解禁。
pub const REPORT_UNLOCK: &str = "RPT_LIFT_STAGE";
/// 财报预约披露。
pub const REPORT_EARNINGS: &str = "RPT_PUBLIC_BS_APPOIN";
/// 分红送转。
pub const REPORT_DIVIDEND: &str = "RPT_SHAREBONUS_DET";

/// 东财每页条数（实测 100 稳定）。
pub const EM_PAGE_SIZE: usize = 100;
/// 单个数据源最多翻页数（防御性上限：100 × 20 = 2000 行）。
pub const EM_MAX_PAGES: usize = 20;
/// 单个数据源默认最多返回行数。
pub const EM_MAX_ROWS: usize = 1000;
/// 东财「返回数据为空」业务码。
pub const EM_EMPTY_CODE: i64 = 9201;

// ---------------------------------------------------------------------------
// 交易日历（本地 parquet）
// ---------------------------------------------------------------------------

/// 一个自然日的交易日历信息（`is_open=false` 为非交易日）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeDay {
    /// 日期 `YYYY-MM-DD`。
    pub date: String,
    /// 是否交易日。
    pub is_open: bool,
    /// 上一个交易日 `YYYY-MM-DD`（可能为空）。
    pub prev_open: String,
    /// 下一个交易日 `YYYY-MM-DD`（可能为空）。
    pub next_open: String,
}

/// 解析本地交易日历 parquet 的绝对路径（数据根来自 `qcore::resolve_data_root(None)`）。
pub fn resolve_trade_calendar_path() -> Result<PathBuf, String> {
    let res = qcore::resolve_data_root(None);
    let p = res.path.join(TRADE_CALENDAR_RELPATH);
    if p.is_file() {
        return Ok(p);
    }
    Err(format!(
        "未找到交易日历 {}（数据根: {}，来源: {}，已查找: {}）",
        p.display(),
        res.path.display(),
        res.source,
        res.searched.join("; ")
    ))
}

/// 读取本地交易日历（自动定位数据根）。
pub fn fetch_trade_calendar() -> Result<Vec<TradeDay>, String> {
    let path = resolve_trade_calendar_path()?;
    fetch_trade_calendar_from(&path)
}

/// 从指定 parquet 路径读取交易日历（按日期升序）。
///
/// 列：`date`(DATE) / `is_open`(BOOLEAN) / `prev_open`(DATE, 可空) / `next_open`(DATE, 可空)；
/// 用 DuckDB `read_parquet` 读取，不依赖 qdata crate。
pub fn fetch_trade_calendar_from(parquet: &Path) -> Result<Vec<TradeDay>, String> {
    if !parquet.is_file() {
        return Err(format!("交易日历文件不存在: {}", parquet.display()));
    }
    let conn = duckdb::Connection::open_in_memory()
        .map_err(|e| format!("打开 DuckDB 内存库失败: {e}"))?;
    let escaped = parquet.to_string_lossy().replace('\'', "''");
    let sql = format!(
        "SELECT CAST(date AS VARCHAR), CAST(is_open AS BOOLEAN), \
                CAST(prev_open AS VARCHAR), CAST(next_open AS VARCHAR) \
         FROM read_parquet('{escaped}') ORDER BY 1"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("准备交易日历查询失败: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(TradeDay {
                date: row.get::<_, Option<String>>(0)?.unwrap_or_default(),
                is_open: row.get::<_, Option<bool>>(1)?.unwrap_or(false),
                prev_open: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                next_open: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            })
        })
        .map_err(|e| format!("查询交易日历失败: {e}"))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| format!("读取交易日历行失败: {e}"))?);
    }
    if out.is_empty() {
        return Err(format!("交易日历为空: {}", parquet.display()));
    }
    Ok(out)
}

/// 给定交易日历，判断 `date`（`YYYY-MM-DD`）是否交易日（日历中 `is_open=true`）。
pub fn is_trading_date(days: &[TradeDay], date: &str) -> bool {
    days.iter().any(|d| d.date == date && d.is_open)
}

/// 给定交易日历，返回 `date`（含）之前最近的一个交易日（`YYYY-MM-DD`）。
pub fn latest_trading_date(days: &[TradeDay], date: &str) -> Option<String> {
    days.iter()
        .filter(|d| d.is_open && d.date.as_str() <= date)
        .map(|d| d.date.clone())
        .max()
}

// ---------------------------------------------------------------------------
// 结构：5 类事件
// ---------------------------------------------------------------------------

/// 财经日历事件（东财 `RPT_CPH_FECALENDAR`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EconEvent {
    /// 东财事件编码 `FE_CODE`。
    pub id: String,
    /// 事件日期 `YYYY-MM-DD`（取自 `START_DATE`）。
    pub date: String,
    /// 事件时间 `HH:MM`（`START_DATE` 为 00:00:00 时为空串）。
    pub time: String,
    /// 原始 `START_DATE`（`YYYY-MM-DD HH:MM:SS`）。
    pub start: String,
    /// 原始 `END_DATE`（可空）。
    pub end: String,
    /// 事件类型 `FE_TYPE`（如「经济数据」「行业会议」；非数据类事件可能为空）。
    pub kind: String,
    /// 国家/地区 `CITY`（如「中国」「美国」；可空）。
    pub city: String,
    /// 标题 `FE_NAME`。
    pub title: String,
    /// 内容/说明 `CONTENT`（可空）。
    pub content: String,
}

/// 新股申购（东财 `RPTA_APP_IPOAPPLY`，按 `APPLY_DATE` 申购日）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IpoApply {
    /// 证券代码（如 `920313`）。
    pub code: String,
    /// 证券简称（如「九目化学」）。
    pub name: String,
    /// 申购代码（沪市常与证券代码不同，如 603295 → 732295）。
    pub apply_code: String,
    /// 申购日 `YYYY-MM-DD`。
    pub apply_date: String,
    /// 上市日 `YYYY-MM-DD`（未上市为空串）。
    pub listing_date: String,
    /// 发行价（元/股；未定价为 `None`）。
    pub issue_price: Option<f64>,
    /// 申购上限（股，东财 `ONLINE_APPLY_UPPER` 原值）。
    pub online_apply_upper: Option<f64>,
    /// 发行数量（万股，东财 `ISSUE_NUM` 原值）。
    pub issue_num: Option<f64>,
    /// 所属行业（可空）。
    pub industry: String,
    /// 市场（`MARKET_TYPE_NEW`，如「北交所」「深交所其他」「上交所其他」）。
    pub market: String,
    /// 发行状态 `ISSUE_STATE`（可空）。
    pub issue_state: String,
}

/// 限售解禁（东财 `RPT_LIFT_STAGE`，按 `FREE_DATE` 解禁日）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UnlockEvent {
    /// 证券代码。
    pub code: String,
    /// 证券简称。
    pub name: String,
    /// 解禁日 `YYYY-MM-DD`。
    pub free_date: String,
    /// 本次解禁数量（万股，`CURRENT_FREE_SHARES` 原值）。
    pub free_shares: f64,
    /// 解禁市值（万元，`LIFT_MARKET_CAP` 原值）。
    pub lift_market_cap: f64,
    /// 限售股份类型（如「首发原股东限售股份」「股权激励限售股份」）。
    pub shares_type: String,
    /// 解禁前 20 日涨跌幅（%，东财原值，可空）。
    pub b20_adjchrate: Option<f64>,
    /// 解禁后 20 日涨跌幅（%，东财原值，可空）。
    pub a20_adjchrate: Option<f64>,
    /// 解禁股数占比（东财 `FREE_RATIO` 原始数值）。
    pub free_ratio: Option<f64>,
    /// 解禁股数占总股本比（东财 `TOTAL_RATIO` 原始数值）。
    pub total_ratio: Option<f64>,
    /// 涉及股东户数（`BATCH_HOLDER_NUM`）。
    pub holder_num: Option<u32>,
    /// 市场代码（`MARKET_TYPE`，如 `sh` / `cyb` / `kcb` / `bj`）。
    pub market: String,
}

/// 财报预约披露（东财 `RPT_PUBLIC_BS_APPOIN`，按 `APPOINT_PUBLISH_DATE` 预约披露日）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EarningsAppoint {
    /// 证券代码。
    pub code: String,
    /// 证券简称。
    pub name: String,
    /// 报告名称（`REPORT_TYPE_NAME`，如「2026年 三季报」）。
    pub report_name: String,
    /// 报告期 `YYYY-MM-DD`（如 2026-09-30）。
    pub report_date: String,
    /// 预约披露日 `YYYY-MM-DD`。
    pub appoint_date: String,
    /// 首次预约披露日 `YYYY-MM-DD`。
    pub first_appoint_date: String,
    /// 实际披露日 `YYYY-MM-DD`（未披露为空串）。
    pub actual_date: String,
    /// 是否已披露（`IS_PUBLISH == "1"`）。
    pub published: bool,
    /// 预约变更（`APPOINT_CHANGE`，如「延后」「提前」；无变更为空串）。
    pub change: String,
    /// 变更天数（`APPOINT_CHANGE_DAYS`）。
    pub change_days: Option<f64>,
    /// 报告季度代码（`QUARTER`，如 `2026q3`）。
    pub quarter: String,
    /// 所属板块（`BOARD_NAME`，如「医疗器械」）。
    pub board: String,
}

/// 分红送转（东财 `RPT_SHAREBONUS_DET`，按 `EX_DIVIDEND_DATE` 除权除息日）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DividendEvent {
    /// 证券代码。
    pub code: String,
    /// 证券简称。
    pub name: String,
    /// 除权除息日 `YYYY-MM-DD`。
    pub ex_date: String,
    /// 股权登记日 `YYYY-MM-DD`。
    pub record_date: String,
    /// 预案公告日 `YYYY-MM-DD`（`PLAN_NOTICE_DATE`）。
    pub plan_notice_date: String,
    /// 实施公告日 `YYYY-MM-DD`（`NOTICE_DATE`）。
    pub notice_date: String,
    /// 报告期 `YYYY-MM-DD`（`REPORT_DATE`）。
    pub report_date: String,
    /// 送转合计（每 10 股，`BONUS_IT_RATIO`）。
    pub bonus_it_ratio: Option<f64>,
    /// 送股（每 10 股，`BONUS_RATIO`）。
    pub bonus_ratio: Option<f64>,
    /// 转增（每 10 股，`IT_RATIO`）。
    pub it_ratio: Option<f64>,
    /// 税前派息（元/10 股，`PRETAX_BONUS_RMB`）。
    pub cash_rmb: Option<f64>,
    /// 股息率（小数，`DIVIDENT_RATIO`，0.0044 = 0.44%）。
    pub dividend_ratio: Option<f64>,
    /// 分配进度（`ASSIGN_PROGRESS`，如「实施分配」）。
    pub progress: String,
    /// 分配预案描述（`IMPL_PLAN_PROFILE`，如「10派0.24元(含税,扣税后0.216元)」）。
    pub plan: String,
}

// ---------------------------------------------------------------------------
// 统一视图：按日期分组、可直接渲染的事件
// ---------------------------------------------------------------------------

/// 日历事件类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CalendarKind {
    /// 财经事件（宏观数据 / 会议 / 讲话）。
    Econ,
    /// 新股申购。
    Ipo,
    /// 限售解禁。
    Unlock,
    /// 财报预约披露。
    Earnings,
    /// 分红送转（除权除息）。
    Dividend,
}

impl CalendarKind {
    /// 全部类别（固定顺序）。
    pub const ALL: [CalendarKind; 5] = [
        CalendarKind::Econ,
        CalendarKind::Ipo,
        CalendarKind::Unlock,
        CalendarKind::Earnings,
        CalendarKind::Dividend,
    ];

    /// 机器名（`econ` / `ipo` / `unlock` / `earnings` / `dividend`）。
    pub fn name(self) -> &'static str {
        match self {
            CalendarKind::Econ => "econ",
            CalendarKind::Ipo => "ipo",
            CalendarKind::Unlock => "unlock",
            CalendarKind::Earnings => "earnings",
            CalendarKind::Dividend => "dividend",
        }
    }

    /// 中文标签。
    pub fn label(self) -> &'static str {
        match self {
            CalendarKind::Econ => "财经事件",
            CalendarKind::Ipo => "新股申购",
            CalendarKind::Unlock => "限售解禁",
            CalendarKind::Earnings => "财报预约",
            CalendarKind::Dividend => "分红除权",
        }
    }
}

/// 一条可直接渲染的日历事件（映射到桌面端 `EventItem { title, detail, tag }` 及日期/类别）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    /// 类别。
    pub kind: Option<CalendarKind>,
    /// 所属日期 `YYYY-MM-DD`。
    pub date: String,
    /// 关联证券代码（财经事件为空串）。
    pub code: String,
    /// 标题（一行）。
    pub title: String,
    /// 详情（用 ` · ` 连接的关键字段）。
    pub detail: String,
    /// 短标签（chip）。
    pub tag: String,
}

impl CalendarEvent {
    /// 类别名（`CalendarKind::name`；`kind=None` 时为 `""`）。
    pub fn kind_name(&self) -> &'static str {
        self.kind.map(|k| k.name()).unwrap_or("")
    }
}

/// 某一天的全部日历事件（按类别分组）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDay {
    /// 日期 `YYYY-MM-DD`。
    pub date: String,
    /// 财经事件。
    pub econ: Vec<CalendarEvent>,
    /// 新股申购。
    pub ipos: Vec<CalendarEvent>,
    /// 限售解禁。
    pub unlocks: Vec<CalendarEvent>,
    /// 财报预约。
    pub earnings: Vec<CalendarEvent>,
    /// 分红除权。
    pub dividends: Vec<CalendarEvent>,
}

impl CalendarDay {
    /// 新建某一天的空事件集合。
    pub fn new(date: &str) -> Self {
        Self {
            date: date.to_string(),
            ..Self::default()
        }
    }

    /// 当日事件总数（5 类之和）。
    pub fn total(&self) -> usize {
        self.econ.len()
            + self.ipos.len()
            + self.unlocks.len()
            + self.earnings.len()
            + self.dividends.len()
    }

    /// 当日全部事件（固定顺序：财经事件 → 新股申购 → 限售解禁 → 财报预约 → 分红除权）。
    pub fn all(&self) -> Vec<&CalendarEvent> {
        let mut out = Vec::with_capacity(self.total());
        out.extend(self.econ.iter());
        out.extend(self.ipos.iter());
        out.extend(self.unlocks.iter());
        out.extend(self.earnings.iter());
        out.extend(self.dividends.iter());
        out
    }
}

// ---------------------------------------------------------------------------
// 东财数据中心通用抓取
// ---------------------------------------------------------------------------

/// 东财分页响应（已解析）。
#[derive(Debug, Default)]
struct EmPage {
    rows: Vec<Value>,
    pages: usize,
    count: usize,
}

fn val_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn val_f64(v: &Value, key: &str) -> Option<f64> {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        _ => None,
    }
}

fn val_u32(v: &Value, key: &str) -> Option<u32> {
    val_f64(v, key).map(|x| x.max(0.0).round() as u32)
}

fn val_bool(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Some(Value::String(s)) => {
            let t = s.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        }
        _ => false,
    }
}

/// 取日期时间串的前 10 位（`YYYY-MM-DD`）；不合法返回空串。
fn date_part(dt: &str) -> String {
    let s: String = dt.trim().chars().take(10).collect();
    if valid_ymd(&s) {
        s
    } else {
        String::new()
    }
}

/// 取日期时间串的时间部分 `HH:MM`；`00:00` 或缺失返回空串。
fn time_part(dt: &str) -> String {
    let t: String = dt.trim().chars().skip(11).take(5).collect();
    let b = t.as_bytes();
    if b.len() == 5
        && b[2] == b':'
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && t != "00:00"
    {
        t
    } else {
        String::new()
    }
}

/// 校验 `YYYY-MM-DD`（只做格式与范围校验：月 1..=12、日 1..=31）。
fn valid_ymd(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(|c| c.is_ascii_digit());
    if !(digits(0..4) && digits(5..7) && digits(8..10)) {
        return false;
    }
    let m = u32::from(b[5] - b'0') * 10 + u32::from(b[6] - b'0');
    let d = u32::from(b[8] - b'0') * 10 + u32::from(b[9] - b'0');
    (1..=12).contains(&m) && (1..=31).contains(&d)
}

/// 规范化日期边界：`YYYY-MM-DD` 补全为 `00:00:00` / `23:59:59`，已带时间则原样校验后返回。
fn normalize_bound(raw: &str, is_end: bool) -> Result<String, String> {
    let t = raw.trim();
    if t.len() == 10 {
        if !valid_ymd(t) {
            return Err(format!("日期格式无效（应为 YYYY-MM-DD）: {raw}"));
        }
        return Ok(if is_end {
            format!("{t} 23:59:59")
        } else {
            format!("{t} 00:00:00")
        });
    }
    if t.len() == 19 && t.is_ascii() {
        let (d, tm) = t.split_at(10);
        let tb = tm.as_bytes();
        let ok_t = tm.len() == 9
            && tb[0] == b' '
            && tb[3] == b':'
            && tb[6] == b':'
            && [1usize, 2, 4, 5, 7, 8].iter().all(|&i| tb[i].is_ascii_digit());
        if ok_t && valid_ymd(d) {
            return Ok(t.to_string());
        }
        return Err(format!("日期时间格式无效（应为 YYYY-MM-DD HH:MM:SS）: {raw}"));
    }
    Err(format!(
        "日期格式无效（应为 YYYY-MM-DD 或 YYYY-MM-DD HH:MM:SS）: {raw}"
    ))
}

/// 构造东财 `filter`：`(FIELD>='start 00:00:00')(FIELD<='end 23:59:59')`。
///
/// 上界必须带 `23:59:59`，否则当天分时记录会被过滤掉（实测 2026-12-28 仅 00:00 的 3 条 vs 全天 9 条）。
fn range_filter(field: &str, start: &str, end: &str) -> Result<String, String> {
    let s = normalize_bound(start, false)?;
    let e = normalize_bound(end, true)?;
    if s > e {
        return Err(format!("日期范围无效：开始 {start} 晚于结束 {end}"));
    }
    Ok(format!("({field}>='{s}')({field}<='{e}')"))
}

/// 百分号编码（仅保留 RFC 3986 unreserved：`A-Za-z0-9-_.~`）。
fn encode_query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for &b in s.as_bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 构造东财数据中心查询 URL。
fn em_url(
    report: &str,
    filter: &str,
    sort_col: &str,
    ascending: bool,
    page: usize,
    page_size: usize,
) -> String {
    format!(
        "{EM_DATACENTER_URL}?reportName={report}&columns=ALL&pageNumber={page}&pageSize={page_size}\
         &sortColumns={sort_col}&sortTypes={}&filter={}&source=WEB&client=WEB",
        if ascending { 1 } else { -1 },
        encode_query_value(filter)
    )
}

/// 解析东财数据中心响应。
///
/// - `success=true` → 取 `result.data`（`result=null` 视为空页）；
/// - `success=false` 且 `code=9201`（或 message 含「为空」）→ 空页 `Ok`；
/// - 其它 `success=false` → `Err("东财接口错误 code=.. message=..")`。
fn parse_em_page(body: &str) -> Result<EmPage, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("东财响应不是合法 JSON: {e}"))?;
    let success = v.get("success").and_then(|x| x.as_bool()).unwrap_or(false);
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
    let message = v
        .get("message")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    if success {
        let res = v.get("result");
        let rows = res
            .and_then(|r| r.get("data"))
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();
        let pages = res
            .and_then(|r| r.get("pages"))
            .and_then(|p| p.as_u64())
            .unwrap_or(0) as usize;
        let count = res
            .and_then(|r| r.get("count"))
            .and_then(|c| c.as_u64())
            .unwrap_or(0) as usize;
        return Ok(EmPage {
            rows,
            pages,
            count,
        });
    }
    if code == EM_EMPTY_CODE || message.contains("为空") || message.contains("没有找到") {
        return Ok(EmPage::default());
    }
    Err(format!(
        "东财接口错误 code={code} message={message}（report 响应 success=false）"
    ))
}

/// 抓取东财一页；网络错误、非空错误码、或「空结果」首轮均重试 1 次（实测偶发 9201，重试即恢复）。
fn fetch_em_page(
    client: &HttpClient,
    report: &str,
    filter: &str,
    sort_col: &str,
    ascending: bool,
    page: usize,
) -> Result<EmPage> {
    let url = em_url(report, filter, sort_col, ascending, page, EM_PAGE_SIZE);
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..2 {
        match client.get_text(&url, &[("Referer", EM_REFERER)]) {
            Ok(body) => match parse_em_page(&body) {
                Ok(p) => {
                    if p.rows.is_empty() && p.count == 0 && attempt == 0 {
                        std::thread::sleep(Duration::from_millis(150));
                        continue;
                    }
                    return Ok(p);
                }
                Err(e) => {
                    last_err = Some(anyhow!(e));
                }
            },
            Err(e) => {
                last_err = Some(e);
            }
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("东财请求失败: {report}")))
}

/// 翻页抓取东财行数据（最多 `EM_MAX_PAGES` 页、`max_rows` 行）。
fn fetch_em_rows(
    client: &HttpClient,
    report: &str,
    filter: &str,
    sort_col: &str,
    ascending: bool,
    max_rows: usize,
) -> Result<Vec<Value>> {
    let cap = max_rows.max(1);
    let mut out: Vec<Value> = Vec::new();
    let mut page = 1usize;
    loop {
        let p = fetch_em_page(client, report, filter, sort_col, ascending, page)?;
        out.extend(p.rows);
        if out.len() >= cap {
            out.truncate(cap);
            break;
        }
        if p.pages == 0 || page >= p.pages || page >= EM_MAX_PAGES {
            break;
        }
        page += 1;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 解析（纯函数）
// ---------------------------------------------------------------------------

fn econ_from_row(v: &Value) -> EconEvent {
    let start = val_str(v, "START_DATE");
    EconEvent {
        id: val_str(v, "FE_CODE"),
        date: date_part(&start),
        time: time_part(&start),
        start,
        end: val_str(v, "END_DATE"),
        kind: val_str(v, "FE_TYPE"),
        city: val_str(v, "CITY"),
        title: val_str(v, "FE_NAME"),
        content: val_str(v, "CONTENT"),
    }
}

fn ipo_from_row(v: &Value) -> IpoApply {
    IpoApply {
        code: val_str(v, "SECURITY_CODE"),
        name: val_str(v, "SECURITY_NAME_ABBR"),
        apply_code: val_str(v, "APPLY_CODE"),
        apply_date: date_part(&val_str(v, "APPLY_DATE")),
        listing_date: date_part(&val_str(v, "LISTING_DATE")),
        issue_price: val_f64(v, "ISSUE_PRICE"),
        online_apply_upper: val_f64(v, "ONLINE_APPLY_UPPER"),
        issue_num: val_f64(v, "ISSUE_NUM"),
        industry: val_str(v, "INDUSTRY_NAME"),
        market: val_str(v, "MARKET_TYPE_NEW"),
        issue_state: val_str(v, "ISSUE_STATE"),
    }
}

fn unlock_from_row(v: &Value) -> UnlockEvent {
    UnlockEvent {
        code: val_str(v, "SECURITY_CODE"),
        name: val_str(v, "SECURITY_NAME_ABBR"),
        free_date: date_part(&val_str(v, "FREE_DATE")),
        free_shares: val_f64(v, "CURRENT_FREE_SHARES").unwrap_or(0.0),
        lift_market_cap: val_f64(v, "LIFT_MARKET_CAP").unwrap_or(0.0),
        shares_type: val_str(v, "FREE_SHARES_TYPE"),
        b20_adjchrate: val_f64(v, "B20_ADJCHRATE"),
        a20_adjchrate: val_f64(v, "A20_ADJCHRATE"),
        free_ratio: val_f64(v, "FREE_RATIO"),
        total_ratio: val_f64(v, "TOTAL_RATIO"),
        holder_num: val_u32(v, "BATCH_HOLDER_NUM"),
        market: val_str(v, "MARKET_TYPE"),
    }
}

fn earnings_from_row(v: &Value) -> EarningsAppoint {
    EarningsAppoint {
        code: val_str(v, "SECURITY_CODE"),
        name: val_str(v, "SECURITY_NAME_ABBR"),
        report_name: val_str(v, "REPORT_TYPE_NAME"),
        report_date: date_part(&val_str(v, "REPORT_DATE")),
        appoint_date: date_part(&val_str(v, "APPOINT_PUBLISH_DATE")),
        first_appoint_date: date_part(&val_str(v, "FIRST_APPOINT_DATE")),
        actual_date: date_part(&val_str(v, "ACTUAL_PUBLISH_DATE")),
        published: val_bool(v, "IS_PUBLISH"),
        change: val_str(v, "APPOINT_CHANGE"),
        change_days: val_f64(v, "APPOINT_CHANGE_DAYS"),
        quarter: val_str(v, "QUARTER"),
        board: val_str(v, "BOARD_NAME"),
    }
}

fn dividend_from_row(v: &Value) -> DividendEvent {
    DividendEvent {
        code: val_str(v, "SECURITY_CODE"),
        name: val_str(v, "SECURITY_NAME_ABBR"),
        ex_date: date_part(&val_str(v, "EX_DIVIDEND_DATE")),
        record_date: date_part(&val_str(v, "EQUITY_RECORD_DATE")),
        plan_notice_date: date_part(&val_str(v, "PLAN_NOTICE_DATE")),
        notice_date: date_part(&val_str(v, "NOTICE_DATE")),
        report_date: date_part(&val_str(v, "REPORT_DATE")),
        bonus_it_ratio: val_f64(v, "BONUS_IT_RATIO"),
        bonus_ratio: val_f64(v, "BONUS_RATIO"),
        it_ratio: val_f64(v, "IT_RATIO"),
        cash_rmb: val_f64(v, "PRETAX_BONUS_RMB"),
        dividend_ratio: val_f64(v, "DIVIDENT_RATIO"),
        progress: val_str(v, "ASSIGN_PROGRESS"),
        plan: val_str(v, "IMPL_PLAN_PROFILE"),
    }
}

/// 解析财经日历响应（`RPT_CPH_FECALENDAR`）。
pub fn parse_econ_calendar(json: &str) -> Result<Vec<EconEvent>, String> {
    let page = parse_em_page(json)?;
    Ok(page.rows.iter().map(econ_from_row).collect())
}

/// 解析新股申购响应（`RPTA_APP_IPOAPPLY`）。
pub fn parse_ipo_applies(json: &str) -> Result<Vec<IpoApply>, String> {
    let page = parse_em_page(json)?;
    Ok(page.rows.iter().map(ipo_from_row).collect())
}

/// 解析限售解禁响应（`RPT_LIFT_STAGE`）。
pub fn parse_unlocks(json: &str) -> Result<Vec<UnlockEvent>, String> {
    let page = parse_em_page(json)?;
    Ok(page.rows.iter().map(unlock_from_row).collect())
}

/// 解析财报预约披露响应（`RPT_PUBLIC_BS_APPOIN`）。
pub fn parse_earnings_appoints(json: &str) -> Result<Vec<EarningsAppoint>, String> {
    let page = parse_em_page(json)?;
    Ok(page.rows.iter().map(earnings_from_row).collect())
}

/// 解析分红送转响应（`RPT_SHAREBONUS_DET`）。
pub fn parse_dividends(json: &str) -> Result<Vec<DividendEvent>, String> {
    let page = parse_em_page(json)?;
    Ok(page.rows.iter().map(dividend_from_row).collect())
}

// ---------------------------------------------------------------------------
// 事件 → 可渲染视图
// ---------------------------------------------------------------------------

/// 财经日历事件 → `CalendarEvent`（title=事件名，tag=类型或「事件」，detail=时间 · 地区 · 内容）。
pub fn econ_to_event(e: &EconEvent) -> CalendarEvent {
    let mut parts: Vec<String> = Vec::new();
    if !e.time.is_empty() {
        parts.push(e.time.clone());
    }
    if !e.city.is_empty() {
        parts.push(e.city.clone());
    }
    if !e.content.is_empty() {
        parts.push(e.content.clone());
    }
    CalendarEvent {
        kind: Some(CalendarKind::Econ),
        date: e.date.clone(),
        code: String::new(),
        title: e.title.clone(),
        detail: parts.join(" · "),
        tag: if e.kind.is_empty() {
            "事件".to_string()
        } else {
            e.kind.clone()
        },
    }
}

/// 新股申购 → `CalendarEvent`（title=`简称（代码）`，tag=「新股申购」）。
pub fn ipo_to_event(e: &IpoApply) -> CalendarEvent {
    let mut parts: Vec<String> = Vec::new();
    let apply_code = if e.apply_code.is_empty() {
        e.code.as_str()
    } else {
        e.apply_code.as_str()
    };
    parts.push(format!("申购代码 {apply_code}"));
    parts.push(match e.issue_price {
        Some(p) => format!("发行价 {p:.2} 元"),
        None => "发行价待定".to_string(),
    });
    if let Some(u) = e.online_apply_upper {
        parts.push(format!("申购上限 {:.2} 万股", u / 10000.0));
    }
    if let Some(n) = e.issue_num {
        parts.push(format!("发行 {n} 万股"));
    }
    if !e.market.is_empty() {
        parts.push(e.market.clone());
    }
    CalendarEvent {
        kind: Some(CalendarKind::Ipo),
        date: e.apply_date.clone(),
        code: e.code.clone(),
        title: format!("{}（{}）", e.name, e.code),
        detail: parts.join(" · "),
        tag: CalendarKind::Ipo.label().to_string(),
    }
}

/// 限售解禁 → `CalendarEvent`（title=`简称（代码）解禁`，tag=「限售解禁」）。
pub fn unlock_to_event(e: &UnlockEvent) -> CalendarEvent {
    let mut parts: Vec<String> = Vec::new();
    parts.push(format!("解禁 {:.2} 万股", e.free_shares));
    parts.push(format!("市值 {:.2} 亿元", e.lift_market_cap / 10000.0));
    if !e.shares_type.is_empty() {
        parts.push(e.shares_type.clone());
    }
    if let Some(n) = e.holder_num {
        if n > 0 {
            parts.push(format!("涉及 {n} 名股东"));
        }
    }
    if !e.market.is_empty() {
        parts.push(e.market.clone());
    }
    CalendarEvent {
        kind: Some(CalendarKind::Unlock),
        date: e.free_date.clone(),
        code: e.code.clone(),
        title: format!("{}（{}）解禁", e.name, e.code),
        detail: parts.join(" · "),
        tag: CalendarKind::Unlock.label().to_string(),
    }
}

/// 财报预约披露 → `CalendarEvent`（title=`简称（代码）报告名预约披露`，tag=「财报预约」）。
pub fn earnings_to_event(e: &EarningsAppoint) -> CalendarEvent {
    let mut parts: Vec<String> = Vec::new();
    parts.push(format!("预约披露日 {}", e.appoint_date));
    if !e.first_appoint_date.is_empty() && e.first_appoint_date != e.appoint_date {
        parts.push(format!("首次预约 {}", e.first_appoint_date));
    }
    if !e.report_date.is_empty() {
        parts.push(format!("报告期 {}", e.report_date));
    }
    if e.published {
        if e.actual_date.is_empty() {
            parts.push("已披露".to_string());
        } else {
            parts.push(format!("已披露 {}", e.actual_date));
        }
    } else {
        parts.push("未披露".to_string());
    }
    if !e.change.is_empty() {
        let mut c = format!("变更：{}", e.change);
        if let Some(d) = e.change_days {
            c.push_str(&format!(" {:.0} 天", d));
        }
        parts.push(c);
    }
    if !e.board.is_empty() {
        parts.push(e.board.clone());
    }
    let report_name: String = e.report_name.chars().filter(|c| !c.is_whitespace()).collect();
    CalendarEvent {
        kind: Some(CalendarKind::Earnings),
        date: e.appoint_date.clone(),
        code: e.code.clone(),
        title: format!("{}（{}）{}预约披露", e.name, e.code, report_name),
        detail: parts.join(" · "),
        tag: CalendarKind::Earnings.label().to_string(),
    }
}

/// 分红送转 → `CalendarEvent`（title=`简称（代码）预案描述`，tag=「分红除权」）。
pub fn dividend_to_event(e: &DividendEvent) -> CalendarEvent {
    let mut parts: Vec<String> = Vec::new();
    if !e.ex_date.is_empty() {
        parts.push(format!("除权除息日 {}", e.ex_date));
    }
    if !e.record_date.is_empty() {
        parts.push(format!("股权登记日 {}", e.record_date));
    }
    if !e.plan_notice_date.is_empty() {
        parts.push(format!("预案公告 {}", e.plan_notice_date));
    }
    if !e.progress.is_empty() {
        parts.push(e.progress.clone());
    }
    let plan = if e.plan.is_empty() {
        "分红送转".to_string()
    } else {
        e.plan.clone()
    };
    CalendarEvent {
        kind: Some(CalendarKind::Dividend),
        date: e.ex_date.clone(),
        code: e.code.clone(),
        title: format!("{}（{}）{}", e.name, e.code, plan),
        detail: parts.join(" · "),
        tag: CalendarKind::Dividend.label().to_string(),
    }
}

// ---------------------------------------------------------------------------
// 抓取：单类
// ---------------------------------------------------------------------------

/// 抓取财经日历事件（`START_DATE` 在 `[start, end]` 内，按时间升序）。
pub fn fetch_econ_calendar(start: &str, end: &str) -> Result<Vec<EconEvent>, String> {
    let client = HttpClient::default_client();
    fetch_econ_calendar_with(&client, start, end)
}

/// 同 [`fetch_econ_calendar`]，使用调用方提供的 `HttpClient`。
pub fn fetch_econ_calendar_with(
    client: &HttpClient,
    start: &str,
    end: &str,
) -> Result<Vec<EconEvent>, String> {
    let filter = range_filter("START_DATE", start, end)?;
    let rows = fetch_em_rows(client, REPORT_ECON, &filter, "START_DATE", true, EM_MAX_ROWS)
        .map_err(|e| format!("抓取财经日历失败: {e:#}"))?;
    Ok(rows.iter().map(econ_from_row).collect())
}

/// 抓取新股申购（`APPLY_DATE` 在 `[start, end]` 内，按申购日升序）。
pub fn fetch_ipo_applies(start: &str, end: &str) -> Result<Vec<IpoApply>, String> {
    let client = HttpClient::default_client();
    fetch_ipo_applies_with(&client, start, end)
}

/// 同 [`fetch_ipo_applies`]，使用调用方提供的 `HttpClient`。
pub fn fetch_ipo_applies_with(
    client: &HttpClient,
    start: &str,
    end: &str,
) -> Result<Vec<IpoApply>, String> {
    let filter = range_filter("APPLY_DATE", start, end)?;
    let rows = fetch_em_rows(client, REPORT_IPO, &filter, "APPLY_DATE", true, EM_MAX_ROWS)
        .map_err(|e| format!("抓取新股申购失败: {e:#}"))?;
    Ok(rows.iter().map(ipo_from_row).collect())
}

/// 抓取限售解禁（`FREE_DATE` 在 `[start, end]` 内，按解禁日升序）。
pub fn fetch_unlocks(start: &str, end: &str) -> Result<Vec<UnlockEvent>, String> {
    let client = HttpClient::default_client();
    fetch_unlocks_with(&client, start, end)
}

/// 同 [`fetch_unlocks`]，使用调用方提供的 `HttpClient`。
pub fn fetch_unlocks_with(
    client: &HttpClient,
    start: &str,
    end: &str,
) -> Result<Vec<UnlockEvent>, String> {
    let filter = range_filter("FREE_DATE", start, end)?;
    let rows = fetch_em_rows(client, REPORT_UNLOCK, &filter, "FREE_DATE", true, EM_MAX_ROWS)
        .map_err(|e| format!("抓取限售解禁失败: {e:#}"))?;
    Ok(rows.iter().map(unlock_from_row).collect())
}

/// 抓取财报预约披露（`APPOINT_PUBLISH_DATE` 在 `[start, end]` 内，按预约披露日升序）。
pub fn fetch_earnings_appoints(start: &str, end: &str) -> Result<Vec<EarningsAppoint>, String> {
    let client = HttpClient::default_client();
    fetch_earnings_appoints_with(&client, start, end)
}

/// 同 [`fetch_earnings_appoints`]，使用调用方提供的 `HttpClient`。
pub fn fetch_earnings_appoints_with(
    client: &HttpClient,
    start: &str,
    end: &str,
) -> Result<Vec<EarningsAppoint>, String> {
    let filter = range_filter("APPOINT_PUBLISH_DATE", start, end)?;
    let rows = fetch_em_rows(
        client,
        REPORT_EARNINGS,
        &filter,
        "APPOINT_PUBLISH_DATE",
        true,
        EM_MAX_ROWS,
    )
    .map_err(|e| format!("抓取财报预约失败: {e:#}"))?;
    Ok(rows.iter().map(earnings_from_row).collect())
}

/// 抓取分红送转（`EX_DIVIDEND_DATE` 在 `[start, end]` 内，按除权除息日升序）。
pub fn fetch_dividends(start: &str, end: &str) -> Result<Vec<DividendEvent>, String> {
    let client = HttpClient::default_client();
    fetch_dividends_with(&client, start, end)
}

/// 同 [`fetch_dividends`]，使用调用方提供的 `HttpClient`。
pub fn fetch_dividends_with(
    client: &HttpClient,
    start: &str,
    end: &str,
) -> Result<Vec<DividendEvent>, String> {
    let filter = range_filter("EX_DIVIDEND_DATE", start, end)?;
    let rows = fetch_em_rows(
        client,
        REPORT_DIVIDEND,
        &filter,
        "EX_DIVIDEND_DATE",
        true,
        EM_MAX_ROWS,
    )
    .map_err(|e| format!("抓取分红送转失败: {e:#}"))?;
    Ok(rows.iter().map(dividend_from_row).collect())
}

// ---------------------------------------------------------------------------
// 聚合：一次抓 5 类
// ---------------------------------------------------------------------------

/// 一次日历抓取的结果（5 类事件 + 各源错误）。
#[derive(Debug, Clone, Default)]
pub struct CalendarSnapshot {
    /// 开始日期（调用方传入原值）。
    pub start: String,
    /// 结束日期（调用方传入原值）。
    pub end: String,
    /// 财经日历事件。
    pub econ: Vec<EconEvent>,
    /// 新股申购。
    pub ipos: Vec<IpoApply>,
    /// 限售解禁。
    pub unlocks: Vec<UnlockEvent>,
    /// 财报预约披露。
    pub earnings: Vec<EarningsAppoint>,
    /// 分红送转。
    pub dividends: Vec<DividendEvent>,
    /// 各数据源错误（如 `"econ: 抓取财经日历失败: ..."`），成功的源不受影响。
    pub errors: Vec<String>,
}

impl CalendarSnapshot {
    /// 5 类数据源是否全部成功。
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }

    /// 5 类事件总数。
    pub fn total(&self) -> usize {
        self.econ.len()
            + self.ipos.len()
            + self.unlocks.len()
            + self.earnings.len()
            + self.dividends.len()
    }

    /// 按日期分组（升序）；每天内含 5 类 `CalendarEvent`。
    pub fn days(&self) -> Vec<CalendarDay> {
        let mut map: BTreeMap<String, CalendarDay> = BTreeMap::new();
        for e in &self.econ {
            let ev = econ_to_event(e);
            if ev.date.is_empty() {
                continue;
            }
            map.entry(ev.date.clone())
                .or_insert_with(|| CalendarDay::new(&ev.date))
                .econ
                .push(ev);
        }
        for e in &self.ipos {
            let ev = ipo_to_event(e);
            if ev.date.is_empty() {
                continue;
            }
            map.entry(ev.date.clone())
                .or_insert_with(|| CalendarDay::new(&ev.date))
                .ipos
                .push(ev);
        }
        for e in &self.unlocks {
            let ev = unlock_to_event(e);
            if ev.date.is_empty() {
                continue;
            }
            map.entry(ev.date.clone())
                .or_insert_with(|| CalendarDay::new(&ev.date))
                .unlocks
                .push(ev);
        }
        for e in &self.earnings {
            let ev = earnings_to_event(e);
            if ev.date.is_empty() {
                continue;
            }
            map.entry(ev.date.clone())
                .or_insert_with(|| CalendarDay::new(&ev.date))
                .earnings
                .push(ev);
        }
        for e in &self.dividends {
            let ev = dividend_to_event(e);
            if ev.date.is_empty() {
                continue;
            }
            map.entry(ev.date.clone())
                .or_insert_with(|| CalendarDay::new(&ev.date))
                .dividends
                .push(ev);
        }
        map.into_values().collect()
    }

    /// 取某一天的事件集合；没有事件时返回空集合（`date` 原样回显）。
    pub fn day(&self, date: &str) -> CalendarDay {
        self.days()
            .into_iter()
            .find(|d| d.date == date)
            .unwrap_or_else(|| CalendarDay::new(date))
    }
}

/// 5 个并发抓取任务的结果载体（类型不同，包进同一个枚举）。
enum CalPart {
    Econ(Vec<EconEvent>),
    Ipo(Vec<IpoApply>),
    Unlock(Vec<UnlockEvent>),
    Earnings(Vec<EarningsAppoint>),
    Dividend(Vec<DividendEvent>),
}

/// 并发抓取 5 类日历事件（错误隔离，不返回 `Err`；失败源记录在 `errors`）。
pub fn fetch_calendar(start: &str, end: &str) -> CalendarSnapshot {
    let client = HttpClient::default_client();
    fetch_calendar_with(&client, start, end)
}

/// 同 [`fetch_calendar`]，使用调用方提供的 `HttpClient`。
pub fn fetch_calendar_with(client: &HttpClient, start: &str, end: &str) -> CalendarSnapshot {
    let mut snap = CalendarSnapshot {
        start: start.to_string(),
        end: end.to_string(),
        ..CalendarSnapshot::default()
    };
    let (s, e) = (start.to_string(), end.to_string());
    let jobs: Vec<Box<dyn FnOnce(&HttpClient) -> Result<CalPart> + Send>> = vec![
        {
            let (s, e) = (s.clone(), e.clone());
            Box::new(move |c| {
                fetch_econ_calendar_with(c, &s, &e)
                    .map(CalPart::Econ)
                    .map_err(|x| anyhow!(x))
            })
        },
        {
            let (s, e) = (s.clone(), e.clone());
            Box::new(move |c| {
                fetch_ipo_applies_with(c, &s, &e)
                    .map(CalPart::Ipo)
                    .map_err(|x| anyhow!(x))
            })
        },
        {
            let (s, e) = (s.clone(), e.clone());
            Box::new(move |c| {
                fetch_unlocks_with(c, &s, &e)
                    .map(CalPart::Unlock)
                    .map_err(|x| anyhow!(x))
            })
        },
        {
            let (s, e) = (s.clone(), e.clone());
            Box::new(move |c| {
                fetch_earnings_appoints_with(c, &s, &e)
                    .map(CalPart::Earnings)
                    .map_err(|x| anyhow!(x))
            })
        },
        {
            let (s, e) = (s.clone(), e.clone());
            Box::new(move |c| {
                fetch_dividends_with(c, &s, &e)
                    .map(CalPart::Dividend)
                    .map_err(|x| anyhow!(x))
            })
        },
    ];
    let results = parallel_map(client, jobs);
    let names = ["econ", "ipo", "unlock", "earnings", "dividend"];
    for (name, res) in names.iter().zip(results.into_iter()) {
        match res {
            Ok(CalPart::Econ(v)) => snap.econ = v,
            Ok(CalPart::Ipo(v)) => snap.ipos = v,
            Ok(CalPart::Unlock(v)) => snap.unlocks = v,
            Ok(CalPart::Earnings(v)) => snap.earnings = v,
            Ok(CalPart::Dividend(v)) => snap.dividends = v,
            Err(err) => snap.errors.push(format!("{name}: {err:#}")),
        }
    }
    snap
}

// ---------------------------------------------------------------------------
// 日期辅助
// ---------------------------------------------------------------------------

/// 北京时间今天的 `YYYY-MM-DD`。
pub fn today_beijing() -> String {
    let (y, m, d, _, _, _) = beijing_parts(now_unix());
    format!("{y:04}-{m:02}-{d:02}")
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// 某年某月的起止日期（`YYYY-MM-DD` 闭区间），便于月历视图取整月范围。
pub fn month_range(year: i32, month: u32) -> Result<(String, String), String> {
    if !(1..=12).contains(&month) {
        return Err(format!("月份无效: {month}（应为 1..=12）"));
    }
    if !(1900..=2200).contains(&year) {
        return Err(format!("年份无效: {year}"));
    }
    let last = days_in_month(year, month);
    Ok((
        format!("{year:04}-{month:02}-01"),
        format!("{year:04}-{month:02}-{last:02}"),
    ))
}

// ---------------------------------------------------------------------------
// 测试（全部使用固定 fixture，不依赖网络）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_snapshot() -> CalendarSnapshot {
        CalendarSnapshot {
            start: "2026-12-22".into(),
            end: "2027-01-08".into(),
            econ: parse_econ_calendar(include_str!("../tests/data/calendar_econ.json")).unwrap(),
            ipos: parse_ipo_applies(include_str!("../tests/data/calendar_ipo.json")).unwrap(),
            unlocks: parse_unlocks(include_str!("../tests/data/calendar_unlock.json")).unwrap(),
            earnings: parse_earnings_appoints(include_str!(
                "../tests/data/calendar_earnings.json"
            ))
            .unwrap(),
            dividends: parse_dividends(include_str!("../tests/data/calendar_dividend.json"))
                .unwrap(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn econ_fixture_parses_all_rows() {
        let v = parse_econ_calendar(include_str!("../tests/data/calendar_econ.json")).unwrap();
        assert_eq!(v.len(), 72, "fixture 共 72 条财经事件");
        let first = &v[0];
        assert_eq!(first.id, "10877266");
        assert_eq!(first.date, "2026-12-28");
        assert_eq!(first.time, "", "00:00:00 视为全天事件，time 为空");
        assert_eq!(first.kind, "", "FE_TYPE 为 null 时为空串");
        assert_eq!(first.city, "");
        assert!(first.title.contains("铁路客运价格规则"));
        assert!(first.content.contains("12306"));

        let talk = v
            .iter()
            .find(|e| e.time == "04:30")
            .expect("应有一条 04:30 的事件");
        assert_eq!(talk.date, "2026-12-28");
        assert_eq!(talk.title, "美国总统特朗普发表讲话");
        assert_eq!(talk.start, "2026-12-28 04:30:00");
        assert_eq!(talk.kind, "");
        assert_eq!(talk.content, "");

        let data = v
            .iter()
            .find(|e| e.kind == "经济数据" && e.title.contains("电解铝"))
            .expect("应有一条经济数据");
        assert_eq!(data.date, "2026-12-28");
        assert_eq!(data.time, "");
        assert_eq!(data.city, "中国");
        assert_eq!(data.id, "152000009413862893");

        let last = v.last().unwrap();
        assert_eq!(last.date, "2027-01-05");
        assert_eq!(last.time, "23:00");
        assert_eq!(last.kind, "经济数据");
        assert_eq!(last.city, "美国");

        assert_eq!(
            v.iter().filter(|e| !e.time.is_empty()).count(),
            46,
            "fixture 中 46 条带时分"
        );
        assert!(v.iter().all(|e| valid_ymd(&e.date)), "所有 date 均为 YYYY-MM-DD");
    }

    #[test]
    fn ipo_fixture_parses_all_rows() {
        let v = parse_ipo_applies(include_str!("../tests/data/calendar_ipo.json")).unwrap();
        assert_eq!(v.len(), 5);
        assert_eq!(
            v.iter().map(|x| x.apply_date.as_str()).collect::<Vec<_>>(),
            vec![
                "2026-12-22",
                "2026-12-23",
                "2026-12-29",
                "2026-12-30",
                "2026-12-31"
            ]
        );

        let a = &v[0];
        assert_eq!(a.code, "301698");
        assert_eq!(a.name, "宇隆科技");
        assert_eq!(a.apply_code, "301698");
        assert_eq!(a.listing_date, "", "未上市为空串");
        assert_eq!(a.issue_price, Some(7.23));
        assert_eq!(a.online_apply_upper, Some(15000.0));
        assert_eq!(a.issue_num, Some(12910.0845));
        assert_eq!(a.industry, "计算机、通信和其他电子设备制造业");
        assert_eq!(a.market, "深交所其他");
        assert_eq!(a.issue_state, "1");

        let b = &v[2];
        assert_eq!(b.code, "920313");
        assert_eq!(b.name, "九目化学");
        assert_eq!(b.apply_date, "2026-12-29");
        assert_eq!(b.issue_price, Some(7.34));
        assert_eq!(b.online_apply_upper, Some(1640600.0));
        assert_eq!(b.issue_num, Some(4687.5));
        assert_eq!(b.industry, "");
        assert_eq!(b.market, "北交所");
        assert_eq!(b.issue_state, "", "ISSUE_STATE 为 null 时为空串");

        let c = &v[3];
        assert_eq!(c.code, "603295");
        assert_eq!(c.apply_code, "732295", "沪市申购代码与证券代码不同");
        assert_eq!(c.issue_price, None, "未定价为 None");
        assert_eq!(c.name, "保伦股份");

        let d = &v[1];
        assert_eq!(d.code, "920316");
        assert_eq!(d.issue_price, Some(74.35));
        assert_eq!(d.market, "北交所");
    }

    #[test]
    fn unlock_fixture_parses_all_rows() {
        let v = parse_unlocks(include_str!("../tests/data/calendar_unlock.json")).unwrap();
        assert_eq!(v.len(), 75);
        let first = &v[0];
        assert_eq!(first.code, "301578");
        assert_eq!(first.name, "辰奕智能");
        assert_eq!(first.free_date, "2026-12-28");
        assert!((first.free_shares - 4296.92).abs() < 1e-9);
        assert!((first.lift_market_cap - 134794.3804).abs() < 1e-6);
        assert_eq!(first.shares_type, "首发原股东限售股份");
        assert_eq!(first.b20_adjchrate, Some(8.77253814));
        assert_eq!(first.a20_adjchrate, Some(0.0));
        assert!((first.free_ratio.unwrap() - 1.426559060213).abs() < 1e-12);
        assert!((first.total_ratio.unwrap() - 0.406362697234).abs() < 1e-12);
        assert_eq!(first.holder_num, Some(4));
        assert_eq!(first.market, "cyb");

        assert_eq!(v.iter().filter(|x| x.free_date == "2026-12-28").count(), 16);
        let last = v.last().unwrap();
        assert_eq!(last.code, "603135");
        assert_eq!(last.name, "中重科技");
        assert_eq!(last.free_date, "2027-01-08");
        assert!(v.iter().all(|x| valid_ymd(&x.free_date)));
    }

    #[test]
    fn earnings_fixture_parses_single_row() {
        let v =
            parse_earnings_appoints(include_str!("../tests/data/calendar_earnings.json")).unwrap();
        assert_eq!(v.len(), 1);
        let e = &v[0];
        assert_eq!(e.code, "688613");
        assert_eq!(e.name, "奥精医疗");
        assert_eq!(e.report_name, "2026年 三季报");
        assert_eq!(e.report_date, "2026-09-30");
        assert_eq!(e.appoint_date, "2026-12-31");
        assert_eq!(e.first_appoint_date, "2026-10-31");
        assert_eq!(e.actual_date, "", "未披露为空串");
        assert!(!e.published, "IS_PUBLISH=\"0\" → false");
        assert_eq!(e.change, "延后");
        assert_eq!(e.change_days, Some(61.0));
        assert_eq!(e.quarter, "2026q3");
        assert_eq!(e.board, "医疗器械");
    }

    #[test]
    fn dividend_fixture_parses_all_rows() {
        let v = parse_dividends(include_str!("../tests/data/calendar_dividend.json")).unwrap();
        assert_eq!(v.len(), 16);
        let first = &v[0];
        assert_eq!(first.code, "600278");
        assert_eq!(first.name, "东方创业");
        assert_eq!(first.ex_date, "2026-12-28");
        assert_eq!(first.record_date, "2026-12-25");
        assert_eq!(first.plan_notice_date, "2026-10-29");
        assert_eq!(first.notice_date, "2026-12-18");
        assert_eq!(first.report_date, "2026-09-30");
        assert_eq!(first.bonus_it_ratio, None, "仅现金分红时送转字段为 None");
        assert_eq!(first.bonus_ratio, None);
        assert_eq!(first.it_ratio, None);
        assert_eq!(first.cash_rmb, Some(0.24));
        assert!((first.dividend_ratio.unwrap() - 0.004411764706).abs() < 1e-12);
        assert_eq!(first.progress, "实施分配");
        assert_eq!(first.plan, "10派0.24元(含税,扣税后0.216元)");

        let last = v.last().unwrap();
        assert_eq!(last.code, "920196");
        assert_eq!(last.name, "南方乳业");
        assert_eq!(last.ex_date, "2027-01-06");
        assert_eq!(last.record_date, "2027-01-05");
        assert_eq!(last.cash_rmb, Some(5.0));
        assert_eq!(
            v.iter().filter(|x| x.ex_date == "2026-12-28").count(),
            4
        );
    }

    #[test]
    fn empty_response_is_ok_not_error() {
        let body = include_str!("../tests/data/calendar_empty.json");
        assert!(parse_econ_calendar(body).unwrap().is_empty());
        assert!(parse_ipo_applies(body).unwrap().is_empty());
        assert!(parse_unlocks(body).unwrap().is_empty());
        assert!(parse_earnings_appoints(body).unwrap().is_empty());
        assert!(parse_dividends(body).unwrap().is_empty());
        // success=true 但 result=null 也视为空
        let body2 = r#"{"version":null,"result":null,"success":true,"message":"ok","code":0}"#;
        assert!(parse_unlocks(body2).unwrap().is_empty());
    }

    #[test]
    fn error_response_is_err() {
        let body = r#"{"version":null,"result":null,"success":false,"message":"参数错误","code":9501}"#;
        let err = parse_econ_calendar(body).unwrap_err();
        assert!(err.contains("9501"), "错误信息应含业务码: {err}");
        assert!(err.contains("参数错误"), "错误信息应含 message: {err}");

        let err = parse_dividends("not json").unwrap_err();
        assert!(err.contains("JSON"), "非 JSON 响应应报错: {err}");
    }

    #[test]
    fn range_filter_normalizes_bounds() {
        assert_eq!(
            range_filter("START_DATE", "2026-12-28", "2027-01-05").unwrap(),
            "(START_DATE>='2026-12-28 00:00:00')(START_DATE<='2027-01-05 23:59:59')"
        );
        // 已带时间则原样使用
        assert_eq!(
            range_filter("FREE_DATE", "2026-12-28 09:30:00", "2027-01-09 15:00:00").unwrap(),
            "(FREE_DATE>='2026-12-28 09:30:00')(FREE_DATE<='2027-01-09 15:00:00')"
        );
        // 同日区间：上界为当天 23:59:59（不能丢当天分时记录）
        assert_eq!(
            range_filter("START_DATE", "2026-12-28", "2026-12-28").unwrap(),
            "(START_DATE>='2026-12-28 00:00:00')(START_DATE<='2026-12-28 23:59:59')"
        );
        assert!(range_filter("START_DATE", "2026-13-01", "2027-01-05").is_err());
        assert!(range_filter("START_DATE", "2026-12-28", "2027-01-05 99:99:99").is_ok()); // 只校验数字形态
        assert!(range_filter("START_DATE", "2026-12-28", "bad").is_err());
        assert!(range_filter("START_DATE", "2027-01-05", "2026-12-28").is_err());
    }

    #[test]
    fn em_url_encodes_filter_and_params() {
        let filter = "(START_DATE>='2026-12-28 00:00:00')(START_DATE<='2027-01-05 23:59:59')";
        let url = em_url(REPORT_ECON, filter, "START_DATE", true, 1, 100);
        assert!(url.starts_with(EM_DATACENTER_URL));
        assert!(url.contains("reportName=RPT_CPH_FECALENDAR"));
        assert!(url.contains("columns=ALL"));
        assert!(url.contains("pageNumber=1"));
        assert!(url.contains("pageSize=100"));
        assert!(url.contains("sortColumns=START_DATE"));
        assert!(url.contains("sortTypes=1"));
        assert!(url.contains("source=WEB"));
        assert!(url.contains("client=WEB"));
        assert!(
            url.contains(
                "filter=%28START_DATE%3E%3D%272026-12-28%2000%3A00%3A00%27%29%28START_DATE%3C%3D%272027-01-05%2023%3A59%3A59%27%29"
            ),
            "filter 必须完整 URL 编码: {url}"
        );
        let desc = em_url(REPORT_UNLOCK, "x", "FREE_DATE", false, 3, 50);
        assert!(desc.contains("sortTypes=-1"));
        assert!(desc.contains("pageNumber=3"));
        assert!(desc.contains("pageSize=50"));
        assert!(desc.contains("reportName=RPT_LIFT_STAGE"));
    }

    #[test]
    fn snapshot_groups_events_by_date() {
        let snap = fixture_snapshot();
        assert!(snap.ok());
        assert_eq!(snap.total(), 72 + 5 + 75 + 1 + 16);
        let days = snap.days();
        assert_eq!(days.len(), 12, "fixture 覆盖 12 个日期");
        assert_eq!(days.first().unwrap().date, "2026-12-22");
        assert_eq!(days.last().unwrap().date, "2027-01-08");
        assert!(
            days.windows(2).all(|w| w[0].date < w[1].date),
            "days() 必须按日期升序"
        );

        let d22 = snap.day("2026-12-22");
        assert_eq!(d22.ipos.len(), 1);
        assert_eq!(d22.total(), 1);
        assert_eq!(d22.ipos[0].title, "宇隆科技（301698）");

        let d28 = snap.day("2026-12-28");
        assert_eq!(d28.econ.len(), 9);
        assert_eq!(d28.ipos.len(), 0);
        assert_eq!(d28.unlocks.len(), 16);
        assert_eq!(d28.earnings.len(), 0);
        assert_eq!(d28.dividends.len(), 4);
        assert_eq!(d28.total(), 29);

        let d29 = snap.day("2026-12-29");
        assert_eq!((d29.econ.len(), d29.ipos.len(), d29.unlocks.len(), d29.dividends.len()), (10, 1, 11, 2));
        assert_eq!(d29.total(), 24);
        assert_eq!(d29.ipos[0].title, "九目化学（920313）");

        let d31 = snap.day("2026-12-31");
        assert_eq!(d31.econ.len(), 10);
        assert_eq!(d31.ipos.len(), 1);
        assert_eq!(d31.unlocks.len(), 6);
        assert_eq!(d31.earnings.len(), 1);
        assert_eq!(d31.dividends.len(), 2);
        assert_eq!(d31.total(), 20);

        let d0105 = snap.day("2027-01-05");
        assert_eq!(d0105.econ.len(), 11);
        assert_eq!(d0105.unlocks.len(), 4);
        assert_eq!(d0105.dividends.len(), 2);

        // 所有事件都能拿到日期，且 day.all() 顺序固定
        let all: Vec<&CalendarEvent> = days.iter().flat_map(|d| d.all()).collect();
        assert_eq!(all.len(), snap.total());
        assert!(all.iter().all(|e| valid_ymd(&e.date) && !e.title.is_empty()));

        // 不存在的日期返回空集合且回显 date
        let none = snap.day("2030-01-01");
        assert_eq!(none.date, "2030-01-01");
        assert_eq!(none.total(), 0);
        assert!(none.all().is_empty());
    }

    #[test]
    fn econ_event_mapping_is_readable() {
        let v = parse_econ_calendar(include_str!("../tests/data/calendar_econ.json")).unwrap();
        let first = econ_to_event(&v[0]);
        assert_eq!(first.kind, Some(CalendarKind::Econ));
        assert_eq!(first.date, "2026-12-28");
        assert_eq!(first.code, "");
        assert!(first.title.contains("铁路客运价格规则"));
        assert_eq!(first.tag, "事件", "无 FE_TYPE 时 tag 为「事件」");
        assert!(first.detail.contains("12306"));
        assert!(!first.detail.starts_with("·"));

        let talk = econ_to_event(v.iter().find(|e| e.time == "04:30").unwrap());
        assert_eq!(talk.detail, "04:30");
        assert_eq!(talk.tag, "事件");

        let data = econ_to_event(
            v.iter()
                .find(|e| e.kind == "经济数据" && e.title.contains("电解铝"))
                .unwrap(),
        );
        assert_eq!(data.tag, "经济数据");
        assert_eq!(data.detail, "中国", "无 CONTENT 时 detail 仅含地区（不出现悬空分隔符）");
        assert_eq!(data.kind_name(), "econ");
    }

    #[test]
    fn ipo_event_mapping_is_readable() {
        let v = parse_ipo_applies(include_str!("../tests/data/calendar_ipo.json")).unwrap();
        let jm = ipo_to_event(v.iter().find(|x| x.code == "920313").unwrap());
        assert_eq!(jm.kind, Some(CalendarKind::Ipo));
        assert_eq!(jm.date, "2026-12-29");
        assert_eq!(jm.code, "920313");
        assert_eq!(jm.title, "九目化学（920313）");
        assert_eq!(jm.tag, "新股申购");
        assert!(jm.detail.contains("申购代码 920313"), "{}", jm.detail);
        assert!(jm.detail.contains("发行价 7.34 元"), "{}", jm.detail);
        assert!(jm.detail.contains("申购上限 164.06 万股"), "{}", jm.detail);
        assert!(jm.detail.contains("发行 4687.5 万股"), "{}", jm.detail);
        assert!(jm.detail.contains("北交所"), "{}", jm.detail);

        let pending = ipo_to_event(v.iter().find(|x| x.code == "603295").unwrap());
        assert!(pending.detail.contains("申购代码 732295"), "{}", pending.detail);
        assert!(pending.detail.contains("发行价待定"), "{}", pending.detail);
    }

    #[test]
    fn unlock_event_mapping_is_readable() {
        let v = parse_unlocks(include_str!("../tests/data/calendar_unlock.json")).unwrap();
        let ev = unlock_to_event(&v[0]);
        assert_eq!(ev.kind, Some(CalendarKind::Unlock));
        assert_eq!(ev.date, "2026-12-28");
        assert_eq!(ev.code, "301578");
        assert_eq!(ev.title, "辰奕智能（301578）解禁");
        assert_eq!(ev.tag, "限售解禁");
        assert!(ev.detail.contains("解禁 4296.92 万股"), "{}", ev.detail);
        assert!(ev.detail.contains("市值 13.48 亿元"), "{}", ev.detail);
        assert!(ev.detail.contains("首发原股东限售股份"), "{}", ev.detail);
        assert!(ev.detail.contains("涉及 4 名股东"), "{}", ev.detail);
        assert!(ev.detail.contains("cyb"), "{}", ev.detail);
    }

    #[test]
    fn earnings_event_mapping_is_readable() {
        let v =
            parse_earnings_appoints(include_str!("../tests/data/calendar_earnings.json")).unwrap();
        let ev = earnings_to_event(&v[0]);
        assert_eq!(ev.kind, Some(CalendarKind::Earnings));
        assert_eq!(ev.date, "2026-12-31");
        assert_eq!(ev.code, "688613");
        assert_eq!(ev.title, "奥精医疗（688613）2026年三季报预约披露");
        assert_eq!(ev.tag, "财报预约");
        assert!(ev.detail.contains("预约披露日 2026-12-31"), "{}", ev.detail);
        assert!(ev.detail.contains("首次预约 2026-10-31"), "{}", ev.detail);
        assert!(ev.detail.contains("报告期 2026-09-30"), "{}", ev.detail);
        assert!(ev.detail.contains("未披露"), "{}", ev.detail);
        assert!(ev.detail.contains("变更：延后 61 天"), "{}", ev.detail);
        assert!(ev.detail.contains("医疗器械"), "{}", ev.detail);
    }

    #[test]
    fn dividend_event_mapping_is_readable() {
        let v = parse_dividends(include_str!("../tests/data/calendar_dividend.json")).unwrap();
        let ev = dividend_to_event(&v[0]);
        assert_eq!(ev.kind, Some(CalendarKind::Dividend));
        assert_eq!(ev.date, "2026-12-28");
        assert_eq!(ev.code, "600278");
        assert_eq!(ev.title, "东方创业（600278）10派0.24元(含税,扣税后0.216元)");
        assert_eq!(ev.tag, "分红除权");
        assert!(ev.detail.contains("除权除息日 2026-12-28"), "{}", ev.detail);
        assert!(ev.detail.contains("股权登记日 2026-12-25"), "{}", ev.detail);
        assert!(ev.detail.contains("预案公告 2026-10-29"), "{}", ev.detail);
        assert!(ev.detail.contains("实施分配"), "{}", ev.detail);
    }

    #[test]
    fn calendar_kind_names_and_labels() {
        assert_eq!(CalendarKind::ALL.len(), 5);
        let names: Vec<&str> = CalendarKind::ALL.iter().map(|k| k.name()).collect();
        assert_eq!(names, vec!["econ", "ipo", "unlock", "earnings", "dividend"]);
        assert_eq!(CalendarKind::Econ.label(), "财经事件");
        assert_eq!(CalendarKind::Ipo.label(), "新股申购");
        assert_eq!(CalendarKind::Unlock.label(), "限售解禁");
        assert_eq!(CalendarKind::Earnings.label(), "财报预约");
        assert_eq!(CalendarKind::Dividend.label(), "分红除权");
        let ev = CalendarEvent::default();
        assert_eq!(ev.kind_name(), "");
    }

    #[test]
    fn trade_day_helpers_are_pure() {
        let days = vec![
            TradeDay {
                date: "2026-12-25".into(),
                is_open: true,
                prev_open: "2026-12-24".into(),
                next_open: "2026-12-28".into(),
            },
            TradeDay {
                date: "2026-12-26".into(),
                is_open: false,
                prev_open: "2026-12-25".into(),
                next_open: "2026-12-28".into(),
            },
            TradeDay {
                date: "2026-12-27".into(),
                is_open: false,
                prev_open: "2026-12-25".into(),
                next_open: "2026-12-28".into(),
            },
            TradeDay {
                date: "2026-12-28".into(),
                is_open: true,
                prev_open: "2026-12-25".into(),
                next_open: "2026-12-29".into(),
            },
        ];
        assert!(is_trading_date(&days, "2026-12-25"));
        assert!(!is_trading_date(&days, "2026-12-26"));
        assert!(!is_trading_date(&days, "2026-12-27"));
        assert!(is_trading_date(&days, "2026-12-28"));
        assert!(!is_trading_date(&days, "2030-01-01"), "未知日期按非交易日");
        assert_eq!(latest_trading_date(&days, "2026-12-27").as_deref(), Some("2026-12-25"));
        assert_eq!(latest_trading_date(&days, "2026-12-28").as_deref(), Some("2026-12-28"));
        assert_eq!(latest_trading_date(&days, "2026-12-24"), None);
    }

    #[test]
    fn trade_calendar_missing_file_is_err() {
        let err = fetch_trade_calendar_from(Path::new("no/such/trade_calendar.parquet")).unwrap_err();
        assert!(err.contains("不存在"), "{err}");
    }

    #[test]
    fn month_range_handles_leap_years() {
        assert_eq!(
            month_range(2026, 12).unwrap(),
            ("2026-12-01".to_string(), "2026-12-31".to_string())
        );
        assert_eq!(
            month_range(2026, 2).unwrap(),
            ("2026-02-01".to_string(), "2026-02-28".to_string())
        );
        assert_eq!(
            month_range(2024, 2).unwrap(),
            ("2024-02-01".to_string(), "2024-02-29".to_string())
        );
        assert_eq!(
            month_range(2026, 4).unwrap(),
            ("2026-04-01".to_string(), "2026-04-30".to_string())
        );
        assert!(month_range(2026, 0).is_err());
        assert!(month_range(2026, 13).is_err());
        assert!(month_range(1800, 1).is_err());
        let today = today_beijing();
        assert!(valid_ymd(&today), "today_beijing 应为 YYYY-MM-DD: {today}");
    }

    #[test]
    fn invalid_range_is_err_before_network() {
        let client = HttpClient::new(crate::http::HttpConfig {
            timeout: Duration::from_millis(1),
            retries: 0,
            backoff: Duration::from_millis(1),
            ..crate::http::HttpConfig::default()
        })
        .unwrap();
        assert!(fetch_econ_calendar_with(&client, "bad", "2026-12-28").is_err());
        assert!(fetch_ipo_applies_with(&client, "2026-12-28", "bad").is_err());
        assert!(fetch_unlocks_with(&client, "2027-01-05", "2026-12-28").is_err());
        assert!(fetch_dividends_with(&client, "2026-12-28", "2026-12-28 25:00:00").is_err());
    }

    #[test]
    fn fetch_calendar_isolates_errors_without_network() {
        let client = HttpClient::new(crate::http::HttpConfig {
            timeout: Duration::from_millis(1),
            retries: 0,
            backoff: Duration::from_millis(1),
            ..crate::http::HttpConfig::default()
        })
        .unwrap();
        let snap = fetch_calendar_with(&client, "2026-12-28", "2027-01-05");
        assert_eq!(snap.start, "2026-12-28");
        assert_eq!(snap.end, "2027-01-05");
        assert!(!snap.ok(), "全部源失败时 ok()=false");
        assert_eq!(snap.errors.len(), 5, "每个源各自记录错误: {:?}", snap.errors);
        for prefix in ["econ:", "ipo:", "unlock:", "earnings:", "dividend:"] {
            assert!(
                snap.errors.iter().any(|e| e.starts_with(prefix)),
                "缺少 {prefix} 的错误记录: {:?}",
                snap.errors
            );
        }
        assert_eq!(snap.total(), 0);
        assert!(snap.days().is_empty());
    }
}
