//! 数据包下载与更新：从 GitHub 单独的 `data-latest` Release 增量下载有变化的分卷并解压到本地工作区。
//!
//! 数据 Release 只保留最新一份（由 `scripts/publish_data_release.py` 发布/清理），资产包括
//! `rustquant-data-manifest.json` 与若干按「数据集/周期」内容寻址的 `rustquant-data-<组>-<摘要>.zip`
//! 分卷（每个 <2GiB）。程序对比本地已安装 manifest 与远端 manifest，只下载新增/变化/缺文件的分卷，
//! 校验 SHA-256 后解压，并删除已下线的旧文件；全部完成后写入 `.cache/db/.data_release_manifest.json`、
//! `.cache/db/.data_release_version` 与数据根 `.db_only` 标记。
//! 环境变量：`RUSTQUANT_DATA_CHECK=0` 跳过启动检查；`RUSTQUANT_DATA_API_URL` 覆盖 Release API 地址（测试用）。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use eframe::egui;
use egui::RichText;
use sha2::{Digest, Sha256};

use crate::theme::*;

const DATA_TAG: &str = "data-latest";
const MANIFEST_ASSET: &str = "rustquant-data-manifest.json";
const API_URL: &str = "https://api.github.com/repos/ybd156/rustquant/releases/tags/data-latest";

fn api_url() -> String {
    std::env::var("RUSTQUANT_DATA_API_URL").unwrap_or_else(|_| API_URL.to_string())
}

#[derive(Clone, Debug)]
pub struct DataPart {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    /// `workspace` | `workspace_parent` | `data_root`
    pub dest: String,
    /// 逻辑分组键（如 `db/stock_1m/2026-12`），v1 manifest 为空。
    pub group: String,
    /// 组内容摘要（决定分卷名），v1 manifest 为空。
    pub content_sha: String,
    /// 该分卷包含的归档内相对路径（相对 dest 根），用于检查本地文件是否齐全和清理旧文件。
    pub files: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct DataRelease {
    pub version: String,
    pub raw_version: Option<String>,
    pub parts: Vec<DataPart>,
    /// 原始 manifest 文本，安装成功后原样保存为本地 manifest。
    pub manifest_json: String,
}

impl DataRelease {
    pub fn total_size(&self) -> u64 {
        self.parts.iter().map(|p| p.size).sum()
    }
}

#[derive(Clone)]
enum Phase {
    Idle,
    Checking,
    NoRelease,
    UpToDate { version: String },
    Available { version: String, parts: usize, changed: usize, total: u64, remove: usize },
    Downloading { version: String, part: usize, parts: usize, got: u64, part_total: u64 },
    Extracting { version: String, part: usize, parts: usize },
    Done { version: String },
    Error { msg: String },
}

struct State {
    phase: Phase,
    available: Option<DataRelease>,
    ctx: Option<egui::Context>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        Mutex::new(State {
            phase: Phase::Idle,
            available: None,
            ctx: None,
        })
    })
}

fn repaint(ctx: &egui::Context) {
    ctx.request_repaint();
}

fn set_phase(ctx: &egui::Context, phase: Phase) {
    if let Ok(mut s) = state().lock() {
        s.phase = phase;
    }
    repaint(ctx);
}

fn db_dir() -> PathBuf {
    qdata::db::default_db_path()
}

fn workspace_dir() -> PathBuf {
    qcore::workspace_root().unwrap_or_else(|| PathBuf::from("."))
}

fn version_file() -> PathBuf {
    db_dir().join(".data_release_version")
}

fn local_version() -> Option<String> {
    fs::read_to_string(version_file())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn local_manifest_path() -> PathBuf {
    db_dir().join(".data_release_manifest.json")
}

/// 读取本地已安装的 manifest；不存在或解析失败时视为没有本地记录（首次安装/全量修复）。
fn load_local_manifest() -> Option<DataRelease> {
    let text = fs::read_to_string(local_manifest_path()).ok()?;
    parse_manifest(&text, &|_| Some(String::new())).ok()
}

fn persist_local_state(rel: &DataRelease) -> Result<(), String> {
    let db = db_dir();
    fs::create_dir_all(&db).map_err(|e| format!("创建工作区库目录失败：{e}"))?;
    fs::write(version_file(), format!("{}\n", rel.version)).map_err(|e| format!("写入数据版本失败：{e}"))?;
    fs::write(local_manifest_path(), &rel.manifest_json)
        .map_err(|e| format!("写入本地数据 manifest 失败：{e}"))?;
    Ok(())
}

/// 归档内相对路径必须是安全的普通相对路径（禁止绝对路径、`..`、反斜杠、盘符）。
fn safe_rel_path(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel.contains('\\')
        && !rel.contains(':')
        && rel.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UpdatePlan {
    /// 需要下载的远端分卷下标（新增、内容变化或本地文件缺失）。
    download: Vec<usize>,
    /// 需要清理的本地旧文件 (dest, 相对路径)。
    remove_files: Vec<(String, String)>,
}

impl UpdatePlan {
    fn is_empty(&self) -> bool {
        self.download.is_empty() && self.remove_files.is_empty()
    }

    fn download_bytes(&self, rel: &DataRelease) -> u64 {
        self.download.iter().map(|&i| rel.parts[i].size).sum()
    }
}

/// 启动时调用：若开启检查则后台查询 data-latest 是否有更新（不自动下载，由用户点击）。
pub fn init(ctx: &egui::Context) {
    if let Ok(mut s) = state().lock() {
        s.ctx = Some(ctx.clone());
    }
    if std::env::var("RUSTQUANT_DATA_CHECK").map(|v| v == "0").unwrap_or(false) {
        return;
    }
    spawn_check(ctx.clone());
}

fn spawn_check(ctx: egui::Context) {
    {
        let mut s = match state().lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if matches!(
            s.phase,
            Phase::Checking | Phase::Downloading { .. } | Phase::Extracting { .. }
        ) {
            return;
        }
        s.phase = Phase::Checking;
    }
    repaint(&ctx);
    thread::spawn(move || match fetch_release() {
        Ok(None) => set_phase(&ctx, Phase::NoRelease),
        Ok(Some(rel)) => {
            let workspace = workspace_dir();
            let local = load_local_manifest();
            let plan = plan_update(local.as_ref(), &rel, &workspace);
            if plan.is_empty() {
                // 分卷与文件都没有变化（或仅 manifest 版本号更新）：登记为最新，不重新下载。
                if local_version().as_deref() != Some(rel.version.as_str()) {
                    if let Err(e) = persist_local_state(&rel) {
                        set_phase(&ctx, Phase::Error { msg: format!("保存数据版本失败：{e}") });
                        return;
                    }
                }
                set_phase(&ctx, Phase::UpToDate { version: rel.version.clone() });
                return;
            }
            let phase = Phase::Available {
                version: rel.version.clone(),
                parts: rel.parts.len(),
                changed: plan.download.len(),
                total: plan.download_bytes(&rel),
                remove: plan.remove_files.len(),
            };
            if let Ok(mut s) = state().lock() {
                s.available = Some(rel);
                s.phase = phase;
            }
            repaint(&ctx);
        }
        Err(e) => set_phase(&ctx, Phase::Error { msg: format!("检查数据更新失败：{e}") }),
    });
}

fn http_client(timeout_secs: u64) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(format!("rustquant-desktop/{}", crate::updater::current_tag()))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| e.to_string())
}

/// 解析 manifest 文本（纯函数，便于单测）。`asset_url` 提供资产名 → 下载地址映射。
fn parse_manifest(text: &str, asset_url: &dyn Fn(&str) -> Option<String>) -> Result<DataRelease, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("manifest 不是有效 JSON：{e}"))?;
    let schema = v.get("schema").and_then(|x| x.as_str()).unwrap_or("");
    if schema != "rustquant.data_release.v1" && schema != "rustquant.data_release.v2" {
        return Err(format!("不支持的 manifest schema：{schema}"));
    }
    let version = v
        .get("version")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "manifest 缺少 version".to_string())?;
    let raw_version = v
        .get("raw_version")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let parts_v = v
        .get("parts")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "manifest 缺少 parts".to_string())?;
    if parts_v.is_empty() {
        return Err("manifest parts 为空".into());
    }
    let mut parts = Vec::new();
    for p in parts_v {
        let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(format!("manifest 分卷名不合法：{name}"));
        }
        let url = asset_url(&name).ok_or_else(|| format!("数据 Release 缺少分卷资产 {name}"))?;
        let size = p.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
        let sha256 = p
            .get("sha256")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let dest = p.get("dest").and_then(|x| x.as_str()).unwrap_or("workspace").to_string();
        if !matches!(dest.as_str(), "workspace" | "workspace_parent" | "data_root") {
            return Err(format!("manifest 分卷 {name} 的 dest 不支持：{dest}"));
        }
        let group = p.get("group").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let content_sha = p
            .get("content_sha")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let mut files = Vec::new();
        if let Some(arr) = p.get("files").and_then(|x| x.as_array()) {
            for f in arr {
                let rel = f.as_str().unwrap_or("").to_string();
                if !safe_rel_path(&rel) {
                    return Err(format!("manifest 分卷 {name} 含非法文件路径：{rel}"));
                }
                files.push(rel);
            }
        }
        if schema == "rustquant.data_release.v2" && files.is_empty() {
            return Err(format!("manifest 分卷 {name} 缺少 files 列表"));
        }
        parts.push(DataPart { name, url, size, sha256, dest, group, content_sha, files });
    }
    Ok(DataRelease { version, raw_version, parts, manifest_json: text.to_string() })
}

fn part_files_exist(part: &DataPart, workspace: &Path) -> bool {
    if part.files.is_empty() {
        return false;
    }
    let base = dest_dir(&part.dest, workspace);
    part.files.iter().all(|f| safe_rel_path(f) && base.join(f).is_file())
}

/// 计算增量更新计划（纯函数，便于单测）：
/// - 分卷名内容寻址：本地 manifest 已有同名分卷且文件齐全 → 跳过下载；
/// - 新组、内容变化（名字/摘要不同）或本地文件缺失 → 只下载这些分卷；
/// - 本地 manifest 有、远端 manifest 不再包含的文件 → 解压完成后清理。
fn plan_update(local: Option<&DataRelease>, remote: &DataRelease, workspace: &Path) -> UpdatePlan {
    let mut plan = UpdatePlan::default();
    let Some(local) = local else {
        plan.download = (0..remote.parts.len()).collect();
        return plan;
    };
    let local_by_name: HashMap<&str, &DataPart> =
        local.parts.iter().map(|p| (p.name.as_str(), p)).collect();
    for (idx, part) in remote.parts.iter().enumerate() {
        let reusable = local_by_name
            .get(part.name.as_str())
            .map(|old| {
                old.dest == part.dest
                    && old.sha256.eq_ignore_ascii_case(&part.sha256)
                    && part_files_exist(old, workspace)
            })
            .unwrap_or(false);
        if !reusable {
            plan.download.push(idx);
        }
    }
    let remote_files: HashSet<(&str, &str)> = remote
        .parts
        .iter()
        .flat_map(|p| p.files.iter().map(move |f| (p.dest.as_str(), f.as_str())))
        .collect();
    for p in &local.parts {
        for f in &p.files {
            if safe_rel_path(f) && !remote_files.contains(&(p.dest.as_str(), f.as_str())) {
                plan.remove_files.push((p.dest.clone(), f.clone()));
            }
        }
    }
    plan.remove_files.sort();
    plan.remove_files.dedup();
    plan
}

/// 解压全部变化分卷后，删除已下线的旧文件（仅限 dest 根目录内的安全相对路径）。
fn remove_obsolete_files(plan: &UpdatePlan, workspace: &Path) -> Result<usize, String> {
    let mut removed = 0usize;
    for (dest, arc) in &plan.remove_files {
        if !safe_rel_path(arc) {
            continue;
        }
        let path = dest_dir(dest, workspace).join(arc);
        if path.is_file() {
            fs::remove_file(&path).map_err(|e| format!("清理旧数据文件 {arc} 失败：{e}"))?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn fetch_release() -> Result<Option<DataRelease>, String> {
    let client = http_client(30)?;
    let resp = client
        .get(api_url())
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|e| e.to_string())?;
    if resp.status().as_u16() == 404 {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(format!("GitHub API HTTP {}", resp.status()));
    }
    let v: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
    let assets = v.get("assets").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let url_of = |name: &str| -> Option<String> {
        assets.iter().find_map(|a| {
            if a.get("name").and_then(|n| n.as_str()) == Some(name) {
                a.get("browser_download_url").and_then(|u| u.as_str()).map(|s| s.to_string())
            } else {
                None
            }
        })
    };
    let manifest_url = url_of(MANIFEST_ASSET).ok_or_else(|| format!("数据 Release {DATA_TAG} 缺少 {MANIFEST_ASSET}"))?;
    let text = client
        .get(&manifest_url)
        .header("Accept", "application/octet-stream")
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .map_err(|e| e.to_string())?;
    parse_manifest(&text, &url_of).map(Some)
}

fn dest_dir(dest: &str, workspace: &Path) -> PathBuf {
    match dest {
        // 统一数据目录模式：workspace == data_dir，行情因子/新闻语料也全部解压到该目录内；
        // 旧版工作区布局（workspace 与 行情 平级）才回退到 workspace 的上级目录。
        "workspace_parent" => {
            if qcore::unified_data_dir().is_some() || qcore::is_db_only_root(workspace) {
                workspace.to_path_buf()
            } else {
                workspace.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| workspace.to_path_buf())
            }
        }
        "data_root" => qcore::resolve_data_root(None).path,
        _ => workspace.to_path_buf(),
    }
}

fn download_part(
    ctx: &egui::Context,
    rel: &DataRelease,
    idx: usize,
    display_part: usize,
    display_parts: usize,
    tmp_dir: &Path,
) -> Result<PathBuf, String> {
    let part = &rel.parts[idx];
    let path = tmp_dir.join(&part.name);
    let _ = fs::remove_file(&path);
    let client = http_client(6 * 3600)?;
    let mut resp = client
        .get(&part.url)
        .header("Accept", "application/octet-stream")
        .send()
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("下载分卷 {} HTTP {}", part.name, resp.status()));
    }
    let total = if part.size > 0 { part.size } else { resp.content_length().unwrap_or(0) };
    let mut file = fs::File::create(&path).map_err(|e| format!("创建分卷文件失败：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut got: u64 = 0;
    loop {
        let n = resp.read(&mut buf).map_err(|e| format!("下载分卷 {} 中断：{e}", part.name))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("写入分卷失败：{e}"))?;
        hasher.update(&buf[..n]);
        got += n as u64;
        if let Ok(mut s) = state().lock() {
            s.phase = Phase::Downloading {
                version: rel.version.clone(),
                part: display_part,
                parts: display_parts,
                got,
                part_total: total,
            };
        }
        ctx.request_repaint();
    }
    drop(file);
    if part.size > 0 && got != part.size {
        let _ = fs::remove_file(&path);
        return Err(format!("分卷 {} 大小不符：{got}/{} 字节", part.name, part.size));
    }
    if !part.sha256.is_empty() {
        let actual = hex::encode(hasher.finalize());
        if !actual.eq_ignore_ascii_case(&part.sha256) {
            let _ = fs::remove_file(&path);
            return Err(format!("分卷 {} SHA-256 校验失败", part.name));
        }
    }
    Ok(path)
}

fn extract_zip(zip: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("创建解压目录失败：{e}"))?;
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("tar.exe");
        c.arg("-xf").arg(zip).arg("-C").arg(dest);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = std::process::Command::new("unzip");
        c.arg("-o").arg("-q").arg(zip).arg("-d").arg(dest);
        c
    };
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd.status().map_err(|e| format!("调用解压程序失败：{e}"))?;
    if !status.success() {
        return Err(format!("解压 {} 失败（退出码 {:?}）", zip.display(), status.code()));
    }
    Ok(())
}

fn install_worker(ctx: egui::Context, rel: DataRelease) {
    let workspace = workspace_dir();
    let tmp_dir = db_dir().parent().unwrap_or(&workspace).join("data-download");
    let result = (|| -> Result<(), String> {
        let local = load_local_manifest();
        let plan = plan_update(local.as_ref(), &rel, &workspace);
        let total_changed = plan.download.len();
        fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
        if total_changed == 0 {
            set_phase(
                &ctx,
                Phase::Extracting {
                    version: rel.version.clone(),
                    part: 0,
                    parts: 0,
                },
            );
        }
        for (pos, &idx) in plan.download.iter().enumerate() {
            let part = &rel.parts[idx];
            set_phase(
                &ctx,
                Phase::Downloading {
                    version: rel.version.clone(),
                    part: pos + 1,
                    parts: total_changed,
                    got: 0,
                    part_total: part.size,
                },
            );
            let path = download_part(&ctx, &rel, idx, pos + 1, total_changed, &tmp_dir)?;
            set_phase(
                &ctx,
                Phase::Extracting {
                    version: rel.version.clone(),
                    part: pos + 1,
                    parts: total_changed,
                },
            );
            let dest = dest_dir(&part.dest, &workspace);
            extract_zip(&path, &dest)?;
            let _ = fs::remove_file(&path);
        }
        let _ = fs::remove_dir(&tmp_dir);
        // 清理新 manifest 中已不存在的旧文件，再写入本地 manifest/版本标记与 DB-only 数据根标记
        let _removed = remove_obsolete_files(&plan, &workspace)?;
        let db = db_dir();
        fs::create_dir_all(&db).map_err(|e| format!("创建工作区库目录失败：{e}"))?;
        persist_local_state(&rel)?;
        let root = qcore::resolve_data_root(None).path;
        fs::create_dir_all(&root).map_err(|e| format!("创建数据根目录失败：{e}"))?;
        let marker = qcore::db_only_marker_path(&root);
        fs::write(&marker, qcore::db_only_marker_content(rel.raw_version.as_deref()))
            .map_err(|e| format!("写入 .db_only 标记失败：{e}"))?;
        Ok(())
    })();
    match result {
        Ok(()) => set_phase(&ctx, Phase::Done { version: rel.version.clone() }),
        Err(e) => set_phase(&ctx, Phase::Error { msg: format!("数据更新失败：{e}") }),
    }
}

fn install_now(ctx: &egui::Context) {
    let rel = {
        let mut s = match state().lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if matches!(
            s.phase,
            Phase::Checking | Phase::Downloading { .. } | Phase::Extracting { .. }
        ) {
            return;
        }
        let Some(rel) = s.available.clone() else { return };
        let workspace = workspace_dir();
        let local = load_local_manifest();
        let plan = plan_update(local.as_ref(), &rel, &workspace);
        s.phase = if plan.download.is_empty() {
            Phase::Extracting {
                version: rel.version.clone(),
                part: 0,
                parts: 0,
            }
        } else {
            Phase::Downloading {
                version: rel.version.clone(),
                part: 1,
                parts: plan.download.len(),
                got: 0,
                part_total: plan.download.first().map(|&i| rel.parts[i].size).unwrap_or(0),
            }
        };
        rel
    };
    repaint(ctx);
    let ctx2 = ctx.clone();
    thread::spawn(move || install_worker(ctx2, rel));
}

fn phase_text(phase: &Phase) -> (String, egui::Color32) {
    match phase {
        Phase::Idle => ("尚未检查数据更新".into(), FAINT),
        Phase::Checking => ("正在检查数据 Release（data-latest）…".into(), FAINT),
        Phase::NoRelease => ("GitHub 上暂无数据 Release（data-latest）".into(), FAINT),
        Phase::UpToDate { version } => (format!("本地数据已是最新（{version}）"), ACCENT),
        Phase::Available { version, parts, changed, total, remove } => {
            let mut msg = if *changed > 0 {
                format!(
                    "发现数据 {}：共 {} 个分卷，其中 {} 个有变化，只需下载 {:.2} GB",
                    version,
                    parts,
                    changed,
                    *total as f64 / 1_073_741_824.0
                )
            } else {
                format!("发现数据 {}：{} 个分卷均无变化", version, parts)
            };
            if *remove > 0 {
                msg.push_str(&format!("；将清理 {} 个旧文件", remove));
            }
            msg.push_str("，点击下载并解压");
            (msg, ACCENT)
        }
        Phase::Downloading { version, part, parts, got, part_total } => (
            format!(
                "正在下载数据 {version}：变化分卷 {part}/{parts}（{:.1}/{:.1} MB）",
                *got as f64 / 1_048_576.0,
                *part_total as f64 / 1_048_576.0
            ),
            ACCENT,
        ),
        Phase::Extracting { version, part, parts } if *parts == 0 => {
            (format!("正在应用数据 {version} 的清理与元数据…"), ACCENT)
        }
        Phase::Extracting { version, part, parts } => (
            format!("正在解压数据 {version}：分卷 {part}/{parts}…"),
            ACCENT,
        ),
        Phase::Done { version } => (format!("数据已更新到 {version}，重启或刷新页面后生效"), ACCENT),
        Phase::Error { msg } => (msg.clone(), UP),
    }
}

/// 设置页「数据更新」卡片：从单独的 data-latest Release 下载分卷数据包。
pub fn settings_card(ui: &mut egui::Ui) {
    let (phase, has_available) = match state().lock() {
        Ok(s) => (s.phase.clone(), s.available.is_some()),
        Err(_) => (Phase::Idle, false),
    };
    let busy = matches!(phase, Phase::Checking | Phase::Downloading { .. } | Phase::Extracting { .. });
    let (text, color) = phase_text(&phase);
    let ctx = ui.ctx().clone();
    card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            section_title(ui, "数据更新");
            ui.add_space(6.0);
            let local = local_version().unwrap_or_else(|| "未下载".into());
            pill(ui, &format!("本地 {local}"), ACCENT);
        });
        ui.add_space(8.0);
        ui.label(RichText::new(text).size(FS_BODY).color(color));
        if let Phase::Downloading { got, part_total, .. } = &phase {
            let frac = if *part_total > 0 { (*got as f32 / *part_total as f32).clamp(0.0, 1.0) } else { 0.0 };
            ui.add_space(4.0);
            ui.add(egui::ProgressBar::new(frac).desired_height(8.0).fill(ACCENT));
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ghost_button(ui, "检查数据更新") {
                spawn_check(ctx.clone());
            }
            if has_available && primary_button_sized(ui, "下载并更新数据", true, 132.0, 26.0) {
                install_now(&ctx);
            }
            if busy {
                ui.label(RichText::new("进行中…").size(FS_MICRO).color(FAINT));
            }
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "数据来自单独的数据 Release（{DATA_TAG}），只保留最新一份；按分卷增量更新，只下载有变化的分卷，校验 SHA-256 后解压并清理旧文件。"
            ))
            .size(FS_MICRO)
            .color(FAINT),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2_manifest() -> &'static str {
        r#"{
            "schema": "rustquant.data_release.v2",
            "version": "20261230-150000",
            "raw_version": "v20261230",
            "parts": [
                {"group": "db/stock_1m/2026-12", "name": "rustquant-data-stock-1m-2026-12-aaaa1111.zip", "size": 100, "sha256": "AAAA", "content_sha": "aaaa1111", "dest": "workspace", "files": [".cache/db/stock_1m__2026-12.part-00.parquet"]},
                {"group": "db/daily/2026", "name": "rustquant-data-daily-2026-bbbb2222.zip", "size": 200, "sha256": "bbbb", "content_sha": "bbbb2222", "dest": "workspace", "files": [".cache/db/daily__2026.duckdb"]},
                {"group": "parent/level2_factors/daily/202612", "name": "rustquant-data-level2-202612-cccc3333.zip", "size": 300, "sha256": "cccc", "content_sha": "cccc3333", "dest": "workspace_parent", "files": ["行情/level2_factors/daily/date=20261201.parquet"]}
            ]
        }"#
    }

    fn lookup(n: &str) -> Option<String> {
        if n.starts_with("rustquant-data-") {
            Some(format!("https://example.invalid/{n}"))
        } else {
            None
        }
    }

    fn temp_workspace(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rq-data-updater-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let ws = root.join("rustquant");
        fs::create_dir_all(&ws).unwrap();
        ws
    }

    fn seed_local(ws: &Path, rel: &DataRelease) {
        for part in &rel.parts {
            let base = dest_dir(&part.dest, ws);
            for f in &part.files {
                let p = base.join(f);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, b"x").unwrap();
            }
        }
    }

    #[test]
    fn parses_v2_manifest_and_maps_assets() {
        let rel = parse_manifest(v2_manifest(), &lookup).unwrap();
        assert_eq!(rel.version, "20261230-150000");
        assert_eq!(rel.raw_version.as_deref(), Some("v20261230"));
        assert_eq!(rel.parts.len(), 3);
        assert_eq!(rel.total_size(), 600);
        assert_eq!(rel.parts[0].sha256, "aaaa");
        assert_eq!(rel.parts[0].group, "db/stock_1m/2026-12");
        assert_eq!(rel.parts[0].content_sha, "aaaa1111");
        assert_eq!(rel.parts[0].files, vec![".cache/db/stock_1m__2026-12.part-00.parquet"]);
        assert_eq!(rel.parts[2].dest, "workspace_parent");
        assert!(rel.manifest_json.contains("rustquant.data_release.v2"));
    }

    #[test]
    fn rejects_bad_manifest() {
        assert!(parse_manifest("{}", &lookup).is_err());
        let bad_name = r#"{"schema":"rustquant.data_release.v1","version":"v1","parts":[{"name":"../x.zip","size":1,"sha256":"a"}]}"#;
        assert!(parse_manifest(bad_name, &lookup).is_err());
        let missing_asset = r#"{"schema":"rustquant.data_release.v1","version":"v1","parts":[{"name":"p.zip","size":1,"sha256":"a"}]}"#;
        assert!(parse_manifest(missing_asset, &|_| None).is_err());
        let bad_dest = r#"{"schema":"rustquant.data_release.v1","version":"v1","parts":[{"name":"p.zip","size":1,"sha256":"a","dest":"elsewhere"}]}"#;
        assert!(parse_manifest(bad_dest, &lookup).is_err());
        let v2_no_files = r#"{"schema":"rustquant.data_release.v2","version":"v1","parts":[{"name":"p.zip","size":1,"sha256":"a"}]}"#;
        assert!(parse_manifest(v2_no_files, &lookup).is_err());
        let v2_bad_file = r#"{"schema":"rustquant.data_release.v2","version":"v1","parts":[{"name":"p.zip","size":1,"sha256":"a","files":["../evil"]}]}"#;
        assert!(parse_manifest(v2_bad_file, &lookup).is_err());
    }

    #[test]
    fn safe_rel_path_rejects_traversal_and_absolute() {
        assert!(safe_rel_path(".cache/db/daily__2026.duckdb"));
        assert!(safe_rel_path("行情/level2_factors/daily/date=20261201.parquet"));
        assert!(!safe_rel_path(""));
        assert!(!safe_rel_path("../x"));
        assert!(!safe_rel_path("a/../../x"));
        assert!(!safe_rel_path("/abs/x"));
        assert!(!safe_rel_path("a\\b"));
        assert!(!safe_rel_path("C:foo"));
        assert!(!safe_rel_path("a//b"));
    }

    #[test]
    fn plan_full_then_incremental_only_changed_part() {
        let ws = temp_workspace("plan");
        let remote = parse_manifest(v2_manifest(), &lookup).unwrap();
        let first = plan_update(None, &remote, &ws);
        assert_eq!(first.download, vec![0, 1, 2]);
        assert!(first.remove_files.is_empty());
        assert_eq!(first.download_bytes(&remote), 600);

        seed_local(&ws, &remote);
        let same = plan_update(Some(&remote), &remote, &ws);
        assert!(same.is_empty());

        let newer_text = v2_manifest()
            .replace("rustquant-data-daily-2026-bbbb2222.zip", "rustquant-data-daily-2027-dddd4444.zip")
            .replace("\"content_sha\": \"bbbb2222\"", "\"content_sha\": \"dddd4444\"")
            .replace("\"sha256\": \"bbbb\"", "\"sha256\": \"dddd\"")
            .replace("\"size\": 200", "\"size\": 250")
            .replace("\"group\": \"db/daily/2026\"", "\"group\": \"db/daily/2027\"")
            .replace(".cache/db/daily__2026.duckdb", ".cache/db/daily__2027.duckdb");
        let newer = parse_manifest(&newer_text, &lookup).unwrap();
        let plan = plan_update(Some(&remote), &newer, &ws);
        assert_eq!(plan.download, vec![1]);
        assert_eq!(plan.download_bytes(&newer), 250);
        assert_eq!(
            plan.remove_files,
            vec![("workspace".to_string(), ".cache/db/daily__2026.duckdb".to_string())]
        );
    }

    #[test]
    fn plan_redownloads_only_part_with_missing_file() {
        let ws = temp_workspace("missing");
        let remote = parse_manifest(v2_manifest(), &lookup).unwrap();
        seed_local(&ws, &remote);
        fs::remove_file(ws.join(".cache/db/stock_1m__2026-12.part-00.parquet")).unwrap();
        let plan = plan_update(Some(&remote), &remote, &ws);
        assert_eq!(plan.download, vec![0]);
        assert!(plan.remove_files.is_empty());
    }

    #[test]
    fn plan_cleans_removed_group_without_redownloading_unchanged() {
        let ws = temp_workspace("removed");
        let remote = parse_manifest(v2_manifest(), &lookup).unwrap();
        seed_local(&ws, &remote);
        let mut v: serde_json::Value = serde_json::from_str(v2_manifest()).unwrap();
        v["parts"].as_array_mut().unwrap().pop();
        let smaller = parse_manifest(&v.to_string(), &lookup).unwrap();
        let plan = plan_update(Some(&remote), &smaller, &ws);
        assert!(plan.download.is_empty());
        assert_eq!(
            plan.remove_files,
            vec![(
                "workspace_parent".to_string(),
                "行情/level2_factors/daily/date=20261201.parquet".to_string()
            )]
        );
        let removed = remove_obsolete_files(&plan, &ws).unwrap();
        assert_eq!(removed, 1);
        assert!(!ws.parent().unwrap().join("行情/level2_factors/daily/date=20261201.parquet").exists());
        assert!(ws.join(".cache/db/daily__2026.duckdb").exists());
    }

    #[test]
    fn unified_data_dir_keeps_parent_parts_inside_same_directory() {
        let data = temp_workspace("unified");
        fs::write(data.join(".db_only"), "{}").unwrap();
        assert_eq!(dest_dir("workspace_parent", &data), data);
        assert_eq!(dest_dir("workspace", &data), data);
        let legacy = temp_workspace("legacy-layout");
        assert_eq!(dest_dir("workspace_parent", &legacy), legacy.parent().unwrap().to_path_buf());
    }

    #[test]
    fn legacy_v1_manifest_still_parses_but_forces_download() {
        let text = r#"{"schema":"rustquant.data_release.v1","version":"v1","parts":[{"name":"rustquant-data-20261230-130000-001.zip","size":100,"sha256":"ABCD","dest":"workspace"}]}"#;
        let rel = parse_manifest(text, &lookup).unwrap();
        assert_eq!(rel.parts.len(), 1);
        assert!(rel.parts[0].files.is_empty());
        let ws = temp_workspace("v1");
        let plan = plan_update(Some(&rel), &rel, &ws);
        assert_eq!(plan.download, vec![0]);
    }
}
