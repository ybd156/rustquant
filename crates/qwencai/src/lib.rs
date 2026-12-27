//! # qwencai —— 同花顺问财选股（Rust 原生）
//!
//! 不依赖 Node/Python：用 `boa_engine` 执行 vendor 的 `hexin-v.js` 生成 `hexin-v` token，
//! 用 `reqwest`（blocking + rustls）请求问财 robot 首屏与 landing 分页，解析为表格后写入 DuckDB。
//!
//! 上游参考：[`HeRiki/pywencai-enhanced`](https://github.com/HeRiki/pywencai-enhanced)（v0.3.0，见 `UPSTREAM.json`）；
//! 其中失效的 landing 接口已按 2026-12-28 实测结果修正（见 `parse.rs` / `client.rs` 模块注释与 README）。
//!
//! ## 快速开始
//!
//! ```no_run
//! use qwencai::{WencaiClient, WencaiStore};
//!
//! let client = WencaiClient::from_settings()?;             // 读取 .cache/settings.json 的 wencai 段
//! let table = client.search("沪深300成分股 最新价 最新涨跌幅", 4)?; // 最多 4 页（400 行）
//! let store = WencaiStore::open_default()?;
//! let id = store.insert_snapshot(&table.to_snapshot(1_700_000_000))?;
//! store.upsert_pool("沪深300成分股", &table.query, 1_700_000_000)?;
//! # Ok::<(), anyhow::Error>(())
//! ```

pub mod client;
pub mod model;
pub mod parse;
pub mod settings;
pub mod store;
pub mod token;

pub use client::{
    WencaiClient, DEFAULT_QUERY_TYPE, DEFAULT_TIMEOUT, DEFAULT_USER_AGENT, MAX_PAGES_CAP, PERPAGE,
    ROBOT_DATA_URL, TOKEN_TTL,
};
pub use model::{NewSnapshot, WencaiConfig, WencaiPool, WencaiSnapshot, WencaiTable};
pub use parse::{
    build_landing_url, encode_component, extract_codes, is_auth_failure, normalize_code,
    normalize_data_date, IWENCAI_BASE,
};
pub use settings::{
    default_settings_path, load_settings, load_wencai_config, mask_cookie, sanitize_cookie,
    save_settings, save_wencai_config, Settings,
};
pub use store::{default_wencai_db_path, WencaiStore, WENCAI_DB_FILE};
pub use token::{generate_hexin_token, is_valid_token_shape};
