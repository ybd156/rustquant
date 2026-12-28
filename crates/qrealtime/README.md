# qrealtime — 实时行情 + 实时新闻采集后端

独立于桌面端 UI 的 Rust crate：抓取免费实时行情与 7×24 快讯、解析、去重、写入 DuckDB（`<workspace>/.cache/db/realtime.duckdb`）。
不依赖任何 API Key；不修改 `qdesk`；不引入 chrono（北京时间换算自实现）。

```
crates/qrealtime/
├── Cargo.toml
├── README.md
├── src/
│   ├── lib.rs      # 公开 API 重导出 + sync_once 组合入口 + SyncReport
│   ├── model.rs    # Quote / NewsItem / 代码规范化 / DEFAULT_WATCHLIST / content_hash
│   ├── crypto.rs   # md5 / sha1（财联社签名）与 fnv1a64（内容哈希），纯 Rust
│   ├── time.rs     # 北京时间换算、解析、交易时段判断（09:15–15:05 工作日）
│   ├── http.rs     # ureq 封装：5s 超时、UA、重试 2 次、GBK 解码、并发、错误隔离
│   ├── quotes.rs   # 东方财富 / 腾讯 / 新浪 行情抓取与解析、自动降级
│   ├── news.rs     # 财联社 / 东方财富 / 新浪 7x24 快讯抓取、解析、去重
│   └── store.rs    # DuckDB 建表、增量写入、查询最近 N 条
└── tests/data/     # 固定 JSON/文本样例（离线单测用，不依赖网络）
```

## 1. 接口实测

实测时间：2026-12-28 02:40 北京时间（非交易时段，行情为 2026-12-25 收盘快照；新闻为当日凌晨快讯）。

### 1.1 实时行情

**东方财富（首选：UTF-8 JSON，一次批量，字段最全）**

```bash
curl -s --max-time 8 -H "Referer: https://quote.eastmoney.com/" \
  "https://push2.eastmoney.com/api/qt/ulist.np/get?fltt=2&invt=2&fields=f2,f3,f4,f5,f6,f12,f13,f14,f15,f16,f17,f18,f124&secids=1.000300,0.399006,1.600000"
```

返回（节选）：`{"data":{"diff":[{"f2":3902.84,"f3":-0.68,"f5":129401374,"f6":305480977366.3,"f12":"000300","f13":1,"f14":"沪深300","f15":3945.18,"f16":3900.68,"f17":3918.15,"f18":3929.5,"f124":1798186299}, ...]}}`

| 字段 | 含义 | 字段 | 含义 |
|---|---|---|---|
| f2 | 最新价 | f3 | 涨跌幅 % |
| f4 | 涨跌额 | f5 | 成交量（手） |
| f6 | 成交额（元） | f12 | 代码 |
| f13 | 市场（1=沪，0=深/北） | f14 | 名称 |
| f15/f16 | 最高/最低 | f17/f18 | 今开/昨收 |
| f124 | 行情时间（Unix 秒） | | |

`secid` 规则：沪市 `1.600000`，深市/北交所 `0.000001`；`1.000001`(上证指数) 与 `0.000001`(平安银行) 可同时请求。
注意 `f2<=0` 的行（停牌/无行情）被跳过。

**腾讯（备用：GBK 文本，一次批量）**

```bash
curl -s --max-time 8 "https://qt.gtimg.cn/q=sh000300,sz399006,sh600000" | iconv -f GBK -t UTF-8
```

返回：`v_sh000300="1~沪深300~000300~3902.84~3929.50~3918.15~...~20261225161409~-26.66~-0.68~3945.18~3900.68~3902.84/129401374/305480977366~129401374~30548098~...";`

`~` 分隔字段：1 名称、2 代码、3 最新价、4 昨收、5 今开、30 时间 `YYYYMMDDHHMMSS`、31 涨跌额、32 涨跌幅 %、33 最高、34 最低、35 `价格/成交量(手)/成交额(元)`、36 成交量(手)、37 成交额(万元)。未知代码返回 `v_pv_none_match="1";`。

**新浪（备用：GBK 文本，**必须带 Referer**，否则返回 `Forbidden`）**

```bash
curl -s --max-time 8 -H "Referer: https://finance.sina.com.cn/" \
  "https://hq.sinajs.cn/list=sh000300,sz399006,sh600000" | iconv -f GBK -t UTF-8
```

返回：`var hq_str_sh600000="浦发银行,10.830,10.810,10.900,11.000,10.810,...,40113771,438503617.000,...,2026-12-25,15:34:58,00,...";`

`,` 分隔字段：0 名称、1 今开、2 昨收、3 最新价、4 最高、5 最低、8 成交量(股)、9 成交额(元)、30 日期、31 时间。
新浪不直接给涨跌幅，由 `(最新价 - 昨收) / 昨收 × 100` 计算。

降级顺序 `QUOTE_SOURCE_CHAIN = [Eastmoney, Tencent, Sina]`：某源返回空或失败则尝试下一个源；全部失败才返回 `Err`（附带每个源的错误）；单次代码超过 `QUOTE_CHUNK=50` 自动分片并发，单片失败不影响其它片。

### 1.2 实时新闻

**财联社电报（需签名：`sign = md5(sha1(按 key 升序拼接的 query))`）**

```bash
# Node 验证签名（返回 errno=0；app=CailianpressWeb&...&sv=8.4.6&sign=ae7dd5ce3d9751f5206165303e17f2ff）
node -e '
const c=require("crypto");
const qs=Object.entries({app:"CailianpressWeb",category:"",last_time:"",os:"web",refresh_type:"1",rn:"5",sv:"8.4.6"}).sort(([a],[b])=>a.localeCompare(b)).map(([k,v])=>k+"="+v).join("&");
const sign=c.createHash("md5").update(c.createHash("sha1").update(qs).digest("hex")).digest("hex");
fetch("https://www.cls.cn/v1/roll/get_roll_list?"+qs+"&sign="+sign,{headers:{Referer:"https://www.cls.cn/telegraph","User-Agent":"Mozilla/5.0"}}).then(r=>r.text()).then(t=>console.log(t.slice(0,300)));
'
```

返回：`{"errno":0,"data":{"roll_data":[{"id":2573820,"title":"...","content":"【标题】正文...","ctime":1798396846,"shareurl":"https://api3.cls.cn/share/article/2573820?..."}]}}`
未签名返回 `{"errno":10012,...}`；旧接口 `/nodeapi/telegraphList` 已 404。

**东方财富快讯（无签名）**

```bash
curl -s --max-time 8 -H "Referer: https://kuaixun.eastmoney.com/" \
  "https://np-listapi.eastmoney.com/comm/web/getFastNewsList?client=web&biz=web_724&fastColumn=102&sortEnd=&pageSize=2&req_trace=123456"
```

返回：`{"code":"1","data":{"fastNewsList":[{"code":"202612283965335265","title":"...","summary":"【标题】正文...","showTime":"2026-12-28 02:33:13"}]}}`
原文链接：`https://finance.eastmoney.com/a/{code}.html`。

**新浪财经 7×24（无签名）**

```bash
curl -s --max-time 8 -H "Referer: https://finance.sina.com.cn/7x24/" \
  "https://zhibo.sina.com.cn/api/zhibo/feed?page=1&page_size=2&zhibo_id=152&tag_id=0&dire=f&dpc=1"
```

返回：`{"result":{"data":{"feed":{"list":[{"id":5304742,"rich_text":"【标题】正文...","create_time":"2026-12-28 02:37:12","docurl":"https://finance.sina.cn/7x24/..."}]}}}}`

去重：三源并发抓取（线程级 `parallel_map`，单源失败隔离），按 `content_hash`（FNV-1a 64，标题 + 去标题前缀正文的规范化文本）与 `(source, id)` 去重，按时间倒序取前 `limit` 条（`limit` 限制在 1..=50）。

### 1.3 政策/财经要闻（10 源，ISO 8601 北京时间）

政策流面向「消息面研究」，统一产出 `PolicyItem`（含分类/标签/个股/情绪/重要度）。各源均用 `curl` 实测，原始响应存为 `tests/data/policy_*.{json,html}` 固定样例：

| 源 | URL | 解析要点 |
|---|---|---|
| 中国政府网·最新政策 | `https://www.gov.cn/zhengce/zuixin/ZUIXINZHENGCE.json`（需 `Referer: https://www.gov.cn/zhengce/zuixin/`） | JSON 列表，`TITLE / URL / DOCRELPUBTIME` |
| 证监会·时政要闻 | `https://www.csrc.gov.cn/csrc/c100027/common_list.shtml` | 列表实为中国政府网要闻链接（`https://www.gov.cn/yaowen/liebiao/YYYYMM/content_XXXX.htm`，部分节点为 `http://`）；只收 gov.cn 的 `/content_` 或 `/yaowen/` 链接，页脚「联系我们 / 法律声明」与根链接 `http://www.gov.cn/` 会被排除；日期在锚后 |
| 证监会·政策文件 | `https://www.csrc.gov.cn/csrc/c100039/common_list.shtml` | 列表在 JS 里用 `var curHref='/csrc/c100028/cXXXX/content.shtml'` 输出；只收含 `/c100028/` 且含 `content` 的链接（历史节点可能是 `c7634324` 等，ID 从链接取） |
| 央行·沟通交流 | `https://www.pbc.gov.cn/goutongjiaoliu/113456/113469/index.html` | `<td>` 行，`title` 属性为完整标题（锚文本会被截断成「…」），日期 `<span class="hui12">`；导航链接 `/goutongjiaoliu/113456/113469/index.html` 会被排除（去 `index.html` 后末段目录名需为 ≥12 位数字） |
| 发改委·新闻发布 | `https://www.ndrc.gov.cn/xwdt/xwfb/` | `<li>` 列表，`./202612/t20261225_1410824.html`，日期 `2026/12/25` |
| 财政部·财政新闻 | `https://www.mof.gov.cn/zhengwuxinxi/caizhengxinwen/` | `<li>` 列表，`title='单引号'`、`&nbsp;` 实体、绝对/相对链接混用 |
| 上交所·新闻 | `https://www.sse.com.cn/aboutus/mediacenter/hotandd/` | `<dd>` 列表，`<span>日期</span>` 在 `<a>` 之前 |
| 深交所·新闻 | `https://www.szse.cn/aboutus/trends/news/index.html` | 标题/链接藏在 `<script>` 的 `var curTitle/curHref` 里（含 `//` 注释行需跳过），日期在 `<span class="time">` |
| 东方财富·政策快讯 | `https://np-listapi.eastmoney.com/comm/web/getNewsByColumns?client=web&biz=web_news_col&column=346&order=1&needInteractData=0&page_index=1&page_size=20&req_trace=...` | JSON `data.list[]`：`code / title / summary / showTime / url`；按标题/摘要做分类打分后原样保留（该列混有 政策/宏观/行业/公司/市场 类条目，实测首条可能是「市场」类） |

分类与抽取（`classify.rs`，纯函数、离线可测）：

- `Category`：政策 / 宏观 / 行业 / 公司 / 市场 / 其他；用词典打分（标题权重 ×2）+ 否定词翻转，`classify_category` 给出最高分分类。
- `extract_tags`：最多 5 个主题标签（货币政策 / 财政政策 / 资本市场监管 / 房地产 / 人工智能 / 汽车 / 医药 / 能源 / 基建 / 数据要素 / 新能源 / 消费 / 汇率 / 外贸 / 就业 / 农业 / 科技 / 电力 …）。
- `match_stocks`：从标题/正文匹配 A 股简称与公司名（去「股份/集团/科技/银行」等后缀）得到 `600519.SH` 形式的代码。
- `score_sentiment` → `sentiment`（-1..1）与 `sentiment_label`（利好/偏多/中性/偏空/利空）；`score_importance` → `importance` 0..100。
- `category`/`tags`/`stocks` 以英文逗号分隔写入 DuckDB；`sentiment` 为 0 或空串在写入时归一化为 `NULL`。

去重：官方源按 URL 归一化出的 `id`（`content_XXXX` / 文件名 / 末段路径），东财按 `code`；同一 URL 仅保留一条；`hash = fnv1a64(source|url|title)` 作为表主键，重复抓取幂等（`INSERT OR IGNORE`）。

## 2. 公开 API

```rust
use qrealtime::{
    fetch_quotes, fetch_quotes_with, fetch_quotes_from, QuoteSource, QUOTE_SOURCE_CHAIN,
    fetch_news, fetch_news_with, NewsSource, NEWS_SOURCES,
    HttpClient, HttpConfig, RealtimeStore, default_realtime_db_path,
    sync_once, SyncReport,
    is_trading_session, is_trading_day, market_session,
    // 政策流
    Category, Classification, classify_item, classify_category, extract_tags, match_stocks, score_sentiment, score_importance,
    PolicyItem, PolicySource, POLICY_SOURCES, fetch_policy, fetch_policy_with, fetch_policy_from,
    parse_govcn_policy, parse_csrc_list, parse_csrc_policy_list, parse_pbc_list, parse_ndrc_list,
    parse_mof_list, parse_sse_list, parse_szse_list, parse_eastmoney_policy, dedupe_policy,
    sync_policy_once, PolicySyncReport,
};

// 行情：批量代码（自选股/指数）
let quotes = fetch_quotes(&["000300.SH".into(), "399006.SZ".into(), "600000.SH".into()])?;
// Quote { ts, code, name, price, pct, volume, amount, prev_close, open, high, low, source, fetched_at }

// 新闻：最近 limit 条（1..=50）
let news = fetch_news(20)?;
// NewsItem { ts, source, id, title, content, url, hash }

// 存储：增量写入 + 查询最近 N 条
let store = RealtimeStore::open(&default_realtime_db_path())?;
store.upsert_quotes(&quotes)?;   // INSERT OR REPLACE，主键 (code, ts)
store.insert_news(&news)?;       // INSERT OR IGNORE，主键 hash
let latest_quotes = store.latest_quotes()?;
let latest_news = store.latest_news(20)?;

// 一步组合（错误隔离，失败原因进 SyncReport，不丢已成功的一半）
let report: SyncReport = sync_once(&store, &HttpClient::default_client(), &qrealtime::default_watchlist(), 20);

// 政策/要闻：10 源并发抓取（单源失败隔离），合并去重后按时间倒序取前 limit 条（仅财联社电报源过滤为 政策/宏观 两类）
let items: Vec<PolicyItem> = fetch_policy(30)?;
// PolicyItem { id, ts, source, title, content, url, hash, category, tags, stocks, sentiment, sentiment_label, importance, fetched_at }
store.insert_policy(&items)?;                       // INSERT OR IGNORE，主键 hash
let latest = store.latest_policy(20)?;              // 时间倒序
let monetary = store.policy_by_tag("货币政策", 20)?;
let by_cat = store.policy_counts_by_category()?;    // [(分类, 条数)]
let report = sync_policy_once(&store, &HttpClient::default_client(), 30); // PolicySyncReport { fetched, written, error }
```

其它辅助：`normalize_code`（`sh600000` / `600000.SH` / 裸 6 位 → `600000.SH`）、`default_watchlist()`（默认 000300.SH、399006.SZ、000001.SH、399001.SZ + 600519.SH、000858.SZ、601318.SH、600036.SH、300750.SZ、000001.SZ）、`parse_eastmoney / parse_tencent / parse_sina`、`parse_cls / parse_eastmoney_news / parse_sina_news`（可离线调用，便于固定样例测试）。

### 2.1 盘面总览（`board`，t30）

```rust
use qrealtime::board::{
    // 子项（无参便捷版 + `*_with(&HttpClient)` 复用版）
    fetch_index_quotes, fetch_breadth, fetch_limit_pool, fetch_limit_up_pool, fetch_limit_down_pool,
    fetch_sectors, fetch_leaders, fetch_laggards, fetch_sh_intraday, fetch_board,
    // 结构
    IndexQuote, MarketBreadth, BreadthBucket, BREADTH_BUCKET_LABELS, LimitStock,
    SectorQuote, MinutePoint, MarketBoard, INDEX_CODES, RANK_LIMIT,
};

let board: MarketBoard = fetch_board()?; // 8 个子项并行、错误隔离（全部失败才 Err；部分失败进 board.errors）
// MarketBoard { indices, breadth, limit_up, limit_down, sectors, leaders, laggards, sh_intraday, errors }
```

| 子项 | 主源 | 兜底源 | 说明 |
| --- | --- | --- | --- |
| `indices` 6 大指数 | 腾讯 `qt.gtimg.cn`（sh000001/sz399001/sz399006/sh000300/sh000688/bj899050） | 东财 `ulist.np/get` | `IndexQuote{code,name,price,change,pct,amount,time}`；`amount` 单位元；`time` 为行情时间 `YYYY-MM-DD HH:MM:SS` |
| `breadth` 全 A 涨跌分布 | 新浪 `Market_Center.getHQNodeData?node=hs_a`（56 页 × 100，含北交所） | 东财 `clist`（4 板块） | 11 桶：跌停/<-7%/-7~-5/-5~-3/-3~0/平/0~3/3~5/5~7/>7%/涨停；`limit_up/limit_down` 为 `|pct| >= 9.8` 近似 |
| `limit_up` / `limit_down` 涨停/跌停池 | 东财 `push2ex.eastmoney.com/getTopicZTPool|getTopicDTPool`（`date` 缺失时向前回看 7 天） | — | `LimitStock{code,name,price,pct,amount,turnover,reason,streak,first_time,last_time}` |
| `sectors` 行业板块榜 | 东财 `clist` `fs=m:90+t:2`（约 495 个细分行业，按涨跌幅降序） | 腾讯 `proxy.finance.qq.com/cgi/cgi-bin/rank/pt/getRank?board_type=hy`（申万一级 31 个） | 兜底源 `turnover` 为万元（×10000 转元），`zgb` 拆涨/跌家数，`lzg` 作领涨股 |
| `leaders` / `laggards` 领涨/领跌 | 东财 `clist`（4 板块） | 新浪 `getHQNodeData`（`sort=changepercent`） | 各 20 条（`RANK_LIMIT`） |
| `sh_intraday` 上证分时 | 东财 `stock/trends2/get?secid=1.000001` | 腾讯 `web.ifzq.gtimg.cn/appstock/app/minute/query?code=sh000001` | `MinutePoint{time,price,avg,volume,amount}`；盘前东财为空自动走腾讯 |

实测（2026-12-28 09:25–09:35，`cargo run -q -p qrealtime --example board_live -- [all|index|breadth|sectors|pool|rank|intraday]`）：

- 指数 6 条（sh000001 3548.47 -0.26%、bj899050 768.75 +0.03%）；分时 1 点（09:30 price=3548.47）；涨停 2 条 / 跌停 18 条；领涨领跌各 20 条；
- 全 A：`total=5584 up=2494 down=2782 flat=308 limit_up=22 limit_down=33`（新浪源，约 7s）；
- **东财 `push2.eastmoney.com` 限流**：连续 60+ 次 `clist` 请求后该域名及镜像（`1./7./82.push2`、`push2delay`、`push2his`）全部连接失败（curl `000`），约 10 分钟未恢复；`push2ex`、`qt.gtimg.cn`、新浪域名正常。因此 breadth 改为新浪优先，sectors 在东财失败时自动走腾讯板块榜（实测返回 31 条：电力设备 +1.06%、煤炭 +0.93% … 农林牧渔 -1.37%）；
- 板块榜条数/口径差异：东财 495 细分行业 vs 腾讯 31 申万一级，兜底时 `code` 形如 `pt01801730`。

### 2.2 财经日历（`calendar`，t31）

```rust
use qrealtime::calendar::{
    fetch_trade_calendar, fetch_trade_calendar_from, is_trading_date, latest_trading_date,
    fetch_econ_calendar, fetch_ipo_applies, fetch_unlocks, fetch_earnings_appoints, fetch_dividends,
    fetch_calendar, fetch_calendar_with, month_range, today_beijing,
    TradeDay, EconEvent, IpoApply, UnlockEvent, EarningsAppoint, DividendEvent,
    CalendarKind, CalendarEvent, CalendarDay, CalendarSnapshot,
};

let days: Vec<TradeDay> = fetch_trade_calendar()?;        // 本地 parquet：1990-12-19 ~ 2027-12-31，共 9040 个交易日
is_trading_date(&days, "2026-12-28");                     // true；latest_trading_date(&days, today)
let snap: CalendarSnapshot = fetch_calendar("2026-12-01", "2026-12-31"); // 5 类事件并发抓取（约 1.2s）
snap.ok(); snap.total(); snap.errors;                     // 错误隔离：单源失败不拖垮其它源
for day in snap.days() { /* CalendarDay { date, econ, ipos, unlocks, earnings, dividends } */ }
snap.day("2026-12-31").map(|d| d.total());               // 单日聚合；CalendarDay::all() 展开为 CalendarEvent
```

- 交易日历：`<data_root>/reference/trade_calendar.parquet`（`date/is_open/prev_open/next_open`，只保留 `is_open=true` 的交易日），数据根由 `qcore::resolve_data_root(None)` 解析（`RUSTQUANT_DATA_ROOT` 或工作区默认路径）；文件缺失返回 Err。
- 5 类事件（东财数据中心 `datacenter-web.eastmoney.com/api/data/v1/get`，`Referer: https://data.eastmoney.com/`，每页 100 条、最多 20 页 / 1000 行）：

| 类别 `CalendarKind` | reportName | 关键字段 |
| --- | --- | --- |
| `Econ` 财经事件/经济数据 | `RPT_CPH_FECALENDAR` | `EconEvent{id,date,time,start,end,kind,city,title,content}`；`kind` 取 `FE_TYPE`（经济数据/行业会议/高峰论坛/事件/其他） |
| `Ipo` 新股申购 | `RPTA_APP_IPOAPPLY` | `IpoApply{code,name,apply_code,apply_date,listing_date,issue_price,online_apply_upper,issue_num,industry,market,issue_state}` |
| `Unlock` 限售解禁 | `RPT_LIFT_STAGE` | `UnlockEvent{code,name,free_date,free_shares,lift_market_cap,shares_type,b20_adjchrate,a20_adjchrate,free_ratio,total_ratio,holder_num,market}`（`free_shares` 万股、`lift_market_cap` 万元） |
| `Earnings` 财报预约披露 | `RPT_PUBLIC_BS_APPOIN` | `EarningsAppoint{code,name,report_name,report_date,appoint_date,first_appoint_date,actual_date,published,change,change_days,quarter,board}` |
| `Dividend` 分红送转 | `RPT_SHAREBONUS_DET` | `DividendEvent{code,name,ex_date,record_date,plan_notice_date,notice_date,report_date,bonus_it_ratio,bonus_ratio,it_ratio,cash_rmb,dividend_ratio,progress,plan}`（`cash_rmb` 元/10 股） |

- 日期过滤坑（实测）：东财 `filter` 上界只写 `<= '2026-12-28'` 会丢掉当天带时分的事件（3 条 vs 9 条），所以上界统一补成 `'end 23:59:59'`（`range_filter`）；空结果（`success=false` + `code=9201` / `message` 含「为空」）视为空页 `Ok(vec![])`，不是错误。
- `CalendarEvent{kind: Option<CalendarKind>, date, code, title, detail, tag}`：`tag` 为中文可读标签（如 `经济数据`/`事件`/`新股申购`/`限售解禁`/`财报预约`/`分红送转`），`detail` 由各源关键字段拼成（无内容时只留地区/代码等，不出现悬空分隔符）。
- 实测（2026-12-28，`cargo run -q -p qrealtime --example calendar_live -- [all|trade|econ|ipo|unlock|earnings|dividend|range <start> <end>]`）：`fetch_calendar("2026-12-01","2026-12-31")` → `ok=true total=1117`（econ 788 / ipo 9 / unlock 169 / earnings 1 / dividend 150），31 天全部有日期桶，耗时约 1.18s。

## 3. 存储

- 库文件：`<workspace>/.cache/db/realtime.duckdb`（与 qdata 的 `meta.duckdb` 同目录；环境变量 `RUSTQUANT_DB` 可覆盖目录，便于隔离测试）。
- 表 `realtime_quotes(ts, code, name, price, pct, volume, amount, prev_close, open, high, low, source, fetched_at)`，主键 `(code, ts)`。
- 表 `news(ts, source, id, title, content, url, hash)`，主键 `hash`。
- 表 `policy(ts, source, id, title, content, url, hash, category, tags, stocks, sentiment, sentiment_label, importance, fetched_at)`，主键 `hash`；查询 `latest_policy(limit)`、`policy_by_category(cat, limit)`、`policy_by_tag(tag, limit)`（`,`||tags||`,` LIKE `%,tag,%`）、`policy_by_stock(code, limit)`、`policy_count()`、`policy_counts_by_category()`。
- 写入均走事务（`BEGIN` / `COMMIT`，出错 `ROLLBACK`）；提供 `quote_history(code, limit)`、`prune_quotes_before(cutoff_ts)`、`counts()`。

## 4. 抓取封装

- 超时 5s（`HttpConfig::timeout`）、统一 Chrome UA、失败重试 2 次（线性退避 250ms）、响应体上限 8 MiB。
- GBK 解码用 `encoding_rs`（`=0.8.35` 锁定版本），避免腾讯/新浪乱码。
- 并发：`parallel_map` 用 `std::thread::scope` 起线程（无额外依赖），每个任务独立返回 `Result`，错误隔离。
- 交易时段：`is_trading_session(ts)` = 工作日（北京时间，周一至周五，且不在 2026 年休市清单）09:15–15:05；`market_session(ts)` 返回 `pre_open / morning / lunch_break / afternoon / closed / weekend / holiday`；`is_quote_fresh` 用于判断行情时间戳是否新鲜。

## 5. 单元测试（不依赖网络）

`cargo test -p qrealtime` 覆盖：

- 解析：东方财富/腾讯/新浪行情固定样例（`tests/data/*.json|txt`），校验价格、涨跌幅、成交量、成交额、时间戳；
- 解析：财联社/东方财富/新浪新闻固定样例，校验标题/内容/时间/链接；跨源同文同哈希；
- 哈希与签名：`md5`/`sha1` 标准向量、`fnv1a64` 稳定性、财联社签名串；
- 时间：北京时间换算（与 Node `Date` 对照值）、`weekday`、交易时段边界（09:14 / 09:15 / 15:05 / 15:06 / 周末 / 节假日）；
- 存储：内存 DuckDB 建表、行情 upsert 覆盖、新闻幂等写入、最近 N 条排序、prune、空写入；
- 政策：10 个固定样例的解析（gov.cn JSON、证监会列表/政策、央行 title 属性、发改委/财政部/上交所/深交所列表、东财 JSON）、分类/标签/个股/情绪/重要度、去重与 `limit`、存储幂等与按分类/标签/个股过滤；
- 日历：5 类东财固定样例（`tests/data/calendar_*.json`，含空结果样例）解析与字段映射、`CalendarSnapshot` 按日期分组、日期区间校验（非法区间在联网前 Err）、`month_range` 闰年、`trade_day_helpers`、错误隔离（`fetch_calendar_isolates_errors_without_network`，21 个）；
- HTTP：重试/错误隔离/并发保序（本地 mock 闭包，无网络）；
- 组合：`SyncReport::ok()` 语义、`default_watchlist()` 重导出（含 000300.SH / 399006.SZ）。

## 6. CI

推送后由 GitHub Actions 编译验证（`windows-latest`，`cargo build --release --workspace` + `cargo test --release --workspace`）；同样可在本机执行 `cargo test -p qrealtime`（114 个单测，不依赖网络；board 23 个、calendar 21 个）。
