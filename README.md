# RustQuant

本机 A 股量化研究平台（Rust）：数据层 → 选股 → 日频回测 → 滚动样本外验证 → 原生桌面端（qdesk / egui）。

## 1. 桌面端（主路径）

直接运行 `bin/rustquant-desktop.exe`（无需命令行）：

| 页签 | 名称 | 说明 |
|---|---|---|
| 0 | 回测工作台 | 策略 / 回看 / 持仓数 / 调仓间隔 / 区间 / 初始资金 / 交易成本 → 报告（KPI、净值、回撤、月度收益、持仓、交易记录、每日收益、个股 K 线、绩效分析），可导出结果 |
| 1 | 选股扫描 | 单日选股与关键指标，可导出 CSV |
| 2 | 数据管理 | 数据体检 + 「数据库缓存」卡片：分片库路径、核心/全部数据集状态、分片文件数、库大小、最大分片（≤100 MB）、各数据集行数、分片明细；按钮「同步核心数据 / 同步全部数据 / 刷新状态」；「夸克网盘自动更新」卡片：登录状态、自动同步开关、立即同步、同步日志；「扩展数据源新鲜度」卡片：可转债估值/龙虎榜/资金流/北向/关注度 五源最新日期·条数·状态（最新/滞后 N 天/缺失）、每日自动采集开关与范围、定时兜底时间、立即采集/重新扫描、采集日志；「日线新鲜度与备用源同步」卡片：本地日线最新/预期最新交易日/滞后状态、备用源最新日期·行数·同步时间、自动补齐开关、一键补最新日线（腾讯快照）/补最近 3 日（腾讯K线）/重新检查、同步日志 |
| 3 | 策略库 | 内置策略与统一过滤规则说明 |
| 4 | 运行记录 | 跨会话持久化的回测 / 选股记录（时间、策略、区间、总收益/年化/最大回撤/夏普、耗时；展开看净值、关键指标与最近交易；支持单条删除与确认清空） |
| 5 | 滚动验证 | 预测 → 验证 → 改进：OOS 指标、逐折明细、参数演化、预测账本、自学习闭环（多臂预测 → 权重更新 → 加权共识组合 vs 等权基线） |
| 6 | 同花顺连接 | 网关连接测试（默认 `http://127.0.0.1:19312`）、资金/持仓只读、thsapi 版本与更新、下单开关（默认关闭，开启需二次确认） |
| 7 | 问财选股 | 自然语言选股，结果可存为选股池供回测/选股使用 |
| 8 | 实时行情 | 自选行情 + 财经快讯 + 策略信号（落 `realtime.duckdb`）+ 自动分析（政策/快讯要点摘要、情绪/重要度、盘中信号）+ 政策动态筛选（官方政策源分类/标签/关联股/重要度/情绪，可按类别与关键词筛选并一键加自选） |
| 9 | 设置 | 数据目录、软件更新（当前版本 / 检查更新 / 立即更新并重启）、运行日志、交易成本、主题、关于 |
| 10 | 虚拟资金池 | 每策略独立资金池（初始资金/起始日期/参数自由设置）+ 自动虚拟交易：池列表、新建/编辑/重置/归档、净值曲线 vs 沪深300、持仓浮盈、委托/成交流水、一键「立即执行调仓」、自动模式开关 |
| 11 | 盘中预测 | 分钟线 7 因子横截面打分（波动率/振幅/最大单分钟涨跌/跳空/尾盘放量/早盘放量）→ 预测名单（方向/得分/置信度/理由），点选查看分时走势与因子贡献；叠加实时行情最新价；「分钟级回测」按信号日 14:30 打分、次日开盘买入、T+1 开盘卖出（涨跌停/ST/停牌/费用约束） |
| 12 | 日历 | 交易日历月视图（交易日/休市标记、今日高亮、点击选日/翻月）；当日事件按财经日历 / 新股申购 / 限售解禁 / 财报预约 / 分红除权 五类展示，下方列出本月事件；交易日历 DB 优先（分片库 `calendar`，回退本地 `reference/trade_calendar.parquet`），其余事件源接入 `qrealtime` 日历后端后自动显示（未接入时明确提示空态） |
| 13 | 每日总结 | 只读查看 `docs/daily/index.json` 的每日总结 / 每周复盘 / 自我迭代报告：左侧列表（标题/日期/一句话/类型），右侧渲染 Markdown 正文与表格，展示报告日期、生成时间与「数据截至」（行情/净值结算/新闻）；自动监听 `index.json` 变化并刷新，缺失时显示空态提示，不写 `docs/daily/` |
| 14 | 实时盘面 | 6 大指数卡片（价/涨跌幅/成交额）、全A涨跌家数与 11 档涨跌分布条、涨停/跌停池（含连板/首封时间/换手）、行业板块涨跌幅榜（可滚动）、领涨/领跌各 10 只、上证指数分时（价格线+均价线+昨收虚线）；交易时段 10s 自动刷新（涨跌分布/板块 60s 降频）、非交易时段手动刷新，各块错误隔离并提示 |
| 15 | 多因子与可转债 | 两个子页：① **多因子 B_all5**（ep / bp / cfp / lowvol_250 / turn20_low / chip_dev / size 七因子横截面 z 等权，前 50、20 日调仓，2011 起）；② **可转债低价轮动**（2018 起，价格过滤后按价格升序等权前 20、20 日调仓）。后台线程计算，展示 KPI、净值 vs 沪深300、逐年度对比、期末持仓与复现命令 |
| 16 | 个股 K 线 | 输入或点选股票代码（快捷标的）查看日 K 线：蜡烛图 + MA5/20/60 + 成交量，区间切换（近60日/近120日/近250日/全部）；区间涨跌幅、区间振幅、区间换手（累计）、最近 20 日涨跌幅、总市值；基础信息与估值（证券简称、申万一级行业、板块、上市日、PE(TTM)/PB，缺失显示「—」）。数据 DB 优先（分片库 `daily`/`master`/`mv`/`fin_quarterly` 等，回退 `stock/1d`、`reference/*`、`ext_data/fin` 等原始 Parquet；DB-only 下只读分片库），代码无日线时显示「未找到数据」降级提示 |
| 17 | 实盘执行助手 | 1 万元 ETF 三资产 40/30/30（510300 / 513100 / 518880）再平衡清单：输入投入资金、再平衡锚点起始日与三只当前持有份额 → 目标份额（100 份整手，买入费用不超预算、现金不为负）、买入/卖出/不动清单与预估费用（万 3 佣金、单笔最低 5 元、ETF 免印花税/过户费、滑点 5bp）、年度再平衡提醒（每 250 个交易日，信号日收盘生成清单、下一交易日开盘执行）；可导出 CSV；虚拟资金池详情页对 `etf3` 池可一键「填入执行助手」 |
| 18 | 今日复盘 | 一页复盘：读取 `docs/daily/index.json` 最新日报（市场概况：各大指数/成交额/涨跌家数/涨跌停/行业领涨领跌；策略信号：b_all5 / wf_current / cb_low 候选 Top；虚拟资金池净值与持仓；关注度榜（东财人气/同花顺热榜，标记自选与候选交集）与事件：解禁/龙虎榜/公告/央视新闻；快讯），＋自选股实时行情（`settings.json` 的 `realtime.watchlist`，东财→腾讯→新浪兜底）与 7×24 快讯（东财→新浪→财联社兜底）。「一键刷新」重读报告并重抓实时数据；自动刷新：报告文件变化约 15 秒内重载，交易时段 30 秒重抓自选行情/快讯。每个区块错误隔离显示；截屏用 `--tab 18` |
| 19 | 市场热力图 | 原生矩形树图（参考开源项目 wenyuanw/a-share-heatmap 的行业云图设计，Rust/egui 重写）：全 A 个股按申万一级行业分组、总市值面积加权、红涨绿跌；周期切换 当日 / 近5日 / 近20日 / 今年以来；行业筛选；上涨/下跌/平盘家数、成交额、市值加权涨跌；悬停提示与点击固定个股详情；数据全部来自本地分片库（daily/master/mv/sw_member_2021），不依赖联网行情；截屏用 `--tab 19` |

要点：

- **数据库缓存**：桌面端启动时在后台只读检查分片库状态（不抢写锁，可与其他回测进程并行）；回测/选股载入行情时若分片库缺失或核心数据集有变更，自动增量同步核心数据集（daily、limits、mv、adj、st、master、calendar、index_daily），完成后切回只读打开。分片重建按源文件 (size, mtime) 指纹 + 分片 SQL 模板指纹判定（meta 库 `shard_sql_fp` 表）：`shard_sql` 修正后对应数据集的旧分片会自动重建；旧库首次升级只登记基线、不整库重导（`cb_daily`/`etf_daily` 白名单一次性重建）。数据管理页可查看状态、各数据集行数与分片明细，并一键「同步核心数据 / 同步全部数据 / 刷新状态」，进度显示在页面，不阻塞界面、无需命令行。载入顺序：二进制快照 → 分片库 → Parquet 直读；DB-only 模式下快照失效直接从分片库重建、不回退 Parquet（见下条与 `docs/db-only.md`）。多进程锁竞争：只读打开自带短退避重试（300/500/800 ms；`open_fresh_readonly` 为 150/300/450/700 ms）；若仍被其他任务占用，桌面端显示非红色提示条并每 2 秒后台重试（最长约 2 分钟），锁释放后自动重新读取状态、补做未完成的同步或重建快照；回测/选股若已回退 Parquet 直读会在日志与提示条明确说明原因，不显示红色报错。
- **DB 优先读取（t89）**：以下读取路径改为「分片库优先、原始 Parquet 自动回退」——`qdata::ext`（`read_fin_quarterly` / `cap_years` / `chip_years` / `read_cap_year` / `read_chip_year` / `read_cb_daily` / `read_stock_profile` / `read_stock_daily` / `read_stock_cap` / `read_stock_fin`）、`Store::read_calendar` / `read_daily_columns_year` / `read_daily_year` / `read_index_daily` / `read_price_limits_year` / `read_total_mv_year` / `read_st_history` / `read_securities_master` / `read_adj_factors_year`、`qengine::intraday` 的 `has_minute_data` / `load_minute_days`（`stock_1m` 分片）。「库是否新鲜」由 `Db::open_fresh_readonly` 判定（`schema_version` + `raw_version` 与 `manifest.json` 的 `manifest_version` 一致；manifest 缺失时 `Store::manifest_version` 回退读 `meta` 的 `sync_state` + 核心源指纹 + 分片 SQL 指纹）；库过期 / 不存在 / 被写锁占用时静默回退 Parquet，结果不变。`mv` 分片新增 `turnover_rate_f` 列（源文件无该列时以 NULL 占位、读取退化为 NaN）；`master` 表补 `name_latest`/`board`（旧库自动轻量迁移 + 内容为空时重建一次 master）。`rustquant data-check [--db PATH]` 走 DB 优先并在「读取路径」行标明「分片数据库（DB 优先）/ 分片库过期回退 Parquet / Parquet 直读」；`data sync` 的增量指纹在 `sync_state` 缺失时同样回退读 `meta`（`manifest.json` 可删，仍能从原始文件重建）。
- **DB-only 模式（t90–t92）**：分片库成为运行时唯一真源，原始 `行情/quant_data_v2` 可归档/删除，只需在数据根放 `.db_only` 标记（JSON `rustquant.db_only.v1`，`raw_version` 建议填库 `sync_state` 首段或 `meta.raw_version`；分片库目录放 `.db_only`、或 `manifest.json` 与 `stock/` 均缺失时也自动判定）。`is_data_root` 接受仅含标记的目录；`Db::is_fresh`/`needs_sync_fast` 只信库内 meta（`schema_version=2`、`raw_version==Store::manifest_version()`、`synced_at`、`shard_sql_fp` 覆盖核心分片、`complete` 键：新库需 `"1"`，旧库缺键视为完整，`"0"` 不信任）；`Store::manifest_version` 从 manifest → `sync_state` → `meta.raw_version` 回退；DB-only 下不回退原始 Parquet（`qengine` 直接只读打开分片库重建快照，快照 key 不再依赖原始文件 mtime/size，备用源缺失静默跳过）；`data sync` 在没有新到暂存文件时幂等 no-op，夸克同步暂存新文件时增量重建对应分片（DB-only 统一走全量 `sync`，成功后恢复 `complete="1"`）并清理暂存文件；`open_fresh_readonly` 只读锁重试 150/300/450/700 ms；`scan_ext_freshness`/扩展数据新鲜度卡片、夸克卡片、日线新鲜度卡片、kline/calendar/screen/paper ext 均 DB 优先。详见 `docs/db-only.md`（启用、行为、实测、归档/回滚）。
- **仍直接依赖原始文件的路径（t90–t92 后清单）**：运行态已 DB 自足（上述 DB-only 模式）；以下**写入/采集/增量同步**路径仍需原始文件：① `data sync` 增量同步本身（正常模式扫描原始 Parquet 计算 (size, mtime) 指纹与 `core_source_sig` 入库；DB-only 下没有新文件时为 no-op，有夸克/备用源暂存的新文件时只增量重建涉及分片）；② `qupstream ext` 扩展数据采集（写入 `ext_data/*.parquet`，再由 `data sync` 入分片库）；③ 夸克网盘自动更新（正常模式下载/替换原始目录文件并写 `manifest.json`；DB-only 下按库内 `source_files` 基线只下载新增/变化文件到数据根，入库后自动删除暂存，只保留 `.db_only` 与 `manifest.json`）；④ 腾讯备用日线拉取（写入 `ext_data/spare_daily/`）；⑤ 新增/更新原始数据后重建分片库（正常模式运行 `data sync`；DB-only 下夸克同步完成后自动触发，DB-only 统一走全量 `sync` 并恢复 `complete="1"`）；⑥ 非 DB-only 模式下的回退读取（分片库缺失/过期/被锁时回退 `stock/1d`、`reference/*`、`ext_data/*`、`stock/1m` 等）与原始文件指纹校验（`manifest.json`/`core_source_sig`）。不再依赖原始文件：夸克卡片版本/时间（回退库 `sync_state`/`meta`）、扩展数据源新鲜度（DB 优先聚合）、日线新鲜度（DB 优先）、二进制快照失效重建（key 只依赖分片库与备用源指纹）。
- **分钟线按需压缩存储**：体量最大的 `stock_1m` / `index_1m` 分片以 **ZSTD 压缩 Parquet** 落盘（`{part}.parquet`），读取时 `read_minute_rows` 只打开命中月份的压缩分片，用 `read_parquet` 谓词/行组下推按时间范围与代码过滤，不把全库载入内存；`data sync` 新建分钟线分片也直接写 Parquet（超 100MiB 自动按行拆分 `__pNN.parquet`）。其余数据集仍为 DuckDB 分片。现有库可用 `_scratch/minute_to_parquet.py` 无损迁移（逐分片校验行数与数值摘要后删除旧 `.duckdb` 并更新 `meta.shards.bytes`）。详见 `docs/db-only.md` §8。
- **初始资金**：回测工作台为自由文本框（单位：元，任意正数，如 `5000`、`123456.78`），不做区间限制。
- **盘中预测**：读取分钟线（分片库 `stock_1m` 优先，回退 `stock/1m` Parquet，`qengine::intraday`），分钟数据缺失时给出提示；支持定时自动刷新（60s）与叠加 `realtime.duckdb` 最新行情（同时保留原始分钟得分，界面标明数据源）。
- **自动分析管线**：启动桌面端即跑首轮（后台线程，不阻塞界面）；交易时段默认每 60s、非交易时段默认每 300s 定时运行，可在卡片内开关并调整间隔（写入 `.cache/settings.json` 的 `auto_analysis` 段），也可随时点「立即分析」。流程：采集行情/快讯/政策 → 规则分类打分（`qrealtime::classify_item`）→ 抽取摘要要点 → 叠加分钟级预测（`qengine::predict_latest`）→ 生成盘中信号（分钟预测 + 政策/快讯情绪×重要度 + 策略信号 + 自选联动）；任一环节失败只记录降级说明并保留上次结果。政策动态卡片展示官方政策源（国务院/证监会/央行/发改委/财政部/沪深交易所等）的分类、标签、关联股、重要度与情绪，支持类别/关键词筛选。
- **启动自动推进预测账本**：桌面端启动后后台线程自动检查数据是否推进（有新交易日/新标的时 `walkforward` 生成新账本版本，否则只重读现有账本、不改写历史），不占用主任务队列、不切页面；失败只记日志，可到滚动验证页手动重试。
- **分钟级回测口径**：桌面端默认取最近 5 个交易日；真实数据验证（`real_data_smoke` 测试）使用 10 个交易日、候选池 100、输出 top10，二者口径不同，报告中已分别标明。
- **日历**：交易日历月视图读取交易日历（分片库 `calendar` 优先，回退 `reference/trade_calendar.parquet`，无需联网），支持翻月、回到今天、刷新；财经日历 / 新股申购 / 限售解禁 / 财报预约 / 分红除权 五类事件待 `qrealtime` 日历后端（t31）接入后显示，当前未接入时显示空态说明，不阻塞页面。
- **市场热力图（heatmap.rs，tab 19）**：参考 [wenyuanw/a-share-heatmap](https://github.com/wenyuanw/a-share-heatmap)（MIT，Next.js/Canvas 的 A 股大盘云图）的交互与视觉设计，在 qdesk 内用 Rust + egui 原生重写，不引入 Node/WebView 依赖，也不调用其在线数据接口。数据全部取自本地分片库：`Store::read_daily_year` 最近两个自然年不复权日线计算 当日/近5日/近20日/今年以来 涨跌幅（最新交易日停牌股不纳入；无足够基准的新股按「平/无数据」计家数），`qdata::ext::read_cap_year` 的 `total_mv` 作为矩形面积与加权权重，`qdata::ext::read_security_directory` 一次读取 `master` + `sw_member_2021`（在册成员取最新 `in_date`）得到简称与申万一级行业。绘制用 squarified treemap（面积守恒、无重叠，带单测）：外层行业、内层个股；颜色由中性灰向 `#E8433A`（涨）/ `#1EA86A`（跌）按 ±10% 线性插值。工具栏周期 chips、行业下拉、刷新按钮；画布支持悬停白色描边 + 明细浮层、点击金色描边固定详情。首次打开后台线程加载（约 2–3 秒），之后切页不重复读库。
- **每日总结**：读取 `<项目根>/docs/daily/index.json`（`qcore::workspace_root()` 的父目录，可用 `RUSTQUANT_DOCS_DAILY` 覆盖），按 `reports[]` 倒序展示，正文按 `path` 只读渲染 Markdown（标题/引用/列表/表格），`data_asof` 显示行情、净值/结算、新闻截止日；约每 2 秒检查 `index.json` mtime 自动刷新；文件缺失时显示空态「尚无每日总结，运行 t28_daily_summary.py 生成」。
- **实时盘面**：数据全部来自 `qrealtime::board`（`fetch_board_with`，8 子项并行 + 错误隔离）：指数（腾讯主 / 东财兜底）、全A涨跌分布（新浪全A 主，约 56 页，整次失败时 qdesk 重试一次 / 东财 clist 兜底）、涨停/跌停池（东财 push2ex）、行业板块（东财 clist 主 / 腾讯兜底）、领涨/领跌（东财 / 新浪兜底）、上证分时（东财 trends2 / 腾讯兜底）。交易时段每 10s 自动刷新轻量块（指数/涨跌停池/分时），涨跌分布与行业板块每 60s 刷新一次；盘前（09:15 前）无分时/涨跌停池数据时显示空态说明；错误条只显示一句原因（如「连接被服务端断开（疑似限流）」）。
- **同花顺下单**：默认禁用；需在「同花顺连接」页显式开启下单开关（二次确认），且单笔金额/数量不超过配置上限；所有请求写脱敏审计日志。需先启动同花顺客户端并运行 `ths-trade` 网关；未运行时页面给出指引，不崩溃。
- **夸克网盘自动更新**：数据管理页底部「夸克网盘自动更新」卡片，从 a-stock-quark 公开分享链接增量同步（Rust 实现 `qupstream::sync_datahub`）。流程：先把分享转存到自己的网盘固定目录（`quant_data_latest`；已转存则用 `saveas-update` 只拉增量）→ `browse` 网盘目录树（副本名如 `manifest(1).json` 归一，取最新一份）→ 用网盘 fid 下载新增/更新文件 → 逐个校验 SHA256 并原子替换，单文件 >50 MB 跳过；每个交易日 `auto_time`（默认 18:10，周一至周五）之后、已登录且当天未同步过时由后台线程自动触发，也可点「立即同步」；同步完成后自动重新体检并触发分片库同步。卡片同时显示本地数据版本（`manifest.json` 的 `manifest_version`/`built_at`；DB-only 下 `manifest.json` 缺失时回退分片库 `sync_state`/`meta` 的版本与同步时间）与上游 `data_status.json` 的最新交易日，本地滞后时给出提示。登录走 `quark-drive.cjs login`（浏览器授权，界面同时显示授权链接），登录状态用 `get-user-info` 探测；配置在 `.cache/settings.json` 的 `quark` 段（`auto_sync`/`auto_time`/`share_url`/`node_path`/`cli_path`），详见 `crates/qdesk/README.md`。
- **扩展数据源新鲜度与每日自动采集（ext_data）**：数据管理页「扩展数据源新鲜度」卡片由 `qdata::ext::scan_ext_freshness`（`scan_ext_freshness_for(store)` 可指定 `--db`）提供，**DB 优先**：分片库新鲜时直接从分片表聚合（`cb_valuation`/`cb_terms`/`lhb_detail`/`moneyflow`/`northbound`/`attention_pop`），不读原始 Parquet；库不可用或缺少对应数据集时回退读 `<数据目录>/ext_data/*.parquet` footer 与日期列；DB-only 下缺数据集显示「未采集（分片库无 <dataset> 数据集）」、不报错。固定顺序展示 6 源：可转债估值（`cb/cb_daily_panel.parquet`，`conv_value` 非空行）、可转债条款（`cb/cb_terms.parquet`，`asof_date` 快照日，附下修历史 `cb_adjust_logs.parquet` 条数；字段口径见 `docs/cb-terms-probe.md`）、龙虎榜（`lhb/lhb_detail_*.parquet`，附机构/席位行数）、资金流（`moneyflow/mf_daily_*.parquet`）、北向资金（`northbound/north_deal_*.parquet`，附季度持股快照日期）、关注度榜单（`attention/em_pop_*.parquet` + `ths_hot_*.parquet`）；状态以数据最新交易日（数据体检 `last_day`）为基准，判「最新 / 滞后 N 天 / 缺失」。采集引擎为 Rust `qupstream ext`（`--what all|cb|cb_terms|lhb|moneyflow|north|attention --data-root <root>`，源码 `crates/qupstream/src/ext/`，桌面端进程内直接调用，无 Python / 外部脚本；进度行 `[ext] ...` 逐行进界面日志；`moneyflow` 全市场约 15 分钟、`cb` 日增量约 10 秒、`cb_terms` 约 10–30 秒（`adj_logs` 增量抓取）、`lhb` 约 30 秒、`north` 约 30 秒、`attention` <2 秒）。触发：① 夸克网盘当日同步成功后立即自动触发（`on_quark_sync_done`）；② 交易日 `auto_time`（默认 18:20，晚于夸克 18:10）定时兜底；自动方式当日最多一次（`last_auto_date`），周末与非交易日（交易日历 DB 优先，回退 `reference/trade_calendar.parquet`）跳过；手动「立即采集」不受限制，采集完成后自动重新扫描新鲜度并刷新数据体检。配置在 `.cache/settings.json` 的 `ext` 段（`auto_sync`/`auto_time`/`what`/`last_run_at`/`last_summary`/`last_auto_date`）；夸克同步与扩展数据采集均为内置 Rust 实现，不再需要 Python。命令行查看：`rustquant data ext [--data-root PATH]`。
- **日线新鲜度检查与腾讯备用源增量同步（t85）**：数据管理页底部「日线新鲜度与备用源同步」卡片（`crates/qdesk/src/pages/daily_sync.rs` + `crates/qrealtime/src/daily.rs`）。检查本地最新交易日（**DB 优先**：分片库 `daily` 分片，DB-only 下不读原始 `stock/1d`；非 DB-only 回退原始 Parquet）与预期最新完成交易日（交易日历 DB 优先，回退 `reference/trade_calendar.parquet`，北京时间 15:30 收盘后才算当日完成），显示滞后交易日数；备用源落库 `<数据目录>/ext_data/spare_daily/daily_YYYYMMDD.parquet`（含 `_meta.json`）：① 腾讯行情快照（`qt.gtimg.cn`，全市场约 2 秒，含成交额/涨跌停/股本市值，`quality=snapshot`，停牌无成交股票无当日快照）；② 腾讯 K 线（`web.ifzq.gtimg.cn`，最近 N 日，仅 OHLCV 估算，较慢，`quality=kline_estimated`，已有快照行不被 K 线覆盖）。回测/选股载入行情时 `MarketData::apply_spare_overlay` 自动叠加备用源（覆盖同一交易日 OHLCV、追加新交易日，并同步涨跌停/总市值与重算前复权价），不依赖主数据当日是否更新；备用源目录缺失时静默跳过（DB-only 下同）；二进制快照 key 含备用源指纹，备用源变化时自动重建。桌面端启动即后台检查一次，之后每 30 秒调度；`auto_sync` 开启且检测到滞后（Lag）时自动拉取腾讯快照，每日最多一次（`last_auto_date`），完成后刷新数据体检。配置在 `.cache/settings.json` 的 `daily_sync` 段（`auto_sync`/`last_auto_date`/`last_run_at`/`last_summary`）。数据体检 `last_day` 取主数据指数日线与备用源最新日期的较新者。
- **个股 K 线详情（kline.rs）**：页面在独立模块 `crates/qdesk/src/kline.rs`（tab 16，`main.rs` 仅做挂载与导航/渲染分支）。数据经 `qdata::ext` 的 `normalize_symbol` / `read_stock_profile` / `read_stock_daily` / `read_stock_cap` / `read_stock_fin` 读取（t89 起 DB 优先：分片库 `daily`/`master`/`mv`/`fin_quarterly` 等，回退原始 Parquet；DB-only 下只读分片库），后台线程加载、区间切换只切片不重读。口径：MA5/20/60 为简单移动平均（含区间前历史）；区间涨跌幅以区间前一日收盘为基准（「全部」取首日开盘）；区间振幅 =（区间最高 − 区间最低）/ 基准；区间换手为自由流通换手率日值累计；PE(TTM) = 最新价 / 最近四个季度 EPS 之和（累计 EPS 差分），PB = 最新价 / 最新报告期每股净资产；日线为不复权原始价，跨除权除息日的区间收益存在跳空偏差。代码无日线时显示「未找到数据」卡片与排查指引，财务/市值缺失时对应字段显示「—」。截屏辅助环境变量 `RUSTQUANT_KLINE_SYMBOL`（默认 600519）与 `RUSTQUANT_KLINE_RANGE`（0=近60日 / 1=近120日 / 2=近250日 / 3=全部），详见 `crates/qdesk/README.md`。
- 命令行参数（用于自动化/截屏）：`--data-root <目录>`、`--tab <0-18>`、`--autorun`、`--report-tab <0-3>`、`--screenshot <png>`、`--scroll <px>`。
- **回测/选股历史持久化（t97，`crates/qdesk/src/run_history.rs`）**：普通启动（双击 / 无 `--autorun`、无 `--screenshot`）**绝不自动回测**，回测工作台停在待运行状态；`--autorun` 与截屏模式的既有自动行为保留（`run_history::startup_auto` 统一判定，并有单测覆盖）。每次回测 / 选股完成，`RunRecord`（北京时间精确到秒、类型、策略与参数快照、区间、总收益 / 年化 / 最大回撤 / 夏普 / 基准 / 交易数、耗时、状态）追加写入 `<workspace>/.cache/run_history.json`（上限 200 条，损坏文件静默降级）；最近一次回测另存快照 `<workspace>/.cache/last_backtest.json`（关键指标、净值曲线降采样、最近 20 笔往返交易、数据版本）。启动时加载历史，并在参数未变且数据版本一致时直接用快照恢复「上次回测」报告展示，无需重算；「运行记录」页展示跨会话历史，支持展开、单条删除与确认清空。选股记录保存前 20 行入选表。

## 2. 数据目录约定

| 路径 | 说明 |
|---|---|
| `../行情/quant_data_v2`（默认，可用 `--data-root` 指定） | 原始行情数据，只读不写；DB-only 模式下可归档/删除，仅保留 `.db_only` 标记（见 `docs/db-only.md`） |
| `<数据目录>/.db_only` | DB-only 标记（JSON `rustquant.db_only.v1`；`raw_version` 可选，建议填分片库 `sync_state` 首段或 `meta.raw_version`）；存在即表示分片库为运行时唯一真源 |
| `<数据目录>/ext_data/` | 扩展数据源（只读查看）：`cb/` 可转债估值 + 条款快照（`cb_terms.parquet` / `cb_adjust_logs.parquet`）、`lhb/` 龙虎榜、`moneyflow/` 资金流、`northbound/` 北向、`attention/` 关注度（由 Rust `qupstream ext` 内置调用写入）；`spare_daily/` 腾讯备用日线（`daily_YYYYMMDD.parquet` + `_meta.json`，由桌面端日线卡片/`qrealtime::daily` 写入） |
| `<workspace>/.cache/db/`（可用 `RUSTQUANT_DB` 覆盖） | 分片 DuckDB 缓存：`meta.duckdb` + 按年/月切分的 `.duckdb` 分片，单分片 ≤ 100 MB，可随时重建、可整体拷贝 |
| `<workspace>/.cache/snapshots/` | 二进制行情快照（按数据库指纹自动失效重建） |
| `<workspace>/.cache/paper.duckdb`（可用 `RUSTQUANT_PAPER_DB` 覆盖） | 虚拟资金池账本（池配置、预测/委托/成交/持仓/每日净值/执行记录），只追加，重开应用继续运行 |
| `realtime.duckdb` | 实时行情与快讯缓存 |
| `<workspace>/.cache/upstream/thsapi/<version>/` | 自动下载的 thsapi 压缩包与解压结果 |

原始数据目录结构：`stock/1d/<YYYY>.parquet`（日线）、`stock/adj_factor`、`reference/price_limits`、`reference/st_history`、`reference/share_capital_daily`、`reference/securities_master`、`index/1d/<code>.parquet` 等；回测撮合与净值使用前复权价，涨跌停判断使用原始价。DB-only 模式下以上原始目录可归档/删除，只需保留 `<数据目录>/.db_only` 与分片库（`<workspace>/.cache/db` 或 `RUSTQUANT_DB`）。

## 3. 构建与发布（仅 GitHub CI）

- **只通过 GitHub Actions 编译**（`.github/workflows/ci.yml`，`windows-latest`）：`cargo build --release --workspace` → `cargo test --release --workspace` → 上传 artifact `rustquant-windows-x64`（`rustquant.exe`、`rustquant-desktop.exe`、`qupstream.exe`、`duckdb.dll`；`qupstream.exe` 即上述扩展数据采集 CLI `qupstream ext` 与上游同步/只读查询工具，需与同目录 `duckdb.dll` 一起使用）。本机不执行 cargo/rustc 编译（t87 起允许本机 WSL 原生工具链 cargo 编译/测试用于开发验证；发布产物仍只来自 GitHub CI）。
- **Windows 安装包**：CI 构建通过后用 Inno Setup 生成 `RustQuant-Setup-v0.1.<run_number>.exe`，程序 Release **只发布这一个安装包**。安装到当前用户 `%LOCALAPPDATA%\Programs\RustQuant`（无需管理员权限），创建开始菜单/桌面快捷方式与卸载项；安装向导选择已有的「数据工作区」与「行情数据根目录」，写入程序目录 `rustquant.conf`（`workspace=` / `data_root=`），桌面端与命令行启动时优先读取它，不复制数据；详见 `docs/installer.md`。
- 更新本机程序：CI 绿灯后下载 artifact，解压到 `bin/` 替换同名文件。
- **桌面端自动更新（GitHub Releases，只留一个安装包）**：`main` 上 CI 构建/测试通过后，`release` job 自动发布 `v0.1.<run_number>`，程序 Release 只上传 `RustQuant-Setup-v0.1.<run_number>.exe`，发布成功后删除除本次外的全部旧程序 Release 与 tag（保留 `data-*` 数据 Release）。桌面端启动时后台查询 GitHub 最新 Release，发现 tag 比自身构建版本新就下载 `RustQuant-Setup-*.exe`（有 SHA-256 时校验），再用原 `rustquant.conf` 的 workspace/data_root 静默安装并自动重启。设置页「软件更新」卡片显示当前版本、检查状态与下载进度，可手动「检查更新 / 立即更新并重启」。环境变量 `RUSTQUANT_UPDATE_CHECK=0` 跳过启动检查，`RUSTQUANT_UPDATE_AUTO=0` 只提示不自动安装。详见 `docs/auto-update.md`。
- **数据 Release（单独存放、只保留最新、增量分卷）**：数据不进 git 仓库；`scripts/publish_data_release.py` 把 `.cache/db` 分片库与 `行情/level2_factors`、`行情/A股财经新闻语料库` 按「数据集/周期」分组打成内容寻址分卷 zip（`rustquant-data-<组>-<摘要>.zip`，<2 GiB）并生成 manifest v2（`rustquant.data_release.v2`，含每组 SHA-256 与文件列表），上传到标记为 prerelease 的固定 tag `data-latest`。增量发布：未变化的组按 `group + content_sha` 直接复用旧分卷，只上传有变化的分卷，更新 manifest 后清理不再引用的旧资产，并删除其它 `data-*` Release，只保留最新一份。桌面端设置页「数据更新」卡片对比本地 `.data_release_manifest.json`，只下载新增/变化/缺文件的分卷、校验 SHA-256、解压并清理已下线旧文件，写入 `.db_only` 与数据版本；详见 `docs/auto-update.md`。
- 上游自动同步（每周）：`upstream-sync-ths.yml` 更新 `crates/qths/UPSTREAM.json`（luffy953/ths-trade 最新 commit、jyApiZx/thsapi 最新 release 与资产 URL/sha256），不把二进制提交进 git。
- 夸克网盘数据上游自动同步（每周）：`upstream-sync-quark.yml` 更新 `crates/qdesk/UPSTREAM_QUARK.json`（insogao/a-stock-quark 最新 commit、`sync_datahub.py`/`test_sync_datahub.py`/`data_status.json`/`README.md` 的 sha256 与数据最新日期）；上游 `sync_datahub.py` 指纹变化时 PR 标 ⚠ 由人工对照 Rust 移植版 `crates/qupstream/src/sync_datahub.rs` 复核，不下载数据文件。
- 上游同步与只读查询工具：Rust crate `qupstream`（`qupstream upstream-sync --kind quark|ths|wencai`、`qupstream sync-datahub`、`qupstream ddb [SQL]`）；仓库内不含 `.py` 脚本，临时研究脚本放在仓库外 `_scratch/`。

## 4. 回测规则与策略

- 调仓日收盘生成等权目标组合，**次日开盘**撮合（先卖后买，含滑点）；买入 100 股整数倍；T+1；开盘涨停不买、跌停不卖、停牌不交易。
- 费用：佣金万 0.3（最低 5 元）、卖出印花税 0.05%、过户费 0.001%；可选指数择时（指数收盘 < SMA 空仓）。
- 通用过滤：板块（默认沪深主板）、剔除 ST、上市满 120 日、20 日平均成交额 ≥ 5000 万。
- 策略：`momentum`（后复权收益降序）、`reversal`（升序）、`lowvol`（收益波动升序）、`microcap`（总市值升序）。
- 滚动验证：训练窗口内选参 → 测试窗口严格样本外；账本 `walkforward/ledger_vNNNN.json` 只追加。OOS 曲线、逐折统计与自学习组合/逐臂统计对持仓重叠期（折边界/跌停停牌顺延）截断到下一期买入日，不重复计入；summary 另给扣费净口径（换手 × 双边费率）与 `fee_drag_cagr`、`avg_turnover`、`net_*` 字段。
- 自学习闭环（`rustquant walkforward`）：12 个臂并行预测（microcap + lowvol/momentum/reversal × lookback 60/120/250 + B_all5 + 可转债低价），T+1 开盘结算；权重只引用卖出日 ≤ 信号日的已结算预测（lag2），可用观测 < 20 时冷启动等权，EWMA 指数加权 + 强收缩并截断到 [0.01, 0.30]；默认 `--policy equal`（等权先验），`ewma-excess` / `ewma-ic` 为 shadow 候选。学习组合 = 10 个核心股票臂横截面 z 分数按当期权重合成 → top 20、10 日调仓；等权基线 = 同一合成口径各臂等权；逐折/逐年度对比学习收益、等权收益与沪深300，展示命中率、IC、胜基准比例，并与上一折参数在本折测试期的表现对比（换参数是否真的改进）。账本新增 `weights` / `learn_predictions` / `composite_predictions` / `learn_summary`，只追加。
- 多因子 B_all5（`rustquant multifactor [--start 2011-01-04 --top 50 --rebalance 20 --factors ... --out]`）：七因子横截面百分位排名 z 等权合成（缺失因子按可用因子重新归一，排名用全横截面）；`avg_amount20` 按全市场交易日历近 20 日滚动（停牌日剔除）、`lowvol_250` 按日历 250 日前复权收益（停牌日价格沿用前值、收益记 0）、`turn20_low` 按自身连续 20 个交易日；财务数据按公告日 `notice_date` 严格次日可用、TTM 递推且逐字段前向填充（TTM 缺失沿用上一有效值），市值/换手/筹码取当日值；默认沪深主板、非 ST、上市满 120 日、20 日均成交额 ≥ 5000 万，全 A 等权基准（`qcli`）。多因子撮合与 Python 参考脚本口径对齐（比例份额、2% 偏离阈值调仓、涨跌停价 ±0.05% 阈值不可成交、最低佣金 5 元/百万基数；CLI 与桌面端同一引擎）；实测 2011-01-04~2026-12-25 总收益 +626.22%、年化 13.74%、夏普 0.77、最大回撤 35.05%、成交 9699 笔、换手 111.94x。
- 可转债（`rustquant cb [--start 2018-01-04 --top 20 --rebalance 20 --min-price 0 --max-price 130 --out]`）：按价格过滤后取价格最低前 N 只等权，20 日调仓，T+1 开盘成交、含费用与滑点；基准为中证转债指数。
- 数据来源：`stock/fin`（季度财务）、`stock/cap`（总市值/换手）、`stock/chip`（筹码）、`bond/cb`（可转债日线）由 `qdata::ext` 从 Parquet/分片库读取；桌面端「多因子与可转债」页调用同一套 `qengine::strategy_b` 计算。

## 5. 虚拟资金池（模拟交易）

- **一池一策略**：策略类型（`lowvol` / `microcap` / `momentum` / `reversal`）+ 参数（回看天数、持仓数、调仓间隔、择时 `指数:均线`、股票池、板块/ST/上市天数/成交额过滤、佣金/最低佣金/印花税/过户费/滑点）+ 初始资金（自由输入）+ 起始日期 + 状态（运行/停止/归档）。可建多个池、编辑参数、重置（清空账本回到初始资金）、归档（保留历史、停止执行）。
- **自动虚拟交易**：数据更新到新交易日后，按该池策略用当时可得数据选股；调仓日收盘生成等权目标名单与委托，**次日开盘**撮合（先卖后买；涨停不买、跌停不卖、停牌不成交；T+1；买入 100 股整数倍）；更新现金/持仓/净值。
- **只追加账本**：DuckDB 表 `paper_pools`（配置与状态）、`paper_signals`（目标名单）、`paper_orders`（委托）、`paper_trades`（成交/拒绝回报）、`paper_positions`（持仓快照）、`paper_nav`（每日净值与基准）、`paper_runs`（每日执行记录）。同一交易日只执行一次（`paper_runs` 主键 `pool_id+trade_date`，整日单事务），已发生记录不可改写。
- **自动模式**：开关状态落账本库 `paper_auto_state`（默认开，兼容 `.cache/paper.auto` 文件）；应用启动、数据同步到新交易日或手动触发时执行**每日自动任务**——检查数据最新交易日 → 生成策略级每日候选名单（`wf_current` 滚动验证当前参数、`b_all5` 多因子、`cb_low` 可转债低价）→ 自动推进「运行中且未处理到最新交易日」的池（调仓日收盘选股、次日开盘撮合、更新现金/持仓/净值）→ 写运行记录。候选名单表 `paper_candidates`（按 `trade_date+strategy+symbol+pool_id` 只追加）与运行记录表 `paper_auto_runs` 均只追加，同一交易日重复触发为 `noop`，不重复下单。页面点「立即执行每日自动任务」/「立即执行调仓」均在后台线程执行，不卡界面。行情只从本地快照/DuckDB 分片库载入，不回退 Parquet 直读；状态栏与执行日志写明数据源与耗时。
- **待执行池按各自行情日历判断**：个股池看个股日线最新交易日，`etf3` 池看 ETF 分片库（`etf_daily.duckdb`）最新交易日；ETF 日线可能比个股晚一天，此时 `etf3` 池不会被误判为「已处理」或反复待执行，待 ETF 数据更新到新交易日后自动推进。
- **命令行（可选）**：`rustquant paper [list | create | run | show | edit | start | stop | archive | restore | reset | delete | auto | daily]`，详见 `rustquant paper help`；`paper auto [--enable true|false | --status | --force true]` 控制自动开关/查看状态/执行每日自动任务。账本默认 `<workspace>/.cache/paper.duckdb`，可用 `--db` 指定。
- **Regime 降仓叠加层（默认关闭，可选）**：池参数 `regime_overlay` 取值 `""`（关闭，默认）/ `hmm3_p50_zero`（调仓日 HMM3 高波概率 φ>0.5 时目标空仓）/ `hmm3_p50_half`（φ>0.5 时目标半仓）。φ_t 用内嵌参数 `crates/qpaper/data/hmm3_params.json` 对沪深300（000300.SH）日收益做因果 HMM3 滤波（自 2011-01-04 全量递推，无未来函数；数据不足自动回退为关闭，行为与关闭逐笔一致）。与指数择时叠加：择时已空仓则保持空仓，半仓再乘仓位系数。每次执行在 `paper_runs` 记录 `regime_state`（`off` / `risk_on` / `risk_off`）、`regime_p_high`、`regime_asof`、`target_exposure`（1 / 0.5 / 0）、`regime_note`；桌面端池表单可选，执行记录表新增「Regime（φ / 仓位）」列。

### 5.1 ETF 三资产 40/30/30 资金池（`etf3`）与实盘执行助手

- **策略**：510300 沪深300ETF 40% / 513100 纳指ETF 30% / 518880 黄金ETF 30%；起始日后第一个三只 ETF 都有行情的交易日为锚点（第 0 日），此后每 250 个交易日为再平衡信号日，信号日收盘按当日收盘价生成目标份额委托（100 份整数倍、买入费用不超预算），**次日开盘**撮合（开盘价 ± 滑点 5bp）；费用：佣金万 3、单笔最低 5 元、ETF 免印花税/过户费。数据只读本地 ETF 日线分片库 `<数据根>/.cache/db/etf_daily.duckdb`（`data` 表 `code/date/open/high/low/close/...`，目录可用 `RUSTQUANT_DB` 指定；不回退 Parquet）；份额拆分/折算（如 513100 于 2022-01-14 ×5）按持仓份额与成本价同步调整。回测口径见 `docs/small-capital-1w-etf.md` 与 `docs/t76-reconciliation.md`（t76 后复权口径：P3 年化 11.51%、最大回撤 22.8%、Sharpe 0.89、DSR 0.549、真实净超额 t 1.35；P3eq 12.15% / 19.6% / 0.96 / DSR 0.635 / t 1.35；DSR 0.5–0.95 且 t<3 仅为边缘，不能称显著。旧 qfq 口径 13.10% / 29.2% / 0.87 / DSR 0.512 已废弃——510300 表内 close 是减法前复权价，以 t76 后复权为准）。
- **建池**：桌面端「虚拟资金池」页新建池时策略选「ETF 三资产 40/30/30」会自动套用模板参数（万 3 / 最低 5 元 / 免印花税 / 免过户费 / 滑点 5bp / 250 日 / Top3 / 无择时），起始日期与初始资金保持用户输入（1 万～1 万亿）；CLI：`rustquant paper create --strategy etf3 --capital 10000 --start 2014-01-01`，随后 `rustquant paper run --pool pool-001`。实测（真实数据 2014-01-02 → 2026-12-25，3157 个交易日）：委托 35 / 成交 35 / 拒绝 0，净值 4.3914，总资产 43913.79 元，收益 +339.14%。
- **执行助手清单**：`rustquant paper plan [--capital 10000] [--held 510300=0,513100=0,518880=0] [--start 2014-01-01] [--csv PATH] [--json true|false]` —— 只读 ETF 分片库、不写账本；按最新收盘价给出目标份额、买入/卖出/不动清单、预估费用、执行后现金与年度再平衡提醒。实测（2026-12-25 收盘）：1 万元首次建仓 → 买入 510300 1000 份（3979.99 元）/ 513100 1300 份（2925.16 元）/ 518880 400 份（2964.28 元），费用 15.00 元，执行后现金 115.57 元。

### 5.2 1 万元小资金样本外跟踪池

- **B_all5 多因子池**：`paper create --strategy b_all5 --capital 10000 --start 2026-12-28 --top 50 --rebalance 20 --lookback 250 --min-amount 50000000`（桌面端同名策略）。起始日收盘生成 50 只等权目标名单，1 万元按整手约束只下 1 笔委托（100 股），次日开盘撮合；之后每 20 个交易日调仓。
- **ETF 三资产 40/30/30 池（`etf3`）**：起始 2026-12-25（ETF 数据最新交易日）、初始资金 1 万元；起始日即首个再平衡信号日，生成 510300 1000 份 / 513100 1300 份 / 518880 400 份委托，待下一交易日开盘撮合（ETF 日线更新到下一交易日后自动执行）。
- **账本基准**：个股池为沪深300（`000300.SH`），`etf3` 池为 510300（沪深300ETF）收盘价归一；桌面端与 CLI 的「超额 / 同期 / 较…」标签按池策略显示对应基准名。
- **实测（2026-12-29，真实数据）**：B_all5 池推进 1 日（2026-12-28）：信号 50、委托 1、成交 0（待次日开盘）、净值 1.0000、现金 10000.00；ETF 池推进 1 日（2026-12-25）：信号 3、委托 0（信号日收盘生成，待下一交易日开盘）、净值 1.0000。再次执行每日自动任务 → `noop`，不重复下单。

## 6. 已知限制

- 仅日频回测；分钟线与 Level2 未接入；未做融券、分红税、北交所 30% 涨跌幅特殊规则；ETF 仅支持 `etf3` 三资产年度再平衡（100 份整手、T+1、无涨跌停约束），个股策略仍不覆盖 ETF/可转债。
- 桌面端「运行记录」持久化在本地 `.cache/run_history.json` / `last_backtest.json`（明文 JSON，仅本机、最多 200 条，不跨机器同步）；历史快照仅保存关键指标、降采样净值与最近交易，完整逐日明细与个股 K 线需重新运行回测；实盘下单不接入虚拟资金池（虚拟资金池为模拟撮合，同花顺下单仍仅手动/只读）。
