//! 本地设置：`<workspace>/.cache/settings.json` 的 `wencai` 段（Cookie 与固定 token 回退）。
//!
//! 文件结构与 `qrealtime` 的实时设置共用同一个 JSON 文件：用 `#[serde(flatten)]` 保留其它段的未知字段，
//! 保存 `wencai` 段时不会覆盖别人写的键。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::model::WencaiConfig;

/// `.cache/settings.json` 的完整结构（未知段原样保留）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub wencai: WencaiConfig,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// 默认设置路径：`<workspace>/.cache/settings.json`。
pub fn default_settings_path() -> PathBuf {
    qcore::workspace_root()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("settings.json")
}

/// 读取设置；文件不存在或内容损坏时返回默认值（不报错，避免设置文件拖垮主流程）。
pub fn load_settings(path: &Path) -> Settings {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
        Err(_) => Settings::default(),
    }
}

/// 写入设置（自动建父目录）。
pub fn save_settings(path: &Path, s: &Settings) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建设置目录失败: {}", parent.display()))?;
        }
    }
    let text = serde_json::to_string_pretty(s).context("序列化设置失败")?;
    std::fs::write(path, text).with_context(|| format!("写入设置失败: {}", path.display()))?;
    Ok(())
}

/// 只读取 `wencai` 段。
pub fn load_wencai_config(path: &Path) -> WencaiConfig {
    load_settings(path).wencai
}

/// 只更新 `wencai` 段（其它段原样保留）。
pub fn save_wencai_config(path: &Path, cfg: &WencaiConfig) -> Result<()> {
    let mut s = load_settings(path);
    s.wencai = cfg.clone();
    save_settings(path, &s)
}

/// Cookie 清理：去掉 CR/LF（HTTP 头注入风险）并折叠空白，与上游 pywencai 的 sanitize 行为一致。
pub fn sanitize_cookie(cookie: &str) -> String {
    let s = cookie.replace(['\r', '\n'], " ");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cookie 脱敏展示：只显示键名与长度，不暴露值。
pub fn mask_cookie(cookie: &str) -> String {
    let trimmed = cookie.trim();
    if trimmed.is_empty() {
        return "（未配置）".to_string();
    }
    let keys: Vec<String> = trimmed
        .split(';')
        .filter_map(|part| {
            let k = part.split('=').next().unwrap_or("").trim();
            if k.is_empty() {
                None
            } else {
                Some(format!("{k}=***"))
            }
        })
        .collect();
    format!("{} · {} 字符", keys.join("; "), trimmed.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_newlines() {
        assert_eq!(sanitize_cookie(" a=1;\r\n b=2 "), "a=1; b=2");
        assert_eq!(sanitize_cookie("a=1;\nb=2"), "a=1; b=2");
        assert_eq!(sanitize_cookie(""), "");
    }

    #[test]
    fn mask_hides_values() {
        assert_eq!(mask_cookie(""), "（未配置）");
        assert_eq!(mask_cookie("   "), "（未配置）");
        let m = mask_cookie("v=ABCDEF; cid=12345");
        assert!(!m.contains("ABCDEF"), "{m}");
        assert!(!m.contains("12345"), "{m}");
        assert!(m.contains("v=***"), "{m}");
        assert!(m.contains("cid=***"), "{m}");
        assert!(m.contains("字符"), "{m}");
    }

    #[test]
    fn roundtrip_preserves_other_sections() {
        let dir = std::env::temp_dir().join(format!("qwencai-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, r#"{"realtime":{"poll_secs":30},"wencai":{"cookie":"old"}}"#).unwrap();

        let mut cfg = load_wencai_config(&path);
        assert_eq!(cfg.cookie, "old");
        cfg.cookie = "v=NEW".to_string();
        save_wencai_config(&path, &cfg).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"poll_secs\": 30") || text.contains("\"poll_secs\":30"), "{text}");
        let s: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(s.wencai.cookie, "v=NEW");
        assert!(s.extra.contains_key("realtime"));

        // 损坏文件 → 默认值
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load_wencai_config(&path).cookie, "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
