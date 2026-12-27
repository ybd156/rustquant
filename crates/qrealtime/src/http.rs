//! HTTP 抓取封装：超时（默认 5s）、UA、重试 2 次、GBK 解码、线程级并发与错误隔离。

use std::time::Duration;

use anyhow::{anyhow, Result};

pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub const DEFAULT_TIMEOUT_SECS: u64 = 5;
pub const DEFAULT_RETRIES: u32 = 2;
pub const DEFAULT_BACKOFF_MS: u64 = 250;
pub const DEFAULT_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct HttpConfig {
    /// 单次请求总超时（连接 + 发送 + 读响应体）。
    pub timeout: Duration,
    /// 失败后的重试次数（默认 2，即最多 3 次尝试）。
    pub retries: u32,
    /// 重试退避基数（第 n 次重试等待 n × backoff）。
    pub backoff: Duration,
    pub user_agent: String,
    pub max_bytes: u64,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            retries: DEFAULT_RETRIES,
            backoff: Duration::from_millis(DEFAULT_BACKOFF_MS),
            user_agent: DEFAULT_USER_AGENT.to_string(),
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

pub struct HttpClient {
    agent: ureq::Agent,
    cfg: HttpConfig,
}

impl HttpClient {
    pub fn new(cfg: HttpConfig) -> Result<Self> {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(cfg.timeout))
            .timeout_connect(Some(cfg.timeout))
            .user_agent(cfg.user_agent.clone())
            .http_status_as_error(true)
            .build();
        Ok(Self {
            agent: ureq::Agent::new_with_config(config),
            cfg,
        })
    }

    pub fn default_client() -> Self {
        Self::new(HttpConfig::default()).expect("HTTP 客户端初始化失败")
    }

    pub fn config(&self) -> &HttpConfig {
        &self.cfg
    }

    /// 仅对可恢复错误重试：超时、IO/连接失败、DNS、429、5xx。
    fn is_retryable(err: &ureq::Error) -> bool {
        match err {
            ureq::Error::StatusCode(code) => *code == 429 || *code >= 500,
            ureq::Error::Timeout(_) | ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => true,
            _ => false,
        }
    }

    fn try_get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>, ureq::Error> {
        let mut req = self.agent.get(url);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut resp = req.call()?;
        let bytes = resp.body_mut().with_config().limit(self.cfg.max_bytes).read_to_vec()?;
        Ok(bytes)
    }

    /// GET 原始字节，带重试。
    pub fn get_bytes(&self, url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>> {
        let mut last_err = String::new();
        for attempt in 0..=self.cfg.retries {
            match self.try_get(url, headers) {
                Ok(bytes) => return Ok(bytes),
                Err(err) => {
                    let retryable = Self::is_retryable(&err);
                    last_err = err.to_string();
                    if !retryable || attempt == self.cfg.retries {
                        break;
                    }
                    std::thread::sleep(self.cfg.backoff * (attempt + 1));
                }
            }
        }
        Err(anyhow!(
            "GET {url} 失败（重试 {} 次）: {last_err}",
            self.cfg.retries
        ))
    }

    /// GET 文本（UTF-8，非法字节有损替换）。
    pub fn get_text(&self, url: &str, headers: &[(&str, &str)]) -> Result<String> {
        let bytes = self.get_bytes(url, headers)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// GET 文本并按 GBK 解码（腾讯/新浪行情接口返回 GBK）。
    pub fn get_gbk(&self, url: &str, headers: &[(&str, &str)]) -> Result<String> {
        let bytes = self.get_bytes(url, headers)?;
        Ok(decode_gbk(&bytes))
    }
}

/// GBK 解码（腾讯、新浪行情接口均为 GBK 编码）。
pub fn decode_gbk(bytes: &[u8]) -> String {
    let (cow, _, _) = encoding_rs::GBK.decode(bytes);
    cow.into_owned()
}

/// 线程级并发执行任务（`std::thread::scope`，不引入额外依赖），按输入顺序返回结果。
///
/// 每个任务内部错误被隔离为 `Err`，不影响其它任务；任务数 ≤ 1 时直接串行执行。
pub fn parallel_map<T, F>(client: &HttpClient, jobs: Vec<F>) -> Vec<Result<T>>
where
    T: Send,
    F: FnOnce(&HttpClient) -> Result<T> + Send,
{
    let n = jobs.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return jobs.into_iter().map(|f| f(client)).collect();
    }
    let mut slots: Vec<Option<Result<T>>> = (0..n).map(|_| None).collect();
    let mut jobs: Vec<Option<F>> = jobs.into_iter().map(Some).collect();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(n);
        for (slot, job) in slots.iter_mut().zip(jobs.iter_mut()) {
            let f = job.take().expect("job present");
            let client_ref: &HttpClient = client;
            handles.push(scope.spawn(move || {
                *slot = Some(f(client_ref));
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });
    slots
        .into_iter()
        .map(|s| s.unwrap_or_else(|| Err(anyhow!("并发抓取任务异常退出（panic）"))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gbk_decoding() {
        // "沪深300" 的 GBK 字节：bb a6 c9 ee 33 30 30
        let bytes = [0xbb, 0xa6, 0xc9, 0xee, 0x33, 0x30, 0x30];
        assert_eq!(decode_gbk(&bytes), "沪深300");
        assert_eq!(decode_gbk(b"abc"), "abc");
    }

    #[test]
    fn default_config_values() {
        let cfg = HttpConfig::default();
        assert_eq!(cfg.timeout, Duration::from_secs(5));
        assert_eq!(cfg.retries, 2);
        assert!(cfg.user_agent.contains("Mozilla/5.0"));
        let client = HttpClient::default_client();
        assert_eq!(client.config().retries, 2);
    }

    #[test]
    fn parallel_map_preserves_order_and_isolates_errors() {
        let client = HttpClient::default_client();
        let jobs: Vec<Box<dyn FnOnce(&HttpClient) -> Result<usize> + Send>> = vec![
            Box::new(|_| Ok(1)),
            Box::new(|_| Err(anyhow!("boom"))),
            Box::new(|_| Ok(3)),
        ];
        let out = parallel_map(&client, jobs);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].as_ref().unwrap(), &1);
        assert!(out[1].is_err());
        assert_eq!(out[2].as_ref().unwrap(), &3);
    }
}
