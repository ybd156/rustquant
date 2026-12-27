//! 问财数据模型：查询结果表、快照、选股池与配置。

use serde::{Deserialize, Serialize};

/// 一次问财查询的完整结果表（多页合并后）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WencaiTable {
    /// 用户问题（问财自然语言查询）。
    pub query: String,
    /// 查询类型，默认 `stock`。
    pub query_type: String,
    /// 数据日期（`YYYY-MM-DD`，来自响应 `meta.time`，缺失时为空）。
    pub data_date: String,
    /// 服务端报告的总行数（`meta.extra.row_count`；缺失时为首屏行数）。
    pub total: usize,
    /// 列名（`columns[].key`，保持服务端顺序）。
    pub columns: Vec<String>,
    /// 行数据：每行与 `columns` 等长，值统一转为字符串。
    pub rows: Vec<Vec<String>>,
    /// 从行中提取并规范化的 A 股代码（如 `000001.SZ`），用于选股池。
    pub codes: Vec<String>,
    /// 实际抓取的页数（1 = 只取了首屏 robot 响应）。
    pub pages_fetched: usize,
    /// token 来源：`boa`（内置 JS 引擎生成）/ `fallback`（设置里的固定 token）。
    pub token_source: String,
}

impl WencaiTable {
    /// 行数。
    pub fn n_rows(&self) -> usize {
        self.rows.len()
    }

    /// 转为待落库的快照（`wencai_snapshots` 只追加）。
    pub fn to_snapshot(&self, fetched_at: i64) -> NewSnapshot {
        NewSnapshot {
            query: self.query.clone(),
            query_type: self.query_type.clone(),
            fetched_at,
            data_date: self.data_date.clone(),
            row_count: self.rows.len() as i64,
            columns: self.columns.clone(),
            rows: self.rows.clone(),
        }
    }
}

/// 待写入的选股快照。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct NewSnapshot {
    pub query: String,
    pub query_type: String,
    pub fetched_at: i64,
    pub data_date: String,
    pub row_count: i64,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// 已落库的选股快照。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WencaiSnapshot {
    pub id: i64,
    pub query: String,
    pub query_type: String,
    pub fetched_at: i64,
    pub data_date: String,
    pub row_count: i64,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// 用户保存的选股池（名称 + 问财查询语句）；`codes` 等由最新快照回填。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WencaiPool {
    pub name: String,
    pub query: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub latest_snapshot_id: Option<i64>,
    #[serde(default)]
    pub data_date: String,
    #[serde(default)]
    pub row_count: usize,
    #[serde(default)]
    pub codes: Vec<String>,
}

/// 问财设置（存于 `<workspace>/.cache/settings.json` 的 `wencai` 段）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WencaiConfig {
    /// 浏览器里登录问财后的 Cookie（`hexin-v` 之外的登录态；可留空，但问财可能限制匿名查询）。
    #[serde(default)]
    pub cookie: String,
    /// 可选的固定 `hexin-v` token：内置 JS 引擎生成失败时回退使用（也可用于排查）。
    #[serde(default)]
    pub hexin_v: String,
}
