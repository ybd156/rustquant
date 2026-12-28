//! # qpaper — 虚拟资金池
//!
//! 每个策略实例一个独立虚拟资金池（策略类型 + 参数 + 初始资金 + 起始日期 + 状态），
//! 数据更新到新交易日后自动按池策略选股/调仓、模拟成交、更新现金/持仓/净值，
//! 并把预测 / 委托 / 成交 / 每日净值写入只追加账本（DuckDB `.cache/paper.duckdb`）。
//!
//! 主要入口：
//! - [`PaperStore`]：DuckDB 持久化（`paper_pools / paper_signals / paper_orders / paper_trades /
//!   paper_positions / paper_nav / paper_runs`）
//! - [`run_pools`] / [`run_one`]：自动虚拟交易（快照/DuckDB 缓存载入，幂等）
//! - [`create_pool`] / [`update_pool_config`] / [`reset_pool`] / [`archive_pool`]：池管理
//! - [`etf3`]：ETF 三资产年度再平衡（510300 40% / 513100 30% / 518880 30%，独立 ETF 分片库
//!   `etf_daily.duckdb`；`run_pools` 自动分派）+ 执行助手 [`etf3::plan`]（最新收盘价再平衡清单）
//!
//! 口径：
//! - 调仓日（起始日期起第 `di % rebalance == 0` 个交易日）收盘选股 → 生成委托 → **次日开盘**撮合；
//! - 涨停不买、跌停不卖、停牌不成交；T+1；100 股整数倍（卖出允许零股）；佣金/最低佣金/印花税/过户费/滑点按池参数；
//! - 同一交易日只执行一次（`paper_runs` 主键 `(pool_id, trade_date)`，整日写入单事务）；已发生记录不可改写。

pub mod daily;
pub mod engine;
pub mod etf3;
pub mod ext;
pub mod model;
pub mod regime;
pub mod screen;
pub mod store;

pub use daily::{
    auto_enabled, daily_auto_check, daily_status, daily_tick, set_auto_enabled, AutoStatus,
    DailyReport,
};
pub use engine::{
    latest_data_date, latest_data_date_at, open_data_store, open_data_store_at, pools_needing_run,
    run_one, run_pools, run_pools_at, run_with_md, RunRequest,
};
pub use etf3::{etf3_fee, template as etf3_template, Etf3Data, Plan, PlanLeg};
pub use model::*;
pub use regime::{
    overlay_choices_text, overlay_label, overlay_valid, RegimeSeries, RegimeSignal,
    OVERLAY_CHOICES, OVERLAY_HALF, OVERLAY_OFF, OVERLAY_THRESHOLD, OVERLAY_ZERO,
};
pub use store::{default_db_path, in_tx, PaperStore};

use anyhow::{anyhow, Result};
use qcore::format_date;

/// 新建池的默认起始日期（今天往前约两年）。
pub fn default_start_date() -> String {
    format_date(today_local() - 730)
}

/// 生成下一个池 id：`pool-001`、`pool-002` …
pub fn next_pool_id(store: &PaperStore) -> Result<String> {
    let pools = store.list_pools()?;
    let mut max_n = 0u32;
    for p in &pools {
        if let Some(rest) = p.pool_id.strip_prefix("pool-") {
            if let Ok(n) = rest.parse::<u32>() {
                max_n = max_n.max(n);
            }
        }
    }
    Ok(format!("pool-{:03}", max_n + 1))
}

/// 新建资金池（校验参数；初始现金 = 初始资金；状态 running）。
pub fn create_pool(store: &PaperStore, cfg: &PoolConfig) -> Result<Pool> {
    let cfg = cfg.normalized();
    cfg.validate().map_err(|e| anyhow!("参数校验失败：{e}"))?;
    let now = now_local();
    let pool_id = next_pool_id(store)?;
    let cash = cfg.initial_capital;
    let pool = Pool {
        pool_id,
        config: cfg,
        status: STATUS_RUNNING.to_string(),
        day_index: 0,
        last_date: String::new(),
        last_signal_date: String::new(),
        pending_signal_date: String::new(),
        cash,
        created_at: now.clone(),
        updated_at: now,
    };
    store.insert_pool(&pool)?;
    Ok(pool)
}

/// 编辑池参数。已有交易记录（day_index > 0）后，起始日期与初始资金锁定（需重置或新建）。
pub fn update_pool_config(store: &PaperStore, pool_id: &str, cfg: &PoolConfig) -> Result<Pool> {
    let Some(mut p) = store.get_pool(pool_id)? else {
        return Err(anyhow!("资金池不存在: {pool_id}"));
    };
    if p.status == STATUS_ARCHIVED {
        return Err(anyhow!("已归档的资金池不能编辑"));
    }
    let cfg = cfg.normalized();
    cfg.validate().map_err(|e| anyhow!("参数校验失败：{e}"))?;
    if p.day_index > 0 {
        if cfg.start_date != p.config.start_date {
            return Err(anyhow!(
                "已有交易记录后起始日期不可修改（当前 {}）；如需更改请重置或新建资金池",
                p.config.start_date
            ));
        }
        if (cfg.initial_capital - p.config.initial_capital).abs() > 1e-6 {
            return Err(anyhow!(
                "已有交易记录后初始资金不可修改（当前 {:.2}）；如需更改请重置或新建资金池",
                p.config.initial_capital
            ));
        }
    }
    p.config = cfg;
    if p.day_index == 0 {
        p.cash = p.config.initial_capital;
    }
    p.updated_at = now_local();
    store.update_pool(&p)?;
    Ok(p)
}

/// 启动（running）。
pub fn start_pool(store: &PaperStore, pool_id: &str) -> Result<()> {
    let Some(p) = store.get_pool(pool_id)? else {
        return Err(anyhow!("资金池不存在: {pool_id}"));
    };
    if p.status == STATUS_ARCHIVED {
        return Err(anyhow!("已归档的资金池请先「恢复」再启动"));
    }
    store.set_status(pool_id, STATUS_RUNNING)
}

/// 停止（stopped）：不再自动执行，已有账本保留。
pub fn stop_pool(store: &PaperStore, pool_id: &str) -> Result<()> {
    let Some(p) = store.get_pool(pool_id)? else {
        return Err(anyhow!("资金池不存在: {pool_id}"));
    };
    if p.status == STATUS_ARCHIVED {
        return Err(anyhow!("已归档的资金池不能停止"));
    }
    store.set_status(pool_id, STATUS_STOPPED)
}

/// 归档（archived）：保留全部历史，不再执行；清空待撮合委托，避免恢复后误成交旧信号。
pub fn archive_pool(store: &PaperStore, pool_id: &str) -> Result<()> {
    let Some(mut p) = store.get_pool(pool_id)? else {
        return Err(anyhow!("资金池不存在: {pool_id}"));
    };
    p.status = STATUS_ARCHIVED.to_string();
    p.pending_signal_date.clear();
    p.updated_at = now_local();
    store.update_pool(&p)
}

/// 恢复归档池为「已停止」，由用户决定何时启动。
pub fn restore_pool(store: &PaperStore, pool_id: &str) -> Result<()> {
    let Some(p) = store.get_pool(pool_id)? else {
        return Err(anyhow!("资金池不存在: {pool_id}"));
    };
    if p.status != STATUS_ARCHIVED {
        return Err(anyhow!("该池未归档"));
    }
    store.set_status(pool_id, STATUS_STOPPED)
}

/// 重置池（清空账本与持仓，现金恢复为初始资金，状态 running）。
pub fn reset_pool(store: &PaperStore, pool_id: &str) -> Result<()> {
    store.reset_pool(pool_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_store() -> (PaperStore, std::path::PathBuf) {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("qpaper-test-{pid}-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("paper.duckdb");
        (PaperStore::open(&path).unwrap(), path)
    }

    fn sample_cfg(name: &str) -> PoolConfig {
        let mut c = PoolConfig::default();
        c.name = name.into();
        c.start_date = "2024-01-02".into();
        c.initial_capital = 500_000.0;
        c
    }

    #[test]
    fn pool_crud_and_persistence() {
        let (store, path) = temp_store();
        let a = create_pool(&store, &sample_cfg("甲")).unwrap();
        let b = create_pool(&store, &sample_cfg("乙")).unwrap();
        assert_eq!(a.pool_id, "pool-001");
        assert_eq!(b.pool_id, "pool-002");
        assert_eq!(a.cash, 500_000.0);
        assert_eq!(a.status, STATUS_RUNNING);

        // 校验失败不入库
        let mut bad = sample_cfg("丙");
        bad.initial_capital = 10.0;
        assert!(create_pool(&store, &bad).is_err());
        assert_eq!(store.list_pools().unwrap().len(), 2);

        // 编辑参数
        let mut cfg = a.config.clone();
        cfg.top = 15;
        cfg.name = "甲-改".into();
        let edited = update_pool_config(&store, &a.pool_id, &cfg).unwrap();
        assert_eq!(edited.config.top, 15);
        assert_eq!(edited.config.name, "甲-改");

        // 重开数据库（模拟重启应用）后仍在
        drop(store);
        let store2 = PaperStore::open(&path).unwrap();
        let got = store2.get_pool(&a.pool_id).unwrap().unwrap();
        assert_eq!(got.config.top, 15);
        assert_eq!(got.config.name, "甲-改");
        assert_eq!(got.config.initial_capital, 500_000.0);

        // 停止 / 启动 / 归档 / 恢复
        stop_pool(&store2, &a.pool_id).unwrap();
        assert_eq!(store2.get_pool(&a.pool_id).unwrap().unwrap().status, STATUS_STOPPED);
        assert!(run_one(&store2, &a.pool_id).is_err());
        start_pool(&store2, &a.pool_id).unwrap();
        archive_pool(&store2, &a.pool_id).unwrap();
        assert_eq!(store2.get_pool(&a.pool_id).unwrap().unwrap().status, STATUS_ARCHIVED);
        assert!(update_pool_config(&store2, &a.pool_id, &cfg).is_err());
        restore_pool(&store2, &a.pool_id).unwrap();
        assert_eq!(store2.get_pool(&a.pool_id).unwrap().unwrap().status, STATUS_STOPPED);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn locked_fields_after_run_and_reset() {
        let (store, path) = temp_store();
        let p = create_pool(&store, &sample_cfg("甲")).unwrap();
        // 模拟已处理 1 个交易日
        let mut run = p.clone();
        run.day_index = 1;
        run.last_date = "2024-01-02".into();
        run.cash = 123.0;
        store.update_pool(&run).unwrap();
        let mut cfg = p.config.clone();
        cfg.start_date = "2024-06-01".into();
        assert!(update_pool_config(&store, &p.pool_id, &cfg).is_err());
        let mut cfg2 = p.config.clone();
        cfg2.initial_capital = 1_000_000.0;
        assert!(update_pool_config(&store, &p.pool_id, &cfg2).is_err());
        let mut cfg3 = p.config.clone();
        cfg3.rebalance = 5;
        assert!(update_pool_config(&store, &p.pool_id, &cfg3).is_ok());

        reset_pool(&store, &p.pool_id).unwrap();
        let after = store.get_pool(&p.pool_id).unwrap().unwrap();
        assert_eq!(after.day_index, 0);
        assert_eq!(after.cash, 500_000.0);
        assert!(after.last_date.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn default_start_date_parses() {
        assert!(qcore::parse_date(&default_start_date()).is_some());
    }
}
