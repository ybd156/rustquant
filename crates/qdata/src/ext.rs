//! 扩展数据读取（DB 优先：分片库新鲜时直接从分片表读取；库不可用或缺少对应数据集时回退只读原始 Parquet）：
//! - `ext_data/fin/fin_quarterly.parquet`：季度财务（PIT 用 notice_date）
//! - `reference/share_capital_daily/<YYYY>.parquet`：总市值 + 自由流通换手率
//! - `reference/chip_distribution_daily/<YYYY>.parquet`：筹码平均成本 weight_avg
//! - `ext_data/cb/cb_daily_panel.parquet`：可转债日线面板
//!
//! 只做「列裁剪 + 行转结构」，不做任何因子合成/前视处理（口径在 qengine 里）。

// ==================== 扩展数据读取（因子/回测用，qengine::strategy_b 调用） ====================
//!
//! 目录约定（root = `行情/quant_data_v2`，由 Rust `qupstream ext` 写入，全部为 parquet）：
//! - `ext_data/cb/cb_daily_panel.parquet`：date(TIMESTAMP_NS), code, conv_value, premium, transfer_price, dual_low, ...
//! - `ext_data/cb/cb_list.parquet`：可转债列表（SECURITY_CODE, TRANSFER_PRICE, ...）
//! - `ext_data/cb/cb_terms.parquet`：可转债条款快照（zcode, asof_date, redeem_status, redeem_notice_date, put_status, adjust_upcoming_date, ...）
//! - `ext_data/cb/cb_adjust_logs.parquet`：下修历史（zcode, meeting_date, prev_transfer_price, new_transfer_price, effective_date, ...）
//! - `ext_data/lhb/lhb_detail_<YYYY>.parquet`：TRADE_DATE, SECURITY_CODE, ...（机构 lhb_org_*、席位 lhb_seat_* 同目录）
//! - `ext_data/moneyflow/mf_daily_<YYYY>.parquet`：date, code, symbol, netamount, ...
//! - `ext_data/northbound/north_deal_<YYYY>.parquet`：date, mutual_type, net_deal_amt, ...
//! - `ext_data/northbound/north_hold_<YYYY>Qq.parquet`：date, code, hold_market_cap, ...（季度快照）
//! - `ext_data/attention/em_pop_<YYYYMMDD>.parquet` / `ths_hot_<YYYYMMDD>.parquet`：date, rank, code, ...
//!
//! 扫描方式：`scan_ext_freshness(root)` 内部 DB 优先（`scan_ext_freshness_for(store)`，分片库新鲜时直接从
//! `cb_valuation`/`cb_terms`/`lhb_detail`/`moneyflow`/`northbound`/`attention_pop` 等分片表聚合，DB-only 下缺
//! 数据集给出占位说明、不报错）；库不可用或缺少对应数据集时回退：只投影读取原始 parquet 的「日期列」
//! （可转债面板另加 conv_value 非空过滤），统计各数据源的最新日期、最新一日条数与累计条数。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use arrow_array::{
    Array, Date32Array, Date64Array, Float64Array, Int32Array, Int64Array, LargeStringArray,
    StringArray, TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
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

/// DB 优先：分片库存在且与原始数据一致时返回只读连接（不一致/缺失/被锁时 `None`，调用方回退 Parquet）。
fn db_fresh(store: &Store) -> Option<crate::db::Db> {
    crate::db::Db::open_fresh_readonly(&store.db_dir(), store)
}

fn fin_from_db(r: crate::db::FinQuarterRow) -> FinQuarter {
    FinQuarter {
        code: r.code,
        report_date: r.report_date,
        notice_date: r.notice_date,
        basic_eps: r.basic_eps,
        bps: r.bps,
        parent_netprofit: r.parent_netprofit,
    }
}

/// `ext_data/fin/fin_quarterly.parquet`：季度财务全量（缺 notice_date 的行保留，由调用方过滤）。
/// DB 优先（`fin_quarterly` 分片），回退 Parquet。
pub fn read_fin_quarterly(store: &Store) -> Result<Vec<FinQuarter>> {
    if let Some(db) = db_fresh(store) {
        if db.has_dataset("fin_quarterly") {
            if let Ok(rows) = db.read_fin_quarterly() {
                if !rows.is_empty() {
                    return Ok(rows.into_iter().map(fin_from_db).collect());
                }
            }
        }
    }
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
/// DB 优先（`mv` 分片），回退 `reference/share_capital_daily` 目录。
pub fn cap_years(store: &Store) -> Vec<i32> {
    if let Some(db) = db_fresh(store) {
        let ys = db.shard_years("mv");
        if !ys.is_empty() {
            return ys;
        }
    }
    list_years(&store.p("reference/share_capital_daily"))
}

/// 可用年份（`reference/chip_distribution_daily`）。
/// DB 优先（`chip` 分片），回退 `reference/chip_distribution_daily` 目录。
pub fn chip_years(store: &Store) -> Vec<i32> {
    if let Some(db) = db_fresh(store) {
        let ys = db.shard_years("chip");
        if !ys.is_empty() {
            return ys;
        }
    }
    list_years(&store.p("reference/chip_distribution_daily"))
}

/// `reference/share_capital_daily/<YYYY>.parquet`：symbol, date, total_mv, turnover_rate_f。
/// DB 优先（`mv__{year}` 分片），回退 Parquet。
pub fn read_cap_year(store: &Store, year: i32) -> Result<Vec<CapRow>> {
    if let Some(db) = db_fresh(store) {
        if db.has_dataset("mv") {
            if let Ok(rows) = db.read_cap_year(year) {
                if !rows.is_empty() {
                    return Ok(rows
                        .into_iter()
                        .map(|(symbol, date, total_mv, turnover_rate_f)| CapRow {
                            symbol,
                            date,
                            total_mv,
                            turnover_rate_f,
                        })
                        .collect());
                }
            }
        }
    }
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
/// DB 优先（`chip__{year}` 分片），回退 Parquet。
pub fn read_chip_year(store: &Store, year: i32) -> Result<Vec<ChipRow>> {
    if let Some(db) = db_fresh(store) {
        if db.has_dataset("chip") {
            if let Ok(rows) = db.read_chip_year(year) {
                if !rows.is_empty() {
                    return Ok(rows
                        .into_iter()
                        .map(|(symbol, date, weight_avg)| ChipRow {
                            symbol,
                            date,
                            weight_avg,
                        })
                        .collect());
                }
            }
        }
    }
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
/// DB 优先（`cb_valuation` 分片），回退 Parquet。
pub fn read_cb_daily(store: &Store) -> Result<Vec<CbBar>> {
    if let Some(db) = db_fresh(store) {
        if db.has_dataset("cb_valuation") {
            if let Ok(rows) = db.read_cb_daily() {
                if !rows.is_empty() {
                    return Ok(rows
                        .into_iter()
                        .map(|r| CbBar {
                            date: r.date,
                            code: r.code,
                            open: r.open,
                            close: r.close,
                            volume: r.volume,
                        })
                        .collect());
                }
            }
        }
    }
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


// ==================== 扩展数据源新鲜度扫描（qdesk 数据管理页 / qcli data ext 调用） ====================

/// 单个扩展数据源的新鲜度摘要。
#[derive(Clone, Debug)]
pub struct ExtFreshness {
    /// 与 `qupstream ext --what` 取值一致：`cb` / `lhb` / `moneyflow` / `north` / `attention`。
    pub key: &'static str,
    /// 界面显示名。
    pub label: &'static str,
    /// 最新数据日期（`YYYY-MM-DD`）；未采集为 `None`。
    pub latest_date: Option<String>,
    /// 最早数据日期（`YYYY-MM-DD`）。
    pub first_date: Option<String>,
    /// 最新一日的条数。
    pub latest_rows: u64,
    /// 累计条数（按「日期列非空 + 可选过滤列非空」口径）。
    pub total_rows: u64,
    /// 实际读取成功的 parquet 文件数。
    pub files: usize,
    /// 补充说明（覆盖区间、快照日期等）。
    pub note: String,
    /// 读取失败的文件/原因（有错不影响其它文件统计）。
    pub error: Option<String>,
}

/// 人类可读的条数：12345 → `1.2万`，123456789 → `1.23亿`。
pub fn fmt_count(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.2}亿", n as f64 / 100_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

/// 扫描 `root/ext_data` 下六类扩展数据源的新鲜度（固定顺序：cb、cb_terms、lhb、moneyflow、north、attention）。
///
/// DB 优先：分片库新鲜时直接从分片表聚合（不读原始 Parquet，DB 自足模式可用）；
/// 库不可用或缺少对应数据集时才回退 `root/ext_data/*.parquet` 扫描。
/// 分片库目录取 `Store::new(root)` 的默认目录（`RUSTQUANT_DB` 或 `.cache/db`）；
/// 需要显式 `--db` 路径时用 [`scan_ext_freshness_for`]。
pub fn scan_ext_freshness(root: &Path) -> Vec<ExtFreshness> {
    scan_ext_freshness_for(&Store::new(root))
}

/// 同 [`scan_ext_freshness`]，但使用给定 `Store` 的数据根与分片库目录（`--db` 覆盖优先）。
pub fn scan_ext_freshness_for(store: &Store) -> Vec<ExtFreshness> {
    let db = db_fresh(store);
    let db_only = store.is_db_only();
    let ext = store.root.join("ext_data");
    let pick = |key: &'static str,
                label: &'static str,
                dataset: &'static str,
                db_res: Option<ExtFreshness>,
                raw: fn(&Path) -> ExtFreshness|
     -> ExtFreshness {
        match db_res {
            Some(f) => f,
            None if db_only => missing_db(key, label, dataset),
            None => raw(&ext),
        }
    };
    let cb_db = db.as_ref().and_then(|d| scan_cb_db(d, &store.root));
    let cb_terms_db = db.as_ref().and_then(scan_cb_terms_db);
    let lhb_db = db.as_ref().and_then(scan_lhb_db);
    let mf_db = db.as_ref().and_then(scan_moneyflow_db);
    let north_db = db.as_ref().and_then(scan_north_db);
    let att_db = db.as_ref().and_then(scan_attention_db);
    vec![
        pick("cb", "可转债估值", "cb_valuation", cb_db, scan_cb),
        pick("cb_terms", "可转债条款", "cb_terms", cb_terms_db, scan_cb_terms),
        pick("lhb", "龙虎榜", "lhb_detail", lhb_db, scan_lhb),
        pick("moneyflow", "资金流", "moneyflow", mf_db, scan_moneyflow),
        pick("north", "北向资金", "northbound", north_db, scan_north),
        pick("attention", "关注度榜单", "attention_pop", att_db, scan_attention),
    ]
}

/// DB 自足模式且分片库缺少该数据集时的占位结果。
fn missing_db(key: &'static str, label: &'static str, dataset: &str) -> ExtFreshness {
    ExtFreshness {
        key,
        label,
        latest_date: None,
        first_date: None,
        latest_rows: 0,
        total_rows: 0,
        files: 0,
        note: format!("未采集（分片库无 {dataset} 数据集）"),
        error: None,
    }
}

/// 从分片库聚合某数据集的日期分布：返回 `(DateTally, 成功分片数, 错误列表)`。
fn db_tally(
    db: &crate::db::Db,
    dataset: &str,
    date_col: &str,
    require_non_null: Option<&str>,
) -> (DateTally, usize, Vec<String>) {
    match db.dataset_date_tally(dataset, date_col, require_non_null) {
        Ok((counts, ok, errs)) => {
            let mut tally = DateTally::default();
            for (k, v) in counts {
                *tally.counts.entry(k).or_insert(0) += v;
            }
            (tally, ok, errs)
        }
        Err(e) => (DateTally::default(), 0, vec![format!("{dataset}: {e}")]),
    }
}

/// 分片库中该数据集对应的源文件数（`source_files` 登记数，缺省退回分片数）。
fn db_files(db: &crate::db::Db, dataset: &str) -> usize {
    let n = db.dataset_source_files(dataset);
    if n > 0 {
        n
    } else {
        db.dataset_shards(dataset)
    }
}

fn db_tally_result(
    key: &'static str,
    label: &'static str,
    dataset: &str,
    what: &str,
    tally: DateTally,
    ok: usize,
    errs: Vec<String>,
) -> ExtFreshness {
    if ok == 0 {
        return ExtFreshness {
            key,
            label,
            latest_date: None,
            first_date: None,
            latest_rows: 0,
            total_rows: 0,
            files: 0,
            note: format!("无可解析数据（分片库 {dataset}）"),
            error: join_errs(&errs),
        };
    }
    let _ = what;
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    ExtFreshness {
        key,
        label,
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: ok,
        note: String::new(),
        error: join_errs(&errs),
    }
}

fn scan_cb_db(db: &crate::db::Db, root: &Path) -> Option<ExtFreshness> {
    if !db.has_dataset("cb_valuation") {
        return None;
    }
    let (tally, ok, errs) = db_tally(db, "cb_valuation", "date", Some("conv_value"));
    let days = tally.days();
    let mut f = db_tally_result(
        "cb",
        "可转债估值",
        "cb_valuation",
        "cb/cb_daily_panel.parquet",
        tally,
        ok,
        errs,
    );
    if ok == 0 {
        return Some(f);
    }
    f.files = if ok > 0 { db_files(db, "cb_valuation") } else { 0 };
    f.note = format!("conv_value 非空行 · 覆盖 {days} 个交易日");
    // 原始 cb_list 未入分片库：原始文件存在时仍补充条数说明（DB 自足模式省略）。
    let cb_list = root.join("ext_data/cb/cb_list.parquet");
    if let Some(n) = parquet_rows(&cb_list) {
        f.note.push_str(&format!(" · cb_list {n} 条"));
    }
    Some(f)
}

fn scan_cb_terms_db(db: &crate::db::Db) -> Option<ExtFreshness> {
    if !db.has_dataset("cb_terms") {
        return None;
    }
    let (tally, ok, errs) = db_tally(db, "cb_terms", "asof_date", None);
    let days = tally.days();
    let mut f = db_tally_result(
        "cb_terms",
        "可转债条款",
        "cb_terms",
        "cb/cb_terms.parquet",
        tally,
        ok,
        errs,
    );
    if ok == 0 {
        return Some(f);
    }
    f.files = if ok > 0 { db_files(db, "cb_terms") } else { 0 };
    f.note = format!("条款快照 as-of asof_date（{days} 个快照日）");
    if db.has_dataset("cb_adjust_logs") {
        let n = db.dataset_rows("cb_adjust_logs");
        f.note.push_str(&format!(" · 下修历史 {n} 条"));
    }
    Some(f)
}

fn scan_lhb_db(db: &crate::db::Db) -> Option<ExtFreshness> {
    if !db.has_dataset("lhb_detail") {
        return None;
    }
    let (tally, ok, errs) = db_tally(db, "lhb_detail", "TRADE_DATE", None);
    let days = tally.days();
    let org_rows = db.dataset_rows("lhb_org");
    let seat_rows = db.dataset_rows("lhb_seat");
    let mut f = db_tally_result(
        "lhb",
        "龙虎榜",
        "lhb_detail",
        "lhb/lhb_detail_*.parquet",
        tally,
        ok,
        errs,
    );
    if ok == 0 {
        return Some(f);
    }
    f.files = if ok > 0 { db_files(db, "lhb_detail") } else { 0 };
    f.note = format!("{days} 个交易日 · 机构明细 {org_rows} 行 · 席位明细 {seat_rows} 行");
    Some(f)
}

fn scan_moneyflow_db(db: &crate::db::Db) -> Option<ExtFreshness> {
    if !db.has_dataset("moneyflow") {
        return None;
    }
    let (tally, ok, errs) = db_tally(db, "moneyflow", "date", None);
    let days = tally.days();
    let mut f = db_tally_result(
        "moneyflow",
        "资金流",
        "moneyflow",
        "moneyflow/mf_daily_*.parquet",
        tally,
        ok,
        errs,
    );
    if ok == 0 {
        return Some(f);
    }
    f.files = if ok > 0 { db_files(db, "moneyflow") } else { 0 };
    f.note = format!("{days} 个交易日 · 每股每日资金流");
    Some(f)
}

fn scan_north_db(db: &crate::db::Db) -> Option<ExtFreshness> {
    if !db.has_dataset("northbound") {
        return None;
    }
    let mut hold_note = String::new();
    if db.has_dataset("northbound_hold") {
        let (ht, hok, _) = db_tally(db, "northbound_hold", "date", None);
        if hok > 0 {
            if let Some((d, n)) = ht.latest() {
                hold_note = format!("持股快照 {d}（{n} 行）");
            }
        }
    }
    let (tally, ok, errs) = db_tally(db, "northbound", "date", None);
    let days = tally.days();
    let mut f = db_tally_result(
        "north",
        "北向资金",
        "northbound",
        "northbound/north_deal_*.parquet",
        tally,
        ok,
        errs,
    );
    if ok == 0 {
        return Some(f);
    }
    f.files = if ok > 0 { db_files(db, "northbound") } else { 0 };
    let mut note = format!("{days} 个交易日 · 沪深港通成交");
    if !hold_note.is_empty() {
        note.push_str(" · ");
        note.push_str(&hold_note);
    }
    f.note = note;
    Some(f)
}

fn scan_attention_db(db: &crate::db::Db) -> Option<ExtFreshness> {
    let has_pop = db.has_dataset("attention_pop");
    let has_hot = db.has_dataset("attention_hot");
    if !has_pop && !has_hot {
        return None;
    }
    let (pop, pop_ok, pop_errs) = if has_pop {
        db_tally(db, "attention_pop", "date", None)
    } else {
        (DateTally::default(), 0, Vec::new())
    };
    let (hot, hot_ok, hot_errs) = if has_hot {
        db_tally(db, "attention_hot", "date", None)
    } else {
        (DateTally::default(), 0, Vec::new())
    };
    if pop_ok == 0 && hot_ok == 0 {
        let mut errs = pop_errs;
        errs.extend(hot_errs);
        return Some(ExtFreshness {
            key: "attention",
            label: "关注度榜单",
            latest_date: None,
            first_date: None,
            latest_rows: 0,
            total_rows: 0,
            files: 0,
            note: "无可解析数据（分片库 attention_pop/attention_hot）".to_string(),
            error: join_errs(&errs),
        });
    }
    let pop_latest = pop.latest().map(|(d, _)| d.to_string());
    let hot_latest = hot.latest().map(|(d, _)| d.to_string());
    let mut tally = pop;
    tally.merge(hot);
    let mut errs = pop_errs;
    errs.extend(hot_errs);
    let note = format!(
        "东财人气榜 {} · 同花顺热榜 {} · 合计 {} 个交易日",
        pop_latest.as_deref().unwrap_or("未采集"),
        hot_latest.as_deref().unwrap_or("未采集"),
        tally.days()
    );
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    Some(ExtFreshness {
        key: "attention",
        label: "关注度榜单",
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: db_files(db, "attention_pop") + db_files(db, "attention_hot"),
        note,
        error: join_errs(&errs),
    })
}

// ==================== 通用 parquet 日期统计 ====================

/// 按日期累计条数（BTreeMap 键 `YYYY-MM-DD`，天然有序）。
#[derive(Default)]
struct DateTally {
    counts: BTreeMap<String, u64>,
}

impl DateTally {
    fn add(&mut self, d: &str) {
        *self.counts.entry(d.to_string()).or_insert(0) += 1;
    }

    fn merge(&mut self, other: DateTally) {
        for (k, v) in other.counts {
            *self.counts.entry(k).or_insert(0) += v;
        }
    }

    fn first(&self) -> Option<&str> {
        self.counts.keys().next().map(|s| s.as_str())
    }

    fn latest(&self) -> Option<(&str, u64)> {
        self.counts.iter().next_back().map(|(k, v)| (k.as_str(), *v))
    }

    fn total(&self) -> u64 {
        self.counts.values().sum()
    }

    fn days(&self) -> usize {
        self.counts.len()
    }
}

/// 列出 `dir` 下文件名以 `prefixes` 之一开头、扩展名为 `.parquet` 的文件（按文件名排序）。
fn parquet_files(dir: &Path, prefixes: &[&str]) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            p.extension()
                .map(|x| x.eq_ignore_ascii_case("parquet"))
                .unwrap_or(false)
        })
        .filter(|p| {
            let name = p
                .file_name()
                .map(|x| x.to_string_lossy().to_string())
                .unwrap_or_default();
            prefixes.iter().any(|pre| name.starts_with(pre))
        })
        .collect();
    out.sort();
    out
}

/// 读取一个 parquet 文件的「日期列」（可选再要求某列非空），按日期累计条数。
fn scan_parquet_dates(
    path: &Path,
    date_col: &str,
    require_non_null: Option<&str>,
) -> Result<DateTally, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let schema = builder.schema().clone();
    // 列名大小写不敏感匹配（龙虎榜是 TRADE_DATE，其余是 date）。
    let find = |name: &str| -> Option<(usize, String)> {
        schema
            .fields()
            .iter()
            .enumerate()
            .find(|(_, f)| f.name().eq_ignore_ascii_case(name))
            .map(|(i, f)| (i, f.name().to_string()))
    };
    let (date_idx, date_name) =
        find(date_col).ok_or_else(|| format!("{}: 缺少日期列 {date_col}", path.display()))?;
    let mut roots = vec![date_idx];
    let require_name = match require_non_null {
        Some(rc) => {
            let (i, n) = find(rc)
                .ok_or_else(|| format!("{}: 缺少过滤列 {rc}", path.display()))?;
            roots.push(i);
            Some(n)
        }
        None => None,
    };
    let mask = ProjectionMask::roots(builder.parquet_schema(), roots);
    let reader = builder
        .with_projection(mask)
        .build()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut tally = DateTally::default();
    for batch in reader {
        let batch = batch.map_err(|e| format!("{}: {e}", path.display()))?;
        let dates = batch
            .column_by_name(&date_name)
            .ok_or_else(|| format!("{}: 投影后缺少列 {date_name}", path.display()))?;
        let req = require_name
            .as_deref()
            .and_then(|n| batch.column_by_name(n));
        for i in 0..batch.num_rows() {
            if let Some(r) = req {
                if r.is_null(i) {
                    continue;
                }
            }
            if let Some(d) = date_str_at(dates.as_ref(), i) {
                tally.add(&d);
            }
        }
    }
    Ok(tally)
}

/// 取第 `i` 行的日期字符串（兼容 Date32 / Date64 / Timestamp(ms|us|ns) / Utf8 / LargeUtf8）。
fn date_str_at(col: &dyn Array, i: usize) -> Option<String> {
    if col.is_null(i) {
        return None;
    }
    let any = col.as_any();
    if let Some(a) = any.downcast_ref::<Date32Array>() {
        return Some(qcore::format_date(a.value(i)));
    }
    if let Some(a) = any.downcast_ref::<Date64Array>() {
        return Some(qcore::format_date(qcore::ts_to_date(a.value(i))));
    }
    if let Some(a) = any.downcast_ref::<TimestampMillisecondArray>() {
        return Some(qcore::format_date(qcore::ts_to_date(a.value(i))));
    }
    if let Some(a) = any.downcast_ref::<TimestampMicrosecondArray>() {
        return Some(qcore::format_date(qcore::ts_to_date(
            a.value(i).div_euclid(1_000),
        )));
    }
    if let Some(a) = any.downcast_ref::<TimestampNanosecondArray>() {
        return Some(qcore::format_date(qcore::ts_to_date(
            a.value(i).div_euclid(1_000_000),
        )));
    }
    if let Some(a) = any.downcast_ref::<StringArray>() {
        return norm_date_str(a.value(i));
    }
    if let Some(a) = any.downcast_ref::<LargeStringArray>() {
        return norm_date_str(a.value(i));
    }
    None
}

/// 把 `YYYY-MM-DD...` 或 `YYYYMMDD` 文本规整为 `YYYY-MM-DD`。
fn norm_date_str(s: &str) -> Option<String> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() >= 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[..4].iter().all(|c| c.is_ascii_digit())
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[8..10].iter().all(|c| c.is_ascii_digit())
    {
        return Some(s[..10].to_string());
    }
    if b.len() == 8 && b.iter().all(|c| c.is_ascii_digit()) {
        return Some(format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..8]));
    }
    None
}

/// 统计若干文件的日期列（`require_non_null` 给定时只统计该列非空的行）。
/// 返回 (累计, 成功文件数, 错误列表)。
fn tally_files(
    files: &[PathBuf],
    date_col: &str,
    require_non_null: Option<&str>,
) -> (DateTally, usize, Vec<String>) {
    let mut tally = DateTally::default();
    let mut ok = 0usize;
    let mut errs = Vec::new();
    for f in files {
        match scan_parquet_dates(f, date_col, require_non_null) {
            Ok(t) => {
                ok += 1;
                tally.merge(t);
            }
            Err(e) => errs.push(e),
        }
    }
    (tally, ok, errs)
}

/// parquet 文件的总行数（只读 footer 元数据，很快）。
fn parquet_rows(path: &Path) -> Option<u64> {
    let file = std::fs::File::open(path).ok()?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).ok()?;
    Some(builder.metadata().file_metadata().num_rows() as u64)
}

fn join_errs(errs: &[String]) -> Option<String> {
    if errs.is_empty() {
        return None;
    }
    let mut s = errs.join("；");
    if s.chars().count() > 240 {
        s = s.chars().take(240).collect::<String>() + "…";
    }
    Some(s)
}

fn missing(
    key: &'static str,
    label: &'static str,
    what: &str,
    files: &[PathBuf],
    errs: Vec<String>,
) -> ExtFreshness {
    let note = if files.is_empty() {
        format!("未采集（ext_data/{what} 不存在）")
    } else {
        format!("无可解析数据（ext_data/{what}）")
    };
    ExtFreshness {
        key,
        label,
        latest_date: None,
        first_date: None,
        latest_rows: 0,
        total_rows: 0,
        files: 0,
        note,
        error: join_errs(&errs),
    }
}

// ==================== 六类数据源 ====================

/// 可转债估值：cb_daily_panel.parquet 的 conv_value 非空行（date 为 TIMESTAMP_NS）。
fn scan_cb(ext: &Path) -> ExtFreshness {
    let panel = ext.join("cb").join("cb_daily_panel.parquet");
    if !panel.is_file() {
        return missing(
            "cb",
            "可转债估值",
            "cb/cb_daily_panel.parquet",
            &[],
            Vec::new(),
        );
    }
    let (tally, ok, errs) = tally_files(&[panel.clone()], "date", Some("conv_value"));
    if ok == 0 {
        return missing(
            "cb",
            "可转债估值",
            "cb/cb_daily_panel.parquet",
            &[panel],
            errs,
        );
    }
    let list_rows = parquet_rows(&ext.join("cb").join("cb_list.parquet"));
    let mut note = format!(
        "conv_value 非空行 · 覆盖 {} 个交易日",
        tally.days()
    );
    if let Some(n) = list_rows {
        note.push_str(&format!(" · cb_list {n} 条"));
    }
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    ExtFreshness {
        key: "cb",
        label: "可转债估值",
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: ok,
        note,
        error: join_errs(&errs),
    }
}

/// 可转债条款：cb_terms.parquet 的 asof_date（采集日快照，整表 as-of 该日）；下修历史 cb_adjust_logs.parquet 只计入说明。
fn scan_cb_terms(ext: &Path) -> ExtFreshness {
    let dir = ext.join("cb");
    let terms = dir.join("cb_terms.parquet");
    if !terms.is_file() {
        return missing(
            "cb_terms",
            "可转债条款",
            "cb/cb_terms.parquet",
            &[],
            Vec::new(),
        );
    }
    let (tally, ok, errs) = tally_files(&[terms.clone()], "asof_date", None);
    if ok == 0 {
        return missing(
            "cb_terms",
            "可转债条款",
            "cb/cb_terms.parquet",
            &[terms],
            errs,
        );
    }
    let logs_rows = parquet_rows(&dir.join("cb_adjust_logs.parquet"));
    let mut note = format!("条款快照 as-of asof_date（{} 个快照日）", tally.days());
    if let Some(n) = logs_rows {
        note.push_str(&format!(" · 下修历史 {n} 条"));
    }
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    ExtFreshness {
        key: "cb_terms",
        label: "可转债条款",
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: ok,
        note,
        error: join_errs(&errs),
    }
}

/// 龙虎榜：lhb_detail_<YYYY>.parquet 的 TRADE_DATE；机构/席位明细只计入说明。
fn scan_lhb(ext: &Path) -> ExtFreshness {
    let dir = ext.join("lhb");
    let files = parquet_files(&dir, &["lhb_detail_"]);
    let org_rows: u64 = parquet_files(&dir, &["lhb_org_"])
        .iter()
        .filter_map(|p| parquet_rows(p))
        .sum();
    let seat_rows: u64 = parquet_files(&dir, &["lhb_seat_"])
        .iter()
        .filter_map(|p| parquet_rows(p))
        .sum();
    if files.is_empty() {
        return missing("lhb", "龙虎榜", "lhb/lhb_detail_*.parquet", &[], Vec::new());
    }
    let (tally, ok, errs) = tally_files(&files, "TRADE_DATE", None);
    if ok == 0 {
        return missing("lhb", "龙虎榜", "lhb/lhb_detail_*.parquet", &files, errs);
    }
    let note = format!(
        "{} 个交易日 · 机构明细 {} 行 · 席位明细 {} 行",
        tally.days(),
        org_rows,
        seat_rows
    );
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    ExtFreshness {
        key: "lhb",
        label: "龙虎榜",
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: ok,
        note,
        error: join_errs(&errs),
    }
}

/// 资金流：mf_daily_<YYYY>.parquet 的 date（每股每日主力资金）。
fn scan_moneyflow(ext: &Path) -> ExtFreshness {
    let files = parquet_files(&ext.join("moneyflow"), &["mf_daily_"]);
    if files.is_empty() {
        return missing(
            "moneyflow",
            "资金流",
            "moneyflow/mf_daily_*.parquet",
            &[],
            Vec::new(),
        );
    }
    let (tally, ok, errs) = tally_files(&files, "date", None);
    if ok == 0 {
        return missing(
            "moneyflow",
            "资金流",
            "moneyflow/mf_daily_*.parquet",
            &files,
            errs,
        );
    }
    let note = format!("{} 个交易日 · 每股每日资金流", tally.days());
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    ExtFreshness {
        key: "moneyflow",
        label: "资金流",
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: ok,
        note,
        error: join_errs(&errs),
    }
}

/// 北向资金：north_deal_<YYYY>.parquet 的 date；持股快照 north_hold_*.parquet 计入说明。
fn scan_north(ext: &Path) -> ExtFreshness {
    let dir = ext.join("northbound");
    let files = parquet_files(&dir, &["north_deal_"]);
    let hold_files = parquet_files(&dir, &["north_hold_"]);
    let mut hold_note = String::new();
    if !hold_files.is_empty() {
        let (ht, hok, _) = tally_files(&hold_files, "date", None);
        if hok > 0 {
            if let Some((d, n)) = ht.latest() {
                hold_note = format!("持股快照 {d}（{n} 行）");
            }
        }
    }
    if files.is_empty() {
        return missing(
            "north",
            "北向资金",
            "northbound/north_deal_*.parquet",
            &[],
            Vec::new(),
        );
    }
    let (tally, ok, errs) = tally_files(&files, "date", None);
    if ok == 0 {
        return missing(
            "north",
            "北向资金",
            "northbound/north_deal_*.parquet",
            &files,
            errs,
        );
    }
    let mut note = format!("{} 个交易日 · 沪深港通成交", tally.days());
    if !hold_note.is_empty() {
        note.push_str(" · ");
        note.push_str(&hold_note);
    }
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    ExtFreshness {
        key: "north",
        label: "北向资金",
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: ok,
        note,
        error: join_errs(&errs),
    }
}

/// 关注度榜单：attention/em_pop_*.parquet（东财人气榜）+ ths_hot_*.parquet（同花顺热榜）。
fn scan_attention(ext: &Path) -> ExtFreshness {
    let dir = ext.join("attention");
    let pop_files = parquet_files(&dir, &["em_pop_"]);
    let hot_files = parquet_files(&dir, &["ths_hot_"]);
    let (pop, pop_ok, pop_errs) = tally_files(&pop_files, "date", None);
    let (hot, hot_ok, hot_errs) = tally_files(&hot_files, "date", None);
    if pop_files.is_empty() && hot_files.is_empty() {
        return missing(
            "attention",
            "关注度榜单",
            "attention/em_pop_*.parquet",
            &[],
            Vec::new(),
        );
    }
    let files = parquet_files(&dir, &["em_pop_", "ths_hot_"]);
    if pop_ok == 0 && hot_ok == 0 {
        let mut errs = pop_errs;
        errs.extend(hot_errs);
        return missing("attention", "关注度榜单", "attention/", &files, errs);
    }
    let pop_latest = pop.latest().map(|(d, _)| d.to_string());
    let hot_latest = hot.latest().map(|(d, _)| d.to_string());
    let mut tally = pop;
    tally.merge(hot);
    let mut errs = pop_errs;
    errs.extend(hot_errs);
    let note = format!(
        "东财人气榜 {} · 同花顺热榜 {} · 合计 {} 个交易日",
        pop_latest.as_deref().unwrap_or("未采集"),
        hot_latest.as_deref().unwrap_or("未采集"),
        tally.days()
    );
    let (latest, latest_rows) = match tally.latest() {
        Some((d, n)) => (Some(d.to_string()), n),
        None => (None, 0),
    };
    ExtFreshness {
        key: "attention",
        label: "关注度榜单",
        latest_date: latest,
        first_date: tally.first().map(|s| s.to_string()),
        latest_rows,
        total_rows: tally.total(),
        files: pop_ok + hot_ok,
        note,
        error: join_errs(&errs),
    }
}

// ==================== 个股 K 线详情页数据（t72，qdesk kline.rs 调用） ====================

/// 个股档案（名称 / 申万一级行业 / 板块 / 上市日）。
#[derive(Clone, Debug, Default)]
pub struct StockProfile {
    /// 行情库 symbol（如 600519.XSHG）。
    pub symbol: String,
    /// 证券简称（securities_master.name_latest）。
    pub name: String,
    /// 申万一级行业（sw_member_2021.l1_name，无则空）。
    pub industry: String,
    /// 板块（main / gem / star / bse ...）。
    pub board: String,
    /// 上市日。
    pub list_date: Option<Date>,
}

/// 全市场证券目录（代码 → 简称 / 申万一级行业 / 板块），一次读取供市场热力图等全市场视图使用。
///
/// 直接读分片库 `master` 与 `sw_member_2021`（申万 2021 在册成员取 `in_date` 最新的一条）；
/// 分片库不可用时返回空表（调用方以代码兜底显示），不触发逐只股票的 Parquet 回退。
#[derive(Clone, Debug, Default)]
pub struct SecurityDirectory {
    pub name: String,
    pub industry: String,
    pub board: String,
}

pub fn read_security_directory(store: &Store) -> HashMap<String, SecurityDirectory> {
    let mut out: HashMap<String, SecurityDirectory> = HashMap::new();
    let Some(db) = db_fresh(store) else {
        return out;
    };
    if let Ok(master) = db.read_master_rows() {
        for m in master {
            let sym = m.symbol.trim().to_uppercase();
            if sym.is_empty() {
                continue;
            }
            out.insert(
                sym,
                SecurityDirectory {
                    name: m.name_latest.trim().to_string(),
                    industry: String::new(),
                    board: m.board.trim().to_string(),
                },
            );
        }
    }
    if db.has_dataset("sw_member_2021") {
        if let Ok(sw) = db.read_sw_members() {
            let mut best: HashMap<String, (Date, String)> = HashMap::new();
            for r in sw {
                if r.out_date.is_some() || r.l1_name.trim().is_empty() {
                    continue;
                }
                let sym = r.symbol.trim().to_uppercase();
                let d = r.in_date.unwrap_or(Date::MIN);
                if best.get(&sym).map(|x| d >= x.0).unwrap_or(true) {
                    best.insert(sym, (d, r.l1_name.trim().to_string()));
                }
            }
            for (sym, (_, ind)) in best {
                if let Some(e) = out.get_mut(&sym) {
                    e.industry = ind;
                }
            }
        }
    }
    out
}

/// 把用户输入的股票代码归一化为行情库 symbol：
/// - `600519` → `600519.XSHG`（沪市 6/9 开头）、`000001` → `000001.XSHE`（深市）、
///   `430047` / `830799` / `920xxx` → `.XBSE`（北交所）；
/// - 已带后缀（`.XSHG/.XSHE/.XBSE/.SH/.SZ/.BJ`）或前缀（`sh600519`）时只做大小写/后缀归一；
/// - 非 6 位数字（如 `600519.XSHG` 之外的自定义串）原样返回，由调用方给出「未找到」。
pub fn normalize_symbol(input: &str) -> String {
    let raw = input.trim().to_uppercase().replace(' ', "");
    if raw.is_empty() {
        return raw;
    }
    let (mut code, mut suffix) = match raw.split_once('.') {
        Some((c, s)) => (c.to_string(), Some(s.to_string())),
        None => (raw.clone(), None),
    };
    // sh600519 / sz000001 / bj430047
    if suffix.is_none()
        && code.len() == 8
        && (code.starts_with("SH") || code.starts_with("SZ") || code.starts_with("BJ"))
    {
        suffix = Some(code[..2].to_string());
        code = code[2..].to_string();
    }
    let sfx = match suffix.as_deref() {
        Some("XSHG") | Some("SH") | Some("SS") => "XSHG",
        Some("XSHE") | Some("SZ") => "XSHE",
        Some("XBSE") | Some("BJ") | Some("BSE") => "XBSE",
        _ => "",
    };
    if !sfx.is_empty() {
        return format!("{code}.{sfx}");
    }
    let six: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if six.len() != 6 || six.len() != code.len() {
        return code;
    }
    if six.starts_with('6') || six.starts_with('9') {
        format!("{six}.XSHG")
    } else if six.starts_with('4') || six.starts_with('8') || six.starts_with("92") {
        format!("{six}.XBSE")
    } else {
        format!("{six}.XSHE")
    }
}

/// 只投影读取指定列（大小写不敏感匹配列名），逐批回调。
fn for_each_batch_proj(
    path: &Path,
    cols: &[&str],
    mut f: impl FnMut(&arrow_array::RecordBatch) -> Result<()>,
) -> Result<()> {
    let file =
        std::fs::File::open(path).with_context(|| format!("无法打开 {}", path.display()))?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)
        .with_context(|| format!("无法解析 parquet {}", path.display()))?;
    let schema = builder.schema().clone();
    let mut roots: Vec<usize> = Vec::new();
    for c in cols {
        if let Some((i, _)) = schema
            .fields()
            .iter()
            .enumerate()
            .find(|(_, fl)| fl.name().eq_ignore_ascii_case(c))
        {
            if !roots.contains(&i) {
                roots.push(i);
            }
        }
    }
    if roots.is_empty() {
        return Err(anyhow!("{}: 需要的列 {:?} 均不存在", path.display(), cols));
    }
    let mask = ProjectionMask::roots(builder.parquet_schema(), roots);
    let reader = builder
        .with_projection(mask)
        .build()
        .with_context(|| format!("无法构建读取器 {}", path.display()))?;
    for batch in reader {
        let batch = batch.with_context(|| format!("读取批次失败 {}", path.display()))?;
        f(&batch)?;
    }
    Ok(())
}

/// 读取个股档案：`reference/securities_master.parquet`（名称/板块/上市日）
/// + `reference/sw_member_2021.parquet`（申万一级行业，取当前在册 in_date 最新的一条）。
/// 找不到该 symbol 时返回 `None`。
pub fn read_stock_profile(store: &Store, symbol: &str) -> Option<StockProfile> {
    let sym = normalize_symbol(symbol);
    if sym.is_empty() {
        return None;
    }
    // DB 优先：`master` 是 meta.duckdb 内的表（不在 shards 登记表中，不能用
    // has_dataset("master") 门控，否则真实库会跳过 DB 回退原始 Parquet）+ `sw_member_2021` 分片。
    if let Some(db) = db_fresh(store) {
        if let Ok(rows) = db.read_master_rows() {
            if let Some(m) = rows
                .into_iter()
                .find(|r| r.symbol.trim().eq_ignore_ascii_case(&sym))
            {
                let mut p = StockProfile {
                    symbol: m.symbol.trim().to_string(),
                    name: m.name_latest.trim().to_string(),
                    industry: String::new(),
                    board: m.board.trim().to_string(),
                    list_date: m.list_date,
                };
                if db.has_dataset("sw_member_2021") {
                    if let Ok(sw) = db.read_sw_members() {
                        let mut best: Option<(Date, String)> = None;
                        for r in sw {
                            if r.out_date.is_some()
                                || !r.symbol.trim().eq_ignore_ascii_case(&sym)
                            {
                                continue;
                            }
                            let d = r.in_date.unwrap_or(Date::MIN);
                            if best.as_ref().map(|x| d >= x.0).unwrap_or(true) {
                                best = Some((d, r.l1_name.trim().to_string()));
                            }
                        }
                        if let Some((_, ind)) = best {
                            p.industry = ind;
                        }
                    }
                }
                return Some(p);
            }
        }
    }
    let mut out: Option<StockProfile> = None;
    let master = store.p("reference/securities_master.parquet");
    if master.is_file() {
        let r = for_each_batch_proj(
            &master,
            &["symbol", "name_latest", "board", "list_date"],
            |b| {
                let syms = text_col(b, "symbol")?;
                let names = text_col(b, "name_latest")?;
                let boards = text_col(b, "board")?;
                let ld = ts_date_col(b, "list_date")?;
                for i in 0..b.num_rows() {
                    if syms[i].trim().eq_ignore_ascii_case(&sym) {
                        out = Some(StockProfile {
                            symbol: syms[i].trim().to_string(),
                            name: names[i].trim().to_string(),
                            industry: String::new(),
                            board: boards[i].trim().to_string(),
                            list_date: ld[i],
                        });
                    }
                }
                Ok(())
            },
        );
        let _ = r;
    }
    let sw = store.p("reference/sw_member_2021.parquet");
    if sw.is_file() {
        let mut best: Option<(Date, String)> = None;
        let r = for_each_batch_proj(&sw, &["symbol", "l1_name", "in_date", "out_date"], |b| {
            let syms = text_col(b, "symbol")?;
            let l1 = text_col(b, "l1_name")?;
            let ind = ts_date_col(b, "in_date")?;
            let outd = ts_date_col(b, "out_date")?;
            for i in 0..b.num_rows() {
                if outd[i].is_some() || !syms[i].trim().eq_ignore_ascii_case(&sym) {
                    continue;
                }
                let d = ind[i].unwrap_or(Date::MIN);
                if best.as_ref().map(|x| d >= x.0).unwrap_or(true) {
                    best = Some((d, l1[i].trim().to_string()));
                }
            }
            Ok(())
        });
        let _ = r;
        if let (Some(p), Some((_, ind))) = (out.as_mut(), best) {
            p.industry = ind;
        }
    }
    out
}

/// 读取单只股票的日线（不复权原始价；跨全部 `stock/1d/<YYYY>.parquet` 按 symbol 过滤，升序）。
/// 投影只读 8 列。找不到任何 K 线时返回 `Err`（中文原因，供界面直接展示）。
pub fn read_stock_daily(store: &Store, symbol: &str) -> Result<Vec<qcore::Bar>> {
    let sym = normalize_symbol(symbol);
    if sym.is_empty() {
        return Err(anyhow!("请输入股票代码"));
    }
    // DB 优先：`daily` 分片按 sym 过滤。
    if let Some(db) = db_fresh(store) {
        if db.has_dataset("daily") {
            if let Ok(rows) = db.read_stock_daily(&sym) {
                let bars: Vec<qcore::Bar> = rows
                    .into_iter()
                    .filter(|r| r.open.is_finite() && r.close.is_finite() && r.close > 0.0)
                    .map(|r| qcore::Bar {
                        date: r.date,
                        symbol: sym.clone(),
                        open: r.open,
                        high: r.high,
                        low: r.low,
                        close: r.close,
                        volume: r.volume,
                        amount: r.amount,
                    })
                    .collect();
                if !bars.is_empty() {
                    return Ok(bars);
                }
            }
        }
    }
    let mut out: Vec<qcore::Bar> = Vec::new();
    let mut last_err: Option<String> = None;
    for y in store.daily_years() {
        let path = store.p(&format!("stock/1d/{y}.parquet"));
        if !path.is_file() {
            continue;
        }
        let r = for_each_batch_proj(
            &path,
            &["ts", "symbol", "open", "high", "low", "close", "volume", "amount"],
            |b| {
                let ts = crate::i64_col(b, "ts")?;
                let syms = text_col(b, "symbol")?;
                let o = crate::f64_col(b, "open")?;
                let h = crate::f64_col(b, "high")?;
                let l = crate::f64_col(b, "low")?;
                let c = crate::f64_col(b, "close")?;
                let v = crate::f64_col(b, "volume")?;
                let a = crate::f64_col(b, "amount")?;
                for i in 0..b.num_rows() {
                    if !syms[i].trim().eq_ignore_ascii_case(&sym) {
                        continue;
                    }
                    if ts[i] == i64::MIN {
                        continue;
                    }
                    out.push(qcore::Bar {
                        date: ts_to_date(ts[i]),
                        symbol: syms[i].trim().to_string(),
                        open: o[i],
                        high: h[i],
                        low: l[i],
                        close: c[i],
                        volume: v[i],
                        amount: a[i],
                    });
                }
                Ok(())
            },
        );
        if let Err(e) = r {
            last_err = Some(format!("{e:#}"));
        }
    }
    out.retain(|b| b.open.is_finite() && b.close.is_finite() && b.close > 0.0);
    out.sort_by_key(|b| b.date);
    out.dedup_by(|a, b| a.date == b.date);
    if out.is_empty() {
        return Err(match last_err {
            Some(e) => anyhow!("未找到 {sym} 的日线数据（{e}）"),
            None => anyhow!("未找到 {sym} 的日线数据，请检查代码或先同步行情数据"),
        });
    }
    Ok(out)
}

/// 读取单只股票某几个年份的市值/换手（`reference/share_capital_daily/<YYYY>.parquet`）。
/// 返回按日期升序的 `(date, total_mv 元, turnover_rate_f %)`；缺失的年份直接跳过。
pub fn read_stock_cap(store: &Store, symbol: &str, years: &[i32]) -> Vec<(Date, f64, f64)> {
    let sym = normalize_symbol(symbol);
    // DB 优先：`mv` 分片按 sym 过滤。
    if let Some(db) = db_fresh(store) {
        if db.has_dataset("mv") && !sym.is_empty() {
            let mut out: Vec<(Date, f64, f64)> = Vec::new();
            let mut ok = true;
            for &y in years {
                match db.read_cap_symbol_year(&sym, y) {
                    Ok(rows) => out.extend(rows),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && !out.is_empty() {
                out.sort_by_key(|x| x.0);
                out.dedup_by(|a, b| a.0 == b.0);
                return out;
            }
        }
    }
    let mut out: Vec<(Date, f64, f64)> = Vec::new();
    for &y in years {
        let path = store.p(&format!("reference/share_capital_daily/{y}.parquet"));
        if !path.is_file() {
            continue;
        }
        let r = for_each_batch_proj(&path, &["symbol", "date", "total_mv", "turnover_rate_f"], |b| {
            let syms = text_col(b, "symbol")?;
            let dates = ts_date_col(b, "date")?;
            let mv = crate::f64_col(b, "total_mv")?;
            let turn = crate::f64_col(b, "turnover_rate_f")?;
            for i in 0..b.num_rows() {
                if !syms[i].trim().eq_ignore_ascii_case(&sym) {
                    continue;
                }
                if let Some(d) = dates[i] {
                    out.push((d, mv[i], turn[i]));
                }
            }
            Ok(())
        });
        let _ = r;
    }
    out.sort_by_key(|x| x.0);
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// 读取单只股票的季度财务（`ext_data/fin/fin_quarterly.parquet`，按 6 位代码过滤，按报告期升序）。
/// 与 `read_fin_quarterly` 字段一致，只是投影 + 过滤，避免把全市场 41 万行读进内存。
pub fn read_stock_fin(store: &Store, code: &str) -> Result<Vec<FinQuarter>> {
    // DB 优先：`fin_quarterly` 分片按 SECURITY_CODE 过滤。
    if let Some(db) = db_fresh(store) {
        if db.has_dataset("fin_quarterly") {
            if let Ok(rows) = db.read_fin_symbol(code) {
                if !rows.is_empty() {
                    let mut out: Vec<FinQuarter> =
                        rows.into_iter().map(fin_from_db).collect();
                    out.sort_by_key(|q| q.report_date);
                    out.dedup_by(|a, b| a.report_date == b.report_date);
                    return Ok(out);
                }
            }
        }
    }
    let path = store.p("ext_data/fin/fin_quarterly.parquet");
    if !path.is_file() {
        return Err(anyhow!("缺少 {}", path.display()));
    }
    let code = code.trim().to_string();
    let mut out: Vec<FinQuarter> = Vec::new();
    for_each_batch_proj(
        &path,
        &["SECURITY_CODE", "REPORTDATE", "NOTICE_DATE", "BASIC_EPS", "BPS", "PARENT_NETPROFIT"],
        |b| {
            let codes = text_col(b, "SECURITY_CODE")?;
            let report = ts_date_col(b, "REPORTDATE")?;
            let notice = ts_date_col(b, "NOTICE_DATE")?;
            let eps = crate::f64_col(b, "BASIC_EPS")?;
            let bps = crate::f64_col(b, "BPS")?;
            let np = crate::f64_col(b, "PARENT_NETPROFIT")?;
            for i in 0..b.num_rows() {
                if codes[i].trim() != code {
                    continue;
                }
                let Some(rd) = report[i] else { continue };
                out.push(FinQuarter {
                    code: code.clone(),
                    report_date: rd,
                    notice_date: notice[i],
                    basic_eps: eps[i],
                    bps: bps[i],
                    parent_netprofit: np[i],
                });
            }
            Ok(())
        },
    )?;
    out.sort_by_key(|q| q.report_date);
    out.dedup_by(|a, b| a.report_date == b.report_date);
    Ok(out)
}

// ==================== 单测 ====================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// 创建唯一的临时目录（测试结束由调用方清理）。
    fn tmp_root(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "qdata_ext_{}_{}_{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        // 测试 fixture 是「原始 Parquet 存在」的数据根：写 manifest.json 以免被判为 DB 自足模式。
        std::fs::write(
            p.join("manifest.json"),
            "{\"manifest_version\": \"v2.test.ext\"}",
        )
        .unwrap();
        p
    }

    /// 用 DuckDB 的 COPY 写一个小 parquet 文件（qdata 已依赖 duckdb，测试无需额外依赖）。
    fn write_parquet(path: &Path, select_sql: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let p = path.to_string_lossy().replace('\\', "/");
        let con = duckdb::Connection::open_in_memory().unwrap();
        con.execute_batch(&format!(
            "COPY ({select_sql}) TO '{p}' (FORMAT PARQUET);"
        ))
        .unwrap();
    }

    #[test]
    fn fmt_count_reads_chinese_units() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(12_345), "1.2万");
        assert_eq!(fmt_count(1_333_619), "133.4万");
        assert_eq!(fmt_count(123_456_789), "1.23亿");
    }

    #[test]
    fn scan_empty_root_reports_all_sources_missing() {
        let root = tmp_root("empty");
        let list = scan_ext_freshness(&root);
        assert_eq!(list.len(), 6);
        let keys: Vec<&str> = list.iter().map(|f| f.key).collect();
        assert_eq!(
            keys,
            vec!["cb", "cb_terms", "lhb", "moneyflow", "north", "attention"]
        );
        for f in &list {
            assert!(f.latest_date.is_none(), "{} 应缺失", f.key);
            assert_eq!(f.total_rows, 0);
            assert_eq!(f.files, 0);
            assert!(f.error.is_none(), "{}: {:?}", f.key, f.error);
            assert!(f.note.contains("未采集"), "{}: {}", f.key, f.note);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_reads_all_six_sources() {
        let root = tmp_root("full");
        let ext = root.join("ext_data");

        // 可转债估值：date 为 TIMESTAMP_NS；conv_value 为空的行不计。
        write_parquet(
            &ext.join("cb/cb_daily_panel.parquet"),
            "SELECT CAST(TIMESTAMP '2026-12-25 00:00:00' AS TIMESTAMP_NS) AS date, '113001' AS code, 101.5 AS conv_value
             UNION ALL SELECT CAST(TIMESTAMP '2026-12-25 00:00:00' AS TIMESTAMP_NS), '113002', NULL
             UNION ALL SELECT CAST(TIMESTAMP '2026-12-24 00:00:00' AS TIMESTAMP_NS), '113001', 99.0",
        );
        write_parquet(
            &ext.join("cb/cb_list.parquet"),
            "SELECT '113001' AS SECURITY_CODE, 12.3 AS TRANSFER_PRICE UNION ALL SELECT '113002', 9.8",
        );

        // 可转债条款：asof_date 快照日（两个快照日合并统计）；下修历史只计入说明。
        write_parquet(
            &ext.join("cb/cb_terms.parquet"),
            "SELECT '113643' AS zcode, DATE '2026-12-26' AS asof_date, 'Y' AS redeem_status
             UNION ALL SELECT '111009', DATE '2026-12-26', 'N'
             UNION ALL SELECT '110081', DATE '2026-12-19', 'N'",
        );
        write_parquet(
            &ext.join("cb/cb_adjust_logs.parquet"),
            "SELECT '113643' AS zcode, DATE '2025-05-07' AS meeting_date, 15.03 AS prev_transfer_price
             UNION ALL SELECT '123114', DATE '2026-11-23', 20.0",
        );

        // 龙虎榜：TRADE_DATE（DATE）。
        write_parquet(
            &ext.join("lhb/lhb_detail_2026.parquet"),
            "SELECT DATE '2026-12-25' AS TRADE_DATE, '600000' AS SECURITY_CODE
             UNION ALL SELECT DATE '2026-12-25', '000001'
             UNION ALL SELECT DATE '2026-12-24', '600000'",
        );
        write_parquet(
            &ext.join("lhb/lhb_org_2026.parquet"),
            "SELECT DATE '2026-12-25' AS TRADE_DATE, '600000' AS SECURITY_CODE",
        );
        write_parquet(
            &ext.join("lhb/lhb_seat_2026.parquet"),
            "SELECT DATE '2026-12-25' AS TRADE_DATE, '600000' AS SECURITY_CODE UNION ALL SELECT DATE '2026-12-25', '600000'",
        );

        // 资金流：两个年度文件合并统计。
        write_parquet(
            &ext.join("moneyflow/mf_daily_2025.parquet"),
            "SELECT DATE '2025-12-31' AS date, '600000' AS code UNION ALL SELECT DATE '2025-12-30', '600000'",
        );
        write_parquet(
            &ext.join("moneyflow/mf_daily_2026.parquet"),
            "SELECT DATE '2026-12-25' AS date, '600000' AS code
             UNION ALL SELECT DATE '2026-12-25', '000001'
             UNION ALL SELECT DATE '2026-12-24', '600000'",
        );

        // 北向：成交 + 季度持股快照。
        write_parquet(
            &ext.join("northbound/north_deal_2026.parquet"),
            "SELECT DATE '2026-12-24' AS date, '001' AS mutual_type, 1.5 AS net_deal_amt
             UNION ALL SELECT DATE '2026-12-24', '003', 2.5",
        );
        write_parquet(
            &ext.join("northbound/north_hold_2026Q3.parquet"),
            "SELECT DATE '2026-09-30' AS date, '600000' AS code, 10.0 AS hold_market_cap",
        );

        // 关注度：人气榜 2 行 + 热榜 1 行，同一最新日期。
        write_parquet(
            &ext.join("attention/em_pop_20261225.parquet"),
            "SELECT DATE '2026-12-25' AS date, 1 AS rank, '600000' AS code UNION ALL SELECT DATE '2026-12-25', 2, '000001'",
        );
        write_parquet(
            &ext.join("attention/ths_hot_20261225.parquet"),
            "SELECT DATE '2026-12-25' AS date, 1 AS rank, '600000' AS code",
        );

        let list = scan_ext_freshness(&root);
        let get = |k: &str| list.iter().find(|f| f.key == k).unwrap();

        let cb = get("cb");
        assert_eq!(cb.latest_date.as_deref(), Some("2026-12-25"));
        assert_eq!(cb.first_date.as_deref(), Some("2026-12-24"));
        assert_eq!(cb.latest_rows, 1, "最新日只统计 conv_value 非空行");
        assert_eq!(cb.total_rows, 2);
        assert_eq!(cb.files, 1);
        assert!(cb.error.is_none());
        assert!(cb.note.contains("cb_list 2 条"), "{}", cb.note);

        let ct = get("cb_terms");
        assert_eq!(ct.latest_date.as_deref(), Some("2026-12-26"));
        assert_eq!(ct.first_date.as_deref(), Some("2026-12-19"));
        assert_eq!(ct.latest_rows, 2, "最新快照日 2 行");
        assert_eq!(ct.total_rows, 3);
        assert_eq!(ct.files, 1);
        assert!(ct.error.is_none());
        assert!(ct.note.contains("下修历史 2 条"), "{}", ct.note);

        let lhb = get("lhb");
        assert_eq!(lhb.latest_date.as_deref(), Some("2026-12-25"));
        assert_eq!(lhb.latest_rows, 2);
        assert_eq!(lhb.total_rows, 3);
        assert_eq!(lhb.files, 1, "只扫描 lhb_detail_*");
        assert!(lhb.note.contains("机构明细 1 行"), "{}", lhb.note);
        assert!(lhb.note.contains("席位明细 2 行"), "{}", lhb.note);

        let mf = get("moneyflow");
        assert_eq!(mf.latest_date.as_deref(), Some("2026-12-25"));
        assert_eq!(mf.first_date.as_deref(), Some("2025-12-30"));
        assert_eq!(mf.latest_rows, 2);
        assert_eq!(mf.total_rows, 5);
        assert_eq!(mf.files, 2);

        let north = get("north");
        assert_eq!(north.latest_date.as_deref(), Some("2026-12-24"));
        assert_eq!(north.latest_rows, 2);
        assert_eq!(north.total_rows, 2);
        assert_eq!(north.files, 1);
        assert!(north.note.contains("持股快照 2026-09-30"), "{}", north.note);

        let att = get("attention");
        assert_eq!(att.latest_date.as_deref(), Some("2026-12-25"));
        assert_eq!(att.latest_rows, 3, "人气榜 2 + 热榜 1");
        assert_eq!(att.total_rows, 3);
        assert_eq!(att.files, 2);
        assert!(att.note.contains("东财人气榜 2026-12-25"), "{}", att.note);
        assert!(att.note.contains("同花顺热榜 2026-12-25"), "{}", att.note);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_tolerates_corrupt_file_and_reports_error() {
        let root = tmp_root("corrupt");
        let ext = root.join("ext_data");
        write_parquet(
            &ext.join("lhb/lhb_detail_2026.parquet"),
            "SELECT DATE '2026-12-25' AS TRADE_DATE, '600000' AS SECURITY_CODE",
        );
        let bad = ext.join("lhb/lhb_detail_2099.parquet");
        std::fs::write(&bad, b"not a parquet file").unwrap();

        let list = scan_ext_freshness(&root);
        let lhb = list.iter().find(|f| f.key == "lhb").unwrap();
        assert_eq!(lhb.latest_date.as_deref(), Some("2026-12-25"));
        assert_eq!(lhb.files, 1);
        let err = lhb.error.clone().expect("损坏文件应记录错误");
        assert!(err.contains("lhb_detail_2099.parquet"), "{err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn date_text_forms_are_normalized() {
        assert_eq!(norm_date_str("2026-12-25").as_deref(), Some("2026-12-25"));
        assert_eq!(
            norm_date_str("2026-12-25 00:00:00").as_deref(),
            Some("2026-12-25")
        );
        assert_eq!(norm_date_str("20261225").as_deref(), Some("2026-12-25"));
        assert_eq!(norm_date_str("2026/12/25"), None);
        assert_eq!(norm_date_str(""), None);
    }

    #[test]
    fn scan_ext_freshness_db_only_reads_from_shards() {
        let root = tmp_root("dbonly");
        let ext = root.join("ext_data");
        write_parquet(
            &ext.join("cb/cb_daily_panel.parquet"),
            "SELECT CAST(TIMESTAMP '2026-12-25 00:00:00' AS TIMESTAMP_NS) AS date, '113001' AS code, 101.5 AS conv_value
             UNION ALL SELECT CAST(TIMESTAMP '2026-12-25 00:00:00' AS TIMESTAMP_NS), '113002', NULL
             UNION ALL SELECT CAST(TIMESTAMP '2026-12-24 00:00:00' AS TIMESTAMP_NS), '113001', 99.0",
        );
        write_parquet(
            &ext.join("cb/cb_terms.parquet"),
            "SELECT '113643' AS zcode, DATE '2026-12-26' AS asof_date
             UNION ALL SELECT '111009', DATE '2026-12-26'
             UNION ALL SELECT '110081', DATE '2026-12-19'",
        );
        write_parquet(
            &ext.join("cb/cb_adjust_logs.parquet"),
            "SELECT '113643' AS zcode, DATE '2025-05-07' AS meeting_date
             UNION ALL SELECT '123114', DATE '2026-11-23'",
        );
        write_parquet(
            &ext.join("lhb/lhb_detail_2026.parquet"),
            "SELECT DATE '2026-12-25' AS TRADE_DATE, '600000' AS SECURITY_CODE
             UNION ALL SELECT DATE '2026-12-25', '000001'
             UNION ALL SELECT DATE '2026-12-24', '600000'",
        );
        write_parquet(
            &ext.join("lhb/lhb_org_2026.parquet"),
            "SELECT DATE '2026-12-25' AS TRADE_DATE, '600000' AS SECURITY_CODE",
        );
        write_parquet(
            &ext.join("lhb/lhb_seat_2026.parquet"),
            "SELECT DATE '2026-12-25' AS TRADE_DATE, '600000' AS SECURITY_CODE
             UNION ALL SELECT DATE '2026-12-25', '600000'",
        );
        write_parquet(
            &ext.join("moneyflow/mf_daily_2026.parquet"),
            "SELECT DATE '2026-12-25' AS date, '600000' AS code
             UNION ALL SELECT DATE '2026-12-25', '000001'
             UNION ALL SELECT DATE '2026-12-24', '600000'",
        );
        write_parquet(
            &ext.join("northbound/north_deal_2026.parquet"),
            "SELECT DATE '2026-12-24' AS date, '001' AS mutual_type
             UNION ALL SELECT DATE '2026-12-24', '003'",
        );
        write_parquet(
            &ext.join("northbound/north_hold_2026Q3.parquet"),
            "SELECT DATE '2026-09-30' AS date, '600000' AS code",
        );
        write_parquet(
            &ext.join("attention/em_pop_20261225.parquet"),
            "SELECT DATE '2026-12-25' AS date, 1 AS rank
             UNION ALL SELECT DATE '2026-12-25', 2",
        );
        write_parquet(
            &ext.join("attention/ths_hot_20261225.parquet"),
            "SELECT DATE '2026-12-25' AS date, 1 AS rank",
        );
        // 原始 Parquet 口径（DB 不可用时的回退结果）。
        let raw = vec![
            scan_cb(&ext),
            scan_cb_terms(&ext),
            scan_lhb(&ext),
            scan_moneyflow(&ext),
            scan_north(&ext),
            scan_attention(&ext),
        ];

        let store = Store::new(&root).with_db_path(root.join(".cache/db"));
        {
            let db = crate::db::Db::open(&store.db_dir()).unwrap();
            db.sync(&store, |_| {}).unwrap();
        }
        // 删除全部原始文件，只留 .db_only 标记 → DB 自足模式，只能从分片表读取。
        std::fs::remove_dir_all(&ext).unwrap();
        std::fs::remove_file(root.join("manifest.json")).unwrap();
        std::fs::write(root.join(".db_only"), "{\"db_only\":true}").unwrap();
        assert!(store.is_db_only());
        let list = scan_ext_freshness_for(&store);
        assert_eq!(list.len(), 6);
        for (r, d) in raw.iter().zip(list.iter()) {
            assert_eq!(r.key, d.key);
            assert_eq!(r.latest_date, d.latest_date, "{} latest", d.key);
            assert_eq!(r.first_date, d.first_date, "{} first", d.key);
            assert_eq!(r.latest_rows, d.latest_rows, "{} latest_rows", d.key);
            assert_eq!(r.total_rows, d.total_rows, "{} total_rows", d.key);
            assert_eq!(r.files, d.files, "{} files", d.key);
            assert_eq!(r.note, d.note, "{} note", d.key);
            assert!(d.error.is_none(), "{}: {:?}", d.key, d.error);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 真实库形态：`meta.master` 表有数据，但 `shards` 登记表没有 `dataset='master'` 行
    /// （master 是 meta 库内表，不是分片）。DB 自足模式下 read_securities_master /
    /// read_stock_profile 必须走库内 master 表，而不是回退不存在的原始 Parquet。
    #[test]
    fn master_meta_table_used_in_db_only_when_shards_has_no_master_row() {
        let root = tmp_root("master_meta");
        std::fs::remove_file(root.join("manifest.json")).unwrap();
        std::fs::write(root.join(".db_only"), "{\"db_only\":true}").unwrap();
        let store = Store::new(&root).with_db_path(root.join(".cache/db"));
        {
            let db = crate::db::Db::open(&store.db_dir()).unwrap();
            db.test_exec(
                "INSERT INTO master(symbol, list_date, delist_date, name_latest, board) \
                 VALUES ('600519.XSHG', 19970101, NULL, '贵州茅台', '主板');\
                 INSERT INTO shard_sql_fp(logical, fp) VALUES ('calendar','fp');\
                 INSERT OR REPLACE INTO meta(k, v) VALUES \
                 ('complete','1'),('raw_version','v2.t7.master'),('synced_at','1767000000'),('core_sig','x:1');",
            )
            .unwrap();
            // 复现真实库：master 表有 1 行，但 shards 里没有 dataset='master' 的登记。
            assert!(!db.has_dataset("master"));
            assert_eq!(db.read_master_rows().unwrap().len(), 1);
        }
        let db = crate::db::Db::open_readonly(&store.db_dir()).unwrap();
        assert!(db.is_fresh(&store));
        drop(db);
        assert!(!root.join("reference/securities_master.parquet").exists());
        assert_eq!(store.manifest_version().unwrap(), "v2.t7.master");

        let rows = store.read_securities_master().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol, "600519.XSHG");

        let p = read_stock_profile(&store, "600519.XSHG").expect("profile from meta.master");
        assert_eq!(p.symbol, "600519.XSHG");
        assert_eq!(p.name, "贵州茅台");
        assert_eq!(p.board, "主板");
        let _ = std::fs::remove_dir_all(&root);
    }
}
