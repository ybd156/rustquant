//! 实时行情：腾讯 / 新浪 / 东方财富 三个免费源，自动降级、批量抓取、错误隔离。
//!
//! 接口实测（2026-12-28 02:40 北京时间，非交易时段，数据为 2026-12-25 收盘快照）：
//!
//! 1) 东方财富（首选，UTF-8 JSON，一次可批量）：
//!    `GET https://push2.eastmoney.com/api/qt/ulist.np/get?fltt=2&invt=2&fields=f2,f3,f4,f5,f6,f12,f13,f14,f15,f16,f17,f18,f124&secids=1.000300,0.399006,1.600000`
//!    返回 `{"data":{"diff":[{f2:3902.84,f3:-0.68,f5:129401374,f6:305480977366.3,f12:"000300",f13:1,f14:"沪深300",f15:3945.18,f16:3900.68,f17:3918.15,f18:3929.5,f124:1798186299}, ...]}}`
//!    f2 最新价 / f3 涨跌幅% / f5 成交量(手) / f6 成交额(元) / f12 代码 / f13 市场(1=沪,0=深北) / f14 名称 /
//!    f15 最高 / f16 最低 / f17 今开 / f18 昨收 / f124 行情时间(Unix 秒)。
//!    secid 规则：沪市 `1.600000`，深市/北交所 `0.000001`。`000001.SH` 与 `000001.SZ` 同时请求可区分。
//!
//! 2) 腾讯（备用，GBK 文本，一次可批量）：
//!    `GET https://qt.gtimg.cn/q=sh000300,sz399006,sh600000`
//!    返回 `v_sh000300="1~沪深300~000300~3902.84~3929.50~3918.15~...~20261225161409~-26.66~-0.68~3945.18~3900.68~3902.84/129401374/305480977366~129401374~30548098~...";`
//!    字段（`~` 分隔）：1 名称、2 代码、3 最新价、4 昨收、5 今开、30 时间 YYYYMMDDHHMMSS、31 涨跌、32 涨跌幅%、
//!    33 最高、34 最低、35 `价格/成交量(手)/成交额(元)`、36 成交量(手)、37 成交额(万元)。
//!    未知代码返回 `v_pv_none_match="1";`。
//!
//! 3) 新浪（备用，GBK 文本，**必须带 Referer**，否则返回 `Forbidden`）：
//!    `GET https://hq.sinajs.cn/list=sh000300,sz399006,sh600000` + `Referer: https://finance.sina.com.cn/`
//!    返回 `var hq_str_sh600000="浦发银行,10.830,10.810,10.900,11.000,10.810,...,40113771,438503617.000,...,2026-12-25,15:34:58,00,...";`
//!    字段（`,` 分隔）：0 名称、1 今开、2 昨收、3 最新价、4 最高、5 最低、8 成交量(股)、9 成交额(元)、
//!    30 日期、31 时间。新浪不直接给涨跌幅，由 `(最新价 - 昨收) / 昨收 × 100` 计算。

use std::collections::HashMap;

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use crate::http::{parallel_map, HttpClient};
use crate::model::{eastmoney_secid, normalize_code, prefixed_symbol, Quote};
use crate::time::{now_unix, parse_beijing_datetime, parse_compact_beijing};

pub const EASTMONEY_URL: &str = "https://push2.eastmoney.com/api/qt/ulist.np/get";
pub const EASTMONEY_FIELDS: &str = "f2,f3,f4,f5,f6,f12,f13,f14,f15,f16,f17,f18,f124";
pub const TENCENT_URL: &str = "https://qt.gtimg.cn/q=";
pub const SINA_URL: &str = "https://hq.sinajs.cn/list=";
pub const SINA_REFERER: &str = "https://finance.sina.com.cn/";
pub const TENCENT_REFERER: &str = "https://gu.qq.com/";
pub const EASTMONEY_REFERER: &str = "https://quote.eastmoney.com/";
/// 单次请求的代码数量上限（三个源实测 10 个无压力，50 为保守值）。
pub const QUOTE_CHUNK: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteSource {
    Eastmoney,
    Tencent,
    Sina,
}

impl QuoteSource {
    pub fn name(self) -> &'static str {
        match self {
            QuoteSource::Eastmoney => "eastmoney",
            QuoteSource::Tencent => "tencent",
            QuoteSource::Sina => "sina",
        }
    }
}

/// 降级顺序：东方财富（字段最全、JSON）→ 腾讯 → 新浪。
pub const QUOTE_SOURCE_CHAIN: &[QuoteSource] = &[QuoteSource::Eastmoney, QuoteSource::Tencent, QuoteSource::Sina];

/// 抓取实时行情（默认客户端，自动按 `QUOTE_SOURCE_CHAIN` 降级）。
pub fn fetch_quotes(codes: &[String]) -> Result<Vec<Quote>> {
    let client = HttpClient::default_client();
    fetch_quotes_with(&client, codes)
}

/// 抓取实时行情（指定客户端）。所有源都失败时返回 Err（包含每个源的错误信息）；
/// 部分分片失败时返回成功的部分。
pub fn fetch_quotes_with(client: &HttpClient, codes: &[String]) -> Result<Vec<Quote>> {
    let mut errors = Vec::new();
    for &source in QUOTE_SOURCE_CHAIN {
        match fetch_quotes_from(client, source, codes) {
            Ok(quotes) if !quotes.is_empty() => return Ok(quotes),
            Ok(_) => errors.push(format!("{}: 返回空结果", source.name())),
            Err(err) => errors.push(format!("{}: {err:#}", source.name())),
        }
    }
    Err(anyhow!("所有行情源均失败: {}", errors.join("; ")))
}

/// 从指定源抓取行情（批量按 `QUOTE_CHUNK` 分片并发，单片失败不影响其它片）。
pub fn fetch_quotes_from(client: &HttpClient, source: QuoteSource, codes: &[String]) -> Result<Vec<Quote>> {
    let normalized: Vec<String> = codes.iter().filter_map(|c| normalize_code(c).ok()).collect();
    if normalized.is_empty() {
        return Ok(Vec::new());
    }
    let fetched_at = now_unix();
    let chunks: Vec<Vec<String>> = normalized.chunks(QUOTE_CHUNK).map(|c| c.to_vec()).collect();
    let jobs: Vec<_> = chunks
        .into_iter()
        .map(|chunk| move |c: &HttpClient| fetch_quote_chunk(c, source, &chunk, fetched_at))
        .collect();
    let results = parallel_map(client, jobs);
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for r in results {
        match r {
            Ok(mut qs) => out.append(&mut qs),
            Err(err) => errors.push(format!("{err:#}")),
        }
    }
    if out.is_empty() && !errors.is_empty() {
        return Err(anyhow!("{}", errors.join("; ")));
    }
    Ok(out)
}

fn fetch_quote_chunk(
    client: &HttpClient,
    source: QuoteSource,
    codes: &[String],
    fetched_at: i64,
) -> Result<Vec<Quote>> {
    match source {
        QuoteSource::Eastmoney => {
            let secids: Vec<String> = codes.iter().filter_map(|c| eastmoney_secid(c)).collect();
            if secids.is_empty() {
                return Ok(Vec::new());
            }
            let url = format!(
                "{EASTMONEY_URL}?fltt=2&invt=2&fields={EASTMONEY_FIELDS}&secids={}",
                secids.join(",")
            );
            let text = client.get_text(&url, &[("Referer", EASTMONEY_REFERER)])?;
            parse_eastmoney(&text, fetched_at).context("解析东方财富行情失败")
        }
        QuoteSource::Tencent => {
            let syms: Vec<String> = codes.iter().filter_map(|c| prefixed_symbol(c)).collect();
            if syms.is_empty() {
                return Ok(Vec::new());
            }
            let url = format!("{TENCENT_URL}{}", syms.join(","));
            let text = client.get_gbk(&url, &[("Referer", TENCENT_REFERER)])?;
            parse_tencent(&text, fetched_at).context("解析腾讯行情失败")
        }
        QuoteSource::Sina => {
            let syms: Vec<String> = codes.iter().filter_map(|c| prefixed_symbol(c)).collect();
            if syms.is_empty() {
                return Ok(Vec::new());
            }
            let url = format!("{SINA_URL}{}", syms.join(","));
            let text = client.get_gbk(&url, &[("Referer", SINA_REFERER)])?;
            parse_sina(&text, fetched_at).context("解析新浪行情失败")
        }
    }
}

fn parse_f64(s: &str) -> f64 {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(0.0)
}

fn json_f64(row: &Value, key: &str) -> Option<f64> {
    match row.get(key) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 解析东方财富 `ulist.np/get` 响应。
pub fn parse_eastmoney(text: &str, fetched_at: i64) -> Result<Vec<Quote>> {
    let root: Value = serde_json::from_str(text)?;
    let diff = root
        .pointer("/data/diff")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in diff {
        let digits = match row.get("f12").and_then(|v| v.as_str()) {
            Some(s) if s.len() == 6 => s.to_string(),
            _ => continue,
        };
        let market = row.get("f13").and_then(|v| v.as_i64()).unwrap_or(0);
        let exch = if market == 1 {
            "SH"
        } else if digits.starts_with('4') || digits.starts_with('8') || digits.starts_with("92") {
            "BJ"
        } else {
            "SZ"
        };
        let price = json_f64(&row, "f2").unwrap_or(0.0);
        if price <= 0.0 {
            continue; // 停牌/无报价
        }
        let prev_close = json_f64(&row, "f18").unwrap_or(0.0);
        let pct = json_f64(&row, "f3").unwrap_or_else(|| {
            if prev_close > 0.0 {
                (price - prev_close) / prev_close * 100.0
            } else {
                0.0
            }
        });
        // f5 单位为「手」，统一换算为股
        let volume = json_f64(&row, "f5").unwrap_or(0.0) * 100.0;
        let amount = json_f64(&row, "f6").unwrap_or(0.0);
        let ts = json_f64(&row, "f124")
            .map(|v| v as i64)
            .filter(|&t| t > 0)
            .unwrap_or(fetched_at);
        out.push(Quote {
            ts,
            code: format!("{digits}.{exch}"),
            name: row.get("f14").and_then(|v| v.as_str()).unwrap_or("").trim().to_string(),
            price,
            pct,
            volume,
            amount,
            prev_close,
            open: json_f64(&row, "f17").unwrap_or(0.0),
            high: json_f64(&row, "f15").unwrap_or(0.0),
            low: json_f64(&row, "f16").unwrap_or(0.0),
            source: "eastmoney".to_string(),
            fetched_at,
        });
    }
    Ok(out)
}

/// 解析腾讯 `qt.gtimg.cn/q=` 响应（GBK 解码后的文本）。
pub fn parse_tencent(text: &str, fetched_at: i64) -> Result<Vec<Quote>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim();
        let Some(sym) = key.strip_prefix("v_") else { continue };
        if sym == "pv_none_match" {
            continue;
        }
        let Ok(code) = normalize_code(sym) else { continue };
        let value = line[eq + 1..]
            .trim()
            .trim_end_matches(';')
            .trim()
            .trim_matches('"');
        let f: Vec<&str> = value.split('~').collect();
        if f.len() < 38 {
            continue;
        }
        let price = parse_f64(f[3]);
        if price <= 0.0 {
            continue;
        }
        let prev_close = parse_f64(f[4]);
        let open = parse_f64(f[5]);
        let high = parse_f64(f[33]);
        let low = parse_f64(f[34]);
        let pct = parse_f64(f[32]);
        // f36 成交量(手) → 股
        let volume = parse_f64(f[36]) * 100.0;
        // f35 = "价格/成交量(手)/成交额(元)"，优先取第三段；缺失时退回 f37(万元) × 10000
        let amount = f
            .get(35)
            .and_then(|s| s.split('/').nth(2))
            .map(parse_f64)
            .filter(|&v| v > 0.0)
            .unwrap_or_else(|| parse_f64(f[37]) * 10_000.0);
        let ts = parse_compact_beijing(f[30]).unwrap_or(fetched_at);
        out.push(Quote {
            ts,
            code,
            name: f[1].trim().to_string(),
            price,
            pct,
            volume,
            amount,
            prev_close,
            open,
            high,
            low,
            source: "tencent".to_string(),
            fetched_at,
        });
    }
    Ok(out)
}

/// 解析新浪 `hq.sinajs.cn/list=` 响应（GBK 解码后的文本）。
pub fn parse_sina(text: &str, fetched_at: i64) -> Result<Vec<Quote>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim();
        let Some(sym) = key.strip_prefix("var hq_str_") else { continue };
        let Ok(code) = normalize_code(sym) else { continue };
        let value = line[eq + 1..]
            .trim()
            .trim_end_matches(';')
            .trim()
            .trim_matches('"');
        let f: Vec<&str> = value.split(',').collect();
        if f.len() < 32 {
            continue;
        }
        let price = parse_f64(f[3]);
        if price <= 0.0 {
            continue;
        }
        let open = parse_f64(f[1]);
        let prev_close = parse_f64(f[2]);
        let pct = if prev_close > 0.0 {
            (price - prev_close) / prev_close * 100.0
        } else {
            0.0
        };
        let ts = parse_beijing_datetime(&format!("{} {}", f[30], f[31])).unwrap_or(fetched_at);
        out.push(Quote {
            ts,
            code,
            name: f[0].trim().to_string(),
            price,
            pct,
            volume: parse_f64(f[8]),
            amount: parse_f64(f[9]),
            prev_close,
            open,
            high: parse_f64(f[4]),
            low: parse_f64(f[5]),
            source: "sina".to_string(),
            fetched_at,
        });
    }
    Ok(out)
}

/// 把行情按代码去重（同一批里保留第一条）。
pub fn dedupe_quotes(quotes: Vec<Quote>) -> Vec<Quote> {
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut out = Vec::with_capacity(quotes.len());
    for q in quotes {
        if seen.insert(q.code.clone(), ()).is_none() {
            out.push(q);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const EM_FIXTURE: &str = include_str!("../tests/data/eastmoney_quotes.json");
    const TX_FIXTURE: &str = include_str!("../tests/data/tencent_quotes.txt");
    const SINA_FIXTURE: &str = include_str!("../tests/data/sina_quotes.txt");

    #[test]
    fn parse_eastmoney_fixture() {
        let quotes = parse_eastmoney(EM_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(quotes.len(), 3);
        let hs300 = &quotes[0];
        assert_eq!(hs300.code, "000300.SH");
        assert_eq!(hs300.name, "沪深300");
        assert!((hs300.price - 3902.84).abs() < 1e-9);
        assert!((hs300.pct + 0.68).abs() < 1e-9);
        assert!((hs300.volume - 12_940_137_400.0).abs() < 1e-3); // 手 × 100
        assert!((hs300.amount - 305_480_977_366.3).abs() < 1e-3);
        assert!((hs300.prev_close - 3929.5).abs() < 1e-9);
        assert!((hs300.open - 3918.15).abs() < 1e-9);
        assert!((hs300.high - 3945.18).abs() < 1e-9);
        assert!((hs300.low - 3900.68).abs() < 1e-9);
        assert_eq!(hs300.ts, 1_798_186_299);
        assert_eq!(hs300.source, "eastmoney");
        assert_eq!(hs300.fetched_at, 1_700_000_000);

        assert_eq!(quotes[1].code, "399006.SZ");
        assert_eq!(quotes[1].name, "创业板指");
        assert!((quotes[1].pct + 2.18).abs() < 1e-9);

        assert_eq!(quotes[2].code, "600000.SH");
        assert_eq!(quotes[2].name, "浦发银行");
        assert!((quotes[2].price - 10.9).abs() < 1e-9);
        assert!((quotes[2].pct - 0.83).abs() < 1e-9);
        assert!((quotes[2].volume - 40_113_800.0).abs() < 1e-3);
    }

    #[test]
    fn parse_eastmoney_edge_cases() {
        // 停牌（f2 = "-"）跳过；缺 pct 时用昨收计算；非法 JSON 报错
        let text = r#"{"data":{"diff":[
            {"f2":"-","f3":"-","f12":"000002","f13":0,"f14":"万科A","f18":7.5,"f124":0},
            {"f2":10.0,"f3":"-","f12":"600000","f13":1,"f14":"浦发银行","f18":9.0,"f124":1798186299},
            {"f2":5.0,"f3":1.0,"f12":"830799","f13":0,"f14":"艾融软件","f18":4.9,"f124":1798186299}
        ]}}"#;
        let quotes = parse_eastmoney(text, 100).unwrap();
        assert_eq!(quotes.len(), 2);
        assert!((quotes[0].pct - 11.111_111).abs() < 1e-4); // (10-9)/9*100
        assert_eq!(quotes[0].ts, 1_798_186_299);
        assert_eq!(quotes[1].code, "830799.BJ");
        assert!(parse_eastmoney("not json", 1).is_err());
        assert!(parse_eastmoney("{}", 1).unwrap().is_empty());
    }

    #[test]
    fn parse_tencent_fixture() {
        let quotes = parse_tencent(TX_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(quotes.len(), 3);
        let hs300 = &quotes[0];
        assert_eq!(hs300.code, "000300.SH");
        assert_eq!(hs300.name, "沪深300");
        assert!((hs300.price - 3902.84).abs() < 1e-9);
        assert!((hs300.pct + 0.68).abs() < 1e-9);
        assert!((hs300.prev_close - 3929.5).abs() < 1e-9);
        assert!((hs300.open - 3918.15).abs() < 1e-9);
        assert!((hs300.high - 3945.18).abs() < 1e-9);
        assert!((hs300.low - 3900.68).abs() < 1e-9);
        assert!((hs300.volume - 12_940_137_400.0).abs() < 1e-3);
        assert!((hs300.amount - 305_480_977_366.0).abs() < 1e-3);
        assert_eq!(hs300.ts, 1_798_186_449); // 20261225161409
        assert_eq!(hs300.source, "tencent");

        assert_eq!(quotes[1].code, "399006.SZ");
        assert!((quotes[1].pct + 2.18).abs() < 1e-9);

        let pufa = &quotes[2];
        assert_eq!(pufa.code, "600000.SH");
        assert_eq!(pufa.name, "浦发银行");
        assert!((pufa.price - 10.90).abs() < 1e-9);
        assert!((pufa.pct - 0.83).abs() < 1e-9);
        assert!((pufa.volume - 40_113_800.0).abs() < 1e-3);
        assert!((pufa.amount - 438_503_617.0).abs() < 1e-3);
    }

    #[test]
    fn parse_tencent_edge_cases() {
        // 未知代码、空行、损坏行、停牌（价格 0）都被跳过
        let text = "v_pv_none_match=\"1\";\nv_sh999999=\"1~测试~999999~0.00~0.00~0.00\";\ngarbage\n\nv_sz000001=\"51~平安银行~000001~11.50~11.40~11.42~100~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~0~20261225150000~0.10~0.88~11.60~11.35~11.50/100/1150~100~0\";";
        let quotes = parse_tencent(text, 42).unwrap();
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].code, "000001.SZ");
        assert_eq!(quotes[0].name, "平安银行");
        assert_eq!(quotes[0].ts, parse_compact_beijing("20261225150000").unwrap());
        assert!((quotes[0].volume - 10_000.0).abs() < 1e-9);
        assert!((quotes[0].amount - 1150.0).abs() < 1e-9);
    }

    #[test]
    fn parse_sina_fixture() {
        let quotes = parse_sina(SINA_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(quotes.len(), 3);
        let hs300 = &quotes[0];
        assert_eq!(hs300.code, "000300.SH");
        assert_eq!(hs300.name, "沪深300");
        assert!((hs300.price - 3902.8422).abs() < 1e-9);
        assert!((hs300.prev_close - 3929.4973).abs() < 1e-9);
        assert!((hs300.pct - (3902.8422 - 3929.4973) / 3929.4973 * 100.0).abs() < 1e-9);
        assert!((hs300.volume - 129_401_374.0).abs() < 1e-3);
        assert!((hs300.amount - 305_480_977_366.0).abs() < 1e-3);
        assert_eq!(hs300.ts, 1_798_184_139); // 2026-12-25 15:35:39
        assert_eq!(hs300.source, "sina");

        assert_eq!(quotes[1].code, "399006.SZ");
        assert_eq!(quotes[2].code, "600000.SH");
        assert_eq!(quotes[2].name, "浦发银行");
        assert!((quotes[2].price - 10.90).abs() < 1e-9);
        assert!((quotes[2].volume - 40_113_771.0).abs() < 1e-3);
        assert!((quotes[2].amount - 438_503_617.0).abs() < 1e-3);
        assert_eq!(quotes[2].ts, 1_798_184_098); // 2026-12-25 15:34:58
    }

    #[test]
    fn parse_sina_edge_cases() {
        // 无 Referer 时新浪返回 "Forbidden" → 解析为空；停牌价格为 0 跳过
        assert!(parse_sina("Forbidden", 1).unwrap().is_empty());
        let text = "var hq_str_sh600000=\"浦发银行,0.000,10.810,0.000,0.000,0.000,0,0,0,0.000,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,2026-12-25,15:00:00,00\";";
        assert!(parse_sina(text, 1).unwrap().is_empty());
    }

    #[test]
    fn dedupe_quotes_by_code() {
        let q1 = Quote {
            ts: 1, code: "600000.SH".into(), name: "浦发银行".into(), price: 10.0, pct: 0.0, volume: 0.0,
            amount: 0.0, prev_close: 10.0, open: 10.0, high: 10.0, low: 10.0, source: "a".into(), fetched_at: 1,
        };
        let mut q2 = q1.clone();
        q2.source = "b".into();
        let out = dedupe_quotes(vec![q1.clone(), q2, q1.clone()]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].source, "a");
    }

    #[test]
    fn fetch_quotes_from_ignores_invalid_codes_without_network() {
        let client = HttpClient::default_client();
        for &src in QUOTE_SOURCE_CHAIN {
            let out = fetch_quotes_from(&client, src, &["bad".to_string(), "12345".to_string()]).unwrap();
            assert!(out.is_empty(), "{}", src.name());
        }
    }
}
