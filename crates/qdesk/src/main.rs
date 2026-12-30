//! rustquant-desktop —— A 股量化研究平台（原生桌面版，eframe / egui）。
//!
//! release 构建不弹出控制台窗口（Windows GUI 子系统）。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//!
//! 界面结构（暖纸实验笔记本 · 左导航 + 顶栏 + 中央工作区）：
//!   底栏：全宽深色状态条（状态指示 + 运行耗时）
//!   左栏：品牌（RQ / RustQuant / 实验笔记本）+ 功能导航（回测工作台 / 选股扫描 / 数据管理 / 策略库 / 运行记录 / 设置）+ 数据目录
//!   顶栏：面包屑（页面名 / 摘要）+ 数据截至胶囊 + 主行动按钮
//!   中央：页面内横向参数条（回测 / 选股）+ 报告 / 选股结果 / 数据体检 / 策略库 / 运行记录 / 设置（见 pages.rs）
//!   运行日志不单独占栏：在「设置」页的「最近运行日志」块里查看

mod analysis;
mod auto_analysis;
mod charts;
mod pages;
mod params;
mod run_history;
mod paper;
mod intraday;
mod exec_assistant;
mod calendar;
mod screen_b;
mod daily;
mod review;
mod board;
mod heatmap;
mod kline;
mod ths;
mod wq;
mod rt;
mod theme;
mod updater;
mod data_updater;

use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;

use eframe::egui;
use egui::{
    Align, Align2, CornerRadius, FontId, Layout, Margin, RichText, Sense, Stroke, Vec2,
};
use qcore::{format_date, parse_date, Date};
use qdata::Store;

use params::*;
use theme::*;

pub struct LogEntry {
    pub time: String,
    pub level: u8,
    pub text: String,
}

/// 数据库锁竞争后台重试结果。
pub struct DbRetryDone {
    /// 0 = 仅探测数据库已可用（随后重新读取状态）；1 = 已重新载入并更新快照。
    pub kind: u8,
    pub secs: f64,
}

pub struct App {
    pub root: String,
    pub tab: usize,
    pub bt: BtParams,
    pub sc: ScreenParams,
    /// 本次会话的运行记录（回测 / 选股），最新在前；保存参数快照以便「再次运行」。
    pub history: Vec<HistEntry>,
    pub job_tx: Sender<Job>,
    pub msg_rx: Receiver<Msg>,
    pub busy: bool,
    pub status: String,
    pub error: Option<String>,
    pub out: Option<BtOutcome>,
    pub scr: Option<ScreenOutcome>,
    pub info: Option<DataInfo>,
    /// 滚动验证（预测复盘）结果：OOS 汇总 + 预测账本。
    pub wf: Option<WfOutcome>,
    /// 进入页面时是否已自动检查过数据更新（只自动触发一次）。
    pub wf_auto_checked: bool,
    /// 启动时后台自动推进预测账本的接收端（独立线程，不占用主任务队列、不阻塞界面）。
    pub wf_auto_rx: Option<Receiver<Result<WfOutcome, String>>>,
    pub logs: Vec<LogEntry>,
    pub report_tab: usize,
    pub symbol_sel: usize,
    /// 回测工作台主图面板的子页签：0 净值 / 1 回撤 / 2 月度收益 / 3 持仓。
    pub wb_chart_tab: usize,
    /// 运行记录页：当前选中实验在 history 里的下标。
    pub hist_sel: usize,
    /// 运行记录页：策略筛选（None = 全部）。
    pub hist_filter: Option<usize>,
    /// 运行记录页：「清空记录」二次确认是否展开。
    pub hist_clear_confirm: bool,
    /// 运行记录编号自增序列（R-0001 起）。
    pub hist_seq: u32,
    pub latest_date: String,
    pub last_export: Option<String>,
    /// 分片数据库缓存状态（数据管理页的「数据库缓存」区块）。
    pub db_core: Option<qdata::db::DbStatus>,
    pub db_all: Option<qdata::db::DbStatus>,
    pub db_shards: Vec<qdata::db::ShardInfo>,
    pub db_busy: bool,
    pub db_progress: String,
    pub db_message: String,
    pub db_error: Option<String>,
    pub db_show_shards: bool,
    /// 数据库被其它任务占用时的非红色提示（回退 Parquet / 状态暂不可读）；释放后自动清除。
    pub db_lock_notice: Option<String>,
    /// 数据库锁释放的后台重试接收端（避免重复起线程）。
    pub db_retry_rx: Option<Receiver<Result<DbRetryDone, String>>>,
    /// 因锁竞争未完成的同步请求（Some(all)）：锁释放后自动补做。
    pub db_pending_sync: Option<bool>,
    /// 锁竞争期间新产生的「重建快照」重试区间（已有探测线程在跑时暂存，待其结束后接续）。
    pub db_retry_pending_range: Option<(Date, Date, Vec<String>)>,
    /// 开发辅助：--screenshot <png> 在首屏渲染完成后自动截屏保存并退出。
    pub shot: Option<String>,
    pub shot_scroll: f32,
    pub shot_frames: u32,
    /// 截屏请求是否已发出（避免每帧重复请求截图）。
    pub shot_requested: bool,
    /// 数据就绪的时刻，用作截图回调的兜底超时。
    pub shot_ready_since: Option<std::time::Instant>,
    /// 截屏模式下要保留的页面页签与报告子页签（回测完成时不被重置）。
    pub shot_tab: usize,
    pub shot_report_tab: usize,
    /// 本帧新收到的滚轮像素位移（由 raw_input_hook 把 Line/Page 滚轮换算成像素）。
    pub wheel_px: egui::Vec2,
    /// 尚未消费的平滑滚动余量；由 ui() 按短时常数逐帧释放，避免一格滚轮一帧跳完造成卡顿。
    pub wheel_pending: egui::Vec2,
    pub wheel_last: Option<std::time::Instant>,
    /// 同花顺连接页状态（tab = 6）。
    pub ths: crate::ths::ThsState,
    /// 问财选股页状态（tab = 7）。
    pub wq: crate::wq::WqState,
    /// 实时行情与资讯页状态（tab = 8）。
    pub rt: crate::rt::RtState,
    /// 虚拟资金池页状态（tab = 10）。
    pub paper: crate::paper::PaperState,
    /// 盘中预测页状态（tab = 11）。
    pub idt: crate::intraday::IntradayUiState,
    /// 日历页状态（tab = 12）。
    pub calendar: crate::calendar::CalendarState,
    /// 每日总结页状态（tab = 13）。
    pub daily: crate::daily::DailyState,
    /// 实时盘面页状态（tab = 14）。
    pub board: crate::board::BoardState,
    /// 多因子 / 可转债研究页状态（tab = 15）。
    pub bscreen: crate::screen_b::ScreenBState,
    /// 个股 K 线详情页状态（tab = 16）。
    pub kline: crate::kline::KlineState,
    /// 实盘执行助手页状态（tab = 17）：1 万元 ETF 三资产再平衡调仓清单 + CSV 导出。
    pub exec: crate::exec_assistant::ExecState,
    /// 今日复盘页状态（tab = 18）：最新每日报告 + 自选实时行情 + 快讯 + 策略信号 + 虚拟盘。
    pub review: crate::review::ReviewState,
    /// 市场热力图页状态（tab = 19）：本地全 A 日线 + 申万一级行业 + 总市值权重的矩形树图。
    pub heatmap: crate::heatmap::HeatmapState,
}

/// 一条运行记录：类型 + 标签 + 摘要 + 关键指标 + 参数快照。
#[derive(Clone)]
pub struct HistEntry {
    /// 实验编号（R-0001 起，本次会话内自增）。
    pub id: u32,
    /// 0 = 回测，1 = 选股。
    pub kind: u8,
    pub label: String,
    pub detail: String,
    pub metric: String,
    /// 列表里用的短指标（如「收益 +51.47%」「入选 20 只」）。
    pub short: String,
    pub time: String,
    /// 该次运行耗时（秒）：回测取 bt_secs，选股取 secs。
    pub secs: f64,
    /// 回测结果快照（选股为 None）：用于运行记录卡片展开后的净值图与最近交易。
    pub out: Option<Arc<BtOutcome>>,
    pub bt: Option<BtParams>,
    pub sc: Option<ScreenParams>,
    /// 可持久化内容（跨会话历史）：从 `.cache/run_history.json` 加载的记录 `out` 为 None，
    /// 展开卡片改用这里的摘要 / 净值曲线 / 最近交易渲染；本次会话新产生的记录也一并保存。
    pub saved: Option<run_history::SavedRun>,
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        root: String,
        root_found: bool,
        root_searched: Vec<String>,
        autorun: bool,
        shot: Option<String>,
        shot_scroll: f32,
        tab: usize,
        report_tab: usize,
    ) -> Self {
        setup_style(&cc.egui_ctx);
        // 软件自动更新：启动时后台检查 GitHub 最新 Release，发现新版本自动下载安装包并静默升级重启。
        crate::updater::init(&cc.egui_ctx);
        crate::data_updater::init(&cc.egui_ctx);
        let (job_tx, msg_rx) = spawn_worker(root.clone(), cc.egui_ctx.clone());
        // 最新交易日取自基准指数日线（Date 是 1970-01-01 起的天数）；
        // 找不到数据时留空，绝不把 YYYYMMDD 字面量当 Date 格式化（曾显示成 57443-05-09）。
        let end = if root_found {
            Store::new(&root)
                .read_index_daily(analysis::BENCH_CODE)
                .ok()
                .and_then(|v| v.last().map(|b| b.date))
        } else {
            None
        };
        let end_text = end.map(format_date).unwrap_or_default();
        let root_err = if root_found {
            None
        } else {
            Some(format!(
                "未找到行情数据目录（已搜索：{}）。请把 quant_data_v2 放在工作区「行情」目录下，或用 --data-root / 环境变量 RUSTQUANT_DATA_ROOT 指定。",
                root_searched.join("；")
            ))
        };
        let mut app = Self {
            bt: BtParams::default_with_end(&end_text),
            sc: ScreenParams::default_with_date(&end_text),
            root,
            tab,
            job_tx,
            msg_rx,
            busy: false,
            status: if root_found {
                "就绪 · 在上方参数条选择策略后点击「开始回测」".into()
            } else {
                "未找到行情数据目录".into()
            },
            error: root_err,
            out: None,
            scr: None,
            info: None,
            wf: None,
            wf_auto_checked: false,
            wf_auto_rx: None,
            logs: Vec::new(),
            report_tab,
            symbol_sel: 0,
            wb_chart_tab: 0,
            hist_sel: 0,
            hist_filter: None,
            hist_clear_confirm: false,
            hist_seq: 1,
            latest_date: end_text.clone(),
            last_export: None,
            db_core: None,
            db_all: None,
            db_shards: Vec::new(),
            db_busy: false,
            db_progress: String::new(),
            db_message: String::new(),
            db_error: None,
            db_show_shards: false,
            db_lock_notice: None,
            db_retry_rx: None,
            db_pending_sync: None,
            db_retry_pending_range: None,
            history: Vec::new(),
            shot,
            shot_scroll,
            shot_frames: 0,
            shot_requested: false,
            shot_ready_since: None,
            shot_tab: tab,
            shot_report_tab: report_tab,
            wheel_px: egui::Vec2::ZERO,
            wheel_pending: egui::Vec2::ZERO,
            wheel_last: None,
            ths: crate::ths::ThsState::new(cc.egui_ctx.clone()),
            wq: crate::wq::WqState::new(cc.egui_ctx.clone()),
            rt: crate::rt::RtState::new(cc.egui_ctx.clone()),
            paper: crate::paper::PaperState::new(),
            idt: crate::intraday::IntradayUiState::new(cc.egui_ctx.clone()),
            calendar: crate::calendar::CalendarState::new(cc.egui_ctx.clone()),
            daily: crate::daily::DailyState::new(cc.egui_ctx.clone()),
            board: crate::board::BoardState::new(cc.egui_ctx.clone()),
            bscreen: crate::screen_b::ScreenBState::new(cc.egui_ctx.clone()),
            kline: crate::kline::KlineState::new(cc.egui_ctx.clone()),
            exec: crate::exec_assistant::ExecState::new(),
            review: crate::review::ReviewState::new(cc.egui_ctx.clone()),
            heatmap: crate::heatmap::HeatmapState::new(),
        };
        // 截屏辅助：仅 --screenshot 模式生效，RUSTQUANT_SHOT_PAPER_TAB=0..5 指定虚拟资金池详情子页
        // （当前持仓 / 委托 / 成交 / 信号名单 / 参数 / 执行记录）。
        if app.shot.is_some() {
            if let Ok(v) = std::env::var("RUSTQUANT_SHOT_PAPER_TAB") {
                if let Ok(i) = v.trim().parse::<usize>() {
                    app.paper.detail_tab = i.min(5);
                }
            }
            if std::env::var("RUSTQUANT_SHOT_PAPER_FORM").map(|v| v == "1").unwrap_or(false) {
                app.paper.show_form = true;
            }
        }
        let root_s = app.root.clone();
        app.log(0, format!("应用启动 · 数据目录 {}", root_s));
        if root_found {
            app.log(0, format!("最新交易日 {}", end_text));
        } else {
            app.log(
                2,
                format!("未找到行情数据目录，已搜索：{}", root_searched.join("；")),
            );
        }
        app.start_info();
        // 跨会话运行记录：加载 .cache/run_history.json（最新在前），编号从已有最大 id 续接。
        let cache_dir = app.history_dir();
        let loaded = run_history::load_history(&cache_dir);
        if !loaded.is_empty() {
            let n = loaded.len();
            app.hist_seq = loaded.iter().map(|p| p.id).max().unwrap_or(0) + 1;
            app.history = loaded.into_iter().map(run_history::to_hist_entry).collect();
            app.hist_sel = 0;
            app.log(
                0,
                format!(
                    "已加载 {} 条历史运行记录（{}）",
                    n,
                    cache_dir.join(run_history::HISTORY_FILE).display()
                ),
            );
        }
        // 最近一次回测快照：当前参数与快照一致时直接恢复报告页展示，无需重新计算。
        if let Some((saved_at, params, outcome)) = run_history::load_last_backtest(&cache_dir) {
            if params == app.bt && !app.bt.end.trim().is_empty() && !app.bt.start.trim().is_empty() {
                let label = outcome.label.clone();
                app.out = Some(outcome);
                app.report_tab = 0;
                app.symbol_sel = 0;
                app.wb_chart_tab = 0;
                app.status = format!("已恢复上次回测结果 · {label}（保存于 {saved_at}，未重新计算）");
                app.log(
                    0,
                    format!("已恢复上次回测快照（保存于 {saved_at}，参数一致，未重新计算）"),
                );
            }
        }
        // 实时采集：默认按设置自动启动（可在实时页/设置里关闭）；截屏模式访问实时页时也自动启动。
        if app.rt.auto_start || (app.shot.is_some() && tab == 8) {
            app.rt.start();
        }
        if root_found {
            // 自动分析管线：启动即跑首轮，交易时段定时；失败降级不阻塞界面。
            let root_for_auto = app.root.clone();
            app.rt.start_auto(&root_for_auto);
        }
        if root_found {
            // 启动时后台只读检查分片数据库缓存状态（不抢写锁，不影响并行回测）；同步可在数据页一键触发。
            app.start_db_auto_core();
        }
        // 虚拟资金池：自动模式开启时，启动后后台检查是否有新交易日待执行（不阻塞界面）。
        app.paper.auto = crate::paper::load_auto_flag();
        if root_found && app.paper.auto {
            app.start_paper_auto(qpaper::daily::TRIGGER_STARTUP);
        }
        if root_found && !(autorun && tab == 5) {
            // walkforward 启动自动推进：新交易日数据到位时后台 advance，历史只追加；不依赖手动按钮。
            app.start_wf_auto(&cc.egui_ctx);
        }
        // 启动自动动作：普通启动（无 --autorun / 无 --screenshot）恒为 None，绝不自动回测；
        // --autorun 与截屏模式保留原有页签行为（见 run_history::startup_auto）。
        match run_history::startup_auto(tab, autorun) {
            run_history::StartupAuto::None => {}
            run_history::StartupAuto::Bt => app.start_bt(),
            run_history::StartupAuto::Screen => app.start_screen(),
            run_history::StartupAuto::WalkForward => {
                app.wf_auto_checked = true;
                app.start_wf();
            }
            run_history::StartupAuto::Ths => {
                app.ths.auto_test = true;
                app.ths.start_test();
            }
            run_history::StartupAuto::Wq => {
                app.wq.auto_query = true;
                app.wq.start_query();
            }
            run_history::StartupAuto::Board => app.board.start_refresh(),
            run_history::StartupAuto::Review => app.review.refresh(),
        }
        app
    }

    /// 运行记录缓存目录：`qcore::workspace_root()/.cache`（可用 `RUSTQUANT_CACHE_DIR` 覆盖）。
    pub fn history_dir(&self) -> PathBuf {
        run_history::cache_dir(&self.root)
    }

    /// 把当前运行记录（最新在前）整体写回 `.cache/run_history.json`；失败只记日志、不影响主流程。
    pub fn persist_history(&mut self) {
        let dir = self.history_dir();
        if let Err(e) = run_history::save_from_entries(&dir, &self.history) {
            self.log(1, format!("保存运行记录失败（仅本次会话有效）: {e}"));
        }
    }

    /// 清空跨会话历史：内存记录 + `.cache/run_history.json` + 最近一次回测快照。
    pub fn clear_history_store(&mut self) {
        self.history.clear();
        self.hist_sel = 0;
        self.hist_filter = None;
        self.hist_seq = 1;
        self.hist_clear_confirm = false;
        let dir = self.history_dir();
        if let Err(e) = run_history::clear_all(&dir) {
            self.log(1, format!("清空运行记录文件失败: {e}"));
        }
        self.log(0, "已清空运行记录（含跨会话历史与最近回测快照）");
    }

    /// 截屏模式：等当前页签数据就绪后请求一次窗口截图，保存 PNG 并退出进程。
    fn shot_tick(&mut self, ctx: &egui::Context) {
        let Some(path) = self.shot.clone() else {
            return;
        };
        if self.busy
            || self.db_busy
            || self.ths.is_busy()
            || self.wq.is_busy()
            || self.paper.busy
            || self.kline.is_busy()
        {
            return;
        }
        if let Some(err) = &self.error {
            eprintln!("screenshot mode: task failed: {err}");
            std::process::exit(1);
        }
        let ready = match self.tab {
            0 => self.out.is_some(),
            1 => self.scr.is_some(),
            4 => self.out.is_some(),
            5 => self.wf.is_some(),
            6 => self.ths.ready_for_shot(),
            7 => self.wq.ready_for_shot(),
            8 => self.rt.ready_for_shot(),
            10 => self.paper.loaded && !self.paper.busy,
            11 => self.idt.ready_for_shot(),
            12 => self.calendar.ready_for_shot(),
            13 => self.daily.ready_for_shot(),
            14 => self.board.ready_for_shot(),
            15 => self.bscreen.ready_for_shot(),
            16 => self.kline.ready_for_shot(),
            17 => self.exec.loaded,
            18 => self.review.ready_for_shot(),
            19 => self.heatmap.ready_for_shot(),
            _ => {
                self.info.is_some()
                    && !self.db_busy
                    && (self.db_core.is_some()
                        || self.db_error.is_some()
                        || self.db_lock_notice.is_some())
            }
        };
        if !ready {
            return;
        }
        if self.shot_requested {
            // 截图回调在 egui 的读回线程执行；这里只做兜底超时，防止窗口隐藏等原因永不回调。
            let timed_out = self
                .shot_ready_since
                .map(|t| t.elapsed().as_secs() > 30)
                .unwrap_or(false);
            if timed_out {
                eprintln!("screenshot mode: timed out waiting for screenshot callback");
                std::process::exit(2);
            }
            // 截图回调在后台读回线程触发；这里按秒唤醒一次，保证兜底超时能被检查到。
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
            return;
        }
        if self.shot_ready_since.is_none() {
            self.shot_ready_since = Some(std::time::Instant::now());
        }
        self.shot_frames += 1;
        if self.shot_frames < 8 {
            ctx.request_repaint();
            return;
        }
        self.shot_requested = true;
        let dest = PathBuf::from(&path);
        ctx.request_screenshot(move |img| {
            let (w, h) = (img.resolution()[0], img.resolution()[1]);
            let mut buf = Vec::with_capacity(w * h * 4);
            for p in img.pixels().iter() {
                buf.extend_from_slice(&p.to_array());
            }
            let Some(im) = image::RgbaImage::from_raw(w as u32, h as u32, buf) else {
                eprintln!("screenshot mode: invalid image buffer {w}x{h}");
                std::process::exit(2);
            };
            if let Some(parent) = dest.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(e) = fs::create_dir_all(parent) {
                        eprintln!("screenshot mode: create dir failed: {e}");
                        std::process::exit(2);
                    }
                }
            }
            if let Err(e) = im.save(&dest) {
                eprintln!("screenshot mode: save failed {}: {e}", dest.display());
                std::process::exit(2);
            }
            println!("screenshot saved: {} ({w}x{h})", dest.display());
            std::process::exit(0);
        });
        ctx.request_repaint();
    }

    pub fn log(&mut self, level: u8, text: impl Into<String>) {
        self.logs.push(LogEntry {
            time: clock(),
            level,
            text: text.into(),
        });
        if self.logs.len() > 400 {
            let drop = self.logs.len() - 400;
            self.logs.drain(0..drop);
        }
    }

    pub fn start_info(&mut self) {
        if self.job_tx.send(Job::Info).is_err() {
            self.log(2, "后台线程已退出");
        }
    }

    pub fn start_bt(&mut self) {
        if self.busy {
            return;
        }
        self.error = None;
        // 问财池：在界面线程把池内代码解析进参数（后台线程只读参数，不再碰 WqState）。
        if self.bt.pool.is_empty() {
            self.bt.pool_codes.clear();
        } else {
            match self.wq.pool_codes(&self.bt.pool) {
                Some(codes) if !codes.is_empty() => self.bt.pool_codes = codes,
                Some(_) => {
                    self.error = Some(format!(
                        "问财选股池「{}」里没有识别到 A 股代码，请到「问财选股」页重新查询后再试",
                        self.bt.pool
                    ));
                    return;
                }
                None => {
                    self.error = Some(format!(
                        "找不到问财选股池「{}」（可能已被删除），请到「问财选股」页刷新选股池",
                        self.bt.pool
                    ));
                    return;
                }
            }
        }
        self.busy = true;
        self.status = "正在回测…".into();
        self.log(0, format!("提交回测任务 · {}", self.bt.strategy_disp_name()));
        if self.job_tx.send(Job::Bt(self.bt.clone())).is_err() {
            self.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    pub fn start_screen(&mut self) {
        if self.busy {
            return;
        }
        self.error = None;
        // 问财池：同 start_bt，在界面线程把池内代码解析进参数。
        if self.sc.pool.is_empty() {
            self.sc.pool_codes.clear();
        } else {
            match self.wq.pool_codes(&self.sc.pool) {
                Some(codes) if !codes.is_empty() => self.sc.pool_codes = codes,
                Some(_) => {
                    self.error = Some(format!(
                        "问财选股池「{}」里没有识别到 A 股代码，请到「问财选股」页重新查询后再试",
                        self.sc.pool
                    ));
                    return;
                }
                None => {
                    self.error = Some(format!(
                        "找不到问财选股池「{}」（可能已被删除），请到「问财选股」页刷新选股池",
                        self.sc.pool
                    ));
                    return;
                }
            }
        }
        self.busy = true;
        self.status = "正在扫描全市场…".into();
        self.log(0, format!("提交选股任务 · {}", self.sc.strategy_disp_name()));
        if self.job_tx.send(Job::Screen(self.sc.clone())).is_err() {
            self.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    /// 滚动验证：检查数据是否推进（有新交易日/新标的则生成新账本版本），
    /// 数据未变时只重读现有账本，不改写历史预测与评分。
    pub fn start_wf(&mut self) {
        if self.busy {
            return;
        }
        if self.wf_auto_rx.is_some() {
            self.log(0, "启动自动检查正在推进预测账本，请稍候…");
            return;
        }
        self.error = None;
        self.busy = true;
        self.wf_auto_checked = true;
        self.status = "正在推进预测账本（选择参数 → 预测 → 验证）…".into();
        self.log(0, "提交滚动验证任务 · 检查数据更新并推进预测账本");
        if self.job_tx.send(Job::WalkForward).is_err() {
            self.busy = false;
            self.error = Some("后台线程已退出".into());
        }
    }

    /// 启动时后台自动检查并推进预测账本（独立线程；不设 busy、不切页面、失败只记日志）。
    pub fn start_wf_auto(&mut self, ctx: &egui::Context) {
        if self.wf_auto_rx.is_some() || self.root.trim().is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel::<Result<WfOutcome, String>>();
        let root = self.root.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = crate::params::walkforward_auto(&root);
            let _ = tx.send(res);
            ctx.request_repaint();
        });
        self.wf_auto_rx = Some(rx);
        self.wf_auto_checked = true;
        self.log(
            0,
            "启动自动检查：数据有新交易日时后台推进预测账本（不阻塞界面、不改写历史）",
        );
    }

    pub fn start_db_refresh(&mut self) {
        if self.db_busy {
            return;
        }
        self.db_busy = true;
        self.db_error = None;
        self.db_progress = "正在读取分片库状态…".into();
        if self.job_tx.send(Job::DbRefresh).is_err() {
            self.db_busy = false;
            self.db_error = Some("后台线程已退出".into());
        }
    }

    pub fn start_db_sync(&mut self, all: bool) {
        if self.db_busy {
            return;
        }
        self.db_busy = true;
        self.db_error = None;
        self.db_progress = if all {
            "准备同步全部数据…".into()
        } else {
            "准备同步核心数据…".into()
        };
        self.log(
            0,
            if all {
                "提交数据库缓存任务 · 同步全部数据"
            } else {
                "提交数据库缓存任务 · 同步核心数据"
            },
        );
        if self.job_tx.send(Job::DbSync { all }).is_err() {
            self.db_busy = false;
            self.db_error = Some("后台线程已退出".into());
        }
    }

    pub fn start_db_auto_core(&mut self) {
        if self.db_busy {
            return;
        }
        self.db_busy = true;
        self.db_error = None;
        self.db_progress = "正在检查核心数据缓存…".into();
        if self.job_tx.send(Job::DbAutoCore).is_err() {
            self.db_busy = false;
            self.db_error = Some("后台线程已退出".into());
        }
    }

    /// 数据库被其它进程占用时的后台重试：每 2s 只读探测一次，锁释放后：
    /// - `range = Some((start, end, index_codes))`：重新从数据库载入并重建快照（切回数据库）；
    /// - `range = None`：仅通知界面重新读取数据库状态。
    /// 最长等待约 5 分钟；期间不抢写锁、不阻塞界面。
    pub fn start_db_retry(
        &mut self,
        ctx: &egui::Context,
        range: Option<(Date, Date, Vec<String>)>,
    ) {
        if self.db_retry_rx.is_some() {
            if range.is_some() {
                self.db_retry_pending_range = range;
            }
            return;
        }
        if self.root.trim().is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel::<Result<DbRetryDone, String>>();
        let root = self.root.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let store = Store::new(&root);
            let db_path = qdata::db::default_db_path();
            let mut waited_secs: u64 = 0;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                waited_secs += 2;
                match qdata::db::Db::open_readonly(&db_path) {
                    Ok(db) => {
                        drop(db); // 立即释放只读连接，让后续载入/同步自行打开
                        match &range {
                            Some((s, e, codes)) => {
                                let t0 = std::time::Instant::now();
                                match qengine::MarketData::load_snapshot_or_db(&store, *s, *e, codes)
                                {
                                    Ok(_) => {
                                        let _ = tx.send(Ok(DbRetryDone {
                                        kind: 1,
                                        secs: t0.elapsed().as_secs_f64(),
                                        }));
                                        ctx.request_repaint();
                                        return;
                                    }
                                    Err(err) if qdata::db::is_lock_err(&err) => {
                                        // 探测后被其它进程抢先占锁：继续等待下一轮
                                        if waited_secs >= 300 {
                                            let _ = tx.send(Err(format!(
                                                "等待数据库释放超时（约 {waited_secs}s）: {err:#}"
                                            )));
                                            ctx.request_repaint();
                                            return;
                                        }
                                    }
                                    Err(err) => {
                                        let _ = tx.send(Err(format!(
                                            "数据库已可用，但重新载入失败: {err:#}"
                                        )));
                                        ctx.request_repaint();
                                        return;
                                    }
                                }
                            }
                            None => {
                                let _ = tx.send(Ok(DbRetryDone {
                                    kind: 0,
                                    secs: 0.0,
                                }));
                                ctx.request_repaint();
                                return;
                            }
                        }
                    }
                    Err(e) if qdata::db::is_lock_err(&e) => {
                        if waited_secs >= 300 {
                            let _ = tx.send(Err(format!(
                                "等待数据库释放超时（约 {waited_secs}s）: {e:#}"
                            )));
                            ctx.request_repaint();
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("后台重试打开数据库失败: {e:#}")));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
        });
        self.db_retry_rx = Some(rx);
    }

    /// 操作返回的错误若属于数据库锁竞争：转为非红色提示 + 后台重试，返回 true；
    /// 非锁错误返回 false，由调用方走原有红色错误提示。
    pub(crate) fn note_lock_conflict(
        &mut self,
        ctx: &egui::Context,
        what: &str,
        err: &str,
    ) -> bool {
        if !qdata::db::is_lock_err_text(err) {
            return false;
        }
        self.error = None;
        self.status = format!("{what}等待数据库释放");
        self.db_lock_notice = Some(format!(
            "数据库正被其他任务占用，{what}暂未执行；正在后台重试，数据库释放后可重新运行"
        ));
        self.log(
            1,
            format!("{what}：数据库正被其他任务占用（{err}）；后台自动重试中"),
        );
        self.start_db_retry(ctx, None);
        true
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let retry_res = self.db_retry_rx.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(r) => Some(Some(r)),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
        });
        if let Some(res_opt) = retry_res {
            self.db_retry_rx = None;
            match res_opt {
                Some(Ok(done)) => {
                    if done.kind == 0 {
                        if let Some(range) = self.db_retry_pending_range.take() {
                            self.log(0, "数据库已释放占用，重新从数据库载入并重建快照");
                            self.start_db_retry(ctx, Some(range));
                        } else if let Some(all) = self.db_pending_sync.take() {
                            self.log(0, "数据库已释放占用，补做未完成的同步");
                            self.start_db_sync(all);
                        } else {
                            self.log(0, "数据库已释放占用，重新读取缓存状态");
                            self.start_db_auto_core();
                        }
                    } else {
                        self.db_lock_notice = None;
                        self.db_retry_pending_range = None;
                        self.db_message = "数据库已恢复，正在刷新状态…".into();
                        self.log(
                            0,
                            format!(
                                "数据库已恢复：后台重试成功并切回数据库（重建快照 {:.2}s）；后续载入优先使用快照/数据库",
                                done.secs
                            ),
                        );
                        self.start_db_auto_core();
                    }
                }
                Some(Err(e)) => {
                    self.log(
                        1,
                        format!("数据库后台重试停止：{e}；可点击提示条「重试数据库」"),
                    );
                }
                None => {}
            }
        }
        let wf_auto_res = self.wf_auto_rx.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(r) => Some(Some(r)),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
        });
        if let Some(res_opt) = wf_auto_res {
            self.wf_auto_rx = None;
            if let Some(res) = res_opt {
                match res {
                    Ok(o) => {
                        for (l, t) in &o.logs {
                            self.log(*l, t.clone());
                        }
                        self.log(
                            0,
                            format!(
                                "自动推进预测账本完成 · 账本 v{} · {}（后台静默更新，不切换页面）",
                                o.version,
                                if o.changed {
                                    "新版本（数据已推进）"
                                } else {
                                    "数据未推进，历史未改写"
                                }
                            ),
                        );
                        self.wf = Some(o);
                    }
                    Err(e) => {
                        self.log(
                            1,
                            format!("自动推进预测账本失败（已降级，可到滚动验证页手动重试）：{e}"),
                        );
                    }
                }
            }
        }
        while let Ok(msg) = self.msg_rx.try_recv() {
            match msg {
                Msg::Bt(res) => {
                    self.busy = false;
                    match res {
                        Ok(o) => {
                            let logs = o.logs.clone();
                            for (l, t) in logs {
                                self.log(l, t);
                            }
                            if o.lock_fallback {
                                self.db_lock_notice = Some(
                                    "数据库正被其他任务占用，本次已回退 Parquet 直读（数据为最新本地数据）；正在后台重试并切回数据库…"
                                        .into(),
                                );
                                if let Some(range) = o.retry_range.clone() {
                                    self.start_db_retry(ctx, Some(range));
                                }
                            }
                            self.status = format!("回测完成 · {}", o.label);
                            self.error = None;
                            let id = self.hist_seq;
                            self.hist_seq += 1;
                            let (_, now_time) = run_history::now_local_datetime();
                            let saved = run_history::saved_from_bt(&o, &self.latest_date);
                            // 先落盘最近一次回测快照（供下次启动参数一致时直接恢复展示，无需重算）。
                            if let Err(e) = run_history::save_last_backtest(
                                &self.history_dir(),
                                &now_time,
                                &self.bt,
                                &o,
                            ) {
                                self.log(1, format!("保存最近回测快照失败（不影响本次结果）: {e}"));
                            }
                            self.history.insert(
                                0,
                                HistEntry {
                                    id,
                                    kind: 0,
                                    label: o.label.clone(),
                                    detail: format!(
                                        "{} 只标的 · {} 个交易日 · {} → {}",
                                        o.n_symbols,
                                        o.n_days,
                                        format_date(o.start),
                                        format_date(o.end)
                                    ),
                                    metric: format!(
                                        "收益 {} · 回撤 {} · 夏普 {}",
                                        fmt_pct(o.metrics.total_return),
                                        fmt_pct_plain(o.metrics.max_drawdown),
                                        fmt_num(o.metrics.sharpe, 2)
                                    ),
                                    short: format!("收益 {}", fmt_pct(o.metrics.total_return)),
                                    time: now_time,
                                    secs: o.bt_secs,
                                    out: Some(Arc::new(o.clone())),
                                    bt: Some(self.bt.clone()),
                                    sc: None,
                                    saved: Some(saved),
                                },
                            );
                            if self.history.len() > run_history::MAX_HISTORY {
                                self.history.truncate(run_history::MAX_HISTORY);
                            }
                            self.persist_history();
                            self.hist_sel = 0;
                            self.out = Some(o);
                            self.symbol_sel = 0;
                            if self.shot.is_some() {
                                self.tab = self.shot_tab;
                                self.report_tab = self.shot_report_tab;
                            } else {
                                self.report_tab = 0;
                                self.tab = 0;
                            }
                        }
                        Err(e) => {
                            if !self.note_lock_conflict(ctx, "回测", &e) {
                                self.log(2, format!("回测失败: {e}"));
                                self.status = "回测失败".into();
                                self.error = Some(e);
                            }
                        }
                    }
                }
                Msg::Screen(res) => {
                    self.busy = false;
                    match res {
                        Ok(o) => {
                            let logs = o.logs.clone();
                            for (l, t) in logs {
                                self.log(l, t);
                            }
                            if o.lock_fallback {
                                self.db_lock_notice = Some(
                                    "数据库正被其他任务占用，本次已回退 Parquet 直读（数据为最新本地数据）；正在后台重试并切回数据库…"
                                        .into(),
                                );
                                if let Some(range) = o.retry_range.clone() {
                                    self.start_db_retry(ctx, Some(range));
                                }
                            }
                            self.status = format!("选股完成 · {}", o.label);
                            self.error = None;
                            let id = self.hist_seq;
                            self.hist_seq += 1;
                            let top_sym = o
                                .rows
                                .first()
                                .map(|r| r.symbol.clone())
                                .unwrap_or_else(|| "-".into());
                            let (_, now_time) = run_history::now_local_datetime();
                            let saved = run_history::saved_from_screen(&o, &self.latest_date);
                            self.history.insert(
                                0,
                                HistEntry {
                                    id,
                                    kind: 1,
                                    label: o.label.clone(),
                                    detail: format!(
                                        "入选 {} 只 · 选股日 {} · 首位 {}",
                                        o.rows.len(),
                                        format_date(o.date),
                                        top_sym
                                    ),
                                    metric: format!(
                                        "耗时 {:.2}s{}",
                                        o.secs,
                                        if o.cached { "（缓存）" } else { "" }
                                    ),
                                    short: format!("入选 {} 只", o.rows.len()),
                                    time: now_time,
                                    secs: o.secs,
                                    out: None,
                                    bt: None,
                                    sc: Some(self.sc.clone()),
                                    saved: Some(saved),
                                },
                            );
                            if self.history.len() > run_history::MAX_HISTORY {
                                self.history.truncate(run_history::MAX_HISTORY);
                            }
                            self.persist_history();
                            self.hist_sel = 0;
                            self.scr = Some(o);
                        }
                        Err(e) => {
                            if !self.note_lock_conflict(ctx, "选股", &e) {
                                self.log(2, format!("选股失败: {e}"));
                                self.status = "选股失败".into();
                                self.error = Some(e);
                            }
                        }
                    }
                }
                Msg::Info(info) => {
                    for (l, t) in &info.logs {
                        self.log(*l, t.clone());
                    }
                    if let Some(d) = info.last_day {
                        self.latest_date = format_date(d);
                    }
                    if let Some(err) = &info.error {
                        self.log(2, format!("数据体检: {err}"));
                    }
                    self.info = Some(info);
                }
                Msg::WalkForward(res) => {
                    self.busy = false;
                    match res {
                        Ok(o) => {
                            for (l, t) in &o.logs {
                                self.log(*l, t.clone());
                            }
                            self.status = format!(
                                "滚动验证完成 · 账本 v{}{} · 预测 {} 条（已结算 {} / 待验证 {}）· 用时 {:.2}s",
                                o.version,
                                if o.changed { "（新版本）" } else { "（数据未推进）" },
                                o.ledger.summary.n_predictions,
                                o.ledger.summary.n_settled,
                                o.ledger.summary.n_pending,
                                o.secs
                            );
                            self.error = None;
                            self.wf = Some(o);
                            if self.shot.is_some() {
                                self.tab = self.shot_tab;
                            } else {
                                self.tab = 5;
                            }
                        }
                        Err(e) => {
                            if !self.note_lock_conflict(ctx, "滚动验证", &e) {
                                self.log(2, format!("滚动验证失败: {e}"));
                                self.status = "滚动验证失败".into();
                                self.error = Some(e);
                            }
                        }
                    }
                }
                Msg::DbProgress(text) => {
                    self.db_progress = text;
                }
                Msg::Db(res) => {
                    self.db_busy = false;
                    match res {
                        Ok(o) => {
                            if o.lock_busy {
                                // 数据库被其它任务占用：非红色提示 + 后台重试（不当作失败）。
                                self.db_error = None;
                                self.db_message = o.message.clone();
                                self.db_lock_notice = Some(o.message.clone());
                                if let Some(all) = o.lock_retry_sync {
                                    self.db_pending_sync = Some(all);
                                }
                                self.log(0, format!("数据库缓存 · {}", o.message));
                                self.start_db_retry(ctx, None);
                            } else {
                                self.db_core = o.core;
                                self.db_all = o.all;
                                self.db_shards = o.shards;
                                self.db_message = o.message.clone();
                                self.db_error = None;
                                self.db_lock_notice = None;
                                self.log(0, format!("数据库缓存 · {}", o.message));
                                // 真正的数据同步完成后：自动模式下标记待检查虚拟资金池（启动/只读刷新不重复触发）。
                                if self.paper.auto && o.synced {
                                    self.paper.auto_pending = true;
                                }
                            }
                        }
                        Err(e) => {
                            if !self.note_lock_conflict(ctx, "数据库缓存操作", &e) {
                                self.log(2, format!("数据库缓存失败: {e}"));
                                self.db_error = Some(e);
                                self.db_message = "操作失败".into();
                            } else {
                                self.db_message = "数据库被占用，等待重试".into();
                            }
                        }
                    }
                }
                Msg::Paper(res) => {
                    self.apply_paper_outcome(ctx, res);
                }
            }
        }
        if self.paper.auto_pending && !self.paper.busy && self.paper.auto {
            self.paper.auto_pending = false;
            self.start_paper_auto(qpaper::daily::TRIGGER_DATA_SYNC);
        }
        self.ths.poll();
        self.wq.poll();
        self.rt.poll();
        self.idt.poll();
    }

    /// 实时页「策略信号」：最近一次回测的净持仓 + 最近一次选股的候选行。
    fn rt_signals(&self) -> Vec<crate::rt::SignalRow> {
        let mut rows = Vec::new();
        if let Some(o) = &self.out {
            let mut pos: std::collections::BTreeMap<String, (i64, f64, qcore::Date)> =
                std::collections::BTreeMap::new();
            for t in &o.trades {
                let e = pos
                    .entry(t.symbol.clone())
                    .or_insert((0, t.price, t.date));
                if t.buy {
                    e.0 += t.qty;
                } else {
                    e.0 -= t.qty;
                }
                e.1 = t.price;
                e.2 = t.date;
            }
            for (sym, (qty, price, date)) in pos.into_iter().filter(|(_, (q, _, _))| *q > 0) {
                rows.push(crate::rt::SignalRow {
                    code: sym,
                    label: format!("持仓 · {}", o.label),
                    detail: format!(
                        "{} 股 · 最近成交价 {:.2} · 截至 {}",
                        qty,
                        price,
                        format_date(date)
                    ),
                });
            }
        }
        if let Some(s) = &self.scr {
            for r in s.rows.iter().take(10) {
                rows.push(crate::rt::SignalRow {
                    code: r.symbol.clone(),
                    label: format!("选股 #{}", r.rank),
                    detail: format!(
                        "收盘 {:.2} · 权重 {:.1}% · 20日涨跌 {:+.2}%",
                        r.close,
                        r.weight * 100.0,
                        r.ret * 100.0
                    ),
                });
            }
        }
        rows
    }

    // ==================== 导出 ====================

    pub fn export_result(&mut self) {
        let Some(o) = self.out.as_ref() else {
            return;
        };
        let dir = qcore::resolve_output_dir("backtest_results")
            .join(format!("{}_{}", sanitize(&o.label), stamp()));
        if let Err(e) = fs::create_dir_all(&dir) {
            self.log(2, format!("创建导出目录失败: {e}"));
            return;
        }

        // 交易记录
        let mut trades = String::from("\u{feff}交易日期,证券代码,方向,成交价格,成交数量,成交金额,手续费\n");
        for t in &o.trades {
            trades.push_str(&format!(
                "{},{},{},{:.3},{},{:.2},{:.2}\n",
                date_dash(t.date),
                t.symbol,
                if t.buy { "买入" } else { "卖出" },
                t.price,
                t.qty,
                t.amount,
                t.fee
            ));
        }
        // 每日收益
        let an = &o.analytics;
        let base = o.equity.first().copied().filter(|v| *v > 0.0).unwrap_or(1.0);
        let mut daily = String::from("\u{feff}日期,总资产,净值,当日盈亏,日收益率%,回撤%,沪深300净值\n");
        for i in 0..o.dates.len() {
            daily.push_str(&format!(
                "{},{:.2},{:.6},{:.2},{:.4},{:.4},{}\n",
                date_dash(o.dates[i]),
                o.equity[i],
                o.equity[i] / base,
                an.daily_pnl[i],
                an.daily_ret[i] * 100.0,
                an.drawdown[i] * 100.0,
                if an.bench_nav[i].is_finite() {
                    format!("{:.6}", an.bench_nav[i])
                } else {
                    "-".into()
                }
            ));
        }
        // 绩效摘要
        let m = &o.metrics;
        let pf = if an.profit_factor.is_infinite() {
            "∞".to_string()
        } else {
            format!("{:.2}", an.profit_factor)
        };
        let summary = format!(
            "策略名称: {}\n回测区间: {} ~ {}\n交易日数: {}\n初始资金: {:.2}\n最终资金: {:.2}\n总收益率: {:.2}%\n年化收益率: {:.2}%\n基准收益率: {:.2}%\n基准年化收益率: {:.2}%\n超额收益: {:.2}%\n最大回撤: {:.2}%\n夏普比率: {:.3}\n索提诺比率: {:.3}\n卡玛比率: {:.3}\n阿尔法: {:.4}%\n贝塔: {:.4}\n胜率: {:.2}%\n盈亏比: {}\n往返交易笔数: {}\n最大连续盈利(天): {}\n最大连续亏损(天): {}\n最大单笔盈利: {:.2}\n最大单笔亏损: {:.2}\n年化波动率: {:.2}%\n总手续费: {:.2}\n换手率: {:.2}\n成交笔数: {}\n费率: 佣金{:.2}‱ 最低{}元 印花税{:.3}‰ 滑点{}bp\n",
            o.label,
            date_dash(o.start),
            date_dash(o.end),
            o.n_days,
            o.initial_cash,
            m.final_equity,
            m.total_return * 100.0,
            m.cagr * 100.0,
            an.bench_total * 100.0,
            an.bench_cagr * 100.0,
            an.excess * 100.0,
            m.max_drawdown * 100.0,
            m.sharpe,
            an.sortino,
            m.calmar,
            an.alpha * 100.0,
            an.beta,
            an.win_rate * 100.0,
            pf,
            an.n_round_trips,
            an.max_win_streak,
            an.max_loss_streak,
            an.best_trade,
            an.worst_trade,
            m.ann_vol * 100.0,
            m.total_fees,
            m.turnover,
            m.n_trades,
            o.commission_rate * 10_000.0,
            "5",
            o.stamp_duty_rate * 1_000.0,
            o.slippage_bps
        );

        let mut ok = true;
        for (name, body) in [
            ("trades.csv", trades),
            ("daily.csv", daily),
            ("summary.txt", summary),
        ] {
            if let Err(e) = fs::write(dir.join(name), body) {
                self.log(2, format!("写入 {name} 失败: {e}"));
                ok = false;
            }
        }
        if ok {
            let p = dir.display().to_string();
            self.log(1, format!("已导出回测结果到 {}", p));
            self.status = format!("已导出回测结果到 {p}");
            self.last_export = Some(p);
        }
    }

    pub fn export_screen(&mut self) {
        let Some(o) = self.scr.as_ref() else {
            return;
        };
        let dir = qcore::resolve_output_dir("stock_screen");
        if let Err(e) = fs::create_dir_all(&dir) {
            self.log(2, format!("创建导出目录失败: {e}"));
            return;
        }
        let file = dir.join(format!("{}_{}.csv", format_date(o.date), stamp()));
        let mut s = String::from("\u{feff}排名,证券代码,目标权重%,最新收盘,回看涨跌%,20日均额,总市值\n");
        for r in &o.rows {
            s.push_str(&format!(
                "{},{},{:.2},{:.2},{:.2},{:.2},{:.2}\n",
                r.rank,
                r.symbol,
                r.weight * 100.0,
                r.close,
                r.ret * 100.0,
                r.amount,
                r.mv
            ));
        }
        match fs::write(&file, s) {
            Ok(_) => {
                let p = file.display().to_string();
                self.log(1, format!("已导出选股结果到 {}", p));
                self.status = format!("已导出选股结果到 {p}");
            }
            Err(e) => self.log(2, format!("写入选股结果失败: {e}")),
        }
    }

    // ==================== 左栏：功能导航 ====================

    /// 左栏导航：底部固定数据目录信息；上方品牌区 + 功能项。
    fn nav_panel(&mut self, ui: &mut egui::Ui) {
        // 底部：数据目录（固定，不随导航项滚动）
        egui::Panel::bottom("nav_foot")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(14, 7)),
            )
            .show(ui, |ui| {
                hairline(ui);
                ui.add_space(5.0);
                let summary = match &self.info {
                    Some(i) => format!(
                        "{} 只 · {} 日 · {}–{}",
                        i.n_securities,
                        i.n_days,
                        i.years.first().copied().unwrap_or(0),
                        i.years.last().copied().unwrap_or(0)
                    ),
                    None => "数据目录读取中…".to_string(),
                };
                ui.label(RichText::new(summary).size(FS_MICRO).color(MUTED));
                ui.add_space(2.0);
                ui.add(egui::Label::new(mono(&self.root, 10.0, FAINT)).truncate())
                    .on_hover_text(self.root.clone());
            });

        // 品牌区：深绿圆角方块 RQ + 产品名 + 副标题
        egui::Frame::new()
            .inner_margin(Margin {
                left: 14,
                right: 14,
                top: 14,
                bottom: 12,
            })
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 9.0;
                    let (r, p) = ui.allocate_painter(Vec2::new(32.0, 32.0), Sense::hover());
                    p.rect_filled(r.rect, CornerRadius::same(8), ACCENT);
                    p.text(
                        r.rect.center(),
                        Align2::CENTER_CENTER,
                        "RQ",
                        FontId::monospace(12.5),
                        INK,
                    );
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new("RustQuant").size(14.0).strong().color(TEXT));
                        ui.label(RichText::new("实验笔记本").size(FS_MICRO).color(FAINT));
                    });
                });
            });
        hairline(ui);
        ui.add_space(7.0);

        // 徽标：数据管理显示最新日期（MM-DD），运行记录显示条数
        let date_badge = if self.latest_date.len() >= 10 {
            Some(self.latest_date[5..10].to_string())
        } else {
            None
        };
        let hist_badge = if self.history.is_empty() {
            None
        } else {
            Some(self.history.len().to_string())
        };
        let paper_badge = if self.paper.summaries.is_empty() {
            None
        } else {
            Some(self.paper.summaries.len().to_string())
        };
        let wf_badge = self.wf.as_ref().map(|o| format!("v{}", o.version));
        // 按工作流分组，顺序即用户实际使用路径；每个页签只出现一次（修复「实盘执行助手」重复绑定到 K 线页的问题）。
        let groups: [(&str, Vec<(usize, NavIcon, &str, Option<String>)>); 5] = [
            (
                "研究",
                vec![
                    (0usize, NavIcon::Backtest, "回测工作台", None),
                    (1, NavIcon::Screen, "选股扫描", None),
                    (15, NavIcon::Factor, "多因子/转债", self.bscreen.nav_badge()),
                    (16, NavIcon::Factor, "个股 K 线", self.kline.nav_badge()),
                    (3, NavIcon::Library, "策略库", Some(STRATEGIES.len().to_string())),
                    (5, NavIcon::Forecast, "滚动验证", wf_badge),
                ],
            ),
            (
                "数据",
                vec![
                    (2usize, NavIcon::Data, "数据管理", date_badge),
                    (12, NavIcon::Calendar, "日历", self.calendar.nav_badge()),
                    (13, NavIcon::Daily, "每日总结", self.daily.nav_badge()),
                    (18, NavIcon::Daily, "盘后复盘", self.review.nav_badge()),
                ],
            ),
            (
                "交易",
                vec![
                    (10usize, NavIcon::Wallet, "虚拟资金池", paper_badge),
                    (17, NavIcon::Wallet, "实盘执行助手", None),
                    (4, NavIcon::History, "运行记录", hist_badge),
                ],
            ),
            (
                "行情与连接",
                vec![
                    (19usize, NavIcon::Realtime, "市场热力图", None),
                    (8usize, NavIcon::Realtime, "实时行情", self.rt.nav_badge()),
                    (14, NavIcon::Realtime, "实时盘面", self.board.nav_badge()),
                    (11, NavIcon::Forecast, "盘中预测", self.idt.nav_badge()),
                    (6, NavIcon::Link, "同花顺连接", self.ths.nav_badge()),
                    (7, NavIcon::Screen, "问财选股", self.wq.nav_badge()),
                ],
            ),
            ("系统", vec![(9usize, NavIcon::Settings, "设置", None)]),
        ];
        // 导航项放进可滚动区域：窗口较矮（或页面增多）时不会溢出覆盖底部固定的数据目录信息。
        egui::ScrollArea::vertical()
            .id_salt("nav_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 关闭默认 8px 项间距，只保留下面显式的 2px，保证 19 项在默认窗口内全部可见。
                ui.spacing_mut().item_spacing.y = 0.0;
                for (gi, (group, items)) in groups.iter().enumerate() {
                    if gi > 0 {
                        ui.add_space(3.0);
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        ui.label(mono(*group, FS_MICRO, FAINT));
                    });
                    ui.add_space(1.0);
                    for (idx, icon, name, badge) in items {
                        if nav_item(ui, *icon, name, self.tab == *idx, badge.as_deref()) {
                            self.tab = *idx;
                        }
                        ui.add_space(2.0);
                    }
                }
            });
    }

    // ==================== 顶栏：面包屑 + 数据截至 + 主行动按钮 ====================

    /// 顶栏：左面包屑（页面名 / 摘要），右「A股行情截至」胶囊 + 深绿主行动按钮。
    fn topbar(&mut self, ui: &mut egui::Ui) {
        let (name, summary) = match self.tab {
            0 => (
                "回测工作台",
                match self.out.as_ref() {
                    Some(o) => format!(
                        "{} · {} → {}",
                        o.strategy_disp,
                        format_date(o.start),
                        format_date(o.end)
                    ),
                    None => "配置策略与参数，开始一次回测".to_string(),
                },
            ),
            1 => (
                "选股扫描",
                match self.scr.as_ref() {
                    Some(o) => format!("{} · 选股日 {}", o.label, format_date(o.date)),
                    None => "按策略打分筛选全市场".to_string(),
                },
            ),
            2 => ("数据管理", "本地行情数据体检".to_string()),
            3 => ("策略库", "内置策略模型与因子说明".to_string()),
            4 => (
                "运行记录",
                format!("{} 条实验记录 · 跨会话保存", self.history.len()),
            ),
            5 => (
                "滚动验证",
                match self.wf.as_ref() {
                    Some(o) => format!(
                        "账本 v{} · 样本外 {} ~ {} · 每折用当时已知信息选参数，再用未见过的后续行情验证",
                        o.version,
                        o.ledger.summary.oos_start.clone().unwrap_or_else(|| "-".into()),
                        o.ledger.summary.oos_end.clone().unwrap_or_else(|| "-".into())
                    ),
                    None => "预测 → 验证 → 改进：滚动样本外验证".to_string(),
                },
            ),
            6 => ("同花顺连接", self.ths.topbar_summary()),
            7 => ("问财选股", self.wq.topbar_summary()),
            8 => ("实时行情", self.rt.topbar_summary()),
            10 => (
                "虚拟资金池",
                match self.paper.detail.as_ref() {
                    Some(d) => format!(
                        "{} · {} · 总资产 {} · 收益 {}",
                        d.summary.pool.pool_id,
                        d.summary.pool.config.name,
                        fmt_money(d.summary.total_equity),
                        fmt_pct(d.summary.total_return)
                    ),
                    None => "每个策略独立资金 · 自动虚拟交易 · 只追加账本".to_string(),
                },
            ),
            11 => ("盘中预测", self.idt.topbar_summary()),
            12 => ("日历", self.calendar.topbar_summary()),
            13 => ("每日总结", self.daily.topbar_summary()),
            14 => ("实时盘面", self.board.topbar_summary()),
            15 => ("多因子与可转债", self.bscreen.topbar_summary()),
            16 => ("个股 K 线", self.kline.topbar_summary()),
            17 => (
                "实盘执行助手",
                match self.exec.plan.as_ref() {
                    Some(p) => format!(
                        "ETF 三资产 510300/513100/518880 · ETF 行情截至 {}（独立于 A 股行情库）· 预估费用 {}",
                        p.asof,
                        fmt_money(p.est_fee)
                    ),
                    None => "1 万元 ETF 三资产再平衡：调仓清单、费用与年度提醒".to_string(),
                },
            ),
            18 => ("盘后复盘", self.review.topbar_summary()),
            19 => ("市场热力图", self.heatmap.topbar_summary()),
            _ => ("设置", "外观、数据目录与命令行参数".to_string()),
        };
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 46.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.label(RichText::new(name).size(13.5).strong().color(TEXT));
                ui.label(RichText::new(" / ").size(FS_BODY).color(FAINT));
                ui.label(RichText::new(summary).size(FS_SMALL).color(MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    match self.tab {
                        0 => {
                            if primary_button_sized(ui, "开始回测", !self.busy, 96.0, 30.0) {
                                self.start_bt();
                            }
                        }
                        1 => {
                            if primary_button_sized(ui, "开始扫描", !self.busy, 96.0, 30.0) {
                                self.start_screen();
                            }
                        }
                        4 => {
                            if primary_button_sized(ui, "＋新建回测", !self.busy, 104.0, 30.0) {
                                self.tab = 0;
                            }
                        }
                        5 => {
                            if primary_button_sized(ui, "检查新数据", !self.busy, 104.0, 30.0) {
                                self.start_wf();
                            }
                        }
                        6 => {
                            let busy = self.ths.is_busy();
                            if primary_button_sized(ui, "连接测试", !busy, 96.0, 30.0) {
                                self.ths.start_test();
                            }
                        }
                        7 => {
                            let busy = self.wq.is_busy();
                            if primary_button_sized(ui, "查询", !busy, 96.0, 30.0) {
                                self.wq.start_query();
                            }
                        }
                        8 => {
                            let running = self.rt.running;
                            let label = if running { "暂停采集" } else { "开始采集" };
                            if primary_button_sized(ui, label, true, 96.0, 30.0) {
                                if running {
                                    self.rt.stop();
                                } else {
                                    self.rt.start();
                                }
                            }
                        }
                        10 => {
                            if primary_button_sized(ui, "立即执行调仓", !self.paper.busy, 104.0, 30.0) {
                                self.start_paper_run(None);
                            }
                        }
                        11 => {
                            let busy = self.idt.busy.is_some();
                            let label = if self.idt.unavailable {
                                "重新检测"
                            } else {
                                "刷新预测"
                            };
                            if primary_button_sized(ui, label, !busy, 96.0, 30.0) {
                                self.idt.refresh(&self.root);
                            }
                        }
                        15 => {
                            if primary_button_sized(
                                ui,
                                "重新运行",
                                !self.bscreen.is_busy(),
                                96.0,
                                30.0,
                            ) {
                                let root = self.root.clone();
                                let sub = self.bscreen.sub;
                                self.bscreen.start(&root, sub);
                            }
                        }
                        17 => {
                            if primary_button_sized(ui, "重新计算", true, 96.0, 30.0) {
                                self.exec.recompute();
                            }
                        }
                        18 => {
                            if primary_button_sized(
                                ui,
                                "一键刷新",
                                !self.review.is_loading(),
                                96.0,
                                30.0,
                            ) {
                                self.review.refresh();
                            }
                        }
                        _ => {}
                    }
                    ui.add_space(6.0);
                    let latest = if self.latest_date.is_empty() {
                        "-"
                    } else {
                        self.latest_date.as_str()
                    };
                    let _ = pill_info_resp(ui, "A股行情截至", latest).on_hover_text(
                        "A股本地分片库中股票/指数日线的最新交易日。\n每日总结、盘后复盘是盘后生成的文档（按报告日期标注）；\n实盘执行助手使用独立的 ETF 日线库，日期在页内单独标注。",
                    );
                });
            },
        );
    }

    // ==================== 设置页：最近运行日志块 ====================

    /// 运行日志不再单独占栏：放在「设置」页的「最近运行日志」卡片里。
    pub fn logs_block(&mut self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_title(ui, "最近运行日志");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ghost_button(ui, "清空") {
                        self.logs.clear();
                    }
                    ui.label(mono(format!("{} 条", self.logs.len()), FS_MICRO, FAINT));
                });
            });
            ui.add_space(8.0);
            // 终端面板：沉到底色的输出区 + 等宽时间戳 + 分级标签 + 错误行红底
            egui::Frame::new()
                .fill(BG)
                .corner_radius(R_CTRL)
                .stroke(Stroke::new(1.0, BORDER))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt("log_scroll")
                        .stick_to_bottom(true)
                        .max_height(220.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if self.logs.is_empty() {
                                ui.label(mono("暂无日志", FS_SMALL, FAINT));
                            }
                            for e in &self.logs {
                                let (tag, color) = match e.level {
                                    0 => ("INFO", CURVE),
                                    1 => ("DONE", DOWN),
                                    _ => ("ERR", UP),
                                };
                                let err = e.level >= 2;
                                let row = |ui: &mut egui::Ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.label(mono(&e.time, FS_MICRO, FAINT));
                                        ui.label(mono(tag, FS_MICRO, color).strong());
                                    });
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&e.text)
                                                .size(FS_SMALL)
                                                .color(if err { UP } else { TEXT }),
                                        )
                                        .wrap(),
                                    );
                                };
                                if err {
                                    egui::Frame::new()
                                        .fill(tint(UP, 16))
                                        .corner_radius(R_CTRL)
                                        .inner_margin(Margin::symmetric(6, 4))
                                        .show(ui, row);
                                } else {
                                    row(ui);
                                }
                                ui.add_space(6.0);
                            }
                        });
                });
        });
    }

    // ==================== 页面内横向参数条 ====================

    /// 回测工作台：横向参数条（三行），主操作按钮与字段同排。
    fn bt_params_strip(&mut self, ui: &mut egui::Ui) {
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);

            // 第一行：策略模型 + 核心参数 + 恢复默认 / 开始回测
            ui.horizontal(|ui| {
                pfield(ui, "策略模型", 176.0, |ui| {
                    egui::ComboBox::from_id_salt("bt_strategy")
                        .width(176.0)
                        .selected_text(STRATEGIES[self.bt.strategy].1)
                        .show_ui(ui, |ui| {
                            for (i, (_, name)) in STRATEGIES.iter().enumerate() {
                                ui.selectable_value(&mut self.bt.strategy, i, *name);
                            }
                        });
                });
                pfield(ui, "回看天数", 66.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.lookback)
                            .range(5..=250)
                            .suffix(" 日")
                            .min_size(Vec2::new(66.0, 28.0)),
                    );
                });
                pfield(ui, "持仓数", 62.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.top)
                            .range(1..=50)
                            .suffix(" 只")
                            .min_size(Vec2::new(62.0, 28.0)),
                    );
                });
                pfield(ui, "调仓间隔", 62.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.rebalance)
                            .range(1..=60)
                            .suffix(" 日")
                            .min_size(Vec2::new(62.0, 28.0)),
                    );
                });
                pfield(ui, "初始资金(元)", 108.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bt.cash_text)
                            .desired_width(108.0)
                            .margin(Margin::symmetric(8, 6))
                            .hint_text("元，任意正数"),
                    );
                });
                if ui.available_width() >= 230.0 {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        ui.vertical(|ui| {
                            ui.add_space(17.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                self.bt_actions(ui);
                            });
                        });
                    });
                } else {
                    ui.vertical(|ui| {
                        ui.add_space(17.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            self.bt_actions(ui);
                        });
                    });
                }
            });

            // 第二行：回测区间 + 交易成本
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                pfield(ui, "开始日期", 94.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bt.start)
                            .desired_width(94.0)
                            .margin(Margin::symmetric(8, 6))
                            .hint_text("YYYY-MM-DD"),
                    );
                });
                pfield(ui, "结束日期", 94.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bt.end)
                            .desired_width(94.0)
                            .margin(Margin::symmetric(8, 6))
                            .hint_text("YYYY-MM-DD"),
                    );
                });
                ui.vertical(|ui| {
                    ui.add_space(17.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let latest = self.latest_date.clone();
                        if chip_button(ui, "近1年", false) {
                            self.bt.start = years_ago(&latest, 1);
                        }
                        if chip_button(ui, "近3年", false) {
                            self.bt.start = years_ago(&latest, 3);
                        }
                        if chip_button(ui, "2021至今", false) {
                            self.bt.start = "2021-01-01".into();
                        }
                        if chip_button(ui, "全历史", false) {
                            self.bt.start = "2021-01-01".into();
                        }
                    });
                });
                ui.add_space(4.0);
                vline(ui, 45.0);
                ui.add_space(4.0);
                pfield(ui, "佣金(万分之)", 68.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.commission_wan)
                            .range(0.0..=30.0)
                            .speed(0.1)
                            .max_decimals(2)
                            .min_size(Vec2::new(68.0, 28.0)),
                    );
                });
                pfield(ui, "最低佣金(元)", 68.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.commission_min)
                            .range(0.0..=100.0)
                            .speed(1.0)
                            .min_size(Vec2::new(68.0, 28.0)),
                    );
                });
                pfield(ui, "印花税(千分)", 68.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.stamp_qian)
                            .range(0.0..=5.0)
                            .speed(0.05)
                            .max_decimals(2)
                            .min_size(Vec2::new(68.0, 28.0)),
                    );
                });
                pfield(ui, "滑点(bp)", 64.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.slippage_bps)
                            .range(0.0..=100.0)
                            .speed(1.0)
                            .min_size(Vec2::new(64.0, 28.0)),
                    );
                });
            });

            // 第三行：股票池与择时
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                pfield(ui, "股票池", 236.0, |ui| {
                    egui::ComboBox::from_id_salt("bt_board")
                        .width(236.0)
                        .selected_text(if !self.bt.pool.is_empty() {
                            format!("问财池：{}", self.bt.pool)
                        } else if self.bt.board_all {
                            "全部 A 股（含创业/科创/北交）".to_string()
                        } else {
                            "仅主板（沪深，剔除 ST）".to_string()
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.bt.board_all, false, "仅主板（沪深，剔除 ST）");
                            ui.selectable_value(&mut self.bt.board_all, true, "全部 A 股（含创业/科创/北交，剔除 ST）");
                            let pools = self.wq.pool_names();
                            if !pools.is_empty() {
                                ui.separator();
                                ui.label(RichText::new("问财选股池（只在池内选股）").size(FS_MICRO).color(MUTED));
                                for name in &pools {
                                    if ui
                                        .selectable_label(self.bt.pool == *name, format!("问财池：{name}"))
                                        .clicked()
                                    {
                                        self.bt.pool = name.clone();
                                    }
                                }
                            }
                            if !self.bt.pool.is_empty() {
                                ui.separator();
                                if ui.selectable_label(false, "不用问财池（改用上面的板块过滤）").clicked() {
                                    self.bt.pool.clear();
                                }
                            }
                        });
                });
                pfield(ui, "最小 20 日均成交额(万元)", 88.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.bt.min_amount_wan)
                            .range(0.0..=200_000.0)
                            .speed(100.0)
                            .min_size(Vec2::new(88.0, 28.0)),
                    );
                });
                pfield(ui, "指数择时过滤", 222.0, |ui| {
                    egui::ComboBox::from_id_salt("bt_filter")
                        .width(222.0)
                        .selected_text(match self.bt.filter {
                            1 => "沪深300 站上 20 日均线才持仓",
                            2 => "沪深300 站上 60 日均线才持仓",
                            3 => "创业板指 站上 20 日均线才持仓",
                            _ => "不择时（始终满仓）",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.bt.filter, 0, "不择时（始终满仓）");
                            ui.selectable_value(&mut self.bt.filter, 1, "沪深300 站上 20 日均线才持仓");
                            ui.selectable_value(&mut self.bt.filter, 2, "沪深300 站上 60 日均线才持仓");
                            ui.selectable_value(&mut self.bt.filter, 3, "创业板指 站上 20 日均线才持仓");
                        });
                });
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "{}  ·  数据来源自动选择：二进制快照 → DuckDB 只读库 → Parquet；实际来源与耗时见运行日志。",
                    strategy_hint(self.bt.strategy)
                ))
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
    }

    /// 回测主操作：开始回测 + 恢复默认（横向参数条内，与字段同排）。
    fn bt_actions(&mut self, ui: &mut egui::Ui) {
        let label = if self.busy { "正在计算…" } else { "▶  开始回测" };
        if primary_button_sized(ui, label, !self.busy, 116.0, 30.0) {
            self.start_bt();
        }
        if ghost_button(ui, "恢复默认") {
            // latest_date 已是 YYYY-MM-DD 或空串；空串时保持为空，绝不把 YYYYMMDD 当 Date。
            let end = parse_date(&self.latest_date)
                .map(format_date)
                .unwrap_or_default();
            self.bt = BtParams::default_with_end(&end);
            self.log(0, "已恢复默认回测参数");
        }
    }

    /// 选股扫描：横向参数条（两行），主操作按钮与字段同排。
    fn sc_params_strip(&mut self, ui: &mut egui::Ui) {
        strip_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
            ui.horizontal(|ui| {
                pfield(ui, "策略模型", 176.0, |ui| {
                    egui::ComboBox::from_id_salt("sc_strategy")
                        .width(176.0)
                        .selected_text(STRATEGIES[self.sc.strategy].1)
                        .show_ui(ui, |ui| {
                            for (i, (_, name)) in STRATEGIES.iter().enumerate() {
                                ui.selectable_value(&mut self.sc.strategy, i, *name);
                            }
                        });
                });
                pfield(ui, "回看天数", 66.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.sc.lookback)
                            .range(5..=250)
                            .suffix(" 日")
                            .min_size(Vec2::new(66.0, 28.0)),
                    );
                });
                pfield(ui, "入选数量", 62.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.sc.top)
                            .range(1..=100)
                            .suffix(" 只")
                            .min_size(Vec2::new(62.0, 28.0)),
                    );
                });
                if ui.available_width() >= 230.0 {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        ui.vertical(|ui| {
                            ui.add_space(17.0);
                            self.sc_action(ui);
                        });
                    });
                } else {
                    ui.vertical(|ui| {
                        ui.add_space(17.0);
                        self.sc_action(ui);
                    });
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                pfield(ui, "选股日", 100.0, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.sc.date)
                            .desired_width(100.0)
                            .margin(Margin::symmetric(8, 6))
                            .hint_text("YYYY-MM-DD"),
                    );
                });
                ui.vertical(|ui| {
                    ui.add_space(17.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let latest = self.latest_date.clone();
                        if chip_button(ui, "最新交易日", false) {
                            self.sc.date = latest;
                        }
                    });
                });
                ui.add_space(4.0);
                vline(ui, 45.0);
                ui.add_space(4.0);
                pfield(ui, "股票池", 236.0, |ui| {
                    egui::ComboBox::from_id_salt("sc_board")
                        .width(236.0)
                        .selected_text(if !self.sc.pool.is_empty() {
                            format!("问财池：{}", self.sc.pool)
                        } else if self.sc.board_all {
                            "全部 A 股（剔除 ST）".to_string()
                        } else {
                            "仅主板（沪深，剔除 ST）".to_string()
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.sc.board_all, false, "仅主板（沪深，剔除 ST）");
                            ui.selectable_value(&mut self.sc.board_all, true, "全部 A 股（剔除 ST）");
                            let pools = self.wq.pool_names();
                            if !pools.is_empty() {
                                ui.separator();
                                ui.label(RichText::new("问财选股池（只在池内选股）").size(FS_MICRO).color(MUTED));
                                for name in &pools {
                                    if ui
                                        .selectable_label(self.sc.pool == *name, format!("问财池：{name}"))
                                        .clicked()
                                    {
                                        self.sc.pool = name.clone();
                                    }
                                }
                            }
                            if !self.sc.pool.is_empty() {
                                ui.separator();
                                if ui.selectable_label(false, "不用问财池（改用上面的板块过滤）").clicked() {
                                    self.sc.pool.clear();
                                }
                            }
                        });
                });
                pfield(ui, "最小 20 日均成交额(万元)", 88.0, |ui| {
                    ui.add(
                        egui::DragValue::new(&mut self.sc.min_amount_wan)
                            .range(0.0..=200_000.0)
                            .speed(100.0)
                            .min_size(Vec2::new(88.0, 28.0)),
                    );
                });
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "{}  ·  按选股日收盘数据打分，输出等权目标组合（次日开盘调仓）。",
                    strategy_hint(self.sc.strategy)
                ))
                .size(FS_MICRO)
                .color(FAINT),
            );
        });
    }

    /// 选股主操作：开始扫描（横向参数条内）。
    fn sc_action(&mut self, ui: &mut egui::Ui) {
        let label = if self.busy { "正在扫描…" } else { "▶  开始扫描" };
        if primary_button_sized(ui, label, !self.busy, 116.0, 30.0) {
            self.start_screen();
        }
    }

}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // Windows 鼠标滚轮是 Line 单位，egui 默认先攒进 unprocessed_wheel_delta 再做约 0.1s 指数平滑，
        // 滚动明显拖尾、不跟手。这里把 Line/Page 滚轮直接换算成像素，由 ui() 在本帧一次性应用。
        if raw_input.events.is_empty() {
            return;
        }
        let opts = ctx.options(|o| o.input_options.clone());
        let page_h = raw_input
            .screen_rect
            .map(|r| r.height())
            .unwrap_or(800.0);
        let mut wheel = egui::Vec2::ZERO;
        let mut keep = Vec::with_capacity(raw_input.events.len());
        for ev in raw_input.events.drain(..) {
            if let egui::Event::MouseWheel {
                unit,
                delta,
                modifiers,
                ..
            } = &ev
            {
                if !modifiers.matches_any(opts.zoom_modifier)
                    && matches!(
                        unit,
                        egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page
                    )
                {
                    let mut d = match unit {
                        egui::MouseWheelUnit::Line => *delta * opts.line_scroll_speed,
                        _ => *delta * page_h,
                    };
                    let is_h = modifiers.matches_any(opts.horizontal_scroll_modifier);
                    let is_v = modifiers.matches_any(opts.vertical_scroll_modifier);
                    if is_h && !is_v {
                        d = egui::vec2(d.x + d.y, 0.0);
                    } else if !is_h && is_v {
                        d = egui::vec2(0.0, d.x + d.y);
                    }
                    wheel += d;
                    continue;
                }
            }
            keep.push(ev);
        }
        raw_input.events = keep;
        self.wheel_px += wheel;
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // 滚轮平滑：把 raw_input_hook 收集的像素增量先放进 pending，再按约 35ms 时间常数逐帧释放。
        // 既不像 egui 默认 0.1s 指数平滑那样拖尾，也不会让一格滚轮在一帧内瞬移而显得一卡一卡。
        let now = std::time::Instant::now();
        let dt = self
            .wheel_last
            .map(|t| (now - t).as_secs_f32().clamp(0.001, 0.05))
            .unwrap_or(1.0 / 60.0);
        self.wheel_last = Some(now);
        let incoming = std::mem::take(&mut self.wheel_px);
        self.wheel_pending += incoming;
        if self.wheel_pending != egui::Vec2::ZERO {
            let tau = 0.035f32;
            let alpha = 1.0 - (-dt / tau).exp();
            let step = if self.wheel_pending.length() < 0.5 {
                std::mem::take(&mut self.wheel_pending)
            } else {
                let s = self.wheel_pending * alpha;
                self.wheel_pending -= s;
                s
            };
            ui.ctx().input_mut(|i| {
                i.smooth_scroll_delta += step;
            });
            if self.wheel_pending != egui::Vec2::ZERO {
                ui.ctx().request_repaint();
            } else {
                self.wheel_last = None;
            }
        } else {
            self.wheel_last = None;
        }
        self.poll(ui.ctx());

        // ---------- 底栏（全宽深色）：状态指示 + 运行统计 ----------
        egui::Panel::bottom("status")
            .exact_size(26.0)
            .frame(
                egui::Frame::new()
                    .fill(STATUS_BG)
                    .inner_margin(Margin::symmetric(16, 0)),
            )
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 26.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        // 先放右侧「数据源/耗时/版本」标签，左侧状态在剩余宽度内截断，长文案不会重叠。
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let extra = if self.tab == 10 && !self.paper.data_source.is_empty() {
                                format!(
                                    "数据源 {} · 行情载入 {:.2}s · 后台任务 {:.2}s",
                                    self.paper.data_source, self.paper.load_secs, self.paper.secs
                                )
                            } else if let Some(o) = &self.out {
                                format!(
                                    "{} 只标的 · {} 个交易日 · 载入 {:.2}s · 回测 {:.2}s{}",
                                    o.n_symbols,
                                    o.n_days,
                                    o.load_secs,
                                    o.bt_secs,
                                    if o.cached { "（缓存）" } else { "" }
                                )
                            } else {
                                String::new()
                            };
                            let right = if extra.is_empty() {
                                "RustQuant 桌面版 · egui 0.38".to_string()
                            } else {
                                format!("{extra}  ·  RustQuant 桌面版 · egui 0.38")
                            };
                            ui.label(mono(right, FS_MICRO, STATUS_DIM));
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                let dot = if self.busy {
                                    STATUS_BUSY
                                } else if self.error.is_some() {
                                    STATUS_ERR
                                } else {
                                    STATUS_OK
                                };
                                let (r, p) =
                                    ui.allocate_painter(Vec2::new(10.0, 10.0), Sense::hover());
                                p.circle_filled(r.rect.center(), 5.0, tint(dot, 50));
                                p.circle_filled(r.rect.center(), 3.0, dot);
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&self.status)
                                            .size(FS_SMALL)
                                            .color(if self.error.is_some() {
                                                STATUS_ERR
                                            } else {
                                                STATUS_FG
                                            }),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                    },
                );
            });

        // ---------- 左栏：功能导航（暖纸色） ----------
        egui::Panel::left("nav")
            .exact_size(200.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::same(0))
                    .stroke(Stroke::new(1.0, BORDER)),
            )
            .show(ui, |ui| self.nav_panel(ui));

        // ---------- 中央：顶栏 + 参数条 + 页面主体 ----------
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(Margin::same(0)))
            .show(ui, |ui| {
                egui::Panel::top("topbar")
                    .exact_size(46.0)
                    .resizable(false)
                    .frame(
                        egui::Frame::new()
                            .fill(BG)
                            .inner_margin(Margin::symmetric(18, 0))
                            .stroke(Stroke::new(1.0, BORDER)),
                    )
                    .show(ui, |ui| self.topbar(ui));
                // 数据库被其它任务占用：非红色提示条（全局可见；数据管理页在卡片内单独显示）。
                if self.tab != 2 {
                    if let Some(notice) = self.db_lock_notice.clone() {
                        let mut retry = false;
                        egui::Frame::new()
                            .fill(tint(MA20, 18))
                            .stroke(Stroke::new(1.0, tint(MA20, 110)))
                            .inner_margin(Margin::symmetric(18, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("数据库提示")
                                            .size(FS_MICRO)
                                            .color(MA20)
                                            .strong(),
                                    );
                                    ui.label(
                                        RichText::new(notice.as_str())
                                            .size(FS_SMALL)
                                            .color(TEXT),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ghost_button(ui, "重试数据库") {
                                            retry = true;
                                        }
                                    });
                                });
                            });
                        if retry {
                            self.db_pending_sync = None;
                            self.start_db_auto_core();
                        }
                    }
                }
                egui::Frame::new()
                    .inner_margin(Margin {
                        left: 18,
                        right: 18,
                        top: 14,
                        bottom: 14,
                    })
                    .show(ui, |ui| {
                        let mut sa = egui::ScrollArea::vertical()
                            .id_salt("main_scroll")
                            .auto_shrink([false, false]);
                        if self.shot.is_some() {
                            sa = sa.vertical_scroll_offset(self.shot_scroll);
                        }
                        sa.show(ui, |ui| {
                            // 参数条随页面一起滚动：滚动后把整屏高度让给报告 / 扫描结果。
                            if self.tab == 0 || self.tab == 1 {
                                if self.tab == 0 {
                                    self.bt_params_strip(ui);
                                } else {
                                    self.sc_params_strip(ui);
                                }
                                ui.add_space(12.0);
                            }
                            if let Some(err) = &self.error {
                                if !self.busy && self.tab != 2 {
                                    ui.add_space(2.0);
                                    pages::error_banner(ui, err);
                                    ui.add_space(8.0);
                                }
                            }
                            if self.tab == 5 && self.wf.is_none() && !self.wf_auto_checked && !self.busy {
                                self.wf_auto_checked = true;
                                self.start_wf();
                            }
                            let rt_signals = if self.tab == 8 {
                                self.rt_signals()
                            } else {
                                Vec::new()
                            };
                            match self.tab {
                                0 => self.workbench_view(ui),
                                1 => self.screen_view(ui),
                                2 => self.data_view(ui),
                                3 => self.library_view(ui),
                                4 => self.history_view(ui),
                                5 => self.wf_view(ui),
                                6 => self.ths.ui(ui),
                                7 => self.wq.ui(ui),
                                8 => self.rt.ui(ui, &rt_signals),
                                10 => self.paper_view(ui),
                                11 => self.idt.ui(ui, &self.root),
                                12 => self.calendar.ui(ui, &self.root),
                                13 => self.daily.ui(ui, &self.latest_date),
                                14 => self.board.ui(ui),
                                15 => self.bscreen.ui(ui, &self.root),
                                16 => self.kline.ui(ui, &self.root),
                                17 => self.exec.ui(ui),
                                18 => self.review.ui(ui, &self.latest_date),
                                19 => self.heatmap.ui(ui, &self.root),
                                _ => self.settings_view(ui),
                            }
                        });
                    });
            });
        self.shot_tick(ui.ctx());
    }
}

// ==================== 小工具 ====================

/// 参数条内的字段：上方小标签 + 下方控件（固定列宽，便于多行对齐）。
fn pfield(ui: &mut egui::Ui, label: &str, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new(label).size(FS_MICRO).color(MUTED));
        ui.allocate_ui_with_layout(
            Vec2::new(width, 28.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_size(Vec2::new(width, 28.0));
                add(ui);
            },
        );
    });
}

fn strategy_hint(i: usize) -> &'static str {
    match i {
        0 => "动量：过去 N 日涨幅最大（A 股长期负期望，研究不推荐）",
        1 => "反转：过去 N 日跌幅最大（2017 年后失效，研究不推荐）",
        2 => "低波动：过去 N 日波动率最低（已验证核心策略，推荐回看 250 / Top10 / 10日调仓）",
        _ => "微盘：总市值最小（卫星策略，回撤大；建议 Top10 / 10日调仓 + 创业板指20日择时，小仓位）",
    }
}

fn date_dash(d: i32) -> String {
    format_date(d)
}

fn years_ago(latest_dash: &str, years: i32) -> String {
    let y = latest_dash
        .get(0..4)
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(2021)
        - years;
    format!("{:04}-01-01", y.max(2021))
}

fn sanitize(label: &str) -> String {
    let mut out = String::new();
    for c in label.chars() {
        if c.is_alphanumeric() || c == '-' {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

trait ParamsExt {
    fn strategy_disp_name(&self) -> String;
}
impl ParamsExt for BtParams {
    fn strategy_disp_name(&self) -> String {
        format!("{} · 回看{}日 · Top{}", STRATEGIES[self.strategy].1, self.lookback, self.top)
    }
}
impl ParamsExt for ScreenParams {
    fn strategy_disp_name(&self) -> String {
        format!("{} · 回看{}日 · Top{}", STRATEGIES[self.strategy].1, self.lookback, self.top)
    }
}

fn main() -> eframe::Result {
    // wgpu 默认会探测 DX12 + GL；本机 GL 探测会直接崩溃，这里默认固定走 DX12。
    if std::env::var_os("WGPU_BACKEND").is_none() {
        std::env::set_var("WGPU_BACKEND", "dx12");
    }
    let args: Vec<String> = std::env::args().collect();
    let mut root: Option<String> = None;
    let mut autorun = false;
    let mut shot: Option<String> = None;
    let mut shot_scroll = 0.0f32;
    let mut tab = 0usize;
    let mut report_tab = 0usize;
    let mut i = 1;
    while i < args.len() {
        let need_value = matches!(
            args[i].as_str(),
            "--data-root" | "--screenshot" | "--scroll" | "--tab" | "--report-tab"
        );
        if need_value && i + 1 >= args.len() {
            eprintln!("参数 {} 缺少取值", args[i]);
            std::process::exit(2);
        }
        if args[i] == "--data-root" && i + 1 < args.len() {
            root = Some(args[i + 1].clone());
            i += 1;
        } else if args[i] == "--autorun" {
            autorun = true;
        } else if args[i] == "--screenshot" && i + 1 < args.len() {
            shot = Some(args[i + 1].clone());
            i += 1;
        } else if args[i] == "--scroll" && i + 1 < args.len() {
            shot_scroll = args[i + 1].parse().unwrap_or(0.0);
            i += 1;
        } else if args[i] == "--tab" && i + 1 < args.len() {
            tab = args[i + 1].parse().unwrap_or(0).min(19);
            i += 1;
        } else if args[i] == "--report-tab" && i + 1 < args.len() {
            report_tab = args[i + 1].parse().unwrap_or(0).min(3);
            i += 1;
        }
        i += 1;
    }
    if shot.is_some() {
        autorun = true;
    }
    // 数据目录解析：--data-root → RUSTQUANT_DATA_ROOT → 工作目录向上 → 程序目录向上。
    // 这样双击 exe、快捷方式、终端或从 bin/ 启动都能定位到同一份行情数据。
    let resolved = qcore::resolve_data_root(root.as_deref());
    let root_path = resolved.path.to_string_lossy().to_string();
    let root_found = resolved.found;
    let root_searched = resolved.searched;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1320.0, 840.0])
            .with_min_inner_size([1080.0, 660.0])
            .with_title("RustQuant - A-Share Quant Research"),
        ..Default::default()
    };
    eframe::run_native(
        "RustQuant - A-Share Quant Research",
        options,
        Box::new(move |cc| {
            Ok(Box::new(App::new(
                cc,
                root_path,
                root_found,
                root_searched,
                autorun,
                shot,
                shot_scroll,
                tab,
                report_tab,
            )))
        }),
    )
}
