//! 数据包下载与更新：从 GitHub 单独的 `data-latest` Release 下载分卷 zip 并解压到本地工作区。
//!
//! 数据 Release 只保留最新一份（由 `scripts/publish_data_release.py` 发布/清理），资产包括
//! `rustquant-data-manifest.json` 与若干 `rustquant-data-<version>-NNN.zip` 分卷（每个 <2GiB）。
//! 程序只读取 manifest，按分卷下载、校验 SHA-256、调用系统 tar 解压到工作区/工作区上级/数据根目录，
//! 全部完成后写入 `.cache/db/.data_release_version` 与数据根 `.db_only` 标记。
//! 环境变量：`RUSTQUANT_DATA_CHECK=0` 跳过启动检查；`RUSTQUANT_DATA_API_URL` 覆盖 Release API 地址（测试用）。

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
}

#[derive(Clone, Debug)]
pub struct DataRelease {
    pub version: String,
    pub raw_version: Option<String>,
    pub parts: Vec<DataPart>,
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
    Available { version: String, parts: usize, total: u64 },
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
            let local = local_version();
            if local.as_deref() == Some(rel.version.as_str()) {
                set_phase(&ctx, Phase::UpToDate { version: rel.version.clone() });
                return;
            }
            let phase = Phase::Available {
                version: rel.version.clone(),
                parts: rel.parts.len(),
                total: rel.total_size(),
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
    if schema != "rustquant.data_release.v1" {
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
        parts.push(DataPart { name, url, size, sha256, dest });
    }
    Ok(DataRelease { version, raw_version, parts })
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
        "workspace_parent" => workspace.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| workspace.to_path_buf()),
        "data_root" => qcore::resolve_data_root(None).path,
        _ => workspace.to_path_buf(),
    }
}

fn download_part(ctx: &egui::Context, rel: &DataRelease, idx: usize, tmp_dir: &Path) -> Result<PathBuf, String> {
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
                part: idx + 1,
                parts: rel.parts.len(),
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
        fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建临时目录失败：{e}"))?;
        for idx in 0..rel.parts.len() {
            set_phase(
                &ctx,
                Phase::Downloading {
                    version: rel.version.clone(),
                    part: idx + 1,
                    parts: rel.parts.len(),
                    got: 0,
                    part_total: rel.parts[idx].size,
                },
            );
            let path = download_part(&ctx, &rel, idx, &tmp_dir)?;
            set_phase(
                &ctx,
                Phase::Extracting {
                    version: rel.version.clone(),
                    part: idx + 1,
                    parts: rel.parts.len(),
                },
            );
            let dest = dest_dir(&rel.parts[idx].dest, &workspace);
            extract_zip(&path, &dest)?;
            let _ = fs::remove_file(&path);
        }
        let _ = fs::remove_dir(&tmp_dir);
        // 写入版本标记与 DB-only 数据根标记
        let db = db_dir();
        fs::create_dir_all(&db).map_err(|e| format!("创建工作区库目录失败：{e}"))?;
        fs::write(version_file(), format!("{}\n", rel.version)).map_err(|e| format!("写入数据版本失败：{e}"))?;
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
        s.phase = Phase::Downloading {
            version: rel.version.clone(),
            part: 1,
            parts: rel.parts.len(),
            got: 0,
            part_total: rel.parts.first().map(|p| p.size).unwrap_or(0),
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
        Phase::Available { version, parts, total } => (
            format!(
                "发现数据 {}：{} 个分卷，共 {:.1} GB，点击下载并解压",
                version,
                parts,
                *total as f64 / 1_073_741_824.0
            ),
            ACCENT,
        ),
        Phase::Downloading { version, part, parts, got, part_total } => (
            format!(
                "正在下载数据 {version}：分卷 {part}/{parts}（{:.1}/{:.1} MB）",
                *got as f64 / 1_048_576.0,
                *part_total as f64 / 1_048_576.0
            ),
            ACCENT,
        ),
        Phase::Extracting { version, part, parts } => {
            (format!("正在解压数据 {version}：分卷 {part}/{parts}…"), ACCENT)
        }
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
                "数据来自单独的数据 Release（{DATA_TAG}），只保留最新一份；分卷 zip 下载并校验 SHA-256 后解压到工作区。"
            ))
            .size(FS_MICRO)
            .color(FAINT),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_manifest_and_maps_assets() {
        let text = r#"{
            "schema": "rustquant.data_release.v1",
            "version": "20261230-130000",
            "raw_version": "v20261230",
            "parts": [
                {"name": "rustquant-data-20261230-130000-001.zip", "size": 100, "sha256": "ABCD", "dest": "workspace"},
                {"name": "rustquant-data-20261230-130000-002.zip", "size": 200, "sha256": "ef01", "dest": "workspace_parent"}
            ]
        }"#;
        let lookup = |n: &str| -> Option<String> {
            if n.starts_with("rustquant-data-") {
                Some(format!("https://example.invalid/{n}"))
            } else {
                None
            }
        };
        let rel = parse_manifest(text, &lookup).unwrap();
        assert_eq!(rel.version, "20261230-130000");
        assert_eq!(rel.raw_version.as_deref(), Some("v20261230"));
        assert_eq!(rel.parts.len(), 2);
        assert_eq!(rel.total_size(), 300);
        assert_eq!(rel.parts[0].sha256, "abcd");
        assert_eq!(rel.parts[1].dest, "workspace_parent");
    }

    #[test]
    fn rejects_bad_manifest() {
        let lookup = |_n: &str| Some("https://example.invalid/x".to_string());
        assert!(parse_manifest("{}", &lookup).is_err());
        let bad_name = r#"{"schema":"rustquant.data_release.v1","version":"v1","parts":[{"name":"../x.zip","size":1,"sha256":"a"}]}"#;
        assert!(parse_manifest(bad_name, &lookup).is_err());
        let missing_asset = r#"{"schema":"rustquant.data_release.v1","version":"v1","parts":[{"name":"p.zip","size":1,"sha256":"a"}]}"#;
        assert!(parse_manifest(missing_asset, &|_| None).is_err());
        let bad_dest = r#"{"schema":"rustquant.data_release.v1","version":"v1","parts":[{"name":"p.zip","size":1,"sha256":"a","dest":"elsewhere"}]}"#;
        assert!(parse_manifest(bad_dest, &lookup).is_err());
    }
}
