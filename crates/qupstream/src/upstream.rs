//! 上游自动同步（Rust 移植自 `scripts/upstream_sync_{quark,ths,wencai}.py`）。
//!
//! 只读 GitHub 公开 API：查询上游最新 commit / release，更新对应的 `UPSTREAM*.json`
//! （commit / 文件 sha256 / 时间），并生成 PR 描述。不下载仓库压缩包、不把二进制写进 git。
//! 网络访问通过 [`Http`] 抽象，单测用内存假实现即可离线覆盖。

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

pub const API: &str = "https://api.github.com";
pub const QUARK_REPO: &str = "insogao/a-stock-quark";
pub const QUARK_TRACKED: &[&str] = &["sync_datahub.py", "test_sync_datahub.py", "data_status.json", "README.md"];
pub const QUARK_CRITICAL: &[&str] = &["sync_datahub.py", "data_status.json"];

pub const WENCAI_REPO: &str = "HeRiki/pywencai-enhanced";
pub const WENCAI_TRACKED: &[&str] = &[
    "src/pywencai/wencai.py",
    "src/pywencai/headers.py",
    "src/pywencai/convert.py",
    "src/pywencai/hexin-v.js",
    "src/pywencai/hexin-v.bundle.js",
];
pub const WENCAI_CRITICAL: &[&str] = &["src/pywencai/wencai.py", "src/pywencai/hexin-v.js"];

pub const THS_TRADE_REPO: &str = "luffy953/ths-trade";
pub const THS_TRADE_BRANCH: &str = "main";
pub const THSAPI_REPO: &str = "jyApiZx/thsapi";

/// 当前 UTC 时间，格式 `YYYY-MM-DDTHH:MM:SSZ`。
pub fn now_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_utc(secs)
}

fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mth <= 2 { y + 1 } else { y };
    format!("{y:04}-{mth:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

pub fn sha256_bytes(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// Minimal HTTP surface needed by the sync routines (injectable for tests).
pub trait Http {
    /// GET JSON; non-2xx is an error (mirrors urllib urlopen raising HTTPError).
    fn get_json(&self, url: &str) -> Result<Value, String>;
    /// GET bytes; non-2xx returns Ok(None) (mirrors the scripts' `except HTTPError: return None`).
    fn get_bytes(&self, url: &str) -> Result<Option<Vec<u8>>, String>;
}

pub struct ReqwestHttp {
    client: reqwest::blocking::Client,
    token: Option<String>,
}

impl ReqwestHttp {
    pub fn new(token: Option<String>) -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("rustquant-upstream-sync")
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| format!("构建 HTTP 客户端失败：{e}"))?;
        Ok(Self { client, token })
    }

    fn auth(&self, url: &str) -> Option<String> {
        match &self.token {
            Some(t) if !t.is_empty() && url.starts_with(API) => Some(t.clone()),
            _ => None,
        }
    }
}

impl Http for ReqwestHttp {
    fn get_json(&self, url: &str) -> Result<Value, String> {
        let mut rb = self
            .client
            .get(url)
            .header("Accept", "application/vnd.github+json");
        if let Some(t) = self.auth(url) {
            rb = rb.header("Authorization", format!("Bearer {t}"));
        }
        let resp = rb.send().map_err(|e| format!("请求失败 {url}: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("HTTP {status} for {url}"));
        }
        resp.json::<Value>().map_err(|e| format!("解析 JSON 失败 {url}: {e}"))
    }

    fn get_bytes(&self, url: &str) -> Result<Option<Vec<u8>>, String> {
        let mut rb = self.client.get(url);
        if let Some(t) = self.auth(url) {
            rb = rb.header("Authorization", format!("Bearer {t}"));
        }
        let resp = rb.send().map_err(|e| format!("请求失败 {url}: {e}"))?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        resp.bytes().map(|b| Some(b.to_vec())).map_err(|e| format!("读取响应失败 {url}: {e}"))
    }
}

#[derive(Clone, Debug, Default)]
pub struct SyncOutcome {
    pub new: Value,
    pub notes: Vec<String>,
    pub changed: bool,
    pub flagged: bool,
}

fn get_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str())
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").to_string()
}

fn set_str(map: &mut Map<String, Value>, key: &str, val: Option<&str>) {
    match val {
        Some(s) => {
            map.insert(key.to_string(), Value::String(s.to_string()));
        }
        None => {
            map.insert(key.to_string(), Value::Null);
        }
    }
}

fn ensure_obj<'a>(v: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    if !v.get(key).map(|x| x.is_object()).unwrap_or(false) {
        v[key] = Value::Object(Map::new());
    }
    v.get_mut(key).and_then(|x| x.as_object_mut()).expect("object")
}

fn prev_sha(manifest: &Value, up_key: &str, rel: &str) -> String {
    manifest
        .get(up_key)
        .and_then(|u| u.get("files"))
        .and_then(|f| f.get(rel))
        .and_then(|e| e.get("sha256"))
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string()
}

fn short12(s: &str) -> String {
    s.chars().take(12).collect()
}

fn finalize(mut new: Value, old: &Value, ts: &str) -> (Value, bool) {
    // `checked_at` 每次运行都会刷新，不参与「是否有变化」的比较，避免无上游变化时也开 PR。
    let changed = strip_checked(&new) != strip_checked(old);
    if changed {
        new["updated_at"] = Value::String(ts.to_string());
    }
    (new, changed)
}

fn strip_checked(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(k, _)| k.as_str() != "checked_at")
                .map(|(k, x)| (k.clone(), strip_checked(x)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(strip_checked).collect()),
        other => other.clone(),
    }
}

fn commit_info(commits: &Value) -> Result<(String, Option<String>, String), String> {
    let arr = commits.as_array().ok_or_else(|| "commits 返回为空".to_string())?;
    let c = arr.first().ok_or_else(|| "commits 返回为空".to_string())?;
    let commit = get_str(c, "sha").unwrap_or("").to_string();
    let commit_date = c
        .pointer("/commit/committer/date")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let msg = first_line(c.pointer("/commit/message").and_then(|x| x.as_str()).unwrap_or(""));
    Ok((commit, commit_date, msg))
}

/// 通用 commit 跟踪同步（夸克 / 问财同构）。
fn sync_commit_tracked(
    old: &Value,
    http: &dyn Http,
    ts: &str,
    repo: &str,
    up_key: &str,
    display: &str,
    tracked: &[&str],
    critical: &[&str],
    extra: Option<fn(&mut Value, &dyn Http, &str, &str, &mut Vec<String>)>,
) -> SyncOutcome {
    let mut new = old.clone();
    let mut notes: Vec<String> = Vec::new();
    let mut critical_changed = false;

    let mut run = || -> Result<(), String> {
        let commits = http.get_json(&format!("{API}/repos/{repo}/commits?per_page=1"))?;
        let (commit, commit_date, msg) = commit_info(&commits)?;
        let old_commit = old
            .get(up_key)
            .and_then(|u| u.get("commit"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if !commit.is_empty() && commit != old_commit {
            let from = if old_commit.is_empty() { "—".to_string() } else { old_commit.clone() };
            notes.push(format!("- {display} 新 commit：`{from}` → `{commit}`（{msg}）"));
        }
        let up = ensure_obj(&mut new, up_key);
        up.insert("repo".into(), Value::String(repo.to_string()));
        up.insert("commit".into(), Value::String(commit.clone()));
        set_str(up, "commit_date", commit_date.as_deref());
        up.insert("commit_message".into(), Value::String(msg));
        up.insert("checked_at".into(), Value::String(ts.to_string()));

        for rel in tracked {
            let blob = http.get_bytes(&format!("https://raw.githubusercontent.com/{repo}/{commit}/{rel}"))?;
            let Some(blob) = blob else {
                notes.push(format!("- 文件拉取失败：`{rel}`（可能已被上游移动 / 改名）"));
                continue;
            };
            let sha = sha256_bytes(&blob);
            let prev = prev_sha(old, up_key, rel);
            if !prev.is_empty() && prev != sha {
                let is_crit = critical.contains(rel);
                let mark = if is_crit { "⚠ " } else { "" };
                if is_crit {
                    critical_changed = true;
                }
                notes.push(format!(
                    "- {mark}`{rel}` 指纹变化：`{}…` → `{}…`",
                    short12(&prev),
                    short12(&sha)
                ));
            }
            let files = ensure_obj(&mut new, up_key).entry("files".to_string()).or_insert_with(|| Value::Object(Map::new()));
            let entry = files
                .as_object_mut()
                .map(|m| {
                    let e = m.entry(rel.to_string()).or_insert_with(|| Value::Object(Map::new()));
                    if !e.is_object() {
                        *e = Value::Object(Map::new());
                    }
                    e.as_object_mut().unwrap()
                })
                .expect("files object");
            entry.insert("sha256".into(), Value::String(sha));
            entry.insert("size".into(), json!(blob.len()));
        }

        if let Some(f) = extra {
            f(&mut new, http, repo, &commit, &mut notes);
        }
        Ok(())
    };
    if let Err(e) = run() {
        notes.push(format!("- {display} 查询失败：{e}"));
    }

    let (new, changed) = finalize(new, old, ts);
    SyncOutcome { new, notes, changed, flagged: critical_changed }
}

pub fn sync_quark(old: &Value, http: &dyn Http, ts: &str) -> SyncOutcome {
    fn quark_extra(new: &mut Value, http: &dyn Http, repo: &str, commit: &str, _notes: &mut Vec<String>) {
        let url = format!("https://raw.githubusercontent.com/{repo}/{commit}/data_status.json");
        if let Ok(Some(ds)) = http.get_bytes(&url) {
            if let Ok(status) = serde_json::from_slice::<Value>(&ds) {
                if let Some(up) = new.get_mut("a_stock_quark").and_then(|u| u.as_object_mut()) {
                    for (dst, src) in [
                        ("data_latest_date", "latest_date"),
                        ("data_manifest_version", "manifest_version"),
                        ("data_updated_at", "updated_at"),
                    ] {
                        match status.get(src) {
                            Some(v) => {
                                up.insert(dst.to_string(), v.clone());
                            }
                            None => {
                                up.insert(dst.to_string(), Value::Null);
                            }
                        }
                    }
                }
            }
        }
    }
    sync_commit_tracked(
        old,
        http,
        ts,
        QUARK_REPO,
        "a_stock_quark",
        "a-stock-quark",
        QUARK_TRACKED,
        QUARK_CRITICAL,
        Some(quark_extra),
    )
}

/// 上游 a-stock-quark 的 `data_status.json`（master 分支，随上游数据更新）。
pub const QUARK_DATA_STATUS_URL: &str =
    "https://raw.githubusercontent.com/insogao/a-stock-quark/master/data_status.json";

/// 上游 `data_status.json` 的解析结果：上游数据最新日期 / manifest 版本 / 更新时间。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuarkDataStatus {
    pub latest_date: String,
    pub manifest_version: String,
    pub updated_at: String,
    pub file_count: u64,
    pub manifest_sha256: String,
}

/// 解析 `data_status.json`（字段缺失时给空串 / 0）。
pub fn parse_quark_data_status(v: &Value) -> QuarkDataStatus {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    QuarkDataStatus {
        latest_date: s("latest_date"),
        manifest_version: s("manifest_version"),
        updated_at: s("updated_at"),
        file_count: v.get("file_count").and_then(|x| x.as_u64()).unwrap_or(0),
        manifest_sha256: s("manifest_sha256"),
    }
}

/// 通过任意 `Http` 读取上游 `data_status.json`（测试可注入 fake）。
pub fn fetch_quark_data_status(http: &dyn Http) -> Result<QuarkDataStatus, String> {
    let body = http.get_bytes(QUARK_DATA_STATUS_URL)?;
    let Some(bytes) = body else {
        return Err(format!("上游 data_status.json 不存在（404）: {QUARK_DATA_STATUS_URL}"));
    };
    let v: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析上游 data_status.json 失败: {e}"))?;
    let status = parse_quark_data_status(&v);
    if status.latest_date.is_empty() && status.manifest_version.is_empty() {
        return Err("上游 data_status.json 缺少 latest_date / manifest_version".to_string());
    }
    Ok(status)
}

/// 实时拉取上游 `data_status.json`（桌面端「数据管理」页用来对比本地是否滞后）。
pub fn fetch_quark_data_status_live() -> Result<QuarkDataStatus, String> {
    let http = ReqwestHttp::new(None)?;
    fetch_quark_data_status(&http)
}

pub fn sync_wencai(old: &Value, http: &dyn Http, ts: &str) -> SyncOutcome {
    sync_commit_tracked(
        old,
        http,
        ts,
        WENCAI_REPO,
        "pywencai_enhanced",
        "pywencai-enhanced",
        WENCAI_TRACKED,
        WENCAI_CRITICAL,
        None,
    )
}

/// 从 ths-trade README 表格里提取 `METHOD /v1/...` 端点（保持出现顺序、去重）。
pub fn parse_endpoints(readme: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in readme.lines() {
        // 同时支持 Markdown 表格行（`| GET | /v1/health |`）与普通行（`GET /v1/health — 说明`）。
        let s = line.replace(['|', '`'], " ");
        let mut it = s.split_whitespace();
        let m = it.next().unwrap_or("").to_uppercase();
        if m != "GET" && m != "POST" {
            continue;
        }
        let p = it
            .next()
            .unwrap_or("")
            .trim_end_matches(|c: char| matches!(c, ',' | '.' | ';' | ')' | '，' | '。' | '；' | '）'));
        if !p.to_lowercase().starts_with("/v1/") {
            continue;
        }
        let tok = format!("{m} {p}");
        if !out.contains(&tok) {
            out.push(tok);
        }
    }
    out
}

pub fn sync_ths(old: &Value, http: &dyn Http, ts: &str) -> SyncOutcome {
    let mut new = old.clone();
    let mut notes: Vec<String> = Vec::new();
    let mut api_doc_changed = false;

    // ---- luffy953/ths-trade ----
    let r = (|| -> Result<(), String> {
        let commits = http.get_json(&format!("{API}/repos/{THS_TRADE_REPO}/commits?sha={THS_TRADE_BRANCH}&per_page=1"))?;
        if let Some(arr) = commits.as_array() {
            if let Some(c) = arr.first() {
                let commit = get_str(c, "sha").unwrap_or("").to_string();
                let date = c.pointer("/commit/committer/date").and_then(|x| x.as_str()).map(|s| s.to_string());
                let msg = first_line(c.pointer("/commit/message").and_then(|x| x.as_str()).unwrap_or(""));
                let old_commit = old
                    .pointer("/ths_trade/commit")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                if !commit.is_empty() && commit != old_commit {
                    let from = if old_commit.is_empty() { "—".to_string() } else { old_commit.clone() };
                    notes.push(format!("- ths-trade 新 commit：`{from}` → `{commit}`（{msg}）"));
                }
                let prev_readme = old.pointer("/ths_trade/readme_sha256").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let prev_sdk = old.pointer("/ths_trade/sdk_sha256").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let prev_eps: Vec<String> = old
                    .pointer("/ths_trade/endpoints")
                    .and_then(|x| x.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();

                let tt = ensure_obj(&mut new, "ths_trade");
                tt.insert("repo".into(), Value::String(THS_TRADE_REPO.to_string()));
                tt.insert("branch".into(), Value::String(THS_TRADE_BRANCH.to_string()));
                tt.insert("commit".into(), Value::String(commit.clone()));
                set_str(tt, "commit_date", date.as_deref());
                tt.insert("commit_message".into(), Value::String(msg));
                tt.insert("checked_at".into(), Value::String(ts.to_string()));

                let readme = http.get_bytes(&format!("https://raw.githubusercontent.com/{THS_TRADE_REPO}/{commit}/README.md"))?;
                let sdk = http.get_bytes(&format!("https://raw.githubusercontent.com/{THS_TRADE_REPO}/{commit}/sdk/shipan.py"))?;
                if let Some(rb) = readme {
                    let text = String::from_utf8_lossy(&rb).into_owned();
                    let rh = sha256_bytes(text.as_bytes());
                    if !prev_readme.is_empty() && prev_readme != rh {
                        api_doc_changed = true;
                        notes.push("- ⚠ ths-trade README.md 有变化（可能涉及 API 文档 / 接口说明），请核对 qths 客户端与 `UPSTREAM.json` 的 `endpoints`。".into());
                    }
                    let eps = parse_endpoints(&text);
                    if !eps.is_empty() {
                        let old_set: HashSet<String> = prev_eps.iter().cloned().collect();
                        let new_set: HashSet<String> = eps.iter().cloned().collect();
                        if !old_set.is_empty() && old_set != new_set {
                            api_doc_changed = true;
                            let mut added: Vec<String> = new_set.difference(&old_set).cloned().collect();
                            let mut removed: Vec<String> = old_set.difference(&new_set).cloned().collect();
                            added.sort();
                            removed.sort();
                            let fmt_list = |v: &[String]| -> String {
                                if v.is_empty() {
                                    "无".to_string()
                                } else {
                                    format!("[{}]", v.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", "))
                                }
                            };
                            let a = fmt_list(&added);
                            let rm = fmt_list(&removed);
                            notes.push(format!("- ⚠ 接口列表变化：新增 {a}；移除 {rm}"));
                        }
                        let tt = ensure_obj(&mut new, "ths_trade");
                        tt.insert("readme_sha256".into(), Value::String(rh));
                        tt.insert("endpoints".into(), json!(eps));
                    } else {
                        let tt = ensure_obj(&mut new, "ths_trade");
                        tt.insert("readme_sha256".into(), Value::String(rh));
                    }
                }
                if let Some(sb) = sdk {
                    let sh = sha256_bytes(&sb);
                    if !prev_sdk.is_empty() && prev_sdk != sh {
                        api_doc_changed = true;
                        notes.push("- ⚠ ths-trade sdk/shipan.py 有变化（Python SDK 调用方式可能改变），请核对请求 / 响应字段。".into());
                    }
                    let tt = ensure_obj(&mut new, "ths_trade");
                    tt.insert("sdk_sha256".into(), Value::String(sh));
                }
                let tt = ensure_obj(&mut new, "ths_trade");
                tt.entry("gateway_default_url".to_string())
                    .or_insert_with(|| Value::String("http://127.0.0.1:19312".into()));
                tt.entry("gateway_distributed_by_author".to_string()).or_insert_with(|| Value::Bool(true));
            }
        }
        Ok(())
    })();
    if let Err(e) = r {
        notes.push(format!("- ths-trade 查询失败：{e}"));
    }

    // ---- jyApiZx/thsapi ----
    let r2 = (|| -> Result<(), String> {
        let rel = http.get_json(&format!("{API}/repos/{THSAPI_REPO}/releases/latest"))?;
        if rel.is_object() {
            let tag = get_str(&rel, "tag_name").unwrap_or("").to_string();
            let old_tag = old.pointer("/thsapi/release_tag").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if !tag.is_empty() && tag != old_tag {
                let from = if old_tag.is_empty() { "—".to_string() } else { old_tag.clone() };
                notes.push(format!("- thsapi 新版本：`{from}` → `{tag}`"));
            }
            let old_assets = old.pointer("/thsapi/assets").cloned().unwrap_or(Value::Null);
            let mut assets = Map::new();
            let rel_assets = rel.get("assets").and_then(|a| a.as_array()).cloned().unwrap_or_default();
            for key in ["x64", "x32"] {
                let needle = format!("_{key}");
                let cand = rel_assets.iter().find(|a| {
                    let name = get_str(a, "name").unwrap_or("");
                    name.contains(&needle) && name.ends_with(".zip")
                });
                let Some(cand) = cand else { continue };
                let name = get_str(cand, "name").unwrap_or("").to_string();
                let url = get_str(cand, "browser_download_url").unwrap_or("").to_string();
                let digest = get_str(cand, "digest").unwrap_or("").trim().to_string();
                let mut sha = if let Some(rest) = digest.strip_prefix("sha256:") {
                    rest.to_string()
                } else {
                    String::new()
                };
                if sha.is_empty() {
                    let prev = old_assets.get(key);
                    let prev_name = prev.and_then(|p| get_str(p, "name")).unwrap_or("");
                    let prev_sha = prev.and_then(|p| get_str(p, "sha256")).unwrap_or("");
                    if prev_name == name && !prev_sha.is_empty() {
                        sha = prev_sha.to_string();
                    } else {
                        match http.get_bytes(&url) {
                            Ok(Some(bytes)) => sha = sha256_bytes(&bytes),
                            Ok(None) => notes.push(format!("- thsapi {key} 资产 sha256 计算失败：HTTP error")),
                            Err(e) => notes.push(format!("- thsapi {key} 资产 sha256 计算失败：{e}")),
                        }
                    }
                }
                let prev_sha = old_assets
                    .get(key)
                    .and_then(|p| get_str(p, "sha256"))
                    .unwrap_or("")
                    .to_string();
                if !prev_sha.is_empty() && !sha.is_empty() && prev_sha != sha {
                    notes.push(format!(
                        "- ⚠ thsapi {key} 资产 sha256 变化：`{}…` → `{}…`",
                        short12(&prev_sha),
                        short12(&sha)
                    ));
                }
                assets.insert(
                    key.to_string(),
                    json!({
                        "name": name,
                        "url": url,
                        "sha256": sha,
                        "size": cand.get("size").cloned().unwrap_or(json!(0)),
                    }),
                );
            }
            let ta = ensure_obj(&mut new, "thsapi");
            ta.insert("repo".into(), Value::String(THSAPI_REPO.to_string()));
            ta.insert("release_tag".into(), Value::String(tag));
            set_str(ta, "published_at", get_str(&rel, "published_at"));
            ta.insert("checked_at".into(), Value::String(ts.to_string()));
            if !assets.is_empty() {
                ta.insert("assets".into(), Value::Object(assets));
            }
        }
        Ok(())
    })();
    if let Err(e) = r2 {
        notes.push(format!("- thsapi 查询失败：{e}"));
    }

    let (new, changed) = finalize(new, old, ts);
    SyncOutcome { new, notes, changed, flagged: api_doc_changed }
}

/// 上游种类（决定默认 manifest 路径与 PR 文案）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpstreamKind {
    Quark,
    Ths,
    Wencai,
}

impl UpstreamKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "quark" => Some(Self::Quark),
            "ths" => Some(Self::Ths),
            "wencai" => Some(Self::Wencai),
            _ => None,
        }
    }

    pub fn default_manifest(&self) -> &'static str {
        match self {
            Self::Quark => "crates/qdesk/UPSTREAM_QUARK.json",
            Self::Ths => "crates/qths/UPSTREAM.json",
            Self::Wencai => "crates/qwencai/UPSTREAM.json",
        }
    }

    pub fn default_body_out(&self) -> &'static str {
        match self {
            Self::Quark => "upstream-sync-quark-body.md",
            Self::Ths => "upstream-sync-ths-body.md",
            Self::Wencai => "upstream-sync-wencai-body.md",
        }
    }

    /// 第二个 GITHUB_OUTPUT 输出键名。
    pub fn flag_key(&self) -> &'static str {
        match self {
            Self::Quark => "critical_changed",
            Self::Ths => "api_doc_changed",
            Self::Wencai => "critical_changed",
        }
    }
}

/// 同步并返回 outcome（读取 manifest → 调对应 sync）。
pub fn sync_kind(kind: UpstreamKind, manifest: &Value, http: &dyn Http, ts: &str) -> SyncOutcome {
    match kind {
        UpstreamKind::Quark => sync_quark(manifest, http, ts),
        UpstreamKind::Ths => sync_ths(manifest, http, ts),
        UpstreamKind::Wencai => sync_wencai(manifest, http, ts),
    }
}

/// 与 Python `json.dumps(new, ensure_ascii=False, indent=2) + "\n"` 等价的序列化。
pub fn manifest_to_string(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".to_string());
    s.push('\n');
    s
}

/// 生成 PR 描述（Markdown），与 Python 脚本输出逐行一致。
pub fn render_body(kind: UpstreamKind, outcome: &SyncOutcome, now: &str) -> String {
    let manifest_rel = kind.default_manifest();
    let mut lines: Vec<String> = Vec::new();
    match kind {
        UpstreamKind::Quark => {
            lines.push("## 夸克网盘数据上游自动同步".into());
            lines.push(String::new());
            lines.push(format!("检查时间：{now}"));
            lines.push(String::new());
            if outcome.changed {
                lines.push("### 变更".into());
                if outcome.notes.is_empty() {
                    lines.push("- UPSTREAM_QUARK.json 字段更新".into());
                } else {
                    lines.extend(outcome.notes.iter().cloned());
                }
                lines.push(String::new());
                lines.push("### 涉及文件".into());
                lines.push(format!("- `{manifest_rel}`"));
            } else {
                lines.push(format!("上游无变化（`{manifest_rel}` 未修改）。"));
            }
            if outcome.flagged {
                lines.extend([
                    String::new(),
                    "### ⚠ 需要人工复核".into(),
                    "`sync_datahub.py` / `data_status.json` 指纹变化：可能涉及网盘目录结构、分享链接或同步协议。".into(),
                    "对照上游 `sync_datahub.py` 与 `rustquant/crates/qupstream/src/sync_datahub.rs`（Rust 移植版：默认前缀、`--cli/--node`、".into(),
                    "单行 JSON 摘要与进度输出），必要时同步修改后重跑 `cargo test -p qupstream`。".into(),
                ]);
            }
            lines.push(String::new());
            lines.push("> 本 PR 由 `.github/workflows/upstream-sync-quark.yml` 自动生成；不含任何数据文件或二进制。".into());
        }
        UpstreamKind::Wencai => {
            lines.push("## 问财上游自动同步".into());
            lines.push(String::new());
            lines.push(format!("检查时间：{now}"));
            lines.push(String::new());
            if outcome.changed {
                lines.push("### 变更".into());
                if outcome.notes.is_empty() {
                    lines.push("- UPSTREAM.json 字段更新".into());
                } else {
                    lines.extend(outcome.notes.iter().cloned());
                }
                lines.push(String::new());
                lines.push("### 涉及文件".into());
                lines.push(format!("- `{manifest_rel}`"));
            } else {
                lines.push(format!("上游无变化（`{manifest_rel}` 未修改）。"));
            }
            if outcome.flagged {
                lines.extend([
                    String::new(),
                    "### ⚠ 需要人工复核".into(),
                    "`wencai.py` / `hexin-v.js` 指纹变化：可能涉及接口路径、请求参数或 token 算法。".into(),
                    "按 `crates/qwencai/README.md`「上游同步」一节核对 `client.rs` / `parse.rs`，".into(),
                    "并在本机（Node + curl）实测 robot / landing 两个接口后再合并。".into(),
                ]);
            }
            lines.push(String::new());
            lines.push("> 本 PR 由 `.github/workflows/upstream-sync-wencai.yml` 自动生成；不含 vendor JS（vendor 文件在 `crates/qwencai/src/vendor/`，人工同步）。".into());
        }
        UpstreamKind::Ths => {
            lines.push("## 同花顺上游自动同步".into());
            lines.push(String::new());
            lines.push(format!("检查时间：{now}"));
            lines.push(String::new());
            if outcome.changed {
                lines.push("### 变更".into());
                if outcome.notes.is_empty() {
                    lines.push("- UPSTREAM.json 字段更新".into());
                } else {
                    lines.extend(outcome.notes.iter().cloned());
                }
                lines.push(String::new());
                lines.push("### 涉及文件".into());
                lines.push(format!("- `{manifest_rel}`"));
            } else {
                lines.push(format!("上游无变化（`{manifest_rel}` 未修改）。"));
            }
            if outcome.flagged {
                lines.extend([
                    String::new(),
                    "### ⚠ API 文档 / SDK 变化".into(),
                    "ths-trade README 或 sdk/shipan.py 指纹变化，请人工核对 `qths` 客户端请求 / 响应字段是否仍与上游一致。".into(),
                ]);
            }
            lines.push(String::new());
            lines.push("> 本 PR 由 `.github/workflows/upstream-sync-ths.yml` 自动生成；不包含任何二进制文件（thsapi 发行版由桌面端「同花顺连接」页按需下载到 `.cache/upstream/thsapi/`）。".into());
        }
    }
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

/// 追加 `key=true|false` 到 GITHUB_OUTPUT 文件（若设置）。
pub fn append_github_output(key: &str, value: bool) {
    if let Ok(path) = std::env::var("GITHUB_OUTPUT") {
        if path.trim().is_empty() {
            return;
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{key}={}", if value { "true" } else { "false" });
        }
    }
}

/// CLI 入口：`qupstream upstream-sync --kind quark|ths|wencai [--manifest PATH] [--body-out PATH] [--now TS]`。
pub fn run_upstream_sync_cli(args: &[String]) -> Result<(), String> {
    let mut kind: Option<UpstreamKind> = None;
    let mut manifest: Option<String> = None;
    let mut body_out: Option<String> = None;
    let mut now: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut next = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("参数 {a} 缺少取值"))
        };
        match a {
            "--kind" => {
                let v = next(&mut i)?;
                kind = Some(UpstreamKind::parse(&v).ok_or_else(|| format!("未知 --kind {v}（可选 quark/ths/wencai）"))?);
            }
            "--manifest" => manifest = Some(next(&mut i)?),
            "--body-out" => body_out = Some(next(&mut i)?),
            "--now" => now = Some(next(&mut i)?),
            other => return Err(format!("未知参数 {other}")),
        }
        i += 1;
    }
    let kind = kind.ok_or_else(|| "缺少 --kind".to_string())?;
    let manifest_path = manifest.unwrap_or_else(|| kind.default_manifest().to_string());
    let body_out = body_out.unwrap_or_else(|| kind.default_body_out().to_string());
    let token = std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("GH_TOKEN").ok().filter(|s| !s.is_empty()));

    let old_text = std::fs::read_to_string(&manifest_path).map_err(|e| format!("读取 {manifest_path} 失败：{e}"))?;
    let old: Value = serde_json::from_str(&old_text).map_err(|e| format!("解析 {manifest_path} 失败：{e}"))?;
    let http = ReqwestHttp::new(token)?;
    let ts = now.unwrap_or_else(now_utc);
    let outcome = sync_kind(kind, &old, &http, &ts);
    if outcome.changed {
        std::fs::write(&manifest_path, manifest_to_string(&outcome.new))
            .map_err(|e| format!("写入 {manifest_path} 失败：{e}"))?;
    }
    let body = render_body(kind, &outcome, &ts);
    std::fs::write(&body_out, body).map_err(|e| format!("写入 {body_out} 失败：{e}"))?;

    append_github_output("changed", outcome.changed);
    append_github_output(kind.flag_key(), outcome.flagged);
    println!("changed={} {}={}", outcome.changed, kind.flag_key(), outcome.flagged);
    for n in &outcome.notes {
        println!("{n}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct FakeHttp {
        json: HashMap<String, Value>,
        bytes: HashMap<String, Vec<u8>>,
        missing: HashSet<String>,
    }

    impl FakeHttp {
        fn new() -> Self {
            Self { json: HashMap::new(), bytes: HashMap::new(), missing: HashSet::new() }
        }
        fn with_json(mut self, url: &str, v: Value) -> Self {
            self.json.insert(url.to_string(), v);
            self
        }
        fn with_bytes(mut self, url: &str, b: &[u8]) -> Self {
            self.bytes.insert(url.to_string(), b.to_vec());
            self
        }
        fn with_missing(mut self, url: &str) -> Self {
            self.missing.insert(url.to_string());
            self
        }
    }

    impl Http for FakeHttp {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            self.json.get(url).cloned().ok_or_else(|| format!("404 for {url}"))
        }
        fn get_bytes(&self, url: &str) -> Result<Option<Vec<u8>>, String> {
            if self.missing.contains(url) {
                return Ok(None);
            }
            Ok(self.bytes.get(url).cloned())
        }
    }

    #[test]
    fn utc_format_matches_known_instants() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_767_225_600), "2026-01-01T00:00:00Z");
        assert_eq!(format_utc(1_798_429_200), "2026-12-28T03:40:00Z");
    }

    #[test]
    fn parse_endpoints_extracts_table_rows() {
        let readme = "# API\n| 方法 | 路径 |\n| `GET` | `/v1/health` |\n| POST | /v1/buy |\n```\nGET /v1/health\nPOST /v1/sell\n```\n";
        let eps = parse_endpoints(readme);
        assert_eq!(
            eps,
            vec![
                "GET /v1/health".to_string(),
                "POST /v1/buy".to_string(),
                "POST /v1/sell".to_string()
            ]
        );
        // Direct method+path lines as in the real README
        let eps2 = parse_endpoints("GET /v1/health — 健康检查\nPOST /v1/buy — 下单\nGET /v1/health\n");
        assert_eq!(eps2, vec!["GET /v1/health".to_string(), "POST /v1/buy".to_string()]);
    }

    #[test]
    fn quark_unchanged_is_noop_and_changed_detects_critical_files() {
        const DATA_STATUS_V1: &[u8] =
            b"{\"latest_date\":\"2026-01-01\",\"manifest_version\":\"v1\",\"updated_at\":\"2026-01-01T00:00:00+08:00\"}";
        let old = json!({
            "updated_at": "2026-01-01T00:00:00Z",
            "a_stock_quark": {
                "repo": "insogao/a-stock-quark",
                "commit": "aaa",
                "commit_date": "2026-01-01T00:00:00Z",
                "commit_message": "init",
                "checked_at": "2026-01-01T00:00:00Z",
                "files": {
                    "sync_datahub.py": {"sha256": sha256_bytes(b"v1"), "size": b"v1".len()},
                    "data_status.json": {"sha256": sha256_bytes(DATA_STATUS_V1), "size": DATA_STATUS_V1.len()}
                },
                "data_latest_date": "2026-01-01",
                "data_manifest_version": "v1",
                "data_updated_at": "2026-01-01T00:00:00+08:00"
            }
        });
        let commit_url = format!("{API}/repos/{QUARK_REPO}/commits?per_page=1");
        let raw = |commit: &str, rel: &str| format!("https://raw.githubusercontent.com/{QUARK_REPO}/{commit}/{rel}");

        // 1) no upstream change
        let http = FakeHttp::new()
            .with_json(&commit_url, json!([{"sha": "aaa", "commit": {"committer": {"date": "2026-01-01T00:00:00Z"}, "message": "init\n\ndetails"}}]))
            .with_bytes(&raw("aaa", "sync_datahub.py"), b"v1")
            .with_bytes(&raw("aaa", "data_status.json"), DATA_STATUS_V1)
            .with_missing(&raw("aaa", "test_sync_datahub.py"))
            .with_missing(&raw("aaa", "README.md"));
        let out = sync_quark(&old, &http, "2026-02-01T00:00:00Z");
        assert!(!out.changed, "unchanged upstream must not mark changed");
        assert!(!out.flagged);
        let body = render_body(UpstreamKind::Quark, &out, "2026-02-01T00:00:00Z");
        assert!(body.contains("上游无变化（`crates/qdesk/UPSTREAM_QUARK.json` 未修改）。"));

        // 2) new commit + critical file changed + data_status updated
        let http = FakeHttp::new()
            .with_json(&commit_url, json!([{"sha": "bbb", "commit": {"committer": {"date": "2026-01-05T00:00:00Z"}, "message": "change protocol\nmore"}}]))
            .with_bytes(&raw("bbb", "sync_datahub.py"), b"v2-different")
            .with_bytes(&raw("bbb", "data_status.json"), b"{\"latest_date\":\"2026-01-04\",\"manifest_version\":\"v2\",\"updated_at\":\"2026-01-05T00:00:00+08:00\"}")
            .with_bytes(&raw("bbb", "test_sync_datahub.py"), b"tests")
            .with_bytes(&raw("bbb", "README.md"), b"readme");
        let out = sync_quark(&old, &http, "2026-02-01T00:00:00Z");
        assert!(out.changed);
        assert!(out.flagged);
        assert_eq!(out.new["updated_at"], json!("2026-02-01T00:00:00Z"));
        assert_eq!(out.new["a_stock_quark"]["commit"], json!("bbb"));
        assert_eq!(out.new["a_stock_quark"]["data_latest_date"], json!("2026-01-04"));
        assert!(out.notes.iter().any(|n| n.contains("新 commit") && n.contains("aaa") && n.contains("bbb")));
        assert!(out.notes.iter().any(|n| n.contains("⚠ `sync_datahub.py` 指纹变化")));
        let body = render_body(UpstreamKind::Quark, &out, "2026-02-01T00:00:00Z");
        assert!(body.contains("### ⚠ 需要人工复核"));
        assert!(body.contains("crates/qupstream/src/sync_datahub.rs"));
        assert!(body.contains("不含任何数据文件或二进制"));
    }

    #[test]
    fn wencai_sync_updates_commit_and_files() {
        let old = json!({
            "pywencai_enhanced": {
                "repo": "HeRiki/pywencai-enhanced",
                "commit": "old",
                "files": {"src/pywencai/hexin-v.js": {"sha256": sha256_bytes(b"old-js"), "size": 6}}
            }
        });
        let commit_url = format!("{API}/repos/{WENCAI_REPO}/commits?per_page=1");
        let raw = |rel: &str| format!("https://raw.githubusercontent.com/{WENCAI_REPO}/new/{rel}");
        let http = FakeHttp::new()
            .with_json(&commit_url, json!([{"sha": "new", "commit": {"committer": {"date": "2026-03-01T00:00:00Z"}, "message": "fix token"}}]))
            .with_bytes(&raw("src/pywencai/wencai.py"), b"w")
            .with_bytes(&raw("src/pywencai/hexin-v.js"), b"new-js")
            .with_missing(&raw("src/pywencai/headers.py"))
            .with_missing(&raw("src/pywencai/convert.py"))
            .with_missing(&raw("src/pywencai/hexin-v.bundle.js"));
        let out = sync_wencai(&old, &http, "2026-04-01T00:00:00Z");
        assert!(out.changed);
        assert!(out.flagged, "hexin-v.js is critical");
        assert!(out.notes.iter().any(|n| n.contains("⚠ `src/pywencai/hexin-v.js` 指纹变化")));
        assert!(out.notes.iter().any(|n| n.contains("文件拉取失败：`src/pywencai/headers.py`")));
        assert_eq!(out.new["pywencai_enhanced"]["commit"], json!("new"));
        assert_eq!(out.new["pywencai_enhanced"]["files"]["src/pywencai/hexin-v.js"]["size"], json!(6));
        assert_eq!(out.new["updated_at"], json!("2026-04-01T00:00:00Z"));
        let body = render_body(UpstreamKind::Wencai, &out, "2026-04-01T00:00:00Z");
        assert!(body.contains("## 问财上游自动同步"));
        assert!(body.contains("### ⚠ 需要人工复核"));
    }

    #[test]
    fn ths_sync_detects_api_doc_endpoint_and_asset_changes() {
        let old_sha = sha256_bytes(b"zip-v1");
        let old = json!({
            "ths_trade": {
                "repo": "luffy953/ths-trade",
                "branch": "main",
                "commit": "c1",
                "readme_sha256": sha256_bytes(b"GET /v1/health\nPOST /v1/buy\n"),
                "sdk_sha256": sha256_bytes(b"sdk1"),
                "endpoints": ["GET /v1/health", "POST /v1/buy"],
                "gateway_default_url": "http://127.0.0.1:19312",
                "gateway_distributed_by_author": true
            },
            "thsapi": {
                "repo": "jyApiZx/thsapi",
                "release_tag": "v1.0.0",
                "assets": {"x64": {"name": "thsapi_1.0.0_x64.zip", "url": "https://old/x64.zip", "sha256": old_sha, "size": 10}}
            }
        });
        let commits_url = format!("{API}/repos/{THS_TRADE_REPO}/commits?sha={THS_TRADE_BRANCH}&per_page=1");
        let rel_url = format!("{API}/repos/{THSAPI_REPO}/releases/latest");
        let raw = |rel: &str| format!("https://raw.githubusercontent.com/{THS_TRADE_REPO}/c2/{rel}");
        let new_readme = b"GET /v1/health\nPOST /v1/buy\nPOST /v1/sell\n";
        let http = FakeHttp::new()
            .with_json(&commits_url, json!([{"sha": "c2", "commit": {"committer": {"date": "2026-05-01T00:00:00Z"}, "message": "add sell"}}]))
            .with_bytes(&raw("README.md"), new_readme)
            .with_bytes(&raw("sdk/shipan.py"), b"sdk2")
            .with_json(&rel_url, json!({
                "tag_name": "v1.0.1",
                "published_at": "2026-05-02T00:00:00Z",
                "assets": [
                    {"name": "thsapi_1.0.1_x64.zip", "browser_download_url": "https://dl/x64.zip", "size": 20, "digest": "sha256:abcd"},
                    {"name": "thsapi_1.0.1_x32.zip", "browser_download_url": "https://dl/x32.zip", "size": 21, "digest": "sha256:ef01"},
                    {"name": "other.tar.gz", "browser_download_url": "https://dl/other", "size": 1}
                ]
            }));
        let out = sync_ths(&old, &http, "2026-06-01T00:00:00Z");
        assert!(out.changed);
        assert!(out.flagged);
        assert!(out.notes.iter().any(|n| n.contains("新 commit") && n.contains("c1") && n.contains("c2")));
        assert!(out.notes.iter().any(|n| n.contains("README.md 有变化")));
        assert!(out.notes.iter().any(|n| n.contains("接口列表变化") && n.contains("POST /v1/sell") && n.contains("移除 无")));
        assert!(out.notes.iter().any(|n| n.contains("sdk/shipan.py 有变化")));
        assert!(out.notes.iter().any(|n| n.contains("thsapi 新版本") && n.contains("v1.0.0") && n.contains("v1.0.1")));
        assert!(out.notes.iter().any(|n| n.contains("thsapi x64 资产 sha256 变化")));
        assert_eq!(out.new["ths_trade"]["endpoints"], json!(["GET /v1/health", "POST /v1/buy", "POST /v1/sell"]));
        assert_eq!(out.new["thsapi"]["assets"]["x64"]["sha256"], json!("abcd"));
        assert_eq!(out.new["thsapi"]["assets"]["x64"]["url"], json!("https://dl/x64.zip"));
        assert_eq!(out.new["thsapi"]["assets"]["x32"]["sha256"], json!("ef01"));
        assert_eq!(out.new["updated_at"], json!("2026-06-01T00:00:00Z"));
        let body = render_body(UpstreamKind::Ths, &out, "2026-06-01T00:00:00Z");
        assert!(body.contains("## 同花顺上游自动同步"));
        assert!(body.contains("### ⚠ API 文档 / SDK 变化"));
    }

    #[test]
    fn ths_asset_sha_falls_back_to_download_or_previous() {
        let zip = b"zip-bytes";
        let sha = sha256_bytes(zip);
        let old = json!({
            "thsapi": {
                "release_tag": "v1",
                "assets": {
                    "x64": {"name": "thsapi_1_x64.zip", "url": "https://dl/x64.zip", "sha256": sha, "size": 9},
                    "x32": {"name": "thsapi_0_x32.zip", "url": "https://dl/x32-old.zip", "sha256": "old32", "size": 9}
                }
            }
        });
        let commits_url = format!("{API}/repos/{THS_TRADE_REPO}/commits?sha={THS_TRADE_BRANCH}&per_page=1");
        let rel_url = format!("{API}/repos/{THSAPI_REPO}/releases/latest");
        let http = FakeHttp::new()
            .with_json(&commits_url, json!([{"sha": "c1", "commit": {"committer": {"date": "2026-01-01T00:00:00Z"}, "message": "x"}}]))
            .with_missing(&format!("https://raw.githubusercontent.com/{THS_TRADE_REPO}/c1/README.md"))
            .with_missing(&format!("https://raw.githubusercontent.com/{THS_TRADE_REPO}/c1/sdk/shipan.py"))
            .with_json(&rel_url, json!({
                "tag_name": "v1",
                "published_at": "2026-01-01T00:00:00Z",
                "assets": [
                    {"name": "thsapi_1_x64.zip", "browser_download_url": "https://dl/x64.zip", "size": 9},
                    {"name": "thsapi_1_x32.zip", "browser_download_url": "https://dl/x32.zip", "size": 9}
                ]
            }))
            .with_bytes("https://dl/x32.zip", zip);
        let out = sync_ths(&old, &http, "2026-06-01T00:00:00Z");
        assert_eq!(out.new["thsapi"]["assets"]["x64"]["sha256"], json!(sha), "same name reuses previous sha");
        assert_eq!(out.new["thsapi"]["assets"]["x32"]["sha256"], json!(sha), "changed name downloads and hashes");
    }

    #[test]
    fn manifest_serialization_is_pretty_and_roundtrips() {
        let v = json!({"b": 1, "a": [1, 2], "中文": "值"});
        let s = manifest_to_string(&v);
        assert!(s.ends_with("\n"));
        assert!(s.contains("\"中文\": \"值\""));
        let back: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back, v);
    }

    #[test]
    fn parse_quark_data_status_reads_upstream_fields() {
        let v = json!({
            "first_date": "2011-01-04",
            "latest_date": "2026-12-28",
            "manifest_version": "v2.20261228.180438",
            "file_count": 1493,
            "updated_at": "2026-12-28T18:04:38+08:00",
            "manifest_sha256": "fbc8e23c00000000000000000000000000000000000000000000000000000000"
        });
        let st = parse_quark_data_status(&v);
        assert_eq!(st.latest_date, "2026-12-28");
        assert_eq!(st.manifest_version, "v2.20261228.180438");
        assert_eq!(st.updated_at, "2026-12-28T18:04:38+08:00");
        assert_eq!(st.file_count, 1493);
        assert!(st.manifest_sha256.starts_with("fbc8e23c"));
    }

    #[test]
    fn fetch_quark_data_status_handles_ok_missing_and_garbage() {
        let body = br#"{"latest_date":"2026-12-28","manifest_version":"v2.20261228.180438","updated_at":"2026-12-28T18:04:38+08:00","file_count":1493}"#;
        let http = FakeHttp::new().with_bytes(QUARK_DATA_STATUS_URL, body);
        let st = fetch_quark_data_status(&http).unwrap();
        assert_eq!(st.latest_date, "2026-12-28");
        assert_eq!(st.manifest_version, "v2.20261228.180438");
        assert_eq!(st.file_count, 1493);

        let missing = FakeHttp::new().with_missing(QUARK_DATA_STATUS_URL);
        let err = fetch_quark_data_status(&missing).unwrap_err();
        assert!(err.contains("不存在"), "{err}");

        let garbage = FakeHttp::new().with_bytes(QUARK_DATA_STATUS_URL, b"not json");
        let err = fetch_quark_data_status(&garbage).unwrap_err();
        assert!(err.contains("解析"), "{err}");

        let empty = FakeHttp::new().with_bytes(QUARK_DATA_STATUS_URL, b"{}");
        let err = fetch_quark_data_status(&empty).unwrap_err();
        assert!(err.contains("缺少"), "{err}");
    }
}
