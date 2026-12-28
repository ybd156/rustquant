//! 问财选股页（tab = 7）：自然语言选股 → 结果表 → 选股池 → 回测 / 选股直接选用。
//!
//! 数据流：`qwencai::WencaiClient::search`（robot 首屏 + landing 翻页）→ `WencaiTable` →
//! `WencaiStore`（DuckDB `<workspace>/.cache/db/wencai.duckdb`：`wencai_snapshots` 只追加、
//! `wencai_pools` 保存选股池）。回测 / 选股页的「股票池」下拉里选「问财池：<名称>」即可把池内
//! 代码作为选股 universe（`qengine::universe_ids` + `run_with_universe` / `select_in`）。

use std::sync::mpsc::{self, Receiver};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use egui::{Margin, RichText, Vec2};
use qwencai::{
    default_settings_path, load_wencai_config, mask_cookie, save_wencai_config, WencaiClient,
    WencaiPool, WencaiStore, WencaiTable,
};

use crate::theme::*;

/// 结果表最多展示的列数 / 行数（完整数据已落库，仅界面截断展示）。
const MAX_COLS: usize = 12;
const MAX_ROWS: usize = 80;
/// 默认问句（首屏即展示一个可用的结果表）。
const DEFAULT_QUERY: &str = "沪深300成分股 最新价 涨跌幅 成交额";

#[derive(Clone)]
struct QueryMeta {
    secs: f64,
    pool_name: String,
    snapshot_id: i64,
    token_warning: Option<String>,
}

enum WqMsg {
    Queried(Result<QueryDone, String>),
    Pools(Result<Vec<WencaiPool>, String>),
    Tested(Result<String, String>),
}

struct QueryDone {
    table: WencaiTable,
    meta: QueryMeta,
    pools: Vec<WencaiPool>,
}

/// 问财选股页状态（与 `ths::ThsState` 同构：后台线程 + mpsc，每帧 poll）。
pub struct WqState {
    ctx: egui::Context,
    busy: Option<&'static str>,
    rx: Option<Receiver<WqMsg>>,
    query: String,
    max_pages: usize,
    pool_name_input: String,
    cookie_input: String,
    cookie_saved: String,
    table: Option<WencaiTable>,
    table_meta: Option<QueryMeta>,
    pools: Vec<WencaiPool>,
    error: Option<String>,
    message: Option<String>,
    /// 截图模式（--autorun --tab 7）：等到首屏查询结束后再截屏。
    pub auto_query: bool,
    pools_loaded: bool,
}

impl WqState {
    pub fn new(ctx: egui::Context) -> Self {
        let cfg = load_wencai_config(&default_settings_path());
        let mut st = Self {
            ctx,
            busy: None,
            rx: None,
            query: DEFAULT_QUERY.to_string(),
            max_pages: 3,
            pool_name_input: String::new(),
            cookie_input: String::new(),
            cookie_saved: cfg.cookie,
            table: None,
            table_meta: None,
            pools: Vec::new(),
            error: None,
            message: None,
            auto_query: false,
            pools_loaded: false,
        };
        st.start_refresh_pools();
        st
    }

    // ---------- 状态查询（供 main.rs 使用） ----------

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    /// 截图模式：后台任务结束且（若为自动查询）已有结果或错误。
    pub fn ready_for_shot(&self) -> bool {
        self.busy.is_none()
            && (!self.auto_query || self.table.is_some() || self.error.is_some())
    }

    pub fn nav_badge(&self) -> Option<String> {
        if self.pools.is_empty() {
            None
        } else {
            Some(format!("{} 池", self.pools.len()))
        }
    }

    pub fn topbar_summary(&self) -> String {
        match &self.table {
            Some(t) => format!(
                "问财选股 · 最近查询 {} 行 · 选股池 {} 个",
                t.n_rows(),
                self.pools.len()
            ),
            None => "同花顺问财免费接口 · 自然语言选股，结果可存为股票池用于回测 / 选股".to_string(),
        }
    }

    /// 选股池名称列表（回测 / 选股页「股票池」下拉用；纯内存读取，不碰 DuckDB）。
    pub fn pool_names(&self) -> Vec<String> {
        self.pools.iter().map(|p| p.name.clone()).collect()
    }

    /// 某个选股池的代码列表（来自最近一次 `list_pools` 的回填结果）。
    pub fn pool_codes(&self, name: &str) -> Option<Vec<String>> {
        self.pools
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.codes.clone())
    }

    // ---------- 后台任务 ----------

    pub fn start_query(&mut self) {
        // 只允许打断「读取选股池」这种轻量刷新；查询 / 测试进行中不重复提交。
        if self.busy.is_some() && self.busy != Some("pools") {
            return;
        }
        let query = self.query.trim().to_string();
        if query.is_empty() {
            self.error = Some("请先输入问财问句（如「沪深300成分股 最新价 涨跌幅」）".into());
            return;
        }
        let max_pages = self.max_pages.clamp(1, 20);
        let pool_name = self.pool_name_input.trim().to_string();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some("query");
        self.error = None;
        self.message = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = run_query(&query, max_pages, &pool_name);
            let _ = tx.send(WqMsg::Queried(res));
            ctx.request_repaint();
        });
    }

    pub fn start_test(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some("test");
        self.error = None;
        self.message = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let res = (|| -> Result<String, String> {
                let client =
                    WencaiClient::from_settings().map_err(|e| format!("初始化问财客户端失败: {e:#}"))?;
                let table = client.test_connection().map_err(|e| format!("{e:#}"))?;
                Ok(format!(
                    "连接正常：{} · {} 行 · 数据日 {} · token 来源 {} · {:.2}s",
                    table.query,
                    table.n_rows(),
                    if table.data_date.is_empty() {
                        "—"
                    } else {
                        &table.data_date
                    },
                    table.token_source,
                    t0.elapsed().as_secs_f64()
                ))
            })();
            let _ = tx.send(WqMsg::Tested(res));
            ctx.request_repaint();
        });
    }

    pub fn start_refresh_pools(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some("pools");
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = WencaiStore::open_default()
                .and_then(|s| s.list_pools())
                .map_err(|e| format!("读取问财选股池失败: {e:#}"));
            let _ = tx.send(WqMsg::Pools(res));
            ctx.request_repaint();
        });
    }

    pub fn start_delete_pool(&mut self, name: String) {
        if self.busy.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some("pools");
        self.error = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = (|| -> Result<Vec<WencaiPool>, String> {
                let store = WencaiStore::open_default().map_err(|e| format!("打开问财库失败: {e:#}"))?;
                store
                    .delete_pool(&name)
                    .map_err(|e| format!("删除选股池失败: {e:#}"))?;
                store.list_pools().map_err(|e| format!("读取问财选股池失败: {e:#}"))
            })();
            let _ = tx.send(WqMsg::Pools(res));
            ctx.request_repaint();
        });
    }

    /// 保存问财 Cookie 到 `<workspace>/.cache/settings.json` 的 `wencai` 段（同步写，毫秒级）。
    pub fn save_cookie(&mut self) {
        let path = default_settings_path();
        let mut cfg = load_wencai_config(&path);
        cfg.cookie = self.cookie_input.trim().to_string();
        match save_wencai_config(&path, &cfg) {
            Ok(()) => {
                self.cookie_saved = cfg.cookie.clone();
                self.error = None;
                self.message = Some(format!(
                    "Cookie 已保存（{}）→ {}",
                    mask_cookie(&cfg.cookie),
                    path.display()
                ));
            }
            Err(e) => self.error = Some(format!("保存 Cookie 失败: {e:#}")),
        }
    }

    /// 收取后台线程结果（每帧由 App::poll 与页面渲染前调用）。
    pub fn poll(&mut self) {
        let mut msgs = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(m) = rx.try_recv() {
                msgs.push(m);
            }
        }
        if msgs.is_empty() {
            return;
        }
        self.rx = None;
        self.busy = None;
        for m in msgs {
            match m {
                WqMsg::Queried(Ok(d)) => {
                    self.message = Some(format!(
                        "查询完成：{} 行 · {} 页 · 数据日 {} · token 来源 {} · {:.2}s · 已存入选股池「{}」（快照 #{}）",
                        d.table.n_rows(),
                        d.table.pages_fetched,
                        if d.table.data_date.is_empty() {
                            "—"
                        } else {
                            &d.table.data_date
                        },
                        d.table.token_source,
                        d.meta.secs,
                        d.meta.pool_name,
                        d.meta.snapshot_id
                    ));
                    if let Some(w) = &d.meta.token_warning {
                        self.error = Some(format!(
                            "内置 JS 引擎生成 hexin-v token 失败，已回退设置里的固定 token：{w}"
                        ));
                    }
                    self.pools = d.pools;
                    self.pools_loaded = true;
                    self.table = Some(d.table);
                    self.table_meta = Some(d.meta);
                }
                WqMsg::Queried(Err(e)) => {
                    self.error = Some(format!("问财查询失败：{e}"));
                }
                WqMsg::Pools(Ok(p)) => {
                    self.pools = p;
                    self.pools_loaded = true;
                }
                WqMsg::Pools(Err(e)) => {
                    self.error = Some(e);
                }
                WqMsg::Tested(Ok(m)) => {
                    self.message = Some(m);
                }
                WqMsg::Tested(Err(e)) => {
                    self.error = Some(format!("连接测试失败：{e}"));
                }
            }
        }
    }

    // ---------- 界面 ----------

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.poll();
        self.query_card(ui);
        if self.table.is_some() {
            ui.add_space(10.0);
            self.result_card(ui);
        }
        ui.add_space(10.0);
        self.pools_card(ui);
        ui.add_space(10.0);
        self.settings_card(ui);
    }

    fn query_card(&mut self, ui: &mut egui::Ui) {
        let mut do_query = false;
        let mut do_test = false;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "问财选股（同花顺问财 · 免费网页接口）");
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                ui.label(RichText::new("问句").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .desired_width(460.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("如：沪深300成分股 最新价 涨跌幅 成交额"),
                );
                ui.label(RichText::new("页数").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::DragValue::new(&mut self.max_pages)
                        .range(1..=20)
                        .speed(1.0)
                        .min_size(Vec2::new(52.0, 28.0)),
                );
                ui.label(RichText::new("池名").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.pool_name_input)
                        .desired_width(130.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("留空=自动命名"),
                );
                let busy = self.busy.is_some();
                let label = if self.busy == Some("query") {
                    "查询中…"
                } else {
                    "查询"
                };
                if primary_button_sized(ui, label, !busy, 84.0, 30.0) {
                    do_query = true;
                }
                let tlabel = if self.busy == Some("test") {
                    "测试中…"
                } else {
                    "测试连接"
                };
                if ghost_button(ui, tlabel) && !busy {
                    do_test = true;
                }
                if let Some(b) = self.busy {
                    let text = match b {
                        "query" => "查询中",
                        "test" => "测试中",
                        _ => "读取选股池",
                    };
                    pill(ui, text, STATUS_BUSY);
                }
            });
            if self.busy == Some("query") {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(
                            "正在请求问财（后台线程：boa 生成 hexin-v token → robot 首屏 → landing 翻页 → 落库）…",
                        )
                        .size(FS_SMALL)
                        .color(MUTED),
                    );
                });
            }
            if let Some(m) = &self.message {
                ui.label(RichText::new(m.as_str()).size(FS_SMALL).color(ACCENT));
            }
            if let Some(e) = &self.error {
                ui.label(RichText::new(e.as_str()).size(FS_SMALL).color(UP));
            }
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "说明：查询结果自动写入 <workspace>/.cache/db/wencai.duckdb，并以池名（留空则取问句前 24 字）存入「选股池」；在回测 / 选股页把「股票池」切到「问财池：<名称>」即可只用池内股票。",
                )
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
        if do_query {
            self.start_query();
        }
        if do_test {
            self.start_test();
        }
    }

    fn result_card(&mut self, ui: &mut egui::Ui) {
        let Some(t) = &self.table else {
            return;
        };
        let meta = self.table_meta.as_ref();
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "查询结果");
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                pill(ui, &format!("{} 行", t.n_rows()), ACCENT);
                pill(ui, &format!("{} 页", t.pages_fetched), MUTED);
                if !t.data_date.is_empty() {
                    pill(ui, &format!("数据日 {}", t.data_date), MUTED);
                }
                pill(ui, &format!("token {}", t.token_source), MUTED);
                if let Some(m) = meta {
                    pill(ui, &format!("耗时 {:.2}s", m.secs), MUTED);
                    pill(ui, &format!("池 {}", m.pool_name), ACCENT);
                }
            });
            ui.add_space(6.0);
            if t.columns.is_empty() {
                ui.label(RichText::new("响应里没有列信息").size(FS_SMALL).color(MUTED));
            } else {
                let ncols = t.columns.len().min(MAX_COLS);
                let shown_rows = t.rows.len().min(MAX_ROWS);
                egui::ScrollArea::both()
                    .id_salt("wq_result_scroll")
                    .max_height(360.0)
                    .show(ui, |ui| {
                        egui::Grid::new("wq_result_grid")
                            .num_columns(ncols)
                            .striped(true)
                            .spacing([18.0, 6.0])
                            .show(ui, |ui| {
                                for c in t.columns.iter().take(ncols) {
                                    ui.label(RichText::new(clip(c, 18)).size(FS_MICRO).color(MUTED));
                                }
                                ui.end_row();
                                for r in t.rows.iter().take(shown_rows) {
                                    for c in 0..ncols {
                                        let v = r.get(c).map(|s| s.as_str()).unwrap_or("");
                                        let txt = fmt_cell(&t.columns[c], v);
                                        ui.label(mono(clip(&txt, 22), FS_SMALL, TEXT));
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                if t.columns.len() > ncols || t.rows.len() > shown_rows {
                    ui.label(
                        RichText::new(format!(
                            "仅展示前 {} 列 / 前 {} 行（共 {} 列 {} 行，完整数据已落库）",
                            ncols,
                            shown_rows,
                            t.columns.len(),
                            t.rows.len()
                        ))
                        .size(FS_MICRO)
                        .color(FAINT),
                    );
                }
            }
            if !t.codes.is_empty() {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!(
                        "识别到 {} 个 A 股代码（前 8 个：{}）",
                        t.codes.len(),
                        t.codes
                            .iter()
                            .take(8)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("、")
                    ))
                    .size(FS_MICRO)
                    .color(MUTED),
                );
            }
        });
    }

    fn pools_card(&mut self, ui: &mut egui::Ui) {
        let mut requery: Option<(String, String)> = None;
        let mut delete: Option<String> = None;
        let mut refresh = false;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "选股池（回测 / 选股页「股票池」下拉可直接选用）");
                let busy = self.busy.is_some();
                if ghost_button(ui, "刷新") && !busy {
                    refresh = true;
                }
            });
            ui.add_space(4.0);
            if self.pools.is_empty() {
                ui.label(
                    RichText::new(if self.pools_loaded {
                        "还没有选股池：在上方输入问句点「查询」，结果会自动存为选股池。"
                    } else {
                        "正在读取选股池…"
                    })
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            } else {
                for p in &self.pools {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                        ui.label(RichText::new(p.name.as_str()).size(FS_BODY).strong().color(TEXT));
                        pill(ui, &format!("{} 行", p.row_count), MUTED);
                        pill(ui, &format!("{} 只代码", p.codes.len()), ACCENT);
                        if !p.data_date.is_empty() {
                            pill(ui, &format!("数据日 {}", p.data_date), MUTED);
                        }
                        ui.label(RichText::new(clip(&p.query, 40)).size(FS_MICRO).color(FAINT));
                        if ghost_button(ui, "重查") {
                            requery = Some((p.name.clone(), p.query.clone()));
                        }
                        if ghost_button(ui, "删除") {
                            delete = Some(p.name.clone());
                        }
                    });
                }
            }
        });
        if refresh {
            self.start_refresh_pools();
        }
        if let Some((name, query)) = requery {
            self.query = query;
            self.pool_name_input = name;
            self.start_query();
        }
        if let Some(name) = delete {
            self.start_delete_pool(name);
        }
    }

    fn settings_card(&mut self, ui: &mut egui::Ui) {
        let mut save = false;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "问财登录 Cookie（可选）");
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.cookie_input)
                        .password(true)
                        .desired_width(480.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("浏览器登录 iwencai.com 后复制 Cookie；留空则匿名查询"),
                );
                if primary_button_sized(ui, "保存 Cookie", true, 96.0, 30.0) {
                    save = true;
                }
                if self.cookie_saved.is_empty() {
                    pill(ui, "未保存（匿名查询）", MUTED);
                } else {
                    pill(ui, &format!("已保存 {}", mask_cookie(&self.cookie_saved)), ACCENT);
                }
            });
            ui.label(
                RichText::new(
                    "Cookie 保存在 <workspace>/.cache/settings.json 的 wencai 段（与实时行情设置共用同一文件，保存时保留其它段）。",
                )
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
        if save {
            self.save_cookie();
        }
    }
}

/// 后台线程：查询 → 落库快照 → 建 / 更新选股池 → 返回最新选股池列表。
fn run_query(query: &str, max_pages: usize, pool_name: &str) -> Result<QueryDone, String> {
    let t0 = Instant::now();
    let client = WencaiClient::from_settings().map_err(|e| format!("初始化问财客户端失败: {e:#}"))?;
    let table = client.search(query, max_pages).map_err(|e| format!("{e:#}"))?;
    let token_warning = client.token_warning();
    let secs = t0.elapsed().as_secs_f64();

    let store = WencaiStore::open_default().map_err(|e| format!("打开问财库失败: {e:#}"))?;
    let now = unix_now();
    let snapshot_id = store
        .insert_snapshot(&table.to_snapshot(now))
        .map_err(|e| format!("写入问财快照失败: {e:#}"))?;
    let name = if pool_name.trim().is_empty() {
        default_pool_name(query)
    } else {
        pool_name.trim().to_string()
    };
    store
        .upsert_pool(&name, &table.query, now)
        .map_err(|e| format!("写入问财选股池失败: {e:#}"))?;
    let pools = store
        .list_pools()
        .map_err(|e| format!("读取问财选股池失败: {e:#}"))?;
    Ok(QueryDone {
        table,
        meta: QueryMeta {
            secs,
            pool_name: name,
            snapshot_id,
            token_warning,
        },
        pools,
    })
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn default_pool_name(query: &str) -> String {
    let q = query.trim();
    let short: String = q.chars().take(24).collect();
    if q.chars().count() > 24 {
        format!("{short}…")
    } else {
        short
    }
}

fn clip(s: &str, max_chars: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max_chars {
        one
    } else {
        format!("{}…", one.chars().take(max_chars).collect::<String>())
    }
}

// ---------- 结果表数值格式化（仅展示层；落库仍保留服务端原值） ----------

/// 去掉列名的参数/日期后缀：`涨跌幅:前复权[20261228]` → `涨跌幅`，`成交额[20261228]` → `成交额`。
fn column_base(col: &str) -> &str {
    let c = col.split(':').next().unwrap_or(col);
    let c = c.split('[').next().unwrap_or(c);
    c.trim()
}

/// 列语义（问财返回的单元格统一是字符串，服务端单位信息未落库，这里按列名推断）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellKind {
    /// 百分点：问财的涨跌幅已是百分数（-0.0829 即 -0.08%），只补正负号与 %
    PctRatio,
    /// 价格 / 每股指标：两位小数
    Price,
    /// 金额（元）：亿 / 万
    Money,
    /// 数量（股）：手 / 万手 / 亿手
    Volume,
    /// 比率 / 倍数：两位小数
    Ratio,
    /// 其它数值：整数原样，浮点两位小数，极大 / 极小值转亿 / 万或科学计数
    Plain,
}

fn classify_column(col: &str) -> CellKind {
    let b = column_base(col);
    if b.contains("涨跌幅") || b.contains("涨速") || b.contains("涨幅") || b.contains("跌幅") {
        return CellKind::PctRatio;
    }
    if b.contains("率")
        || b.contains("量比")
        || b.contains("委比")
        || b.contains("贝塔")
        || b.contains("系数")
        || b.contains("倍数")
    {
        return CellKind::Ratio;
    }
    if b.contains("成交量")
        || b.contains("成交股数")
        || b.contains("总股本")
        || b.contains("流通股本")
        || b.contains("股本")
        || b.contains("持股")
        || b.contains("持仓量")
    {
        return CellKind::Volume;
    }
    if b.contains("成交额")
        || b.contains("成交金额")
        || b.contains("市值")
        || b.contains("金额")
        || b.contains("余额")
        || b.contains("净额")
        || b.contains("净流入")
        || b.contains("净流出")
        || b.contains("买入额")
        || b.contains("卖出额")
        || b.contains("营业收入")
        || b.contains("营收")
        || b.contains("净利润")
        || b.contains("利润")
        || b.contains("总资产")
        || b.contains("总负债")
        || b.contains("净资产")
    {
        return CellKind::Money;
    }
    if b.contains("价") || b.contains("涨跌额") || b.contains("每股") {
        return CellKind::Price;
    }
    CellKind::Plain
}

fn fmt_volume(shares: f64) -> String {
    let hands = shares / 100.0;
    let a = hands.abs();
    if a >= 1e8 {
        format!("{:.2}亿手", hands / 1e8)
    } else if a >= 1e4 {
        format!("{:.2}万手", hands / 1e4)
    } else if a >= 1.0 {
        format!("{:.0}手", hands)
    } else if shares != 0.0 {
        format!("{:.0}股", shares)
    } else {
        "0手".to_string()
    }
}

/// 结果表单元格展示格式化：非数值原样；数值按列名转成紧凑可读形式。
fn fmt_cell(col: &str, raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    // 已自带单位 / 百分号的文本原样展示
    if s.ends_with('%') || s.ends_with('亿') || s.ends_with('万') || s.ends_with('手') {
        return s.to_string();
    }
    let int_like = {
        let t = s.strip_prefix('+').or_else(|| s.strip_prefix('-')).unwrap_or(s);
        !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
    };
    let Ok(v) = s.parse::<f64>() else {
        return s.to_string();
    };
    if !v.is_finite() {
        return s.to_string();
    }
    match classify_column(col) {
        CellKind::PctRatio => {
            if v.abs() < 0.005 {
                "0.00%".to_string()
            } else {
                format!("{:+.2}%", v)
            }
        }
        CellKind::Price => fmt_num(v, 2),
        CellKind::Money => fmt_money(v),
        CellKind::Volume => fmt_volume(v),
        CellKind::Ratio => fmt_num(v, 2),
        CellKind::Plain => {
            if int_like {
                return s.to_string();
            }
            let a = v.abs();
            if a >= 1e8 {
                format!("{:.2}亿", v / 1e8)
            } else if a >= 1e4 {
                format!("{:.2}万", v / 1e4)
            } else if a > 0.0 && a < 1e-4 {
                format!("{:.2e}", v)
            } else {
                format!("{:.2}", v)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pct_ratio_columns_become_signed_percent() {
        assert_eq!(
            fmt_cell("涨跌幅:前复权[20261228]", "-0.0829187396351578"),
            "-0.08%"
        );
        assert_eq!(fmt_cell("最新涨跌幅", "0.6329113924050498"), "+0.63%");
        assert_eq!(fmt_cell("涨跌幅:前复权[20261228]", "0.0"), "0.00%");
        assert_eq!(
            fmt_cell("涨跌幅:前复权[20261228]", "-0.004844726515183811"),
            "0.00%"
        );
        assert_eq!(
            fmt_cell("涨跌幅:前复权[20261228]", "1.12660944206009"),
            "+1.13%"
        );
    }

    #[test]
    fn money_volume_price_columns_are_compact() {
        assert_eq!(fmt_cell("成交额[20261228]", "6.0399458614E8"), "6.04亿");
        assert_eq!(fmt_cell("成交额[20261228]", "603994586.14"), "6.04亿");
        assert_eq!(fmt_cell("成交额[20261228]", "12345"), "1.2万");
        assert_eq!(fmt_cell("成交额[20261228]", "800"), "800");
        assert_eq!(fmt_cell("总市值[20261228]", "-6.0399458614E8"), "-6.04亿");
        assert_eq!(fmt_cell("收盘价:不复权[20261228]", "12.05"), "12.05");
        assert_eq!(fmt_cell("最新价", "4.77"), "4.77");
        assert_eq!(fmt_cell("涨跌额[20261228]", "0.25"), "0.25");
        assert_eq!(fmt_cell("成交量[20261228]", "5012300"), "5.01万手");
        assert_eq!(fmt_cell("成交量[20261228]", "50123"), "501手");
        assert_eq!(fmt_cell("成交量[20261228]", "50"), "50股");
    }

    #[test]
    fn ratio_and_plain_values_are_tamed() {
        assert_eq!(fmt_cell("市盈率(TTM)", "12.3456789"), "12.35");
        assert_eq!(fmt_cell("换手率[20261228]", "1.2345"), "1.23");
        assert_eq!(fmt_cell("量比", "0.87654"), "0.88");
        assert_eq!(fmt_cell("排名", "12"), "12");
        assert_eq!(fmt_cell("连板数", "2"), "2");
        assert_eq!(fmt_cell("振幅", "3.4567"), "3.46");
        assert_eq!(fmt_cell("未知指标", "6.0399458614E8"), "6.04亿");
        assert_eq!(fmt_cell("未知指标", "0.000012345"), "1.23e-5");
    }

    #[test]
    fn non_numeric_and_unit_values_pass_through() {
        assert_eq!(fmt_cell("股票简称", "平安银行"), "平安银行");
        assert_eq!(fmt_cell("股票代码", "000001.SZ"), "000001.SZ");
        assert_eq!(fmt_cell("涨跌幅", ""), "");
        assert_eq!(fmt_cell("涨跌幅", "-"), "-");
        assert_eq!(fmt_cell("涨跌幅", "8.29%"), "8.29%");
        assert_eq!(fmt_cell("成交额", "6.04亿"), "6.04亿");
    }
}
