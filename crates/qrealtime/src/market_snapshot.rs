//! 全 A 实时快照（t96，市场热力图用）。
//!
//! 数据来源与单位约定（2026-12-30 午休实测）：
//! - 新浪 `Market_Center.getHQNodeData?node=hs_a`（主源）：`symbol` 形如 `sh600000`/`sz000001`/`bj920000`，
//!   `trade` 最新价（元）、`changepercent` 涨跌幅（%，盘前/停牌为 `"-"`）、`amount` 成交额（元）、
//!   `mktcap` 总市值（**万元**，需 ×10000 转元）、`turnoverratio` 换手率（%）、`ticktime` 行情时间（仅 `HH:MM:SS`）。
//!   单页最多 100 只（`num` 大于 100 会被忽略），全市场约 5584 只 / 56 页；并发 8 抓取实测约 1.6–2.5s。
//! - 东财 `push2.eastmoney.com/api/qt/clist/get`（兜底，四个板块：沪深主板/创业板/科创板，不含北交所）：
//!   `f12` 代码、`f13` 市场（1=沪，0=深/北）、`f14` 名称、`f2` 最新价（元）、`f3` 涨跌幅（%，`"-"`→None）、
//!   `f6` 成交额（元）、`f8` 换手率（%）、`f20` 总市值（元）、`f124` 行情时间（Unix 秒）。
//!
//! 输出约定：`code` 与本地分片库证券代码一致（`600000.SH` / `000001.SZ` / `920xxx.BJ`）；
//! `amount` / `total_mv` 统一为「元」；`pct` 为百分数；`trade_time` 为北京时间 `YYYY-MM-DD HH:MM:SS`。
//! 新浪 `ticktime` 只有时分秒，日期按抓取日的北京时间补齐；若补齐后晚于抓取时刻或落在非交易日，
//! 自动向前回退到最近交易日（午休/盘前/周末取最近交易时段快照）。
//! 已知限制：节假日表见 `time` 模块（2026 年）；新浪 ticktime 在极端盘中延迟场景下可能比实际行情时间略晚数分钟。

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::{parallel_map, HttpClient};
use crate::time::{
    beijing_parts, format_beijing, is_trading_day, now_unix, unix_from_beijing,
};

const SINA_SNAPSHOT_URL: &str = "https://vip.stock.finance.sina.com.cn/quotes_service/api/json_v2.php/Market_Center.getHQNodeData";
const SINA_SNAPSHOT_COUNT_URL: &str = "https://vip.stock.finance.sina.com.cn/quotes_service/api/json_v2.php/Market_Center.getHQNodeStockCount?node=hs_a";
const SINA_SNAPSHOT_REFERER: &str = "https://finance.sina.com.cn/";
const SINA_SNAPSHOT_PAGE_SIZE: usize = 100;
/// 新浪全 A 分页并发数（56 页 / 8 并发 ≈ 7 批，实测全市场 ~2s；过高可能被限流）。
pub const SINA_SNAPSHOT_CONCURRENCY: usize = 8;
const SINA_SNAPSHOT_PAGE_RETRIES: u32 = 2;
const SINA_SNAPSHOT_PAGE_BACKOFF_MS: u64 = 100;

const EM_SNAPSHOT_URL: &str = "https://push2.eastmoney.com/api/qt/clist/get";
const EM_SNAPSHOT_REFERER: &str = "https://quote.eastmoney.com/";
const EM_SNAPSHOT_UNIVERSES: [&str; 4] = ["m:0+t:6", "m:0+t:80", "m:1+t:23", "m:1+t:2"];
const EM_SNAPSHOT_FIELDS: &str = "f12,f13,f14,f2,f3,f6,f8,f20,f124";
const EM_SNAPSHOT_PAGE_SIZE: usize = 100;
const EM_SNAPSHOT_CONCURRENCY: usize = 3;
const EM_SNAPSHOT_BATCH_GAP_MS: u64 = 120;

/// 全 A 实时快照一行（市场热力图用）。`amount` / `total_mv` 单位元；`pct` 单位 %。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketSnapshotRow {
    /// 归一化代码，与本地分片库一致：`600000.SH` / `000001.SZ` / `920xxx.BJ`。
    pub code: String,
    pub name: String,
    /// 最新价（元）；盘前/停牌无成交价时为 0.0。
    pub price: f64,
    /// 涨跌幅（%）；`"-"`/缺失为 `None`。
    pub pct: Option<f64>,
    /// 成交额（元）。
    pub amount: f64,
    /// 总市值（元）。
    pub total_mv: f64,
    /// 换手率（%）。
    pub turnover: f64,
}

/// 全 A 实时快照。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketSnapshot {
    pub rows: Vec<MarketSnapshotRow>,
    /// 抓取时刻（Unix 秒）。
    pub fetched_at: i64,
    /// 行情时间（北京时间 `YYYY-MM-DD HH:MM:SS`），取自行情源时间字段，缺失时为抓取时间。
    pub trade_time: String,
    /// 数据来源：`sina` / `eastmoney`。
    pub source: String,
}

// ---------------------------------------------------------------------------
// 纯函数：代码归一化 / 字段解析 / 时间
// ---------------------------------------------------------------------------

fn value_f64(v: Option<&Value>) -> Option<f64> {
    let x = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() || t == "-" {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        _ => None,
    }?;
    if x.is_finite() {
        Some(x)
    } else {
        None
    }
}

fn value_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn finite_or_zero(x: f64) -> f64 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

/// 归一化行情源证券代码为 `<6位数字>.<SH|SZ|BJ>`：
/// `sh600000`→`600000.SH`、`sz000001`→`000001.SZ`、`bj920000`→`920000.BJ`；
/// 已有后缀 `600000.SH`/`000001.SZ`/`920000.BJ` 保持不变（大小写归一）。
/// 裸 6 位：`920xxx`/`4`/`8` 开头→BJ，`6`/`5`/`9` 开头→SH，`0`/`1`/`2`/`3` 开头→SZ。
pub fn normalize_snapshot_code(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() {
        return None;
    }
    let all_digits = |d: &str| d.len() == 6 && d.bytes().all(|b| b.is_ascii_digit());
    if let Some((digits, exch)) = s.split_once('.') {
        let exch = match exch {
            "SH" | "SS" | "XSHG" => "SH",
            "SZ" | "XSHE" => "SZ",
            "BJ" | "XBSE" => "BJ",
            _ => return None,
        };
        if !all_digits(digits) {
            return None;
        }
        return Some(format!("{digits}.{exch}"));
    }
    if s.len() == 8 {
        let (prefix, digits) = s.split_at(2);
        if matches!(prefix, "SH" | "SZ" | "BJ") && all_digits(digits) {
            return Some(format!("{digits}.{prefix}"));
        }
    }
    if !all_digits(&s) {
        return None;
    }
    let first = s.as_bytes()[0] as char;
    let exch = if s.starts_with("920") || matches!(first, '4' | '8') {
        "BJ"
    } else if matches!(first, '6' | '5' | '9') {
        "SH"
    } else if matches!(first, '0' | '1' | '2' | '3') {
        "SZ"
    } else {
        return None;
    };
    Some(format!("{s}.{exch}"))
}

fn tick_secs(s: &str) -> Option<u32> {
    let t = s.trim();
    let parts: Vec<&str> = t.split(':').collect();
    let (h, m, sec) = match parts.as_slice() {
        [h, m, s] => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?, s.parse::<u32>().ok()?),
        [h, m] => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?, 0),
        _ => return None,
    };
    if h < 24 && m < 60 && sec < 60 {
        Some(h * 3600 + m * 60 + sec)
    } else {
        None
    }
}

fn is_full_datetime(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 19
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7 | 10 | 13 | 16) || c.is_ascii_digit())
}

/// 把行情源时间字段解析为北京时间 `YYYY-MM-DD HH:MM:SS`：
/// - `HH:MM:SS`（新浪 `ticktime`）：日期取 `fetched_at` 的北京时间日期，若补齐时刻晚于抓取时刻 +5 分钟
///   或当天不是交易日，则按自然日向前回退到最近交易日；
/// - `YYYYMMDDHHMMSS`、`YYYY-MM-DD HH:MM:SS`：直接规范化；
/// - 空串/非法：回退 `fetched_at` 的格式化时间。
pub fn format_snapshot_trade_time(ticktime: &str, fetched_at: i64) -> String {
    let t = ticktime.trim();
    if t.is_empty() {
        return format_beijing(fetched_at);
    }
    if is_full_datetime(t) {
        return t.to_string();
    }
    if t.len() == 14 && t.bytes().all(|b| b.is_ascii_digit()) {
        return format!(
            "{}-{}-{} {}:{}:{}",
            &t[0..4],
            &t[4..6],
            &t[6..8],
            &t[8..10],
            &t[10..12],
            &t[12..14]
        );
    }
    let Some(secs) = tick_secs(t) else {
        return format_beijing(fetched_at);
    };
    let (y, m, d, ..) = beijing_parts(fetched_at);
    let hh = secs / 3600;
    let mi = (secs % 3600) / 60;
    let ss = secs % 60;
    let mut ts = unix_from_beijing(y, m, d, hh, mi, ss);
    let mut steps = 0;
    while (ts > fetched_at + 300 || !is_trading_day(ts)) && steps < 15 {
        ts -= 86400;
        steps += 1;
    }
    format_beijing(ts)
}

// ---------------------------------------------------------------------------
// 新浪 hs_a 解析
// ---------------------------------------------------------------------------

/// 解析新浪 `getHQNodeData?node=hs_a` 一页，返回（快照行，本页最晚 `ticktime` 原始字符串）。
/// 单位：`amount` 已是元；`mktcap` 为万元 ×10000 转元；`changepercent="-"`/缺失 → `pct=None`；
/// 缺少代码或代码非法的行被跳过；其余缺失字段按空串/0.0 容错。
pub fn parse_sina_snapshot_page(text: &str) -> Result<(Vec<MarketSnapshotRow>, String)> {
    let v: Value = serde_json::from_str(text).context("新浪全A快照响应不是合法 JSON")?;
    let arr = v.as_array().context("新浪全A快照响应不是数组")?;
    let mut rows = Vec::with_capacity(arr.len());
    let mut max_tick = String::new();
    let mut max_tick_secs: Option<u32> = None;
    for item in arr {
        let raw_symbol = value_str(item.get("symbol"));
        let raw_code = value_str(item.get("code"));
        let code = normalize_snapshot_code(&raw_symbol)
            .or_else(|| normalize_snapshot_code(&raw_code));
        let Some(code) = code else { continue };
        let price = finite_or_zero(value_f64(item.get("trade")).unwrap_or(0.0));
        let pct = value_f64(item.get("changepercent"));
        let amount = finite_or_zero(value_f64(item.get("amount")).unwrap_or(0.0));
        let total_mv = finite_or_zero(
            value_f64(item.get("mktcap")).unwrap_or(0.0) * 10_000.0,
        );
        let turnover = finite_or_zero(value_f64(item.get("turnoverratio")).unwrap_or(0.0));
        let tick = value_str(item.get("ticktime"));
        if let Some(secs) = tick_secs(&tick) {
            if max_tick_secs.map(|m| secs > m).unwrap_or(true) {
                max_tick_secs = Some(secs);
                max_tick = tick;
            }
        }
        rows.push(MarketSnapshotRow {
            code,
            name: value_str(item.get("name")),
            price,
            pct,
            amount,
            total_mv,
            turnover,
        });
    }
    Ok((rows, max_tick))
}

/// 解析新浪 `getHQNodeStockCount` 返回（如 `"5584"`）。
pub fn parse_sina_snapshot_count(text: &str) -> Result<usize> {
    let t = text.trim().trim_matches('"').trim();
    t.parse::<usize>()
        .with_context(|| format!("新浪全A数量无法解析: {t:?}"))
}

// ---------------------------------------------------------------------------
// 东财 clist 解析（兜底）
// ---------------------------------------------------------------------------

fn em_diff_array(v: &Value) -> Vec<&Value> {
    match v.pointer("/data/diff") {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(Value::Object(m)) => m.values().collect(),
        _ => Vec::new(),
    }
}

fn normalize_em_snapshot_code(f12: &str, f13: &str) -> Option<String> {
    let digits = f12.trim().to_ascii_uppercase();
    if digits.contains('.') {
        return normalize_snapshot_code(&digits);
    }
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let exch = if f13.trim() == "1" {
        "SH"
    } else if digits.starts_with("920") || digits.starts_with('4') || digits.starts_with('8') {
        "BJ"
    } else {
        "SZ"
    };
    normalize_snapshot_code(&format!("{digits}.{exch}"))
}

/// 解析东财 clist 一页（`data.diff` 数组或对象），返回（快照行，本页最大 `f124` Unix 秒）。
/// `f6`/`f20` 单位元；`f3="-"`/缺失 → `pct=None`；缺字段按 0.0 容错。
pub fn parse_em_snapshot_page(text: &str) -> Result<(Vec<MarketSnapshotRow>, Option<i64>)> {
    let v: Value = serde_json::from_str(text).context("东财 clist 快照响应不是合法 JSON")?;
    let _data = v
        .get("data")
        .filter(|d| d.is_object())
        .context("东财 clist 快照响应缺少 data")?;
    let mut rows = Vec::new();
    let mut max_ts: Option<i64> = None;
    for item in em_diff_array(&v) {
        let f12 = value_str(item.get("f12"));
        let f13 = value_str(item.get("f13"));
        let Some(code) = normalize_em_snapshot_code(&f12, &f13) else {
            continue;
        };
        let ts = value_f64(item.get("f124"))
            .map(|x| x as i64)
            .filter(|t| *t > 0);
        if let Some(t) = ts {
            if max_ts.map(|m| t > m).unwrap_or(true) {
                max_ts = Some(t);
            }
        }
        rows.push(MarketSnapshotRow {
            code,
            name: value_str(item.get("f14")),
            price: finite_or_zero(value_f64(item.get("f2")).unwrap_or(0.0)),
            pct: value_f64(item.get("f3")),
            amount: finite_or_zero(value_f64(item.get("f6")).unwrap_or(0.0)),
            total_mv: finite_or_zero(value_f64(item.get("f20")).unwrap_or(0.0)),
            turnover: finite_or_zero(value_f64(item.get("f8")).unwrap_or(0.0)),
        });
    }
    Ok((rows, max_ts))
}

// ---------------------------------------------------------------------------
// 抓取
// ---------------------------------------------------------------------------

/// 抓取全 A 实时快照（新浪 hs_a 并发分页优先，失败回退东财 clist 四板块）。
pub fn fetch_market_snapshot() -> Result<MarketSnapshot, String> {
    fetch_market_snapshot_with(&HttpClient::default_client())
}

/// 同 [`fetch_market_snapshot`]，复用外部 [`HttpClient`]（默认并发 [`SINA_SNAPSHOT_CONCURRENCY`]）。
pub fn fetch_market_snapshot_with(client: &HttpClient) -> Result<MarketSnapshot, String> {
    fetch_market_snapshot_with_concurrency(client, SINA_SNAPSHOT_CONCURRENCY)
}

/// 同 [`fetch_market_snapshot_with`]，可指定新浪分页并发数（内部限制在 1..=16）。
pub fn fetch_market_snapshot_with_concurrency(
    client: &HttpClient,
    sina_concurrency: usize,
) -> Result<MarketSnapshot, String> {
    let conc = sina_concurrency.clamp(1, 16);
    match fetch_sina_snapshot(client, conc) {
        Ok((rows, max_tick)) => {
            let fetched_at = now_unix();
            Ok(MarketSnapshot {
                rows,
                fetched_at,
                trade_time: format_snapshot_trade_time(&max_tick, fetched_at),
                source: "sina".into(),
            })
        }
        Err(sina_err) => match fetch_em_snapshot(client) {
            Ok((rows, max_ts)) => {
                let fetched_at = now_unix();
                let trade_time = max_ts
                    .filter(|t| *t > 0)
                    .map(format_beijing)
                    .unwrap_or_else(|| format_beijing(fetched_at));
                Ok(MarketSnapshot {
                    rows,
                    fetched_at,
                    trade_time,
                    source: "eastmoney".into(),
                })
            }
            Err(em_err) => Err(format!(
                "新浪全A快照失败: {sina_err:#}; 东财全A快照失败: {em_err:#}"
            )),
        },
    }
}

fn retry_with_backoff<T>(
    retries: u32,
    backoff: Duration,
    mut task: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut attempt = 0u32;
    loop {
        match task() {
            Ok(v) => return Ok(v),
            Err(e) if attempt >= retries => return Err(e),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(backoff * attempt);
            }
        }
    }
}

fn fetch_sina_snapshot_page(
    client: &HttpClient,
    page: usize,
) -> Result<(Vec<MarketSnapshotRow>, String)> {
    let url = format!(
        "{SINA_SNAPSHOT_URL}?page={page}&num={SINA_SNAPSHOT_PAGE_SIZE}&sort=symbol&asc=1&node=hs_a&symbol=&_s_r_a=page"
    );
    let text = client
        .get_text(&url, &[("Referer", SINA_SNAPSHOT_REFERER)])
        .with_context(|| format!("新浪全A快照第 {page} 页请求失败"))?;
    parse_sina_snapshot_page(&text).with_context(|| format!("新浪全A快照第 {page} 页解析失败"))
}

fn fetch_sina_snapshot_page_retry(
    client: &HttpClient,
    page: usize,
) -> Result<(Vec<MarketSnapshotRow>, String)> {
    retry_with_backoff(
        SINA_SNAPSHOT_PAGE_RETRIES,
        Duration::from_millis(SINA_SNAPSHOT_PAGE_BACKOFF_MS),
        || fetch_sina_snapshot_page(client, page),
    )
    .with_context(|| {
        format!(
            "新浪全A快照第 {page} 页重试 {SINA_SNAPSHOT_PAGE_RETRIES} 次后仍失败"
        )
    })
}

/// 排序固定（`sort=symbol&asc=1`）保证盘中翻页不重不漏；按代码去重并校验数量完整。
fn dedupe_rows(rows: Vec<MarketSnapshotRow>) -> Vec<MarketSnapshotRow> {
    let mut seen = HashSet::with_capacity(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        if seen.insert(r.code.clone()) {
            out.push(r);
        }
    }
    out
}

fn later_tick(a: &str, b: &str) -> String {
    match (tick_secs(a), tick_secs(b)) {
        (Some(x), Some(y)) => {
            if y > x {
                b.to_string()
            } else {
                a.to_string()
            }
        }
        (None, Some(_)) => b.to_string(),
        _ => a.to_string(),
    }
}

fn fetch_sina_snapshot(
    client: &HttpClient,
    concurrency: usize,
) -> Result<(Vec<MarketSnapshotRow>, String)> {
    let count_text = client
        .get_text(SINA_SNAPSHOT_COUNT_URL, &[("Referer", SINA_SNAPSHOT_REFERER)])
        .context("新浪全A快照数量请求失败")?;
    let total = parse_sina_snapshot_count(&count_text)?;
    if total == 0 {
        return Err(anyhow!("新浪全A数量为 0"));
    }
    let pages = total.div_ceil(SINA_SNAPSHOT_PAGE_SIZE);
    let mut all: Vec<MarketSnapshotRow> = Vec::with_capacity(total);
    let mut max_tick = String::new();
    let mut pn = 1usize;
    while pn <= pages {
        let batch: Vec<usize> = (pn..=(pn + concurrency - 1).min(pages)).collect();
        let jobs: Vec<_> = batch
            .iter()
            .map(|&p| move |c: &HttpClient| fetch_sina_snapshot_page_retry(c, p))
            .collect();
        let results = parallel_map(client, jobs);
        for r in results {
            let (rows, tick) = r?;
            max_tick = later_tick(&max_tick, &tick);
            all.extend(rows);
        }
        pn += batch.len();
    }
    let rows = dedupe_rows(all);
    if rows.is_empty() {
        return Err(anyhow!("新浪全A快照结果为空"));
    }
    if rows.len() < total {
        return Err(anyhow!(
            "新浪全A快照分页不完整: 取到 {} 只 / total {}",
            rows.len(),
            total
        ));
    }
    Ok((rows, max_tick))
}

fn em_snapshot_url(fs: &str, pn: usize) -> String {
    format!(
        "{EM_SNAPSHOT_URL}?pn={pn}&pz={EM_SNAPSHOT_PAGE_SIZE}&po=1&np=1&fltt=2&invt=2&fid=f3&fs={fs}&fields={EM_SNAPSHOT_FIELDS}"
    )
}

fn fetch_em_snapshot_page(
    client: &HttpClient,
    fs: &str,
    pn: usize,
) -> Result<(Vec<MarketSnapshotRow>, Option<i64>, usize)> {
    let url = em_snapshot_url(fs, pn);
    let text = client
        .get_text(&url, &[("Referer", EM_SNAPSHOT_REFERER)])
        .with_context(|| format!("东财全A快照请求失败(fs={fs} pn={pn})"))?;
    let total = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.pointer("/data/total").and_then(|t| t.as_u64()))
        .unwrap_or(0) as usize;
    let (rows, max_ts) = parse_em_snapshot_page(&text)
        .with_context(|| format!("东财全A快照解析失败(fs={fs} pn={pn})"))?;
    Ok((rows, max_ts, total))
}

fn fetch_em_board(client: &HttpClient, fs: &str) -> Result<(Vec<MarketSnapshotRow>, Option<i64>)> {
    let (mut rows, mut max_ts, total) = fetch_em_snapshot_page(client, fs, 1)?;
    let pages = if total > 0 {
        total.div_ceil(EM_SNAPSHOT_PAGE_SIZE)
    } else {
        1
    };
    let mut pn = 2usize;
    while pn <= pages {
        let batch: Vec<usize> = (pn..=(pn + EM_SNAPSHOT_CONCURRENCY - 1).min(pages)).collect();
        let jobs: Vec<_> = batch
            .iter()
            .map(|&p| {
                let fs = fs.to_string();
                move |c: &HttpClient| fetch_em_snapshot_page(c, &fs, p)
            })
            .collect();
        let results = parallel_map(client, jobs);
        for r in results {
            let (page_rows, page_ts, _) = r?;
            if let Some(t) = page_ts {
                if max_ts.map(|m| t > m).unwrap_or(true) {
                    max_ts = Some(t);
                }
            }
            rows.extend(page_rows);
        }
        pn += batch.len();
        if pn <= pages {
            std::thread::sleep(Duration::from_millis(EM_SNAPSHOT_BATCH_GAP_MS));
        }
    }
    if total > 0 && rows.len() < total {
        return Err(anyhow!(
            "东财全A快照分页不完整(fs={fs}): 取到 {} / total {}",
            rows.len(),
            total
        ));
    }
    Ok((rows, max_ts))
}

fn fetch_em_snapshot(client: &HttpClient) -> Result<(Vec<MarketSnapshotRow>, Option<i64>)> {
    let mut all = Vec::new();
    let mut max_ts: Option<i64> = None;
    for fs in EM_SNAPSHOT_UNIVERSES {
        let (rows, ts) = fetch_em_board(client, fs)?;
        if let Some(t) = ts {
            if max_ts.map(|m| t > m).unwrap_or(true) {
                max_ts = Some(t);
            }
        }
        all.extend(rows);
    }
    let rows = dedupe_rows(all);
    if rows.is_empty() {
        return Err(anyhow!("东财全A快照返回空"));
    }
    Ok((rows, max_ts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::unix_from_beijing;

    #[test]
    fn normalize_snapshot_code_variants() {
        assert_eq!(normalize_snapshot_code("sh600000").as_deref(), Some("600000.SH"));
        assert_eq!(normalize_snapshot_code("sz000001").as_deref(), Some("000001.SZ"));
        assert_eq!(normalize_snapshot_code("bj920000").as_deref(), Some("920000.BJ"));
        assert_eq!(normalize_snapshot_code("SH600000").as_deref(), Some("600000.SH"));
        assert_eq!(normalize_snapshot_code("bj920001").as_deref(), Some("920001.BJ"));
        // 已有后缀保持不变
        assert_eq!(normalize_snapshot_code("600000.SH").as_deref(), Some("600000.SH"));
        assert_eq!(normalize_snapshot_code("000001.SZ").as_deref(), Some("000001.SZ"));
        assert_eq!(normalize_snapshot_code("920000.BJ").as_deref(), Some("920000.BJ"));
        assert_eq!(normalize_snapshot_code(" 600000.sh ").as_deref(), Some("600000.SH"));
        // 裸代码
        assert_eq!(normalize_snapshot_code("600000").as_deref(), Some("600000.SH"));
        assert_eq!(normalize_snapshot_code("688981").as_deref(), Some("688981.SH"));
        assert_eq!(normalize_snapshot_code("000001").as_deref(), Some("000001.SZ"));
        assert_eq!(normalize_snapshot_code("300750").as_deref(), Some("300750.SZ"));
        assert_eq!(normalize_snapshot_code("920000").as_deref(), Some("920000.BJ"));
        assert_eq!(normalize_snapshot_code("430047").as_deref(), Some("430047.BJ"));
        assert_eq!(normalize_snapshot_code("830799").as_deref(), Some("830799.BJ"));
        // 非法
        assert_eq!(normalize_snapshot_code(""), None);
        assert_eq!(normalize_snapshot_code("abc"), None);
        assert_eq!(normalize_snapshot_code("sh12345"), None);
        assert_eq!(normalize_snapshot_code("600000.HK"), None);
        assert_eq!(normalize_snapshot_code("1234567"), None);
    }

    #[test]
    fn parse_sina_snapshot_page_fields_units_and_tolerance() {
        let fixture = r#"[
          {"symbol":"sh600000","code":"600000","name":"浦发银行","trade":"10.50","changepercent":1.23,
           "amount":123456789,"mktcap":100000.5,"nmc":90000.5,"turnoverratio":0.65,"ticktime":"11:30:00"},
          {"symbol":"sz000001","code":"000001","name":"平安银行","trade":"11.20","changepercent":"-",
           "amount":"-","ticktime":"11:35:57"},
          {"symbol":"bj920000","code":"920000","name":"安徽凤凰","trade":"8.790","changepercent":-1.457,
           "amount":2355009,"mktcap":80586.72,"turnoverratio":0.46037,"ticktime":"11:34:59"},
          {"name":"缺代码","trade":"1.0"}
        ]"#;
        let (rows, max_tick) = parse_sina_snapshot_page(fixture).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(max_tick, "11:35:57");

        assert_eq!(rows[0].code, "600000.SH");
        assert_eq!(rows[0].name, "浦发银行");
        assert!((rows[0].price - 10.50).abs() < 1e-9);
        assert_eq!(rows[0].pct, Some(1.23));
        assert!((rows[0].amount - 123456789.0).abs() < 1e-6);
        // mktcap 万元 → 元
        assert!((rows[0].total_mv - 1_000_005_000.0).abs() < 1e-3);
        assert!((rows[0].turnover - 0.65).abs() < 1e-9);

        // "-" → pct None；缺失数值按 0
        assert_eq!(rows[1].code, "000001.SZ");
        assert_eq!(rows[1].pct, None);
        assert_eq!(rows[1].amount, 0.0);
        assert_eq!(rows[1].total_mv, 0.0);
        assert_eq!(rows[1].turnover, 0.0);

        assert_eq!(rows[2].code, "920000.BJ");
        assert_eq!(rows[2].pct, Some(-1.457));
        assert!((rows[2].total_mv - 805_867_200.0).abs() < 1e-3);

        assert!(parse_sina_snapshot_page("not json").is_err());
        assert!(parse_sina_snapshot_page("{\"a\":1}").is_err());
        let (empty, tick) = parse_sina_snapshot_page("[]").unwrap();
        assert!(empty.is_empty());
        assert_eq!(tick, "");
    }

    #[test]
    fn parse_em_snapshot_page_fields_units_and_tolerance() {
        let fixture = r#"{"rc":0,"data":{"total":3,"diff":[
          {"f12":"600000","f13":1,"f14":"浦发银行","f2":"10.50","f3":1.23,"f6":123456789,"f8":0.65,"f20":50000000000,"f124":1767065400},
          {"f12":"000001","f13":0,"f14":"平安银行","f2":11.2,"f3":"-","f6":"-","f8":"-","f20":"-","f124":1767065401},
          {"f12":"920000","f13":0,"f14":"安徽凤凰","f2":8.79,"f3":-1.457,"f6":2355009,"f8":0.46,"f20":805867200,"f124":0}
        ]}}"#;
        let (rows, max_ts) = parse_em_snapshot_page(fixture).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(max_ts, Some(1767065401));
        assert_eq!(rows[0].code, "600000.SH");
        assert_eq!(rows[0].pct, Some(1.23));
        assert!((rows[0].total_mv - 50_000_000_000.0).abs() < 1e-3);
        assert_eq!(rows[1].code, "000001.SZ");
        assert_eq!(rows[1].pct, None);
        assert_eq!(rows[1].amount, 0.0);
        assert_eq!(rows[1].total_mv, 0.0);
        assert_eq!(rows[2].code, "920000.BJ");

        // data.diff 为对象（非数组）也兼容
        let obj_fixture = r#"{"data":{"total":1,"diff":{"0":{"f12":"300750","f13":0,"f14":"宁德时代","f2":200,"f3":2.5,"f6":1000,"f8":1.0,"f20":1000000,"f124":1767065500}}}}"#;
        let (rows, max_ts) = parse_em_snapshot_page(obj_fixture).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].code, "300750.SZ");
        assert_eq!(max_ts, Some(1767065500));

        assert!(parse_em_snapshot_page("not json").is_err());
        assert!(parse_em_snapshot_page("{\"data\":null}").is_err());
    }

    #[test]
    fn snapshot_trade_time_resolution() {
        // 2026-12-30 12:44:00 北京时间（周三，午休）
        let fetched = unix_from_beijing(2026, 12, 30, 12, 44, 0);
        assert_eq!(
            format_snapshot_trade_time("11:35:57", fetched),
            "2026-12-30 11:35:57"
        );
        // 缺失 → 抓取时间
        assert_eq!(format_snapshot_trade_time("", fetched), "2026-12-30 12:44:00");
        assert_eq!(format_snapshot_trade_time("-", fetched), "2026-12-30 12:44:00");
        // 完整时间 / 东财紧凑格式
        assert_eq!(
            format_snapshot_trade_time("2026-12-30 14:32:01", fetched),
            "2026-12-30 14:32:01"
        );
        assert_eq!(
            format_snapshot_trade_time("20261230143201", fetched),
            "2026-12-30 14:32:01"
        );
        // 盘前抓到昨日收盘的 15:00:00 → 回退上一交易日
        let pre_open = unix_from_beijing(2026, 12, 30, 9, 5, 0);
        assert_eq!(
            format_snapshot_trade_time("15:00:00", pre_open),
            "2026-12-29 15:00:00"
        );
        // 周末抓到 15:00:00 → 回退到周五（2026-12-25）
        let weekend = unix_from_beijing(2026, 12, 27, 10, 0, 0);
        assert_eq!(
            format_snapshot_trade_time("15:00:00", weekend),
            "2026-12-25 15:00:00"
        );
        // 盘中 ticktime 略超前抓取时刻（时钟偏差 ≤5 分钟）保持当天
        let live = unix_from_beijing(2026, 12, 30, 10, 0, 0);
        assert_eq!(
            format_snapshot_trade_time("10:00:02", live),
            "2026-12-30 10:00:02"
        );
    }

    #[test]
    fn snapshot_count_parsing() {
        assert_eq!(parse_sina_snapshot_count("\"5584\"").unwrap(), 5584);
        assert_eq!(parse_sina_snapshot_count(" 5584 \n").unwrap(), 5584);
        assert!(parse_sina_snapshot_count("null").is_err());
    }
}
