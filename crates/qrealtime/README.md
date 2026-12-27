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
# Python 验证签名（返回 errno=0）
python -c "
import hashlib,urllib.parse,urllib.request
q={'app':'CailianpressWeb','category':'','last_time':'','os':'web','refresh_type':'1','rn':'5','sv':'8.4.6'}
qs=urllib.parse.urlencode(sorted(q.items()))
sign=hashlib.md5(hashlib.sha1(qs.encode()).hexdigest().encode()).hexdigest()
req=urllib.request.Request('https://www.cls.cn/v1/roll/get_roll_list?'+qs+'&sign='+sign,headers={'Referer':'https://www.cls.cn/telegraph','User-Agent':'Mozilla/5.0'})
print(urllib.request.urlopen(req,timeout=8).read()[:300])
"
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

## 2. 公开 API

```rust
use qrealtime::{
    fetch_quotes, fetch_quotes_with, fetch_quotes_from, QuoteSource, QUOTE_SOURCE_CHAIN,
    fetch_news, fetch_news_with, NewsSource, NEWS_SOURCES,
    HttpClient, HttpConfig, RealtimeStore, default_realtime_db_path,
    sync_once, SyncReport,
    is_trading_session, is_trading_day, market_session,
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
```

其它辅助：`normalize_code`（`sh600000` / `600000.SH` / 裸 6 位 → `600000.SH`）、`default_watchlist()`（默认 000300.SH、399006.SZ、000001.SH、399001.SZ + 600519.SH、000858.SZ、601318.SH、600036.SH、300750.SZ、000001.SZ）、`parse_eastmoney / parse_tencent / parse_sina`、`parse_cls / parse_eastmoney_news / parse_sina_news`（可离线调用，便于固定样例测试）。

## 3. 存储

- 库文件：`<workspace>/.cache/db/realtime.duckdb`（与 qdata 的 `meta.duckdb` 同目录；环境变量 `RUSTQUANT_DB` 可覆盖目录，便于隔离测试）。
- 表 `realtime_quotes(ts, code, name, price, pct, volume, amount, prev_close, open, high, low, source, fetched_at)`，主键 `(code, ts)`。
- 表 `news(ts, source, id, title, content, url, hash)`，主键 `hash`。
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
- HTTP：重试/错误隔离/并发保序（本地 mock 闭包，无网络）；
- 组合：`SyncReport::ok()` 语义、`default_watchlist()` 重导出（含 000300.SH / 399006.SZ）。

## 6. CI

只通过 GitHub Actions 编译（`windows-latest`，`cargo build --release --workspace` + `cargo test --release --workspace`），本机不执行 `cargo`。
