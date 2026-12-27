//! `hexin-v` token 生成：在 boa_engine（纯 Rust 的 ECMAScript 引擎）里执行 vendor 的 `hexin-v.js`。
//!
//! 为什么需要：问财接口要求请求头 `hexin-v` 是 60 位动态 token（由同花顺 JS 用当前时间 + 浏览器环境算出），
//! 缺失/过期时 Nginx 直接返回 `403 <h1>Nginx forbidden.</h1>`。上游 pywencai 用 Node/jsdom 跑
//! `hexin-v.bundle.js`（5MB）；这里改为：`vendor/prelude.js`（ES5 DOM 垫片）+ 从 `hexin-v.js` 切出的
//! 纯算法段，在 boa_engine 里执行 `__hexin_token()`，不依赖任何外部运行时。

use std::sync::mpsc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};

/// 同花顺 hexin-v 算法脚本（vendor，来源见 `UPSTREAM.json`）。
pub const HEXIN_V_JS: &str = include_str!("vendor/hexin-v.js");
/// ES5 DOM 垫片（console.log 写入 `__hexin_out`，`__hexin_token()` 取最后一个输出）。
pub const PRELUDE_JS: &str = include_str!("vendor/prelude.js");

/// token 生成超时：正常 <100ms；超时说明脚本异常/死循环。
pub const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);
/// 循环迭代上限（防死循环把线程卡死）。
const LOOP_LIMIT: u64 = 200_000_000;
/// 纯算法段的起始标记（跳过文件顶部 jquery 兼容段）。
const SLICE_MARKER: &str = "var TOKEN_SERVER_TIME";

/// 从 `hexin-v.js` 切出纯 token 算法段：从 `var TOKEN_SERVER_TIME` 到文件末尾。
/// 找不到标记时退回整份脚本。
pub fn token_script(hexin_v_js: &str) -> &str {
    match hexin_v_js.find(SLICE_MARKER) {
        Some(idx) => &hexin_v_js[idx..],
        None => hexin_v_js,
    }
}

/// 拼出交给 JS 引擎的完整脚本：DOM 垫片 + token 算法段 + 末尾取 `__hexin_token()` 的值。
pub fn build_script(hexin_v_js: &str) -> String {
    format!(
        "{PRELUDE_JS}\n{}\n;__hexin_token();\n",
        token_script(hexin_v_js)
    )
}

/// 生成一个 60 位 `hexin-v` token（用内置 vendor 脚本）。
pub fn generate_hexin_token() -> Result<String> {
    generate_with(HEXIN_V_JS, TOKEN_TIMEOUT)
}

/// 用给定脚本与超时生成 token（测试/排障用）。
pub fn generate_with(hexin_v_js: &str, timeout: Duration) -> Result<String> {
    let script = build_script(hexin_v_js);
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("qwencai-token".to_string())
        .spawn(move || {
            let r = eval_script(&script);
            let _ = tx.send(r);
        })
        .map_err(|e| anyhow!("无法启动 token 计算线程: {e}"))?;
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            bail!("生成 hexin-v token 超时（{} 秒）", timeout.as_secs())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            bail!("生成 hexin-v token 的线程异常退出（脚本可能触发引擎内部错误）")
        }
    }
}

fn eval_script(script: &str) -> Result<String> {
    use boa_engine::{Context, Source};
    let mut ctx = Context::default();
    ctx.runtime_limits_mut()
        .set_loop_iteration_limit(LOOP_LIMIT);
    let value = ctx
        .eval(Source::from_bytes(script.as_bytes()))
        .map_err(|e| anyhow!("执行 hexin-v.js 失败: {e}"))?;
    let text = value
        .to_string(&mut ctx)
        .map_err(|e| anyhow!("token 转字符串失败: {e}"))?
        .to_std_string_escaped();
    let token = text.trim().to_string();
    if token.is_empty() {
        bail!("hexin-v.js 没有产出 token（console.log 未被调用）");
    }
    Ok(token)
}

/// 校验 token 形态：问财 hexin-v 为 60 位可见 ASCII（无空白、引号、反斜杠）。
pub fn is_valid_token_shape(token: &str) -> bool {
    let t = token.trim();
    t.len() == 60
        && t.bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_contains_marker_and_call() {
        let s = build_script(HEXIN_V_JS);
        assert!(s.contains("var TOKEN_SERVER_TIME"), "algorithm slice missing");
        assert!(s.contains("function __hexin_token"), "prelude missing");
        assert!(s.trim_end().ends_with("__hexin_token();"), "call missing");
    }

    #[test]
    fn token_shape_check() {
        assert!(is_valid_token_shape(
            "A9zIjEDo02CAQa-CF3xn-fmXrfGOVYB_AvmUQ7bd6EeqAXyL3mVQD1IJZNEF"
        ));
        assert!(!is_valid_token_shape("short"));
        assert!(!is_valid_token_shape(&"x".repeat(59)));
        assert!(!is_valid_token_shape(&format!("{} x", "x".repeat(59))));
        assert!(!is_valid_token_shape(&format!("{} \"", "x".repeat(59))));
    }

    #[test]
    fn generates_token_with_boa() {
        let t = generate_hexin_token().expect("boa should generate a token");
        assert!(
            is_valid_token_shape(&t),
            "unexpected token: {t:?} (len {})",
            t.len()
        );
        let t2 = generate_hexin_token().expect("second token");
        assert!(is_valid_token_shape(&t2), "unexpected token: {t2:?}");
    }
}
