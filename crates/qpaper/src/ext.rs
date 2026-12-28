//! 扩展数据读取（B_all5 多因子 / 可转债低价需要）：直接读原始 Parquet，不进核心 DuckDB 缓存。
//!
//! - `ext_data/fin/fin_quarterly.parquet`：季度财务（PIT：`notice_date` 次一交易日才可用）
//! - `reference/share_capital_daily/<YYYY>.parquet`：`total_mv`、`turnover_rate_f`
//! - `reference/chip_distribution_daily/<YYYY>.parquet`：`weight_avg`（筹码平均成本）
//!
//! 只做「列裁剪 + 行转结构 + 按代码索引」，因子合成在 [`crate::screen`] 里完成。

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use arrow_array::{
    Array, Date32Array, Float64Array, Int32Array, Int64Array, LargeStringArray, RecordBatch,
    StringArray, TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use qcore::{civil_from_days, parse_date, ts_to_date, Date};
use qengine::MarketData;

/// 季度财务一行（`SECURITY_CODE` 6 位代码；`notice_date` 缺失的行直接丢弃）。
#[derive(Clone, Copy, Debug)]
pub struct FinRec {
    pub report_date: Date,
    pub notice_date: Date,
    pub eps: f64,
    pub bps: f64,
    pub netprofit: f64,
}

impl FinRec {
    /// (年, 季) —— 由报告期日期推导，如 2024-09-30 → (2024, 3)。
    pub fn year_quarter(&self) -> (i32, u32) {
        let (y, m, _) = civil_from_days(self.report_date);
        (y, (m - 1) / 3 + 1)
    }
}

/// 每日市值 / 换手率一行。
#[derive(Clone, Copy, Debug, Default)]
pub struct CapDay {
    pub total_mv: f64,
    pub turnover: f64,
}

/// 某个交易日 `date` 已公告（`notice_date < date`）的最近一期财务快照。
#[derive(Clone, Copy, Debug)]
pub struct FinSnapshot {
    pub ttm_eps: Option<f64>,
    pub bps: f64,
    pub netprofit: f64,
    pub report_date: Date,
}

/// 按代码索引的扩展数据（只保留行情里出现过的标的、载入区间内的日期）。
#[derive(Default)]
pub struct ExtData {
    /// 6 位代码 → 按 (report_date, notice_date) 升序的财务记录（同报告期多次披露都保留，取数时按公告时点筛）。
    pub fin: HashMap<String, Vec<FinRec>>,
    /// 行情库代码（如 `000001.XSHE`）→ 按日期升序的每日市值/换手。
    pub cap: HashMap<String, Vec<(Date, CapDay)>>,
    /// 行情库代码 → 按日期升序的筹码平均成本 `weight_avg`。
    pub chip: HashMap<String, Vec<(Date, f64)>>,
}

impl ExtData {
    /// 载入 `[from, to]` 内、且属于 `md` 已有标的的扩展数据。缺失的年度文件/目录跳过（对应因子为 NaN）。
    pub fn load(store: &qdata::Store, md: &MarketData, from: Date, to: Date) -> Result<ExtData> {
        let root = &store.root;
        let mut out = ExtData::default();

        // 1) 季度财务：保留 to 之前（含当天公告）的行即可
        let fin_path = root.join("ext_data").join("fin").join("fin_quarterly.parquet");
        if fin_path.is_file() {
            let mut by_code: HashMap<String, Vec<FinRec>> = HashMap::new();
            for_each_batch(&fin_path, |b| {
                let code = text_col(b, "SECURITY_CODE")?;
                let rd = date_col(b, "REPORTDATE")?;
                let nd = date_col(b, "NOTICE_DATE")?;
                let eps = f64_col(b, "BASIC_EPS")?;
                let bps = f64_col(b, "BPS")?;
                let np = f64_col(b, "PARENT_NETPROFIT")?;
                for i in 0..b.num_rows() {
                    let (Some(r), Some(n)) = (rd[i], nd[i]) else {
                        continue;
                    };
                    if n > to {
                        continue;
                    }
                    by_code.entry(code[i].trim().to_string()).or_default().push(FinRec {
                        report_date: r,
                        notice_date: n,
                        eps: eps[i],
                        bps: bps[i],
                        netprofit: np[i],
                    });
                }
                Ok(())
            })?;
            for (c, mut v) in by_code {
                v.sort_by(|a, b| {
                    a.report_date
                        .cmp(&b.report_date)
                        .then(a.notice_date.cmp(&b.notice_date))
                });
                out.fin.insert(c, v);
            }
        }

        // 2) 每日市值/换手、筹码平均成本：按年度文件读，只留区间内且 md 里有的标的
        let (y0, _, _) = civil_from_days(from);
        let (y1, _, _) = civil_from_days(to);
        let cap_dir = root.join("reference").join("share_capital_daily");
        let chip_dir = root.join("reference").join("chip_distribution_daily");
        for y in y0..=y1 {
            let p = cap_dir.join(format!("{y}.parquet"));
            if p.is_file() {
                for_each_batch(&p, |b| {
                    let sym = text_col(b, "symbol")?;
                    let date = date_col(b, "date")?;
                    let mv = f64_col(b, "total_mv")?;
                    let turn = f64_col(b, "turnover_rate_f")?;
                    for i in 0..b.num_rows() {
                        let Some(d) = date[i] else { continue };
                        if d < from || d > to {
                            continue;
                        }
                        let s = sym[i].trim();
                        if !md.symbol_id.contains_key(s) {
                            continue;
                        }
                        out.cap.entry(s.to_string()).or_default().push((
                            d,
                            CapDay {
                                total_mv: mv[i],
                                turnover: turn[i],
                            },
                        ));
                    }
                    Ok(())
                })?;
            }
            let p = chip_dir.join(format!("{y}.parquet"));
            if p.is_file() {
                for_each_batch(&p, |b| {
                    let sym = text_col(b, "symbol")?;
                    let date = date_col(b, "date")?;
                    let w = f64_col(b, "weight_avg")?;
                    for i in 0..b.num_rows() {
                        let Some(d) = date[i] else { continue };
                        if d < from || d > to {
                            continue;
                        }
                        let s = sym[i].trim();
                        if !md.symbol_id.contains_key(s) {
                            continue;
                        }
                        if !w[i].is_finite() || w[i] <= 0.0 {
                            continue;
                        }
                        out.chip
                            .entry(s.to_string())
                            .or_default()
                            .push((d, w[i]));
                    }
                    Ok(())
                })?;
            }
        }
        for v in out.cap.values_mut() {
            v.sort_by_key(|x| x.0);
            v.dedup_by_key(|x| x.0);
        }
        for v in out.chip.values_mut() {
            v.sort_by_key(|x| x.0);
            v.dedup_by_key(|x| x.0);
        }
        Ok(out)
    }

    /// 某日市值/换手。
    pub fn cap_at(&self, sym: &str, date: Date) -> Option<CapDay> {
        let v = self.cap.get(sym)?;
        v.binary_search_by_key(&date, |x| x.0)
            .ok()
            .map(|i| v[i].1)
    }

    /// 过去 n 个可用交易日的平均换手率（取 `<= date` 的最后 n 条；不足 n 条返回 None）。
    pub fn mean_turnover(&self, sym: &str, date: Date, n: usize) -> Option<f64> {
        let v = self.cap.get(sym)?;
        let hi = v.partition_point(|x| x.0 <= date);
        if hi < n || n == 0 {
            return None;
        }
        let sl = &v[hi - n..hi];
        let mut s = 0.0;
        for (_, c) in sl {
            if !c.turnover.is_finite() {
                return None;
            }
            s += c.turnover;
        }
        Some(s / n as f64)
    }

    /// 某日筹码平均成本（当日直取，不 ffill，与 study_b `chip_dev` 口径一致）。
    pub fn chip_at(&self, sym: &str, date: Date) -> Option<f64> {
        let v = self.chip.get(sym)?;
        v.binary_search_by_key(&date, |x| x.0).ok().map(|i| v[i].1)
    }

    /// PIT 财务快照：只使用 `notice_date < date` 的记录，取 `(report_date, notice_date)` 最大的一条；
    /// TTM EPS 口径同 research/factors.py：Q4 直接用当年 EPS；Q1~Q3 = 本期 + 去年 Q4 − 去年同期（去年 Q4 缺失时退化为 本期 + 去年 Q4）。
    pub fn fin_as_of(&self, code6: &str, date: Date) -> Option<FinSnapshot> {
        let v = self.fin.get(code6)?;
        let latest = v
            .iter()
            .filter(|r| r.notice_date < date)
            .max_by_key(|r| (r.report_date, r.notice_date))?;
        let (y, q) = latest.year_quarter();
        let ttm = if q == 4 {
            Some(latest.eps)
        } else {
            let find = |yy: i32, qq: u32| -> Option<f64> {
                v.iter()
                    .filter(|r| r.notice_date < date)
                    .filter(|r| r.year_quarter() == (yy, qq))
                    .max_by_key(|r| r.notice_date)
                    .map(|r| r.eps)
            };
            match (find(y - 1, 4), find(y - 1, q)) {
                (Some(p4), Some(ps)) => Some(latest.eps + p4 - ps),
                (Some(p4), None) => Some(latest.eps + p4),
                (None, _) => None,
            }
        }
        .filter(|x| x.is_finite());
        Some(FinSnapshot {
            ttm_eps: ttm,
            bps: latest.bps,
            netprofit: latest.netprofit,
            report_date: latest.report_date,
        })
    }
}

// ==================== Parquet 列读取（自包含，避免依赖 qdata 内部辅助） ====================

fn for_each_batch(path: &Path, mut f: impl FnMut(&RecordBatch) -> Result<()>) -> Result<()> {
    let file = File::open(path).with_context(|| format!("无法打开 {}", path.display()))?;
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

fn col<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a arrow_array::ArrayRef> {
    batch
        .column_by_name(name)
        .ok_or_else(|| anyhow!("缺少列 {name}"))
}

fn text_col(batch: &RecordBatch, name: &str) -> Result<Vec<String>> {
    let c = col(batch, name)?;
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
    Err(anyhow!("列 {name} 不是字符串类型: {:?}", c.data_type()))
}

fn f64_col(batch: &RecordBatch, name: &str) -> Result<Vec<f64>> {
    let c = col(batch, name)?;
    let n = batch.num_rows();
    if let Some(a) = c.as_any().downcast_ref::<Float64Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { f64::NAN } else { a.value(i) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<arrow_array::Float32Array>() {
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
    Err(anyhow!("列 {name} 不是数值类型: {:?}", c.data_type()))
}

fn date_col(batch: &RecordBatch, name: &str) -> Result<Vec<Option<Date>>> {
    let c = col(batch, name)?;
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
    if let Some(a) = c.as_any().downcast_ref::<Date32Array>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { Some(a.value(i)) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<StringArray>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { parse_date_str(a.value(i)) })
            .collect());
    }
    if let Some(a) = c.as_any().downcast_ref::<LargeStringArray>() {
        return Ok((0..n)
            .map(|i| if a.is_null(i) { None } else { parse_date_str(a.value(i)) })
            .collect());
    }
    Err(anyhow!("列 {name} 不是日期类型: {:?}", c.data_type()))
}

fn parse_date_str(s: &str) -> Option<Date> {
    let t = s.trim();
    if t.len() >= 10 {
        parse_date(&t[..10])
    } else {
        None
    }
}
