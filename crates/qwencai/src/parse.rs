//! 问财响应解析：robot 首屏（POST get-robot-data）与 landing 分页（GET footer url）。
//!
//! 实测响应结构（2026-12-28，见 `tests/data/*.json` 与 README）：
//!
//! robot 首屏：
//! ```text
//! { "status_code": 0, "status_msg": "ok",
//!   "data": { "answer": [ { "txt": [ { "content": { "components": [
//!     { "show_type": "xuangu_tableV1",
//!       "data": { "columns": [ {"key":"股票代码", ...}, ... ],
//!                 "datas": [ {"code":"000001","股票简称":"平安银行","最新价":"12.06","最新涨跌幅":"0.0",
//!                             "股票市场类型":"沪深300","market_code":"33","股票代码":"000001.SZ"}, ... ],
//!                 "meta": { "time": "20261228 0000", "page": "1", "limit": "100",
//!                           "extra": { "row_count": 330, ... } } },
//!       "config": { "other_info": { "footer_info": { "title": "查看更多", "url": "/gateway/landing/getdata?...&page=1&perpage=100" } } } }
//!   ] } } ] } ] } }
//! ```
//!
//! landing 分页（GET `https://www.iwencai.com` + footer url，把 `page` 换成 2..N）：
//! ```text
//! { "status_code": 0,
//!   "answer": { "components": [ { "data": { "columns": [...], "datas": [...],
//!                                            "meta": { "time": "20261228 0000", "page": "2", "extra": { "row_count": 330 } } } } ] } }
//! ```
//!
//! 注意：上游 pywencai 的 `POST /gateway/urp/v7/landing/getDataList` 已失效（-8302 组件不存在），
//! 实测只有 GET footer url 能翻页；对 landing 发 POST 表单会返回 `-305 comp_id参数异常`。

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

/// 问财站点根（相对 footer url 补全用）。
pub const IWENCAI_BASE: &str = "https://www.iwencai.com";

/// 单页解析结果（robot 首屏或 landing 一页）。
#[derive(Clone, Debug, Default)]
pub struct PageTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total: usize,
    pub data_date: String,
    pub page: usize,
    pub footer_url: Option<String>,
}

/// 把 JSON 值转成展示/落库用字符串（缺失 → 空串；数字按原样；对象/数组 → JSON 文本）。
pub fn value_to_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(other) => other.to_string(),
    }
}

fn status_code_str(v: &Value) -> String {
    match v.get("status_code") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn check_status(v: &Value) -> Result<()> {
    let code = status_code_str(v);
    if code.is_empty() || code == "0" {
        return Ok(());
    }
    let msg = v
        .get("status_msg")
        .and_then(|m| m.as_str())
        .unwrap_or("");
    bail!("问财返回错误 status_code={code} status_msg={msg}");
}

/// 在 `components` 数组里找第一个带 `data.datas` 数组的组件。
fn find_table_component<'a>(components: &'a Value) -> Option<&'a Value> {
    components.as_array()?.iter().find(|c| {
        c.get("data")
            .and_then(|d| d.get("datas"))
            .map(|d| d.is_array())
            .unwrap_or(false)
    })
}

/// 解析 robot 首屏响应。
pub fn parse_robot_response(body: &str) -> Result<PageTable> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| anyhow!("响应不是合法 JSON（{} 字节）: {e}", body.len()))?;
    check_status(&v)?;
    let answers = v
        .get("data")
        .and_then(|d| d.get("answer"))
        .and_then(|a| a.as_array())
        .ok_or_else(|| anyhow!("响应缺少 data.answer 数组"))?;
    let mut comp: Option<&Value> = None;
    for ans in answers {
        let found = ans
            .get("txt")
            .and_then(|t| t.as_array())
            .and_then(|txts| {
                txts.iter().find_map(|t| {
                    t.get("content")
                        .and_then(|c| c.get("components"))
                        .and_then(find_table_component)
                })
            });
        if let Some(c) = found {
            comp = Some(c);
            break;
        }
    }
    let comp = comp.ok_or_else(|| {
        anyhow!("响应缺少 answer.txt[].content.components[].data.datas 表格组件（问题可能未被理解，或返回了非表格答案）")
    })?;
    table_from_component(comp, 1)
}

/// 解析 landing 分页响应。
pub fn parse_landing_response(body: &str) -> Result<PageTable> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| anyhow!("响应不是合法 JSON（{} 字节）: {e}", body.len()))?;
    check_status(&v)?;
    let comps = v
        .get("answer")
        .and_then(|a| a.get("components"))
        .ok_or_else(|| anyhow!("响应缺少 answer.components"))?;
    let comp = find_table_component(comps)
        .ok_or_else(|| anyhow!("响应缺少 answer.components[].data.datas 表格数据"))?;
    table_from_component(comp, 0)
}

fn table_from_component(comp: &Value, default_page: usize) -> Result<PageTable> {
    let data = comp
        .get("data")
        .ok_or_else(|| anyhow!("表格组件缺少 data"))?;

    let col_arr = data
        .get("columns")
        .and_then(|c| c.as_array())
        .ok_or_else(|| anyhow!("表格组件缺少 data.columns"))?;
    let mut columns = Vec::with_capacity(col_arr.len());
    for c in col_arr {
        let key = c
            .get("key")
            .and_then(|k| k.as_str())
            .or_else(|| c.get("index_name").and_then(|k| k.as_str()))
            .unwrap_or("");
        if !key.is_empty() {
            columns.push(key.to_string());
        }
    }
    if columns.is_empty() {
        bail!("data.columns 为空，无法解析表格");
    }

    let data_arr = data
        .get("datas")
        .and_then(|d| d.as_array())
        .ok_or_else(|| anyhow!("表格组件缺少 data.datas"))?;
    let mut rows = Vec::with_capacity(data_arr.len());
    for row in data_arr {
        let mut out = Vec::with_capacity(columns.len());
        for col in &columns {
            out.push(value_to_string(row.get(col.as_str())));
        }
        rows.push(out);
    }

    let meta = data.get("meta");
    let total = meta
        .and_then(|m| m.get("extra"))
        .and_then(|e| e.get("row_count"))
        .map(|v| match v {
            Value::Number(n) => n.as_u64().unwrap_or(0) as usize,
            Value::String(s) => s.trim().parse::<usize>().unwrap_or(0),
            _ => 0,
        })
        .unwrap_or(rows.len());
    let data_date = meta
        .and_then(|m| m.get("time"))
        .and_then(|t| t.as_str())
        .map(normalize_data_date)
        .unwrap_or_default();
    let page = meta
        .and_then(|m| m.get("page"))
        .map(|v| match v {
            Value::Number(n) => n.as_u64().unwrap_or(0) as usize,
            Value::String(s) => s.trim().parse::<usize>().unwrap_or(0),
            _ => 0,
        })
        .filter(|p| *p > 0)
        .unwrap_or(default_page);
    let footer_url = comp
        .get("config")
        .and_then(|c| c.get("other_info"))
        .and_then(|o| o.get("footer_info"))
        .and_then(|f| f.get("url"))
        .and_then(|u| u.as_str())
        .filter(|u| !u.is_empty())
        .map(|u| u.to_string());

    Ok(PageTable {
        columns,
        rows,
        total,
        data_date,
        page,
        footer_url,
    })
}

/// `20261228 0000` → `2026-12-28`；已是 `YYYY-MM-DD` 则原样返回；其余返回空串。
pub fn normalize_data_date(raw: &str) -> String {
    let s = raw.trim();
    let b = s.as_bytes();
    if b.len() >= 10 && b[4] == b'-' && b[7] == b'-' {
        return s.chars().take(10).collect();
    }
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() == 8 {
        return format!("{}-{}-{}", &digits[0..4], &digits[4..6], &digits[6..8]);
    }
    String::new()
}

/// 把 6 位代码或 `000001.SZ` 规范化为 `000001.SZ`；无法识别返回 None。
pub fn normalize_code(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((code, market)) = s.rsplit_once('.') {
        let code = code.trim();
        let market = market.trim().to_ascii_uppercase();
        if code.len() == 6
            && code.chars().all(|c| c.is_ascii_digit())
            && matches!(market.as_str(), "SH" | "SZ" | "BJ")
        {
            return Some(format!("{code}.{market}"));
        }
        return None;
    }
    if s.len() != 6 || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let market = if s.starts_with("92") {
        "BJ"
    } else {
        match s.as_bytes()[0] {
            b'6' | b'9' => "SH",
            b'0' | b'3' => "SZ",
            b'4' | b'8' => "BJ",
            _ => return None,
        }
    };
    Some(format!("{s}.{market}"))
}

/// 从结果表里提取并规范化 A 股代码（列名优先 `股票代码`，其次 `code` / `证券代码`）；去重保序。
pub fn extract_codes(columns: &[String], rows: &[Vec<String>]) -> Vec<String> {
    let idx = ["股票代码", "证券代码", "code", "Code"]
        .iter()
        .find_map(|name| columns.iter().position(|c| c == name));
    let Some(idx) = idx else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        if let Some(cell) = row.get(idx) {
            if let Some(code) = normalize_code(cell) {
                if seen.insert(code.clone()) {
                    out.push(code);
                }
            }
        }
    }
    out
}

/// 拼 landing 分页 URL：把 footer url 里的 `page` / `perpage` 原位替换（保留其它参数原顺序），缺则追加。
pub fn build_landing_url(footer_url: &str, page: usize, perpage: usize) -> String {
    let raw = footer_url.trim();
    if raw.is_empty() {
        return String::new();
    }
    let full = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else {
        format!("{IWENCAI_BASE}{raw}")
    };
    let Ok(mut u) = url::Url::parse(&full) else {
        return full;
    };
    let pairs: Vec<(String, String)> = u
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut out: Vec<(String, String)> = Vec::with_capacity(pairs.len() + 2);
    let mut seen_page = false;
    let mut seen_perpage = false;
    for (k, v) in pairs {
        match k.as_str() {
            "page" => {
                out.push((k, page.to_string()));
                seen_page = true;
            }
            "perpage" => {
                out.push((k, perpage.to_string()));
                seen_perpage = true;
            }
            _ => out.push((k, v)),
        }
    }
    if !seen_page {
        out.push(("page".to_string(), page.to_string()));
    }
    if !seen_perpage {
        out.push(("perpage".to_string(), perpage.to_string()));
    }
    {
        let mut ser = u.query_pairs_mut();
        ser.clear();
        ser.extend_pairs(out.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    u.to_string()
}

/// 百分号编码（RFC 3986 unreserved 之外的字节都编码），用于拼 Referer 的 `w=` 参数。
pub fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 判断一次响应是否属于「token / 登录态失效」：需要刷新 token 后重试。
pub fn is_auth_failure(status: u16, body: &str) -> bool {
    if status == 401 || status == 403 {
        return true;
    }
    let t = body.trim_start();
    if t.starts_with('<') {
        // Nginx forbidden / 登录 HTML 页
        return true;
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        let code = status_code_str(&v);
        if code == "401" || code == "403" || code == "-1" {
            return true;
        }
        if !code.is_empty() && code != "0" {
            let msg = v.get("status_msg").and_then(|m| m.as_str()).unwrap_or("");
            let lower = msg.to_ascii_lowercase();
            if msg.contains("登录") || msg.contains("权限") || lower.contains("token") {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROBOT: &str = include_str!("../tests/data/robot_sample.json");
    const LANDING: &str = include_str!("../tests/data/landing_page2_sample.json");
    const EMPTY: &str = include_str!("../tests/data/empty_sample.json");

    #[test]
    fn parse_robot_sample() {
        let t = parse_robot_response(ROBOT).expect("robot sample should parse");
        assert_eq!(
            t.columns,
            vec!["股票代码", "股票简称", "最新价", "最新涨跌幅", "股票市场类型"]
        );
        assert_eq!(t.rows.len(), 100);
        assert_eq!(t.total, 330);
        assert_eq!(t.data_date, "2026-12-28");
        assert_eq!(t.page, 1);
        let footer = t.footer_url.as_deref().expect("footer url present");
        assert!(footer.starts_with("/gateway/landing/getdata?"), "{footer}");
        // 首行：平安银行 000001.SZ
        assert_eq!(t.rows[0][0], "000001.SZ");
        assert_eq!(t.rows[0][1], "平安银行");
        assert_eq!(t.rows[0][2], "12.06");
        // 每行与列等长
        assert!(t.rows.iter().all(|r| r.len() == t.columns.len()));
    }

    #[test]
    fn parse_landing_sample() {
        let t = parse_landing_response(LANDING).expect("landing sample should parse");
        assert_eq!(t.columns.len(), 5);
        assert_eq!(t.rows.len(), 100);
        assert_eq!(t.total, 330);
        assert_eq!(t.data_date, "2026-12-28");
        assert_eq!(t.page, 2);
        assert_eq!(t.rows[0][0], "601006.SH");
        assert_eq!(t.rows[0][1], "大秦铁路");
        assert!(t.footer_url.is_some());
    }

    #[test]
    fn parse_empty_sample() {
        let t = parse_robot_response(EMPTY).expect("empty sample should parse");
        assert_eq!(t.columns.len(), 4);
        assert_eq!(t.rows.len(), 0);
        assert_eq!(t.total, 0);
        assert_eq!(t.data_date, "2026-12-28");
        assert_eq!(t.page, 1);
    }

    #[test]
    fn extract_codes_from_samples() {
        let t = parse_robot_response(ROBOT).unwrap();
        let codes = extract_codes(&t.columns, &t.rows);
        assert_eq!(codes.len(), 100);
        assert_eq!(codes[0], "000001.SZ");
        let l = parse_landing_response(LANDING).unwrap();
        let lcodes = extract_codes(&l.columns, &l.rows);
        assert_eq!(lcodes.len(), 100);
        assert_eq!(lcodes[0], "601006.SH");
    }

    #[test]
    fn normalize_code_cases() {
        assert_eq!(normalize_code("000001.SZ").as_deref(), Some("000001.SZ"));
        assert_eq!(normalize_code("600000.sh").as_deref(), Some("600000.SH"));
        assert_eq!(normalize_code(" 300750.SZ ").as_deref(), Some("300750.SZ"));
        assert_eq!(normalize_code("600000").as_deref(), Some("600000.SH"));
        assert_eq!(normalize_code("000001").as_deref(), Some("000001.SZ"));
        assert_eq!(normalize_code("300750").as_deref(), Some("300750.SZ"));
        assert_eq!(normalize_code("830799").as_deref(), Some("830799.BJ"));
        assert_eq!(normalize_code("920001").as_deref(), Some("920001.BJ"));
        assert_eq!(normalize_code("900901").as_deref(), Some("900901.SH"));
        assert_eq!(normalize_code("ABC"), None);
        assert_eq!(normalize_code("000001.HK"), None);
        assert_eq!(normalize_code(""), None);
    }

    #[test]
    fn normalize_data_date_cases() {
        assert_eq!(normalize_data_date("20261228 0000"), "2026-12-28");
        assert_eq!(normalize_data_date("2026-12-28"), "2026-12-28");
        assert_eq!(normalize_data_date("2026-12-28 04:14:50"), "2026-12-28");
        assert_eq!(normalize_data_date(""), "");
        assert_eq!(normalize_data_date("abc"), "");
    }

    #[test]
    fn build_landing_url_replaces_page_in_place() {
        let footer = "/gateway/landing/getdata?sessionid=abc&page=1&perpage=100&q=%E8%82%A1%E7%A5%A8";
        let u = build_landing_url(footer, 3, 100);
        assert!(u.starts_with("https://www.iwencai.com/gateway/landing/getdata?"), "{u}");
        assert!(u.contains("sessionid=abc"), "{u}");
        assert!(u.contains("page=3"), "{u}");
        assert!(u.contains("perpage=100"), "{u}");
        assert!(!u.contains("page=1&"), "{u}");
        // page 只出现一次（"perpage=" 里也含 "page="，先剔除再数）
        let page_tokens = u.matches("page=").count() - u.matches("perpage=").count();
        assert_eq!(page_tokens, 1, "{u}");
        assert_eq!(u.matches("perpage=").count(), 1, "{u}");
    }

    #[test]
    fn build_landing_url_appends_missing_params() {
        let u = build_landing_url("/gateway/landing/getdata?q=x", 2, 100);
        assert!(u.contains("q=x"), "{u}");
        assert!(u.contains("page=2"), "{u}");
        assert!(u.contains("perpage=100"), "{u}");
    }

    #[test]
    fn build_landing_url_keeps_absolute() {
        let u = build_landing_url("https://www.iwencai.com/gateway/x?page=1", 4, 50);
        assert!(u.starts_with("https://www.iwencai.com/gateway/x?"), "{u}");
        assert!(u.contains("page=4"), "{u}");
        assert!(u.contains("perpage=50"), "{u}");
    }

    #[test]
    fn auth_failure_detection() {
        assert!(is_auth_failure(403, "<h1>Nginx forbidden.</h1>"));
        assert!(is_auth_failure(200, "<html>请登录</html>"));
        assert!(is_auth_failure(401, "{}"));
        assert!(is_auth_failure(
            200,
            r#"{"status_code":"401","status_msg":"未登录"}"#
        ));
        assert!(is_auth_failure(
            200,
            r#"{"status_code":-1,"status_msg":"token invalid"}"#
        ));
        assert!(!is_auth_failure(200, ROBOT));
        assert!(!is_auth_failure(
            200,
            r#"{"status_code":-305,"status_msg":"comp_id参数异常"}"#
        ));
    }

    #[test]
    fn error_responses_are_reported() {
        assert!(parse_robot_response("not json").is_err());
        let e = parse_robot_response(r#"{"status_code":-305,"status_msg":"comp_id参数异常"}"#)
            .unwrap_err()
            .to_string();
        assert!(e.contains("-305"), "{e}");
        let e = parse_landing_response(r#"{"status_code":0,"answer":{"components":[]}}"#)
            .unwrap_err()
            .to_string();
        assert!(e.contains("components"), "{e}");
    }

    #[test]
    fn encode_component_encodes_utf8() {
        assert_eq!(encode_component("沪深300"), "%E6%B2%AA%E6%B7%B1300");
        assert_eq!(encode_component("a b"), "a%20b");
    }
}
