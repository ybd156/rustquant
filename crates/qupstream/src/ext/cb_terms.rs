//! 可转债条款快照（强赎 / 下修 / 回售 / 到期 / 剩余规模）+ 下修历史。
//!
//! - `ext_data/cb/cb_terms.parquet`：东财 `RPT_BOND_CB_LIST`（含已退市）∪ 集思录三表（`redeem_list` / `adjust_list` /
//!   `huishou_list`，308 只在市）整表重建；`asof_date` = 采集日；
//! - `ext_data/cb/cb_adjust_logs.parquet`：集思录 `adj_logs` HTML 小表增量合并（key = zcode + meeting_date）；
//! - 口径：`redeem_*` = 强赎/到期赎回（东财 SH 列）、`put_*` = 回售（东财 HS 列）、`adjust_*` = 下修；
//!   整表为 as-of 快照，历史回测请按 `redeem_notice_date` / `redeem_exec_start` / `put_notice_date` /
//!   `put_exec_start` / `put_exec_end` / `meeting_date` / `effective_date` 截断。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::LazyLock;
use std::time::Instant;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::*;

pub(crate) static JSL_BASE: &str = "https://www.jisilu.cn/data/cbnew";
pub(crate) const JSL_HEADERS: [(&str, &str); 3] = [
    ("Referer", "https://www.jisilu.cn/data/cbnew/"),
    ("X-Requested-With", "XMLHttpRequest"),
    ("Accept", "application/json, text/javascript, */*; q=0.01"),
];

static ADJ_TR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<tr[^>]*>(.*?)</tr>").unwrap());
static ADJ_TD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<td[^>]*>(.*?)</td>").unwrap());
static ISO_DATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap());
static STRIP_TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static PUT_WINDOW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"回售期[：:]\s*(\d{4}-\d{2}-\d{2})\s*至\s*(\d{4}-\d{2}-\d{2})").unwrap());
static PUT_PRICE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"回售价[：:]\s*([\d.]+)").unwrap());

/// 可转债条款快照列（63 列，与 `ext_data/cb/cb_terms.parquet` 一致）。
pub(crate) const CB_TERMS_COLUMNS: &[(&str, &str)] = &[
    ("zcode", "VARCHAR"),
    ("bond_name", "VARCHAR"),
    ("asof_date", "DATE"),
    ("stock_code", "VARCHAR"),
    ("stock_name", "VARCHAR"),
    ("exchange", "VARCHAR"),
    ("list_date", "DATE"),
    ("maturity_date", "DATE"),
    ("delist_date", "DATE"),
    ("rating", "VARCHAR"),
    ("orig_iss_amt", "DOUBLE"),
    ("curr_iss_amt", "DOUBLE"),
    ("issue_scale", "DOUBLE"),
    ("convert_price", "DOUBLE"),
    ("convert_start", "DATE"),
    ("initial_transfer_price", "DOUBLE"),
    ("transfer_end_date", "DATE"),
    ("redeem_status", "VARCHAR"),
    ("redeem_icon", "VARCHAR"),
    ("redeem_trigger_price", "DOUBLE"),
    ("redeem_trigger_ratio", "DOUBLE"),
    ("redeem_real_price", "DOUBLE"),
    ("redeem_dt", "DATE"),
    ("redeem_notice_date", "DATE"),
    ("redeem_exec_start", "DATE"),
    ("redeem_record_date", "DATE"),
    ("redeem_price_exec", "DOUBLE"),
    ("redeem_reason_code", "VARCHAR"),
    ("redeem_remain_days", "BIGINT"),
    ("redeem_real_days", "BIGINT"),
    ("redeem_total_days", "BIGINT"),
    ("redeem_count_days", "BIGINT"),
    ("redeem_count_text", "VARCHAR"),
    ("at_maturity", "BOOLEAN"),
    ("adjust_upcoming_date", "DATE"),
    ("adjust_trigger_price", "DOUBLE"),
    ("adjust_floor_price", "DOUBLE"),
    ("adjust_orders", "BIGINT"),
    ("adjust_remain_days", "BIGINT"),
    ("adjust_hist_count", "BIGINT"),
    ("last_adjust_meeting_date", "DATE"),
    ("last_adjust_prev_price", "DOUBLE"),
    ("last_adjust_new_price", "DOUBLE"),
    ("last_adjust_effective_date", "DATE"),
    ("last_adjust_floor_price", "DOUBLE"),
    ("put_status", "VARCHAR"),
    ("put_window_start", "DATE"),
    ("put_window_end", "DATE"),
    ("put_next_date", "DATE"),
    ("put_trigger_price", "DOUBLE"),
    ("put_convert_ratio", "DOUBLE"),
    ("put_price", "DOUBLE"),
    ("put_notice_date", "DATE"),
    ("put_exec_start", "DATE"),
    ("put_exec_end", "DATE"),
    ("put_exec_price", "DOUBLE"),
    ("put_reason_code", "VARCHAR"),
    ("em_expire_date", "DATE"),
    ("em_cease_date", "DATE"),
    ("in_jisilu", "BOOLEAN"),
    ("in_eastmoney", "BOOLEAN"),
];

/// 可转债下修历史列（`zcode` + `meeting_date` 为 key）。
pub(crate) const CB_ADJ_LOGS_COLUMNS: &[(&str, &str)] = &[
    ("zcode", "VARCHAR"),
    ("bond_name", "VARCHAR"),
    ("meeting_date", "DATE"),
    ("prev_transfer_price", "DOUBLE"),
    ("new_transfer_price", "DOUBLE"),
    ("effective_date", "DATE"),
    ("floor_price", "DOUBLE"),
    ("fetched_at", "DATE"),
];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AdjLog {
    pub zcode: String,
    pub bond_name: String,
    pub meeting_date: String,
    pub prev_transfer_price: Option<f64>,
    pub new_transfer_price: Option<f64>,
    pub effective_date: Option<String>,
    pub floor_price: Option<f64>,
    pub fetched_at: Option<String>,
}

impl AdjLog {
    fn to_value(&self) -> Value {
        json!({
            "zcode": self.zcode,
            "bond_name": self.bond_name,
            "meeting_date": self.meeting_date,
            "prev_transfer_price": self.prev_transfer_price,
            "new_transfer_price": self.new_transfer_price,
            "effective_date": self.effective_date,
            "floor_price": self.floor_price,
            "fetched_at": self.fetched_at,
        })
    }
}

/// 去 HTML 标签与多余空白（集思录 `redeem_count` / `time` / `_tips` 等字段带标签）。
pub(crate) fn strip_html(s: &str) -> String {
    let t = STRIP_TAG_RE.replace_all(s, " ").replace("&nbsp;", " ");
    WS_RE.replace_all(&t, " ").trim().to_string()
}

fn num_str(s: &str) -> Option<f64> {
    num(Some(&Value::String(s.to_string())))
}

fn is_iso_date(s: &str) -> bool {
    ISO_DATE_RE.is_match(s)
}

/// 解析集思录 `/data/cbnew/adj_logs/` 的 HTML 小表（对应原 `parse_adj_logs_html`）。
///
/// 列（实测表头）：转债名称 | 股东大会日 | 下修前转股价 | 下修后转股价 | 新转股价生效日期 | 下修底价。
/// 无记录时接口返回 `-`（无 `<tr>` 数据行）→ 返回空。
pub(crate) fn parse_adj_logs_html(html: &str, zcode: &str, bond_name: &str, fetched_at: &str) -> Vec<AdjLog> {
    let mut out = Vec::new();
    for tr in ADJ_TR_RE.captures_iter(html) {
        let row_html = tr.get(1).map(|m| m.as_str()).unwrap_or("");
        let tds: Vec<String> = ADJ_TD_RE
            .captures_iter(row_html)
            .map(|c| strip_html(c.get(1).map(|m| m.as_str()).unwrap_or("")))
            .collect();
        if tds.len() < 6 || !is_iso_date(&tds[1]) {
            continue;
        }
        out.push(AdjLog {
            zcode: zcode.to_string(),
            bond_name: if bond_name.is_empty() { tds[0].clone() } else { bond_name.to_string() },
            meeting_date: tds[1].clone(),
            prev_transfer_price: num_str(&tds[2]),
            new_transfer_price: num_str(&tds[3]),
            effective_date: if is_iso_date(&tds[4]) { Some(tds[4].clone()) } else { None },
            floor_price: num_str(&tds[5]),
            fetched_at: Some(fetched_at.to_string()),
        });
    }
    out
}

/// 集思录免登录列表（`redeem_list` / `adjust_list` / `huishou_list`）：6 位转债代码 → cell。
pub(crate) fn jsl_list(http: &dyn Http, name: &str) -> Result<BTreeMap<String, Value>, String> {
    let url = format!("{JSL_BASE}/{name}/");
    let raw = http_bytes_default(http, &url, &JSL_HEADERS, None)?;
    let d = parse_json(&raw)?;
    let mut out = BTreeMap::new();
    if let Some(rows) = d.get("rows").and_then(|v| v.as_array()) {
        for r in rows {
            let cell = r.get("cell").cloned().unwrap_or_else(empty_obj);
            let cell = if cell.is_object() { cell } else { empty_obj() };
            let mut bid = get_or_empty(r, "id");
            if bid.is_empty() {
                bid = get_or_empty(&cell, "bond_id");
            }
            let bid = bid.trim().to_string();
            if !bid.is_empty() {
                out.insert(bid, cell);
            }
        }
    }
    Ok(out)
}

/// 单只转债的下修历史（`adj_logs`）。
pub(crate) fn jsl_adj_logs(http: &dyn Http, bid: &str, bond_name: &str, fetched_at: &str) -> Result<Vec<AdjLog>, String> {
    let url = format!("{JSL_BASE}/adj_logs/?bond_id={bid}&adj_type=D");
    let raw = http_bytes_default(http, &url, &JSL_HEADERS, None)?;
    sleep_secs(0.15);
    Ok(parse_adj_logs_html(&String::from_utf8_lossy(&raw), bid, bond_name, fetched_at))
}

// ---- 行构造辅助 ----

fn opt_str(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn opt_s_value(v: Option<String>) -> Value {
    v.map(Value::String).unwrap_or(Value::Null)
}

fn opt_f_value(v: Option<f64>) -> Value {
    v.map(|x| json!(x)).unwrap_or(Value::Null)
}

fn opt_i_value(v: Option<i64>) -> Value {
    v.map(|x| json!(x)).unwrap_or(Value::Null)
}

fn first_truthy<'a>(vals: [Option<&'a Value>; 4]) -> Option<&'a Value> {
    vals.into_iter().flatten().find(|v| truthy(v))
}

fn cell_get<'a>(cell: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    cell.and_then(|c| c.get(key))
}

fn cell_str(cell: Option<&Value>, key: &str) -> String {
    cell.map(|c| get_or_empty(c, key)).unwrap_or_default()
}

fn cell_date(cell: Option<&Value>, key: &str) -> Option<String> {
    date10(cell_get(cell, key))
}

fn cell_num(cell: Option<&Value>, key: &str) -> Option<f64> {
    num(cell_get(cell, key))
}

fn cell_int(cell: Option<&Value>, key: &str) -> Option<i64> {
    to_int(cell_get(cell, key))
}

/// 东财全量 ∪ 集思录三表 → `cb_terms` 行（按 zcode 升序）。纯函数（便于离线单测/复用）。
pub(crate) fn build_cb_terms_rows(
    em_rows: &[Value],
    jsl: &BTreeMap<String, BTreeMap<String, Value>>,
    latest_adj: &BTreeMap<String, AdjLog>,
    hist_count: &BTreeMap<String, i64>,
    asof_date: &str,
) -> Vec<Value> {
    let mut em_map: BTreeMap<String, &Value> = BTreeMap::new();
    for r in em_rows {
        let code = get_or_empty(r, "SECURITY_CODE").trim().to_string();
        if !code.is_empty() {
            em_map.insert(code, r);
        }
    }
    let empty = BTreeMap::new();
    let redeem_list = jsl.get("redeem_list").unwrap_or(&empty);
    let adjust_list = jsl.get("adjust_list").unwrap_or(&empty);
    let huishou_list = jsl.get("huishou_list").unwrap_or(&empty);
    let mut codes: BTreeSet<String> = BTreeSet::new();
    codes.extend(em_map.keys().cloned());
    codes.extend(redeem_list.keys().cloned());
    codes.extend(adjust_list.keys().cloned());
    codes.extend(huishou_list.keys().cloned());

    let mut records: Vec<Value> = Vec::with_capacity(codes.len());
    for code in &codes {
        let em: Option<&Value> = em_map.get(code).copied();
        let rd: Option<&Value> = redeem_list.get(code);
        let ad: Option<&Value> = adjust_list.get(code);
        let hs: Option<&Value> = huishou_list.get(code);
        let mut rec = Map::new();
        macro_rules! sset {
            ($k:expr, $v:expr) => {
                rec.insert($k.to_string(), opt_s_value($v))
            };
        }
        macro_rules! fset {
            ($k:expr, $v:expr) => {
                rec.insert($k.to_string(), opt_f_value($v))
            };
        }
        macro_rules! iset {
            ($k:expr, $v:expr) => {
                rec.insert($k.to_string(), opt_i_value($v))
            };
        }
        macro_rules! dset {
            ($k:expr, $v:expr) => {
                rec.insert($k.to_string(), opt_s_value($v))
            };
        }

        rec.insert("zcode".into(), Value::String(code.clone()));
        let bond_name = first_truthy([
            cell_get(em, "SECURITY_NAME_ABBR"),
            cell_get(rd, "bond_nm"),
            cell_get(ad, "bond_nm"),
            cell_get(hs, "bond_nm"),
        ])
        .and_then(|v| py_str(Some(v)));
        sset!("bond_name", bond_name.filter(|s| !s.is_empty()));
        rec.insert("asof_date".into(), Value::String(asof_date.to_string()));
        let stock_code = first_truthy([
            cell_get(em, "CONVERT_STOCK_CODE"),
            cell_get(rd, "stock_id"),
            cell_get(ad, "stock_id"),
            cell_get(hs, "stock_id"),
        ])
        .and_then(|v| py_str(Some(v)));
        sset!("stock_code", stock_code.filter(|s| !s.is_empty()));
        let stock_name = first_truthy([cell_get(rd, "stock_nm"), cell_get(ad, "stock_nm"), cell_get(hs, "stock_nm"), None])
            .and_then(|v| py_str(Some(v)));
        sset!("stock_name", stock_name.filter(|s| !s.is_empty()));
        let secucode = em.map(|e| get_or_empty(e, "SECUCODE")).unwrap_or_default();
        let exchange = secucode.rsplit_once('.').map(|(_, x)| x.to_ascii_uppercase());
        sset!("exchange", exchange);
        dset!("list_date", cell_date(em, "LISTING_DATE"));
        // 合同到期日只取集思录 maturity_dt：东财 EXPIRE_DATE 对已强赎债是赎回退市日
        dset!("maturity_date", cell_date(rd, "maturity_dt"));
        dset!("delist_date", cell_date(rd, "delist_dt").or_else(|| cell_date(em, "DELIST_DATE")));
        sset!("rating", opt_str(&cell_str(em, "RATING")));
        fset!("orig_iss_amt", cell_num(rd, "orig_iss_amt"));
        fset!("curr_iss_amt", cell_num(rd, "curr_iss_amt"));
        fset!("issue_scale", em.and_then(|e| to_float(e.get("ACTUAL_ISSUE_SCALE"))));
        fset!("convert_price", cell_num(rd, "convert_price").or_else(|| cell_num(ad, "convert_price")));
        dset!("convert_start", cell_date(rd, "convert_dt"));
        fset!("initial_transfer_price", em.and_then(|e| to_float(e.get("INITIAL_TRANSFER_PRICE"))));
        dset!("transfer_end_date", cell_date(em, "TRANSFER_END_DATE"));
        // 强赎 / 到期赎回（东财 SH 列 = 赎回；理由码只存原始值，不硬翻布尔）
        sset!("redeem_status", opt_str(&cell_str(rd, "redeem_flag")));
        sset!("redeem_icon", opt_str(&cell_str(rd, "redeem_icon")));
        fset!("redeem_trigger_price", cell_num(rd, "force_redeem_price"));
        fset!("redeem_trigger_ratio", cell_num(rd, "redeem_price_ratio"));
        fset!("redeem_real_price", cell_num(rd, "real_force_redeem_price"));
        dset!("redeem_dt", cell_date(rd, "redeem_dt"));
        dset!("redeem_notice_date", cell_date(em, "NOTICE_DATE_SH"));
        dset!("redeem_exec_start", cell_date(em, "EXECUTE_START_DATESH"));
        dset!("redeem_record_date", cell_date(em, "RECORD_DATE_SH"));
        fset!("redeem_price_exec", em.and_then(|e| to_float(e.get("EXECUTE_PRICE_SH"))));
        sset!("redeem_reason_code", opt_str(&cell_str(em, "EXECUTE_REASON_SH")));
        iset!("redeem_remain_days", cell_int(rd, "redeem_remain_days"));
        iset!("redeem_real_days", cell_int(rd, "redeem_real_days"));
        iset!("redeem_total_days", cell_int(rd, "redeem_total_days"));
        iset!("redeem_count_days", cell_int(rd, "redeem_count_days"));
        let rc = strip_html(&py_str(cell_get(rd, "redeem_count")).unwrap_or_default());
        sset!("redeem_count_text", opt_str(&rc));
        rec.insert(
            "at_maturity".into(),
            Value::Bool(cell_int(rd, "at_maturity").map(|x| x != 0).unwrap_or(false)),
        );
        // 下修
        let adate = cell_date(ad, "adjust_date");
        let adate = if adate.as_deref() == Some("2099-12-31") { None } else { adate };
        dset!("adjust_upcoming_date", adate);
        fset!("adjust_trigger_price", cell_num(ad, "threshold_value"));
        // lower_price_adj 游客口径全为 0.000（不可用）→ 0 视为缺省
        fset!("adjust_floor_price", cell_num(ad, "lower_price_adj").filter(|x| *x != 0.0));
        iset!("adjust_orders", cell_int(ad, "adjust_orders"));
        iset!("adjust_remain_days", cell_int(ad, "adjust_remain_days"));
        let hc = hist_count.get(code).copied().unwrap_or(0);
        let adj_hist = if redeem_list.contains_key(code) || hc != 0 { Some(hc) } else { None };
        iset!("adjust_hist_count", adj_hist);
        if let Some(la) = latest_adj.get(code) {
            if !la.meeting_date.is_empty() {
                dset!("last_adjust_meeting_date", Some(la.meeting_date.clone()));
            }
            fset!("last_adjust_prev_price", la.prev_transfer_price);
            fset!("last_adjust_new_price", la.new_transfer_price);
            if !la.meeting_date.is_empty() {
                dset!("last_adjust_effective_date", la.effective_date.clone());
            }
            fset!("last_adjust_floor_price", la.floor_price);
        }
        // 回售（东财 HS 列 = 回售）
        let tips = cell_str(hs, "_tips");
        let put_status = strip_html(&py_str(cell_get(hs, "time")).unwrap_or_default());
        sset!("put_status", opt_str(&put_status));
        if let Some(c) = PUT_WINDOW_RE.captures(&tips) {
            dset!("put_window_start", c.get(1).map(|m| m.as_str().to_string()));
            dset!("put_window_end", c.get(2).map(|m| m.as_str().to_string()));
        }
        dset!("put_next_date", cell_date(hs, "next_put_dt"));
        fset!("put_trigger_price", cell_num(hs, "put_convert_price"));
        fset!("put_convert_ratio", cell_num(hs, "put_convert_price_ratio"));
        let put_price = PUT_PRICE_RE
            .captures(&tips)
            .and_then(|c| c.get(1))
            .and_then(|m| num_str(m.as_str()))
            .or_else(|| cell_num(hs, "put_price"));
        fset!("put_price", put_price);
        dset!("put_notice_date", cell_date(em, "NOTICE_DATE_HS"));
        dset!("put_exec_start", cell_date(em, "EXECUTE_START_DATEHS"));
        dset!("put_exec_end", cell_date(em, "EXECUTE_END_DATE"));
        fset!("put_exec_price", em.and_then(|e| to_float(e.get("EXECUTE_PRICE_HS"))));
        sset!("put_reason_code", opt_str(&cell_str(em, "EXECUTE_REASON_HS")));
        // 注意：已强赎债 EXPIRE_DATE = 赎回退市日，不是合同到期日
        dset!("em_expire_date", cell_date(em, "EXPIRE_DATE"));
        dset!("em_cease_date", cell_date(em, "CEASE_DATE"));
        rec.insert("in_jisilu".into(), Value::Bool(rd.is_some() || ad.is_some() || hs.is_some()));
        rec.insert("in_eastmoney".into(), Value::Bool(em.is_some()));
        records.push(Value::Object(rec));
    }
    records
}

fn adj_from_row(r: &Value) -> Option<AdjLog> {
    let zcode = get_or_empty(r, "zcode");
    let meeting_date = date10(r.get("meeting_date")).unwrap_or_default();
    if zcode.is_empty() || meeting_date.is_empty() {
        return None;
    }
    Some(AdjLog {
        zcode,
        bond_name: get_or_empty(r, "bond_name"),
        meeting_date,
        prev_transfer_price: to_float(r.get("prev_transfer_price")),
        new_transfer_price: to_float(r.get("new_transfer_price")),
        effective_date: date10(r.get("effective_date")),
        floor_price: to_float(r.get("floor_price")),
        fetched_at: date10(r.get("fetched_at")),
    })
}

/// 刷新 `cb_terms.parquet`（条款快照，整表重建）+ 增量合并 `cb_adjust_logs.parquet`（下修历史）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_cb_terms(
    http: &dyn Http,
    root: &Path,
    asof_date: &str,
    interval: f64,
    _keep_jsonl: bool,
    full_adj: bool,
    workers: usize,
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let t0 = Instant::now();
    let cb_dir = root.join("ext_data").join("cb");
    std::fs::create_dir_all(&cb_dir).map_err(|e| format!("创建目录 {} 失败：{e}", cb_dir.display()))?;
    let tmp_dir = cb_dir.join("_tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建目录 {} 失败：{e}", tmp_dir.display()))?;
    let asof = match qcore::parse_date(asof_date.chars().take(10).collect::<String>().as_str()) {
        Some(d) => qcore::format_date(d),
        None => return Err(format!("asof_date 非法（需 YYYY-MM-DD）：{asof_date}")),
    };

    log(progress, "== cb_terms：东财 RPT_BOND_CB_LIST 全量（条款 SH/HS 字段）");
    let em_rows = dc_fetch_all(http, "RPT_BOND_CB_LIST", "", "PUBLIC_START_DATE", "-1", 500, interval, "cb_terms", progress)?;

    let mut jsl: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for name in ["redeem_list", "adjust_list", "huishou_list"] {
        match jsl_list(http, name) {
            Ok(m) => {
                log(progress, format!("cb_terms：集思录 {name} {} 只", m.len()));
                jsl.insert(name.to_string(), m);
            }
            Err(e) => {
                log(progress, format!("cb_terms：警告 集思录 {name} 失败（该组列留空）: {e}"));
                jsl.insert(name.to_string(), BTreeMap::new());
            }
        }
    }

    // ---- adj_logs 增量：state 记录每只债上次抓取日 ----
    let logs_path = cb_dir.join("cb_adjust_logs.parquet");
    let state_path = tmp_dir.join("cb_terms_state.json");
    let state: Value = if state_path.is_file() {
        std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    let mut adj_fetched: BTreeMap<String, String> = BTreeMap::new();
    if let Some(obj) = state.get("adj_fetched").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = py_str(Some(v)) {
                adj_fetched.insert(k.clone(), s);
            }
        }
    }
    let mut existing_logs: Vec<AdjLog> = Vec::new();
    if logs_path.is_file() {
        match read_parquet_rows(&logs_path, CB_ADJ_LOGS_COLUMNS) {
            Ok(rows) => existing_logs = rows.iter().filter_map(adj_from_row).collect(),
            Err(e) => log(progress, format!("cb_terms：警告 读取旧 cb_adjust_logs 失败（将重建）: {e}")),
        }
    }

    let today = today_str();
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    for name in ["redeem_list", "adjust_list", "huishou_list"] {
        if let Some(m) = jsl.get(name) {
            for (k, c) in m {
                names.entry(k.clone()).or_insert_with(|| get_or_empty(c, "bond_nm"));
            }
        }
    }
    let mut flagged: BTreeSet<String> = BTreeSet::new();
    if let Some(m) = jsl.get("adjust_list") {
        for (bid, c) in m {
            let v = get_or_empty(c, "adjust_date");
            let v = v.trim();
            if !v.is_empty() && v != "None" {
                flagged.insert(bid.clone());
            }
        }
    }
    if let Some(m) = jsl.get("huishou_list") {
        for (bid, c) in m {
            if strip_html(&get_or_empty(c, "time")).contains("下修") {
                flagged.insert(bid.clone());
            }
        }
    }
    let mut todo: Vec<String> = Vec::new();
    for bid in names.keys() {
        if full_adj || flagged.contains(bid) || !adj_fetched.contains_key(bid) {
            todo.push(bid.clone());
            continue;
        }
        let last = adj_fetched.get(bid).map(|s| s.chars().take(10).collect::<String>()).unwrap_or_default();
        let age = days_between(&today, &last).unwrap_or(999);
        if age >= 7 {
            todo.push(bid.clone());
        }
    }

    let mut fetched: Vec<AdjLog> = Vec::new();
    if !todo.is_empty() {
        log(
            progress,
            format!("cb_terms：adj_logs 抓取 {} 只（新债 / 下修中 / 超 7 天 / full_adj），并发 {workers}", todo.len()),
        );
        let idx = AtomicUsize::new(0);
        let (tx, rx) = mpsc::channel::<(String, Result<Vec<AdjLog>, String>)>();
        let n_threads = workers.max(1).min(todo.len());
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                let tx = tx.clone();
                let idx_ref = &idx;
                let todo_ref = &todo;
                let names_ref = &names;
                let today_ref = &today;
                s.spawn(move || loop {
                    let i = idx_ref.fetch_add(1, Ordering::SeqCst);
                    if i >= todo_ref.len() {
                        break;
                    }
                    let bid = &todo_ref[i];
                    let name = names_ref.get(bid).cloned().unwrap_or_default();
                    let res = jsl_adj_logs(http, bid, &name, today_ref);
                    if tx.send((bid.clone(), res)).is_err() {
                        break;
                    }
                });
            }
            drop(tx);
            let total = todo.len();
            let mut done = 0usize;
            for (bid, res) in rx {
                done += 1;
                match res {
                    Ok(rows) => {
                        fetched.extend(rows);
                        adj_fetched.insert(bid, today.clone());
                    }
                    Err(e) => log(progress, format!("cb_terms：警告 adj_logs {bid} 失败: {e}")),
                }
                if done % 80 == 0 {
                    log(progress, format!("  adj_logs: {done}/{total}"));
                }
            }
        });
    }

    let mut merged: BTreeMap<(String, String), AdjLog> = BTreeMap::new();
    for r in &existing_logs {
        merged.insert((r.zcode.clone(), r.meeting_date.clone()), r.clone());
    }
    for r in &fetched {
        merged.insert((r.zcode.clone(), r.meeting_date.clone()), r.clone());
    }
    let logs_rows: Vec<AdjLog> = merged.into_values().collect();
    let logs_values: Vec<Value> = logs_rows.iter().map(|r| r.to_value()).collect();
    let n_logs = rows_to_parquet(&logs_path, CB_ADJ_LOGS_COLUMNS, &logs_values)?;

    let mut latest_adj: BTreeMap<String, AdjLog> = BTreeMap::new();
    let mut hist_count: BTreeMap<String, i64> = BTreeMap::new();
    for r in &logs_rows {
        *hist_count.entry(r.zcode.clone()).or_insert(0) += 1;
        let replace = match latest_adj.get(&r.zcode) {
            None => true,
            Some(cur) => r.meeting_date > cur.meeting_date,
        };
        if replace {
            latest_adj.insert(r.zcode.clone(), r.clone());
        }
    }
    log(
        progress,
        format!(
            "cb_terms：adj_logs 合并后 {n_logs} 条 / {} 只（本次新抓 {} 条）",
            latest_adj.len(),
            fetched.len()
        ),
    );

    let records = build_cb_terms_rows(&em_rows, &jsl, &latest_adj, &hist_count, &asof);
    let n = rows_to_parquet(&cb_dir.join("cb_terms.parquet"), CB_TERMS_COLUMNS, &records)?;
    let state_new = json!({"asof_date": asof, "adj_fetched": adj_fetched});
    std::fs::write(
        &state_path,
        serde_json::to_string_pretty(&state_new).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写 {} 失败：{e}", state_path.display()))?;

    let count_of = |key: &str, val: &str| {
        records
            .iter()
            .filter(|r| r.get(key).and_then(|v| v.as_str()).map(|s| s == val).unwrap_or(false))
            .count()
    };
    let n_jisilu = records.iter().filter(|r| r.get("in_jisilu").and_then(|v| v.as_bool()) == Some(true)).count();
    let n_em = records.iter().filter(|r| r.get("in_eastmoney").and_then(|v| v.as_bool()) == Some(true)).count();
    let n_redeem_y = count_of("redeem_status", "Y");
    let n_put_ing = count_of("put_status", "回售中");
    log(
        progress,
        format!(
            "cb_terms 完成：{n} 行（集思录 {n_jisilu} / 东财 {n_em}；已公告强赎 {n_redeem_y}，回售中 {n_put_ing}），耗时 {:.1}s",
            t0.elapsed().as_secs_f64()
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::testutil::*;

    #[test]
    fn parse_adj_logs_html_reads_table_and_ignores_dash_and_header() {
        let html = r#"
        <table><thead><tr><th>转债名称</th><th>股东大会日</th></tr></thead>
        <tbody>
        <tr><td>兴业转债</td><td>2025-01-10</td><td>25.510</td><td>18.200</td><td>2025-01-17</td><td>16.000</td></tr>
        <tr><td>破坏行</td><td>--</td><td>1</td><td>2</td><td>3</td><td>4</td></tr>
        <tr><td>测试转债</td><td>2024-06-01</td><td>-</td><td>20.5</td><td>-</td><td>18.0</td></tr>
        </tbody></table>"#;
        let rows = parse_adj_logs_html(html, "113052", "兴业转债", "2025-02-01");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].zcode, "113052");
        assert_eq!(rows[0].meeting_date, "2025-01-10");
        assert_eq!(rows[0].prev_transfer_price, Some(25.51));
        assert_eq!(rows[0].new_transfer_price, Some(18.2));
        assert_eq!(rows[0].effective_date.as_deref(), Some("2025-01-17"));
        assert_eq!(rows[0].floor_price, Some(16.0));
        assert_eq!(rows[0].fetched_at.as_deref(), Some("2025-02-01"));
        assert_eq!(rows[1].meeting_date, "2024-06-01");
        assert_eq!(rows[1].prev_transfer_price, None);
        assert_eq!(rows[1].effective_date, None);
        // 无 <tr> 数据行 → 空
        assert!(parse_adj_logs_html("-", "113052", "x", "2025-02-01").is_empty());
        // bond_name 为空时回退到表内第一列
        let r2 = parse_adj_logs_html("<table><tr><td>表内名</td><td>2025-01-10</td><td>1</td><td>2</td><td>2025-01-17</td><td>3</td></tr></table>", "110000", "", "2025-02-01");
        assert_eq!(r2[0].bond_name, "表内名");
    }

    #[test]
    fn strip_html_removes_tags_and_collapses_space() {
        assert_eq!(strip_html("<b>已满足</b>&nbsp;5/15\n天"), "已满足 5/15 天");
        assert_eq!(strip_html(""), "");
    }

    #[test]
    fn build_cb_terms_rows_merges_eastmoney_and_jisilu() {
        let em_rows = vec![json!({
            "SECURITY_CODE": "113052",
            "SECUCODE": "113052.SH",
            "SECURITY_NAME_ABBR": "兴业转债",
            "CONVERT_STOCK_CODE": "601166",
            "LISTING_DATE": "2021-12-27 00:00:00",
            "DELIST_DATE": null,
            "RATING": "AAA",
            "ACTUAL_ISSUE_SCALE": 500.0,
            "INITIAL_TRANSFER_PRICE": 25.51,
            "TRANSFER_END_DATE": "2027-12-27",
            "NOTICE_DATE_SH": "2025-01-01",
            "EXECUTE_START_DATESH": "2025-01-08",
            "RECORD_DATE_SH": "2025-01-07",
            "EXECUTE_PRICE_SH": 100.5,
            "EXECUTE_REASON_SH": "5",
            "NOTICE_DATE_HS": "2025-05-01",
            "EXECUTE_START_DATEHS": "2025-05-08",
            "EXECUTE_END_DATE": "2025-05-14",
            "EXECUTE_PRICE_HS": 100.2,
            "EXECUTE_REASON_HS": "4",
            "EXPIRE_DATE": "2025-02-01",
            "CEASE_DATE": "2025-02-10",
        })];
        let mut jsl: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        let mut redeem = BTreeMap::new();
        redeem.insert(
            "113052".to_string(),
            json!({"bond_nm":"兴业转债","stock_id":"601166","stock_nm":"兴业银行","maturity_dt":"2028-03-25","delist_dt":"2025-02-10",
                   "orig_iss_amt":"500.000","curr_iss_amt":"12.345","convert_price":"18.200","convert_dt":"2022-06-27",
                   "redeem_flag":"Y","redeem_icon":"强赎","force_redeem_price":"18.41","redeem_price_ratio":"130%",
                   "real_force_redeem_price":"100.5","redeem_dt":"2025-02-01","redeem_remain_days":"3","redeem_real_days":"5",
                   "redeem_total_days":"15","redeem_count_days":"10","redeem_count":"<b>10/15</b> 天","at_maturity":"0"}),
        );
        let mut adjust = BTreeMap::new();
        adjust.insert(
            "113052".to_string(),
            json!({"bond_nm":"兴业转债","adjust_date":"2099-12-31","threshold_value":"0.85","lower_price_adj":"0.000",
                   "adjust_orders":"1","adjust_remain_days":"2"}),
        );
        let mut huishou = BTreeMap::new();
        huishou.insert(
            "113052".to_string(),
            json!({"bond_nm":"兴业转债","_tips":"回售期：2025-05-08 至 2025-05-14；回售价：100.20","time":"<b>回售中</b>",
                   "next_put_dt":"2025-05-08","put_convert_price":"18.41","put_convert_price_ratio":"70%","put_price":"100.0"}),
        );
        jsl.insert("redeem_list".into(), redeem);
        jsl.insert("adjust_list".into(), adjust);
        jsl.insert("huishou_list".into(), huishou);
        let mut latest = BTreeMap::new();
        latest.insert(
            "113052".to_string(),
            AdjLog {
                zcode: "113052".into(),
                bond_name: "兴业转债".into(),
                meeting_date: "2025-01-10".into(),
                prev_transfer_price: Some(25.51),
                new_transfer_price: Some(18.2),
                effective_date: Some("2025-01-17".into()),
                floor_price: Some(16.0),
                fetched_at: Some("2025-02-01".into()),
            },
        );
        let mut hist = BTreeMap::new();
        hist.insert("113052".to_string(), 2i64);

        let rows = build_cb_terms_rows(&em_rows, &jsl, &latest, &hist, "2026-12-25");
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r["zcode"], "113052");
        assert_eq!(r["bond_name"], "兴业转债");
        assert_eq!(r["asof_date"], "2026-12-25");
        assert_eq!(r["stock_code"], "601166");
        assert_eq!(r["stock_name"], "兴业银行");
        assert_eq!(r["exchange"], "SH");
        assert_eq!(r["list_date"], "2021-12-27");
        assert_eq!(r["maturity_date"], "2028-03-25");
        assert_eq!(r["delist_date"], "2025-02-10");
        assert_eq!(r["orig_iss_amt"].as_f64(), Some(500.0));
        assert_eq!(r["convert_price"].as_f64(), Some(18.2));
        assert_eq!(r["redeem_status"], "Y");
        assert_eq!(r["redeem_trigger_ratio"].as_f64(), Some(130.0));
        assert_eq!(r["redeem_remain_days"].as_i64(), Some(3));
        assert_eq!(r["redeem_count_text"], "10/15 天");
        assert_eq!(r["at_maturity"], false);
        // 2099-12-31 占位 → None；lower_price_adj 0 → None
        assert!(r["adjust_upcoming_date"].is_null());
        assert!(r["adjust_floor_price"].is_null());
        assert_eq!(r["adjust_hist_count"].as_i64(), Some(2));
        assert_eq!(r["last_adjust_meeting_date"], "2025-01-10");
        assert_eq!(r["last_adjust_prev_price"].as_f64(), Some(25.51));
        assert_eq!(r["last_adjust_effective_date"], "2025-01-17");
        // 回售：tips 正则优先
        assert_eq!(r["put_status"], "回售中");
        assert_eq!(r["put_window_start"], "2025-05-08");
        assert_eq!(r["put_window_end"], "2025-05-14");
        assert_eq!(r["put_price"].as_f64(), Some(100.2));
        assert_eq!(r["put_convert_ratio"].as_f64(), Some(70.0));
        assert_eq!(r["put_exec_end"], "2025-05-14");
        assert_eq!(r["em_expire_date"], "2025-02-01");
        assert_eq!(r["in_jisilu"], true);
        assert_eq!(r["in_eastmoney"], true);
        // 全部 63 列都有值（Map 大小 = 列数）
        assert_eq!(r.as_object().unwrap().len(), CB_TERMS_COLUMNS.len());
        assert_eq!(CB_TERMS_COLUMNS.len(), 61);
    }

    #[test]
    fn build_cb_terms_rows_jisilu_only_bond_without_em() {
        let em_rows: Vec<Value> = vec![];
        let mut jsl: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        let mut huishou = BTreeMap::new();
        huishou.insert("110001".to_string(), json!({"bond_nm":"仅集思录转债","time":"未到回售期","_tips":""}));
        jsl.insert("huishou_list".into(), huishou);
        let rows = build_cb_terms_rows(&em_rows, &jsl, &BTreeMap::new(), &BTreeMap::new(), "2026-12-25");
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r["bond_name"], "仅集思录转债");
        assert_eq!(r["put_status"], "未到回售期");
        // put_price 回退到 cell 的 put_price（缺省 None）
        assert!(r["put_price"].is_null());
        assert_eq!(r["in_jisilu"], true);
        assert_eq!(r["in_eastmoney"], false);
        assert!(r["adjust_hist_count"].is_null());
    }

    fn jsl_rows_body(rows: &str) -> String {
        format!(r#"{{"rows":[{rows}]}}"#)
    }

    #[test]
    fn run_cb_terms_end_to_end_and_incremental_skip() {
        let root = make_root("cbterms");
        let em_body = r#"{"success":true,"result":{"pages":1,"count":2,"data":[
            {"SECURITY_CODE":"113052","SECUCODE":"113052.SH","SECURITY_NAME_ABBR":"兴业转债","CONVERT_STOCK_CODE":"601166","LISTING_DATE":"2021-12-27 00:00:00","ISSUE_YEAR":"2021","RATING":"AAA","ACTUAL_ISSUE_SCALE":500.0,"INITIAL_TRANSFER_PRICE":25.51,"TRANSFER_END_DATE":"2027-12-27"},
            {"SECURITY_CODE":"127001","SECUCODE":"127001.SZ","SECURITY_NAME_ABBR":"东财独有转债","CONVERT_STOCK_CODE":"000001","LISTING_DATE":"2020-01-01 00:00:00"}
        ]}}"#;
        let redeem = jsl_rows_body(r#"{"id":"113052","cell":{"bond_nm":"兴业转债","stock_id":"601166","stock_nm":"兴业银行","maturity_dt":"2028-03-25","convert_price":"18.200","convert_dt":"2022-06-27","redeem_flag":"N","orig_iss_amt":"500"}}"#);
        let adjust = jsl_rows_body(r#"{"id":"113052","cell":{"bond_nm":"兴业转债","adjust_date":"","threshold_value":"0.85","lower_adj_price":"1"}}"#);
        let huishou = jsl_rows_body(r#"{"id":"113052","cell":{"bond_nm":"兴业转债","time":"未到回售期","_tips":"回售价：100.50"}}"#);
        let adj_html = r#"<table><tr><td>兴业转债</td><td>2025-01-10</td><td>25.510</td><td>18.200</td><td>2025-01-17</td><td>16.000</td></tr><tr><td>兴业转债</td><td>2024-06-01</td><td>20.100</td><td>18.200</td><td>2024-06-08</td><td>16.000</td></tr></table>"#;
        let http = FakeHttp::new()
            .with(&format!("{JSL_BASE}/redeem_list/"), &redeem)
            .with(&format!("{JSL_BASE}/adjust_list/"), &adjust)
            .with(&format!("{JSL_BASE}/huishou_list/"), &huishou)
            .with(&format!("{JSL_BASE}/adj_logs/?bond_id=113052&adj_type=D"), adj_html)
            .with(&dc_url("RPT_BOND_CB_LIST", "", 1, 500, "PUBLIC_START_DATE", "-1"), em_body);
        let mut lines = Vec::new();
        let mut prog = |l: &str| lines.push(l.to_string());
        run_cb_terms(&http, &root, "2026-12-25", 0.0, false, false, 2, &mut prog).unwrap();

        let terms = root.join("ext_data/cb/cb_terms.parquet");
        let rows = query_file(&terms, "zcode, bond_name, asof_date, stock_code, maturity_date, convert_price, redeem_status, adjust_hist_count, last_adjust_meeting_date, last_adjust_new_price, put_status, put_price, in_jisilu, in_eastmoney ORDER BY zcode");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].as_deref(), Some("113052"));
        assert_eq!(rows[0][2].as_deref(), Some("2026-12-25"));
        assert_eq!(rows[0][4].as_deref(), Some("2028-03-25"));
        assert_eq!(rows[0][5].as_deref(), Some("18.2"));
        assert_eq!(rows[0][6].as_deref(), Some("N"));
        assert_eq!(rows[0][7].as_deref(), Some("2"));
        assert_eq!(rows[0][8].as_deref(), Some("2025-01-10"));
        assert_eq!(rows[0][9].as_deref(), Some("18.2"));
        assert_eq!(rows[0][10].as_deref(), Some("未到回售期"));
        assert_eq!(rows[0][11].as_deref(), Some("100.5"));
        assert_eq!(rows[0][12].as_deref(), Some("true"));
        assert_eq!(rows[0][13].as_deref(), Some("true"));
        // 东财独有
        assert_eq!(rows[1][0].as_deref(), Some("127001"));
        assert_eq!(rows[1][12].as_deref(), Some("false"));
        assert_eq!(rows[1][13].as_deref(), Some("true"));

        let logs = root.join("ext_data/cb/cb_adjust_logs.parquet");
        let lr = query_file(&logs, "zcode, meeting_date, prev_transfer_price, new_transfer_price, effective_date, floor_price, fetched_at ORDER BY meeting_date");
        assert_eq!(lr.len(), 2);
        // 按 meeting_date 升序：2024-06-01 在前，2025-01-10 在后
        assert_eq!(lr[0][1].as_deref(), Some("2024-06-01"));
        assert_eq!(lr[1][1].as_deref(), Some("2025-01-10"));
        assert_eq!(lr[1][2].as_deref(), Some("25.51"));
        assert_eq!(lr[1][4].as_deref(), Some("2025-01-17"));
        assert!(lines.iter().any(|l| l.contains("cb_terms 完成：2 行（集思录 1 / 东财 2")), "{lines:?}");
        let state = std::fs::read_to_string(root.join("ext_data/cb/_tmp/cb_terms_state.json")).unwrap();
        assert!(state.contains("adj_fetched") && state.contains("113052"), "{state}");

        // 第二次运行：state 记录当天已抓且不在下修中（adjust_date 为空）→ 不再请求 adj_logs
        let before = http.calls().iter().filter(|c| c.url.contains("/adj_logs/")).count();
        let mut lines2 = Vec::new();
        let mut prog2 = |l: &str| lines2.push(l.to_string());
        run_cb_terms(&http, &root, "2026-12-25", 0.0, false, false, 2, &mut prog2).unwrap();
        let after = http.calls().iter().filter(|c| c.url.contains("/adj_logs/")).count();
        assert_eq!(before, 1);
        assert_eq!(after, 1, "第二次运行不应重复抓取未到期且非下修中的 adj_logs");
        // 历史合并保留 2 条
        let lr2 = query_file(&logs, "count(*)");
        assert_eq!(lr2[0][0].as_deref(), Some("2"));

        // full_adj=true：强制重抓并可新增 meeting_date 行
        let adj_html2 = r#"<table><tr><td>兴业转债</td><td>2025-01-10</td><td>25.510</td><td>18.200</td><td>2025-01-17</td><td>16.000</td></tr><tr><td>兴业转债</td><td>2023-03-01</td><td>30.000</td><td>25.510</td><td>2023-03-08</td><td>22.000</td></tr></table>"#;
        let http2 = FakeHttp::new()
            .with(&format!("{JSL_BASE}/redeem_list/"), &redeem)
            .with(&format!("{JSL_BASE}/adjust_list/"), &adjust)
            .with(&format!("{JSL_BASE}/huishou_list/"), &huishou)
            .with(&format!("{JSL_BASE}/adj_logs/?bond_id=113052&adj_type=D"), adj_html2)
            .with(&dc_url("RPT_BOND_CB_LIST", "", 1, 500, "PUBLIC_START_DATE", "-1"), em_body);
        let mut prog3 = |_: &str| {};
        run_cb_terms(&http2, &root, "2026-12-26", 0.0, false, true, 1, &mut prog3).unwrap();
        let lr3 = query_file(&logs, "meeting_date ORDER BY meeting_date");
        assert_eq!(lr3.len(), 3);
        assert_eq!(lr3[0][0].as_deref(), Some("2023-03-01"));
        // 旧行（2024-06-01）保留，新抓 2023-03-01 加入，2025-01-10 覆盖
        assert_eq!(lr3[1][0].as_deref(), Some("2024-06-01"));
        assert_eq!(lr3[2][0].as_deref(), Some("2025-01-10"));
    }

    #[test]
    fn invalid_asof_date_is_rejected() {
        let root = make_root("cbterms_bad");
        let http = FakeHttp::new();
        let mut prog = |_: &str| {};
        let err = run_cb_terms(&http, &root, "2026/12/25", 0.0, false, false, 1, &mut prog).unwrap_err();
        assert!(err.contains("asof_date 非法"), "{err}");
    }
}
