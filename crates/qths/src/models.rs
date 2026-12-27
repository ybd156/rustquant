//! 网关响应数据模型。字段命名与 luffy953/ths-trade README 及 sdk/shipan.py 保持一致，
//! 同时用宽松解析（别名 / 可选）兼容网关版本差异。

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn default_true() -> bool {
    true
}

/// `GET /v1/health`
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Health {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub version: String,
    /// 是否已连接到券商客户端（xdDemo / 同花顺下单程序）。
    #[serde(default)]
    pub connected: bool,
    /// 资金账号（展示与审计时脱敏）。
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub license: Option<License>,
    /// 兼容顶层 license 字段（demo_trade.py 的读法）。
    #[serde(default)]
    pub expire_date: Option<String>,
    #[serde(default)]
    pub remaining_days: Option<i64>,
    /// 其它未识别字段原样保留（可能是 license 等扩展信息）。
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Health {
    /// license 是否有效：优先 `license.ok`，其次顶层 `remaining_days`，都缺失时按 true。
    pub fn license_ok(&self) -> bool {
        if let Some(l) = &self.license {
            return l.ok;
        }
        match self.remaining_days {
            Some(d) => d > 0,
            None => true,
        }
    }

    /// license 到期时间（`YYYY-MM-DD HH:MM:SS`）。
    pub fn license_expire(&self) -> Option<&str> {
        self.license
            .as_ref()
            .and_then(|l| l.expire_date.as_deref())
            .or(self.expire_date.as_deref())
    }

    /// license 剩余天数。
    pub fn license_remaining_days(&self) -> Option<i64> {
        self.license
            .as_ref()
            .and_then(|l| l.remaining_days)
            .or(self.remaining_days)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct License {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub expire_date: Option<String>,
    #[serde(default)]
    pub remaining_days: Option<i64>,
}

/// 下单请求：`POST /v1/buy` 与 `POST /v1/sell` 共用。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OrderRequest {
    /// 证券代码，如 `000001`。
    pub symbol: String,
    /// 委托价格（元）。
    pub price: f64,
    /// 委托数量（股）。
    pub amount: u32,
}

/// 下单响应：`{"ok":true,"elapsedMs":2.14,"symbol":"000001","price":9.5,"amount":100}`。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OrderResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default, rename = "elapsedMs", alias = "elapsed_ms", alias = "elapsed")]
    pub elapsed_ms: Option<f64>,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub price: Option<f64>,
    #[serde(default)]
    pub amount: Option<u32>,
    /// 网关可能返回的委托编号 / 消息等未文档化字段。
    #[serde(default)]
    pub entrust_no: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// 撤单请求：`POST /v1/cancel`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CancelRequest {
    pub entrust_no: String,
}

/// 撤单响应（字段宽松，未文档化）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CancelResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// `GET /v1/balance` 中的单个资金账户（字段别名兼容常见中文券商命名）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Balance {
    #[serde(default)]
    pub account: Option<String>,
    /// 可用资金。
    #[serde(default, alias = "available", alias = "available_balance", alias = "可用金额", alias = "可用资金")]
    pub available_cash: Option<f64>,
    /// 资金余额。
    #[serde(default, alias = "balance", alias = "cash", alias = "资金余额", alias = "资金余额(元)")]
    pub total_cash: Option<f64>,
    /// 总资产。
    #[serde(default, alias = "total_asset", alias = "asset", alias = "总资产", alias = "总资产(元)")]
    pub total_assets: Option<f64>,
    /// 证券市值。
    #[serde(default, alias = "security_value", alias = "股票市值", alias = "证券市值")]
    pub market_value: Option<f64>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// `GET /v1/positions` 中的单条持仓。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Position {
    #[serde(default, alias = "code", alias = "stock_code", alias = "证券代码")]
    pub symbol: Option<String>,
    #[serde(default, alias = "name", alias = "stock_name", alias = "证券名称")]
    pub symbol_name: Option<String>,
    /// 持仓数量（股）。
    #[serde(default, alias = "quantity", alias = "amount", alias = "current_amount", alias = "股票余额", alias = "持仓数量")]
    pub volume: Option<f64>,
    /// 可用数量（T+1 下当日买入不可卖）。
    #[serde(default, alias = "available_amount", alias = "can_sell", alias = "可用余额", alias = "可卖数量")]
    pub available_volume: Option<f64>,
    /// 成本价。
    #[serde(default, alias = "cost_price", alias = "成本价")]
    pub cost: Option<f64>,
    /// 当前价。
    #[serde(default, alias = "current_price", alias = "price", alias = "市价", alias = "当前价")]
    pub market_price: Option<f64>,
    /// 市值。
    #[serde(default, alias = "market_value", alias = "市值")]
    pub value: Option<f64>,
    /// 浮动盈亏。
    #[serde(default, alias = "profit", alias = "float_profit", alias = "盈亏", alias = "浮动盈亏")]
    pub pnl: Option<f64>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// `GET /v1/entrusts` 中的单条委托。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Entrust {
    #[serde(default, alias = "entrust_id", alias = "order_id", alias = "委托编号")]
    pub entrust_no: Option<String>,
    #[serde(default, alias = "code", alias = "stock_code", alias = "证券代码")]
    pub symbol: Option<String>,
    #[serde(default, alias = "name", alias = "stock_name", alias = "证券名称")]
    pub symbol_name: Option<String>,
    /// 委托价格。
    #[serde(default, alias = "entrust_price", alias = "委托价格")]
    pub price: Option<f64>,
    /// 委托数量。
    #[serde(default, alias = "entrust_amount", alias = "amount", alias = "quantity", alias = "委托数量")]
    pub volume: Option<f64>,
    /// 成交数量。
    #[serde(default, alias = "filled_amount", alias = "filled_volume", alias = "成交数量")]
    pub filled: Option<f64>,
    /// 买卖方向（字符串或数字）。
    #[serde(default, alias = "side", alias = "entrust_bs", alias = "买卖方向")]
    pub direction: Option<Value>,
    /// 委托状态。
    #[serde(default, alias = "entrust_status", alias = "state", alias = "委托状态")]
    pub status: Option<Value>,
    /// 委托时间。
    #[serde(default, alias = "entrust_time", alias = "time", alias = "委托时间")]
    pub entrust_time: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// 解析 `balance` 列表：兼容 `{"ok":true,"data":[...]}` / `{"ok":true,"balances":[...]}` / 顶层数组 / 单个对象。
pub fn parse_balances(v: &Value) -> Vec<Balance> {
    let items = pick_list(v, &["data", "balances", "balance", "items", "result"]);
    match items {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| serde_json::from_value::<Balance>(x.clone()).ok())
            .collect(),
        Some(Value::Object(_)) => serde_json::from_value::<Balance>(items.unwrap().clone())
            .map(|b| vec![b])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// 解析 `positions` 列表。
pub fn parse_positions(v: &Value) -> Vec<Position> {
    parse_list_as::<Position>(v, &["data", "positions", "position", "items", "result"])
}

/// 解析 `entrusts` 列表。
pub fn parse_entrusts(v: &Value) -> Vec<Entrust> {
    parse_list_as::<Entrust>(v, &["data", "entrusts", "entrust", "orders", "items", "result"])
}

fn pick_list<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    match v {
        Value::Array(_) => Some(v),
        Value::Object(map) => {
            for k in keys {
                if let Some(x) = map.get(*k) {
                    if x.is_array() || x.is_object() {
                        return Some(x);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn parse_list_as<T: for<'de> Deserialize<'de>>(v: &Value, keys: &[&str]) -> Vec<T> {
    match pick_list(v, keys) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| serde_json::from_value::<T>(x.clone()).ok())
            .collect(),
        Some(Value::Object(_)) => {
            // 单条对象（如只有一个持仓）
            let inner = pick_list(v, keys).unwrap().clone();
            serde_json::from_value::<T>(inner).map(|x| vec![x]).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// 从 `extra` 中按候选键读取字符串（用于展示未文档化的嵌套结构，例如 balance 的嵌套账户列表）。
pub fn extra_str<'a>(extra: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(Value::String(s)) = extra.get(*k) {
            return Some(s.as_str());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn health_parses_readme_shape() {
        let v = json!({
            "ok": true, "service": "shipan_ths_gateway", "version": "1.0.0",
            "connected": true, "account": "8886381233",
            "license": {"ok": true, "expire_date": "2026-10-29 23:59:59", "remaining_days": 2}
        });
        let h: Health = serde_json::from_value(v).unwrap();
        assert!(h.ok && h.connected);
        assert_eq!(h.account.as_deref(), Some("8886381233"));
        assert!(h.license_ok());
        assert_eq!(h.license_expire(), Some("2026-10-29 23:59:59"));
        assert_eq!(h.license_remaining_days(), Some(2));
    }

    #[test]
    fn health_license_top_level_fallback() {
        let v = json!({"ok": true, "expire_date": "2026-01-01 00:00:00", "remaining_days": 0});
        let h: Health = serde_json::from_value(v).unwrap();
        assert!(!h.license_ok());
        assert_eq!(h.license_expire(), Some("2026-01-01 00:00:00"));
    }

    #[test]
    fn order_response_parses() {
        let v = json!({"ok": true, "elapsedMs": 2.14, "symbol": "000001", "price": 9.5, "amount": 100});
        let r: OrderResponse = serde_json::from_value(v).unwrap();
        assert!(r.ok);
        assert_eq!(r.elapsed_ms, Some(2.14));
        assert_eq!(r.amount, Some(100));
        assert_eq!(r.symbol.as_deref(), Some("000001"));
    }

    #[test]
    fn lists_parse_common_shapes() {
        let arr = json!({"ok": true, "data": [
            {"symbol": "000001", "name": "平安银行", "volume": 100, "cost": 9.5, "market_price": 10.0, "value": 1000, "pnl": 50}
        ]});
        let ps = parse_positions(&arr);
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].symbol.as_deref(), Some("000001"));
        assert_eq!(ps[0].volume, Some(100.0));

        let top = json!([{"code": "600000", "quantity": 200}]);
        assert_eq!(parse_positions(&top)[0].symbol.as_deref(), Some("600000"));

        let b = json!({"ok": true, "data": [{"account": "8886381233", "available": 12345.6, "balance": 20000.0, "total_asset": 30000.0, "market_value": 10000.0}]});
        let bs = parse_balances(&b);
        assert_eq!(bs.len(), 1);
        assert_eq!(bs[0].available_cash, Some(12345.6));
        assert_eq!(bs[0].total_assets, Some(30000.0));

        let e = json!({"ok": true, "entrusts": [{"entrust_no": "123", "symbol": "000001", "price": 9.5, "amount": 100, "status": "已报"}]});
        let es = parse_entrusts(&e);
        assert_eq!(es.len(), 1);
        assert_eq!(es[0].entrust_no.as_deref(), Some("123"));
    }
}
