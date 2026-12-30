//! 桌面端自动更新：检查 GitHub 最新 Release → 下载安装包 `RustQuant-Setup-*.exe` → 静默安装并重启。
//!
//! 发版约定（见 `.github/workflows/ci.yml` 的 release job）：每次 main 构建成功发布
//! `v0.1.<run_number>`，程序 Release 只保留一个 `RustQuant-Setup-*.exe` 安装包；发布后删除所有旧 Release 与 tag。
//! Windows 更新时调用 Inno Setup 静默安装（保留现有 rustquant.conf 的 workspace/data_root），安装完成后重新启动桌面端。
//! 环境变量：`RUSTQUANT_UPDATE_CHECK=0` 跳过启动检查；`RUSTQUANT_UPDATE_AUTO=0` 只提示不自动安装；
//! `RUSTQUANT_UPDATE_ASSET` 可强制指定资产名（默认 Windows 自动匹配 `RustQuant-Setup-*.exe`）。

use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use eframe::egui;
use egui::RichText;
use sha2::{Digest, Sha256};

use crate::theme::*;

const REPO: &str = "ybd156/rustquant";
/// Windows 程序 Release 只发布安装包：空串表示自动匹配 `RustQuant-Setup-*.exe`。
#[cfg(target_os = "windows")]
const ASSET_NAME: &str = "";
#[cfg(not(target_os = "windows"))]
const ASSET_NAME: &str = "rustquant-desktop-linux-x64";
const API_URL: &str = "https://api.github.com/repos/ybd156/rustquant/releases/latest";

fn api_url() -> String {
    std::env::var("RUSTQUANT_UPDATE_API_URL").unwrap_or_else(|_| API_URL.to_string())
}

fn asset_name() -> String {
    std::env::var("RUSTQUANT_UPDATE_ASSET").unwrap_or_else(|_| ASSET_NAME.to_string())
}

#[derive(Clone)]
struct AssetInfo {
    tag: String,
    url: String,
    size: u64,
    digest: Option<String>,
    notes: String,
}

#[derive(Clone)]
enum Phase {
    Idle,
    Checking,
    NoRelease,
    UpToDate { latest: String },
    Available,
    Downloading { tag: String, got: u64, total: u64 },
    Installing { tag: String },
    Restarting { tag: String },
    Error { msg: String },
}

struct State {
    phase: Phase,
    available: Option<AssetInfo>,
    ctx: Option<egui::Context>,
    auto_install: bool,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        Mutex::new(State {
            phase: Phase::Idle,
            available: None,
            ctx: None,
            auto_install: std::env::var("RUSTQUANT_UPDATE_AUTO").map(|v| v != "0").unwrap_or(true),
        })
    })
}

/// 当前桌面程序构建版本（CI 注入 `v0.1.<run_number>`；本地构建回退 `v<Cargo 版本>`）。
pub fn current_tag() -> &'static str {
    env!("RUSTQUANT_BUILD_TAG")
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

/// 启动时调用：清理上次更新留下的 `.old-*` 文件，并按环境变量决定是否自动检查。
pub fn init(ctx: &egui::Context) {
    cleanup_old_exe();
    if let Ok(mut s) = state().lock() {
        s.ctx = Some(ctx.clone());
    }
    if std::env::var("RUSTQUANT_UPDATE_CHECK").map(|v| v == "0").unwrap_or(false) {
        return;
    }
    let auto = state()
        .lock()
        .map(|s| s.auto_install)
        .unwrap_or(true);
    spawn_check(ctx.clone(), auto);
}

/// 手动「检查更新」。
pub fn check_now(ctx: &egui::Context) {
    spawn_check(ctx.clone(), false);
}

/// 手动「立即更新并重启」。
pub fn install_now(ctx: &egui::Context) {
    let info = {
        let mut s = match state().lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if matches!(
            s.phase,
            Phase::Checking | Phase::Downloading { .. } | Phase::Installing { .. } | Phase::Restarting { .. }
        ) {
            return;
        }
        let Some(info) = s.available.clone() else { return };
        s.phase = Phase::Downloading {
            tag: info.tag.clone(),
            got: 0,
            total: info.size,
        };
        info
    };
    repaint(ctx);
    let ctx2 = ctx.clone();
    thread::spawn(move || install_worker(ctx2, info));
}

fn spawn_check(ctx: egui::Context, auto_install: bool) {
    {
        let mut s = match state().lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if matches!(
            s.phase,
            Phase::Checking | Phase::Downloading { .. } | Phase::Installing { .. } | Phase::Restarting { .. }
        ) {
            return;
        }
        s.phase = Phase::Checking;
        s.available = None;
        s.auto_install = auto_install;
    }
    repaint(&ctx);
    thread::spawn(move || match fetch_latest() {
        Ok(None) => set_phase(&ctx, Phase::NoRelease),
        Ok(Some(info)) => {
            if !is_newer(&info.tag, current_tag()) {
                let latest = info.tag.clone();
                set_phase(&ctx, Phase::UpToDate { latest });
                return;
            }
            let should_install = {
                let mut s = match state().lock() {
                    Ok(s) => s,
                    Err(_) => return,
                };
                s.available = Some(info.clone());
                s.phase = Phase::Available;
                s.auto_install
            };
            repaint(&ctx);
            if should_install {
                {
                    let mut s = match state().lock() {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    s.phase = Phase::Downloading {
                        tag: info.tag.clone(),
                        got: 0,
                        total: info.size,
                    };
                }
                repaint(&ctx);
                install_worker(ctx, info);
            }
        }
        Err(e) => set_phase(&ctx, Phase::Error { msg: format!("检查更新失败：{e}") }),
    });
}

fn http_client(timeout_secs: u64) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(format!("rustquant-desktop/{}", current_tag()))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| e.to_string())
}

/// 资产名匹配：显式指定则精确匹配；否则 Windows 匹配安装包 `RustQuant-Setup-*.exe`。
fn asset_matches(name: &str, wanted: &str) -> bool {
    let wanted = wanted.trim();
    if wanted.is_empty() || wanted == "*" {
        return name.starts_with("RustQuant-Setup-") && name.ends_with(".exe");
    }
    name == wanted
}

/// 静默安装参数：保留现有安装目录与数据目录。
/// 新版统一配置用 `/DATADIR=`；旧版安装仍透传 `/WORKSPACE=`、`/DATAROOT=` 以保持兼容。
fn installer_args(
    install_dir: Option<&std::path::Path>,
    data_dir: Option<&str>,
    workspace: Option<&str>,
    data_root: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "/VERYSILENT".into(),
        "/SUPPRESSMSGBOXES".into(),
        "/NORESTART".into(),
        "/CLOSEAPPLICATIONS".into(),
        "/SP-".into(),
    ];
    if let Some(d) = install_dir {
        if !d.as_os_str().is_empty() {
            args.push(format!("/DIR={}", d.display()));
        }
    }
    if let Some(d) = data_dir {
        if !d.trim().is_empty() {
            args.push(format!("/DATADIR={}", d.trim()));
        }
    }
    if let Some(w) = workspace {
        if !w.trim().is_empty() {
            args.push(format!("/WORKSPACE={}", w.trim()));
        }
    }
    if let Some(d) = data_root {
        if !d.trim().is_empty() {
            args.push(format!("/DATAROOT={}", d.trim()));
        }
    }
    args
}

/// 查询 GitHub 最新 Release；仓库暂无 Release 时返回 `Ok(None)`。
fn fetch_latest() -> Result<Option<AssetInfo>, String> {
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
    let tag = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if tag.is_empty() {
        return Err("发布信息缺少 tag_name".into());
    }
    let assets = v
        .get("assets")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let wanted_asset = asset_name();
    let asset = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()).map(|n| asset_matches(n, &wanted_asset)).unwrap_or(false))
        .ok_or_else(|| format!("发布 {tag} 缺少资产 {wanted_asset}"))?;
    let url = asset
        .get("browser_download_url")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "资产缺少下载地址".to_string())?
        .to_string();
    let size = asset.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
    let digest = asset
        .get("digest")
        .and_then(|x| x.as_str())
        .map(|x| x.to_string());
    let notes = v
        .get("body")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(Some(AssetInfo {
        tag,
        url,
        size,
        digest,
        notes,
    }))
}

fn install_worker(ctx: egui::Context, info: AssetInfo) {
    let result = download_to_temp(&ctx, &info).and_then(|tmp| {
        set_phase(
            &ctx,
            Phase::Installing {
                tag: info.tag.clone(),
            },
        );
        apply_and_restart(&tmp, &info.tag)
    });
    if let Err(e) = result {
        set_phase(&ctx, Phase::Error { msg: format!("更新失败：{e}") });
    }
}

fn temp_path_for(tag: &str) -> PathBuf {
    let safe: String = tag
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect();
    std::env::temp_dir().join(format!("rustquant-desktop-update-{safe}.exe"))
}

fn download_to_temp(ctx: &egui::Context, info: &AssetInfo) -> Result<PathBuf, String> {
    let client = http_client(600)?;
    let mut resp = client
        .get(&info.url)
        .header("Accept", "application/octet-stream")
        .send()
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("下载 HTTP {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(info.size);
    let tmp = temp_path_for(&info.tag);
    let _ = fs::remove_file(&tmp);
    let mut file = fs::File::create(&tmp).map_err(|e| format!("创建临时文件失败：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut got: u64 = 0;
    loop {
        let n = resp.read(&mut buf).map_err(|e| format!("下载中断：{e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("写入临时文件失败：{e}"))?;
        hasher.update(&buf[..n]);
        got += n as u64;
        if let Ok(mut s) = state().lock() {
            s.phase = Phase::Downloading {
                tag: info.tag.clone(),
                got,
                total,
            };
        }
        ctx.request_repaint();
    }
    drop(file);
    if total > 0 && got != total {
        let _ = fs::remove_file(&tmp);
        return Err(format!("下载不完整：{got}/{total} 字节"));
    }
    if let Some(d) = &info.digest {
        if let Some(expected) = d.strip_prefix("sha256:") {
            let actual = hex::encode(hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected.trim()) {
                let _ = fs::remove_file(&tmp);
                return Err("SHA-256 校验失败".into());
            }
        }
    }
    Ok(tmp)
}

/// Windows：静默运行安装包，安装完成后由后台 PowerShell 重新启动桌面端；当前进程立即退出。
#[cfg(target_os = "windows")]
fn apply_and_restart(tmp: &PathBuf, tag: &str) -> Result<(), String> {
    fn ps_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }
    let exe = std::env::current_exe().map_err(|e| format!("定位当前程序失败：{e}"))?;
    let dd = qcore::paths::install_config_value("data_dir");
    let ws = qcore::paths::install_config_value("workspace");
    let dr = qcore::paths::install_config_value("data_root");
    let args = installer_args(exe.parent(), dd.as_deref(), ws.as_deref(), dr.as_deref());
    let ps_args = args.iter().map(|a| ps_quote(a)).collect::<Vec<_>>().join(", ");
    let script = format!(
        "$ErrorActionPreference='Stop'; $p = Start-Process -FilePath {} -ArgumentList @({}) -Wait -PassThru -WindowStyle Hidden; if ($p.ExitCode -eq 0) {{ Remove-Item -LiteralPath {} -ErrorAction SilentlyContinue; $env:RUSTQUANT_UPDATED_TO={}; Start-Process -FilePath {} }}",
        ps_quote(&tmp.to_string_lossy()),
        ps_args,
        ps_quote(&tmp.to_string_lossy()),
        ps_quote(tag),
        ps_quote(&exe.to_string_lossy()),
    );
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script]);
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.spawn().map_err(|e| format!("启动安装程序失败：{e}"))?;
    set_phase(
        &state().lock().ok().and_then(|s| s.ctx.clone()).unwrap_or_else(egui::Context::default),
        Phase::Restarting { tag: tag.to_string() },
    );
    std::process::exit(0);
}

/// 非 Windows（开发环境）：用下载好的新程序替换当前可执行文件，并以原参数启动新进程后退出当前进程。
#[cfg(not(target_os = "windows"))]
fn apply_and_restart(tmp: &PathBuf, tag: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("定位当前程序失败：{e}"))?;
    let name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "当前程序路径无效".to_string())?
        .to_string();
    let old = exe.with_file_name(format!("{name}.old-{}", std::process::id()));
    let _ = fs::remove_file(&old);
    fs::rename(&exe, &old).map_err(|e| format!("替换程序失败（无法重命名当前程序）：{e}"))?;
    if let Err(e) = fs::copy(tmp, &exe) {
        let _ = fs::rename(&old, &exe);
        return Err(format!("写入新程序失败：{e}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&exe, fs::Permissions::from_mode(0o755));
    }
    let _ = fs::remove_file(tmp);
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(std::env::args_os().skip(1));
    if let Ok(cwd) = std::env::current_dir() {
        cmd.current_dir(cwd);
    }
    cmd.env("RUSTQUANT_UPDATED_TO", tag);
    match cmd.spawn() {
        Ok(_) => {
            set_phase(
                &state().lock().ok().and_then(|s| s.ctx.clone()).unwrap_or_else(egui::Context::default),
                Phase::Restarting { tag: tag.to_string() },
            );
            std::process::exit(0);
        }
        Err(e) => {
            let _ = fs::remove_file(&exe);
            let _ = fs::rename(&old, &exe);
            Err(format!("启动新版本失败：{e}"))
        }
    }
}

fn cleanup_old_exe() {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(dir) = exe.parent() else { return };
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else { return };
    let prefix = format!("{name}.old-");
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            if ent.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(ent.path());
            }
        }
    }
}

fn parse_tag(tag: &str) -> Option<(u64, u64, u64)> {
    let t = tag.trim().trim_start_matches(['v', 'V']);
    let core = t.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let a = it.next()?.parse().ok()?;
    let b = it.next().unwrap_or("0").parse().ok()?;
    let c = it.next().unwrap_or("0").parse().ok()?;
    Some((a, b, c))
}

fn is_newer(latest: &str, current: &str) -> bool {
    let l = latest.trim();
    let c = current.trim();
    if l.is_empty() || l == c {
        return false;
    }
    match (parse_tag(l), parse_tag(c)) {
        (Some(a), Some(b)) => a > b,
        _ => true,
    }
}

fn phase_text(phase: &Phase, available: Option<&AssetInfo>) -> (String, egui::Color32) {
    match phase {
        Phase::Idle => ("尚未检查更新".into(), MUTED),
        Phase::Checking => ("正在检查 GitHub 最新版本…".into(), ACCENT),
        Phase::NoRelease => ("GitHub 暂无正式发布版本".into(), MUTED),
        Phase::UpToDate { latest } => (format!("已是最新版本（GitHub 最新 {latest}）"), ACCENT),
        Phase::Available => match available {
            Some(a) => (
                format!("发现新版本 {}（当前 {}），将自动下载并重启安装", a.tag, current_tag()),
                ACCENT,
            ),
            None => ("发现新版本".into(), ACCENT),
        },
        Phase::Downloading { tag, got, total } => {
            if *total > 0 {
                (
                    format!(
                        "正在下载 {tag}：{:.1} / {:.1} MB",
                        *got as f64 / 1_048_576.0,
                        *total as f64 / 1_048_576.0
                    ),
                    ACCENT,
                )
            } else {
                (format!("正在下载 {tag}：{:.1} MB", *got as f64 / 1_048_576.0), ACCENT)
            }
        }
        Phase::Installing { tag } => (format!("正在下载并静默安装新版本（{tag}），即将重启…"), ACCENT),
        Phase::Restarting { tag } => (format!("已更新到 {tag}，正在重启…"), ACCENT),
        Phase::Error { msg } => (msg.clone(), UP),
    }
}

/// 设置页「软件更新」卡片。
pub fn settings_card(ui: &mut egui::Ui) {
    let (phase, available) = match state().lock() {
        Ok(s) => (s.phase.clone(), s.available.clone()),
        Err(_) => (Phase::Idle, None),
    };
    let busy = matches!(
        phase,
        Phase::Checking | Phase::Downloading { .. } | Phase::Installing { .. } | Phase::Restarting { .. }
    );
    let (text, color) = phase_text(&phase, available.as_ref());
    let ctx = ui.ctx().clone();
    card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            section_title(ui, "软件更新");
            ui.add_space(6.0);
            pill(ui, &format!("当前 {}", current_tag()), ACCENT);
        });
        ui.add_space(8.0);
        ui.label(RichText::new(text).size(FS_BODY).color(color));
        if let Phase::Downloading { got, total, .. } = &phase {
            let frac = if *total > 0 { (*got as f32 / *total as f32).clamp(0.0, 1.0) } else { 0.0 };
            ui.add_space(4.0);
            ui.add(egui::ProgressBar::new(frac).desired_height(8.0).fill(ACCENT));
        }
        if let Phase::Available = phase {
            if let Some(a) = &available {
                if !a.notes.is_empty() {
                    ui.add_space(4.0);
                    let notes: String = a.notes.chars().take(240).collect();
                    ui.label(RichText::new(notes).size(FS_MICRO).color(FAINT));
                }
            }
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ghost_button(ui, "检查更新") {
                check_now(&ctx);
            }
            let can_install = matches!(phase, Phase::Available)
                || matches!(phase, Phase::Error { .. }) && available.is_some();
            if can_install && primary_button_sized(ui, "立即更新并重启", true, 132.0, 26.0) {
                install_now(&ctx);
            }
            if busy {
                ui.label(RichText::new("进行中…").size(FS_MICRO).color(FAINT));
            }
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "启动时自动检查 GitHub Release（{}），发现新版本自动下载、替换并重启；发版时自动清理旧版本。",
                REPO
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
    fn parses_release_tags() {
        assert_eq!(parse_tag("v0.1.42"), Some((0, 1, 42)));
        assert_eq!(parse_tag("0.2.0-beta.1"), Some((0, 2, 0)));
        assert_eq!(parse_tag("dev"), None);
    }

    #[test]
    fn compares_newer_versions() {
        assert!(is_newer("v0.1.42", "v0.1.41"));
        assert!(!is_newer("v0.1.42", "v0.1.42"));
        assert!(!is_newer("v0.1.41", "v0.1.42"));
        assert!(is_newer("v0.2.0", "v0.1.99"));
        assert!(is_newer("v0.1.1", "dev"));
    }

    #[test]
    fn installer_asset_selection_matches_setup_exe() {
        assert!(asset_matches("RustQuant-Setup-v0.1.140.exe", ""));
        assert!(asset_matches("RustQuant-Setup-v0.1.140.exe", "*"));
        assert!(!asset_matches("rustquant-desktop.exe", ""));
        assert!(!asset_matches("RustQuant-Setup-v0.1.140.exe.sha256", ""));
        assert!(asset_matches("custom.exe", "custom.exe"));
        assert!(!asset_matches("other.exe", "custom.exe"));
    }

    #[test]
    fn installer_args_preserve_unified_data_dir() {
        let args = installer_args(
            Some(std::path::Path::new("C:/App/RustQuant")),
            Some("D:/RustQuantData"),
            None,
            None,
        );
        assert!(args.iter().any(|a| a == "/VERYSILENT"));
        assert!(args.iter().any(|a| a == "/CLOSEAPPLICATIONS"));
        assert!(args.iter().any(|a| a == "/DIR=C:/App/RustQuant"));
        assert!(args.iter().any(|a| a == "/DATADIR=D:/RustQuantData"));
        assert!(!args.iter().any(|a| a.starts_with("/WORKSPACE=")));
        let minimal = installer_args(None, Some(""), None, None);
        assert_eq!(minimal.len(), 5);
    }

    #[test]
    fn installer_args_keep_legacy_workspace_and_data_root() {
        let args = installer_args(
            None,
            None,
            Some("C:/ws/rustquant"),
            Some("C:/ws/行情/quant_data_v2"),
        );
        assert!(args.iter().any(|a| a == "/WORKSPACE=C:/ws/rustquant"));
        assert!(args.iter().any(|a| a == "/DATAROOT=C:/ws/行情/quant_data_v2"));
        assert!(!args.iter().any(|a| a.starts_with("/DATADIR=")));
    }

    #[test]
    fn temp_path_is_sanitized() {
        let p = temp_path_for("v0.1.42/../../x");
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        assert!(!name.contains('/') && !name.contains(".."));
        assert!(name.starts_with("rustquant-desktop-update-"));
    }
}
