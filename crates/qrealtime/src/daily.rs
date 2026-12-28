//! 日线数据新鲜度检查 + 腾讯备用源增量同步（t85）。
//!
//! 用途：当本地 `stock/1d` 尚未包含最新交易日时，从腾讯公开行情接口抓取当日
//! 快照（或近 N 日 K 线）写入 `<root>/ext_data/spare_daily/daily_YYYYMMDD.parquet`，
//! 由 `qengine::market` 在载入日线时自动叠加，用于选股/回测的增量更新。
//!
//! 口径说明：
//! - 腾讯快照 `qt.gtimg.cn/q=` 字段（`~` 分隔）：3=现价、4=昨收、5=今开、30=时间戳
//!   `YYYYMMDDHHMMSS`、33=最高、34=最低、35=`价/量/额`、36=成交量、38=换手率、
//!   44=流通市值(亿)、45=总市值(亿)、47=涨停价、48=跌停价、57=成交额(万元)、
//!   72=流通股本(股)、73=总股本(股)、76=总股本(股)。
//! - 腾讯快照成交量单位不统一：科创板(688/689)为股，其余（含北交所）为手；
//!   统一用 `|raw*close-amount|` 与 `|raw*100*close-amount|` 谁更接近成交额来归一化为股。
//! - 快照时间戳 `HHMM >= 1500` 才视为收盘日线（盘中/集合竞价快照跳过）。
//! - 腾讯 K 线 `kline/kline` 数组顺序为 `[date, open, close, high, low, volume]`，
//!   无成交额/涨跌停/股本；成交额按均价估算、涨跌停按昨收规则计算，标记为 `kline_estimated`。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use duckdb::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::calendar::{fetch_trade_calendar_from, TradeDay};
use crate::http::HttpClient;
use crate::model::split_code;
use crate::time::{beijing_parts, now_unix};

const TENCENT_QUOTE_URL: &str = "https://qt.gtimg.cn/q=";
const TENCENT_QUOTE_REFERER: &str = "https://gu.qq.com/";
const TENCENT_KLINE_URL: &str = "https://web.ifzq.gtimg.cn/appstock/app/kline/kline";
const QUOTE_CHUNK: usize = 50;
const SNAPSHOT_WORKERS: usize = 6;
const KLINE_WORKERS: usize = 8;
/// 收盘后多久算「当日日线应已就绪」（北京时间分钟数）。
const CLOSE_CUTOFF_MINUTES: u32 = 15 * 60 + 30;

/// 备用源日线（写入 `<root>/ext_data/spare_daily/daily_YYYYMMDD.parquet`）。
#[derive(Clone, Debug, PartialEq)]
pub struct SpareBar {
    /// 交易日 00:00 UTC 毫秒（与 `stock/1d` 的 `ts` 一致）。
    pub ts: i64,
    /// qdata 格式：`600000.XSHG` / `000001.XSHE` / `920000.XBSE`。
    pub symbol: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub amount: f64,
    pub limit_up: Option<f64>,
    pub limit_down: Option<f64>,
    pub total_shares: Option<f64>,
    pub float_shares: Option<f64>,
    pub total_mv: Option<f64>,
    pub circ_mv: Option<f64>,
    pub turnover_rate: Option<f64>,
    pub source: String,
    pub quality: String,
}

/// 某一天的备用源写入结果。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DayReport {
    pub date: String,
    pub rows: usize,
    pub source: String,
    pub quality: String,
}

/// 一次增量同步的结果摘要。
#[derive(Clone, Debug, Default)]
pub struct BackfillReport {
    pub latest_date: Option<String>,
    pub rows: usize,
    pub days: Vec<DayReport>,
    pub failed: usize,
    pub elapsed_secs: f64,
    pub notes: Vec<String>,
}

/// `<root>/ext_data/spare_daily/_meta.json`。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SpareMeta {
    pub updated_at: String,
    pub latest_date: Option<String>,
    pub rows: usize,
    pub days: Vec<DayReport>,
    pub notes: Vec<String>,
}

/// 本地日线新鲜度状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreshnessState {
    /// 本地日线已包含预期最新交易日。
    Fresh,
    /// 本地日线落后若干交易日。
    Lag,
    /// 缺少交易日历或本地日线，无法判断。
    Unknown,
}

/// 本地日线新鲜度检查结果。
#[derive(Clone, Debug, Default)]
pub struct DailyFreshness {
    pub local_last_date: Option<String>,
    pub expected_last_date: Option<String>,
    pub lag_trading_days: usize,
    pub spare_last_date: Option<String>,
    pub spare_rows: usize,
    pub spare_updated_at: String,
    pub spare_notes: Vec<String>,
    pub state: FreshnessState,
    pub note: String,
}

impl Default for FreshnessState {
    fn default() -> Self {
        FreshnessState::Unknown
    }
}

fn sql_escape(path: &str) -> String {
    path.replace('\'', "''")
}

fn parquet_url(path: &Path) -> String {
    format!("'{}'", sql_escape(&path.to_string_lossy()))
}

/// qdata 代码 → 腾讯前缀代码（`600000.XSHG` → `sh600000`）。
pub fn qdata_to_tencent(symbol: &str) -> Option<String> {
    let (digits, suffix) = split_code(symbol)?;
    let prefix = match suffix.as_str() {
        "XSHG" | "SH" => "sh",
        "XSHE" | "SZ" => "sz",
        "XBSE" | "BJ" => "bj",
        _ => return None,
    };
    Some(format!("{prefix}{digits}"))
}

/// 腾讯前缀代码 → qdata 代码（`sh600000` → `600000.XSHG`）。
pub fn tencent_to_qdata(prefix: &str, digits: &str) -> Option<String> {
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let suffix = match prefix {
        "sh" => "XSHG",
        "sz" => "XSHE",
        "bj" => "XBSE",
        _ => return None,
    };
    Some(format!("{digits}.{suffix}"))
}

/// 成交量归一化为「股」。
pub fn normalize_volume(raw: f64, close: f64, amount: f64, digits: &str) -> f64 {
    if !raw.is_finite() || raw <= 0.0 {
        return 0.0;
    }
    if amount.is_finite() && amount > 0.0 && close.is_finite() && close > 0.0 {
        let shares_err = (raw * close - amount).abs();
        let hands_err = (raw * 100.0 * close - amount).abs();
        return if hands_err < shares_err { raw * 100.0 } else { raw };
    }
    // 无成交额时按板块兜底：科创板为股，其余（主板/创业板/北交所）为手
    if digits.starts_with("688") || digits.starts_with("689") {
        raw
    } else {
        raw * 100.0
    }
}

/// 按昨收与板块规则估算涨跌停价（不含 ST 特殊幅度）。
fn rule_limits(prev_close: f64, symbol: &str, digits: &str) -> (Option<f64>, Option<f64>) {
    if !prev_close.is_finite() || prev_close <= 0.0 {
        return (None, None);
    }
    let ratio = if symbol.ends_with(".XBSE") {
        0.30
    } else if digits.starts_with("300") || digits.starts_with("301") {
        0.20
    } else if digits.starts_with("688") || digits.starts_with("689") {
        0.20
    } else {
        0.10
    };
    let round2 = |v: f64| (v * 100.0).round() / 100.0;
    (
        Some(round2(prev_close * (1.0 + ratio))),
        Some(round2(prev_close * (1.0 - ratio))),
    )
}

fn parse_opt_f64(f: &[&str], idx: usize) -> Option<f64> {
    f.get(idx)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn parse_f64(f: &[&str], idx: usize) -> f64 {
    f.get(idx)
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

/// 解析腾讯批量快照（`v_sh600000="..."` 文本，GBK 已解码）。
/// 只保留 `HHMM >= 1500` 的收盘快照；盘中/集合竞价快照会被跳过。
pub fn parse_tencent_snapshot(text: &str) -> Vec<SpareBar> {
    let mut out = Vec::new();
    for line in text.split(';') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_start_matches("v_");
        if key.len() != 8 {
            continue;
        }
        let prefix = &key[..2];
        let digits = &key[2..];
        let Some(symbol) = tencent_to_qdata(prefix, digits) else {
            continue;
        };
        let Some(start) = rest.find('"') else {
            continue;
        };
        let Some(end_rel) = rest[start + 1..].find('"') else {
            continue;
        };
        let body = &rest[start + 1..start + 1 + end_rel];
        let f: Vec<&str> = body.split('~').collect();
        if f.len() < 50 {
            continue;
        }
        let ts_str = f.get(30).copied().unwrap_or("").trim();
        if ts_str.len() < 14 {
            continue;
        }
        let hhmm: u32 = ts_str[8..12].parse().unwrap_or(0);
        if hhmm < 1500 {
            continue;
        }
        let date_str = format!("{}-{}-{}", &ts_str[0..4], &ts_str[4..6], &ts_str[6..8]);
        let Some(date) = qcore::parse_date(&date_str) else {
            continue;
        };
        let open = parse_f64(&f, 5);
        let close = parse_f64(&f, 3);
        let prev_close = parse_f64(&f, 4);
        let high = parse_f64(&f, 33);
        let low = parse_f64(&f, 34);
        if open <= 0.0 || high <= 0.0 || low <= 0.0 || close <= 0.0 {
            continue;
        }
        let raw_vol = parse_f64(&f, 36);
        if raw_vol <= 0.0 {
            continue;
        }
        let amount = f
            .get(35)
            .and_then(|s| s.split('/').nth(2))
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| {
                let wan = parse_f64(&f, 57);
                if wan > 0.0 { Some(wan * 10_000.0) } else { None }
            })
            .unwrap_or(close * raw_vol);
        let volume = normalize_volume(raw_vol, close, amount, digits);
        let limit_up = parse_opt_f64(&f, 47);
        let limit_down = parse_opt_f64(&f, 48);
        let mut quality = String::from("snapshot");
        let (limit_up, limit_down) = match (limit_up, limit_down) {
            (Some(u), Some(d)) => (Some(u), Some(d)),
            _ => {
                let (u, d) = rule_limits(prev_close, &symbol, digits);
                quality.push_str("+limits_rule");
                (u.or(limit_up), d.or(limit_down))
            }
        };
        let total_shares = parse_opt_f64(&f, 73);
        let float_shares = parse_opt_f64(&f, 72);
        let total_mv = parse_opt_f64(&f, 45).map(|v| v * 1e8);
        let circ_mv = parse_opt_f64(&f, 44).map(|v| v * 1e8);
        let turnover_rate = parse_opt_f64(&f, 38);
        out.push(SpareBar {
            ts: date as i64 * 86_400_000,
            symbol,
            open,
            high,
            low,
            close,
            volume,
            amount,
            limit_up,
            limit_down,
            total_shares,
            float_shares,
            total_mv,
            circ_mv,
            turnover_rate,
            source: "tencent_snapshot".into(),
            quality,
        });
    }
    out
}

/// 腾讯 K 线单根（原始顺序 `[date, open, close, high, low, volume]`，量单位未归一化）。
#[derive(Clone, Debug, PartialEq)]
pub struct KlineBar {
    pub date: i64,
    pub open: f64,
    pub close: f64,
    pub high: f64,
    pub low: f64,
    pub raw_volume: f64,
}

fn json_num(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}

/// 解析腾讯日 K 线响应（`web.ifzq.gtimg.cn/appstock/app/kline/kline`）。
pub fn parse_tencent_kline(text: &str, symbol: &str) -> Result<Vec<KlineBar>> {
    let v: Value = serde_json::from_str(text).context("解析腾讯 K 线 JSON 失败")?;
    let Some((digits, _)) = split_code(symbol) else {
        return Ok(Vec::new());
    };
    let data = v
        .get("data")
        .and_then(|x| x.as_object())
        .ok_or_else(|| anyhow!("腾讯 K 线响应缺少 data 对象"))?;
    let tencent = qdata_to_tencent(symbol).unwrap_or_default();
    let node = data.get(&tencent).or_else(|| data.values().next());
    let Some(node) = node else {
        return Ok(Vec::new());
    };
    let Some(arr) = node.get("day").and_then(|x| x.as_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for row in arr {
        let Some(a) = row.as_array() else {
            continue;
        };
        if a.len() < 6 {
            continue;
        }
        let date_s = a[0].as_str().unwrap_or("");
        let Some(d) = qcore::parse_date(date_s) else {
            continue;
        };
        let open = json_num(&a[1]);
        let close = json_num(&a[2]);
        let high = json_num(&a[3]);
        let low = json_num(&a[4]);
        let raw_volume = json_num(&a[5]);
        if open <= 0.0 || close <= 0.0 || high <= 0.0 || low <= 0.0 || raw_volume <= 0.0 {
            continue;
        }
        let _ = digits;
        out.push(KlineBar {
            date: d as i64,
            open,
            close,
            high,
            low,
            raw_volume,
        });
    }
    out.sort_by_key(|b| b.date);
    Ok(out)
}

/// 把腾讯 K 线转换为备用源日线（成交额估算、涨跌停按规则、无股本/市值）。
pub fn kline_to_spare(symbol: &str, bars: &[KlineBar]) -> Vec<SpareBar> {
    let Some((digits, _)) = split_code(symbol) else {
        return Vec::new();
    };
    let is_kcb = digits.starts_with("688") || digits.starts_with("689");
    let mut out = Vec::with_capacity(bars.len());
    for (i, b) in bars.iter().enumerate() {
        let volume = if is_kcb {
            b.raw_volume
        } else {
            b.raw_volume * 100.0
        };
        let avg = (b.open + b.high + b.low + b.close) / 4.0;
        let amount = volume * avg;
        let prev_close = if i > 0 { Some(bars[i - 1].close) } else { None };
        let (limit_up, limit_down) = match prev_close {
            Some(p) => rule_limits(p, symbol, &digits),
            None => (None, None),
        };
        out.push(SpareBar {
            ts: b.date as i64 * 86_400_000,
            symbol: symbol.to_string(),
            open: b.open,
            high: b.high,
            low: b.low,
            close: b.close,
            volume,
            amount,
            limit_up,
            limit_down,
            total_shares: None,
            float_shares: None,
            total_mv: None,
            circ_mv: None,
            turnover_rate: None,
            source: "tencent_kline".into(),
            quality: "kline_estimated".into(),
        });
    }
    out
}

/// 备用源日线目录：`<root>/ext_data/spare_daily`。
pub fn spare_dir(root: &Path) -> PathBuf {
    root.join("ext_data").join("spare_daily")
}

fn spare_file(root: &Path, date: &str) -> PathBuf {
    let compact = date.replace('-', "");
    spare_dir(root).join(format!("daily_{compact}.parquet"))
}

fn meta_file(root: &Path) -> PathBuf {
    spare_dir(root).join("_meta.json")
}

/// 读取 `_meta.json`。
pub fn read_meta(root: &Path) -> Option<SpareMeta> {
    let text = fs::read_to_string(meta_file(root)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_meta(root: &Path, meta: &SpareMeta) -> Result<()> {
    let dir = spare_dir(root);
    fs::create_dir_all(&dir)?;
    let text = serde_json::to_string_pretty(meta)?;
    let tmp = dir.join("_meta.json.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, meta_file(root)).or_else(|_| {
        let _ = fs::remove_file(meta_file(root));
        fs::rename(&tmp, meta_file(root))
    })?;
    Ok(())
}

/// 列出备用源已写入的交易日（`YYYY-MM-DD`，升序）。
pub fn spare_dates(root: &Path) -> Vec<String> {
    let dir = spare_dir(root);
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("daily_") else {
            continue;
        };
        let Some(compact) = rest.strip_suffix(".parquet") else {
            continue;
        };
        if compact.len() == 8 {
            let d = format!("{}-{}-{}", &compact[0..4], &compact[4..6], &compact[6..8]);
            out.push(d);
        }
    }
    out.sort();
    out
}

/// 备用源最新交易日。
pub fn spare_latest_date(root: &Path) -> Option<String> {
    spare_dates(root).into_iter().last()
}

/// 备用源指纹（用于 qengine 快照缓存 key：文件变化时自动重建快照）。
pub fn spare_fingerprint(root: &Path) -> String {
    let dir = spare_dir(root);
    let mut parts: Vec<String> = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return String::new();
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for ent in entries {
        let name = ent.file_name().to_string_lossy().to_string();
        if !(name.starts_with("daily_") && name.ends_with(".parquet")) && name != "_meta.json" {
            continue;
        }
        let Ok(meta) = ent.metadata() else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        parts.push(format!("{name}:{}:{mtime}", meta.len()));
    }
    parts.join(",")
}

fn read_spare_file(path: &Path) -> Result<Vec<SpareBar>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_in_memory()?;
    let sql = format!(
        "SELECT ts, symbol, open, high, low, close, volume, amount, limit_up, limit_down, \
         total_shares, float_shares, total_mv, circ_mv, turnover_rate, source, quality \
         FROM read_parquet({})",
        parquet_url(path)
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(SpareBar {
            ts: r.get::<_, i64>(0)?,
            symbol: r.get::<_, String>(1)?,
            open: r.get::<_, f64>(2)?,
            high: r.get::<_, f64>(3)?,
            low: r.get::<_, f64>(4)?,
            close: r.get::<_, f64>(5)?,
            volume: r.get::<_, f64>(6)?,
            amount: r.get::<_, f64>(7)?,
            limit_up: r.get::<_, Option<f64>>(8)?,
            limit_down: r.get::<_, Option<f64>>(9)?,
            total_shares: r.get::<_, Option<f64>>(10)?,
            float_shares: r.get::<_, Option<f64>>(11)?,
            total_mv: r.get::<_, Option<f64>>(12)?,
            circ_mv: r.get::<_, Option<f64>>(13)?,
            turnover_rate: r.get::<_, Option<f64>>(14)?,
            source: r.get::<_, Option<String>>(15)?.unwrap_or_default(),
            quality: r.get::<_, Option<String>>(16)?.unwrap_or_default(),
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// 读取备用源在 `[start, end]` 区间的日线（`Date` 为天数）。文件不存在返回空。
pub fn read_spare_range(root: &Path, start: i64, end: i64) -> Result<Vec<SpareBar>> {
    let mut out = Vec::new();
    for date in spare_dates(root) {
        let Some(d) = qcore::parse_date(&date) else {
            continue;
        };
        if (d as i64) < start || (d as i64) > end {
            continue;
        }
        let path = spare_file(root, &date);
        let mut bars = read_spare_file(&path).with_context(|| format!("读取备用日线 {}", path.display()))?;
        out.append(&mut bars);
    }
    Ok(out)
}

/// 写入某交易日的备用源 parquet（与已有文件按 symbol 合并；快照行优先于 K 线估算行）。
pub fn write_spare_date(root: &Path, date: &str, bars: &[SpareBar]) -> Result<usize> {
    let dir = spare_dir(root);
    fs::create_dir_all(&dir)?;
    let path = spare_file(root, date);
    let existing = read_spare_file(&path).unwrap_or_default();
    let mut merged: BTreeMap<String, SpareBar> = BTreeMap::new();
    for b in existing {
        merged.insert(b.symbol.clone(), b);
    }
    for b in bars {
        if let Some(old) = merged.get(&b.symbol) {
            // 已有快照完整行时，不用 K 线估算行覆盖（除非新行也是快照）
            if old.quality.starts_with("snapshot") && b.source == "tencent_kline" {
                continue;
            }
        }
        merged.insert(b.symbol.clone(), b.clone());
    }
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE spare (ts BIGINT, symbol VARCHAR, open DOUBLE, high DOUBLE, low DOUBLE, \
         close DOUBLE, volume DOUBLE, amount DOUBLE, limit_up DOUBLE, limit_down DOUBLE, \
         total_shares DOUBLE, float_shares DOUBLE, total_mv DOUBLE, circ_mv DOUBLE, \
         turnover_rate DOUBLE, source VARCHAR, quality VARCHAR)",
    )?;
    {
        let tx = conn.unchecked_transaction()?;
        let mut stmt = tx.prepare(
            "INSERT INTO spare VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?;
        for b in merged.values() {
            stmt.execute(duckdb::params![
                b.ts,
                b.symbol,
                b.open,
                b.high,
                b.low,
                b.close,
                b.volume,
                b.amount,
                b.limit_up,
                b.limit_down,
                b.total_shares,
                b.float_shares,
                b.total_mv,
                b.circ_mv,
                b.turnover_rate,
                b.source,
                b.quality,
            ])?;
        }
        drop(stmt);
        tx.commit()?;
    }
    let tmp = dir.join(format!("daily_{}.parquet.tmp", date.replace('-', "")));
    let _ = fs::remove_file(&tmp);
    conn.execute_batch(&format!(
        "COPY spare TO {} (FORMAT PARQUET)",
        parquet_url(&tmp)
    ))?;
    let _ = fs::remove_file(&path);
    fs::rename(&tmp, &path)?;
    Ok(merged.len())
}

/// 读取证券主表中的在市股票（`delist_date IS NULL`），返回 qdata 代码列表。
pub fn active_stock_symbols(root: &Path) -> Result<Vec<String>> {
    let master = root.join("reference").join("securities_master.parquet");
    if !master.exists() {
        return Err(anyhow!("缺少证券主表 {}", master.display()));
    }
    let conn = Connection::open_in_memory()?;
    let sql = format!(
        "SELECT symbol FROM read_parquet({}) WHERE delist_date IS NULL ORDER BY symbol",
        parquet_url(&master)
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn fetch_snapshot_chunk(client: &HttpClient, chunk: &[String]) -> Result<Vec<SpareBar>> {
    let syms: Vec<String> = chunk.iter().filter_map(|s| qdata_to_tencent(s)).collect();
    if syms.is_empty() {
        return Ok(Vec::new());
    }
    let url = format!("{TENCENT_QUOTE_URL}{}", syms.join(","));
    let text = client.get_gbk(&url, &[("Referer", TENCENT_QUOTE_REFERER)])?;
    Ok(parse_tencent_snapshot(&text))
}

/// 批量抓取腾讯快照（并发分块）。`progress(已完成批数, 总批数)`。
pub fn fetch_snapshot_bars(
    client: &HttpClient,
    symbols: &[String],
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<(Vec<SpareBar>, Vec<String>)> {
    let chunks: Vec<Vec<String>> = symbols.chunks(QUOTE_CHUNK).map(|c| c.to_vec()).collect();
    if chunks.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let total = chunks.len();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: Mutex<Vec<Result<Vec<SpareBar>, String>>> = Mutex::new(Vec::new());
    let workers = SNAPSHOT_WORKERS.min(total);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= total {
                    break;
                }
                let r = fetch_snapshot_chunk(client, &chunks[i]).map_err(|e| format!("第 {} 批: {e:#}", i + 1));
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                progress(n, total);
                results.lock().unwrap().push(r);
            });
        }
    });
    let mut bars = Vec::new();
    let mut errors = Vec::new();
    for r in results.into_inner().unwrap() {
        match r {
            Ok(mut b) => bars.append(&mut b),
            Err(e) => errors.push(e),
        }
    }
    if bars.is_empty() && !errors.is_empty() {
        return Err(anyhow!("腾讯快照全部失败: {}", errors[0]));
    }
    Ok((bars, errors))
}

fn fetch_kline_chunk(client: &HttpClient, symbol: &str, days: usize) -> Result<Vec<SpareBar>> {
    let Some(tencent) = qdata_to_tencent(symbol) else {
        return Ok(Vec::new());
    };
    let url = format!(
        "{TENCENT_KLINE_URL}?param={tencent},day,,,{}",
        days + 2
    );
    let text = client.get_text(&url, &[("Referer", TENCENT_QUOTE_REFERER)])?;
    let bars = parse_tencent_kline(&text, symbol)?;
    let spare = kline_to_spare(symbol, &bars);
    let keep = spare.len().saturating_sub(days);
    Ok(spare.into_iter().skip(keep).collect())
}

fn update_meta(root: &Path, latest: Option<String>, rows: usize, days: &[DayReport], notes: &[String]) {
    let prev = read_meta(root).unwrap_or_default();
    let mut all_days = prev.days;
    for d in days {
        all_days.retain(|x| x.date != d.date);
        all_days.push(d.clone());
    }
    all_days.sort_by(|a, b| a.date.cmp(&b.date));
    let now = now_unix();
    let (y, m, d, hh, mm, ss) = beijing_parts(now);
    let meta = SpareMeta {
        updated_at: format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}"),
        latest_date: latest.or(prev.latest_date),
        rows,
        days: all_days,
        notes: notes.to_vec(),
    };
    let _ = write_meta(root, &meta);
}

fn write_days(root: &Path, grouped: BTreeMap<String, Vec<SpareBar>>) -> Result<(Vec<DayReport>, usize, Option<String>)> {
    let mut reports = Vec::new();
    let mut total = 0usize;
    let mut latest = None;
    for (date, bars) in grouped {
        let rows = write_spare_date(root, &date, &bars)?;
        let source = bars
            .first()
            .map(|b| b.source.clone())
            .unwrap_or_else(|| "unknown".into());
        let quality = if bars.iter().all(|b| b.quality.starts_with("snapshot")) {
            "snapshot".to_string()
        } else if bars.iter().any(|b| b.quality.starts_with("snapshot")) {
            "snapshot+kline_estimated".to_string()
        } else {
            "kline_estimated".to_string()
        };
        total += rows;
        latest = Some(date.clone());
        reports.push(DayReport {
            date,
            rows,
            source,
            quality,
        });
    }
    Ok((reports, total, latest))
}

/// 一键补最新日线：腾讯快照（含成交额、涨跌停、股本/市值）。
pub fn backfill_snapshot(
    root: &Path,
    client: &HttpClient,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<BackfillReport> {
    let t0 = std::time::Instant::now();
    let codes = active_stock_symbols(root)?;
    let (bars, errors) = fetch_snapshot_bars(client, &codes, progress)?;
    let mut grouped: BTreeMap<String, Vec<SpareBar>> = BTreeMap::new();
    for b in bars {
        let date = qcore::format_date(qcore::ts_to_date(b.ts));
        grouped.entry(date).or_default().push(b);
    }
    let fetched = grouped.values().map(|v| v.len()).sum::<usize>();
    let (days, rows, latest) = write_days(root, grouped)?;
    let mut notes = vec![format!(
        "腾讯快照覆盖 {fetched}/{} 只在市股票（停牌/无成交股票无当日快照）",
        codes.len()
    )];
    if !errors.is_empty() {
        notes.push(format!("{} 批快照请求失败（已跳过）", errors.len()));
    }
    update_meta(root, latest.clone(), rows, &days, &notes);
    Ok(BackfillReport {
        latest_date: latest,
        rows,
        days,
        failed: errors.len(),
        elapsed_secs: t0.elapsed().as_secs_f64(),
        notes,
    })
}

/// 补最近 `days` 个交易日的 K 线（腾讯 K 线；仅 OHLCV，成交额/涨跌停为估算）。
pub fn backfill_kline(
    root: &Path,
    client: &HttpClient,
    days: usize,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<BackfillReport> {
    let t0 = std::time::Instant::now();
    let codes = active_stock_symbols(root)?;
    let total = codes.len();
    if total == 0 {
        return Err(anyhow!("证券主表没有在市股票"));
    }
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: Mutex<Vec<Result<Vec<SpareBar>, String>>> = Mutex::new(Vec::new());
    let workers = KLINE_WORKERS.min(total);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= total {
                    break;
                }
                let r = fetch_kline_chunk(client, &codes[i], days)
                    .map_err(|e| format!("{}: {e:#}", codes[i]));
                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 50 == 0 || n == total {
                    progress(n, total);
                }
                results.lock().unwrap().push(r);
            });
        }
    });
    let mut grouped: BTreeMap<String, Vec<SpareBar>> = BTreeMap::new();
    let mut errors: Vec<String> = Vec::new();
    let mut ok_symbols = 0usize;
    for r in results.into_inner().unwrap() {
        match r {
            Ok(bars) => {
                if !bars.is_empty() {
                    ok_symbols += 1;
                }
                for b in bars {
                    let date = qcore::format_date(qcore::ts_to_date(b.ts));
                    grouped.entry(date).or_default().push(b);
                }
            }
            Err(e) => errors.push(e),
        }
    }
    if grouped.is_empty() {
        return Err(anyhow!(
            "腾讯 K 线全部失败（{} 只）: {}",
            errors.len(),
            errors.first().cloned().unwrap_or_default()
        ));
    }
    let (reports, rows, latest) = write_days(root, grouped)?;
    let mut notes = vec![
        format!("腾讯 K 线覆盖 {ok_symbols}/{total} 只股票，最近 {days} 个交易日"),
        "K 线口径：成交额按 OHLC 均价估算；涨跌停按昨收规则计算（不含 ST 特殊幅度）；无股本/市值/换手率".into(),
    ];
    if !errors.is_empty() {
        notes.push(format!("{} 只股票 K 线请求失败（已跳过）", errors.len()));
    }
    update_meta(root, latest.clone(), rows, &reports, &notes);
    Ok(BackfillReport {
        latest_date: latest,
        rows,
        days: reports,
        failed: errors.len(),
        elapsed_secs: t0.elapsed().as_secs_f64(),
        notes,
    })
}

/// 本地 `stock/1d` 最新交易日（从最新年份 parquet 的 `max(ts)` 得出）。
pub fn local_daily_last(root: &Path) -> Option<String> {
    let dir = root.join("stock").join("1d");
    let mut years: Vec<PathBuf> = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else {
        return None;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|s| s.to_str()) == Some("parquet") {
            years.push(p);
        }
    }
    years.sort();
    let latest = years.last()?;
    let conn = Connection::open_in_memory().ok()?;
    let sql = format!("SELECT max(ts) FROM read_parquet({})", parquet_url(latest));
    let ts: Option<i64> = conn.query_row(&sql, [], |r| r.get::<_, Option<i64>>(0)).ok()?;
    let ts = ts?;
    if ts <= 0 {
        return None;
    }
    Some(qcore::format_date(qcore::ts_to_date(ts)))
}

/// 按北京时间与交易日历计算「预期最新已完成交易日」。
///
/// 规则：交易日 15:30 之后当日算已完成；否则取严格早于今天的最后一个交易日。
pub fn compute_expected_last(calendar: &[TradeDay], now_ts: i64) -> Option<String> {
    let (y, m, d, hh, mm, _ss) = beijing_parts(now_ts);
    let today = format!("{y:04}-{m:02}-{d:02}");
    let after_close = hh * 60 + mm >= CLOSE_CUTOFF_MINUTES;
    let open_days: Vec<&str> = calendar
        .iter()
        .filter(|t| t.is_open)
        .map(|t| t.date.as_str())
        .collect();
    if after_close {
        open_days
            .iter()
            .rev()
            .find(|d| **d <= today.as_str())
            .map(|s| s.to_string())
    } else {
        open_days
            .iter()
            .rev()
            .find(|d| **d < today.as_str())
            .map(|s| s.to_string())
    }
}

/// 由本地最新日线、交易日历与当前时间计算滞后状态（纯函数，便于测试）。
pub fn freshness_from(
    local_last: Option<&str>,
    calendar: &[TradeDay],
    now_ts: i64,
) -> (Option<String>, usize, FreshnessState) {
    let expected = compute_expected_last(calendar, now_ts);
    let (Some(local), Some(exp)) = (local_last, expected.as_deref()) else {
        return (expected, 0, FreshnessState::Unknown);
    };
    if local >= exp {
        return (expected, 0, FreshnessState::Fresh);
    }
    let lag = calendar
        .iter()
        .filter(|t| t.is_open && t.date.as_str() > local && t.date.as_str() <= exp)
        .count();
    (expected, lag.max(1), FreshnessState::Lag)
}

/// 检查本地日线新鲜度（含备用源最新日期与上次同步信息）。
pub fn check_freshness(root: &Path, now_ts: i64) -> DailyFreshness {
    let local_last = local_daily_last(root);
    let cal_path = root.join("reference").join("trade_calendar.parquet");
    let meta = read_meta(root).unwrap_or_default();
    let mut out = DailyFreshness {
        local_last_date: local_last.clone(),
        spare_last_date: spare_latest_date(root),
        spare_rows: meta.rows,
        spare_updated_at: meta.updated_at.clone(),
        spare_notes: meta.notes.clone(),
        ..Default::default()
    };
    match fetch_trade_calendar_from(&cal_path) {
        Ok(cal) => {
            let (expected, lag, state) = freshness_from(local_last.as_deref(), &cal, now_ts);
            out.expected_last_date = expected;
            out.lag_trading_days = lag;
            out.state = state;
            out.note = match state {
                FreshnessState::Fresh => "本地日线已包含预期最新交易日".into(),
                FreshnessState::Lag => format!(
                    "本地日线落后 {lag} 个交易日，可一键补齐（腾讯快照/K线）"
                ),
                FreshnessState::Unknown => {
                    if local_last.is_none() {
                        "未找到本地 stock/1d 日线".into()
                    } else {
                        "缺少交易日历或当前日期不在日历范围内".into()
                    }
                }
            };
        }
        Err(e) => {
            out.state = FreshnessState::Unknown;
            out.note = format!("读取交易日历失败: {e}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap_line(key: &str, over: &[(usize, &str)]) -> String {
        let mut f: Vec<String> = vec!["0".to_string(); 90];
        f[0] = "1".into();
        f[1] = "测试".into();
        f[2] = key[2..].into();
        for (i, v) in over {
            f[*i] = (*v).into();
        }
        format!("v_{key}=\"{}\"", f.join("~"))
    }

    #[test]
    fn snapshot_units_and_fields() {
        let text = format!(
            "{};{};{};",
            snap_line("sh600000", &[
                (3, "11.10"), (4, "10.90"), (5, "10.97"), (30, "20261228161459"),
                (33, "11.13"), (34, "10.88"), (35, "11.10/615603/678154852"),
                (36, "615603"), (38, "0.18"), (44, "3696.95"), (45, "3696.95"),
                (47, "11.99"), (48, "9.81"), (57, "67815.4852"),
                (72, "33305838300"), (73, "33305838300"),
            ]),
            snap_line("sh688981", &[
                (3, "109.55"), (4, "100.00"), (5, "100.50"), (30, "20261228161459"),
                (33, "110.00"), (34, "99.00"), (35, "109.55/36941817/4109153015"),
                (36, "36941817"), (47, "138.60"), (48, "92.40"),
                (72, "2000593909"), (73, "8562518537"),
            ]),
            snap_line("bj920000", &[
                (3, "8.88"), (4, "8.80"), (5, "8.85"), (30, "20261228153332"),
                (33, "9.00"), (34, "8.50"), (35, "8.88/1865/1669299"),
                (36, "1865"), (47, "11.68"), (48, "6.30"),
                (72, "57593925"), (73, "91680000"),
            ]),
        );
        let bars = parse_tencent_snapshot(&text);
        assert_eq!(bars.len(), 3);
        let sh = &bars[0];
        assert_eq!(sh.symbol, "600000.XSHG");
        assert_eq!(sh.ts, qcore::parse_date("2026-12-28").unwrap() as i64 * 86_400_000);
        assert!((sh.volume - 61_560_300.0).abs() < 1.0, "手→股: {}", sh.volume);
        assert!((sh.amount - 678_154_852.0).abs() < 1.0);
        assert_eq!(sh.limit_up, Some(11.99));
        assert_eq!(sh.limit_down, Some(9.81));
        assert_eq!(sh.total_shares, Some(33_305_838_300.0));
        assert!((sh.total_mv.unwrap() - 3696.95e8).abs() < 1.0);
        assert_eq!(sh.turnover_rate, Some(0.18));
        let kcb = &bars[1];
        assert_eq!(kcb.symbol, "688981.XSHG");
        assert!((kcb.volume - 36_941_817.0).abs() < 1.0, "科创板已是股: {}", kcb.volume);
        assert_eq!(kcb.limit_up, Some(138.60));
        let bj = &bars[2];
        assert_eq!(bj.symbol, "920000.XBSE");
        assert!((bj.volume - 186_500.0).abs() < 1.0, "北交所手→股: {}", bj.volume);
        assert_eq!(bj.limit_up, Some(11.68));
    }

    #[test]
    fn snapshot_skips_intraday_and_bad_lines() {
        // 时间戳 10:30 → 盘中快照跳过
        let line = "v_sh600000=\"1~浦发银行~600000~11.10~10.90~10.97~100~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~20261229103000~0~0~11.13~10.88~11.10/100/1110~100~0~0~0~11.10~11.10~11.10~11.10~0~0~11.99~9.81~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~33305838300~33305838300\";";
        assert!(parse_tencent_snapshot(line).is_empty());
        assert!(parse_tencent_snapshot("garbage;;v_sh600000=\"short\";").is_empty());
    }

    #[test]
    fn kline_order_and_units() {
        let json = r#"{"code":0,"data":{"sh600000":{"day":[["2026-12-26","10.90","10.97","11.00","10.80","600000"],["2026-12-27","10.97","11.10","11.13","10.88","615603"]]}}}"#;
        let bars = parse_tencent_kline(json, "600000.XSHG").unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].open, 10.90);
        assert_eq!(bars[0].close, 10.97);
        assert_eq!(bars[0].high, 11.00);
        assert_eq!(bars[0].low, 10.80);
        let spare = kline_to_spare("600000.XSHG", &bars);
        assert_eq!(spare.len(), 2);
        assert!((spare[1].volume - 61_560_300.0).abs() < 1.0);
        assert!(spare[1].amount > 0.0);
        assert_eq!(spare[1].limit_up, Some(12.07));
        assert_eq!(spare[0].limit_up, None);
        assert_eq!(spare[1].quality, "kline_estimated");
        let kcb_json = r#"{"data":{"sh688981":{"day":[["2026-12-26","100","101","102","99","1000000"],["2026-12-27","101","102","103","100","2000000"]]}}}"#;
        let kb = parse_tencent_kline(kcb_json, "688981.XSHG").unwrap();
        let ks = kline_to_spare("688981.XSHG", &kb);
        assert!((ks[1].volume - 2_000_000.0).abs() < 1.0);
        assert_eq!(ks[1].limit_up, Some(round2_test(101.0 * 1.2)));
    }

    fn round2_test(v: f64) -> f64 {
        (v * 100.0).round() / 100.0
    }

    #[test]
    fn freshness_rules() {
        let cal = vec![
            TradeDay { date: "2026-12-25".into(), is_open: true, ..Default::default() },
            TradeDay { date: "2026-12-28".into(), is_open: true, ..Default::default() },
            TradeDay { date: "2026-12-29".into(), is_open: true, ..Default::default() },
            TradeDay { date: "2026-12-30".into(), is_open: true, ..Default::default() },
        ];
        // 2026-12-29 07:00 北京 → 预期 12-28（未收盘）
        let morning = crate::time::parse_compact_beijing("20261229070000").unwrap();
        assert_eq!(compute_expected_last(&cal, morning).as_deref(), Some("2026-12-28"));
        let (exp, lag, st) = freshness_from(Some("2026-12-28"), &cal, morning);
        assert_eq!(exp.as_deref(), Some("2026-12-28"));
        assert_eq!((lag, st), (0, FreshnessState::Fresh));
        let (_, lag, st) = freshness_from(Some("2026-12-25"), &cal, morning);
        assert_eq!((lag, st), (1, FreshnessState::Lag));
        // 2026-12-29 16:00 北京 → 预期 12-29
        let after = crate::time::parse_compact_beijing("20261229160000").unwrap();
        assert_eq!(compute_expected_last(&cal, after).as_deref(), Some("2026-12-29"));
        let (_, lag, st) = freshness_from(Some("2026-12-28"), &cal, after);
        assert_eq!((lag, st), (1, FreshnessState::Lag));
        // 周六 2027-01-02 10:00 → 预期 12-30（严格早于今天）
        let sat = crate::time::parse_compact_beijing("20270102100000").unwrap();
        assert_eq!(compute_expected_last(&cal, sat).as_deref(), Some("2026-12-30"));
        assert_eq!(freshness_from(None, &cal, morning).2, FreshnessState::Unknown);
    }

    #[test]
    fn spare_roundtrip_and_merge() {
        let dir = std::env::temp_dir().join(format!(
            "qrealtime_spare_test_{}_{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let date = "2026-12-28";
        let mk = |symbol: &str, source: &str, quality: &str, close: f64| SpareBar {
            ts: qcore::parse_date(date).unwrap() as i64 * 86_400_000,
            symbol: symbol.into(),
            open: 10.0,
            high: 11.0,
            low: 9.5,
            close,
            volume: 1000.0,
            amount: 10_500.0,
            limit_up: Some(11.0),
            limit_down: Some(9.0),
            total_shares: Some(100_000.0),
            float_shares: Some(80_000.0),
            total_mv: Some(1e6),
            circ_mv: Some(8e5),
            turnover_rate: Some(1.2),
            source: source.into(),
            quality: quality.into(),
        };
        let snap = vec![mk("600000.XSHG", "tencent_snapshot", "snapshot", 10.5)];
        assert_eq!(write_spare_date(&dir, date, &snap).unwrap(), 1);
        // K 线估算行不覆盖已有快照行
        let kl = vec![
            mk("600000.XSHG", "tencent_kline", "kline_estimated", 99.0),
            mk("000001.XSHE", "tencent_kline", "kline_estimated", 12.0),
        ];
        assert_eq!(write_spare_date(&dir, date, &kl).unwrap(), 2);
        let bars = read_spare_range(&dir, 0, i64::MAX).unwrap();
        assert_eq!(bars.len(), 2);
        let sh = bars.iter().find(|b| b.symbol == "600000.XSHG").unwrap();
        assert_eq!(sh.close, 10.5);
        assert_eq!(sh.source, "tencent_snapshot");
        assert_eq!(spare_latest_date(&dir).as_deref(), Some(date));
        assert!(!spare_fingerprint(&dir).is_empty());
        // 读取区间过滤
        assert!(read_spare_range(&dir, 0, 0).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
