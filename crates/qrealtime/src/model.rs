//! 数据模型、代码归一化与新闻内容哈希。

use anyhow::{anyhow, Result};

/// 实时行情快照（一条 = 一个代码在一个时间戳上的报价）。
#[derive(Clone, Debug, PartialEq)]
pub struct Quote {
    /// 行情时间（Unix 秒，北京时间换算）。
    pub ts: i64,
    /// 归一化代码，如 `600000.SH` / `000300.SH` / `399006.SZ`。
    pub code: String,
    /// 证券简称。
    pub name: String,
    /// 最新价（元）。
    pub price: f64,
    /// 涨跌幅（%）。
    pub pct: f64,
    /// 成交量（股；指数为交易所口径，新浪指数为手）。
    pub volume: f64,
    /// 成交额（元）。
    pub amount: f64,
    /// 昨收。
    pub prev_close: f64,
    /// 今开。
    pub open: f64,
    /// 最高。
    pub high: f64,
    /// 最低。
    pub low: f64,
    /// 数据来源：`eastmoney` / `tencent` / `sina`。
    pub source: String,
    /// 抓取时刻（Unix 秒）。
    pub fetched_at: i64,
}

/// 实时新闻条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewsItem {
    /// 来源内 id（财联社 id / 东财 code / 新浪 id）。
    pub id: String,
    /// 发布时间（Unix 秒）。
    pub ts: i64,
    /// 来源：`cls` / `eastmoney` / `sina7x24`。
    pub source: String,
    /// 标题（新浪/财联社无独立标题时从 `【...】` 提取）。
    pub title: String,
    /// 正文（已剥离与标题重复的 `【标题】` 前缀）。
    pub content: String,
    /// 原文链接（可能为空）。
    pub url: String,
    /// 内容哈希（FNV-1a 64，跨源去重用）。
    pub hash: String,
}

/// 默认自选列表：常用指数 + 若干权重股（沪深300 成分代表）。
pub const DEFAULT_WATCHLIST: &[&str] = &[
    "000300.SH", // 沪深300
    "399006.SZ", // 创业板指
    "000001.SH", // 上证指数
    "399001.SZ", // 深证成指
    "600519.SH", // 贵州茅台
    "000858.SZ", // 五粮液
    "601318.SH", // 中国平安
    "600036.SH", // 招商银行
    "300750.SZ", // 宁德时代
    "000001.SZ", // 平安银行
];

pub fn default_watchlist() -> Vec<String> {
    DEFAULT_WATCHLIST.iter().map(|s| s.to_string()).collect()
}

/// 推断交易所（裸 6 位代码）：6/5/9 → SH，0/1/2/3 → SZ，4/8 → BJ。
fn infer_exchange(digits: &str) -> Option<&'static str> {
    match digits.as_bytes().first()? {
        b'6' | b'5' | b'9' => Some("SH"),
        b'0' | b'1' | b'2' | b'3' => Some("SZ"),
        b'4' | b'8' => Some("BJ"),
        _ => None,
    }
}

/// 归一化证券代码为 `<6位数字>.<SH|SZ|BJ>`。
///
/// 接受 `sh600000`、`SH600000`、`600000.SH`、`600000`（裸 6 位按首位推断；
/// 注意裸 `000300` 会推断为 SZ，指数请写 `000300.SH`）。
pub fn normalize_code(raw: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(anyhow!("空证券代码"));
    }
    let upper = s.to_ascii_uppercase();
    let (digits, exch) = if let Some((d, e)) = upper.split_once('.') {
        let e = match e {
            "SH" | "SS" | "XSHG" => "SH",
            "SZ" | "XSHE" => "SZ",
            "BJ" | "XBSE" => "BJ",
            _ => return Err(anyhow!("未知交易所后缀: {raw}")),
        };
        (d.to_string(), e.to_string())
    } else if upper.len() == 8
        && (upper.starts_with("SH") || upper.starts_with("SZ") || upper.starts_with("BJ"))
    {
        (upper[2..].to_string(), upper[..2].to_string())
    } else {
        let e = infer_exchange(&upper).ok_or_else(|| anyhow!("无法识别交易所: {raw}"))?;
        (upper.clone(), e.to_string())
    };
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(anyhow!("非法证券代码: {raw}"));
    }
    Ok(format!("{digits}.{exch}"))
}

/// 拆成 (6位数字, 交易所)。
pub fn split_code(code: &str) -> Option<(String, String)> {
    let c = normalize_code(code).ok()?;
    let (d, e) = c.split_once('.')?;
    Some((d.to_string(), e.to_string()))
}

/// 腾讯/新浪格式：`sh600000`。无法识别时返回 None。
pub fn prefixed_symbol(code: &str) -> Option<String> {
    let (digits, exch) = split_code(code)?;
    Some(format!("{}{}", exch.to_ascii_lowercase(), digits))
}

/// 东方财富 secid：沪市 `1.600000`，深市/北交所 `0.000001`。
pub fn eastmoney_secid(code: &str) -> Option<String> {
    let (digits, exch) = split_code(code)?;
    let market = if exch == "SH" { "1" } else { "0" };
    Some(format!("{market}.{digits}"))
}

fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out
}

/// 从 `【标题】正文` 中提取标题（限制 80 字以内，避免把整段当标题）。
pub fn extract_title_from_content(content: &str) -> Option<String> {
    let rest = content.trim().strip_prefix('【')?;
    let end = rest.find('】')?;
    let inner = rest[..end].trim();
    if inner.is_empty() || inner.chars().count() > 80 {
        None
    } else {
        Some(inner.to_string())
    }
}

/// 去掉正文开头与标题重复的 `【标题】` 前缀。
pub fn strip_title_prefix<'a>(content: &'a str, title: &str) -> &'a str {
    let c = content.trim();
    if title.trim().is_empty() {
        return c;
    }
    if let Some(rest) = c.strip_prefix('【') {
        if let Some(pos) = rest.find('】') {
            let inner = rest[..pos].trim();
            if inner == title.trim() {
                return rest[pos + '】'.len_utf8()..].trim();
            }
        }
    }
    c
}

/// 新闻内容哈希（FNV-1a 64，16 位十六进制）：对归一化空白后的 `标题\n正文` 计算。
/// 不同来源转载同一快讯时，标题与正文一致 → 哈希一致，可跨源去重。
pub fn content_hash(title: &str, content: &str) -> String {
    let t = normalize_text(title);
    let c = normalize_text(strip_title_prefix(content, title));
    crate::crypto::fnv1a64_hex(format!("{t}\n{c}").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_normalization() {
        assert_eq!(normalize_code("sh600000").unwrap(), "600000.SH");
        assert_eq!(normalize_code("SZ000001").unwrap(), "000001.SZ");
        assert_eq!(normalize_code("600000.SH").unwrap(), "600000.SH");
        assert_eq!(normalize_code("000300.ss").unwrap(), "000300.SH");
        assert_eq!(normalize_code(" 300750 ").unwrap(), "300750.SZ");
        assert_eq!(normalize_code("430047").unwrap(), "430047.BJ");
        assert_eq!(normalize_code("600000.SH").unwrap(), "600000.SH");
        assert!(normalize_code("").is_err());
        assert!(normalize_code("60000").is_err());
        assert!(normalize_code("600000.XX").is_err());
        assert!(normalize_code("abcdef").is_err());
        assert_eq!(prefixed_symbol("600000.SH").unwrap(), "sh600000");
        assert_eq!(prefixed_symbol("000300.SH").unwrap(), "sh000300");
        assert_eq!(eastmoney_secid("600000.SH").unwrap(), "1.600000");
        assert_eq!(eastmoney_secid("399006.SZ").unwrap(), "0.399006");
        assert_eq!(eastmoney_secid("430047.BJ").unwrap(), "0.430047");
    }

    #[test]
    fn title_helpers() {
        assert_eq!(extract_title_from_content("【标题A】正文B").as_deref(), Some("标题A"));
        assert_eq!(extract_title_from_content("没有方括号"), None);
        assert_eq!(strip_title_prefix("【标题A】正文B", "标题A"), "正文B");
        assert_eq!(strip_title_prefix("【别的】正文B", "标题A"), "【别的】正文B");
        assert_eq!(strip_title_prefix("正文B", "标题A"), "正文B");
    }

    #[test]
    fn content_hash_stable_across_sources() {
        // 财联社：title 独立、content 带【标题】前缀；东财：title 独立、summary 带【标题】前缀 → 同哈希
        let a = content_hash("标题A", "【标题A】正文B");
        let b = content_hash("标题A", "正文B");
        assert_eq!(a, b);
        let c = content_hash("标题A", "【标题A】正文B   ");
        assert_eq!(a, c);
        assert_ne!(a, content_hash("标题A", "正文C"));
        assert_eq!(a.len(), 16);
    }
}
