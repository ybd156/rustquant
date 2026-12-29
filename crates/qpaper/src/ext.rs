//! 扩展数据读取（B_all5 多因子需要）：通过 `qdata::ext` 的 DB 优先接口读取，不再直读原始 Parquet。
//!
//! - 季度财务：`qdata::ext::read_fin_quarterly`（分片库 `fin_quarterly` 优先，回退 `ext_data/fin/fin_quarterly.parquet`；PIT：`notice_date` 次一交易日才可用）
//! - 每日市值/换手：`qdata::ext::cap_years` / `read_cap_year`（分片库 `mv` 优先，回退 `reference/share_capital_daily/<YYYY>.parquet`）
//! - 筹码平均成本：`qdata::ext::chip_years` / `read_chip_year`（分片库 `chip` 优先，回退 `reference/chip_distribution_daily/<YYYY>.parquet`）
//!
//! 只做「按区间/标的过滤 + 按代码索引」，因子合成在 [`crate::screen`] 里完成。

use std::collections::HashMap;

use anyhow::Result;
use qcore::{civil_from_days, Date};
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
        let mut out = ExtData::default();

        // 1) 季度财务：保留 to 之前（含当天公告）的行即可
        match qdata::ext::read_fin_quarterly(store) {
            Ok(rows) => {
                let mut by_code: HashMap<String, Vec<FinRec>> = HashMap::new();
                for r in rows {
                    let Some(notice_date) = r.notice_date else {
                        continue;
                    };
                    if notice_date > to {
                        continue;
                    }
                    by_code
                        .entry(r.code.trim().to_string())
                        .or_default()
                        .push(FinRec {
                            report_date: r.report_date,
                            notice_date,
                            eps: r.basic_eps,
                            bps: r.bps,
                            netprofit: r.parent_netprofit,
                        });
                }
                for (c, mut v) in by_code {
                    v.sort_by(|a, b| {
                        a.report_date
                            .cmp(&b.report_date)
                            .then(a.notice_date.cmp(&b.notice_date))
                    });
                    out.fin.insert(c, v);
                }
            }
            // 分片库无该数据集且原始 Parquet 缺失：跳过（对应因子为 NaN），与旧行为一致。
            Err(e) if is_missing_data(&e) => {}
            Err(e) => return Err(e),
        }

        // 2) 每日市值/换手、筹码平均成本：按年度分片/文件读，只留区间内且 md 里有的标的
        let (y0, _, _) = civil_from_days(from);
        let (y1, _, _) = civil_from_days(to);
        for y in qdata::ext::cap_years(store)
            .into_iter()
            .filter(|y| (y0..=y1).contains(y))
        {
            for row in qdata::ext::read_cap_year(store, y)? {
                if row.date < from || row.date > to {
                    continue;
                }
                let s = row.symbol.trim();
                if !md.symbol_id.contains_key(s) {
                    continue;
                }
                out.cap.entry(s.to_string()).or_default().push((
                    row.date,
                    CapDay {
                        total_mv: row.total_mv,
                        turnover: row.turnover_rate_f,
                    },
                ));
            }
        }
        for y in qdata::ext::chip_years(store)
            .into_iter()
            .filter(|y| (y0..=y1).contains(y))
        {
            for row in qdata::ext::read_chip_year(store, y)? {
                if row.date < from || row.date > to {
                    continue;
                }
                let s = row.symbol.trim();
                if !md.symbol_id.contains_key(s) {
                    continue;
                }
                if !row.weight_avg.is_finite() || row.weight_avg <= 0.0 {
                    continue;
                }
                out.chip
                    .entry(s.to_string())
                    .or_default()
                    .push((row.date, row.weight_avg));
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
        v.binary_search_by_key(&date, |x| x.0).ok().map(|i| v[i].1)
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

/// qdata 扩展读取在「分片库不可用且原始 Parquet 缺失」时返回的错误。
fn is_missing_data(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("缺少 ") || s.contains("No such file") || s.contains("not found")
}
