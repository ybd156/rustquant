//! 实时新闻：财联社电报、东方财富快讯、新浪财经 7x24 三个免费源并发抓取、去重合并。
//!
//! 接口实测（2026-12-28 02:40 北京时间）：
//!
//! 1) 财联社电报（需签名）：`sign = md5(sha1(按 key 升序拼接的 query))`
//!    `GET https://www.cls.cn/v1/roll/get_roll_list?app=CailianpressWeb&category=&last_time=&os=web&refresh_type=1&rn=5&sv=8.4.6&sign=<sign>`
//!    + `Referer: https://www.cls.cn/telegraph`
//!    返回 `{"errno":0,"data":{"roll_data":[{"id":2573820,"title":"...","content":"【标题】正文...","ctime":1798396846,"shareurl":"https://api3.cls.cn/share/article/2573820?..."}]}}`
//!    未签名返回 `{"errno":10012,...}`（签名错误）；`/nodeapi/telegraphList` 已 404。
//!
//! 2) 东方财富快讯（无签名）：
//!    `GET https://np-listapi.eastmoney.com/comm/web/getFastNewsList?client=web&biz=web_724&fastColumn=102&sortEnd=&pageSize=2&req_trace=123456`
//!    返回 `{"code":"1","data":{"fastNewsList":[{"code":"202612283965335265","title":"...","summary":"【标题】正文...","showTime":"2026-12-28 02:33:13"}]}}`
//!    原文链接：`https://finance.eastmoney.com/a/{code}.html`。
//!
//! 3) 新浪财经 7x24（无签名）：
//!    `GET https://zhibo.sina.com.cn/api/zhibo/feed?page=1&page_size=2&zhibo_id=152&tag_id=0&dire=f&dpc=1`
//!    返回 `{"result":{"data":{"feed":{"list":[{"id":5304742,"rich_text":"【标题】正文...","create_time":"2026-12-28 02:37:12","docurl":"https://finance.sina.cn/7x24/..."}]}}}}`

use std::collections::HashSet;

use anyhow::{anyhow, Context, Result};
use serde_json::Value;

use crate::crypto::{md5_hex, sha1_hex};
use crate::http::{parallel_map, HttpClient};
use crate::model::{content_hash, extract_title_from_content, strip_title_prefix, NewsItem};
use crate::time::{now_unix, parse_beijing_datetime};

pub const CLS_URL: &str = "https://www.cls.cn/v1/roll/get_roll_list";
pub const CLS_REFERER: &str = "https://www.cls.cn/telegraph";
pub const EASTMONEY_NEWS_URL: &str = "https://np-listapi.eastmoney.com/comm/web/getFastNewsList";
pub const EASTMONEY_NEWS_REFERER: &str = "https://kuaixun.eastmoney.com/";
pub const SINA_NEWS_URL: &str = "https://zhibo.sina.com.cn/api/zhibo/feed";
pub const SINA_NEWS_REFERER: &str = "https://finance.sina.com.cn/7x24/";
/// 单源单次最多条数。
pub const NEWS_MAX_LIMIT: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewsSource {
    Cls,
    Eastmoney,
    Sina7x24,
}

impl NewsSource {
    pub fn name(self) -> &'static str {
        match self {
            NewsSource::Cls => "cls",
            NewsSource::Eastmoney => "eastmoney",
            NewsSource::Sina7x24 => "sina7x24",
        }
    }
}

pub const NEWS_SOURCES: &[NewsSource] = &[NewsSource::Cls, NewsSource::Eastmoney, NewsSource::Sina7x24];

/// 抓取实时新闻（默认客户端）：三源并发，错误隔离，按内容哈希 + (来源, id) 去重，按时间倒序取前 `limit` 条。
pub fn fetch_news(limit: usize) -> Result<Vec<NewsItem>> {
    let client = HttpClient::default_client();
    fetch_news_with(&client, limit)
}

pub fn fetch_news_with(client: &HttpClient, limit: usize) -> Result<Vec<NewsItem>> {
    let limit = limit.clamp(1, NEWS_MAX_LIMIT);
    let jobs: Vec<_> = NEWS_SOURCES
        .iter()
        .map(|&src| move |c: &HttpClient| fetch_news_from(c, src, limit))
        .collect();
    let results = parallel_map(client, jobs);
    let mut merged: Vec<NewsItem> = Vec::new();
    let mut errors = Vec::new();
    for (src, r) in NEWS_SOURCES.iter().zip(results) {
        match r {
            Ok(mut items) => merged.append(&mut items),
            Err(err) => errors.push(format!("{}: {err:#}", src.name())),
        }
    }
    if merged.is_empty() && !errors.is_empty() {
        return Err(anyhow!("所有新闻源均失败: {}", errors.join("; ")));
    }
    Ok(dedupe_news(merged, limit))
}

/// 从指定源抓取新闻（不截断；调用方自行去重/截断）。
pub fn fetch_news_from(client: &HttpClient, source: NewsSource, limit: usize) -> Result<Vec<NewsItem>> {
    let limit = limit.clamp(1, NEWS_MAX_LIMIT);
    let fetched_at = now_unix();
    let items = match source {
        NewsSource::Cls => {
            let rn = limit.to_string();
            let params: [(&str, &str); 7] = [
                ("app", "CailianpressWeb"),
                ("category", ""),
                ("last_time", ""),
                ("os", "web"),
                ("refresh_type", "1"),
                ("rn", rn.as_str()),
                ("sv", "8.4.6"),
            ];
            let url = format!("{CLS_URL}?{}", signed_query(&params));
            let text = client.get_text(&url, &[("Referer", CLS_REFERER)])?;
            parse_cls(&text, fetched_at).context("解析财联社电报失败")?
        }
        NewsSource::Eastmoney => {
            let url = format!(
                "{EASTMONEY_NEWS_URL}?client=web&biz=web_724&fastColumn=102&sortEnd=&pageSize={limit}&req_trace={}",
                fetched_at.saturating_mul(1000)
            );
            let text = client.get_text(&url, &[("Referer", EASTMONEY_NEWS_REFERER)])?;
            parse_eastmoney_news(&text, fetched_at).context("解析东方财富快讯失败")?
        }
        NewsSource::Sina7x24 => {
            let url = format!("{SINA_NEWS_URL}?page=1&page_size={limit}&zhibo_id=152&tag_id=0&dire=f&dpc=1");
            let text = client.get_text(&url, &[("Referer", SINA_NEWS_REFERER)])?;
            parse_sina_news(&text, fetched_at).context("解析新浪 7x24 失败")?
        }
    };
    Ok(items)
}

/// 财联社签名 query：参数按 key 升序拼接 `k=v&...`，`sign = md5(sha1(query))`。
pub fn signed_query(params: &[(&str, &str)]) -> String {
    let mut sorted: Vec<(&str, &str)> = params.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let qs = sorted
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let sign = md5_hex(sha1_hex(qs.as_bytes()).as_bytes());
    format!("{qs}&sign={sign}")
}

fn json_id(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

/// 解析财联社 `get_roll_list` 响应。
pub fn parse_cls(text: &str, fetched_at: i64) -> Result<Vec<NewsItem>> {
    let root: Value = serde_json::from_str(text)?;
    if let Some(errno) = root.get("errno").and_then(|v| v.as_i64()) {
        if errno != 0 {
            return Err(anyhow!(
                "财联社返回 errno={errno} msg={}",
                root.get("msg").and_then(|v| v.as_str()).unwrap_or("")
            ));
        }
    }
    let arr = root
        .pointer("/data/roll_data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in arr {
        let Some(id) = row.get("id").and_then(json_id) else { continue };
        let raw_content = row.get("content").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let mut title = row.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if title.is_empty() {
            title = extract_title_from_content(&raw_content).unwrap_or_default();
        }
        let content = strip_title_prefix(&raw_content, &title).to_string();
        if title.is_empty() && content.is_empty() {
            continue;
        }
        let ts = row
            .get("ctime")
            .and_then(|v| v.as_i64())
            .filter(|&t| t > 0)
            .unwrap_or(fetched_at);
        let url = row.get("shareurl").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let hash = content_hash(&title, &content);
        out.push(NewsItem {
            id,
            ts,
            source: "cls".to_string(),
            title,
            content,
            url,
            hash,
        });
    }
    Ok(out)
}

/// 解析东方财富 `getFastNewsList` 响应。
pub fn parse_eastmoney_news(text: &str, fetched_at: i64) -> Result<Vec<NewsItem>> {
    let root: Value = serde_json::from_str(text)?;
    let arr = root
        .pointer("/data/fastNewsList")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in arr {
        let Some(id) = row.get("code").and_then(json_id) else { continue };
        let title = row.get("title").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let raw = row.get("summary").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let content = strip_title_prefix(&raw, &title).to_string();
        if title.is_empty() && content.is_empty() {
            continue;
        }
        let ts = row
            .get("showTime")
            .and_then(|v| v.as_str())
            .and_then(parse_beijing_datetime)
            .unwrap_or(fetched_at);
        let url = format!("https://finance.eastmoney.com/a/{id}.html");
        let hash = content_hash(&title, &content);
        out.push(NewsItem {
            id,
            ts,
            source: "eastmoney".to_string(),
            title,
            content,
            url,
            hash,
        });
    }
    Ok(out)
}

/// 解析新浪财经 7x24 `zhibo/feed` 响应。
pub fn parse_sina_news(text: &str, fetched_at: i64) -> Result<Vec<NewsItem>> {
    let root: Value = serde_json::from_str(text)?;
    let arr = root
        .pointer("/result/data/feed/list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for row in arr {
        let Some(id) = row.get("id").and_then(json_id) else { continue };
        let rich = row.get("rich_text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if rich.is_empty() {
            continue;
        }
        let title = extract_title_from_content(&rich).unwrap_or_default();
        let content = strip_title_prefix(&rich, &title).to_string();
        let ts = row
            .get("create_time")
            .and_then(|v| v.as_str())
            .and_then(parse_beijing_datetime)
            .unwrap_or(fetched_at);
        let mut url = row.get("docurl").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if url.is_empty() {
            // 部分条目把 docurl 放在 ext 字段的 JSON 字符串里
            if let Some(ext) = row.get("ext").and_then(|v| v.as_str()) {
                if let Ok(ev) = serde_json::from_str::<Value>(ext) {
                    url = ev.get("docurl").and_then(|v| v.as_str()).unwrap_or("").to_string();
                }
            }
        }
        let hash = content_hash(&title, &content);
        out.push(NewsItem {
            id,
            ts,
            source: "sina7x24".to_string(),
            title,
            content,
            url,
            hash,
        });
    }
    Ok(out)
}

/// 去重并截断：按 `ts` 倒序；先按内容哈希去重（跨源同文只留一条），再按 (source, id) 去重。
pub fn dedupe_news(mut items: Vec<NewsItem>, limit: usize) -> Vec<NewsItem> {
    items.sort_by(|a, b| b.ts.cmp(&a.ts));
    let mut seen_hashes: HashSet<String> = HashSet::new();
    let mut seen_ids: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for it in items {
        if !seen_hashes.insert(it.hash.clone()) {
            continue;
        }
        if !seen_ids.insert((it.source.clone(), it.id.clone())) {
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

    const CLS_FIXTURE: &str = include_str!("../tests/data/cls_news.json");
    const EM_NEWS_FIXTURE: &str = include_str!("../tests/data/eastmoney_news.json");
    const SINA_NEWS_FIXTURE: &str = include_str!("../tests/data/sina_news.json");

    #[test]
    fn cls_sign_matches_reference() {
        // Node 对照：md5(sha1("app=CailianpressWeb&category=&last_time=&os=web&refresh_type=1&rn=5&sv=8.4.6"))
        let params = [
            ("sv", "8.4.6"),
            ("rn", "5"),
            ("refresh_type", "1"),
            ("os", "web"),
            ("last_time", ""),
            ("category", ""),
            ("app", "CailianpressWeb"),
        ];
        let q = signed_query(&params);
        assert_eq!(
            q,
            "app=CailianpressWeb&category=&last_time=&os=web&refresh_type=1&rn=5&sv=8.4.6&sign=ae7dd5ce3d9751f5206165303e17f2ff"
        );
        let q2 = signed_query(&[
            ("app", "CailianpressWeb"),
            ("category", ""),
            ("last_time", ""),
            ("os", "web"),
            ("refresh_type", "1"),
            ("rn", "2"),
            ("sv", "8.4.6"),
        ]);
        assert!(q2.ends_with("&sign=d0cd420b8546556c41e7e80f80340251"));
    }

    #[test]
    fn parse_cls_fixture() {
        let items = parse_cls(CLS_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(items.len(), 2);
        let first = &items[0];
        assert_eq!(first.id, "2573820");
        assert_eq!(first.source, "cls");
        assert_eq!(first.title, "伊拉克北部一处伊朗库尔德反对派营地遭袭");
        assert!(first.content.starts_with("财联社12月28日电"));
        assert!(!first.content.contains("【"));
        assert!(first.url.contains("2573820"));
        assert_eq!(first.ts, 1_798_396_846);
        assert_eq!(first.hash.len(), 16);
        assert_eq!(first.hash, content_hash(&first.title, &first.content));
        assert_eq!(items[1].id, "2573819");
        assert_eq!(items[1].ts, 1_798_395_698);
    }

    #[test]
    fn parse_cls_errors_and_empty() {
        let err = parse_cls(r#"{"errno":10012,"msg":"签名错误"}"#, 1).unwrap_err();
        assert!(err.to_string().contains("10012"));
        assert!(parse_cls(r#"{"errno":0,"data":{"roll_data":[]}}"#, 1).unwrap().is_empty());
        assert!(parse_cls(r#"{"errno":0,"data":{}}"#, 1).unwrap().is_empty());
        assert!(parse_cls("oops", 1).is_err());
    }

    #[test]
    fn parse_eastmoney_news_fixture() {
        let items = parse_eastmoney_news(EM_NEWS_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(items.len(), 2);
        let first = &items[0];
        assert_eq!(first.id, "202612283965335265");
        assert_eq!(first.source, "eastmoney");
        assert_eq!(first.title, "黎军方否认遭以军袭击建筑内有军事设施");
        assert!(first.content.starts_with("当地时间12月27日"));
        assert_eq!(first.url, "https://finance.eastmoney.com/a/202612283965335265.html");
        assert_eq!(first.ts, 1_798_396_393);
        assert_eq!(items[1].id, "202612283965323319");
        assert_eq!(items[1].title, "多部门协同联动促资本市场稳健发展");
        assert_eq!(items[1].ts, 1_798_395_630);
    }

    #[test]
    fn parse_sina_news_fixture() {
        let items = parse_sina_news(SINA_NEWS_FIXTURE, 1_700_000_000).unwrap();
        assert_eq!(items.len(), 2);
        let first = &items[0];
        assert_eq!(first.id, "5304742");
        assert_eq!(first.source, "sina7x24");
        assert_eq!(first.title, "伊拉克北部一处伊朗库尔德反对派营地遭袭");
        assert!(first.content.starts_with("当地时间27日晚"));
        assert_eq!(first.url, "https://finance.sina.cn/7x24/2026-12-28/detail-inkfreut4948200.d.html");
        assert_eq!(first.ts, 1_798_396_632);
        // 无 【】 的条目：title 为空，content 为全文
        let second = &items[1];
        assert_eq!(second.id, "5304741");
        assert!(second.title.is_empty());
        assert!(second.content.starts_with("印度阿克西斯银行"));
        assert_eq!(second.ts, 1_798_395_964);
    }

    #[test]
    fn parse_sina_news_ext_url_fallback() {
        let text = r#"{"result":{"data":{"feed":{"list":[{"id":1,"rich_text":"【标题】正文","create_time":"2026-12-28 02:00:00","ext":"{\"docurl\":\"https://finance.sina.cn/x\"}"}]}}}}"#;
        let items = parse_sina_news(text, 5).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://finance.sina.cn/x");
        assert_eq!(items[0].title, "标题");
        assert_eq!(items[0].content, "正文");
    }

    fn item(id: &str, source: &str, ts: i64, title: &str, content: &str) -> NewsItem {
        NewsItem {
            id: id.to_string(),
            ts,
            source: source.to_string(),
            title: title.to_string(),
            content: content.to_string(),
            url: String::new(),
            hash: content_hash(title, content),
        }
    }

    #[test]
    fn dedupe_orders_by_time_and_removes_duplicates() {
        let items = vec![
            item("1", "cls", 100, "A", "正文A"),
            item("2", "eastmoney", 300, "B", "正文B"),
            // 同内容不同来源 → 哈希相同，只保留时间最新的一条
            item("3", "sina7x24", 200, "A", "【A】正文A"),
            item("4", "cls", 250, "C", "正文C"),
            item("4", "cls", 240, "C", "正文C"), // 同 (source,id) 但内容哈希相同也会被去重
        ];
        let out = dedupe_news(items, 10);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].ts, 300);
        assert_eq!(out[1].ts, 250);
        assert_eq!(out[2].ts, 200);
        assert_eq!(out[2].source, "sina7x24");
        assert_eq!(out[2].title, "A");

        let limited = dedupe_news(
            vec![
                item("1", "cls", 100, "A", "正文A"),
                item("2", "cls", 200, "B", "正文B"),
                item("3", "cls", 300, "C", "正文C"),
            ],
            2,
        );
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].ts, 300);
        assert_eq!(limited[1].ts, 200);
    }

    #[test]
    fn cross_source_same_text_same_hash() {
        let cls = parse_cls(CLS_FIXTURE, 0).unwrap();
        let em = parse_eastmoney_news(EM_NEWS_FIXTURE, 0).unwrap();
        // 财联社与东财都报道了「黎军方否认…」同一事件，但正文措辞不同 → 哈希不同（按文本去重）
        let a = cls.iter().find(|i| i.title == "黎军方否认遭以军袭击建筑内有军事设施").unwrap();
        let b = em.iter().find(|i| i.title == "黎军方否认遭以军袭击建筑内有军事设施").unwrap();
        assert_ne!(a.hash, b.hash);
        // 若两个来源文本完全一致 → 哈希一致
        let same_title = "同一标题";
        let same_body = "同一正文";
        let x = item("1", "cls", 1, same_title, &format!("【{same_title}】{same_body}"));
        let y = item("2", "eastmoney", 2, same_title, same_body);
        assert_eq!(x.hash, y.hash);
        let merged = dedupe_news(vec![x, y], 10);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].ts, 2);
    }
}
