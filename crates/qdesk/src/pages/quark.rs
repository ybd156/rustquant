//! 数据管理 → 夸克网盘自动更新（a-stock-quark 每日增量同步）。
//!
//! 设计要点：
//! - 登录状态由 `node quark-drive.cjs get-user-info` 判定；登录时后台运行 `node quark-drive.cjs login`
//!   （自动打开浏览器授权页，界面同时给出可点击的授权链接作为兜底）；
//! - 同步由 `qupstream::sync_datahub`（Rust 移植版，原 `scripts/sync_datahub.py`）在后台线程完成
//!   （只下载新增/更新文件、逐个校验 SHA256），进度逐行流入界面日志，界面永不阻塞；
//! - 每个交易日（周一至周五）`auto_time`（默认 18:10）之后、已登录且当天未自动同步过时，由后台调度线程自动触发；
//! - 同步成功后置位 `need_db_sync` / `need_info_refresh`，数据页随即刷新体检并触发 qdata 分片库同步；
//! - 配置存放在 `<workspace>/.cache/settings.json` 的 `quark` 段（与 realtime / ths / wencai 等段并列）。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use egui::{Color32, RichText, Vec2};

use crate::theme::*;
use super::{date_full, kv};

/// a-stock-quark 主数据集公开分享链接（提取码已带在 URL 里）。
const DEFAULT_SHARE_URL: &str = "https://pan.quark.cn/s/363de4ac7e04?pwd=D7f8";
/// 默认自动同步时间（收盘后，本机东八区）。
const DEFAULT_AUTO_TIME: &str = "18:10";
/// 界面日志保留的最大行数。
const LOG_MAX: usize = 200;

/// 本轮夸克同步刚下载到原始目录的文件（相对路径）。DB 自足模式下由分片库同步入库后删除，
/// 原始目录继续只保留 `.db_only` 标记与 manifest.json。
static STAGED_DOWNLOADS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 取出并清空本轮待清理的原始暂存文件列表（由 `do_db_sync` 入库成功后调用）。
pub fn take_staged_downloads() -> Vec<String> {
    STAGED_DOWNLOADS
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

// ==================== 配置（settings.json 的 quark 段） ====================

#[derive(Clone)]
struct QuarkCfg {
    auto_sync: bool,
    auto_time: String,
    share_url: String,
    node_path: String,
    cli_path: String,
    last_sync_at: String,
    last_sync_summary: String,
    last_auto_date: String,
}

impl Default for QuarkCfg {
    fn default() -> Self {
        Self {
            auto_sync: true,
            auto_time: DEFAULT_AUTO_TIME.to_string(),
            share_url: DEFAULT_SHARE_URL.to_string(),
            node_path: String::new(),
            cli_path: String::new(),
            last_sync_at: String::new(),
            last_sync_summary: String::new(),
            last_auto_date: String::new(),
        }
    }
}

pub(super) fn workspace_dir() -> PathBuf {
    qcore::workspace_root().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub(super) fn settings_path() -> PathBuf {
    workspace_dir().join(".cache").join("settings.json")
}

fn load_cfg() -> QuarkCfg {
    let mut cfg = QuarkCfg::default();
    let Ok(text) = std::fs::read_to_string(settings_path()) else {
        return cfg;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return cfg;
    };
    let Some(q) = v.get("quark") else {
        return cfg;
    };
    let s = |k: &str| q.get(k).and_then(|x| x.as_str()).map(|x| x.trim().to_string());
    if let Some(b) = q.get("auto_sync").and_then(|x| x.as_bool()) {
        cfg.auto_sync = b;
    }
    if let Some(t) = s("auto_time") {
        if parse_hhmm(&t).is_some() {
            cfg.auto_time = t;
        }
    }
    if let Some(u) = s("share_url") {
        if !u.is_empty() {
            cfg.share_url = u;
        }
    }
    if let Some(p) = s("node_path") {
        cfg.node_path = p;
    }
    if let Some(p) = s("cli_path") {
        cfg.cli_path = p;
    }
    if let Some(x) = s("last_sync_at") {
        cfg.last_sync_at = x;
    }
    if let Some(x) = s("last_sync_summary") {
        cfg.last_sync_summary = x;
    }
    if let Some(x) = s("last_auto_date") {
        cfg.last_auto_date = x;
    }
    cfg
}

fn save_cfg(cfg: &QuarkCfg) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut root = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    if !root.is_object() {
        root = serde_json::json!({});
    }
    if let Some(obj) = root.as_object_mut() {
        obj.insert(
            "quark".to_string(),
            serde_json::json!({
                "auto_sync": cfg.auto_sync,
                "auto_time": cfg.auto_time,
                "share_url": cfg.share_url,
                "node_path": cfg.node_path,
                "cli_path": cfg.cli_path,
                "last_sync_at": cfg.last_sync_at,
                "last_sync_summary": cfg.last_sync_summary,
                "last_auto_date": cfg.last_auto_date,
            }),
        );
    }
    if let Ok(text) = serde_json::to_string_pretty(&root) {
        let _ = std::fs::write(&path, text);
    }
}

// ==================== 时间（本机东八区，与 theme::clock 一致） ====================

fn local_secs() -> u64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs + 8 * 3600
}

pub(super) fn local_day() -> i32 {
    (local_secs() / 86_400) as i32
}

pub(super) fn today_str() -> String {
    qcore::format_date(local_day())
}

pub(super) fn now_stamp() -> String {
    let s = local_secs() % 86_400;
    format!("{} {:02}:{:02}:{:02}", today_str(), s / 3600, (s / 60) % 60, s % 60)
}

pub(super) fn now_minutes() -> u32 {
    ((local_secs() % 86_400) / 60) as u32
}

/// "HH:MM" → 当天分钟数。
pub(super) fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h >= 24 || m >= 60 {
        return None;
    }
    Some(h * 60 + m)
}

// ==================== 外部程序定位 ====================

#[cfg(windows)]
pub(super) fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(super) fn hide_console(_cmd: &mut Command) {}

fn version_ok(exe: &Path, expect_prefix: &str) -> bool {
    let mut cmd = Command::new(exe);
    cmd.arg("--version").stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    hide_console(&mut cmd);
    match cmd.output() {
        Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout);
            s.trim().starts_with(expect_prefix)
        }
        _ => false,
    }
}

/// 定位 node：环境变量 RUSTQUANT_NODE → settings.quark.node_path → PATH → dsh 运行时 → dsh-desktop 内置 node。
fn resolve_node(cfg: &QuarkCfg) -> Result<PathBuf, String> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("RUSTQUANT_NODE") {
        if !p.trim().is_empty() {
            cands.push(PathBuf::from(p.trim()));
        }
    }
    if !cfg.node_path.trim().is_empty() {
        cands.push(PathBuf::from(cfg.node_path.trim()));
    }
    // WSL 下优先使用 Windows 侧 dsh 运行时自带的 node.exe：夸克登录态保存在 Windows 侧，
    // 只有 Windows node 才能读取；经 cmd.exe 启动时也能正确注入 DSH_* 环境变量。
    if let Some(home) = wsl_windows_home() {
        cands.push(home.join(".dsh/dsh-runtimes/dsh-primary-runtime/dependencies/node/bin/node.exe"));
    }
    cands.push(PathBuf::from("node"));
    if let Ok(home) = std::env::var("USERPROFILE") {
        cands.push(PathBuf::from(&home).join(".dsh/dsh-runtimes/dsh-primary-runtime/dependencies/node/bin/node.exe"));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        cands.push(PathBuf::from(&appdata).join("dsh-desktop/harness/.desktop-bin/node.cmd"));
    }
    for c in &cands {
        if version_ok(c, "v") {
            return Ok(c.clone());
        }
    }
    Err("找不到可用的 Node.js（已尝试 PATH、dsh 运行时与 dsh-desktop 内置 node）；可在 .cache/settings.json 的 quark.node_path 指定 node.exe".into())
}

/// 是否运行在 WSL 内（读取 /proc/version；Windows 上没有该文件）。
fn is_wsl() -> bool {
    std::fs::read_to_string("/proc/version")
        .map(|s| {
            let l = s.to_ascii_lowercase();
            l.contains("microsoft") || l.contains("wsl")
        })
        .unwrap_or(false)
}

/// WSL 下定位 Windows 用户目录（含 `.dsh` 且存在夸克 CLI），用于复用 Windows 侧登录态。
fn wsl_windows_home() -> Option<PathBuf> {
    if !is_wsl() {
        return None;
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(up.trim());
        if !up.trim().is_empty()
            && p.join(".dsh/skills/quarkclouddrive/scripts/quark-drive.cjs").is_file()
        {
            return Some(p);
        }
    }
    for base in ["/mnt/c/Users", "/mnt/d/Users"] {
        let Ok(rd) = std::fs::read_dir(base) else { continue };
        let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for p in dirs {
            let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if matches!(name.as_str(), "Public" | "Default" | "Default User" | "All Users" | "WDAGUtilityAccount")
                || name.starts_with('.')
            {
                continue;
            }
            if p.join(".dsh/skills/quarkclouddrive/scripts/quark-drive.cjs").is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 定位 DSH_HOME（夸克 CLI 用它判断 Agent 环境与登录目录）。
fn dsh_home_dir(cli: &Path) -> Option<PathBuf> {
    if let Ok(h) = std::env::var("DSH_HOME") {
        if !h.trim().is_empty() {
            return Some(PathBuf::from(h.trim()));
        }
    }
    for anc in cli.ancestors() {
        if anc.file_name().map(|n| n == ".dsh").unwrap_or(false) {
            return Some(anc.to_path_buf());
        }
    }
    if let Some(home) = wsl_windows_home() {
        return Some(home.join(".dsh"));
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        if !up.trim().is_empty() {
            return Some(PathBuf::from(up).join(".dsh"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return Some(PathBuf::from(home).join(".dsh"));
        }
    }
    None
}

/// 把 `/mnt/c/...` 的 WSL 路径转成 `C:\...`，供 Windows cmd.exe 使用。
fn to_win_path(p: &Path) -> Option<String> {
    let s = p.to_string_lossy().replace('\\', "/");
    let rest = s.strip_prefix("/mnt/")?;
    let mut it = rest.splitn(2, '/');
    let drive = it.next()?;
    if drive.len() != 1 {
        return None;
    }
    let tail = it.next().unwrap_or("");
    Some(format!("{}:\\{}", drive.to_ascii_uppercase(), tail.replace('/', "\\")))
}

/// 夸克 CLI 路径：settings.quark.cli_path → 环境变量 RUSTQUANT_QUARK_CLI → `%USERPROFILE%\.dsh\skills\quarkclouddrive\scripts\quark-drive.cjs`。
/// WSL 下不存在 USERPROFILE 时自动在 /mnt/c/Users/* 中查找带 `.dsh` 的 Windows 用户目录。
fn cli_path(cfg: &QuarkCfg) -> PathBuf {
    if !cfg.cli_path.trim().is_empty() {
        return PathBuf::from(cfg.cli_path.trim());
    }
    if let Ok(p) = std::env::var("RUSTQUANT_QUARK_CLI") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    if let Some(home) = wsl_windows_home() {
        return home.join(".dsh/skills/quarkclouddrive/scripts/quark-drive.cjs");
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    PathBuf::from(home).join(".dsh/skills/quarkclouddrive/scripts/quark-drive.cjs")
}

// ==================== 夸克 CLI 调用 ====================

/// 运行一次 quark-drive CLI，返回 stdout 中最后一行 `type == "result"` 的 JSON。
/// 说明：夸克 CLI 会拒绝「非 Agent 环境」（要求 `DSH_SESSION_ID` 或 `DSH_HOME`），
/// 因此桌面端必须为子进程注入这两个变量；WSL 下改由 cmd.exe 启动 Windows 侧 node，
/// 以便通过 `set` 注入环境变量并复用 Windows 侧登录态。
fn run_cli(node: &Path, cli: &Path, args: &[&str]) -> Result<serde_json::Value, String> {
    let mut all_args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    all_args.extend([
        "--session-id".to_string(),
        "rustquant".to_string(),
        "--session-input".to_string(),
        "rustquant desktop".to_string(),
    ]);
    let dsh_home = dsh_home_dir(cli);
    let cli_lossy = cli.to_string_lossy().to_string();
    let is_exe = node
        .extension()
        .map(|e| e.to_string_lossy().eq_ignore_ascii_case("exe"))
        .unwrap_or(false);
    let mut cmd = if is_wsl() && is_exe && cli_lossy.starts_with("/mnt/") {
        let node_win = to_win_path(node)
            .ok_or_else(|| format!("无法转换 node 路径：{}", node.display()))?;
        let cli_win = to_win_path(cli)
            .ok_or_else(|| format!("无法转换夸克 CLI 路径：{}", cli.display()))?;
        let home_win = dsh_home
            .as_deref()
            .and_then(to_win_path)
            .ok_or_else(|| "找不到 Windows 侧 DSH_HOME（.dsh 目录）".to_string())?;
        let mut c = Command::new("cmd.exe");
        // 注意：WSL 互操作会把参数里内嵌的双引号转义成 \"，所以必须把 set / && / 可执行文件 / 参数
        // 作为独立 argv 传给 cmd.exe（由 WSL 按需加引号），不能自己拼成一条带引号的字符串。
        c.arg("/c")
            .arg("set")
            .arg("DSH_SESSION_ID=rustquant-desktop")
            .arg("&&")
            .arg("set")
            .arg(format!("DSH_HOME={home_win}"))
            .arg("&&")
            .arg(&node_win)
            .arg(&cli_win)
            .args(&all_args);
        if let Some(home) = wsl_windows_home() {
            c.current_dir(home);
        }
        c
    } else {
        let mut c = Command::new(node);
        c.arg(cli).args(&all_args);
        if let Some(dh) = &dsh_home {
            c.env("DSH_SESSION_ID", "rustquant-desktop");
            c.env("DSH_HOME", dh);
        }
        c
    };
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    hide_console(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("启动 node 失败（{}）：{e}", node.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut result = None;
    for line in stdout.lines() {
        let l = line.trim();
        if l.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(l) {
                if v.get("type").and_then(|x| x.as_str()) == Some("result") {
                    result = Some(v);
                }
            }
        }
    }
    match result {
        Some(v) => Ok(v),
        None => {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(format!(
                "夸克 CLI 没有返回结果 JSON（退出码 {:?}）：{} {}",
                out.status.code(),
                tail(&stdout, 160),
                tail(&err, 160)
            ))
        }
    }
}


#[derive(Clone)]
struct LoginInfo {
    nickname: String,
}

enum LoginProbe {
    LoggedIn(LoginInfo),
    LoggedOut(String),
    Error(String),
}

/// 用 `get-user-info` 探测登录状态。
fn probe_login(cfg: &QuarkCfg) -> LoginProbe {
    let cli = cli_path(cfg);
    if !cli.exists() {
        return LoginProbe::Error(format!(
            "找不到夸克 CLI：{}（请先安装 quarkclouddrive 技能，或在 .cache/settings.json 的 quark.cli_path 指定）",
            cli.display()
        ));
    }
    let node = match resolve_node(cfg) {
        Ok(n) => n,
        Err(e) => return LoginProbe::Error(e),
    };
    match run_cli(&node, &cli, &["get-user-info"]) {
        Ok(v) => {
            let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
            if code == 0 {
                let nickname = v
                    .get("data")
                    .and_then(|d| d.get("nickname"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                LoginProbe::LoggedIn(LoginInfo { nickname })
            } else {
                let msg = v
                    .get("msg")
                    .and_then(|x| x.as_str())
                    .unwrap_or("未登录")
                    .to_string();
                if code == -103 || msg.contains("未登录") || msg.contains("login") {
                    LoginProbe::LoggedOut(msg)
                } else {
                    LoginProbe::Error(format!("夸克 CLI 返回 code={code}：{msg}"))
                }
            }
        }
        Err(e) => LoginProbe::Error(e),
    }
}

fn tail(s: &str, max_chars: usize) -> String {
    let t = s.trim();
    let n = t.chars().count();
    if n <= max_chars {
        t.to_string()
    } else {
        let skip = n - max_chars;
        format!("…{}", t.chars().skip(skip).collect::<String>())
    }
}

/// 从一行输出里提取第一个 http(s) URL（用于登录授权链接兜底）。
fn extract_url(s: &str) -> Option<String> {
    let start = match (s.find("https://"), s.find("http://")) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let rest = &s[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}'))
        .unwrap_or(rest.len());
    let url = rest[..end].trim_end_matches(|c| matches!(c, ',' | '.' | ';'));
    if url.len() > "https://".len() {
        Some(url.to_string())
    } else {
        None
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null());
        hide_console(&mut cmd);
        let _ = cmd.status();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

// ==================== 同步摘要 ====================

#[derive(Clone, Default)]
struct SyncSummary {
    downloaded: usize,
    /// 本轮实际下载的相对路径（DB 自足模式下入库后删除暂存原始文件用）。
    downloaded_paths: Vec<String>,
    up_to_date: usize,
    over_50mb: usize,
    missing_remote: usize,
    failed: usize,
    not_selected: usize,
    manifest_version: String,
}

impl SyncSummary {
    fn describe(&self) -> String {
        let mut s = format!(
            "新增/更新 {} 个 · 未变化 {} 个",
            self.downloaded, self.up_to_date
        );
        if self.over_50mb > 0 {
            s.push_str(&format!(" · 超过 50MB 跳过 {} 个", self.over_50mb));
        }
        if self.missing_remote > 0 {
            s.push_str(&format!(" · 远端缺失 {} 个", self.missing_remote));
        }
        if self.failed > 0 {
            s.push_str(&format!(" · 校验失败 {} 个", self.failed));
        }
        if !self.manifest_version.is_empty() {
            s.push_str(&format!(" · manifest {}", self.manifest_version));
        }
        s
    }
}

// ==================== 后台任务与消息 ====================

#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Login,
    Sync,
    CheckLogin,
}

enum QMsg {
    Log(String),
    LoginUrl(String),
    LoginDone(Result<LoginInfo, String>),
    UserInfo(LoginProbe),
    SyncDone(Result<SyncSummary, String>),
}

#[derive(Clone)]
enum LoginStatus {
    Unknown,
    Checking,
    LoggedIn { nickname: String },
    LoggedOut,
    Error(String),
}

impl LoginStatus {
    fn is_logged_in(&self) -> bool {
        matches!(self, LoginStatus::LoggedIn { .. })
    }
}

struct QuarkState {
    ctx: egui::Context,
    cfg: QuarkCfg,
    login: LoginStatus,
    busy: Option<Busy>,
    rx: Option<Receiver<QMsg>>,
    log: Vec<String>,
    login_url: Option<String>,
    message: Option<(bool, String)>,
    /// 同步成功后置位：数据页据此触发 qdata 分片库同步 / 重新体检。
    need_db_sync: bool,
    need_info_refresh: bool,
    /// 最近一次登录探测时间（自动调度用，避免每 30 秒都调 CLI）。
    last_probe_at: Instant,
    /// 数据页传入的实际数据目录（`--data-root` 可能覆盖默认值）。
    root_hint: String,
    /// 本地 manifest.json 的版本信息（按文件 mtime 缓存，避免每帧解析大 JSON）。
    local_manifest_path: String,
    local_manifest_mtime: Option<SystemTime>,
    local_manifest_version: String,
    local_manifest_built_at: String,
    /// 上游 data_status.json 的探测结果（用于提示本地数据是否滞后）。
    upstream: Option<qupstream::upstream::QuarkDataStatus>,
    upstream_error: Option<String>,
    upstream_checked_at: Option<Instant>,
    upstream_busy: bool,
}

impl QuarkState {
    fn push_log(&mut self, text: String) {
        self.log.push(format!("{} {}", clock(), text));
        let len = self.log.len();
        if len > LOG_MAX {
            self.log.drain(0..len - LOG_MAX);
        }
    }

    fn poll(&mut self) {
        let mut msgs = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(m) = rx.try_recv() {
                msgs.push(m);
            }
        }
        for m in msgs {
            match m {
                QMsg::Log(line) => self.push_log(line),
                QMsg::LoginUrl(url) => {
                    self.login_url = Some(url);
                }
                QMsg::UserInfo(probe) => {
                    self.last_probe_at = Instant::now();
                    match probe {
                        LoginProbe::LoggedIn(info) => {
                            self.login = LoginStatus::LoggedIn { nickname: info.nickname };
                        }
                        LoginProbe::LoggedOut(_) => self.login = LoginStatus::LoggedOut,
                        LoginProbe::Error(e) => self.login = LoginStatus::Error(e),
                    }
                    if self.busy == Some(Busy::CheckLogin) {
                        self.busy = None;
                        self.rx = None;
                    }
                }
                QMsg::LoginDone(res) => {
                    self.busy = None;
                    self.rx = None;
                    self.last_probe_at = Instant::now();
                    match res {
                        Ok(info) => {
                            let who = if info.nickname.is_empty() {
                                "夸克网盘".to_string()
                            } else {
                                format!("夸克网盘（{}）", info.nickname)
                            };
                            let line = format!("{who} 登录成功");
                            self.push_log(line.clone());
                            self.message = Some((true, line));
                            self.login = LoginStatus::LoggedIn { nickname: info.nickname };
                            self.login_url = None;
                        }
                        Err(e) => {
                            self.push_log(format!("登录未完成：{e}"));
                            self.message = Some((false, format!("登录未完成：{e}")));
                            self.login = LoginStatus::LoggedOut;
                        }
                    }
                }
                QMsg::SyncDone(res) => {
                    self.busy = None;
                    self.rx = None;
                    match res {
                        Ok(sum) => {
                            let desc = sum.describe();
                            self.cfg.last_sync_at = now_stamp();
                            self.cfg.last_sync_summary = desc.clone();
                            save_cfg(&self.cfg);
                            if let Ok(mut v) = STAGED_DOWNLOADS.lock() {
                                *v = sum.downloaded_paths.clone();
                            }
                            self.need_db_sync = true;
                            self.need_info_refresh = true;
                            // 同步后重新探测上游 data_status.json（确认本地已追平最新交易日）。
                            self.upstream_checked_at = None;
                            // 夸克同步成功 → 通知扩展数据采集模块（下一次调度 tick 自动触发 ext_data 增量采集）。
                            crate::pages::ext::on_quark_sync_done();
                            let ok = sum.failed == 0;
                            let line = format!("同步完成：{desc}");
                            self.push_log(line.clone());
                            self.message = Some((ok, line));
                        }
                        Err(e) => {
                            eprintln!("[quark] 同步失败：{e}");
                            self.push_log(format!("同步失败：{e}"));
                            self.message = Some((false, format!("同步失败：{e}")));
                        }
                    }
                }
            }
        }
    }

    fn start_check_login(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let cfg = self.cfg.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some(Busy::CheckLogin);
        self.message = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let probe = probe_login(&cfg);
            let _ = tx.send(QMsg::UserInfo(probe));
            ctx.request_repaint();
        });
    }

    fn start_login(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let cfg = self.cfg.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some(Busy::Login);
        self.message = None;
        self.login_url = None;
        self.push_log("启动夸克网盘登录（浏览器将打开授权页）…".into());
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = run_login(&cfg, &tx, &ctx);
            let _ = tx.send(QMsg::LoginDone(res));
            ctx.request_repaint();
        });
    }

    fn start_sync(&mut self, root: PathBuf) {
        if self.busy.is_some() {
            return;
        }
        let cfg = self.cfg.clone();
        let workspace = workspace_dir();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some(Busy::Sync);
        self.message = None;
        self.log.clear();
        self.push_log("开始增量同步（qupstream 夸克同步）…".into());
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = run_sync(&cfg, &root, &workspace, &tx, &ctx);
            let _ = tx.send(QMsg::SyncDone(res));
            ctx.request_repaint();
        });
    }

    /// 读取本地数据版本号与生成时间：优先 `<root>/manifest.json`；DB-only（manifest 已删除）时
    /// 回退分片库 `sync_state` / `meta`（`raw_version|core_sig|synced_at`），不再误报缺失。
    /// 按 manifest（或 sync_state / meta.duckdb）mtime 缓存，避免每帧解析大 JSON / 打开 DuckDB。
    fn refresh_local_manifest(&mut self, root: &Path) {
        let path = root.join("manifest.json");
        let manifest_mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let path_text = path.to_string_lossy().into_owned();
        let store = qdata::Store::new(root.to_path_buf());
        let db_dir = store.db_dir();
        let db_mtime = std::fs::metadata(db_dir.join("sync_state"))
            .and_then(|m| m.modified())
            .ok()
            .or_else(|| {
                std::fs::metadata(db_dir.join("meta.duckdb"))
                    .and_then(|m| m.modified())
                    .ok()
            });
        let cache_key = if manifest_mtime.is_some() {
            path_text.clone()
        } else {
            format!("db:{}", db_dir.display())
        };
        let mtime = manifest_mtime.or(db_mtime);
        if mtime.is_none() {
            self.local_manifest_path = cache_key;
            self.local_manifest_mtime = None;
            self.local_manifest_version.clear();
            self.local_manifest_built_at.clear();
            return;
        }
        if self.local_manifest_path == cache_key && self.local_manifest_mtime == mtime {
            return;
        }
        self.local_manifest_path = cache_key;
        self.local_manifest_mtime = mtime;
        self.local_manifest_version.clear();
        self.local_manifest_built_at.clear();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                self.local_manifest_version = v
                    .get("manifest_version")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                self.local_manifest_built_at = v
                    .get("built_at")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
            }
        }
        // manifest.json 缺失（DB-only）或解析失败：从分片库 sync_state / meta 回退版本与同步时间。
        if self.local_manifest_version.is_empty() {
            let (ver, at) = manifest_fallback_from_db_dir(&db_dir);
            self.local_manifest_version = ver;
            if self.local_manifest_built_at.is_empty() {
                self.local_manifest_built_at = at;
            }
        }
    }

    /// 后台探测上游 data_status.json（不阻塞界面；结果直接写回全局状态）。
    fn start_upstream_probe(&mut self) {
        if self.upstream_busy {
            return;
        }
        self.upstream_busy = true;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = qupstream::upstream::fetch_quark_data_status_live();
            if let Some(m) = QUARK.get() {
                if let Ok(mut st) = m.lock() {
                    st.upstream_busy = false;
                    st.upstream_checked_at = Some(Instant::now());
                    match res {
                        Ok(s) => {
                            st.upstream = Some(s);
                            st.upstream_error = None;
                        }
                        Err(e) => {
                            st.upstream_error = Some(e);
                        }
                    }
                }
            }
            ctx.request_repaint();
        });
    }
}

static QUARK: OnceLock<Mutex<QuarkState>> = OnceLock::new();

/// manifest.json 缺失时的 DB 回退：从分片库目录读取 `sync_state`
/// （`raw_version|core_sig|synced_at`），文件缺失时只读打开 `meta.duckdb` 取 `sync_fingerprint`。
/// 返回 `(版本号, 生成/同步时间)`；库未建立时返回空串（界面显示 "-"，不 panic）。
fn manifest_fallback_from_db_dir(db_dir: &Path) -> (String, String) {
    let state = qdata::db::Db::read_sync_state(db_dir).or_else(|| {
        qdata::db::Db::open_readonly(db_dir)
            .ok()
            .and_then(|db| db.sync_fingerprint())
    });
    let Some(s) = state else {
        return (String::new(), String::new());
    };
    let mut it = s.split('|');
    let version = it.next().unwrap_or("").trim().to_string();
    let _core_sig = it.next();
    let built_at = it.next().unwrap_or("").trim().to_string();
    (version, built_at)
}

fn state() -> &'static Mutex<QuarkState> {
    QUARK.get().expect("quark state not started")
}

// ==================== 同步 / 登录 后台实现 ====================

fn emit(tx: &Sender<QMsg>, ctx: &egui::Context, line: String) {
    eprintln!("[quark] {line}");
    let _ = tx.send(QMsg::Log(line));
    ctx.request_repaint();
}

fn run_sync(
    cfg: &QuarkCfg,
    root: &Path,
    workspace: &Path,
    tx: &Sender<QMsg>,
    ctx: &egui::Context,
) -> Result<SyncSummary, String> {
    let _ = workspace;
    let node = resolve_node(cfg)?;
    let cli = cli_path(cfg);
    if !cli.exists() {
        return Err(format!(
            "找不到夸克 CLI：{}（请先安装 quarkclouddrive 技能，或在 .cache/settings.json 的 quark.cli_path 指定）",
            cli.display()
        ));
    }
    emit(tx, ctx, format!("Node：{}", node.display()));
    emit(tx, ctx, format!("目标数据目录：{}", root.display()));
    // DB 自足模式：原始 Parquet 已归档删除，库内 source_files 记录了已入库的源文件。
    // 用它作为「本地已有」基线，只下载新增或大小变化的文件，避免每天重下整套核心数据。
    let known_files = if qdata::Store::new(root).is_db_only() {
        qdata::db::Db::open_readonly(&qdata::db::default_db_path())
            .ok()
            .and_then(|db| db.source_file_sizes().ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if !known_files.is_empty() {
        emit(tx, ctx, format!("DB 自足基线：库内已登记 {} 个源文件（仅下载新增/变化文件）", known_files.len()));
    }
    let opts = qupstream::sync_datahub::SyncOptions {
        cli,
        node: node.to_string_lossy().into_owned(),
        share_url: cfg.share_url.clone(),
        passcode: String::new(),
        save_dir: qupstream::sync_datahub::DEFAULT_SAVE_DIR.to_string(),
        prefixes: Vec::new(),
        all: false,
        local_dir: root.to_path_buf(),
        known_files,
    };
    let mut progress = |line: &str| {
        let l = line.trim();
        if !l.is_empty() {
            emit(tx, ctx, l.to_string());
        }
    };
    let summary = qupstream::sync_datahub::run_sync(&opts, &mut progress)?;
    Ok(SyncSummary {
        downloaded: summary.downloaded.len(),
        downloaded_paths: summary.downloaded.clone(),
        up_to_date: summary.skipped_up_to_date.len(),
        over_50mb: summary.skipped_over_50mb.len(),
        missing_remote: summary.skipped_missing_remote.len(),
        failed: summary.failed_checksum.len(),
        not_selected: summary.not_selected,
        manifest_version: summary.manifest_version.clone(),
    })
}

fn run_login(cfg: &QuarkCfg, tx: &Sender<QMsg>, ctx: &egui::Context) -> Result<LoginInfo, String> {
    let node = resolve_node(cfg)?;
    let cli = cli_path(cfg);
    if !cli.exists() {
        return Err(format!("找不到夸克 CLI：{}", cli.display()));
    }
    let mut cmd = Command::new(&node);
    cmd.arg(&cli)
        .arg("login")
        .args(["--session-id", "rustquant", "--session-input", "rustquant desktop"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    hide_console(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 node 失败（{}）：{e}", node.display()))?;
    let pid = child.id();

    // 看门狗：5 分钟仍未退出则结束登录进程（CLI 自身通常 60 秒左右超时退出）。
    let done = Arc::new(AtomicBool::new(false));
    let done_w = done.clone();
    std::thread::spawn(move || {
        for _ in 0..300 {
            if done_w.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if !done_w.load(Ordering::Relaxed) {
            kill_pid(pid);
        }
    });

    let stderr_thread = child.stderr.take().map(|se| {
        let tx2 = tx.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(se).lines().map_while(Result::ok) {
                let l = line.trim();
                if l.is_empty() || l.starts_with("[ERROR][TraceManager]") {
                    continue;
                }
                if let Some(url) = extract_url(l) {
                    let _ = tx2.send(QMsg::LoginUrl(url));
                    ctx2.request_repaint();
                }
                emit(&tx2, &ctx2, tail(l, 200));
            }
        })
    });

    if let Some(so) = child.stdout.take() {
        for line in BufReader::new(so).lines().map_while(Result::ok) {
            let l = line.trim();
            if l.is_empty() || l.starts_with("[ERROR][TraceManager]") {
                continue;
            }
            if let Some(url) = extract_url(l) {
                let _ = tx.send(QMsg::LoginUrl(url));
                ctx.request_repaint();
            }
            emit(tx, ctx, tail(l, 200));
        }
    }
    let _ = child.wait();
    done.store(true, Ordering::Relaxed);
    if let Some(th) = stderr_thread {
        let _ = th.join();
    }

    match probe_login(cfg) {
        LoginProbe::LoggedIn(info) => Ok(info),
        LoginProbe::LoggedOut(_) => Err("授权未完成或已超时：请在浏览器完成夸克网盘授权后重试".into()),
        LoginProbe::Error(e) => Err(e),
    }
}

// ==================== 每日自动同步调度 ====================

fn scheduler_loop(ctx: egui::Context) {
    loop {
        std::thread::sleep(Duration::from_secs(30));
        auto_tick(&ctx);
    }
}

/// 把启动探测结果写入全局状态（仅在无其它任务占用且仍为未知/检测中时生效）。
fn apply_startup_probe(probe: LoginProbe) {
    let Ok(mut st) = state().lock() else {
        return;
    };
    if st.busy.is_some() || !matches!(st.login, LoginStatus::Unknown | LoginStatus::Checking) {
        return;
    }
    st.login = match probe {
        LoginProbe::LoggedIn(i) => LoginStatus::LoggedIn { nickname: i.nickname },
        LoginProbe::LoggedOut(_) => LoginStatus::LoggedOut,
        LoginProbe::Error(e) => LoginStatus::Error(e),
    };
    st.last_probe_at = Instant::now();
}

fn auto_tick(ctx: &egui::Context) {
    let (cfg, busy, root_hint) = {
        let Ok(st) = state().lock() else {
            return;
        };
        (st.cfg.clone(), st.busy, st.root_hint.clone())
    };
    if busy.is_some() || !cfg.auto_sync {
        return;
    }
    let today = today_str();
    if cfg.last_auto_date == today {
        return;
    }
    let root = if root_hint.trim().is_empty() {
        qcore::resolve_data_root(None).path
    } else {
        PathBuf::from(root_hint)
    };
    // 本地日线已经落后于预期最新交易日时，不再等到 18:10 或等到工作日：启动后立即补同步。
    let lagging = super::daily_sync::is_data_lagging(&root);
    // 仅周一至周五（qcore::weekday: 0=周一 ... 6=周日）；周末只有当日线滞后时才补同步。
    if qcore::weekday(local_day()) >= 5 && !lagging {
        return;
    }
    if !lagging {
        let Some(at) = parse_hhmm(&cfg.auto_time) else {
            return;
        };
        if now_minutes() < at {
            return;
        }
    }

    // 到点且今天还没自动同步过：若登录状态未知或已失效，先重新探测（最多每 10 分钟一次）。
    let (login_state, last_probe) = {
        let Ok(st) = state().lock() else {
            return;
        };
        (st.login.clone(), st.last_probe_at)
    };
    if !login_state.is_logged_in() {
        if last_probe.elapsed() < Duration::from_secs(600) {
            return;
        }
        let probe = probe_login(&cfg);
        let logged = matches!(&probe, LoginProbe::LoggedIn(_));
        let Ok(mut st) = state().lock() else {
            return;
        };
        st.login = match probe {
            LoginProbe::LoggedIn(i) => LoginStatus::LoggedIn { nickname: i.nickname },
            LoginProbe::LoggedOut(_) => LoginStatus::LoggedOut,
            LoginProbe::Error(e) => LoginStatus::Error(e),
        };
        st.last_probe_at = Instant::now();
        if !logged || st.busy.is_some() {
            return;
        }
    }

    let Ok(mut st) = state().lock() else {
        return;
    };
    if st.busy.is_some() || st.cfg.last_auto_date == today {
        return;
    }
    st.cfg.last_auto_date = today.clone();
    save_cfg(&st.cfg);
    let auto_time = st.cfg.auto_time.clone();
    if lagging {
        st.push_log(format!(
            "检测到本地行情落后于最新交易日（{today}），提前开始自动增量同步"
        ));
    } else {
        st.push_log(format!(
            "到达自动同步时间（{auto_time}，{today}），开始自动增量同步"
        ));
    }
    st.start_sync(root);
    ctx.request_repaint();
}

// ==================== 对外接口（供 main.rs / pages.rs 调用） ====================

/// 启动夸克网盘自动更新状态与后台调度线程（幂等；由 `ThsState::new` 在应用启动时调用一次）。
pub fn ensure_started(ctx: &egui::Context) {
    if QUARK.get().is_some() {
        return;
    }
    let st = QuarkState {
        ctx: ctx.clone(),
        cfg: load_cfg(),
        login: LoginStatus::Unknown,
        busy: None,
        rx: None,
        log: Vec::new(),
        login_url: None,
        message: None,
        need_db_sync: false,
        need_info_refresh: false,
        last_probe_at: Instant::now() - Duration::from_secs(3600),
        root_hint: String::new(),
        local_manifest_path: String::new(),
        local_manifest_mtime: None,
        local_manifest_version: String::new(),
        local_manifest_built_at: String::new(),
        upstream: None,
        upstream_error: None,
        upstream_checked_at: None,
        upstream_busy: false,
    };
    if QUARK.set(Mutex::new(st)).is_err() {
        return;
    }
    // 启动探测登录态：最多等 1.2 秒（get-user-info 通常约 0.5 秒），超时则留在后台继续探测，
    // 首帧即可显示「未登录 / 已登录」，又不会因 CLI 卡住而拖住启动。
    let (tx, rx) = mpsc::channel::<()>();
    let cfg2 = load_cfg();
    let ctx_probe = ctx.clone();
    std::thread::spawn(move || {
        let probe = probe_login(&cfg2);
        apply_startup_probe(probe);
        let _ = tx.send(());
        ctx_probe.request_repaint();
    });
    let _ = rx.recv_timeout(Duration::from_millis(1200));
    let ctx2 = ctx.clone();
    std::thread::spawn(move || scheduler_loop(ctx2));
    // 扩展数据采集（ext_data）状态与每日自动调度。
    crate::pages::ext::ensure_started(ctx);
    // 日线新鲜度检查与腾讯备用源增量同步（ext_data/spare_daily）。
    crate::pages::daily_sync::ensure_started(ctx);
}

/// 同步成功后是否需要触发 qdata 分片库同步（数据页读取）。
pub fn need_db_sync() -> bool {
    QUARK
        .get()
        .and_then(|m| m.lock().ok())
        .map(|st| st.need_db_sync)
        .unwrap_or(false)
}

/// 清除分片库同步标记（数据页已提交 `App::start_db_sync(false)` 后调用）。
pub fn clear_need_db_sync() {
    if let Some(m) = QUARK.get() {
        if let Ok(mut st) = m.lock() {
            st.need_db_sync = false;
        }
    }
}

/// 同步成功后是否需要重新体检数据（读取并清除标记）。
pub fn take_need_info_refresh() -> bool {
    match QUARK.get() {
        Some(m) => match m.lock() {
            Ok(mut st) => {
                let v = st.need_info_refresh;
                st.need_info_refresh = false;
                v
            }
            Err(_) => false,
        },
        None => false,
    }
}

// ==================== 界面 ====================

/// 本地最新交易日与上游 `data_status.json` 的 `latest_date` 对比：本地滞后时返回提示文案。
fn lag_message(
    last_day: Option<i32>,
    upstream: Option<&qupstream::upstream::QuarkDataStatus>,
) -> Option<String> {
    let u = upstream?;
    let up = qcore::date::parse_date(&u.latest_date)?;
    let local = last_day?;
    if local < up {
        Some(format!(
            "本地数据滞后：本地最新交易日 {}，上游 data_status.json 最新日期 {}（manifest {}），请点击「立即同步」",
            date_full(local),
            u.latest_date,
            if u.manifest_version.is_empty() { "-" } else { u.manifest_version.as_str() }
        ))
    } else {
        None
    }
}

/// 数据管理页的「夸克网盘自动更新」卡片。`root` 为当前数据目录，`last_day` 为数据体检得到的最新交易日。
pub fn view(ui: &mut egui::Ui, root: &str, last_day: Option<i32>) {
    let Some(m) = QUARK.get() else {
        return;
    };
    let Ok(mut st) = m.lock() else {
        return;
    };
    st.poll();
    if st.root_hint != root {
        st.root_hint = root.to_string();
    }
    st.refresh_local_manifest(Path::new(root));

    let mut do_sync = false;
    let mut do_check = false;
    let mut do_login = false;

    card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        // ---- 标题行 ----
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            section_title(ui, "夸克网盘自动更新");
            ui.label(
                RichText::new("a-stock-quark 每日增量同步 · 只下载新增/更新文件并逐个校验 SHA256")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            let (ptext, pcolor): (&str, Color32) = match (&st.busy, &st.login) {
                (Some(Busy::Sync), _) => ("同步中…", STATUS_BUSY),
                (Some(Busy::Login), _) => ("等待授权…", STATUS_BUSY),
                (Some(Busy::CheckLogin), _) => ("检测登录…", STATUS_BUSY),
                (None, LoginStatus::LoggedIn { .. }) => ("已登录", ACCENT),
                (None, LoginStatus::LoggedOut) => ("未登录", UP),
                (None, LoginStatus::Error(_)) => ("检测异常", UP),
                (None, LoginStatus::Checking) => ("检测登录…", STATUS_BUSY),
                (None, LoginStatus::Unknown) => ("检测登录…", STATUS_BUSY),
            };
            pill(ui, ptext, pcolor);
        });
        ui.add_space(6.0);

        // ---- 状态表 ----
        egui::Grid::new("quark_grid")
            .num_columns(2)
            .spacing([22.0, 7.0])
            .show(ui, |ui| {
                let acct = match &st.login {
                    LoginStatus::LoggedIn { nickname } => {
                        if nickname.is_empty() {
                            "已登录".to_string()
                        } else {
                            format!("已登录（{nickname}）")
                        }
                    }
                    LoginStatus::LoggedOut => "未登录（点击「登录夸克网盘」在浏览器完成授权）".to_string(),
                    LoginStatus::Checking => "检测中…".to_string(),
                    LoginStatus::Error(e) => format!("检测失败：{e}"),
                    LoginStatus::Unknown => "正在检测登录状态…".to_string(),
                };
                kv(ui, "夸克网盘账号", &acct);
                let last_sync = if st.cfg.last_sync_at.is_empty() {
                    "尚未同步".to_string()
                } else if st.cfg.last_sync_summary.is_empty() {
                    st.cfg.last_sync_at.clone()
                } else {
                    format!("{} · {}", st.cfg.last_sync_at, st.cfg.last_sync_summary)
                };
                kv(ui, "上次同步", &last_sync);
                let day = last_day.map(date_full).unwrap_or_else(|| "-".into());
                kv(ui, "数据最新日期", &day);
                let local_ver = if st.local_manifest_version.is_empty() {
                    "-".to_string()
                } else if st.local_manifest_built_at.is_empty() {
                    st.local_manifest_version.clone()
                } else {
                    format!("{}（生成于 {}）", st.local_manifest_version, st.local_manifest_built_at)
                };
                kv(ui, "本地数据版本", &local_ver);
                let up_text = if let Some(u) = &st.upstream {
                    format!(
                        "最新交易日 {} · manifest {}",
                        u.latest_date,
                        if u.manifest_version.is_empty() { "-" } else { u.manifest_version.as_str() }
                    )
                } else if let Some(e) = &st.upstream_error {
                    format!("检测失败：{e}")
                } else if st.upstream_busy {
                    "检测中…".to_string()
                } else {
                    "未检测".to_string()
                };
                kv(ui, "上游最新数据", &up_text);
                ui.end_row();

                // 自动同步开关（仅交易日、已登录时生效）
                ui.label(RichText::new("自动同步").size(FS_SMALL).color(MUTED));
                ui.horizontal_wrapped(|ui| {
                    let mut on = st.cfg.auto_sync;
                    if ui.checkbox(&mut on, RichText::new("每日收盘后自动同步").size(FS_SMALL).color(TEXT)).changed() {
                        st.cfg.auto_sync = on;
                        save_cfg(&st.cfg);
                    }
                    ui.label(
                        RichText::new(format!(
                            "（交易日 {} 之后、已登录且当天未同步时自动触发；增量下载，不重复下载）",
                            st.cfg.auto_time
                        ))
                        .size(FS_MICRO)
                        .color(FAINT),
                    );
                });
                ui.end_row();

                // 分享链接（可改）
                ui.label(RichText::new("网盘分享链接").size(FS_SMALL).color(MUTED));
                let mut url = st.cfg.share_url.clone();
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut url)
                        .desired_width(380.0)
                        .hint_text(DEFAULT_SHARE_URL)
                        .font(egui::TextStyle::Monospace),
                );
                if resp.lost_focus() && resp.changed() {
                    let u = url.trim().to_string();
                    st.cfg.share_url = if u.is_empty() { DEFAULT_SHARE_URL.to_string() } else { u };
                    save_cfg(&st.cfg);
                }
                ui.end_row();
            });
        ui.add_space(8.0);

        // ---- 本地 vs 上游：滞后提示 / 已是最新 ----
        if let Some(msg) = lag_message(last_day, st.upstream.as_ref()) {
            ui.label(RichText::new(msg).size(FS_SMALL).color(UP));
            ui.add_space(6.0);
        } else if let (Some(up), Some(local)) = (st.upstream.as_ref(), last_day) {
            if qcore::date::parse_date(&up.latest_date).map(|d| local >= d).unwrap_or(false) {
                ui.label(
                    RichText::new(format!(
                        "本地数据已是最新：最新交易日 {}，与上游 data_status.json（{}）一致",
                        date_full(local),
                        up.latest_date
                    ))
                    .size(FS_SMALL)
                    .color(ACCENT),
                );
                ui.add_space(6.0);
            }
        }

        // ---- 操作按钮 ----
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let busy = st.busy.is_some();
            let sync_label = if st.busy == Some(Busy::Sync) { "同步中…" } else { "立即同步" };
            if primary_button_sized(ui, sync_label, !busy, 96.0, 30.0) {
                do_sync = true;
            }
            let check_label = if st.busy == Some(Busy::CheckLogin) { "检测中…" } else { "检测登录" };
            if ghost_button(ui, check_label) && !busy {
                do_check = true;
            }
            let login_label = if st.busy == Some(Busy::Login) { "等待授权…" } else { "登录夸克网盘" };
            if ghost_button(ui, login_label) && !busy {
                do_login = true;
            }
            if let Some((ok, text)) = &st.message {
                let color = if *ok { ACCENT } else { UP };
                ui.label(RichText::new(text.as_str()).size(FS_SMALL).color(color));
            }
        });

        // ---- 进行中提示 ----
        if let Some(b) = st.busy {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                let hint = match b {
                    Busy::Sync => "正在后台同步（仅下载新增/更新文件并校验 SHA256），可继续其它操作…",
                    Busy::Login => "已启动登录：请在浏览器打开的夸克网盘授权页完成登录（约 60 秒内有效）…",
                    Busy::CheckLogin => "正在检测夸克网盘登录状态…",
                };
                ui.label(RichText::new(hint).size(FS_SMALL).color(ACCENT));
            });
        }
        if let Some(url) = st.login_url.clone() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("授权链接（浏览器未自动打开时可手动点击）：").size(FS_SMALL).color(MUTED));
                ui.hyperlink_to(
                    RichText::new("打开夸克网盘授权页").size(FS_SMALL).color(ACCENT),
                    url,
                );
            });
        }

        // ---- 日志（最新在上） ----
        if !st.log.is_empty() {
            ui.add_space(6.0);
            hairline_soft(ui);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("同步日志").size(FS_SMALL).color(MUTED));
                ui.label(
                    RichText::new(format!("最新在上 · 共 {} 行", st.log.len()))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            egui::ScrollArea::vertical()
                .id_salt("quark_log")
                .max_height(150.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for line in st.log.iter().rev() {
                        ui.add(egui::Label::new(mono(line.as_str(), 11.0, TEXT)).wrap());
                    }
                });
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new("说明：同步由内置 Rust 模块 qupstream（移植自 a-stock-quark 的 sync_datahub.py，仓库内不含 .py）在后台线程执行，只下载 qdata 核心数据集用到的文件（日线/复权/指数/涨跌停/股本/ST/主表/交易日历），单个文件超过 50MB 的会跳过；同步完成后自动刷新体检并触发分片库同步。配置保存在 .cache/settings.json 的 quark 段。")
                .size(FS_MICRO)
                .color(FAINT),
        );
    });

    // 上游 data_status.json 探测：首次进入、同步完成后、或距上次检测超过 10 分钟时在后台刷新。
    let need_probe = st
        .upstream_checked_at
        .map(|t| t.elapsed() > Duration::from_secs(600))
        .unwrap_or(true);
    if need_probe && !st.upstream_busy {
        st.start_upstream_probe();
    }
    if do_sync {
        st.start_sync(PathBuf::from(root));
    }
    if do_check {
        st.start_check_login();
    }
    if do_login {
        st.start_login();
    }
    // 让重绘在后台任务运行时保持活跃（轮询通道用）。
    if st.busy.is_some() || st.upstream_busy {
        st.ctx.request_repaint_after(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(latest_date: &str, manifest_version: &str) -> qupstream::upstream::QuarkDataStatus {
        qupstream::upstream::QuarkDataStatus {
            latest_date: latest_date.to_string(),
            manifest_version: manifest_version.to_string(),
            updated_at: String::new(),
            file_count: 0,
            manifest_sha256: String::new(),
        }
    }

    #[test]
    fn lag_message_warns_when_local_is_behind_upstream() {
        let up = status("2026-12-28", "v2.20261228.180438");
        let local = qcore::date::parse_date("2026-12-25").expect("date");
        let msg = lag_message(Some(local), Some(&up)).expect("lagging local data should warn");
        assert!(msg.contains("2026-12-25"), "msg = {msg}");
        assert!(msg.contains("2026-12-28"), "msg = {msg}");
        assert!(msg.contains("v2.20261228.180438"), "msg = {msg}");
    }

    #[test]
    fn lag_message_is_silent_when_local_is_up_to_date_or_unknown() {
        let up = status("2026-12-28", "v2.20261228.180438");
        let same = qcore::date::parse_date("2026-12-28").expect("date");
        let ahead = qcore::date::parse_date("2026-12-29").expect("date");
        let behind = qcore::date::parse_date("2026-12-25").expect("date");
        assert!(lag_message(Some(same), Some(&up)).is_none());
        assert!(lag_message(Some(ahead), Some(&up)).is_none());
        assert!(lag_message(None, Some(&up)).is_none());
        assert!(lag_message(Some(behind), None).is_none());
        let bad = status("not-a-date", "v");
        assert!(lag_message(Some(behind), Some(&bad)).is_none());
    }

    #[test]
    fn manifest_fallback_reads_db_sync_state_when_manifest_missing() {
        let dir = std::env::temp_dir().join(format!(
            "rq_quark_dbonly_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // 空库目录：返回空串（不报错、不 panic）
        assert_eq!(manifest_fallback_from_db_dir(&dir), (String::new(), String::new()));
        // 仅有 .db_only 标记的数据根 + sync_state：版本/时间从库状态回退
        std::fs::write(
            qcore::paths::db_only_marker_path(&dir),
            qcore::paths::db_only_marker_content(Some("v2.20261229.180000")),
        )
        .unwrap();
        std::fs::write(
            dir.join("sync_state"),
            "v2.20261229.180000|abc123|2026-12-29T18:10:00+08:00\n",
        )
        .unwrap();
        assert_eq!(
            manifest_fallback_from_db_dir(&dir),
            (
                "v2.20261229.180000".to_string(),
                "2026-12-29T18:10:00+08:00".to_string()
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
