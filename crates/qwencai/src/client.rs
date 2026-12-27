//! 问财 HTTP 客户端：robot 首屏（POST）+ landing 分页（GET footer url）+ token 自动刷新重试。
//!
//! 实测结论（2026-12-28，curl/node 验证，详见 README）：
//! - 首屏：`POST https://www.iwencai.com/unifiedwap/unified-wap/v2/result/get-robot-data`
//!   表单体 `question=<问句>&perpage=100&page=1&source=Ths_iwencai_Xuangu&log_info={"input_type":"click"}
//!   &version=2.0&secondary_intent=stock&add_info={"urp":{"scene":1,"company":1,"business":1},"contentType":"json","searchInfo":true}`；
//!   必须带请求头 `hexin-v`（60 位动态 token）、`Referer`、`User-Agent`、`X-Requested-With: XMLHttpRequest`。
//! - 翻页：不能用上游 pywencai 的 `POST /gateway/urp/v7/landing/getDataList`（返回 -8302 组件不存在），
//!   正确做法是取首屏组件 `config.other_info.footer_info.url`，把 `page` 换成 2..N 后 **GET**
//!   `https://www.iwencai.com<footer url>`（POST 表单会得到 `-305 comp_id参数异常`）。
//! - token 缺失/失效：HTTP 403 `<h1>Nginx forbidden.</h1>` → 刷新 token 重试一次。

use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::model::{WencaiConfig, WencaiTable};
use crate::parse::{self, encode_component, IWENCAI_BASE};
use crate::token;

/// 问财首屏（robot）接口。
pub const ROBOT_DATA_URL: &str =
    "https://www.iwencai.com/unifiedwap/unified-wap/v2/result/get-robot-data";
/// 查询类型（股票）。
pub const DEFAULT_QUERY_TYPE: &str = "stock";
/// 每页行数（实测上限 100）。
pub const PERPAGE: usize = 100;
/// 最多抓取的页数（含首屏）。
pub const MAX_PAGES_CAP: usize = 20;
/// token 缓存时间（秒），与上游 pywencai 一致。
pub const TOKEN_TTL: Duration = Duration::from_secs(300);
/// 默认单次请求超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
/// 默认 UA（与上游 headers.py 一致）。
pub const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36";

#[derive(Default)]
struct TokenState {
    token: Option<String>,
    source: &'static str,
    fetched_at: Option<Instant>,
    last_error: Option<String>,
}

/// 问财客户端（克隆不必要：内部 `Mutex` 缓存 token，可跨线程 `&self` 共享）。
pub struct WencaiClient {
    http: Client,
    cookie: String,
    fallback_token: String,
    retries: usize,
    token: Mutex<TokenState>,
}

impl WencaiClient {
    /// 用配置构造客户端（超时 15s，鉴权失败重试 1 次）。
    pub fn new(cfg: &WencaiConfig) -> Result<Self> {
        Self::with_options(cfg, DEFAULT_TIMEOUT, 1)
    }

    /// 从 `<workspace>/.cache/settings.json` 的 `wencai` 段构造客户端。
    pub fn from_settings() -> Result<Self> {
        let path = crate::settings::default_settings_path();
        let cfg = crate::settings::load_wencai_config(&path);
        Self::new(&cfg)
    }

    /// 指定超时与重试次数构造。
    pub fn with_options(cfg: &WencaiConfig, timeout: Duration, retries: usize) -> Result<Self> {
        let http = Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(5).min(timeout))
            .user_agent(DEFAULT_USER_AGENT)
            .build()
            .context("初始化问财 HTTP 客户端失败")?;
        Ok(Self {
            http,
            cookie: crate::settings::sanitize_cookie(&cfg.cookie),
            fallback_token: cfg.hexin_v.trim().to_string(),
            retries,
            token: Mutex::new(TokenState::default()),
        })
    }

    /// 最近一次 token 生成失败的信息（使用固定 token 回退时给出提示；成功生成后清空）。
    pub fn token_warning(&self) -> Option<String> {
        self.token.lock().ok().and_then(|st| st.last_error.clone())
    }

    /// 问财查询：取首屏 + 翻页合并为一张表。`max_pages` 含首屏（1 = 只取首屏）。
    pub fn search(&self, query: &str, max_pages: usize) -> Result<WencaiTable> {
        let query = query.trim();
        if query.is_empty() {
            bail!("问财查询语句不能为空");
        }
        let max_pages = max_pages.clamp(1, MAX_PAGES_CAP);

        // 1) 首屏 robot
        let (first, token_source) = self.fetch_robot(query)?;
        let mut columns = first.columns.clone();
        let total_hint = if first.total > 0 {
            first.total
        } else {
            first.rows.len()
        };
        let mut rows = first.rows.clone();
        let mut pages_fetched = 1usize;

        // 2) 翻页：GET footer url（page=2..max_pages）
        let mut page = 2usize;
        while rows.len() < total_hint && page <= max_pages {
            let Some(footer) = first.footer_url.as_deref() else {
                break;
            };
            let url = parse::build_landing_url(footer, page, PERPAGE);
            let pg = self.fetch_landing(&url, query)?;
            let got = pg.rows.len();
            if got == 0 {
                break;
            }
            if pg.columns == columns {
                rows.extend(pg.rows);
            } else {
                // 列集合漂移：按列名重排到首屏列顺序，保证每行与 columns 对齐
                rows.extend(remap_rows(&columns, &pg.columns, &pg.rows));
                if columns.is_empty() {
                    columns = pg.columns.clone();
                }
            }
            pages_fetched += 1;
            if got < PERPAGE {
                break;
            }
            page += 1;
        }

        let total = if first.total > 0 {
            first.total
        } else {
            rows.len()
        };
        if total > 0 && rows.len() > total {
            rows.truncate(total);
        }
        let codes = parse::extract_codes(&columns, &rows);

        Ok(WencaiTable {
            query: query.to_string(),
            query_type: DEFAULT_QUERY_TYPE.to_string(),
            data_date: first.data_date.clone(),
            total,
            columns,
            rows,
            codes,
            pages_fetched,
            token_source: token_source.to_string(),
        })
    }

    /// 连通性测试：查「沪深300成分股」首屏（1 次请求）。
    pub fn test_connection(&self) -> Result<WencaiTable> {
        self.search("沪深300成分股", 1)
    }

    fn fetch_robot(&self, query: &str) -> Result<(parse::PageTable, &'static str)> {
        let body = form_body(&[
            ("question", query.to_string()),
            ("perpage", PERPAGE.to_string()),
            ("page", "1".to_string()),
            ("source", "Ths_iwencai_Xuangu".to_string()),
            ("log_info", r#"{"input_type":"click"}"#.to_string()),
            ("version", "2.0".to_string()),
            ("secondary_intent", DEFAULT_QUERY_TYPE.to_string()),
            (
                "add_info",
                r#"{"urp":{"scene":1,"company":1,"business":1},"contentType":"json","searchInfo":true}"#
                    .to_string(),
            ),
        ]);
        let mut force_refresh = false;
        let mut last_err: Option<anyhow::Error> = None;
        for _attempt in 0..=self.retries {
            let (token, src) = self.ensure_token(force_refresh)?;
            force_refresh = false;
            let (status, text) = match self.send(Some(&body), ROBOT_DATA_URL, &token, query) {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            if parse::is_auth_failure(status, &text) {
                last_err = Some(anyhow!(
                    "问财鉴权失败（HTTP {status}，token 来源 {src}）: {}",
                    snippet(&text)
                ));
                force_refresh = true;
                continue;
            }
            if status != 200 {
                last_err = Some(anyhow!(
                    "问财首屏返回 HTTP {status}: {}",
                    snippet(&text)
                ));
                continue;
            }
            let table = parse::parse_robot_response(&text)
                .with_context(|| format!("解析问财首屏响应失败（{} 字节）", text.len()))?;
            return Ok((table, src));
        }
        Err(last_err.unwrap_or_else(|| anyhow!("问财首屏请求失败（未知原因）")))
    }

    fn fetch_landing(&self, url: &str, query: &str) -> Result<parse::PageTable> {
        let mut force_refresh = false;
        let mut last_err: Option<anyhow::Error> = None;
        for _attempt in 0..=self.retries {
            let (token, src) = self.ensure_token(force_refresh)?;
            force_refresh = false;
            let (status, text) = match self.send(None, url, &token, query) {
                Ok(v) => v,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            if parse::is_auth_failure(status, &text) {
                last_err = Some(anyhow!(
                    "问财翻页鉴权失败（HTTP {status}，token 来源 {src}）: {}",
                    snippet(&text)
                ));
                force_refresh = true;
                continue;
            }
            if status != 200 {
                last_err = Some(anyhow!("问财翻页返回 HTTP {status}: {}", snippet(&text)));
                continue;
            }
            let table = parse::parse_landing_response(&text)
                .with_context(|| format!("解析问财翻页响应失败（{} 字节）", text.len()))?;
            return Ok(table);
        }
        Err(last_err.unwrap_or_else(|| anyhow!("问财翻页请求失败（未知原因）")))
    }

    fn ensure_token(&self, force_refresh: bool) -> Result<(String, &'static str)> {
        let mut st = self
            .token
            .lock()
            .map_err(|_| anyhow!("token 缓存锁被污染（上次生成 token 时线程 panic）"))?;
        if !force_refresh {
            if let (Some(tok), Some(t)) = (st.token.as_ref(), st.fetched_at) {
                if t.elapsed() < TOKEN_TTL {
                    return Ok((tok.clone(), st.source));
                }
            }
        }
        match token::generate_hexin_token() {
            Ok(t) => {
                st.token = Some(t.clone());
                st.source = "boa";
                st.fetched_at = Some(Instant::now());
                st.last_error = None;
                Ok((t, "boa"))
            }
            Err(e) => {
                st.last_error = Some(format!("{e:#}"));
                let fb = self.fallback_token.trim();
                if fb.is_empty() {
                    Err(e.context(
                        "内置 JS 引擎生成 hexin-v token 失败，且未在设置中配置固定 token 回退（设置 → 问财）",
                    ))
                } else {
                    st.token = Some(fb.to_string());
                    st.source = "fallback";
                    st.fetched_at = Some(Instant::now());
                    Ok((fb.to_string(), "fallback"))
                }
            }
        }
    }

    fn referer(&self, query: &str) -> String {
        format!(
            "{IWENCAI_BASE}/unifiedwap/result?w={}&querytype={DEFAULT_QUERY_TYPE}",
            encode_component(query)
        )
    }

    /// 发一次请求，返回 `(HTTP 状态码, 响应文本)`。网络/超时错误直接返回 Err（由调用方重试）。
    fn send(
        &self,
        post_form: Option<&str>,
        url: &str,
        token: &str,
        query: &str,
    ) -> Result<(u16, String)> {
        let mut headers = HeaderMap::new();
        put_header(&mut headers, "hexin-v", token);
        put_header(&mut headers, "user-agent", DEFAULT_USER_AGENT);
        put_header(&mut headers, "accept", "application/json, text/plain, */*");
        put_header(&mut headers, "accept-language", "zh-CN,zh;q=0.9,en;q=0.8");
        put_header(&mut headers, "origin", IWENCAI_BASE);
        put_header(&mut headers, "referer", &self.referer(query));
        put_header(&mut headers, "x-requested-with", "XMLHttpRequest");
        if !self.cookie.is_empty() {
            put_header(&mut headers, "cookie", &self.cookie);
        }
        let rb = if let Some(body) = post_form {
            put_header(
                &mut headers,
                "content-type",
                "application/x-www-form-urlencoded; charset=UTF-8",
            );
            self.http.post(url).body(body.to_string())
        } else {
            self.http.get(url)
        };
        let resp = rb
            .headers(headers)
            .send()
            .with_context(|| format!("请求问财失败: {}", short_url(url)))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .with_context(|| format!("读取问财响应失败: {} (HTTP {status})", short_url(url)))?;
        Ok((status, text))
    }
}

fn put_header(map: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        map.insert(HeaderName::from_static(name), v);
    }
}

fn form_body(pairs: &[(&str, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

/// 按列名把 `src` 列的行重排成 `dst` 列顺序。
fn remap_rows(dst: &[String], src: &[String], rows: &[Vec<String>]) -> Vec<Vec<String>> {
    let idx: Vec<Option<usize>> = dst
        .iter()
        .map(|c| src.iter().position(|s| s == c))
        .collect();
    rows.iter()
        .map(|r| {
            idx.iter()
                .map(|i| i.and_then(|i| r.get(i).cloned()).unwrap_or_default())
                .collect()
        })
        .collect()
}

/// 错误信息里截取响应片段（单行、≤200 字符）。
fn snippet(s: &str) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 200 {
        format!("{}…", one.chars().take(200).collect::<String>())
    } else {
        one
    }
}

/// 日志/报错里只保留 URL 的 路径+前 60 字符 query，避免把超长 footer url 全部打出来。
fn short_url(url: &str) -> String {
    if url.chars().count() <= 120 {
        url.to_string()
    } else {
        format!("{}…", url.chars().take(120).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remap_aligns_columns() {
        let dst = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        let src = vec!["C".to_string(), "A".to_string()];
        let rows = vec![vec!["3".to_string(), "1".to_string()]];
        let out = remap_rows(&dst, &src, &rows);
        assert_eq!(out, vec![vec!["1".to_string(), String::new(), "3".to_string()]]);
    }

    #[test]
    fn snippet_is_single_line_and_bounded() {
        let s = snippet("a\nb   c");
        assert_eq!(s, "a b c");
        let long = snippet(&"x".repeat(500));
        assert_eq!(long.chars().count(), 201);
    }

    #[test]
    fn form_body_encodes_question() {
        let b = form_body(&[("question", "沪深300成分股".to_string()), ("page", "1".to_string())]);
        assert!(b.starts_with("question=%E6%B2%AA%E6%B7%B1300%E6%88%90%E5%88%86%E8%82%A1&page=1"), "{b}");
    }

    #[test]
    fn referer_encodes_query() {
        let c = WencaiClient::new(&WencaiConfig::default()).unwrap();
        let r = c.referer("沪深300成分股");
        assert!(r.starts_with("https://www.iwencai.com/unifiedwap/result?w=%E6%B2%AA%E6%B7%B1300"), "{r}");
        assert!(r.ends_with("&querytype=stock"), "{r}");
    }
}
