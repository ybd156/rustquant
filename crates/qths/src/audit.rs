//! 审计日志：所有请求（含被闸门拒绝的请求）以 JSONL 追加写入，敏感字段脱敏。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 审计条目（一行 JSON）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    /// UTC 时间字符串（YYYY-MM-DD HH:MM:SS UTC）。
    pub ts: String,
    /// Unix 毫秒时间戳。
    pub ts_ms: u64,
    /// 接口标识，如 `GET /v1/health`、`POST /v1/buy`。
    pub endpoint: String,
    /// 请求参数（已脱敏）。
    pub params: Value,
    /// 是否成功。
    pub ok: bool,
    /// HTTP 状态码（连接失败时为空）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// 请求耗时（毫秒）。
    pub duration_ms: u64,
    /// 闸门判定：`allowed` / `denied` / 未经过闸门时为空。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// 错误信息（已脱敏）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 响应结果摘要（已脱敏）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// 追加式 JSONL 审计日志；`path = None` 时为空操作（测试或禁用）。
#[derive(Debug, Clone)]
pub struct AuditLog {
    path: Option<PathBuf>,
}

impl AuditLog {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 追加一条审计记录。写入失败不会中断交易调用，但会打印到 stderr。
    pub fn write(&self, entry: &AuditEntry) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(dir) {
                    eprintln!("[qths] 创建审计日志目录失败 {}: {e}", dir.display());
                    return;
                }
            }
        }
        let line = match serde_json::to_string(entry) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[qths] 审计日志序列化失败: {e}");
                return;
            }
        };
        match OpenOptions::new().create(true).append(true).open(path) {
            Ok(mut f) => {
                if let Err(e) = writeln!(f, "{line}") {
                    eprintln!("[qths] 写入审计日志失败 {}: {e}", path.display());
                }
            }
            Err(e) => eprintln!("[qths] 打开审计日志失败 {}: {e}", path.display()),
        }
    }
}

/// 当前 Unix 毫秒时间戳。
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// UTC 时间字符串：`YYYY-MM-DD HH:MM:SS UTC`（不引入 chrono 依赖）。
pub fn utc_now_string() -> String {
    format_utc_ms(now_ms())
}

pub fn format_utc_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC")
}

/// ISO-8601 UTC 时间字符串：`YYYY-MM-DDTHH:MM:SSZ`。
pub fn iso_utc_now() -> String {
    let s = format_utc_ms(now_ms());
    let (date, rest) = s.split_once(' ').unwrap_or((&s, ""));
    let time = rest.trim_end_matches(" UTC");
    format!("{date}T{time}Z")
}

/// Howard Hinnant 的 civil_from_days 算法。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 账号脱敏：保留前 2 位与后 2 位，中间以 `****` 代替。
pub fn mask_account(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let head: String = chars[..2].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{head}****{tail}")
}

fn sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "pwd",
        "token",
        "cookie",
        "secret",
        "authorization",
        "session",
        "api_key",
        "apikey",
    ]
    .iter()
    .any(|w| k.contains(w))
}

fn account_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k == "account" || k == "account_no" || k == "accountno" || k.contains("资金账号") || k.contains("股东代码")
}

/// 递归脱敏 JSON：敏感键整体替换为 `[REDACTED]`；账号类字段只保留首尾。
pub fn redact_json(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                if sensitive_key(k) {
                    out.insert(k.clone(), Value::String("[REDACTED]".to_string()));
                } else if account_key(k) {
                    match val {
                        Value::String(s) => {
                            out.insert(k.clone(), Value::String(mask_account(s)));
                        }
                        Value::Number(n) => {
                            out.insert(k.clone(), Value::String(mask_account(&n.to_string())));
                        }
                        other => {
                            out.insert(k.clone(), redact_json(other));
                        }
                    }
                } else {
                    out.insert(k.clone(), redact_json(val));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(redact_json).collect()),
        Value::String(s) => Value::String(redact_string(s)),
        other => other.clone(),
    }
}

/// 字符串内的脱敏：把 `account` 形态的长数字串（>=8 位）遮蔽中段，避免错误信息泄露账号。
fn redact_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.len() >= 8 && run.chars().all(|c| c.is_ascii_digit()) {
            out.push_str(&mask_account(run));
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in s.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_account_and_sensitive_keys() {
        let v = json!({
            "account": "8886381233",
            "token": "abc",
            "cookie": "x",
            "nested": {"password": "p", "ok": true},
            "message": "账号 8886381233 登录"
        });
        let r = redact_json(&v);
        assert_eq!(r["account"], "88****33");
        assert_eq!(r["token"], "[REDACTED]");
        assert_eq!(r["cookie"], "[REDACTED]");
        assert_eq!(r["nested"]["password"], "[REDACTED]");
        assert_eq!(r["nested"]["ok"], true);
        assert!(!r["message"].as_str().unwrap().contains("8886381233"));
    }

    #[test]
    fn utc_format_known_epoch() {
        // 2026-12-28T03:50:00Z
        assert_eq!(format_utc_ms(1_798_429_800_000), "2026-12-28 03:50:00 UTC");
    }

    #[test]
    fn writes_jsonl() {
        let dir = std::env::temp_dir().join(format!("qths_audit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("audit.log");
        let log = AuditLog::new(Some(path.clone()));
        log.write(&AuditEntry {
            ts: utc_now_string(),
            ts_ms: now_ms(),
            endpoint: "POST /v1/buy".into(),
            params: json!({"symbol":"000001","price":9.5,"amount":100}),
            ok: true,
            status: Some(200),
            duration_ms: 2,
            gate: Some("allowed".into()),
            error: None,
            result: Some(json!({"ok": true})),
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let v: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(v["endpoint"], "POST /v1/buy");
        assert_eq!(v["gate"], "allowed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
