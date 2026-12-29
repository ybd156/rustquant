# t93 独立验证报告：DuckDB 分片库作为运行时唯一真源（DB 自足 / DB-only）

> 验证人：verifier（独立于 t90/t91/t92/t7 实现者） · 日期：2026-12-29 23:40 ~ 2026-12-30 00:24（Asia/Hong_Kong）
> 结论：**PASS**（在提交 `9221c18517671c7d1a49336b0818e60548824f5b` 上，DB-only 沙箱全链路可用、与原始文件模式数值一致、原始模式回归全绿）。
> 验证过程中发现 1 个 P1（DB-only `data-check` / 桌面端数据管理页因 `master` 门控误回退原始 parquet），已由 t7（`667a16e`）修复并在本报告基线复验通过；无 P0。剩余 P2 见 §3。

## 1. 被验证提交、构建与 CI

| 项 | 值 |
|---|---|
| 验证基线 | `9221c18517671c7d1a49336b0818e60548824f5b`（`feat/db-only-merge`，`origin/feat/db-only-merge` 同 SHA） |
| 相对 `main`（`d2f6e42`） | 13 文件 +1767/−464：`qcli/main.rs`、`qcore/paths.rs`、`qdata/{db,ext,lib}.rs`、`qdesk/pages/{daily_sync,quark}.rs`、`qengine/market.rs`、`qpaper/{Cargo.toml,engine,ext,screen}.rs`、`Cargo.lock` |
| 合并内容 | t90 `e26d953`+`cfccbf1`(legacy `complete` 兼容)+`667a16e`(t7)、t91 `0e4060a`+`79071b7`、t92 `c2057d6` |
| 构建 | 本机 cargo：`cargo build --release -p qcli -p qdesk -p qupstream` → EXIT=0，1m25s（`backtest_results/t93/build_9221c18.log`）；产物 `rustquant-t93/target/release/{rustquant,rustquant-desktop,qupstream}` 时间 2026-12-29 23:55~23:56 |
| GitHub CI | 验证时 `9221c18` **尚无 CI run**（API `actions/runs?head_sha=9221c18…` → total_count=0；该提交只在特性分支上）。`main` 最新成功 run 为 [52421722998](https://github.com/ybd156/rustquant/actions/runs/52421722998)（`d2f6e42`，2026-12-29T01:01:57Z，artifact `rustquant-windows-x64` 47.6MB），**不含** DB-only 改动。→ 合并进 `main` 后必须由 CI 重新出 Windows 包并做一次 bin 冒烟（t5/t6） |

## 2. DB-only 沙箱与环境

- 沙箱数据根：`rustquant-t93/backtest_results/t93/sandbox/dbonly_root/`，**仅含** `.db_only` 一个文件：
  `{"schema":"rustquant.db_only.v1","raw_version":"v2.20261228.180438","note":"原始 parquet 已归档/删除；分片库（DuckDB）为运行时唯一真源"}`
  无 `manifest.json`、无 `stock/`、无 `ext_data/`、无 `reference/`（桌面端多次运行后仍只有该文件，未被回写污染）。
- 分片库：`RUSTQUANT_DB=…/t93/tmpdb/db` → 符号链接到真实库 `/root/workspaces/量化学习/rustquant/.cache/db`（92GB，只读使用；1699 分片，93279.9MB，schema v2，raw_version `v2.20261228.180438`）。
- 快照目录：`…/t93/tmpdb/snapshots`（库目录同级的 `snapshots/`）；账本 `RUSTQUANT_PAPER_DB=…/t93/paper_dbonly/paper.duckdb`；walkforward 账本 `…/t93/ledger_dbonly`。
- 正常模式对照：`RUSTQUANT_DATA_ROOT=/root/workspaces/量化学习/行情/quant_data_v2`，`RUSTQUANT_DB=…/t93/tmpdb_normal/db`（同为真实库的符号链接，独立 `snapshots/`），`RUSTQUANT_PAPER_DB=…/t93/paper_normal/paper.duckdb`，`ledger_normal`。正常模式矩阵**不执行** `data sync`（避免写真实库）。
- 桌面端：`RUSTQUANT_DATA_ROOT`/`RUSTQUANT_DB`/`RUSTQUANT_PAPER_DB=…/paper_desktop_{dbonly,normal}/paper.duckdb`；`DISPLAY=:0 WAYLAND_DISPLAY=wayland-0 XDG_RUNTIME_DIR=/mnt/wslg/runtime-dir VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json WGPU_BACKEND=vulkan`；工作目录 `…/t93/fontroot`（内含 `C:/Windows/Fonts/*` 符号链接，规避 qdesk `theme.rs:909-914` 相对路径字体在 Linux 下 tofu；`qcore::workspace_root()` 向上找到 `rustquant-t93`，设置落 `rustquant-t93/.cache/settings.json`，正常模式截图前已把 `daily_sync.auto_sync`/`ext.auto_sync` 置 false 以防自动补齐写真实原始根）。
- 脚本：`backtest_results/t93/run_matrix.sh`（CLI 矩阵）、`run_shots.sh`（桌面截图，遇 WSLg 瞬时错误自动重试）、`env.sh`（WSL 原生工具链）。
- 完整性：真实库文件 mtime 未被本次验证改动（`adj__2011.duckdb` 等仍为 Dec 28 07:31）；真实 `rustquant/.cache/paper.duckdb` 仍为 Dec 29 10:17；`行情/quant_data_v2` 下 2026-12-29 21:00 之后无任何文件被修改/新建（`find -newermt` 为空）。

## 3. 发现（P0/P1/P2）

| 级别 | 状态 | 发现与证据 | 建议 |
|---|---|---|---|
| P0 | — | 无 | — |
| P1 | **已修复并复验**（t7 `667a16e`） | 基线 `71cb0d0`：DB-only `data-check` EXIT=1，输出 `错误: 无法打开 …/sandbox/dbonly_root/reference/securities_master.parquet: No such file or directory (os error 2)`，证券主表 0 只；桌面端数据管理页红色错误条同样报该路径。根因：`qdata/src/lib.rs` `read_securities_master` 与 `qdata/src/ext.rs` `read_stock_profile` 以 `db.has_dataset("master")` 门控，而真实库 `master` 在 `meta.master`（5963 行）无 `shards` 登记行 → 误回退原始 parquet。t7 改为直接 `db.read_master_rows()` 非空即用。复验（`9221c18`）：`data-check` EXIT=0 显示 `读取路径: 分片数据库（DB 自足 · 无原始文件）`、证券主表 5963 只；桌面端 tab 2 无错误条（`docs/screenshots/t93_dbonly_tab02_data.png`） | 无需进一步动作；t7 单测 `master_meta_table_used_in_db_only_when_shards_has_no_master_row` 已覆盖 |
| P2-1 | 待 t5 文档 | `crates/qdesk/src/pages/ext.rs:608` 扩展新鲜度卡脚注仍写「只读 ext_data/*.parquet，不依赖分片库」，与 DB 优先实现相反（`scan_ext_freshness` 先走库） | t5 改为「分片数据库优先，库不可用时回退 ext_data/*.parquet」 |
| P2-2 | 待 t5 文档 | `crates/qdata/src/ext.rs:23-24` 模块注释仍写「不依赖 DuckDB 分片库（t43/t44 的 ext 数据集尚未同步进分片库时也能给出新鲜度）」，已过时 | t5 顺手更新注释 |
| P2-3 | 待 t5 文档 | `README.md:34-35`（「DB 优先读取（t89）」及「仍直接依赖原始文件的路径（t89 后清单）」）、`README.md:46`（ext 卡片「只读 ext_data/*.parquet」）仍是 t89 口径；缺 DB-only 使用/归档步骤说明 | t5 新增 `docs/db-only.md` 并改 README（残留依赖清单可直接用 §7） |
| P2-4 | 已知限制（t90 备注） | DB-only 下 `rustquant data ext` 六类扩展数据全部来自库、数值与正常模式一致，但「可转债估值」说明少 `cb_list 1072 条`（`cb_list` 未入分片库）；桌面端「日线新鲜度与备用源同步」卡在 DB-only 显示 `备用源最新 尚未同步`（`ext_data/spare_daily` 未入分片库；正常模式显示 `2026-12-28 · 5652 行`）。均为说明性信息，不影响选股/回测/虚拟盘 | 可选：把 `cb_list`、`spare_daily` 纳入分片库；或在 DB-only 文案标注「仅原始文件模式可用」 |
| P2-5 | 上线前操作项 | 真实 92GB 库 `meta.complete` 仍缺省（legacy 库，`db_only_fresh` 对 `None` 视为完整，见 `cfccbf1`）。归档/删除原始文件**之前**应在原始文件仍在时以正常模式跑一次**全量** `rustquant data sync`，使 `meta.complete="1"` 落库（部分 `sync_datasets` 不会写 1），并备份 `.cache/db` | 写进 `docs/db-only.md` 的「去掉依赖」操作步骤 |
| P2-6 | 待 CI | `9221c18` 未跑 CI、Windows bin/artifact 未更新（最新 artifact 来自 `d2f6e42`）；本报告全部结论基于本机 Linux release 构建 | 合并 `main` → 等 CI 成功 → 下载 artifact 在 Windows 冒烟（data-check DB-only / 桌面端数据管理页 / 一次回测） |
| P2-7 | 待 t5/可选 | DB-only 下「夸克网盘自动更新」卡的 `本地数据版本` 走 `quark.rs` 的 DB 回退，`生成于` 显示原始 epoch `1798510547`（正常模式显示格式化时间 `2026-12-28T18:04:38+08:00`）；截图瞬间 `上游最新数据` 为 `检测中…`。仅文案格式，不影响功能 | 可选：DB 回退分支把 `synced_at` 格式化为本地时间；文档说明网盘同步卡在 DB-only 只读库内状态 |
| 环境（非缺陷） | — | WSLg 偶发 `Io error: Connection reset by peer (os error 104)` / `NoCompositor` / `WinitEventLoop(ExitFailure(1))`，正常模式 `tab02_data_ext` 一次在「screenshot saved」后退出码 139；单独重试均 EXIT=0 且产出 1320×840 截图。`run_shots.sh` 已内置最多 3 次重试 | 无 |

## 4. CLI 验证矩阵（`run_matrix.sh`，`out_{dbonly,normal}/summary.txt`）

全部 19 项（DB-only）/ 18 项（正常）**EXIT=0**。DB-only 关键输出（`out_dbonly/*.log`）：

- `rustquant data-check`（EXIT=0，2s）：`数据根目录: …/sandbox/dbonly_root`；`manifest_version: v2.20261228.180438`；`读取路径: 分片数据库（DB 自足 · 无原始文件）（…/tmpdb/db）`；`交易日历: 9040 天`；`2026 日线: 1333552 行`（首行 2026-01-05 000001.XSHE close=11.50，末行 2026-12-28 920319.XBSE close=56.50）；`证券主表: 5963 只`；`ST 区间: 2843 条`；`2026 涨跌停: 1333096 条`；`2026 市值: 1320589 条`；`指数 000300.SH: 5340 天 (2005-01-04 .. 2026-12-28)`；`分片数据库 … (1699 个分片, 93279.9 MB, 最大分片 99.8 MB, schema v2, 已同步)`；`数据检查完成 ✓`。
- `rustquant data status`（EXIT=0）：`分片文件 1699 个 | 库大小 93279.9 MB | schema v2 | 原始数据版本 v2.20261228.180438 | 上次同步时间戳 1798510547`；`源文件 2624 个，未同步变更 0 个 → 已最新`；`master 5963 行`、`daily 14438909 行`、`stock_1m 3523970006 行` 等 40 张表行数。
- `rustquant data sync`（EXIT=0，DB-only）：`数据根处于 DB 自足模式（无原始 Parquet）：无需从原始文件同步，分片库保持不变（幂等 no-op）`，分片数/大小/行数不变（不删分片）。
- `rustquant data ext`（EXIT=0，DB-only vs 正常）：两模式六行数值完全相同 —— 可转债估值 最新 2026-12-25 / 起 2008-01-02 / 最新日 301 / 累计 78.5万；可转债条款 2026-12-28 / 1074 / 1074；龙虎榜 2026-12-25 / 85 / 20.7万（文件 13）；资金流 2026-12-25 / 5653 / 146.1万；北向资金 2026-12-24 / 2 / 5160；关注度榜单 2026-12-28 / 200 / 200。正常模式仅多 `cb_list 1072 条` 说明（P2-4）。表头：`扩展数据源新鲜度（分片数据库优先，DB 不可用时回退只读 <data-root>/ext_data/*.parquet）`。
- 正常模式 `data-check`（EXIT=0）：`数据根目录: /root/workspaces/量化学习/行情/quant_data_v2`；`读取路径: 分片数据库 DB 优先（…/tmpdb_normal/db）`；`1699 个分片 … schema v2, 有 6 个源文件变更`（均为非核心源文件；核心指纹一致故仍 DB 优先、`核心数据集 已最新`）；`证券主表: 5963 只`、`ST 区间: 2843 条` 等与 DB-only 一致。

## 5. 策略结果对比（DB-only vs 正常模式 vs DB-only 旧基线 `71cb0d0`）

| 命令 | DB-only 9221c18 | 正常模式 9221c18 | 一致性 |
|---|---|---|---|
| `screen --strategy lowvol --lookback 250 --top 10 --date 2026-12-28` | EXIT=0 3s；`行情载入：来源 DuckDB 数据库，用时 2.00s`；10 只：600900 31.12 / 001227 2.05 / 601818 3.23 / 002936 1.70 / 000538 58.28 / 601607 16.49 / 600511 29.35 / 601186 6.12 / 000001 12.08 / 600016 3.53 | EXIT=0 3s | 日志对比一致 |
| `backtest --strategy lowvol --lookback 250 --top 10 --rebalance 10 --start 2020-01-02 --end 2026-12-24` | EXIT=0 16s；快照重建 `market_2d4193fd10fb561c.bin` 0.12s；载入 5925 只/1959 日 来源 DuckDB 数据库 9.59s；**总收益 24.10% 年化 3.27% 波动 12.85% Sharpe 0.31 最大回撤 19.90% Calmar 0.16 成交 835 笔 费用 26096.64 换手 41.90x 期末权益 1241012.54 基准 −5.36% 超额 29.47%** | EXIT=0 21s；JSON 同哈希 | `backtest_lowvol.json` sha256 三份相同 `b1f72fb33be5ac60…` |
| `multifactor`（B_all5，`--start 2019-01-04 --end 2026-12-24`） | EXIT=0 23s；**总收益 166.46% 年化 13.63% 波动 16.06% Sharpe 0.8763 最大回撤 20.24% Calmar 0.6734 成交 4640 笔 费用 59077.28 换手 54.01x 期末 2664597.47 基准 29.44% 超额 137.02%（年化 10.21% 跟踪误差 15.11% IR 0.59 月胜率 57.89%）** | EXIT=0 33s | `multifactor.json` sha256 相同 `12e841831b9046f9…` |
| `cb`（可转债低价，`--start 2020-01-02 --end 2026-12-24`） | EXIT=0 1s；**总收益 64.45% 年化 7.69% 波动 13.03% Sharpe 0.6335 最大回撤 34.31% Calmar 0.2243 成交 3334 笔 总费用 0.0852 期末 1.6445 基准 −5.36% 超额 69.82%（年化 8.51% Beta 0.24 Alpha 8.03%）** | EXIT=0 1s | `cb_low.json` sha256 相同 `7d9dbbf50221cfea…` |
| `walkforward --start-year 2022 --train-years 2 --test-years 1 --step-years 1 --include-ext true --policy equal --ledger-dir …/ledger_{mode}` | EXIT=0 813s；快照 `market_b7e01e836e96e89f.bin` 0.64s；`载入 5926 只标的、1962 个交易日（2018-11-27 ~ 2026-12-28），用时 10.48s`；5 折各评估 50 组；**等权基线 总收益 30.96% 年化 5.65% Sharpe 0.34 回撤 23.88% 基准 −17.99% 超额 48.94%；平均命中率 48.3% 平均 IC 0.028 胜基准 61.8%**；逐折 2022 −4.85% / 2023 +0.80% / 2024 +14.05% / 2025 +21.90% / 2026 −1.78%；逐臂 ball5 +94.53% … momentum_lb60 −96.98% | EXIT=0 890s；载入 27.74s | 结构化 diff 仅 1 处：`data_version.data_dir`（数据根路径不同）；所有数值字段一致；与 `71cb0d0` DB-only `walkforward.json` sha256 相同 `af49df78a91eadbb…` |

- ETF 三资产：`paper create/run --strategy etf3`（下节）走 ETF 分片库 `etf_daily.duckdb`（本来就非原始 parquet），DB-only 与正常模式日志除耗时外逐行一致。
- 正常模式 `backtest_lowvol`/`multifactor` 耗时略长（21s/33s vs 16s/23s）为快照缓存与磁盘差异，结果无差别。

## 6. qpaper 验证（临时账本 `paper_{dbonly,normal}/paper.duckdb`，真实 `.cache/paper.duckdb` 未触碰）

`out_dbonly/paper_*.log` 与 `out_normal/paper_*.log` 经「路径/耗时/时间戳归一」后**逐行完全一致**（etf3 67 行、b_all5 448 行、cb 447 行、show_* 46/53/56 行、list 15 行、auto 5/15 行，无任何仅单侧存在的行）：

| 步骤 | DB-only 结果 | 数据源行 |
|---|---|---|
| `paper create etf3/ball5/cblow` + `paper run pool-001/002/003 --end 2026-12-24` | etf3：净值 2.0539 总资产 2053890.62 收益 +105.39% 持仓 3 委托/成交 21/21 净值 1693 天；b_all5：净值 1.6130 总资产 1613040.33 收益 +61.30% 持仓 10 委托/成交 725/725 净值 722 天；cb_low：净值 1.3766 总资产 1376570.25 收益 +37.66% 持仓 13 委托/成交 871/871 净值 722 天 | etf3：`本地 ETF 分片库（etf_daily.duckdb，不回退 Parquet）`；b_all5/cb_low：`本地缓存（快照/DuckDB 分片库，不回退 Parquet）`，`载入 5862 只标的、1110 个交易日（2022-06-01 ~ 2026-12-24）` |
| `paper show/list` | 三池净值、持仓、委托/成交、NAV 序列正常 | — |
| `paper auto --status true` | `自动模式: 开启 | 最新数据日: 2026-12-28 | 待执行池: 2 | 最新候选日: -（0 只）`；待执行 pool-002/pool-003 | — |
| `paper auto --force true` | EXIT=0 26s；`数据日: 2026-12-28 | 池 2/3 执行（1 个已是最新）| 候选 80 只`；`[pool-002] b_all5 推进 2 日 委托 0 成交 0 拒绝 0 净值 1.6177`；`[pool-003] cb_low 推进 1 日 净值 1.3766`；`每日候选筛选：wf_current 10 / b_all5 50 / cb_low 0（60 只）`；`载入 5863 只标的、1112 个交易日（2022-06-01 ~ 2026-12-28）` | `数据源: 本地快照/DuckDB 分片库（不回退 Parquet）`（数据检查、行情、自动交易、候选筛选四行均是） |

桌面端「虚拟资金池」页（`docs/screenshots/t93_dbonly_tab10_paper.png`）在 DB-only 下每日自动任务显示 `候选 60 只`（滚动验证 10 + B_all5 50；可转债低价 0 只，与正常模式截图 `t93_normal_tab10_paper.png` 完全相同，非 DB-only 差异），数据源 `本地快照/DuckDB 分片库（不回退 Parquet）`，耗时 0.25s。

## 7. 快照重建

- 旧快照（`71cb0d0` 时代，含 1.6GB 的 backtest/multifactor 快照）已整体归档到 `backtest_results/t93/archive_71cb0d0/snapshots_dbonly/`；`tmpdb/snapshots` 清空后，DB-only 矩阵与桌面端从零重建。
- DB-only（9221c18）新建快照（`tmpdb/snapshots`，均为 DB 直读生成）：`market_2d4193fd10fb561c.bin` 207,330,449 B（screen，0.12s）、`market_420eab86338ff23b.bin` 1,613,065,191 B（multifactor）、`market_71a13fe47ad23a9f.bin` 1,613,065,191 B（backtest）；`market_b7e01e836e96e89f.bin`（walkforward，0.64s）、`market_d1d39618ce9ed4a4.bin` 668,911,471 B / `market_d37419c1dd0daac4.bin` 288,773,415 B（paper auto，含 2026-12-28）。正常模式对应 `tmpdb_normal/snapshots/market_{5e18ef24811ef086,77e62cf68a32df9a,facd6c4a39107209}.bin` 大小 958,971,430 / 207,339,212 / 1,613,073,954 B —— key 与大小因 `db=` 路径不同而略异，重建后策略结果与 DB-only 完全一致（§5）。
- 代码层面（`crates/qengine/src/snapshot.rs:35-58`）：快照 key 为 `fmt={}|schema={}|db={}|ver={}|start={}|end={}|idx={}`，不再含原始文件签名/`manifest.json` mtime；`crates/qengine/src/market.rs` DB-only 分支直读库且不回退 parquet、spare 缺失静默。二次运行（同 key 命中）直接复用，无原始文件参与。

## 8. 桌面端验证（`run_shots.sh`，截图 1320×840）

DB-only（`backtest_results/t93/screenshots_dbonly/`，10 张全部 EXIT=0，已复制关键张到 `docs/screenshots/t93_dbonly_*.png`）：

| tab | 页面 | DB-only 观察 |
|---|---|---|
| 0 | 回测工作台 | 低波动 LowVol 2021-01-01~2026-12-28 自动回测：总收益 +49.70% 年化 +7.26% 最大回撤 19.34% 夏普 0.62 胜率 58.89% 期末 1,497,032.48 成交 744 笔；状态栏 `数据源 本地快照/DuckDB 分片库（不回退 Parquet）`，无错误条 |
| 1 | 选股扫描 | 正常出结果 |
| 2 | 数据管理（顶部） | **无 P1 红色错误条**；交易日数 8794、证券主表条数 **5963**、ST 历史记录 2843、体检耗时 1.15s；数据概览/指数数据/数据库缓存（核心数据集 已最新、分片文件数 1699、分片库大小 91.09 GB）；数据目录显示沙箱 `…/sandbox/dbonly_root` |
| 2 滚动 620 | 数据管理（分片表 + 夸克网盘自动更新卡） | 分片文件数 1699、分片库大小 91.09 GB、最大分片 99.8 MB（上限 100 MB）、Schema 版本 2、最近同步 1798510547、核心数据集行数 `adj 58526 · calendar 9040 · daily 14438909 · index_daily 42364 · limits 14357176 · master 5963 · mv 14240590 · st 2843 · symbols 12059`、`核心数据集已是最新`。夸克卡在 DB-only 下 manifest 从库 `sync_state` 回退：`本地数据版本 v2.20261228.180438（生成于 1798510547）`、`上游最新数据 检测中…`（截图瞬间；正常模式为 `生成于 2026-12-28T18:04:38+08:00`、`最新交易日 2026-12-29 · manifest v2.20261229.180718`，见 P2-7）；`检测失败: 找不到夸克 CLI: .dsh/skills/quarkclouddrive/scripts/quark-drive.cjs` 在两模式相同，是本验证机未安装该技能的环境现象，与 DB-only 无关 |
| 2 滚动 1350 | 数据管理（扩展新鲜度/日线新鲜度） | 扩展新鲜度卡截图瞬间仍为「扫描中…」（DB 聚合晚于体检就绪，CLI `data ext` 已证明能完成并给出六行）；日线新鲜度卡：本地日线最新 2026-12-28、预期最新交易日 2026-12-29、备用源最新 `尚未同步`、`本地日线落后 1 个交易日，可一键补齐`（真实滞后一天，因库版本为 12-28；非缺文件错误） |
| 10 | 虚拟资金池 | 自动模式 开；每日自动任务 `已是最新；没有待执行的池，候选名单无新增（2026-12-28）`，候选 60 只（B_all5 50 + 滚动验证 10）；数据源 `本地快照/DuckDB 分片库（不回退 Parquet）` 0.25s；账本为临时 `paper_desktop_dbonly/paper.duckdb` |
| 13 | 每日总结 | 7 份报告，读取工作区 `docs/daily/`（非原始行情），2026-12-28 日报/周报正常渲染 |
| 15 | 多因子与转债 | B_all5 全市场历史 2011-01-04~2026-12-28：总收益 +629.15% 年化 +13.77% 夏普 0.78 最大回撤 35.05% 成交 9699 笔；标注 `数据源 快照/DuckDB 库` |
| 16 | 个股 K 线 | 600519 贵州茅台：120 日 K 线+MA5/20/60+成交量+区间统计（+27.92% 等），`载入 1.96s`，最新 2026-12-28 收 1528.00 |
| 18 | 今日复盘 | 市场概况（上证 3553.67 −0.11%、沪深300 3899.96 −0.07%、成交 11411 亿、涨/跌 2028/3356、涨停/跌停 53/62、行业涨跌）、自选股实时行情（qrealtime 网络源）正常；无缺数据提示 |

正常模式（`backtest_results/t93/screenshots_normal/`，10 张全部保存成功；`tab02_data_ext` 首次在保存截图后退出码 139，重试 EXIT=0）：`tab02_data` 无错误条、证券主表 5963、体检 0.96s、核心数据集 已最新、数据目录 `…/行情/quant_data_v2`、分片 1699 / 91.09 GB；`tab02_data_ext` 同样显示扫描中 + 日线滞后 1 天，备用源显示 `2026-12-28 · 5652 行`；其余页面与 DB-only 对应页面一致。

## 9. 代码审查结论

1. **`is_fresh` / `needs_sync_fast` 在 DB-only 不读原始文件**：`crates/qdata/src/db.rs` 两函数均先判 `store.is_db_only()` → 直接返回 `db_only_fresh(store)`；该函数只读库内 `meta`（`schema_version=="2"`；`complete`：`"1"` 通过、缺失键=legacy 库通过、`"0"` 或其他拒绝；`raw_version` 非空且等于 `Store::manifest_version()`（manifest.json→sync_state→meta 回退，DB-only 下不触原始 manifest）；`synced_at` 非空；`core_sql_fp_registered_complete()` 要求 `shards` 中 `CORE_DATASETS`（除 `master`）全部有非空 `shard_sql_fp`）。DB-only 分支全程不调用 `core_source_sig`。`open_fresh_readonly` 遇写锁静默重试 `[150,300,450,700]ms` 后返回 `None`（单测覆盖，未做跨进程真锁 e2e）。
2. **完整性标记只在全部成功后写**：`sync_impl` 在 DB-only 下入口即 `bail!`（不删分片）；正常同步开始先写 `complete="0"`，`files.is_empty()` 安全阀拒绝清空，只有 `filter.is_none()` 且所有分片重建成功后才写 `complete="1"`；`sync_datasets`（部分同步）保持 `0`；中途出错保持 `0` → DB-only 拒绝信任（保守）。`rustquant data sync` 在 DB-only 为幂等 no-op。
3. **qdesk 不再直读原始 manifest/parquet**：`pages/quark.rs:634` `refresh_local_manifest` 在 `manifest.json` 缺失时回退 `db sync_state/meta`；`pages/ext.rs:312` 调 `scan_ext_freshness(&root)`（DB 优先）；`daily_sync.rs` 以 `db_local_daily_last` + `Store::read_calendar` 覆盖原始文件探测结果；`pages/` 下无其它原始 parquet 读取（仅 `ext.rs:608` 脚注文案过时，P2-1）。
4. **qpaper 无原始 parquet 直读**：`crates/qpaper/src/{ext,screen,engine}.rs` 全部经 `qdata` DB 优先接口；仓库内仅剩 `engine.rs:903` 的提示文案含 "parquet"。`qengine/src/market.rs` 快照 key 不含原始文件指纹。
5. **保留原始文件读取的仅两处（合理）**：`qdata/src/{ext.rs,lib.rs,db.rs}` 的同步/入库输入侧与 ext 回退分支；`qupstream/src/{ext/*,upstream,sync_datahub}.rs` 的采集写入侧；`qrealtime/src/{daily,calendar}.rs` 的实时/补齐源。正常模式（无 `.db_only`）下 `Store::is_fresh` 仍校验原始文件签名并在不一致时触发 `data sync`（回归矩阵正常模式 `data-check` 显示 `DB 优先`、`data_status` 报 `未同步变更 6 个` 即该逻辑生效）。

## 10. 单元/集成测试（本机独立复跑，`cargo_test_9221c18.log`）

```
cargo test --release -p qdata -p qcore -p qengine -p qdesk -p qcli -p qpaper   # EXIT=0, 2m43s
qcli 2 | qcore 12 | qdata 26 | qdesk 28 | qengine 42(+1 ignored) + adj_anchor 2 + db_parity 2
qpaper 9 + daily_auto 4 + engine_sim 5 + retry_lock 3 + t75_etf3 4 | doc-tests 0
TOTAL passed=139 failed=0 ignored=1
```
与 captain 在 `9221c18` 的结果一致。未跑全 workspace 其余 crate（`qths/qwencai/qrealtime/qupstream` 等本次未改动）。

## 11. 残留依赖清单（DB-only 运行时之外，合理保留）

| 场景 | 是否仍需原始 parquet / 原始目录 | 说明 |
|---|---|---|
| 回测、多因子、可转债、选股扫描、walkforward/selflearn | **否** | 只读分片库；快照从库重建 |
| qpaper 虚拟盘（etf3/b_all5/cb_low/每日自动任务/候选筛选） | **否** | 个股/可转债走分片库；etf3 走 `etf_daily.duckdb` |
| `data-check` / `data status` / `data ext` / `data shards` | **否** | DB-only 下全走库；`data sync` 为 no-op |
| 桌面端各页面（数据管理、扩展新鲜度、回测、多因子、K 线、今日复盘、每日总结、虚拟盘） | **否** | 扩展新鲜度/日线新鲜度/夸克卡均 DB 优先；今日复盘自选股用 qrealtime 网络实时 |
| 新数据入库：`rustquant data sync` | **是（仅入库输入）** | 扫描原始 parquet 计算 (size,mtime) 指纹并写分片；需要原始目录存在（临时恢复/下载），完成后可再次归档 |
| 数据采集/更新：`qupstream ext`（龙虎榜/资金流/北向/关注度/可转债估值/条款）、网盘/夸克同步、腾讯日线补齐 | **是（写入侧）** | 采集器产出原始 parquet，再由 `data sync` 入库；DB-only 下桌面「立即同步/立即采集」需要原始目录，未采集部分显示「尚未同步/未采集」 |
| 未入分片库的小数据：`cb_list`（1072 条）、`ext_data/spare_daily` | 说明性信息 | 仅影响 ext 卡片说明文字与备用源新鲜度显示（P2-4）；ETF 日线在独立 `etf_daily.duckdb`（需与主库一同备份） |
| 备份/灾备/迁移 | 原始 parquet 可归档保存 | 删除后唯一真源是 `.cache/db`（92GB，1699 文件）+ `etf_daily.duckdb`（如用 ETF 池）；建议冷备份 |

## 12. 给用户问题「什么时候能去掉依赖？」的答复要点

**代码层面现在就可以（验证基线 `9221c18`，待在 CI 合并出包）**：DB-only 沙箱（数据根只剩 `.db_only`）下 `data-check`、选股、回测、多因子、可转债、walkforward、qpaper 三策略+每日自动任务、快照重建、桌面端 10 个页面全部可用，且与原始文件模式结果逐字节/逐行一致。落地步骤：

1. 原始文件仍在时，以正常模式跑一次**全量** `rustquant data sync`（让 `meta.complete="1"` 写入），随后 `rustquant data status` 应显示 `已最新`；备份 `.cache/db`（含 `etf_daily.duckdb` 若用 ETF 池）。
2. 把 `行情/quant_data_v2` 归档（压缩/移动/冷存）或删除；在数据根（或 `RUSTQUANT_DB` 指向的库目录）放 `.db_only` 标记文件（内容见 §2）。
3. `rustquant data-check` 应显示 `读取路径: 分片数据库（DB 自足 · 无原始文件）` 且 `数据检查完成 ✓`；桌面端数据管理页无红色错误条、证券主表 5963 只。
4. 仍需原始目录的只有「新数据入库/采集」：需要更新行情时把新数据下载/采集回原始目录 → 正常模式 `rustquant data sync` → 再次归档即可；不更新数据则长期零依赖。
5. 合并到 `main` 后由 CI 产出新版 `rustquant.exe / rustquant-desktop.exe / qupstream.exe / duckdb.dll` 并做一次 Windows 冒烟（本次未拿到含 DB-only 的 CI artifact）。

## 13. 证据索引（`rustquant-t93/backtest_results/t93/`）

- `out_dbonly/`（`summary.txt`、`*.log`、`backtest_lowvol.json`/`multifactor.json`/`cb_low.json`/`walkforward.json`）、`out_normal/` 同名；`archive_71cb0d0/`（`71cb0d0` 基线 DB-only 产物，用于证明修复前后对比与结果稳定）。
- `screenshots_dbonly/`、`screenshots_normal/`（各 10 张 PNG + `shots_summary.txt` + 每张 `shot_*.log`）；关键截图另存 `docs/screenshots/t93_dbonly_*.png`、`docs/screenshots/t93_normal_tab02_data*.png`。
- `cargo_test_9221c18.log`、`build_9221c18.log`、`matrix_{dbonly,normal}.log`、`shots_{dbonly,normal}_runner.log`、`run_matrix.sh`、`run_shots.sh`、`env.sh`。
- 沙箱：`sandbox/dbonly_root/.db_only`；库符号链接 `tmpdb/db`、`tmpdb_normal/db`；快照 `tmpdb/snapshots/`、`tmpdb_normal/snapshots/`（大文件未入库，仅保留在本机工作树）。
