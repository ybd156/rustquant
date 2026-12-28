//! 扩展数据读取（不进入核心 DuckDB 缓存，直接读原始 Parquet）：
//! - `ext_data/fin/fin_quarterly.parquet`：季度财务（PIT 用 notice_date）
//! - `reference/share_capital_daily/<YYYY>.parquet`：总市值 + 自由流通换手率
//! - `reference/chip_distribution_daily/<YYYY>.parquet`：筹码平均成本 weight_avg
//! - `ext_data/cb/cb_daily_panel.parquet`：可转债日线面板
//!
//! 只做「列裁剪 + 行转结构」，不做任何因子合成/前视处理（口径在 qengine 里）。

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use arrow_array::{
    Array, Date32Array, Float64Array, Int32Array, Int64Array, LargeStringArray, StringArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use qcore::{parse_date, ts_to_date, Date};

use crate::Store;

/// 季度财务一行（code 为 6 位代码）。
#[derive(Clone, Debug)]
pub struct FinQuarter {
    pub code: String,
    pub report_date: Date,
    pub notice_date: Option<Date>,
    pub basic_eps: f64,
    pub bps: f64,
    pub parent_netprofit: f64,
}

/// 市值/换手一行（symbol 为行情库格式，如 000001.XSHE）。
#[derive(Clone, Debug)]
pub struct CapRow {
    pub symbol: String,
    pub date: Date,
    pub total_mv: f64,
    pub turnover_rate_f: f64,
}

/// 筹码分布一行。
#[derive(Clone, Debug)]
pub struct ChipRow {
    pub symbol: String,
    pub date: Date,
    pub weight_avg: f64,
}

/// 可转债日线一行（code 为 6 位转债代码）。
#[derive(Clone, Debug)]
pub struct CbBar {
    pub date: Date,
    pub code: String,
    pub open: f64,
    pub close: f64,
    pub volume: f64,
}

fn ts_date_col(batch: &arrow_array::RecordBatch, name: &str) -> Result<Vec<Option<Date>>> {
    let c = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<TimestampNanosecondArray>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    Some(ts_to_date(a.value(i) / 1_000_000))
                }
            })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<TimestampMicrosecondArray>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    Some(ts_to_date(a.value(i) / 1_000))
                }
            })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<TimestampMillisecondArray>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    Some(ts_to_date(a.value(i)))
                }
            })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<LargeStringArray>() {
        return Ok((0..n)
            .map(|i| {
                if a.is_null(i) {
                    None
                } else {
                    parse_date_str(a.value(i))
                }
            })
            .collect());
    }
    // date32 / int32 / int64 / utf8
    crate::date_col(batch, name)
}

/// 字符串列：支持 Utf8 / LargeUtf8 / 字典编码。
fn text_col(batch: &arrow_array::RecordBatch, name: &str) -> Result<Vec<String>> {
    let c = batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<LargeStringArray>() {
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
    crate::str_col(batch, name)
}

fn list_years(dir: &Path) -> Vec<i32> {
    let mut years = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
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

/// `ext_data/fin/fin_quarterly.parquet`：季度财务全量（缺 notice_date 的行保留，由调用方过滤）。
pub fn read_fin_quarterly(store: &Store) -> Result<Vec<FinQuarter>> {
    let path = store.p("ext_data/fin/fin_quarterly.parquet");
    if !path.is_file() {
        return Err(anyhow!("缺少 {}", path.display()));
    }
    let mut out: Vec<FinQuarter> = Vec::new();
    for_each_batch(&path, |b| {
        let code = text_col(b, "SECURITY_CODE")?;
        let report = ts_date_col(b, "REPORTDATE")?;
        let notice = ts_date_col(b, "NOTICE_DATE")?;
        let eps = crate::f64_col(b, "BASIC_EPS")?;
        let bps = crate::f64_col(b, "BPS")?;
        let np = crate::f64_col(b, "PARENT_NETPROFIT")?;
        for i in 0..b.num_rows() {
            let Some(rd) = report[i] else { continue };
            out.push(FinQuarter {
                code: code[i].trim().to_string(),
                report_date: rd,
                notice_date: notice[i],
                basic_eps: eps[i],
                bps: bps[i],
                parent_netprofit: np[i],
            });
        }
        Ok(())
    })?;
    Ok(out)
}

/// 可用年份（`reference/share_capital_daily`）。
pub fn cap_years(store: &Store) -> Vec<i32> {
    list_years(&store.p("reference/share_capital_daily"))
}

/// 可用年份（`reference/chip_distribution_daily`）。
pub fn chip_years(store: &Store) -> Vec<i32> {
    list_years(&store.p("reference/chip_distribution_daily"))
}

/// `reference/share_capital_daily/<YYYY>.parquet`：symbol, date, total_mv, turnover_rate_f。
pub fn read_cap_year(store: &Store, year: i32) -> Result<Vec<CapRow>> {
    let path = store.p(&format!("reference/share_capital_daily/{year}.parquet"));
    if !path.is_file() {
        return Err(anyhow!("缺少 {}", path.display()));
    }
    let mut out: Vec<CapRow> = Vec::new();
    for_each_batch(&path, |b| {
        let sym = text_col(b, "symbol")?;
        let date = ts_date_col(b, "date")?;
        let mv = crate::f64_col(b, "total_mv")?;
        let turn = crate::f64_col(b, "turnover_rate_f")?;
        for i in 0..b.num_rows() {
            let Some(d) = date[i] else { continue };
            out.push(CapRow {
                symbol: sym[i].trim().to_string(),
                date: d,
                total_mv: mv[i],
                turnover_rate_f: turn[i],
            });
        }
        Ok(())
    })?;
    Ok(out)
}

/// `reference/chip_distribution_daily/<YYYY>.parquet`：symbol, date, weight_avg。
pub fn read_chip_year(store: &Store, year: i32) -> Result<Vec<ChipRow>> {
    let path = store.p(&format!("reference/chip_distribution_daily/{year}.parquet"));
    if !path.is_file() {
        return Err(anyhow!("缺少 {}", path.display()));
    }
    let mut out: Vec<ChipRow> = Vec::new();
    for_each_batch(&path, |b| {
        let sym = text_col(b, "symbol")?;
        let date = ts_date_col(b, "date")?;
        let w = crate::f64_col(b, "weight_avg")?;
        for i in 0..b.num_rows() {
            let Some(d) = date[i] else { continue };
            out.push(ChipRow {
                symbol: sym[i].trim().to_string(),
                date: d,
                weight_avg: w[i],
            });
        }
        Ok(())
    })?;
    Ok(out)
}

/// `ext_data/cb/cb_daily_panel.parquet`：可转债日线（date 为纳秒时间戳）。
pub fn read_cb_daily(store: &Store) -> Result<Vec<CbBar>> {
    let path = store.p("ext_data/cb/cb_daily_panel.parquet");
    if !path.is_file() {
        return Err(anyhow!("缺少 {}", path.display()));
    }
    let mut out: Vec<CbBar> = Vec::new();
    for_each_batch(&path, |b| {
        let code = text_col(b, "code")?;
        let date = ts_date_col(b, "date")?;
        let open = crate::f64_col(b, "open")?;
        let close = crate::f64_col(b, "close")?;
        let volume = crate::f64_col(b, "volume")?;
        for i in 0..b.num_rows() {
            let Some(d) = date[i] else { continue };
            out.push(CbBar {
                date: d,
                code: code[i].trim().to_string(),
                open: open[i],
                close: close[i],
                volume: volume[i],
            });
        }
        Ok(())
    })?;
    Ok(out)
}

fn for_each_batch(path: &Path, mut f: impl FnMut(&arrow_array::RecordBatch) -> Result<()>) -> Result<()> {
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

// 供编译器检查：这些类型在 date helper 的 downcast 里使用。
#[allow(dead_code)]
fn _assert_types() {
    fn _f(_: Option<&Date32Array>, _: Option<&Float64Array>, _: Option<&Int32Array>, _: Option<&Int64Array>, _: Option<&StringArray>) {}
}

/// 解析 "YYYY-MM-DD" 或带时间后缀的 "YYYY-MM-DD 00:00:00"。
fn parse_date_str(s: &str) -> Option<Date> {
    let t = s.trim();
    if t.len() >= 10 {
        parse_date(&t[..10])
    } else {
        None
    }
}
