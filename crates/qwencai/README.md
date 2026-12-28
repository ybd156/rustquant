# qwencai —— 同花顺问财选股（Rust 原生）

不依赖 Node / Python 的问财选股后端：`boa_engine` 执行 vendor 的 `hexin-v.js` 生成 `hexin-v` token →
`reqwest`（blocking + rustls）请求问财 robot 首屏与 landing 分页 → 解析成表格 → 写入 DuckDB 快照与选股池。

上游参考：`HeRiki/pywencai-enhanced` v0.3.0（`883f968`，见 `UPSTREAM.json`）；其中失效的 landing 接口已按实测修正。

## 接口实测（2026-12-28，本机 curl / Node 验证）

### 1) robot 首屏：`POST https://www.iwencai.com/unifiedwap/unified-wap/v2/result/get-robot-data`

```bash
# token 由 vendor/hexin-v.js 算出（见下）；请求头缺 hexin-v → 403 <h1>Nginx forbidden.</h1>
curl -s -X POST 'https://www.iwencai.com/unifiedwap/unified-wap/v2/result/get-robot-data' \
  -H 'hexin-v: <60 位 token>' \
  -H 'User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36' \
  -H 'Referer: https://www.iwencai.com/unifiedwap/result?w=%E6%B2%AA%E6%B7%B1300%E6%88%90%E5%88%86%E8%82%A1&querytype=stock' \
  -H 'Origin: https://www.iwencai.com' -H 'X-Requested-With: XMLHttpRequest' \
  -H 'Content-Type: application/x-www-form-urlencoded; charset=UTF-8' \
  --data-urlencode 'question=沪深300成分股' --data-urlencode 'perpage=100' --data-urlencode 'page=1' \
  --data-urlencode 'source=Ths_iwencai_Xuangu' --data-urlencode 'log_info={"input_type":"click"}' \
  --data-urlencode 'version=2.0' --data-urlencode 'secondary_intent=stock' \
  --data-urlencode 'add_info={"urp":{"scene":1,"company":1,"business":1},"contentType":"json","searchInfo":true}'
```

实测结果：`HTTP 200`，`status_code=0`，`data.answer[0].txt[0].content.components[0]` 为 `xuangu_tableV1` 表格组件：

- `data.columns`：`股票代码, 股票简称, 最新价, 最新涨跌幅, 股票市场类型`（列对象含 `key/index_name/unit/type/label`）
- `data.datas`：每行对象，如 `{"code":"000001","股票简称":"平安银行","最新价":"12.06","最新涨跌幅":"0.0","股票市场类型":"沪深300","market_code":"33","股票代码":"000001.SZ"}`（**值为字符串**）
- `data.meta`：`time="20261228 0000"`（数据日期）、`page="1"`、`limit="100"`、`extra.row_count=330`（总行数）
- `config.other_info.footer_info.url`：`/gateway/landing/getdata?...&page=1&perpage=100`（翻页入口，相对路径）

### 2) landing 翻页：`GET https://www.iwencai.com<footer_info.url>`，把 `page` 换成 2..N

- 实测：`GET` 正确（`page=2..4` 分别返回 100/100/30 行，合计 330 = `row_count`）；
- 响应结构：`{"status_code":"0","answer":{"components":[{"data":{"columns":[...],"datas":[...],"meta":{...}}}]}}`；
- **上游 pywencai 的 `POST /gateway/urp/v7/landing/getDataList` 已失效**：返回 `-8302 组件不存在`；
- 对 footer url 发 `POST` 表单 → `-305 comp_id参数异常`；POST 空 body → `411`。所以翻页必须用 `GET`。

### 3) 边界情况（实测）

| 场景 | 结果 |
| --- | --- |
| 无 token / 过期 token | `HTTP 403` + `<h1>Nginx forbidden.</h1>` |
| 空问题（`question=`） | `200`，`status_code=0`，`datas=[]`，`row_count=0`，`columns` 4 列（不报错） |
| `perpage>100` | 服务端按 100 截断（`limit=100`） |

### 4) hexin-v token

`hexin-v` 是 60 位动态 token，由同花顺 `hexin-v.js`（52KB 纯 ES5）用当前时间 + 浏览器环境计算。本 crate 不依赖 Node：
`src/vendor/prelude.js`（ES5 DOM 垫片：`console.log` 写入 `__hexin_out`，`__hexin_token()` 取最后输出）+
`hexin-v.js` 从 `var TOKEN_SERVER_TIME` 切出的纯算法段，在 `boa_engine` 里执行 `__hexin_token()`（`src/token.rs`）。

Node 验证命令（与 Rust 内同一脚本，用于对照）：

```js
const fs = require('fs');
const prelude = fs.readFileSync('crates/qwencai/src/vendor/prelude.js', 'utf8');
const src = fs.readFileSync('crates/qwencai/src/vendor/hexin-v.js', 'utf8');
const algo = src.slice(src.indexOf('var TOKEN_SERVER_TIME'));
console.log(new Function(prelude + '\n' + algo + '\n;return __hexin_token();')()); // 60 位 token
```

实测该 token 直接可用（带它请求 robot 返回 200）。

## 公开 API

```rust
use qwencai::{WencaiClient, WencaiStore, WencaiConfig};

// 客户端（读 .cache/settings.json 的 wencai 段；也可 WencaiClient::new(&WencaiConfig{cookie, hexin_v})）
let client = WencaiClient::from_settings()?;
let table = client.search("沪深300成分股 最新价 最新涨跌幅", 4)?; // max_pages 含首屏，最多 20 页
// table: query / query_type / data_date / total / columns / rows / codes / pages_fetched / token_source
let _ = client.test_connection()?;   // 查「沪深300成分股」首屏
let _ = client.token_warning();      // 内置引擎失败并回退到固定 token 时的提示

// 存储：<workspace>/.cache/db/wencai.duckdb（RUSTQUANT_DB 可覆盖目录）
let store = WencaiStore::open_default()?;              // WencaiStore::open(path) / open_readonly(path) / open_in_memory()
let id = store.insert_snapshot(&table.to_snapshot(now_ms))?;   // 追加快照，返回 id
let snap = store.latest_snapshot("沪深300成分股")?;      // Option<WencaiSnapshot>
let snaps = store.list_snapshots(10)?;                 // 最近 N 条
store.upsert_pool("核心池", "沪深300成分股", now_ms)?;   // 新增/更新选股池（created_at 保留）
let pools = store.list_pools()?;                       // 池 + 最新快照回填的 codes/data_date/row_count
let codes: Vec<String> = store.pool_codes("核心池")?;  // ["000001.SZ", ...]
store.delete_pool("核心池")?;
```

辅助函数：`parse::{parse_robot_response, parse_landing_response, build_landing_url, normalize_code, normalize_data_date,
extract_codes, is_auth_failure}`、`token::{generate_hexin_token, is_valid_token_shape}`、
`settings::{default_settings_path, load_settings, save_wencai_config, sanitize_cookie, mask_cookie}`。

### 设置（`.cache/settings.json` → `wencai` 段）

```json
{ "wencai": { "cookie": "v=...; cid=...", "hexin_v": "" } }
```

- `cookie`：浏览器登录问财后的 Cookie（可为空）；写入前会去掉 CR/LF 并折叠空白（`sanitize_cookie`）。
- `hexin_v`：可选固定 token，仅在内置 JS 引擎生成失败时回退使用（`token_source="fallback"`，界面给出提示）。
- 保存时用 `#[serde(flatten)]` 保留文件中其它段（如 `realtime`）的键。

### 抓取策略

- 超时 15s（连接 5s），鉴权失败（401/403/HTML/登录类 status_code）刷新 token 重试 1 次（`with_options` 可调）；
- token 缓存 300s（与上游一致）；同页多次失败后返回最后一次错误（错误信息截取响应前 200 字符）；
- 翻页：首屏 `perpage=100`，之后 `page=2..=max_pages`，直到 `rows >= total` 或某页不足 100 行；
  列集合漂移时按列名重排；最终行数超过 `total` 时截断到 `total`。

### DuckDB 表结构

```sql
CREATE TABLE IF NOT EXISTS wencai_snapshots (
    id BIGINT PRIMARY KEY, query VARCHAR NOT NULL, query_type VARCHAR,
    fetched_at BIGINT NOT NULL, data_date VARCHAR, row_count BIGINT,
    columns_json VARCHAR, rows_json VARCHAR
);
CREATE TABLE IF NOT EXISTS wencai_pools (
    name VARCHAR PRIMARY KEY, query VARCHAR NOT NULL,
    created_at BIGINT NOT NULL, updated_at BIGINT NOT NULL
);
```

## 测试

```bash
cargo test -p qwencai        # 单测不依赖网络：解析用 tests/data/*.json 固定样例；token 用内置 JS 引擎真实生成
```

- `tests/data/robot_sample.json`（robot 首屏，100 行，row_count=330）
- `tests/data/landing_page2_sample.json`（landing 第 2 页，100 行，page=2）
- `tests/data/empty_sample.json`（空结果，0 行）

## 目录

```
src/lib.rs        导出与 crate 文档
src/model.rs      WencaiTable / NewSnapshot / WencaiSnapshot / WencaiPool / WencaiConfig
src/parse.rs      robot / landing 响应解析、代码规范化、footer url 拼装、鉴权失败判定
src/token.rs      boa_engine 执行 hexin-v.js 生成 token
src/client.rs     robot 首屏 + landing 翻页 + token 刷新重试
src/settings.rs   .cache/settings.json 的 wencai 段读写与脱敏
src/store.rs      DuckDB 快照/选股池存储
src/vendor/       hexin-v.js（上游原样裁剪）、prelude.js（DOM 垫片）；hexin-v.bundle.js 仅本地参考不入库
tests/data/       解析用固定响应样例
UPSTREAM.json     上游仓库/commit/文件 sha256/接口记录
```

## 桌面端接入（qdesk · 问财选股 tab 7）

- 页签 7「问财选股」：输入问句（默认「沪深300成分股 最新价 涨跌幅 成交额」）→ 查询并落库 → 展示表格
  （最多 12 列 / 80 行）与代码列表；「查询」按钮 / `--tab 7` 自动运行（`--screenshot` 会等查询结束再出图）。
- 选股池卡片：把最近一次查询保存为命名池（空名取问句前 24 字）；列表可「重查」（按保存的问句再查一次）、
  「删除」。池的代码来自快照里规范化的 `codes`（如 `600519.SH` / `000001.SZ`）。
- 设置卡片：粘贴浏览器 Cookie → 保存到 `.cache/settings.json` 的 `wencai` 段（界面只显示脱敏值）。
- 回测工作台 / 选股扫描的「问财池」下拉：选中某个池后，派发任务时把 `pool_codes` 带上；
  引擎侧 `run_with_universe` / `StrategyKind::select_in` 只在池内选股（池内不套用板块 / 成交额 / 上市天数 / ST 过滤），
  `qengine::universe_ids` 负责把 `600519` / `600519.SH` 等代码映射到行情库的 `symbol_id`（匹配不到则任务报错提示）。

## 上游同步

- `UPSTREAM.json` 记录上游仓库、commit、各文件 sha256 与两个接口的形态；`qupstream upstream-sync --kind wencai`
  （`crates/qupstream/src/upstream.rs`）查询最新 commit 与文件指纹，`.github/workflows/upstream-sync-wencai.yml` 每周一自动跑并开 PR。
- 若 `wencai.py` 或 `hexin-v.js` 指纹变化（PR 里标 ⚠）：先本机用 Node 按「接口实测」一节的脚本重算 token、
  用 curl 实测 robot / landing 两个接口，再按需更新 `client.rs` / `parse.rs`；
  `hexin-v.js` 需重新按 `var TOKEN_SERVER_TIME` 裁剪并替换 `src/vendor/hexin-v.js`（`UPSTREAM.json` 的
  `local_additions` 记着裁剪点）。
- `hexin-v.bundle.js`（约 5 MB 的完整 webpack 产物）只在本地对照用，已列入 `.gitignore`，不进仓库。
