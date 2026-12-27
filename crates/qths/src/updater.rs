//! 上游更新器：
//! - `UPSTREAM.json`：记录 luffy953/ths-trade 最新 commit 与 jyApiZx/thsapi 最新 release tag + 资产 URL + sha256。
//! - [`Updater::check_updates`]：实时查询 GitHub，返回上游最新状态（供 `.github/workflows` 与桌面端使用）。
//! - [`Updater::download_thsapi`]：下载 thsapi x64 zip 到 `<workspace>/.cache/upstream/thsapi/<version>/`，
//!   校验 sha256 后原子解压，不覆盖已安装（`extracted/` 完整）的版本目录。
//!
//! 注意：本模块不会把任何二进制写入 git 仓库；缓存目录位于工作区 `.cache/` 下。

use std::fs::{self, File};
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::audit;
use crate::ThsError;

pub const REPO_THS_TRADE: &str = "luffy953/ths-trade";
pub const REPO_THSAPI: &str = "jyApiZx/thsapi";
pub const UPSTREAM_MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/ybd156/rustquant/main/crates/qths/UPSTREAM.json";
pub const GITHUB_API: &str = "https://api.github.com";

fn default_schema() -> u32 {
    1
}

/// `crates/qths/UPSTREAM.json` 的映射。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamManifest {
    #[serde(default = "default_schema")]
    pub schema: u32,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub ths_trade: Option<ThsTradeCheck>,
    #[serde(default)]
    pub thsapi: Option<ThsApiCheck>,
}

impl UpstreamManifest {
    /// 仓库内置的 `UPSTREAM.json`（编译期嵌入）。
    pub fn bundled() -> Result<Self, ThsError> {
        serde_json::from_str(include_str!("../UPSTREAM.json"))
            .map_err(|e| ThsError::Upstream(format!("内置 UPSTREAM.json 解析失败：{e}")))
    }
}

/// ths-trade 上游状态。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ThsTradeCheck {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub commit_date: Option<String>,
    #[serde(default)]
    pub commit_message: Option<String>,
    #[serde(default)]
    pub readme_sha256: Option<String>,
    #[serde(default)]
    pub sdk_sha256: Option<String>,
    #[serde(default)]
    pub gateway_default_url: Option<String>,
    #[serde(default)]
    pub gateway_distributed_by_author: Option<bool>,
    #[serde(default)]
    pub endpoints: Vec<String>,
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// 单个 release 资产。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ReleaseAsset {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ThsApiAssets {
    #[serde(default)]
    pub x64: Option<ReleaseAsset>,
    #[serde(default)]
    pub x32: Option<ReleaseAsset>,
}

/// thsapi 上游状态。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ThsApiCheck {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub release_tag: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub assets: ThsApiAssets,
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// `check_updates()` 的结果。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateCheck {
    pub checked_at: String,
    pub ths_trade: Option<ThsTradeCheck>,
    pub thsapi: Option<ThsApiCheck>,
    /// 非致命告警（例如 sdk 文件 404）。
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// `download_thsapi()` 的结果。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DownloadOutcome {
    pub version: String,
    pub zip_path: PathBuf,
    pub extracted_dir: PathBuf,
    /// 解压出的文件（相对 extracted_dir 的路径）。
    pub files: Vec<String>,
    /// 被跳过的 zip 条目（路径穿越 / 绝对路径等）。
    #[serde(default)]
    pub skipped: Vec<String>,
    pub bytes: u64,
    pub sha256: String,
    /// 该版本此前已完整下载并解压（本次未覆盖任何文件）。
    pub already_present: bool,
}

/// 可注入的 GitHub 端点（测试用假网关替换）。
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub commits_url: String,
    pub readme_url: String,
    pub sdk_url: String,
    pub release_latest_url: String,
    /// 含 `{tag}` 占位符。
    pub release_tag_url: String,
    pub manifest_url: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            commits_url: format!("{GITHUB_API}/repos/{REPO_THS_TRADE}/commits?per_page=1"),
            readme_url: format!("https://raw.githubusercontent.com/{REPO_THS_TRADE}/main/README.md"),
            sdk_url: format!("https://raw.githubusercontent.com/{REPO_THS_TRADE}/main/sdk/shipan.py"),
            release_latest_url: format!("{GITHUB_API}/repos/{REPO_THSAPI}/releases/latest"),
            release_tag_url: format!("{GITHUB_API}/repos/{REPO_THSAPI}/releases/tags/{{tag}}"),
            manifest_url: UPSTREAM_MANIFEST_URL.to_string(),
        }
    }
}

/// 上游更新器。阻塞式，桌面端请放在后台线程调用。
#[derive(Clone)]
pub struct Updater {
    http: reqwest::blocking::Client,
    endpoints: Endpoints,
    workspace: PathBuf,
}

impl std::fmt::Debug for Updater {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Updater")
            .field("workspace", &self.workspace)
            .field("endpoints", &self.endpoints)
            .finish()
    }
}

impl Updater {
    /// 使用默认 GitHub 端点创建；`workspace` 用于定位 `.cache/upstream/thsapi/`。
    pub fn new(workspace: &Path) -> Result<Self, ThsError> {
        Self::with_endpoints(workspace, Endpoints::default())
    }

    /// 使用自定义端点创建（测试用）。
    pub fn with_endpoints(workspace: &Path, endpoints: Endpoints) -> Result<Self, ThsError> {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .no_proxy()
            .pool_max_idle_per_host(0)
            .user_agent("rustquant-qths/0.1 (+https://github.com/ybd156/rustquant)")
            .build()
            .map_err(|e| ThsError::Upstream(format!("创建 HTTP 客户端失败：{e}")))?;
        Ok(Self {
            http,
            endpoints,
            workspace: workspace.to_path_buf(),
        })
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// thsapi 缓存根目录：`<workspace>/.cache/upstream/thsapi`。
    pub fn thsapi_cache_root(&self) -> PathBuf {
        self.workspace.join(".cache").join("upstream").join("thsapi")
    }

    /// 实时查询上游：
    /// - luffy953/ths-trade 最新 commit（默认分支）、README 与 sdk/shipan.py 的 sha256；
    /// - jyApiZx/thsapi 最新 release tag、发布时间、x64/x32 资产 URL 与 sha256（来自 release `digest`）。
    pub fn check_updates(&self) -> Result<UpdateCheck, ThsError> {
        let checked_at = audit::iso_utc_now();
        let mut warnings = Vec::new();

        // --- ths-trade ---
        let commits = self.get_json(&self.endpoints.commits_url, true)?;
        let first = commits
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| ThsError::Upstream("ths-trade commits 响应为空".to_string()))?;
        let commit = first
            .get("sha")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| ThsError::Upstream("ths-trade commit 缺少 sha".to_string()))?;
        let commit_date = first
            .pointer("/commit/author/date")
            .or_else(|| first.pointer("/commit/committer/date"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let commit_message = first
            .pointer("/commit/message")
            .and_then(|v| v.as_str())
            .map(|s| s.lines().next().unwrap_or("").to_string());

        let readme_sha256 = match self.get_bytes(&self.endpoints.readme_url) {
            Ok(b) => Some(sha256_hex(&b)),
            Err(e) => {
                warnings.push(format!("读取 ths-trade README 失败：{e}"));
                None
            }
        };
        let sdk_sha256 = match self.get_bytes(&self.endpoints.sdk_url) {
            Ok(b) => Some(sha256_hex(&b)),
            Err(e) => {
                warnings.push(format!("读取 ths-trade sdk/shipan.py 失败：{e}"));
                None
            }
        };

        let ths_trade = ThsTradeCheck {
            repo: REPO_THS_TRADE.to_string(),
            branch: Some("main".to_string()),
            commit: Some(commit),
            commit_date,
            commit_message,
            readme_sha256,
            sdk_sha256,
            gateway_default_url: Some(crate::DEFAULT_GATEWAY_URL.to_string()),
            gateway_distributed_by_author: Some(true),
            endpoints: vec![
                "GET /v1/health".into(),
                "POST /v1/buy".into(),
                "POST /v1/sell".into(),
                "POST /v1/cancel".into(),
                "GET /v1/balance".into(),
                "GET /v1/positions".into(),
                "GET /v1/entrusts".into(),
                "GET /v1/deals".into(),
            ],
            checked_at: Some(checked_at.clone()),
            extra: Default::default(),
        };

        // --- thsapi ---
        let release = self.get_json(&self.endpoints.release_latest_url, true)?;
        let thsapi = parse_release(&release, &checked_at)?;

        Ok(UpdateCheck {
            checked_at,
            ths_trade: Some(ths_trade),
            thsapi: Some(thsapi),
            warnings,
        })
    }

    /// 读取仓库当前的 `UPSTREAM.json`（raw.githubusercontent.com，main 分支）。
    pub fn fetch_manifest(&self) -> Result<UpstreamManifest, ThsError> {
        let bytes = self.get_bytes(&self.endpoints.manifest_url)?;
        serde_json::from_slice::<UpstreamManifest>(&bytes)
            .map_err(|e| ThsError::Upstream(format!("远端 UPSTREAM.json 解析失败：{e}")))
    }

    /// 已完整下载并解压的 thsapi 版本列表（新的在前）。
    pub fn downloaded_versions(&self) -> Vec<String> {
        let root = self.thsapi_cache_root();
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(&root) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() && p.join(".complete").is_file() && p.join("extracted").is_dir() {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out.sort_by(|a, b| version_key(b).cmp(&version_key(a)));
        out
    }

    /// 最近一次完整下载的版本。
    pub fn latest_downloaded(&self) -> Option<String> {
        self.downloaded_versions().into_iter().next()
    }

    /// 下载并解压 thsapi x64 压缩包到 `<workspace>/.cache/upstream/thsapi/<version>/`。
    ///
    /// `version` 可带或不带 `v` 前缀（如 `v1.0.7.31` / `1.0.7.31`）。
    /// 流程：按 tag 查 release → 取 x64 资产 URL 与 sha256（优先 release `digest`，缺省回退内置 UPSTREAM.json）
    /// → 下载到 `.part` 临时文件 → 校验 sha256（不符直接删除并报错）→ 改名 → 解压到 `extracted.tmp-<pid>`
    /// → 原子改名为 `extracted` → 写 `.complete` 标记。若该版本 `extracted/` + `.complete` 已存在则直接返回，不覆盖任何文件。
    pub fn download_thsapi(&self, version: &str) -> Result<DownloadOutcome, ThsError> {
        let raw = version.trim();
        let ver = raw.trim_start_matches('v');
        if ver.is_empty()
            || !ver.chars().all(|c| c.is_ascii_digit() || c == '.')
            || ver.starts_with('.')
            || ver.ends_with('.')
        {
            return Err(ThsError::Upstream(format!("非法版本号「{version}」")));
        }
        let tag = format!("v{ver}");
        let dest_root = self.thsapi_cache_root().join(ver);
        let extracted = dest_root.join("extracted");
        let marker = dest_root.join(".complete");
        let zip_path = dest_root.join(format!("thsapi_{ver}_x64.zip"));

        if marker.is_file() && extracted.is_dir() {
            let mut files = Vec::new();
            list_files(&extracted, &extracted, &mut files);
            let meta = fs::read_to_string(&marker).unwrap_or_default();
            let meta_v: Value = serde_json::from_str(&meta).unwrap_or(Value::Null);
            let bytes = meta_v.get("bytes").and_then(|v| v.as_u64()).unwrap_or_else(|| {
                fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0)
            });
            let sha256 = meta_v
                .get("sha256")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            return Ok(DownloadOutcome {
                version: ver.to_string(),
                zip_path,
                extracted_dir: extracted,
                files,
                skipped: Vec::new(),
                bytes,
                sha256,
                already_present: true,
            });
        }

        let url = self
            .endpoints
            .release_tag_url
            .replace("{tag}", &tag);
        let release = self.get_json(&url, true)?;
        let parsed = parse_release(&release, &audit::iso_utc_now())?;
        let assets = parsed.assets;
        let expected_name = format!("thsapi_{ver}_x64.zip");
        let asset = assets
            .x64
            .or_else(|| assets.x32)
            .ok_or_else(|| ThsError::Upstream(format!("release {tag} 未找到 x64 资产")))?;
        if asset.name != expected_name && !asset.name.contains("x64") {
            return Err(ThsError::Upstream(format!(
                "release {tag} 的资产名 {} 与预期 {expected_name} 不符",
                asset.name
            )));
        }
        if asset.url.is_empty() {
            return Err(ThsError::Upstream(format!("release {tag} 资产缺少下载地址")));
        }
        let mut expected_sha = asset.sha256.trim().to_ascii_lowercase();
        if expected_sha.is_empty() {
            // 回退：内置 UPSTREAM.json 中同版本同资产的 sha256
            if let Ok(m) = UpstreamManifest::bundled() {
                if let Some(api) = m.thsapi {
                    let tag_matches = api.release_tag.as_deref().map(|t| t.trim_start_matches('v')) == Some(ver);
                    if tag_matches {
                        if let Some(a) = api.assets.x64 {
                            if a.name == asset.name {
                                expected_sha = a.sha256.trim().to_ascii_lowercase();
                            }
                        }
                    }
                }
            }
        }
        if expected_sha.len() != 64 || !expected_sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ThsError::Upstream(format!(
                "无法获得 {tag} {} 的 sha256（release 无 digest 且 UPSTREAM.json 未记录），拒绝下载",
                asset.name
            )));
        }

        // 下载
        let resp = self
            .http
            .get(&asset.url)
            .send()
            .map_err(|e| ThsError::Upstream(format!("下载 {} 失败：{e}", asset.url)))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ThsError::Upstream(format!(
                "下载 {} 失败：HTTP {}",
                asset.url,
                status.as_u16()
            )));
        }
        let bytes = resp
            .bytes()
            .map_err(|e| ThsError::Upstream(format!("读取下载内容失败：{e}")))?;
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != expected_sha {
            return Err(ThsError::Upstream(format!(
                "sha256 校验失败：期望 {expected_sha}，实际 {actual_sha}；已丢弃下载内容"
            )));
        }

        // 落盘（zip 缓存文件可被替换，不影响已解压使用的文件）
        fs::create_dir_all(&dest_root)
            .map_err(|e| ThsError::Io(format!("创建 {} 失败：{e}", dest_root.display())))?;
        let part = dest_root.join(format!("{}.part", asset.name));
        fs::write(&part, &bytes).map_err(|e| ThsError::Io(format!("写入 {} 失败：{e}", part.display())))?;
        if zip_path.exists() {
            let _ = fs::remove_file(&zip_path);
        }
        fs::rename(&part, &zip_path)
            .map_err(|e| ThsError::Io(format!("重命名 {} 失败：{e}", zip_path.display())))?;

        // 解压到临时目录再原子改名，绝不覆盖已存在的 extracted/
        let tmp_dir = dest_root.join(format!("extracted.tmp-{}", std::process::id()));
        if tmp_dir.exists() {
            let _ = fs::remove_dir_all(&tmp_dir);
        }
        fs::create_dir_all(&tmp_dir).map_err(|e| ThsError::Io(format!("创建 {} 失败：{e}", tmp_dir.display())))?;
        let extract_res = extract_zip(&zip_path, &tmp_dir);
        let (files, skipped) = match extract_res {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                return Err(e);
            }
        };
        if files.is_empty() {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(ThsError::Upstream(format!(
                "{} 解压后没有任何文件（压缩包结构异常）",
                zip_path.display()
            )));
        }

        let mut already_present = false;
        if extracted.exists() {
            // 已存在完整安装目录：保留旧文件，不覆盖（可能正被使用）；仅在无标记时清理残留
            if marker.is_file() {
                already_present = true;
                let _ = fs::remove_dir_all(&tmp_dir);
            } else {
                fs::remove_dir_all(&extracted).map_err(|e| {
                    ThsError::Io(format!("清理不完整目录 {} 失败：{e}", extracted.display()))
                })?;
                fs::rename(&tmp_dir, &extracted)
                    .map_err(|e| ThsError::Io(format!("解压目录改名失败：{e}")))?;
            }
        } else {
            fs::rename(&tmp_dir, &extracted)
                .map_err(|e| ThsError::Io(format!("解压目录改名失败：{e}")))?;
        }

        let meta = serde_json::json!({
            "version": ver,
            "tag": tag,
            "asset": asset.name,
            "url": asset.url,
            "sha256": actual_sha,
            "bytes": bytes.len(),
            "files": files,
            "extracted_at": audit::iso_utc_now(),
            "note": "请用 extracted/xdDemo.exe 登录一次同花顺券商，再配合 luffy953/ths-trade 网关使用"
        });
        if !already_present {
            fs::write(&marker, serde_json::to_string_pretty(&meta).unwrap_or_default())
                .map_err(|e| ThsError::Io(format!("写入 {} 失败：{e}", marker.display())))?;
        }

        Ok(DownloadOutcome {
            version: ver.to_string(),
            zip_path,
            extracted_dir: extracted,
            files,
            skipped,
            bytes: bytes.len() as u64,
            sha256: actual_sha,
            already_present,
        })
    }

    // ---------- HTTP helpers ----------

    fn get_bytes(&self, url: &str) -> Result<Vec<u8>, ThsError> {
        let resp = self
            .http
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .map_err(|e| ThsError::Upstream(format!("GET {url} 失败：{e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(ThsError::Upstream(format!("GET {url} 返回 HTTP {}", status.as_u16())));
        }
        let b = resp
            .bytes()
            .map_err(|e| ThsError::Upstream(format!("读取 {url} 响应失败：{e}")))?;
        Ok(b.to_vec())
    }

    fn get_json(&self, url: &str, github_api: bool) -> Result<Value, ThsError> {
        let mut req = self.http.get(url).header("Accept", "application/vnd.github+json");
        if github_api {
            req = req.header("X-GitHub-Api-Version", "2022-11-28");
        }
        if let Ok(token) = std::env::var("GITHUB_TOKEN") {
            if !token.trim().is_empty() {
                req = req.header("Authorization", format!("Bearer {}", token.trim()));
            }
        }
        let resp = req
            .send()
            .map_err(|e| ThsError::Upstream(format!("GET {url} 失败：{e}（底层原因：{}）", err_chain(&e))))?;
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        if !status.is_success() {
            let snippet: String = text.chars().take(160).collect();
            return Err(ThsError::Upstream(format!(
                "GET {url} 返回 HTTP {}：{snippet}",
                status.as_u16()
            )));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| ThsError::Upstream(format!("GET {url} 响应不是合法 JSON：{e}")))
    }
}

/// 拼接错误源的完整因果链，便于定位连接重置/超时等底层原因。
fn err_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        s.push_str(" <- ");
        s.push_str(&c.to_string());
        cur = c.source();
    }
    s
}

/// 解析 GitHub release JSON。
fn parse_release(v: &Value, checked_at: &str) -> Result<ThsApiCheck, ThsError> {
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ThsError::Upstream("release 响应缺少 tag_name".to_string()))?
        .to_string();
    let published_at = v
        .get("published_at")
        .or_else(|| v.get("created_at"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let mut x64: Option<ReleaseAsset> = None;
    let mut x32: Option<ReleaseAsset> = None;
    if let Some(arr) = v.get("assets").and_then(|a| a.as_array()) {
        for a in arr {
            let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".zip") {
                continue;
            }
            let url = a
                .get("browser_download_url")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let size = a.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
            let sha256 = a
                .get("digest")
                .and_then(|x| x.as_str())
                .map(|d| d.trim().trim_start_matches("sha256:").to_ascii_lowercase())
                .filter(|d| d.len() == 64 && d.chars().all(|c| c.is_ascii_hexdigit()))
                .unwrap_or_default();
            let asset = ReleaseAsset { name, url, sha256, size };
            if lower.contains("x64") || lower.contains("amd64") || lower.contains("win64") {
                if x64.is_none() {
                    x64 = Some(asset);
                }
            } else if lower.contains("x32") || lower.contains("x86") || lower.contains("win32") {
                if x32.is_none() {
                    x32 = Some(asset);
                }
            }
        }
    }
    Ok(ThsApiCheck {
        repo: REPO_THSAPI.to_string(),
        release_tag: Some(tag),
        published_at,
        assets: ThsApiAssets { x64, x32 },
        checked_at: Some(checked_at.to_string()),
        extra: Default::default(),
    })
}

/// 解压 zip 到 `dest`（必须已存在）。返回（已解压文件相对路径列表，被跳过条目）。
pub fn extract_zip(zip_path: &Path, dest: &Path) -> Result<(Vec<String>, Vec<String>), ThsError> {
    let file = File::open(zip_path).map_err(|e| ThsError::Io(format!("打开 {} 失败：{e}", zip_path.display())))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| ThsError::Upstream(format!("读取 zip {} 失败：{e}", zip_path.display())))?;
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| ThsError::Upstream(format!("读取 zip 条目 #{i} 失败：{e}")))?;
        let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            skipped.push(entry.name().to_string());
            continue;
        };
        let out_path = dest.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| ThsError::Io(format!("创建目录 {} 失败：{e}", out_path.display())))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ThsError::Io(format!("创建目录 {} 失败：{e}", parent.display())))?;
        }
        let mut out = File::create(&out_path)
            .map_err(|e| ThsError::Io(format!("创建 {} 失败：{e}", out_path.display())))?;
        io::copy(&mut entry, &mut out)
            .map_err(|e| ThsError::Io(format!("解压 {} 失败：{e}", out_path.display())))?;
        files.push(rel.to_string_lossy().replace('\\', "/"));
    }
    files.sort();
    Ok((files, skipped))
}

/// 递归列出目录内文件（相对 `base` 的 `/` 分隔路径）。
fn list_files(dir: &Path, base: &Path, out: &mut Vec<String>) {
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                list_files(&p, base, out);
            } else if let Ok(rel) = p.strip_prefix(base) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
}

fn version_key(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split('.')
        .map(|p| p.parse::<u64>().unwrap_or(0))
        .collect()
}

/// 计算字节的 sha256（小写 hex）。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 构造一个只含 `thsapi.dll` / `xdDemo.exe` 的最小 zip（测试用）。
pub fn make_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut zw = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zw.start_file(*name, opts).unwrap();
        zw.write_all(data).unwrap();
    }
    zw.finish().unwrap().into_inner()
}

/// 把 `Check` 与现有 `UPSTREAM.json` 对比，返回变化描述（供工作流 / PR 描述使用）。
pub fn diff_manifest(old: &UpstreamManifest, new: &UpstreamManifest) -> Vec<String> {
    let mut changes = Vec::new();
    if let (Some(o), Some(n)) = (&old.ths_trade, &new.ths_trade) {
        if o.commit != n.commit {
            changes.push(format!(
                "ths-trade commit: {} -> {}",
                o.commit.as_deref().unwrap_or("(none)"),
                n.commit.as_deref().unwrap_or("(none)")
            ));
        }
        if o.readme_sha256 != n.readme_sha256 {
            changes.push("ths-trade README.md 内容变化（接口文档可能更新，请核对 qths/src/client.rs）".to_string());
        }
        if o.sdk_sha256 != n.sdk_sha256 {
            changes.push("ths-trade sdk/shipan.py 内容变化（请求/响应字段可能更新）".to_string());
        }
    }
    if let (Some(o), Some(n)) = (&old.thsapi, &new.thsapi) {
        if o.release_tag != n.release_tag {
            changes.push(format!(
                "thsapi release: {} -> {}",
                o.release_tag.as_deref().unwrap_or("(none)"),
                n.release_tag.as_deref().unwrap_or("(none)")
            ));
        }
        let ox = o.assets.x64.as_ref();
        let nx = n.assets.x64.as_ref();
        if ox.map(|a| &a.sha256) != nx.map(|a| &a.sha256) {
            changes.push(format!(
                "thsapi x64 sha256: {} -> {}",
                ox.map(|a| a.sha256.as_str()).unwrap_or("(none)"),
                nx.map(|a| a.sha256.as_str()).unwrap_or("(none)")
            ));
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    type Handler = Box<dyn Fn(&str) -> (u16, Vec<u8>, String) + Send + Sync>;

    struct FakeServer {
        base: String,
        shutdown: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        hits: Arc<Mutex<Vec<String>>>,
    }

    impl FakeServer {
        fn start(handler: Handler) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let hits = Arc::new(Mutex::new(Vec::new()));
            let sd = shutdown.clone();
            let h = hits.clone();
            let handler: Arc<dyn Fn(&str) -> (u16, Vec<u8>, String) + Send + Sync> = Arc::from(handler);
            let handle = std::thread::spawn(move || {
                while !sd.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // 每个连接独立线程处理：避免 keep-alive/并发请求被单线程串行阻塞
                            let h = h.clone();
                            let handler = handler.clone();
                            std::thread::spawn(move || {
                                let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(10_000)));
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
                                if let Some(path) = read_path(&mut stream) {
                                    h.lock().unwrap().push(path.clone());
                                    let (status, body, ctype) = handler(&path);
                                    let head = format!(
                                        "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = stream.write_all(head.as_bytes());
                                    let _ = stream.write_all(&body);
                                    let _ = stream.flush();
                                }
                            });
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(3));
                        }
                        // Windows 非阻塞 accept 可能因对端已关闭返回 WSAECONNRESET，不能因此退出整个服务线程
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
            });
            Self { base, shutdown, handle: Some(handle), hits }
        }

        fn hits(&self) -> Vec<String> {
            self.hits.lock().unwrap().clone()
        }
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn read_path(stream: &mut TcpStream) -> Option<String> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => return None,
            }
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 32_768 {
                break;
            }
        }
        let head = String::from_utf8_lossy(&buf).to_string();
        let path = head.lines().next()?.split_whitespace().nth(1)?.to_string();
        Some(path)
    }

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_ws() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("qths_up_{}_{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn endpoints(base: &str) -> Endpoints {
        Endpoints {
            commits_url: format!("{base}/commits"),
            readme_url: format!("{base}/raw/README.md"),
            sdk_url: format!("{base}/raw/shipan.py"),
            release_latest_url: format!("{base}/releases/latest"),
            release_tag_url: format!("{base}/releases/tags/{{tag}}"),
            manifest_url: format!("{base}/raw/UPSTREAM.json"),
        }
    }

    #[test]
    fn bundled_manifest_is_valid() {
        let m = UpstreamManifest::bundled().unwrap();
        assert_eq!(m.schema, 1);
        let t = m.ths_trade.unwrap();
        assert_eq!(t.repo, "luffy953/ths-trade");
        assert_eq!(t.commit.as_deref().map(|c| c.len()), Some(40));
        assert_eq!(t.gateway_default_url.as_deref(), Some("http://127.0.0.1:19312"));
        let a = m.thsapi.unwrap();
        assert_eq!(a.repo, "jyApiZx/thsapi");
        let tag = a.release_tag.unwrap();
        assert!(tag.starts_with('v'));
        let x64 = a.assets.x64.as_ref().unwrap();
        assert_eq!(x64.sha256.len(), 64);
        assert!(x64.name.contains("x64"));
        assert!(x64.url.contains("/releases/download/"));
        assert!(a.assets.x32.is_some());
    }

    #[test]
    fn check_updates_against_fake_github() {
        // CI 的 Windows runner 上 loopback 偶发连接重置（error sending request），整段重试
        let mut last = String::new();
        for attempt in 1..=3 {
            match run_check_updates_against_fake_github() {
                Ok(()) => return,
                Err(e) => {
                    eprintln!("check_updates_against_fake_github 第 {attempt} 次失败：{e}");
                    last = e;
                }
            }
        }
        panic!("check_updates_against_fake_github 连续 3 次失败：{last}");
    }

    fn run_check_updates_against_fake_github() -> Result<(), String> {
        let readme = b"# ths-trade readme".to_vec();
        let sdk = b"print('sdk')".to_vec();
        let readme_sha = sha256_hex(&readme);
        let sdk_sha = sha256_hex(&sdk);
        let r1 = readme.clone();
        let r2 = sdk.clone();
        let gw = FakeServer::start(Box::new(move |path| match path {
            "/commits" => (
                200,
                json!([{
                    "sha": "acb783b1ae7ddc40c5e6c68fdfe212fbbc811a5a",
                    "commit": {"author": {"date": "2026-09-29T12:40:13Z"}, "message": "Initial commit\n\ndetails"}
                }])
                .to_string()
                .into_bytes(),
                "application/json".to_string(),
            ),
            "/raw/README.md" => (200, r1.clone(), "text/plain".to_string()),
            "/raw/shipan.py" => (200, r2.clone(), "text/plain".to_string()),
            "/releases/latest" => (
                200,
                json!({
                    "tag_name": "v1.0.7.31",
                    "published_at": "2026-12-03T11:02:35Z",
                    "assets": [
                        {"name": "thsapi_1.0.7.31_x64.zip", "browser_download_url": "https://example.invalid/x64.zip", "size": 17165964, "digest": "sha256:968fc483d5417c50f9c5ef8c9ac1165298613aaa679da87ac34b4d557e8b3f85"},
                        {"name": "thsapi_1.0.7.31_x32.zip", "browser_download_url": "https://example.invalid/x32.zip", "size": 17170979, "digest": "sha256:1044230b5430fe70ac5e7fa2f87bfed52eb5287fe97cbff4bc0da957beb349b8"},
                        {"name": "thsapi-1.0.7.31-py3-none-any.whl", "browser_download_url": "https://example.invalid/a.whl", "size": 1}
                    ]
                })
                .to_string()
                .into_bytes(),
                "application/json".to_string(),
            ),
            _ => (404, b"not found".to_vec(), "text/plain".to_string()),
        }));
        let ws = temp_ws();
        let up = Updater::with_endpoints(&ws, endpoints(&gw.base)).map_err(|e| format!("{e:?}"))?;
        let c = up.check_updates().map_err(|e| format!("check_updates: {e:?}"))?;
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        let t = c.ths_trade.unwrap();
        assert_eq!(t.commit.as_deref(), Some("acb783b1ae7ddc40c5e6c68fdfe212fbbc811a5a"));
        assert_eq!(t.commit_message.as_deref(), Some("Initial commit"));
        assert_eq!(t.readme_sha256.as_deref(), Some(readme_sha.as_str()));
        assert_eq!(t.sdk_sha256.as_deref(), Some(sdk_sha.as_str()));
        let a = c.thsapi.unwrap();
        assert_eq!(a.release_tag.as_deref(), Some("v1.0.7.31"));
        let x64 = a.assets.x64.as_ref().unwrap();
        assert_eq!(x64.name, "thsapi_1.0.7.31_x64.zip");
        assert_eq!(x64.sha256, "968fc483d5417c50f9c5ef8c9ac1165298613aaa679da87ac34b4d557e8b3f85");
        assert_eq!(a.assets.x32.as_ref().unwrap().sha256.len(), 64);
        // diff：commit 与 README 指纹变化应被报告；相同清单无变化
        let bundled = UpstreamManifest::bundled().unwrap();
        let mut newm = bundled.clone();
        newm.ths_trade = Some(t);
        newm.thsapi = Some(a);
        let mut oldm = newm.clone();
        if let Some(t) = oldm.ths_trade.as_mut() {
            t.commit = Some("0000000000000000000000000000000000000000".to_string());
            t.readme_sha256 = Some("deadbeef".to_string());
        }
        let d = diff_manifest(&oldm, &newm);
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(d.iter().any(|s| s.contains("commit")), "{d:?}");
        assert!(d.iter().any(|s| s.contains("README")), "{d:?}");
        assert!(diff_manifest(&newm, &newm).is_empty());
        let _ = fs::remove_dir_all(&ws);
        Ok(())
    }

    fn release_json(tag: &str, asset_url: &str, sha: &str) -> String {
        json!({
            "tag_name": tag,
            "published_at": "2026-12-03T11:02:35Z",
            "assets": [{
                "name": format!("thsapi_{}_x64.zip", tag.trim_start_matches('v')),
                "browser_download_url": asset_url,
                "size": 100,
                "digest": format!("sha256:{sha}")
            }]
        })
        .to_string()
    }

    #[test]
    fn download_thsapi_verifies_extracts_and_never_overwrites() {
        let zip_bytes = make_test_zip(&[("thsapi.dll", b"dll-bytes-v1".as_slice()), ("xdDemo.exe", b"exe".as_slice())]);
        let sha = sha256_hex(&zip_bytes);
        let sha_h = sha.clone();
        let z1 = zip_bytes.clone();
        let gw = {
            let base_slot = Arc::new(Mutex::new(String::new()));
            let slot = base_slot.clone();
            let server = FakeServer::start(Box::new(move |path| {
                let base = slot.lock().unwrap().clone();
                if path == "/releases/tags/v1.0.7.31" {
                    (200, release_json("v1.0.7.31", &format!("{base}/dl/thsapi_1.0.7.31_x64.zip"), &sha_h).into_bytes(), "application/json".to_string())
                } else if path == "/dl/thsapi_1.0.7.31_x64.zip" {
                    (200, z1.clone(), "application/zip".to_string())
                } else {
                    (404, b"nf".to_vec(), "text/plain".to_string())
                }
            }));
            *base_slot.lock().unwrap() = server.base.clone();
            server
        };
        let ws = temp_ws();
        let up = Updater::with_endpoints(&ws, endpoints(&gw.base)).unwrap();

        let out = up.download_thsapi("v1.0.7.31").unwrap();
        assert!(!out.already_present);
        assert_eq!(out.version, "1.0.7.31");
        assert_eq!(out.sha256, sha);
        assert_eq!(out.bytes, zip_bytes.len() as u64);
        assert_eq!(out.files, vec!["thsapi.dll".to_string(), "xdDemo.exe".to_string()]);
        assert!(out.skipped.is_empty());
        let root = ws.join(".cache").join("upstream").join("thsapi").join("1.0.7.31");
        assert_eq!(out.zip_path, root.join("thsapi_1.0.7.31_x64.zip"));
        assert_eq!(out.extracted_dir, root.join("extracted"));
        assert!(out.zip_path.is_file());
        assert!(root.join(".complete").is_file());
        assert_eq!(fs::read(root.join("extracted").join("thsapi.dll")).unwrap(), b"dll-bytes-v1");
        assert_eq!(up.downloaded_versions(), vec!["1.0.7.31".to_string()]);
        assert_eq!(up.latest_downloaded().as_deref(), Some("1.0.7.31"));

        // 模拟正在使用：改动已解压文件后再次下载同版本，不得覆盖
        fs::write(root.join("extracted").join("thsapi.dll"), b"in-use-modified").unwrap();
        let hits_before = gw.hits().len();
        let out2 = up.download_thsapi("1.0.7.31").unwrap();
        assert!(out2.already_present);
        assert_eq!(out2.sha256, sha);
        assert_eq!(fs::read(root.join("extracted").join("thsapi.dll")).unwrap(), b"in-use-modified");
        assert_eq!(gw.hits().len(), hits_before, "已存在时不应再访问网络");
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn download_thsapi_rejects_sha_mismatch() {
        let zip_bytes = make_test_zip(&[("thsapi.dll", b"real".as_slice())]);
        let bad_sha = "0".repeat(64);
        let bad_sha_h = bad_sha.clone();
        let gw = {
            let base_slot = Arc::new(Mutex::new(String::new()));
            let slot = base_slot.clone();
            let z1 = zip_bytes.clone();
            let server = FakeServer::start(Box::new(move |path| {
                let base = slot.lock().unwrap().clone();
                if path == "/releases/tags/v1.0.7.31" {
                    (200, release_json("v1.0.7.31", &format!("{base}/dl/x.zip"), &bad_sha_h).into_bytes(), "application/json".to_string())
                } else if path == "/dl/x.zip" {
                    (200, z1.clone(), "application/zip".to_string())
                } else {
                    (404, b"nf".to_vec(), "text/plain".to_string())
                }
            }));
            *base_slot.lock().unwrap() = server.base.clone();
            server
        };
        let ws = temp_ws();
        let up = Updater::with_endpoints(&ws, endpoints(&gw.base)).unwrap();
        let e = up.download_thsapi("1.0.7.31").unwrap_err();
        assert!(matches!(&e, ThsError::Upstream(_)) && e.to_string().contains("sha256 校验失败"), "{e}");
        let root = ws.join(".cache").join("upstream").join("thsapi").join("1.0.7.31");
        assert!(!root.join("extracted").exists());
        assert!(!root.join(".complete").exists());
        assert!(!root.join("thsapi_1.0.7.31_x64.zip").exists());
        assert!(up.downloaded_versions().is_empty());
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn download_thsapi_skips_path_traversal() {
        let zip_bytes = make_test_zip(&[("../evil.txt", b"bad".as_slice()), ("thsapi.dll", b"ok".as_slice())]);
        let sha = sha256_hex(&zip_bytes);
        let gw = {
            let base_slot = Arc::new(Mutex::new(String::new()));
            let slot = base_slot.clone();
            let z1 = zip_bytes.clone();
            let server = FakeServer::start(Box::new(move |path| {
                let base = slot.lock().unwrap().clone();
                if path == "/releases/tags/v1.0.7.31" {
                    (200, release_json("v1.0.7.31", &format!("{base}/dl/x.zip"), &sha).into_bytes(), "application/json".to_string())
                } else if path == "/dl/x.zip" {
                    (200, z1.clone(), "application/zip".to_string())
                } else {
                    (404, b"nf".to_vec(), "text/plain".to_string())
                }
            }));
            *base_slot.lock().unwrap() = server.base.clone();
            server
        };
        let ws = temp_ws();
        let up = Updater::with_endpoints(&ws, endpoints(&gw.base)).unwrap();
        let out = up.download_thsapi("1.0.7.31").unwrap();
        assert_eq!(out.files, vec!["thsapi.dll".to_string()]);
        assert_eq!(out.skipped.len(), 1);
        let root = ws.join(".cache").join("upstream").join("thsapi").join("1.0.7.31");
        assert!(!root.join("evil.txt").exists());
        assert!(!root.parent().unwrap().join("evil.txt").exists());
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn download_thsapi_rejects_bad_version() {
        let ws = temp_ws();
        let up = Updater::with_endpoints(&ws, endpoints("http://127.0.0.1:1")).unwrap();
        assert!(up.download_thsapi("").is_err());
        assert!(up.download_thsapi("../x").is_err());
        assert!(up.download_thsapi("1.0.").is_err());
        let _ = fs::remove_dir_all(&ws);
    }
}
