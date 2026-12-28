//! 虚拟资金池的两种研究落地选股（不依赖训练窗口的技术指标）：
//!
//! - `b_all5`：Study B 多因子 `B_all5`（`ep, cfp, bp, lowvol_250, turn20_low, chip_dev, size` 各自横截面
//!   rank(pct) → z=(r−0.5)/0.2887，非空等权平均，取 Top N）。口径对齐 `scripts/research/factors.py` 与
//!   `study_b.py`；财务因子用 `notice_date` 次一交易日才可用（PIT），不使用未来数据。
//! - `cb_low`：可转债低价（`ext_data/cb/cb_daily_panel.parquet`，剔除当日无成交/停牌，按收盘价升序取 Top N）。
//!
//! 两个函数都只使用 `date` 当日及之前可见的数据，返回按得分降序的 `(symbol_id, score)`。

use std::collections::{BTreeMap, HashMap, HashSet};


use anyhow::{anyhow, Context, Result};
use arrow_array::{
    Array,
    Date32Array, LargeStringArray, RecordBatch, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use qcore::{classify_board, parse_date, ts_to_date, Date};
use qengine::market::{FastMap, MarketData, Series};
use qengine::SelectParams;

use crate::ext::ExtData;
use crate::model::PoolConfig;

/// z 变换常数：与 study_b.py `zrank` 一致（标准正态分布 1/4 分位到 3/4 分位间距的倒数近似）。
const Z_CENTER: f64 = 0.5;
const Z_SCALE: f64 = 0.2887;

/// 横截面 rank(pct) → z：`(avg_rank / n − 0.5) / 0.2887`，并列取平均秩（pandas `rank(pct=True)` 默认口径）。
pub fn zrank(vals: &[(u32, f64)]) -> HashMap<u32, f64> {
    let mut out = HashMap::with_capacity(vals.len());
    let n = vals.len();
    if n == 0 {
        return out;
    }
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by(|&a, &b| {
        vals[a]
            .1
            .partial_cmp(&vals[b].1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let nf = n as f64;
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && vals[idx[j]].1 == vals[idx[i]].1 {
            j += 1;
        }
        // 1-based 秩为 i+1..=j，平均秩取中点
        let avg_rank = ((i + 1) as f64 + j as f64) / 2.0;
        let z = (avg_rank / nf - Z_CENTER) / Z_SCALE;
        for &k in &idx[i..j] {
            out.insert(vals[k].0, z);
        }
        i = j;
    }
    out
}

/// 过去 `n` 个交易日（含当日）的调整收盘价日收益率样本标准差取负（`lowvol_250`）。
/// 用 `adj_close` 计算收益，等价于 research 里的后复权价 `close_h_ff` 收益率。
pub fn lowvol_adj(s: &Series, date: Date, n: usize) -> Option<f64> {
    if n < 2 {
        return None;
    }
    let i = s.idx_at(date)?;
    if i < n {
        return None;
    }
    let mut acc = 0.0;
    let mut acc2 = 0.0;
    let mut cnt = 0usize;
    for k in (i + 1 - n)..=i {
        let a = s.adj_close[k - 1];
        let b = s.adj_close[k];
        if !(a > 0.0) || !(b > 0.0) || !a.is_finite() || !b.is_finite() {
            return None;
        }
        let r = b / a - 1.0;
        acc += r;
        acc2 += r * r;
        cnt += 1;
    }
    if cnt < 2 {
        return None;
    }
    let m = acc / cnt as f64;
    let var = (acc2 - cnt as f64 * m * m) / (cnt as f64 - 1.0);
    if !var.is_finite() || var < 0.0 {
        return None;
    }
    Some(-var.sqrt())
}

/// B_all5 多因子选股：先按池参数（股票池/板块/ST/上市天数/日均成交额）过滤，再横截面 z-score 等权合成。
pub fn select_b_all5(
    md: &MarketData,
    date: Date,
    cfg: &PoolConfig,
    ext: &ExtData,
    universe: Option<&HashSet<u32>>,
) -> Vec<(u32, f64)> {
    let sp: SelectParams = cfg.select_params();
    let Some(ids) = md.day_symbols.get(&date) else {
        return Vec::new();
    };

    // 1) 可投资候选（与 StrategyKind::select_scored_in 的过滤口径一致）
    let mut cands: Vec<(u32, &Series, &str)> = Vec::new();
    for &id in ids {
        if let Some(u) = universe {
            if !u.contains(&id) {
                continue;
            }
        }
        let Some(s) = md.series.get(id as usize).and_then(|x| x.as_ref()) else {
            continue;
        };
        let sym = md.symbols[id as usize].as_str();
        if !sp.board.allowed(classify_board(sym)) {
            continue;
        }
        if sp.exclude_st && md.is_st(id, date) {
            continue;
        }
        if let Some(ld) = md.list_dates.get(&id) {
            if date - *ld < sp.min_list_days {
                continue;
            }
        }
        let Some(amt) = s.avg_amount(date, 20) else {
            continue;
        };
        if amt < sp.min_amount {
            continue;
        }
        cands.push((id, s, sym));
    }
    if cands.is_empty() {
        return Vec::new();
    }

    // 2) 七个原始因子（缺失即不进入该因子的横截面排名，与 study_b 的 skipna 口径一致）
    let mut f_ep: Vec<(u32, f64)> = Vec::new();
    let mut f_bp: Vec<(u32, f64)> = Vec::new();
    let mut f_cfp: Vec<(u32, f64)> = Vec::new();
    let mut f_lv: Vec<(u32, f64)> = Vec::new();
    let mut f_turn: Vec<(u32, f64)> = Vec::new();
    let mut f_chip: Vec<(u32, f64)> = Vec::new();
    let mut f_size: Vec<(u32, f64)> = Vec::new();
    for &(id, s, sym) in &cands {
        let Some(close) = s.close_at(date) else {
            continue;
        };
        if !(close > 0.0) || !close.is_finite() {
            continue;
        }
        let code6 = sym.split('.').next().unwrap_or(sym);
        let cap = ext.cap_at(sym, date);
        if let Some(fin) = ext.fin_as_of(code6, date) {
            if let Some(eps) = fin.ttm_eps {
                let v = eps / close;
                if v.is_finite() {
                    f_ep.push((id, v));
                }
            }
            if fin.bps.is_finite() {
                let v = fin.bps / close;
                if v.is_finite() {
                    f_bp.push((id, v));
                }
            }
            if fin.netprofit.is_finite() {
                if let Some(c) = cap {
                    if c.total_mv > 0.0 {
                        let v = fin.netprofit / c.total_mv;
                        if v.is_finite() {
                            f_cfp.push((id, v));
                        }
                    }
                }
            }
        }
        if let Some(v) = lowvol_adj(s, date, 250) {
            f_lv.push((id, v));
        }
        if let Some(t) = ext.mean_turnover(sym, date, 20) {
            if t.is_finite() {
                f_turn.push((id, -t));
            }
        }
        if let Some(w) = ext.chip_at(sym, date) {
            let v = close / w - 1.0;
            if v.is_finite() {
                f_chip.push((id, v));
            }
        }
        if let Some(c) = cap {
            if c.total_mv > 0.0 && c.total_mv.is_finite() {
                f_size.push((id, -c.total_mv.ln()));
            }
        }
    }

    // 3) 各因子 zrank 后等权平均（非空因子取平均）
    let mut acc: HashMap<u32, (f64, u32)> = HashMap::new();
    for f in [&f_ep, &f_bp, &f_cfp, &f_lv, &f_turn, &f_chip, &f_size] {
        let z = zrank(f);
        for (id, v) in z {
            let e = acc.entry(id).or_insert((0.0, 0));
            e.0 += v;
            e.1 += 1;
        }
    }
    let mut out: Vec<(u32, f64)> = acc
        .into_iter()
        .filter(|(_, (_, c))| *c > 0)
        .map(|(id, (s, c))| (id, s / c as f64))
        .collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| md.symbols[a.0 as usize].cmp(&md.symbols[b.0 as usize]))
    });
    out.truncate(cfg.top.max(1));
    out
}

/// 可转债低价选股：当日有成交（`volume > 0` 且 `close > 0`），按收盘价升序取 Top N（score = −close）。
/// 可转债没有 ST/涨跌停/日均成交额概念，池参数里 `board / min_amount / exclude_st` 对可转债不生效。
pub fn select_cb_low(
    md: &MarketData,
    date: Date,
    cfg: &PoolConfig,
    universe: Option<&HashSet<u32>>,
) -> Vec<(u32, f64)> {
    let Some(ids) = md.day_symbols.get(&date) else {
        return Vec::new();
    };
    let mut out: Vec<(u32, f64)> = Vec::new();
    for &id in ids {
        if let Some(u) = universe {
            if !u.contains(&id) {
                continue;
            }
        }
        let Some(s) = md.series.get(id as usize).and_then(|x| x.as_ref()) else {
            continue;
        };
        let Some(i) = s.idx_at(date) else { continue };
        let close = s.close[i];
        let vol = s.volume[i];
        if !(close > 0.0) || !close.is_finite() || !(vol > 0.0) {
            continue;
        }
        if let Some(ld) = md.list_dates.get(&id) {
            if date - *ld < cfg.min_list_days {
                continue;
            }
        }
        out.push((id, -close));
    }
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| md.symbols[a.0 as usize].cmp(&md.symbols[b.0 as usize]))
    });
    out.truncate(cfg.top.max(1));
    out
}

// ==================== 可转债日线面板 → MarketData ====================

/// 可转债代码 → 行情库风格代码（11xxxx 沪市 `.XSHG`，12xxxx 深市 `.XSHE`）。
pub fn cb_symbol(code: &str) -> String {
    let c = code.trim();
    if c.starts_with("11") || c.starts_with("10") {
        format!("{c}.XSHG")
    } else {
        format!("{c}.XSHE")
    }
}

/// 可转债日线一行。
#[derive(Clone, Copy, Debug)]
pub struct CbBar {
    pub date: Date,
    pub code: [u8; 6],
    pub open: f64,
    pub close: f64,
    pub volume: f64,
}

/// 用可转债日线构造独立 `MarketData`（指数序列沿用股票市场的 `index`，供择时过滤使用）。
/// 可转债没有涨跌停价表 / ST / 市值 / 复权因子：对应表留空（`is_limit_*` 返回 false，因子恒为 1.0）。
pub fn cb_market_from_bars(
    bars: &[CbBar],
    index: HashMap<String, Vec<(Date, f64)>>,
) -> MarketData {
    // 按代码聚合
    let mut by_code: BTreeMap<String, Vec<CbBar>> = BTreeMap::new();
    for b in bars {
        if b.close <= 0.0 || b.volume <= 0.0 {
            continue;
        }
        by_code
            .entry(String::from_utf8_lossy(&b.code).to_string())
            .or_default()
            .push(*b);
    }
    let mut md = MarketData {
        symbols: Vec::new(),
        symbol_id: HashMap::new(),
        series: Vec::new(),
        day_symbols: BTreeMap::new(),
        limits: FastMap::default(),
        st: HashMap::new(),
        mv: FastMap::default(),
        list_dates: HashMap::new(),
        adj: HashMap::new(),
        index,
    };
    for (code, mut rows) in by_code {
        rows.sort_by_key(|r| r.date);
        rows.dedup_by_key(|r| r.date);
        let sym = cb_symbol(&code);
        let id = md.symbols.len() as u32;
        let mut s = Series::default();
        for r in &rows {
            let hi = r.open.max(r.close);
            let lo = r.open.min(r.close);
            s.dates.push(r.date);
            s.open.push(r.open);
            s.high.push(hi);
            s.low.push(lo);
            s.close.push(r.close);
            s.volume.push(r.volume);
            s.amount.push(r.close * r.volume);
            s.adj_open.push(r.open);
            s.adj_close.push(r.close);
            md.day_symbols.entry(r.date).or_default().push(id);
        }
        md.list_dates.insert(id, rows[0].date);
        md.symbol_id.insert(sym.clone(), id);
        md.symbols.push(sym);
        md.series.push(Some(s));
    }
    md
}

/// 读取 `ext_data/cb/cb_daily_panel.parquet` 中 `[from, to]` 的可转债日线。
pub fn load_cb_bars(store: &qdata::Store, from: Date, to: Date) -> Result<Vec<CbBar>> {
    let path = store.root.join("ext_data").join("cb").join("cb_daily_panel.parquet");
    if !path.is_file() {
        return Err(anyhow!("缺少 {}", path.display()));
    }
    let file = std::fs::File::open(&path).with_context(|| format!("无法打开 {}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .with_context(|| format!("无法解析 parquet {}", path.display()))?;
    let reader = builder.build().with_context(|| format!("无法构建读取器 {}", path.display()))?;
    let mut out = Vec::new();
    for batch in reader {
        let batch: RecordBatch = batch.with_context(|| format!("读取批次失败 {}", path.display()))?;
        let code = cb_text_col(&batch, "code")?;
        let date = cb_date_col(&batch, "date")?;
        let open = cb_f64_col(&batch, "open")?;
        let close = cb_f64_col(&batch, "close")?;
        let volume = cb_f64_col(&batch, "volume")?;
        for i in 0..batch.num_rows() {
            let Some(d) = date[i] else { continue };
            if d < from || d > to {
                continue;
            }
            let c = code[i].trim();
            if c.len() != 6 {
                continue;
            }
            let mut k = [0u8; 6];
            k.copy_from_slice(&c.as_bytes()[..6]);
            out.push(CbBar {
                date: d,
                code: k,
                open: open[i],
                close: close[i],
                volume: volume[i],
            });
        }
    }
    Ok(out)
}

fn cb_text_col(batch: &RecordBatch, name: &str) -> Result<Vec<String>> {
    let c = batch.column_by_name(name).ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<StringArray>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { String::new() } else { a.value(i).to_string() })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<LargeStringArray>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { String::new() } else { a.value(i).to_string() })
            .collect());
    }
    Err(anyhow!("列 {name} 不是字符串类型"))
}

fn cb_f64_col(batch: &RecordBatch, name: &str) -> Result<Vec<f64>> {
    let c = batch.column_by_name(name).ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<arrow_array::Float64Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<arrow_array::Int64Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) as f64 })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<arrow_array::Float32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) as f64 })
            .collect());
    }
    Err(anyhow!("列 {name} 不是数值类型"))
}

fn cb_date_col(batch: &RecordBatch, name: &str) -> Result<Vec<Option<Date>>> {
    let c = batch.column_by_name(name).ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<TimestampNanosecondArray>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { Some(ts_to_date(a.value(i) / 1_000_000)) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<TimestampMicrosecondArray>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { Some(ts_to_date(a.value(i) / 1_000)) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<TimestampMillisecondArray>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { Some(ts_to_date(a.value(i))) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Date32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { Some(a.value(i)) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<StringArray>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    let t = a.value(i);
                    if t.len() >= 10 { parse_date(&t[..10]) } else { None }
                }
            })
            .collect());
    }
    Err(anyhow!("列 {name} 不是日期类型"))
}

/// 载入可转债面板并构造 `MarketData`；没有面板文件时返回 `Ok(None)`。
pub fn load_cb_market(
    store: &qdata::Store,
    base: &MarketData,
    from: Date,
    to: Date,
) -> Result<Option<MarketData>> {
    let path = store.root.join("ext_data").join("cb").join("cb_daily_panel.parquet");
    if !path.is_file() {
        return Ok(None);
    }
    let bars = load_cb_bars(store, from, to)?;
    Ok(Some(cb_market_from_bars(&bars, base.index.clone())))
}

/// 可转债池的「代码池」过滤（`universe_codes` 填 6 位转债代码或带后缀代码均可）。
pub fn cb_universe_ids(md: &MarketData, codes: &[String]) -> HashSet<u32> {
    let mut out = HashSet::new();
    for c in codes {
        let t = c.trim();
        if let Some(id) = md.id_of(t) {
            out.insert(id);
            continue;
        }
        let code6 = t.split('.').next().unwrap_or(t);
        if let Some(id) = md.id_of(&cb_symbol(code6)) {
            out.insert(id);
        }
    }
    out
}
