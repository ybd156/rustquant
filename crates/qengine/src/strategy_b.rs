//! 扩展策略（研究复现，口径见 `docs/all-data-strategies.md` §5.3 / §5.5）：
//!
//! * [`BAll5Selector`]：B_all5 多因子 —— ep / cfp / bp / lowvol_250 / turn20_low / chip_dev / size
//!   七个因子做横截面百分位秩（`z = (pct - 0.5) / 0.2887`），等权合成，缺失因子按可得权重归一；
//!   财务用 PIT 口径（`notice_date` 次一交易日才可用），TTM 由季度累计值递推；筛选与成交沿用
//!   [`crate::backtest`] 的 T+1 开盘成交 / 涨跌停 / 停牌约束。
//! * [`run_cb`]：可转债低价轮动 —— 收盘价升序取 top N，每 20 个交易日调仓、次日开盘成交
//!   （已按准出门槛否决，仅作研究复现保留）。
//!
//! 扩展数据来自 `qdata::ext`（原始 Parquet 按年读取，不进核心 DuckDB 缓存）。

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{anyhow, Result};
use qcore::{civil_from_days, classify_board, year_of, Date, Metrics};
use qdata::Store;

use crate::backtest::Selector;
use crate::market::{MarketData, Series};
use crate::strategy::SelectParams;

/// 默认七因子组合（顺序即 B_all5 口径）。
pub const DEFAULT_FACTORS: &str = "ep,cfp,bp,lowvol_250,turn20_low,chip_dev,size";

/// 基准指数（沪深 300）。
pub const DEFAULT_INDEX_CODE: &str = "000300.SH";

/// 百分位秩 → 近似正态分位（与参考实现一致：`(pct - 0.5) / 0.2887`）。
const Z_DENOM: f64 = 0.2887;

/// 多因子。因子方向已统一为「越大越好」（低波、低换手取负号，规模取 `-ln(总市值)`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Factor {
    /// TTM 每股收益 / 收盘价
    Ep,
    /// 每股净资产 / 收盘价
    Bp,
    /// 归母净利润(TTM 口径的最近一期累计值) / 总市值
    Cfp,
    /// 250 日收益标准差取负（后复权价）
    LowVol250,
    /// 20 日平均自由流通换手率取负
    Turn20Low,
    /// 收盘价 / 筹码平均成本 - 1
    ChipDev,
    /// -ln(总市值)
    Size,
}

impl Factor {
    pub fn parse(s: &str) -> Option<Factor> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ep" => Some(Factor::Ep),
            "bp" => Some(Factor::Bp),
            "cfp" => Some(Factor::Cfp),
            "lowvol_250" | "lowvol" => Some(Factor::LowVol250),
            "turn20_low" | "turn20" => Some(Factor::Turn20Low),
            "chip_dev" => Some(Factor::ChipDev),
            "size" => Some(Factor::Size),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Factor::Ep => "ep",
            Factor::Bp => "bp",
            Factor::Cfp => "cfp",
            Factor::LowVol250 => "lowvol_250",
            Factor::Turn20Low => "turn20_low",
            Factor::ChipDev => "chip_dev",
            Factor::Size => "size",
        }
    }

    pub fn all() -> Vec<Factor> {
        vec![
            Factor::Ep,
            Factor::Cfp,
            Factor::Bp,
            Factor::LowVol250,
            Factor::Turn20Low,
            Factor::ChipDev,
            Factor::Size,
        ]
    }
}

/// 解析逗号分隔的因子列表（去重、保持顺序）；空串或未知因子返回错误。
pub fn parse_factors(s: &str) -> Result<Vec<Factor>> {
    let mut out: Vec<Factor> = Vec::new();
    for part in s.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let f = Factor::parse(p).ok_or_else(|| {
            anyhow!("未知因子 {p}（可选：ep,bp,cfp,lowvol_250,turn20_low,chip_dev,size）")
        })?;
        if !out.contains(&f) {
            out.push(f);
        }
    }
    if out.is_empty() {
        return Err(anyhow!("因子列表为空"));
    }
    Ok(out)
}

/// 财务快照（PIT：可用日 = `notice_date` 的次一交易日）。
#[derive(Clone, Copy, Debug)]
pub struct FinSnap {
    /// TTM 每股收益（由季度累计 basic_eps 递推：`eps + 上年Q4 - 上年同期`，Q4 直接用全年）
    pub ttm_eps: f64,
    /// 每股净资产
    pub bps: f64,
    /// 归母净利润（最近一期累计值，未做 TTM 处理，与参考实现一致）
    pub parent_netprofit: f64,
}

/// 扩展数据（只保留调仓日截面与财务 PIT 序列）。
pub struct ExtData {
    /// 调仓日 → `(symbol_id, 总市值, 20 日平均自由流通换手率)`
    pub cap: HashMap<Date, Vec<(u32, f64, f64)>>,
    /// 调仓日 → `(symbol_id, 筹码平均成本 weight_avg)`
    pub chip: HashMap<Date, Vec<(u32, f64)>>,
    /// symbol_id → 按可用日升序的 PIT 财务快照
    pub fin: Vec<Vec<(Date, FinSnap)>>,
    /// 调仓日 → 按 symbol_id 对齐的日历 20 日均成交额（缺 bar 即 NaN）
    pub amount20: HashMap<Date, Vec<f64>>,
    /// 调仓日 → 按 symbol_id 对齐的日历 250 日收益标准差取负（后复权、前向填充）
    pub lowvol250: HashMap<Date, Vec<f64>>,
}

impl ExtData {
    /// 某日可用的最新一期财务快照。
    pub fn fin_at(&self, id: u32, date: Date) -> Option<&FinSnap> {
        let v = self.fin.get(id as usize)?;
        let p = v.partition_point(|x| x.0 <= date);
        if p == 0 {
            None
        } else {
            Some(&v[p - 1].1)
        }
    }
}

#[derive(Default)]
struct CapRoll {
    last: Option<Date>,
    vals: VecDeque<f64>,
    sum: f64,
}

fn prev_date(all: &[Date], d: Date) -> Option<Date> {
    let p = all.partition_point(|x| *x < d);
    if p == 0 {
        None
    } else {
        Some(all[p - 1])
    }
}

/// 日历口径滚动因子（独立函数便于单测）：
/// * `amount20`：个股自身近 20 个交易日成交额均值（窗口内缺 bar 即 NaN）；
/// * `lowvol250`：-个股自身近 250 个交易日收益率样本标准差（后复权价、停牌日收益 0 仍参与窗口）。
fn calendar_rolling_factors(
    all_dates: &[Date],
    needed: &HashSet<Date>,
    ns: usize,
    series: &[Option<Series>],
    adj: &HashMap<u32, Vec<(Date, f64)>>,
) -> (HashMap<Date, Vec<f64>>, HashMap<Date, Vec<f64>>) {
    let mut amount20: HashMap<Date, Vec<f64>> =
        needed.iter().map(|d| (*d, vec![f64::NAN; ns])).collect();
    let mut lowvol250: HashMap<Date, Vec<f64>> =
        needed.iter().map(|d| (*d, vec![f64::NAN; ns])).collect();
    let mut needed_at: Vec<Option<Date>> = vec![None; all_dates.len()];
    for (i, d) in all_dates.iter().enumerate() {
        if needed.contains(d) {
            needed_at[i] = Some(*d);
        }
    }
    let nd = all_dates.len();
    for id in 0..ns {
        let Some(Some(s)) = series.get(id) else {
            continue;
        };
        if s.dates.is_empty() {
            continue;
        }
        let adj_v = adj.get(&(id as u32));
        let mut aj = 0usize;
        let mut si = 0usize;
        let mut last_close = f64::NAN;
        let mut prev_close = f64::NAN;
        let mut ret_ring: VecDeque<f64> = VecDeque::with_capacity(251);
        let mut ret_sum = 0.0f64;
        let mut ret_sq = 0.0f64;
        let mut ret_fin = 0usize;
        let mut amt_ring: VecDeque<f64> = VecDeque::with_capacity(21);
        let mut amt_sum = 0.0f64;
        let mut amt_fin = 0usize;
        for t in 0..nd {
            let d = all_dates[t];
            let factor = match adj_v {
                Some(v) if !v.is_empty() => {
                    while aj < v.len() && v[aj].0 <= d {
                        aj += 1;
                    }
                    if aj > 0 {
                        v[aj - 1].1
                    } else {
                        1.0
                    }
                }
                _ => 1.0,
            };
            let mut bar_close = f64::NAN;
            let mut bar_amt = f64::NAN;
            if si < s.dates.len() && s.dates[si] == d {
                bar_close = s.close[si];
                bar_amt = s.amount[si];
                si += 1;
            }
            let close_h = if bar_close.is_finite() && bar_close > 0.0 {
                bar_close * factor
            } else {
                f64::NAN
            };
            if close_h.is_finite() {
                last_close = close_h;
            }
            let cur_close = last_close;
            let ret = if t > 0
                && prev_close.is_finite()
                && prev_close > 0.0
                && cur_close.is_finite()
                && cur_close > 0.0
            {
                cur_close / prev_close - 1.0
            } else {
                f64::NAN
            };
            prev_close = cur_close;

            ret_ring.push_back(ret);
            if ret.is_finite() {
                ret_sum += ret;
                ret_sq += ret * ret;
                ret_fin += 1;
            }
            if ret_ring.len() > 250 {
                if let Some(v) = ret_ring.pop_front() {
                    if v.is_finite() {
                        ret_sum -= v;
                        ret_sq -= v * v;
                        ret_fin -= 1;
                    }
                }
            }
            amt_ring.push_back(bar_amt);
            if bar_amt.is_finite() {
                amt_sum += bar_amt;
                amt_fin += 1;
            }
            if amt_ring.len() > 20 {
                if let Some(v) = amt_ring.pop_front() {
                    if v.is_finite() {
                        amt_sum -= v;
                        amt_fin -= 1;
                    }
                }
            }
            if let Some(ndate) = needed_at[t] {
                if amt_ring.len() == 20 && amt_fin == 20 {
                    amount20.get_mut(&ndate).unwrap()[id] = amt_sum / 20.0;
                }
                if ret_ring.len() == 250 && ret_fin == 250 {
                    let n = 250.0f64;
                    let var = (ret_sq - ret_sum * ret_sum / n) / (n - 1.0);
                    if var.is_finite() {
                        lowvol250.get_mut(&ndate).unwrap()[id] = -var.max(0.0).sqrt();
                    }
                }
            }
        }
    }
    (amount20, lowvol250)
}

/// 构造 PIT 财务快照序列（独立函数便于单测）。
/// 输入原始记录 `(symbol_id, report_date, notice_date, basic_eps, bps, parent_netprofit)`；
/// 同一 `(id, report_date)` 保留 notice 最晚的一条；TTM 按季度累计递推；notice 次一交易日可用；
/// 三字段逐字段 ffill（某字段缺失不再整条丢弃，NaN 不覆盖已有值）。
fn build_fin_pit(
    all_dates: &[Date],
    ns: usize,
    recs_in: Vec<(u32, Date, Date, f64, f64, f64)>,
) -> Vec<Vec<(Date, FinSnap)>> {
    let mut fin: Vec<Vec<(Date, FinSnap)>> = vec![Vec::new(); ns];
    let mut recs = recs_in;
    recs.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)).then(a.1.cmp(&b.1)));
    // 同一 (symbol_id, report_date) 保留 notice 最晚的一条（参考实现 drop_duplicates(keep="last")）
    let mut dedup: Vec<(u32, Date, Date, f64, f64, f64)> = Vec::new();
    let mut pos: HashMap<(u32, Date), usize> = HashMap::new();
    for r in recs {
        match pos.get(&(r.0, r.1)) {
            Some(&k) => dedup[k] = r,
            None => {
                pos.insert((r.0, r.1), dedup.len());
                dedup.push(r);
            }
        }
    }
    let mut qmap: HashMap<(u32, i32, u32), f64> = HashMap::new();
    for &(id, rd, _, eps, _, _) in &dedup {
        let (y, m, _) = civil_from_days(rd);
        qmap.insert((id, y, (m - 1) / 3 + 1), eps);
    }
    // 事件：按 (id, avail) 分组后，以组内最后一条记录（按 si, ndate, rd 排序）的各字段值
    // 覆盖当日事件；随后逐字段 ffill（NaN 事件不抹掉此前值，与 pandas ffill 一致）。
    let mut events: Vec<(u32, Date, f64, f64, f64)> = Vec::new();
    for &(id, rd, nd, eps, bps, np) in &dedup {
        let (y, m, _) = civil_from_days(rd);
        let q = (m - 1) / 3 + 1;
        let ttm = if q == 4 {
            eps
        } else {
            let q4 = qmap.get(&(id, y - 1, 4)).copied();
            let same = qmap.get(&(id, y - 1, q)).copied();
            match (q4, same) {
                (Some(q4), Some(s)) => eps + q4 - s,
                (Some(q4), None) => eps + q4,
                _ => f64::NAN,
            }
        };
        let ttm = if ttm.is_finite() { ttm } else { f64::NAN };
        let k = all_dates.partition_point(|x| *x <= nd);
        if k >= all_dates.len() {
            continue;
        }
        let avail = all_dates[k];
        events.push((id, avail, ttm, bps, np));
    }
    let mut ei = 0usize;
    while ei < events.len() {
        let id = events[ei].0;
        let mut cur = FinSnap {
            ttm_eps: f64::NAN,
            bps: f64::NAN,
            parent_netprofit: f64::NAN,
        };
        while ei < events.len() && events[ei].0 == id {
            let avail = events[ei].1;
            let mut last = events[ei];
            ei += 1;
            while ei < events.len() && events[ei].0 == id && events[ei].1 == avail {
                last = events[ei];
                ei += 1;
            }
            if last.2.is_finite() {
                cur.ttm_eps = last.2;
            }
            if last.3.is_finite() {
                cur.bps = last.3;
            }
            if last.4.is_finite() {
                cur.parent_netprofit = last.4;
            }
            fin[id as usize].push((avail, cur));
        }
    }
    fin
}

/// 加载 B_all5 所需扩展数据：
/// * `cap`：按年读 `reference/share_capital_daily`，滚动 20 个连续交易日（断档清零）求平均换手率；
/// * `chip`：按年读 `reference/chip_distribution_daily`，只取调仓日；
/// * `fin`：读 `ext_data/fin/fin_quarterly.parquet`，按 `notice_date` 次一交易日生效，TTM 递推。
///
/// `rebalance_days` 与回测的 `rebalance_days` 一致（调仓日 = 区间内第 0、k、2k… 个交易日）。
pub fn load_ext(
    md: &MarketData,
    store: &Store,
    start: Date,
    end: Date,
    rebalance_days: usize,
) -> Result<ExtData> {
    let all_dates: Vec<Date> = md.day_symbols.keys().copied().collect();
    let reb = rebalance_days.max(1);
    let mut needed: HashSet<Date> = HashSet::new();
    {
        let mut k = 0usize;
        for &d in all_dates.iter() {
            if d < start || d > end {
                continue;
            }
            if k % reb == 0 {
                needed.insert(d);
            }
            k += 1;
        }
    }
    load_ext_dates(md, store, start, end, &needed)
}

/// 同 [`load_ext`]，但由调用方显式给出需要截面数据的信号日集合 `needed`
/// （walk-forward 多折/多臂的调仓日相位各不相同，统一在一次加载里覆盖）。
pub fn load_ext_dates(
    md: &MarketData,
    store: &Store,
    start: Date,
    end: Date,
    needed: &HashSet<Date>,
) -> Result<ExtData> {
    let all_dates: Vec<Date> = md.day_symbols.keys().copied().collect();

    // ---------- 日历口径滚动因子（对齐 Python 参考：全市场宽表 rolling） ----------
    // amount20 = rolling_mean(amount, 20, min_periods=20)（缺 bar 即 NaN，需连续 20 个交易日都有 bar）；
    // lowvol250 = -rolling_std(ret1, 250, 250)，ret1 用后复权价 close_h 沿交易日历前向填充
    // （停牌日 ret1=0 仍参与窗口；首 bar 之前的 ret1 为 NaN）。
    let ns = md.symbols.len();
    let (amount20, lowvol250) =
        calendar_rolling_factors(&all_dates, &needed, ns, &md.series, &md.adj);

    // ---------- 市值 / 换手 ----------
    let mut cap: HashMap<Date, Vec<(u32, f64, f64)>> = HashMap::new();
    let mut roll: HashMap<u32, CapRoll> = HashMap::new();
    let y0 = year_of(start) - 1;
    let y1 = year_of(end);
    for y in qdata::ext::cap_years(store) {
        if y < y0 || y > y1 {
            continue;
        }
        let mut rows = qdata::ext::read_cap_year(store, y)?;
        rows.sort_unstable_by(|a, b| a.date.cmp(&b.date).then_with(|| a.symbol.cmp(&b.symbol)));
        let mut i = 0usize;
        while i < rows.len() {
            let d = rows[i].date;
            let mut j = i + 1;
            while j < rows.len() && rows[j].date == d {
                j += 1;
            }
            let want = needed.contains(&d);
            let prev_td = prev_date(&all_dates, d);
            let mut out: Vec<(u32, f64, f64)> = Vec::new();
            for r in &rows[i..j] {
                let Some(id) = md.id_of(&r.symbol) else {
                    continue;
                };
                let st = roll.entry(id).or_default();
                if st.last != prev_td {
                    st.vals.clear();
                    st.sum = 0.0;
                }
                if r.turnover_rate_f.is_finite() {
                    st.vals.push_back(r.turnover_rate_f);
                    st.sum += r.turnover_rate_f;
                    while st.vals.len() > 20 {
                        if let Some(v) = st.vals.pop_front() {
                            st.sum -= v;
                        }
                    }
                } else {
                    st.vals.clear();
                    st.sum = 0.0;
                }
                st.last = Some(d);
                if want {
                    let turn20 = if st.vals.len() == 20 {
                        st.sum / 20.0
                    } else {
                        f64::NAN
                    };
                    out.push((id, r.total_mv, turn20));
                }
            }
            if want {
                cap.insert(d, out);
            }
            i = j;
        }
    }

    // ---------- 筹码 ----------
    let mut chip: HashMap<Date, Vec<(u32, f64)>> = HashMap::new();
    for y in qdata::ext::chip_years(store) {
        if y < year_of(start) || y > year_of(end) {
            continue;
        }
        let rows = qdata::ext::read_chip_year(store, y)?;
        for r in rows {
            if !needed.contains(&r.date) {
                continue;
            }
            let Some(id) = md.id_of(&r.symbol) else {
                continue;
            };
            if r.weight_avg.is_finite() && r.weight_avg > 0.0 {
                chip.entry(r.date).or_default().push((id, r.weight_avg));
            }
        }
    }

    // ---------- 财务（PIT + TTM） ----------
    let mut code_to_id: HashMap<String, u32> = HashMap::new();
    for (i, sym) in md.symbols.iter().enumerate() {
        if let Some((code, _)) = sym.split_once('.') {
            // 与参考实现 code_map[code] = i 一致：同 6 位代码后者覆盖前者
            code_to_id.insert(code.to_string(), i as u32);
        }
    }
    let mut fin_recs: Vec<(u32, Date, Date, f64, f64, f64)> = Vec::new();
    for q in qdata::ext::read_fin_quarterly(store)? {
        let Some(nd) = q.notice_date else {
            continue;
        };
        let Some(&id) = code_to_id.get(q.code.trim()) else {
            continue;
        };
        fin_recs.push((id, q.report_date, nd, q.basic_eps, q.bps, q.parent_netprofit));
    }
    let fin = build_fin_pit(&all_dates, md.symbols.len(), fin_recs);

    Ok(ExtData {
        cap,
        chip,
        fin,
        amount20,
        lowvol250,
    })
}


/// B_all5 多因子选股器（配合 [`crate::backtest::run_with_selector`] 使用）。
pub struct BAll5Selector {
    pub ext: ExtData,
    pub factors: Vec<Factor>,
}

impl BAll5Selector {
    pub fn new(ext: ExtData, factors: Vec<Factor>) -> Self {
        Self { ext, factors }
    }

    /// 信号日 `date` 收盘后的多因子打分名单（按合成分数降序，截断 top_k）。
    /// 返回 `(股票 id, 合成分数)`；权重由 [`Selector::select_in`] 换算为等权 `1/n`。
    pub fn select_scored_in(
        &mut self,
        md: &MarketData,
        date: Date,
        p: &SelectParams,
        universe: Option<&HashSet<u32>>,
    ) -> Vec<(u32, f64)> {
        let nf = self.factors.len();
        if nf == 0 {
            return Vec::new();
        }
        let ns = md.symbols.len();
        let cap_map: HashMap<u32, (f64, f64)> = self
            .ext
            .cap
            .get(&date)
            .map(|v| v.iter().map(|&(id, mv, t20)| (id, (mv, t20))).collect())
            .unwrap_or_default();
        let chip_map: HashMap<u32, f64> = self
            .ext
            .chip
            .get(&date)
            .map(|v| v.iter().map(|&(id, w)| (id, w)).collect())
            .unwrap_or_default();
        let amt20_vec = self.ext.amount20.get(&date);
        let lv_vec = self.ext.lowvol250.get(&date);

        // 1) 原始因子值：秩的横截面 = 全市场所有标的（与参考宽表一致；停牌股 lowvol 仍有效）
        let mut raws: Vec<(u32, Vec<f64>, bool)> = Vec::with_capacity(ns);
        for id in 0..ns {
            let idu = id as u32;
            let mut close = f64::NAN;
            let mut tradable = false;
            if let Some(s) = md.series.get(id).and_then(|x| x.as_ref()) {
                if let Some(i) = s.idx_at(date) {
                    if s.close[i].is_finite() && s.close[i] > 0.0 {
                        close = s.close[i];
                    }
                    tradable = s.open[i].is_finite();
                }
            }
            let (mv, t20) = cap_map.get(&idu).copied().unwrap_or((f64::NAN, f64::NAN));
            let w = chip_map.get(&idu).copied().unwrap_or(f64::NAN);
            let lv = lv_vec.and_then(|v| v.get(id).copied()).unwrap_or(f64::NAN);
            let snap = self.ext.fin_at(idu, date);
            let mut vals = Vec::with_capacity(nf);
            for f in &self.factors {
                let v = match f {
                    Factor::Ep => match snap {
                        Some(x) if close.is_finite() => x.ttm_eps / close,
                        _ => f64::NAN,
                    },
                    Factor::Bp => match snap {
                        Some(x) if close.is_finite() => x.bps / close,
                        _ => f64::NAN,
                    },
                    Factor::Cfp => match snap {
                        Some(x) if mv > 0.0 && mv.is_finite() => x.parent_netprofit / mv,
                        _ => f64::NAN,
                    },
                    Factor::LowVol250 => lv,
                    Factor::Turn20Low => {
                        if t20.is_finite() {
                            -t20
                        } else {
                            f64::NAN
                        }
                    }
                    Factor::ChipDev => {
                        if w.is_finite() && w > 0.0 && close.is_finite() {
                            close / w - 1.0
                        } else {
                            f64::NAN
                        }
                    }
                    Factor::Size => {
                        if mv > 0.0 && mv.is_finite() {
                            -mv.ln()
                        } else {
                            f64::NAN
                        }
                    }
                };
                vals.push(if v.is_finite() { v } else { f64::NAN });
            }
            raws.push((idu, vals, tradable));
        }

        // 2) 逐因子横截面百分位秩 → z（并列取平均秩）
        let mut zmat: Vec<Vec<f64>> = vec![vec![f64::NAN; nf]; raws.len()];
        for f in 0..nf {
            let mut pairs: Vec<(f64, usize)> = Vec::new();
            for (r, (_, vals, _)) in raws.iter().enumerate() {
                if vals[f].is_finite() {
                    pairs.push((vals[f], r));
                }
            }
            let n = pairs.len();
            if n == 0 {
                continue;
            }
            pairs.sort_unstable_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));
            let mut k = 0usize;
            while k < n {
                let mut e = k + 1;
                while e < n && pairs[e].0 == pairs[k].0 {
                    e += 1;
                }
                // 1 基平均秩：k+1..=e 的平均 = (k+1+e)/2
                let rank = (k + 1 + e) as f64 / 2.0;
                let z = (rank / n as f64 - 0.5) / Z_DENOM;
                for t in k..e {
                    zmat[pairs[t].1][f] = z;
                }
                k = e;
            }
        }

        // 3) 等权合成 + 可交易筛选
        let mut cands: Vec<(u32, f64)> = Vec::new();
        for (r, (id, _, tradable)) in raws.iter().enumerate() {
            let id = *id;
            if !*tradable {
                continue;
            }
            if let Some(u) = universe {
                if !u.contains(&id) {
                    continue;
                }
            }
            let sym = &md.symbols[id as usize];
            if !p.board.allowed(classify_board(sym)) {
                continue;
            }
            if p.exclude_st && md.is_st(id, date) {
                continue;
            }
            match md.list_dates.get(&id) {
                Some(ld) if date - *ld >= p.min_list_days => {}
                _ => continue,
            }
            let amt20 = amt20_vec
                .and_then(|v| v.get(id as usize).copied())
                .unwrap_or(f64::NAN);
            if !(amt20.is_finite() && amt20 >= p.min_amount) {
                continue;
            }
            let mut acc = 0.0f64;
            let mut cnt = 0usize;
            for f in 0..nf {
                if zmat[r][f].is_finite() {
                    acc += zmat[r][f];
                    cnt += 1;
                }
            }
            if cnt == 0 {
                continue;
            }
            let sig = acc / cnt as f64;
            if !sig.is_finite() {
                continue;
            }
            cands.push((id, sig));
        }
        cands.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| md.symbols[a.0 as usize].cmp(&md.symbols[b.0 as usize]))
        });
        cands.truncate(p.top_k);
        cands
    }
}

impl Selector for BAll5Selector {
    fn select_in(
        &mut self,
        md: &MarketData,
        date: Date,
        p: &SelectParams,
        universe: Option<&HashSet<u32>>,
    ) -> Vec<(u32, f64)> {
        let cands = self.select_scored_in(md, date, p, universe);
        if cands.is_empty() {
            return Vec::new();
        }
        let w = 1.0 / cands.len() as f64;
        cands.into_iter().map(|(id, _)| (id, w)).collect()
    }
}

// ==================== 可转债低价轮动 ====================

/// 可转债低价轮动参数。
#[derive(Clone, Debug)]
pub struct CbConfig {
    pub start: Date,
    pub end: Date,
    pub top_n: usize,
    pub rebalance: usize,
    pub min_price: f64,
    pub max_price: f64,
    /// 单边费率（参考口径万 2）
    pub fee: f64,
    /// 单边滑点（比例）
    pub slip: f64,
}

impl Default for CbConfig {
    fn default() -> Self {
        Self {
            start: 0,
            end: 99999999,
            top_n: 20,
            rebalance: 20,
            min_price: 0.0,
            max_price: 130.0,
            fee: 0.0002,
            slip: 0.0005,
        }
    }
}

/// 可转债低价轮动回测结果。
pub struct CbResult {
    pub dates: Vec<Date>,
    /// 策略净值（首日 = 1）
    pub equity: Vec<f64>,
    /// 基准净值（000300.SH，首日 = 1，前向填充）
    pub bench: Vec<f64>,
    pub metrics: Metrics,
    pub trades: usize,
    pub fee_paid: f64,
    pub final_positions: Vec<(String, f64, f64)>,
    /// (年份, 策略年度收益, 基准年度收益)
    pub yearly: Vec<(i32, f64, f64)>,
}

/// 可转债低价轮动回测（复现参考实现 `scripts/research/study_cb.py::bt`）：
/// * 区间内第 1、1+k、1+2k… 个交易日开盘调仓（首日不调仓）；
/// * 调仓日开盘先**全部卖出**持仓（开盘价缺失/为 0 时用最近有效价兜底），
///   再按**前一日收盘价**升序取前 `top_n` 只（价格在 [min,max] 内、前一日成交量 > 0），
///   等权买入当日开盘价有效的标的（价格含双边滑点与费用，现金全额分配）；
/// * 每日收盘按最近有效价（`last_px`，前向填充）估值，停牌/退市不会把市值归零。
pub fn run_cb(store: &Store, cfg: &CbConfig) -> Result<CbResult> {
    let bars = qdata::ext::read_cb_daily(store)?;
    let idx: Vec<(Date, f64)> = store
        .read_index_daily(DEFAULT_INDEX_CODE)?
        .into_iter()
        .filter(|b| b.date <= cfg.end)
        .map(|b| (b.date, b.close))
        .collect();
    run_cb_bars(&bars, &idx, cfg)
}

/// 同 [`run_cb`]，但直接使用已载入的可转债日线与指数序列（供自学习闭环多折复用，避免反复读库）。
pub fn run_cb_bars(
    bars: &[qdata::ext::CbBar],
    index_series: &[(Date, f64)],
    cfg: &CbConfig,
) -> Result<CbResult> {
    if bars.is_empty() {
        return Err(anyhow!("cb_daily_panel 为空"));
    }
    let mut dates: Vec<Date> = bars.iter().map(|b| b.date).collect();
    dates.sort_unstable();
    dates.dedup();
    let mut codes: Vec<String> = bars.iter().map(|b| b.code.clone()).collect();
    codes.sort_unstable();
    codes.dedup();
    let ns = codes.len();
    let nd = dates.len();
    let code_idx: HashMap<&str, usize> = codes
        .iter()
        .enumerate()
        .map(|(i, c)| (c.as_str(), i))
        .collect();
    let date_idx: HashMap<Date, usize> = dates
        .iter()
        .enumerate()
        .map(|(i, d)| (*d, i))
        .collect();
    let mut open = vec![f64::NAN; nd * ns];
    let mut close = vec![f64::NAN; nd * ns];
    let mut vol = vec![0.0f64; nd * ns];
    for b in bars {
        let Some(&di) = date_idx.get(&b.date) else {
            continue;
        };
        let Some(&ci) = code_idx.get(b.code.as_str()) else {
            continue;
        };
        open[di * ns + ci] = b.open;
        close[di * ns + ci] = b.close;
        vol[di * ns + ci] = if b.volume.is_finite() { b.volume } else { 0.0 };
    }

    let i0 = dates
        .iter()
        .position(|d| *d >= cfg.start)
        .unwrap_or(dates.len());
    let i1 = dates
        .iter()
        .rposition(|d| *d <= cfg.end)
        .unwrap_or(0);
    if i0 > i1 || i0 >= dates.len() {
        return Err(anyhow!(
            "可转债日线在 [{}, {}] 内无数据",
            cfg.start,
            cfg.end
        ));
    }
    let reb = cfg.rebalance.max(1);
    let mut cash = 1.0f64;
    let mut pos: Vec<f64> = vec![0.0; ns];
    let mut last_px: Vec<f64> = vec![f64::NAN; ns];
    let mut eq: Vec<f64> = Vec::with_capacity(i1 - i0 + 1);
    let mut trades = 0usize;
    let mut fee_paid = 0.0f64;

    for i in i0..=i1 {
        let row = i * ns;
        let prev = (i - 1) * ns;
        // 调仓日开盘：先全部卖出，再按前一日收盘价升序等权买入
        if i > i0 && (i - i0) % reb == 0 {
            for c in 0..ns {
                if pos[c] > 0.0 {
                    let mut p = open[row + c];
                    if !(p.is_finite() && p > 0.0) {
                        p = last_px[c];
                    }
                    if p.is_finite() && p > 0.0 {
                        cash += pos[c] * p * (1.0 - cfg.slip) * (1.0 - cfg.fee);
                    }
                    pos[c] = 0.0;
                    trades += 1;
                }
            }
            let mut cand: Vec<(usize, f64)> = Vec::new();
            for c in 0..ns {
                let p = close[prev + c];
                if p.is_finite()
                    && p > 0.0
                    && vol[prev + c] > 0.0
                    && p >= cfg.min_price
                    && p <= cfg.max_price
                {
                    cand.push((c, p));
                }
            }
            cand.sort_by(|a, b| {
                a.1.partial_cmp(&b.1)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            cand.truncate(cfg.top_n);
            let buy: Vec<usize> = cand
                .into_iter()
                .map(|x| x.0)
                .filter(|&c| {
                    let o = open[row + c];
                    o.is_finite() && o > 0.0
                })
                .collect();
            if !buy.is_empty() && cash > 0.0 {
                let w = cash / buy.len() as f64;
                for c in buy {
                    let p = open[row + c] * (1.0 + cfg.slip) * (1.0 + cfg.fee);
                    pos[c] = w / p;
                    last_px[c] = p;
                    cash -= w;
                    trades += 1;
                    fee_paid += w * (cfg.fee + cfg.slip);
                }
            }
        }
        // 收盘：更新最近有效价并按最近有效价估值
        for c in 0..ns {
            if pos[c] > 0.0 {
                let p = close[row + c];
                if p.is_finite() && p > 0.0 {
                    last_px[c] = p;
                }
            }
        }
        let mut v = cash;
        for c in 0..ns {
            if pos[c] > 0.0 && last_px[c].is_finite() {
                v += pos[c] * last_px[c];
            }
        }
        eq.push(v);
    }

    let base = eq[0];
    let equity: Vec<f64> = eq.iter().map(|v| v / base).collect();
    let cb_dates: Vec<Date> = dates[i0..=i1].to_vec();
    let bench = align_index_series(index_series, &cb_dates);
    let curve: Vec<(Date, f64)> = cb_dates
        .iter()
        .copied()
        .zip(equity.iter().copied())
        .collect();
    let metrics = qcore::compute_metrics(&curve, 0.0);
    let sy = yearly_returns(&cb_dates, &equity);
    let by = yearly_returns(&cb_dates, &bench);
    let yearly: Vec<(i32, f64, f64)> = sy
        .iter()
        .map(|&(y, r)| {
            let br = by
                .iter()
                .find(|x| x.0 == y)
                .map(|x| x.1)
                .unwrap_or(f64::NAN);
            (y, r, br)
        })
        .collect();
    let mut final_positions: Vec<(String, f64, f64)> = Vec::new();
    for c in 0..ns {
        if pos[c] > 0.0 && last_px[c].is_finite() {
            final_positions.push((codes[c].clone(), pos[c], last_px[c]));
        }
    }
    Ok(CbResult {
        dates: cb_dates,
        equity,
        bench,
        metrics,
        trades,
        fee_paid,
        final_positions,
        yearly,
    })
}

/// 信号日 `date` 收盘后的可转债低价轮动名单（与 [`run_cb`] 同一口径：按当日收盘价升序、
/// 收盘价在 `[min_price, max_price]` 且当日成交量 > 0，取前 `top_n` 只）。
/// 返回 `(转债代码, score)`，`score = −收盘价`（越便宜分越高，供 IC 计算）。
pub fn cb_select_at(
    bars: &[qdata::ext::CbBar],
    date: Date,
    cfg: &CbConfig,
) -> Vec<(String, f64)> {
    let mut cand: Vec<(String, f64)> = bars
        .iter()
        .filter(|b| {
            b.date == date
                && b.close.is_finite()
                && b.close > 0.0
                && b.volume > 0.0
                && b.close >= cfg.min_price
                && b.close <= cfg.max_price
        })
        .map(|b| (b.code.clone(), b.close))
        .collect();
    cand.sort_by(|a, b| {
        a.1.partial_cmp(&b.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    cand.truncate(cfg.top_n.max(1));
    cand.into_iter().map(|(c, px)| (c, -px)).collect()
}

// ==================== 基准对齐 / 年度收益 / 基准对比 ====================

/// 把指数序列对齐到给定日期（前向填充），并归一化到首个有效值 = 1。
pub fn align_index_series(series: &[(Date, f64)], dates: &[Date]) -> Vec<f64> {
    if dates.is_empty() {
        return Vec::new();
    }
    let mut raw: Vec<f64> = Vec::with_capacity(dates.len());
    for &d in dates {
        let p = series.partition_point(|x| x.0 <= d);
        raw.push(if p == 0 { f64::NAN } else { series[p - 1].1 });
    }
    let base = raw
        .iter()
        .copied()
        .find(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0);
    let mut out = Vec::with_capacity(raw.len());
    let mut last = base;
    for v in raw {
        if v.is_finite() && v > 0.0 {
            last = v;
        }
        out.push(last / base);
    }
    out
}

/// 从 `MarketData` 的指数序列对齐到 dates（前向填充，首日 = 1）。
pub fn align_index(md: &MarketData, code: &str, dates: &[Date]) -> Vec<f64> {
    match md.index.get(code) {
        Some(s) => align_index_series(s, dates),
        None => vec![1.0; dates.len()],
    }
}

/// 逐年度收益：每年末净值 / 上年末净值 - 1（首年以曲线首日为基）。
pub fn yearly_returns(dates: &[Date], curve: &[f64]) -> Vec<(i32, f64)> {
    let mut out: Vec<(i32, f64)> = Vec::new();
    if dates.is_empty() || curve.is_empty() {
        return out;
    }
    let mut prev_end = curve[0];
    let mut i = 0usize;
    while i < dates.len() && i < curve.len() {
        let y = year_of(dates[i]);
        let mut j = i;
        while j + 1 < dates.len() && j + 1 < curve.len() && year_of(dates[j + 1]) == y {
            j += 1;
        }
        let end = curve[j];
        let r = if i == 0 {
            end / curve[0] - 1.0
        } else {
            end / prev_end - 1.0
        };
        out.push((y, r));
        prev_end = end;
        i = j + 1;
    }
    out
}

/// 基准对比：基准总收益 / 年化、超额总收益 / 年化、Beta、年化 Alpha。
#[derive(Clone, Debug, Default)]
pub struct BenchCompare {
    pub bench_total: f64,
    pub bench_cagr: f64,
    pub excess_total: f64,
    pub excess_cagr: f64,
    pub beta: f64,
    pub alpha: f64,
}

/// 策略净值 `curve` 与基准净值 `bench`（同一日期轴，均已归一化）对比。
pub fn compare_bench(_dates: &[Date], curve: &[f64], bench: &[f64]) -> BenchCompare {
    let mut out = BenchCompare::default();
    let n = curve.len().min(bench.len());
    if n < 2 {
        return out;
    }
    let c0 = curve[0];
    let b0 = bench[0];
    if !(c0 > 0.0 && b0 > 0.0) {
        return out;
    }
    out.bench_total = bench[n - 1] / b0 - 1.0;
    out.bench_cagr = (1.0 + out.bench_total).powf(252.0 / (n - 1) as f64) - 1.0;
    let st = curve[n - 1] / c0 - 1.0;
    out.excess_total = st - out.bench_total;
    out.excess_cagr = (1.0 + st).powf(252.0 / (n - 1) as f64) - 1.0 - out.bench_cagr;
    let mut rs: Vec<f64> = Vec::new();
    let mut bs: Vec<f64> = Vec::new();
    for i in 1..n {
        if curve[i - 1] > 0.0
            && bench[i - 1] > 0.0
            && curve[i].is_finite()
            && bench[i].is_finite()
        {
            rs.push(curve[i] / curve[i - 1] - 1.0);
            bs.push(bench[i] / bench[i - 1] - 1.0);
        }
    }
    let m = rs.len();
    if m > 1 {
        let mr = rs.iter().sum::<f64>() / m as f64;
        let mb = bs.iter().sum::<f64>() / m as f64;
        let mut cov = 0.0;
        let mut varb = 0.0;
        for i in 0..m {
            cov += (rs[i] - mr) * (bs[i] - mb);
            varb += (bs[i] - mb) * (bs[i] - mb);
        }
        if varb > 0.0 {
            out.beta = cov / varb;
            out.alpha = (mr - out.beta * mb) * 252.0;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use qcore::parse_date;

    #[test]
    fn parse_factors_default_and_errors() {
        let fs = parse_factors(DEFAULT_FACTORS).unwrap();
        assert_eq!(fs.len(), 7);
        assert_eq!(fs[0], Factor::Ep);
        assert_eq!(fs[6], Factor::Size);
        assert!(parse_factors("").is_err());
        assert!(parse_factors("ep,unknown").is_err());
        // 去重保持顺序
        let fs = parse_factors("ep, ep ,bp").unwrap();
        assert_eq!(fs, vec![Factor::Ep, Factor::Bp]);
    }

    #[test]
    fn yearly_returns_splits_by_year() {
        let d = [
            parse_date("2020-12-30").unwrap(),
            parse_date("2020-12-31").unwrap(),
            parse_date("2021-01-04").unwrap(),
            parse_date("2021-12-31").unwrap(),
        ];
        let c = [1.0, 1.2, 1.1, 1.5];
        let y = yearly_returns(&d, &c);
        assert_eq!(y.len(), 2);
        assert_eq!(y[0].0, 2020);
        assert!((y[0].1 - 0.2).abs() < 1e-12);
        assert_eq!(y[1].0, 2021);
        assert!((y[1].1 - (1.5 / 1.2 - 1.0)).abs() < 1e-12);
    }

    #[test]
    fn align_index_forward_fills_and_normalizes() {
        let s = vec![
            (parse_date("2021-01-04").unwrap(), 100.0),
            (parse_date("2021-01-06").unwrap(), 110.0),
        ];
        let d = [
            parse_date("2021-01-04").unwrap(),
            parse_date("2021-01-05").unwrap(),
            parse_date("2021-01-06").unwrap(),
            parse_date("2021-01-07").unwrap(),
        ];
        let out = align_index_series(&s, &d);
        assert!((out[0] - 1.0).abs() < 1e-12);
        assert!((out[1] - 1.0).abs() < 1e-12);
        assert!((out[2] - 1.1).abs() < 1e-12);
        assert!((out[3] - 1.1).abs() < 1e-12);
    }

    #[test]
    fn compare_bench_identity() {
        let d = [
            parse_date("2021-01-04").unwrap(),
            parse_date("2021-01-05").unwrap(),
            parse_date("2021-01-06").unwrap(),
        ];
        let c = [1.0, 1.05, 1.10];
        let b = [1.0, 1.02, 1.04];
        let cmp = compare_bench(&d, &c, &b);
        assert!((cmp.bench_total - 0.04).abs() < 1e-12);
        assert!((cmp.excess_total - 0.06).abs() < 1e-12);
        assert!(cmp.beta > 0.0);
    }

    fn mk_series(dates: Vec<Date>, close: Vec<f64>, amount: Vec<f64>) -> Series {
        let n = dates.len();
        Series {
            dates,
            open: close.clone(),
            high: close.clone(),
            low: close.clone(),
            close,
            volume: vec![0.0; n],
            amount,
            adj_open: vec![1.0; n],
            adj_close: vec![1.0; n],
        }
    }

    #[test]
    fn rolling_amount20_is_per_symbol_calendar_window() {
        let nd = 32usize;
        let dates: Vec<Date> = (0..nd).map(|k| 20210101 + k as i32).collect();
        // A：32 个交易日连续，成交额恒 10
        let a = mk_series(dates.clone(), vec![10.0; nd], vec![10.0; nd]);
        // B：第 5 天停牌缺 bar，其余成交额 20（窗口内含缺 bar 应为 NaN）
        let b_idx: Vec<usize> = (0..nd).filter(|k| *k != 5).collect();
        let b = mk_series(
            b_idx.iter().map(|&k| dates[k]).collect(),
            vec![10.0; b_idx.len()],
            vec![20.0; b_idx.len()],
        );
        // C：第 12 天才上市（index 12..31 共 20 根），成交额恒 30
        let c_dates: Vec<Date> = dates[12..].to_vec();
        let c = mk_series(c_dates, vec![10.0; 20], vec![30.0; 20]);
        let series = vec![Some(a), Some(b), Some(c)];
        let needed: HashSet<Date> = dates.iter().copied().collect();
        let (amount20, _) =
            calendar_rolling_factors(&dates, &needed, 3, &series, &HashMap::new());
        // A 第 20 个交易日（index 19）恰好满 20 根
        assert!(amount20[&dates[18]][0].is_nan());
        assert!((amount20[&dates[19]][0] - 10.0).abs() < 1e-12);
        assert!((amount20[&dates[31]][0] - 10.0).abs() < 1e-12);
        // B 窗口含第 5 天缺 bar 时 NaN；第 5 天滑出窗口（index 25 起 [6..25]）恢复为 20
        assert!(amount20[&dates[19]][1].is_nan());
        assert!(amount20[&dates[24]][1].is_nan());
        assert!(amount20[&dates[25]][1].is_finite());
        assert!((amount20[&dates[25]][1] - 20.0).abs() < 1e-12);
        assert!((amount20[&dates[31]][1] - 20.0).abs() < 1e-12);
        // C index 30 窗口 [11..30] 缺 11 → NaN；index 31 窗口 [12..31] 满 20 根 → 30
        assert!(amount20[&dates[30]][2].is_nan());
        assert!((amount20[&dates[31]][2] - 30.0).abs() < 1e-12);
    }

    #[test]
    fn rolling_lowvol250_needs_250_own_returns() {
        let nd = 300usize;
        let dates: Vec<Date> = (0..nd).map(|k| 20200101 + k as i32).collect();
        let mut close = Vec::with_capacity(nd);
        for k in 0..nd {
            close.push(if k % 2 == 0 { 10.0 } else { 11.0 });
        }
        let a = mk_series(dates.clone(), close.clone(), vec![1.0; nd]);
        let series = vec![Some(a)];
        let needed: HashSet<Date> = dates.iter().copied().collect();
        let (_, lowvol) =
            calendar_rolling_factors(&dates, &needed, 1, &series, &HashMap::new());
        // index 249 只有 249 个收益 → NaN；index 250 有 250 个收益 → 有限
        assert!(lowvol[&dates[249]][0].is_nan());
        let v = lowvol[&dates[250]][0];
        assert!(v.is_finite());
        // 手工按窗口 [1..=250] 的 250 个收益复算样本标准差
        let rets: Vec<f64> = (1..=250)
            .map(|k| close[k] / close[k - 1] - 1.0)
            .collect();
        let mean = rets.iter().sum::<f64>() / 250.0;
        let sd = (rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / 249.0).sqrt();
        assert!((v + sd).abs() < 1e-10);
    }

    #[test]
    fn fin_pit_filters_and_fieldwise_ffill() {
        let dates = vec![
            parse_date("2021-01-04").unwrap(),
            parse_date("2021-01-05").unwrap(),
            parse_date("2021-01-06").unwrap(),
            parse_date("2021-01-07").unwrap(),
            parse_date("2021-01-08").unwrap(),
        ];
        let nan = f64::NAN;
        let recs = vec![
            // id0 Q4：notice 01-04 → 01-05 可用；bps 缺失但记录不应被丢弃
            (
                0u32,
                parse_date("2020-12-31").unwrap(),
                parse_date("2021-01-04").unwrap(),
                1.0,
                nan,
                100.0,
            ),
            // id0 Q1：notice 01-06 → 01-07 可用；TTM=0.2+上年Q4(1.0)=1.2；bps 补上，np 缺失应保持 100
            (
                0u32,
                parse_date("2021-03-31").unwrap(),
                parse_date("2021-01-06").unwrap(),
                0.2,
                5.0,
                nan,
            ),
            // id1 同一 report_date 两条：保留 notice 更晚的一条（eps=3.0）
            (
                1u32,
                parse_date("2020-12-31").unwrap(),
                parse_date("2021-01-04").unwrap(),
                1.0,
                2.0,
                50.0,
            ),
            (
                1u32,
                parse_date("2020-12-31").unwrap(),
                parse_date("2021-01-06").unwrap(),
                3.0,
                2.5,
                60.0,
            ),
        ];
        let fin = build_fin_pit(&dates, 2, recs);
        // notice_date 当日不可用（PIT），次一交易日才可用
        assert!(fin[0].iter().all(|(d, _)| *d > dates[0]));
        let s0_01_05 = fin[0]
            .iter()
            .find(|(d, _)| *d == dates[1])
            .map(|(_, s)| *s)
            .expect("id0 Q4 应在 01-05 可用");
        assert!((s0_01_05.ttm_eps - 1.0).abs() < 1e-12);
        assert!(s0_01_05.bps.is_nan());
        assert!((s0_01_05.parent_netprofit - 100.0).abs() < 1e-12);
        let s0_01_07 = fin[0]
            .iter()
            .find(|(d, _)| *d == dates[3])
            .map(|(_, s)| *s)
            .expect("id0 Q1 应在 01-07 可用");
        assert!((s0_01_07.ttm_eps - 1.2).abs() < 1e-12);
        assert!((s0_01_07.bps - 5.0).abs() < 1e-12);
        // 缺失 np 的 Q1 事件不抹掉之前 np
        assert!((s0_01_07.parent_netprofit - 100.0).abs() < 1e-12);
        // id1 dedup：只保留 notice 01-06 的一条，在 01-07 可用，且 eps=3.0
        assert!(fin[1].iter().all(|(d, _)| *d == dates[3]));
        let s1 = fin[1][0].1;
        assert!((s1.ttm_eps - 3.0).abs() < 1e-12);
        assert!((s1.bps - 2.5).abs() < 1e-12);
        // fin_at 在 notice 当日（01-06）仍取 Q4 快照，不偷看次日才生效的 Q1
        let ext = ExtData {
            cap: HashMap::new(),
            chip: HashMap::new(),
            fin,
            amount20: HashMap::new(),
            lowvol250: HashMap::new(),
        };
        let before = ext.fin_at(0, dates[2]).unwrap();
        assert!((before.ttm_eps - 1.0).abs() < 1e-12);
        assert!(ext.fin_at(0, dates[0]).is_none());
    }

}
