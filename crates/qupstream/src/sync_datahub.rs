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

impl CliRunner for NodeCliRunner {
    fn run(&self, args: &[String]) -> Result<Value, String> {
        let mut cmd = Command::new(&self.node);
        cmd.arg(&self.cli_path)
            .args(args)
            .arg("--session-id")
            .arg(&self.session_id)
            .arg("--session-input")
            .arg("sync datahub")
            .stdout(Stdio::piped())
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
            let p = PathBuf::from(fp_str);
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
    let selected = normalize_prefixes(prefixes);
    fs::create_dir_all(local_root).map_err(|e| format!("create_dir_all {}: {e}", local_root.display()))?;
    let tmp_dir = local_root.join(".sync_tmp");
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
                fs::rename(&downloaded_tmp, &dest).map_err(|e| format!("替换 {} 失败：{e}", dest.display()))?;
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
    pub prefixes: Vec<String>,
    pub all: bool,
    pub local_dir: PathBuf,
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
    progress("读取网盘分享目录…");

    let client = QuarkShareClient::new(&cli, &opts.share_url, &opts.passcode, "datahub-sync", &prefixes, &opts.node);
    let remote_index = client.list_share_tree()?;
    let Some(manifest_meta) = remote_index.get("manifest.json") else {
        return Err("分享目录里没有 manifest.json".to_string());
    };
    let manifest_fid = manifest_meta.fid.clone();

    fs::create_dir_all(&opts.local_dir)
        .map_err(|e| format!("创建本地目录失败 {}: {e}", opts.local_dir.display()))?;
    let tmp_dir = opts.local_dir.join(".sync_tmp");
    let manifest_tmp = client
        .download_to_temp(&manifest_fid, &tmp_dir, "manifest.json")
        .map_err(|e| format!("读取远端 manifest 失败: {e}"))?;
    let manifest_text =
        fs::read_to_string(&manifest_tmp).map_err(|e| format!("读取远端 manifest 失败: {e}"))?;
    let manifest: Value =
        serde_json::from_str(&manifest_text).map_err(|e| format!("读取远端 manifest 失败: {e}"))?;
    fs::rename(&manifest_tmp, opts.local_dir.join("manifest.json"))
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
    let mut summary = sync_from_manifest(
        &opts.local_dir,
        &manifest,
        &remote_index,
        &mut download,
        MAX_AUTO_DOWNLOAD_BYTES,
        2,
        2.0,
        &prefixes,
        progress,
    )?;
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
        assert_eq!(out, vec!["stock/1d\\".to_string(), "reference/x".to_string(), "a".to_string()]);
    }
}
