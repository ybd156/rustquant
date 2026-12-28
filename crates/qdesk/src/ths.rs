//! 「同花顺连接」页（tab = 6）：本地 ths-trade 网关状态、只读资金/持仓、thsapi 发行版更新与实盘下单安全闸门。
//!
//! 设计要点：
//! - 所有网络请求都在后台线程执行（std::sync::mpsc + egui::Context::request_repaint），界面永不阻塞；
//! - 网关未运行时给出明确启动指引，不崩溃；
//! - 实盘下单开关默认关闭，开启需二次确认弹窗，写入 `<workspace>/.cache/qths/config.json`；
//! - 本页只做手动 / 只读，不自动接入虚拟资金池；虚拟池页可读 `ThsState::gateway_connected()` 显示网关状态。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use eframe::egui;
use egui::{Margin, RichText, Vec2};

use qths::{
    check_cancel, check_order, CancelRequest, DownloadOutcome, Health, OrderRequest, ThsConfig,
    ThsTradeClient, UpdateCheck, Updater, UpstreamManifest, DEFAULT_GATEWAY_URL,
};

use crate::theme::*;

/// 工作区根目录（优先 qcore::workspace_root，回退当前目录）。
pub fn workspace_dir() -> PathBuf {
    qcore::workspace_root().unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    })
}

struct TestOutcome {
    url: String,
    health: Result<Health, String>,
    balance: Vec<qths::Balance>,
    positions: Vec<qths::Position>,
    entrusts: Vec<qths::Entrust>,
    data_error: Option<String>,
    elapsed_ms: u128,
}

enum ThsMsg {
    Test(Box<TestOutcome>),
    Update(Result<UpdateCheck, String>),
    Downloaded(Result<DownloadOutcome, String>),
}

struct GateCase {
    name: String,
    expect_allow: bool,
    actual_allow: bool,
    ok: bool,
    detail: String,
}

/// 同花顺连接页的全部界面状态（放在 `App::ths`）。
pub struct ThsState {
    ctx: egui::Context,
    workspace: PathBuf,
    /// 网关地址输入框（保存后写入 config）。
    pub gateway_url: String,
    config: ThsConfig,
    config_msg: Option<String>,
    /// 最近一次连接测试结果：None = 未测试；Err = 网关未运行 / 请求失败。
    health: Option<Result<Health, String>>,
    balance: Vec<qths::Balance>,
    positions: Vec<qths::Position>,
    entrusts: Vec<qths::Entrust>,
    data_error: Option<String>,
    /// 当前后台任务："test" / "update" / "download"。
    busy: Option<&'static str>,
    rx: Option<Receiver<ThsMsg>>,
    /// 开启实盘下单的二次确认弹窗是否打开。
    confirm_open: bool,
    limit_amount: String,
    limit_notional: String,
    gate_results: Vec<GateCase>,
    bundled: Option<UpstreamManifest>,
    update_check: Option<UpdateCheck>,
    update_error: Option<String>,
    downloaded: Option<String>,
    download_result: Option<DownloadOutcome>,
    download_error: Option<String>,
    /// 最近操作记录（时间 + 事件），最多保留 30 条。
    log: Vec<String>,
    /// 连接测试结果消息：(是否成功, 文本)。
    message: Option<(bool, String)>,
    /// 截图模式：启动时自动连接测试，并等待结果后再截图。
    pub auto_test: bool,
}

impl ThsState {
    pub fn new(ctx: egui::Context) -> Self {
        // 启动夸克网盘自动更新状态与后台调度线程（幂等；数据管理页展示其卡片）。
        crate::pages::quark::ensure_started(&ctx);
        let workspace = workspace_dir();
        let (config, config_msg) = ThsConfig::load_or_default(&workspace);
        let bundled = UpstreamManifest::bundled().ok();
        let downloaded = Updater::new(&workspace).ok().and_then(|u| u.latest_downloaded());
        let gateway_url = config.gateway_url.clone();
        let limit_amount = config.max_order_amount.to_string();
        let limit_notional = format!("{}", config.max_order_notional);
        Self {
            ctx,
            workspace,
            gateway_url,
            config,
            config_msg,
            health: None,
            balance: Vec::new(),
            positions: Vec::new(),
            entrusts: Vec::new(),
            data_error: None,
            busy: None,
            rx: None,
            confirm_open: false,
            limit_amount,
            limit_notional,
            gate_results: Vec::new(),
            bundled,
            update_check: None,
            update_error: None,
            downloaded,
            download_result: None,
            download_error: None,
            log: Vec::new(),
            message: None,
            auto_test: false,
        }
    }

    // ---------- 状态查询（供 main.rs / 虚拟池页使用） ----------

    /// 网关连接状态：None = 尚未测试；Some(true) = 网关与券商均已连接；Some(false) = 未运行 / 未登录。
    pub fn gateway_connected(&self) -> Option<bool> {
        match &self.health {
            None => None,
            Some(Ok(h)) => Some(h.ok && h.connected),
            Some(Err(_)) => Some(false),
        }
    }

    /// 左导航角标：测试过后显示已连接 / 未连接。
    pub fn nav_badge(&self) -> Option<String> {
        self.gateway_connected().map(|c| {
            if c {
                "已连接".to_string()
            } else {
                "未连接".to_string()
            }
        })
    }

    /// 顶栏摘要文案。
    pub fn topbar_summary(&self) -> String {
        let url = self.current_config().normalized_base_url();
        match &self.health {
            None => "本地 ths-trade 网关与 thsapi 发行版 · 实盘下单默认关闭".to_string(),
            Some(Err(_)) => format!("网关 {url} 未运行 · 查看下方启动指引"),
            Some(Ok(h)) if h.ok && h.connected => {
                let acct = h
                    .account
                    .as_deref()
                    .map(qths::mask_account)
                    .unwrap_or_else(|| "—".to_string());
                format!("网关 {url} · 已连接 · 账号 {acct}")
            }
            Some(Ok(_)) => format!("网关 {url} 在运行 · 券商未登录"),
        }
    }

    /// 截图模式：后台任务结束且（若为自动测试）已有结果。
    pub fn ready_for_shot(&self) -> bool {
        self.busy.is_none() && (!self.auto_test || self.health.is_some())
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    // ---------- 配置与闸门 ----------

    fn parse_limits(&self) -> Result<(u32, f64), String> {
        let amt: u32 = self
            .limit_amount
            .trim()
            .parse()
            .map_err(|_| "单笔数量上限必须是正整数（股）".to_string())?;
        if amt == 0 {
            return Err("单笔数量上限必须大于 0".to_string());
        }
        let not: f64 = self
            .limit_notional
            .trim()
            .parse()
            .map_err(|_| "单笔金额上限必须是正数（元）".to_string())?;
        if !not.is_finite() || not <= 0.0 {
            return Err("单笔金额上限必须为正数（元）".to_string());
        }
        Ok((amt, not))
    }

    /// 当前生效配置：地址取输入框，上限取输入框（非法时回退已保存值），开关取已保存配置。
    fn current_config(&self) -> ThsConfig {
        let mut cfg = self.config.clone();
        let url = self.gateway_url.trim().to_string();
        cfg.gateway_url = if url.is_empty() {
            DEFAULT_GATEWAY_URL.to_string()
        } else {
            url
        };
        if let Ok((amt, not)) = self.parse_limits() {
            cfg.max_order_amount = amt;
            cfg.max_order_notional = not;
        }
        cfg
    }

    fn push_log(&mut self, text: String) {
        self.log.push(format!("{}  {}", clock(), text));
        let len = self.log.len();
        if len > 30 {
            self.log.drain(0..len - 30);
        }
    }

    fn save_config(&mut self) {
        let mut cfg = self.config.clone();
        let url = self.gateway_url.trim().to_string();
        cfg.gateway_url = if url.is_empty() {
            DEFAULT_GATEWAY_URL.to_string()
        } else {
            url
        };
        match self.parse_limits() {
            Ok((amt, not)) => {
                cfg.max_order_amount = amt;
                cfg.max_order_notional = not;
            }
            Err(e) => {
                self.message = Some((false, e.clone()));
                self.push_log(format!("保存配置失败：{e}"));
                return;
            }
        }
        match cfg.save(&self.workspace) {
            Ok(p) => {
                self.gateway_url = cfg.gateway_url.clone();
                self.limit_amount = cfg.max_order_amount.to_string();
                self.limit_notional = format!("{}", cfg.max_order_notional);
                self.config = cfg;
                self.config_msg = None;
                self.message = Some((true, format!("配置已保存：{}", p.display())));
                self.push_log(format!("保存配置 → {}", p.display()));
            }
            Err(e) => {
                self.message = Some((false, format!("保存配置失败：{e}")));
                self.push_log(format!("保存配置失败：{e}"));
            }
        }
    }

    fn set_trading(&mut self, on: bool) {
        let prev = self.config.trading_enabled;
        self.config.trading_enabled = on;
        match self.config.save(&self.workspace) {
            Ok(p) => {
                let lim = format!(
                    "单笔 ≤ {} 股 / ≤ {:.0} 元",
                    self.config.max_order_amount, self.config.max_order_notional
                );
                if on {
                    self.message = Some((true, format!("实盘下单已开启（{lim}），配置：{}", p.display())));
                    self.push_log(format!("实盘下单开关：开启（{lim}）"));
                } else {
                    self.message = Some((true, "实盘下单已关闭（安全默认）".to_string()));
                    self.push_log("实盘下单开关：关闭".to_string());
                }
            }
            Err(e) => {
                self.config.trading_enabled = prev;
                self.message = Some((false, format!("写入配置失败：{e}")));
                self.push_log(format!("切换实盘下单开关失败：{e}"));
            }
        }
    }

    fn run_gate_selftest(&mut self) {
        let cfg_on = ThsConfig {
            trading_enabled: true,
            ..self.current_config()
        };
        let cfg_off = ThsConfig {
            trading_enabled: false,
            ..self.current_config()
        };
        let max_amt = cfg_on.max_order_amount;
        let max_not = cfg_on.max_order_notional;
        let mut cases: Vec<GateCase> = Vec::new();
        let mut add = |name: String, expect_allow: bool, res: Result<(), String>| {
            let actual_allow = res.is_ok();
            let detail = match &res {
                Ok(()) => "放行".to_string(),
                Err(e) => e.clone(),
            };
            cases.push(GateCase {
                name,
                expect_allow,
                actual_allow,
                ok: actual_allow == expect_allow,
                detail,
            });
        };
        let order = |amount: u32, price: f64| OrderRequest {
            symbol: "000001".to_string(),
            price,
            amount,
        };

        add(
            "默认配置（trading_enabled=false）拒绝买入 100 股 @ 9.50".to_string(),
            false,
            check_order(&cfg_off, &order(100, 9.50)),
        );
        add(
            "开启且在上限内：买入 100 股 @ 9.50 放行（需上限 ≥100 股且 ≥950 元）".to_string(),
            true,
            check_order(&cfg_on, &order(100, 9.50)),
        );
        let over_amt = (max_amt / 100 + 1) * 100;
        add(
            format!("数量超限拒绝：{over_amt} 股 > 上限 {max_amt} 股"),
            false,
            check_order(&cfg_on, &order(over_amt, 9.50)),
        );
        let over_price = max_not / 100.0 + 1.0;
        add(
            format!(
                "金额超限拒绝：100 股 @ {over_price:.2} = {:.0} 元 > 上限 {max_not:.0} 元",
                over_price * 100.0
            ),
            false,
            check_order(&cfg_on, &order(100, over_price)),
        );
        add(
            "非整手拒绝：50 股（不足 1 手）".to_string(),
            false,
            check_order(&cfg_on, &order(50, 9.50)),
        );
        add(
            "默认配置（trading_enabled=false）拒绝撤单".to_string(),
            false,
            check_cancel(
                &cfg_off,
                &CancelRequest {
                    entrust_no: "123456".to_string(),
                },
            ),
        );
        add(
            "开启后允许撤单（合法委托号）".to_string(),
            true,
            check_cancel(
                &cfg_on,
                &CancelRequest {
                    entrust_no: "123456".to_string(),
                },
            ),
        );
        let passed = cases.iter().filter(|c| c.ok).count();
        let total = cases.len();
        self.gate_results = cases;
        self.message = Some((
            passed == total,
            format!("安全闸门自检：{passed}/{total} 通过"),
        ));
        self.push_log(format!("安全闸门自检：{passed}/{total} 通过"));
    }

    // ---------- 后台任务 ----------

    pub fn start_test(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let cfg = self.current_config();
        let workspace = self.workspace.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some("test");
        self.message = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let outcome = run_test(&cfg, &workspace);
            let _ = tx.send(ThsMsg::Test(Box::new(outcome)));
            ctx.request_repaint();
        });
    }

    fn start_update_check(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let workspace = self.workspace.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some("update");
        self.update_error = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = Updater::new(&workspace)
                .and_then(|u| u.check_updates())
                .map_err(|e| e.to_string());
            let _ = tx.send(ThsMsg::Update(res));
            ctx.request_repaint();
        });
    }

    fn start_download(&mut self, version: String) {
        if self.busy.is_some() {
            return;
        }
        let workspace = self.workspace.clone();
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.busy = Some("download");
        self.download_error = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let res = Updater::new(&workspace)
                .and_then(|u| u.download_thsapi(&version))
                .map_err(|e| e.to_string());
            let _ = tx.send(ThsMsg::Downloaded(res));
            ctx.request_repaint();
        });
    }

    fn refresh_downloaded(&mut self) {
        self.downloaded = Updater::new(&self.workspace)
            .ok()
            .and_then(|u| u.latest_downloaded());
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
                ThsMsg::Test(o) => {
                    let o = *o;
                    let ok = matches!(&o.health, Ok(h) if h.ok && h.connected);
                    let text = match &o.health {
                        Ok(h) if h.ok && h.connected => {
                            let acct = h
                                .account
                                .as_deref()
                                .map(qths::mask_account)
                                .unwrap_or_else(|| "—".to_string());
                            format!(
                                "连接成功：{} · 券商已登录 · 账号 {} · {} ms",
                                o.url, acct, o.elapsed_ms
                            )
                        }
                        Ok(h) if h.ok => format!(
                            "网关 {} 已运行，但券商客户端未登录（请先用 xdemo.exe 登录同花顺）",
                            o.url
                        ),
                        Ok(h) => format!("网关返回 ok=false（{}）", h.version),
                        Err(e) => format!("连接失败：{e}"),
                    };
                    self.push_log(text.clone());
                    if let Some(de) = &o.data_error {
                        self.push_log(format!("只读数据部分失败：{de}"));
                    }
                    self.health = Some(o.health);
                    self.balance = o.balance;
                    self.positions = o.positions;
                    self.entrusts = o.entrusts;
                    self.data_error = o.data_error;
                    self.message = Some((ok, text));
                }
                ThsMsg::Update(res) => match res {
                    Ok(check) => {
                        let tag = check
                            .thsapi
                            .as_ref()
                            .and_then(|t| t.release_tag.clone())
                            .unwrap_or_else(|| "—".to_string());
                        let commit = check
                            .ths_trade
                            .as_ref()
                            .and_then(|t| t.commit.clone())
                            .map(|c| c.chars().take(8).collect::<String>())
                            .unwrap_or_else(|| "—".to_string());
                        let mut line = format!("上游检查完成：thsapi 最新 {tag}，ths-trade {commit}");
                        if !check.warnings.is_empty() {
                            line.push_str(&format!("（{} 条告警）", check.warnings.len()));
                        }
                        self.push_log(line.clone());
                        self.message = Some((true, line));
                        self.update_check = Some(check);
                    }
                    Err(e) => {
                        self.push_log(format!("上游检查失败：{e}"));
                        self.update_error = Some(e);
                    }
                },
                ThsMsg::Downloaded(res) => match res {
                    Ok(out) => {
                        let line = format!(
                            "thsapi v{} 已下载并解压：{} 个文件 → {}（sha256 {}…，{:.1} MB{}）",
                            out.version,
                            out.files.len(),
                            out.extracted_dir.display(),
                            out.sha256.chars().take(12).collect::<String>(),
                            out.bytes as f64 / 1_048_576.0,
                            if out.already_present {
                                "，已存在未覆盖"
                            } else {
                                ""
                            }
                        );
                        self.push_log(line.clone());
                        self.message = Some((true, line));
                        self.download_result = Some(out);
                        self.refresh_downloaded();
                    }
                    Err(e) => {
                        self.push_log(format!("thsapi 下载失败：{e}"));
                        self.download_error = Some(e);
                    }
                },
            }
        }
    }

    // ---------- 渲染 ----------

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        self.poll();
        self.connection_card(ui);
        ui.add_space(10.0);
        match self.health.clone() {
            None => {
                self.guide_card(ui, None);
            }
            Some(Err(e)) => {
                self.error_card(ui, &e);
                ui.add_space(10.0);
                self.guide_card(ui, Some(&e));
            }
            Some(Ok(h)) => {
                self.status_card(ui, &h);
                ui.add_space(10.0);
                self.accounts_card(ui);
            }
        }
        ui.add_space(10.0);
        self.gate_card(ui);
        ui.add_space(10.0);
        self.upstream_card(ui);
        if !self.log.is_empty() {
            ui.add_space(10.0);
            self.log_card(ui);
        }
        self.confirm_modal(ui.ctx());
    }

    fn connection_card(&mut self, ui: &mut egui::Ui) {
        let mut do_test = false;
        let status = match (&self.busy, &self.health) {
            (Some("test"), _) => Some(("测试中…", STATUS_BUSY)),
            (_, Some(Ok(h))) if h.ok && h.connected => Some(("已连接", ACCENT)),
            (_, Some(Ok(_))) => Some(("券商未登录", UP)),
            (_, Some(Err(_))) => Some(("网关未运行", UP)),
            (_, None) => Some(("未测试", MUTED)),
        };
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                ui.label(RichText::new("网关地址").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.gateway_url)
                        .desired_width(260.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text(DEFAULT_GATEWAY_URL),
                );
                let busy = self.busy.is_some();
                let label = if self.busy == Some("test") {
                    "测试中…"
                } else {
                    "连接测试"
                };
                if primary_button_sized(ui, label, !busy, 96.0, 30.0) {
                    do_test = true;
                }
                if ghost_button(ui, "保存配置") {
                    self.save_config();
                }
                if let Some((text, color)) = status {
                    ui.add_space(4.0);
                    pill(ui, text, color);
                }
            });
            if self.busy == Some("test") {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("正在请求网关 /v1/health 与只读资金持仓（后台线程）…").size(FS_SMALL).color(MUTED));
                });
            }
            if let Some((ok, text)) = &self.message {
                let color = if *ok { ACCENT } else { UP };
                ui.label(RichText::new(text).size(FS_SMALL).color(color));
            }
            if let Some(e) = &self.config_msg {
                ui.label(RichText::new(e).size(FS_SMALL).color(UP));
            }
        });
        if do_test {
            self.start_test();
        }
    }

    fn error_card(&self, ui: &mut egui::Ui, err: &str) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                pill(ui, "网关未连接", UP);
                ui.label(RichText::new("界面不阻塞，可先按下方指引启动网关后重试").size(FS_SMALL).color(MUTED));
            });
            ui.add_space(4.0);
            ui.label(RichText::new(err).size(FS_SMALL).color(TEXT));
        });
    }

    fn guide_card(&self, ui: &mut egui::Ui, _err: Option<&str>) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "启动指引（网关未运行时）");
            ui.add_space(4.0);
            let steps = [
                "1. 启动同花顺客户端并登录券商账户；首次需运行 thsapi 解压目录中的 xdemo.exe 登录一次。",
                "2. 运行 luffy953/ths-trade 的本地网关 exe（默认监听 http://127.0.0.1:19312；网关 exe 由作者另行分发，本仓库不内置二进制）。",
                "3. 回到本页点击「连接测试」：成功后显示网关版本、授权到期、资金与持仓（只读）。",
            ];
            for s in steps {
                ui.label(RichText::new(s).size(FS_SMALL).color(TEXT));
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new("说明：本页不会自动下单；实盘下单开关默认关闭，开启需二次确认并受单笔数量 / 金额上限约束。")
                    .size(FS_MICRO)
                    .color(MUTED),
            );
        });
    }

    fn status_card(&self, ui: &mut egui::Ui, h: &Health) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "网关状态");
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                if !h.service.is_empty() {
                    pill(ui, &format!("服务 {}", h.service), ACCENT);
                }
                if !h.version.is_empty() {
                    pill(ui, &format!("网关版本 {}", h.version), MUTED);
                }
                if h.ok && h.connected {
                    pill(ui, "券商已连接", ACCENT);
                } else {
                    pill(ui, "券商未登录", UP);
                }
                if let Some(acct) = &h.account {
                    pill(ui, &format!("账号 {}", qths::mask_account(acct)), MUTED);
                }
                let lic = h.license.as_ref();
                let lic_ok = lic.map(|l| l.ok);
                let expire = lic
                    .and_then(|l| l.expire_date.clone())
                    .or_else(|| h.expire_date.clone());
                let remain = lic
                    .and_then(|l| l.remaining_days)
                    .or(h.remaining_days);
                match lic_ok {
                    Some(true) => {
                        pill(ui, "授权有效", ACCENT);
                    }
                    Some(false) => {
                        pill(ui, "授权失效 / 已过期", UP);
                    }
                    None => {}
                }
                if let Some(ed) = &expire {
                    let mut t = format!("授权到期 {ed}");
                    if let Some(d) = remain {
                        t.push_str(&format!("（剩余 {d} 天）"));
                    }
                    pill(ui, &t, if remain.map(|d| d < 0).unwrap_or(false) { UP } else { MUTED });
                }
            });
            if !(h.ok && h.connected) {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("网关已运行但券商客户端未登录：请先用 thsapi 的 xdemo.exe 登录一次同花顺，再点击「连接测试」。")
                        .size(FS_SMALL)
                        .color(UP),
                );
            }
        });
    }

    fn accounts_card(&self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "资金与持仓（只读）");
            ui.add_space(4.0);
            if let Some(de) = &self.data_error {
                ui.label(RichText::new(format!("部分只读数据获取失败：{de}")).size(FS_SMALL).color(UP));
            }
            ui.label(RichText::new("资金").size(FS_SMALL).color(MUTED));
            if self.balance.is_empty() {
                ui.label(RichText::new("网关未返回资金数据").size(FS_SMALL).color(FAINT));
            } else {
                for (i, b) in self.balance.iter().enumerate() {
                    if i > 0 {
                        hairline_soft(ui);
                    }
                    egui::Grid::new(format!("ths_bal_{i}"))
                        .num_columns(4)
                        .spacing([18.0, 5.0])
                        .show(ui, |ui| {
                            kv(ui, "资金账号", &b.account.as_deref().map(qths::mask_account).unwrap_or_else(|| "—".into()));
                            kv(ui, "可用资金", &opt_yuan(b.available_cash));
                            ui.end_row();
                            kv(ui, "资金余额", &opt_yuan(b.total_cash));
                            kv(ui, "证券市值", &opt_yuan(b.market_value));
                            ui.end_row();
                            kv(ui, "总资产", &opt_yuan(b.total_assets));
                            kv(ui, "币种", "CNY");
                            ui.end_row();
                        });
                }
            }
            ui.add_space(6.0);
            ui.label(RichText::new(format!("持仓（{} 只）", self.positions.len())).size(FS_SMALL).color(MUTED));
            if self.positions.is_empty() {
                ui.label(RichText::new("无持仓或网关未返回持仓数据").size(FS_SMALL).color(FAINT));
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("ths_pos_scroll")
                    .max_height(220.0)
                    .show(ui, |ui| {
                        egui::Grid::new("ths_pos_grid")
                            .num_columns(8)
                            .striped(true)
                            .spacing([18.0, 5.0])
                            .show(ui, |ui| {
                                for head in ["代码", "名称", "持仓", "可用", "成本", "现价", "市值", "盈亏"] {
                                    ui.label(RichText::new(head).size(FS_MICRO).color(MUTED));
                                }
                                ui.end_row();
                                for p in &self.positions {
                                    ui.label(mono(p.symbol.clone().unwrap_or_else(|| "—".into()), FS_SMALL, TEXT));
                                    ui.label(RichText::new(p.symbol_name.clone().unwrap_or_else(|| "—".into())).size(FS_SMALL).color(TEXT));
                                    ui.label(mono(opt_num(p.volume, 0), FS_SMALL, TEXT));
                                    ui.label(mono(opt_num(p.available_volume, 0), FS_SMALL, TEXT));
                                    ui.label(mono(opt_num(p.cost, 3), FS_SMALL, MUTED));
                                    ui.label(mono(opt_num(p.market_price, 3), FS_SMALL, TEXT));
                                    ui.label(mono(opt_yuan(p.value), FS_SMALL, TEXT));
                                    let pnl_color = p.pnl.map(sign_color).unwrap_or(MUTED);
                                    ui.label(mono(opt_yuan_signed(p.pnl), FS_SMALL, pnl_color));
                                    ui.end_row();
                                }
                            });
                    });
            }
            ui.add_space(6.0);
            ui.label(RichText::new(format!("当日委托（{} 笔，只读）", self.entrusts.len())).size(FS_SMALL).color(MUTED));
            if self.entrusts.is_empty() {
                ui.label(RichText::new("暂无委托或网关未返回委托数据").size(FS_SMALL).color(FAINT));
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("ths_entrust_scroll")
                    .max_height(180.0)
                    .show(ui, |ui| {
                        egui::Grid::new("ths_entrust_grid")
                            .num_columns(8)
                            .striped(true)
                            .spacing([16.0, 5.0])
                            .show(ui, |ui| {
                                for head in ["委托号", "代码", "名称", "方向", "价格", "数量", "成交", "状态"] {
                                    ui.label(RichText::new(head).size(FS_MICRO).color(MUTED));
                                }
                                ui.end_row();
                                for e in &self.entrusts {
                                    ui.label(mono(e.entrust_no.clone().unwrap_or_else(|| "—".into()), FS_MICRO, MUTED));
                                    ui.label(mono(e.symbol.clone().unwrap_or_else(|| "—".into()), FS_SMALL, TEXT));
                                    ui.label(RichText::new(e.symbol_name.clone().unwrap_or_else(|| "—".into())).size(FS_SMALL).color(TEXT));
                                    ui.label(RichText::new(value_text(e.direction.as_ref())).size(FS_SMALL).color(TEXT));
                                    ui.label(mono(opt_num(e.price, 3), FS_SMALL, TEXT));
                                    ui.label(mono(opt_num(e.volume, 0), FS_SMALL, TEXT));
                                    ui.label(mono(opt_num(e.filled, 0), FS_SMALL, MUTED));
                                    ui.label(RichText::new(value_text(e.status.as_ref())).size(FS_SMALL).color(MUTED));
                                    ui.end_row();
                                }
                            });
                    });
            }
        });
    }

    fn gate_card(&mut self, ui: &mut egui::Ui) {
        let enabled = self.config.trading_enabled;
        let audit_path = self
            .workspace
            .join(".cache")
            .join("qths")
            .join("audit.log");
        let cfg_path = qths::config_path(&self.workspace);
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "实盘下单安全闸门");
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                if enabled {
                    pill(ui, "实盘下单已开启", UP);
                } else {
                    pill(ui, "实盘下单已关闭（默认安全）", ACCENT);
                }
                if enabled {
                    if ghost_button(ui, "关闭实盘下单") {
                        self.set_trading(false);
                    }
                } else if primary_button_sized(ui, "开启实盘下单…", true, 124.0, 30.0) {
                    self.confirm_open = true;
                }
                if ghost_button(ui, "闸门自检") {
                    self.run_gate_selftest();
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                ui.label(RichText::new("单笔数量上限(股)").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.limit_amount)
                        .desired_width(72.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("100"),
                );
                ui.label(RichText::new("单笔金额上限(元)").size(FS_SMALL).color(MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut self.limit_notional)
                        .desired_width(100.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("10000"),
                );
                if ghost_button(ui, "保存上限") {
                    self.save_config();
                }
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!(
                    "默认关闭；仅当 {} 中 trading_enabled=true 且单笔数量 ≤ 上限、单笔金额 ≤ 上限时才放行买入/卖出/撤单；所有请求（含被拒）写入审计日志（账号脱敏）：{}",
                    cfg_path.display(),
                    audit_path.display()
                ))
                .size(FS_MICRO)
                .color(MUTED),
            );
            if !self.gate_results.is_empty() {
                ui.add_space(6.0);
                hairline_soft(ui);
                ui.add_space(4.0);
                ui.label(RichText::new("闸门自检结果（离线校验，不发网络请求）").size(FS_SMALL).color(MUTED));
                for c in &self.gate_results {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if c.ok {
                            pill(ui, "通过", ACCENT);
                        } else {
                            pill(ui, "未通过", UP);
                        }
                        ui.label(RichText::new(&c.name).size(FS_SMALL).color(TEXT));
                        let expect = if c.expect_allow { "期望放行" } else { "期望拒绝" };
                        let actual = if c.actual_allow { "实际放行" } else { "实际拒绝" };
                        ui.label(
                            mono(format!("{expect} / {actual} · {}", c.detail), FS_MICRO, MUTED),
                        );
                    });
                }
            }
        });
    }

    fn upstream_card(&mut self, ui: &mut egui::Ui) {
        let latest: Option<String> = self
            .update_check
            .as_ref()
            .and_then(|c| c.thsapi.as_ref())
            .and_then(|t| t.release_tag.clone())
            .or_else(|| {
                self.bundled
                    .as_ref()
                    .and_then(|b| b.thsapi.as_ref())
                    .and_then(|t| t.release_tag.clone())
            });
        let live = self.update_check.is_some();
        let has_update = match (&latest, &self.downloaded) {
            (Some(l), Some(d)) => version_cmp(l, d) > 0,
            (Some(_), None) => true,
            _ => false,
        };
        let published = self
            .update_check
            .as_ref()
            .and_then(|c| c.thsapi.as_ref())
            .and_then(|t| t.published_at.clone())
            .or_else(|| {
                self.bundled
                    .as_ref()
                    .and_then(|b| b.thsapi.as_ref())
                    .and_then(|t| t.published_at.clone())
            });
        let x64 = self
            .update_check
            .as_ref()
            .and_then(|c| c.thsapi.as_ref())
            .and_then(|t| t.assets.x64.clone())
            .or_else(|| {
                self.bundled
                    .as_ref()
                    .and_then(|b| b.thsapi.as_ref())
                    .and_then(|t| t.assets.x64.clone())
            });
        let tt = self
            .update_check
            .as_ref()
            .and_then(|c| c.ths_trade.clone())
            .or_else(|| self.bundled.as_ref().and_then(|b| b.ths_trade.clone()));
        let cache_root = self.workspace.join(".cache").join("upstream").join("thsapi");
        let busy = self.busy;

        let mut do_check = false;
        let mut do_download = false;

        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                section_title(ui, "thsapi 发行版（随上游自动更新）");
                if has_update {
                    pill(ui, "有更新", UP);
                } else if self.downloaded.is_some() && latest.is_some() {
                    pill(ui, "已是最新", ACCENT);
                }
                if !live {
                    pill_plain(ui, "内置清单 · 点「检查上游更新」获取实时");
                }
            });
            ui.add_space(4.0);
            egui::Grid::new("ths_upstream_grid")
                .num_columns(2)
                .spacing([18.0, 5.0])
                .show(ui, |ui| {
                    kv(ui, "已下载版本", &self.downloaded.clone().unwrap_or_else(|| "未下载".to_string()));
                    kv(
                        ui,
                        "最新版本",
                        &match (&latest, live) {
                            (Some(t), true) => format!("{t}（实时）"),
                            (Some(t), false) => format!("{t}（内置清单）"),
                            (None, _) => "—".to_string(),
                        },
                    );
                    ui.end_row();
                    kv(
                        ui,
                        "发布时间",
                        &published.unwrap_or_else(|| "—".to_string()),
                    );
                    kv(
                        ui,
                        "x64 资产",
                        &match &x64 {
                            Some(a) => format!(
                                "{} · {:.1} MB · sha256 {}…",
                                a.name,
                                a.size as f64 / 1_048_576.0,
                                a.sha256.chars().take(12).collect::<String>()
                            ),
                            None => "—".to_string(),
                        },
                    );
                    ui.end_row();
                    kv(ui, "ths-trade 上游", &match &tt {
                        Some(t) => {
                            let c = t
                                .commit
                                .clone()
                                .map(|s| s.chars().take(8).collect::<String>())
                                .unwrap_or_else(|| "—".into());
                            let msg = t.commit_message.clone().unwrap_or_default();
                            let msg: String = msg.chars().take(48).collect();
                            format!("{} @ {} · {} · {} 个接口", t.repo, c, msg, t.endpoints.len())
                        }
                        None => "—".to_string(),
                    });
                    kv(ui, "缓存目录", &cache_root.display().to_string());
                    ui.end_row();
                });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                let label = if busy == Some("update") {
                    "检查中…"
                } else {
                    "检查上游更新"
                };
                if ghost_button(ui, label) && busy.is_none() {
                    do_check = true;
                }
                if has_update && busy.is_none() {
                    if let Some(v) = &latest {
                        let text = format!("下载更新 {v}");
                        if primary_button_sized(ui, &text, true, 130.0, 30.0) {
                            do_download = true;
                        }
                    }
                }
                if let Some(b) = busy {
                    ui.spinner();
                    let what = match b {
                        "test" => "正在连接测试…",
                        "update" => "正在查询 GitHub 上游（后台线程）…",
                        "download" => "正在下载 thsapi（约 16 MB，后台线程）…",
                        _ => "处理中…",
                    };
                    ui.label(RichText::new(what).size(FS_SMALL).color(MUTED));
                }
            });
            if let Some(e) = &self.update_error {
                ui.label(RichText::new(format!("检查上游更新失败：{e}")).size(FS_SMALL).color(UP));
            }
            if let Some(e) = &self.download_error {
                ui.label(RichText::new(format!("下载 thsapi 失败：{e}")).size(FS_SMALL).color(UP));
            }
            if let Some(o) = &self.download_result {
                ui.label(
                    RichText::new(format!(
                        "已下载 v{}：{} 个文件 → {}（sha256 {}…，{:.1} MB{}）",
                        o.version,
                        o.files.len(),
                        o.extracted_dir.display(),
                        o.sha256.chars().take(12).collect::<String>(),
                        o.bytes as f64 / 1_048_576.0,
                        if o.already_present {
                            "，目录已存在未覆盖"
                        } else {
                            ""
                        }
                    ))
                    .size(FS_SMALL)
                    .color(ACCENT),
                );
            }
            ui.label(
                RichText::new("下载到 .cache/upstream/thsapi/<version>/，校验 sha256 后解压，已存在的版本目录不覆盖（避免覆盖正在使用的 DLL）。登录：运行解压目录中的 xdemo.exe 登录一次同花顺；网关 exe 由 luffy953/ths-trade 作者另行分发，本仓库不内置二进制。")
                    .size(FS_MICRO)
                    .color(MUTED),
            );
        });

        if do_check {
            self.start_update_check();
        }
        if do_download {
            if let Some(v) = latest {
                self.start_download(v);
            }
        }
    }

    fn log_card(&self, ui: &mut egui::Ui) {
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            section_title(ui, "最近操作");
            ui.add_space(4.0);
            let start = self.log.len().saturating_sub(8);
            for line in &self.log[start..] {
                ui.label(mono(line.clone(), FS_MICRO, MUTED));
            }
        });
    }

    fn confirm_modal(&mut self, ctx: &egui::Context) {
        if !self.confirm_open {
            return;
        }
        let mut cancel = false;
        let mut confirm = false;
        let lim = match self.parse_limits() {
            Ok((a, n)) => format!("单笔 ≤ {a} 股 且 单笔金额 ≤ {n:.0} 元"),
            Err(_) => format!(
                "单笔 ≤ {} 股 且 单笔金额 ≤ {:.0} 元（输入框中的上限无效，将回退已保存值）",
                self.config.max_order_amount, self.config.max_order_notional
            ),
        };
        egui::Window::new("确认开启实盘下单")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.set_max_width(440.0);
                ui.label(
                    RichText::new("开启后，本应用可通过本地网关向券商发送真实委托（买入 / 卖出 / 撤单）。")
                        .size(FS_BODY)
                        .color(TEXT),
                );
                ui.add_space(6.0);
                ui.label(RichText::new(format!("当前上限：{lim}；超出上限的委托仍会被安全闸门拒绝。")).size(FS_SMALL).color(MUTED));
                ui.label(
                    RichText::new("所有请求都会写入审计日志（账号脱敏）。请确认你已在券商端核对过资金与限额。")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if ghost_button(ui, "取消") {
                        cancel = true;
                    }
                    if primary_button_sized(ui, "确认开启实盘下单", true, 150.0, 30.0) {
                        confirm = true;
                    }
                });
            });
        if confirm {
            self.confirm_open = false;
            self.set_trading(true);
        } else if cancel {
            self.confirm_open = false;
        }
    }
}

// ---------- 后台：连接测试（health + 只读资金/持仓/委托） ----------

fn run_test(cfg: &ThsConfig, workspace: &std::path::Path) -> TestOutcome {
    let started = Instant::now();
    let url = cfg.normalized_base_url();
    let audit = Some(workspace.join(".cache").join("qths").join("audit.log"));
    let client = match ThsTradeClient::new(cfg.clone(), audit) {
        Ok(c) => c,
        Err(e) => {
            return TestOutcome {
                url,
                health: Err(e.to_string()),
                balance: Vec::new(),
                positions: Vec::new(),
                entrusts: Vec::new(),
                data_error: None,
                elapsed_ms: started.elapsed().as_millis(),
            };
        }
    };
    let health = match client.health() {
        Ok(h) => h,
        Err(e) => {
            return TestOutcome {
                url,
                health: Err(e.to_string()),
                balance: Vec::new(),
                positions: Vec::new(),
                entrusts: Vec::new(),
                data_error: None,
                elapsed_ms: started.elapsed().as_millis(),
            };
        }
    };
    let mut errs: Vec<String> = Vec::new();
    let balance = match client.balance() {
        Ok(v) => v,
        Err(e) => {
            errs.push(format!("资金：{e}"));
            Vec::new()
        }
    };
    let positions = match client.positions() {
        Ok(v) => v,
        Err(e) => {
            errs.push(format!("持仓：{e}"));
            Vec::new()
        }
    };
    let entrusts = match client.entrusts() {
        Ok(v) => v,
        Err(e) => {
            errs.push(format!("委托：{e}"));
            Vec::new()
        }
    };
    TestOutcome {
        url,
        health: Ok(health),
        balance,
        positions,
        entrusts,
        data_error: if errs.is_empty() {
            None
        } else {
            Some(errs.join("；"))
        },
        elapsed_ms: started.elapsed().as_millis(),
    }
}

// ---------- 小工具 ----------

fn kv(ui: &mut egui::Ui, k: &str, v: &str) {
    ui.label(RichText::new(k).size(FS_SMALL).color(MUTED));
    ui.label(RichText::new(v).size(FS_BODY).color(TEXT));
    ui.end_row();
}

fn opt_yuan(v: Option<f64>) -> String {
    match v {
        Some(x) => fmt_yuan(x),
        None => "—".to_string(),
    }
}

fn opt_yuan_signed(v: Option<f64>) -> String {
    match v {
        Some(x) => {
            if x > 0.0 {
                format!("+{}", fmt_yuan(x))
            } else {
                fmt_yuan(x)
            }
        }
        None => "—".to_string(),
    }
}

fn opt_num(v: Option<f64>, dec: usize) -> String {
    match v {
        Some(x) => fmt_num(x, dec),
        None => "—".to_string(),
    }
}

fn value_text(v: Option<&serde_json::Value>) -> String {
    match v {
        None => "—".to_string(),
        Some(serde_json::Value::Null) => "—".to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// 解析版本号数字段：`v1.0.7.31` → `[1, 0, 7, 31]`。
fn version_key(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<u64>().ok())
        .collect()
}

fn version_cmp(a: &str, b: &str) -> i32 {
    let ka = version_key(a);
    let kb = version_key(b);
    let n = ka.len().max(kb.len());
    for i in 0..n {
        let x = ka.get(i).copied().unwrap_or(0);
        let y = kb.get(i).copied().unwrap_or(0);
        if x != y {
            return if x > y { 1 } else { -1 };
        }
    }
    0
}
