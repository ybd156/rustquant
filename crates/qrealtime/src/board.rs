//! 大盘盘面（t30）：指数快照、全 A 涨跌家数分布、涨停/跌停池、行业板块榜、领涨/领跌个股、上证分时。
//!
//! 数据源与 2026-12-28 盘前（北京时间 09:0x）实测（fixture 见 `crates/qrealtime/tests/data/board_*`）：
//!
//! | 数据 | 主源 | 兜底 |
//! |------|------|------|
//! | 指数快照 | 腾讯 `qt.gtimg.cn/q=sh000001,sz399001,sz399006,sh000300,sh000688,bj899050`（GBK，Referer `https://gu.qq.com/`） | 东财 `push2.eastmoney.com/api/qt/ulist.np/get?fltt=2&invt=2&fields=f2,f3,f4,f5,f6,f12,f13,f14,f15,f16,f17,f18,f124&secids=1.000001,0.399001,0.399006,1.000300,1.000688,0.899050` |
//! | 全 A 涨跌家数 | 东财 `push2.eastmoney.com/api/qt/clist/get`（`fs=m:0+t:6,m:0+t:80,m:1+t:23,m:1+t:2` 四个板块分别分页，`pz=100`，拉全 ~5570 只后聚合） | 新浪 `vip.stock.finance.sina.com.cn/.../Market_Center.getHQNodeStockCount?node=hs_a` + `Market_Center.getHQNodeData?...&node=hs_a`（~5584 只，含北交所） |
//! | 涨停池 / 跌停池 | 东财 `push2ex.eastmoney.com/getTopicZTPool` / `getTopicDTPool`（`ut=7eea3edcaed734bea9cbfc24409ed989&dpt=wz.ztzt&pagesize=200&date=YYYYMMDD`；`sort=fbt:asc` / `fund:asc`） | 无 |
//! | 行业板块榜 | 东财 `clist/get?fs=m:90+t:2&fields=f12,f14,f2,f3,f4,f6,f104,f105,f128,f136,f140`（共 495 个板块） | 无 |
//! | 领涨 / 领跌个股 | 东财 `clist/get`（四个板块 `fid=f3&po=1/0` 取前 20，合并排序） | 新浪 `getHQNodeData?sort=changepercent&asc=0/1&node=hs_a` |
//! | 上证分时 | 东财 `push2.eastmoney.com/api/qt/stock/trends2/get?secid=1.000001&fields1=...&fields2=f51..f58&ndays=1`（含均价） | 腾讯 `web.ifzq.gtimg.cn/appstock/app/minute/query?code=sh000001`（累计量额 → 每分钟差分，均价回退为现价） |
//!
//! 实测要点（2026-12-28 09:04–09:15，周一盘前）：
//! - 盘前（09:15 前）东财 ulist / clist 的 `f2/f3/f6` 多数为 `"-"` 或 `0.0`：`f3="-"` 解析为 `None`（`pct: Option<f64>`），涨跌家数统计时按平盘计；
//! - 东财 `push2.eastmoney.com` 连续高频请求会被限流（`curl (56) Failure when receiving data from the peer`），因此 clist 分页用低并发（3）+ 批间 120ms 间隔 + 依赖 `HttpClient` 重试，任何一页失败即整体回退新浪；
//! - `push2ex` 涨停池在盘前 `date=当日` 返回 `tc=0,pool=[]`；`date=最近交易日` 返回数据（如 20261225：`tc=24`）。`rc != 0` 或 `data == null` 视为当日无数据；
//! - 腾讯指数响应字段：`3=现价 4=昨收 30=时间(YYYYMMDDHHMMSS) 31=涨跌 32=涨跌% 35=现价/成交量/成交额(元，精确) 37=成交额(万元)`；
//! - 东财 `f124` 为行情时间（unix 秒）；北证 50 在 ulist 中 `f12=899050`，按代码前缀归 `bj899050`。
//!
//! 约定：
//! - 所有公开函数失败返回 `Err(String)`，不 panic；子项错误隔离（`MarketBoard::errors` 记录 `"indices: ..."` 之类），
//!   只有 `fetch_board` 的所有子项都失败时才返回 `Err`；
//! - `pct` 单位是百分数（`-0.72` 表示 -0.72%）；`amount` 单位是元；`price` 盘前无成交价时为 `0.0`；
//! - 分时的 `volume`/`amount` 是「当分钟」的量/额（腾讯分时的累计值已做差分）；腾讯兜底时 `avg == price`。

use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::{parallel_map, HttpClient};
use crate::time::{beijing_parts, format_beijing, is_trading_day, now_unix};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 6 大指数（固定顺序：code, 名称）。
pub const INDEX_CODES: &[(&str, &str)] = &[
    ("sh000001", "上证指数"),
    ("sz399001", "深证成指"),
    ("sz399006", "创业板指"),
    ("sh000300", "沪深300"),
    ("sh000688", "科创50"),
    ("bj899050", "北证50"),
];

/// 涨跌家数分布桶的固定标签（11 桶，顺序即输出顺序）。
pub const BREADTH_BUCKET_LABELS: [&str; 11] = [
    "跌停", "<-7%", "-7~-5%", "-5~-3%", "-3~0%", "平", "0~3%", "3~5%", "5~7%", ">7%", "涨停",
];

/// 涨停/跌停近似阈值（主板 10%、创业板/科创板 20%、北交所 30%、ST 5% 均按 |pct| >= 9.8 近似）。
pub const LIMIT_UP_PCT: f64 = 9.8;
pub const LIMIT_DOWN_PCT: f64 = -9.8;

const TENCENT_QUOTE_URL: &str = "https://qt.gtimg.cn/q=";
const TENCENT_REFERER: &str = "https://gu.qq.com/";
const TENCENT_MINUTE_URL: &str =
    "https://web.ifzq.gtimg.cn/appstock/app/minute/query?code=sh000001";
/// 腾讯板块榜（申万一级行业 31 个，东财 push2 被限流时的兜底源）。
const TENCENT_BOARD_RANK_URL: &str =
    "https://proxy.finance.qq.com/cgi/cgi-bin/rank/pt/getRank";

const EM_REFERER: &str = "https://quote.eastmoney.com/";
const EM_ULIST_URL: &str = "https://push2.eastmoney.com/api/qt/ulist.np/get";
const EM_CLIST_URL: &str = "https://push2.eastmoney.com/api/qt/clist/get";
const EM_TRENDS2_URL: &str = "https://push2.eastmoney.com/api/qt/stock/trends2/get";
const EM_ZT_POOL_URL: &str = "https://push2ex.eastmoney.com/getTopicZTPool";
const EM_DT_POOL_URL: &str = "https://push2ex.eastmoney.com/getTopicDTPool";
const EM_POOL_UT: &str = "7eea3edcaed734bea9cbfc24409ed989";

const SINA_REFERER: &str = "https://finance.sina.com.cn/";
const SINA_COUNT_URL: &str = "https://vip.stock.finance.sina.com.cn/quotes_service/api/json_v2.php/Market_Center.getHQNodeStockCount?node=hs_a";
const SINA_MARKET_URL: &str = "https://vip.stock.finance.sina.com.cn/quotes_service/api/json_v2.php/Market_Center.getHQNodeData";

/// 全 A 板块（沪主板、深主板、创业板、科创板；北交所不在东财 clist 这四个板块里，新浪兜底含北交所）。
const BREADTH_UNIVERSES: [&str; 4] = ["m:0+t:6", "m:0+t:80", "m:1+t:23", "m:1+t:2"];
const EM_CLIST_PAGE_SIZE: usize = 100;
const EM_CLIST_CONCURRENCY: usize = 3;
const EM_CLIST_BATCH_GAP_MS: u64 = 120;
const SINA_PAGE_SIZE: usize = 100;
const SINA_CONCURRENCY: usize = 4;
/// 新浪全A 单页失败后的额外重试次数与退避基数（毫秒，第 n 次重试等 n × 基数）。
/// 响应被截断等「解析失败」不会触发 `HttpClient` 的传输层重试，因此在页级补一次短重试。
const SINA_PAGE_RETRIES: u32 = 2;
const SINA_PAGE_BACKOFF_MS: u64 = 100;
const EM_POOL_PAGE_SIZE: usize = 200;
const EM_POOL_MAX_PAGES: usize = 10;
/// 盘前/非交易日向前回看的自然日数（覆盖周末 + 节假日）。
const POOL_LOOKBACK_DAYS: i64 = 7;
/// 领涨/领跌榜单条数。
pub const RANK_LIMIT: usize = 20;

const CLIST_FIELDS: &str = "f12,f14,f2,f3,f6,f8";
const SECTOR_FIELDS: &str = "f12,f14,f2,f3,f4,f6,f104,f105,f128,f136,f140";

// ---------------------------------------------------------------------------
// 结构
// ---------------------------------------------------------------------------

/// 指数快照。`amount` 单位元；`time` 为行情时间（`YYYY-MM-DD HH:MM:SS`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexQuote {
    pub code: String,
    pub name: String,
    pub price: f64,
    pub change: f64,
    pub pct: f64,
    pub amount: f64,
    pub time: String,
}

/// 涨跌分布桶。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BreadthBucket {
    pub label: String,
    pub count: usize,
}

/// 全 A 涨跌家数与分布（11 桶见 [`BREADTH_BUCKET_LABELS`]）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketBreadth {
    pub up: usize,
    pub down: usize,
    pub flat: usize,
    pub limit_up: usize,
    pub limit_down: usize,
    pub buckets: Vec<BreadthBucket>,
    pub total: usize,
}

/// 涨停/跌停池个股（也用于领涨/领跌榜；榜单的 `reason/streak/first_time/last_time` 为空/0）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LimitStock {
    pub code: String,
    pub name: String,
    pub price: f64,
    pub pct: f64,
    pub amount: f64,
    pub turnover: f64,
    pub reason: String,
    pub streak: u32,
    pub first_time: String,
    pub last_time: String,
}

/// 行业板块行情。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SectorQuote {
    pub code: String,
    pub name: String,
    pub pct: f64,
    pub change: f64,
    pub price: f64,
    pub amount: f64,
    pub up: usize,
    pub down: usize,
    pub leader: String,
    pub leader_pct: f64,
}

/// 分时点。`time` 为 `HH:MM`；`volume`/`amount` 为当分钟的量/额；`avg` 为均价（腾讯兜底时等于 `price`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MinutePoint {
    pub time: String,
    pub price: f64,
    pub avg: f64,
    pub volume: f64,
    pub amount: f64,
}

/// 盘面总览（各子项错误隔离，`errors` 记录失败子项）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MarketBoard {
    pub indices: Vec<IndexQuote>,
    pub breadth: MarketBreadth,
    pub sectors: Vec<SectorQuote>,
    pub limit_up: Vec<LimitStock>,
    pub limit_down: Vec<LimitStock>,
    pub leaders: Vec<LimitStock>,
    pub laggards: Vec<LimitStock>,
    pub sh_intraday: Vec<MinutePoint>,
    pub errors: Vec<String>,
}

/// 东财 clist 一行（涨跌幅榜/涨跌家数分页用）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClistRow {
    pub code: String,
    pub name: String,
    pub price: f64,
    /// `f3="-"`（盘前/停牌）时为 `None`。
    pub pct: Option<f64>,
    pub amount: f64,
    pub turnover: f64,
}

/// 东财 clist 一页。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClistPage {
    pub total: usize,
    pub rows: Vec<ClistRow>,
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn val_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_f64(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(0.0)
}

fn dash_to_empty(s: String) -> String {
    if s == "-" {
        String::new()
    } else {
        s
    }
}

fn em_diff_array(v: &Value) -> Vec<&Value> {
    match v.pointer("/data/diff") {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(Value::Object(m)) => m.values().collect(),
        _ => Vec::new(),
    }
}

/// 把东财的 `YYYYMMDDHHMMSS` 字符串格式化成 `YYYY-MM-DD HH:MM:SS`（腾讯指数/分时用）。
pub fn format_tencent_time(raw: &str) -> String {
    let s = raw.trim();
    if s.len() == 14 && s.bytes().all(|b| b.is_ascii_digit()) {
        format!(
            "{}-{}-{} {}:{}:{}",
            &s[0..4],
            &s[4..6],
            &s[6..8],
            &s[8..10],
            &s[10..12],
            &s[12..14]
        )
    } else {
        s.to_string()
    }
}

/// 东财涨跌停池的时间字段是 `HHMMSS` 整数（如 `92500` → `09:25:00`）；`0`/非法值返回空串。
pub fn format_hhmmss(raw: u64) -> String {
    if raw == 0 {
        return String::new();
    }
    let hh = raw / 10_000;
    let mm = (raw % 10_000) / 100;
    let ss = raw % 100;
    if hh > 23 || mm > 59 || ss > 59 {
        return String::new();
    }
    format!("{hh:02}:{mm:02}:{ss:02}")
}

// ---------------------------------------------------------------------------
// 指数快照
// ---------------------------------------------------------------------------

/// 抓取 6 大指数快照（腾讯主源，失败降级东财）。
pub fn fetch_index_quotes() -> Result<Vec<IndexQuote>, String> {
    fetch_index_quotes_with(&HttpClient::default_client())
}

/// 同 [`fetch_index_quotes`]，复用外部 `HttpClient`。
pub fn fetch_index_quotes_with(client: &HttpClient) -> Result<Vec<IndexQuote>, String> {
    let tencent = fetch_index_tencent(client);
    if let Ok(v) = &tencent {
        if !v.is_empty() {
            return Ok(v.clone());
        }
    }
    match fetch_index_em(client) {
        Ok(v) => Ok(v),
        Err(em) => Err(match tencent {
            Err(tx) => format!("腾讯指数失败: {tx:#}; 东财指数失败: {em:#}"),
            Ok(_) => format!("腾讯指数为空; 东财指数失败: {em:#}"),
        }),
    }
}

fn fetch_index_tencent(client: &HttpClient) -> Result<Vec<IndexQuote>> {
    let syms: Vec<&str> = INDEX_CODES.iter().map(|(c, _)| *c).collect();
    let url = format!("{TENCENT_QUOTE_URL}{}", syms.join(","));
    let text = client
        .get_gbk(&url, &[("Referer", TENCENT_REFERER)])
        .context("腾讯指数请求失败")?;
    let out = parse_tencent_indices(&text);
    if out.is_empty() {
        return Err(anyhow!("腾讯指数响应无法解析"));
    }
    Ok(out)
}

fn fetch_index_em(client: &HttpClient) -> Result<Vec<IndexQuote>> {
    let secids = "1.000001,0.399001,0.399006,1.000300,1.000688,0.899050";
    let url = format!(
        "{EM_ULIST_URL}?fltt=2&invt=2&fields=f2,f3,f4,f5,f6,f12,f13,f14,f15,f16,f17,f18,f124&secids={secids}"
    );
    let text = client
        .get_text(&url, &[("Referer", EM_REFERER)])
        .context("东财指数请求失败")?;
    parse_em_indices(&text)
}

/// 解析腾讯指数批量响应（`v_sh000001="1~上证指数~000001~..."`，GBK 已解码为 UTF-8）。
///
/// 输出按 [`INDEX_CODES`] 固定顺序；缺失的指数跳过。
pub fn parse_tencent_indices(text: &str) -> Vec<IndexQuote> {
    let mut found: Vec<Option<IndexQuote>> = vec![None; INDEX_CODES.len()];
    for line in text.lines() {
        let line = line.trim();
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim().trim_start_matches("v_");
        let Some(pos) = INDEX_CODES.iter().position(|(c, _)| *c == key) else {
            continue;
        };
        let raw = line[eq + 1..]
            .trim()
            .trim_end_matches(';')
            .trim()
            .trim_matches('"');
        let f: Vec<&str> = raw.split('~').collect();
        if f.len() < 38 {
            continue;
        }
        // f[35] = "现价/成交量/成交额(元)"，精确值；缺省退回 f[37]（万元）× 10000。
        let amount = f[35]
            .split('/')
            .nth(2)
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or_else(|| parse_f64(f[37]) * 10_000.0);
        let name = if f[1].trim().is_empty() {
            INDEX_CODES[pos].1.to_string()
        } else {
            f[1].trim().to_string()
        };
        found[pos] = Some(IndexQuote {
            code: key.to_string(),
            name,
            price: parse_f64(f[3]),
            change: parse_f64(f[31]),
            pct: parse_f64(f[32]),
            amount,
            time: format_tencent_time(f[30]),
        });
    }
    found.into_iter().flatten().collect()
}

/// 解析东财 ulist 指数响应。盘前无价（`f2="-"`）时 `price=0.0`。
pub fn parse_em_indices(text: &str) -> Result<Vec<IndexQuote>> {
    let v: Value = serde_json::from_str(text).context("东财指数响应不是合法 JSON")?;
    let diff = v
        .pointer("/data/diff")
        .and_then(|d| d.as_array())
        .context("东财指数响应缺少 data.diff")?;
    let mut found: Vec<Option<IndexQuote>> = vec![None; INDEX_CODES.len()];
    for r in diff {
        let code = em_index_code(&val_str(r.get("f12")), &val_str(r.get("f13")));
        let Some(pos) = INDEX_CODES.iter().position(|(c, _)| *c == code) else {
            continue;
        };
        let ts = val_f64(r.get("f124")).unwrap_or(0.0) as i64;
        let time = if ts > 0 {
            format_beijing(ts)
        } else {
            String::new()
        };
        let name = {
            let n = val_str(r.get("f14"));
            if n.is_empty() {
                INDEX_CODES[pos].1.to_string()
            } else {
                n
            }
        };
        found[pos] = Some(IndexQuote {
            code,
            name,
            price: val_f64(r.get("f2")).unwrap_or(0.0),
            change: val_f64(r.get("f4")).unwrap_or(0.0),
            pct: val_f64(r.get("f3")).unwrap_or(0.0),
            amount: val_f64(r.get("f6")).unwrap_or(0.0),
            time,
        });
    }
    let out: Vec<IndexQuote> = found.into_iter().flatten().collect();
    if out.is_empty() {
        return Err(anyhow!("东财指数响应中没有可识别的指数"));
    }
    Ok(out)
}

/// 东财指数代码 → 带市场前缀的代码（`f13=1` 沪，`0` 深；北交所 899/920 开头归 `bj`）。
fn em_index_code(code6: &str, market: &str) -> String {
    if code6.starts_with("899") || code6.starts_with("920") {
        return format!("bj{code6}");
    }
    match market {
        "1" => format!("sh{code6}"),
        _ => format!("sz{code6}"),
    }
}

// ---------------------------------------------------------------------------
// 东财 clist（涨跌家数 / 涨跌幅榜 / 行业板块）
// ---------------------------------------------------------------------------

fn clist_url(fs: &str, pn: usize, pz: usize, fid: &str, po: u8, fields: &str) -> String {
    format!(
        "{EM_CLIST_URL}?pn={pn}&pz={pz}&po={po}&np=1&fltt=2&invt=2&fid={fid}&fs={fs}&fields={fields}"
    )
}

fn fetch_clist_text(
    client: &HttpClient,
    fs: &str,
    pn: usize,
    pz: usize,
    fid: &str,
    po: u8,
    fields: &str,
) -> Result<String> {
    let url = clist_url(fs, pn, pz, fid, po, fields);
    client
        .get_text(&url, &[("Referer", EM_REFERER)])
        .with_context(|| format!("东财 clist 请求失败(fs={fs} pn={pn})"))
}

fn fetch_clist_page(
    client: &HttpClient,
    fs: &str,
    pn: usize,
    pz: usize,
    fid: &str,
    po: u8,
) -> Result<ClistPage> {
    let text = fetch_clist_text(client, fs, pn, pz, fid, po, CLIST_FIELDS)?;
    parse_em_clist(&text).with_context(|| format!("东财 clist 解析失败(fs={fs} pn={pn})"))
}

/// 解析东财 clist 响应（`data.diff` 数组或对象均可）。`f3="-"` → `pct=None`。
pub fn parse_em_clist(text: &str) -> Result<ClistPage> {
    let v: Value = serde_json::from_str(text).context("clist 响应不是合法 JSON")?;
    let data = v
        .get("data")
        .filter(|d| d.is_object())
        .context("clist 响应缺少 data")?;
    let total = data.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;
    let rows = em_diff_array(&v)
        .into_iter()
        .map(|r| ClistRow {
            code: val_str(r.get("f12")),
            name: val_str(r.get("f14")),
            price: val_f64(r.get("f2")).unwrap_or(0.0),
            pct: val_f64(r.get("f3")),
            amount: val_f64(r.get("f6")).unwrap_or(0.0),
            turnover: val_f64(r.get("f8")).unwrap_or(0.0),
        })
        .collect();
    Ok(ClistPage { total, rows })
}

/// 拉取某个 `fs` 板块的全部分页（`fid=f3, po=1` 按涨跌幅倒序）。
fn fetch_clist_pages(
    client: &HttpClient,
    fs: &str,
    pz: usize,
    fid: &str,
    po: u8,
) -> Result<Vec<ClistRow>> {
    let first = fetch_clist_page(client, fs, 1, pz, fid, po)?;
    let total = first.total;
    let mut rows = first.rows;
    let pz = pz.max(1);
    let pages = total.div_ceil(pz);
    let mut pn = 2usize;
    while pn <= pages {
        let batch: Vec<usize> = (pn..=(pn + EM_CLIST_CONCURRENCY - 1).min(pages)).collect();
        let jobs: Vec<_> = batch
            .iter()
            .map(|&p| {
                let fs = fs.to_string();
                let fid = fid.to_string();
                move |c: &HttpClient| fetch_clist_page(c, &fs, p, pz, &fid, po)
            })
            .collect();
        let results = parallel_map(client, jobs);
        for r in results {
            rows.extend(r?.rows);
        }
        pn += batch.len();
        if pn <= pages {
            std::thread::sleep(Duration::from_millis(EM_CLIST_BATCH_GAP_MS));
        }
    }
    if total > 0 && rows.len() < total {
        return Err(anyhow!(
            "东财 clist 分页不完整: 取到 {} / total {}",
            rows.len(),
            total
        ));
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// 全 A 涨跌家数
// ---------------------------------------------------------------------------

/// 按涨跌幅（百分数）归入 11 桶之一（见 [`BREADTH_BUCKET_LABELS`]）。
pub fn bucket_index(pct: f64) -> usize {
    let p = if pct.is_finite() { pct } else { 0.0 };
    if p <= LIMIT_DOWN_PCT {
        0
    } else if p < -7.0 {
        1
    } else if p < -5.0 {
        2
    } else if p < -3.0 {
        3
    } else if p < 0.0 {
        4
    } else if p == 0.0 {
        5
    } else if p < 3.0 {
        6
    } else if p < 5.0 {
        7
    } else if p < 7.0 {
        8
    } else if p < LIMIT_UP_PCT {
        9
    } else {
        10
    }
}

/// 把全 A 涨跌幅序列聚合成涨跌家数分布。`None`（盘前/停牌无涨跌幅）按平盘计。
pub fn aggregate_breadth(pcts: &[Option<f64>]) -> MarketBreadth {
    let mut counts = [0usize; 11];
    let (mut up, mut down) = (0usize, 0usize);
    for p in pcts {
        let v = p.unwrap_or(0.0);
        let v = if v.is_finite() { v } else { 0.0 };
        counts[bucket_index(v)] += 1;
        if v > 0.0 {
            up += 1;
        } else if v < 0.0 {
            down += 1;
        }
    }
    let buckets = BREADTH_BUCKET_LABELS
        .iter()
        .zip(counts.iter())
        .map(|(label, count)| BreadthBucket {
            label: (*label).to_string(),
            count: *count,
        })
        .collect();
    MarketBreadth {
        up,
        down,
        flat: pcts.len() - up - down,
        limit_up: counts[10],
        limit_down: counts[0],
        buckets,
        total: pcts.len(),
    }
}

/// 全 A 涨跌家数与分布（东财分板块分页聚合，失败回退新浪全 A）。
pub fn fetch_breadth() -> Result<MarketBreadth, String> {
    fetch_breadth_with(&HttpClient::default_client())
}

/// 同 [`fetch_breadth`]，复用外部 `HttpClient`。
///
/// 新浪优先（`hs_a` 共 56 页、含北交所），东财 clist 兜底。
/// 实测（2026-12-28）东财 clist 连发 60+ 请求后会被限流（TLS 连接被重置 / `000`），
/// 因此把 56 页的新浪放前面；两者都失败才返回 `Err`。
pub fn fetch_breadth_with(client: &HttpClient) -> Result<MarketBreadth, String> {
    match fetch_sina_breadth(client) {
        Ok(p) => Ok(aggregate_breadth(&p)),
        Err(sina) => {
            let mut em_errs: Vec<String> = Vec::new();
            let mut pcts: Vec<Option<f64>> = Vec::new();
            for fs in BREADTH_UNIVERSES {
                match fetch_clist_pages(client, fs, EM_CLIST_PAGE_SIZE, "f3", 1) {
                    Ok(rows) => pcts.extend(rows.into_iter().map(|r| r.pct)),
                    Err(e) => {
                        em_errs.push(format!("{fs}: {e:#}"));
                        break;
                    }
                }
            }
            if em_errs.is_empty() && !pcts.is_empty() {
                return Ok(aggregate_breadth(&pcts));
            }
            Err(if em_errs.is_empty() {
                format!("新浪全A失败: {sina:#}; 东财全A返回空")
            } else {
                format!(
                    "新浪全A失败: {sina:#}; 东财全A失败（{}）",
                    em_errs.join("; ")
                )
            })
        }
    }
}

fn fetch_sina_breadth(client: &HttpClient) -> Result<Vec<Option<f64>>> {
    let count_text = client
        .get_text(SINA_COUNT_URL, &[("Referer", SINA_REFERER)])
        .context("新浪全A数量请求失败")?;
    let total = parse_sina_count(&count_text)?;
    if total == 0 {
        return Err(anyhow!("新浪全A数量为 0"));
    }
    let pages = total.div_ceil(SINA_PAGE_SIZE);
    let mut all: Vec<Option<f64>> = Vec::with_capacity(total);
    let mut pn = 1usize;
    while pn <= pages {
        let batch: Vec<usize> = (pn..=(pn + SINA_CONCURRENCY - 1).min(pages)).collect();
        let jobs: Vec<_> = batch
            .iter()
            .map(|&p| move |c: &HttpClient| fetch_sina_page_retry(c, p))
            .collect();
        let results = parallel_map(client, jobs);
        for r in results {
            all.extend(r?);
        }
        pn += batch.len();
    }
    if all.is_empty() {
        return Err(anyhow!("新浪全A分页结果为空"));
    }
    Ok(all)
}

/// 带短退避重试地执行 `task`：最多 `1 + retries` 次尝试，第 n 次失败后等待 n × `backoff`；
/// 全部失败返回最后一次错误。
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

/// 抓取新浪全A 单页，解析失败/请求失败时按 `SINA_PAGE_RETRIES` 重试。
fn fetch_sina_page_retry(client: &HttpClient, page: usize) -> Result<Vec<Option<f64>>> {
    retry_with_backoff(
        SINA_PAGE_RETRIES,
        Duration::from_millis(SINA_PAGE_BACKOFF_MS),
        || fetch_sina_page(client, page),
    )
    .with_context(|| format!("新浪全A第 {page} 页重试 {SINA_PAGE_RETRIES} 次后仍失败"))
}

fn fetch_sina_page(client: &HttpClient, page: usize) -> Result<Vec<Option<f64>>> {
    let url = format!(
        "{SINA_MARKET_URL}?page={page}&num={SINA_PAGE_SIZE}&sort=changepercent&asc=0&node=hs_a&symbol=&_s_r_a=page"
    );
    let text = client
        .get_text(&url, &[("Referer", SINA_REFERER)])
        .with_context(|| format!("新浪全A第 {page} 页请求失败"))?;
    parse_sina_market(&text).with_context(|| format!("新浪全A第 {page} 页解析失败"))
}

/// 解析新浪 `getHQNodeStockCount` 返回（如 `"5584"`）。
pub fn parse_sina_count(text: &str) -> Result<usize> {
    let t = text.trim().trim_matches('"').trim();
    t.parse::<usize>()
        .with_context(|| format!("新浪全A数量无法解析: {t:?}"))
}

/// 解析新浪 `getHQNodeData` 一页，返回各股 `changepercent`（百分数）。
pub fn parse_sina_market(text: &str) -> Result<Vec<Option<f64>>> {
    let v: Value = serde_json::from_str(text).context("新浪全A响应不是合法 JSON")?;
    let arr = v.as_array().context("新浪全A响应不是数组")?;
    Ok(arr
        .iter()
        .map(|r| val_f64(r.get("changepercent")))
        .collect())
}

// ---------------------------------------------------------------------------
// 涨停池 / 跌停池
// ---------------------------------------------------------------------------

/// 涨停/跌停池（`up=true` 涨停池，`false` 跌停池）。盘前/非交易日自动回退到最近一个有数据的日期。
pub fn fetch_limit_pool(up: bool) -> Result<Vec<LimitStock>, String> {
    fetch_limit_pool_with(&HttpClient::default_client(), up)
}

/// 同 [`fetch_limit_pool`]，复用外部 `HttpClient`。
pub fn fetch_limit_pool_with(client: &HttpClient, up: bool) -> Result<Vec<LimitStock>, String> {
    fetch_pool_with_date_fallback(client, up).map_err(|e| {
        format!(
            "{}抓取失败: {e:#}",
            if up { "涨停池" } else { "跌停池" }
        )
    })
}

/// 涨停池。
pub fn fetch_limit_up_pool() -> Result<Vec<LimitStock>, String> {
    fetch_limit_pool(true)
}

/// 跌停池。
pub fn fetch_limit_down_pool() -> Result<Vec<LimitStock>, String> {
    fetch_limit_pool(false)
}

/// 涨停池（复用 `HttpClient`）。
pub fn fetch_limit_up_pool_with(client: &HttpClient) -> Result<Vec<LimitStock>, String> {
    fetch_limit_pool_with(client, true)
}

/// 跌停池（复用 `HttpClient`）。
pub fn fetch_limit_down_pool_with(client: &HttpClient) -> Result<Vec<LimitStock>, String> {
    fetch_limit_pool_with(client, false)
}

fn fetch_pool_page(
    client: &HttpClient,
    up: bool,
    date: &str,
    page: usize,
) -> Result<(usize, Vec<LimitStock>)> {
    let base = if up { EM_ZT_POOL_URL } else { EM_DT_POOL_URL };
    let sort = if up { "fbt:asc" } else { "fund:asc" };
    let cache = now_unix();
    let url = format!(
        "{base}?ut={EM_POOL_UT}&dpt=wz.ztzt&Pageindex={page}&pagesize={EM_POOL_PAGE_SIZE}&sort={sort}&date={date}&_={cache}"
    );
    let text = client
        .get_text(&url, &[("Referer", EM_REFERER)])
        .with_context(|| format!("涨跌停池请求失败(date={date} page={page})"))?;
    parse_limit_pool(&text, up).with_context(|| format!("涨跌停池解析失败(date={date} page={page})"))
}

fn fetch_pool_for_date(client: &HttpClient, up: bool, date: &str) -> Result<Vec<LimitStock>> {
    let mut all = Vec::new();
    let mut page = 0usize;
    loop {
        let (tc, mut items) = fetch_pool_page(client, up, date, page)?;
        let n = items.len();
        all.append(&mut items);
        if n == 0 || all.len() >= tc || page + 1 >= EM_POOL_MAX_PAGES {
            break;
        }
        page += 1;
    }
    Ok(all)
}

/// 待查询的日期候选（`YYYYMMDD`）：当日；盘前（<09:25）或非交易日时追加前 1..=7 个自然日。
fn pool_date_candidates(now: i64) -> Vec<String> {
    let (y, m, d, hh, mi, _) = beijing_parts(now);
    let mut out = vec![format!("{y:04}{m:02}{d:02}")];
    if (hh, mi) < (9, 25) || !is_trading_day(now) {
        for back in 1..=POOL_LOOKBACK_DAYS {
            let (y2, m2, d2, _, _, _) = beijing_parts(now - back * 86_400);
            out.push(format!("{y2:04}{m2:02}{d2:02}"));
        }
    }
    out
}

fn fetch_pool_with_date_fallback(client: &HttpClient, up: bool) -> Result<Vec<LimitStock>> {
    let mut last_err: Option<anyhow::Error> = None;
    for date in pool_date_candidates(now_unix()) {
        match fetch_pool_for_date(client, up, &date) {
            Ok(items) if !items.is_empty() => return Ok(items),
            Ok(_) => continue,
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        Some(e) => Err(e),
        None => Ok(Vec::new()),
    }
}

/// 解析涨跌停池响应，返回 `(tc 总数, 当页条目)`。`rc != 0` 视为错误；`data == null` 视为当日无数据。
pub fn parse_limit_pool(text: &str, up: bool) -> Result<(usize, Vec<LimitStock>)> {
    let v: Value = serde_json::from_str(text).context("涨跌停池响应不是合法 JSON")?;
    if let Some(rc) = v.get("rc").and_then(|x| x.as_i64()) {
        if rc != 0 {
            return Err(anyhow!("涨跌停池返回 rc={rc}"));
        }
    }
    let Some(data) = v.get("data").filter(|d| d.is_object()) else {
        return Ok((0, Vec::new()));
    };
    let tc = data.get("tc").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
    let pool = data
        .get("pool")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    let items = pool.iter().map(|r| parse_pool_item(r, up)).collect();
    Ok((tc, items))
}

/// 解析涨停池响应（忽略 `tc`）。
pub fn parse_zt_pool(text: &str) -> Result<Vec<LimitStock>> {
    parse_limit_pool(text, true).map(|(_, v)| v)
}

/// 解析跌停池响应（忽略 `tc`）。
pub fn parse_dt_pool(text: &str) -> Result<Vec<LimitStock>> {
    parse_limit_pool(text, false).map(|(_, v)| v)
}

fn parse_pool_item(r: &Value, up: bool) -> LimitStock {
    let first_time = if up {
        format_hhmmss(val_f64(r.get("fbt")).unwrap_or(0.0).max(0.0) as u64)
    } else {
        String::new()
    };
    let streak = if up {
        r.get("lbc").and_then(|x| x.as_u64()).unwrap_or(0) as u32
    } else {
        r.get("days").and_then(|x| x.as_u64()).unwrap_or(0) as u32
    };
    LimitStock {
        code: val_str(r.get("c")),
        name: val_str(r.get("n")),
        price: val_f64(r.get("p")).unwrap_or(0.0) / 1000.0,
        pct: val_f64(r.get("zdp")).unwrap_or(0.0),
        amount: val_f64(r.get("amount")).unwrap_or(0.0),
        turnover: val_f64(r.get("hs")).unwrap_or(0.0),
        reason: val_str(r.get("hybk")),
        streak,
        first_time,
        last_time: format_hhmmss(val_f64(r.get("lbt")).unwrap_or(0.0).max(0.0) as u64),
    }
}

// ---------------------------------------------------------------------------
// 行业板块榜
// ---------------------------------------------------------------------------

/// 解析东财行业板块 clist 响应（字段见 `SECTOR_FIELDS`）。
pub fn parse_sectors(text: &str) -> Result<Vec<SectorQuote>> {
    let v: Value = serde_json::from_str(text).context("行业板块响应不是合法 JSON")?;
    let rows = em_diff_array(&v)
        .into_iter()
        .map(|r| SectorQuote {
            code: val_str(r.get("f12")),
            name: val_str(r.get("f14")),
            pct: val_f64(r.get("f3")).unwrap_or(0.0),
            change: val_f64(r.get("f4")).unwrap_or(0.0),
            price: val_f64(r.get("f2")).unwrap_or(0.0),
            amount: val_f64(r.get("f6")).unwrap_or(0.0),
            up: val_f64(r.get("f104")).unwrap_or(0.0).max(0.0) as usize,
            down: val_f64(r.get("f105")).unwrap_or(0.0).max(0.0) as usize,
            leader: dash_to_empty(val_str(r.get("f128"))),
            leader_pct: val_f64(r.get("f136")).unwrap_or(0.0),
        })
        .collect();
    Ok(rows)
}

/// 抓取行业板块涨跌榜（`m:90+t:2`，全部板块按涨跌幅倒序）。
pub fn fetch_sectors() -> Result<Vec<SectorQuote>, String> {
    fetch_sectors_with(&HttpClient::default_client())
}

/// 同 [`fetch_sectors`]，复用外部 `HttpClient`。
///
/// 东财 `m:90+t:2`（约 495 个细分行业板块）优先，失败时兜底腾讯板块榜
/// （申万一级 31 个行业：`proxy.finance.qq.com/.../rank/pt/getRank?board_type=hy`）。
pub fn fetch_sectors_with(client: &HttpClient) -> Result<Vec<SectorQuote>, String> {
    fetch_sectors_inner(client).map_err(|e| format!("行业板块抓取失败: {e:#}"))
}

fn fetch_sectors_inner(client: &HttpClient) -> Result<Vec<SectorQuote>> {
    let mut rows = match fetch_sectors_em(client) {
        Ok(rows) => rows,
        Err(em) => match fetch_sectors_tencent(client) {
            Ok(rows) => rows,
            Err(tx) => {
                return Err(anyhow!(
                    "东财行业板块失败: {em:#}; 腾讯板块榜失败: {tx:#}"
                ))
            }
        },
    };
    rows.sort_by(|a, b| {
        b.pct
            .partial_cmp(&a.pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.code.cmp(&b.code))
    });
    Ok(rows)
}

/// 东财行业板块（多页 clist）。
fn fetch_sectors_em(client: &HttpClient) -> Result<Vec<SectorQuote>> {
    let first_text = fetch_clist_text(
        client,
        "m:90+t:2",
        1,
        EM_CLIST_PAGE_SIZE,
        "f3",
        1,
        SECTOR_FIELDS,
    )?;
    let v: Value = serde_json::from_str(&first_text).context("行业板块首页不是合法 JSON")?;
    let total = v
        .pointer("/data/total")
        .and_then(|t| t.as_u64())
        .unwrap_or(0) as usize;
    let mut rows = parse_sectors(&first_text)?;
    let pages = total.div_ceil(EM_CLIST_PAGE_SIZE);
    let mut pn = 2usize;
    while pn <= pages {
        let batch: Vec<usize> = (pn..=(pn + EM_CLIST_CONCURRENCY - 1).min(pages)).collect();
        let jobs: Vec<_> = batch
            .iter()
            .map(|&p| {
                move |c: &HttpClient| {
                    fetch_clist_text(c, "m:90+t:2", p, EM_CLIST_PAGE_SIZE, "f3", 1, SECTOR_FIELDS)
                }
            })
            .collect();
        let results = parallel_map(client, jobs);
        for r in results {
            rows.extend(parse_sectors(&r?)?);
        }
        pn += batch.len();
        if pn <= pages {
            std::thread::sleep(Duration::from_millis(EM_CLIST_BATCH_GAP_MS));
        }
    }
    Ok(rows)
}

/// 解析腾讯板块榜 `rank/pt/getRank?board_type=hy`。
///
/// 字段：`code`（如 `pt01801120`）、`name`、`zxj` 指数点位、`zd` 涨跌点、
/// `zdf` 涨跌幅%、`turnover` 成交额（**万元**，这里 ×10000 转元）、
/// `zgb` `"涨/跌"` 家数、`lzg` 领涨股 `{name, zdf, ...}`。
pub fn parse_tencent_sectors(text: &str) -> Result<Vec<SectorQuote>> {
    let v: Value = serde_json::from_str(text).context("腾讯板块榜响应不是合法 JSON")?;
    let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
    if code != 0 {
        return Err(anyhow!(
            "腾讯板块榜返回错误: code={code} msg={}",
            val_str(v.get("msg"))
        ));
    }
    let list = v
        .pointer("/data/rank_list")
        .and_then(|x| x.as_array())
        .context("腾讯板块榜缺少 data.rank_list")?;
    let mut out = Vec::with_capacity(list.len());
    for r in list {
        let name = val_str(r.get("name"));
        if name.is_empty() {
            continue;
        }
        let (up, down) = parse_zgb(&val_str(r.get("zgb")));
        let lzg = r.get("lzg");
        out.push(SectorQuote {
            code: val_str(r.get("code")),
            name,
            pct: val_f64(r.get("zdf")).unwrap_or(0.0),
            change: val_f64(r.get("zd")).unwrap_or(0.0),
            price: val_f64(r.get("zxj")).unwrap_or(0.0),
            amount: val_f64(r.get("turnover")).unwrap_or(0.0) * 10_000.0,
            up,
            down,
            leader: lzg.map(|l| val_str(l.get("name"))).unwrap_or_default(),
            leader_pct: lzg.and_then(|l| val_f64(l.get("zdf"))).unwrap_or(0.0),
        });
    }
    Ok(out)
}

/// 拆腾讯 `zgb` 字段（`"12/122"` → `(12, 122)`，即涨家数/跌家数）。
fn parse_zgb(s: &str) -> (usize, usize) {
    let mut it = s.split('/');
    let up = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
    let down = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0);
    (up, down)
}

/// 腾讯板块榜兜底：一次请求返回全部 31 个申万一级行业。
fn fetch_sectors_tencent(client: &HttpClient) -> Result<Vec<SectorQuote>> {
    let url = format!(
        "{TENCENT_BOARD_RANK_URL}?board_type=hy&sort_type=price&direct=down&offset=0&count=100"
    );
    let text = client
        .get_text(&url, &[("Referer", TENCENT_REFERER)])
        .context("腾讯板块榜请求失败")?;
    let rows = parse_tencent_sectors(&text).context("腾讯板块榜解析失败")?;
    if rows.is_empty() {
        return Err(anyhow!("腾讯板块榜返回空"));
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// 领涨 / 领跌个股
// ---------------------------------------------------------------------------

fn clist_row_to_limit_stock(r: ClistRow) -> LimitStock {
    LimitStock {
        code: r.code,
        name: r.name,
        price: r.price,
        pct: r.pct.unwrap_or(0.0),
        amount: r.amount,
        turnover: r.turnover,
        reason: String::new(),
        streak: 0,
        first_time: String::new(),
        last_time: String::new(),
    }
}

fn fetch_ranked_em(client: &HttpClient, desc: bool, limit: usize) -> Result<Vec<LimitStock>> {
    let po = if desc { 1u8 } else { 0u8 };
    let take = limit.clamp(1, EM_CLIST_PAGE_SIZE);
    let jobs: Vec<_> = BREADTH_UNIVERSES
        .iter()
        .map(|fs| {
            let fs = fs.to_string();
            move |c: &HttpClient| fetch_clist_page(c, &fs, 1, take, "f3", po)
        })
        .collect();
    let results = parallel_map(client, jobs);
    let mut rows = Vec::new();
    let mut errs = Vec::new();
    for r in results {
        match r {
            Ok(p) => rows.extend(p.rows),
            Err(e) => errs.push(format!("{e:#}")),
        }
    }
    if !errs.is_empty() {
        return Err(anyhow!("东财涨跌幅榜部分板块失败: {}", errs.join("; ")));
    }
    let mut out: Vec<LimitStock> = rows.into_iter().map(clist_row_to_limit_stock).collect();
    out.sort_by(|a, b| {
        let o = b
            .pct
            .partial_cmp(&a.pct)
            .unwrap_or(std::cmp::Ordering::Equal);
        let o = if desc { o } else { o.reverse() };
        o.then_with(|| a.code.cmp(&b.code))
    });
    out.truncate(limit);
    Ok(out)
}

fn fetch_ranked_sina(client: &HttpClient, desc: bool, limit: usize) -> Result<Vec<LimitStock>> {
    let asc = if desc { 0 } else { 1 };
    let take = limit.clamp(1, SINA_PAGE_SIZE);
    let url = format!(
        "{SINA_MARKET_URL}?page=1&num={take}&sort=changepercent&asc={asc}&node=hs_a&symbol=&_s_r_a=page"
    );
    let text = client
        .get_text(&url, &[("Referer", SINA_REFERER)])
        .context("新浪涨跌幅榜请求失败")?;
    let v: Value = serde_json::from_str(&text).context("新浪涨跌幅榜不是合法 JSON")?;
    let arr = v.as_array().context("新浪涨跌幅榜不是数组")?;
    Ok(arr
        .iter()
        .map(|r| {
            let symbol = val_str(r.get("symbol"));
            let code = {
                let c = val_str(r.get("code"));
                if c.is_empty() {
                    symbol.get(2..).unwrap_or("").to_string()
                } else {
                    c
                }
            };
            LimitStock {
                code,
                name: val_str(r.get("name")),
                price: val_f64(r.get("trade")).unwrap_or(0.0),
                pct: val_f64(r.get("changepercent")).unwrap_or(0.0),
                amount: val_f64(r.get("amount")).unwrap_or(0.0),
                turnover: val_f64(r.get("turnoverratio")).unwrap_or(0.0),
                ..LimitStock::default()
            }
        })
        .collect())
}

fn fetch_ranked(client: &HttpClient, desc: bool, limit: usize) -> Result<Vec<LimitStock>, String> {
    match fetch_ranked_em(client, desc, limit) {
        Ok(v) => Ok(v),
        Err(em) => match fetch_ranked_sina(client, desc, limit) {
            Ok(v) => Ok(v),
            Err(sa) => Err(format!(
                "东财涨跌幅榜失败: {em:#}; 新浪涨跌幅榜失败: {sa:#}"
            )),
        },
    }
}

/// 领涨个股（涨幅前 [`RANK_LIMIT`] 名）。
pub fn fetch_leaders() -> Result<Vec<LimitStock>, String> {
    fetch_leaders_with(&HttpClient::default_client())
}

/// 领跌个股（跌幅前 [`RANK_LIMIT`] 名）。
pub fn fetch_laggards() -> Result<Vec<LimitStock>, String> {
    fetch_laggards_with(&HttpClient::default_client())
}

/// 领涨个股（复用 `HttpClient`）。
pub fn fetch_leaders_with(client: &HttpClient) -> Result<Vec<LimitStock>, String> {
    fetch_ranked(client, true, RANK_LIMIT)
}

/// 领跌个股（复用 `HttpClient`）。
pub fn fetch_laggards_with(client: &HttpClient) -> Result<Vec<LimitStock>, String> {
    fetch_ranked(client, false, RANK_LIMIT)
}

// ---------------------------------------------------------------------------
// 上证分时
// ---------------------------------------------------------------------------

/// 解析东财 trends2 响应（`data.trends` 每行 `"YYYY-MM-DD HH:MM,open,close,high,low,volume,amount,avg"`）。
/// 盘前 `trends` 为空数组时返回空 `Vec`（由调用方决定是否回退腾讯分时）。
pub fn parse_em_trends(text: &str) -> Result<Vec<MinutePoint>> {
    let v: Value = serde_json::from_str(text).context("东财分时响应不是合法 JSON")?;
    let arr = v
        .pointer("/data/trends")
        .and_then(|t| t.as_array())
        .context("东财分时响应缺少 data.trends")?;
    let mut out = Vec::with_capacity(arr.len());
    for it in arr {
        let Some(s) = it.as_str() else { continue };
        let f: Vec<&str> = s.split(',').map(|x| x.trim()).collect();
        if f.len() < 8 {
            continue;
        }
        let time = f[0].rsplit(' ').next().unwrap_or(f[0]).to_string();
        out.push(MinutePoint {
            time,
            price: parse_f64(f[2]),
            avg: parse_f64(f[7]),
            volume: parse_f64(f[5]),
            amount: parse_f64(f[6]),
        });
    }
    Ok(out)
}

/// 解析腾讯分时响应（`data.sh000001.data.data[]` 每行 `"HHMM price cum_volume cum_amount"`）。
/// 累计量/额已转换为当分钟量/额；腾讯不提供均价，`avg` 回退为 `price`。
pub fn parse_tencent_minute(text: &str) -> Result<Vec<MinutePoint>> {
    let v: Value = serde_json::from_str(text).context("腾讯分时响应不是合法 JSON")?;
    let arr = v
        .pointer("/data/sh000001/data/data")
        .and_then(|t| t.as_array())
        .context("腾讯分时响应缺少 data.sh000001.data.data")?;
    let mut out = Vec::with_capacity(arr.len());
    let mut prev_volume = 0.0f64;
    let mut prev_amount = 0.0f64;
    for it in arr {
        let Some(s) = it.as_str() else { continue };
        let f: Vec<&str> = s.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let raw_time = f[0];
        let time = if raw_time.len() == 4 && raw_time.bytes().all(|b| b.is_ascii_digit()) {
            format!("{}:{}", &raw_time[0..2], &raw_time[2..4])
        } else {
            raw_time.to_string()
        };
        let price = parse_f64(f[1]);
        let cum_volume = parse_f64(f[2]);
        let cum_amount = parse_f64(f[3]);
        let volume = (cum_volume - prev_volume).max(0.0);
        let amount = (cum_amount - prev_amount).max(0.0);
        prev_volume = cum_volume;
        prev_amount = cum_amount;
        out.push(MinutePoint {
            time,
            price,
            avg: price,
            volume,
            amount,
        });
    }
    Ok(out)
}

fn fetch_sh_intraday_em(client: &HttpClient) -> Result<Vec<MinutePoint>> {
    let url = format!(
        "{EM_TRENDS2_URL}?secid=1.000001&fields1=f1,f2,f3,f4,f5,f6,f7,f8,f9,f10,f11,f12,f13&fields2=f51,f52,f53,f54,f55,f56,f57,f58&iscr=0&ndays=1"
    );
    let text = client
        .get_text(&url, &[("Referer", EM_REFERER)])
        .context("东财分时请求失败")?;
    parse_em_trends(&text)
}

fn fetch_sh_intraday_tencent(client: &HttpClient) -> Result<Vec<MinutePoint>> {
    let text = client
        .get_text(TENCENT_MINUTE_URL, &[("Referer", TENCENT_REFERER)])
        .context("腾讯分时请求失败")?;
    parse_tencent_minute(&text)
}

/// 上证分时（东财 trends2 主源含均价；盘前东财为空时回退腾讯分时）。
pub fn fetch_sh_intraday() -> Result<Vec<MinutePoint>, String> {
    fetch_sh_intraday_with(&HttpClient::default_client())
}

/// 同 [`fetch_sh_intraday`]，复用外部 `HttpClient`。
pub fn fetch_sh_intraday_with(client: &HttpClient) -> Result<Vec<MinutePoint>, String> {
    let em = fetch_sh_intraday_em(client);
    if let Ok(v) = &em {
        if !v.is_empty() {
            return Ok(v.clone());
        }
    }
    match fetch_sh_intraday_tencent(client) {
        Ok(v) if !v.is_empty() => Ok(v),
        Ok(_) => Err("分时为空（东财盘前无数据，腾讯分时也为空）".to_string()),
        Err(tx) => Err(match &em {
            Ok(_) => format!("东财分时盘前为空; 腾讯分时失败: {tx:#}"),
            Err(e) => format!("东财分时失败: {e:#}; 腾讯分时失败: {tx:#}"),
        }),
    }
}

// ---------------------------------------------------------------------------
// 盘面总览
// ---------------------------------------------------------------------------

fn join_result<T>(
    h: std::thread::ScopedJoinHandle<'_, Result<T, String>>,
) -> Result<T, String> {
    h.join().unwrap_or_else(|_| Err("抓取线程异常退出".to_string()))
}

/// 一次抓齐盘面全部子项（8 个子项并行，各自错误隔离；全部失败才 `Err`）。
pub fn fetch_board() -> Result<MarketBoard, String> {
    fetch_board_with(&HttpClient::default_client())
}

/// 同 [`fetch_board`]，复用外部 `HttpClient`。
pub fn fetch_board_with(client: &HttpClient) -> Result<MarketBoard, String> {
    let (idx, br, sec, lu, ld, lead, lag, intra) = std::thread::scope(|s| {
        let h_idx = s.spawn(|| fetch_index_quotes_with(client));
        let h_br = s.spawn(|| fetch_breadth_with(client));
        let h_sec = s.spawn(|| fetch_sectors_with(client));
        let h_lu = s.spawn(|| fetch_limit_pool_with(client, true));
        let h_ld = s.spawn(|| fetch_limit_pool_with(client, false));
        let h_lead = s.spawn(|| fetch_leaders_with(client));
        let h_lag = s.spawn(|| fetch_laggards_with(client));
        let h_intra = s.spawn(|| fetch_sh_intraday_with(client));
        (
            join_result(h_idx),
            join_result(h_br),
            join_result(h_sec),
            join_result(h_lu),
            join_result(h_ld),
            join_result(h_lead),
            join_result(h_lag),
            join_result(h_intra),
        )
    });
    let mut board = MarketBoard::default();
    let mut any_ok = false;
    macro_rules! take {
        ($name:expr, $r:expr, $field:ident) => {
            match $r {
                Ok(v) => {
                    board.$field = v;
                    any_ok = true;
                }
                Err(e) => board.errors.push(format!("{}: {}", $name, e)),
            }
        };
    }
    take!("indices", idx, indices);
    take!("breadth", br, breadth);
    take!("sectors", sec, sectors);
    take!("limit_up", lu, limit_up);
    take!("limit_down", ld, limit_down);
    take!("leaders", lead, leaders);
    take!("laggards", lag, laggards);
    take!("sh_intraday", intra, sh_intraday);
    if !any_ok {
        return Err(format!("盘面数据全部失败: {}", board.errors.join("; ")));
    }
    Ok(board)
}

// ---------------------------------------------------------------------------
// 单元测试（全部基于固定 fixture，不依赖网络）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::unix_from_beijing;

    #[test]
    fn tencent_indices_parse_six_in_order() {
        let text = include_str!("../tests/data/board_indices_tencent.txt");
        let v = parse_tencent_indices(text);
        assert_eq!(v.len(), 6, "应解析出 6 大指数");
        let codes: Vec<&str> = v.iter().map(|q| q.code.as_str()).collect();
        assert_eq!(
            codes,
            vec![
                "sh000001", "sz399001", "sz399006", "sh000300", "sh000688", "bj899050"
            ]
        );
        let sh = &v[0];
        assert_eq!(sh.name, "上证指数");
        assert!((sh.price - 3557.74).abs() < 1e-6);
        assert!((sh.change + 25.98).abs() < 1e-6);
        assert!((sh.pct + 0.72).abs() < 1e-6);
        assert_eq!(sh.time, "2026-12-25 16:14:27");
        assert!((sh.amount - 556_386_297_557.0).abs() < 1.0);

        let sz = &v[1];
        assert_eq!(sz.name, "深证成指");
        assert!((sz.pct + 1.60).abs() < 1e-6);
        assert!((sz.amount - 670_110_906_950.0).abs() < 1.0);

        let cyb = &v[2];
        assert_eq!(cyb.name, "创业板指");
        assert!((cyb.pct + 2.18).abs() < 1e-6);

        let hs300 = &v[3];
        assert_eq!(hs300.name, "沪深300");
        assert!((hs300.price - 3902.84).abs() < 1e-6);

        let kc50 = &v[4];
        assert_eq!(kc50.name, "科创50");
        assert!((kc50.pct + 2.25).abs() < 1e-6);

        let bj = &v[5];
        assert_eq!(bj.name, "北证50");
        assert!((bj.price - 768.51).abs() < 1e-6);
        assert!((bj.pct + 3.47).abs() < 1e-6);
        assert!((bj.amount - 8_623_460_198.0).abs() < 1.0);
        assert_eq!(bj.time, "2026-12-25 15:32:38");
    }

    #[test]
    fn tencent_indices_ignore_unknown_and_malformed() {
        assert!(parse_tencent_indices("").is_empty());
        assert!(parse_tencent_indices("v_pv_none_match=\"1\";").is_empty());
        assert!(parse_tencent_indices("v_sh000001=\"1~上证指数\";").is_empty());
    }

    #[test]
    fn em_indices_parse_preopen_dash_price() {
        let text = include_str!("../tests/data/board_indices_em.json");
        let v = parse_em_indices(text).unwrap();
        assert_eq!(v.len(), 6);
        let codes: Vec<&str> = v.iter().map(|q| q.code.as_str()).collect();
        assert_eq!(
            codes,
            vec![
                "sh000001", "sz399001", "sz399006", "sh000300", "sh000688", "bj899050"
            ]
        );
        let sh = &v[0];
        assert_eq!(sh.name, "上证指数");
        assert!((sh.price - 3557.74).abs() < 1e-6);
        // 盘前：涨跌为 0，f5/f6 为 "-"
        assert_eq!(sh.pct, 0.0);
        assert_eq!(sh.amount, 0.0);
        assert!(sh.time.starts_with("2026-12-28"), "time={}", sh.time);
        // 北证 50 盘前 f2="-" → 0.0
        let bj = &v[5];
        assert_eq!(bj.code, "bj899050");
        assert_eq!(bj.name, "北证50");
        assert_eq!(bj.price, 0.0);
    }

    #[test]
    fn em_indices_reject_missing_data() {
        assert!(parse_em_indices("not json").is_err());
        assert!(parse_em_indices(r#"{"rc":0,"data":null}"#).is_err());
        assert!(parse_em_indices(r#"{"rc":0,"data":{"diff":[]}}"#).is_err());
    }

    #[test]
    fn em_index_code_prefix() {
        assert_eq!(em_index_code("000001", "1"), "sh000001");
        assert_eq!(em_index_code("399006", "0"), "sz399006");
        assert_eq!(em_index_code("899050", "0"), "bj899050");
        assert_eq!(em_index_code("920000", "0"), "bj920000");
    }

    #[test]
    fn format_tencent_time_cases() {
        assert_eq!(format_tencent_time("20261225161427"), "2026-12-25 16:14:27");
        assert_eq!(format_tencent_time(""), "");
        assert_eq!(format_tencent_time("abc"), "abc");
    }

    #[test]
    fn em_clist_parse_dash_fields_as_none() {
        let text = include_str!("../tests/data/board_clist_star.json");
        let page = parse_em_clist(text).unwrap();
        assert_eq!(page.total, 624);
        assert_eq!(page.rows.len(), 100);
        let first = &page.rows[0];
        assert_eq!(first.code, "688539");
        assert_eq!(first.name, "高华科技");
        assert_eq!(first.price, 0.0);
        assert_eq!(first.pct, None, "盘前 f3=\"-\" 应为 None");
        assert_eq!(first.amount, 0.0);
        assert_eq!(first.turnover, 0.0);
    }

    #[test]
    fn em_clist_parse_object_diff_and_numeric_pct() {
        let text = r#"{"rc":0,"data":{"total":2,"diff":{"0":{"f12":"000001","f14":"平安银行","f2":10.5,"f3":1.2,"f6":1000,"f8":0.5},"1":{"f12":"000002","f14":"万科A","f2":8.0,"f3":"-2.5","f6":2000,"f8":1.0}}}}"#;
        let page = parse_em_clist(text).unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.rows.len(), 2);
        assert_eq!(page.rows[0].pct, Some(1.2));
        assert_eq!(page.rows[1].pct, Some(-2.5));
        assert_eq!(page.rows[1].price, 8.0);
        assert!(parse_em_clist(r#"{"data":null}"#).is_err());
    }

    #[test]
    fn bucket_index_boundaries() {
        assert_eq!(bucket_index(-10.01), 0);
        assert_eq!(bucket_index(-9.8), 0);
        assert_eq!(bucket_index(-9.79), 1);
        assert_eq!(bucket_index(-7.0), 2);
        assert_eq!(bucket_index(-6.99), 2);
        assert_eq!(bucket_index(-5.0), 3);
        assert_eq!(bucket_index(-3.0), 4);
        assert_eq!(bucket_index(-0.01), 4);
        assert_eq!(bucket_index(0.0), 5);
        assert_eq!(bucket_index(0.01), 6);
        assert_eq!(bucket_index(3.0), 7);
        assert_eq!(bucket_index(5.0), 8);
        assert_eq!(bucket_index(7.0), 9);
        assert_eq!(bucket_index(9.79), 9);
        assert_eq!(bucket_index(9.8), 10);
        assert_eq!(bucket_index(10.0), 10);
        assert_eq!(bucket_index(f64::NAN), 5);
    }

    #[test]
    fn aggregate_breadth_buckets_and_limits() {
        let pcts: Vec<Option<f64>> = vec![
            Some(-10.0),
            Some(-9.8),
            Some(-8.0),
            Some(-6.0),
            Some(-4.0),
            Some(-1.0),
            Some(0.0),
            Some(1.0),
            Some(4.0),
            Some(6.0),
            Some(8.0),
            Some(9.9),
            Some(10.0),
        ];
        let b = aggregate_breadth(&pcts);
        assert_eq!(b.total, 13);
        assert_eq!(b.up, 6);
        assert_eq!(b.down, 6);
        assert_eq!(b.flat, 1);
        assert_eq!(b.limit_up, 2);
        assert_eq!(b.limit_down, 2);
        assert_eq!(b.buckets.len(), 11);
        let labels: Vec<&str> = b.buckets.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labels, BREADTH_BUCKET_LABELS.to_vec());
        let counts: Vec<usize> = b.buckets.iter().map(|x| x.count).collect();
        assert_eq!(counts, vec![2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2]);
        assert_eq!(counts.iter().sum::<usize>(), b.total);
    }

    #[test]
    fn aggregate_breadth_counts_none_as_flat() {
        let b = aggregate_breadth(&[None, None, Some(1.5), Some(-2.0)]);
        assert_eq!(b.total, 4);
        assert_eq!(b.up, 1);
        assert_eq!(b.down, 1);
        assert_eq!(b.flat, 2);
        assert_eq!(b.buckets[5].count, 2);
        let empty = aggregate_breadth(&[]);
        assert_eq!(empty.total, 0);
        assert_eq!(empty.buckets.len(), 11);
    }

    #[test]
    fn zt_pool_parse_fixture() {
        let text = include_str!("../tests/data/board_zt_pool.json");
        let (tc, items) = parse_limit_pool(text, true).unwrap();
        assert_eq!(tc, 24);
        assert_eq!(items.len(), 6);
        let first = &items[0];
        assert_eq!(first.code, "002889");
        assert_eq!(first.name, "东方嘉盛");
        assert!((first.price - 18.33).abs() < 1e-9);
        assert!((first.pct - 10.024).abs() < 1e-3);
        assert!((first.amount - 756_785_920.0).abs() < 1e-3);
        assert!((first.turnover - 16.533).abs() < 1e-3);
        assert_eq!(first.reason, "物流");
        assert_eq!(first.streak, 1);
        assert_eq!(first.first_time, "09:25:00");
        assert_eq!(first.last_time, "09:37:42");
        // 连板数取 lbc
        assert_eq!(items[2].streak, 4);
        assert_eq!(items[2].first_time, "09:25:00");
        assert_eq!(items[3].first_time, "09:30:00");
        // parse_zt_pool 便捷包装
        assert_eq!(parse_zt_pool(text).unwrap().len(), 6);
    }

    #[test]
    fn dt_pool_parse_fixture() {
        let text = include_str!("../tests/data/board_dt_pool.json");
        let (tc, items) = parse_limit_pool(text, false).unwrap();
        assert_eq!(tc, 66);
        assert_eq!(items.len(), 8);
        let first = &items[0];
        assert_eq!(first.code, "603311");
        assert_eq!(first.name, "金海高科");
        assert!((first.price - 26.64).abs() < 1e-9);
        assert!((first.pct + 10.0).abs() < 1e-9);
        assert!((first.amount - 234_964_220.0).abs() < 1e-3);
        assert!((first.turnover - 3.5495).abs() < 1e-3);
        assert_eq!(first.reason, "家电零部");
        assert_eq!(first.streak, 1);
        assert_eq!(first.first_time, "", "跌停池没有 fbt，first_time 为空");
        assert_eq!(first.last_time, "15:00:00");
        assert_eq!(parse_dt_pool(text).unwrap().len(), 8);
    }

    #[test]
    fn limit_pool_handles_rc_error_and_null_data() {
        let err = parse_limit_pool(r#"{"rc":204,"data":null}"#, true).unwrap_err();
        assert!(err.to_string().contains("rc=204"), "err={err:#}");
        let (tc, items) = parse_limit_pool(r#"{"rc":0,"data":null}"#, true).unwrap();
        assert_eq!(tc, 0);
        assert!(items.is_empty());
        let (tc2, items2) = parse_limit_pool(r#"{"rc":0,"data":{"tc":0,"pool":[]}}"#, false).unwrap();
        assert_eq!(tc2, 0);
        assert!(items2.is_empty());
        assert!(parse_limit_pool("not json", true).is_err());
    }

    #[test]
    fn format_hhmmss_cases() {
        assert_eq!(format_hhmmss(92500), "09:25:00");
        assert_eq!(format_hhmmss(93742), "09:37:42");
        assert_eq!(format_hhmmss(150000), "15:00:00");
        assert_eq!(format_hhmmss(0), "");
        assert_eq!(format_hhmmss(240000), "");
        assert_eq!(format_hhmmss(9999), "");
    }

    #[test]
    fn sectors_parse_fixture() {
        let text = include_str!("../tests/data/board_sectors.json");
        let rows = parse_sectors(text).unwrap();
        assert_eq!(rows.len(), 5);
        let first = &rows[0];
        assert_eq!(first.code, "BK1620");
        assert_eq!(first.name, "钴");
        assert!((first.price - 695.56).abs() < 1e-6);
        assert_eq!(first.pct, 0.0);
        assert!((first.change - 0.01).abs() < 1e-6);
        assert_eq!(first.amount, 0.0);
        assert_eq!(first.up, 0);
        assert_eq!(first.down, 0);
        assert_eq!(first.leader, "", "f128=\"-\" 应为空串");
        assert_eq!(first.leader_pct, 0.0);
        assert!(parse_sectors("not json").is_err());
    }

    #[test]
    fn em_trends_parse_inline_and_empty() {
        let text = r#"{"rc":0,"data":{"code":"000001","preClose":3557.74,"trends":["2026-12-28 09:30,3577.83,3577.83,3578.10,3577.00,3299615,3566335329.9,3577.83","2026-12-28 09:31,3577.83,3583.36,3584.00,3577.00,15832579,19999457980.6,3580.50"]}}"#;
        let pts = parse_em_trends(text).unwrap();
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].time, "09:30");
        assert!((pts[0].price - 3577.83).abs() < 1e-6);
        assert!((pts[0].avg - 3577.83).abs() < 1e-6);
        assert!((pts[0].volume - 3_299_615.0).abs() < 1e-6);
        assert!((pts[0].amount - 3_566_335_329.9).abs() < 1e-3);
        assert_eq!(pts[1].time, "09:31");
        assert!((pts[1].price - 3583.36).abs() < 1e-6);
        assert!((pts[1].avg - 3580.50).abs() < 1e-6);

        // 盘前：data.trends=[] → 空 Vec（不是错误，由调用方决定回退）
        let empty = parse_em_trends(r#"{"rc":0,"data":{"code":"000001","trends":[]}}"#).unwrap();
        assert!(empty.is_empty());
        // 缺 data → 错误
        assert!(parse_em_trends(r#"{"rc":0,"data":null}"#).is_err());
        assert!(parse_em_trends("not json").is_err());
    }

    #[test]
    fn tencent_minute_parse_turns_cumulative_into_per_minute() {
        let text = include_str!("../tests/data/board_tencent_minute.json");
        let pts = parse_tencent_minute(text).unwrap();
        assert_eq!(pts.len(), 242);
        let first = &pts[0];
        assert_eq!(first.time, "09:30");
        assert!((first.price - 3577.83).abs() < 1e-6);
        assert_eq!(first.avg, first.price, "腾讯分时无均价，avg 回退为 price");
        assert!((first.volume - 3_299_615.0).abs() < 1e-6);
        assert!((first.amount - 3_566_335_329.9).abs() < 1e-3);
        let second = &pts[1];
        assert_eq!(second.time, "09:31");
        assert!((second.price - 3583.36).abs() < 1e-6);
        assert!((second.volume - (15_832_579.0 - 3_299_615.0)).abs() < 1e-6);
        assert!(
            (second.amount - (19_999_457_980.60 - 3_566_335_329.90)).abs() < 1e-2,
            "amount={}",
            second.amount
        );
        let last = pts.last().unwrap();
        assert_eq!(last.time, "15:00");
        assert!((last.price - 3557.74).abs() < 1e-6);
        // 当分钟量非负，且累计和等于最后一行累计量
        assert!(pts.iter().all(|p| p.volume >= 0.0 && p.amount >= 0.0));
        let sum_vol: f64 = pts.iter().map(|p| p.volume).sum();
        assert!((sum_vol - 386_261_986.0).abs() < 1.0, "sum_vol={sum_vol}");
        // 缺 data → 错误
        assert!(parse_tencent_minute(r#"{"code":0,"data":{}}"#).is_err());
    }

    #[test]
    fn sina_market_and_count_parse() {
        let text = include_str!("../tests/data/board_sina_market.json");
        let pcts = parse_sina_market(text).unwrap();
        assert_eq!(pcts.len(), 3);
        assert_eq!(pcts, vec![Some(0.0), Some(0.0), Some(0.0)]);
        assert_eq!(parse_sina_count("\"5584\"").unwrap(), 5584);
        assert_eq!(parse_sina_count(" 5584\n").unwrap(), 5584);
        assert!(parse_sina_count("abc").is_err());
        assert!(parse_sina_market(r#"{"x":1}"#).is_err());
    }

    #[test]
    fn retry_with_backoff_recovers_and_bounds_attempts() {
        // 前 2 次失败、第 3 次成功：retries=2 刚好够
        let mut calls = 0;
        let out: Result<u32> = retry_with_backoff(2, Duration::ZERO, || {
            calls += 1;
            if calls < 3 {
                Err(anyhow!("transient {calls}"))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(out.unwrap(), 3);
        assert_eq!(calls, 3);

        // 一直失败：最多尝试 1 + retries 次，返回最后一次错误
        let mut calls = 0;
        let out: Result<u32> = retry_with_backoff(2, Duration::ZERO, || {
            calls += 1;
            Err(anyhow!("always {calls}"))
        });
        assert_eq!(calls, 3);
        assert!(out.unwrap_err().to_string().contains("always 3"));

        // retries = 0：只尝试一次
        let mut calls = 0;
        let out: Result<u32> = retry_with_backoff(0, Duration::ZERO, || {
            calls += 1;
            Err(anyhow!("once"))
        });
        assert_eq!(calls, 1);
        assert!(out.is_err());
    }

    #[test]
    fn sina_page_retry_recovers_from_truncated_json() {
        // 模拟新浪分页响应偶发截断（解析失败，不触发 HTTP 层重试）：第 3 次拿到完整 JSON 即成功
        let good = include_str!("../tests/data/board_sina_market.json");
        let truncated = &good[..good.len() / 2];
        assert!(parse_sina_market(truncated).is_err());
        let mut calls = 0;
        let out: Result<Vec<Option<f64>>> = retry_with_backoff(2, Duration::ZERO, || {
            calls += 1;
            parse_sina_market(if calls < 3 { truncated } else { good })
        });
        let pcts = out.unwrap();
        assert_eq!(calls, 3);
        assert_eq!(pcts.len(), 3);
        // 连续截断超过重试上限：整页失败（由 fetch_sina_breadth 向上传播）
        let mut calls = 0;
        let out: Result<Vec<Option<f64>>> = retry_with_backoff(2, Duration::ZERO, || {
            calls += 1;
            parse_sina_market(truncated)
        });
        assert_eq!(calls, 3);
        assert!(out.is_err());
    }

    #[test]
    fn pool_date_candidates_preopen_and_after_open() {
        // 2026-12-28 是周一（交易日）
        let preopen = unix_from_beijing(2026, 12, 28, 8, 0, 0);
        let c = pool_date_candidates(preopen);
        assert_eq!(c[0], "20261228");
        assert_eq!(c.len(), 1 + POOL_LOOKBACK_DAYS as usize);
        assert_eq!(c[1], "20261227");
        assert_eq!(c[2], "20261226");

        let open = unix_from_beijing(2026, 12, 28, 10, 0, 0);
        let c2 = pool_date_candidates(open);
        assert_eq!(c2, vec!["20261228".to_string()]);

        // 周六（非交易日）即使 10:00 也回看
        let weekend = unix_from_beijing(2026, 12, 26, 10, 0, 0);
        let c3 = pool_date_candidates(weekend);
        assert_eq!(c3[0], "20261226");
        assert_eq!(c3[1], "20261225");
        assert!(c3.len() > 1);
    }

    #[test]
    fn clist_row_to_limit_stock_maps_fields() {
        let row = ClistRow {
            code: "600519".into(),
            name: "贵州茅台".into(),
            price: 1500.0,
            pct: Some(2.5),
            amount: 1e9,
            turnover: 0.8,
        };
        let s = clist_row_to_limit_stock(row);
        assert_eq!(s.code, "600519");
        assert_eq!(s.pct, 2.5);
        assert_eq!(s.amount, 1e9);
        assert_eq!(s.turnover, 0.8);
        assert_eq!(s.reason, "");
        assert_eq!(s.streak, 0);
        assert_eq!(s.first_time, "");
        assert_eq!(s.last_time, "");
        // 盘前 pct=None → 0.0
        let s2 = clist_row_to_limit_stock(ClistRow {
            code: "000001".into(),
            pct: None,
            ..ClistRow::default()
        });
        assert_eq!(s2.pct, 0.0);
    }

    #[test]
    fn market_board_default_is_empty_and_serializable() {
        let b = MarketBoard::default();
        assert!(b.indices.is_empty());
        assert_eq!(b.breadth.total, 0);
        assert!(b.errors.is_empty());
        let json = serde_json::to_string(&b).unwrap();
        assert!(json.contains("\"indices\":[]"));
    }

    #[test]
    fn tencent_sectors_parse_full_rank_list() {
        let text = include_str!("../tests/data/board_sectors_tencent.json");
        let v = parse_tencent_sectors(text).unwrap();
        assert_eq!(v.len(), 31, "腾讯板块榜应解析出 31 个申万一级行业");
        let first = &v[0];
        assert_eq!(first.code, "pt01801120");
        assert_eq!(first.name, "食品饮料");
        assert_eq!(first.pct, -0.25);
        assert_eq!(first.change, -37.83);
        assert_eq!(first.price, 15392.84);
        assert_eq!(first.amount, 16796.0 * 10_000.0, "turnover 万元 → 元");
        assert_eq!(first.up, 12);
        assert_eq!(first.down, 122);
        assert_eq!(first.leader, "皇氏集团");
        assert_eq!(first.leader_pct, 2.42);
        let mut sorted = v.clone();
        sorted.sort_by(|a, b| b.pct.partial_cmp(&a.pct).unwrap());
        assert!(sorted.windows(2).all(|w| w[0].pct >= w[1].pct));
    }

    #[test]
    fn tencent_sectors_rejects_error_code_and_garbage() {
        let e = parse_tencent_sectors(r#"{"code":-1,"msg":"bad"}"#).unwrap_err();
        assert!(format!("{e:#}").contains("腾讯板块榜返回错误"));
        assert!(parse_tencent_sectors("not json").is_err());
        assert!(parse_tencent_sectors(r#"{"code":0,"data":{}}"#).is_err());
        assert_eq!(parse_zgb("12/122"), (12, 122));
        assert_eq!(parse_zgb("--"), (0, 0));
    }
}
