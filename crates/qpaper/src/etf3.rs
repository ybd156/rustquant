//! ETF 三资产年度再平衡（策略键 `etf3`）：510300 40% / 513100 30% / 518880 30%。
//!
//! 与股票池的区别：数据来自独立的 ETF 日线分片库（`<db_dir>/etf_daily.duckdb`，表 `data`），
//! 不走股票 `MarketData`；不选股，按 250 个交易日（≈1 年）定期再平衡；ETF 免印花税、免过户费、
//! 100 份整数倍、T+1、佣金/最低佣金/滑点按池参数。依据：`docs/small-capital-1w-etf.md` P3
//! （t76 后复权口径：11.51% 年化 / 22.8% 最大回撤 / 0.89 Sharpe / DSR 0.549 / 真实净超额 t 1.35；
//! 旧 qfq 口径 13.10% / 29.2% / 0.87 已废弃，见 `docs/t76-reconciliation.md`），以及 `scripts/etf_research/t65_common.py` 的
//! 成交口径（调仓信号日收盘生成、次日开盘价 ± 滑点成交）。
//!
//! 另提供「执行助手」`plan()`：给定投入资金与当前持仓，按最新收盘价生成再平衡清单（股数取
//! 100 股整数倍并预留费用），供实盘手工执行参考。

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use qcore::{format_date, parse_date, round2, Date, FeeConfig, Portfolio, Position, Side};

use crate::model::*;
use crate::store::{self, in_tx, PaperStore};
use crate::engine::RunRequest;

/// ETF 三资产目标：代码、名称、目标权重。
pub const ETF3_TARGET: [(&str, &str, f64); 3] = [
    ("510300", "沪深300ETF", 0.40),
    ("513100", "纳指ETF", 0.30),
    ("518880", "黄金ETF", 0.30),
];

/// 年度再平衡周期（交易日）：每 250 个交易日再平衡一次。
pub const ETF3_REBALANCE_DAYS: usize = 250;

/// 三只 ETF 的默认费用（t65 回测口径：佣金 3bp、最低 5 元、免印花税、免过户费、滑点 5bp）。
pub fn etf3_fee() -> FeeConfig {
    FeeConfig {
        commission_rate: 0.0003,
        commission_min: 5.0,
        stamp_duty_rate: 0.0,
        transfer_fee_rate: 0.0,
        slippage_bps: 5.0,
    }
}

/// 新建池模板：ETF 三资产默认参数（用户仍可改资金/起始日期/费用）。
pub fn template(initial_capital: f64, start_date: &str) -> PoolConfig {
    let mut c = PoolConfig::default();
    c.name = "ETF 三资产 40/30/30".into();
    c.strategy = "etf3".into();
    c.lookback = 60;
    c.top = 3;
    c.rebalance = ETF3_REBALANCE_DAYS as usize;
    c.market_filter = String::new();
    c.board = "all".into();
    c.regime_overlay = String::new();
    c.min_amount = 0.0;
    c.min_list_days = 0;
    c.exclude_st = false;
    c.universe_codes = Vec::new();
    c.commission_rate = 0.0003;
    c.commission_min = 5.0;
    c.stamp_duty_rate = 0.0;
    c.transfer_fee_rate = 0.0;
    c.slippage_bps = 5.0;
    c.initial_capital = initial_capital;
    c.start_date = start_date.to_string();
    c
}

/// 分片库默认路径：`qdata::db::default_db_path()` 同目录下的 `etf_daily.duckdb`。
pub fn etf_db_path() -> std::path::PathBuf {
    qdata::db::default_db_path().join("etf_daily.duckdb")
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EtfQuote {
    pub open: f64,
    pub close: f64,
}

/// ETF 三资产日线数据（按日期升序，对齐三只标的）。
#[derive(Clone, Debug, Default)]
pub struct Etf3Data {
    pub dates: Vec<Date>,
    pub quotes: Vec<[Option<EtfQuote>; 3]>,
    /// 份额拆分检测：`(标的序号, 拆分生效的数据索引, 倍数)`。
    pub splits: Vec<(usize, usize, i64)>,
    pub source: String,
}

fn symbol_idx(sym: &str) -> Option<usize> {
    ETF3_TARGET.iter().position(|(s, _, _)| *s == sym)
}

impl Etf3Data {
    /// 从 `etf_daily.duckdb` 读取三只 ETF 的日线（只读打开，不写库）。
    pub fn load() -> Result<Self> {
        let path = etf_db_path();
        Self::load_from(&path)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(anyhow!(
                "未找到 ETF 分片库 {}。请先在「数据管理」同步/构建 ETF 日线（etf_daily），或先运行一次数据同步。",
                path.display()
            ));
        }
        let cfg = duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .context("DuckDB 只读配置失败")?;
        let conn = duckdb::Connection::open_with_flags(path, cfg)
            .with_context(|| format!("打开 ETF 分片库失败：{}", path.display()))?;
        let mut stmt = conn
            .prepare(
                "SELECT code, strftime(date, '%Y-%m-%d') AS d, open, close FROM data \
                 WHERE code IN ('510300','513100','518880') ORDER BY date, code",
            )
            .context("查询 ETF 日线失败")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<f64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                ))
            })
            .context("读取 ETF 日线失败")?;
        let mut by_day: std::collections::BTreeMap<Date, [Option<EtfQuote>; 3]> =
            std::collections::BTreeMap::new();
        for r in rows {
            let (code, ds, open, close) = r?;
            let Some(j) = symbol_idx(&code) else { continue };
            let Some(d) = parse_date(&ds) else { continue };
            let Some(c) = close.filter(|v| v.is_finite() && *v > 0.0) else {
                continue;
            };
            let o = open.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(c);
            by_day.entry(d).or_insert([None; 3])[j] = Some(EtfQuote { open: o, close: c });
        }
        if by_day.is_empty() {
            return Err(anyhow!(
                "ETF 分片库 {} 中没有 510300/513100/518880 的日线数据",
                path.display()
            ));
        }
        let (dates, quotes): (Vec<Date>, Vec<[Option<EtfQuote>; 3]>) = by_day.into_iter().unzip();
        let mut data = Self::from_quotes(dates, quotes);
        data.source = format!("本地 ETF 分片库（{}）", path.display());
        Ok(data)
    }

    /// 由已排序的日期与行情构造（自动检测份额拆分）。
    pub fn from_quotes(dates: Vec<Date>, quotes: Vec<[Option<EtfQuote>; 3]>) -> Self {
        let mut splits = Vec::new();
        for j in 0..3 {
            for i in 1..quotes.len() {
                if let (Some(a), Some(b)) = (quotes[i - 1][j], quotes[i][j]) {
                    if a.close > 0.0 && b.close > 0.0 {
                        let r = b.close / a.close;
                        // 单日腰斩以上（且非退市归零）视为份额拆分/折算
                        if (0.05..0.4).contains(&r) {
                            let mult = (1.0 / r).round() as i64;
                            if mult >= 2 {
                                splits.push((j, i, mult));
                            }
                        }
                    }
                }
            }
        }
        Self {
            dates,
            quotes,
            splits,
            source: String::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.dates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dates.is_empty()
    }

    /// 某个标的最近一个有效收盘价（日期, 价格）。
    pub fn latest_close(&self, j: usize) -> Option<(Date, f64)> {
        self.dates
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, d)| self.quotes[i][j].map(|q| (*d, q.close)))
    }

    /// 某个标的最近一个有效开盘价（日期, 价格）。
    pub fn latest_open(&self, j: usize) -> Option<(Date, f64)> {
        self.dates
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, d)| self.quotes[i][j].map(|q| (*d, q.open)))
    }

    /// 起始日期之后的数据索引。
    pub fn day_indices(&self, start: Date) -> Vec<usize> {
        (0..self.dates.len()).filter(|&i| self.dates[i] >= start).collect()
    }

    /// 起始日期之后第一个三只 ETF 都有行情的交易日位置（再平衡锚点）。
    pub fn anchor_pos(&self, days: &[usize]) -> Option<usize> {
        days.iter().position(|&i| self.quotes[i].iter().all(|q| q.is_some()))
    }

    /// 距下一次再平衡（信号日）还有几个交易日，以及该信号日日期（日历内）；`signal_today` 表示最新数据日就是信号日。
    pub fn next_rebalance(&self, start: Date) -> (String, i64, bool) {
        let days = self.day_indices(start);
        let Some(a) = self.anchor_pos(&days) else {
            return (String::new(), 0, false);
        };
        let lp = days.len().saturating_sub(1);
        let k = if lp <= a {
            0
        } else {
            (lp - a + ETF3_REBALANCE_DAYS - 1) / ETF3_REBALANCE_DAYS
        };
        let pos = a + k * ETF3_REBALANCE_DAYS;
        let away = (pos - lp) as i64;
        let date = days.get(pos).map(|&i| format_date(self.dates[i])).unwrap_or_default();
        (date, away, pos == lp)
    }
}

// ==================== 执行助手：再平衡清单 ====================

#[derive(Clone, Debug, Default)]
pub struct PlanLeg {
    pub symbol: String,
    pub name: String,
    pub weight: f64,
    pub price: f64,
    pub held_qty: i64,
    pub target_qty: i64,
    pub delta_qty: i64,
    /// "buy" | "sell" | "hold"
    pub side: String,
    pub amount: f64,
    pub fee: f64,
    pub drift_before: f64,
    pub drift_after: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub capital: f64,
    pub asof: String,
    pub cash: f64,
    pub market_value: f64,
    pub legs: Vec<PlanLeg>,
    pub sell_amount: f64,
    pub sell_fee: f64,
    pub buy_amount: f64,
    pub buy_fee: f64,
    pub est_fee: f64,
    pub cash_after: f64,
    pub next_signal: String,
    pub next_signal_days: i64,
    pub signal_today: bool,
    pub note: String,
}

/// 按最新收盘价生成再平衡清单：`capital` 为投入总资金（现金 + 持仓市值），`holdings` 为当前持有份额。
pub fn plan(
    capital: f64,
    holdings: &HashMap<String, i64>,
    data: &Etf3Data,
    start: Option<Date>,
) -> Result<Plan> {
    if !capital.is_finite() || capital < 1000.0 {
        return Err(anyhow!("投入资金需 ≥ 1000 元（当前 {}）", capital));
    }
    let fee_cfg = etf3_fee();
    let asof_idx = (0..data.len())
        .rev()
        .find(|&i| data.quotes[i].iter().any(|q| q.is_some()))
        .ok_or_else(|| anyhow!("ETF 分片库为空"))?;
    let mut asof = data.dates[asof_idx];
    let mut prices = [0.0f64; 3];
    for j in 0..3 {
        let (d, px) = data
            .latest_close(j)
            .ok_or_else(|| anyhow!("缺少 {} 的最新收盘价", ETF3_TARGET[j].0))?;
        prices[j] = px;
        if d > asof {
            asof = d;
        }
    }
    let mut held = [0i64; 3];
    for j in 0..3 {
        let q = *holdings.get(ETF3_TARGET[j].0).unwrap_or(&0);
        if q < 0 {
            return Err(anyhow!("{} 持仓份额不能为负", ETF3_TARGET[j].0));
        }
        held[j] = q;
    }
    let market_value: f64 = (0..3).map(|j| held[j] as f64 * prices[j]).sum();
    if market_value > capital + 1.0 {
        return Err(anyhow!(
            "当前持仓市值 {:.2} 元超过投入资金 {:.2} 元。请把「投入资金」填为 现金 + 持仓市值（持仓按最新收盘价估算）。",
            market_value,
            capital
        ));
    }
    let cash = (capital - market_value).max(0.0);
    let mut legs: Vec<PlanLeg> = Vec::new();
    for j in 0..3 {
        let w = ETF3_TARGET[j].2;
        let px_buy = fee_cfg.slip(Side::Buy, prices[j]);
        let budget = capital * w;
        let mut target = if px_buy > 0.0 {
            ((budget / px_buy) / 100.0).floor().max(0.0) as i64 * 100
        } else {
            0
        };
        // 预留费用：金额 + 预估买入费用 ≤ 该腿预算
        while target > 0 {
            let amt = round2(target as f64 * px_buy);
            if amt + fee_cfg.buy_fee(amt) <= budget + 1e-9 {
                break;
            }
            target -= 100;
        }
        let delta = target - held[j];
        let (side, amount, fee) = if delta < 0 {
            let amt = round2((-delta) as f64 * fee_cfg.slip(Side::Sell, prices[j]));
            ("sell", amt, fee_cfg.sell_fee(amt))
        } else if delta > 0 {
            let amt = round2(delta as f64 * px_buy);
            ("buy", amt, fee_cfg.buy_fee(amt))
        } else {
            ("hold", 0.0, 0.0)
        };
        let drift_before = held[j] as f64 * prices[j] / capital - w;
        let drift_after = target as f64 * prices[j] / capital - w;
        legs.push(PlanLeg {
            symbol: ETF3_TARGET[j].0.into(),
            name: ETF3_TARGET[j].1.into(),
            weight: w,
            price: prices[j],
            held_qty: held[j],
            target_qty: target,
            delta_qty: delta,
            side: side.into(),
            amount,
            fee,
            drift_before,
            drift_after,
        });
    }
    // 现金约束：买入金额 + 买入费用 ≤ 现金 + 卖出金额 − 卖出费用
    // 注意：f64 空迭代器 `.sum()` 为 -0.0（Rust 标准库保留零符号），统一 `+ 0.0` 归一为 +0.0，避免显示 "-0.00"。
    let sell_amount: f64 =
        legs.iter().filter(|l| l.side == "sell").map(|l| l.amount).sum::<f64>() + 0.0;
    let sell_fee: f64 = legs.iter().filter(|l| l.side == "sell").map(|l| l.fee).sum::<f64>() + 0.0;
    let mut buy_amount: f64 =
        legs.iter().filter(|l| l.side == "buy").map(|l| l.amount).sum::<f64>() + 0.0;
    let mut buy_fee: f64 = legs.iter().filter(|l| l.side == "buy").map(|l| l.fee).sum::<f64>() + 0.0;
    let mut cash_after = cash + sell_amount - sell_fee - buy_amount - buy_fee;
    let mut guard = 0usize;
    while cash_after < -1e-6 && guard < 100_000 {
        guard += 1;
        // 每次从金额最大的买入腿撤 1 手（100 份）
        let Some(idx) = legs
            .iter()
            .enumerate()
            .filter(|(_, l)| l.delta_qty > 0)
            .max_by(|a, b| {
                a.1.amount
                    .partial_cmp(&b.1.amount)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i)
        else {
            break;
        };
        {
            let l = &mut legs[idx];
            l.target_qty -= 100;
            l.delta_qty -= 100;
            if l.delta_qty <= 0 {
                l.delta_qty = 0;
                l.side = "hold".into();
                l.amount = 0.0;
                l.fee = 0.0;
            } else {
                let px_buy = fee_cfg.slip(Side::Buy, l.price);
                l.amount = round2(l.delta_qty as f64 * px_buy);
                l.fee = fee_cfg.buy_fee(l.amount);
            }
            l.drift_after = l.target_qty as f64 * l.price / capital - l.weight;
        }
        buy_amount = legs.iter().filter(|l| l.side == "buy").map(|l| l.amount).sum::<f64>() + 0.0;
        buy_fee = legs.iter().filter(|l| l.side == "buy").map(|l| l.fee).sum::<f64>() + 0.0;
        cash_after = cash + sell_amount - sell_fee - buy_amount - buy_fee;
    }
    let cash_after = round2(cash_after) + 0.0;

    let (mut next_signal, mut next_signal_days, mut signal_today) =
        (String::new(), 0i64, false);
    if let Some(st) = start {
        let days = data.day_indices(st);
        if let Some(a) = data.anchor_pos(&days) {
            if let Some(lp) = days.iter().rposition(|&i| i <= asof_idx) {
                let k = if lp <= a {
                    0
                } else {
                    (lp - a + ETF3_REBALANCE_DAYS - 1) / ETF3_REBALANCE_DAYS
                };
                let pos = a + k * ETF3_REBALANCE_DAYS;
                next_signal_days = (pos - lp) as i64;
                signal_today = pos == lp;
                if let Some(&i) = days.get(pos) {
                    next_signal = format_date(data.dates[i]);
                }
            }
        }
    }

    Ok(Plan {
        capital,
        asof: format_date(asof),
        cash,
        market_value,
        legs,
        sell_amount,
        sell_fee,
        buy_amount,
        buy_fee,
        est_fee: round2(sell_fee + buy_fee),
        cash_after,
        next_signal,
        next_signal_days,
        signal_today,
        note: format!(
            "按 {} 收盘价估算，委托份额取 100 份整数倍并预留费用；实际成交价以执行日开盘价 ± 滑点 5bp 为准。",
            format_date(asof)
        ),
    })
}

/// 清单 CSV（带 BOM，Excel 直接打开不乱码）。
pub fn plan_csv(p: &Plan) -> String {
    let mut s = String::from(
        "\u{feff}方向,代码,名称,委托份额,参考价,预估金额,预估费用,目标权重,当前权重,调仓前偏离,说明\n",
    );
    for l in &p.legs {
        let dir = match l.side.as_str() {
            "buy" => "买入",
            "sell" => "卖出",
            _ => "不动",
        };
        let note = match l.side.as_str() {
            "buy" => {
                if l.held_qty == 0 {
                    "建仓"
                } else {
                    "加仓"
                }
            }
            "sell" => {
                if l.target_qty == 0 {
                    "清仓"
                } else {
                    "减仓"
                }
            }
            _ => "持有不动",
        };
        let cur_w = if p.capital > 0.0 {
            l.held_qty as f64 * l.price / p.capital * 100.0
        } else {
            0.0
        };
        s.push_str(&format!(
            "{dir},{},{},{},{:.3},{:.2},{:.2},{:.1}%,{:.1}%,{:+.1}%,{note}\n",
            l.symbol,
            l.name,
            l.delta_qty.abs(),
            l.price,
            l.amount,
            l.fee,
            l.weight * 100.0,
            cur_w,
            l.drift_before * 100.0
        ));
    }
    s
}

/// 清单纯文本摘要（CLI 输出 / 日志）。
pub fn plan_text(p: &Plan) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "ETF 三资产 40/30/30 再平衡清单（数据截至 {}）\n",
        p.asof
    ));
    out.push_str(&format!(
        "投入资金 {:.2} 元 = 现金 {:.2} + 持仓市值 {:.2}\n",
        p.capital, p.cash, p.market_value
    ));
    out.push_str(&format!(
        "预计卖出 {:.2} 元（费用 {:.2}）、买入 {:.2} 元（费用 {:.2}），合计费用 {:.2} 元，执行后现金 {:.2} 元\n",
        p.sell_amount, p.sell_fee, p.buy_amount, p.buy_fee, p.est_fee, p.cash_after
    ));
    for l in &p.legs {
        let dir = match l.side.as_str() {
            "buy" => "买入",
            "sell" => "卖出",
            _ => "不动",
        };
        out.push_str(&format!(
            "  {} {} {} 当前 {} 份 → 目标 {} 份（{} {} 份，约 {:.2} 元，费用 {:.2} 元，权重 {:.0}%）\n",
            dir,
            l.symbol,
            l.name,
            l.held_qty,
            l.target_qty,
            dir,
            l.delta_qty.abs(),
            l.amount,
            l.fee,
            l.weight * 100.0
        ));
    }
    if !p.next_signal.is_empty() {
        if p.signal_today {
            out.push_str(&format!(
                "今日（{}）为年度再平衡信号日：收盘后生成清单，下一交易日开盘执行。\n",
                p.next_signal
            ));
        } else {
            out.push_str(&format!(
                "下一次再平衡信号日约 {}（约 {} 个交易日后；日期以交易日历为准）。\n",
                p.next_signal, p.next_signal_days
            ));
        }
    } else if p.next_signal_days > 0 {
        out.push_str(&format!(
            "距下一次年度再平衡信号日还有 {} 个交易日（超出当前行情日历；每 {} 个交易日一次）。\n",
            p.next_signal_days, ETF3_REBALANCE_DAYS
        ));
    }
    out.push_str(&p.note);
    out.push('\n');
    out
}

// ==================== 引擎 ====================

struct EtfLive {
    pool: Pool,
    pf: Portfolio,
    bench_base: Option<f64>,
    last_equity: f64,
}

struct DayOutcome {
    n_orders: usize,
    n_filled: usize,
    n_rejected: usize,
    logs: Vec<String>,
}

fn clone_portfolio(p: &Portfolio) -> Portfolio {
    Portfolio {
        cash: p.cash,
        positions: p.positions.clone(),
        fee_cfg: p.fee_cfg.clone(),
        realized_pnl: p.realized_pnl,
        total_fees: p.total_fees,
        total_turnover: p.total_turnover,
        trades: Vec::new(),
    }
}

fn load_live(store: &PaperStore, pool: Pool) -> Result<EtfLive> {
    store.with_conn(|conn| {
        let mut pf = Portfolio::new(pool.cash, pool.config.fee());
        for pos in store::positions_conn(conn, &pool.pool_id)? {
            if pos.qty <= 0 {
                continue;
            }
            pf.positions.insert(
                pos.symbol.clone(),
                Position {
                    qty: pos.qty,
                    available: pos.available,
                    avg_cost: pos.avg_cost,
                    last: pos.last_price,
                },
            );
        }
        let navs = store::nav_conn(conn, &pool.pool_id)?;
        let bench_base = navs.first().map(|n| n.benchmark_close).filter(|v| *v > 0.0);
        let last_equity = navs
            .last()
            .map(|n| n.equity)
            .unwrap_or(pool.config.initial_capital);
        Ok(EtfLive {
            pool,
            pf,
            bench_base,
            last_equity,
        })
    })
}

fn process_day(
    store: &PaperStore,
    live: &mut EtfLive,
    data: &Etf3Data,
    i: usize,
    di: usize,
    anchor_pos: Option<usize>,
    data_source: &str,
) -> Result<Option<DayOutcome>> {
    let t0 = Instant::now();
    let pool_id = live.pool.pool_id.clone();
    let ds = format_date(data.dates[i]);

    // 幂等：同一交易日已执行过 → 只对齐游标，不重复下单/写账本
    let already = store.with_conn(|conn| store::run_exists_conn(conn, &pool_id, &ds))?;
    if already {
        live.pool.day_index = (di + 1) as i64;
        return Ok(None);
    }

    let mut pf = clone_portfolio(&live.pf);
    let mut logs: Vec<String> = Vec::new();
    let now = now_local();
    let fee_cfg = pf.fee_cfg.clone();

    // 份额拆分/折算：持仓股数与成本价同步调整（现金不变）
    for &(j, idx, mult) in &data.splits {
        if idx == i {
            let sym = ETF3_TARGET[j].0;
            if let Some(pos) = pf.positions.get_mut(sym) {
                pos.qty *= mult;
                pos.available *= mult;
                pos.avg_cost /= mult as f64;
            }
            logs.push(format!(
                "{ds} {} 份额拆分/折算 ×{mult}：持仓份额与成本价同步调整（现金不变）",
                sym
            ));
        }
    }

    let mut order_rows: Vec<OrderRow> = Vec::new();
    let mut trades: Vec<TradeRow> = Vec::new();
    let mut n_orders_today = 0usize;
    let mut n_filled = 0usize;
    let mut n_rejected = 0usize;
    let mut executed_signal = String::new();

    // ① 开盘：执行待执行的再平衡信号
    let pending = live.pool.pending_signal_date.clone();
    if !pending.is_empty() && pending.as_str() < ds.as_str() {
        executed_signal = pending.clone();
        let eq_prev = live.last_equity;
        let mut targets = [0i64; 3];
        let mut skipped = [false; 3];
        for j in 0..3 {
            let cur = pf.position_qty(ETF3_TARGET[j].0);
            match data.quotes[i][j].map(|q| q.open).filter(|p| *p > 0.0) {
                None => {
                    targets[j] = cur;
                    skipped[j] = true;
                }
                Some(open) => {
                    let px = fee_cfg.slip(Side::Buy, open);
                    let budget = eq_prev * ETF3_TARGET[j].2;
                    let mut qty = if px > 0.0 {
                        ((budget / px) / 100.0).floor().max(0.0) as i64 * 100
                    } else {
                        0
                    };
                    while qty > 0 {
                        let amt = round2(qty as f64 * px);
                        if amt + fee_cfg.buy_fee(amt) <= budget + 1e-9 {
                            break;
                        }
                        qty -= 100;
                    }
                    targets[j] = qty.max(0);
                }
            }
        }
        // 先卖后买
        let mut legs: Vec<(usize, &'static str, i64, f64)> = Vec::new();
        for j in 0..3 {
            if skipped[j] {
                continue;
            }
            let Some(open) = data.quotes[i][j].map(|q| q.open).filter(|p| *p > 0.0) else {
                continue;
            };
            let d = targets[j] - pf.position_qty(ETF3_TARGET[j].0);
            if d < 0 {
                legs.push((j, "sell", -d, open));
            } else if d > 0 {
                legs.push((j, "buy", d, open));
            }
        }
        legs.sort_by_key(|x| if x.1 == "sell" { 0 } else { 1 });
        let mut n_sell = 0usize;
        let mut n_buy = 0usize;
        let mut seq = 0usize;
        for (j, side, qty, open) in legs {
            seq += 1;
            let sym = ETF3_TARGET[j].0;
            let tag = if side == "sell" { "S" } else { "B" };
            let order_id = format!("{}-{}-{:03}-{}-{}", pool_id, executed_signal, seq, tag, sym);
            let reason = if side == "sell" {
                if targets[j] == 0 {
                    "年度再平衡：清仓"
                } else {
                    "年度再平衡：减仓"
                }
            } else if pf.position_qty(sym) == 0 {
                "年度再平衡：建仓"
            } else {
                "年度再平衡：加仓"
            };
            order_rows.push(OrderRow {
                order_id: order_id.clone(),
                pool_id: pool_id.clone(),
                signal_date: executed_signal.clone(),
                symbol: sym.to_string(),
                side: side.to_string(),
                qty,
                ref_price: open,
                reason: reason.to_string(),
                created_at: now.clone(),
            });
            n_orders_today += 1;
            if side == "sell" {
                n_sell += 1;
            } else {
                n_buy += 1;
            }
            let (filled, px, status, note) = if side == "sell" {
                let px = fee_cfg.slip(Side::Sell, open);
                let filled = pf.sell(data.dates[i], sym, px, qty);
                if filled == 0 {
                    (0, px, "rejected", "可卖数量不足（T+1）或委托为 0".to_string())
                } else if filled < qty {
                    (
                        filled,
                        px,
                        "filled",
                        format!("T+1 可卖不足，部分成交（少卖 {} 份）", qty - filled),
                    )
                } else {
                    (filled, px, "filled", "开盘成交".to_string())
                }
            } else {
                let px = fee_cfg.slip(Side::Buy, open);
                let filled = pf.buy(data.dates[i], sym, px, qty);
                if filled == 0 {
                    (0, px, "rejected", "现金不足（不足以买入 100 份）".to_string())
                } else if filled < qty {
                    (
                        filled,
                        px,
                        "filled",
                        format!("现金不足，部分成交（少买 {} 份）", qty - filled),
                    )
                } else {
                    (filled, px, "filled", "开盘成交".to_string())
                }
            };
            let amount = round2(px * filled as f64);
            let fee = match side {
                "sell" => fee_cfg.sell_fee(amount),
                _ => fee_cfg.buy_fee(amount),
            };
            if status == "filled" {
                n_filled += 1;
            } else {
                n_rejected += 1;
            }
            trades.push(TradeRow {
                trade_id: format!("{}T", order_id),
                order_id: order_id.clone(),
                pool_id: pool_id.clone(),
                signal_date: executed_signal.clone(),
                trade_date: ds.clone(),
                symbol: sym.to_string(),
                side: side.to_string(),
                qty: filled,
                price: px,
                amount,
                fee,
                status: status.to_string(),
                note,
                created_at: now.clone(),
            });
        }
        logs.push(format!(
            "{ds} 开盘执行 {} 号年度再平衡信号：委托 {} 笔（卖 {} / 买 {}），成交 {} / 拒绝 {}",
            executed_signal, n_orders_today, n_sell, n_buy, n_filled, n_rejected
        ));
    }

    // ② 收盘：盯市、T+1 释放、生成新信号
    for j in 0..3 {
        if let Some(q) = data.quotes[i][j] {
            if q.close > 0.0 {
                pf.mark(ETF3_TARGET[j].0, q.close);
            }
        }
    }
    let equity = pf.equity();
    let nav = equity / live.pool.config.initial_capital.max(1e-9);
    let bench_close = data.quotes[i][0]
        .map(|q| q.close)
        .filter(|v| *v > 0.0)
        .or_else(|| {
            (0..=i)
                .rev()
                .find_map(|k| data.quotes[k][0].map(|q| q.close).filter(|v| *v > 0.0))
        })
        .unwrap_or(0.0);
    if live.bench_base.is_none() && bench_close > 0.0 {
        live.bench_base = Some(bench_close);
    }
    let bench_nav = match live.bench_base {
        Some(b) if b > 0.0 && bench_close > 0.0 => bench_close / b,
        _ => 1.0,
    };
    let daily_pnl = equity - live.last_equity;
    let cash = pf.cash;
    pf.release_t1();

    let mut signal_rows: Vec<SignalRow> = Vec::new();
    let mut new_signal = String::new();
    if let Some(a) = anchor_pos {
        if di >= a && (di - a) % ETF3_REBALANCE_DAYS == 0 {
            new_signal = ds.clone();
            for j in 0..3 {
                let close = data.quotes[i][j].map(|q| q.close).unwrap_or(0.0);
                signal_rows.push(SignalRow {
                    pool_id: pool_id.clone(),
                    signal_date: ds.clone(),
                    rank_no: (j + 1) as i32,
                    symbol: ETF3_TARGET[j].0.to_string(),
                    score: ETF3_TARGET[j].2,
                    weight: ETF3_TARGET[j].2,
                    close_price: close,
                    created_at: now.clone(),
                });
            }
            logs.push(format!(
                "{ds} 年度再平衡信号：目标 510300 40% / 513100 30% / 518880 30%，下一交易日开盘执行"
            ));
        }
    }
    if !executed_signal.is_empty() || !new_signal.is_empty() {
        logs.push(format!(
            "{ds} 收盘净值 {:.4}（权益 {:.2}，现金 {:.2}），510300 基准 {:.4}（沪深300ETF 收盘价归一）",
            nav, equity, cash, bench_nav
        ));
    }

    let new_pending = if !new_signal.is_empty() {
        new_signal.clone()
    } else if !executed_signal.is_empty() {
        String::new()
    } else {
        live.pool.pending_signal_date.clone()
    };
    let new_last_signal = if new_signal.is_empty() {
        live.pool.last_signal_date.clone()
    } else {
        new_signal.clone()
    };
    let mut new_pool = live.pool.clone();
    new_pool.day_index = (di + 1) as i64;
    new_pool.last_date = ds.clone();
    new_pool.last_signal_date = new_last_signal;
    new_pool.pending_signal_date = new_pending;
    new_pool.cash = cash;
    new_pool.updated_at = now.clone();

    let nav_row = NavRow {
        pool_id: pool_id.clone(),
        trade_date: ds.clone(),
        nav,
        bench_nav,
        equity,
        cash,
        market_value: equity - cash,
        daily_pnl,
        benchmark_close: bench_close,
        created_at: now.clone(),
    };
    let mut pos_rows: Vec<PositionRow> = Vec::new();
    for (sym, pos) in &pf.positions {
        if pos.qty <= 0 {
            continue;
        }
        let last = if pos.last > 0.0 { pos.last } else { pos.avg_cost };
        pos_rows.push(PositionRow {
            pool_id: pool_id.clone(),
            symbol: sym.clone(),
            qty: pos.qty,
            available: pos.available,
            avg_cost: pos.avg_cost,
            last_price: last,
            market_value: round2(pos.qty as f64 * last),
            unrealized_pnl: round2((last - pos.avg_cost) * pos.qty as f64),
            updated_date: ds.clone(),
        });
    }
    let run_row = RunRow {
        pool_id: pool_id.clone(),
        trade_date: ds.clone(),
        executed_signal_date: executed_signal.clone(),
        new_signal_date: new_signal.clone(),
        n_orders: n_orders_today as i32,
        n_filled: n_filled as i32,
        n_rejected: n_rejected as i32,
        nav,
        equity,
        cash,
        secs: t0.elapsed().as_secs_f64(),
        data_source: data_source.to_string(),
        created_at: now.clone(),
        regime_state: "off".into(),
        regime_p_high: 0.0,
        regime_asof: String::new(),
        target_exposure: 1.0,
        regime_note: "ETF 三资产 40/30/30 · 250 交易日年度再平衡 · 免印花税/过户费 · 滑点 5bp".into(),
    };

    store.with_conn(|conn| {
        in_tx(conn, |c| {
            if store::run_exists_conn(c, &pool_id, &ds)? {
                return Err(anyhow!("{} 已执行过（幂等）", ds));
            }
            for t in &trades {
                store::insert_trade_conn(c, t)?;
            }
            store::insert_nav_conn(c, &nav_row)?;
            for s in &signal_rows {
                store::insert_signal_conn(c, s)?;
            }
            for o in &order_rows {
                store::insert_order_conn(c, o)?;
            }
            store::replace_positions_conn(c, &pool_id, &pos_rows)?;
            store::insert_run_conn(c, &run_row)?;
            store::update_pool_conn(c, &new_pool)?;
            Ok(())
        })
    })?;

    // 提交后同步内存状态
    live.pf = pf;
    live.last_equity = equity;
    live.pool = new_pool;

    Ok(Some(DayOutcome {
        n_orders: n_orders_today,
        n_filled,
        n_rejected,
        logs,
    }))
}

fn execute_pools(
    store: &PaperStore,
    selected: &[Pool],
    data: &Etf3Data,
    data_source: &str,
    load_secs: f64,
    report: &mut BatchReport,
) -> Result<()> {
    let t_run = Instant::now();
    report.data_source = data_source.to_string();
    report.load_secs = load_secs;
    report.latest_data_date = data
        .dates
        .last()
        .map(|d| format_date(*d))
        .unwrap_or_default();
    report.logs.push(format!(
        "载入 ETF 三资产日线（510300/513100/518880）{} 个交易日（{} ~ {}），用时 {:.2}s；数据源：{}",
        data.len(),
        data.dates.first().map(|d| format_date(*d)).unwrap_or_default(),
        report.latest_data_date,
        load_secs,
        data_source
    ));

    for pool in selected {
        let mut rep = PoolRunReport {
            pool_id: pool.pool_id.clone(),
            name: pool.config.name.clone(),
            strategy: pool.config.strategy.clone(),
            status: pool.status.clone(),
            ..Default::default()
        };
        if pool.status == STATUS_ARCHIVED {
            rep.message = "已归档，不参与执行".into();
            rep.latest_date = pool.last_date.clone();
            report.reports.push(rep);
            continue;
        }
        if pool.status == STATUS_STOPPED {
            rep.message = "已停止，未执行（启动后再执行）".into();
            rep.latest_date = pool.last_date.clone();
            report.reports.push(rep);
            continue;
        }
        let start = parse_date(&pool.config.start_date).unwrap_or(data.dates[0]);
        let days = data.day_indices(start);
        if days.is_empty() {
            rep.message = format!(
                "起始日期 {} 之后没有 ETF 行情，未执行",
                pool.config.start_date
            );
            rep.latest_date = pool.last_date.clone();
            report.reports.push(rep);
            continue;
        }
        let anchor = data.anchor_pos(&days);
        let mut live = match load_live(store, pool.clone()) {
            Ok(l) => l,
            Err(e) => {
                rep.message = format!("载入池状态失败：{:#}", e);
                report.reports.push(rep);
                continue;
            }
        };
        let di = live.pool.day_index.max(0) as usize;
        if di > days.len() {
            rep.message = format!(
                "数据交易日数（{}）少于已处理游标（{}），未执行",
                days.len(),
                di
            );
            rep.latest_date = live.pool.last_date.clone();
            rep.nav = live.pool.cash / pool.config.initial_capital.max(1e-9);
            rep.equity = live.pool.cash;
            rep.cash = live.pool.cash;
            report.reports.push(rep);
            continue;
        }
        if di == days.len() {
            let sum = store.summary(&pool.pool_id)?.unwrap_or_default();
            rep.message = "已是最新，无需执行".into();
            rep.up_to_date = true;
            rep.nav = sum.nav;
            rep.equity = sum.total_equity;
            rep.cash = sum.pool.cash;
            rep.total_return = sum.total_return;
            rep.today_pnl = sum.today_pnl;
            rep.latest_date = sum.latest_nav_date;
            rep.status = sum.pool.status.clone();
            report.reports.push(rep);
            continue;
        }
        let first = days[di];
        let mut err: Option<String> = None;
        let mut k = di;
        while k < days.len() {
            match process_day(store, &mut live, data, days[k], k, anchor, data_source) {
                Ok(Some(out)) => {
                    rep.n_orders += out.n_orders;
                    rep.n_filled += out.n_filled;
                    rep.n_rejected += out.n_rejected;
                    rep.logs.extend(out.logs.iter().cloned());
                    report.logs.extend(
                        out.logs
                            .iter()
                            .map(|l| format!("[{}] {}", pool.config.name, l)),
                    );
                    rep.days_processed += 1;
                }
                Ok(None) => {}
                Err(e) => {
                    err = Some(format!("{:#}", e));
                    break;
                }
            }
            k += 1;
        }
        let sum = store.summary(&pool.pool_id)?.unwrap_or_default();
        rep.nav = sum.nav;
        rep.equity = sum.total_equity;
        rep.cash = sum.pool.cash;
        rep.total_return = sum.total_return;
        rep.today_pnl = sum.today_pnl;
        rep.latest_date = sum.latest_nav_date.clone();
        rep.from_date = format_date(data.dates[first]);
        rep.to_date = live.pool.last_date.clone();
        rep.up_to_date = err.is_none();
        rep.status = sum.pool.status.clone();
        if let Some(e) = err {
            rep.message = format!("执行中断：{}", e);
        } else if rep.days_processed == 0 {
            rep.message = "已是最新，无需执行".into();
        } else {
            let (next_date, next_days, _) = data.next_rebalance(start);
            let next_txt = if next_date.is_empty() {
                "下一次再平衡信号日：超出当前日历".to_string()
            } else if next_days == 0 {
                format!("下一次再平衡信号日 {}（下一交易日开盘执行）", next_date)
            } else {
                format!(
                    "下一次再平衡信号日约 {}（约 {} 个交易日后）",
                    next_date, next_days
                )
            };
            let mut msg = format!(
                "处理 {} 个交易日（{} ~ {}），委托 {} 笔：成交 {} / 拒绝 {}；{}",
                rep.days_processed,
                rep.from_date,
                rep.to_date,
                rep.n_orders,
                rep.n_filled,
                rep.n_rejected,
                next_txt
            );
            if !sum.pool.pending_signal_date.is_empty() {
                msg.push_str(&format!(
                    "；已生成 {} 再平衡信号，等待下一交易日开盘执行",
                    sum.pool.pending_signal_date
                ));
            }
            rep.message = msg;
        }
        report.reports.push(rep);
    }
    report.run_secs = t_run.elapsed().as_secs_f64();
    report.logs.push(format!(
        "执行完成：{} 个 ETF 三资产资金池，用时 {:.2}s（其中数据载入 {:.2}s）",
        report.reports.len(),
        report.run_secs,
        load_secs
    ));
    if report.reports.iter().all(|r| r.days_processed == 0) && !report.reports.is_empty() {
        report.skipped_reason = Some("所有资金池均已是最新".into());
    }
    Ok(())
}

/// 执行已选 ETF 三资产池（使用传入的 ETF 数据；供测试注入合成数据）。
pub fn run_with_data(
    store: &PaperStore,
    req: &RunRequest,
    data: &Etf3Data,
    data_source: &str,
    load_secs: f64,
) -> Result<BatchReport> {
    let mut report = BatchReport::default();
    let selected = crate::engine::select_pools(store, req, &mut report)?;
    if selected.is_empty() {
        return Ok(report);
    }
    execute_pools(store, &selected, data, data_source, load_secs, &mut report)?;
    Ok(report)
}

/// 加载 ETF 分片库并执行已选 ETF 三资产池（`qpaper::run_pools` 的 etf3 分支入口）。
pub fn run_pools(store: &PaperStore, req: &RunRequest) -> Result<BatchReport> {
    let t_load = Instant::now();
    let data = Etf3Data::load()?;
    let load_secs = t_load.elapsed().as_secs_f64();
    run_with_data(
        store,
        req,
        &data,
        "本地 ETF 分片库（etf_daily.duckdb，不回退 Parquet）",
        load_secs,
    )
}

/// 处理单个 ETF 池（`qpaper::run_one` 的 etf3 分支入口）。
pub fn run_one(store: &PaperStore, pool_id: &str) -> Result<BatchReport> {
    let Some(pool) = store.get_pool(pool_id)? else {
        return Err(anyhow!("资金池不存在: {pool_id}"));
    };
    if pool.status == STATUS_ARCHIVED {
        return Err(anyhow!("该池已归档，不能执行"));
    }
    if pool.status == STATUS_STOPPED {
        return Err(anyhow!("该池已停止，请先点击「启动」再执行"));
    }
    run_pools(
        store,
        &RunRequest {
            pool_ids: Some(vec![pool_id.to_string()]),
            end: None,
        },
    )
}
