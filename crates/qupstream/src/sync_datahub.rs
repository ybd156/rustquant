//! a-stock-quark 增量同步（Rust 移植自上游 https://github.com/insogao/a-stock-quark 的 `sync_datahub.py`）。
//!
//! 行为与适配版 Python 脚本等价：
//! - 通过官方夸克 CLI（`quark-drive.cjs`）读取分享目录的 `manifest.json`，只下载新增或变化的文件（单文件严格 < 50 MB），
//!   逐个校验 SHA256 后原子替换；不删除 manifest 之外的本地文件；
//! - 默认只同步 qdata 核心数据集用到的前缀，`prefixes` 可覆盖，`all` 同步全部；
//! - 进度通过回调输出（CLI 写 stderr），最终摘要以单行 JSON 写到 stdout（CLI），供桌面端实时展示与解析；
//! - 退出码：0 成功；1 读取远端/参数错误（stdout 为 `{"ok":false,"error":...}`）；2 有文件校验失败。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const MAX_AUTO_DOWNLOAD_BYTES: u64 = 50_000_000; // strictly < 50 MB
pub const PAGE_SIZE: usize = 50; // entries per share-detail page

/// 公开分享链接（a-stock-quark 主数据集，提取码已带在 URL 里）。
pub const DEFAULT_SHARE_URL: &str = "https://pan.quark.cn/s/363de4ac7e04?pwd=D7f8";
/// 默认转存到的网盘目录名（相对网盘根）。网盘目录里的 fid 才是可 `browse`/`download` 的 fid；
/// 分享链接自己的 fid 直接 download 会报 `21001 文件找不到`，所以必须「先转存再读网盘目录」。
pub const DEFAULT_SAVE_DIR: &str = "quant_data_latest";
/// 默认同步范围：与 qdata 核心数据集（日线/复权/指数/涨跌停/股本/ST/主表/交易日历）一致。
pub const DEFAULT_PREFIXES: &[&str] = &[
    "stock/1d/",
    "stock/adj_factor/",
    "index/1d/",
    "reference/price_limits/",
    "reference/share_capital_daily/",
    "reference/st_history.parquet",
    "reference/securities_master.parquet",
    "reference/trade_calendar.parquet",
];

pub fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("打开 {} 失败：{e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                    out.push(hi * 16 + lo);
                    i += 3;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Return (url without query, passcode from ?pwd= or "").
pub fn split_share_url(url: &str) -> (String, String) {
    let no_frag = url.split('#').next().unwrap_or("");
    let (base, query) = match no_frag.split_once('?') {
        Some((b, q)) => (b, q),
        None => (no_frag, ""),
    };
    let mut pwd = String::new();
    for kv in query.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k == "pwd" {
                pwd = percent_decode(v);
                break;
            }
        }
    }
    (base.to_string(), pwd)
}

pub fn normalize_prefixes(prefixes: &[String]) -> Vec<String> {
    prefixes
        .iter()
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            p.replace('\\', "/")
                .trim_start_matches(|c| c == '.' || c == '/')
                .to_string()
        })
        .collect()
}

/// True when no prefix is given or the path starts with one of them.
pub fn path_selected(rel_path: &str, prefixes: &[String]) -> bool {
    prefixes.is_empty() || prefixes.iter().any(|p| rel_path.starts_with(p.as_str()))
}

/// True when a directory can hold selected files (used to prune the remote walk).
pub fn dir_may_contain(rel_dir: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return true;
    }
    let d = format!("{}/", rel_dir.trim_end_matches('/'));
    prefixes.iter().any(|p| {
        p.starts_with(&d) || {
            let pd = if p.ends_with('/') { p.clone() } else { format!("{p}/") };
            d.starts_with(&pd)
        }
    })
}

/// 拆掉网盘重名副本后缀：`manifest(1).json` / `name.ext(1)` -> (`manifest.json` / `name.ext`, true)。
/// `saveas` 重复转存会生成 `(N)` 副本，规范化后与原名落到同一个相对路径，由 updated_at 决定取哪份。
pub fn split_dup_suffix(name: &str) -> (String, bool) {
    // 形如 "name.ext(1)" / "name(1)"
    if let Some(open) = name.rfind('(') {
        if let Some(digits) = name[open + 1..].strip_suffix(')') {
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return (name[..open].to_string(), true);
            }
        }
    }
    // 形如 "manifest(1).json"
    if let Some(open) = name.rfind('(') {
        let rest = &name[open..];
        if let Some(close) = rest.find(')') {
            let digits = &rest[1..close];
            let tail = &rest[close + 1..];
            if !digits.is_empty()
                && digits.chars().all(|c| c.is_ascii_digit())
                && tail.starts_with('.')
                && tail.len() > 1
            {
                return (format!("{}{}", &name[..open], tail), true);
            }
        }
    }
    (name.to_string(), false)
}

/// Join a relative POSIX path (from manifest / remote index) onto a local root.
fn rel_join(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.split('/') {
        if !seg.is_empty() {
            p.push(seg);
        }
    }
    p
}

#[derive(Clone, Debug)]
pub struct RemoteEntry {
    pub fid: String,
    pub size: u64,
    pub updated_at: i64,
}

/// 网盘里已转存的分享目录（`get-share-saved-dir` 的返回）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedDir {
    pub pdir_fid: String,
    pub pdir_name: String,
}

/// Abstraction over the quark-drive CLI invocation so tests can inject a fake runner.
pub trait CliRunner: Send + Sync {
    fn run(&self, args: &[String]) -> Result<Value, String>;
}

/// Production runner: spawn `node quark-drive.cjs <args> --session-id ... --session-input ...`,
/// scanning stdout for the last JSON line whose `type == "result"` (retries up to 3 times).
pub struct NodeCliRunner {
    pub node: String,
    pub cli_path: String,
    pub session_id: String,
}

fn is_wsl() -> bool {
    std::fs::read_to_string("/proc/version")
        .map(|s| {
            let l = s.to_ascii_lowercase();
            l.contains("microsoft") || l.contains("wsl")
        })
        .unwrap_or(false)
}

/// 夸克 CLI 需要 DSH 会话环境变量才能工作；从 `.../.dsh/skills/.../quark-drive.cjs`
/// 的路径反推 `.dsh` 目录（桌面端从资源管理器启动时没有这些环境变量）。
fn dsh_home_from_cli(cli: &str) -> Option<PathBuf> {
    let p = Path::new(cli);
    p.ancestors()
        .find(|a| a.file_name().map(|n| n == ".dsh").unwrap_or(false))
        .map(|a| a.to_path_buf())
}

/// `/mnt/c/Users/Z/...` -> `C:\Users\Z\...`（WSL 下调 Windows 程序时需要）。
fn wsl_to_win_path(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let rest = s.strip_prefix("/mnt/")?;
    let mut ch = rest.chars();
    let drive = ch.next()?.to_ascii_uppercase();
    if ch.next()? != '/' {
        return None;
    }
    Some(format!("{}:\\{}", drive, rest[2..].replace('/', "\\")))
}

/// WSL 路径转为 Windows 侧程序可访问的路径：`/mnt/<盘>/...` 转盘符；其余（如工作区 ext4 路径）
/// 转成 `\\wsl.localhost\<distro>\...` UNC 路径，供 Windows 侧 node 读写下载目录。
fn wsl_path_to_windows(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    if s.starts_with("/mnt/") {
        return wsl_to_win_path(p);
    }
    if !s.starts_with('/') {
        return None;
    }
    let distro = std::env::var("WSL_DISTRO_NAME").unwrap_or_else(|_| "Ubuntu".to_string());
    let rel = s.trim_start_matches('/').replace('/', "\\");
    Some(format!("\\\\wsl.localhost\\{}\\{}", distro, rel))
}

/// 跨文件系统移动：先尝试 rename；WSL 下 Windows 临时目录（/mnt/c，NTFS）与工作区（ext4）
/// 不同盘时 rename 返回 EXDEV，退化为复制后删除源文件。
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to)?;
    let _ = fs::remove_file(from);
    Ok(())
}

/// 夸克 CLI 的临时目录根：WSL 且用 Windows 侧 node 时放到 Windows 用户 Temp（NTFS 支持硬链接，
/// CLI 的 browse 结果落盘会做 link；工作区 ext4 经 \\wsl.localhost 不支持 link）。
fn cli_staging_root(cli: &str, local_dir: &Path) -> (PathBuf, bool) {
    if is_wsl() && cli.starts_with("/mnt/") {
        if let Some(home) = dsh_home_from_cli(cli).and_then(|h| h.parent().map(|p| p.to_path_buf())) {
            let temp = home.join("AppData/Local/Temp");
            if temp.is_dir() {
                return (temp, true);
            }
            return (home, true);
        }
    }
    (local_dir.to_path_buf(), false)
}

/// Windows 程序返回的路径（`C:\Users\...`）转回 WSL 路径（`/mnt/c/Users/...`）；
/// 非盘符路径原样返回。Windows 侧 node 写出的 browse JSONL / 下载文件路径需要它才能被 Linux 读取。
fn win_to_wsl_path(fp: &str) -> PathBuf {
    let mut s = fp.trim();
    // 原生 Windows 上 CLI 返回的就是本机可用路径（C:\...），不能转成 /mnt/c/...；
    // 只有 WSL 里跨到 Windows 侧 node 才需要把盘符/UNC 路径转回 Linux 路径。
    if !is_wsl() {
        return PathBuf::from(s);
    }
    if let Some(rest) = s.strip_prefix("\\\\?\\") {
        s = rest;
    }
    // Windows 侧 node 写到工作区的文件可能返回 \\wsl.localhost\<distro>\... 或 \\wsl$\<distro>\...
    for prefix in ["\\\\wsl.localhost\\", "\\\\wsl$\\"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if let Some((_distro, path)) = rest.split_once('\\') {
                return PathBuf::from(format!("/{}", path.replace('\\', "/")));
            }
        }
    }
    let bytes = s.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = s[3..].replace('\\', "/");
        return PathBuf::from(format!("/mnt/{drive}/{rest}"));
    }
    PathBuf::from(s)
}

impl CliRunner for NodeCliRunner {
    fn run(&self, args: &[String]) -> Result<Value, String> {
        let mut full_args: Vec<String> = args.to_vec();
        full_args.extend([
            "--session-id".to_string(),
            self.session_id.clone(),
            "--session-input".to_string(),
            "sync datahub".to_string(),
        ]);
        let dsh_home = dsh_home_from_cli(&self.cli_path);
        let node_is_exe = Path::new(&self.node)
            .extension()
            .map(|e| e.to_string_lossy().eq_ignore_ascii_case("exe"))
            .unwrap_or(false);
        let use_wsl_win_node = is_wsl() && node_is_exe && self.cli_path.starts_with("/mnt/");
        if use_wsl_win_node {
            // Windows 侧 node 看不懂 POSIX 路径：把 --task-dir / --output-dir 等绝对路径转成
            // 盘符或 \\wsl.localhost UNC 路径（URL、选项名等不以 '/' 开头，不受影响）。
            full_args = full_args
                .into_iter()
                .map(|a| {
                    if a.starts_with('/') {
                        wsl_path_to_windows(Path::new(&a)).unwrap_or(a)
                    } else {
                        a
                    }
                })
                .collect();
        }
        let mut cmd = if use_wsl_win_node {
            // WSL 下直接执行 Windows 侧 node.exe（不经 cmd.exe，避免文件 fid 里的 '&' 被当命令分隔符），
            // 通过 WSLENV 把 DSH_SESSION_ID / DSH_HOME 传给 Windows 进程，复用 Windows 侧夸克登录态。
            let _node_win = wsl_to_win_path(Path::new(&self.node))
                .ok_or_else(|| format!("无法转换 node 路径：{}", self.node))?;
            let cli_win = wsl_to_win_path(Path::new(&self.cli_path))
                .ok_or_else(|| format!("无法转换夸克 CLI 路径：{}", self.cli_path))?;
            let home_win = dsh_home
                .as_deref()
                .and_then(wsl_to_win_path)
                .ok_or_else(|| "找不到 Windows 侧 DSH_HOME（.dsh 目录）".to_string())?;
            let mut c = Command::new(&self.node);
            c.arg(&cli_win).args(&full_args);
            c.env("DSH_SESSION_ID", "rustquant-desktop")
                .env("DSH_HOME", &home_win);
            // WSLENV 控制 WSL→Windows 的变量透传；未列出的自定义变量不会出现在 Windows 进程里。
            let cur = std::env::var("WSLENV").unwrap_or_default();
            let missing: Vec<&str> = ["DSH_SESSION_ID", "DSH_HOME"]
                .into_iter()
                .filter(|v| !cur.split(':').any(|p| p.split('/').next() == Some(*v)))
                .collect();
            if !missing.is_empty() {
                let add = missing.join(":");
                let new_val = if cur.is_empty() { add } else { format!("{cur}:{add}") };
                c.env("WSLENV", new_val);
            }
            if let Some(home) = dsh_home.as_deref().and_then(|h| h.parent()) {
                c.current_dir(home);
            }
            c
        } else {
            let mut c = Command::new(&self.node);
            c.arg(&self.cli_path).args(&full_args);
            c.env("DSH_SESSION_ID", "rustquant-desktop");
            if let Some(home) = &dsh_home {
                c.env("DSH_HOME", home);
            }
            c
        };
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut last_out = String::new();
        let mut last_err = String::new();
        for attempt in 1..=3u64 {
            let out = match cmd.output() {
                Ok(o) => o,
                Err(e) => return Err(format!("找不到 node 可执行文件 '{}': {e}", self.node)),
            };
            last_out = String::from_utf8_lossy(&out.stdout).into_owned();
            last_err = String::from_utf8_lossy(&out.stderr).into_owned();
            let lines: Vec<&str> = last_out
                .lines()
                .map(|l| l.trim())
                .filter(|l| l.starts_with('{'))
                .collect();
            for ln in lines.iter().rev() {
                if let Ok(obj) = serde_json::from_str::<Value>(ln) {
                    if obj.get("type").and_then(|x| x.as_str()) == Some("result") {
                        return Ok(obj);
                    }
                }
            }
            if attempt < 3 {
                std::thread::sleep(Duration::from_secs(2 * attempt));
            }
        }
        Err(format!(
            "Quark CLI returned no result JSON: {} {}",
            truncate_chars(&last_out, 200),
            truncate_chars(&last_err, 200)
        ))
    }
}

/// Thin wrapper around the official quark-drive CLI for share browsing & download.
pub struct QuarkShareClient {
    pub cli_path: String,
    pub share_url: String,
    pub passcode: String,
    pub session_id: String,
    pub prefixes: Vec<String>,
    pub node: String,
    runner: Box<dyn CliRunner>,
}

impl QuarkShareClient {
    pub fn new(
        cli_path: &str,
        share_url: &str,
        passcode: &str,
        session_id: &str,
        prefixes: &[String],
        node: &str,
    ) -> Self {
        let (base, url_pwd) = split_share_url(share_url);
        let pass = if passcode.is_empty() { url_pwd } else { passcode.to_string() };
        let runner = NodeCliRunner {
            node: node.to_string(),
            cli_path: cli_path.to_string(),
            session_id: session_id.to_string(),
        };
        Self {
            cli_path: cli_path.to_string(),
            share_url: base,
            passcode: pass,
            session_id: session_id.to_string(),
            prefixes: normalize_prefixes(prefixes),
            node: node.to_string(),
            runner: Box::new(runner),
        }
    }

    /// Replace the CLI runner (used by tests with a fake runner).
    pub fn with_runner(mut self, runner: Box<dyn CliRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// The CLI only honours the passcode for sub-folders when it is part of the URL.
    pub fn share_args(&self) -> Vec<String> {
        if !self.passcode.is_empty() {
            vec![
                "share-detail".to_string(),
                "--url".to_string(),
                format!("{}?pwd={}", self.share_url, self.passcode),
                "--passcode".to_string(),
                self.passcode.clone(),
            ]
        } else {
            vec!["share-detail".to_string(), "--url".to_string(), self.share_url.clone()]
        }
    }

    fn run(&self, args: &[String]) -> Result<Value, String> {
        self.runner.run(args)
    }

    /// 带提取码的分享 URL（CLI 对子目录分享只在 URL 带 pwd 时生效）。
    pub fn url_with_pwd(&self) -> String {
        if self.passcode.is_empty() {
            self.share_url.clone()
        } else {
            format!("{}?pwd={}", self.share_url, self.passcode)
        }
    }

    /// 网盘里已转存的分享目录（`get-share-saved-dir`）；尚未转存返回 `None`。
    pub fn saved_dir(&self) -> Result<Option<SavedDir>, String> {
        let args = vec![
            "get-share-saved-dir".to_string(),
            "--url".to_string(),
            self.url_with_pwd(),
        ];
        let res = self.run(&args)?;
        if res.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Ok(None);
        }
        let fid = res.pointer("/data/pdir_fid").and_then(|v| v.as_str()).unwrap_or("");
        if fid.is_empty() {
            return Ok(None);
        }
        let name = res.pointer("/data/pdir_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        Ok(Some(SavedDir {
            pdir_fid: fid.to_string(),
            pdir_name: name,
        }))
    }

    /// 分享自上次转存后新增/更新的文件数（`get-share-update-files`）。
    pub fn share_update_count(&self) -> Result<u64, String> {
        let args = vec![
            "get-share-update-files".to_string(),
            "--url".to_string(),
            self.url_with_pwd(),
        ];
        let res = self.run(&args)?;
        if res.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(format!("get-share-update-files failed: {res}"));
        }
        Ok(res
            .pointer("/data/file_count")
            .and_then(|v| v.as_u64())
            .or_else(|| res.pointer("/data/total").and_then(|v| v.as_u64()))
            .unwrap_or(0))
    }

    /// 首次转存：把分享保存到网盘目录 `to_dir`（相对网盘根，如 `quant_data_latest`）。
    pub fn save_share(&self, to_dir: &str) -> Result<(), String> {
        let mut args = vec!["saveas".to_string(), "--url".to_string(), self.url_with_pwd()];
        let dir = to_dir.trim();
        if !dir.is_empty() {
            args.push("--to-pdir-path".to_string());
            args.push(dir.to_string());
        }
        let res = self.run(&args)?;
        if res.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(format!("saveas failed: {res}"));
        }
        Ok(())
    }

    /// 增量转存：只把分享里新增/更新的文件写入上次转存目录（`saveas-update`）。
    pub fn save_share_update(&self) -> Result<(), String> {
        let args = vec!["saveas-update".to_string(), "--url".to_string(), self.url_with_pwd()];
        let res = self.run(&args)?;
        if res.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(format!("saveas-update failed: {res}"));
        }
        Ok(())
    }

    /// 确保分享已转存到自己的网盘并追平更新，返回网盘保存目录（fid 每次现查，不缓存）。
    pub fn ensure_saved(&self, save_dir: &str, progress: &mut dyn FnMut(&str)) -> Result<SavedDir, String> {
        if let Some(sd) = self.saved_dir()? {
            match self.share_update_count() {
                Ok(0) => {}
                Ok(n) => {
                    progress(&format!("分享有 {n} 个新增/更新文件，增量转存到网盘目录 {}…", sd.pdir_name));
                    self.save_share_update()?;
                }
                Err(e) => progress(&format!("检查分享更新失败（忽略，直接使用已转存目录）: {e}")),
            }
            return Ok(sd);
        }
        let dir = if save_dir.trim().is_empty() { DEFAULT_SAVE_DIR } else { save_dir.trim() };
        progress(&format!("分享尚未转存，首次转存到网盘目录 {dir}…"));
        self.save_share(dir)?;
        self.saved_dir()?
            .ok_or_else(|| format!("转存后仍未找到网盘保存目录 {dir}"))
    }

    /// 列出网盘目录全部条目（`browse --all --task-dir`，完整结果在 CLI 写出的 JSONL 文件里）。
    pub fn browse_dir(&self, pdir_fid: &str, task_dir: &Path) -> Result<Vec<Value>, String> {
        // quark-drive CLI 的 `browse --task-dir` 要求目录已存在（否则返回 ENOENT），这里先建好。
        fs::create_dir_all(task_dir)
            .map_err(|e| format!("create_dir_all {}: {e}", task_dir.display()))?;
        let args = vec![
            "browse".to_string(),
            "--parent-fid".to_string(),
            pdir_fid.to_string(),
            "--all".to_string(),
            "--task-dir".to_string(),
            task_dir.to_string_lossy().into_owned(),
        ];
        let res = self.run(&args)?;
        if res.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(format!("browse failed for pdir={pdir_fid}: {res}"));
        }
        let data = res.get("data").cloned().unwrap_or(Value::Null);
        if let Some(fp) = data.get("file_path").and_then(|v| v.as_str()) {
            if !fp.is_empty() {
                let read_path = win_to_wsl_path(fp);
                let text = fs::read_to_string(&read_path)
                    .map_err(|e| format!("读取 browse 结果失败 {fp}: {e}"))?;
                let mut out = Vec::new();
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        out.push(v);
                    }
                }
                return Ok(out);
            }
        }
        Ok(data.get("file_list").and_then(|v| v.as_array()).cloned().unwrap_or_default())
    }

    /// 递归列出网盘保存目录：相对 POSIX 路径 -> RemoteEntry。
    /// 网盘 fid 含易变前缀（`~...|suffix`），所以每次同步都现 browse 现下载，不缓存 fid。
    pub fn list_drive_tree(
        &self,
        root_fid: &str,
        task_dir: &Path,
    ) -> Result<HashMap<String, RemoteEntry>, String> {
        let mut index = HashMap::new();
        self.walk_drive(root_fid, "", task_dir, &mut index)?;
        Ok(index)
    }

    fn walk_drive(
        &self,
        pdir_fid: &str,
        prefix: &str,
        task_dir: &Path,
        index: &mut HashMap<String, RemoteEntry>,
    ) -> Result<(), String> {
        for it in self.browse_dir(pdir_fid, task_dir)? {
            let raw_name = it.get("filename").and_then(|x| x.as_str()).unwrap_or("");
            if raw_name.is_empty() {
                continue;
            }
            let (name, is_dup) = split_dup_suffix(raw_name);
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let fid = it.get("fid").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if it.get("file_type").and_then(|x| x.as_str()) == Some("0") {
                if dir_may_contain(&rel, &self.prefixes) {
                    self.walk_drive(&fid, &rel, task_dir, index)?;
                }
            } else {
                let size = it.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
                let updated_at = it.get("updated_at").and_then(|x| x.as_i64()).unwrap_or(0);
                let entry = RemoteEntry { fid, size, updated_at };
                let replace = match index.get(&rel) {
                    None => true,
                    Some(old) => updated_at > old.updated_at || (updated_at == old.updated_at && !is_dup),
                };
                if replace {
                    index.insert(rel, entry);
                }
            }
        }
        Ok(())
    }

    /// Recursively map relative POSIX paths -> RemoteEntry in the shared folder.
    pub fn list_share_tree(&self) -> Result<HashMap<String, RemoteEntry>, String> {
        let root_res = self.run(&self.share_args())?;
        if root_res.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(format!("share-detail failed: {root_res}"));
        }
        let top_files = root_res
            .pointer("/data/files")
            .and_then(|f| f.as_array())
            .cloned()
            .unwrap_or_default();
        if top_files.is_empty() {
            return Ok(HashMap::new());
        }
        let root_dir_fid = top_files[0]
            .get("fid")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let mut index: HashMap<String, RemoteEntry> = HashMap::new();
        self.walk(&root_dir_fid, "", &mut index)?;
        Ok(index)
    }

    /// All entries of one shared folder; the CLI returns one page at a time.
    pub fn list_dir(&self, pdir_fid: &str) -> Result<Vec<Value>, String> {
        let mut items: Vec<(String, Value)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut page = 1usize;
        loop {
            let mut args = self.share_args();
            args.extend([
                "--pdir-fid".to_string(),
                pdir_fid.to_string(),
                "--page".to_string(),
                page.to_string(),
                "--size".to_string(),
                PAGE_SIZE.to_string(),
            ]);
            let res = self.run(&args)?;
            if res.get("code").and_then(|c| c.as_i64()) != Some(0) {
                return Err(format!("share-detail failed for pdir={pdir_fid} page={page}: {res}"));
            }
            let files = res
                .pointer("/data/files")
                .and_then(|f| f.as_array())
                .cloned()
                .unwrap_or_default();
            let before = items.len();
            for it in &files {
                let fid = it.get("fid").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if seen.insert(fid.clone()) {
                    items.push((fid, it.clone()));
                } else if let Some(slot) = items.iter_mut().find(|(f, _)| *f == fid) {
                    slot.1 = it.clone();
                }
            }
            if files.len() < PAGE_SIZE || items.len() == before {
                break;
            }
            page += 1;
        }
        Ok(items.into_iter().map(|(_, v)| v).collect())
    }

    fn walk(&self, pdir_fid: &str, prefix: &str, index: &mut HashMap<String, RemoteEntry>) -> Result<(), String> {
        for it in self.list_dir(pdir_fid)? {
            let filename = it.get("filename").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let rel = if prefix.is_empty() {
                filename
            } else {
                format!("{prefix}/{filename}")
            };
            let fid = it.get("fid").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if it.get("file_type").and_then(|x| x.as_str()) == Some("0") {
                if dir_may_contain(&rel, &self.prefixes) {
                    self.walk(&fid, &rel, index)?;
                }
            } else {
                let size = it.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
                let updated_at = it.get("updated_at").and_then(|x| x.as_i64()).unwrap_or(0);
                index.insert(rel, RemoteEntry { fid, size, updated_at });
            }
        }
        Ok(())
    }

    pub fn download_to_temp(&self, fid: &str, temp_dir: &Path, expected_name: &str) -> Result<PathBuf, String> {
        fs::create_dir_all(temp_dir).map_err(|e| format!("create_dir_all {}: {e}", temp_dir.display()))?;
        let args = vec![
            "download".to_string(),
            "--fid".to_string(),
            fid.to_string(),
            "--output-dir".to_string(),
            temp_dir.to_string_lossy().into_owned(),
            "--overwrite".to_string(),
        ];
        let res = self.run(&args)?;
        if res.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(format!("download failed for fid={fid}: {res}"));
        }
        let out_fp = temp_dir.join(expected_name);
        if out_fp.exists() {
            return Ok(out_fp);
        }
        if let Some(fp_str) = res.pointer("/data/filePath").and_then(|x| x.as_str()) {
            let p = win_to_wsl_path(fp_str);
            if p.exists() {
                return Ok(p);
            }
        }
        Err(format!("Downloaded file not found at {}", out_fp.display()))
    }
}

#[derive(Debug, Default, Clone)]
pub struct SyncSummary {
    pub downloaded: Vec<String>,
    pub skipped_up_to_date: Vec<String>,
    pub skipped_over_50mb: Vec<String>,
    pub skipped_missing_remote: Vec<String>,
    pub failed_checksum: Vec<String>,
    pub not_selected: usize,
    pub manifest_version: String,
}

impl SyncSummary {
    pub fn ok(&self) -> bool {
        self.failed_checksum.is_empty()
    }

    /// Single-line JSON summary (same keys/order as the Python script).
    pub fn to_json(&self) -> Value {
        json!({
            "downloaded": self.downloaded.clone(),
            "skipped_up_to_date": self.skipped_up_to_date.clone(),
            "skipped_over_50mb": self.skipped_over_50mb.clone(),
            "skipped_missing_remote": self.skipped_missing_remote.clone(),
            "failed_checksum": self.failed_checksum.clone(),
            "not_selected": self.not_selected,
            "ok": self.ok(),
            "manifest_version": self.manifest_version.clone(),
        })
    }
}

/// Sync files listed in `manifest` into `local_root`.
///
/// - Downloads only new or changed files strictly < `max_bytes`.
/// - Verifies SHA256 against manifest before atomic rename into final path.
/// - Retries on SHA256 mismatch up to `max_retries` times.
/// - Never deletes any local files that are not in the manifest.
/// - With `prefixes`, only manifest paths starting with one of them are synced.
/// - `progress` receives human-readable progress lines.
#[allow(clippy::too_many_arguments)]
pub fn sync_from_manifest<F>(
    local_root: &Path,
    manifest: &Value,
    remote_index: &HashMap<String, RemoteEntry>,
    download_fn: &mut F,
    max_bytes: u64,
    max_retries: usize,
    retry_delay_s: f64,
    prefixes: &[String],
    progress: &mut dyn FnMut(&str),
) -> Result<SyncSummary, String>
where
    F: FnMut(&str, &Path, &str) -> Result<PathBuf, String>,
{
    sync_from_manifest_inner(
        local_root,
        manifest,
        remote_index,
        download_fn,
        max_bytes,
        max_retries,
        retry_delay_s,
        prefixes,
        &[],
        progress,
    )
}

/// DB 自足模式下的增量同步：`known` 是库内 `source_files` 已登记的 (相对路径, 字节数)。
/// 远端 manifest 中路径与大小都一致的文件视为已入库，不再下载回原始目录。
pub fn sync_from_manifest_with_known<F>(
    local_root: &Path,
    manifest: &Value,
    remote_index: &HashMap<String, RemoteEntry>,
    download_fn: &mut F,
    max_bytes: u64,
    max_retries: usize,
    retry_delay_s: f64,
    prefixes: &[String],
    known: &[(String, u64)],
    progress: &mut dyn FnMut(&str),
) -> Result<SyncSummary, String>
where
    F: FnMut(&str, &Path, &str) -> Result<PathBuf, String>,
{
    sync_from_manifest_inner(
        local_root,
        manifest,
        remote_index,
        download_fn,
        max_bytes,
        max_retries,
        retry_delay_s,
        prefixes,
        known,
        progress,
    )
}

fn sync_from_manifest_inner<F>(
    local_root: &Path,
    manifest: &Value,
    remote_index: &HashMap<String, RemoteEntry>,
    download_fn: &mut F,
    max_bytes: u64,
    max_retries: usize,
    retry_delay_s: f64,
    prefixes: &[String],
    known: &[(String, u64)],
    progress: &mut dyn FnMut(&str),
) -> Result<SyncSummary, String>
where
    F: FnMut(&str, &Path, &str) -> Result<PathBuf, String>,
{
    let selected = normalize_prefixes(prefixes);
    fs::create_dir_all(local_root).map_err(|e| format!("create_dir_all {}: {e}", local_root.display()))?;
    let tmp_dir = local_root.join(".sync_tmp");
    // 清掉上次中断遗留的暂存文件，避免 CLI 因同名文件存在写出 `2026(1).parquet` 之类改名文件。
    let _ = fs::remove_dir_all(&tmp_dir);
    let mut summary = SyncSummary::default();

    let entries = manifest
        .get("files")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let mut todo: Vec<(Value, String)> = Vec::new();
    for entry in entries {
        let rel_path = entry.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if !path_selected(&rel_path, &selected) {
            summary.not_selected += 1;
            continue;
        }
        let expected_size = entry.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
        let expected_sha = entry
            .get("sha256")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_lowercase();
        let dest = rel_join(local_root, &rel_path);

        // 库内 source_files.rel 统一带 `quant/` 前缀（如 quant/stock/1d/2011.parquet），
        // 远端 manifest 用 `stock/1d/2011.parquet`，比较时做一次前缀归一。
        if known.iter().any(|(p, s)| {
            *s == expected_size && (p == &rel_path || p.strip_prefix("quant/") == Some(rel_path.as_str()))
        }) {
            summary.skipped_up_to_date.push(rel_path);
            continue;
        }

        if expected_size >= max_bytes {
            let same = dest.exists() && fs::metadata(&dest).map(|m| m.len() == expected_size).unwrap_or(false);
            if !same {
                summary.skipped_over_50mb.push(rel_path.clone());
                progress(&format!("超过 50MB，跳过 {rel_path}"));
            } else {
                summary.skipped_up_to_date.push(rel_path);
            }
            continue;
        }

        // Check if already present and matching SHA256
        if dest.exists() && fs::metadata(&dest).map(|m| m.len() == expected_size).unwrap_or(false) {
            if sha256_file(&dest).map(|s| s == expected_sha).unwrap_or(false) {
                summary.skipped_up_to_date.push(rel_path);
                continue;
            }
        }
        todo.push((entry, rel_path));
    }

    let total = todo.len();
    progress(&format!(
        "需要下载 {total} 个文件（未变化 {} 个，超过 50MB 跳过 {} 个）",
        summary.skipped_up_to_date.len(),
        summary.skipped_over_50mb.len()
    ));

    for (i, (entry, rel_path)) in todo.iter().enumerate() {
        let idx = i + 1;
        let expected_size = entry.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
        let expected_sha = entry
            .get("sha256")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_lowercase();
        let dest = rel_join(local_root, rel_path);
        progress(&format!(
            "[{idx}/{total}] 下载 {rel_path}（{:.1} MB）…",
            expected_size as f64 / 1e6
        ));

        let Some(remote_meta) = remote_index.get(rel_path) else {
            summary.skipped_missing_remote.push(rel_path.clone());
            progress(&format!("[{idx}/{total}] 远端不存在，跳过 {rel_path}"));
            continue;
        };

        let dest_name = dest
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut ok = false;
        let mut last_err = String::new();
        for attempt in 0..=max_retries {
            let downloaded_tmp = match download_fn(&remote_meta.fid, &tmp_dir, &dest_name) {
                Ok(p) => p,
                Err(e) => {
                    last_err = e;
                    if attempt < max_retries && retry_delay_s > 0.0 {
                        std::thread::sleep(Duration::from_secs_f64(retry_delay_s));
                    }
                    continue;
                }
            };
            let actual_sha = sha256_file(&downloaded_tmp).unwrap_or_default();
            if actual_sha == expected_sha {
                if let Some(parent) = dest.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                move_file(&downloaded_tmp, &dest).map_err(|e| format!("替换 {} 失败：{e}", dest.display()))?;
                summary.downloaded.push(rel_path.clone());
                ok = true;
                break;
            }
            last_err = "sha256 校验不一致".to_string();
            let _ = fs::remove_file(&downloaded_tmp);
            if attempt < max_retries && retry_delay_s > 0.0 {
                std::thread::sleep(Duration::from_secs_f64(retry_delay_s));
            }
        }

        if !ok {
            summary.failed_checksum.push(rel_path.clone());
            let reason = if last_err.is_empty() { "校验失败".to_string() } else { last_err };
            progress(&format!("[{idx}/{total}] 失败 {rel_path}（{reason}）"));
        } else {
            progress(&format!("[{idx}/{total}] 完成 {rel_path}"));
        }
    }

    if tmp_dir.exists() {
        let _ = fs::remove_dir(&tmp_dir);
    }
    Ok(summary)
}

#[derive(Clone, Debug)]
pub struct SyncOptions {
    pub cli: PathBuf,
    pub node: String,
    pub share_url: String,
    pub passcode: String,
    /// 转存到的网盘目录名（相对网盘根）；空则用 [`DEFAULT_SAVE_DIR`]。
    pub save_dir: String,
    pub prefixes: Vec<String>,
    pub all: bool,
    pub local_dir: PathBuf,
    /// 已入库的源文件 (相对路径, 字节数)；用于 DB 自足模式下只下载新增/变化文件。
    pub known_files: Vec<(String, u64)>,
}

impl SyncOptions {
    pub fn effective_prefixes(&self) -> Vec<String> {
        if !self.prefixes.is_empty() {
            self.prefixes.clone()
        } else if self.all {
            Vec::new()
        } else {
            DEFAULT_PREFIXES.iter().map(|s| s.to_string()).collect()
        }
    }
}

pub fn default_cli_path() -> PathBuf {
    if let Ok(p) = std::env::var("RUSTQUANT_QUARK_CLI") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    PathBuf::from(home)
        .join(".dsh")
        .join("skills")
        .join("quarkclouddrive")
        .join("scripts")
        .join("quark-drive.cjs")
}

pub fn default_node() -> String {
    std::env::var("RUSTQUANT_NODE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "node".to_string())
}

/// 数据目录约定为 `<workspace>/行情/quant_data_v2`。
pub fn default_local_dir() -> PathBuf {
    if let Some(root) = qcore::workspace_root() {
        return root.join("行情").join("quant_data_v2");
    }
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("行情")
        .join("quant_data_v2")
}

/// High-level sync entry: list share tree, fetch remote manifest, then incremental sync.
pub fn run_sync(opts: &SyncOptions, progress: &mut dyn FnMut(&str)) -> Result<SyncSummary, String> {
    let prefixes = normalize_prefixes(&opts.effective_prefixes());
    let cli = opts.cli.to_string_lossy().into_owned();
    progress(&format!("本地目录 {}", opts.local_dir.display()));
    let scope = if prefixes.is_empty() {
        "全部文件".to_string()
    } else {
        format!("{} 个核心前缀", prefixes.len())
    };
    progress(&format!("同步范围 {scope}"));

    let client = QuarkShareClient::new(&cli, &opts.share_url, &opts.passcode, "datahub-sync", &prefixes, &opts.node);
    // 分享链接自己的 fid 不能直接下载（21001 文件找不到），必须先转存进网盘，再读网盘目录拿 fid。
    progress("确认分享已转存到网盘…");
    let saved = client.ensure_saved(&opts.save_dir, progress)?;
    progress(&format!("读取网盘目录 {}（{}）…", saved.pdir_name, saved.pdir_fid));
    // WSL 下 Windows 侧 node 的临时目录放到 Windows 用户 Temp（盘符路径，支持硬链接）；
    // 其他平台仍用本地数据目录下的临时目录。
    let (staging_root, external_staging) = cli_staging_root(&cli, &opts.local_dir);
    let pid = std::process::id();
    let browse_task = if external_staging {
        staging_root.join(format!("rustquant-quark-browse-{pid}"))
    } else {
        opts.local_dir.join(format!(".quark_browse_{pid}"))
    };
    let tree = client.list_drive_tree(&saved.pdir_fid, &browse_task);
    let _ = fs::remove_dir_all(&browse_task);
    let remote_index = tree?;
    let Some(manifest_meta) = remote_index.get("manifest.json") else {
        return Err("网盘目录里没有 manifest.json".to_string());
    };
    let manifest_fid = manifest_meta.fid.clone();

    fs::create_dir_all(&opts.local_dir)
        .map_err(|e| format!("创建本地目录失败 {}: {e}", opts.local_dir.display()))?;
    let tmp_dir = if external_staging {
        staging_root.join(format!("rustquant-quark-sync-{pid}"))
    } else {
        opts.local_dir.join(".sync_tmp")
    };
    let manifest_tmp = client
        .download_to_temp(&manifest_fid, &tmp_dir, "manifest.json")
        .map_err(|e| format!("读取远端 manifest 失败: {e}"))?;
    let manifest_text =
        fs::read_to_string(&manifest_tmp).map_err(|e| format!("读取远端 manifest 失败: {e}"))?;
    let manifest: Value =
        serde_json::from_str(&manifest_text).map_err(|e| format!("读取远端 manifest 失败: {e}"))?;
    move_file(&manifest_tmp, &opts.local_dir.join("manifest.json"))
        .map_err(|e| format!("读取远端 manifest 失败: {e}"))?;

    let version = manifest
        .get("manifest_version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let nfiles = manifest
        .get("files")
        .and_then(|f| f.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    progress(&format!("网盘 manifest 版本 {version}，共 {nfiles} 个文件"));

    let mut download = |fid: &str, temp_dir: &Path, name: &str| client.download_to_temp(fid, temp_dir, name);
    let sync_res = sync_from_manifest_with_known(
        &opts.local_dir,
        &manifest,
        &remote_index,
        &mut download,
        MAX_AUTO_DOWNLOAD_BYTES,
        2,
        2.0,
        &prefixes,
        &opts.known_files,
        progress,
    );
    if external_staging {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    let mut summary = sync_res?;
    summary.manifest_version = version;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(data: &[u8]) -> String {
        sha256_bytes(data)
    }

    fn remote(fid: &str, size: u64) -> RemoteEntry {
        RemoteEntry {
            fid: fid.to_string(),
            size,
            updated_at: 1,
        }
    }

    #[test]
    fn sync_downloads_new_and_changed_skips_unchanged_and_over50mb_preserves_extra() {
        let td = std::env::temp_dir().join(format!("qupstream_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        let local_root = td.join("local_hub");
        fs::create_dir_all(&local_root).unwrap();

        // Pre-existing local file NOT in manifest -> must NEVER be deleted
        let extra_local = local_root.join("my_custom_notes.txt");
        fs::write(&extra_local, b"keep me").unwrap();

        // Pre-existing up-to-date file -> should be skipped
        let up_to_date_bytes: &[u8] = b"already-synced-chunk";
        let up_to_date_path = rel_join(&local_root, "stock/1m/2026/2026-10.part-00.parquet");
        fs::create_dir_all(up_to_date_path.parent().unwrap()).unwrap();
        fs::write(&up_to_date_path, up_to_date_bytes).unwrap();

        // Pre-existing stale current-month chunk -> should be re-downloaded & replaced atomically
        let stale_path = rel_join(&local_root, "stock/1m/2026/2026-12.part-02.parquet");
        fs::write(&stale_path, b"old-current-chunk").unwrap();
        let fresh_current_bytes: &[u8] = b"updated-current-chunk-with-new-day";

        // Brand new file -> should be downloaded
        let new_bytes: &[u8] = b"new-reference-suspensions";

        let manifest = json!({
            "version": "v_test",
            "files": [
                {"path": "stock/1m/2026/2026-10.part-00.parquet", "size": up_to_date_bytes.len(), "sha256": sha(up_to_date_bytes)},
                {"path": "stock/1m/2026/2026-12.part-02.parquet", "size": fresh_current_bytes.len(), "sha256": sha(fresh_current_bytes)},
                {"path": "reference/suspensions.parquet", "size": new_bytes.len(), "sha256": sha(new_bytes)},
                {"path": "stock/1m/2025/oversized-example.parquet", "size": 4_000_000_000u64, "sha256": "0".repeat(64)},
            ]
        });
        let mut remote_index: HashMap<String, RemoteEntry> = HashMap::new();
        remote_index.insert("stock/1m/2026/2026-12.part-02.parquet".into(), remote("fid_current", fresh_current_bytes.len() as u64));
        remote_index.insert("reference/suspensions.parquet".into(), remote("fid_new", new_bytes.len() as u64));
        remote_index.insert("stock/1m/2025/oversized-example.parquet".into(), remote("fid_hist", 4_000_000_000));

        let mut calls: Vec<String> = Vec::new();
        let mut fake_download = |fid: &str, temp_dir: &Path, name: &str| -> Result<PathBuf, String> {
            calls.push(fid.to_string());
            fs::create_dir_all(temp_dir).map_err(|e| e.to_string())?;
            let out = temp_dir.join(name);
            let blob: &[u8] = match fid {
                "fid_current" => fresh_current_bytes,
                "fid_new" => new_bytes,
                _ => b"unused",
            };
            fs::write(&out, blob).map_err(|e| e.to_string())?;
            Ok(out)
        };
        let mut logs: Vec<String> = Vec::new();
        let mut progress = |line: &str| logs.push(line.to_string());
        let res = sync_from_manifest(
            &local_root,
            &manifest,
            &remote_index,
            &mut fake_download,
            MAX_AUTO_DOWNLOAD_BYTES,
            2,
            0.0,
            &[],
            &mut progress,
        )
        .unwrap();

        assert_eq!(res.skipped_up_to_date, vec!["stock/1m/2026/2026-10.part-00.parquet".to_string()]);
        let mut dl = res.downloaded.clone();
        dl.sort();
        assert_eq!(
            dl,
            vec![
                "reference/suspensions.parquet".to_string(),
                "stock/1m/2026/2026-12.part-02.parquet".to_string()
            ]
        );
        assert_eq!(res.skipped_over_50mb, vec!["stock/1m/2025/oversized-example.parquet".to_string()]);
        assert!(res.failed_checksum.is_empty());
        assert_eq!(fs::read(&stale_path).unwrap(), fresh_current_bytes);
        assert_eq!(fs::read(rel_join(&local_root, "reference/suspensions.parquet")).unwrap(), new_bytes);
        assert_eq!(fs::read_to_string(&extra_local).unwrap(), "keep me");
        assert!(!td.join(".sync_tmp").exists());
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn sync_retries_on_sha256_mismatch_and_succeeds() {
        let td = std::env::temp_dir().join(format!("qupstream_retry_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();
        let good_bytes: &[u8] = b"good-payload";
        let manifest = json!({
            "version": "v_retry",
            "files": [{"path": "stock/1d/2026.parquet", "size": good_bytes.len(), "sha256": sha(good_bytes)}]
        });
        let mut remote_index: HashMap<String, RemoteEntry> = HashMap::new();
        remote_index.insert("stock/1d/2026.parquet".into(), remote("fid_1d", good_bytes.len() as u64));

        let mut attempts = 0usize;
        let mut flaky_download = |_fid: &str, temp_dir: &Path, name: &str| -> Result<PathBuf, String> {
            attempts += 1;
            fs::create_dir_all(temp_dir).map_err(|e| e.to_string())?;
            let out = temp_dir.join(name);
            let blob: &[u8] = if attempts == 1 { b"corrupt-mid-update" } else { good_bytes };
            fs::write(&out, blob).map_err(|e| e.to_string())?;
            Ok(out)
        };
        let mut progress = |_line: &str| {};
        let res = sync_from_manifest(&td, &manifest, &remote_index, &mut flaky_download, MAX_AUTO_DOWNLOAD_BYTES, 2, 0.0, &[], &mut progress).unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(res.downloaded, vec!["stock/1d/2026.parquet".to_string()]);
        assert!(res.failed_checksum.is_empty());
        assert_eq!(fs::read(rel_join(&td, "stock/1d/2026.parquet")).unwrap(), good_bytes);
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn prefix_limits_sync_to_selected_paths() {
        let td = std::env::temp_dir().join(format!("qupstream_prefix_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();
        let a: &[u8] = b"daily-2024";
        let b: &[u8] = b"minute-2024-03";
        let manifest = json!({"files": [
            {"path": "stock/1d/2024.parquet", "size": a.len(), "sha256": sha(a)},
            {"path": "stock/1m/2024/2024-03.part-00.parquet", "size": b.len(), "sha256": sha(b)},
        ]});
        let mut remote_index: HashMap<String, RemoteEntry> = HashMap::new();
        remote_index.insert("stock/1d/2024.parquet".into(), remote("a", a.len() as u64));
        remote_index.insert("stock/1m/2024/2024-03.part-00.parquet".into(), remote("b", b.len() as u64));
        let mut dl = |fid: &str, temp_dir: &Path, name: &str| -> Result<PathBuf, String> {
            fs::create_dir_all(temp_dir).map_err(|e| e.to_string())?;
            let out = temp_dir.join(name);
            let blob: &[u8] = if fid == "a" { a } else { b };
            fs::write(&out, blob).map_err(|e| e.to_string())?;
            Ok(out)
        };
        let mut progress = |_line: &str| {};
        let res = sync_from_manifest(&td, &manifest, &remote_index, &mut dl, MAX_AUTO_DOWNLOAD_BYTES, 2, 0.0, &["stock/1d/".to_string()], &mut progress).unwrap();
        assert_eq!(res.downloaded, vec!["stock/1d/2024.parquet".to_string()]);
        assert_eq!(res.not_selected, 1);
        assert!(!td.join("stock").join("1m").exists());
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn share_url_passcode_and_prefix_pruning() {
        assert_eq!(
            split_share_url("https://pan.quark.cn/s/abc?pwd=b9dp"),
            ("https://pan.quark.cn/s/abc".to_string(), "b9dp".to_string())
        );
        let c = QuarkShareClient::new("cli.cjs", "https://pan.quark.cn/s/abc?pwd=b9dp", "", "datahub-sync", &[], "node");
        assert_eq!(c.share_url, "https://pan.quark.cn/s/abc");
        assert_eq!(c.passcode, "b9dp");
        assert_eq!(
            c.share_args(),
            vec![
                "share-detail".to_string(),
                "--url".to_string(),
                "https://pan.quark.cn/s/abc?pwd=b9dp".to_string(),
                "--passcode".to_string(),
                "b9dp".to_string()
            ]
        );
        let c2 = QuarkShareClient::new("cli.cjs", "https://pan.quark.cn/s/abc?pwd=x", "y", "datahub-sync", &[], "node");
        assert_eq!(c2.passcode, "y");

        let pre: Vec<String> = vec!["stock/1d/".to_string(), "reference/trade_calendar.parquet".to_string()];
        assert!(dir_may_contain("stock", &pre));
        assert!(dir_may_contain("stock/1d", &pre));
        assert!(dir_may_contain("reference", &pre));
        assert!(!dir_may_contain("stock/1m", &pre));
        assert!(!dir_may_contain("index", &pre));
        assert!(dir_may_contain("anything", &[]));
    }

    struct FakePagingRunner {
        everything: Vec<Value>,
    }

    impl CliRunner for FakePagingRunner {
        fn run(&self, args: &[String]) -> Result<Value, String> {
            let pos = args.iter().position(|a| a == "--page").unwrap_or(0);
            let page: usize = args.get(pos + 1).and_then(|s| s.parse().ok()).unwrap_or(1);
            let start = (page - 1) * PAGE_SIZE;
            let end = (page * PAGE_SIZE).min(self.everything.len());
            let files = if start >= self.everything.len() {
                Vec::new()
            } else {
                self.everything[start..end].to_vec()
            };
            Ok(json!({"code": 0, "data": {"files": files}}))
        }
    }

    #[test]
    fn list_dir_reads_every_page() {
        let everything: Vec<Value> = (0..(PAGE_SIZE * 2 + 3))
            .map(|i| json!({"fid": i.to_string(), "filename": format!("{i}.parquet")}))
            .collect();
        let c = QuarkShareClient::new("cli.cjs", "https://pan.quark.cn/s/abc?pwd=b9dp", "", "datahub-sync", &[], "node")
            .with_runner(Box::new(FakePagingRunner { everything: everything.clone() }));
        let items = c.list_dir("root").unwrap();
        assert_eq!(items.len(), everything.len());
    }

    #[test]
    fn default_prefixes_cover_qdata_core_datasets() {
        let dp: Vec<String> = DEFAULT_PREFIXES.iter().map(|s| s.to_string()).collect();
        for rel in [
            "stock/1d/2026.parquet",
            "stock/adj_factor/2026.parquet",
            "index/1d/000300.parquet",
            "reference/price_limits/2026.parquet",
            "reference/share_capital_daily/2026.parquet",
            "reference/st_history.parquet",
            "reference/securities_master.parquet",
            "reference/trade_calendar.parquet",
        ] {
            assert!(path_selected(rel, &dp), "{rel}");
        }
        assert!(!path_selected("stock/1m/2026/2026-12.part-00.parquet", &dp));
        assert!(!path_selected("fundamental/valuation_daily/2026.parquet", &dp));
        assert!(dir_may_contain("reference", &dp));
        assert!(!dir_may_contain("stock/1m", &dp));
    }

    #[test]
    fn normalize_prefixes_matches_python_lstrip() {
        let out = normalize_prefixes(&["stock\\1d\\".to_string(), "./reference/x".to_string(), "  ".to_string(), "a".to_string()]);
        assert_eq!(out, vec!["stock/1d/".to_string(), "reference/x".to_string(), "a".to_string()]);
    }

    type Handler = Box<dyn Fn(&[String]) -> Result<Value, String> + Send + Sync>;

    struct FnRunner {
        handler: Handler,
    }

    impl CliRunner for FnRunner {
        fn run(&self, args: &[String]) -> Result<Value, String> {
            (self.handler)(args)
        }
    }

    fn arg_val<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(|s| s.as_str())
    }

    #[test]
    fn dup_suffix_is_stripped() {
        assert_eq!(split_dup_suffix("manifest(1).json"), ("manifest.json".to_string(), true));
        assert_eq!(split_dup_suffix("data.parquet(2)"), ("data.parquet".to_string(), true));
        assert_eq!(split_dup_suffix("stock(1)"), ("stock".to_string(), true));
        assert_eq!(split_dup_suffix("manifest.json"), ("manifest.json".to_string(), false));
        assert_eq!(split_dup_suffix("foo(bar).x"), ("foo(bar).x".to_string(), false));
        assert_eq!(split_dup_suffix("name().x"), ("name().x".to_string(), false));
    }

    #[test]
    fn ensure_saved_reuses_saved_dir_and_applies_updates() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let c2 = calls.clone();
        let runner = FnRunner {
            handler: Box::new(move |args: &[String]| {
                c2.lock().unwrap().push(args.to_vec());
                match args[0].as_str() {
                    "get-share-saved-dir" => Ok(json!({"code": 0, "data": {"pdir_fid": "saved_fid", "pdir_name": "quant_data_latest"}})),
                    "get-share-update-files" => Ok(json!({"code": 0, "data": {"file_count": 3, "total": 3}})),
                    "saveas-update" => Ok(json!({"code": 0, "data": {}})),
                    other => Err(format!("unexpected command {other}")),
                }
            }),
        };
        let c = QuarkShareClient::new("cli.cjs", "https://pan.quark.cn/s/abc?pwd=b9dp", "", "t", &[], "node")
            .with_runner(Box::new(runner));
        let mut logs = Vec::new();
        let mut progress = |line: &str| logs.push(line.to_string());
        let sd = c.ensure_saved("quant_data_latest", &mut progress).unwrap();
        assert_eq!(sd.pdir_fid, "saved_fid");
        assert_eq!(sd.pdir_name, "quant_data_latest");
        let locked = calls.lock().unwrap();
        let names: Vec<String> = locked.iter().map(|a| a[0].clone()).collect();
        assert_eq!(names, vec!["get-share-saved-dir", "get-share-update-files", "saveas-update"]);
        assert_eq!(arg_val(&locked[0], "--url"), Some("https://pan.quark.cn/s/abc?pwd=b9dp"));
        assert_eq!(arg_val(&locked[2], "--url"), Some("https://pan.quark.cn/s/abc?pwd=b9dp"));
        assert!(logs.iter().any(|l| l.contains("3 个新增")), "logs: {logs:?}");
    }

    #[test]
    fn ensure_saved_skips_update_when_nothing_changed() {
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let c2 = calls.clone();
        let runner = FnRunner {
            handler: Box::new(move |args: &[String]| {
                c2.lock().unwrap().push(args.to_vec());
                match args[0].as_str() {
                    "get-share-saved-dir" => Ok(json!({"code": 0, "data": {"pdir_fid": "saved_fid", "pdir_name": "quant_data_latest"}})),
                    "get-share-update-files" => Ok(json!({"code": 0, "data": {"total": 0, "file_count": 0}})),
                    other => Err(format!("unexpected command {other}")),
                }
            }),
        };
        let c = QuarkShareClient::new("cli.cjs", "https://pan.quark.cn/s/abc?pwd=b9dp", "", "t", &[], "node")
            .with_runner(Box::new(runner));
        let mut progress = |_line: &str| {};
        let sd = c.ensure_saved("quant_data_latest", &mut progress).unwrap();
        assert_eq!(sd.pdir_fid, "saved_fid");
        let names: Vec<String> = calls.lock().unwrap().iter().map(|a| a[0].clone()).collect();
        assert_eq!(names, vec!["get-share-saved-dir", "get-share-update-files"]);
    }

    #[test]
    fn ensure_saved_first_time_calls_saveas_then_returns_saved_dir() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let c2 = calls.clone();
        let saved = Arc::new(AtomicBool::new(false));
        let sf = saved.clone();
        let runner = FnRunner {
            handler: Box::new(move |args: &[String]| {
                c2.lock().unwrap().push(args.to_vec());
                match args[0].as_str() {
                    "get-share-saved-dir" => {
                        if sf.load(Ordering::SeqCst) {
                            Ok(json!({"code": 0, "data": {"pdir_fid": "new_fid", "pdir_name": "my_dir"}}))
                        } else {
                            Ok(json!({"code": -2101, "msg": "分享未转存"}))
                        }
                    }
                    "saveas" => {
                        sf.store(true, Ordering::SeqCst);
                        Ok(json!({"code": 0, "data": {}}))
                    }
                    other => Err(format!("unexpected command {other}")),
                }
            }),
        };
        let c = QuarkShareClient::new("cli.cjs", "https://pan.quark.cn/s/abc?pwd=b9dp", "", "t", &[], "node")
            .with_runner(Box::new(runner));
        let mut progress = |_line: &str| {};
        let sd = c.ensure_saved("my_dir", &mut progress).unwrap();
        assert_eq!(sd.pdir_fid, "new_fid");
        let locked = calls.lock().unwrap();
        let names: Vec<String> = locked.iter().map(|a| a[0].clone()).collect();
        assert_eq!(names, vec!["get-share-saved-dir", "saveas", "get-share-saved-dir"]);
        assert_eq!(arg_val(&locked[1], "--to-pdir-path"), Some("my_dir"));
    }

    #[test]
    fn browse_dir_reads_jsonl_file_and_falls_back_to_file_list() {
        let td = std::env::temp_dir().join(format!("qupstream_browse_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();
        let jsonl = td.join("browse-0.jsonl");
        fs::write(
            &jsonl,
            "{\"fid\":\"a\",\"filename\":\"one.parquet\",\"file_type\":\"1\"}\n\n{\"fid\":\"b\",\"filename\":\"two.parquet\",\"file_type\":\"1\"}\n",
        )
        .unwrap();
        let jp = jsonl.to_string_lossy().into_owned();
        let runner = FnRunner {
            handler: Box::new(move |args: &[String]| match arg_val(args, "--parent-fid") {
                Some("with_file") => Ok(json!({"code": 0, "data": {"file_path": jp, "count": 2}})),
                _ => Ok(json!({"code": 0, "data": {"file_list": [{"fid": "c", "filename": "three.parquet"}]}})),
            }),
        };
        let c = QuarkShareClient::new("cli.cjs", "https://pan.quark.cn/s/abc?pwd=b9dp", "", "t", &[], "node")
            .with_runner(Box::new(runner));
        let items = c.browse_dir("with_file", &td).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["filename"], "one.parquet");
        assert_eq!(items[1]["fid"], "b");
        let fallback = c.browse_dir("inline", &td).unwrap();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0]["filename"], "three.parquet");
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn list_drive_tree_browses_jsonl_and_prefers_newer_duplicate() {
        let td = std::env::temp_dir().join(format!("qupstream_tree_{}", std::process::id()));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();
        let browse_task = td.join("browse_task");
        let runner = FnRunner {
            handler: Box::new(move |args: &[String]| {
                if args[0] != "browse" {
                    return Err(format!("unexpected command {}", args[0]));
                }
                let parent = arg_val(args, "--parent-fid").unwrap_or("").to_string();
                let task_dir = PathBuf::from(arg_val(args, "--task-dir").unwrap_or(""));
                let items: Vec<Value> = match parent.as_str() {
                    "root" => vec![
                        json!({"fid": "d1", "filename": "stock", "file_type": "0"}),
                        json!({"fid": "d2", "filename": "reference", "file_type": "0"}),
                        json!({"fid": "f_old", "filename": "manifest.json", "file_type": "1", "size": 10, "updated_at": 5}),
                        json!({"fid": "f_new", "filename": "manifest(1).json", "file_type": "1", "size": 20, "updated_at": 9}),
                    ],
                    "d1" => vec![json!({"fid": "d3", "filename": "1d", "file_type": "0"})],
                    "d3" => vec![json!({"fid": "f_1d", "filename": "2026.parquet", "file_type": "1", "size": 7, "updated_at": 1})],
                    "d2" => vec![json!({"fid": "f_ref", "filename": "trade_calendar.parquet", "file_type": "1", "size": 3, "updated_at": 1})],
                    _ => vec![],
                };
                let dir = task_dir.join("browse");
                fs::create_dir_all(&dir).unwrap();
                let fp = dir.join(format!("browse-{parent}.jsonl"));
                let body: String = items.iter().map(|v| format!("{v}\n")).collect();
                fs::write(&fp, body).unwrap();
                Ok(json!({"code": 0, "data": {"file_path": fp.to_string_lossy(), "count": items.len()}}))
            }),
        };
        let c = QuarkShareClient::new(
            "cli.cjs",
            "https://pan.quark.cn/s/abc?pwd=b9dp",
            "",
            "t",
            &["stock/1d/".to_string()],
            "node",
        )
        .with_runner(Box::new(runner));
        let idx = c.list_drive_tree("root", &browse_task).unwrap();
        // 重名副本规范化到 manifest.json，updated_at 更大的胜出
        assert_eq!(idx["manifest.json"].fid, "f_new");
        assert_eq!(idx["manifest.json"].size, 20);
        assert_eq!(idx["stock/1d/2026.parquet"].fid, "f_1d");
        // reference 不在前缀内，被剪枝
        assert!(!idx.contains_key("reference/trade_calendar.parquet"));
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn wsl_to_win_path_maps_drive_and_subdirs() {
        let p = std::path::Path::new("/mnt/c/Users/Z/.dsh/node.exe");
        assert_eq!(
            super::wsl_to_win_path(p).as_deref(),
            Some("C:\\Users\\Z\\.dsh\\node.exe")
        );
        assert_eq!(super::wsl_to_win_path(std::path::Path::new("/mnt/d/a/b")), Some("D:\\a\\b".to_string()));
        assert_eq!(super::wsl_to_win_path(std::path::Path::new("/home/x")), None);
        assert_eq!(super::wsl_to_win_path(std::path::Path::new("/mnt/c")), None);
    }

    #[test]
    fn dsh_home_from_cli_finds_dsh_ancestor() {
        let h = super::dsh_home_from_cli("/mnt/c/Users/Z/.dsh/skills/quarkclouddrive/scripts/quark-drive.cjs");
        assert_eq!(h.as_deref(), Some(std::path::Path::new("/mnt/c/Users/Z/.dsh")));
        assert!(super::dsh_home_from_cli("/opt/cli.js").is_none());
    }

    #[test]
    fn wsl_path_to_windows_maps_workspace_to_unc() {
        let p = std::path::Path::new("/root/workspaces/量化学习/行情/quant_data_v2/.sync_tmp");
        let w = super::wsl_path_to_windows(p).unwrap();
        assert!(w.starts_with("\\\\wsl.localhost\\"), "unexpected: {w}");
        assert!(w.ends_with("\\.sync_tmp"), "unexpected: {w}");
        assert_eq!(
            super::wsl_path_to_windows(std::path::Path::new("/mnt/c/Users/Z/AppData/Local/Temp")).as_deref(),
            Some("C:\\Users\\Z\\AppData\\Local\\Temp")
        );
        assert_eq!(super::wsl_path_to_windows(std::path::Path::new("relative/path")), None);
    }

    #[cfg(unix)]
    #[test]
    fn win_to_wsl_path_maps_drive_paths() {
        assert_eq!(
            super::win_to_wsl_path("C:\\Users\\Z\\AppData\\Local\\Temp\\browse\\x.jsonl"),
            std::path::PathBuf::from("/mnt/c/Users/Z/AppData/Local/Temp/browse/x.jsonl")
        );
        assert_eq!(super::win_to_wsl_path("D:/data/a.parquet"), std::path::PathBuf::from("/mnt/d/data/a.parquet"));
        assert_eq!(super::win_to_wsl_path("/already/posix"), std::path::PathBuf::from("/already/posix"));
        assert_eq!(
            super::win_to_wsl_path("\\\\wsl.localhost\\Ubuntu\\root\\workspaces\\量化学习\\行情\\quant_data_v2\\.sync_tmp\\2026(1).parquet"),
            std::path::PathBuf::from("/root/workspaces/量化学习/行情/quant_data_v2/.sync_tmp/2026(1).parquet")
        );
        assert_eq!(
            super::win_to_wsl_path("\\\\wsl$\\Ubuntu\\tmp\\x.jsonl"),
            std::path::PathBuf::from("/tmp/x.jsonl")
        );
    }
}
