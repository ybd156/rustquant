//! 政策 / 官方资讯：国务院、证监会（时政要闻 + 政策文件）、央行、发改委、财政部、
//! 上交所、深交所、东方财富宏观、财联社电报——并发抓取、解析、分类打标、去重。
//!
//! 接口实测（2026-12-28，curl + Chrome UA；全部为公开页面，无需登录）：
//!
//! 1) 国务院 最新政策 JSON：`GET https://www.gov.cn/zhengce/zuixin/ZUIXINZHENGCE.json`
//!    （Referer `https://www.gov.cn/zhengce/zuixin/`）→ JSON 数组，元素字段
//!    `TITLE` / `SUB_TITLE` / `URL` / `DOCRELPUBTIME`（如 `"2026-12-24"`）。
//! 2) 证监会 时政要闻：`GET https://www.csrc.gov.cn/csrc/c100027/common_list.shtml`
//!    列表项 `<li><a href="...">标题</a><span class="date">2026-12-25</span></li>`
//!    （href 多为 gov.cn 绝对链接）；政策文件：`.../csrc/c100039/common_list.shtml`，
//!    href 为相对路径 `/csrc/c100028/cXXXXXXX/content.shtml`。
//! 3) 央行：`GET https://www.pbc.gov.cn/goutongjiaoliu/113456/113469/index.html`
//!    `<a href="/goutongjiaoliu/113456/113469/<id>/index.html" title="完整标题" ...>截断标题...</a>`
//!    后跟 `<span class="hui12">2026-12-25</span>`。
//! 4) 发改委：`GET https://www.ndrc.gov.cn/xwdt/xwfb/`
//!    `<li><a href="./202612/t20261225_1410824.html" title="标题">标题</a><span>2026/12/25</span></li>`。
//! 5) 财政部：`GET https://www.mof.gov.cn/zhengwuxinxi/caizhengxinwen/`
//!    `<li><a href="./202612/t20261225_4007323.htm" title='标题' ...>标题</a><span>2026-12-25</span></li>`
//!    （href 也可能是 `http://xx.mof.gov.cn/...` 绝对地址；标题含 `&nbsp;`）。
//! 6) 上交所：`GET https://www.sse.com.cn/aboutus/mediacenter/hotandd/`
//!    `<dd><span>2026-12-16</span><a href="/aboutus/mediacenter/hotandd/c/c_20261216_10841002.shtml" title="标题">…</a></dd>`
//!    （日期在锚点之前）。
//! 7) 深交所：`GET https://www.szse.cn/aboutus/trends/news/index.html`
//!    `<li>…<script>var curHref = './t20261223_624519.html'; … var curTitle ='优邦科技在深交所上市'; …</script>
//!    <span class="time">2026-12-23</span></div></li>`（`//var curTitle = '...'` 是注释行，需跳过）。
//! 8) 东方财富 宏观（财经导读列）：`GET https://np-listapi.eastmoney.com/comm/web/getNewsByColumns
//!    ?client=web&biz=web_news_col&column=346&order=1&needInteractData=0&page_index=1&page_size=N&req_trace=1`
//!    （Referer `https://finance.eastmoney.com/`）→
//!    `{"code":"1","data":{"list":[{"code":"202612283965351668","title":"…","summary":"…",
//!    "showTime":"2026-12-28 06:29:03","url":"https://finance.eastmoney.com/news/11362,202612283965351668.html"}]}}`。
//! 9) 财联社电报：复用 `news::fetch_news_from(.., NewsSource::Cls, ..)`，按分类过滤出 政策/宏观 条目。
//!
//! 分类 / 标签 / 关联股票 / 情绪 / 重要度见 [`crate::classify`]；解析函数均为纯函数，
//! 单元测试使用 `tests/data/policy_*` 固定样例（真实响应的裁剪版），不依赖网络。

use std::collections::HashSet;

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use crate::classify::{classify_item, score_importance, Category};
use crate::http::{parallel_map, HttpClient};
use crate::model::{content_hash, strip_title_prefix, NewsItem};
use crate::news::{fetch_news_from, NewsSource};
use crate::time::{now_unix, parse_beijing_datetime};

/// 单次调用最多返回条数（所有来源合并去重后）。
pub const POLICY_MAX_LIMIT: usize = 50;

pub const GOVCN_POLICY_URL: &str = "https://www.gov.cn/zhengce/zuixin/ZUIXINZHENGCE.json";
pub const GOVCN_POLICY_REFERER: &str = "https://www.gov.cn/zhengce/zuixin/";
/// 证监会 · 时政要闻
pub const CSRC_NEWS_URL: &str = "https://www.csrc.gov.cn/csrc/c100027/common_list.shtml";
/// 证监会 · 政策文件
pub const CSRC_POLICY_URL: &str = "https://www.csrc.gov.cn/csrc/c100039/common_list.shtml";
pub const CSRC_REFERER: &str = "https://www.csrc.gov.cn/";
pub const PBC_NEWS_URL: &str = "https://www.pbc.gov.cn/goutongjiaoliu/113456/113469/index.html";
pub const PBC_REFERER: &str = "https://www.pbc.gov.cn/";
pub const NDRC_NEWS_URL: &str = "https://www.ndrc.gov.cn/xwdt/xwfb/";
pub const NDRC_REFERER: &str = "https://www.ndrc.gov.cn/";
pub const MOF_NEWS_URL: &str = "https://www.mof.gov.cn/zhengwuxinxi/caizhengxinwen/";
pub const MOF_REFERER: &str = "https://www.mof.gov.cn/";
pub const SSE_NEWS_URL: &str = "https://www.sse.com.cn/aboutus/mediacenter/hotandd/";
pub const SSE_REFERER: &str = "https://www.sse.com.cn/";
pub const SZSE_NEWS_URL: &str = "https://www.szse.cn/aboutus/trends/news/index.html";
pub const SZSE_REFERER: &str = "https://www.szse.cn/";
pub const EASTMONEY_POLICY_URL: &str = "https://np-listapi.eastmoney.com/comm/web/getNewsByColumns";
/// 东方财富 `getNewsByColumns` 的列 id：346 = 国内经济 / 宏观。
pub const EASTMONEY_POLICY_COLUMN: &str = "346";
pub const EASTMONEY_REFERER: &str = "https://finance.eastmoney.com/";

/// 政策资讯来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicySource {
    /// 中国政府网 · 最新政策（JSON）。
    GovCn,
    /// 证监会 · 时政要闻。
    Csrc,
    /// 证监会 · 政策文件。
    CsrcPolicy,
    /// 中国人民银行。
    Pbc,
    /// 国家发展改革委。
    Ndrc,
    /// 财政部。
    Mof,
    /// 上海证券交易所。
    Sse,
    /// 深圳证券交易所。
    Szse,
    /// 东方财富 · 宏观列。
    Eastmoney,
    /// 财联社电报（筛选政策/宏观类）。
    Cls,
}

impl PolicySource {
    /// 入库用稳定 key。
    pub fn name(self) -> &'static str {
        match self {
            PolicySource::GovCn => "govcn",
            PolicySource::Csrc => "csrc",
            PolicySource::CsrcPolicy => "csrc_policy",
            PolicySource::Pbc => "pbc",
            PolicySource::Ndrc => "ndrc",
            PolicySource::Mof => "mof",
            PolicySource::Sse => "sse",
            PolicySource::Szse => "szse",
            PolicySource::Eastmoney => "eastmoney",
            PolicySource::Cls => "cls",
        }
    }

    /// 中文显示名。
    pub fn label(self) -> &'static str {
        match self {
            PolicySource::GovCn => "中国政府网",
            PolicySource::Csrc => "证监会",
            PolicySource::CsrcPolicy => "证监会政策文件",
            PolicySource::Pbc => "中国人民银行",
            PolicySource::Ndrc => "国家发展改革委",
            PolicySource::Mof => "财政部",
            PolicySource::Sse => "上交所",
            PolicySource::Szse => "深交所",
            PolicySource::Eastmoney => "东方财富宏观",
            PolicySource::Cls => "财联社电报",
        }
    }
}

/// 全部政策来源（抓取顺序）。
pub const POLICY_SOURCES: &[PolicySource] = &[
    PolicySource::GovCn,
    PolicySource::Csrc,
    PolicySource::CsrcPolicy,
    PolicySource::Pbc,
    PolicySource::Ndrc,
    PolicySource::Mof,
    PolicySource::Sse,
    PolicySource::Szse,
    PolicySource::Eastmoney,
    PolicySource::Cls,
];

/// 一条政策 / 官方资讯（含规则分类结果）。
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyItem {
    /// 来源内 id（URL 推断，如 `content_7089648` / `t20261225_1410824` / `c7658236`）。
    pub id: String,
    /// 发布时间（Unix 秒，北京时间；只有日期时取当日 00:00:00）。
    pub ts: i64,
    /// 来源 key：`govcn` / `csrc` / `csrc_policy` / `pbc` / `ndrc` / `mof` / `sse` / `szse` / `eastmoney` / `cls`。
    pub source: String,
    /// 标题。
    pub title: String,
    /// 正文 / 摘要（列表页多数只有标题时为空）。
    pub content: String,
    /// 原文链接（已解析为绝对地址）。
    pub url: String,
    /// 内容哈希（FNV-1a 64，基于标题+正文，跨源去重用）。
    pub hash: String,
    /// 规则分类。
    pub category: Category,
    /// 主题标签（最多 5 个）。
    pub tags: Vec<String>,
    /// 关联股票（归一化代码）。
    pub stocks: Vec<String>,
    /// 情绪分（-1..1）。
    pub sentiment: f64,
    /// 情绪标签：`利好` / `中性` / `利空`。
    pub sentiment_label: String,
    /// 重要度 0..100。
    pub importance: u8,
    /// 抓取时刻（Unix 秒）。
    pub fetched_at: i64,
}

/// 官方来源：分类为 `其他` 时归入 `政策`（来源本身即官方发布）。
fn is_official_source(source: &str) -> bool {
    matches!(
        source,
        "govcn" | "csrc" | "csrc_policy" | "pbc" | "ndrc" | "mof" | "sse" | "szse"
    )
}

/// 由原始字段构造一条 `PolicyItem`：清洗标题、计算哈希、规则分类；标题或链接为空返回 `None`。
fn build_item(
    source: &str,
    id: String,
    ts: i64,
    title: String,
    content: String,
    url: String,
    fetched_at: i64,
) -> Option<PolicyItem> {
    let title = collapse_ws(&title);
    let url = url.trim().to_string();
    if title.is_empty() || url.is_empty() {
        return None;
    }
    let content = content.trim().to_string();
    let hash = content_hash(&title, &content);
    let id = if id.trim().is_empty() {
        hash.clone()
    } else {
        id.trim().to_string()
    };
    let mut c = classify_item(source, &title, &content);
    if c.category == Category::Other && is_official_source(source) {
        c.category = Category::Policy;
        c.importance = score_importance(source, &title, &content, c.category);
    }
    Some(PolicyItem {
        id,
        ts: if ts > 0 { ts } else { fetched_at },
        source: source.to_string(),
        title,
        content,
        url,
        hash,
        category: c.category,
        tags: c.tags,
        stocks: c.stocks,
        sentiment: c.sentiment,
        sentiment_label: c.sentiment_label,
        importance: c.importance,
        fetched_at,
    })
}

// ---------------------------------------------------------------------------
// 文本 / HTML 工具
// ---------------------------------------------------------------------------

/// 把任意日期字符串解析为 Unix 秒（北京时间）：`YYYY-MM-DD`、`YYYY/MM/DD`、带时分秒、`T` 分隔均可。
pub fn parse_date_any(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(ts) = parse_beijing_datetime(t) {
        return Some(ts);
    }
    // 形如 "2026-12-25 10:30:00" 但尾部带多余文字：截取前 19 字节再试
    let b = t.as_bytes();
    if b.len() >= 19 && t.is_char_boundary(19) {
        if let Some(ts) = parse_beijing_datetime(&t[..19]) {
            return Some(ts);
        }
    }
    None
}

/// 向下对齐到 UTF-8 字符边界（用于安全切片）。
fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// 合并连续空白并 trim。
pub fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        }
    }
    out
}

/// 解码常见 HTML 实体（`&amp; &lt; &gt; &quot; &apos; &nbsp;` 与数字实体 `&#...;` / `&#x...;`）。
pub fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        // 实体最长 12 个字符内必须有 ';'
        let semi = tail
            .char_indices()
            .take(12)
            .find(|&(_, c)| c == ';')
            .map(|(i, _)| i);
        if let Some(semi) = semi {
            let entity = &tail[1..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(c) = decoded {
                out.push(c);
                rest = &tail[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// 去除 HTML 标签并解码实体（返回纯文本，空白折叠）。
pub fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    collapse_ws(&decode_entities(&out))
}

/// 从标签（`<a ...>` 的属性区）中取 `name="value"` 或 `name='value'`；属性名须以空白开头。
pub fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{}=", name.to_ascii_lowercase());
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&needle) {
        let idx = from + rel;
        let before_ok = idx == 0 || lower.as_bytes()[idx - 1].is_ascii_whitespace();
        let vstart = idx + needle.len();
        if before_ok && vstart < tag.len() {
            let q = tag.as_bytes()[vstart];
            if q == b'"' || q == b'\'' {
                if let Some(end_rel) = tag[vstart + 1..].find(q as char) {
                    let val = &tag[vstart + 1..vstart + 1 + end_rel];
                    return Some(decode_entities(val).trim().to_string());
                }
            }
        }
        from = idx + needle.len();
    }
    None
}

/// 解析相对 / 协议相对 / 绝对链接为绝对 URL。
pub fn resolve_url(base: &str, href: &str) -> String {
    let h = href.trim();
    if h.starts_with("http://") || h.starts_with("https://") {
        return h.to_string();
    }
    if let Some(rest) = h.strip_prefix("//") {
        return format!("https://{rest}");
    }
    let base = base.trim_end_matches('/');
    if let Some(rest) = h.strip_prefix('/') {
        let scheme_end = base.find("://").map(|p| p + 3).unwrap_or(0);
        let host_end = base[scheme_end..]
            .find('/')
            .map(|p| scheme_end + p)
            .unwrap_or(base.len());
        return format!("{}/{}", &base[..host_end], rest);
    }
    let rel = h.strip_prefix("./").unwrap_or(h);
    format!("{base}/{rel}")
}

/// 由 URL 推断来源内 id：取路径最后一段去扩展名；`index.html` 取上一级目录名。
pub fn id_from_url(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
    let last = path.rsplit('/').next().unwrap_or("");
    let stem = if matches!(
        last,
        "index.html"
            | "index.shtml"
            | "index.htm"
            | "content.shtml"
            | "content.html"
            | "content.htm"
    ) {
        path.rsplit('/').nth(1).unwrap_or(last)
    } else {
        last
    };
    let stem2 = match stem.rfind('.') {
        Some(p) if p > 0 => &stem[..p],
        _ => stem,
    };
    if stem2.is_empty() {
        url.to_string()
    } else {
        stem2.to_string()
    }
}

/// 在 `block` 中找第一个 `<span ...>…</span>` 的纯文本。
fn first_span_text(block: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let sp = lower.find("<span")?;
    let gt = lower[sp..].find('>')? + sp;
    let end = lower[gt..].find("</span>")? + gt;
    Some(strip_tags(&block[gt + 1..end]))
}

/// 在 `block` 中找 `<span class="time">…</span>` 的纯文本（跳过脚本字符串里出现的其它 `<span>`）。
fn time_span_text(block: &str) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let marker = lower.find("class=\"time\"")?;
    let sp = lower[..marker].rfind("<span")?;
    let gt = lower[sp..].find('>')? + sp;
    let end = lower[gt..].find("</span>")? + gt;
    Some(strip_tags(&block[gt + 1..end]))
}

/// 在 `block` 中找第一个 `<a ...>…</a>`，返回 `(href, 标题, 锚文本)`；标题优先取 `title` 属性。
fn first_anchor(block: &str) -> Option<(String, String, String)> {
    let lower = block.to_ascii_lowercase();
    let a = lower.find("<a ")?;
    let gt = lower[a..].find('>')? + a;
    let close = lower[gt..].find("</a>")? + gt;
    let tag = &block[a..gt];
    let href = extract_attr(tag, "href").unwrap_or_default();
    let text = strip_tags(&block[gt + 1..close]);
    let title = extract_attr(tag, "title")
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| text.clone());
    Some((href, collapse_ws(&title), text))
}

/// 通用“锚点 + 紧随其后的日期 span”列表解析（证监会 / 央行 / 发改委 / 财政部）。
fn parse_anchor_list(
    html: &str,
    base: &str,
    source: &str,
    fetched_at: i64,
    accept: impl Fn(&str) -> bool,
) -> Vec<PolicyItem> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("<a ") {
        let a_start = from + rel;
        let tag_end = match lower[a_start..].find('>') {
            Some(p) => a_start + p,
            None => break,
        };
        let close = match lower[tag_end..].find("</a>") {
            Some(p) => tag_end + p,
            None => break,
        };
        let tag = &html[a_start..tag_end];
        let inner = &html[tag_end + 1..close];
        let href = extract_attr(tag, "href").unwrap_or_default();
        from = close + 4;
        if href.is_empty() || !accept(&href) {
            continue;
        }
        let title_raw = extract_attr(tag, "title")
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| strip_tags(inner));
        let title = collapse_ws(&title_raw);
        if title.is_empty() {
            continue;
        }
        // 日期：锚点闭合后 400 字节内最近的 <span>…</span>
        let tail_end = floor_boundary(html, from + 400);
        let seg = &html[from..tail_end];
        let seg_low = seg.to_ascii_lowercase();
        let date = seg_low.find("<span").and_then(|sp| {
            let gt = sp + seg_low[sp..].find('>')? + 1;
            let end = gt + seg_low[gt..].find("</span>")?;
            let txt = strip_tags(&seg[gt..end]);
            parse_date_any(&txt)
        });
        let url = resolve_url(base, &href);
        let id = id_from_url(&url);
        if let Some(item) = build_item(
            source,
            id,
            date.unwrap_or(fetched_at),
            title,
            String::new(),
            url,
            fetched_at,
        ) {
            out.push(item);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 各来源解析函数（纯函数）
// ---------------------------------------------------------------------------

/// 解析国务院最新政策 JSON（`TITLE` / `SUB_TITLE` / `URL` / `DOCRELPUBTIME`）。
pub fn parse_govcn_policy(text: &str, fetched_at: i64) -> Result<Vec<PolicyItem>> {
    let v: Value = serde_json::from_str(text).context("国务院政策 JSON 解析失败")?;
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow!("国务院政策 JSON 不是数组"))?;
    let mut out = Vec::new();
    for it in arr {
        let title = it.get("TITLE").and_then(|x| x.as_str()).unwrap_or("");
        let sub = it.get("SUB_TITLE").and_then(|x| x.as_str()).unwrap_or("");
        let url = it.get("URL").and_then(|x| x.as_str()).unwrap_or("");
        let ts = it
            .get("DOCRELPUBTIME")
            .and_then(|x| x.as_str())
            .and_then(parse_date_any);
        let content = if sub.trim().is_empty() { String::new() } else { sub.trim().to_string() };
        if let Some(item) = build_item(
            "govcn",
            id_from_url(url),
            ts.unwrap_or(fetched_at),
            title.to_string(),
            content,
            url.to_string(),
            fetched_at,
        ) {
            out.push(item);
        }
    }
    Ok(out)
}

/// 解析证监会 · 时政要闻列表（`c100027`）。
pub fn parse_csrc_list(html: &str, fetched_at: i64) -> Vec<PolicyItem> {
    // 该页是「时政要闻」，列表项都是 gov.cn 要闻；页脚「联系我们 / 法律声明」（/csrc/c100025、c100227）不是新闻
    parse_anchor_list(html, "https://www.csrc.gov.cn", "csrc", fetched_at, |h| {
        (h.starts_with("https://www.gov.cn/") || h.starts_with("http://www.gov.cn/"))
            && (h.contains("/content_") || h.contains("/yaowen/"))
    })
}

/// 解析证监会 · 政策文件列表（`c100039`）。
pub fn parse_csrc_policy_list(html: &str, fetched_at: i64) -> Vec<PolicyItem> {
    // 只保留政策文件列（c100028 目录）；页脚 /csrc/c100025、/csrc/c100227 的链接剔除
    parse_anchor_list(html, "https://www.csrc.gov.cn", "csrc_policy", fetched_at, |h| {
        h.contains("/c100028/") && h.contains("content")
    })
}

/// 解析央行 · 沟通交流列表。
pub fn parse_pbc_list(html: &str, fetched_at: i64) -> Vec<PolicyItem> {
    // 列表项路径为 /113469/<数字ID>/index.html；导航链接 /113469/index.html 不带数字 ID，需剔除
    parse_anchor_list(html, "https://www.pbc.gov.cn", "pbc", fetched_at, |h| {
        h.contains("/113469/") && h.ends_with("index.html") && has_numeric_dir_id(h)
    })
}

/// 链接末段（去掉 `index.html` 后的目录名）是否为纯数字 ID（央行文章 ID 为 19 位时间戳）。
fn has_numeric_dir_id(href: &str) -> bool {
    let trimmed = href.trim_end_matches("index.html").trim_end_matches('/');
    trimmed
        .rsplit('/')
        .next()
        .map(|seg| seg.len() >= 12 && seg.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or(false)
}

/// 解析发改委 · 新闻发布列表。
pub fn parse_ndrc_list(html: &str, fetched_at: i64) -> Vec<PolicyItem> {
    parse_anchor_list(
        html,
        "https://www.ndrc.gov.cn/xwdt/xwfb/",
        "ndrc",
        fetched_at,
        |h| h.contains("t20") && h.ends_with(".html"),
    )
}

/// 解析财政部 · 财政新闻列表。
pub fn parse_mof_list(html: &str, fetched_at: i64) -> Vec<PolicyItem> {
    parse_anchor_list(
        html,
        "https://www.mof.gov.cn/zhengwuxinxi/caizhengxinwen/",
        "mof",
        fetched_at,
        |h| h.contains("t20") && (h.ends_with(".htm") || h.ends_with(".html")),
    )
}

/// 解析上交所 · 新闻发布列表（`<dd>` 块内日期在锚点之前）。
pub fn parse_sse_list(html: &str, fetched_at: i64) -> Vec<PolicyItem> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("<dd") {
        let start = from + rel;
        let end = match lower[start..].find("</dd>") {
            Some(p) => start + p,
            None => break,
        };
        let block = &html[start..end];
        from = end + 5;
        let date = first_span_text(block).and_then(|t| parse_date_any(&t));
        let Some((href, title, _)) = first_anchor(block) else {
            continue;
        };
        if href.is_empty() || !(href.contains("/c/c_") || href.ends_with(".shtml") || href.ends_with(".html")) {
            continue;
        }
        if title.is_empty() {
            continue;
        }
        let url = resolve_url("https://www.sse.com.cn", &href);
        let id = id_from_url(&url);
        if let Some(item) = build_item(
            "sse",
            id,
            date.unwrap_or(fetched_at),
            title,
            String::new(),
            url,
            fetched_at,
        ) {
            out.push(item);
        }
    }
    out
}

/// 取脚本行里的字符串变量，例如 `var curHref = './t20261223_624519.html';`。
fn js_var_string(block: &str, prefix_lower: &str) -> Option<String> {
    for line in block.lines() {
        let t = line.trim();
        if t.starts_with("//") {
            continue;
        }
        if t.to_ascii_lowercase().starts_with(prefix_lower) {
            let Some(eq) = t.find('=') else { continue };
            let v = t[eq + 1..].trim();
            let Some(q) = v.chars().next() else { continue };
            if q == '\'' || q == '"' {
                let inner = &v[1..];
                let end = inner.find(q)?;
                return Some(inner[..end].to_string());
            }
            return Some(v.trim_end_matches(';').trim().to_string());
        }
    }
    None
}

/// 解析深交所 · 新闻列表（标题/链接在 `<script>` 的 `curHref`/`curTitle` 变量里，日期在 `<span class="time">`）。
pub fn parse_szse_list(html: &str, fetched_at: i64) -> Vec<PolicyItem> {
    let mut out = Vec::new();
    for chunk in html.split("<li>").skip(1) {
        let block = chunk.split("</li>").next().unwrap_or(chunk);
        let href = js_var_string(block, "var curhref").unwrap_or_default();
        let title = js_var_string(block, "var curtitle").unwrap_or_default();
        let date = time_span_text(block).and_then(|t| parse_date_any(&t));
        if href.is_empty() || title.trim().is_empty() {
            continue;
        }
        let url = resolve_url("https://www.szse.cn/aboutus/trends/news/", &href);
        let id = id_from_url(&url);
        if let Some(item) = build_item(
            "szse",
            id,
            date.unwrap_or(fetched_at),
            title,
            String::new(),
            url,
            fetched_at,
        ) {
            out.push(item);
        }
    }
    out
}

/// 解析东方财富 · 宏观列 JSON（`data.list[].{code,title,summary,showTime,url}`）。
pub fn parse_eastmoney_policy(text: &str, fetched_at: i64) -> Result<Vec<PolicyItem>> {
    let v: Value = serde_json::from_str(text).context("东方财富宏观 JSON 解析失败")?;
    let code = v.get("code").and_then(|x| x.as_str()).unwrap_or("");
    let list = v.pointer("/data/list").and_then(|x| x.as_array());
    let Some(list) = list else {
        if code != "1" {
            let msg = v.get("message").and_then(|x| x.as_str()).unwrap_or("");
            return Err(anyhow!("东方财富宏观返回异常 code={code} message={msg}"));
        }
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for it in list {
        let title = it.get("title").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let summary = it.get("summary").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let url = it.get("url").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let id = it.get("code").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let ts = it.get("showTime").and_then(|x| x.as_str()).and_then(parse_date_any);
        let content = if summary.is_empty() {
            String::new()
        } else {
            strip_title_prefix(&summary, &title).trim().to_string()
        };
        if let Some(item) = build_item(
            "eastmoney",
            id,
            ts.unwrap_or(fetched_at),
            title,
            content,
            url,
            fetched_at,
        ) {
            out.push(item);
        }
    }
    Ok(out)
}

/// 财联社电报条目 → `PolicyItem`（保留原 id/ts/hash 语义，重新做规则分类）。
fn news_to_policy_item(n: NewsItem, fetched_at: i64) -> Option<PolicyItem> {
    build_item("cls", n.id, n.ts, n.title, n.content, n.url, fetched_at)
}

// ---------------------------------------------------------------------------
// 抓取
// ---------------------------------------------------------------------------

/// 单来源内按时间倒序并截断到 `limit`。
fn finish_source(mut items: Vec<PolicyItem>, limit: usize) -> Vec<PolicyItem> {
    items.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| a.id.cmp(&b.id)));
    items.truncate(limit);
    items
}

/// 抓取政策 / 官方资讯（默认客户端）：十个来源并发，错误隔离，按内容哈希去重并截断。
pub fn fetch_policy(limit: usize) -> Result<Vec<PolicyItem>> {
    let client = HttpClient::default_client();
    fetch_policy_with(&client, limit)
}

pub fn fetch_policy_with(client: &HttpClient, limit: usize) -> Result<Vec<PolicyItem>> {
    let limit = limit.clamp(1, POLICY_MAX_LIMIT);
    // 财联社取数按 limit 放大一些，过滤后仍尽量凑够
    let jobs: Vec<_> = POLICY_SOURCES
        .iter()
        .map(|&src| move |c: &HttpClient| fetch_policy_from(c, src, limit))
        .collect();
    let results = parallel_map(client, jobs);
    let mut merged: Vec<PolicyItem> = Vec::new();
    let mut errors = Vec::new();
    for (src, r) in POLICY_SOURCES.iter().zip(results) {
        match r {
            Ok(mut items) => merged.append(&mut items),
            Err(err) => errors.push(format!("{}: {err:#}", src.name())),
        }
    }
    if merged.is_empty() && !errors.is_empty() {
        return Err(anyhow!("所有政策来源均失败: {}", errors.join("; ")));
    }
    Ok(dedupe_policy(merged, limit))
}

/// 从指定来源抓取政策资讯（按时间倒序，最多 `limit` 条）。
pub fn fetch_policy_from(client: &HttpClient, source: PolicySource, limit: usize) -> Result<Vec<PolicyItem>> {
    let limit = limit.clamp(1, POLICY_MAX_LIMIT);
    let fetched_at = now_unix();
    let items = match source {
        PolicySource::GovCn => {
            let text = client.get_text(GOVCN_POLICY_URL, &[("Referer", GOVCN_POLICY_REFERER)])?;
            parse_govcn_policy(&text, fetched_at).context("解析国务院政策失败")?
        }
        PolicySource::Csrc => {
            let text = client.get_text(CSRC_NEWS_URL, &[("Referer", CSRC_REFERER)])?;
            parse_csrc_list(&text, fetched_at)
        }
        PolicySource::CsrcPolicy => {
            let text = client.get_text(CSRC_POLICY_URL, &[("Referer", CSRC_REFERER)])?;
            parse_csrc_policy_list(&text, fetched_at)
        }
        PolicySource::Pbc => {
            let text = client.get_text(PBC_NEWS_URL, &[("Referer", PBC_REFERER)])?;
            parse_pbc_list(&text, fetched_at)
        }
        PolicySource::Ndrc => {
            let text = client.get_text(NDRC_NEWS_URL, &[("Referer", NDRC_REFERER)])?;
            parse_ndrc_list(&text, fetched_at)
        }
        PolicySource::Mof => {
            let text = client.get_text(MOF_NEWS_URL, &[("Referer", MOF_REFERER)])?;
            parse_mof_list(&text, fetched_at)
        }
        PolicySource::Sse => {
            let text = client.get_text(SSE_NEWS_URL, &[("Referer", SSE_REFERER)])?;
            parse_sse_list(&text, fetched_at)
        }
        PolicySource::Szse => {
            let text = client.get_text(SZSE_NEWS_URL, &[("Referer", SZSE_REFERER)])?;
            parse_szse_list(&text, fetched_at)
        }
        PolicySource::Eastmoney => {
            let url = format!(
                "{EASTMONEY_POLICY_URL}?client=web&biz=web_news_col&column={EASTMONEY_POLICY_COLUMN}&order=1&needInteractData=0&page_index=1&page_size={limit}&req_trace=1"
            );
            let text = client.get_text(&url, &[("Referer", EASTMONEY_REFERER)])?;
            parse_eastmoney_policy(&text, fetched_at).context("解析东方财富宏观失败")?
        }
        PolicySource::Cls => {
            let news = fetch_news_from(client, NewsSource::Cls, limit)?;
            news.into_iter()
                .filter_map(|n| news_to_policy_item(n, fetched_at))
                .filter(|it| matches!(it.category, Category::Policy | Category::Macro))
                .collect()
        }
    };
    Ok(finish_source(items, limit))
}

/// 去重并截断：按 `ts` 倒序（同时间按 id 升序）；按内容哈希去重（跨源同文只留一条）。
pub fn dedupe_policy(mut items: Vec<PolicyItem>, limit: usize) -> Vec<PolicyItem> {
    items.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| a.id.cmp(&b.id)));
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for it in items {
        if !seen.insert(it.hash.clone()) {
            continue;
        }
        out.push(it);
        if limit > 0 && out.len() >= limit {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOVCN_FIXTURE: &str = include_str!("../tests/data/policy_govcn.json");
    const CSRC_FIXTURE: &str = include_str!("../tests/data/policy_csrc.html");
    const CSRC_POLICY_FIXTURE: &str = include_str!("../tests/data/policy_csrc_policy.html");
    const PBC_FIXTURE: &str = include_str!("../tests/data/policy_pbc.html");
    const NDRC_FIXTURE: &str = include_str!("../tests/data/policy_ndrc.html");
    const MOF_FIXTURE: &str = include_str!("../tests/data/policy_mof.html");
    const SSE_FIXTURE: &str = include_str!("../tests/data/policy_sse.html");
    const SZSE_FIXTURE: &str = include_str!("../tests/data/policy_szse.html");
    const EM_FIXTURE: &str = include_str!("../tests/data/policy_em.json");

    fn d(s: &str) -> i64 {
        parse_beijing_datetime(s).unwrap()
    }

    #[test]
    fn parse_date_any_formats() {
        assert_eq!(parse_date_any("2026-12-24"), Some(d("2026-12-24")));
        assert_eq!(parse_date_any("2026/12/25"), Some(d("2026-12-25")));
        assert_eq!(parse_date_any(" 2026-12-25 "), Some(d("2026-12-25")));
        assert_eq!(parse_date_any("2026-12-28 06:29:03"), Some(d("2026-12-28 06:29:03")));
        assert_eq!(parse_date_any(" \n 2026-12-16 \n "), Some(d("2026-12-16")));
        assert_eq!(parse_date_any(""), None);
        assert_eq!(parse_date_any("昨天"), None);
    }

    #[test]
    fn resolve_url_and_id_helpers() {
        assert_eq!(
            resolve_url("https://www.csrc.gov.cn", "/csrc/c100028/c7658236/content.shtml"),
            "https://www.csrc.gov.cn/csrc/c100028/c7658236/content.shtml"
        );
        assert_eq!(
            resolve_url("https://www.ndrc.gov.cn/xwdt/xwfb/", "./202612/t20261225_1410824.html"),
            "https://www.ndrc.gov.cn/xwdt/xwfb/202612/t20261225_1410824.html"
        );
        assert_eq!(
            resolve_url("https://www.sse.com.cn", "/aboutus/mediacenter/hotandd/c/c_20261216_10841002.shtml"),
            "https://www.sse.com.cn/aboutus/mediacenter/hotandd/c/c_20261216_10841002.shtml"
        );
        assert_eq!(
            resolve_url("https://www.mof.gov.cn/zhengwuxinxi/caizhengxinwen/", "http://xm.mof.gov.cn/caizhengjiancha/202612/t20261218_4006931.htm"),
            "http://xm.mof.gov.cn/caizhengjiancha/202612/t20261218_4006931.htm"
        );
        assert_eq!(
            resolve_url("https://www.cs.com.cn", "//cdn.example.com/a.html"),
            "https://cdn.example.com/a.html"
        );

        assert_eq!(id_from_url("https://www.gov.cn/zhengce/202612/content_7089648.htm"), "content_7089648");
        assert_eq!(
            id_from_url("https://www.csrc.gov.cn/csrc/c100028/c7658236/content.shtml"),
            "c7658236"
        );
        assert_eq!(
            id_from_url("https://www.pbc.gov.cn/goutongjiaoliu/113456/113469/2026122518032163180/index.html"),
            "2026122518032163180"
        );
        assert_eq!(
            id_from_url("https://www.ndrc.gov.cn/xwdt/xwfb/202612/t20261225_1410824.html"),
            "t20261225_1410824"
        );
        assert_eq!(
            id_from_url("https://www.sse.com.cn/aboutus/mediacenter/hotandd/c/c_20261216_10841002.shtml"),
            "c_20261216_10841002"
        );
    }

    #[test]
    fn html_helpers_decode_and_strip() {
        assert_eq!(decode_entities("A&amp;B &lt;x&gt; &quot;q&quot; &#39;s&#39; &nbsp; &#x4e2d;"), "A&B <x> \"q\" 's'   中");
        assert_eq!(strip_tags("<a href=\"x\">  标题 <b>加粗</b>\n 文本 </a>"), "标题 加粗 文本");
        assert_eq!(
            extract_attr(r#"<a href="./t.htm" title='财政部：健全机制&nbsp;提升质效' istitle="true">"#, "title").as_deref(),
            Some("财政部：健全机制 提升质效")
        );
        assert_eq!(extract_attr(r#"<a href="/a.html" title="x">"#, "href").as_deref(), Some("/a.html"));
        assert_eq!(extract_attr(r#"<a onclick="location.href='x'" title="t">"#, "href"), None);
    }

    #[test]
    fn govcn_json_parses_three_items() {
        let items = parse_govcn_policy(GOVCN_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "govcn");
        assert_eq!(first.id, "content_7089648");
        assert_eq!(
            first.title,
            "中共中央办公厅 国务院办公厅印发《关于做好2027年元旦春节期间有关工作的通知》"
        );
        assert_eq!(first.url, "https://www.gov.cn/zhengce/202612/content_7089648.htm");
        assert_eq!(first.ts, d("2026-12-24"));
        assert_eq!(first.category, Category::Policy);
        assert!(first.content.is_empty());
        assert_eq!(first.hash.len(), 16);
        assert_eq!(first.fetched_at, 1_700_000_000);

        assert_eq!(items[1].id, "content_7089568");
        assert_eq!(items[1].ts, d("2026-12-23"));
        assert!(items[1].title.starts_with("国务院关于河北等9省区市"));
        assert_eq!(items[2].id, "content_7089018");
        assert_eq!(items[2].ts, d("2026-12-15"));
        assert_eq!(items[2].title, "国务院关于《国家重要江河（太湖）流域防洪规划》的批复");

        assert!(parse_govcn_policy("oops", 1).is_err());
        assert!(parse_govcn_policy("{}", 1).is_err());
    }

    #[test]
    fn csrc_list_parses_three_items() {
        let items = parse_csrc_list(CSRC_FIXTURE, 1_700_000_000);
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "csrc");
        assert_eq!(first.id, "content_7089547");
        assert_eq!(first.title, "习近平对全国老干部工作作出重要指示");
        assert_eq!(first.url, "https://www.gov.cn/yaowen/liebiao/202612/content_7089547.htm");
        assert_eq!(first.ts, d("2026-12-23"));
        // 官方来源且规则分为「其他」→ 归入 政策
        assert_eq!(first.category, Category::Policy);

        assert_eq!(items[1].title, "聚焦群众急难愁盼 扎实办好民生实事——学习领会中央经济工作会议精神述评之五");
        assert_eq!(items[1].ts, d("2026-12-25"));
        assert_eq!(items[2].ts, d("2026-12-24"));
        assert!(items[2].title.starts_with("努力塑造对外开放新格局"));
    }

    #[test]
    fn csrc_policy_list_resolves_relative_urls() {
        let items = parse_csrc_policy_list(CSRC_POLICY_FIXTURE, 1_700_000_000);
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "csrc_policy");
        assert_eq!(first.id, "c7658236");
        assert_eq!(first.title, "中国证监会发布《期货公司监督管理办法》及配套实施公告");
        assert_eq!(
            first.url,
            "https://www.csrc.gov.cn/csrc/c100028/c7658236/content.shtml"
        );
        assert_eq!(first.ts, d("2026-09-11"));
        assert_eq!(first.category, Category::Policy);
        assert!(first.tags.contains(&"资本市场监管".to_string()));

        let second = &items[1];
        assert_eq!(second.title, "中国证监会发布《关于资本市场支持构建房地产发展新模式的意见》");
        assert_eq!(second.ts, d("2026-08-28"));
        assert!(second.tags.contains(&"资本市场监管".to_string()));
        assert!(second.tags.contains(&"房地产".to_string()));

        let third = &items[2];
        assert_eq!(third.id, "c7634326");
        assert_eq!(third.ts, d("2026-05-22"));
        assert!(third.title.contains("综合整治非法跨境证券期货基金经营活动实施方案"));
    }

    #[test]
    fn nav_and_footer_links_are_filtered() {
        // 实测页面里混有页脚「联系我们 / 法律声明」（c100025 / c100227）与政府网要闻
        let csrc_html = r##"
            <li><a href="/csrc/c100025/c1003151/content.shtml" title="联系我们">联系我们</a></li>
            <li><a href="/csrc/c100227/c1362477/content.shtml" title="法律声明">法律声明</a></li>
            <li><a href="/csrc/c100028/c7658236/content.shtml" title="证监会发布某办法">证监会发布某办法</a></li>
            <li><a href="https://www.gov.cn/yaowen/liebiao/202612/content_7089547.htm" title="时政要闻一条">时政要闻一条</a></li>
            <li><a href="http://www.gov.cn/" title="中国政府网">中国政府网</a></li>
        "##;
        let news = parse_csrc_list(csrc_html, 1);
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].title, "时政要闻一条");
        let pol = parse_csrc_policy_list(csrc_html, 1);
        assert_eq!(pol.len(), 1);
        assert_eq!(pol[0].title, "证监会发布某办法");
        assert_eq!(pol[0].id, "c7658236");

        // 央行导航链接 /113469/index.html 没有数字文章 ID，需剔除
        let pbc_html = r##"
            <td><a href="/goutongjiaoliu/113456/113469/index.html" title="新闻发布">新闻发布</a></td>
            <td><a href="/goutongjiaoliu/113456/113469/index.html" title="新闻">新闻</a></td>
            <td><a href="/goutongjiaoliu/113456/113469/2026122516115374145/index.html" title="央行开展某操作">央行开展某操作</a></td>
        "##;
        let pbc = parse_pbc_list(pbc_html, 1);
        assert_eq!(pbc.len(), 1);
        assert_eq!(pbc[0].id, "2026122516115374145");
    }

    #[test]
    fn pbc_list_uses_title_attr_for_full_title() {
        let items = parse_pbc_list(PBC_FIXTURE, 1_700_000_000);
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "pbc");
        assert_eq!(first.id, "2026122518032163180");
        assert_eq!(first.title, "中国人民银行货币政策委员会召开2026年第四季度例会");
        assert_eq!(
            first.url,
            "https://www.pbc.gov.cn/goutongjiaoliu/113456/113469/2026122518032163180/index.html"
        );
        assert_eq!(first.ts, d("2026-12-25"));
        assert_eq!(first.category, Category::Policy);
        assert!(first.tags.contains(&"货币政策".to_string()));

        // 列表里的锚文本被截断成「…」，标题应取 title 属性的完整标题
        assert_eq!(
            items[1].title,
            "中国人民银行有关部门负责人就《储值账户运营Ⅱ类（预付卡发行与受理）业务管理办法》答记者问"
        );
        assert_eq!(items[1].ts, d("2026-12-25"));
        assert_eq!(items[2].ts, d("2026-12-24"));
    }

    #[test]
    fn ndrc_anchor_list_parses_three_items() {
        let items = parse_ndrc_list(NDRC_FIXTURE, 1_700_000_000);
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "ndrc");
        assert_eq!(first.id, "t20261225_1410824");
        assert_eq!(first.title, "国家发展改革委召开基础设施REITs工作协调推进会");
        assert_eq!(
            first.url,
            "https://www.ndrc.gov.cn/xwdt/xwfb/202612/t20261225_1410824.html"
        );
        assert_eq!(first.ts, d("2026-12-25"));
        assert_eq!(first.category, Category::Policy);
        assert!(first.tags.contains(&"基建".to_string()));

        assert_eq!(items[1].title, "2026年12月24日国内成品油价格调整");
        assert_eq!(items[1].ts, d("2026-12-24"));
        assert_eq!(items[1].category, Category::Industry);
        assert!(items[1].tags.contains(&"能源".to_string()));
        assert_eq!(items[2].ts, d("2026-12-24"));
    }

    #[test]
    fn mof_anchor_list_single_quotes_and_nbsp() {
        let items = parse_mof_list(MOF_FIXTURE, 1_700_000_000);
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "mof");
        assert_eq!(first.id, "t20261225_4007323");
        assert_eq!(first.title, "全国财政工作会议在北京召开");
        assert_eq!(
            first.url,
            "https://www.mof.gov.cn/zhengwuxinxi/caizhengxinwen/202612/t20261225_4007323.htm"
        );
        assert_eq!(first.ts, d("2026-12-25"));
        assert_eq!(first.category, Category::Macro);
        assert!(first.tags.contains(&"财政政策".to_string()));

        // 绝对地址原样保留
        assert_eq!(
            items[1].url,
            "http://xm.mof.gov.cn/caizhengjiancha/202612/t20261218_4006931.htm"
        );
        assert_eq!(items[1].title, "财政部厦门监管局：健全跨属地协同机制 提升部门预算监管质效");

        // &nbsp; 解码为空格并折叠
        assert_eq!(
            items[2].title,
            "财政部江苏监管局：锚定精准高效 多维协同发力 全面提升重点绩效评价工作质效"
        );
        assert_eq!(items[2].ts, d("2026-12-25"));
    }

    #[test]
    fn sse_list_date_before_anchor() {
        let items = parse_sse_list(SSE_FIXTURE, 1_700_000_000);
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "sse");
        assert_eq!(first.id, "c_20261216_10841002");
        assert_eq!(first.title, "上交所党委传达学习贯彻中央经济工作会议精神");
        assert_eq!(
            first.url,
            "https://www.sse.com.cn/aboutus/mediacenter/hotandd/c/c_20261216_10841002.shtml"
        );
        assert_eq!(first.ts, d("2026-12-16"));
        assert_eq!(first.category, Category::Policy);

        assert_eq!(items[1].title, "中央财办有关负责同志详解2026年中央经济工作会议精神");
        assert_eq!(items[1].ts, d("2026-12-14"));
        assert_eq!(items[2].title, "上交所召开市场专家座谈会");
        assert_eq!(items[2].ts, d("2026-12-09"));
    }

    #[test]
    fn szse_list_reads_script_vars() {
        let items = parse_szse_list(SZSE_FIXTURE, 1_700_000_000);
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "szse");
        assert_eq!(first.id, "t20261223_624519");
        assert_eq!(first.title, "优邦科技在深交所上市");
        assert_eq!(
            first.url,
            "https://www.szse.cn/aboutus/trends/news/t20261223_624519.html"
        );
        assert_eq!(first.ts, d("2026-12-23"));
        assert_eq!(first.category, Category::Company);

        let second = &items[1];
        assert_eq!(second.title, "深交所“上市公司全球行”活动走进人工智能产业链公司");
        assert_eq!(second.id, "t20261221_624485");
        assert_eq!(second.ts, d("2026-12-21"));
        assert_eq!(second.category, Category::Industry);
        assert!(second.tags.contains(&"人工智能".to_string()));

        let third = &items[2];
        assert_eq!(third.title, "深交所党委传达学习贯彻中央经济工作会议精神");
        assert_eq!(third.ts, d("2026-12-16"));
    }

    #[test]
    fn eastmoney_policy_json_parses_three_items() {
        let items = parse_eastmoney_policy(EM_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(items.len(), 3);
        let first = &items[0];
        assert_eq!(first.source, "eastmoney");
        assert_eq!(first.id, "202612283965351668");
        assert_eq!(first.title, "早读｜多架美国空军加油机向佛罗里达州集结");
        assert_eq!(
            first.url,
            "https://finance.eastmoney.com/news/11362,202612283965351668.html"
        );
        assert_eq!(first.ts, d("2026-12-28 06:29:03"));
        assert_eq!(first.category, Category::Macro);
        assert!(first.content.contains("国家统计局"));

        let second = &items[1];
        assert_eq!(second.id, "202612283965311818");
        assert_eq!(second.ts, d("2026-12-28 00:16:58"));
        assert_eq!(
            second.title,
            "地方化债、跨境波动、数据安全 2027年这些重点领域风险防控将迎来新考题"
        );
        assert_eq!(second.category, Category::Macro);
        // summary 的【标题】前缀与 title 相同 → 已剥离
        assert!(!second.content.starts_with('【'));
        assert!(second.content.starts_with("全球流动性环境调整"));
        assert!(second.tags.contains(&"财政政策".to_string()));
        assert!(second.tags.contains(&"数据要素".to_string()));

        let third = &items[2];
        assert_eq!(third.id, "202612283965347527");
        assert_eq!(third.ts, d("2026-12-28 06:02:30"));
        assert_eq!(third.title, "事关医保、税费、汽车 这些新规1月1日起实施");
        // 标题「实施」+ 正文「施行/法律/出台」→ 政策分高于行业分
        assert_eq!(third.category, Category::Policy);
        assert!(third.tags.contains(&"医药".to_string()));
        assert!(third.tags.contains(&"汽车".to_string()));

        // 非 JSON / 错误码
        assert!(parse_eastmoney_policy("oops", 1).is_err());
        assert!(parse_eastmoney_policy(r#"{"code":"0","message":"err"}"#, 1).is_err());
        assert!(parse_eastmoney_policy(r#"{"code":"1","data":{"list":[]}}"#, 1).unwrap().is_empty());
    }

    #[test]
    fn dedupe_policy_by_hash_and_limit() {
        let a = build_item("govcn", "id-a".into(), 100, "同一标题".into(), String::new(), "https://a/1.htm".into(), 1).unwrap();
        let b = build_item("csrc", "id-b".into(), 300, "同一标题".into(), String::new(), "https://b/2.htm".into(), 1).unwrap();
        let c = build_item("pbc", "id-c".into(), 200, "另一个标题".into(), String::new(), "https://c/3.htm".into(), 1).unwrap();
        // b 与 a 同标题同内容 → 同 hash；去重后保留时间更晚的 b
        assert_eq!(a.hash, b.hash);
        let out = dedupe_policy(vec![a.clone(), b.clone(), c.clone()], 10);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, "id-b");
        assert_eq!(out[1].id, "id-c");

        let out1 = dedupe_policy(vec![a.clone(), b.clone(), c.clone()], 1);
        assert_eq!(out1.len(), 1);
        assert_eq!(out1[0].id, "id-b");

        // finish_source：单来源内按时间倒序并截断
        let fs = finish_source(vec![a.clone(), b.clone(), c.clone()], 2);
        assert_eq!(fs.len(), 2);
        assert_eq!(fs[0].id, "id-b");
        assert_eq!(fs[1].id, "id-c");
    }

    #[test]
    fn news_to_policy_item_classifies_and_keeps_fields() {
        let n = NewsItem {
            id: "2573820".into(),
            ts: d("2026-12-28 02:40:46"),
            source: "cls".into(),
            title: "央行开展4000亿元MLF操作".into(),
            content: "财联社12月28日电，中国人民银行开展4000亿元中期借贷便利（MLF）操作。".into(),
            url: "https://api3.cls.cn/share/article/2573820".into(),
            hash: "0123456789abcdef".into(),
        };
        let it = news_to_policy_item(n, 1_700_000_000).unwrap();
        assert_eq!(it.source, "cls");
        assert_eq!(it.id, "2573820");
        assert_eq!(it.ts, d("2026-12-28 02:40:46"));
        assert_eq!(it.category, Category::Policy);
        assert!(it.tags.contains(&"货币政策".to_string()));
        // 非政策/宏观类不会进入政策流（由 fetch 的 filter 判断）
        let other = NewsItem {
            id: "1".into(),
            ts: 1,
            source: "cls".into(),
            title: "某地天气晴好".into(),
            content: "今日天气晴。".into(),
            url: "https://api3.cls.cn/share/article/1".into(),
            hash: "0000000000000000".into(),
        };
        // 仍会构造条目（非政策/宏观类由抓取端按分类过滤）
        let other = news_to_policy_item(other, 1).expect("条目应被构造");
        assert_eq!(other.category, Category::Other);
        // 没有链接的条目会被丢弃
        let no_url = NewsItem {
            id: "2".into(),
            ts: 1,
            source: "cls".into(),
            title: "某地天气晴好".into(),
            content: "今日天气晴。".into(),
            url: String::new(),
            hash: "0000000000000001".into(),
        };
        assert!(news_to_policy_item(no_url, 1).is_none());
    }

    #[test]
    fn build_item_defaults_ts_and_id() {
        let a = build_item("eastmoney", String::new(), 0, " 标题  A\n ".into(), String::new(), " https://x/1.html ".into(), 500).unwrap();
        assert_eq!(a.title, "标题 A");
        assert_eq!(a.ts, 500);
        assert_eq!(a.id, a.hash);
        assert_eq!(a.url, "https://x/1.html");

        assert!(build_item("govcn", "x".into(), 1, "   ".into(), String::new(), "https://x".into(), 1).is_none());
        assert!(build_item("govcn", "x".into(), 1, "标题".into(), String::new(), "  ".into(), 1).is_none());
    }
}
