# RustQuant · A 股量化研究平台

基于本机 `行情/quant_data_v2`（A 股全市场 1 分钟线 / 日线 / 复权因子 / 参考表 / 指数，2011-01-04 至 2026-12-24）的 Rust 量化平台：
**数据层 → 选股策略 → 日频回测引擎 → CLI → 内置 HTTP 看板 → 原生桌面版（qdesk / eframe · egui）**。

> 状态（2026-12-27）：已在本机 `cargo 1.100.1` 编译通过（0 error），5 个单测通过，`data-check` / `backtest` / `screen` / `serve` 均已实测（见第 8 节）。
> 桌面版 `qdesk` 已按「暖纸实验笔记本」方向完成界面重构，`cargo build -p qdesk` 通过（0 warning）；内置 `--screenshot` 自动截屏已修复并实测（见第 2、3、4 节）。
> 注意：本机 `cargo` 位于 `~/.cargo/bin`，不在默认 PATH 中，需先 `export PATH="$HOME/.cargo/bin:$PATH"`。

## 1. 目录结构

```text
rustquant/
├── Cargo.toml                 # workspace
├── scripts/
│   └── capture.ps1            # 开发辅助：自动截取桌面版界面为 PNG（见第 4 节）
└── crates/
    ├── qcore/                 # 纯逻辑核心（零第三方依赖）
    │   ├── date.rs            # Date = 1970-01-01 起的天数；parse/format；ts→date；weekday
    │   ├── model.rs           # Board 板块判定、Bar、Limit、IndexBar、SecurityInfo
    │   ├── fee.rs             # A 股费用模型：佣金万0.3(最低5元)/印花税0.05%(卖)/过户费0.001%/滑点
    │   ├── portfolio.rs       # 现金、持仓、T+1 可卖、100 股整数倍、成交流水
    │   └── metrics.rs         # 总收益、CAGR、年化波动、Sharpe、最大回撤、Calmar
    ├── qdata/                 # Parquet 数据层（parquet + arrow-array）
    │   └── src/lib.rs         # Store：日线、指数、交易日历、涨跌停、ST、市值、主表、复权因子
    ├── qengine/               # 回测引擎
    │   ├── market.rs          # MarketData：内存序列、day_symbols、涨跌停/ST/市值/复权/指数查询
    │   ├── strategy.rs        # momentum / lowvol / microcap 选股（等权）
    │   └── backtest.rs        # 收盘信号 → 次日开盘成交；T+1；涨跌停/停牌；指数择时
    ├── qcli/                  # 可执行程序 `rustquant`
    │   ├── main.rs            # 子命令 data-check / backtest / screen / serve
    │   └── server.rs          # std::net 内置 HTTP 看板（无 tokio/axum）
    ├── qrealtime/             # 实时行情 + 财经快讯采集后端（东方财富/腾讯/新浪、财联社/东财/新浪 7x24 → realtime.duckdb）
    ├── qwencai/               # 问财选股客户端（JS 引擎生成 hexin-v token + 选股池落库）
    └── qdesk/                 # 原生桌面版 `rustquant-desktop`（eframe / egui 0.38）
        ├── main.rs            # 应用状态、后台任务线程、左导航 / 顶栏 / 底栏、命令行参数、--screenshot 截屏
        ├── theme.rs           # 设计令牌与控件样式（暖纸色板、深绿主色、宋体标题、等宽数字）
        ├── pages.rs           # 六个页面视图与实验笔记本组件
        ├── charts.rs          # 净值 / 回撤 / 月度收益 / 持仓 / K 线 / 迷你走势图
        ├── params.rs          # 回测 / 选股参数与策略表
        ├── analysis.rs        # 基准对比、月度收益、回撤区间、个股 K 线等分析计算
        ├── ths.rs             # 同花顺连接页（tab = 6）
        ├── wq.rs              # 问财选股页（tab = 7）
        └── rt.rs              # 实时行情与资讯页（tab = 8：自选行情 + 快讯时间线 + 策略信号）
```

## 2. 桌面版（qdesk）界面说明

### 2.1 视觉方向：暖纸实验笔记本

- **配色**：暖纸色画布与卡片、深绿主色（`ACCENT`）、涨红跌绿；一个视觉主角——**总收益**（深绿底 KPI 卡）。完整色板见「设置 → 主题 · 暖纸实验笔记本」。
- **字体**：标题用宋体（衬线），数字与代码用等宽字体，正文用无衬线体。
- **图表**：策略净值深绿实线、沪深 300 灰虚线、回撤红色浅填充、网格 `#EFEBE1`；K 线 S 标记与卖出柱为绿色、MA20 暖赭石 `#B08A4F`；坐标与提示均为等宽字体，横轴刻度按宽度自适应。
- **窗口**：标题「RustQuant · A股量化研究平台」，默认 1320×840（最小 1080×660）；DPI 1.5 下截图输出 1980×1260。渲染默认固定 `WGPU_BACKEND=dx12`（本机 GL 探测会崩溃）。

### 2.2 整体布局

| 区域 | 说明 |
|---|---|
| 底栏 | 全宽 26px 深色状态条：状态指示 + 运行耗时 |
| 左栏（200px） | 品牌区（深绿圆角方块 `RQ` / RustQuant / 实验笔记本）+ 功能导航 10 项 + 底部固定的数据目录与体检概要 |
| 顶栏（46px） | 左：面包屑（页面名 / 当前摘要）；右：「数据截至」胶囊 + 深绿主行动按钮（回测页「开始回测」、选股页「开始扫描」、运行记录页「＋新建回测」） |
| 中央工作区 | 可滚动；页面内横向参数条（回测三行 / 选股两行）与报告、结果、体检、策略库、运行记录、设置内容都在滚动区内 |

左栏导航徽标：数据管理显示最新交易日 `MM-DD`，策略库显示内置策略数，运行记录显示本次会话记录条数。
**运行日志不单独占栏**：在「设置 → 最近运行日志」卡片里查看（最多保留 400 条）。

### 2.3 十个页面

| 页签 | 名称 | 内容 |
|---|---|---|
| 0 | 回测工作台 | 参数条（策略 / 回看 / 持仓数 / 调仓 / 区间 / 资金 / 交易成本等）→ 运行后显示报告：报告头（策略胶囊、期末权益 / 总费用 / 成交笔数、「导出回测结果」）+ 5 张 KPI 卡（总收益、年化收益、最大回撤、夏普比率、胜率 · 交易；宽屏横排单行，窄屏自动折成 3+2 / 2+2+1）+ 主图面板 + 最近交易 / 最近运行两栏 |
| 1 | 选股扫描 | 参数条（策略 / 回看 / 选股数 / 选股日等）→ 选股结果：策略胶囊 + 选股日 / 入选只数 / 等权目标组合说明 +「导出 CSV」+ 入选个股列表与关键指标 |
| 2 | 数据管理 | 本地行情数据体检：数据概览（证券数、交易日数、年份覆盖、最新交易日）+ 指数数据 + 数据库缓存卡片（分片库状态、分片明细、一键同步核心/全部数据、刷新状态） |
| 3 | 策略库 | 内置策略模型（逻辑说明）与统一规则（板块、ST、上市满 120 日、成交额门槛等） |
| 4 | 运行记录 | 「实验笔记本」：顶部筛选 chips（全部 + 各策略短名，按时间倒序）与「清空记录」；可展开的实验卡片（编号 `R-0001` 起、摘要、关键指标、迷你走势图、净值图、最近交易）；右侧 284px 详情栏显示参数快照、数据版本与虚线提示；无记录时显示空状态与「去回测工作台 / 去选股扫描」入口 |
| 5 | 滚动验证 | 预测 → 验证 → 改进：进入页面自动检查数据是否推进；展示 OOS 总览指标卡、OOS 净值曲线（含沪深 300）、逐折明细（训练期 / 选中参数 / 测试期 / 收益 / 超额 / 夏普 / 回撤 / 命中率 / IC / 胜基准）、逐年度收益、参数演化、预测账本（当时名单 + 后续验证）；顶栏按钮「检查新数据」 |
| 6 | 同花顺连接 | 同花顺数据源连接测试与状态 |
| 7 | 问财选股 | 自然语言选股（同花顺问财）→ 结果表 → 选股池（回测/选股页股票池下拉可直接选用） |
| 8 | 实时行情 | 自选股实时行情（交易时段约 4s 刷新）+ 实时财经快讯时间线（来源筛选、关键词高亮、关联股票一键加自选）+ 策略信号面板（最近一次回测持仓 / 选股候选）+ 采集开关与设置；数据落 `realtime.duckdb`，默认启动时自动采集（可在页面或设置中关闭） |
| 9 | 设置 | 数据目录、最近运行日志、交易成本（当前回测参数）、主题 · 暖纸实验笔记本（色板）、命令行参数、关于 |

**回测工作台报告子页签**（`--report-tab 0..3`）：

| 子页签 | 内容 |
|---|---|
| 0 交易记录 | 成交流水表（交易日期、证券代码、方向、成交价格、成交数量、成交金额、手续费；默认只显示前若干笔，完整记录用「导出回测结果」） |
| 1 每日收益 | 每日资产表（日期、总资产、当日盈亏、日收益率、回撤、沪深 300 净值）与每日盈亏 / 买卖金额图 |
| 2 个股K线 | 选中个股的 K 线 + 买卖点（S 标记）+ MA20 等均线，以及该股成交明细 |
| 3 绩效分析 | 收益 / 风险 / 基准对比指标（总收益率、年化收益率、基准年化、超额、最大回撤及回撤日、胜率、盈亏比、年化波动率、换手率等）与当前成本口径说明 |

主图面板另有子页签：`0 净值`（策略 vs 沪深 300）/ `1 回撤` / `2 月度收益` / `3 持仓`。

## 3. 桌面版命令行参数

可执行文件：`target/debug/rustquant-desktop.exe`（`cargo build -p qdesk`）或 `target/release/rustquant-desktop.exe`（`cargo build --release -p qdesk`）。

| 参数 | 说明 |
|---|---|
| `--data-root <目录>` | 指定行情数据目录；默认 `../行情/quant_data_v2`（相对启动时的当前目录） |
| `--autorun` | 启动后自动运行当前页签（回测 / 选股）；数据体检（页签 2）始终在启动时加载 |
| `--tab <0-9>` | 启动页签：`0` 回测工作台 / `1` 选股扫描 / `2` 数据管理 / `3` 策略库 / `4` 运行记录 / `5` 滚动验证 / `6` 同花顺连接 / `7` 问财选股 / `8` 实时行情 / `9` 设置；超出范围钳制到 9 |
| `--report-tab <0-3>` | 回测报告子页签：`0` 交易记录 / `1` 每日收益 / `2` 个股K线 / `3` 绩效分析；超出范围钳制到 3 |
| `--screenshot <png>` | 等当前页签数据就绪并渲染完成后，自动保存 PNG 并退出；**隐含 `--autorun`** |
| `--scroll <px>` | 截屏前把中央滚动区滚到指定垂直偏移（egui 逻辑像素，默认 0） |

示例：

```bash
# 回测工作台首屏（需等一次回测完成）
./target/release/rustquant-desktop.exe --screenshot shots/workbench.png

# 回测「每日收益」子页签，并向下滚动 520 像素
./target/release/rustquant-desktop.exe --screenshot shots/daily.png --tab 0 --report-tab 1 --scroll 520

# 选股扫描 / 数据管理 / 策略库 / 运行记录 / 滚动验证 / 设置
./target/release/rustquant-desktop.exe --screenshot shots/screen.png --tab 1
./target/release/rustquant-desktop.exe --screenshot shots/data.png --tab 2
./target/release/rustquant-desktop.exe --screenshot shots/library.png --tab 3
./target/release/rustquant-desktop.exe --screenshot shots/history.png --tab 4
./target/release/rustquant-desktop.exe --screenshot shots/walkforward.png --tab 5
./target/release/rustquant-desktop.exe --screenshot shots/settings.png --tab 9

# 实时行情与资讯（自选股行情 + 财经快讯时间线 + 策略信号；自动启动后台采集）
./target/release/rustquant-desktop.exe --screenshot shots/realtime.png --tab 8
```

`--screenshot` 模式行为与退出码：

- **启动的任务**：页签 1 → 选股扫描；页签 4 → 先跑一次回测（用于填充运行记录）；页签 5 → 滚动验证（推进/读取预测账本）；页签 8 → 自动启动实时采集线程并等待首轮行情/快讯（或已读取到实时库缓存）；其余页签（0/2/3/6/7/9）→ 回测工作台/数据体检，其中 2/3/6/7/9 只等数据体检（3/6/7/9 无需等待任务）。
- **就绪判定**：后台任务结束（`busy=false`）且当前页数据已到（0/4 等回测结果、1 等选股结果、5 等滚动验证结果、2/3/9 等数据体检、6/7 等同花顺/问财就绪、8 等实时数据），再稳定渲染 8 帧后发起**一次**窗口截图请求。
- **保存与退出**：截图回调里写出 PNG（父目录不存在会自动创建），标准输出打印 `screenshot saved: <path> (<宽>x<高>)`，随即以退出码 `0` 结束进程。
- **失败诊断**（stderr 前缀 `screenshot mode:`）：任务失败 → 退出码 `1`；就绪后 30 秒仍未收到截图回调（窗口被隐藏等）→ 退出码 `2`；图像缓冲无效 / 建目录失败 / 写文件失败 → 退出码 `2`；`--data-root`、`--screenshot`、`--scroll`、`--tab`、`--report-tab` 缺少取值 → 打印 `参数 <flag> 缺少取值`，退出码 `2`。
- **注意**：`--scroll` 是逻辑像素，不是物理像素；在 1.5 倍 DPI 下 520 逻辑像素约等于 780 物理像素。

## 4. 截图与验收流程（scripts/capture.ps1）

### 4.1 构建

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cd D:/Documents/量化学习/rustquant
cargo build -p qdesk                 # debug；或 cargo build --release -p qdesk
```

### 4.2 用 capture.ps1 截图（推荐）

`scripts/capture.ps1` 默认调用程序内置的 `--screenshot`：自动运行当前页签的数据任务，等页面渲染完成后保存 PNG 并退出，无需人工看着窗口。

```powershell
# 回测工作台（默认页签 0）
pwsh -File scripts/capture.ps1 -Out shots/workbench.png

# 每日收益子页签并向下滚动
pwsh -File scripts/capture.ps1 -Out shots/daily.png -ReportTab 1 -Scroll 520

# 选股扫描 / 数据管理 / 策略库 / 运行记录 / 设置
pwsh -File scripts/capture.ps1 -Out shots/screen.png -Tab 1
pwsh -File scripts/capture.ps1 -Out shots/data.png -Tab 2
pwsh -File scripts/capture.ps1 -Out shots/library.png -Tab 3
pwsh -File scripts/capture.ps1 -Out shots/history.png -Tab 4
pwsh -File scripts/capture.ps1 -Out shots/settings.png -Tab 5

# 旧模式：对已经打开的 rustquant-desktop 窗口做屏幕抓取（-Scroll 为滚轮格数，正数向下）
pwsh -File scripts/capture.ps1 -Out shots/live.png -Window -Scroll 8
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `-Out <png>` | `shot.png` | 输出 PNG 路径；相对路径按**当前目录**解析，父目录不存在会自动创建 |
| `-Tab <0..5>` | `0` | 页签：0 回测工作台 / 1 选股扫描 / 2 数据管理 / 3 策略库 / 4 运行记录 / 5 设置 |
| `-ReportTab <0..3>` | `0` | 回测报告子页签（仅 `-Tab 0` 生效）：0 交易记录 / 1 每日收益 / 2 个股K线 / 3 绩效分析 |
| `-Scroll <px>` | `0` | 内置模式：中央滚动区垂直偏移（egui 逻辑像素）；`-Window` 模式：滚轮格数 |
| `-DataRoot <dir>` | 程序默认 | 透传为 `--data-root` |
| `-Exe <path>` | 自动 | 未指定时优先 `target/release/rustquant-desktop.exe`，其次 `target/debug/rustquant-desktop.exe` |
| `-TimeoutSec <n>` | `300` | 等待进程退出的秒数；超时会结束进程并抛错 |
| `-Window` | 关 | 旧抓窗模式：用 `user32` + `System.Drawing` 抓取已打开窗口的屏幕画面 |

成功时输出 `OK <绝对路径> (<字节数> bytes)`；退出码非 0、超时或进程退出后仍未生成文件都会抛错。
脚本以仓库根目录为工作目录启动程序（默认数据目录 `../行情/quant_data_v2` 因此生效），并优先选用 release 产物。

### 4.3 验收步骤

1. 若上一次运行还残留进程，先清理：`MSYS_NO_PATHCONV=1 taskkill /F /IM rustquant-desktop.exe`。
2. 运行 `cargo build -p qdesk`（或 `--release`），确认编译通过。
3. 执行上表的截图命令；检查退出码为 `0`，且标准输出有 `screenshot saved: ... (1980x1260)`（或脚本的 `OK ... bytes`）。
4. 预期耗时（debug 构建，1.5 倍 DPI）：页签 2 约 5 秒；页签 1 约 25 秒；页签 0 / 4 需先跑完一次回测，约 60–110 秒（release 约 20–40 秒）；页签 3 / 5 仅等数据体检，数秒内完成。
5. 打开 PNG 逐张核对：
   - 页面与页签名一致（顶栏面包屑、左栏选中项、主行动按钮）；
   - `--report-tab` 选中的报告子页签正确，`--scroll` 生效（内容确实向下滚动）；
   - 图表配色、KPI 数值、表格文字无溢出、无重叠、无空白页；PNG 尺寸为 1980×1260（DPI 1.5）。
6. 验收完成后删除临时截图，避免把截图产物提交进仓库。

### 4.4 常见问题

- **卡住不退出**：`--screenshot` 就绪后 30 秒未收到回调会以退出码 2 退出并打印 `screenshot mode: timed out waiting for screenshot callback`；检查是否有其他程序占着 GPU 或窗口被隐藏。`capture.ps1` 另有 `-TimeoutSec` 兜底。
- **截到旧页面 / 空页面**：确认用的是本次构建的产物（脚本优先 release，若 release 是旧版本请重新 `cargo build --release -p qdesk` 或显式传 `-Exe target/debug/rustquant-desktop.exe`）。
- **`--screenshot` 报「缺少取值」**：参数后必须紧跟 PNG 路径。
- **MSYS / Git Bash 路径**：原生 exe 不认 MSYS 的 `/tmp/...` 路径，请使用 `D:/...` 或相对路径。

## 5. 数据口径（与 quant_data_v2 对齐）

| 项 | 约定 |
|---|---|
| 日线 | `stock/1d/<YYYY>.parquet`：`ts`(int64 ms，当日 00:00 UTC)、`symbol`、`open/high/low/close`(元)、`volume`(股)、`amount`(元) |
| 复权 | `stock/adj_factor/<YYYY>.parquet` 为**事件表**（symbol 后缀 `.SH/.SZ/.BJ/.NQ`，需映射为 `.XSHG/.XSHE/.XBSE`，`.NQ` 丢弃）；按 `(symbol, date)` 向后 asof 取最近一次（首个事件日之前沿用最早因子）；因子是阶梯函数、只增不减。**撮合与净值使用前复权价** = 原价 × 因子(当日) / 因子(最后一根 bar)，因此最新价与真实价一致、历史价按送转/分红折算；涨跌停判断仍用原始开盘价对照 `price_limits` 表 |
| 涨跌停 | `reference/price_limits/<YYYY>.parquet`：`limit_up/limit_down/limit_basis`；开盘价即涨停不买、即跌停不卖 |
| ST | `reference/st_history.parquet`：`start_date..end_date` 区间判定 |
| 市值 | `reference/share_capital_daily/<YYYY>.parquet`：`total_mv` 用于微盘策略 |
| 上市日期 | `reference/securities_master.parquet`：`list_date`，用于上市满 N 日过滤 |
| 指数 | `index/1d/<code>.parquet`：`date`(date32) + OHLCV，默认 `000300.SH` 用于择时 |
| 板块 | 按代码前缀判定：`60`→沪主板、`00`→深主板、`30`→创业板、`688/689`→科创板、`.XBSE`→北交所 |
| 停牌 | 当日无 bar 即不交易（引擎跳过） |

### 5.1 本地分片数据库缓存 + 二进制快照（默认启用）

原始 `quant_data_v2` 只读不写；RustQuant 在其之外维护一个**可随时重建的本地缓存**（默认 `rustquant/.cache/db/`，可用 `RUSTQUANT_DB` 覆盖）：

- **分片 DuckDB**：元数据在 `meta.duckdb`，大表按年份/月份切分为独立 `.duckdb` 分片，单分片 ≤ 100 MB；可整体拷贝到其他机器。
- **多进程并发只读**：回测 / 选股 / 桌面端以只读方式打开 DuckDB，不长期持有写锁，多个进程可同时读取；仅在库缺失或数据变更时短暂持有写锁同步核心数据集（`daily/limits/mv/adj/st/master/calendar/index_daily`），同步后立即释放并切回只读打开。桌面端启动只做只读状态检查，不抢写锁。
- **增量同步**：记录每个源文件的 `(size, mtime)` 指纹与核心源文件指纹，只重建发生变化的分片；`data sync` 检查不每次全量扫描大表。
- **持久化二进制快照**：从数据库载入后写出 `.cache/snapshots/market_<hash>.bin`（按数据库路径 + schema 版本 + 原始数据版本 + 区间 + 指数代码做 key）。桌面端 / CLI 启动优先读快照，不碰 DuckDB 锁；数据版本变化时 key 变化，自动重建。
- **载入顺序与真实提示**：二进制快照 → DuckDB 只读库 → Parquet 直读；实际来源与耗时写入运行日志，回退 Parquet 时明确写出原因（不再显示「首次运行」等文案）。
- **桌面端数据管理**：页面内「数据库缓存」卡片可查看核心/全部数据集状态与分片明细，一键「同步核心数据 / 同步全部数据 / 刷新状态」，无需命令行；回测工作台初始资金改为自由输入（单位：元，任意正数）。
- 查询在库内用整数 `sym` 关联，输出时再映射回 `symbol`；库内日期列为 `YYYYMMDD` 整数，`db.rs` 边界统一与引擎 `Date`（自 1970-01-01 天数）互转。

```bash
# 建立/增量同步分片库（核心数据集可只同步核心）
rustquant data sync
# 查看分片库状态（分片数、最大分片、schema、是否与原始数据同步、各表行数）
rustquant data status
# 列出分片文件与大小
rustquant data shards
# 数据体检（含分片库状态）
rustquant data-check
# 强制走 Parquet：RUSTQUANT_NO_DB=1 rustquant backtest ...
```

一致性测试：`cargo test --release -p qengine --test db_parity`（本机有原始数据时对比 DuckDB 与 Parquet 两条路径的标的、日线、复权、涨跌停、市值、ST、指数与择时结果；无数据时自动跳过）。

## 6. 回测规则

1. 调仓日（每 `rebalance_days` 个交易日）**收盘后**生成目标组合（等权）。
2. **次日开盘**撮合：先卖后买；价格加/减 `slippage_bps` 滑点。
3. 买入按 100 股整数倍；卖出可用零股；**T+1**（当日买入次日才可卖）。
4. 开盘即涨停 → 不买；开盘即跌停 → 不卖；停牌（无 bar）→ 不交易。
5. 费用：佣金万 0.3（单笔最低 5 元）、卖出印花税 0.05%、过户费 0.001%（双边）。
6. 可选指数择时（`--market-filter 000300.SH:20`）：指数收盘 < SMA(window) 时空仓。
7. 绩效：逐日收盘权益曲线 → 总收益、CAGR（252 交易日/年）、年化波动、Sharpe、最大回撤、Calmar、换手。
8. **预热**：回测装载数据时自动向前多读 400 个自然日，保证起始日就有 `lookback` 动量 / 20 日均额 / 复权因子 / 指数均线，信号从第一天起有效（交易仍只在 `--start` 之后发生）。
9. 成交记录里的 `price` 为前复权价；持仓与净值同样以前复权口径计。

## 7. 策略

| 名称 | 逻辑 |
|---|---|
| `momentum` | 过去 `lookback` 个交易日后复权收益率降序，取前 `top_k` 只等权 |
| `reversal` | 过去 `lookback` 个交易日后复权收益率升序（跌得最多），取前 `top_k` 只等权 |
| `lowvol` | 过去 `lookback` 日收益率标准差升序，取前 `top_k` 只等权 |
| `microcap` | 当日 `total_mv` 升序，取前 `top_k` 只等权 |

通用过滤：板块（默认沪深主板）、剔除 ST、上市满 120 日、20 日平均成交额 ≥ `min_amount`（默认 5000 万）。

### 7.1 滚动样本外验证（walk-forward）

回答「用当时的信息预测当时股市 → 用后面发生的验证预测准确度 → 据此改进 → 循环」是否真的有效。

- **每折流程**：训练窗口（默认 3 年）内评估候选参数网格（`lowvol / microcap / momentum / reversal` × `lookback∈{60,120,250}` × `top∈{10,20}` × `rebalance∈{5,10}`，共 48 组）→ 选出训练期最优参数 → 原样跑下一段未见过的测试窗口（默认 1 年，步长 1 年，起始年 2014）。训练只用到训练期末收盘为止的数据，测试窗口严格无未来函数（沿用 T+1 开盘成交、涨跌停 / 停牌约束）。
- **每个测试窗口记录**：选中参数、收益 / 年化 / Sharpe / 最大回撤 / 相对沪深 300 超额；每次调仓的预测名单（top N 代码 + 得分）与其后一持有期的实际收益、命中率（top N 正收益占比）、预测得分与实际收益的 Spearman IC、是否战胜基准。
- **汇总**：所有测试窗口净值首尾拼接成一条 OOS 曲线（总收益 / 年化 / Sharpe / 最大回撤 / Calmar、基准对比），逐折表、逐年度表、参数演化（每折选了什么、上一折参数在下一折表现如何、换参数是否改进）、平均命中率 / 平均 IC。
- **预测账本（append-only，按资金池区分）**：结果保存在 `walkforward/ledger_vNNNN.json`（每个版本一个文件，`parent_version` 指向上一版本）。账本带 `pool`（`pool_id` + 策略 / 参数 + 初始资金），预测、`pool_nav`（每日净值）、`orders` / `fills`（委托 / 成交，预留虚拟资金池复用）均只追加；数据未推进时不写新版本，已写入的预测与评分永不改写，后续行情只追加新预测与新结算。引擎行情只从 DuckDB 库载入，不回落 Parquet 直读。
- **命令行**：`rustquant walkforward --train-years 3 --test-years 1 --step-years 1 --start-year 2014 --top 10 --out walkforward.json`（可选 `--compact` 裁剪网格、`--fresh` 忽略已有账本、`--ledger-dir` 指定账本目录；`--out` 写完整 JSON）。
- **桌面端**：左导航「滚动验证」页（`--tab 5`）读取同一账本并展示上述全部内容。

## 8. 实测结果（2021-01-01 ~ 2026-12-25，top 10，5 日调仓，初始 100 万）

| 策略 | 期末权益 | 总收益 | 年化 | 最大回撤 | Sharpe |
|---|---|---|---|---|---|
| `momentum --lookback 60` | 18,115 | -98.19% | -50.2% | 98.2% | -1.49 |
| `reversal --lookback 20` | 370,859 | -62.91% | -15.9% | 66.9% | -0.52 |
| `lowvol --lookback 60` | 1,514,719 | +51.47% | +7.5% | — | — |
| `microcap` | 2,039,040 | +103.90% | +13.2% | — | — |

> 动量 60 日 + 5 日调仓在 A 股是典型的"追高接盘"：2021-01 买在 2020 年末投机股顶部，此后每年 -30%~-70%。
> 已用独立探针（直接按前复权收盘价复利 top-10 的 5 日远期收益，不经过撮合引擎）复核：momentum60 复利 0.01x、lowvol60 1.73x、microcap 3.26x，同期全市场等权 1.47x —— 与引擎结果排序一致，说明引擎无系统性偏差，亏损来自策略本身。
> 数据自检：2026 年日线 1,327,977 行读取 0.37s；全区间回测载入 5,915 只标的/1,717 交易日约 13.7s、回测 2.3s；看板 `/api/backtest` 2 年区间约 8s。

## 9. 快速开始

```bash
cd D:/Documents/量化学习/rustquant

# 0) 构建（约 1-3 分钟，首次需下载 parquet/arrow 依赖）
cargo build --release

# 1) 数据自检
cargo run --release -p qcli -- data-check --data-root ../行情/quant_data_v2

# 2) 回测：60 日动量，前 10 只，5 日调仓，2021 至今
cargo run --release -p qcli -- backtest --data-root ../行情/quant_data_v2 \
    --strategy momentum --lookback 60 --top 10 --rebalance 5 \
    --start 2021-01-01 --cash 1000000 --out report.json

# 3) 微盘 + 沪深300 MA20 择时
cargo run --release -p qcli -- backtest --strategy microcap --top 20 --rebalance 20 \
    --market-filter 000300.SH:20 --out microcap.json

# 4) 今日选股
cargo run --release -p qcli -- screen --strategy momentum --top 20

# 5) 打开看板 http://127.0.0.1:8787/
cargo run --release -p qcli -- serve --port 8787

# 6) 原生桌面版
cargo build --release -p qdesk
./target/release/rustquant-desktop.exe
# 或直接截屏验收（见第 4 节）
pwsh -File scripts/capture.ps1 -Out shots/workbench.png
```

也可直接运行编译产物：`target/release/rustquant.exe ...`。

## 10. HTTP 接口（看板同源）

| 接口 | 说明 |
|---|---|
| `GET /` | 单页看板：参数表单 + 指标卡片 + 权益曲线 canvas + 成交明细表 |
| `GET /api/status` | `{ok, manifest_version, years, first_date, last_date}` |
| `GET /api/backtest?strategy=momentum&lookback=60&top=10&rebalance=5&start=2021-01-01&end=&cash=1000000&min_amount=50000000&board=main&market_filter=000300.SH:20` | 运行回测，返回 `metrics / dates / equity / trades / final_positions` |
| `GET /api/screen?strategy=momentum&lookback=60&top=20&date=YYYY-MM-DD&board=main` | 单日选股列表 |

## 11. 已知限制 / 后续可做

- 引擎目前只做**日频**；分钟线（`stock/1m`）与 Level2 数据尚未接入。
- 无实盘/模拟盘下单（仅回测）；无 WebSocket 推送；`serve` 每次请求重新载入数据（大区间约数秒）。
- 内存占用随区间增长（全 A 股 6 年日线约数百 MB）；可按需缩短 `--start`。
- 未做借券/融券、分红税、ETF、北交所 30% 涨跌幅特殊规则（直接用涨跌停表已覆盖价格约束）。
- 桌面版运行记录只保存在本次会话内存中（退出即清空）；回测结果与选股结果可通过页面右上角按钮导出（「导出回测结果」/「导出 CSV」）。

## 12. 环境说明

DSH 的 workspace-write 权限准备脚本硬编码调用 `C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe`，
而本机该文件已被改名为 `powershell.exe.5.1-disabled`，因此 workspace-write 模式下 `ops_bash` / `pwsh` / `terminal` 全部无法启动。
把会话权限切到「完全权限」（`danger-full-access`）后可直接运行；另外本机 `cargo` 不在默认 PATH，需
`export PATH="$HOME/.cargo/bin:$PATH"`。
