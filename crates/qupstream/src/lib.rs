//! qupstream —— RustQuant 的上游/数据同步工具（原 `scripts/*.py` 的 Rust 实现）。
//!
//! 子命令（见 `main.rs`）：
//! - `sync-datahub`：夸克网盘 a-stock-quark 增量同步（移植自 `sync_datahub.py`，桌面端「数据管理 → 夸克网盘自动更新」直接调用本库）；
//! - `upstream-sync quark|ths|wencai`：查询 GitHub 上游并更新 `UPSTREAM*.json` + 生成 PR 描述；
//! - `ddb`：DuckDB 只读查询辅助（移植自 `scripts/research/ddb.py`）。

#[cfg(feature = "ddb")]
pub mod ddb;
pub mod sync_datahub;
pub mod upstream;
