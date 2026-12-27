//! 同花顺下单网关（luffy953/ths-trade）HTTP 客户端。
//!
//! 接口（默认 `http://127.0.0.1:19312`）：
//! - `GET  /v1/health`    网关状态 / 券商连接 / license
//! - `POST /v1/buy`       `{symbol, price, amount}`
//! - `POST /v1/sell`      `{symbol, price, amount}`
//! - `POST /v1/cancel`    `{entrust_no}`
//! - `GET  /v1/balance`   资金（只读）
//! - `GET  /v1/positions` 持仓（只读）
//! - `GET  /v1/entrusts`  当日委托（只读）
//!
//! 重试策略：GET 在「连接被拒绝 / 超时」时最多重试 `max_retries` 次；
//! 下单 / 撤单只在「连接被拒绝」（请求确定未发出）时重试 1 次，超时绝不重试并返回 [`ThsError::Uncertain`]。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use serde_json::Value;

use crate::audit::{self, AuditEntry, AuditLog};
use crate::config::ThsConfig;
use crate::gate;
use crate::models::{
    parse_balances, parse_entrusts, parse_positions, Balance, CancelRequest, CancelResponse,
    Entrust, Health, OrderRequest, OrderResponse, Position,
};
use crate::ThsError;

/// 同花顺网关客户端（阻塞式）。可克隆共享，内部 `reqwest::blocking::Client` 自带连接池。
#[derive(Clone)]
pub struct ThsTradeClient {
    http: Client,
    config: ThsConfig,
    base_url: String,
    audit_log: AuditLog,
}

impl std::fmt::Debug for ThsTradeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThsTradeClient")
            .field("base_url", &self.base_url)
            .field("config", &self.config)
            .field("audit_log", &self.audit_log)
            .finish()
    }
}

impl ThsTradeClient {
    /// 用给定配置创建客户端；`audit_path` 为 `None` 时禁用审计文件（仅测试使用）。
    pub fn new(config: ThsConfig, audit_path: Option<PathBuf>) -> Result<Self, ThsError> {
        let base_url = config.normalized_base_url();
        if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
            return Err(ThsError::Config(format!(
                "网关地址必须以 http:// 或 https:// 开头：{}",
                config.gateway_url
            )));
        }
        let timeout = Duration::from_millis(config.effective_timeout_ms());
        let http = Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|e| ThsError::Config(format!("创建 HTTP 客户端失败：{e}")))?;
        Ok(Self {
            http,
            config,
            base_url,
            audit_log: AuditLog::new(audit_path),
        })
    }

    /// 从工作区读取 `<workspace>/.cache/qths/config.json`，审计日志写到 `<workspace>/.cache/qths/audit.log`。
    /// 配置文件缺失时使用默认配置（下单关闭）；损坏时回退默认配置并打印告警。
    pub fn from_workspace(workspace: &Path) -> Result<Self, ThsError> {
        let (config, warn) = ThsConfig::load_or_default(workspace);
        if let Some(w) = warn {
            eprintln!("[qths] {w}");
        }
        let audit_path = workspace.join(".cache").join("qths").join("audit.log");
        Self::new(config, Some(audit_path))
    }

    pub fn config(&self) -> &ThsConfig {
        &self.config
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn audit_path(&self) -> Option<&Path> {
        self.audit_log.path()
    }

    // ---------- 只读接口 ----------

    /// `GET /v1/health`：网关状态、券商连接、账号（已脱敏展示请调用方处理）、license。
    pub fn health(&self) -> Result<Health, ThsError> {
        let v = self.execute("GET", "/v1/health", None, None, true, false)?;
        serde_json::from_value::<Health>(v)
            .map_err(|e| ThsError::Parse(format!("health 响应结构不符：{e}")))
    }

    /// `GET /v1/balance`：资金账户列表（只读）。
    pub fn balance(&self) -> Result<Vec<Balance>, ThsError> {
        let v = self.execute("GET", "/v1/balance", None, None, true, false)?;
        Ok(parse_balances(&v))
    }

    /// `GET /v1/positions`：持仓列表（只读）。
    pub fn positions(&self) -> Result<Vec<Position>, ThsError> {
        let v = self.execute("GET", "/v1/positions", None, None, true, false)?;
        Ok(parse_positions(&v))
    }

    /// `GET /v1/entrusts`：当日委托列表（只读）。
    pub fn entrusts(&self) -> Result<Vec<Entrust>, ThsError> {
        let v = self.execute("GET", "/v1/entrusts", None, None, true, false)?;
        Ok(parse_entrusts(&v))
    }

    // ---------- 交易写接口（受安全闸门约束） ----------

    /// `POST /v1/buy`：买入。先过安全闸门，被拒绝时不发请求，仅写审计日志。
    pub fn buy(&self, req: &OrderRequest) -> Result<OrderResponse, ThsError> {
        self.order("POST", "/v1/buy", req)
    }

    /// `POST /v1/sell`：卖出。先过安全闸门，被拒绝时不发请求，仅写审计日志。
    pub fn sell(&self, req: &OrderRequest) -> Result<OrderResponse, ThsError> {
        self.order("POST", "/v1/sell", req)
    }

    /// `POST /v1/cancel`：撤单。同样受 `trading_enabled` 总开关约束。
    pub fn cancel(&self, req: &CancelRequest) -> Result<CancelResponse, ThsError> {
        let endpoint = "POST /v1/cancel";
        let params = serde_json::to_value(req).unwrap_or(Value::Null);
        if let Err(reason) = gate::check_cancel(&self.config, req) {
            self.audit_denied(endpoint, &params, &reason);
            return Err(ThsError::Gate(reason));
        }
        let v = self.execute("POST", "/v1/cancel", Some(params), Some("allowed"), false, true)?;
        serde_json::from_value::<CancelResponse>(v)
            .map_err(|e| ThsError::Parse(format!("cancel 响应结构不符：{e}")))
    }

    fn order(&self, method: &str, path: &str, req: &OrderRequest) -> Result<OrderResponse, ThsError> {
        let endpoint = format!("{method} {path}");
        let params = serde_json::to_value(req).unwrap_or(Value::Null);
        if let Err(reason) = gate::check_order(&self.config, req) {
            self.audit_denied(&endpoint, &params, &reason);
            return Err(ThsError::Gate(reason));
        }
        let v = self.execute(method, path, Some(params), Some("allowed"), false, true)?;
        serde_json::from_value::<OrderResponse>(v)
            .map_err(|e| ThsError::Parse(format!("{endpoint} 响应结构不符：{e}")))
    }

    fn audit_denied(&self, endpoint: &str, params: &Value, reason: &str) {
        let ts_ms = audit::now_ms();
        self.audit_log.write(&AuditEntry {
            ts: audit::format_utc_ms(ts_ms),
            ts_ms,
            endpoint: endpoint.to_string(),
            params: audit::redact_json(params),
            ok: false,
            status: None,
            duration_ms: 0,
            gate: Some("denied".to_string()),
            error: Some(reason.to_string()),
            result: None,
        });
    }

    // ---------- 请求执行 / 重试 / 审计 ----------

    fn execute(
        &self,
        method: &str,
        path: &str,
        params: Option<Value>,
        gate: Option<&str>,
        is_get: bool,
        is_order: bool,
    ) -> Result<Value, ThsError> {
        let started = Instant::now();
        let endpoint = format!("{method} {path}");
        let url = format!("{}{}", self.base_url, path);
        let audit_params = params.as_ref().map(audit::redact_json).unwrap_or(Value::Null);
        let retry_budget = if is_get {
            self.config.effective_max_retries()
        } else {
            self.config.effective_max_retries().min(1)
        };
        let mut attempt: u32 = 0;
        let outcome: Result<(u16, Value), ThsError> = loop {
            attempt += 1;
            match self.send_once(method, &url, params.as_ref()) {
                Ok(pair) => break Ok(pair),
                Err(e) => {
                    let retryable = match &e {
                        // 连接被拒绝：请求确定未到达网关，可安全重试（含下单）。
                        ThsError::NotConnected(_) => true,
                        // 超时：GET 幂等可重试；下单绝不重试，避免重复报单。
                        ThsError::Timeout(_) => is_get,
                        _ => false,
                    };
                    if retryable && attempt <= retry_budget {
                        std::thread::sleep(Duration::from_millis(150 * u64::from(attempt)));
                        continue;
                    }
                    break Err(e);
                }
            }
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        match outcome {
            Ok((status, value)) => {
                let ok_flag = value.get("ok").and_then(|x| x.as_bool()).unwrap_or(true);
                if !ok_flag {
                    let code = value
                        .get("code")
                        .or_else(|| value.get("error_code"))
                        .map(|c| match c {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_default();
                    let raw_msg = value
                        .get("message")
                        .or_else(|| value.get("msg"))
                        .or_else(|| value.get("error"))
                        .map(|m| match m {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_else(|| "网关返回 ok=false（未附 message）".to_string());
                    let message = audit::redact_json(&Value::String(raw_msg))
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let err = ThsError::Api { code, message };
                    self.audit(&endpoint, &audit_params, false, Some(status), duration_ms, gate, Some(&err.to_string()), Some(&value));
                    return Err(err);
                }
                self.audit(&endpoint, &audit_params, true, Some(status), duration_ms, gate, None, Some(&value));
                Ok(value)
            }
            Err(e) => {
                let e = if is_order {
                    match e {
                        ThsError::Timeout(m) => ThsError::Uncertain(format!(
                            "下单/撤单请求已发出但未收到网关确认（{m}）；结果未知，请在同花顺客户端人工核对委托，切勿盲目重试"
                        )),
                        ThsError::Transport(m) => ThsError::Uncertain(format!(
                            "下单/撤单请求已发出但连接异常（{m}）；结果未知，请在同花顺客户端人工核对委托，切勿盲目重试"
                        )),
                        other => other,
                    }
                } else {
                    e
                };
                self.audit(&endpoint, &audit_params, false, None, duration_ms, gate, Some(&e.to_string()), None);
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn audit(
        &self,
        endpoint: &str,
        params: &Value,
        ok: bool,
        status: Option<u16>,
        duration_ms: u64,
        gate: Option<&str>,
        error: Option<&str>,
        result: Option<&Value>,
    ) {
        let ts_ms = audit::now_ms();
        let error = error.map(|e| {
            audit::redact_json(&Value::String(e.to_string()))
                .as_str()
                .unwrap_or_default()
                .to_string()
        });
        let result = result.map(summarize_result);
        self.audit_log.write(&AuditEntry {
            ts: audit::format_utc_ms(ts_ms),
            ts_ms,
            endpoint: endpoint.to_string(),
            params: params.clone(),
            ok,
            status,
            duration_ms,
            gate: gate.map(|g| g.to_string()),
            error,
            result,
        });
    }

    fn send_once(&self, method: &str, url: &str, params: Option<&Value>) -> Result<(u16, Value), ThsError> {
        let builder = if method == "GET" {
            self.http.get(url)
        } else {
            self.http.post(url).json(params.unwrap_or(&Value::Null))
        };
        let resp = builder.send().map_err(|e| self.classify(e))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .map_err(|e| ThsError::Transport(format!("读取响应失败：{e}")))?;
        if !(200..300).contains(&status) {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.get("message")
                        .or_else(|| v.get("error"))
                        .or_else(|| v.get("msg"))
                        .and_then(|m| m.as_str().map(|s| s.to_string()))
                })
                .unwrap_or_else(|| snippet(&text));
            return Err(ThsError::Http { status, message: msg });
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| ThsError::Parse(format!("{e}；响应片段：{}", snippet(&text))))?;
        Ok((status, value))
    }

    fn classify(&self, e: reqwest::Error) -> ThsError {
        if e.is_timeout() {
            return ThsError::Timeout(format!("{}ms 内未收到网关响应", self.config.effective_timeout_ms()));
        }
        if e.is_connect() {
            return ThsError::NotConnected(format!(
                "无法连接同花顺网关 {}（{}）：请确认已启动同花顺客户端并运行网关 exe（默认 127.0.0.1:19312），且网关地址配置正确",
                self.base_url,
                root_cause(&e)
            ));
        }
        ThsError::Transport(format!("{e}（底层原因：{}）", root_cause(&e)))
    }
}

fn root_cause(e: &dyn std::error::Error) -> String {
    let mut last = e.to_string();
    let mut cur = e.source();
    while let Some(s) = cur {
        last = s.to_string();
        cur = s.source();
    }
    last
}

fn snippet(s: &str) -> String {
    let t: String = s.chars().take(200).collect();
    if s.chars().count() > 200 {
        format!("{t}…")
    } else {
        t
    }
}

/// 审计结果摘要：脱敏后序列化，超长截断到 800 字符。
fn summarize_result(v: &Value) -> Value {
    let redacted = audit::redact_json(v);
    let text = redacted.to_string();
    if text.chars().count() > 800 {
        let t: String = text.chars().take(800).collect();
        Value::String(format!("{t}…(truncated)"))
    } else {
        redacted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    type Handler = Box<dyn Fn(&str, &str, &Value) -> (u16, String) + Send + Sync>;

    struct FakeGateway {
        addr: String,
        shutdown: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
        received: Arc<Mutex<Vec<(String, String, Value)>>>,
    }

    impl FakeGateway {
        fn start(handler: Handler) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let received = Arc::new(Mutex::new(Vec::new()));
            let sd = shutdown.clone();
            let rec = received.clone();
            let handler: Arc<dyn Fn(&str, &str, &Value) -> (u16, String) + Send + Sync> = Arc::from(handler);
            let handle = std::thread::spawn(move || {
                while !sd.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // 每个连接独立线程处理，避免单线程串行造成超时/竞态
                            let rec = rec.clone();
                            let handler = handler.clone();
                            std::thread::spawn(move || {
                                let _ = stream.set_nonblocking(false);
                                // CI 上测试进程并行、CPU 紧张，超时过短会导致假网关提前断开、客户端报 error sending request
                                let _ = stream.set_read_timeout(Some(Duration::from_millis(10_000)));
                                let _ = stream.set_write_timeout(Some(Duration::from_millis(10_000)));
                                if let Some((method, path, body)) = read_http(&mut stream) {
                                    rec.lock().unwrap().push((method.clone(), path.clone(), body.clone()));
                                    let (status, resp) = handler(&method, &path, &body);
                                    let reason = match status {
                                        200 => "OK",
                                        400 => "Bad Request",
                                        404 => "Not Found",
                                        _ => "Internal Server Error",
                                    };
                                    let out = format!(
                                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                                        resp.len()
                                    );
                                    let _ = stream.write_all(out.as_bytes());
                                    let _ = stream.flush();
                                }
                            });
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(3));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
            });
            Self {
                addr,
                shutdown,
                handle: Some(handle),
                received,
            }
        }

        fn requests(&self) -> Vec<(String, String, Value)> {
            self.received.lock().unwrap().clone()
        }
    }

    impl Drop for FakeGateway {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    fn read_http(stream: &mut TcpStream) -> Option<(String, String, Value)> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            match stream.read(&mut tmp) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => return None,
            }
            if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
            if buf.len() > 65_536 {
                return None;
            }
        }
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let req_line = lines.next().unwrap_or("");
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut content_length = 0usize;
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_length {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        let body = &body[..body.len().min(content_length)];
        let val = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(body).unwrap_or(Value::Null)
        };
        Some((method, path, val))
    }

    static AUDIT_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_audit() -> PathBuf {
        let n = AUDIT_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("qths_test_{}_{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("audit.log")
    }

    fn read_audit(path: &Path) -> Vec<Value> {
        match std::fs::read_to_string(path) {
            Ok(t) => t
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    fn enabled_cfg(addr: &str) -> ThsConfig {
        ThsConfig {
            gateway_url: addr.to_string(),
            timeout_ms: 1500,
            max_retries: 0,
            trading_enabled: true,
            max_order_amount: 500,
            max_order_notional: 10_000.0,
        }
    }

    fn default_handler() -> Handler {
        Box::new(|method, path, _body| match (method, path) {
            ("GET", "/v1/health") => (
                200,
                json!({
                    "ok": true, "service": "shipan_ths_gateway", "version": "1.0.0",
                    "connected": true, "account": "8886381233",
                    "license": {"ok": true, "expire_date": "2026-10-29 23:59:59", "remaining_days": 2}
                })
                .to_string(),
            ),
            ("POST", "/v1/buy") => (
                200,
                json!({"ok": true, "elapsedMs": 2.14, "symbol": "000001", "price": 9.5, "amount": 100}).to_string(),
            ),
            ("POST", "/v1/sell") => (
                200,
                json!({"ok": true, "elapsedMs": 1.5, "symbol": "000001", "price": 10.0, "amount": 100}).to_string(),
            ),
            ("POST", "/v1/cancel") => (200, json!({"ok": true, "message": "已撤单"}).to_string()),
            ("GET", "/v1/balance") => (
                200,
                json!({"ok": true, "data": [{"account": "8886381233", "available": 12345.6, "balance": 20000.0, "total_asset": 30000.0, "market_value": 10000.0}]}).to_string(),
            ),
            ("GET", "/v1/positions") => (
                200,
                json!({"ok": true, "data": [{"symbol": "000001", "name": "平安银行", "volume": 100, "cost": 9.5, "market_price": 10.0, "value": 1000, "pnl": 50}]}).to_string(),
            ),
            ("GET", "/v1/entrusts") => (
                200,
                json!({"ok": true, "data": [{"entrust_no": "123456", "symbol": "000001", "price": 9.5, "amount": 100, "status": "已报"}]}).to_string(),
            ),
            _ => (404, json!({"ok": false, "message": "not found"}).to_string()),
        })
    }

    #[test]
    fn health_buy_sell_and_audit() {
        // CI 的 Windows runner 上 loopback 偶发连接重置（error sending request），整段重试；
        // 每次重试都用全新的假网关与审计文件，断言保持严格。
        let mut last = String::new();
        for attempt in 1..=3 {
            match run_health_buy_sell_and_audit() {
                Ok(()) => return,
                Err(e) => {
                    eprintln!("health_buy_sell_and_audit 第 {attempt} 次失败：{e}");
                    last = e;
                }
            }
        }
        panic!("health_buy_sell_and_audit 连续 3 次失败：{last}");
    }

    fn run_health_buy_sell_and_audit() -> Result<(), String> {
        let gw = FakeGateway::start(default_handler());
        let audit = temp_audit();
        let client = ThsTradeClient::new(enabled_cfg(&gw.addr), Some(audit.clone())).map_err(|e| format!("{e:?}"))?;

        let h = client.health().map_err(|e| format!("health: {e:?}"))?;
        assert!(h.ok && h.connected);
        assert_eq!(h.account.as_deref(), Some("8886381233"));
        assert_eq!(h.version, "1.0.0");
        assert!(h.license_ok());

        let r = client.buy(&OrderRequest { symbol: "000001".into(), price: 9.5, amount: 100 }).map_err(|e| format!("buy: {e:?}"))?;
        assert!(r.ok);
        assert_eq!(r.elapsed_ms, Some(2.14));

        let s = client.sell(&OrderRequest { symbol: "000001".into(), price: 10.0, amount: 100 }).map_err(|e| format!("sell: {e:?}"))?;
        assert!(s.ok);
        assert_eq!(s.price, Some(10.0));

        let reqs = gw.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[1].0, "POST");
        assert_eq!(reqs[1].1, "/v1/buy");
        assert_eq!(reqs[1].2["symbol"], "000001");
        assert_eq!(reqs[1].2["amount"], 100);

        let entries = read_audit(&audit);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["endpoint"], "GET /v1/health");
        assert!(entries[0]["ok"].as_bool().unwrap());
        // 审计中账号必须脱敏
        let raw = std::fs::read_to_string(&audit).unwrap();
        assert!(!raw.contains("8886381233"));
        assert!(raw.contains("88****33"));
        assert_eq!(entries[1]["endpoint"], "POST /v1/buy");
        assert_eq!(entries[1]["gate"], "allowed");
        assert_eq!(entries[1]["params"]["price"], 9.5);
        assert_eq!(entries[2]["endpoint"], "POST /v1/sell");
        let _ = std::fs::remove_dir_all(audit.parent().unwrap());
        Ok(())
    }

    #[test]
    fn default_config_denies_buy_without_sending() {
        let gw = FakeGateway::start(default_handler());
        let audit = temp_audit();
        let cfg = ThsConfig { gateway_url: gw.addr.clone(), ..ThsConfig::default() };
        let client = ThsTradeClient::new(cfg, Some(audit.clone())).unwrap();

        let err = client.buy(&OrderRequest { symbol: "000001".into(), price: 9.5, amount: 100 }).unwrap_err();
        assert!(matches!(err, ThsError::Gate(_)), "{err}");
        assert!(err.to_string().contains("trading_enabled=false"));
        let err = client.sell(&OrderRequest { symbol: "000001".into(), price: 9.5, amount: 100 }).unwrap_err();
        assert!(matches!(err, ThsError::Gate(_)));
        let err = client.cancel(&CancelRequest { entrust_no: "123456".into() }).unwrap_err();
        assert!(matches!(err, ThsError::Gate(_)));

        // 网关不应收到任何请求
        assert!(gw.requests().is_empty());
        // 但每次拒绝都写审计
        let entries = read_audit(&audit);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["gate"], "denied");
        assert!(!entries[0]["ok"].as_bool().unwrap());
        assert_eq!(entries[0]["endpoint"], "POST /v1/buy");
        assert!(entries[0]["error"].as_str().unwrap().contains("trading_enabled=false"));
        let _ = std::fs::remove_dir_all(audit.parent().unwrap());
    }

    #[test]
    fn enabled_config_still_denies_over_limits() {
        let gw = FakeGateway::start(default_handler());
        let audit = temp_audit();
        let client = ThsTradeClient::new(enabled_cfg(&gw.addr), Some(audit.clone())).unwrap();

        // 数量超限
        let e1 = client.buy(&OrderRequest { symbol: "000001".into(), price: 9.5, amount: 600 }).unwrap_err();
        assert!(matches!(e1, ThsError::Gate(_)) && e1.to_string().contains("超过上限"), "{e1}");
        // 金额超限：100.01 * 100 = 10001 > 10000
        let e2 = client.sell(&OrderRequest { symbol: "000001".into(), price: 100.01, amount: 100 }).unwrap_err();
        assert!(matches!(e2, ThsError::Gate(_)) && e2.to_string().contains("超过单笔上限"), "{e2}");
        // 非整手
        let e3 = client.buy(&OrderRequest { symbol: "000001".into(), price: 9.5, amount: 50 }).unwrap_err();
        assert!(matches!(e3, ThsError::Gate(_)), "{e3}");

        assert!(gw.requests().is_empty());
        assert_eq!(read_audit(&audit).len(), 3);
        let _ = std::fs::remove_dir_all(audit.parent().unwrap());
    }

    #[test]
    fn read_only_endpoints_parse() {
        let gw = FakeGateway::start(default_handler());
        let client = ThsTradeClient::new(ThsConfig { gateway_url: gw.addr.clone(), ..ThsConfig::default() }, None).unwrap();
        let b = client.balance().unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].available_cash, Some(12345.6));
        let p = client.positions().unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].symbol.as_deref(), Some("000001"));
        let e = client.entrusts().unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].entrust_no.as_deref(), Some("123456"));
        // 只读接口不受 trading_enabled 影响
        assert!(gw.requests().len() == 3);
    }

    #[test]
    fn cancel_allowed_when_enabled() {
        let gw = FakeGateway::start(default_handler());
        let client = ThsTradeClient::new(enabled_cfg(&gw.addr), None).unwrap();
        let r = client.cancel(&CancelRequest { entrust_no: "123456".into() }).unwrap();
        assert!(r.ok);
        let reqs = gw.requests();
        assert_eq!(reqs[0].1, "/v1/cancel");
        assert_eq!(reqs[0].2["entrust_no"], "123456");
    }

    #[test]
    fn api_error_and_http_error() {
        let gw = FakeGateway::start(Box::new(|_m, path, _b| match path {
            "/v1/health" => (200, json!({"ok": false, "code": "NOT_CONNECTED", "message": "未连接同花顺客户端"}).to_string()),
            "/v1/buy" => (200, json!({"ok": false, "message": "资金不足"}).to_string()),
            "/v1/balance" => (500, json!({"ok": false, "message": "内部错误"}).to_string()),
            _ => (404, "not found".to_string()),
        }));
        let audit = temp_audit();
        let client = ThsTradeClient::new(enabled_cfg(&gw.addr), Some(audit.clone())).unwrap();
        match client.health().unwrap_err() {
            ThsError::Api { code, message } => {
                assert_eq!(code, "NOT_CONNECTED");
                assert!(message.contains("未连接"));
            }
            other => panic!("expected Api, got {other}"),
        }
        let e = client.buy(&OrderRequest { symbol: "000001".into(), price: 9.5, amount: 100 }).unwrap_err();
        assert!(matches!(e, ThsError::Api { .. }) && e.to_string().contains("资金不足"), "{e}");
        let e = client.balance().unwrap_err();
        match e {
            ThsError::Http { status, message } => {
                assert_eq!(status, 500);
                assert!(message.contains("内部错误"));
            }
            other => panic!("expected Http, got {other}"),
        }
        let entries = read_audit(&audit);
        assert_eq!(entries.len(), 3);
        assert!(!entries[0]["ok"].as_bool().unwrap());
        assert!(entries[0]["error"].as_str().unwrap().contains("未连接"));
        let _ = std::fs::remove_dir_all(audit.parent().unwrap());
    }

    #[test]
    fn parse_error_reported() {
        let gw = FakeGateway::start(Box::new(|_m, _p, _b| (200, "<html>oops</html>".to_string())));
        let client = ThsTradeClient::new(ThsConfig { gateway_url: gw.addr.clone(), ..ThsConfig::default() }, None).unwrap();
        let e = client.health().unwrap_err();
        assert!(matches!(e, ThsError::Parse(_)), "{e}");
    }

    #[test]
    fn gateway_not_running_is_not_connected() {
        // 绑定后立刻释放，得到一个大概率没人监听的端口
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        let cfg = ThsConfig { gateway_url: addr, timeout_ms: 5000, max_retries: 0, ..ThsConfig::default() };
        let client = ThsTradeClient::new(cfg, None).unwrap();
        let e = client.health().unwrap_err();
        assert!(e.is_not_connected(), "{e}");
        assert!(e.to_string().contains("同花顺客户端"), "{e}");
    }

    #[test]
    fn timeout_get_retries_then_timeout_order_is_uncertain() {
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        let gw = FakeGateway::start(Box::new(move |_m, _p, _b| {
            h2.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(700));
            (200, json!({"ok": true}).to_string())
        }));
        let cfg = ThsConfig {
            gateway_url: gw.addr.clone(),
            timeout_ms: 250,
            max_retries: 1,
            trading_enabled: true,
            max_order_amount: 500,
            max_order_notional: 10_000.0,
        };
        let audit = temp_audit();
        let client = ThsTradeClient::new(cfg, Some(audit.clone())).unwrap();
        // GET 超时：重试 1 次后返回 Timeout
        let e = client.health().unwrap_err();
        assert!(matches!(e, ThsError::Timeout(_)), "{e}");
        // 下单超时：绝不重试，返回 Uncertain
        let e = client.buy(&OrderRequest { symbol: "000001".into(), price: 9.5, amount: 100 }).unwrap_err();
        assert!(matches!(e, ThsError::Uncertain(_)), "{e}");
        assert!(e.to_string().contains("人工核对"));
        let entries = read_audit(&audit);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["endpoint"], "POST /v1/buy");
        assert_eq!(entries[1]["gate"], "allowed");
        let _ = std::fs::remove_dir_all(audit.parent().unwrap());
    }

    #[test]
    fn bad_base_url_rejected() {
        let cfg = ThsConfig { gateway_url: "127.0.0.1:19312".into(), ..ThsConfig::default() };
        assert!(matches!(ThsTradeClient::new(cfg, None), Err(ThsError::Config(_))));
    }
}
