//! 数据管理 → 扩展数据源（ext_data）：新鲜度概览 + 每日自动增量采集。
//!
//! 设计要点：
//! - 采集脚本 `upstream_sync_ext.py`（`--what cb|lhb|moneyflow|north|attention|all`，
//!   `--data-root <root>`），落库 `<data_root>/ext_data/...`：可转债估值 cb、龙虎榜 lhb、
//!   资金流 moneyflow、北向 north、关注度 attention；仓库内不再保存 `.py`，脚本按
//!   环境变量 `RUSTQUANT_EXT_SCRIPT` → `<workspace>/scripts/upstream_sync_ext.py`
//!   → `<workspace>/../_scratch/research/upstream_sync_ext.py` 查找（待 t77 移植为 Rust `qupstream ext`）；
//! - 触发方式：① 夸克网盘当日同步成功后（`on_quark_sync_done`）立即自动触发；
//!   ② 交易日 `auto_time`（默认 18:20，晚于夸克 18:10）定时兜底触发；
//!   两种自动方式当日最多跑一次（`last_auto_date`）；手动「立即采集」不受限制；
//! - 采集在后台线程运行，stdout/stderr 逐行流入界面日志，界面永不阻塞；完成后置位 `need_refresh`，
//!   数据页随即重新扫描各数据源的新鲜度；
//! - 配置存放在 `<workspace>/.cache/settings.json` 的 `ext` 段；Python 解释器由本页自行定位
//!   （RUSTQUANT_PYTHON → ext.python_path → PATH → dsh 运行时 → uv）。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Color32, RichText, Vec2};

use qdata::ext::{fmt_count, scan_ext_freshness, ExtFreshness};

use crate::theme::*;
use super::kv;

/// 采集脚本文件名（仓库内不再跟踪 `.py`；查找顺序见 [`script_path`]）。
const SCRIPT_NAME: &str = "upstream_sync_ext.py";
/// 默认定时兜底时间（夸克 18:10 同步完成之后，本机东八区）。
const DEFAULT_AUTO_TIME: &str = "18:20";
/// 默认采集范围：全部数据源。
const DEFAULT_WHAT: &str = "all";
/// 界面日志保留的最大行数。
const LOG_MAX: usize = 200;

/// 可选采集范围（与 `--what` 取值一致）。
const WHATS: [(&str, &str); 7] = [
    ("all", "全部（cb + cb_terms + lhb + moneyflow + north + attention）"),
    ("cb", "可转债估值（约 10 秒）"),
    ("cb_terms", "可转债条款（约 10–30 秒）"),
    ("lhb", "龙虎榜（约 30 秒）"),
    ("moneyflow", "资金流（全市场，约 15 分钟）"),
    ("north", "北向资金（约 30 秒）"),
    ("attention", "关注度榜单（小于 1 秒）"),
];

// ==================== 配置（settings.json 的 ext 段） ====================

#[derive(Clone)]
struct ExtCfg {
    auto_sync: bool,
    auto_time: String,
    what: String,
    python_path: String,
    last_run_at: String,
    last_summary: String,
    last_auto_date: String,
}

impl Default for ExtCfg {
    fn default() -> Self {
        Self {
            auto_sync: true,
            auto_time: DEFAULT_AUTO_TIME.to_string(),
            what: DEFAULT_WHAT.to_string(),
            python_path: String::new(),
            last_run_at: String::new(),
            last_summary: String::new(),
            last_auto_date: String::new(),
        }
    }
}

fn load_cfg() -> ExtCfg {
    let mut cfg = ExtCfg::default();
    let Ok(text) = std::fs::read_to_string(super::quark::settings_path()) else {
        return cfg;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return cfg;
    };
    let Some(e) = v.get("ext") else {
        return cfg;
    };
    let s = |k: &str| e.get(k).and_then(|x| x.as_str()).map(|x| x.trim().to_string());
    if let Some(b) = e.get("auto_sync").and_then(|x| x.as_bool()) {
        cfg.auto_sync = b;
    }
    if let Some(t) = s("auto_time") {
        if super::quark::parse_hhmm(&t).is_some() {
            cfg.auto_time = t;
        }
    }
    if let Some(w) = s("what") {
        cfg.what = normalize_what(&w).to_string();
    }
    if let Some(p) = s("python_path") {
        cfg.python_path = p;
    }
    if let Some(x) = s("last_run_at") {
        cfg.last_run_at = x;
    }
    if let Some(x) = s("last_summary") {
        cfg.last_summary = x;
    }
    if let Some(x) = s("last_auto_date") {
        cfg.last_auto_date = x;
    }
    cfg
}

/// 只改写 settings.json 的 `ext` 段，保留其它段（quark / realtime / ths / wencai ...）不动。
fn save_cfg(cfg: &ExtCfg) {
    let path = super::quark::settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut root = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let Some(obj) = root.as_object_mut() else {
        return;
    };
    obj.insert(
        "ext".to_string(),
        serde_json::json!({
            "auto_sync": cfg.auto_sync,
            "auto_time": cfg.auto_time,
            "what": cfg.what,
            "python_path": cfg.python_path,
            "last_run_at": cfg.last_run_at,
            "last_summary": cfg.last_summary,
            "last_auto_date": cfg.last_auto_date,
        }),
    );
    if let Ok(text) = serde_json::to_string_pretty(&root) {
        let _ = std::fs::write(&path, text);
    }
}

/// 规整 `--what` 取值（未知值回退 `all`）。
fn normalize_what(s: &str) -> &'static str {
    match s.trim().to_ascii_lowercase().as_str() {
        "cb" => "cb",
        "cb_terms" => "cb_terms",
        "lhb" => "lhb",
        "moneyflow" => "moneyflow",
        "north" => "north",
        "attention" => "attention",
        _ => "all",
    }
}

// ==================== 新鲜度状态判定 ====================

/// 单个数据源相对最新交易日的新鲜度状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FreshState {
    /// 最新日期 = 数据最新交易日。
    Latest,
    /// 最新日期落后 `n` 个自然日（例如北向资金遇港股休市会滞后几天）。
    Lag(i64),
    /// 还没有数据。
    Missing,
}

/// 以数据体检得到的最新交易日 `expected` 为基准，判定 `latest` 的新鲜度（纯函数）。
fn freshness_state(latest: Option<&str>, expected: Option<i32>) -> FreshState {
    let Some(l) = latest else {
        return FreshState::Missing;
    };
    let Some(ld) = qcore::parse_date(l) else {
        return FreshState::Missing;
    };
    match expected {
        Some(e) if ld < e => FreshState::Lag((e - ld) as i64),
        _ => FreshState::Latest,
    }
}

/// 自动调度判定（纯函数）：返回触发原因，`None` 表示本次不触发。
///
/// - 关闭自动更新 / 正在忙 / 今天已自动跑过 / 周末 → 不触发；
/// - 夸克同步完成信号（`pending_after_quark`）优先；
/// - 否则到点（`now_min >= auto_min`）走定时兜底。
fn auto_trigger_reason(
    auto_on: bool,
    busy: bool,
    weekday: u32,
    now_min: u32,
    auto_min: Option<u32>,
    done_today: bool,
    pending_after_quark: bool,
) -> Option<&'static str> {
    if !auto_on || busy || done_today || weekday >= 5 {
        return None;
    }
    if pending_after_quark {
        return Some("夸克同步完成");
    }
    match auto_min {
        Some(at) if now_min >= at => Some("定时兜底"),
        _ => None,
    }
}

/// 今天是否为交易日（读 `reference/trade_calendar.parquet`；读不到时退化为「工作日即尝试」）。
fn is_trading_day(root: &Path, today: &str) -> bool {
    let Some(d) = qcore::parse_date(today) else {
        return false;
    };
    match qdata::Store::new(root.to_path_buf()).read_calendar() {
        Ok(days) => days.binary_search(&d).is_ok(),
        Err(_) => true,
    }
}

// ==================== 后台消息 / 状态 ====================

enum ExtMsg {
    Log(String),
    Freshness(Vec<ExtFreshness>),
    Done(Result<String, String>),
}

struct ExtState {
    ctx: egui::Context,
    cfg: ExtCfg,
    sync_busy: bool,
    scan_busy: bool,
    rx: Option<Receiver<ExtMsg>>,
    log: Vec<String>,
    message: Option<(bool, String)>,
    /// 最近一次扫描结果（None = 尚未扫描）。
    freshness: Option<Vec<ExtFreshness>>,
    scanned_at: String,
    /// 采集完成后置位：数据页据此重新扫描新鲜度。
    need_refresh: bool,
    /// 夸克同步成功信号：自动调度下一次 tick 触发采集。
    pending_after_quark: bool,
    /// 数据页传入的实际数据目录（`--data-root` 可能覆盖默认值）。
    root_hint: String,
    /// 已判定为「非交易日」的日期（避免每 30 秒重读交易日历）。
    holiday_checked: Option<String>,
    started: Instant,
}

impl ExtState {
    fn push_log(&mut self, text: String) {
        self.log.push(format!("{} {}", clock(), text));
        let len = self.log.len();
        if len > LOG_MAX {
            self.log.drain(0..len - LOG_MAX);
        }
    }

    fn root_path(&self) -> PathBuf {
        if self.root_hint.trim().is_empty() {
            qcore::resolve_data_root(None).path
        } else {
            PathBuf::from(self.root_hint.trim())
        }
    }

    fn poll(&mut self) {
        let mut msgs = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(m) = rx.try_recv() {
                msgs.push(m);
            }
        }
        if msgs.is_empty() {
            return;
        }
        for m in msgs {
            match m {
                ExtMsg::Log(line) => self.push_log(line),
                ExtMsg::Freshness(list) => {
                    self.scan_busy = false;
                    self.rx = None;
                    self.freshness = Some(list);
                    self.scanned_at = super::quark::now_stamp();
                    self.message = None;
                }
                ExtMsg::Done(res) => {
                    self.sync_busy = false;
                    self.rx = None;
                    match res {
                        Ok(desc) => {
                            self.cfg.last_run_at = super::quark::now_stamp();
                            self.cfg.last_summary = desc.clone();
                            save_cfg(&self.cfg);
                            self.need_refresh = true;
                            let line = format!("采集完成：{desc}");
                            self.push_log(line.clone());
                            self.message = Some((true, line));
                        }
                        Err(e) => {
                            let line = format!("采集失败：{e}");
                            self.push_log(line.clone());
                            self.message = Some((false, line));
                        }
                    }
                }
            }
        }
    }

    fn start_scan(&mut self) {
        if self.scan_busy || self.sync_busy {
            return;
        }
        let root = self.root_path();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.scan_busy = true;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let list = scan_ext_freshness(&root);
            let _ = tx.send(ExtMsg::Freshness(list));
            ctx.request_repaint();
        });
    }

    fn start_sync(&mut self, root: PathBuf, reason: &str) {
        if self.sync_busy || self.scan_busy {
            return;
        }
        let cfg = self.cfg.clone();
        let workspace = super::quark::workspace_dir();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.sync_busy = true;
        self.message = None;
        self.log.clear();
        self.push_log(format!(
            "开始扩展数据采集（{reason}）：{SCRIPT_NAME} --what {} --data-root {}",
            cfg.what,
            root.display()
        ));
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = run_sync(&cfg, &root, &workspace, &tx, &ctx);
            let _ = tx.send(ExtMsg::Done(res));
            ctx.request_repaint();
        });
    }
}

static EXT: OnceLock<Mutex<ExtState>> = OnceLock::new();

fn state() -> &'static Mutex<ExtState> {
    EXT.get().expect("ext state not started")
}

fn emit(tx: &Sender<ExtMsg>, ctx: &egui::Context, line: String) {
    let _ = tx.send(ExtMsg::Log(line));
    ctx.request_repaint();
}

#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

/// 定位采集脚本：`RUSTQUANT_EXT_SCRIPT` → `<workspace>/scripts/upstream_sync_ext.py`
/// → `<workspace>/../_scratch/research/upstream_sync_ext.py`。
fn script_path(workspace: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RUSTQUANT_EXT_SCRIPT") {
        let p = PathBuf::from(p.trim());
        if !p.as_os_str().is_empty() && p.is_file() {
            return Some(p);
        }
    }
    let in_repo = workspace.join("scripts").join(SCRIPT_NAME);
    if in_repo.is_file() {
        return Some(in_repo);
    }
    let scratch = workspace
        .parent()
        .map(|p| p.join("_scratch").join("research").join(SCRIPT_NAME))
        .unwrap_or_default();
    if scratch.is_file() {
        return Some(scratch);
    }
    None
}

fn version_ok(exe: &Path, expect_prefix: &str) -> bool {
    let mut cmd = Command::new(exe);
    cmd.arg("--version").stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    hide_console(&mut cmd);
    match cmd.output() {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).trim().starts_with(expect_prefix)
        }
        _ => false,
    }
}

/// 定位 Python 3：RUSTQUANT_PYTHON → ext.python_path → PATH 的 python/python3
/// → dsh 运行时自带 Python → uv 管理的 Python（新版本优先）；WindowsApps 存根会被 `--version` 过滤。
fn resolve_python(cfg: &ExtCfg) -> Result<PathBuf, String> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("RUSTQUANT_PYTHON") {
        if !p.trim().is_empty() {
            cands.push(PathBuf::from(p.trim()));
        }
    }
    if !cfg.python_path.trim().is_empty() {
        cands.push(PathBuf::from(cfg.python_path.trim()));
    }
    cands.push(PathBuf::from("python"));
    cands.push(PathBuf::from("python3"));
    if let Ok(home) = std::env::var("USERPROFILE") {
        cands.push(
            PathBuf::from(&home)
                .join(".dsh/dsh-runtimes/dsh-primary-runtime/dependencies/python/python.exe"),
        );
        let uv = PathBuf::from(&home).join("AppData/Roaming/uv/python");
        if let Ok(rd) = std::fs::read_dir(&uv) {
            let mut dirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join("python.exe"))
                .filter(|p| p.exists())
                .collect();
            dirs.sort();
            dirs.reverse();
            cands.extend(dirs);
        }
    }
    for c in &cands {
        if version_ok(c, "Python 3") {
            return Ok(c.clone());
        }
    }
    Err("找不到可用的 Python 3 解释器（已尝试 PATH、dsh 运行时与 uv 目录）；可在 .cache/settings.json 的 ext.python_path 或环境变量 RUSTQUANT_PYTHON 指定 python.exe".into())
}

/// 后台执行采集脚本：`python -u <脚本> --what <what> --data-root <root>`。
/// 返回成功摘要；失败时带上退出码与最后一行 stderr。
fn run_sync(
    cfg: &ExtCfg,
    root: &Path,
    workspace: &Path,
    tx: &Sender<ExtMsg>,
    ctx: &egui::Context,
) -> Result<String, String> {
    let Some(script) = script_path(workspace) else {
        return Err(format!(
            "未找到采集脚本 {SCRIPT_NAME}（已查找 {}/scripts/ 与 {}/../_scratch/research/；仓库内不再保存 .py，待移植为 Rust `qupstream ext` 前请把脚本放在这两个位置之一，或用 RUSTQUANT_EXT_SCRIPT 指定）",
            workspace.display(),
            workspace.display()
        ));
    };
    let python = resolve_python(cfg)?;
    let what = normalize_what(&cfg.what);
    emit(tx, ctx, format!("Python：{}", python.display()));
    emit(tx, ctx, format!("目标数据目录：{}", root.display()));

    let mut cmd = Command::new(&python);
    cmd.arg("-u")
        .arg(&script)
        .arg("--what")
        .arg(what)
        .arg("--data-root")
        .arg(root)
        .current_dir(workspace)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    hide_console(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 Python 失败（{}）：{e}", python.display()))?;

    // stderr（`[ext] ...` 进度行）由独立线程读取，避免管道写满阻塞子进程。
    let (tail_tx, tail_rx) = mpsc::channel::<String>();
    let stderr_thread = child.stderr.take().map(|se| {
        let tx2 = tx.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(se).lines().map_while(Result::ok) {
                let l = line.trim();
                if !l.is_empty() {
                    let _ = tail_tx.send(l.to_string());
                    emit(&tx2, &ctx2, l.to_string());
                }
            }
        })
    });

    // stdout 直接转发（脚本正常时一般不输出；有输出也一并进日志）。
    if let Some(so) = child.stdout.take() {
        for line in BufReader::new(so).lines().map_while(Result::ok) {
            let l = line.trim();
            if !l.is_empty() {
                emit(tx, ctx, l.to_string());
            }
        }
    }
    let status = child.wait().map_err(|e| format!("等待采集进程失败：{e}"))?;
    if let Some(th) = stderr_thread {
        let _ = th.join();
    }
    let mut last_err = String::new();
    while let Ok(l) = tail_rx.try_recv() {
        last_err = l;
    }
    if status.success() {
        Ok(format!("--what {what} 完成（退出码 0）"))
    } else {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "无".into());
        if last_err.is_empty() {
            Err(format!("采集脚本退出码 {code}，请查看上方日志"))
        } else {
            Err(format!("采集脚本退出码 {code}：{last_err}"))
        }
    }
}

// ==================== 每日自动调度 ====================

fn scheduler_loop(ctx: egui::Context) {
    loop {
        std::thread::sleep(Duration::from_secs(30));
        auto_tick(&ctx);
    }
}

fn auto_tick(ctx: &egui::Context) {
    let (cfg, sync_busy, scan_busy, pending, root_hint, holiday_checked) = {
        let Ok(st) = state().lock() else {
            return;
        };
        (
            st.cfg.clone(),
            st.sync_busy,
            st.scan_busy,
            st.pending_after_quark,
            st.root_hint.clone(),
            st.holiday_checked.clone(),
        )
    };
    let today = super::quark::today_str();
    let reason = auto_trigger_reason(
        cfg.auto_sync,
        sync_busy || scan_busy,
        qcore::weekday(super::quark::local_day()),
        super::quark::now_minutes(),
        super::quark::parse_hhmm(&cfg.auto_time),
        cfg.last_auto_date == today,
        pending,
    );
    let Some(reason) = reason else {
        return;
    };
    // 非交易日当天直接跳过（只读一次交易日历）。
    if holiday_checked.as_deref() == Some(today.as_str()) {
        return;
    }
    let root = if root_hint.trim().is_empty() {
        qcore::resolve_data_root(None).path
    } else {
        PathBuf::from(root_hint.trim())
    };
    if !is_trading_day(&root, &today) {
        if let Ok(mut st) = state().lock() {
            st.holiday_checked = Some(today);
            st.pending_after_quark = false;
        }
        return;
    }

    let Ok(mut st) = state().lock() else {
        return;
    };
    if st.sync_busy || st.scan_busy || st.cfg.last_auto_date == today {
        return;
    }
    st.pending_after_quark = false;
    st.cfg.last_auto_date = today.clone();
    save_cfg(&st.cfg);
    let what = st.cfg.what.clone();
    st.push_log(format!(
        "自动触发扩展数据采集（{reason}，{today}，范围 {what}）"
    ));
    st.start_sync(root, reason);
    ctx.request_repaint();
}

// ==================== 对外接口（供 quark.rs / pages.rs 调用） ====================

/// 启动扩展数据状态与后台调度线程（幂等；由 `quark::ensure_started` 在应用启动时调用一次）。
pub fn ensure_started(ctx: &egui::Context) {
    if EXT.get().is_some() {
        return;
    }
    let st = ExtState {
        ctx: ctx.clone(),
        cfg: load_cfg(),
        sync_busy: false,
        scan_busy: false,
        rx: None,
        log: Vec::new(),
        message: None,
        freshness: None,
        scanned_at: String::new(),
        need_refresh: false,
        pending_after_quark: false,
        root_hint: String::new(),
        holiday_checked: None,
        started: Instant::now(),
    };
    if EXT.set(Mutex::new(st)).is_err() {
        return;
    }
    let ctx2 = ctx.clone();
    std::thread::spawn(move || scheduler_loop(ctx2));
}

/// 夸克网盘当日同步成功后的回调：下一次调度 tick 立即触发 ext_data 增量采集。
pub fn on_quark_sync_done() {
    if let Some(m) = EXT.get() {
        if let Ok(mut st) = m.lock() {
            st.pending_after_quark = true;
            st.push_log("收到夸克同步完成信号，等待自动触发扩展数据采集".into());
            st.ctx.request_repaint();
        }
    }
}

/// 采集完成后是否需要重新扫描新鲜度（读取并清除标记）。
pub fn take_need_refresh() -> bool {
    match EXT.get() {
        Some(m) => match m.lock() {
            Ok(mut st) => {
                let v = st.need_refresh;
                st.need_refresh = false;
                v
            }
            Err(_) => false,
        },
        None => false,
    }
}

/// 后台重新扫描 ext_data 新鲜度（供数据页在采集完成后调用）。
pub fn start_scan() {
    if let Some(m) = EXT.get() {
        if let Ok(mut st) = m.lock() {
            st.start_scan();
        }
    }
}

// ==================== 界面 ====================

/// 数据管理页的「扩展数据源新鲜度」卡片。`root` 为当前数据目录，`last_day` 为数据体检得到的最新交易日。
pub fn view(ui: &mut egui::Ui, root: &str, last_day: Option<i32>) {
    let Some(m) = EXT.get() else {
        return;
    };
    let Ok(mut st) = m.lock() else {
        return;
    };
    st.poll();
    if st.root_hint != root {
        st.root_hint = root.to_string();
    }
    // 首次进入数据页时扫描一次新鲜度。
    if st.freshness.is_none() && !st.scan_busy && !st.sync_busy {
        st.start_scan();
    }

    let mut do_sync = false;
    let mut do_scan = false;

    card().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        // ---- 标题行 ----
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            section_title(ui, "扩展数据源新鲜度");
            ui.label(
                RichText::new("可转债估值 · 龙虎榜 · 资金流 · 北向 · 关注度（ext_data）")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            let (ptext, pcolor): (&str, Color32) = if st.sync_busy {
                ("采集中…", STATUS_BUSY)
            } else if st.scan_busy {
                ("扫描中…", STATUS_BUSY)
            } else if st.cfg.auto_sync {
                ("自动更新已开启", ACCENT)
            } else {
                ("自动更新已关闭", FAINT)
            };
            pill(ui, ptext, pcolor);
        });
        ui.add_space(6.0);

        // ---- 新鲜度表 ----
        match &st.freshness {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("正在扫描 ext_data 各数据源的最新日期与条数…")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                });
            }
            Some(list) => {
                egui::Grid::new("ext_fresh_grid")
                    .num_columns(6)
                    .striped(true)
                    .spacing([16.0, 5.0])
                    .show(ui, |ui| {
                        for h in ["数据源", "最新日期", "最新日条数", "累计条数", "状态", "说明"] {
                            ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                        }
                        ui.end_row();
                        for f in list.iter() {
                            ui.label(RichText::new(f.label).size(FS_SMALL).color(TEXT));
                            let date = f.latest_date.clone().unwrap_or_else(|| "-".into());
                            ui.label(mono(date.as_str(), 12.0, TEXT));
                            ui.label(mono(fmt_count(f.latest_rows).as_str(), 12.0, TEXT));
                            ui.label(mono(fmt_count(f.total_rows).as_str(), 12.0, MUTED));
                            let (st_text, st_color) = match freshness_state(f.latest_date.as_deref(), last_day) {
                                FreshState::Latest => ("最新".to_string(), ACCENT),
                                FreshState::Lag(n) => (format!("滞后 {n} 天"), UP),
                                FreshState::Missing => ("缺失".to_string(), FAINT),
                            };
                            pill(ui, st_text.as_str(), st_color);
                            let mut note = f.note.clone();
                            if let Some(e) = &f.error {
                                note.push_str(&format!(" · 读取失败：{e}"));
                            }
                            ui.add(egui::Label::new(RichText::new(note).size(FS_MICRO).color(MUTED)).wrap());
                            ui.end_row();
                        }
                    });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!(
                        "状态以数据最新交易日（{}）为基准；北向资金遇港股休市、龙虎榜/可转债非交易日会滞后若干天。扫描于 {} · 只读 ext_data/*.parquet，不依赖分片库。",
                        last_day
                            .map(qcore::format_date)
                            .unwrap_or_else(|| "-".into()),
                        if st.scanned_at.is_empty() { "-" } else { st.scanned_at.as_str() }
                    ))
                    .size(FS_MICRO)
                    .color(FAINT),
                );
            }
        }
        ui.add_space(8.0);

        // ---- 上次采集 ----
        let last_run = if st.cfg.last_run_at.is_empty() {
            "尚未采集".to_string()
        } else if st.cfg.last_summary.is_empty() {
            st.cfg.last_run_at.clone()
        } else {
            format!("{} · {}", st.cfg.last_run_at, st.cfg.last_summary)
        };
        kv(ui, "上次采集", &last_run);
        ui.add_space(4.0);

        // ---- 自动采集设置 ----
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let mut on = st.cfg.auto_sync;
            if ui
                .checkbox(&mut on, RichText::new("每日自动采集").size(FS_SMALL).color(TEXT))
                .changed()
            {
                st.cfg.auto_sync = on;
                save_cfg(&st.cfg);
            }
            ui.label(
                RichText::new(format!(
                    "（夸克同步完成后立即触发；交易日 {} 之后兜底定时触发；当日最多一次）",
                    st.cfg.auto_time
                ))
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            ui.label(RichText::new("采集范围").size(FS_SMALL).color(MUTED));
            let cur = normalize_what(&st.cfg.what);
            let cur_label = WHATS
                .iter()
                .find(|(k, _)| *k == cur)
                .map(|(_, l)| *l)
                .unwrap_or(WHATS[0].1);
            let mut chosen: Option<&'static str> = None;
            egui::ComboBox::from_id_salt("ext_what")
                .selected_text(RichText::new(cur_label).size(FS_SMALL).color(TEXT))
                .width(300.0)
                .show_ui(ui, |ui| {
                    for (k, lab) in WHATS.iter() {
                        if ui
                            .selectable_label(cur == *k, RichText::new(*lab).size(FS_SMALL))
                            .clicked()
                        {
                            chosen = Some(*k);
                        }
                    }
                });
            if let Some(k) = chosen {
                st.cfg.what = k.to_string();
                save_cfg(&st.cfg);
            }
            ui.label(RichText::new("定时兜底").size(FS_SMALL).color(MUTED));
            let mut at = st.cfg.auto_time.clone();
            let resp = ui.add(
                egui::TextEdit::singleline(&mut at)
                    .desired_width(56.0)
                    .hint_text(DEFAULT_AUTO_TIME),
            );
            if resp.lost_focus() && resp.changed() && super::quark::parse_hhmm(at.trim()).is_some() {
                st.cfg.auto_time = at.trim().to_string();
                save_cfg(&st.cfg);
            }
        });
        ui.add_space(6.0);

        // ---- 操作按钮 ----
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
            let busy = st.sync_busy || st.scan_busy;
            let label = if st.sync_busy { "采集中…" } else { "立即采集" };
            if primary_button_sized(ui, label, !busy, 96.0, 30.0) {
                do_sync = true;
            }
            let scan_label = if st.scan_busy { "扫描中…" } else { "重新扫描" };
            if ghost_button(ui, scan_label) && !busy {
                do_scan = true;
            }
            if let Some((ok, text)) = &st.message {
                let color = if *ok { ACCENT } else { UP };
                ui.label(RichText::new(text.as_str()).size(FS_SMALL).color(color));
            }
        });

        // ---- 进行中提示 ----
        if st.sync_busy {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new("正在后台采集扩展数据（资金流全市场约 15 分钟），可继续其它操作…")
                        .size(FS_SMALL)
                        .color(ACCENT),
                );
            });
        }

        // ---- 日志（最新在上） ----
        if !st.log.is_empty() {
            ui.add_space(6.0);
            hairline_soft(ui);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("采集日志").size(FS_SMALL).color(MUTED));
                ui.label(
                    RichText::new(format!("最新在上 · 共 {} 行", st.log.len()))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            egui::ScrollArea::vertical()
                .id_salt("ext_log")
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
            RichText::new("说明：采集脚本 upstream_sync_ext.py（--what all 依次 cb→lhb→moneyflow→north→attention，增量幂等；仓库内不放 .py，按 <workspace>/scripts/ → <workspace>/../_scratch/research/ 查找，待 t77 移植为 Rust qupstream ext）；落库 <数据目录>/ext_data/ 下的 parquet。触发后自动刷新上方新鲜度；配置保存在 .cache/settings.json 的 ext 段（可填 python_path 指定解释器）。")
                .size(FS_MICRO)
                .color(FAINT),
        );
    });

    if do_sync {
        // 手动采集后当日不再自动触发。
        st.cfg.last_auto_date = super::quark::today_str();
        save_cfg(&st.cfg);
        let root = if root.trim().is_empty() {
            qcore::resolve_data_root(None).path
        } else {
            PathBuf::from(root)
        };
        st.start_sync(root, "手动");
    }
    if do_scan {
        st.start_scan();
    }
    // 让重绘在后台任务运行时保持活跃（轮询通道用）。
    if st.sync_busy || st.scan_busy {
        st.ctx.request_repaint_after(Duration::from_millis(250));
    }
}

// ==================== 单测 ====================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_values_are_normalized() {
        assert_eq!(normalize_what("all"), "all");
        assert_eq!(normalize_what("CB"), "cb");
        assert_eq!(normalize_what("cb_terms"), "cb_terms");
        assert_eq!(normalize_what(" CB_Terms "), "cb_terms");
        assert_eq!(normalize_what(" Lhb "), "lhb");
        assert_eq!(normalize_what("moneyflow"), "moneyflow");
        assert_eq!(normalize_what("north"), "north");
        assert_eq!(normalize_what("attention"), "attention");
        assert_eq!(normalize_what("unknown"), "all");
        assert_eq!(normalize_what(""), "all");
    }

    #[test]
    fn freshness_state_compares_against_last_trading_day() {
        let exp = qcore::parse_date("2026-12-25");
        assert_eq!(freshness_state(None, exp), FreshState::Missing);
        assert_eq!(freshness_state(Some("bad"), exp), FreshState::Missing);
        assert_eq!(
            freshness_state(Some("2026-12-25"), exp),
            FreshState::Latest
        );
        assert_eq!(
            freshness_state(Some("2026-12-24"), exp),
            FreshState::Lag(1)
        );
        assert_eq!(
            freshness_state(Some("2026-12-22"), exp),
            FreshState::Lag(3)
        );
        // 没有基准交易日时，有数据即视为最新。
        assert_eq!(freshness_state(Some("2026-12-25"), None), FreshState::Latest);
    }

    #[test]
    fn auto_trigger_respects_guards_and_order() {
        let at = Some(18 * 60 + 20);
        // 关闭自动 / 忙 / 今天已跑 / 周末 → 一律不触发。
        assert_eq!(auto_trigger_reason(false, false, 0, 1200, at, false, true), None);
        assert_eq!(auto_trigger_reason(true, true, 0, 1200, at, false, true), None);
        assert_eq!(auto_trigger_reason(true, false, 0, 1200, at, true, true), None);
        assert_eq!(auto_trigger_reason(true, false, 5, 1200, at, false, true), None);
        assert_eq!(auto_trigger_reason(true, false, 6, 1200, at, false, true), None);
        // 夸克同步完成：任何时刻（工作日）都触发，且优先于定时兜底。
        assert_eq!(
            auto_trigger_reason(true, false, 0, 9 * 60, at, false, true),
            Some("夸克同步完成")
        );
        assert_eq!(
            auto_trigger_reason(true, false, 0, 19 * 60, at, false, true),
            Some("夸克同步完成")
        );
        // 未同步：未到点不触发，到点走定时兜底。
        assert_eq!(
            auto_trigger_reason(true, false, 2, 18 * 60 + 19, at, false, false),
            None
        );
        assert_eq!(
            auto_trigger_reason(true, false, 2, 18 * 60 + 20, at, false, false),
            Some("定时兜底")
        );
        // auto_time 非法（None）时只有夸克信号能触发。
        assert_eq!(
            auto_trigger_reason(true, false, 2, 23 * 60, None, false, false),
            None
        );
        assert_eq!(
            auto_trigger_reason(true, false, 2, 23 * 60, None, false, true),
            Some("夸克同步完成")
        );
    }

    #[test]
    fn run_sync_reports_missing_script_without_spawning() {
        let root = std::env::temp_dir();
        let workspace = root.join("no_such_workspace_for_qdesk_ext_test");
        let (tx, _rx) = mpsc::channel();
        let ctx = egui::Context::default();
        let res = run_sync(&ExtCfg::default(), &root, &workspace, &tx, &ctx);
        let err = res.unwrap_err();
        assert!(err.contains("upstream_sync_ext.py"), "{err}");
        assert!(err.contains("_scratch"), "{err}");
    }

    #[test]
    fn script_path_prefers_repo_then_scratch() {
        let base = std::env::temp_dir().join(format!("qdesk_ext_script_test_{}", std::process::id()));
        let ws = base.join("rustquant");
        let scratch = base.join("_scratch").join("research");
        std::fs::create_dir_all(&scratch).unwrap();
        // 只在 _scratch 时能回退找到
        std::fs::write(scratch.join(SCRIPT_NAME), "print('stub')\n").unwrap();
        assert_eq!(script_path(&ws), Some(scratch.join(SCRIPT_NAME)));
        // 仓库内存在时优先仓库内
        let in_repo = ws.join("scripts");
        std::fs::create_dir_all(&in_repo).unwrap();
        std::fs::write(in_repo.join(SCRIPT_NAME), "print('stub')\n").unwrap();
        assert_eq!(script_path(&ws), Some(in_repo.join(SCRIPT_NAME)));
        let _ = std::fs::remove_dir_all(&base);
    }
}
