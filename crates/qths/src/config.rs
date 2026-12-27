//! 配置：默认关闭实盘下单，保存到 `<workspace>/.cache/qths/config.json`。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_GATEWAY_URL: &str = "http://127.0.0.1:19312";
pub const DEFAULT_TIMEOUT_MS: u64 = 3_000;
pub const DEFAULT_MAX_RETRIES: u32 = 1;
/// 单笔最大委托数量（股），默认 100 股（1 手）。
pub const DEFAULT_MAX_ORDER_AMOUNT: u32 = 100;
/// 单笔最大委托金额（元），默认 1 万元。
pub const DEFAULT_MAX_ORDER_NOTIONAL: f64 = 10_000.0;

fn default_gateway_url() -> String {
    DEFAULT_GATEWAY_URL.to_string()
}
fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}
fn default_max_retries() -> u32 {
    DEFAULT_MAX_RETRIES
}
fn default_max_order_amount() -> u32 {
    DEFAULT_MAX_ORDER_AMOUNT
}
fn default_max_order_notional() -> f64 {
    DEFAULT_MAX_ORDER_NOTIONAL
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ThsConfig {
    /// 本地网关地址，默认 `http://127.0.0.1:19312`。
    #[serde(default = "default_gateway_url")]
    pub gateway_url: String,
    /// 单次请求超时（毫秒）。
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// GET 请求最大重试次数（下单请求仅在连接被拒绝时重试，超时不重试）。
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    /// 实盘下单总开关：**默认 false**，只有显式写入 true 才允许下单 / 撤单。
    #[serde(default)]
    pub trading_enabled: bool,
    /// 单笔最大委托数量（股）。
    #[serde(default = "default_max_order_amount")]
    pub max_order_amount: u32,
    /// 单笔最大委托金额（元）。
    #[serde(default = "default_max_order_notional")]
    pub max_order_notional: f64,
}

impl Default for ThsConfig {
    fn default() -> Self {
        Self {
            gateway_url: default_gateway_url(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_retries: DEFAULT_MAX_RETRIES,
            trading_enabled: false,
            max_order_amount: DEFAULT_MAX_ORDER_AMOUNT,
            max_order_notional: DEFAULT_MAX_ORDER_NOTIONAL,
        }
    }
}

impl ThsConfig {
    /// 规范化网关地址：去首尾空白与末尾 `/`；为空回退默认值。
    pub fn normalized_base_url(&self) -> String {
        let u = self.gateway_url.trim().trim_end_matches('/').to_string();
        if u.is_empty() {
            DEFAULT_GATEWAY_URL.to_string()
        } else {
            u
        }
    }

    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms.clamp(200, 60_000)
    }

    pub fn effective_max_retries(&self) -> u32 {
        self.max_retries.min(5)
    }

    /// 配置路径：`<workspace>/.cache/qths/config.json`。
    pub fn load(workspace: &Path) -> Result<Self, String> {
        let p = config_path(workspace);
        if !p.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&p).map_err(|e| format!("读取 {} 失败：{e}", p.display()))?;
        serde_json::from_str::<ThsConfig>(&text)
            .map_err(|e| format!("解析 {} 失败：{e}", p.display()))
    }

    /// 读取配置；文件缺失或损坏时回退默认配置（下单关闭），并返回告警文本。
    pub fn load_or_default(workspace: &Path) -> (Self, Option<String>) {
        match Self::load(workspace) {
            Ok(c) => (c, None),
            Err(e) => (
                Self::default(),
                Some(format!("{e}；已回退默认配置（下单关闭）")),
            ),
        }
    }

    pub fn save(&self, workspace: &Path) -> Result<PathBuf, String> {
        let p = config_path(workspace);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&p, text).map_err(|e| format!("写入 {} 失败：{e}", p.display()))?;
        Ok(p)
    }
}

/// `<workspace>/.cache/qths/config.json`
pub fn config_path(workspace: &Path) -> PathBuf {
    workspace.join(".cache").join("qths").join("config.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_disabled() {
        let c = ThsConfig::default();
        assert!(!c.trading_enabled);
        assert_eq!(c.gateway_url, DEFAULT_GATEWAY_URL);
    }

    #[test]
    fn missing_trading_flag_defaults_false() {
        let c: ThsConfig = serde_json::from_str(r#"{"gateway_url":"http://127.0.0.1:19312"}"#).unwrap();
        assert!(!c.trading_enabled);
        assert_eq!(c.max_order_amount, DEFAULT_MAX_ORDER_AMOUNT);
        assert_eq!(c.max_order_notional, DEFAULT_MAX_ORDER_NOTIONAL);
    }

    #[test]
    fn normalize_base_url() {
        let mut c = ThsConfig::default();
        c.gateway_url = " http://127.0.0.1:19312/ ".into();
        assert_eq!(c.normalized_base_url(), "http://127.0.0.1:19312");
        c.gateway_url = "".into();
        assert_eq!(c.normalized_base_url(), DEFAULT_GATEWAY_URL);
    }
}
