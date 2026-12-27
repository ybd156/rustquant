//! qths —— 同花顺自动下单接入（luffy953/ths-trade 本地 REST 网关适配器 + jyApiZx/thsapi 发行版更新器）。
//!
//! 设计要点：
//! - 网关固定为本机 `http://127.0.0.1:19312`（可配置），只做本地 HTTP 调用，不内嵌任何券商协议。
//! - **下单安全闸门默认关闭**：`ThsConfig::trading_enabled` 缺省为 `false`，只有配置文件显式写入
//!   `"trading_enabled": true` 且单笔数量 / 金额不超上限时才允许 `buy` / `sell` / `cancel`。
//! - 所有请求（含被闸门拒绝的请求）写入 JSONL 审计日志，账号等敏感字段脱敏。
//! - 上游更新器只读取 GitHub 公开信息并下载 `thsapi` x64 zip 到 `<workspace>/.cache/upstream/thsapi/<version>/`，
//!   校验 sha256、原子解压，不覆盖已安装版本目录（避免覆盖正在使用的 DLL）。

pub mod audit;
pub mod client;
pub mod config;
pub mod gate;
pub mod models;
pub mod updater;

pub use audit::{redact_json, AuditEntry, AuditLog, mask_account};
pub use client::ThsTradeClient;
pub use config::{config_path, ThsConfig, DEFAULT_GATEWAY_URL};
pub use gate::{check_cancel, check_order};
pub use models::*;
pub use updater::{
    DownloadOutcome, ReleaseAsset, ThsApiCheck, ThsTradeCheck, UpdateCheck, Updater,
    UpstreamManifest,
};

/// 统一错误类型：消息面向用户可读，覆盖连接、超时、HTTP、业务、解析、闸门与上游更新。
#[derive(Debug, Clone)]
pub enum ThsError {
    /// 配置错误（如超时非法）。
    Config(String),
    /// 网关未启动 / 连接被拒绝。
    NotConnected(String),
    /// 请求超时（GET 可重试；下单请求会转为 `Uncertain`）。
    Timeout(String),
    /// 下单 / 撤单请求已发出但未收到确认：结果未知，必须人工核对，禁止盲目重试。
    Uncertain(String),
    /// 其它传输层错误（读响应失败等）。
    Transport(String),
    /// HTTP 状态非 2xx。
    Http { status: u16, message: String },
    /// 网关返回 `ok=false` 的业务错误。
    Api { code: String, message: String },
    /// 响应不是合法 JSON 或字段缺失。
    Parse(String),
    /// 安全闸门拒绝。
    Gate(String),
    /// 本地文件 / 解压 / 校验错误。
    Io(String),
    /// 上游更新器错误（GitHub API、下载、校验）。
    Upstream(String),
}

impl std::fmt::Display for ThsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ThsError::Config(m) => write!(f, "配置错误：{m}"),
            ThsError::NotConnected(m) => write!(f, "{m}"),
            ThsError::Timeout(m) => write!(f, "请求超时：{m}"),
            ThsError::Uncertain(m) => write!(f, "{m}"),
            ThsError::Transport(m) => write!(f, "网关连接异常：{m}"),
            ThsError::Http { status, message } => write!(f, "网关返回 HTTP {status}：{message}"),
            ThsError::Api { code, message } => {
                if code.is_empty() {
                    write!(f, "网关业务错误：{message}")
                } else {
                    write!(f, "网关业务错误（{code}）：{message}")
                }
            }
            ThsError::Parse(m) => write!(f, "响应解析失败：{m}"),
            ThsError::Gate(m) => write!(f, "下单安全闸门拒绝：{m}"),
            ThsError::Io(m) => write!(f, "本地文件错误：{m}"),
            ThsError::Upstream(m) => write!(f, "上游更新失败：{m}"),
        }
    }
}

impl std::error::Error for ThsError {}

impl ThsError {
    /// 是否是「网关未运行 / 连不上」类错误（桌面端据此显示启动指引）。
    pub fn is_not_connected(&self) -> bool {
        matches!(self, ThsError::NotConnected(_))
    }
}
