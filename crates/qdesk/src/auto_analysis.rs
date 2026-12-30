//! 自动分析管线（tab = 8 实时页内）：政策动态 / 快讯要点摘要 + 盘中信号。
//!
//! 流程：采集（行情/新闻/政策，优先复用实时采集线程已落库的数据）→ 规则分类打分
//! （`qrealtime::classify_item` 对快讯，政策直接使用入库时的分类结果）→ 规则摘要抽取
//! → 生成盘中信号（叠加 t24 分钟级预测 `qengine::predict_latest`）→ 更新桌面端卡片。
//!
//! 设计约束：
//! - 后台线程运行，不阻塞 UI；网络/数据库/预测任一失败只记录错误并降级（保留上次结果）；
//! - 实时库只在写入/读取瞬间短暂打开（失败自动重试），不与实时采集线程长期抢写锁；
//! - 设置持久化在 `<workspace>/.cache/settings.json` 的 `auto_analysis` 段；
//! - 自动调度：启动后立即跑一轮；交易时段按 `trading_secs`（默认 60s）、非交易时段按
//!   `idle_secs`（默认 300s）定时运行；可开关、可手动「立即分析」。

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Margin, RichText, Vec2};
use qrealtime::time::{format_beijing, is_trading_session, now_unix};
use qrealtime::{
    classify_item, fetch_news_with, fetch_policy_with, fetch_quotes_with, HttpClient, HttpConfig,
    NewsItem, PolicyItem, Quote, RealtimeStore,
};

use crate::rt::{SignalRow, REALTIME_DB_LOCK};
use crate::theme::*;

const ANALYSIS_SHOW_DEFAULT: usize = 12;
const POLICY_SHOW_MAX: usize = 80;
const AUTO_NEWS_FETCH: usize = 80;
const AUTO_POLICY_FETCH: usize = 60;
const AUTO_NEWS_KEEP: usize = 120;
const AUTO_POLICY_KEEP: usize = 80;

/// 自动分析设置（持久化在 settings.json 的 `auto_analysis` 段）。
#[derive(Clone, Debug)]
pub struct AutoConfig {
    /// 是否启用自动定时分析（关闭后仍可手动「立即分析」）。
    pub enabled: bool,
    /// 交易时段自动分析间隔（秒）。
    pub trading_secs: i64,
    /// 非交易时段自动分析间隔（秒）。
    pub idle_secs: i64,
    /// 是否结合 t24 分钟级预测生成盘中信号。
    pub include_prediction: bool,
    /// 分钟级预测候选池大小。
    pub universe: usize,
    /// 分钟级预测输出条数。
    pub top_n: usize,
}

impl Default for AutoConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            trading_secs: 60,
            idle_secs: 300,
            include_prediction: true,
            universe: 60,
            top_n: 10,
        }
    }
}

fn settings_path() -> std::path::PathBuf {
    qcore::workspace_root()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".cache")
        .join("settings.json")
}

/// 从 settings.json 的 JSON 值解析 `auto_analysis` 段（纯函数，便于单测）。
pub fn parse_config(v: &serde_json::Value) -> AutoConfig {
    let mut cfg = AutoConfig::default();
    let Some(sec) = v.get("auto_analysis") else {
        return cfg;
    };
    if let Some(b) = sec.get("enabled").and_then(|x| x.as_bool()) {
        cfg.enabled = b;
    }
    if let Some(n) = sec.get("trading_secs").and_then(|x| x.as_i64()) {
        cfg.trading_secs = n.clamp(15, 3600);
    }
    if let Some(n) = sec.get("idle_secs").and_then(|x| x.as_i64()) {
        cfg.idle_secs = n.clamp(30, 3600);
    }
    if let Some(b) = sec.get("include_prediction").and_then(|x| x.as_bool()) {
        cfg.include_prediction = b;
    }
    if let Some(n) = sec.get("universe").and_then(|x| x.as_u64()) {
        cfg.universe = (n as usize).clamp(10, 500);
    }
    if let Some(n) = sec.get("top_n").and_then(|x| x.as_u64()) {
        cfg.top_n = (n as usize).clamp(1, 50);
    }
    cfg
}

/// 把配置写入 JSON 对象（保留其它段，纯函数）。
pub fn merge_config(root: &mut serde_json::Value, cfg: &AutoConfig) {
    if !root.is_object() {
        *root = serde_json::json!({});
    }
    if let Some(obj) = root.as_object_mut() {
        obj.insert(
            "auto_analysis".to_string(),
            serde_json::json!({
                "enabled": cfg.enabled,
                "trading_secs": cfg.trading_secs,
                "idle_secs": cfg.idle_secs,
                "include_prediction": cfg.include_prediction,
                "universe": cfg.universe,
                "top_n": cfg.top_n,
            }),
        );
    }
}

fn load_config() -> AutoConfig {
    let path = settings_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return AutoConfig::default();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return AutoConfig::default();
    };
    parse_config(&v)
}

fn save_config(cfg: &AutoConfig) {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut root = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    merge_config(&mut root, cfg);
    if let Ok(text) = serde_json::to_string_pretty(&root) {
        let _ = std::fs::write(&path, text);
    }
}

/// 自动分析调度：启动（last_run=None）立即运行；之后交易时段按 trading_secs、
/// 非交易时段按 idle_secs 运行；关闭时从不自动运行。时钟回拨（now < last）也触发。
pub fn should_auto_run(
    now: i64,
    enabled: bool,
    last_run: Option<i64>,
    trading_secs: i64,
    idle_secs: i64,
) -> bool {
    if !enabled {
        return false;
    }
    match last_run {
        None => true,
        Some(last) => {
            let interval = if is_trading_session(now) {
                trading_secs.max(5)
            } else {
                idle_secs.max(10)
            };
            now < last || now - last >= interval
        }
    }
}

/// 自动分析的输入快照（自选股 + 策略信号），由 UI 每帧同步。
#[derive(Clone, Default)]
pub struct AutoInputs {
    pub watchlist: Vec<String>,
    pub signals: Vec<SignalRow>,
    /// 实时采集线程是否在运行：在运行时行情/快讯已由它落库，管线只补政策并读库。
    pub rt_running: bool,
}

/// 一条规则摘要分析结果（政策或快讯）。
#[derive(Clone, Debug)]
pub struct AnalysisItem {
    pub id: String,
    /// "政策" / "快讯"
    pub kind: String,
    pub ts: i64,
    pub source: String,
    pub source_label: String,
    pub title: String,
    pub bullets: Vec<String>,
    pub tags: Vec<String>,
    pub stocks: Vec<String>,
    pub sentiment: f64,
    pub sentiment_label: String,
    pub importance: u8,
    pub category: String,
    pub url: String,
    /// 命中自选股的代码。
    pub matched_watch: Vec<String>,
    /// 命中策略信号的标签（如「持仓 · 双均线」「选股 #1」）。
    pub matched_signals: Vec<String>,
}

/// 盘中信号（规则 + 分钟预测 + 自选/策略信号联动）。
#[derive(Clone, Debug)]
pub struct AutoSignal {
    pub code: String,
    pub name: String,
    /// 偏多 / 中性 / 偏空
    pub direction: String,
    /// 0..100，50 中性。
    pub score: f64,
    pub confidence: f64,
    pub sources: Vec<String>,
    pub detail: String,
}

/// 一轮自动分析的完整结果。
#[derive(Clone)]
pub struct AutoOutcome {
    pub at: i64,
    pub secs: f32,
    pub quotes: usize,
    pub news_new: usize,
    pub policy_new: usize,
    pub analysis: Vec<AnalysisItem>,
    pub signals: Vec<AutoSignal>,
    pub prediction_note: String,
    pub errors: Vec<String>,
    /// 本轮读取到的最新政策快照（供实时页「政策动态」卡片展示）。
    pub policy: Vec<PolicyItem>,
    /// 本轮读取到的最新快讯快照（实时采集暂停时可用于补展示）。
    pub news: Vec<NewsItem>,
}

enum AutoMsg {
    Progress(String),
    Done(AutoOutcome),
    Failed(String),
}

// ---------------------------------------------------------------------------
// 纯函数：摘要抽取 / 分类分析 / 信号生成
// ---------------------------------------------------------------------------

const SUMMARY_KEYWORDS: &[&str] = &[
    "政策", "支持", "鼓励", "加快", "推动", "实施", "意见", "通知", "决定", "部署", "监管",
    "央行", "降准", "降息", "利率", "财政", "补贴", "减税", "规划", "试点", "扩大", "增长",
    "下降", "上涨", "下跌", "盈利", "预增", "预减", "中标", "签约", "合同", "投资", "回购",
    "分红", "业绩", "同比", "环比", "亿元", "万元",
];

fn clean_title(s: &str) -> String {
    s.trim()
        .trim_matches(|c| c == '【' || c == '】' || c == '[' || c == ']')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn clip_text(s: &str, max_chars: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max_chars {
        one
    } else {
        format!("{}…", one.chars().take(max_chars).collect::<String>())
    }
}

/// 政策动态的稳定键（展开集合 / 控件 id）：优先内容哈希，其次 来源:id:ts，最后 来源:ts:标题。
fn policy_key(p: &PolicyItem) -> String {
    let h = p.hash.trim();
    if !h.is_empty() {
        return format!("p:{h}");
    }
    let id = p.id.trim();
    if !id.is_empty() {
        return format!("{}:{}:{}", p.source, id, p.ts);
    }
    format!("{}:{}:{}", p.source, p.ts, p.title.trim())
}

/// 规则抽取摘要要点：按句切分，按关键词/数字/位置打分选前 `max_bullets` 句（保持原文顺序）。
/// 正文为空时退化为标题（或空）。
pub fn extract_summary(title: &str, content: &str, max_bullets: usize) -> Vec<String> {
    if max_bullets == 0 {
        return Vec::new();
    }
    let text = content.trim();
    if text.is_empty() {
        let t = clean_title(title);
        return if t.is_empty() {
            Vec::new()
        } else {
            vec![clip_text(&t, 80)]
        };
    }
    let mut sents: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if matches!(ch, '。' | '！' | '？' | '；' | '!' | '?' | ';' | '\n') {
            let s = cur.trim().to_string();
            if !s.is_empty() {
                sents.push(s);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let tail = cur.trim().to_string();
    if !tail.is_empty() {
        sents.push(tail);
    }
    if sents.is_empty() {
        return vec![clip_text(text, 80)];
    }
    let mut cand: Vec<(usize, f64, String)> = Vec::new();
    for (i, s) in sents.iter().enumerate() {
        let clean = s.split_whitespace().collect::<Vec<_>>().join(" ");
        let n = clean.chars().count();
        if n < 6 {
            continue;
        }
        let mut score = 0.0;
        if i == 0 {
            score += 1.5;
        }
        for kw in SUMMARY_KEYWORDS {
            if clean.contains(kw) {
                score += 1.0;
            }
        }
        if clean.chars().any(|c| c.is_ascii_digit()) {
            score += 0.8;
        }
        if clean.contains('%') || clean.contains('亿') || clean.contains('万') {
            score += 0.6;
        }
        if n > 120 {
            score -= 0.5;
        }
        cand.push((i, score, clean));
    }
    if cand.is_empty() {
        return vec![clip_text(&sents[0], 80)];
    }
    cand.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    let mut picked: Vec<(usize, String)> = cand
        .into_iter()
        .take(max_bullets)
        .map(|(i, _, s)| (i, clip_text(&s, 80)))
        .collect();
    picked.sort_by_key(|(i, _)| *i);
    picked.into_iter().map(|(_, s)| s).collect()
}

fn news_source_label(src: &str) -> &'static str {
    match src {
        "cls" => "财联社",
        "eastmoney" => "东财",
        "sina7x24" => "新浪",
        _ => "快讯",
    }
}

fn policy_source_label(src: &str) -> &'static str {
    match src {
        "govcn" => "中国政府网",
        "csrc" => "证监会",
        "csrc_policy" => "证监会政策文件",
        "pbc" => "中国人民银行",
        "ndrc" => "国家发展改革委",
        "mof" => "财政部",
        "sse" => "上交所",
        "szse" => "深交所",
        "eastmoney" => "东方财富宏观",
        "cls" => "财联社电报",
        _ => "政策源",
    }
}

fn match_links(
    item_codes: &[String],
    title: &str,
    content: &str,
    watchlist: &[String],
    signals: &[SignalRow],
) -> (Vec<String>, Vec<String>) {
    let text = format!("{title} {content}");
    let mut matched_watch = Vec::new();
    for code in watchlist {
        let digits = code.split('.').next().unwrap_or("");
        if item_codes.iter().any(|c| c == code)
            || (!digits.is_empty() && text.contains(digits))
        {
            matched_watch.push(code.clone());
        }
    }
    let mut matched_signals: Vec<String> = Vec::new();
    for s in signals {
        let digits = s.code.split('.').next().unwrap_or("");
        if (item_codes.iter().any(|c| c == &s.code)
            || (!digits.is_empty() && text.contains(digits)))
            && !matched_signals.contains(&s.label)
        {
            matched_signals.push(s.label.clone());
        }
    }
    (matched_watch, matched_signals)
}

/// 快讯规则分析：`classify_item` 分类打分 + 摘要抽取 + 自选/信号联动。
pub fn analyze_news(n: &NewsItem, watchlist: &[String], signals: &[SignalRow]) -> AnalysisItem {
    let cls = classify_item(&n.source, &n.title, &n.content);
    let (matched_watch, matched_signals) =
        match_links(&cls.stocks, &n.title, &n.content, watchlist, signals);
    AnalysisItem {
        id: n.hash.clone(),
        kind: "快讯".to_string(),
        ts: n.ts,
        source: n.source.clone(),
        source_label: news_source_label(&n.source).to_string(),
        title: clean_title(&n.title),
        bullets: extract_summary(&n.title, &n.content, 2),
        tags: cls.tags,
        stocks: cls.stocks,
        sentiment: cls.sentiment,
        sentiment_label: cls.sentiment_label,
        importance: cls.importance,
        category: cls.category.name().to_string(),
        url: n.url.clone(),
        matched_watch,
        matched_signals,
    }
}

/// 政策规则分析：直接使用入库时的分类/标签/关联股/情绪/重要度 + 摘要抽取。
pub fn analyze_policy(p: &PolicyItem, watchlist: &[String], signals: &[SignalRow]) -> AnalysisItem {
    let (matched_watch, matched_signals) =
        match_links(&p.stocks, &p.title, &p.content, watchlist, signals);
    let bullets = if p.content.trim().is_empty() {
        let mut b = vec![format!(
            "{} · 重要度 {}/100 · {}",
            p.category.name(),
            p.importance,
            if p.tags.is_empty() {
                "暂无主题标签".to_string()
            } else {
                format!("主题：{}", p.tags.join("、"))
            }
        )];
        if p.stocks.is_empty() {
            b.push("未识别到明确关联个股".to_string());
        } else {
            b.push(format!("关联个股：{}", p.stocks.join("、")));
        }
        b
    } else {
        extract_summary(&p.title, &p.content, 2)
    };
    AnalysisItem {
        id: p.hash.clone(),
        kind: "政策".to_string(),
        ts: p.ts,
        source: p.source.clone(),
        source_label: policy_source_label(&p.source).to_string(),
        title: clean_title(&p.title),
        bullets,
        tags: p.tags.clone(),
        stocks: p.stocks.clone(),
        sentiment: p.sentiment,
        sentiment_label: p.sentiment_label.clone(),
        importance: p.importance,
        category: p.category.name().to_string(),
        url: p.url.clone(),
        matched_watch,
        matched_signals,
    }
}

/// 合并政策与快讯分析，按重要度降序、时间降序取前 `limit` 条。
pub fn analyze_all(
    news: &[NewsItem],
    policies: &[PolicyItem],
    watchlist: &[String],
    signals: &[SignalRow],
    limit: usize,
) -> Vec<AnalysisItem> {
    let mut items: Vec<AnalysisItem> = Vec::with_capacity(news.len() + policies.len());
    for p in policies {
        items.push(analyze_policy(p, watchlist, signals));
    }
    for n in news {
        items.push(analyze_news(n, watchlist, signals));
    }
    items.sort_by(|a, b| b.importance.cmp(&a.importance).then(b.ts.cmp(&a.ts)));
    items.truncate(limit);
    items
}

#[derive(Default)]
struct Acc {
    score_w: f64,
    weight: f64,
    sources: Vec<String>,
    reasons: Vec<String>,
    name: String,
    pred_conf: Option<f64>,
    policy_hits: usize,
    news_hits: usize,
    has_signal: bool,
    is_watch: bool,
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !v.contains(&s) {
        v.push(s);
    }
}

/// 生成盘中信号：分钟级预测（若有）+ 政策/快讯命中（情绪×重要度）+ 策略信号 + 自选股。
/// 按偏离中性的幅度降序输出前 `limit` 条。
pub fn generate_signals(
    analysis: &[AnalysisItem],
    watchlist: &[String],
    signals: &[SignalRow],
    prediction: Option<&qengine::PredictionSnapshot>,
    limit: usize,
) -> Vec<AutoSignal> {
    let mut map: BTreeMap<String, Acc> = BTreeMap::new();

    if let Some(snap) = prediction {
        for p in &snap.predictions {
            if p.symbol.trim().is_empty() {
                continue;
            }
            let acc = map.entry(p.symbol.clone()).or_default();
            if !p.name.is_empty() {
                acc.name = p.name.clone();
            }
            let conf = p.confidence.clamp(0.0, 1.0);
            let w = 0.5 + conf * 0.5;
            acc.score_w += p.score.clamp(0.0, 100.0) * w;
            acc.weight += w;
            acc.pred_conf = Some(conf);
            push_unique(&mut acc.sources, "分钟预测".to_string());
            if !p.reason.trim().is_empty() {
                push_unique(&mut acc.reasons, format!("分钟预测：{}", clip_text(&p.reason, 42)));
            }
        }
    }

    for item in analysis {
        if item.stocks.is_empty() {
            continue;
        }
        if item.importance < 20 && item.sentiment.abs() < 0.2 {
            continue;
        }
        let w = (item.importance.max(10) as f64 / 100.0) * 1.2;
        let signed = 50.0 + item.sentiment.clamp(-1.0, 1.0) * 25.0;
        for code in &item.stocks {
            let acc = map.entry(code.clone()).or_default();
            acc.score_w += signed * w;
            acc.weight += w;
            if item.kind == "政策" {
                acc.policy_hits += 1;
            } else {
                acc.news_hits += 1;
            }
            push_unique(
                &mut acc.reasons,
                format!(
                    "{}（{}·重要度{}）：{}",
                    item.kind,
                    item.sentiment_label,
                    item.importance,
                    clip_text(&item.title, 26)
                ),
            );
        }
    }

    for s in signals {
        if s.code.trim().is_empty() {
            continue;
        }
        let acc = map.entry(s.code.clone()).or_default();
        acc.has_signal = true;
        acc.score_w += 52.0 * 0.5;
        acc.weight += 0.5;
        push_unique(&mut acc.sources, "策略信号".to_string());
        push_unique(
            &mut acc.reasons,
            format!("{}：{}", s.label, clip_text(&s.detail, 36)),
        );
    }

    for code in watchlist {
        if code.trim().is_empty() {
            continue;
        }
        let acc = map.entry(code.clone()).or_default();
        acc.is_watch = true;
        if acc.weight == 0.0 {
            acc.score_w += 50.0;
            acc.weight += 0.6;
        }
        push_unique(&mut acc.sources, "自选".to_string());
    }

    let mut out: Vec<AutoSignal> = map
        .into_iter()
        .map(|(code, mut acc)| {
            if acc.policy_hits > 0 {
                push_unique(&mut acc.sources, format!("政策×{}", acc.policy_hits));
            }
            if acc.news_hits > 0 {
                push_unique(&mut acc.sources, format!("快讯×{}", acc.news_hits));
            }
            if acc.has_signal {
                // 已在 sources 中。
            }
            let raw = if acc.weight > 0.0 {
                acc.score_w / acc.weight
            } else {
                50.0
            };
            let score = raw.clamp(0.0, 100.0);
            let direction = if score >= 55.0 {
                "偏多"
            } else if score <= 45.0 {
                "偏空"
            } else {
                "中性"
            };
            let base = 0.2 + 0.5 * (acc.weight / (acc.weight + 2.0));
            let confidence = (base + acc.pred_conf.unwrap_or(0.0) * 0.3).clamp(0.05, 0.95);
            let mut reasons = acc.reasons;
            reasons.truncate(3);
            AutoSignal {
                code,
                name: acc.name,
                direction: direction.to_string(),
                score,
                confidence,
                sources: acc.sources,
                detail: reasons.join("；"),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        let da = (a.score - 50.0).abs();
        let db = (b.score - 50.0).abs();
        db.partial_cmp(&da)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(a.code.cmp(&b.code))
    });
    out.truncate(limit);
    out
}

// ---------------------------------------------------------------------------
// 采集 + 分析一轮
// ---------------------------------------------------------------------------

fn open_store_retry() -> Result<RealtimeStore, String> {
    let mut last_err = String::new();
    for attempt in 0..5 {
        match RealtimeStore::open_default() {
            Ok(s) => return Ok(s),
            Err(e) => {
                last_err = format!("{e:#}");
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    Err(last_err)
}

fn auto_client() -> HttpClient {
    let cfg = HttpConfig {
        timeout: Duration::from_secs(4),
        retries: 0,
        backoff: Duration::from_millis(120),
        ..Default::default()
    };
    HttpClient::new(cfg).unwrap_or_else(|_| HttpClient::default_client())
}

/// 运行一轮：采集行情/快讯/政策 → 规则分析 → 分钟预测 → 生成盘中信号。
/// 任一环节失败都记录到 `errors` 并降级，不中断其它环节。
pub fn run_once(root: &str, cfg: &AutoConfig, inputs: &AutoInputs) -> Result<AutoOutcome, String> {
    let t0 = Instant::now();
    let client = auto_client();
    let mut errors: Vec<String> = Vec::new();
    let mut quotes_new = 0usize;
    let mut news_new = 0usize;
    let mut policy_new = 0usize;

    // 1) 网络抓取放在实时库之外，缩短持锁时间；实时采集线程在跑时行情/快讯复用它已落库的数据。
    let mut fetched_quotes: Option<Vec<Quote>> = None;
    let mut fetched_news: Option<Vec<NewsItem>> = None;
    if !inputs.rt_running {
        if !inputs.watchlist.is_empty() {
            match fetch_quotes_with(&client, &inputs.watchlist) {
                Ok(q) => fetched_quotes = Some(q),
                Err(e) => errors.push(format!("行情抓取失败：{e:#}")),
            }
        }
        match fetch_news_with(&client, AUTO_NEWS_FETCH) {
            Ok(n) => fetched_news = Some(n),
            Err(e) => errors.push(format!("快讯抓取失败：{e:#}")),
        }
    }
    let fetched_policy: Option<Vec<PolicyItem>> = match fetch_policy_with(&client, AUTO_POLICY_FETCH) {
        Ok(p) => Some(p),
        Err(e) => {
            errors.push(format!("政策抓取失败：{e:#}"));
            None
        }
    };

    // 2) 短暂打开实时库：写入本轮抓取结果并读取最新快照；失败则用本轮内存数据降级分析。
    let mut news: Vec<NewsItem> = Vec::new();
    let mut policies: Vec<PolicyItem> = Vec::new();
    let mut quotes: Vec<Quote> = Vec::new();
    // 与 rt 采集线程串行化同一进程内的实时库打开/读写，避免 DuckDB 进程内文件锁冲突。
    let db_guard = REALTIME_DB_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match open_store_retry() {
        Ok(store) => {
            if let Some(q) = &fetched_quotes {
                match store.upsert_quotes(q) {
                    Ok(n) => quotes_new = n,
                    Err(e) => errors.push(format!("行情写库失败：{e:#}")),
                }
            }
            if let Some(n) = &fetched_news {
                match store.insert_news(n) {
                    Ok(w) => news_new = w,
                    Err(e) => errors.push(format!("快讯写库失败：{e:#}")),
                }
            }
            if let Some(p) = &fetched_policy {
                match store.insert_policy(p) {
                    Ok(w) => policy_new = w,
                    Err(e) => errors.push(format!("政策写库失败：{e:#}")),
                }
            }
            quotes = store
                .latest_quotes()
                .unwrap_or_else(|_| fetched_quotes.clone().unwrap_or_default());
            news = store
                .latest_news(AUTO_NEWS_KEEP)
                .unwrap_or_else(|_| fetched_news.clone().unwrap_or_default());
            policies = store
                .latest_policy(AUTO_POLICY_KEEP)
                .unwrap_or_else(|_| fetched_policy.clone().unwrap_or_default());
        }
        Err(e) => {
            errors.push(format!("实时库被占用或打开失败（已降级为内存分析）：{e}"));
            quotes = fetched_quotes.clone().unwrap_or_default();
            news = fetched_news.clone().unwrap_or_default();
            policies = fetched_policy.clone().unwrap_or_default();
            if quotes.is_empty() && news.is_empty() && policies.is_empty() {
                return Err(format!("无可用数据：{e}"));
            }
        }
    }
    drop(db_guard);
    if news.len() > AUTO_NEWS_KEEP {
        news.truncate(AUTO_NEWS_KEEP);
    }
    if policies.len() > AUTO_POLICY_KEEP {
        policies.truncate(AUTO_POLICY_KEEP);
    }

    // 3) 规则分析（摘要要点 + 分类打分 + 自选/信号联动）。
    let analysis = analyze_all(&news, &policies, &inputs.watchlist, &inputs.signals, 60);

    // 4) 分钟级预测（t24），失败降级为纯规则信号。
    let mut prediction_note = String::new();
    let mut prediction: Option<qengine::PredictionSnapshot> = None;
    if cfg.include_prediction {
        let ticks: Vec<(String, qengine::LiveTick)> = quotes
            .iter()
            .filter(|q| q.price > 0.0)
            .map(|q| {
                (
                    q.code.clone(),
                    qengine::LiveTick {
                        price: q.price,
                        open: q.open,
                        high: q.high,
                        low: q.low,
                        prev_close: q.prev_close,
                        volume: q.volume,
                        amount: q.amount,
                        ts: q.ts,
                    },
                )
            })
            .collect();
        match qengine::predict_latest(
            Path::new(root),
            cfg.universe.max(1),
            cfg.top_n.max(1),
            &ticks,
        ) {
            Ok(snap) => {
                prediction_note = format!(
                    "分钟级预测 {} 只（{}）",
                    snap.predictions.len(),
                    snap.source_note
                );
                prediction = Some(snap);
            }
            Err(e) => {
                let msg = format!("分钟级预测不可用（已降级为规则信号）：{e:#}");
                prediction_note = msg.clone();
                errors.push(msg);
            }
        }
    } else {
        prediction_note = "未启用分钟级预测".to_string();
    }

    // 5) 生成盘中信号。
    let signals = generate_signals(
        &analysis,
        &inputs.watchlist,
        &inputs.signals,
        prediction.as_ref(),
        20,
    );

    Ok(AutoOutcome {
        at: now_unix(),
        secs: t0.elapsed().as_secs_f32(),
        quotes: quotes.len(),
        news_new,
        policy_new,
        analysis,
        signals,
        prediction_note,
        errors,
        policy: policies,
        news,
    })
}

fn auto_loop(
    tx: Sender<AutoMsg>,
    root: String,
    inputs: Arc<Mutex<AutoInputs>>,
    cfg: Arc<Mutex<AutoConfig>>,
    stop: Arc<AtomicBool>,
    trigger: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    let mut last_run: Option<i64> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let cfg_now = cfg.lock().map(|c| c.clone()).unwrap_or_default();
        let now = now_unix();
        let force = trigger.swap(false, Ordering::SeqCst);
        let due = should_auto_run(
            now,
            cfg_now.enabled,
            last_run,
            cfg_now.trading_secs,
            cfg_now.idle_secs,
        );
        if force || due {
            let _ = tx.send(AutoMsg::Progress(
                "采集行情与新闻/政策 · 分类打分 · 生成盘中信号…".to_string(),
            ));
            ctx.request_repaint();
            let snap = inputs.lock().map(|i| i.clone()).unwrap_or_default();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_once(&root, &cfg_now, &snap)
            }));
            last_run = Some(now_unix());
            match result {
                Ok(Ok(out)) => {
                    let _ = tx.send(AutoMsg::Done(out));
                }
                Ok(Err(e)) => {
                    let _ = tx.send(AutoMsg::Failed(format!("{e:#}")));
                }
                Err(_) => {
                    let _ = tx.send(AutoMsg::Failed(
                        "自动分析线程异常（已降级，稍后重试）".to_string(),
                    ));
                }
            }
            ctx.request_repaint();
        }
        for _ in 0..5 {
            if stop.load(Ordering::SeqCst) || trigger.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

// ---------------------------------------------------------------------------
// UI 状态
// ---------------------------------------------------------------------------

pub struct AutoState {
    ctx: egui::Context,
    rx: Receiver<AutoMsg>,
    root: String,
    inputs: Arc<Mutex<AutoInputs>>,
    cfg_shared: Arc<Mutex<AutoConfig>>,
    stop: Arc<AtomicBool>,
    trigger: Arc<AtomicBool>,
    started: bool,
    running: bool,
    pub cfg: AutoConfig,
    pub last: Option<AutoOutcome>,
    pub last_error: Option<String>,
    pub progress: String,
    pub busy: bool,
    pub last_run_at: Option<i64>,
    pub last_secs: Option<f32>,
    /// 实时页「政策动态」卡片展示的最新政策快照。
    pub policy: Vec<PolicyItem>,
    pub policy_filter: usize,
    pub policy_kw: String,
    /// 已展开全文的政策动态（键为 [`policy_key`]；政策列表更新后清理不存在的键）。
    pub policy_expanded: HashSet<String>,
    /// 自动分析卡：全部/政策/快讯 筛选。
    pub kind_filter: usize,
    pub kw: String,
    pub expanded: bool,
}

impl AutoState {
    pub fn new(ctx: egui::Context) -> Self {
        let cfg = load_config();
        let (tx, rx) = mpsc::channel::<AutoMsg>();
        drop(tx);
        Self {
            ctx,
            rx,
            root: String::new(),
            inputs: Arc::new(Mutex::new(AutoInputs::default())),
            cfg_shared: Arc::new(Mutex::new(cfg.clone())),
            stop: Arc::new(AtomicBool::new(true)),
            trigger: Arc::new(AtomicBool::new(false)),
            started: false,
            running: false,
            cfg,
            last: None,
            last_error: None,
            progress: String::new(),
            busy: false,
            last_run_at: None,
            last_secs: None,
            policy: Vec::new(),
            policy_filter: 0,
            policy_kw: String::new(),
            policy_expanded: HashSet::new(),
            kind_filter: 0,
            kw: String::new(),
            expanded: false,
        }
    }

    pub fn set_policy(&mut self, policy: Vec<PolicyItem>) {
        if !policy.is_empty() {
            let keys: HashSet<String> = policy.iter().map(policy_key).collect();
            self.policy_expanded.retain(|k| keys.contains(k));
            self.policy = policy;
        }
    }

    pub fn set_root(&mut self, root: &str) {
        self.root = root.to_string();
    }

    pub fn set_inputs(&mut self, watchlist: &[String], signals: &[SignalRow], rt_running: bool) {
        if let Ok(mut g) = self.inputs.lock() {
            g.watchlist = watchlist.to_vec();
            g.signals = signals.to_vec();
            g.rt_running = rt_running;
        }
    }

    fn apply_cfg(&self) {
        if let Ok(mut g) = self.cfg_shared.lock() {
            *g = self.cfg.clone();
        }
        save_config(&self.cfg);
    }

    /// 启动后台自动分析线程（若已启动则无操作）。`enabled=false` 时线程待机，仅手动触发会运行。
    pub fn start_loop(&mut self) {
        if self.running || self.root.trim().is_empty() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let trigger = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<AutoMsg>();
        self.rx = rx;
        self.stop = stop.clone();
        self.trigger = trigger.clone();
        self.running = true;
        self.started = true;
        self.progress = if self.cfg.enabled {
            "自动分析已启动：首轮采集与分析中…".to_string()
        } else {
            "自动分析已关闭（可点「立即分析」手动运行）".to_string()
        };
        let root = self.root.clone();
        let inputs = self.inputs.clone();
        let cfg = self.cfg_shared.clone();
        if let Ok(mut g) = self.cfg_shared.lock() {
            *g = self.cfg.clone();
        }
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            auto_loop(tx, root, inputs, cfg, stop, trigger, ctx);
        });
    }

    pub fn trigger_now(&mut self) {
        if self.root.trim().is_empty() {
            self.last_error = Some("未找到行情数据目录，无法运行自动分析".to_string());
            return;
        }
        if !self.running {
            self.start_loop();
        }
        self.trigger.store(true, Ordering::SeqCst);
        self.ctx.request_repaint();
    }

    pub fn poll(&mut self) {
        let mut msgs = Vec::new();
        while let Ok(m) = self.rx.try_recv() {
            msgs.push(m);
        }
        for m in msgs {
            match m {
                AutoMsg::Progress(p) => {
                    self.busy = true;
                    self.progress = p;
                }
                AutoMsg::Done(out) => {
                    self.busy = false;
                    self.last_run_at = Some(out.at);
                    self.last_secs = Some(out.secs);
                    self.last_error = None;
                    self.progress.clear();
                    if !out.policy.is_empty() {
                        let keys: HashSet<String> = out.policy.iter().map(policy_key).collect();
                        self.policy_expanded.retain(|k| keys.contains(k));
                        self.policy = out.policy.clone();
                    }
                    self.last = Some(out);
                }
                AutoMsg::Failed(e) => {
                    self.busy = false;
                    self.last_error = Some(e);
                    self.progress.clear();
                }
            }
        }
    }

    pub fn finished_once(&self) -> bool {
        self.last.is_some() || self.last_error.is_some()
    }

    pub fn ready_for_shot(&self) -> bool {
        !self.started || !self.cfg.enabled || self.finished_once()
    }

    // ---------- 政策动态卡片 ----------

    pub fn policy_ui(&mut self, ui: &mut egui::Ui, watchlist: &[String]) -> Option<String> {
        let mut to_add: Option<String> = None;
        let policies = self.policy.clone();
        let mut filter = self.policy_filter;
        let mut kw_input = self.policy_kw.clone();
        let mut expanded_set: HashSet<String> = self.policy_expanded.clone();
        let mut toggled: Option<String> = None;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                section_title(ui, "政策动态（官方政策 · 规则分类/标签/关联股/情绪/重要度）");
                let cats = ["全部", "政策", "宏观", "行业", "公司", "市场", "其他"];
                for (i, name) in cats.iter().enumerate() {
                    if chip_button(ui, name, filter == i) {
                        filter = i;
                    }
                }
                ui.add(
                    egui::TextEdit::singleline(&mut kw_input)
                        .desired_width(180.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("关键词筛选（如：降准 / 证监会）"),
                );
                if !kw_input.is_empty() && ghost_button(ui, "清除") {
                    kw_input.clear();
                }
                ui.label(
                    RichText::new(format!("展示 {} 条 · 点击条目展开/收起全文", policies.len()))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            ui.add_space(4.0);
            let kw = kw_input.trim().to_lowercase();
            let cats = ["政策", "宏观", "行业", "公司", "市场", "其他"];
            let filtered: Vec<&PolicyItem> = policies
                .iter()
                .filter(|p| {
                    let cat_ok = if filter == 0 {
                        true
                    } else {
                        p.category.name() == cats[filter - 1]
                    };
                    let kw_ok = kw.is_empty()
                        || p.title.to_lowercase().contains(&kw)
                        || p.content.to_lowercase().contains(&kw)
                        || p.tags.iter().any(|t| t.to_lowercase().contains(&kw))
                        || p.stocks.iter().any(|c| c.to_lowercase().contains(&kw));
                    cat_ok && kw_ok
                })
                .collect();
            if filtered.is_empty() {
                ui.label(
                    RichText::new(if policies.is_empty() {
                        "暂无政策动态：点击下方「自动分析」卡片的「立即分析」后，从国务院/证监会/央行/发改委/财政部/沪深交易所等政策源抓取。"
                    } else {
                        "没有符合筛选条件的政策动态。"
                    })
                    .size(FS_SMALL)
                    .color(MUTED),
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("rt_policy_scroll")
                    .max_height(420.0)
                    .show(ui, |ui| {
                        for p in filtered.iter().take(POLICY_SHOW_MAX) {
                            let key = policy_key(p);
                            let expanded = expanded_set.contains(&key);
                            ui.push_id(("rt_policy_item", key.as_str()), |ui| {
                                // 头部：时间（精确到秒）· 来源 · 分类 · 重要度 · 情绪 · 标题 · 展开/收起提示；整行可点击。
                                let header = ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                                    ui.label(mono(hms(p.ts), FS_MICRO, FAINT));
                                    pill(ui, policy_source_label(&p.source), MA20);
                                    pill(ui, p.category.name(), ACCENT);
                                    let imp_color = if p.importance >= 70 {
                                        UP
                                    } else if p.importance >= 40 {
                                        ACCENT
                                    } else {
                                        MUTED
                                    };
                                    pill(ui, &format!("重要度 {}", p.importance), imp_color);
                                    let sent_color = match p.sentiment_label.as_str() {
                                        "利好" => UP,
                                        "利空" => DOWN,
                                        _ => MUTED,
                                    };
                                    pill(ui, &p.sentiment_label, sent_color);
                                    ui.add(
                                        egui::Label::new(highlighted_policy(
                                            &p.title, &kw, TEXT, ACCENT, FS_BODY,
                                        ))
                                        .wrap(),
                                    );
                                    ui.label(
                                        RichText::new(if expanded { "▾ 收起" } else { "▸ 展开" })
                                            .size(FS_MICRO)
                                            .color(ACCENT),
                                    );
                                });
                                let resp = header.response.interact(egui::Sense::click());
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    toggled = Some(key.clone());
                                }
                                // 折叠态：一行摘要（超过 180 字以 … 截断）；展开态：完整正文逐段换行 + 原文链接。
                                if expanded {
                                    let paras = crate::review::news_body_paragraphs(&p.content);
                                    if paras.is_empty() {
                                        ui.label(
                                            RichText::new("（该条政策只有标题，可点击下方链接查看原文）")
                                                .size(FS_SMALL)
                                                .color(MUTED),
                                        );
                                    } else {
                                        for para in &paras {
                                            ui.add(
                                                egui::Label::new(highlighted_policy(
                                                    para, &kw, MUTED, ACCENT, FS_SMALL,
                                                ))
                                                .wrap(),
                                            );
                                            ui.add_space(2.0);
                                        }
                                    }
                                    if !p.url.is_empty() {
                                        ui.hyperlink_to(
                                            RichText::new("查看原文 ↗").size(FS_MICRO).color(ACCENT),
                                            &p.url,
                                        );
                                    }
                                } else if !p.content.is_empty() {
                                    let content = clip_text(&p.content, 180);
                                    ui.add(
                                        egui::Label::new(highlighted_policy(
                                            &content, &kw, MUTED, ACCENT, FS_SMALL,
                                        ))
                                        .wrap(),
                                    );
                                }
                                if !p.tags.is_empty() || !p.stocks.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                        for t in p.tags.iter().take(5) {
                                            tag(ui, t, Some(ACCENT));
                                        }
                                        for code in p.stocks.iter().take(4) {
                                            let in_watch = watchlist.contains(code);
                                            if in_watch {
                                                pill(ui, &format!("{code} · 自选"), MUTED);
                                            } else if ghost_button(ui, &format!("＋{code}")) {
                                                to_add = Some(code.clone());
                                            }
                                        }
                                    });
                                }
                                ui.add_space(4.0);
                                ui.separator();
                            });
                        }
                        if let Some(k) = toggled.take() {
                            crate::review::toggle_expanded(&mut expanded_set, &k);
                        }
                    });
            }
        });
        self.policy_filter = filter;
        self.policy_kw = kw_input;
        self.policy_expanded = expanded_set;
        to_add
    }

    // ---------- 自动分析卡片 ----------

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        watchlist: &[String],
        signals: &[SignalRow],
    ) -> Option<String> {
        self.poll();
        let mut to_add: Option<String> = None;
        let mut trigger = false;
        let mut cfg_changed = false;
        let mut local_cfg = self.cfg.clone();
        let last = self.last.clone();
        let last_error = self.last_error.clone();
        let progress = self.progress.clone();
        let busy = self.busy;
        let running = self.running;
        let last_run_at = self.last_run_at;
        let last_secs = self.last_secs;
        let mut filter = self.kind_filter;
        let mut kw_input = self.kw.clone();
        let mut expanded = self.expanded;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                section_title(ui, "自动分析（政策/快讯要点摘要 · 情绪/重要度 · 盘中信号）");
                if primary_button_sized(ui, if busy { "分析中…" } else { "立即分析" }, !busy, 96.0, 30.0)
                {
                    trigger = true;
                }
                if running {
                    pill(ui, "● 自动管线运行中", ACCENT);
                } else {
                    pill(ui, "自动管线未启动", MUTED);
                }
                if busy {
                    pill(ui, "本轮分析中…", ACCENT);
                } else if let Some(e) = &last_error {
                    pill(ui, &format!("降级：{}", clip_text(e, 36)), UP);
                } else if let Some(t) = last_run_at {
                    let secs = last_secs.unwrap_or(0.0);
                    pill(ui, &format!("上次完成 {} · {:.1}s", hms(t), secs), MUTED);
                } else {
                    pill(ui, "尚未运行", MUTED);
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(10.0, 8.0);
                if ui
                    .checkbox(&mut local_cfg.enabled, "启用自动分析（启动即跑；交易时段定时）")
                    .changed()
                {
                    cfg_changed = true;
                }
                ui.label(RichText::new("交易时段间隔(秒)").size(FS_SMALL).color(MUTED));
                if ui
                    .add(
                        egui::DragValue::new(&mut local_cfg.trading_secs)
                            .range(15..=3600)
                            .speed(5.0)
                            .min_size(Vec2::new(60.0, 28.0)),
                    )
                    .changed()
                {
                    cfg_changed = true;
                }
                ui.label(RichText::new("非交易时段间隔(秒)").size(FS_SMALL).color(MUTED));
                if ui
                    .add(
                        egui::DragValue::new(&mut local_cfg.idle_secs)
                            .range(30..=3600)
                            .speed(10.0)
                            .min_size(Vec2::new(60.0, 28.0)),
                    )
                    .changed()
                {
                    cfg_changed = true;
                }
                if ui
                    .checkbox(&mut local_cfg.include_prediction, "结合分钟级预测（t24）")
                    .changed()
                {
                    cfg_changed = true;
                }
            });
            ui.add_space(2.0);
            if busy && !progress.is_empty() {
                ui.label(RichText::new(progress.as_str()).size(FS_MICRO).color(ACCENT));
            } else if let Some(e) = &last_error {
                ui.label(
                    RichText::new(format!(
                        "最近一轮失败（已降级，保留上次结果；稍后自动重试）：{e}"
                    ))
                    .size(FS_MICRO)
                    .color(UP),
                );
            } else {
                ui.label(
                    RichText::new(
                        "流程：采集行情/快讯/政策 → 规则分类打分 → 抽取摘要要点 → 分钟级预测 → 生成盘中信号；失败自动降级、不阻塞界面。",
                    )
                    .size(FS_MICRO)
                    .color(FAINT),
                );
            }
            let Some(out) = &last else {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(if busy {
                        "首轮自动分析进行中（采集 + 规则分析 + 分钟级预测）…"
                    } else {
                        "尚无分析结果：点击「立即分析」运行首轮。"
                    })
                    .size(FS_SMALL)
                    .color(MUTED),
                );
                return;
            };
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                pill(ui, &format!("行情 {} 条", out.quotes), MUTED);
                pill(ui, &format!("新增快讯 {}", out.news_new), MUTED);
                pill(ui, &format!("新增政策 {}", out.policy_new), MUTED);
                if !out.prediction_note.is_empty() {
                    pill(ui, &out.prediction_note, ACCENT);
                }
            });
            if !out.errors.is_empty() {
                ui.label(
                    RichText::new(format!("降级说明：{}", out.errors.join("；")))
                        .size(FS_MICRO)
                        .color(MA20),
                );
            }
            ui.add_space(6.0);
            // ---- 盘中信号 ----
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                ui.label(RichText::new("盘中信号").size(FS_H2).color(TEXT));
                ui.label(
                    RichText::new("分钟预测 + 政策/快讯情绪×重要度 + 策略信号 + 自选联动")
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            if out.signals.is_empty() {
                ui.label(
                    RichText::new("暂无盘中信号：等待行情/政策/快讯数据或分钟级预测。")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("auto_signal_scroll")
                    .max_height(200.0)
                    .show(ui, |ui| {
                        for s in out.signals.iter().take(12) {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(8.0, 5.0);
                                ui.label(mono(s.code.clone(), FS_SMALL, TEXT));
                                if !s.name.is_empty() {
                                    ui.label(RichText::new(s.name.as_str()).size(FS_SMALL).color(MUTED));
                                }
                                let dir_color = match s.direction.as_str() {
                                    "偏多" => UP,
                                    "偏空" => DOWN,
                                    _ => MUTED,
                                };
                                pill(ui, &s.direction, dir_color);
                                ui.label(mono(format!("{:.0} 分", s.score), FS_SMALL, TEXT));
                                ui.label(mono(
                                    format!("置信 {:.0}%", s.confidence * 100.0),
                                    FS_MICRO,
                                    MUTED,
                                ));
                                for src in &s.sources {
                                    pill(ui, src, MUTED);
                                }
                                if watchlist.contains(&s.code) {
                                    pill(ui, "已在自选", FAINT);
                                } else if ghost_button(ui, "＋自选") {
                                    to_add = Some(s.code.clone());
                                }
                            });
                            if !s.detail.is_empty() {
                                ui.label(
                                    RichText::new(clip_text(&s.detail, 150))
                                        .size(FS_MICRO)
                                        .color(MUTED),
                                );
                            }
                        }
                    });
            }
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            // ---- 摘要要点 ----
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                ui.label(RichText::new("摘要要点（政策 / 快讯）").size(FS_H2).color(TEXT));
                for (i, name) in ["全部", "政策", "快讯"].iter().enumerate() {
                    if chip_button(ui, name, filter == i) {
                        filter = i;
                    }
                }
                ui.add(
                    egui::TextEdit::singleline(&mut kw_input)
                        .desired_width(170.0)
                        .margin(Margin::symmetric(8, 6))
                        .hint_text("关键词筛选"),
                );
                if !kw_input.is_empty() && ghost_button(ui, "清除") {
                    kw_input.clear();
                }
                if ghost_button(ui, if expanded { "收起" } else { "展开全部" }) {
                    expanded = !expanded;
                }
                ui.label(
                    RichText::new(format!("共 {} 条", out.analysis.len()))
                        .size(FS_MICRO)
                        .color(FAINT),
                );
            });
            let kw = kw_input.trim().to_lowercase();
            let filtered: Vec<&AnalysisItem> = out
                .analysis
                .iter()
                .filter(|a| {
                    let kind_ok = match filter {
                        0 => true,
                        1 => a.kind == "政策",
                        _ => a.kind == "快讯",
                    };
                    let kw_ok = kw.is_empty()
                        || a.title.to_lowercase().contains(&kw)
                        || a.bullets.iter().any(|b| b.to_lowercase().contains(&kw))
                        || a.tags.iter().any(|t| t.to_lowercase().contains(&kw))
                        || a.stocks.iter().any(|c| c.to_lowercase().contains(&kw));
                    kind_ok && kw_ok
                })
                .collect();
            if filtered.is_empty() {
                ui.label(
                    RichText::new("没有符合条件的分析条目。")
                        .size(FS_SMALL)
                        .color(MUTED),
                );
            } else {
                let show_max = if expanded {
                    filtered.len()
                } else {
                    ANALYSIS_SHOW_DEFAULT
                };
                egui::ScrollArea::vertical()
                    .id_salt("auto_analysis_scroll")
                    .max_height(if expanded { 520.0 } else { 360.0 })
                    .show(ui, |ui| {
                        for a in filtered.iter().take(show_max) {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                                ui.label(mono(hms(a.ts), FS_MICRO, FAINT));
                                pill(
                                    ui,
                                    &a.kind,
                                    if a.kind == "政策" { ACCENT } else { MA20 },
                                );
                                pill(ui, &a.source_label, MUTED);
                                pill(ui, &a.category, MUTED);
                                let imp_color = if a.importance >= 70 {
                                    UP
                                } else if a.importance >= 40 {
                                    ACCENT
                                } else {
                                    MUTED
                                };
                                pill(ui, &format!("重要度 {}", a.importance), imp_color);
                                let sent_color = match a.sentiment_label.as_str() {
                                    "利好" => UP,
                                    "利空" => DOWN,
                                    _ => MUTED,
                                };
                                pill(ui, &a.sentiment_label, sent_color);
                                if a.url.is_empty() {
                                    ui.label(RichText::new(&a.title).size(FS_BODY).color(TEXT));
                                } else {
                                    ui.hyperlink_to(
                                        RichText::new(&a.title).size(FS_BODY).color(TEXT),
                                        &a.url,
                                    );
                                }
                            });
                            for b in a.bullets.iter().take(3) {
                                ui.label(
                                    RichText::new(format!("• {}", clip_text(b, 110)))
                                        .size(FS_SMALL)
                                        .color(MUTED),
                                );
                            }
                            let mut links = false;
                            if !a.tags.is_empty() || !a.stocks.is_empty() {
                                links = true;
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    for t in a.tags.iter().take(5) {
                                        tag(ui, t, Some(ACCENT));
                                    }
                                    for code in a.stocks.iter().take(4) {
                                        if watchlist.contains(code) {
                                            pill(ui, &format!("{code} · 自选"), MUTED);
                                        } else if ghost_button(ui, &format!("＋{code}")) {
                                            to_add = Some(code.clone());
                                        }
                                    }
                                });
                            }
                            if !a.matched_watch.is_empty() || !a.matched_signals.is_empty() {
                                if !links {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    });
                                }
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    for c in &a.matched_watch {
                                        pill(ui, &format!("命中自选 {c}"), ACCENT);
                                    }
                                    for s in &a.matched_signals {
                                        pill(ui, &format!("命中信号 {s}"), UP);
                                    }
                                });
                            }
                            ui.add_space(4.0);
                            ui.separator();
                        }
                    });
            }
        });
        self.kind_filter = filter;
        self.kw = kw_input;
        self.expanded = expanded;
        if cfg_changed {
            self.cfg = local_cfg;
            self.apply_cfg();
            if self.cfg.enabled && !self.running {
                self.start_loop();
            }
        }
        if trigger {
            self.trigger_now();
        }
        to_add
    }
}

// ---------- 小工具 ----------

fn hms(ts: i64) -> String {
    format_beijing(ts).chars().skip(11).collect::<String>()
}

fn highlighted_policy(
    text: &str,
    kw: &str,
    base: egui::Color32,
    accent: egui::Color32,
    size: f32,
) -> egui::text::LayoutJob {
    use egui::text::LayoutJob;
    use egui::{FontId, TextFormat};
    let mut job = LayoutJob::default();
    let fmt = TextFormat::simple(FontId::proportional(size), base);
    if kw.is_empty() {
        job.append(text, 0.0, fmt);
        return job;
    }
    let lower = text.to_lowercase();
    if lower.len() != text.len() {
        job.append(text, 0.0, fmt);
        return job;
    }
    let mut pos = 0;
    while let Some(idx) = lower[pos..].find(kw) {
        let start = pos + idx;
        let end = start + kw.len();
        if start > pos {
            job.append(&text[pos..start], 0.0, fmt.clone());
        }
        let mut hi = fmt.clone();
        hi.color = accent;
        job.append(&text[start..end], 0.0, hi);
        pos = end;
    }
    if pos < text.len() {
        job.append(&text[pos..], 0.0, fmt);
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use qrealtime::Category;

    fn news(id: &str, title: &str, content: &str) -> NewsItem {
        NewsItem {
            id: id.to_string(),
            ts: 1_700_000_000,
            source: "cls".to_string(),
            title: title.to_string(),
            content: content.to_string(),
            url: String::new(),
            hash: format!("h-{id}"),
        }
    }

    fn policy(id: &str, title: &str, content: &str, stocks: Vec<&str>) -> PolicyItem {
        PolicyItem {
            id: id.to_string(),
            ts: 1_700_000_100,
            source: "csrc".to_string(),
            title: title.to_string(),
            content: content.to_string(),
            url: String::new(),
            hash: format!("ph-{id}"),
            category: Category::Policy,
            tags: vec!["资本市场".to_string()],
            stocks: stocks.into_iter().map(|s| s.to_string()).collect(),
            sentiment: 0.5,
            sentiment_label: "利好".to_string(),
            importance: 80,
            fetched_at: 1_700_000_200,
        }
    }

    #[test]
    fn summary_prefers_key_sentence_and_keeps_order() {
        let content = "今天天气不错。市场反应积极。央行宣布降准 0.5 个百分点，释放长期资金约 1 万亿元。公司发布业绩预增公告。";
        let b = extract_summary("央行降准", content, 2);
        assert_eq!(b.len(), 2);
        assert!(b[0].contains("降准"), "got {b:?}");
        assert!(b[1].contains("业绩预增"), "got {b:?}");
        // 正文为空时退化为标题
        let t = extract_summary("某部门发布通知", "", 2);
        assert_eq!(t, vec!["某部门发布通知".to_string()]);
        // max_bullets=0
        assert!(extract_summary("x", content, 0).is_empty());
    }

    #[test]
    fn analyze_policy_links_watch_and_signal() {
        let p = policy(
            "1",
            "证监会支持上市公司回购",
            "证监会发布通知，支持 600519.SH 等公司回购股份。",
            vec!["600519.SH"],
        );
        let watch = vec!["600519.SH".to_string()];
        let sig = vec![SignalRow {
            code: "600519.SH".to_string(),
            label: "持仓 · 双均线".to_string(),
            detail: "100 股".to_string(),
        }];
        let a = analyze_policy(&p, &watch, &sig);
        assert_eq!(a.kind, "政策");
        assert_eq!(a.category, "政策");
        assert_eq!(a.source_label, "证监会");
        assert!(a.matched_watch.contains(&"600519.SH".to_string()));
        assert!(a.matched_signals.contains(&"持仓 · 双均线".to_string()));
        assert!(!a.bullets.is_empty());
    }

    #[test]
    fn analyze_news_uses_classifier() {
        let n = news("1", "贵州茅台发布业绩预增公告", "公司预计净利润同比增长 15%。");
        let a = analyze_news(&n, &[], &[]);
        assert_eq!(a.kind, "快讯");
        assert_eq!(a.source_label, "财联社");
        assert!(!a.bullets.is_empty());
    }

    #[test]
    fn signals_combine_prediction_analysis_and_watchlist() {
        let p = policy(
            "1",
            "证监会支持 600519.SH 回购",
            "支持回购。",
            vec!["600519.SH"],
        );
        let watch = vec!["600519.SH".to_string(), "000001.SZ".to_string()];
        let sig = vec![SignalRow {
            code: "000001.SZ".to_string(),
            label: "选股 #1".to_string(),
            detail: "收盘 10.0".to_string(),
        }];
        let analysis = vec![analyze_policy(&p, &watch, &sig)];
        let snap = qengine::PredictionSnapshot {
            date: 0,
            pool_size: 1,
            scored: 1,
            skipped: 0,
            live_overlay: 0,
            degraded: 0,
            predictions: vec![qengine::IntradayPrediction {
                symbol: "600519.SH".to_string(),
                name: "贵州茅台".to_string(),
                score: 82.0,
                confidence: 0.8,
                confidence_label: "高".to_string(),
                direction: "偏多".to_string(),
                expected_ret: 0.006,
                price: 1500.0,
                pct_chg: 1.2,
                factors: Default::default(),
                contribs: Vec::new(),
                reason: "尾盘放量".to_string(),
                data_source: "分钟线".to_string(),
                live: false,
            }],
            source_note: "分钟线".to_string(),
        };
        let out = generate_signals(&analysis, &watch, &sig, Some(&snap), 20);
        let mt = out.iter().find(|s| s.code == "600519.SH").expect("600519 signal");
        assert_eq!(mt.direction, "偏多");
        assert!(mt.score > 55.0);
        assert!(mt.sources.iter().any(|s| s == "分钟预测"));
        assert!(mt.sources.iter().any(|s| s == "政策×1"));
        assert!(mt.sources.iter().any(|s| s == "自选"));
        let pab = out.iter().find(|s| s.code == "000001.SZ").expect("watch signal");
        assert!(pab.sources.iter().any(|s| s == "策略信号"));
        assert_eq!(pab.direction, "中性");
        // 无预测时也能工作
        let out2 = generate_signals(&analysis, &watch, &sig, None, 20);
        assert!(out2.iter().any(|s| s.code == "600519.SH"));
    }

    #[test]
    fn should_auto_run_schedule() {
        // 关闭时永不自动运行
        assert!(!should_auto_run(1_700_000_000, false, None, 60, 300));
        // 首次运行立即触发
        assert!(should_auto_run(1_700_000_000, true, None, 60, 300));
        // 非交易时段按 idle_secs
        let weekend = qrealtime::time::unix_from_beijing(2026, 12, 26, 10, 0, 0);
        assert!(!should_auto_run(weekend + 100, true, Some(weekend), 60, 300));
        assert!(should_auto_run(weekend + 300, true, Some(weekend), 60, 300));
        // 交易时段按 trading_secs
        let trading = qrealtime::time::unix_from_beijing(2026, 12, 25, 10, 0, 0);
        assert!(!should_auto_run(trading + 30, true, Some(trading), 60, 300));
        assert!(should_auto_run(trading + 60, true, Some(trading), 60, 300));
        // 时钟回拨也触发
        assert!(should_auto_run(weekend - 10, true, Some(weekend), 60, 300));
    }

    #[test]
    fn config_roundtrip_preserves_other_sections() {
        let mut v = serde_json::json!({
            "realtime": {"watchlist": ["600519.SH"]},
            "qwencai": {"cookie": "x"}
        });
        let mut cfg = AutoConfig::default();
        cfg.enabled = false;
        cfg.trading_secs = 120;
        cfg.idle_secs = 600;
        cfg.include_prediction = false;
        cfg.universe = 100;
        cfg.top_n = 15;
        merge_config(&mut v, &cfg);
        assert_eq!(v["realtime"]["watchlist"][0], "600519.SH");
        assert_eq!(v["qwencai"]["cookie"], "x");
        let back = parse_config(&v);
        assert!(!back.enabled);
        assert_eq!(back.trading_secs, 120);
        assert_eq!(back.idle_secs, 600);
        assert!(!back.include_prediction);
        assert_eq!(back.universe, 100);
        assert_eq!(back.top_n, 15);
        // 越界值被钳制
        let v2 = serde_json::json!({"auto_analysis": {"trading_secs": 1, "idle_secs": 999999, "universe": 5, "top_n": 999}});
        let c2 = parse_config(&v2);
        assert_eq!(c2.trading_secs, 15);
        assert_eq!(c2.idle_secs, 3600);
        assert_eq!(c2.universe, 10);
        assert_eq!(c2.top_n, 50);
    }

    #[test]
    fn policy_key_prefers_hash_then_id_then_title() {
        let p = policy("c1", "证监会发布新规", "正文", vec![]);
        assert_eq!(policy_key(&p), "p:ph-c1");
        // 同一政策重新抓取（hash 不变、id/ts 可能变化）→ 展开态键保持不变。
        let mut again = p.clone();
        again.id = "other-id".to_string();
        again.ts += 60;
        assert_eq!(policy_key(&p), policy_key(&again));
        // 无 hash 退化为 来源:id:ts；无 id 退化为 来源:ts:标题。
        let mut no_hash = p.clone();
        no_hash.hash.clear();
        assert_eq!(policy_key(&no_hash), "csrc:c1:1700000100");
        no_hash.id.clear();
        assert_eq!(policy_key(&no_hash), "csrc:1700000100:证监会发布新规");
    }
}
