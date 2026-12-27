//! 下单安全闸门：默认禁用；只有显式开启 `trading_enabled=true` 且单笔数量 / 金额不超上限才放行。

use crate::config::ThsConfig;
use crate::models::{CancelRequest, OrderRequest};

/// 校验一笔委托。返回 `Ok(())` 表示放行；`Err(原因)` 表示拒绝（原因会写入审计日志并返回给调用方）。
///
/// 判定顺序：
/// 1. `trading_enabled` 必须为 true；
/// 2. 代码非空、仅允许 6 位数字（A 股代码）；
/// 3. 价格必须为有限正数；
/// 4. 数量 > 0 且 ≤ `max_order_amount`；
/// 5. 数量为 100 的整数倍（A 股一手 = 100 股）；
/// 6. 金额 `price × amount` ≤ `max_order_notional`；
/// 7. 配置上限本身必须为正（防止误配 0 或负数）。
pub fn check_order(cfg: &ThsConfig, req: &OrderRequest) -> Result<(), String> {
    if !cfg.trading_enabled {
        return Err("实盘下单开关未开启（trading_enabled=false，默认关闭）".to_string());
    }
    if cfg.max_order_amount == 0 || !(cfg.max_order_notional > 0.0) || !cfg.max_order_notional.is_finite() {
        return Err("配置错误：max_order_amount / max_order_notional 必须为正数".to_string());
    }
    let sym = req.symbol.trim();
    if sym.len() != 6 || !sym.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("非法证券代码「{}」：需为 6 位数字", req.symbol));
    }
    if !req.price.is_finite() || req.price <= 0.0 {
        return Err(format!("非法委托价格 {}：必须为正数", req.price));
    }
    if req.amount == 0 {
        return Err("委托数量必须大于 0".to_string());
    }
    if req.amount > cfg.max_order_amount {
        return Err(format!(
            "委托数量 {} 超过上限 {} 股",
            req.amount, cfg.max_order_amount
        ));
    }
    if req.amount % 100 != 0 {
        return Err(format!("委托数量 {} 不是 100 股（1 手）的整数倍", req.amount));
    }
    let notional = req.price * req.amount as f64;
    if notional > cfg.max_order_notional {
        return Err(format!(
            "委托金额 {:.2} 元超过单笔上限 {:.2} 元",
            notional, cfg.max_order_notional
        ));
    }
    Ok(())
}

/// 校验一笔撤单。撤单同属交易写操作，同样受 `trading_enabled` 总开关约束。
pub fn check_cancel(cfg: &ThsConfig, req: &CancelRequest) -> Result<(), String> {
    if !cfg.trading_enabled {
        return Err("实盘下单开关未开启（trading_enabled=false，默认关闭）".to_string());
    }
    let no = req.entrust_no.trim();
    if no.is_empty() || no.len() > 32 || !no.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!("非法委托编号「{}」", req.entrust_no));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled() -> ThsConfig {
        ThsConfig {
            trading_enabled: true,
            max_order_amount: 500,
            max_order_notional: 10_000.0,
            ..ThsConfig::default()
        }
    }

    fn order(price: f64, amount: u32) -> OrderRequest {
        OrderRequest {
            symbol: "000001".into(),
            price,
            amount,
        }
    }

    #[test]
    fn default_config_denies() {
        let cfg = ThsConfig::default();
        let err = check_order(&cfg, &order(9.5, 100)).unwrap_err();
        assert!(err.contains("trading_enabled=false"));
        assert!(check_cancel(&cfg, &CancelRequest { entrust_no: "123456".into() }).is_err());
    }

    #[test]
    fn enabled_allows_within_limits() {
        let cfg = enabled();
        assert!(check_order(&cfg, &order(9.5, 100)).is_ok());
        assert!(check_order(&cfg, &order(100.0, 100)).is_ok()); // 10000 == 上限
        assert!(check_cancel(&cfg, &CancelRequest { entrust_no: "123456".into() }).is_ok());
    }

    #[test]
    fn rejects_over_amount() {
        let cfg = enabled();
        let err = check_order(&cfg, &order(9.5, 600)).unwrap_err();
        assert!(err.contains("超过上限"));
    }

    #[test]
    fn rejects_over_notional() {
        let cfg = enabled();
        // 100.01 * 100 = 10001 > 10000
        let err = check_order(&cfg, &order(100.01, 100)).unwrap_err();
        assert!(err.contains("超过单笔上限"));
    }

    #[test]
    fn rejects_bad_inputs() {
        let cfg = enabled();
        assert!(check_order(&cfg, &order(9.5, 0)).is_err());
        assert!(check_order(&cfg, &order(9.5, 50)).is_err());
        assert!(check_order(&cfg, &order(0.0, 100)).is_err());
        assert!(check_order(&cfg, &order(f64::NAN, 100)).is_err());
        let mut o = order(9.5, 100);
        o.symbol = "00001".into();
        assert!(check_order(&cfg, &o).is_err());
        o.symbol = "000001.SZ".into();
        assert!(check_order(&cfg, &o).is_err());
    }

    #[test]
    fn rejects_zero_limits() {
        let mut cfg = enabled();
        cfg.max_order_amount = 0;
        assert!(check_order(&cfg, &order(9.5, 100)).is_err());
        let mut cfg = enabled();
        cfg.max_order_notional = 0.0;
        assert!(check_order(&cfg, &order(9.5, 100)).is_err());
    }

    #[test]
    fn cancel_validation() {
        let cfg = enabled();
        assert!(check_cancel(&cfg, &CancelRequest { entrust_no: "".into() }).is_err());
        assert!(check_cancel(&cfg, &CancelRequest { entrust_no: "12 34".into() }).is_err());
        assert!(check_cancel(&cfg, &CancelRequest { entrust_no: "A-1".into() }).is_err());
    }
}
