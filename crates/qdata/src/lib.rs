//! qdata —— quant_data_v2 Parquet 数据层。
//!
//! 目录约定（root = `行情/quant_data_v2`）：
//! - `stock/1d/<YYYY>.parquet`：ts(int64 ms), symbol, open, high, low, close, volume(股), amount(元)
//! - `stock/adj_factor/<YYYY>.parquet`：symbol(.SH/.SZ/.BJ/.NQ), date, adj_factor
//! - `index/1d/<code>.parquet`：date, open, high, low, close, volume, amount
//! - `reference/trade_calendar.parquet`：date, is_open, prev_open, next_open
//! - `reference/price_limits/<YYYY>.parquet`：symbol, date, limit_up, limit_down, limit_basis
//! - `reference/st_history.parquet`：symbol, start_date, end_date, flag
//! - `reference/share_capital_daily/<YYYY>.parquet`：symbol, date, total_share, float_share, total_mv, circ_mv
//! - `reference/securities_master.parquet`：symbol, code, exchange, board, list_date, delist_date, ...

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use arrow_array::types::{Int32Type, UInt32Type};
use arrow_array::{
    Array, BooleanArray, Date32Array, DictionaryArray, Float32Array, Float64Array, Int32Array,
    Int64Array, RecordBatch, StringArray,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use qcore::{ts_to_date, Bar, Date, IndexBar, Limit, SecurityInfo};

pub mod db;
pub mod ext;

pub struct Store {
    pub root: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct DailyYear {
    pub dates: Vec<Date>,
    pub symbols: Vec<String>,
    pub open: Vec<f64>,
    pub high: Vec<f64>,
    pub low: Vec<f64>,
    pub close: Vec<f64>,
    pub volume: Vec<f64>,
    pub amount: Vec<f64>,
}

impl DailyYear {
    pub fn len(&self) -> usize {
        self.dates.len()
    }
    pub fn is_empty(&self) -> bool {
        self.dates.is_empty()
    }
}

fn for_each_batch(path: &Path, mut f: impl FnMut(&RecordBatch) -> Result<()>) -> Result<()> {
    let file = std::fs::File::open(path).with_context(|| format!("无法打开 {}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .with_context(|| format!("无法解析 parquet {}", path.display()))?;
    let reader = builder
        .build()
        .with_context(|| format!("无法构建读取器 {}", path.display()))?;
    for batch in reader {
        let batch = batch.with_context(|| format!("读取批次失败 {}", path.display()))?;
        f(&batch)?;
    }
    Ok(())
}

fn f64_col(batch: &RecordBatch, name: &str) -> Result<Vec<f64>> {
    let c = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<Float64Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Float32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) as f64 })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Int64Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) as f64 })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Int32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) as f64 })
            .collect());
    }
    Err(anyhow!("列 {name} 不是数值类型"))
}

fn i64_col(batch: &RecordBatch, name: &str) -> Result<Vec<i64>> {
    let c = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<Int64Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { i64::MIN } else { a.value(i) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Int32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { i64::MIN } else { a.value(i) as i64 })
            .collect());
    }
    Err(anyhow!("列 {name} 不是整数类型"))
}

fn str_col(batch: &RecordBatch, name: &str) -> Result<Vec<String>> {
    let c = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<StringArray>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    String::new()
                } else {
                    a.value(i).to_string()
                }
            })
            .collect());
    }
    if let Some(d) = c.as_any().downcast_ref::<DictionaryArray<Int32Type>>() {
        let values = d.values().as_any().downcast_ref::<StringArray>().cloned();
        let keys = d.keys();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            if d.is_null(i) {
                out.push(String::new());
                continue;
            }
            let k = keys.value(i);
            let s = match &values {
                Some(v) if k >= 0 && (k as usize) < v.len() => v.value(k as usize).to_string(),
                _ => String::new(),
            };
            out.push(s);
        }
        return Ok(out);
    }
    if let Some(d) = c.as_any().downcast_ref::<DictionaryArray<UInt32Type>>() {
        let values = d.values().as_any().downcast_ref::<StringArray>().cloned();
        let keys = d.keys();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            if d.is_null(i) {
                out.push(String::new());
                continue;
            }
            let k = keys.value(i) as usize;
            let s = match &values {
                Some(v) if k < v.len() => v.value(k).to_string(),
                _ => String::new(),
            };
            out.push(s);
        }
        return Ok(out);
    }
    Err(anyhow!("列 {name} 不是字符串类型"))
}

fn bool_col(batch: &RecordBatch, name: &str) -> Result<Vec<bool>> {
    let c = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<BooleanArray>() {
        return Ok((0..n)
            .map(|i| !a.is_null(i) && a.value(i))
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Int64Array>() {
        return Ok((0..n)
            .map(|i| !a.is_null(i) && a.value(i) != 0)
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Int32Array>() {
        return Ok((0..n)
            .map(|i| !a.is_null(i) && a.value(i) != 0)
            .collect());
    }
    Err(anyhow!("列 {name} 不是布尔类型"))
}

/// 日期列兼容 date32 / int32 / int64（天或毫秒）/ utf8("YYYY-MM-DD")。
fn date_col(batch: &RecordBatch, name: &str) -> Result<Vec<Option<Date>>> {
    let c = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<Date32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { Some(a.value(i)) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Int32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { Some(a.value(i)) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<Int64Array>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    let v = a.value(i);
                    if v.abs() > 100_000 {
                        Some(ts_to_date(v))
                    } else {
                        Some(v as Date)
                    }
                }
            })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<StringArray>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    qcore::parse_date(a.value(i))
                }
            })
            .collect());
    }
    Err(anyhow!("列 {name} 不是日期类型"))
}

/// 复权因子表 symbol 后缀归一：.SH→.XSHG / .SZ→.XSHE / .BJ→.XBSE；.NQ 丢弃。
pub fn normalize_adj_symbol(symbol: &str) -> Option<String> {
    let (code, suf) = symbol.split_once('.')?;
    match suf {
        "SH" => Some(format!("{code}.XSHG")),
        "SZ" => Some(format!("{code}.XSHE")),
        "BJ" => Some(format!("{code}.XBSE")),
        "NQ" => None,
        _ => Some(symbol.to_string()),
    }
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// 相对 root 的文件是否存在。
    pub fn has(&self, rel: &str) -> bool {
        self.p(rel).is_file()
    }

    /// 从 manifest.json 轻量提取 manifest_version。
    pub fn manifest_version(&self) -> Result<String> {
        let path = self.p("manifest.json");
        let text = std::fs::read_to_string(&path).with_context(|| format!("读取 {}", path.display()))?;
        let key = "\"manifest_version\"";
        let pos = text
            .find(key)
            .ok_or_else(|| anyhow!("manifest.json 缺少 manifest_version"))?;
        let rest = &text[pos + key.len()..];
        let colon = rest.find(':').ok_or_else(|| anyhow!("manifest 格式异常"))?;
        let after = &rest[colon + 1..];
        let q1 = after.find('"').ok_or_else(|| anyhow!("manifest 格式异常"))?;
        let after2 = &after[q1 + 1..];
        let q2 = after2.find('"').ok_or_else(|| anyhow!("manifest 格式异常"))?;
        Ok(after2[..q2].to_string())
    }

    /// 列出 stock/1d 下可用的年份。
    pub fn daily_years(&self) -> Vec<i32> {
        let dir = self.p("stock/1d");
        let mut years = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Some(stem) = name.strip_suffix(".parquet") {
                    if let Ok(y) = stem.parse::<i32>() {
                        years.push(y);
                    }
                }
            }
        }
        years.sort_unstable();
        years
    }

    /// 交易日历（is_open=true 的日期，升序）。
    pub fn read_calendar(&self) -> Result<Vec<Date>> {
        let path = self.p("reference/trade_calendar.parquet");
        let mut out = Vec::new();
        for_each_batch(&path, |b| {
            let dates = date_col(b, "date")?;
            let open = bool_col(b, "is_open")?;
            for i in 0..b.num_rows() {
                if open[i] {
                    if let Some(d) = dates[i] {
                        out.push(d);
                    }
                }
            }
            Ok(())
        })?;
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// 读取某一年的日线（列式，供引擎逐批构建内存序列）。
    pub fn read_daily_columns_year(&self, year: i32) -> Result<DailyYear> {
        let path = self.p(&format!("stock/1d/{year}.parquet"));
        let mut out = DailyYear::default();
        for_each_batch(&path, |b| {
            let ts = i64_col(b, "ts")?;
            let syms = str_col(b, "symbol")?;
            let o = f64_col(b, "open")?;
            let h = f64_col(b, "high")?;
            let l = f64_col(b, "low")?;
            let c = f64_col(b, "close")?;
            let v = f64_col(b, "volume")?;
            let a = f64_col(b, "amount")?;
            for i in 0..b.num_rows() {
                out.dates.push(ts_to_date(ts[i]));
                out.symbols.push(syms[i].clone());
                out.open.push(o[i]);
                out.high.push(h[i]);
                out.low.push(l[i]);
                out.close.push(c[i]);
                out.volume.push(v[i]);
                out.amount.push(a[i]);
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// 读取某年日线为 Vec<Bar>（调试/小范围使用）。
    pub fn read_daily_year(&self, year: i32) -> Result<Vec<Bar>> {
        let c = self.read_daily_columns_year(year)?;
        let mut out = Vec::with_capacity(c.len());
        for i in 0..c.len() {
            out.push(Bar {
                date: c.dates[i],
                symbol: c.symbols[i].clone(),
                open: c.open[i],
                high: c.high[i],
                low: c.low[i],
                close: c.close[i],
                volume: c.volume[i],
                amount: c.amount[i],
            });
        }
        Ok(out)
    }

    pub fn read_index_daily(&self, code: &str) -> Result<Vec<IndexBar>> {
        let path = self.p(&format!("index/1d/{code}.parquet"));
        let mut out = Vec::new();
        for_each_batch(&path, |b| {
            let dates = date_col(b, "date")?;
            let close = f64_col(b, "close")?;
            for i in 0..b.num_rows() {
                if let Some(d) = dates[i] {
                    out.push(IndexBar {
                        date: d,
                        close: close[i],
                    });
                }
            }
            Ok(())
        })?;
        out.sort_by_key(|x| x.date);
        Ok(out)
    }

    pub fn read_price_limits_year(&self, year: i32) -> Result<Vec<(String, Date, Limit)>> {
        let path = self.p(&format!("reference/price_limits/{year}.parquet"));
        let mut out = Vec::new();
        for_each_batch(&path, |b| {
            let syms = str_col(b, "symbol")?;
            let dates = date_col(b, "date")?;
            let up = f64_col(b, "limit_up")?;
            let down = f64_col(b, "limit_down")?;
            for i in 0..b.num_rows() {
                if let Some(d) = dates[i] {
                    let u = if up[i].is_finite() && up[i] > 0.0 {
                        Some(up[i])
                    } else {
                        None
                    };
                    let dn = if down[i].is_finite() && down[i] > 0.0 {
                        Some(down[i])
                    } else {
                        None
                    };
                    out.push((syms[i].clone(), d, Limit { up: u, down: dn }));
                }
            }
            Ok(())
        })?;
        Ok(out)
    }

    pub fn read_total_mv_year(&self, year: i32) -> Result<Vec<(String, Date, f64)>> {
        let path = self.p(&format!("reference/share_capital_daily/{year}.parquet"));
        let mut out = Vec::new();
        for_each_batch(&path, |b| {
            let syms = str_col(b, "symbol")?;
            let dates = date_col(b, "date")?;
            let mv = f64_col(b, "total_mv")?;
            for i in 0..b.num_rows() {
                if let Some(d) = dates[i] {
                    if mv[i].is_finite() {
                        out.push((syms[i].clone(), d, mv[i]));
                    }
                }
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// ST 区间：(symbol, start, end)，end 为 999999 表示至今。
    pub fn read_st_history(&self) -> Result<Vec<(String, Date, Date)>> {
        let path = self.p("reference/st_history.parquet");
        let mut out = Vec::new();
        for_each_batch(&path, |b| {
            let syms = str_col(b, "symbol")?;
            let start = date_col(b, "start_date")?;
            let end = date_col(b, "end_date")?;
            for i in 0..b.num_rows() {
                if let Some(s) = start[i] {
                    let e = end[i].unwrap_or(999_999);
                    out.push((syms[i].clone(), s, e));
                }
            }
            Ok(())
        })?;
        Ok(out)
    }

    pub fn read_securities_master(&self) -> Result<Vec<SecurityInfo>> {
        let path = self.p("reference/securities_master.parquet");
        let mut out = Vec::new();
        for_each_batch(&path, |b| {
            let syms = str_col(b, "symbol")?;
            let has_list = b.column_by_name("list_date").is_some();
            let has_delist = b.column_by_name("delist_date").is_some();
            let list = if has_list {
                date_col(b, "list_date")?
            } else {
                vec![None; b.num_rows()]
            };
            let delist = if has_delist {
                date_col(b, "delist_date")?
            } else {
                vec![None; b.num_rows()]
            };
            for i in 0..b.num_rows() {
                out.push(SecurityInfo {
                    symbol: syms[i].clone(),
                    list_date: list[i],
                    delist_date: delist[i],
                });
            }
            Ok(())
        })?;
        Ok(out)
    }

    pub fn read_adj_factors_year(&self, year: i32) -> Result<Vec<(String, Date, f64)>> {
        let path = self.p(&format!("stock/adj_factor/{year}.parquet"));
        let mut out = Vec::new();
        for_each_batch(&path, |b| {
            let syms = str_col(b, "symbol")?;
            let dates = date_col(b, "date")?;
            let f = f64_col(b, "adj_factor")?;
            for i in 0..b.num_rows() {
                if let Some(d) = dates[i] {
                    if let Some(norm) = normalize_adj_symbol(&syms[i]) {
                        if f[i].is_finite() && f[i] > 0.0 {
                            out.push((norm, d, f[i]));
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(out)
    }
}
