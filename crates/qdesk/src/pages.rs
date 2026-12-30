//! 页面视图：回测工作台（报告）、选股扫描、数据管理。

use eframe::egui;
use egui::{Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, Pos2, RichText, Sense, Stroke, Vec2};
use qcore::format_date;

use crate::analysis::SymbolChart;
use crate::charts;
use crate::params::*;
use crate::theme::*;
use crate::{App, HistEntry};

pub mod quark;
pub mod ext;
pub mod daily_sync;

const REPORT_TABS: [&str; 4] = ["交易记录", "每日收益", "个股K线", "绩效分析"];
/// 工作台 5 张 KPI 卡的统一行高（含卡片内边距）。
const KPI_ROW_H: f32 = 92.0;
/// 运行记录详情栏宽度。
const HIST_DETAIL_W: f32 = 284.0;

impl App {
    // ==================== 回测工作台 ====================
    pub fn workbench_view(&mut self, ui: &mut egui::Ui) {
        if self.busy {
            busy_view(
                ui,
                "正在计算回测…",
                "优先读取二进制快照（不占用 DuckDB 写锁）；快照缺失或数据更新时从只读数据库载入，实际来源与耗时见运行日志",
            );
            return;
        }
        let Some(out) = self.out.as_ref() else {
            hero_view(ui);
            return;
        };
        let mut tab = self.report_tab;
        let mut sel = self.symbol_sel;
        let mut chart_tab = self.wb_chart_tab.min(3);
        let mut want_export = false;
        let mut goto_history = false;

        // ---- 报告头 ----
        ui.horizontal(|ui| {
            pill(ui, &out.strategy_disp, ACCENT);
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "{} ~ {}   ·   {} 个交易日   ·   基准 沪深300",
                    date_full(out.start),
                    date_full(out.end),
                    out.n_days
                ))
                .size(FS_BODY)
                .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ghost_button(ui, "导出回测结果") {
                    want_export = true;
                }
            });
        });
        ui.add_space(10.0);

        let m = &out.metrics;
        let an = &out.analytics;
        let base = out.equity.first().copied().filter(|v| *v > 0.0).unwrap_or(1.0);
        let nav: Vec<f64> = out.equity.iter().map(|e| e / base).collect();
        let dd_date = out
            .dates
            .get(an.max_dd_idx)
            .map(|d| date_full(*d))
            .unwrap_or_else(|| "-".into());
        let pf_txt = if an.profit_factor.is_infinite() {
            "∞".to_string()
        } else {
            fmt_num(an.profit_factor, 2)
        };

        // ---- 5 张 KPI 卡：第一张深绿底「总收益」，其余白卡；行内等宽、数值单行不换行 ----
        let avail = ui.available_width();
        let per_row: usize = if avail >= 720.0 {
            5
        } else if avail >= 430.0 {
            3
        } else {
            2
        };
        let gap = 10.0_f32;
        let card_w = ((avail - gap * (per_row - 1) as f32) / per_row as f32).max(96.0);
        let kpi_min_h = KPI_ROW_H - 22.0;
        let mut kpi_idx = 0usize;
        let rows = (5 + per_row - 1) / per_row;
        for _ in 0..rows {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for _ in 0..per_row {
                    if kpi_idx >= 5 {
                        break;
                    }
                    ui.allocate_ui_with_layout(
                        Vec2::new(card_w, KPI_ROW_H),
                        Layout::top_down(Align::LEFT),
                        |ui| match kpi_idx {
                            0 => kpi_card_lead(
                                ui,
                                "总收益",
                                &fmt_pct(m.total_return),
                                INK,
                                &[
                                    format!("基准 沪深300 {}", fmt_pct(an.bench_total)),
                                    format!("超额 {}", fmt_pct(an.excess)),
                                ],
                                kpi_min_h,
                            ),
                            1 => kpi_card_h(
                                ui,
                                "年化收益",
                                &fmt_pct(m.cagr),
                                sign_color(m.cagr),
                                &format!("基准 {}", fmt_pct(an.bench_cagr)),
                                kpi_min_h,
                            ),
                            2 => kpi_card_h(
                                ui,
                                "最大回撤",
                                &fmt_pct_plain(m.max_drawdown),
                                sign_color(m.max_drawdown),
                                &format!("低点 {}", dd_date),
                                kpi_min_h,
                            ),
                            3 => kpi_card_h(
                                ui,
                                "夏普比率",
                                &fmt_num(m.sharpe, 2),
                                sign_color(m.sharpe),
                                &format!("索提诺 {}", fmt_num(an.sortino, 2)),
                                kpi_min_h,
                            ),
                            _ => kpi_card_h(
                                ui,
                                "胜率 · 交易",
                                &fmt_pct_plain(an.win_rate),
                                TEXT,
                                &format!("{} 笔往返 · 盈亏比 {}", an.n_round_trips, pf_txt),
                                kpi_min_h,
                            ),
                        },
                    );
                    kpi_idx += 1;
                }
            });
            ui.add_space(gap);
        }

        // ---- 主图面板：净值 / 回撤 / 月度收益 / 持仓 ----
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "净值与回撤");
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "期末权益 {}   ·   总费用 {}   ·   成交 {} 笔",
                        fmt_yuan(m.final_equity),
                        fmt_money(m.total_fees),
                        m.n_trades
                    ))
                    .size(FS_SMALL)
                    .color(FAINT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    for (i, name) in ["持仓", "月度收益", "回撤", "净值"].iter().enumerate() {
                        if sub_tab(ui, name, chart_tab == 3 - i) {
                            chart_tab = 3 - i;
                        }
                    }
                });
            });
            ui.add_space(8.0);
            match chart_tab {
                0 => {
                    charts::draw_nav(ui, &out.dates, &nav, &an.bench_nav, 300.0);
                }
                1 => {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("回撤率 (%)").size(FS_SMALL).color(MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(
                                format!("最大回撤 {} · {}", fmt_pct_plain(m.max_drawdown), dd_date),
                                FS_MICRO,
                                UP,
                            ));
                        });
                    });
                    ui.add_space(4.0);
                    charts::draw_drawdown(ui, &out.dates, &an.drawdown, an.max_dd_idx, 280.0);
                }
                2 => {
                    let months = charts::monthly_returns(&out.dates, &out.equity);
                    charts::draw_monthly_bars(ui, &months, 300.0);
                }
                _ => positions_view(ui, out),
            }
        });
        ui.add_space(10.0);

        // ---- 底部两栏：最近交易 + 最近运行 ----
        ui.columns(2, |c| {
            card().show(&mut c[0], |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "最近交易");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(mono(format!("共 {} 笔", out.trades.len()), FS_MICRO, FAINT));
                    });
                });
                ui.add_space(6.0);
                recent_trades_table(ui, "wb_recent_trades", &out.trades, 7);
            });
            card().show(&mut c[1], |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "最近运行");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ghost_button(ui, "全部记录") {
                            goto_history = true;
                        }
                        ui.label(mono(format!("{} 条", self.history.len()), FS_MICRO, FAINT));
                    });
                });
                ui.add_space(6.0);
                if self.history.is_empty() {
                    ui.label(RichText::new("暂无运行记录").size(FS_SMALL).color(FAINT));
                } else {
                    for h in self.history.iter().take(5) {
                        let col = h
                            .out
                            .as_ref()
                            .map(|o| sign_color(o.metrics.total_return))
                            .unwrap_or(TEXT);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(mono(format!("R-{:04}", h.id), FS_MICRO, FAINT));
                            ui.label(
                                RichText::new(hist_strategy_name(h))
                                    .size(FS_SMALL)
                                    .strong()
                                    .color(TEXT),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(mono(&h.short, FS_SMALL, col));
                                ui.label(mono(&h.time, FS_MICRO, FAINT));
                            });
                        });
                        ui.add_space(4.0);
                    }
                }
            });
        });
        ui.add_space(10.0);

        // ---- 明细页签 ----
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                for (i, name) in REPORT_TABS.iter().enumerate() {
                    if sub_tab(ui, name, tab == i) {
                        tab = i;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let summary = match tab {
                        0 => format!("共 {} 笔成交", out.trades.len()),
                        1 => format!("共 {} 个交易日", out.n_days),
                        2 => format!("{} 只个股有成交", an.charts.len()),
                        _ => format!("{} · {} 个交易日", out.strategy_disp, out.n_days),
                    };
                    ui.label(RichText::new(summary).size(FS_SMALL).color(FAINT));
                });
            });
            ui.add_space(6.0);
            hairline_soft(ui);
            ui.add_space(10.0);
            match tab {
                0 => trades_table(ui, out),
                1 => {
                    let n_up = an.daily_pnl.iter().filter(|v| **v > 0.0).count();
                    let n_dn = an.daily_pnl.iter().filter(|v| **v < 0.0).count();
                    let sum_buy: f64 = an.buy_amt.iter().filter(|v| v.is_finite()).sum();
                    let sum_sell: f64 = an.sell_amt.iter().filter(|v| v.is_finite()).sum();
                    ui.columns(2, |c| {
                        soft_card().show(&mut c[0], |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                section_title(ui, "每日盈亏");
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("盈利 {} 天 · 亏损 {} 天", n_up, n_dn))
                                            .size(FS_MICRO)
                                            .color(FAINT),
                                    );
                                });
                            });
                            ui.add_space(4.0);
                            charts::draw_pnl_bars(ui, &out.dates, &an.daily_pnl, 140.0);
                        });
                        soft_card().show(&mut c[1], |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                section_title(ui, "买卖金额");
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "买入 {} · 卖出 {}",
                                            fmt_money(sum_buy),
                                            fmt_money(sum_sell)
                                        ))
                                        .size(FS_MICRO)
                                        .color(FAINT),
                                    );
                                });
                            });
                            ui.add_space(4.0);
                            charts::draw_trade_bars(
                                ui,
                                &out.dates,
                                &an.buy_amt,
                                &an.sell_amt,
                                140.0,
                            );
                        });
                    });
                    ui.add_space(10.0);
                    daily_table(ui, out);
                }
                2 => symbol_chart_view(ui, out, &mut sel),
                _ => metrics_grid(ui, out),
            }
        });

        self.report_tab = tab;
        self.symbol_sel = sel;
        self.wb_chart_tab = chart_tab;
        if want_export {
            self.export_result();
        }
        if goto_history {
            self.tab = 4;
            self.hist_sel = 0;
        }
    }

    // ==================== 选股扫描 ====================
    pub fn screen_view(&mut self, ui: &mut egui::Ui) {
        if self.busy {
            busy_view(
                ui,
                "正在扫描全市场…",
                "按选股日收盘数据打分，载入约 500 个自然日的行情",
            );
            return;
        }
        let Some(o) = self.scr.as_ref() else {
            hero_screen(ui);
            return;
        };
        let mut want_export = false;
        ui.horizontal(|ui| {
            pill(ui, "选股结果", ACCENT);
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "{}   ·   选股日 {}   ·   {} 只入选   ·   等权目标组合（次日开盘调仓）",
                    o.label,
                    date_full(o.date),
                    o.rows.len()
                ))
                .size(FS_BODY)
                .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ghost_button(ui, "导出 CSV") {
                    want_export = true;
                }
            });
        });
        ui.add_space(10.0);

        // ---- 选股概览：与报告页同款 KPI 小格 ----
        let max_w = o.rows.iter().map(|r| r.weight).fold(0.0f64, f64::max).max(1e-9);
        let avg_ret = if o.rows.is_empty() {
            f64::NAN
        } else {
            o.rows.iter().map(|r| r.ret).sum::<f64>() / o.rows.len() as f64
        };
        let n_pos = o.rows.iter().filter(|r| r.ret > 0.0).count();
        let pos_ratio = if o.rows.is_empty() {
            f64::NAN
        } else {
            n_pos as f64 / o.rows.len() as f64
        };
        let top = o.rows.iter().max_by(|a, b| a.weight.total_cmp(&b.weight));
        let tiles: [(&str, String, Color32, String); 4] = [
            (
                "入选数量",
                format!("{} 只", o.rows.len()),
                TEXT,
                format!(
                    "扫描 {:.2}s{}",
                    o.secs,
                    if o.cached { "（缓存）" } else { "" }
                ),
            ),
            (
                "最高权重",
                top.map(|r| format!("{:.1}%", r.weight * 100.0))
                    .unwrap_or_else(|| "-".into()),
                ACCENT,
                top.map(|r| r.symbol.clone()).unwrap_or_default(),
            ),
            (
                "平均回看涨跌",
                fmt_pct(avg_ret),
                sign_color(avg_ret),
                "入选个股等权平均".to_string(),
            ),
            (
                "上涨占比",
                fmt_pct_plain(pos_ratio),
                if pos_ratio >= 0.5 { UP } else { TEXT },
                format!("{} / {} 只上涨", n_pos, o.rows.len()),
            ),
        ];
        let per_row = if ui.available_width() >= 620.0 { 4 } else { 2 };
        for chunk in tiles.chunks(per_row) {
            ui.columns(per_row, |c| {
                for (i, (label, value, color, sub)) in chunk.iter().enumerate() {
                    kpi_card(&mut c[i], label, value, *color, sub);
                }
            });
            if per_row < 4 {
                ui.add_space(6.0);
            }
        }
        ui.add_space(10.0);

        // ---- 选股明细表 ----
        card().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("screen_scroll")
                .max_height(560.0)
                .show(ui, |ui| {
                    egui::Grid::new("screen_grid")
                        .num_columns(7)
                        .striped(true)
                        .spacing([20.0, 7.0])
                        .show(ui, |ui| {
                            for h in ["排名", "证券代码", "目标权重", "最新收盘", "回看涨跌", "20日均额", "总市值"] {
                                ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                            }
                            ui.end_row();
                            for r in &o.rows {
                                ui.label(mono(format!("{}", r.rank), 12.0, FAINT));
                                ui.label(mono(&r.symbol, 12.5, TEXT).strong());
                                // 权重条：暗色轨道 + 琥珀填充 + 等宽百分比
                                let (resp, p) = ui.allocate_painter(Vec2::new(140.0, 16.0), Sense::hover());
                                let rect = resp.rect;
                                let track = egui::Rect::from_min_max(
                                    Pos2::new(rect.left(), rect.center().y - 3.0),
                                    Pos2::new(rect.left() + 86.0, rect.center().y + 3.0),
                                );
                                p.rect_filled(track, CornerRadius::same(R_TAG), BORDER);
                                let bar_w = (track.width() * (r.weight / max_w) as f32).max(2.0);
                                p.rect_filled(
                                    egui::Rect::from_min_size(track.left_top(), Vec2::new(bar_w, track.height())),
                                    CornerRadius::same(R_TAG),
                                    ACCENT,
                                );
                                p.text(
                                    Pos2::new(track.right() + 8.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    format!("{:.1}%", r.weight * 100.0),
                                    FontId::monospace(11.5),
                                    TEXT,
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(mono(format!("{:.2}", r.close), 12.5, TEXT));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(mono(fmt_pct(r.ret), 12.5, sign_color(r.ret)));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(mono(fmt_money(r.amount), 12.5, TEXT));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(mono(fmt_money(r.mv), 12.5, TEXT));
                                });
                                ui.end_row();
                            }
                        });
                });
        });
        if want_export {
            self.export_screen();
        }
    }

    // ==================== 数据管理 ====================
    pub fn data_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            pill(ui, "数据管理", ACCENT);
            ui.add_space(2.0);
            ui.label(RichText::new("本地行情数据体检").size(FS_H1).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ghost_button(ui, "重新体检") && !self.busy {
                    self.start_info();
                }
            });
        });
        ui.add_space(10.0);
        let Some(info) = self.info.as_ref() else {
            busy_view(ui, "正在读取数据目录…", "读取 manifest、交易日历与指数数据");
            return;
        };
        if let Some(err) = &info.error {
            error_banner(ui, err);
            ui.add_space(8.0);
        }

        // ---- 体检概览：与选股页同款的次级 KPI 卡 ----
        let tiles: [(&str, String, Color32, String); 4] = [
            ("交易日数", format!("{}", info.n_days), TEXT, "本地日线覆盖".to_string()),
            ("证券主表条数", format!("{}", info.n_securities), TEXT, "含历史退市与 ST 标记".to_string()),
            ("ST 历史记录", format!("{}", info.n_st), TEXT, "风险警示状态变更".to_string()),
            ("体检耗时", format!("{:.2}s", info.secs), ACCENT, "manifest 与指数读取".to_string()),
        ];
        let per_row = if ui.available_width() >= 620.0 { 4 } else { 2 };
        for chunk in tiles.chunks(per_row) {
            ui.columns(per_row, |c| {
                for (i, (label, value, color, sub)) in chunk.iter().enumerate() {
                    kpi_card(&mut c[i], label, value, *color, sub);
                }
            });
            if per_row < 4 {
                ui.add_space(6.0);
            }
        }
        ui.add_space(10.0);

        ui.columns(2, |c| {
            card().show(&mut c[0], |ui| {
                section_title(ui, "数据概览");
                ui.add_space(6.0);
                egui::Grid::new("data_grid1")
                    .num_columns(2)
                    .spacing([22.0, 7.0])
                    .show(ui, |ui| {
                        kv(ui, "数据目录", &info.root);
                        kv(ui, "manifest 版本", &info.version);
                        kv(
                            ui,
                            "首个交易日",
                            &info.first_day.map(date_full).unwrap_or_else(|| "-".into()),
                        );
                        kv(
                            ui,
                            "最新交易日",
                            &info.last_day.map(date_full).unwrap_or_else(|| "-".into()),
                        );
                        ui.end_row();
                    });
                // 年份串较长：不放进 Grid（Grid 不换行会溢出卡片），改为自动换行的独立段落。
                ui.add_space(7.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new("日线年份").size(FS_SMALL).color(MUTED));
                    let years = info
                        .years
                        .iter()
                        .map(|y| y.to_string())
                        .collect::<Vec<_>>()
                        .join(" / ");
                    ui.label(mono(years, 12.5, TEXT));
                });
            });
            card().show(&mut c[1], |ui| {
                section_title(ui, "指数数据");
                ui.add_space(6.0);
                egui::Grid::new("data_grid2")
                    .num_columns(3)
                    .striped(true)
                    .spacing([20.0, 6.0])
                    .show(ui, |ui| {
                        for h in ["指数代码", "日线条数", "最新日期"] {
                            ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                        }
                        ui.end_row();
                        for (code, len, last) in &info.index_info {
                            ui.label(mono(code, 12.5, TEXT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(mono(format!("{}", len), 12.5, TEXT));
                            });
                            ui.label(mono(last.map(date_full).unwrap_or_else(|| "-".into()), 12.5, MUTED));
                            ui.end_row();
                        }
                    });
                ui.add_space(10.0);
                // ui.columns 的列布局默认 justify，会把换行段落的首行拉散；这里改用非两端对齐的纵向布局。
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("行情数据来自分片 DuckDB 库（逻辑分区 stock/daily、stock/adj_factor、stock/limit、stock/total_mv、stock/st_history、index/daily），回测撮合使用前复权价，涨跌停判断使用原始开盘价。")
                            .size(FS_SMALL)
                            .color(FAINT),
                    );
                });
            });
        });

        // ---- 数据库缓存（分片 DuckDB） ----
        ui.add_space(10.0);
        let core = self.db_core.clone();
        let all = self.db_all.clone();
        // 1699 个分片的明细只在展开时克隆；收起状态下每帧零拷贝。
        let shards = if self.db_show_shards {
            self.db_shards.clone()
        } else {
            Vec::new()
        };
        let db_busy = self.db_busy;
        let db_progress = self.db_progress.clone();
        let db_error = self.db_error.clone();
        let db_message = self.db_message.clone();
        let db_lock_notice = self.db_lock_notice.clone();
        let show_shards = self.db_show_shards;
        let mut do_refresh = false;
        let mut do_sync_core = false;
        let mut do_sync_all = false;
        let mut toggle_shards = false;
        card().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_title(ui, "数据库缓存");
                ui.add_space(8.0);
                ui.label(
                    RichText::new("分片 DuckDB（单分片 ≤ 100 MB）· 回测/选股自动按需同步核心数据集")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ghost_button(ui, "刷新状态") && !db_busy {
                        do_refresh = true;
                    }
                    if ghost_button(ui, "同步全部数据") && !db_busy {
                        do_sync_all = true;
                    }
                    if ghost_button(ui, "同步核心数据") && !db_busy {
                        do_sync_core = true;
                    }
                });
            });
            ui.add_space(6.0);
            let db_path = qdata::db::default_db_path();
            kv(ui, "分片库路径", &db_path.display().to_string());
            if let Some(notice) = &db_lock_notice {
                ui.add_space(6.0);
                notice_banner(ui, notice);
            }
            if db_busy {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(db_progress.as_str()).size(FS_SMALL).color(ACCENT));
                });
                ui.label(
                    RichText::new("后台同步中，可切换到其他页面继续使用；完成后自动刷新状态。")
                        .size(FS_SMALL)
                        .color(FAINT),
                );
            } else {
                if let Some(err) = &db_error {
                    error_banner(ui, err);
                    ui.add_space(6.0);
                }
                if let Some(core) = &core {
                    let state = if !core.exists {
                        "未建立".to_string()
                    } else if core.synced {
                        "已最新".to_string()
                    } else {
                        format!("有 {} 个源文件变更，待同步", core.changed_files)
                    };
                    egui::Grid::new("db_core_grid")
                        .num_columns(2)
                        .spacing([22.0, 7.0])
                        .show(ui, |ui| {
                            kv(ui, "核心数据集", &state);
                            ui.end_row();
                            kv(ui, "分片文件数", &format!("{}", core.shard_files));
                            ui.end_row();
                            kv(ui, "分片库大小", &fmt_bytes(core.bytes));
                            ui.end_row();
                            kv(
                                ui,
                                "最大分片",
                                &format!("{}（上限 100 MB）", fmt_bytes(core.max_shard_bytes)),
                            );
                            ui.end_row();
                            kv(
                                ui,
                                "Schema 版本",
                                core.schema_version.as_deref().unwrap_or("-"),
                            );
                            ui.end_row();
                            kv(
                                ui,
                                "最近同步",
                                core.synced_at.as_deref().unwrap_or("-"),
                            );
                            ui.end_row();
                        });
                    let core_rows = core
                        .rows
                        .iter()
                        .map(|(d, n)| format!("{d} {n}"))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    if !core_rows.is_empty() {
                        ui.add_space(5.0);
                        ui.label(RichText::new("核心数据集行数").size(FS_SMALL).color(MUTED));
                        ui.label(mono(core_rows, 12.0, TEXT));
                    }
                } else {
                    ui.label(RichText::new("分片库状态尚未读取").size(FS_SMALL).color(MUTED));
                }
                if let Some(a) = &all {
                    ui.add_space(5.0);
                    let all_state = if !a.exists {
                        "未建立".to_string()
                    } else if a.synced {
                        "已最新".to_string()
                    } else {
                        format!("有 {} 个源文件变更，待同步", a.changed_files)
                    };
                    kv(
                        ui,
                        "全部数据集",
                        &format!(
                            "{} · {} 个分片 · {}",
                            all_state,
                            a.shard_files,
                            fmt_bytes(a.bytes)
                        ),
                    );
                    egui::CollapsingHeader::new(
                        RichText::new(format!("各数据集行数（{} 项）", a.rows.len()))
                            .size(FS_SMALL)
                            .color(MUTED),
                    )
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (d, n) in &a.rows {
                                ui.label(mono(format!("{d}: {n}"), 12.0, TEXT));
                            }
                        });
                    });
                }
                ui.add_space(4.0);
                if ghost_button(ui, if show_shards { "收起分片明细" } else { "查看分片明细" }) {
                    toggle_shards = true;
                }
                if show_shards {
                    ui.add_space(4.0);
                    let mut sorted: Vec<&_> = shards.iter().collect();
                    sorted.sort_by(|a, b| b.bytes.cmp(&a.bytes));
                    egui::Grid::new("db_shard_grid")
                        .num_columns(4)
                        .striped(true)
                        .spacing([18.0, 4.0])
                        .show(ui, |ui| {
                            for h in ["数据集", "分片", "行数", "大小"] {
                                ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                            }
                            ui.end_row();
                            for s in sorted.iter().take(60) {
                                ui.label(mono(s.dataset.as_str(), 12.0, TEXT));
                                ui.label(mono(format!("{}/{}", s.logical, s.part), 12.0, MUTED));
                                ui.label(mono(format!("{}", s.rows), 12.0, TEXT));
                                ui.label(mono(fmt_bytes(s.bytes), 12.0, TEXT));
                                ui.end_row();
                            }
                        });
                    if sorted.len() > 60 {
                        ui.label(
                            RichText::new(format!(
                                "仅显示最大的 60 / {} 个分片",
                                sorted.len()
                            ))
                            .size(FS_SMALL)
                            .color(FAINT),
                        );
                    }
                }
                if !db_message.is_empty() && db_lock_notice.is_none() {
                    ui.add_space(4.0);
                    ui.label(RichText::new(db_message.as_str()).size(FS_SMALL).color(FAINT));
                }
            }
        });
        if do_refresh {
            self.start_db_refresh();
        }
        if do_sync_core {
            self.start_db_sync(false);
        }
        if do_sync_all {
            self.start_db_sync(true);
        }
        if toggle_shards {
            self.db_show_shards = !self.db_show_shards;
        }

        // ==================== 夸克网盘自动更新 ====================
        ui.add_space(10.0);
        let q_last_day = self.info.as_ref().and_then(|i| i.last_day);
        self::quark::view(ui, &self.root, q_last_day);
        if self::quark::take_need_info_refresh() {
            self.start_info();
        }
        if self::quark::need_db_sync() && !self.db_busy {
            self::quark::clear_need_db_sync();
            self.start_db_sync(false);
        }

        // ==================== 扩展数据源（ext_data：可转债估值/龙虎榜/资金流/北向/关注度） ====================
        ui.add_space(10.0);
        self::ext::view(ui, &self.root, q_last_day);
        if self::ext::take_need_refresh() {
            self::ext::start_scan();
            self.start_info();
        }

        // ==================== 日线新鲜度与腾讯备用源（ext_data/spare_daily） ====================
        ui.add_space(10.0);
        self::daily_sync::view(ui, &self.root, q_last_day);
        if self::daily_sync::take_need_refresh() {
            self.start_info();
        }
    }

    // ==================== 策略库 ====================

    /// 策略库：四类选股策略卡片，可一键设为回测 / 选股策略并跳转。
    pub fn library_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            pill(ui, "策略库", ACCENT);
            ui.add_space(2.0);
            ui.label(RichText::new("四类选股策略").size(FS_H1).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                pill_plain(ui, "等权持仓 · 次日开盘调仓 · 交易成本计入");
            });
        });
        ui.add_space(10.0);

        let cards: [(&str, &str, &str, &str); 4] = [
            (
                "MOMENTUM",
                "动量 · 趋势跟随",
                "过去 N 日涨幅最大的股票。",
                "逻辑：强者恒强，跟随中期趋势；适合单边行情，震荡市回撤较大。",
            ),
            (
                "REVERSAL",
                "反转 · 短期超跌",
                "过去 N 日跌幅最大的股票。",
                "逻辑：短期过度反应后的均值回归；持仓周期短，换手较高。",
            ),
            (
                "LOWVOL",
                "低波动 · 低风险溢价",
                "过去 N 日波动率最低的股票。",
                "逻辑：低波动组合长期风险调整后收益更稳；牛市弹性偏弱。",
            ),
            (
                "MICROCAP",
                "微盘 · 小市值因子",
                "总市值最小的股票。",
                "逻辑：小市值长期溢价；容量有限，需关注流动性与成交额下限。",
            ),
        ];

        for base in (0..4).step_by(2) {
            ui.columns(2, |cols| {
                for k in 0..2 {
                    let idx = base + k;
                    let (code, title, rule, logic) = cards[idx];
                    let col = &mut cols[k];
                    card().show(col, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(mono(code, FS_MICRO, ACCENT).strong());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(mono(format!("S{}", idx + 1), FS_MICRO, FAINT));
                            });
                        });
                        ui.add_space(4.0);
                        ui.label(RichText::new(title).size(FS_H2 + 1.0).strong().color(TEXT));
                        ui.add_space(4.0);
                        ui.label(RichText::new(rule).size(FS_BODY).color(MUTED));
                        ui.add_space(2.0);
                        ui.label(RichText::new(logic).size(FS_SMALL).color(FAINT));
                        ui.add_space(10.0);
                        hairline(ui);
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            let used_bt = self.bt.strategy == idx;
                            let used_sc = self.sc.strategy == idx;
                            let bt_label = if used_bt { "回测当前策略" } else { "用于回测" };
                            if chip_button(ui, bt_label, used_bt) {
                                self.bt.strategy = idx;
                                self.tab = 0;
                                self.log(0, format!("已选择回测策略 · {}", STRATEGIES[idx].1));
                            }
                            let sc_label = if used_sc { "选股当前策略" } else { "用于选股" };
                            if chip_button(ui, sc_label, used_sc) {
                                self.sc.strategy = idx;
                                self.tab = 1;
                                self.log(0, format!("已选择选股策略 · {}", STRATEGIES[idx].1));
                            }
                        });
                    });
                }
            });
            ui.add_space(10.0);
        }

        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "统一规则");
            ui.add_space(8.0);
            ui.label(
                RichText::new("· 打分只用选股日（含）之前的日线数据，不引入未来信息；前复权价计算收益，原始价判断涨跌停。")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            ui.add_space(3.0);
            ui.label(
                RichText::new("· 股票池默认剔除 ST 与停牌；可设置 20 日均成交额下限过滤低流动性标的。")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            ui.add_space(3.0);
            ui.label(
                RichText::new("· 回测按等权持仓、每 N 日调仓；佣金、最低佣金、印花税与滑点在回测工作台参数条调整。")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
        });
    }

    // ==================== 运行记录 ====================

    /// 运行记录（实验笔记本）：左侧实验卡片列表（选中展开净值与最近交易）+ 右侧 284px 详情栏。
    pub fn history_view(&mut self, ui: &mut egui::Ui) {
        let mut rerun: Option<usize> = None;
        let mut view_report: Option<usize> = None;
        let mut clicked: Option<usize> = None;
        let mut clear = false;
        let mut delete: Option<usize> = None;

        // ---- 顶行：标题 + 清空 ----
        ui.horizontal(|ui| {
            pill(ui, "运行记录", ACCENT);
            ui.add_space(2.0);
            ui.label(serif("实验记录", 20.0, TEXT).strong());
            ui.add_space(4.0);
            ui.label(
                RichText::new("跨会话保存的回测 / 选股记录；选中一条展开净值、关键指标与最近交易")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ghost_button(ui, "清空记录") && !self.history.is_empty() {
                    self.hist_clear_confirm = true;
                }
                ui.label(mono(format!("{} 条", self.history.len()), FS_MICRO, FAINT));
            });
        });
        ui.add_space(10.0);

        // 「清空记录」二次确认条：避免误清空跨会话历史与最近回测快照。
        if self.hist_clear_confirm && !self.history.is_empty() {
            egui::Frame::new()
                .fill(tint(DOWN, 18))
                .corner_radius(R_CTRL)
                .stroke(Stroke::new(1.0, tint(DOWN, 110)))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "确认清空全部 {} 条运行记录？将同时删除跨会话历史文件与最近回测快照，不可恢复。",
                                self.history.len()
                            ))
                            .size(FS_SMALL)
                            .color(TEXT),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ghost_button(ui, "取消") {
                                self.hist_clear_confirm = false;
                            }
                            if primary_button_sized(ui, "确认清空", true, 88.0, 28.0) {
                                clear = true;
                            }
                        });
                    });
                });
            ui.add_space(8.0);
        }

        if self.history.is_empty() {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add_space(6.0);
                ui.label(serif("暂无运行记录", FS_H2 + 1.5, TEXT).strong());
                ui.add_space(4.0);
                ui.label(
                    RichText::new("完成一次回测或选股后，记录会出现在这里；记录自动保存到 .cache/run_history.json，关闭应用后仍可查看。")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if primary_button_sized(ui, "去回测工作台", true, 118.0, 30.0) {
                        self.tab = 0;
                    }
                    if ghost_button(ui, "去选股扫描") {
                        self.tab = 1;
                    }
                });
                ui.add_space(4.0);
            });
            return;
        }

        // ---- 筛选 chips：全部 + 各策略短名；右侧「按时间倒序 ↓」 ----
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if chip_button(ui, "全部", self.hist_filter.is_none()) {
                self.hist_filter = None;
            }
            for (i, (_, disp)) in STRATEGIES.iter().enumerate() {
                let short = disp.split(' ').next().unwrap_or(disp);
                if chip_button(ui, short, self.hist_filter == Some(i)) {
                    self.hist_filter = Some(i);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(mono("按时间倒序 ↓", FS_MICRO, FAINT));
            });
        });
        ui.add_space(8.0);

        let visible: Vec<usize> = self
            .history
            .iter()
            .enumerate()
            .filter(|(_, h)| match self.hist_filter {
                None => true,
                Some(s) => {
                    let st = h
                        .bt
                        .as_ref()
                        .map(|p| p.strategy)
                        .or_else(|| h.sc.as_ref().map(|p| p.strategy));
                    st == Some(s)
                }
            })
            .map(|(i, _)| i)
            .collect();
        if visible.is_empty() {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new("该策略下暂无实验记录").size(FS_SMALL).color(MUTED));
                ui.add_space(6.0);
                if ghost_button(ui, "查看全部") {
                    self.hist_filter = None;
                }
            });
            return;
        }
        let sel = if visible.contains(&self.hist_sel) {
            self.hist_sel
        } else {
            visible[0]
        };
        if sel != self.hist_sel {
            self.hist_sel = sel;
        }

        // ---- 左右两栏：实验列表 + 详情栏 ----
        let total_w = ui.available_width();
        let detail_w = HIST_DETAIL_W.min((total_w * 0.36).max(220.0));
        let list_w = (total_w - detail_w - 14.0).max(300.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;

            // 左：实验卡片列表
            ui.allocate_ui_with_layout(
                Vec2::new(list_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_width(list_w);
                    for &i in &visible {
                        let h = &self.history[i];
                        let selected = i == sel;
                        let frame = if selected {
                            egui::Frame::new()
                                .fill(CARD)
                                .corner_radius(R_CARD)
                                .inner_margin(Margin::symmetric(14, 12))
                                .stroke(Stroke::new(1.0, BORDER_HI))
                        } else {
                            card()
                        };
                        frame.show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            // 卡头：编号 + 策略名 + 参数小字 + 右侧标签/时间
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(mono(format!("R-{:04}", h.id), FS_SMALL, FAINT).strong());
                                ui.label(
                                    RichText::new(hist_strategy_name(h))
                                        .size(FS_H2)
                                        .strong()
                                        .color(TEXT),
                                );
                                ui.label(RichText::new(hist_params(h)).size(FS_SMALL).color(MUTED));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(mono(&h.time, FS_MICRO, FAINT));
                                    if h.kind == 0 {
                                        let bench_total = h
                                            .out
                                            .as_ref()
                                            .map(|o| o.analytics.bench_total)
                                            .or_else(|| {
                                                h.saved
                                                    .as_ref()
                                                    .and_then(|s| s.summary.as_ref())
                                                    .map(|m| m.bench_total)
                                            });
                                        if let Some(b) = bench_total {
                                            if b.is_finite() {
                                                ui.add_space(2.0);
                                                tag(ui, &format!("基准 {}", fmt_pct(b)), None);
                                            }
                                        }
                                        ui.add_space(2.0);
                                        if h.out.is_some() {
                                            tag(ui, "已复现", Some(ACCENT));
                                        } else {
                                            tag(ui, "历史快照", None);
                                        }
                                    } else {
                                        ui.add_space(2.0);
                                        tag(ui, "选股", None);
                                    }
                                });
                            });
                            ui.add_space(6.0);
                            // 指标行 + sparkline
                            match h.out.as_ref() {
                                Some(o) => {
                                    let m = &o.metrics;
                                    let an = &o.analytics;
                                    let base = o
                                        .equity
                                        .first()
                                        .copied()
                                        .filter(|v| *v > 0.0)
                                        .unwrap_or(1.0);
                                    let nav: Vec<f64> =
                                        o.equity.iter().map(|e| e / base).collect();
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 18.0;
                                        metric_cell(
                                            ui,
                                            "总收益",
                                            &fmt_pct(m.total_return),
                                            sign_color(m.total_return),
                                        );
                                        metric_cell(
                                            ui,
                                            "年化",
                                            &fmt_pct(m.cagr),
                                            sign_color(m.cagr),
                                        );
                                        metric_cell(
                                            ui,
                                            "最大回撤",
                                            &fmt_pct_plain(m.max_drawdown),
                                            sign_color(m.max_drawdown),
                                        );
                                        metric_cell(
                                            ui,
                                            "夏普",
                                            &fmt_num(m.sharpe, 2),
                                            sign_color(m.sharpe),
                                        );
                                        metric_cell(
                                            ui,
                                            "胜率",
                                            &fmt_pct_plain(an.win_rate),
                                            TEXT,
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            charts::sparkline(ui, &nav, 96.0, 28.0, CURVE);
                                        });
                                    });
                                }
                                None => {
                                    let saved_summary = h
                                        .saved
                                        .as_ref()
                                        .and_then(|s| s.summary.as_ref());
                                    if let Some(m) = saved_summary {
                                        // 历史回测快照：用持久化的关键指标渲染（无需重算）。
                                        let nav: Vec<f64> = h
                                            .saved
                                            .as_ref()
                                            .map(|s| s.nav.clone())
                                            .unwrap_or_default();
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 18.0;
                                            metric_cell(
                                                ui,
                                                "总收益",
                                                &fmt_pct(m.total_return),
                                                sign_color(m.total_return),
                                            );
                                            metric_cell(
                                                ui,
                                                "年化",
                                                &fmt_pct(m.cagr),
                                                sign_color(m.cagr),
                                            );
                                            metric_cell(
                                                ui,
                                                "最大回撤",
                                                &fmt_pct_plain(m.max_drawdown),
                                                sign_color(m.max_drawdown),
                                            );
                                            metric_cell(
                                                ui,
                                                "夏普",
                                                &fmt_num(m.sharpe, 2),
                                                sign_color(m.sharpe),
                                            );
                                            metric_cell(
                                                ui,
                                                "胜率",
                                                &fmt_pct_plain(m.win_rate),
                                                TEXT,
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if nav.len() >= 2 {
                                                        charts::sparkline(
                                                            ui, &nav, 96.0, 28.0, CURVE,
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                    } else {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 18.0;
                                            metric_cell(ui, "结果", &h.short, TEXT);
                                            metric_cell(
                                                ui,
                                                "耗时",
                                                &format!("{:.2}s", h.secs),
                                                TEXT,
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(&h.detail)
                                                            .size(FS_SMALL)
                                                            .color(MUTED),
                                                    );
                                                },
                                            );
                                        });
                                    }
                                }
                            }

                            // 点击区 = 卡头 + 指标行（在按钮之前登记；按钮位于下方展开区，互不重叠）
                            let r = ui.min_rect();
                            let click_rect = egui::Rect::from_min_max(
                                Pos2::new(ui.max_rect().left(), r.top()),
                                Pos2::new(ui.max_rect().right(), r.bottom()),
                            );
                            let resp = ui.interact(
                                click_rect,
                                ui.make_persistent_id(("hist_card", h.id)),
                                Sense::click(),
                            );
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                clicked = Some(i);
                            }

                            // 选中项展开：左「净值 vs 沪深300」图，右「最近交易」表
                            if selected {
                                ui.add_space(8.0);
                                hairline_soft(ui);
                                ui.add_space(8.0);
                                if let Some(o) = h.out.as_ref() {
                                    let base = o
                                        .equity
                                        .first()
                                        .copied()
                                        .filter(|v| *v > 0.0)
                                        .unwrap_or(1.0);
                                    let nav: Vec<f64> =
                                        o.equity.iter().map(|e| e / base).collect();
                                    ui.columns(2, |c| {
                                        c[0].label(
                                            RichText::new("净值 vs 沪深300")
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                        );
                                        c[0].add_space(4.0);
                                        charts::draw_nav(
                                            &mut c[0],
                                            &o.dates,
                                            &nav,
                                            &o.analytics.bench_nav,
                                            168.0,
                                        );
                                        c[1].label(
                                            RichText::new("最近交易").size(FS_SMALL).color(MUTED),
                                        );
                                        c[1].add_space(4.0);
                                        let rts = &o.analytics.round_trips;
                                        if rts.is_empty() {
                                            c[1].label(
                                                RichText::new("本次回测没有完整往返交易")
                                                    .size(FS_SMALL)
                                                    .color(FAINT),
                                            );
                                        } else {
                                            egui::Grid::new(("hist_rt", h.id))
                                                .num_columns(3)
                                                .spacing([10.0, 5.0])
                                                .striped(true)
                                                .show(&mut c[1], |ui| {
                                                    for hd in ["卖出日", "证券", "盈亏"] {
                                                        ui.label(
                                                            RichText::new(hd)
                                                                .size(FS_MICRO)
                                                                .color(FAINT),
                                                        );
                                                    }
                                                    ui.end_row();
                                                    for t in rts.iter().rev().take(6) {
                                                        let sd = date_full(t.sell_date);
                                                        let short =
                                                            sd.get(5..).unwrap_or(sd.as_str());
                                                        ui.label(mono(short, FS_MICRO, MUTED));
                                                        ui.label(mono(&t.symbol, FS_MICRO, TEXT));
                                                        let sign = if t.pnl >= 0.0 { "+" } else { "-" };
                                                        ui.label(mono(
                                                            format!("{}{}", sign, fmt_money(t.pnl.abs())),
                                                            FS_MICRO,
                                                            sign_color(t.pnl),
                                                        ));
                                                        ui.end_row();
                                                    }
                                                });
                                        }
                                    });
                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        if primary_button_sized(
                                            ui,
                                            "在报告页查看",
                                            !self.busy,
                                            104.0,
                                            28.0,
                                        ) {
                                            view_report = Some(i);
                                        }
                                        if ghost_button(ui, "再次运行") && !self.busy {
                                            rerun = Some(i);
                                        }
                                    });
                                } else if let Some(s) = h.saved.as_ref() {
                                    // 跨会话历史快照：用持久化的摘要 / 净值曲线 / 最近交易渲染。
                                    if let Some(m) = s.summary.as_ref() {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing.x = 16.0;
                                            metric_cell(
                                                ui,
                                                "总收益",
                                                &fmt_pct(m.total_return),
                                                sign_color(m.total_return),
                                            );
                                            metric_cell(
                                                ui,
                                                "年化",
                                                &fmt_pct(m.cagr),
                                                sign_color(m.cagr),
                                            );
                                            metric_cell(
                                                ui,
                                                "最大回撤",
                                                &fmt_pct_plain(m.max_drawdown),
                                                sign_color(m.max_drawdown),
                                            );
                                            metric_cell(
                                                ui,
                                                "夏普",
                                                &fmt_num(m.sharpe, 2),
                                                sign_color(m.sharpe),
                                            );
                                            metric_cell(
                                                ui,
                                                "胜率",
                                                &fmt_pct_plain(m.win_rate),
                                                TEXT,
                                            );
                                            if m.bench_total.is_finite() {
                                                metric_cell(
                                                    ui,
                                                    "基准",
                                                    &fmt_pct(m.bench_total),
                                                    sign_color(m.bench_total),
                                                );
                                            }
                                            if m.excess.is_finite() {
                                                metric_cell(
                                                    ui,
                                                    "超额",
                                                    &fmt_pct(m.excess),
                                                    sign_color(m.excess),
                                                );
                                            }
                                            metric_cell(
                                                ui,
                                                "交易",
                                                &format!("{} 笔", m.n_trades),
                                                TEXT,
                                            );
                                            metric_cell(
                                                ui,
                                                "耗时",
                                                &format!("{:.2}s", h.secs),
                                                TEXT,
                                            );
                                        });
                                        ui.add_space(8.0);
                                        hairline_soft(ui);
                                        ui.add_space(8.0);
                                        ui.columns(2, |c| {
                                            c[0].label(
                                                RichText::new("净值 vs 沪深300（历史快照）")
                                                    .size(FS_SMALL)
                                                    .color(MUTED),
                                            );
                                            c[0].add_space(4.0);
                                            if s.nav.len() >= 2 {
                                                charts::draw_nav(
                                                    &mut c[0],
                                                    &s.nav_dates,
                                                    &s.nav,
                                                    &s.nav_bench,
                                                    168.0,
                                                );
                                            } else {
                                                c[0].label(
                                                    RichText::new("该记录未保存净值曲线")
                                                        .size(FS_SMALL)
                                                        .color(FAINT),
                                                );
                                            }
                                            c[1].label(
                                                RichText::new("最近交易（往返）")
                                                    .size(FS_SMALL)
                                                    .color(MUTED),
                                            );
                                            c[1].add_space(4.0);
                                            if s.round_trips.is_empty() {
                                                c[1].label(
                                                    RichText::new("本次回测没有完整往返交易")
                                                        .size(FS_SMALL)
                                                        .color(FAINT),
                                                );
                                            } else {
                                                egui::Grid::new(("hist_rt_saved", h.id))
                                                    .num_columns(3)
                                                    .spacing([10.0, 5.0])
                                                    .striped(true)
                                                    .show(&mut c[1], |ui| {
                                                        for hd in ["卖出日", "证券", "盈亏"] {
                                                            ui.label(
                                                                RichText::new(hd)
                                                                    .size(FS_MICRO)
                                                                    .color(FAINT),
                                                            );
                                                        }
                                                        ui.end_row();
                                                        for t in s.round_trips.iter().rev().take(6) {
                                                            let sd = date_full(t.sell_date);
                                                            let short =
                                                                sd.get(5..).unwrap_or(sd.as_str());
                                                            ui.label(mono(short, FS_MICRO, MUTED));
                                                            ui.label(mono(&t.symbol, FS_MICRO, TEXT));
                                                            let sign = if t.pnl >= 0.0 { "+" } else { "-" };
                                                            ui.label(mono(
                                                                format!(
                                                                    "{}{}",
                                                                    sign,
                                                                    fmt_money(t.pnl.abs())
                                                                ),
                                                                FS_MICRO,
                                                                sign_color(t.pnl),
                                                            ));
                                                            ui.end_row();
                                                        }
                                                    });
                                            }
                                        });
                                    } else {
                                        ui.label(RichText::new(&h.detail).size(FS_SMALL).color(MUTED));
                                        if !s.rows.is_empty() {
                                            ui.add_space(8.0);
                                            egui::Grid::new(("hist_rows_saved", h.id))
                                                .num_columns(6)
                                                .spacing([12.0, 5.0])
                                                .striped(true)
                                                .show(ui, |ui| {
                                                    for hd in ["排名", "代码", "权重", "收盘", "成交额", "区间涨幅"] {
                                                        ui.label(
                                                            RichText::new(hd)
                                                                .size(FS_MICRO)
                                                                .color(FAINT),
                                                        );
                                                    }
                                                    ui.end_row();
                                                    for r in s.rows.iter().take(10) {
                                                        ui.label(mono(&format!("{}", r.rank), FS_MICRO, MUTED));
                                                        ui.label(mono(&r.symbol, FS_MICRO, TEXT));
                                                        ui.label(mono(&fmt_pct_plain(r.weight), FS_MICRO, TEXT));
                                                        ui.label(mono(&fmt_num(r.close, 2), FS_MICRO, TEXT));
                                                        ui.label(mono(&fmt_money(r.amount), FS_MICRO, TEXT));
                                                        ui.label(mono(&fmt_pct(r.ret), FS_MICRO, sign_color(r.ret)));
                                                        ui.end_row();
                                                    }
                                                });
                                            if s.rows.len() > 10 {
                                                ui.label(
                                                    RichText::new(format!("仅展示前 10 条（共保存 {} 条）", s.rows.len()))
                                                        .size(FS_MICRO)
                                                        .color(FAINT),
                                                );
                                            }
                                        }
                                    }
                                    ui.add_space(8.0);
                                    if ghost_button(ui, "再次运行") && !self.busy {
                                        rerun = Some(i);
                                    }
                                } else {
                                    ui.label(RichText::new(&h.detail).size(FS_SMALL).color(MUTED));
                                    ui.add_space(6.0);
                                    if ghost_button(ui, "再次运行") && !self.busy {
                                        rerun = Some(i);
                                    }
                                }
                            }
                        });
                        ui.add_space(8.0);
                    }
                },
            );

            // 右：284px 详情栏（选中实验的参数快照 + 数据版本）
            ui.allocate_ui_with_layout(
                Vec2::new(detail_w, 0.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_width(detail_w);
                    let h = &self.history[sel];
                    card().show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            serif(
                                format!("R-{:04} · {}", h.id, hist_strategy_name(h)),
                                FS_H2 + 3.0,
                                TEXT,
                            )
                            .strong(),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            mono(
                                format!("{} · 耗时 {:.1}s", h.time, h.secs),
                                FS_MICRO,
                                FAINT,
                            ),
                        );
                        ui.add_space(10.0);
                        hairline_soft(ui);
                        ui.add_space(10.0);

                        section_title(ui, "参数快照");
                        ui.add_space(6.0);
                        egui::Frame::new()
                            .fill(CARD_HI)
                            .corner_radius(R_CTRL)
                            .stroke(Stroke::new(1.0, BORDER))
                            .inner_margin(Margin::symmetric(9, 9))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                egui::Grid::new("hist_param_grid")
                                    .num_columns(2)
                                    .spacing([8.0, 6.0])
                                    .show(ui, |ui| {
                                        if let Some(p) = &h.bt {
                                            kv(ui, "回看天数", &format!("{} 日", p.lookback));
                                            kv(ui, "持仓数", &format!("Top {}", p.top));
                                            kv(ui, "调仓间隔", &format!("{} 个交易日", p.rebalance));
                                            kv(ui, "回测区间", &format!("{} ~ {}", p.start, p.end));
                                            kv(
                                                ui,
                                                "交易成本",
                                                &format!(
                                                    "万{} · 千{} · {}bp",
                                                    fmt_num(p.commission_wan, 1),
                                                    fmt_num(p.stamp_qian, 2),
                                                    fmt_num(p.slippage_bps, 1)
                                                ),
                                            );
                                        } else if let Some(p) = &h.sc {
                                            kv(ui, "回看天数", &format!("{} 日", p.lookback));
                                            kv(ui, "入选数量", &format!("{} 只", p.top));
                                            kv(ui, "选股日", &p.date);
                                            kv(
                                                ui,
                                                "股票池",
                                                if p.board_all { "全部 A 股" } else { "按板块过滤" },
                                            );
                                            kv(
                                                ui,
                                                "最小成交额",
                                                &format!("{} 万", fmt_num(p.min_amount_wan, 0)),
                                            );
                                        }
                                    });
                            });
                        ui.add_space(12.0);

                        section_title(ui, "数据版本");
                        ui.add_space(6.0);
                        egui::Frame::new()
                            .fill(CARD_HI)
                            .corner_radius(R_CTRL)
                            .stroke(Stroke::new(1.0, BORDER))
                            .inner_margin(Margin::symmetric(9, 9))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                                egui::Grid::new("hist_data_grid")
                                    .num_columns(2)
                                    .spacing([8.0, 6.0])
                                    .show(ui, |ui| {
                                        kv(
                                            ui,
                                            "行情快照",
                                            if self.latest_date.is_empty() {
                                                "-"
                                            } else {
                                                self.latest_date.as_str()
                                            },
                                        );
                                        match h.out.as_ref() {
                                            Some(o) => {
                                                kv(
                                                    ui,
                                                    "标的·交易日",
                                                    &format!("{} / {}", o.n_symbols, o.n_days),
                                                );
                                            }
                                            None => {
                                                if let Some(m) = h
                                                    .saved
                                                    .as_ref()
                                                    .and_then(|s| s.summary.as_ref())
                                                {
                                                    kv(
                                                        ui,
                                                        "标的·交易日",
                                                        &format!("{} / {}", m.n_symbols, m.n_days),
                                                    );
                                                } else if let Some(s) = h
                                                    .saved
                                                    .as_ref()
                                                    .filter(|s| !s.rows.is_empty())
                                                {
                                                    let d = h
                                                        .sc
                                                        .as_ref()
                                                        .map(|p| p.date.clone())
                                                        .unwrap_or_else(|| "-".into());
                                                    kv(
                                                        ui,
                                                        "标的·交易日",
                                                        &format!("{} 只入选 / {}", s.rows.len(), d),
                                                    );
                                                } else {
                                                    let d = h
                                                        .sc
                                                        .as_ref()
                                                        .map(|p| p.date.as_str())
                                                        .unwrap_or("-");
                                                    kv(ui, "标的·交易日", &format!("全市场 / {}", d));
                                                }
                                            }
                                        }
                                        kv(ui, "复权方式", "前复权");
                                        kv(ui, "基准", "沪深300");
                                        kv(
                                            ui,
                                            "记录来源",
                                            if h.out.is_some() {
                                                "本次会话"
                                            } else {
                                                "历史快照（已持久化）"
                                            },
                                        );
                                        if let Some(s) = h.saved.as_ref() {
                                            if !s.data_version.is_empty() {
                                                kv(ui, "数据版本", &s.data_version);
                                            }
                                        }
                                    });
                            });
                        ui.add_space(12.0);

                        dashed_hint(
                            ui,
                            "选中另一条实验即可切换查看其净值、回撤与最近交易；参数快照随实验一并保存。",
                        );
                        ui.add_space(10.0);
                        if ghost_button(ui, "删除此记录") {
                            delete = Some(sel);
                        }
                    });
                },
            );
        });

        if let Some(i) = clicked {
            self.hist_sel = i;
        }
        if let Some(i) = view_report {
            if let Some(o) = self.history.get(i).and_then(|h| h.out.as_ref()) {
                self.out = Some((**o).clone());
                self.tab = 0;
                self.report_tab = 0;
                self.wb_chart_tab = 0;
                self.symbol_sel = 0;
            }
        }
        if let Some(i) = rerun {
            if let Some(h) = self.history.get(i).cloned() {
                if let Some(p) = h.bt {
                    self.bt = p;
                    self.tab = 0;
                    self.start_bt();
                } else if let Some(p) = h.sc {
                    self.sc = p;
                    self.tab = 1;
                    self.start_screen();
                }
            }
        }
        if clear {
            self.clear_history_store();
        } else if let Some(i) = delete {
            if i < self.history.len() {
                let removed = self.history.remove(i);
                self.hist_sel = i.min(self.history.len().saturating_sub(1));
                self.persist_history();
                self.log(0, format!("已删除运行记录 R-{:04}", removed.id));
            }
        }
    }

    // ==================== 设置 ====================

    /// 设置：数据目录、默认交易成本、主题色板与命令行参数说明（只读展示）。
    pub fn settings_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            pill(ui, "设置", ACCENT);
            ui.add_space(2.0);
            ui.label(RichText::new("外观与运行环境").size(FS_H1).strong().color(TEXT));
        });
        ui.add_space(10.0);

        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "数据目录");
            ui.add_space(8.0);
            kv(ui, "当前目录", &self.root);
            kv(
                ui,
                "默认目录",
                "自动定位（--data-root → RUSTQUANT_DATA_ROOT → rustquant.conf 的 data_dir → 旧版 workspace/data_root → 工作目录/程序目录向上）",
            );
            kv(
                ui,
                "最新交易日",
                if self.latest_date.is_empty() {
                    "-"
                } else {
                    self.latest_date.as_str()
                },
            );
            let summary = match &self.info {
                Some(i) => format!(
                    "{} 只证券 · {} 个交易日 · 覆盖 {}–{}",
                    i.n_securities,
                    i.n_days,
                    i.years.first().copied().unwrap_or(0),
                    i.years.last().copied().unwrap_or(0)
                ),
                None => "读取数据目录…".to_string(),
            };
            kv(ui, "体检概要", &summary);
            ui.add_space(6.0);
            ui.label(
                RichText::new("切换数据目录：启动时传入 --data-root <目录>；目录结构为日线 parquet 分区（stock/* 与 index/daily）。")
                    .size(FS_MICRO)
                    .color(FAINT),
            );
        });
        ui.add_space(10.0);
        crate::updater::settings_card(ui);
        crate::data_updater::settings_card(ui);
        ui.add_space(10.0);
        self.logs_block(ui);
        ui.add_space(10.0);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "交易成本（当前回测参数）");
            ui.add_space(8.0);
            let cols = ui.columns(4, |c| {
                kpi_tile(&mut c[0], "佣金(万分之)", &fmt_num(self.bt.commission_wan, 2), TEXT, "双边收取");
                kpi_tile(&mut c[1], "最低佣金(元)", &fmt_num(self.bt.commission_min, 1), TEXT, "单笔下限");
                kpi_tile(&mut c[2], "印花税(千分)", &fmt_num(self.bt.stamp_qian, 2), TEXT, "卖出单边");
                kpi_tile(&mut c[3], "滑点(bp)", &fmt_num(self.bt.slippage_bps, 1), ACCENT, "买升卖降");
            });
            let _ = cols;
            ui.add_space(8.0);
            ui.label(
                RichText::new("以上为回测工作台当前参数；在回测工作台参数条中调整，改动即时生效。")
                    .size(FS_MICRO)
                    .color(FAINT),
            );
        });
        ui.add_space(10.0);

        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "主题 · 暖纸实验笔记本");
            ui.add_space(8.0);
            ui.label(
                RichText::new("暖纸底、深绿主色、宋体标题、等宽数字；涨红跌绿；一个视觉主角（总收益）。")
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            ui.add_space(10.0);
            let swatches: [(&str, Color32); 8] = [
                ("BG 画布", BG),
                ("PANEL 面板", PANEL),
                ("CARD 卡片", CARD),
                ("BORDER 描边", BORDER_HI),
                ("TEXT 正文", TEXT),
                ("ACCENT 深绿", ACCENT),
                ("UP 涨", UP),
                ("DOWN 跌", DOWN),
            ];
            for row in swatches.chunks(4) {
                ui.columns(4, |c| {
                    for (k, (name, color)) in row.iter().enumerate() {
                        c[k].horizontal(|ui| {
                            let (r, p) = ui.allocate_painter(Vec2::new(18.0, 18.0), Sense::hover());
                            p.rect_filled(r.rect, CornerRadius::same(3), *color);
                            p.rect_stroke(
                                r.rect,
                                CornerRadius::same(3),
                                Stroke::new(1.0, BORDER_HI),
                                egui::StrokeKind::Inside,
                            );
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                ui.label(RichText::new(*name).size(FS_MICRO).color(MUTED));
                                ui.label(mono(hex(*color), FS_MICRO, TEXT));
                            });
                        });
                    }
                });
                ui.add_space(6.0);
            }
        });
        ui.add_space(10.0);

        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "命令行参数");
            ui.add_space(8.0);
            for (flag, desc) in [
                ("--data-root <目录>", "指定行情数据目录"),
                ("--autorun", "启动后自动运行当前页签（回测 / 选股）"),
                ("--tab <0-9>", "启动页签：0 回测 / 1 选股 / 2 数据 / 3 策略库 / 4 记录 / 5 滚动验证 / 6 同花顺连接 / 7 问财选股 / 8 实时行情 / 9 设置"),
                ("--report-tab <0-3>", "报告子页签：0 交易记录 / 1 每日收益 / 2 个股K线 / 3 绩效分析"),
                ("--screenshot <png>", "首屏渲染完成后自动截屏保存并退出（隐含 --autorun）"),
                ("--scroll <px>", "截屏前将中央页面滚动到指定像素位置"),
            ] {
                ui.horizontal(|ui| {
                    ui.label(mono(flag, FS_SMALL, ACCENT));
                    ui.label(RichText::new(desc).size(FS_SMALL).color(MUTED));
                });
                ui.add_space(4.0);
            }
        });
        ui.add_space(10.0);

        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "关于");
            ui.add_space(8.0);
            kv(ui, "应用", "RustQuant 桌面版（qdesk）");
            kv(ui, "界面框架", "eframe / egui 0.38");
            kv(ui, "数据格式", "本地日线 parquet 分区，前复权回测，原始价判断涨跌停");
            ui.add_space(4.0);
        });
    }

    // ==================== 滚动验证（预测 → 验证 → 改进） ====================

    /// 滚动样本外验证页：OOS 总览、OOS 净值曲线（含沪深300）、逐折表、逐年度表、
    /// 参数演化与预测账本（当时给出的名单与后续验证结果）。
    pub fn wf_view(&mut self, ui: &mut egui::Ui) {
        if self.busy {
            busy_view(
                ui,
                "正在推进预测账本…",
                "每折只用训练窗口内当时已知的数据评估候选参数并生成预测，再用之后发生的行情验证；首次运行需评估全部候选参数，约数分钟",
            );
            return;
        }
        if self.wf.is_none() {
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add_space(4.0);
                ui.label(serif("滚动样本外验证：预测 → 验证 → 改进", FS_H2 + 2.0, TEXT).strong());
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "每一折只用训练窗口内（截至训练期末收盘）的数据选择参数并给出预测名单，再用之后真实发生的行情验证预测准确度（命中率、IC、超额），并据此在下一折重新选参数。已写入账本的预测与评分永不改写。",
                    )
                    .size(FS_SMALL)
                    .color(MUTED),
                );
                ui.add_space(10.0);
                if primary_button_sized(ui, "检查数据并推进账本", true, 168.0, 30.0) {
                    self.start_wf();
                }
                ui.add_space(4.0);
            });
            return;
        }

        let mut want_refresh = false;
        {
            let o = self.wf.as_ref().unwrap();
            let l = &o.ledger;
            let s = &l.summary;
            let opt = |v: Option<f64>, dec: usize| -> String {
                v.map(|x| fmt_num(x, dec)).unwrap_or_else(|| "-".into())
            };

            // ---- 口径说明 + 账本版本 ----
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    pill(ui, "预测 → 验证 → 改进", ACCENT);
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(format!(
                            "账本 v{}{} · 样本数据截至 {} · 候选 {} 组 · 训练{}年 / 测试{}年 / 步长{}年 · 起始年 {}",
                            o.version,
                            if o.changed { "（新版本）" } else { "（数据未推进）" },
                            l.data_version.last_date,
                            l.config.grid.len(),
                            l.config.train_years,
                            l.config.test_years,
                            l.config.step_years,
                            l.config.start_year
                        ))
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ghost_button(ui, "检查新数据") {
                            want_refresh = true;
                        }
                    });
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(
                            "① 预测：每折只用训练窗口内（截至训练期末收盘）的数据评估全部候选参数，选出训练期最优参数，并在测试窗口每个调仓日收盘后给出 top N 名单与得分。② 验证：按 T+1 开盘买入、下一调仓日开盘卖出（涨停/停牌买不进的不计入收益，跌停/停牌卖不出顺延至下一交易日、最长 5 日）计算真实收益；折边界/折内持仓重叠期（含自学习组合与逐臂）截断到下一期买入日，避免重叠区间被复利两次；另给扣费净口径（每期换手 × 双边费率：佣金 3bp、印花税 5bp、滑点 5bp、过户费 0.1bp）；统计命中率（top N 中正收益占比）、Spearman IC（预测得分与实际收益的秩相关）与相对沪深300超额。③ 改进：下一折用滚动更新的训练数据重新选参数，并与上一折参数在同一测试窗口的表现对比（换参数是否改进）。④ 自学习：多臂并行预测，权重只引用卖出日 ≤ 信号日的已结算预测（lag2 硬规则，冷启动等权），按已结算超额/IC 更新各臂权重后加权组合下一期预测，并与等权基线对比检验学习是否真的改进。",
                        )
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                });
                ui.add_space(4.0);
                ui.label(mono(
                    format!(
                        "账本目录 {} · 本次推进 {:.2}s{} · {}",
                        o.ledger_dir,
                        o.secs,
                        if o.cached { "（行情缓存命中）" } else { "" },
                        if o.changed {
                            "历史版本与历史预测/评分均未改动".to_string()
                        } else {
                            format!(
                                "数据未推进，保持 v{}，历史预测/评分未被改写",
                                o.version
                            )
                        }
                    ),
                    FS_MICRO,
                    FAINT,
                ));
            });
            ui.add_space(10.0);

            // ---- OOS 总览 KPI 卡 ----
            let kpis: Vec<(String, String, Color32, String)> = vec![
                (
                    "OOS 年化".into(),
                    fmt_pct(s.cagr),
                    sign_color(s.cagr),
                    format!("基准年化 {}", fmt_pct(s.bench_cagr)),
                ),
                (
                    "扣费净年化".into(),
                    fmt_pct(s.net_cagr),
                    sign_color(s.net_cagr),
                    format!(
                        "净总收益 {} · 费耗 {:.2}% · 均换手 {:.2}x",
                        fmt_pct(s.net_total_return),
                        s.fee_drag_cagr * 100.0,
                        s.avg_turnover
                    ),
                ),
                (
                    "OOS 夏普".into(),
                    fmt_num(s.sharpe, 2),
                    sign_color(s.sharpe),
                    format!("Calmar {}", fmt_num(s.calmar, 2)),
                ),
                (
                    "最大回撤".into(),
                    fmt_pct_plain(s.max_drawdown),
                    sign_color(s.max_drawdown),
                    format!("超额年化 {}", fmt_pct(s.excess_cagr)),
                ),
                (
                    "平均命中率".into(),
                    fmt_pct_plain(s.avg_hit_rate),
                    if s.avg_hit_rate >= 0.5 { UP } else { TEXT },
                    "top N 中正收益占比".into(),
                ),
                (
                    "平均 IC".into(),
                    opt(s.avg_ic, 3),
                    s.avg_ic.map(sign_color).unwrap_or(TEXT),
                    "得分与实际收益 Spearman".into(),
                ),
                (
                    "胜基准比例".into(),
                    fmt_pct_plain(s.beat_rate),
                    if s.beat_rate >= 0.5 { UP } else { TEXT },
                    "结算次数中跑赢沪深300".into(),
                ),
                (
                    "折数 · 预测".into(),
                    format!("{} 折 · {} 条", s.n_folds, s.n_predictions),
                    TEXT,
                    format!("已结算 {} / 待验证 {}", s.n_settled, s.n_pending),
                ),
            ];
            let total_cards = kpis.len() + 1;
            let avail = ui.available_width();
            let per_row: usize = if avail >= 820.0 {
                4
            } else if avail >= 540.0 {
                3
            } else {
                2
            };
            let gap = 10.0_f32;
            let card_w = ((avail - gap * (per_row - 1) as f32) / per_row as f32).max(96.0);
            let kpi_min_h = KPI_ROW_H - 22.0;
            let rows = (total_cards + per_row - 1) / per_row;
            let mut idx = 0usize;
            for _ in 0..rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for _ in 0..per_row {
                        if idx >= total_cards {
                            break;
                        }
                        ui.allocate_ui_with_layout(
                            Vec2::new(card_w, KPI_ROW_H),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                if idx == 0 {
                                    kpi_card_lead(
                                        ui,
                                        "OOS 总收益",
                                        &fmt_pct(s.total_return),
                                        INK,
                                        &[
                                            format!("基准 沪深300 {}", fmt_pct(s.bench_total_return)),
                                            format!("超额 {}", fmt_pct(s.excess_total)),
                                        ],
                                        kpi_min_h,
                                    );
                                } else {
                                    let (label, value, color, sub) = &kpis[idx - 1];
                                    kpi_card_h(ui, label, value, *color, sub, kpi_min_h);
                                }
                            },
                        );
                        idx += 1;
                    }
                });
                ui.add_space(gap);
            }

            // ---- OOS 净值曲线 ----
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "OOS 净值曲线（各测试窗口首尾拼接）");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("沪深300").size(FS_MICRO).color(BENCH));
                        let (r, p) = ui.allocate_painter(Vec2::new(10.0, 10.0), Sense::hover());
                        p.circle_filled(r.rect.center(), 3.5, BENCH);
                        ui.add_space(4.0);
                        ui.label(RichText::new("策略 OOS").size(FS_MICRO).color(CURVE));
                        let (r, p) = ui.allocate_painter(Vec2::new(10.0, 10.0), Sense::hover());
                        p.circle_filled(r.rect.center(), 3.5, CURVE);
                    });
                });
                ui.add_space(6.0);
                let dates: Vec<_> = s
                    .curve
                    .iter()
                    .filter_map(|p| qcore::parse_date(&p.date))
                    .collect();
                if dates.len() == s.curve.len() && dates.len() >= 2 {
                    let nav: Vec<f64> = s.curve.iter().map(|p| p.nav).collect();
                    let bench: Vec<f64> = s.curve.iter().map(|p| p.bench_nav).collect();
                    charts::draw_nav(ui, &dates, &nav, &bench, 280.0);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "样本外区间 {} ~ {} · 共 {} 次结算 · 起点净值 1.00",
                            s.oos_start.clone().unwrap_or_else(|| "-".into()),
                            s.oos_end.clone().unwrap_or_else(|| "-".into()),
                            s.n_settled
                        ))
                        .size(FS_MICRO)
                        .color(FAINT),
                    );
                } else {
                    dashed_hint(
                        ui,
                        "暂无足够的已结算预测，无法绘制 OOS 曲线；待后续行情验证后自动补全。",
                    );
                }
            });
            ui.add_space(10.0);

            // ---- 逐折表格 ----
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                section_title(ui, "逐折明细（训练期选择 → 测试期验证）");
                ui.add_space(6.0);
                if s.fold_stats.is_empty() {
                    dashed_hint(ui, "暂无折记录：需要至少一个完整训练窗口（默认 3 年）与之后的测试窗口。");
                } else {
                    egui::ScrollArea::horizontal()
                        .id_salt("wf_folds_scroll")
                        .show(ui, |ui| {
                            egui::Grid::new("wf_folds_grid")
                                .num_columns(12)
                                .striped(true)
                                .spacing([18.0, 5.0])
                                .show(ui, |ui| {
                                    for h in [
                                        "折", "训练期", "选中参数", "测试期", "测试收益", "超额",
                                        "夏普", "最大回撤", "命中率", "IC", "胜基准", "预测(结算/全部)",
                                    ] {
                                        ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                                    }
                                    ui.end_row();
                                    for f in &s.fold_stats {
                                        ui.label(mono(format!("{}", f.fold_id), 12.0, MUTED));
                                        ui.label(
                                            RichText::new(format!(
                                                "{} ~ {}",
                                                f.train_start, f.train_end
                                            ))
                                            .size(FS_SMALL)
                                            .color(MUTED),
                                        );
                                        ui.label(
                                            RichText::new(f.selected.label())
                                                .size(FS_SMALL)
                                                .color(TEXT),
                                        );
                                        ui.label(
                                            RichText::new(format!(
                                                "{} ~ {}",
                                                f.test_start, f.test_end
                                            ))
                                            .size(FS_SMALL)
                                            .color(MUTED),
                                        );
                                        ui.label(
                                            mono(
                                                fmt_pct(f.total_return),
                                                12.0,
                                                sign_color(f.total_return),
                                            )
                                            .strong(),
                                        );
                                        ui.label(
                                            mono(
                                                fmt_pct(f.excess),
                                                12.0,
                                                sign_color(f.excess),
                                            )
                                            .strong(),
                                        );
                                        ui.label(mono(
                                            fmt_num(f.sharpe, 2),
                                            12.0,
                                            sign_color(f.sharpe),
                                        ));
                                        ui.label(mono(
                                            fmt_pct_plain(f.max_drawdown),
                                            12.0,
                                            MUTED,
                                        ));
                                        ui.label(mono(
                                            fmt_pct_plain(f.hit_rate),
                                            12.0,
                                            if f.hit_rate >= 0.5 { UP } else { MUTED },
                                        ));
                                        ui.label(mono(
                                            opt(f.ic, 3),
                                            12.0,
                                            f.ic.map(sign_color).unwrap_or(MUTED),
                                        ));
                                        ui.label(
                                            RichText::new(if f.beat_bench { "是" } else { "否" })
                                                .size(FS_SMALL)
                                                .color(if f.beat_bench { UP } else { DOWN }),
                                        );
                                        ui.label(mono(
                                            format!("{}/{}", f.n_settled, f.n_predictions),
                                            12.0,
                                            MUTED,
                                        ));
                                        ui.end_row();
                                    }
                                });
                        });
                }
            });
            ui.add_space(10.0);

            // ---- 逐年度收益与预测准确度 ----
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                section_title(ui, "逐年度：收益与预测准确度");
                ui.add_space(6.0);
                if s.yearly.is_empty() {
                    dashed_hint(ui, "暂无已结算的年度数据。");
                } else {
                    egui::Grid::new("wf_yearly_grid")
                        .num_columns(7)
                        .striped(true)
                        .spacing([22.0, 5.0])
                        .show(ui, |ui| {
                            for h in [
                                "年度", "策略收益", "沪深300", "超额", "命中率", "IC", "结算次数",
                            ] {
                                ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                            }
                            ui.end_row();
                            for y in &s.yearly {
                                ui.label(mono(format!("{}", y.year), 12.0, TEXT));
                                ui.label(
                                    mono(fmt_pct(y.ret), 12.0, sign_color(y.ret)).strong(),
                                );
                                ui.label(mono(
                                    fmt_pct(y.bench_ret),
                                    12.0,
                                    sign_color(y.bench_ret),
                                ));
                                ui.label(
                                    mono(fmt_pct(y.excess), 12.0, sign_color(y.excess)).strong(),
                                );
                                ui.label(mono(
                                    fmt_pct_plain(y.hit_rate),
                                    12.0,
                                    if y.hit_rate >= 0.5 { UP } else { MUTED },
                                ));
                                ui.label(mono(
                                    opt(y.ic, 3),
                                    12.0,
                                    y.ic.map(sign_color).unwrap_or(MUTED),
                                ));
                                ui.label(mono(format!("{}", y.n), 12.0, MUTED));
                                ui.end_row();
                            }
                        });
                }
            });
            ui.add_space(10.0);

            // ---- 参数演化 ----
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                section_title(ui, "参数演化（每折选了什么，换参数是否改进）");
                ui.add_space(6.0);
                if s.param_evolution.is_empty() {
                    dashed_hint(ui, "暂无参数演化记录。");
                } else {
                    for e in &s.param_evolution {
                        egui::Frame::new()
                            .fill(CARD_HI)
                            .corner_radius(R_CTRL)
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    pill(ui, &format!("第 {} 折", e.fold_id), ACCENT);
                                    ui.label(
                                        RichText::new(format!("选中 {}", e.selected.label()))
                                            .size(FS_SMALL)
                                            .color(TEXT)
                                            .strong(),
                                    );
                                    match &e.prev_selected {
                                        None => {
                                            ui.label(
                                                RichText::new("首折：没有上一折参数可比")
                                                    .size(FS_SMALL)
                                                    .color(FAINT),
                                            );
                                        }
                                        Some(prev) => {
                                            ui.label(
                                                RichText::new(format!(
                                                    "上一折参数 {}",
                                                    prev.label()
                                                ))
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "上一折参数在本折测试：收益 {} · 夏普 {}",
                                                    e.prev_test_return
                                                        .map(fmt_pct)
                                                        .unwrap_or_else(|| "-".into()),
                                                    opt(e.prev_test_sharpe, 2)
                                                ))
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "新参数在本折测试：收益 {} · 夏普 {}",
                                                    e.cur_test_return
                                                        .map(fmt_pct)
                                                        .unwrap_or_else(|| "-".into()),
                                                    opt(e.cur_test_sharpe, 2)
                                                ))
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                            );
                                            match e.switch_improved {
                                                Some(true) => {
                                                    pill(ui, "换参数改进", UP);
                                                }
                                                Some(false) => {
                                                    pill(ui, "换参数未改进", DOWN);
                                                }
                                                None => {
                                                    pill_plain(ui, "暂无可比数据");
                                                }
                                            }
                                        }
                                    }
                                });
                            });
                        ui.add_space(6.0);
                    }
                }
            });
            ui.add_space(10.0);

            // ---- 自学习闭环（t23）：权重演化 / 学习组合 / 逐臂与逐折表现 ----
            let ls = &l.learn_summary;
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "自学习闭环（已结算预测 → 权重更新 → 下一期组合）");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(mono(
                            format!(
                                "policy {} · 权重快照 {} 次 · 最近更新 {}",
                                l.policy.label(),
                                l.weights.len(),
                                if ls.latest_weights_as_of.is_empty() {
                                    "-"
                                } else {
                                    ls.latest_weights_as_of.as_str()
                                }
                            ),
                            FS_MICRO,
                            FAINT,
                        ));
                    });
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "权重只引用卖出日 ≤ 信号日 T 的已结算预测（lag2 硬规则）；可用结算 < min_obs 时冷启动为等权；默认 policy = Equal（等权先验，「学不动」先验），EwmaExcess / EwmaIc 为 shadow 候选、需过晋升门。学习组合 = 10 个核心股票臂的横截面 z 分数按当期权重合成共识信号 → top 20（10 日调仓，T+1 开盘成交）；等权基线 = 同一合成口径各核心臂等权——两者之差才是「学习」带来的改进。逐臂预测结算只用于权重学习。",
                    )
                    .size(FS_MICRO)
                    .color(MUTED),
                );
                ui.add_space(8.0);
                if ls.n_arms == 0 || ls.n_predictions == 0 || ls.n_composite == 0 {
                    dashed_hint(
                        ui,
                        "暂无自学习臂的预测：首次运行账本后自动生成（核心 10 臂；B_all5 多因子与可转债低价轮动随扩展候选纳入）。",
                    );
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 22.0;
                        metric_cell(ui, "学习组合总收益", &fmt_pct(ls.total_return), sign_color(ls.total_return));
                        metric_cell(ui, "年化", &fmt_pct(ls.cagr), sign_color(ls.cagr));
                        metric_cell(ui, "Sharpe", &fmt_num(ls.sharpe, 2), sign_color(ls.sharpe));
                        metric_cell(ui, "最大回撤", &fmt_pct_plain(ls.max_drawdown), MUTED);
                        metric_cell(ui, "Calmar", &fmt_num(ls.calmar, 2), sign_color(ls.calmar));
                        metric_cell(ui, "超额(相对沪深300)", &fmt_pct(ls.excess_total), sign_color(ls.excess_total));
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 22.0;
                        metric_cell(ui, "等权基线总收益", &fmt_pct(ls.equal_total_return), sign_color(ls.equal_total_return));
                        metric_cell(ui, "等权年化", &fmt_pct(ls.equal_cagr), sign_color(ls.equal_cagr));
                        metric_cell(ui, "等权 Sharpe", &fmt_num(ls.equal_sharpe, 2), sign_color(ls.equal_sharpe));
                        metric_cell(ui, "等权最大回撤", &fmt_pct_plain(ls.equal_max_drawdown), MUTED);
                        metric_cell(ui, "基准总收益", &fmt_pct(ls.bench_total_return), sign_color(ls.bench_total_return));
                        metric_cell(ui, "平均命中率", &fmt_pct_plain(ls.avg_hit_rate), if ls.avg_hit_rate >= 0.5 { UP } else { TEXT });
                        metric_cell(ui, "平均 IC", &opt(ls.avg_ic, 3), ls.avg_ic.map(sign_color).unwrap_or(TEXT));
                        metric_cell(ui, "胜基准比例", &fmt_pct_plain(ls.beat_rate), if ls.beat_rate >= 0.5 { UP } else { TEXT });
                        metric_cell(ui, "臂 · 预测", &format!("{} · {}", ls.n_arms, ls.n_predictions), TEXT);
                        metric_cell(ui, "已结算 / 待验证", &format!("{} / {}", ls.n_settled, ls.n_pending), TEXT);
                        metric_cell(ui, "学习组合 · 预测", &format!("{} · 已结算 {}", ls.n_composite, ls.n_composite_settled), TEXT);
                    });
                    ui.add_space(6.0);
                    ui.label(mono(
                        format!(
                            "学习组合区间 {} ~ {} · 起点净值 1.00 · 与「滚动验证」主组合（逐折换参数）独立并行记账，互不改写",
                            ls.oos_start.clone().unwrap_or_else(|| "-".into()),
                            ls.oos_end.clone().unwrap_or_else(|| "-".into())
                        ),
                        FS_MICRO,
                        FAINT,
                    ));

                    // 权重演化
                    if !l.weights.is_empty() {
                        ui.add_space(10.0);
                        ui.label(RichText::new("权重演化（权重变化的快照；旧快照随账本版本保留）").size(FS_SMALL).color(TEXT).strong());
                        ui.add_space(4.0);
                        let start = l.weights.len().saturating_sub(8);
                        for snap in &l.weights[start..] {
                            let mut ws = snap.weights.clone();
                            ws.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(&b.0)));
                            let line = ws
                                .iter()
                                .map(|(a, w)| format!("{a} {:.3}", w))
                                .collect::<Vec<_>>()
                                .join(" · ");
                            ui.horizontal_wrapped(|ui| {
                                ui.label(mono(&snap.as_of, 12.0, MUTED));
                                if snap.changed {
                                    pill(ui, "已更新", ACCENT);
                                } else {
                                    pill_plain(ui, "沿用上一快照");
                                }
                                ui.label(
                                    RichText::new(format!(
                                        "可用结算 {} · {}",
                                        snap.n_usable, snap.note
                                    ))
                                    .size(FS_MICRO)
                                    .color(FAINT),
                                );
                            });
                            ui.label(RichText::new(line).size(FS_MICRO).color(TEXT));
                            ui.add_space(3.0);
                        }
                        if l.weights.len() > 8 {
                            ui.label(
                                RichText::new(format!(
                                    "展示最近 8 次快照（共 {} 次）；完整历史见账本文件。",
                                    l.weights.len()
                                ))
                                .size(FS_MICRO)
                                .color(FAINT),
                            );
                        }
                    }

                    // 逐臂表现
                    if !ls.arm_stats.is_empty() {
                        ui.add_space(10.0);
                        ui.label(RichText::new("逐臂表现（已结算预测链式净值 + 当前权重）").size(FS_SMALL).color(TEXT).strong());
                        ui.add_space(4.0);
                        egui::ScrollArea::horizontal()
                            .id_salt("wf_learn_arms_scroll")
                            .show(ui, |ui| {
                                egui::Grid::new("wf_learn_arms_grid")
                                    .num_columns(11)
                                    .striped(true)
                                    .spacing([14.0, 5.0])
                                    .show(ui, |ui| {
                                        for h in [
                                            "臂", "类型", "预测", "结算", "总收益", "平均超额",
                                            "Sharpe", "命中率", "平均IC", "胜基准", "当前权重",
                                        ] {
                                            ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                                        }
                                        ui.end_row();
                                        for a in &ls.arm_stats {
                                            ui.label(RichText::new(&a.arm_id).size(FS_SMALL).color(TEXT));
                                            ui.label(RichText::new(&a.kind).size(FS_MICRO).color(FAINT));
                                            ui.label(mono(format!("{}", a.n_predictions), 12.0, MUTED));
                                            ui.label(mono(format!("{}", a.n_settled), 12.0, MUTED));
                                            ui.label(mono(fmt_pct(a.total_return), 12.0, sign_color(a.total_return)).strong());
                                            ui.label(mono(fmt_pct(a.avg_excess), 12.0, sign_color(a.avg_excess)));
                                            ui.label(mono(fmt_num(a.sharpe, 2), 12.0, sign_color(a.sharpe)));
                                            ui.label(mono(fmt_pct_plain(a.avg_hit_rate), 12.0, if a.avg_hit_rate >= 0.5 { UP } else { MUTED }));
                                            ui.label(mono(opt(a.avg_ic, 3), 12.0, a.avg_ic.map(sign_color).unwrap_or(MUTED)));
                                            ui.label(mono(fmt_pct_plain(a.beat_rate), 12.0, MUTED));
                                            ui.label(mono(a.weight.map(|w| format!("{:.3}", w)).unwrap_or_else(|| "-".into()), 12.0, TEXT));
                                            ui.end_row();
                                        }
                                    });
                            });
                    }

                    // 逐折（学习组合）
                    if !ls.fold_stats.is_empty() {
                        ui.add_space(10.0);
                        ui.label(RichText::new("逐折：学习组合 vs 等权基线 vs 沪深300").size(FS_SMALL).color(TEXT).strong());
                        ui.add_space(4.0);
                        egui::ScrollArea::horizontal()
                            .id_salt("wf_learn_folds_scroll")
                            .show(ui, |ui| {
                                egui::Grid::new("wf_learn_folds_grid")
                                    .num_columns(11)
                                    .striped(true)
                                    .spacing([14.0, 5.0])
                                    .show(ui, |ui| {
                                        for h in [
                                            "折", "测试期", "学习收益", "等权收益", "超额", "Sharpe",
                                            "回撤", "命中率", "IC", "胜基准", "结算",
                                        ] {
                                            ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                                        }
                                        ui.end_row();
                                        for f in &ls.fold_stats {
                                            ui.label(mono(format!("{}", f.fold_id), 12.0, MUTED));
                                            ui.label(RichText::new(format!("{} ~ {}", f.test_start, f.test_end)).size(FS_SMALL).color(MUTED));
                                            ui.label(mono(fmt_pct(f.total_return), 12.0, sign_color(f.total_return)).strong());
                                            ui.label(mono(fmt_pct(f.equal_return), 12.0, sign_color(f.equal_return)));
                                            ui.label(mono(fmt_pct(f.excess), 12.0, sign_color(f.excess)).strong());
                                            ui.label(mono(fmt_num(f.sharpe, 2), 12.0, sign_color(f.sharpe)));
                                            ui.label(mono(fmt_pct_plain(f.max_drawdown), 12.0, MUTED));
                                            ui.label(mono(fmt_pct_plain(f.hit_rate), 12.0, if f.hit_rate >= 0.5 { UP } else { MUTED }));
                                            ui.label(mono(opt(f.ic, 3), 12.0, f.ic.map(sign_color).unwrap_or(MUTED)));
                                            ui.label(RichText::new(if f.beat_bench { "是" } else { "否" }).size(FS_SMALL).color(if f.beat_bench { UP } else { DOWN }));
                                            ui.label(mono(format!("{}", f.n_settled), 12.0, MUTED));
                                            ui.end_row();
                                        }
                                    });
                            });
                    }

                    // 逐年度（学习组合）
                    if !ls.yearly.is_empty() {
                        ui.add_space(10.0);
                        ui.label(RichText::new("逐年度：学习组合 / 等权基线 / 沪深300").size(FS_SMALL).color(TEXT).strong());
                        ui.add_space(4.0);
                        egui::Grid::new("wf_learn_yearly_grid")
                            .num_columns(8)
                            .striped(true)
                            .spacing([18.0, 5.0])
                            .show(ui, |ui| {
                                for h in ["年度", "学习收益", "等权收益", "沪深300", "超额", "命中率", "IC", "结算"] {
                                    ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                                }
                                ui.end_row();
                                for y in &ls.yearly {
                                    ui.label(mono(format!("{}", y.year), 12.0, TEXT));
                                    ui.label(mono(fmt_pct(y.ret), 12.0, sign_color(y.ret)).strong());
                                    ui.label(mono(fmt_pct(y.equal_ret), 12.0, sign_color(y.equal_ret)));
                                    ui.label(mono(fmt_pct(y.bench_ret), 12.0, sign_color(y.bench_ret)));
                                    ui.label(mono(fmt_pct(y.excess), 12.0, sign_color(y.excess)).strong());
                                    ui.label(mono(fmt_pct_plain(y.hit_rate), 12.0, if y.hit_rate >= 0.5 { UP } else { MUTED }));
                                    ui.label(mono(opt(y.ic, 3), 12.0, y.ic.map(sign_color).unwrap_or(MUTED)));
                                    ui.label(mono(format!("{}", y.n), 12.0, MUTED));
                                    ui.end_row();
                                }
                            });
                    }
                }
            });
            ui.add_space(10.0);

            // ---- 预测账本：当时给出的名单 + 后续验证 ----
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    section_title(ui, "预测账本（当时给出的名单 → 之后发生的验证）");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(mono(
                            format!(
                                "共 {} 条 · 待验证 {} 条（持有期未结束）",
                                l.predictions.len(),
                                s.n_pending
                            ),
                            FS_MICRO,
                            FAINT,
                        ));
                    });
                });
                ui.add_space(6.0);
                if l.predictions.is_empty() {
                    dashed_hint(ui, "暂无预测记录。");
                } else {
                    egui::ScrollArea::horizontal()
                        .id_salt("wf_pred_scroll")
                        .show(ui, |ui| {
                            egui::Grid::new("wf_pred_grid")
                                .num_columns(10)
                                .striped(true)
                                .spacing([16.0, 5.0])
                                .show(ui, |ui| {
                                    for h in [
                                        "预测日", "状态", "折", "参数", "预测名单（代码/得分）",
                                        "持有期", "实际收益", "超额", "命中率", "IC",
                                    ] {
                                        ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                                    }
                                    ui.end_row();
                                    let start = l.predictions.len().saturating_sub(16);
                                    for p in l.predictions[start..].iter().rev() {
                                        ui.label(mono(&p.predict_date, 12.0, TEXT));
                                        let settled = p.status == "settled";
                                        if settled {
                                            pill(ui, "已验证", ACCENT);
                                        } else {
                                            pill_plain(ui, "待验证");
                                        }
                                        ui.label(mono(format!("{}", p.fold_id), 12.0, MUTED));
                                        ui.label(
                                            RichText::new(p.params.label())
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                        );
                                        let names = p
                                            .picks
                                            .iter()
                                            .map(|k| format!("{}({:.2})", k.symbol, k.score))
                                            .collect::<Vec<_>>()
                                            .join(" ");
                                        ui.label(
                                            RichText::new(names).size(FS_SMALL).color(TEXT),
                                        );
                                        match &p.settlement {
                                            Some(st) => {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{} → {} ({}d)",
                                                        st.buy_date, st.sell_date, st.hold_days
                                                    ))
                                                    .size(FS_SMALL)
                                                    .color(MUTED),
                                                );
                                                ui.label(
                                                    mono(
                                                        fmt_pct(st.ret),
                                                        12.0,
                                                        sign_color(st.ret),
                                                    )
                                                    .strong(),
                                                );
                                                ui.label(
                                                    mono(
                                                        fmt_pct(st.excess),
                                                        12.0,
                                                        sign_color(st.excess),
                                                    )
                                                    .strong(),
                                                );
                                                ui.label(mono(
                                                    fmt_pct_plain(st.hit_rate),
                                                    12.0,
                                                    if st.hit_rate >= 0.5 { UP } else { MUTED },
                                                ));
                                                ui.label(mono(
                                                    opt(st.ic, 3),
                                                    12.0,
                                                    st.ic.map(sign_color).unwrap_or(MUTED),
                                                ));
                                            }
                                            None => {
                                                ui.label(
                                                    RichText::new("持有期未结束")
                                                        .size(FS_SMALL)
                                                        .color(FAINT),
                                                );
                                                for _ in 0..4 {
                                                    ui.label(mono("-", 12.0, FAINT));
                                                }
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("展示最近 16 条；完整历史见账本文件（每个版本一个 ledger_vNNNN.json，旧版本保留不覆盖）。")
                            .size(FS_MICRO)
                            .color(FAINT),
                    );
                }
            });
        }
        if want_refresh {
            self.start_wf();
        }
    }
}

// ==================== 报告页 / 实验笔记本组件 ====================

/// 颜色转 #RRGGBB（设置页色板展示用）。
fn hex(c: Color32) -> String {
    format!("#{:02X}{:02X}{:02X}", c.r(), c.g(), c.b())
}

/// 次级 KPI 小格：弱标签 + 等宽数值 + 弱说明（设置页交易成本卡使用）。
fn kpi_tile(ui: &mut egui::Ui, label: &str, value: &str, color: Color32, sub: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(RichText::new(label).size(FS_MICRO).color(MUTED));
        ui.label(mono(value, 18.0, color));
        if !sub.is_empty() {
            ui.label(RichText::new(sub).size(FS_MICRO).color(FAINT));
        }
    });
}

/// 实验卡指标格：弱标签 + 等宽数值（单行不换行）。
fn metric_cell(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.label(RichText::new(label).size(FS_MICRO).color(FAINT));
        ui.label(mono(value, 15.0, color).strong());
    });
}

/// 运行记录里的策略名（按参数快照的策略下标取展示名，缺失时回落 label）。
fn hist_strategy_name(h: &HistEntry) -> String {
    let idx = h
        .bt
        .as_ref()
        .map(|p| p.strategy)
        .or_else(|| h.sc.as_ref().map(|p| p.strategy));
    match idx.and_then(|i| STRATEGIES.get(i)) {
        Some((_, disp)) => disp.to_string(),
        None => h.label.clone(),
    }
}

/// 实验参数小字：回测「60日 · Top10 · 5日调仓」/ 选股「60日 · Top20 · 2026-12-25」。
fn hist_params(h: &HistEntry) -> String {
    if let Some(p) = &h.bt {
        format!("{}日 · Top{} · {}日调仓", p.lookback, p.top, p.rebalance)
    } else if let Some(p) = &h.sc {
        format!("{}日 · Top{} · {}", p.lookback, p.top, p.date)
    } else {
        String::new()
    }
}

/// 最近成交表：取末尾 `max_rows` 笔（日期 / 证券 / 方向 / 价格 / 金额）。
fn recent_trades_table(ui: &mut egui::Ui, id: &str, trades: &[TradeRow], max_rows: usize) {
    if trades.is_empty() {
        ui.label(RichText::new("本次回测没有成交记录").size(FS_SMALL).color(FAINT));
        return;
    }
    let start = trades.len().saturating_sub(max_rows);
    egui::Grid::new(id)
        .num_columns(5)
        .spacing([10.0, 6.0])
        .striped(true)
        .show(ui, |ui| {
            for h in ["日期", "证券", "方向", "价格", "金额"] {
                ui.label(RichText::new(h).size(FS_MICRO).color(FAINT));
            }
            ui.end_row();
            for t in &trades[start..] {
                ui.label(mono(format_date(t.date), FS_MICRO, MUTED));
                ui.label(mono(&t.symbol, FS_MICRO, TEXT));
                if t.buy {
                    ui.label(mono("买入", FS_MICRO, UP));
                } else {
                    ui.label(mono("卖出", FS_MICRO, DOWN));
                }
                ui.label(mono(fmt_num(t.price, 2), FS_MICRO, TEXT));
                ui.label(mono(fmt_money(t.amount), FS_MICRO, TEXT));
                ui.end_row();
            }
        });
}

/// 期末持仓表（工作台主图面板「持仓」子页签）：代码 / 股数 / 最新价 / 市值。
fn positions_view(ui: &mut egui::Ui, out: &BtOutcome) {
    let an = &out.analytics;
    if an.positions.is_empty() {
        ui.add_space(4.0);
        ui.label(
            RichText::new("期末为空仓（回测最后一日无持仓）")
                .size(FS_SMALL)
                .color(FAINT),
        );
        ui.add_space(4.0);
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("positions_scroll")
        .max_height(300.0)
        .show(ui, |ui| {
            egui::Grid::new("positions_grid")
                .num_columns(4)
                .spacing([18.0, 6.0])
                .striped(true)
                .show(ui, |ui| {
                    for h in ["证券代码", "持仓股数", "最新价", "市值"] {
                        ui.label(RichText::new(h).size(FS_MICRO).color(FAINT));
                    }
                    ui.end_row();
                    for (sym, qty, price, mv) in &an.positions {
                        ui.label(mono(sym, FS_SMALL, TEXT));
                        ui.label(mono(qty.to_string(), FS_SMALL, TEXT));
                        ui.label(mono(fmt_num(*price, 2), FS_SMALL, TEXT));
                        ui.label(mono(fmt_yuan(*mv), FS_SMALL, TEXT));
                        ui.end_row();
                    }
                });
        });
}

/// 虚线提示框：手绘虚线描边 + 自动换行的弱文字（实验详情栏底部提示）。
fn dashed_hint(ui: &mut egui::Ui, text: &str) {
    let w = ui.available_width().max(80.0);
    let galley = ui
        .painter()
        .layout(text.to_owned(), FontId::proportional(FS_SMALL), MUTED, w - 20.0);
    let h = galley.size().y + 18.0;
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let p = ui.painter();
    let stroke = Stroke::new(1.0, BORDER_HI);
    let dash = 4.0_f32;
    let gap = 3.0_f32;
    let mut x = rect.left();
    while x < rect.right() {
        let x2 = (x + dash).min(rect.right());
        p.line_segment([Pos2::new(x, rect.top()), Pos2::new(x2, rect.top())], stroke);
        p.line_segment([Pos2::new(x, rect.bottom()), Pos2::new(x2, rect.bottom())], stroke);
        x += dash + gap;
    }
    let mut y = rect.top();
    while y < rect.bottom() {
        let y2 = (y + dash).min(rect.bottom());
        p.line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.left(), y2)], stroke);
        p.line_segment([Pos2::new(rect.right(), y), Pos2::new(rect.right(), y2)], stroke);
        y += dash + gap;
    }
    p.galley(Pos2::new(rect.left() + 10.0, rect.top() + 9.0), galley, MUTED);
}

/// 统一风格的错误提示条（数据页与主界面共用）。
    pub(crate) fn error_banner(ui: &mut egui::Ui, err: &str) {
        egui::Frame::new()
            .fill(tint(UP, 18))
            .corner_radius(R_CARD)
            .stroke(Stroke::new(1.0, tint(UP, 110)))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
                ui.label(RichText::new(format!("⚠ {err}")).size(FS_BODY).color(UP));
            });
    }

    /// 非红色提示条（如数据库被其它任务占用、已回退 Parquet 并后台重试）。
    pub(crate) fn notice_banner(ui: &mut egui::Ui, text: &str) {
        egui::Frame::new()
            .fill(tint(MA20, 18))
            .corner_radius(R_CARD)
            .stroke(Stroke::new(1.0, tint(MA20, 110)))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(format!("提示：{text}"))
                        .size(FS_BODY)
                        .color(TEXT),
                );
            });
    }

// ==================== 表格与指标 ====================

/// 字节数转人类可读大小（数据库缓存卡片用）。
fn fmt_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let v = b as f64;
    if v >= GB {
        format!("{:.2} GB", v / GB)
    } else if v >= MB {
        format!("{:.1} MB", v / MB)
    } else if v >= KB {
        format!("{:.1} KB", v / KB)
    } else {
        format!("{b} B")
    }
}

fn kv(ui: &mut egui::Ui, k: &str, v: &str) {
    ui.label(RichText::new(k).size(FS_SMALL).color(MUTED));
    ui.label(RichText::new(v).size(FS_BODY).color(TEXT));
    ui.end_row();
}

fn trades_table(ui: &mut egui::Ui, out: &BtOutcome) {
    if out.trades.is_empty() {
        ui.label(RichText::new("本次回测没有成交记录").size(12.5).color(MUTED));
        return;
    }
    let limit = 300usize.min(out.trades.len());
    egui::ScrollArea::vertical()
        .id_salt("trades_scroll")
        .max_height(400.0)
        .show(ui, |ui| {
            egui::Grid::new("trades_grid")
                .num_columns(7)
                .striped(true)
                .spacing([22.0, 5.0])
                .show(ui, |ui| {
                    for h in ["交易日期", "证券代码", "方向", "成交价格", "成交数量", "成交金额", "手续费"] {
                        ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                    }
                    ui.end_row();
                    for t in out.trades.iter().take(limit) {
                        ui.label(mono(date_full(t.date), 12.0, MUTED));
                        ui.label(RichText::new(&t.symbol).size(12.0).color(TEXT).strong());
                        let (dir, color) = if t.buy { ("买入", UP) } else { ("卖出", DOWN) };
                        ui.label(RichText::new(dir).size(12.0).color(color).strong());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(format!("{:.2}", t.price), 12.0, TEXT));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(format!("{}", t.qty), 12.0, TEXT));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(fmt_yuan(t.amount), 12.0, TEXT));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(format!("{:.2}", t.fee), 12.0, MUTED));
                        });
                        ui.end_row();
                    }
                });
            if out.trades.len() > limit {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "仅显示前 {} 笔，共 {} 笔（完整记录请点击右上角「导出回测结果」）",
                        limit,
                        out.trades.len()
                    ))
                    .size(11.5)
                    .color(FAINT),
                );
            }
        });
}

fn daily_table(ui: &mut egui::Ui, out: &BtOutcome) {
    let an = &out.analytics;
    let n = out.dates.len();
    let limit = 400usize.min(n);
    egui::ScrollArea::vertical()
        .id_salt("daily_scroll")
        .max_height(400.0)
        .show(ui, |ui| {
            egui::Grid::new("daily_grid")
                .num_columns(6)
                .striped(true)
                .spacing([24.0, 5.0])
                .show(ui, |ui| {
                    for h in ["日期", "总资产", "当日盈亏", "日收益率", "回撤", "沪深300净值"] {
                        ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
                    }
                    ui.end_row();
                    for i in 0..limit {
                        ui.label(mono(date_full(out.dates[i]), 12.0, MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(fmt_yuan(out.equity[i]), 12.0, TEXT));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(fmt_money(an.daily_pnl[i]), 12.0, sign_color(an.daily_pnl[i])));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(fmt_pct(an.daily_ret[i]), 12.0, sign_color(an.daily_ret[i])));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(format!("{:.2}%", an.drawdown[i] * 100.0), 12.0, UP));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(mono(
                                if an.bench_nav[i].is_finite() {
                                    format!("{:.4}", an.bench_nav[i])
                                } else {
                                    "-".into()
                                },
                                12.0,
                                BENCH,
                            ));
                        });
                        ui.end_row();
                    }
                });
            if n > limit {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("仅显示前 {} 个交易日，共 {} 个", limit, n))
                        .size(11.5)
                        .color(FAINT),
                );
            }
        });
}

fn symbol_chart_view(ui: &mut egui::Ui, out: &BtOutcome, sel: &mut usize) {
    let list = &out.analytics.charts;
    if list.is_empty() {
        ui.label(RichText::new("本次回测没有个股成交记录").size(12.5).color(MUTED));
        return;
    }
    if *sel >= list.len() {
        *sel = 0;
    }
    ui.horizontal(|ui| {
        field_label(ui, "选择标的");
        egui::ComboBox::from_id_salt("sym_sel")
            .width(260.0)
            .selected_text(format!(
                "{}  ·  {} 笔成交  ·  已实现 {}",
                list[*sel].symbol,
                list[*sel].trades.len(),
                fmt_money(list[*sel].realized_pnl)
            ))
            .show_ui(ui, |ui| {
                for (i, c) in list.iter().enumerate() {
                    ui.selectable_value(
                        sel,
                        i,
                        format!(
                            "{}  ·  {} 笔成交  ·  已实现 {}",
                            c.symbol,
                            c.trades.len(),
                            fmt_money(c.realized_pnl)
                        ),
                    );
                }
            });
        ui.add_space(8.0);
        let c = &list[*sel];
        pill(ui, &format!("已实现盈亏 {}", fmt_money(c.realized_pnl)), sign_color(c.realized_pnl));
        pill(
            ui,
            &format!("胜率 {}", fmt_pct_plain(c.win_rate)),
            if c.win_rate >= 0.5 { UP } else { MUTED },
        );
    });
    ui.add_space(6.0);
    let c: &SymbolChart = &list[*sel];
    charts::draw_candles(ui, c, 400.0);
    ui.add_space(6.0);
    ui.label(RichText::new("该股成交明细").size(FS_SMALL).color(MUTED));
    ui.add_space(2.0);
    egui::Grid::new("sym_trades_grid")
        .num_columns(4)
        .striped(true)
        .spacing([26.0, 5.0])
        .show(ui, |ui| {
            for h in ["日期", "方向", "成交价格", "成交数量"] {
                ui.label(RichText::new(h).size(FS_MICRO).color(MUTED));
            }
            ui.end_row();
            for t in c.trades.iter().take(60) {
                ui.label(mono(date_full(t.date), 12.0, MUTED));
                let (dir, color) = if t.buy { ("买入", UP) } else { ("卖出", DOWN) };
                ui.label(RichText::new(dir).size(12.0).color(color).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(mono(format!("{:.2}", t.price), 12.0, TEXT));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(mono(format!("{}", t.qty), 12.0, TEXT));
                });
                ui.end_row();
            }
        });
}

fn metrics_grid(ui: &mut egui::Ui, out: &BtOutcome) {
    let m = &out.metrics;
    let an = &out.analytics;
    let dd_date = out
        .dates
        .get(an.max_dd_idx)
        .map(|d| date_full(*d))
        .unwrap_or_else(|| "-".into());
    let pf_txt = if an.profit_factor.is_infinite() {
        "∞".to_string()
    } else {
        fmt_num(an.profit_factor, 2)
    };
    let left: Vec<(&str, String, Color32)> = vec![
        ("策略名称", out.label.clone(), TEXT),
        (
            "回测区间",
            format!("{} ~ {}", date_full(out.start), date_full(out.end)),
            TEXT,
        ),
        ("交易日数", format!("{}", out.n_days), TEXT),
        ("初始资金", fmt_yuan(out.initial_cash), TEXT),
        ("最终资金", fmt_yuan(m.final_equity), TEXT),
        ("总收益率", fmt_pct(m.total_return), sign_color(m.total_return)),
        ("年化收益率", fmt_pct(m.cagr), sign_color(m.cagr)),
        ("基准收益率", fmt_pct(an.bench_total), sign_color(an.bench_total)),
        ("基准年化收益率", fmt_pct(an.bench_cagr), sign_color(an.bench_cagr)),
        ("超额收益", fmt_pct(an.excess), sign_color(an.excess)),
        ("最大回撤", fmt_pct_plain(m.max_drawdown), UP),
        ("最大回撤日", dd_date, TEXT),
        ("夏普比率", fmt_num(m.sharpe, 2), sign_color(m.sharpe)),
        ("索提诺比率", fmt_num(an.sortino, 2), sign_color(an.sortino)),
        ("卡玛比率", fmt_num(m.calmar, 2), sign_color(m.calmar)),
    ];
    let right: Vec<(&str, String, Color32)> = vec![
        ("阿尔法", fmt_pct(an.alpha), sign_color(an.alpha)),
        ("贝塔", fmt_num(an.beta, 3), TEXT),
        ("信息比率(IR)", fmt_num(an.information_ratio, 2), sign_color(an.information_ratio)),
        ("跟踪误差", fmt_pct_plain(an.tracking_error), TEXT),
        ("月度胜率", fmt_pct_plain(an.monthly_win_rate), TEXT),
        ("胜率", fmt_pct_plain(an.win_rate), TEXT),
        ("盈亏比", pf_txt, TEXT),
        ("往返交易笔数", format!("{}", an.n_round_trips), TEXT),
        ("最大连续盈利(天)", format!("{}", an.max_win_streak), UP),
        ("最大连续亏损(天)", format!("{}", an.max_loss_streak), DOWN),
        ("最大单笔盈利", fmt_money(an.best_trade), UP),
        ("最大单笔亏损", fmt_money(an.worst_trade), DOWN),
        ("年化波动率", fmt_pct_plain(m.ann_vol), TEXT),
        ("总手续费", fmt_money(m.total_fees), TEXT),
        ("换手率", format!("{:.2} 倍", m.turnover), TEXT),
        ("成交笔数", format!("{}", m.n_trades), TEXT),
        ("期末持仓", format!("{} 只", an.positions.len()), TEXT),
        (
            "交易成本",
            format!(
                "佣金 {:.1}‱ 起 {} 元 · 印花税 {:.2}‰ · 滑点 {}bp",
                out.commission_rate * 10_000.0,
                "5",
                out.stamp_duty_rate * 1_000.0,
                out.slippage_bps
            ),
            MUTED,
        ),
    ];
    ui.columns(2, |c| {
        for (ci, items) in [&left, &right].iter().enumerate() {
            egui::Grid::new(if ci == 0 { "perf_left" } else { "perf_right" })
                .num_columns(2)
                .spacing([26.0, 6.0])
                .show(&mut c[ci], |ui| {
                    for (k, v, color) in items.iter() {
                        ui.label(RichText::new(*k).size(FS_SMALL).color(MUTED));
                        ui.label(RichText::new(v).size(FS_BODY).color(*color).strong());
                        ui.end_row();
                    }
                });
        }
    });
}

// ==================== 空状态与加载态 ====================

pub(crate) fn busy_view(ui: &mut egui::Ui, title: &str, hint: &str) {
    ui.add_space(120.0);
    ui.vertical_centered(|ui| {
        let (r, p) = ui.allocate_painter(Vec2::new(46.0, 46.0), Sense::hover());
        let c = r.rect.center();
        p.circle_stroke(c, 18.0, Stroke::new(3.0, BORDER));
        let pts: Vec<Pos2> = (0..=48)
            .map(|k| {
                let a = (k as f32 / 48.0) * std::f32::consts::PI * 1.2 - std::f32::consts::FRAC_PI_2;
                Pos2::new(c.x + 18.0 * a.cos(), c.y + 18.0 * a.sin())
            })
            .collect();
        p.add(egui::Shape::line(pts, Stroke::new(3.0, ACCENT)));
        ui.add_space(10.0);
        ui.label(RichText::new(title).size(FS_H1).strong().color(TEXT));
        ui.add_space(4.0);
        ui.label(RichText::new(hint).size(FS_BODY).color(MUTED));
    });
}

fn hero_view(ui: &mut egui::Ui) {
    ui.add_space(34.0);
    ui.vertical_centered(|ui| {
        ui.label(serif("A 股量化研究台", FS_DISPLAY, TEXT).strong());
        ui.add_space(4.0);
        ui.label(
            RichText::new("配置策略 → 回测撮合 → 收益归因与个股 K 线买卖点")
                .size(FS_H2)
                .color(MUTED),
        );
    });
    ui.add_space(26.0);
    ui.columns(3, |c| {
        step_card(
            &mut c[0],
            "01",
            "配置策略与股票池",
            "左侧选择动量 / 反转 / 低波动 / 微盘四类选股策略，设置回看窗口、持仓数与调仓间隔，并按板块、成交额、指数择时过滤股票池。",
        );
        step_card(
            &mut c[1],
            "02",
            "设定区间与交易成本",
            "默认 2021 年以来全历史。佣金、最低佣金、卖出印花税、滑点均可调；撮合按前复权价，T+1、涨跌停与停牌约束生效。",
        );
        step_card(
            &mut c[2],
            "03",
            "运行并查看报告",
            "点「开始回测」后，这里会给出收益与基准对比、回撤、每日盈亏、买卖金额、交易记录、每日收益、个股 K 线买卖点与完整绩效指标。",
        );
    });
    ui.add_space(18.0);
    card().show(ui, |ui| {
        section_title(ui, "内置策略模型");
        ui.add_space(6.0);
        egui::Grid::new("hero_strats")
            .num_columns(2)
            .spacing([24.0, 6.0])
            .show(ui, |ui| {
                for (name, desc) in [
                    ("动量 Momentum", "过去 N 日涨幅最大 —— 趋势跟随"),
                    ("反转 Reversal", "过去 N 日跌幅最大 —— 短期反转"),
                    ("低波动 LowVol", "过去 N 日波动率最低 —— 低风险溢价"),
                    ("微盘 Microcap", "总市值最小 —— 小市值因子"),
                ] {
                    ui.label(RichText::new(name).size(12.5).color(ACCENT).strong());
                    ui.label(RichText::new(desc).size(12.0).color(MUTED));
                    ui.end_row();
                }
            });
    });
}

fn hero_screen(ui: &mut egui::Ui) {
    ui.add_space(110.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new("选股扫描").size(FS_KPI).strong().color(TEXT));
        ui.add_space(6.0);
        ui.label(
            RichText::new("在左侧选择策略与选股日，点击「开始扫描」输出等权目标组合")
                .size(FS_H2)
                .color(MUTED),
        );
    });
}

fn step_card(ui: &mut egui::Ui, num: &str, title: &str, body: &str) {
    card().show(ui, |ui| {
        ui.set_min_height(150.0);
        ui.vertical(|ui| {
            ui.label(mono(num, FS_KPI, ACCENT).strong());
            ui.add_space(2.0);
            ui.label(RichText::new(title).size(FS_H2).strong().color(TEXT));
            ui.add_space(4.0);
            ui.label(RichText::new(body).size(FS_BODY).color(MUTED));
        });
    });
}

fn date_full(d: i32) -> String {
    format_date(d)
}
