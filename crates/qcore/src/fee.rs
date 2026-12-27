//! A 股交易费用模型（默认值：佣金万 0.3 最低 5 元、卖出印花税 0.05%、过户费 0.001%、
//! 单边滑点 5bp）。费率均可通过 CLI 参数覆盖。

use crate::model::Side;

pub fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

#[derive(Clone, Copy, Debug)]
pub struct FeeConfig {
    pub commission_rate: f64,   // 佣金费率（双边）
    pub commission_min: f64,    // 单笔最低佣金（元）
    pub stamp_duty_rate: f64,   // 印花税（仅卖出）
    pub transfer_fee_rate: f64, // 过户费（双边）
    pub slippage_bps: f64,      // 单边滑点（基点）
}

impl Default for FeeConfig {
    fn default() -> Self {
        Self {
            commission_rate: 0.0003,
            commission_min: 5.0,
            stamp_duty_rate: 0.0005,
            transfer_fee_rate: 0.00001,
            slippage_bps: 5.0,
        }
    }
}

impl FeeConfig {
    pub fn commission(&self, amount: f64) -> f64 {
        if amount <= 0.0 {
            0.0
        } else {
            (amount * self.commission_rate).max(self.commission_min)
        }
    }

    pub fn buy_fee(&self, amount: f64) -> f64 {
        if amount <= 0.0 {
            return 0.0;
        }
        round2(self.commission(amount) + amount * self.transfer_fee_rate)
    }

    pub fn sell_fee(&self, amount: f64) -> f64 {
        if amount <= 0.0 {
            return 0.0;
        }
        round2(
            self.commission(amount)
                + amount * (self.stamp_duty_rate + self.transfer_fee_rate),
        )
    }

    /// 成交价加滑点后的执行价。
    pub fn slip(&self, side: Side, price: f64) -> f64 {
        let k = self.slippage_bps / 10_000.0;
        match side {
            Side::Buy => price * (1.0 + k),
            Side::Sell => price * (1.0 - k),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_floor_and_rates() {
        let f = FeeConfig::default();
        // 1 万元买入：佣金 3 元 < 最低 5 元，按 5 元；过户费 0.1 元
        assert!((f.buy_fee(10_000.0) - 5.1).abs() < 1e-9);
        // 100 万元卖出：佣金 300 + 印花税 500 + 过户费 10
        assert!((f.sell_fee(1_000_000.0) - 810.0).abs() < 1e-9);
    }
}
