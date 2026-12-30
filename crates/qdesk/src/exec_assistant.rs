//! 「实盘执行助手」页面（左导航 tab 17）：1 万元 ETF 三资产再平衡（510300 40% / 513100 30% / 518880 30%，
//! 每 250 个交易日年度再平衡）的调仓清单：输入投入资金与当前持仓 → 按最新收盘价计算目标份额、
//! 单边费用（佣金万 3 / 单笔最低 5 元，ETF 免印花税与过户费，滑点 5bp）与偏离 → 年度再平衡提醒 →
//! 导出 CSV。研究结论来自 docs/small-capital-1w-etf.md（P3，t76 后复权口径）：仅边缘方案（DSR 0.549），不保证收益。
//!
//! 数据来源：本地 ETF 日线分片库 `<db_dir>/etf_daily.duckdb`（表 `data`），只读打开，不回退 Parquet。

use std::collections::HashMap;

use eframe::egui;
use egui::{Align, Layout, RichText};
use qpaper::etf3::{ETF3_REBALANCE_DAYS, ETF3_TARGET};
use qpaper::Plan;
use qcore::parse_date;

use crate::theme::*;

/// 执行助手页状态（tab = 17）。
pub struct ExecState {
    /// 投入资金（元）：可用现金 + 当前持仓市值，默认 10000。
    pub capital: String,
    /// 当前持有份额（与 `ETF3_TARGET` 同序：510300 / 513100 / 518880）。
    pub held: [String; 3],
    /// 再平衡锚点起始日（起始日后第一个三只 ETF 都有行情的交易日为第 0 日，每 250 日一次信号）。
    pub start: String,
    pub plan: Option<Plan>,
    pub plan_err: Option<String>,
    pub data_source: String,
    pub loaded: bool,
    pub calc_secs: f64,
    pub csv_msg: Option<String>,
    /// 从虚拟资金池 etf3 池载入持仓时记录的池号。
    pub filled_from: String,
}

impl ExecState {
    pub fn new() -> Self {
        Self {
            capital: "10000".to_string(),
            held: ["0".to_string(), "0".to_string(), "0".to_string()],
            start: "2014-01-01".to_string(),
            plan: None,
            plan_err: None,
            data_source: String::new(),
            loaded: false,
            calc_secs: 0.0,
            csv_msg: None,
            filled_from: String::new(),
        }
    }

    /// 从虚拟资金池的 etf3 池载入持仓与资金（界面内存传递，不额外打开账本库）。
    pub fn fill_from_pool(&mut self, pool_id: &str, capital: f64, start: &str, held_qty: [i64; 3]) {
        self.capital = format!("{:.0}", capital);
        for j in 0..3 {
            self.held[j] = held_qty[j].to_string();
        }
        if parse_date(start).is_some() {
            self.start = start.to_string();
        }
        self.filled_from = pool_id.to_string();
        self.csv_msg = None;
        self.recompute();
    }

    /// 按当前输入重新生成清单（读 ETF 分片库一次，通常 < 0.1s）。
    pub fn recompute(&mut self) {
        let t0 = std::time::Instant::now();
        self.plan = None;
        self.plan_err = None;
        let res = (|| -> Result<(Plan, String), String> {
            let data = qpaper::Etf3Data::load().map_err(|e| format!("{e:#}"))?;
            let capital: f64 = self
                .capital
                .replace(',', "")
                .trim()
                .parse()
                .map_err(|_| format!("投入资金不是有效数字（当前「{}」）", self.capital))?;
            let mut holdings: HashMap<String, i64> = HashMap::new();
            for (j, (sym, _, _)) in ETF3_TARGET.iter().enumerate() {
                let raw = self.held[j].replace(',', "").trim().to_string();
                let q: i64 = if raw.is_empty() {
                    0
                } else {
                    raw.parse()
                        .map_err(|_| format!("{sym} 当前持有份额不是整数（当前「{}」）", self.held[j]))?
                };
                holdings.insert((*sym).to_string(), q);
            }
            let start = parse_date(self.start.trim());
            let p = qpaper::etf3::plan(capital, &holdings, &data, start).map_err(|e| format!("{e:#}"))?;
            Ok((p, data.source.clone()))
        })();
        match res {
            Ok((p, src)) => {
                self.plan = Some(p);
                self.data_source = src;
            }
            Err(e) => self.plan_err = Some(e),
        }
        self.calc_secs = t0.elapsed().as_secs_f64();
        self.loaded = true;
    }

    /// 导出 CSV 到 `<db_dir 的上级>/.cache/exec_assistant/plan_YYYYMMDD.csv`。
    fn export_csv(&mut self) {
        let Some(p) = &self.plan else {
            return;
        };
        let cache = qdata::db::default_db_path()
            .parent()
            .map(|d| d.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from(".cache"));
        let dir = cache.join("exec_assistant");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.csv_msg = Some(format!("创建导出目录失败：{e}"));
            return;
        }
        let path = dir.join(format!("plan_{}.csv", p.asof.replace('-', "")));
        match std::fs::write(&path, qpaper::etf3::plan_csv(p)) {
            Ok(_) => self.csv_msg = Some(format!("已导出调仓清单（UTF-8 带 BOM，可直接用 Excel 打开）：{}", path.display())),
            Err(e) => self.csv_msg = Some(format!("导出失败：{e}")),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.loaded {
            self.recompute();
        }
        let mut do_recalc = false;
        let mut do_export = false;
        let mut do_reset = false;

        // ---------- 顶部：标题 + 数据截至 + 风险提示 ----------
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    serif("实盘执行助手：1 万元 ETF 三资产再平衡", FS_H2 + 2.0, TEXT).strong(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(p) = &self.plan {
                        pill_info(ui, "ETF 行情截至", &p.asof);
                    }
                    ui.add_space(6.0);
                    if !self.data_source.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "数据源：ETF 日线分片库 etf_daily.duckdb（只读）· 计算耗时 {:.2}s",
                                self.calc_secs
                            ))
                            .size(FS_MICRO)
                            .color(FAINT),
                        );
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "510300 沪深300ETF 40% ｜ 513100 纳指ETF 30% ｜ 518880 黄金ETF 30% ｜ 每 250 个交易日（约 1 年）再平衡 ｜ ETF 100 份整手",
                )
                .size(FS_SMALL)
                .color(MUTED),
            );
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(tint(ACCENT, 14))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(
                            "研究结论（docs/small-capital-1w-etf.md · P3，t76 后复权口径）：1 万元小资金下这只是「最不坏」的边缘方案——年化 11.51%、最大回撤 22.8%、Sharpe 0.89、DSR 0.549、真实净超额 t 1.35（DSR 0.5–0.95 且 t<3：仅模拟盘/小仓位，不能证明有真实优势）；P3eq 等权 12.15% / 19.6% / 0.96 / DSR 0.635 / t 1.35（2013-07-29 起，1 万→40,956 / 44,095 元）。原 t65 的 13.10% / 29.2% / 0.87 / DSR 0.512 是 510300 减法前复权（qfq）口径的高估值，以 t76 后复权为准（docs/t76-reconciliation.md）。不保证收益，也不构成投资建议。",
                        )
                        .size(FS_SMALL)
                        .color(TEXT),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(
                            "清单按最新收盘价 + 固定费用假设估算（佣金万 3、单笔最低 5 元；ETF 免印花税/过户费；滑点 5bp）；实际成交价、费用与到账份额以券商为准。",
                        )
                        .size(FS_MICRO)
                        .color(MUTED),
                    );
                });
        });
        ui.add_space(10.0);

        // ---------- 输入 ----------
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "输入：投入资金与当前持仓");
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(10.0, 8.0);
                field(ui, "投入资金(元) = 现金 + 持仓市值", |ui| {
                    input(ui, &mut self.capital, 120.0, "默认 10000");
                });
                field(ui, "再平衡锚点起始日", |ui| {
                    input(ui, &mut self.start, 100.0, "YYYY-MM-DD");
                });
                field(ui, "510300 当前持有(份)", |ui| {
                    input(ui, &mut self.held[0], 84.0, "0");
                });
                field(ui, "513100 当前持有(份)", |ui| {
                    input(ui, &mut self.held[1], 84.0, "0");
                });
                field(ui, "518880 当前持有(份)", |ui| {
                    input(ui, &mut self.held[2], 84.0, "0");
                });
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if primary_button_sized(ui, "生成调仓清单", true, 116.0, 30.0) {
                    do_recalc = true;
                }
                ui.add_space(6.0);
                if ghost_button(ui, "导出 CSV") {
                    do_export = true;
                }
                ui.add_space(6.0);
                if ghost_button(ui, "清空持仓（重新建仓）") {
                    do_reset = true;
                }
                if !self.filled_from.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!("已从虚拟资金池 {} 载入持仓与初始资金", self.filled_from))
                            .size(FS_MICRO)
                            .color(ACCENT),
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("首次建仓：持仓填 0、资金填计划投入金额；已持有：把现金与持仓市值相加填入")
                            .size(FS_MICRO)
                            .color(FAINT),
                    );
                });
            });
        });
        ui.add_space(10.0);

        // ---------- 错误 ----------
        if let Some(err) = self.plan_err.clone() {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("无法生成清单").size(FS_H2).color(UP).strong());
                ui.add_space(2.0);
                ui.label(RichText::new(err).size(FS_SMALL).color(UP));
            });
            ui.add_space(10.0);
        }

        // ---------- 结果 ----------
        if let Some(p) = self.plan.clone() {
            let max_drift = p
                .legs
                .iter()
                .map(|l| l.drift_before.abs())
                .fold(0.0f64, f64::max);

            // 资金分配与单边费用
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "资金分配与单边费用（按最新收盘价）");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "总资金 {} ｜ 持仓市值 {} ｜ 可用现金 {}",
                                fmt_money(p.capital),
                                fmt_money(p.market_value),
                                fmt_money(p.cash)
                            ))
                            .size(FS_SMALL)
                            .color(MUTED),
                        );
                    });
                });
                ui.add_space(6.0);
                egui::Grid::new("exec_alloc_grid")
                    .num_columns(10)
                    .spacing([14.0, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        for h in [
                            "代码",
                            "名称",
                            "目标权重",
                            "最新收盘",
                            "目标份额",
                            "当前份额",
                            "目标金额",
                            "实际占比",
                            "当前偏离",
                            "单边费用",
                        ] {
                            hcell(ui, h);
                        }
                        ui.end_row();
                        for l in &p.legs {
                            ui.label(mono(&l.symbol, FS_SMALL, TEXT));
                            ui.label(RichText::new(&l.name).size(FS_SMALL).color(TEXT));
                            ui.label(mono(format!("{:.0}%", l.weight * 100.0), FS_SMALL, MUTED));
                            ui.label(mono(format!("{:.3}", l.price), FS_SMALL, TEXT));
                            ui.label(mono(
                                format!("{} 份（{} 手）", l.target_qty, l.target_qty / 100),
                                FS_SMALL,
                                TEXT,
                            ));
                            ui.label(mono(format!("{}", l.held_qty), FS_SMALL, MUTED));
                            ui.label(mono(
                                fmt_money(l.target_qty as f64 * l.price),
                                FS_SMALL,
                                TEXT,
                            ));
                            let actual = if p.capital > 0.0 {
                                l.target_qty as f64 * l.price / p.capital
                            } else {
                                0.0
                            };
                            ui.label(mono(format!("{:.1}%", actual * 100.0), FS_SMALL, TEXT));
                            ui.label(mono(
                                format!("{:+.1}%", l.drift_before * 100.0),
                                FS_SMALL,
                                if l.drift_before.abs() > 0.001 { UP } else { MUTED },
                            ));
                            // 单边费用：按该资产目标金额买入（或实际委托金额）的佣金
                            let (fee, rate_note) = if l.delta_qty > 0 {
                                (l.fee, "买入")
                            } else if l.delta_qty < 0 {
                                (l.fee, "卖出")
                            } else if l.target_qty > 0 {
                                (
                                    qpaper::etf3_fee().buy_fee(l.target_qty as f64 * l.price),
                                    "买入",
                                )
                            } else {
                                (0.0, "—")
                            };
                            ui.label(mono(
                                if fee > 0.0 {
                                    format!("{:.2} 元（{}）", fee, rate_note)
                                } else {
                                    "—".to_string()
                                },
                                FS_SMALL,
                                TEXT,
                            ));
                            ui.end_row();
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "费用口径：佣金 0.03%（万 3），单笔最低 5 元；ETF 免印花税、免过户费；买入参考价 = 收盘价 × 1.0005（滑点 5bp），卖出 × 0.9995。单边费用 = max(金额 × 0.0003, 5)。三只 ETF 各买 1 手（100 份）时：510300 ≈ {:.0} 元、513100 ≈ {:.0} 元、518880 ≈ {:.0} 元。",
                            p.legs.get(0).map(|l| l.price * 100.0).unwrap_or(0.0),
                            p.legs.get(1).map(|l| l.price * 100.0).unwrap_or(0.0),
                            p.legs.get(2).map(|l| l.price * 100.0).unwrap_or(0.0),
                        ))
                        .size(FS_MICRO)
                        .color(MUTED),
                    );
                });
            });
            ui.add_space(10.0);

            // 年度再平衡提醒
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                section_title(ui, "年度再平衡提醒");
                ui.add_space(4.0);
                if p.signal_today {
                    ui.label(
                        RichText::new(format!(
                            "今日（{}）是再平衡信号日：今日收盘按下方清单确定委托，下一交易日开盘执行（T+1，开盘价 ± 滑点 5bp）。",
                            p.next_signal
                        ))
                        .size(FS_BODY)
                        .color(ACCENT)
                        .strong(),
                    );
                } else if !p.next_signal.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "距下一次年度再平衡信号日 {} 还有 {} 个交易日（每 {} 个交易日一次：信号日收盘生成清单，下一交易日开盘执行）。",
                            p.next_signal, p.next_signal_days, ETF3_REBALANCE_DAYS
                        ))
                        .size(FS_BODY)
                        .color(TEXT),
                    );
                } else if p.next_signal_days > 0 {
                    ui.label(
                        RichText::new(format!(
                            "距下一次年度再平衡信号日还有 {} 个交易日（超出当前行情日历）：每 {} 个交易日一次，信号日收盘生成清单，下一交易日开盘执行。",
                            p.next_signal_days, ETF3_REBALANCE_DAYS
                        ))
                        .size(FS_BODY)
                        .color(TEXT),
                    );
                } else {
                    ui.label(
                        RichText::new("起始日之后没有足够的三只 ETF 共同行情来定位再平衡锚点，请把起始日提前。")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                }
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "当前相对目标权重的最大偏离：{:.1}%（偏离 = 当前市值占比 − 目标权重；回测口径只在 250 日信号日调仓，不按偏离阈值择时）。",
                        max_drift * 100.0
                    ))
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            });
            ui.add_space(10.0);

            // 调仓清单
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "调仓清单（按最新收盘价估算，100 份整数倍）");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ghost_button(ui, "导出 CSV") {
                            do_export = true;
                        }
                    });
                });
                ui.add_space(6.0);
                let pending: Vec<_> = p
                    .legs
                    .iter()
                    .filter(|l| l.delta_qty != 0)
                    .collect();
                if pending.is_empty() {
                    ui.label(
                        RichText::new("当前持仓已符合目标份额，无需调仓；下一次再平衡前持有不动。")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                } else {
                    egui::Grid::new("exec_plan_grid")
                        .num_columns(8)
                        .spacing([14.0, 6.0])
                        .striped(true)
                        .show(ui, |ui| {
                            for h in [
                                "方向",
                                "代码",
                                "名称",
                                "委托份额",
                                "参考价",
                                "预估金额",
                                "预估费用",
                                "说明",
                            ] {
                                hcell(ui, h);
                            }
                            ui.end_row();
                            for l in &pending {
                                let (dir, col, note) = if l.delta_qty > 0 {
                                    (
                                        "买入",
                                        UP,
                                        if l.held_qty == 0 { "建仓" } else { "加仓至目标权重" },
                                    )
                                } else {
                                    (
                                        "卖出",
                                        DOWN,
                                        if l.target_qty == 0 { "清仓" } else { "减仓至目标权重" },
                                    )
                                };
                                ui.label(RichText::new(dir).size(FS_SMALL).color(col).strong());
                                ui.label(mono(&l.symbol, FS_SMALL, TEXT));
                                ui.label(RichText::new(&l.name).size(FS_SMALL).color(TEXT));
                                ui.label(mono(
                                    format!("{} 份", l.delta_qty.abs()),
                                    FS_SMALL,
                                    TEXT,
                                ));
                                ui.label(mono(format!("{:.3}", l.price), FS_SMALL, TEXT));
                                ui.label(mono(fmt_money(l.amount), FS_SMALL, TEXT));
                                ui.label(mono(format!("{:.2} 元", l.fee), FS_SMALL, TEXT));
                                ui.label(RichText::new(note).size(FS_SMALL).color(MUTED));
                                ui.end_row();
                            }
                        });
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "卖出合计 {}（费用 {:.2}） ｜ 买入合计 {}（费用 {:.2}） ｜ 预估费用合计 {} ｜ 执行后现金 {}",
                            fmt_money(p.sell_amount),
                            p.sell_fee,
                            fmt_money(p.buy_amount),
                            p.buy_fee,
                            fmt_money(p.est_fee),
                            fmt_money(p.cash_after)
                        ))
                        .size(FS_SMALL)
                        .color(TEXT)
                        .strong(),
                    );
                }
                ui.add_space(4.0);
                ui.label(RichText::new(&p.note).size(FS_MICRO).color(FAINT));
                if let Some(msg) = &self.csv_msg {
                    ui.add_space(4.0);
                    ui.label(RichText::new(msg).size(FS_MICRO).color(ACCENT));
                }
            });
            ui.add_space(10.0);

            // 口径
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                section_title(ui, "口径与执行步骤");
                ui.add_space(4.0);
                for line in [
                    "① 规则（t65/t76 回测口径）：2014 年起，起始日之后第一个三只 ETF 都有行情的交易日为第 0 日，此后每 250 个交易日为再平衡信号日；信号日收盘生成清单，下一交易日开盘按开盘价 ± 5bp 滑点成交，100 份整数倍，T+1。",
                    "② 本清单为「此刻按最新收盘价」的离线估算：目标份额 = floor(总资金 × 目标权重 ÷ (收盘价 × 1.0005) ÷ 100) × 100，并保证每笔买入金额 + 佣金 ≤ 预算；现金不足时从最大买入腿逐手撤单。",
                    "③ 主口径为后复权（等价东财 fqt=2，分红不再投；t76 核对：510300 表内 close 是减法前复权价，旧 qfq 数字已废弃）；含分红再投敏感性 P3 11.45% / 23.6% / 0.86 / DSR 0.504。回测不含申赎折溢价与盘中滑点变化；ETF 管理费/托管费已体现在净值中。历史回测不代表未来收益。",
                    "④ 实盘步骤：本页导出 CSV → 打开券商 App/PC → 先执行卖出、资金到账后按清单买入 → 成交后回到「虚拟资金池」用 ETF 三资产模板池按真实价格日频追踪，或把成交份额填回本页复核。",
                ] {
                    ui.label(RichText::new(line).size(FS_SMALL).color(MUTED));
                    ui.add_space(2.0);
                }
            });
        }
        ui.add_space(16.0);

        if do_recalc {
            self.recompute();
        }
        if do_reset {
            self.held = ["0".to_string(), "0".to_string(), "0".to_string()];
            self.filled_from.clear();
            self.recompute();
        }
        if do_export {
            self.export_csv();
        }
    }
}

impl Default for ExecState {
    fn default() -> Self {
        Self::new()
    }
}

fn hcell(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(FS_MICRO).color(FAINT));
}

fn field(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new(label).size(FS_MICRO).color(FAINT));
        add(ui);
    });
}

fn input(ui: &mut egui::Ui, s: &mut String, width: f32, hint: &str) {
    ui.add(
        egui::TextEdit::singleline(s)
            .desired_width(width)
            .margin(egui::Margin::symmetric(8, 6))
            .hint_text(hint),
    );
}
