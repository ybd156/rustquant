# qths —— 同花顺自动下单接入

对接本地 REST 网关 [luffy953/ths-trade](https://github.com/luffy953/ths-trade)（默认 `http://127.0.0.1:19312`）与发行版 [jyApiZx/thsapi](https://github.com/jyApiZx/thsapi) 的客户端库 + 上游更新器。不内嵌任何券商协议，只做本机 HTTP 调用。

## 接入方式

1. **登录券商**：下载 thsapi x64 发行版（桌面端「同花顺连接」页可一键下载到 `.cache/upstream/thsapi/<version>/`），运行其中的 `xdemo.exe` 登录一次同花顺。
2. **启动网关**：运行 luffy953/ths-trade 的本地网关 exe（由作者另行分发，本仓库不内置二进制），默认监听 `127.0.0.1:19312`。
3. **连接测试**：桌面端左导航「同花顺连接」→「连接测试」，显示 health（connected / account / version / license 到期）与只读资金、持仓、委托。
4. **实盘下单（默认关闭）**：在「同花顺连接」页点击「开启实盘下单…」并二次确认；配置写入 `<workspace>/.cache/qths/config.json`。

## 网关接口

| 方法 | 路径 | qths 方法 | 说明 |
| --- | --- | --- | --- |
| GET | `/v1/health` | `health()` | 网关/券商连接状态、版本、授权到期 |
| GET | `/v1/balance` | `balance()` | 资金（只读） |
| GET | `/v1/positions` | `positions()` | 持仓（只读） |
| GET | `/v1/entrusts` | `entrusts()` | 委托（只读） |
| POST | `/v1/buy` | `buy(&OrderRequest)` | 买入（受安全闸门约束） |
| POST | `/v1/sell` | `sell(&OrderRequest)` | 卖出（受安全闸门约束） |
| POST | `/v1/cancel` | `cancel(&CancelRequest)` | 撤单（受安全闸门约束） |

```rust
use qths::{ThsConfig, ThsTradeClient, OrderRequest};

let cfg = ThsConfig::load_or_default(workspace).0; // 默认 trading_enabled = false
let client = ThsTradeClient::new(cfg, Some(workspace.join(".cache/qths/audit.log")))?;
let h = client.health()?;
let positions = client.positions()?;
// 仅当配置显式开启 trading_enabled=true 且在上限内才会真正发出请求：
// let resp = client.buy(&OrderRequest { symbol: "000001".into(), price: 9.50, amount: 100 })?;
```

## 配置项（`<workspace>/.cache/qths/config.json`）

| 字段 | 默认 | 说明 |
| --- | --- | --- |
| `gateway_url` | `http://127.0.0.1:19312` | 本地网关地址 |
| `timeout_ms` | `3000` | 单次请求超时（200–60000） |
| `max_retries` | `1` | GET 重试次数（≤5）；下单仅在连接被拒时重试，超时转为「结果未知」不重试 |
| `trading_enabled` | `false` | **实盘下单总开关**，默认关闭，仅显式写 `true` 才放行 |
| `max_order_amount` | `100` | 单笔最大数量（股） |
| `max_order_notional` | `10000` | 单笔最大金额（元） |

## 下单安全闸门（`gate`）

`check_order` 判定顺序：`trading_enabled` → 上限为正 → 6 位数字代码 → 价格有限正数 → `0 < 数量 ≤ max_order_amount` → 数量为 100 整数倍 → `价格 × 数量 ≤ max_order_notional`。
`check_cancel` 同样要求 `trading_enabled=true` 且委托号合法。被拒请求不会发出，但同样写入审计日志。桌面端「闸门自检」按钮离线跑 7 条用例（默认关闭拒绝、上限内放行、数量超限、金额超限、非整手、撤单开关）。

## 审计日志

`<workspace>/.cache/qths/audit.log`（JSONL）：时间（UTC）、接口、参数、结果（ok/error/被闸门拒绝）。`account` 等敏感字段经 `mask_account` 脱敏（仅保留前 4 后 4）。

## 上游更新器（`updater`）

- `UPSTREAM.json`：记录 luffy953/ths-trade 最新 commit（含 README / sdk 指纹与接口列表）与 jyApiZx/thsapi 最新 release tag + 资产 URL + sha256 + size。
- `Updater::new(workspace)` → `check_updates()` 实时查询 GitHub 并对比内置清单（`UpstreamManifest::bundled()`）。
- `download_thsapi(version)`：下载 x64 zip 到 `<workspace>/.cache/upstream/thsapi/<version>/`，校验 sha256，安全解压（拒绝路径穿越）；**不覆盖已存在的版本目录**（避免覆盖正在使用的 DLL）。
- 自动更新：`.github/workflows/upstream-sync-ths.yml` 每周一运行 `qupstream upstream-sync --kind ths`（`crates/qupstream/src/upstream.rs`），更新 `UPSTREAM.json` 并开 PR；README / sdk/shipan.py 指纹变化时在 PR 标题与正文标出 ⚠；不下载二进制进 git。

## 桌面端「同花顺连接」页（`crates/qdesk/src/ths.rs`，tab = 6）

网关地址 + 连接测试、health 状态（connected / account / version / license 到期）、只读资金/持仓/委托、thsapi 已下载版本 / 最新版本 / 有更新则「下载更新」（后台线程）、下单开关（默认关闭，开启需二次确认弹窗）、闸门自检、最近操作日志。网关未运行时显示启动指引，不崩溃不阻塞。
虚拟资金池页可通过 `ThsState::gateway_connected()` 读取「已连接 / 未连接 / 未测试」；实盘下单不自动接入虚拟池。

## 测试

`cargo test -p qths`：离线单测覆盖 health / buy / sell / cancel / 列表解析 / 安全闸门（关闭拒绝、超限拒绝、非整手）/ 审计脱敏 / 假网关 HTTP 往返 / 超时重试 / 上游更新器（假 GitHub：check、sha 校验、不覆盖、路径穿越拒绝）。桌面端联调可用 `node scripts/dev/fake_ths_gateway.mjs`（假网关，默认 19312 端口，`--disconnected` 模拟券商未登录）。
