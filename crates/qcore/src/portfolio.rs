//! 组合与撮合：现金、持仓、T+1 可用股数、费用、成交流水。

use std::collections::BTreeMap;

use crate::date::Date;
use crate::fee::{round2, FeeConfig};
use crate::model::Side;

#[derive(Clone, Debug, Default)]
pub struct Position {
    pub qty: i64,
    pub available: i64, // T+1 可卖数量
    pub avg_cost: f64,  // 含费用成本价
    pub last: f64,      // 最近标记价
}

#[derive(Clone, Debug)]
pub struct TradeRecord {
    pub date: Date,
    pub symbol: String,
    pub side: Side,
    pub qty: i64,
    /// 精确数量（支持零股/分数股；常规整手交易等于 qty）。
    pub qty_f: f64,
    pub price: f64,
    pub amount: f64,
    pub fee: f64,
    pub cash_after: f64,
}

pub struct Portfolio {
    pub cash: f64,
    pub positions: BTreeMap<String, Position>,
    pub fee_cfg: FeeConfig,
    pub realized_pnl: f64,
    pub total_fees: f64,
    pub total_turnover: f64,
    pub trades: Vec<TradeRecord>,
}

impl Portfolio {
    pub fn new(cash: f64, fee_cfg: FeeConfig) -> Self {
        Self {
            cash,
            positions: BTreeMap::new(),
            fee_cfg,
            realized_pnl: 0.0,
            total_fees: 0.0,
            total_turnover: 0.0,
            trades: Vec::new(),
        }
    }

    pub fn equity(&self) -> f64 {
        let mv: f64 = self
            .positions
            .values()
            .map(|p| p.qty as f64 * p.last)
            .sum();
        self.cash + mv
    }

    pub fn mark(&mut self, symbol: &str, price: f64) {
        if let Some(p) = self.positions.get_mut(symbol) {
            if price > 0.0 {
                p.last = price;
            }
        }
    }

    pub fn mark_all(&mut self, prices: &BTreeMap<String, f64>) {
        for (sym, px) in prices {
            self.mark(sym, *px);
        }
    }

    /// 日终释放 T+1：当日买入的股份次一交易日起可卖。
    pub fn release_t1(&mut self) {
        for p in self.positions.values_mut() {
            p.available = p.qty;
        }
    }

    pub fn position_qty(&self, symbol: &str) -> i64 {
        self.positions.get(symbol).map(|p| p.qty).unwrap_or(0)
    }

    /// 买入：price 为已含滑点的执行价；qty_wanted 会向下取整到 100 股整数倍。
    /// 返回实际成交股数（0 表示未成交）。
    pub fn buy(&mut self, date: Date, symbol: &str, price: f64, qty_wanted: i64) -> i64 {
        if price <= 0.0 || qty_wanted <= 0 {
            return 0;
        }
        let mut qty = (qty_wanted / 100) * 100;
        if qty <= 0 {
            return 0;
        }
        // 按可用现金调整手数
        loop {
            let amount = price * qty as f64;
            let fee = self.fee_cfg.buy_fee(amount);
            if amount + fee <= self.cash + 1e-9 {
                break;
            }
            let excess = amount + fee - self.cash;
            let cut = (((excess / price / 100.0).ceil() as i64).max(1)) * 100;
            qty = ((qty - cut) / 100) * 100;
            if qty <= 0 {
                return 0;
            }
        }
        let amount = round2(price * qty as f64);
        let fee = self.fee_cfg.buy_fee(amount);
        self.cash -= amount + fee;
        if self.cash.abs() < 0.005 {
            self.cash = 0.0;
        }
        let pos = self.positions.entry(symbol.to_string()).or_default();
        let old_qty = pos.qty;
        let old_cost = pos.avg_cost;
        pos.qty = old_qty + qty;
        pos.avg_cost = if pos.qty > 0 {
            (old_cost * old_qty as f64 + amount + fee) / pos.qty as f64
        } else {
            0.0
        };
        pos.last = price;
        // available 不变：当日买入不可卖（T+1）
        self.total_fees += fee;
        self.total_turnover += amount;
        self.trades.push(TradeRecord {
            date,
            symbol: symbol.to_string(),
            side: Side::Buy,
            qty,
            qty_f: qty as f64,
            price,
            amount,
            fee,
            cash_after: round2(self.cash),
        });
        qty
    }

    /// 卖出：qty_wanted 会被 available 限制；允许零股（不足 100 股可一次性卖出）。
    pub fn sell(&mut self, date: Date, symbol: &str, price: f64, qty_wanted: i64) -> i64 {
        if price <= 0.0 || qty_wanted <= 0 {
            return 0;
        }
        let (available, avg_cost) = match self.positions.get(symbol) {
            Some(p) => (p.available, p.avg_cost),
            None => return 0,
        };
        let qty = qty_wanted.min(available).max(0);
        if qty <= 0 {
            return 0;
        }
        let amount = round2(price * qty as f64);
        let fee = self.fee_cfg.sell_fee(amount);
        self.cash += amount - fee;
        self.realized_pnl += (price - avg_cost) * qty as f64 - fee;
        let remove = {
            let pos = self.positions.get_mut(symbol).unwrap();
            pos.qty -= qty;
            pos.available -= qty;
            pos.qty <= 0
        };
        if remove {
            self.positions.remove(symbol);
        }
        self.total_fees += fee;
        self.total_turnover += amount;
        self.trades.push(TradeRecord {
            date,
            symbol: symbol.to_string(),
            side: Side::Sell,
            qty,
            qty_f: qty as f64,
            price,
            amount,
            fee,
            cash_after: round2(self.cash),
        });
        qty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_plus_1_and_cash() {
        let mut pf = Portfolio::new(100_000.0, FeeConfig::default());
        let q = pf.buy(1, "600000.XSHG", 10.0, 1000);
        assert_eq!(q, 1000);
        // 当日不可卖
        assert_eq!(pf.sell(1, "600000.XSHG", 10.0, 1000), 0);
        pf.release_t1();
        assert_eq!(pf.sell(2, "600000.XSHG", 11.0, 1000), 1000);
        assert!(pf.positions.is_empty());
        assert!(pf.cash > 100_000.0);
    }
}
