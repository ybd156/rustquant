//! 每日总结页（tab = 13）：只读查看 `docs/daily/index.json` 指向的每日总结 / 每周复盘 / 自我迭代报告。
//!
//! - 入口：`<项目根>/docs/daily/index.json`（项目根 = `qcore::workspace_root()` 的父目录，可用环境变量
//!   `RUSTQUANT_DOCS_DAILY` 覆盖目录）。
//! - 只读：不写 `docs/daily/`、不修改 `index.json`；全部由 Python 脚本生成。
//! - 刷新：监听 `index.json` 的 mtime（约每 2 秒检查一次），变化时重新载入索引与当前正文。
//! - 空态：文件缺失时显示「尚无每日总结，运行 t28_daily_summary.py 生成」，不报错。
//! - 口径：显示报告日期、生成时间与 `data_asof`（行情 / 净值结算 / 新闻截止日）。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use egui::{CornerRadius, Margin, RichText, Stroke};

use crate::theme::*;

#[derive(Clone, Default)]
struct Report {
    kind: String,
    key: String,
    date: String,
    title: String,
    headline: String,
    path: String,
    json: String,
    generated_at: String,
}

#[derive(Clone, Default)]
struct IndexData {
    generated_at: String,
    latest: String,
    latest_weekly: String,
    reports: Vec<Report>,
    searched: Vec<String>,
}

#[derive(Clone, Default)]
struct Asof {
    market: String,
    nav: String,
    settlement: String,
    news: String,
}

impl Asof {
    fn is_empty(&self) -> bool {
        self.market.is_empty()
            && self.nav.is_empty()
            && self.settlement.is_empty()
            && self.news.is_empty()
    }
}

struct Content {
    idx: usize,
    markdown: String,
    asof: Asof,
    virtual_available: Option<bool>,
    error: Option<String>,
}

enum Msg {
    Index(Result<(IndexData, PathBuf), String>),
    Content(Content),
}

pub struct DailyState {
    ctx: egui::Context,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    docs_dir: PathBuf,
    searched: Vec<String>,
    index: Option<IndexData>,
    selected: usize,
    content: Option<Content>,
    loading_index: bool,
    loading_content: bool,
    loaded: bool,
    error: Option<String>,
    last_mtime: Option<SystemTime>,
    last_check: Instant,
    /// 本次进入页面后是否已检查过刷新（防止未初始化时立刻重复加载）。
    checked_once: bool,
    /// 上次自动检测到 index.json 变化并重载索引的时间（展示用）。
    last_auto_reload: Option<SystemTime>,
    /// 自动重载次数。
    auto_reloads: u32,
}

impl DailyState {
    pub fn new(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel::<Msg>();
        Self {
            ctx,
            tx,
            rx,
            docs_dir: PathBuf::new(),
            searched: Vec::new(),
            index: None,
            selected: 0,
            content: None,
            loading_index: false,
            loading_content: false,
            loaded: false,
            error: None,
            last_mtime: None,
            last_check: Instant::now(),
            checked_once: false,
            last_auto_reload: None,
            auto_reloads: 0,
        }
    }

    pub fn ready_for_shot(&self) -> bool {
        (self.loaded && !self.loading_content) || self.error.is_some()
    }

    pub fn nav_badge(&self) -> Option<String> {
        if self.loading_index || self.loading_content {
            Some("载入".to_string())
        } else {
            // 侧栏直接标出最新日报日期，和顶栏「A股行情截至」区分开。
            self.index
                .as_ref()
                .map(|i| i.latest.as_str())
                .filter(|d| d.len() >= 10)
                .map(|d| d[5..10].to_string())
        }
    }

    pub fn topbar_summary(&self) -> String {
        if let Some(e) = &self.error {
            return format!("每日总结加载失败：{e}");
        }
        let Some(idx) = &self.index else {
            return "正在读取 docs/daily/index.json…".to_string();
        };
        if idx.reports.is_empty() {
            return "尚无每日总结".to_string();
        }
        format!(
            "共 {} 份报告 · 最新 {} · 生成于 {}",
            idx.reports.len(),
            idx.latest,
            idx.generated_at
        )
    }

    fn ensure_loaded(&mut self) {
        if self.loaded || self.loading_index {
            return;
        }
        self.start_load_index();
    }

    fn start_load_index(&mut self) {
        self.loading_index = true;
        self.error = None;
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = load_index();
            let _ = tx.send(Msg::Index(res));
            ctx.request_repaint();
        });
    }

    fn start_load_content(&mut self, idx: usize) {
        let Some(index) = &self.index else {
            return;
        };
        let Some(report) = index.reports.get(idx).cloned() else {
            return;
        };
        let docs_dir = self.docs_dir.clone();
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.loading_content = true;
        std::thread::spawn(move || {
            let c = load_content(&docs_dir, idx, &report);
            let _ = tx.send(Msg::Content(c));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Index(Ok((index, docs_dir))) => {
                    self.loading_index = false;
                    self.loaded = true;
                    self.error = None;
                    self.docs_dir = docs_dir;
                    self.searched = index.searched.clone();
                    self.last_mtime = index_mtime(&self.docs_dir);
                    let prev_selected = self.selected;
                    let prev_key = self
                        .index
                        .as_ref()
                        .and_then(|i| i.reports.get(prev_selected))
                        .map(|r| r.key.clone());
                    // 若之前选中的是「旧的最新日报」，新索引到来后跟随新最新（index 0）。
                    let prev_on_latest = match (&prev_key, self.index.as_ref()) {
                        (Some(k), Some(old)) => !old.latest.is_empty() && *k == old.latest,
                        _ => true,
                    };
                    self.index = Some(index);
                    let n = self.index.as_ref().map(|i| i.reports.len()).unwrap_or(0);
                    if n == 0 {
                        self.selected = 0;
                        self.content = None;
                        self.loading_content = false;
                    } else {
                        let keys: Vec<String> = self
                            .index
                            .as_ref()
                            .map(|i| i.reports.iter().map(|r| r.key.clone()).collect())
                            .unwrap_or_default();
                        let new_sel =
                            pick_selection(prev_key.as_deref(), prev_on_latest, &keys);
                        self.selected = new_sel.min(n - 1);
                        self.content = None;
                        self.start_load_content(self.selected);
                    }
                }
                Msg::Index(Err(e)) => {
                    self.loading_index = false;
                    self.loaded = true;
                    self.error = Some(e);
                }
                Msg::Content(c) => {
                    self.loading_content = false;
                    if c.idx == self.selected {
                        self.content = Some(c);
                    }
                }
            }
        }
    }

    fn select(&mut self, idx: usize) {
        if idx == self.selected && self.content.as_ref().map(|c| c.idx) == Some(idx) {
            return;
        }
        self.selected = idx;
        self.content = None;
        self.start_load_content(idx);
    }

    fn refresh(&mut self) {
        self.loaded = false;
        self.loading_index = false;
        self.loading_content = false;
        self.content = None;
        self.start_load_index();
    }

    fn check_auto_refresh(&mut self) {
        if self.loading_index || !self.loaded || self.error.is_some() {
            return;
        }
        if self.last_check.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_check = Instant::now();
        if !self.checked_once {
            self.checked_once = true;
        }
        let m = index_mtime(&self.docs_dir);
        if m != self.last_mtime {
            self.last_mtime = m;
            self.last_auto_reload = Some(SystemTime::now());
            self.auto_reloads = self.auto_reloads.saturating_add(1);
            // 索引变化：后台重载索引；若原本停在最新日报，会自动跟随新最新（见 poll）。
            self.start_load_index();
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, market_latest: &str) {
        self.ensure_loaded();
        self.poll();
        self.check_auto_refresh();

        let mut refresh = false;
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "每日总结");
                ui.label(
                    RichText::new("每日总结 · 每周复盘 · 自我迭代（只读，数据来自 docs/daily/）")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if primary_button_sized(
                        ui,
                        "刷新",
                        !self.loading_index && !self.loading_content,
                        62.0,
                        28.0,
                    ) {
                        refresh = true;
                    }
                });
            });
            if let Some(e) = &self.error {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("加载失败：{e}")).size(FS_SMALL).color(UP),
                );
            } else if self.loading_index && !self.loaded {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("正在读取 docs/daily/index.json…")
                            .size(FS_SMALL)
                            .color(MUTED),
                    );
                });
            } else if let Some(idx) = &self.index {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new(format!("目录 {}", self.docs_dir.display()))
                            .size(FS_MICRO)
                            .color(FAINT),
                    );
                    if !idx.generated_at.is_empty() {
                        ui.label(
                            RichText::new(format!("索引生成于 {}", idx.generated_at))
                                .size(FS_MICRO)
                                .color(FAINT),
                        );
                    }
                    if !idx.latest.is_empty() {
                        ui.label(
                            RichText::new(format!("最新日报 {}", idx.latest))
                                .size(FS_MICRO)
                            .color(FAINT),
                        );
                    }
                    if !idx.latest_weekly.is_empty() {
                        ui.label(
                            RichText::new(format!("最新周报 {}", idx.latest_weekly))
                                .size(FS_MICRO)
                                .color(FAINT),
                        );
                    }
                    let auto = if self.auto_reloads > 0 {
                        format!("自动刷新 · 已检测到更新 ×{}（每 2 秒检查 index.json）", self.auto_reloads)
                    } else {
                        "自动刷新 · 每 2 秒检查 index.json".to_string()
                    };
                    ui.label(RichText::new(auto).size(FS_MICRO).color(FAINT));
                    if self.auto_reloads > 0 {
                        let on_latest = self
                            .index
                            .as_ref()
                            .and_then(|i| i.reports.get(self.selected))
                            .map(|r| r.key == idx.latest)
                            .unwrap_or(false);
                        if on_latest {
                            ui.label(RichText::new("已跟随最新").size(FS_MICRO).color(ACCENT));
                        }
                    }
                });
                // 报告是盘后生成的静态文档：明确区分「报告日」与「本地行情库最新日」，避免以为数据出错。
                if !market_latest.is_empty() && !idx.latest.is_empty() && idx.latest.as_str() < market_latest {
                    ui.add_space(6.0);
                    egui::Frame::new()
                        .fill(tint(MA20, 14))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "日期说明：最新日报内容截至 {}；本地 A 股行情库已更新到 {}。日报尚未覆盖最新一个交易日，属于正常时差，不是数据错误。",
                                    idx.latest, market_latest
                                ))
                                .size(FS_SMALL)
                                .color(MA20),
                            );
                        });
                }
            }
        });
        if refresh {
            self.refresh();
        }

        let Some(index) = self.index.clone() else {
            return;
        };

        if index.reports.is_empty() && self.error.is_none() && self.loaded {
            ui.add_space(10.0);
            card().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.add_space(18.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("尚无每日总结，运行 t28_daily_summary.py 生成")
                            .size(FS_H2)
                            .color(TEXT),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "期望入口：{}（文件不存在或 reports 为空）",
                            self.docs_dir.join("index.json").display()
                        ))
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                    if !self.searched.is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("已查找：{}", self.searched.join("；")))
                                .size(FS_MICRO)
                                .color(FAINT),
                        );
                    }
                });
                ui.add_space(18.0);
            });
            return;
        }

        ui.add_space(10.0);
        let full_h = ui.available_height().max(420.0);
        ui.horizontal(|ui| {
            // 左侧报告列表
            ui.allocate_ui_with_layout(
                egui::Vec2::new(330.0, full_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    card().show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height(full_h - 36.0);
                        ui.horizontal(|ui| {
                            section_title(ui, "报告列表");
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!("{} 份", index.reports.len()))
                                            .size(FS_MICRO)
                                            .color(FAINT),
                                    );
                                },
                            );
                        });
                        ui.add_space(6.0);
                        hairline_soft(ui);
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical()
                            .id_salt("daily_report_list")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let mut pick: Option<usize> = None;
                                for (i, r) in index.reports.iter().enumerate() {
                                    if report_row(ui, r, i == self.selected) {
                                        pick = Some(i);
                                    }
                                    ui.add_space(6.0);
                                }
                                if let Some(i) = pick {
                                    self.select(i);
                                }
                            });
                    });
                },
            );
            ui.add_space(8.0);
            // 右侧正文
            let avail_w = ui.available_width();
            ui.allocate_ui_with_layout(
                egui::Vec2::new(avail_w, full_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    card().show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height(full_h - 36.0);
                        self.content_view(ui);
                    });
                },
            );
        });
    }

    fn content_view(&mut self, ui: &mut egui::Ui) {
        let Some(index) = &self.index else {
            return;
        };
        let Some(report) = index.reports.get(self.selected).cloned() else {
            return;
        };
        ui.horizontal(|ui| {
            section_title(ui, &report.title);
            if report.kind == "weekly" {
                pill(ui, "周报", ACCENT);
            } else {
                pill(ui, "日报", ACCENT_HI);
            }
        });
        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new(format!("报告日期 {}", report.date))
                    .size(FS_SMALL)
                    .color(MUTED),
            );
            if !report.generated_at.is_empty() {
                ui.label(
                    RichText::new(format!("生成于 {}", report.generated_at))
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            }
            ui.label(
                RichText::new(format!("文件 docs/{}", report.path))
                    .size(FS_MICRO)
                    .color(FAINT),
            );
        });
        if !report.headline.is_empty() {
            ui.add_space(4.0);
            ui.label(
                RichText::new(&report.headline)
                    .size(FS_SMALL)
                    .color(TEXT)
                    .italics(),
            );
        }

        // 口径提示：数据截至（来自 JSON data_asof，缺省时从 Markdown 的「数据截至」行提取）
        let content = self.content.as_ref();
        let mut asof = content.map(|c| c.asof.clone()).unwrap_or_default();
        if asof.is_empty() {
            if let Some(c) = content {
                if let Some(a) = parse_asof_from_md(&c.markdown) {
                    asof = a;
                }
            }
        }
        if !asof.is_empty() {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("数据截至").size(FS_MICRO).color(MUTED));
                if !asof.market.is_empty() {
                    pill_info(ui, "行情", &asof.market);
                }
                let nav = if !asof.settlement.is_empty() {
                    &asof.settlement
                } else {
                    &asof.nav
                };
                if !nav.is_empty() {
                    pill_info(ui, "净值/结算", nav);
                }
                if !asof.news.is_empty() {
                    pill_info(ui, "新闻", &asof.news);
                }
            });
        }
        if let Some(c) = content {
            if c.virtual_available == Some(false) {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("虚拟盘未启动")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            }
        }

        ui.add_space(6.0);
        hairline(ui);
        ui.add_space(6.0);

        if self.loading_content && content.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("正在读取报告正文…").size(FS_SMALL).color(MUTED));
            });
            return;
        }
        match content {
            Some(c) => {
                if let Some(e) = &c.error {
                    ui.label(
                        RichText::new(format!("报告正文读取失败：{e}"))
                            .size(FS_SMALL)
                            .color(UP),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("daily_report_body")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            render_markdown(ui, &c.markdown);
                        });
                }
            }
            None => {
                ui.label(
                    RichText::new("选择左侧报告查看正文")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            }
        }
    }
}

fn report_row(ui: &mut egui::Ui, r: &Report, selected: bool) -> bool {
    let mut clicked = false;
    let bg = if selected { ACCENT_DIM } else { CARD_HI };
    let stroke = if selected {
        Stroke::new(1.2, ACCENT)
    } else {
        Stroke::new(1.0, BORDER)
    };
    let frame = egui::Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10))
        .stroke(stroke);
    let inner = frame
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&r.title)
                        .size(FS_BODY)
                        .strong()
                        .color(if selected { ACCENT } else { TEXT }),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if r.kind == "weekly" {
                        pill(ui, "周报", ACCENT);
                    } else {
                        pill(ui, "日报", ACCENT_HI);
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&r.date)
                        .size(FS_MICRO)
                        .color(MUTED)
                        .monospace(),
                );
                if !r.generated_at.is_empty() {
                    ui.label(
                        RichText::new(format!("生成 {}", r.generated_at))
                            .size(FS_MICRO)
                            .color(FAINT),
                    );
                }
            });
            if !r.headline.is_empty() {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(&r.headline)
                        .size(FS_MICRO)
                        .color(MUTED),
                );
            }
        });
    let resp = ui
        .interact(
            inner.response.rect,
            ui.scope_id().with(("daily_row", r.key.as_str())),
            egui::Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        clicked = true;
    }
    clicked
}

// ---------- 数据加载 ----------

pub(crate) fn resolve_docs_dir() -> (PathBuf, Vec<String>) {
    let mut searched = Vec::new();
    if let Ok(v) = std::env::var("RUSTQUANT_DOCS_DAILY") {
        if !v.trim().is_empty() {
            let p = PathBuf::from(v);
            searched.push(format!("环境变量 RUSTQUANT_DOCS_DAILY={}", p.display()));
            return (p, searched);
        }
    }
    if let Some(ws) = qcore::workspace_root() {
        if let Some(parent) = ws.parent() {
            let cand = parent.join("docs").join("daily");
            searched.push(cand.display().to_string());
            if cand.join("index.json").is_file() {
                return (cand, searched);
            }
        }
        let cand = ws.join("docs").join("daily");
        searched.push(cand.display().to_string());
        if cand.join("index.json").is_file() {
            return (cand, searched);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur = Some(cwd.clone());
        for _ in 0..6 {
            let Some(dir) = cur else {
                break;
            };
            let cand = dir.join("docs").join("daily");
            if cand.join("index.json").is_file() {
                searched.push(cand.display().to_string());
                return (cand, searched);
            }
            cur = dir.parent().map(|p| p.to_path_buf());
        }
        searched.push(cwd.join("docs").join("daily").display().to_string());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let mut cur = Some(dir.to_path_buf());
            for _ in 0..6 {
                let Some(d) = cur else {
                    break;
                };
                let cand = d.join("docs").join("daily");
                if cand.join("index.json").is_file() {
                    searched.push(cand.display().to_string());
                    return (cand, searched);
                }
                cur = d.parent().map(|p| p.to_path_buf());
            }
        }
    }
    // 未找到：给出最可能的候选路径，用于空态说明
    if let Some(ws) = qcore::workspace_root() {
        if let Some(parent) = ws.parent() {
            let cand = parent.join("docs").join("daily");
            if !searched.contains(&cand.display().to_string()) {
                searched.push(cand.display().to_string());
            }
            return (cand, searched);
        }
    }
    (PathBuf::from("docs").join("daily"), searched)
}

/// 新索引到来后决定选中项：若旧选中是「旧的最新日报」（或此前无选中）→ 跟随新最新（0）；
/// 否则按 key 在新列表中找回原报告，找不到回退 0。
pub(crate) fn pick_selection(
    prev_key: Option<&str>,
    prev_on_latest: bool,
    new_keys: &[String],
) -> usize {
    if new_keys.is_empty() {
        return 0;
    }
    if prev_on_latest {
        return 0;
    }
    prev_key
        .and_then(|k| new_keys.iter().position(|x| x == k))
        .unwrap_or(0)
}

fn index_mtime(docs_dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(docs_dir.join("index.json"))
        .ok()
        .and_then(|m| m.modified().ok())
}

fn load_index() -> Result<(IndexData, PathBuf), String> {
    let (docs_dir, searched) = resolve_docs_dir();
    let p = docs_dir.join("index.json");
    if !p.is_file() {
        let mut idx = IndexData::default();
        idx.searched = searched;
        return Ok((idx, docs_dir));
    }
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("读取 {} 失败：{e}（已查找：{}）", p.display(), searched.join("；")))?;
    let v: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("解析 {} 失败：{e}", p.display()))?;
    let mut idx = IndexData::default();
    idx.searched = searched;
    idx.generated_at = str_of(&v, "generated_at");
    idx.latest = str_of(&v, "latest");
    idx.latest_weekly = str_of(&v, "latest_weekly");
    if let Some(arr) = v.get("reports").and_then(|r| r.as_array()) {
        for it in arr {
            idx.reports.push(Report {
                kind: str_of(it, "kind"),
                key: str_of(it, "key"),
                date: str_of(it, "date"),
                title: str_of(it, "title"),
                headline: str_of(it, "headline"),
                path: str_of(it, "path"),
                json: str_of(it, "json"),
                generated_at: str_of(it, "generated_at"),
            });
        }
    }
    Ok((idx, docs_dir))
}

fn str_of(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn load_content(docs_dir: &Path, idx: usize, report: &Report) -> Content {
    let docs_root = docs_dir.parent().unwrap_or(docs_dir);
    let md_path = docs_root.join(&report.path);
    let markdown = match std::fs::read_to_string(&md_path) {
        Ok(s) => s,
        Err(e) => {
            return Content {
                idx,
                markdown: String::new(),
                asof: Asof::default(),
                virtual_available: None,
                error: Some(format!("读取 {} 失败：{e}", md_path.display())),
            };
        }
    };
    let mut asof = Asof::default();
    let mut virtual_available = None;
    if !report.json.is_empty() {
        let jp = docs_root.join(&report.json);
        if let Ok(t) = std::fs::read_to_string(&jp) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                if let Some(a) = v.get("data_asof") {
                    asof = Asof {
                        market: str_of(a, "market"),
                        nav: str_of(a, "nav"),
                        settlement: str_of(a, "settlement"),
                        news: str_of(a, "news"),
                    };
                }
                virtual_available = v
                    .get("virtual")
                    .and_then(|x| x.get("available"))
                    .and_then(|x| x.as_bool());
            }
        }
    }
    Content {
        idx,
        markdown,
        asof,
        virtual_available,
        error: None,
    }
}

fn parse_asof_from_md(md: &str) -> Option<Asof> {
    for line in md.lines() {
        let t = line.trim();
        let t = t.strip_prefix('>').unwrap_or(t).trim();
        if let Some(rest) = t.strip_prefix("数据截至：").or_else(|| t.strip_prefix("数据截至:")) {
            let mut a = Asof::default();
            for part in rest.split('·') {
                let part = part.trim();
                if let Some(v) = part.strip_prefix("行情") {
                    a.market = v.trim().to_string();
                } else if let Some(v) = part.strip_prefix("净值/结算") {
                    a.settlement = v.trim().to_string();
                } else if let Some(v) = part.strip_prefix("净值") {
                    a.nav = v.trim().to_string();
                } else if let Some(v) = part.strip_prefix("新闻") {
                    a.news = v.trim().to_string();
                }
            }
            if !a.is_empty() {
                return Some(a);
            }
        }
    }
    None
}

// ---------- 轻量 Markdown 渲染 ----------

fn strip_inline(s: &str) -> String {
    s.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .replace("&nbsp;", " ")
}

fn inline_rich(ui: &mut egui::Ui, text: &str, size: f32, color: egui::Color32) {
    // 支持 **加粗** 与 `代码` 的极简行内渲染；未闭合的标记按普通文本处理。
    let cleaned = text.replace('`', "");
    let mut bold = false;
    let mut buf = String::new();
    let mut parts: Vec<(String, bool)> = Vec::new();
    let chars: Vec<char> = cleaned.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            if !buf.is_empty() {
                parts.push((std::mem::take(&mut buf), bold));
            }
            bold = !bold;
            i += 2;
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    if !buf.is_empty() {
        parts.push((buf, bold));
    }
    if parts.is_empty() {
        parts.push((String::new(), false));
    }
    for (t, b) in parts {
        let mut r = RichText::new(t).size(size).color(color);
        if b {
            r = r.strong();
        }
        ui.label(r);
    }
}

fn split_table_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| strip_inline(c.trim())).collect()
}

fn is_table_sep(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch == ' '))
}

fn render_table(ui: &mut egui::Ui, rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }
    let ncols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if ncols == 0 {
        return;
    }
    egui::ScrollArea::horizontal()
        .id_salt("daily_md_table")
        .show(ui, |ui| {
            egui::Grid::new(format!("daily_md_grid_{:p}", rows.as_ptr()))
                .striped(true)
                .spacing([14.0, 4.0])
                .show(ui, |ui| {
                    for (ri, row) in rows.iter().enumerate() {
                        for ci in 0..ncols {
                            let cell = row.get(ci).map(|s| s.as_str()).unwrap_or("");
                            if ri == 0 {
                                ui.label(
                                    RichText::new(cell)
                                        .size(FS_SMALL)
                                        .strong()
                                        .color(TEXT),
                                );
                            } else {
                                ui.label(RichText::new(cell).size(FS_SMALL).color(TEXT));
                            }
                        }
                        ui.end_row();
                    }
                });
        });
}

fn is_special_line(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#')
        || t.starts_with('>')
        || t.starts_with('|')
        || t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("---")
        || t.starts_with("***")
        || t.starts_with("```")
}

fn render_markdown(ui: &mut egui::Ui, md: &str) {
    let lines: Vec<&str> = md.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let raw = lines[i];
        let line = raw.trim_end();
        let t = line.trim_start();
        if t.is_empty() {
            ui.add_space(5.0);
            i += 1;
            continue;
        }
        if t == "---" || t == "***" || t == "___" {
            ui.add_space(2.0);
            hairline_soft(ui);
            ui.add_space(2.0);
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("### ") {
            ui.add_space(4.0);
            ui.label(
                RichText::new(strip_inline(rest))
                    .size(FS_H2)
                    .strong()
                    .color(TEXT),
            );
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("## ") {
            ui.add_space(6.0);
            ui.label(
                RichText::new(strip_inline(rest))
                    .size(FS_H1)
                    .strong()
                    .color(ACCENT),
            );
            i += 1;
            continue;
        }
        if let Some(rest) = t.strip_prefix("# ") {
            ui.add_space(4.0);
            ui.label(
                RichText::new(strip_inline(rest))
                    .size(FS_KPI)
                    .strong()
                    .color(TEXT),
            );
            i += 1;
            continue;
        }
        if t.starts_with('>') {
            let rest = t.trim_start_matches('>').trim();
            egui::Frame::new()
                .fill(CARD_HI)
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(10, 6))
                .stroke(Stroke::new(1.0, LINE2))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        inline_rich(ui, rest, FS_SMALL, MUTED);
                    });
                });
            i += 1;
            continue;
        }
        if t.starts_with('|') {
            let mut rows: Vec<Vec<String>> = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                let cells = split_table_row(lines[i]);
                if !is_table_sep(&cells) {
                    rows.push(cells);
                }
                i += 1;
            }
            render_table(ui, &rows);
            ui.add_space(4.0);
            continue;
        }
        if t.starts_with("- ") || t.starts_with("* ") {
            let rest = &t[2..];
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("•").size(FS_BODY).color(ACCENT));
                inline_rich(ui, rest, FS_BODY, TEXT);
            });
            i += 1;
            continue;
        }
        // 有序列表 / 普通段落：合并连续非特殊行
        let mut para = vec![t.to_string()];
        i += 1;
        while i < lines.len() {
            let nxt = lines[i].trim();
            if nxt.is_empty() || is_special_line(lines[i]) {
                break;
            }
            para.push(nxt.to_string());
            i += 1;
        }
        let joined = para.join(" ");
        ui.horizontal_wrapped(|ui| {
            inline_rich(ui, &joined, FS_BODY, TEXT);
        });
        ui.add_space(2.0);
    }
}

#[cfg(test)]
mod tests {
    use super::pick_selection;

    fn keys(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn follows_new_latest_when_previously_on_latest() {
        let new = keys(&["2026-12-29", "2026-12-28", "2026-12-27"]);
        assert_eq!(pick_selection(Some("2026-12-28"), true, &new), 0);
    }

    #[test]
    fn keeps_user_selected_old_report_by_key() {
        let new = keys(&["2026-12-29", "2026-12-28", "2026-12-27"]);
        assert_eq!(pick_selection(Some("2026-12-27"), false, &new), 2);
    }

    #[test]
    fn falls_back_to_latest_when_selected_removed() {
        let new = keys(&["2026-12-29", "2026-12-28"]);
        assert_eq!(pick_selection(Some("2026-12-01"), false, &new), 0);
    }

    #[test]
    fn empty_index_selects_zero() {
        assert_eq!(pick_selection(Some("x"), false, &[]), 0);
    }
}
