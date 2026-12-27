# RustQuant

本机 A 股量化研究平台（Rust）：数据层 → 选股 → 日频回测 → 滚动样本外验证 → 原生桌面端（qdesk / egui）。

## 1. 桌面端（主路径）

直接运行 `bin/rustquant-desktop.exe`（无需命令行）：

| 页签 | 名称 | 说明 |
|---|---|---|
| 0 | 回测工作台 | 策略 / 回看 / 持仓数 / 调仓间隔 / 区间 / 初始资金 / 交易成本 → 报告（KPI、净值、回撤、月度收益、持仓、交易记录、每日收益、个股 K 线、绩效分析），可导出结果 |
| 1 | 选股扫描 | 单日选股与关键指标，可导出 CSV |
| 2 | 数据管理 | 数据体检 + 「数据库缓存」卡片：分片库路径、核心/全部数据集状态、分片文件数、库大小、最大分片（≤100 MB）、各数据集行数、分片明细；按钮「同步核心数据 / 同步全部数据 / 刷新状态」 |
| 3 | 策略库 | 内置策略与统一过滤规则说明 |
| 4 | 运行记录 | 本次会话的回测记录（参数、指标、净值、交易） |
| 5 | 滚动验证 | 预测 → 验证 → 改进：OOS 指标、逐折明细、参数演化、预测账本 |
| 6 | 同花顺连接 | 网关连接测试（默认 `http://127.0.0.1:19312`）、资金/持仓只读、thsapi 版本与更新、下单开关（默认关闭，开启需二次确认） |
| 7 | 问财选股 | 自然语言选股，结果可存为选股池供回测/选股使用 |
| 8 | 实时行情 | 自选行情 + 财经快讯 + 策略信号（落 `realtime.duckdb`） |
| 9 | 设置 | 数据目录、运行日志、交易成本、主题、关于 |

要点：

- **数据库缓存**：桌面端启动时在后台只读检查分片库状态（不抢写锁，可与其他回测进程并行）；回测/选股载入行情时若分片库缺失或核心数据集有变更，自动增量同步核心数据集（daily、limits、mv、adj、st、master、calendar、index_daily），完成后切回只读打开。数据管理页可查看状态、各数据集行数与分片明细，并一键「同步核心数据 / 同步全部数据 / 刷新状态」，进度显示在页面，不阻塞界面、无需命令行。载入顺序：二进制快照 → 分片库 → Parquet 直读。
- **初始资金**：回测工作台为自由文本框（单位：元，任意正数，如 `5000`、`123456.78`），不做区间限制。
- **同花顺下单**：默认禁用；需在「同花顺连接」页显式开启下单开关（二次确认），且单笔金额/数量不超过配置上限；所有请求写脱敏审计日志。需先启动同花顺客户端并运行 `ths-trade` 网关；未运行时页面给出指引，不崩溃。
- 命令行参数（用于自动化/截屏）：`--data-root <目录>`、`--tab <0-9>`、`--autorun`、`--report-tab <0-3>`、`--screenshot <png>`、`--scroll <px>`。

## 2. 数据目录约定

| 路径 | 说明 |
|---|---|
| `../行情/quant_data_v2`（默认，可用 `--data-root` 指定） | 原始行情数据，只读不写 |
| `<workspace>/.cache/db/`（可用 `RUSTQUANT_DB` 覆盖） | 分片 DuckDB 缓存：`meta.duckdb` + 按年/月切分的 `.duckdb` 分片，单分片 ≤ 100 MB，可随时重建、可整体拷贝 |
| `<workspace>/.cache/snapshots/` | 二进制行情快照（按数据库指纹自动失效重建） |
| `realtime.duckdb` | 实时行情与快讯缓存 |
| `<workspace>/.cache/upstream/thsapi/<version>/` | 自动下载的 thsapi 压缩包与解压结果 |

原始数据目录结构：`stock/1d/<YYYY>.parquet`（日线）、`stock/adj_factor`、`reference/price_limits`、`reference/st_history`、`reference/share_capital_daily`、`reference/securities_master`、`index/1d/<code>.parquet` 等；回测撮合与净值使用前复权价，涨跌停判断使用原始价。

## 3. 构建与发布（仅 GitHub CI）

- **只通过 GitHub Actions 编译**（`.github/workflows/ci.yml`，`windows-latest`）：`cargo build --release --workspace` → `cargo test --release --workspace` → 上传 artifact `rustquant-windows-x64`（`rustquant.exe`、`rustquant-desktop.exe`、`duckdb.dll`）。本机不执行 cargo/rustc 编译。
- 更新本机程序：CI 绿灯后下载 artifact，解压到 `bin/` 替换同名文件。
- 上游自动同步（每周）：`upstream-sync-ths.yml` 更新 `crates/qths/UPSTREAM.json`（luffy953/ths-trade 最新 commit、jyApiZx/thsapi 最新 release 与资产 URL/sha256），不把二进制提交进 git。

## 4. 回测规则与策略

- 调仓日收盘生成等权目标组合，**次日开盘**撮合（先卖后买，含滑点）；买入 100 股整数倍；T+1；开盘涨停不买、跌停不卖、停牌不交易。
- 费用：佣金万 0.3（最低 5 元）、卖出印花税 0.05%、过户费 0.001%；可选指数择时（指数收盘 < SMA 空仓）。
- 通用过滤：板块（默认沪深主板）、剔除 ST、上市满 120 日、20 日平均成交额 ≥ 5000 万。
- 策略：`momentum`（后复权收益降序）、`reversal`（升序）、`lowvol`（收益波动升序）、`microcap`（总市值升序）。
- 滚动验证：训练窗口内选参 → 测试窗口严格样本外；账本 `walkforward/ledger_vNNNN.json` 只追加。

## 5. 已知限制

- 仅日频回测；分钟线与 Level2 未接入；未做融券、分红税、ETF、北交所 30% 涨跌幅特殊规则。
- 桌面端运行记录仅保存在本次会话内存；实盘下单不接入虚拟资金池（仅手动/只读）。
