# qdesk — 桌面端（egui）

本文件说明「数据管理」页的后台模块：夸克网盘自动更新（`src/pages/quark.rs`）、扩展数据源（`src/pages/ext.rs`）与日线新鲜度/腾讯备用源同步（`src/pages/daily_sync.rs`）。总览见仓库根 `README.md`。

## 夸克网盘自动更新（a-stock-quark）

数据来源：`insogao/a-stock-quark` 的公开夸克网盘分享链接（默认 `https://pan.quark.cn/s/363de4ac7e04?pwd=D7f8`，主数据集，每个交易日收盘后刷新）。
同步实现：Rust crate `qupstream` 的 `sync_datahub` 模块（`crates/qupstream/src/sync_datahub.rs`，上游 `sync_datahub.py` 的移植版；桌面端在进程内直接调用 `qupstream::sync_datahub::run_sync`）。由于 `quark-drive.cjs download --fid` 只支持自己网盘里的 fid（分享目录的 fid 直接下载会报 `21001 文件找不到`），同步分三步：①「确保已转存」——先 `get-share-saved-dir` 查是否已转存到固定目录（默认 `quant_data_latest`，可用 `--save-dir` 改）；已转存则 `get-share-update-files` 有更新时调 `saveas-update` 增量更新，未转存则 `saveas` 转存整个分享；② `browse` 转存目录的网盘树（副本名如 `manifest(1).json` 归一到原名，取 `updated_at` 最新的一份）并取 `manifest.json`；③ 对本地 `manifest.json` 中 qdata 核心数据集用到的文件前缀（`stock/1d/`、`stock/adj_factor/`、`index/1d/`、`reference/price_limits/`、`reference/share_capital_daily/`、`reference/st_history.parquet`、`reference/securities_master.parquet`、`reference/trade_calendar.parquet`）逐文件用网盘 fid 下载、校验 SHA256、原子替换，单文件 >50 MB 跳过，不删除本地已有文件。

### 运行前提

1. 已安装 `quarkclouddrive` 技能（提供 `quark-drive.cjs`，默认 `%USERPROFILE%\.dsh\skills\quarkclouddrive\scripts\quark-drive.cjs`）。
2. 本机有 Node.js（PATH 或 dsh 运行时；WindowsApps 存根会被过滤）。
3. 首次使用需点「登录夸克网盘」，在浏览器完成授权（登录状态保存在夸克 CLI 自己的会话中，后续同步复用）。

### 界面与行为

- 卡片位置：数据管理页底部。展示：登录状态、上次同步时间与摘要、数据最新日期、本地数据版本（`manifest.json` 的 `manifest_version` / `built_at`）、上游最新数据（`data_status.json` 的 `latest_date` / `manifest_version`，首次进入、同步完成或距上次检测超过 10 分钟时后台刷新）、自动同步开关、网盘分享链接（可改）、「立即同步 / 检测登录 / 登录夸克网盘」、实时日志（最新在上）、授权链接兜底。本地最新交易日早于上游 `latest_date` 时显示滞后提示（提示点击「立即同步」），追平则显示「本地数据已是最新」。
- 后台线程执行同步/登录，界面不阻塞；每交易日 `auto_time`（默认 18:10）后、周一至周五、已登录且当天未自动同步过时自动触发（调度线程每 30 秒检查一次）。
- 同步成功后自动重新体检并触发 qdata 分片库同步（`App::start_info` / `App::start_db_sync(false)`）。
- 配置：`.cache/settings.json` 的 `quark` 段：`auto_sync`（默认 true）、`auto_time`（默认 `18:10`）、`share_url`、`node_path`、`cli_path`、`last_sync_at`、`last_sync_summary`、`last_auto_date`。环境变量 `RUSTQUANT_NODE` / `RUSTQUANT_QUARK_CLI` 可覆盖程序路径。

### 手动运行（不经界面）

```bash
cargo run -p qupstream -- sync-datahub --local-dir ../行情/quant_data_v2          # 增量同步核心数据集
cargo run -p qupstream -- sync-datahub --local-dir ../行情/quant_data_v2 --all    # 同步 manifest 中全部文件
cargo run -p qupstream -- sync-datahub --local-dir ../行情/quant_data_v2 --save-dir quant_data_latest   # 指定转存目录（默认 quant_data_latest）
cargo test -p qupstream --lib sync_datahub                                        # 离线单测（假 CLI，无需网络）
```

stdout 为单行 JSON 摘要（`ok` / `downloaded` / `skipped_up_to_date` / `skipped_over_50mb` / `skipped_missing_remote` / `failed_checksum` / `manifest_version`），进度写 stderr（`[quark] ...`）。本地编译仅走 GitHub CI（`cargo run` 等价于 CI 产物 / 桌面端进程内调用）。

### 上游同步

`.github/workflows/upstream-sync-quark.yml` 每周一运行 `qupstream upstream-sync --kind quark`（`crates/qupstream/src/upstream.rs`，原 `scripts/upstream_sync_quark.py`），更新 `crates/qdesk/UPSTREAM_QUARK.json`（commit、文件 sha256、`data_status.json` 最新数据日期）并开 PR。若上游 `sync_datahub.py` 或 `data_status.json` 指纹变化，PR 标题标 ⚠：人工对照上游脚本与 `crates/qupstream/src/sync_datahub.rs` 的差异（CLI 参数、前缀、输出格式），必要时同步修改后重跑 `cargo test -p qupstream`。不下载数据文件或二进制进 git。

## 扩展数据源新鲜度与每日自动采集（ext_data）

模块：`src/pages/ext.rs`（界面 + 调度 + 执行），数据扫描在 `qdata::ext`（`crates/qdata/src/ext.rs`），采集引擎为 Rust `qupstream::ext`（`qupstream ext --what all|cb|cb_terms|lhb|moneyflow|north|attention --data-root <root>`，源码 `crates/qupstream/src/ext/`；桌面端在进程内直接调用 `qupstream::ext::run_ext`，不依赖 Python / 外部脚本）。

- **新鲜度卡片**：数据管理页底部（夸克卡片之下），由 `qdata::ext::scan_ext_freshness` 提供，**分片数据库优先**（分片库新鲜时直接从 `cb_valuation`/`cb_terms`/`lhb_detail`/`moneyflow`/`northbound`/`attention_pop` 等分片表聚合，不读原始 Parquet、不抢 DB 写锁）；库不可用或缺少对应数据集时回退只读 `<数据目录>/ext_data/*.parquet`，DB-only 下缺数据集显示「未采集（分片库无 <dataset> 数据集）」、不报错。固定顺序 6 源：可转债估值（`cb/cb_daily_panel.parquet`，`conv_value` 非空行；`cb_list` 未入分片库，DB-only 说明中省略 `cb_list` 条数）、可转债条款（`cb/cb_terms.parquet` + 下修历史 `cb_adjust_logs.parquet`）、龙虎榜（`lhb/lhb_detail_*.parquet`，附机构/席位行数）、资金流（`moneyflow/mf_daily_*.parquet`）、北向资金（`northbound/north_deal_*.parquet`，附季度持股快照日期）、关注度榜单（`attention/{em_pop,ths_hot}_*.parquet`）。列：最新日期 / 最新日条数 / 累计条数 / 状态（以数据体检 `last_day` 为基准：最新、滞后 N 天、缺失）/ 说明；损坏文件只在该源显示「读取失败」，不中断其它源。
- **自动触发**（当日最多一次，`last_auto_date`；周末跳过；非交易日读 `reference/trade_calendar.parquet` 后跳过，读不到时退化为「工作日即尝试」）：
  1. 夸克网盘当日同步成功后立即触发（`quark.rs` 的 `QMsg::SyncDone` Ok 分支调用 `ext::on_quark_sync_done()`，调度线程每 30 秒 tick 一次，下一 tick 即启动）；
  2. 交易日 `auto_time`（默认 `18:20`，晚于夸克 `18:10`）之后定时兜底触发。
- **手动采集**：点「立即采集」不受限制（并把当日标记为已自动处理，避免随后再自动跑一次）；「重新扫描」只刷新新鲜度。采集完成后自动重新扫描并刷新数据体检（`App::start_info`）。
- **执行**：后台线程调用 `qupstream::ext::run_ext`（进度回调逐行进界面日志，最新在上，最多 200 行），失败时显示错误信息（数据根目录无效 / 网络错误 / DuckDB 写入失败）；界面始终不阻塞。DuckDB 由 `qupstream` 的 `ddb` 特性（默认开启）静态链接，不再需要 `bin/duckdb.dll` 或 Python。
- **配置**：`.cache/settings.json` 的 `ext` 段：`auto_sync`（默认 true）、`auto_time`（默认 `18:20`）、`what`（默认 `all`）、`last_run_at`、`last_summary`、`last_auto_date`。只改写 `ext` 段，保留其它段。
- **命令行**：`rustquant data ext [--data-root PATH]` 只读打印同一份新鲜度表（`qdata::ext::scan_ext_freshness`）。
- **耗时参考**（真机实测）：`attention` <2 秒、`cb` 日增量约 10 秒、`lhb` 约 30 秒、`north` 约 30 秒、`moneyflow` 全市场约 15 分钟。

## 个股 K 线详情页（kline.rs）

模块：`src/kline.rs`（tab = 16，侧栏「个股 K 线」）；`src/main.rs` 只做最小挂载（`mod kline`、`App.kline` 字段、导航/顶栏/渲染分支、`--tab` 上限 16、`--screenshot` 就绪判定）。数据读取在 `qdata::ext` 新增的 `normalize_symbol` / `read_stock_profile` / `read_stock_daily` / `read_stock_cap` / `read_stock_fin`（按列投影直读 Parquet，不依赖 DuckDB 分片库、不抢写锁）。

- **输入与切换**：股票代码输入框（支持 `600519`、`600519.XSHG`、`sh600519` 等，6 位代码自动补 `.XSHG/.XSHE/.XBSE` 后缀）+ 快捷标的（贵州茅台/平安银行/宁德时代/中国平安/五粮液/中芯国际）+ 区间按钮（近60日 / 近120日 / 近250日 / 全部）。一次加载全部日线，区间切换只切片，不重读磁盘；后台线程加载，加载中/过期请求（序号）自动丢弃。
- **图表**：蜡烛图（红涨绿跌）+ MA5/MA20/MA60（简单移动平均，含区间前历史计算）+ 成交量柱（股），悬停十字线与当日 OHLC/涨跌/成交量/成交额明细。
- **区间统计**：区间涨跌幅（区间前一日收盘为基准，「全部」取首日开盘）、区间振幅 =（最高 − 最低）/ 基准、区间换手（自由流通换手率日值累计，仅最近 2 个年度有数据，标注覆盖天数）、最近 20 日涨跌幅、总市值与最新换手。
- **基础信息与估值**：证券简称、代码、申万一级行业（`reference/sw_member_2021.parquet`，取在册且 `in_date` 最新一条）、板块、上市日期、数据区间；PE(TTM) = 最新价 / 最近四个季度 EPS 之和（按累计 EPS 差分推算；缺上年同期/上年年报时提示不可算）、PB = 最新价 / 最新报告期每股净资产；数据来自 `ext_data/fin/fin_quarterly.parquet`。口径说明见页面底部。
- **数据来源**：`stock/1d/<YYYY>.parquet`（不复权原始价，成交量单位股、成交额单位元）、`reference/securities_master.parquet`、`reference/sw_member_2021.parquet`、`reference/share_capital_daily/<YYYY>.parquet`（`total_mv` / `turnover_rate_f`）、`ext_data/fin/fin_quarterly.parquet`。
- **降级**：输入非法/未找到该代码日线时显示「未找到数据」卡片（含原因与排查指引：换代码或到「数据管理」同步行情）；财务/市值缺失时 PE/PB/市值/换手显示「—」并给出 `fin_note` 提示；页面不崩溃。
- **截屏辅助**：`RUSTQUANT_KLINE_SYMBOL`（默认 `600519`）、`RUSTQUANT_KLINE_RANGE`（`0`=近60日、`1`=近120日（默认）、`2`=近250日、`3`=全部）。示例：

```bash
RUSTQUANT_KLINE_SYMBOL=600519 RUSTQUANT_KLINE_RANGE=1 \
  rustquant-desktop.exe --tab 16 --data-root ../行情/quant_data_v2 \
  --screenshot ../screenshots/t72/kline_600519_default.png
```

截图见 `screenshots/t72/`（默认 120 日、近 60 日、全部、无数据降级等）。

## 日线新鲜度与腾讯备用源同步（ext_data/spare_daily，t85）

模块：`src/pages/daily_sync.rs`（界面 + 调度 + 后台线程），检查与抓取在 `crates/qrealtime/src/daily.rs`，回测/选股载入时叠加在 `crates/qengine/src/market.rs`（`apply_spare_overlay`）。

- **卡片位置**：数据管理页底部（扩展数据源卡片之下）。展示：本地日线最新交易日、预期最新完成交易日（按 `reference/trade_calendar.parquet`，北京时间 15:30 收盘后当日才算完成）、滞后交易日数、备用源最新日期/行数/上次同步时间、自动补齐开关、按钮「一键补最新日线（腾讯快照）」「补最近 3 日（腾讯K线，较慢）」「重新检查」、进度与同步日志（最新在上，最多 200 行）。
- **备用源落库**：`<数据目录>/ext_data/spare_daily/daily_YYYYMMDD.parquet`（+ `_meta.json`）。① 腾讯快照（`qt.gtimg.cn`，6 线程 × 50 只/批，全市场约 2 秒，含成交额/涨跌停/股本市值，`quality=snapshot`；停牌/无成交股票无当日快照）；② 腾讯 K 线（`web.ifzq.gtimg.cn`，8 线程，最近 N 日，仅 OHLCV 估算，`quality=kline_estimated`，已有快照行不被 K 线覆盖）。
- **行情叠加**：`MarketData::load*` 在快照命中 / DuckDB / Parquet 回退路径上都会调用 `apply_spare_overlay`：同一交易日以备用源覆盖 OHLCV 并补涨跌停/总市值，新交易日直接追加并补入 `day_symbols`，最后重算前复权价。二进制快照 key 含备用源指纹（`spare_fingerprint`），备用源文件变化自动重建快照。数据体检 `last_day` 取主数据指数日线与备用源最新日期的较新者。
- **自动补齐**：启动即后台检查一次，之后每 30 秒调度（两次检查至少间隔 60 秒）。`auto_sync` 开启且状态为 Lag 时自动触发腾讯快照补齐，每日最多一次（`last_auto_date`）；完成后置位 `need_refresh` 刷新数据体检并重新检查。
- **配置**：`.cache/settings.json` 的 `daily_sync` 段：`auto_sync`（默认 true）、`last_auto_date`、`last_run_at`、`last_summary`。只改写 `daily_sync` 段。
