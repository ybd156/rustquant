//! ext_data 扩展数据源新鲜度扫描（可转债估值 / 可转债条款 / 龙虎榜 / 资金流 / 北向资金 / 关注度榜单）。
//!
//! 目录约定（root = `行情/quant_data_v2`，由 `scripts/upstream_sync_ext.py` 写入，全部为 parquet）：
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
//! 扫描方式：只投影读取「日期列」（可转债面板另加 conv_value 非空过滤），用 parquet 的列式读取
//! 统计各数据源的最新日期、最新一日条数与累计条数；不加载整个表，也不依赖 DuckDB 分片库
//! （t43/t44 的 ext 数据集尚未同步进分片库时也能给出新鲜度）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use arrow_array::{
    Array, Date32Array, Date64Array, LargeStringArray, StringArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray,
};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;

/// 单个扩展数据源的新鲜度摘要。
#[derive(Clone, Debug)]
pub struct ExtFreshness {
    /// 与 `upstream_sync_ext.py --what` 取值一致：`cb` / `lhb` / `moneyflow` / `north` / `attention`。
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
pub fn scan_ext_freshness(root: &Path) -> Vec<ExtFreshness> {
    let ext = root.join("ext_data");
    vec![
        scan_cb(&ext),
        scan_cb_terms(&ext),
        scan_lhb(&ext),
        scan_moneyflow(&ext),
        scan_north(&ext),
        scan_attention(&ext),
    ]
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
}
