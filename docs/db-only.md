# DB-only 模式：分片库作为运行时唯一真源

> 适用基线：`feat/db-only-merge` `9221c18`（合入 t90 `e26d953`+`cfccbf1`+`667a16e`、t91 `0e4060a`+`79071b7`、t92 `c2057d6`）
> 相关文档：`docs/verify-t93.md`（t4 独立验证报告）、`README.md` 要点「DB 优先读取」「DB-only 模式」

## 1. 是什么

t89 把运行时读取路径改成「分片库优先、原始 Parquet 回退」；t90–t92 在此基础上补上 **DB-only（DB 自足）模式**：
分片库（DuckDB 分片 + `meta.duckdb`）成为**运行时唯一真源**，原始 `行情/quant_data_v2`（`stock/`、`reference/`、`index/`、`ext_data/` 等）
可以归档或删除，只需在数据根保留一个极小的 `.db_only` 标记文件即可运行数据体检、回测、选股、滚动验证、多因子/可转债、虚拟资金池与桌面端各数据页。

DB-only 的常规运行态只读分片库；数据更新时夸克网盘同步可把新增/变化文件暂存到数据根，随后 `data sync` 增量入库并立即清掉暂存文件，目录最终仍只有 `.db_only` 与 `manifest.json`（见 §5）。`qupstream ext` 扩展数据采集仍直接写 `ext_data/*.parquet`。

## 2. 如何启用

### 2.1 数据根 `.db_only` 标记（推荐）

在数据根（`<data_root>`，即原 `quant_data_v2` 目录）放一个名为 `.db_only` 的普通文件，内容为 JSON：

```json
{"schema":"rustquant.db_only.v1","raw_version":"v2.20261228.180438","note":"原始 parquet 已归档/删除；分片库（DuckDB）为运行时唯一真源"}
```

- `schema`：固定 `rustquant.db_only.v1`；
- `raw_version`：建议填分片库 `sync_state` 文件的首段（`raw_version|core_sig|synced_at`）或 `meta.duckdb` 的 `meta.raw_version`；可省略，仅作说明；
- `note`：说明文字，可省略。

生成示例（`<db>` 为分片库目录，默认 `<workspace>/.cache/db`，可用 `RUSTQUANT_DB` 覆盖）：

```bash
printf '{"schema":"rustquant.db_only.v1","raw_version":"%s","note":"原始 parquet 已归档；分片库为唯一真源"}\n' \
  "$(cut -d'|' -f1 "<db>/sync_state")" > "<data_root>/.db_only"
```

或直接手写：

```bash
printf '{"schema":"rustquant.db_only.v1","raw_version":"v2.20261228.180438","note":"原始 parquet 已归档/删除；分片库（DuckDB）为运行时唯一真源"}\n' \
  > "<data_root>/.db_only"
```

`qcore::paths` 提供 `DB_ONLY_MARKER`、`db_only_marker_path()`、`is_db_only_root()`、`db_only_marker_content(raw_version)` 生成同格式内容。

### 2.2 其它触发方式

`qdata::Store::is_db_only()`（`crates/qdata/src/lib.rs:310`）在以下任一条件成立时为真：

1. 数据根目录不存在；
2. 数据根下存在 `.db_only` 文件（即 §2.1）；
3. 分片库目录（`Store::db_dir()`，默认 `.cache/db` 或 `RUSTQUANT_DB`）下存在 `.db_only` 文件；
4. `manifest.json` 与 `stock/` 目录均不存在（原始清单与核心目录都被删除时自动判定）。

只要原始文件仍在（`manifest.json` 或 `stock/` 任一存在）且没有 `.db_only` 标记，就仍走原有的「原始文件指纹 → 增量同步」行为，不受影响。

### 2.3 数据根识别（qcore）

- `is_data_root(p)`（`crates/qcore/src/paths.rs:63`）：`(manifest.json 是文件 && stock/ 是目录) || is_db_only_root(p)`。
  因此只有 `.db_only` 的空目录也是合法数据根。
- `resolve_data_root(explicit)` 与 `find_data_root_up()`：参数 `--data-root`、环境变量 `RUSTQUANT_DATA_ROOT`、工作目录/程序目录向上查找时，
  指向仅含 `.db_only` 的目录同样返回 `found=true`；`workspace_root()` 与 `default_db_path()` 不受标记影响。
- `rustquant` CLI 的 `data_root()`（`crates/qcli/src/main.rs:541`）同样接受仅含 `.db_only` 的目录。

## 3. 运行态行为

### 3.1 新鲜度判定（`Db::db_only_fresh`，`crates/qdata/src/db.rs:1160`）

DB-only 下 `is_fresh` / `needs_sync_fast` 不读取任何原始 Parquet，只信任库内 `meta.duckdb`：

| 检查项 | 要求 |
|---|---|
| `schema_version` | 等于 `SCHEMA_VERSION`（当前 `"2"`，`db.rs:25`） |
| `complete` 键 | 全量 `sync()` 成功后才写 `"1"`；`"0"`（同步中/仅部分同步/失败）或其他值**不信任**；**键缺失**仅兼容 t90 之前的旧库（旧库从未写过该键），仍需其余条件全部满足才视为完整。DB-only 下数据根只暂存本次新到的文件，`open_core_readonly` 与桌面端「同步核心数据」在 DB-only 时统一走全量 `sync()`，成功后恢复 `complete="1"`（避免核心增量把完整库永久判成 stale） |
| `raw_version` | 非空，且等于 `Store::manifest_version()` |
| `synced_at` | 非空 |
| `shard_sql_fp` | 已登记且覆盖核心数据集的全部非 master 分片（`core_sql_fp_registered_complete`） |

- `Store::manifest_version()`（`crates/qdata/src/lib.rs:281`）回退顺序：`manifest.json` → `sync_state` 首段 → 库内 `meta.raw_version`；三者都缺失才报错。
- DB-only 下 `data sync`：数据根没有任何新到原始文件时拒绝改动并保留分片库（幂等 no-op，库不存在时报错并提示恢复原始数据或指定正确的 `--db`/`--data-root`）；夸克/备用源写回了暂存文件时只增量重建涉及的分片，不删除未出现在磁盘上的旧分片，成功后写 `complete="1"`。
- `data-check` 在 DB-only 下输出「读取路径: 分片数据库（DB 自足 · 无原始文件）」，且库缺失/不完整时明确报错，而不是静默回退 Parquet。

### 3.2 只读打开与锁重试

- `Db::open_readonly(dir)`：不创建、不初始化、不持有写锁；`open_fresh_readonly(dir, store)`（`db.rs:2520`）在判定新鲜后返回只读连接。
- 只读打开带短退避重试 `FRESH_READONLY_RETRY_DELAYS_MS = [150, 300, 450, 700]` ms（`db.rs:958`），
  被写锁占用时 `open_fresh_readonly` 返回 `None`；桌面端沿用 t89 的 2 秒后台重试提示条。

### 3.3 行情载入与快照（qengine）

`crates/qengine/src/market.rs`：

- 载入顺序不变：二进制快照 → 分片库 → Parquet 直读（`load_impl`）。DB-only 判定 `is_db_only_store(store)`（`:13`）：
  数据根带 `.db_only`，或 `manifest.json` 与 `stock/` 均缺失（数据根不存在也落入后者）。
- 快照 key 的数据版本部分 `snapshot_identity(store, db_path, spare_fp)`（`:21`）只依赖分片库自身（`manifest_version()`、
  `sync_state` 文件或 `Db::read_sync_state(db_path)` 读取的同步指纹，缺失时读 `meta.duckdb`）与备用源指纹 `spare_fingerprint(root)`，
  **不再依赖已删除原始文件的 mtime/size**：原始数据删除后 key 保持稳定，快照失效（删除/损坏/版本变化）后可重建。
- DB-only 下第 2 步直接 `Db::open_readonly(&db_path)` + `load_from_db`，不触发从原始 Parquet 的同步，也不回退 Parquet；
  分片库不可用时返回错误「DB-only 模式：分片库不可用且不回退原始 parquet（…）」。
- t85 备用日线叠加 `apply_spare_overlay`：`ext_data/spare_daily` 缺失时静默跳过（空操作、不报错）；DB-only 下与普通模式读取规律一致。
- `MarketData::load_snapshot_or_db`（`:238`，`allow_parquet=false`）用于滚动验证、多因子/可转债、虚拟资金池、桌面端选股/回测等，
  只从快照/分片库载入，不回退慢速 Parquet 直读。

### 3.4 扩展数据与各页面（qdata::ext / qdesk / qpaper）

- `qdata::ext` 各读取函数 DB 优先、原始 Parquet 回退；DB-only 下不回退原始文件，缺失数据集返回空/缺失占位。
- `scan_ext_freshness(root)`（`crates/qdata/src/ext.rs:452`）签名不变，内部转调 `scan_ext_freshness_for(&Store::new(root))`（`:457`）；
  DB 优先：分片库新鲜时直接从分片表聚合（`cb_valuation`/`cb_terms`/`lhb_detail`/`moneyflow`/`northbound`/`attention_pop`）；
  DB-only 且库缺该数据集时返回占位结果（`latest_date=None`、`note="未采集（分片库无 <dataset> 数据集）"`、`error=None`），不报错；
  `--db` 显式路径用 `scan_ext_freshness_for(store)`。
- 数据管理页「扩展数据源新鲜度」卡片仍调用 `scan_ext_freshness(&root)`，字段与文案兼容；交易日判断 `is_trading_day` 用 `Store::read_calendar()`。
- 夸克网盘卡片（`crates/qdesk/src/pages/quark.rs:630`）：`manifest.json` 缺失时从分片库 `sync_state` / `meta`（`sync_fingerprint`）回退版本与同步时间，不再显示误报缺失。
- 日线新鲜度卡片（`crates/qdesk/src/pages/daily_sync.rs:47`）：本地最新交易日、交易日历改为 DB 优先（`db_local_daily_last`/`db_trade_calendar`/`check_freshness_db_first`），
  DB-only 下不读原始 `stock/1d`，不误报。
- kline / calendar / params / 个股详情 / 选股扫描 / 回测：经 `Store::read_*`、`qdata::ext::read_stock_*` 等 DB 优先接口取数；
  qdesk 源码不再用 `Store::has()` 或 `root.join(...).exists()` 判断原始数据是否可用。
- qpaper：`ExtData::load` 经 `qdata::ext`（`read_fin_quarterly`/`cap_years`/`read_cap_year`/`chip_years`/`read_chip_year`/`read_cb_daily`）DB 优先；
  `screen` 的 `lowvol`/`cb_low` 等经 `MarketData::load_snapshot_or_db` 与 DB 优先扩展数据运行。

## 4. 实测结果

### 4.1 编译与单测

基线 `9221c18` 上：

```
cargo test --release -p qdata -p qcore -p qengine -p qdesk -p qpaper -p qcli
→ 139 passed; 0 failed; 1 ignored
```

（captain 在合并分支 `feat/db-only-merge` 实测；本机工具链为 WSL 原生 cargo 1.101.0 + `_scratch` sysroot。）

### 4.2 DB-only 沙箱（仅 `.db_only` 空目录 + 真实 92G 分片库）

captain 在 `9221c18` 上的运行记录：

- `data-check` **EXIT=0**：读取路径「分片数据库（DB 自足 · 无原始文件）」；
  - 日线 2026：1,333,552 行；证券主表 5,963；ST 2,843；涨跌停 1,333,096；市值 1,320,589；
  - 指数 `000300.SH` 5,340 天；分片 1,699 个 / 93,279.9 MB / 已同步。
- 以下命令全部 `rc=0`：
  - `data ext`（扩展数据源新鲜度，DB 优先聚合）
  - `screen lowvol`
  - `backtest lowvol`（2026H1，收益 -16.06%）
  - `multifactor B_all5`（2025-01..2026-06，收益 +7.34%）
  - `cb` 低价轮动（+8.36%）

> 独立验证（t4，verifier）见 `docs/verify-t93.md`（`origin/feat/t93-verify` @ `e1a1fd8`，基于 `9221c18`）；该报告由 verifier 独立产出，最终数值以该文件为准。
> 上述 4.1/4.2 为 captain 在合并基线 `9221c18` 上的实测记录。

### 4.3 独立验证结论摘要（verifier，`docs/verify-t93.md`）

- 结论 **PASS**（无 P0；1 个 P1 已由 t7 `667a16e` 修复并复验；剩余 P2 中与文档相关的项已在本轮 t5 处理）。
- 沙箱：仅含 `.db_only` 一个文件的数据根（无 `manifest.json`/`stock/`/`ext_data/`/`reference/`，桌面端多次运行后仍只有该文件）
  + 真实 92 GB 分片库符号链接；正常模式对照用真实原始根 + 独立快照/账本目录，不写真实库。
- CLI 矩阵：DB-only 19 项 / 正常模式 18 项全部 EXIT=0；`data-check`、`data ext`、`screen`、`backtest`、`multifactor`、`cb`、
  `walkforward`、`paper create/run/show/list/auto` 均可用。
- 数值一致性：
  - `backtest_lowvol.json`、`multifactor.json`、`cb_low.json` 三份 JSON 在 DB-only 与正常模式（及旧 DB-only 基线 `71cb0d0`）**sha256 完全相同**；
  - `walkforward.json` 结构化 diff 仅 `data_version.data_dir`（数据根路径）不同，所有数值字段一致（与 `71cb0d0` DB-only sha256 相同）；
  - `paper` 各池日志归一化后逐行完全一致（etf3 67 行、b_all5 448 行、cb 447 行等）；
  - `data ext` 六行数值两模式完全相同。
- 快照：清空快照目录后 DB-only 从零重建（screen/backtest/multifactor/walkforward/paper auto），同 key 二次运行直接复用，无原始文件参与。
- 桌面端：DB-only 10 张截图全部成功（回测工作台、选股、数据管理顶部与滚动、虚拟资金池、每日总结、多因子、个股 K 线、今日复盘），
  数据管理页无错误条、证券主表 5,963、分片 1,699 / 91.09 GB；截图见 `docs/screenshots/t93_*.png`。
- 已知限制（不影响选股/回测/虚拟盘）：
  - DB-only 下 `rustquant data ext`「可转债估值」说明少 `cb_list 1072 条`（`cb_list` 未入分片库，正常模式多这一行说明）；
  - DB-only 下日线新鲜度卡片备用源显示「尚未同步」（`ext_data/spare_daily` 未入分片库；正常模式显示 `2026-12-28 · 5652 行`）；
  - DB-only 下夸克卡「生成于」显示 `synced_at` 原始 epoch（`1798510547`），正常模式为格式化时间；仅文案格式。
- 报告 §9 残留依赖清单与本文件 §5 一致：仅 `qdata/src/{ext.rs,lib.rs,db.rs}` 的同步/入库输入侧与 ext 回退分支、
  `qupstream/src/{ext/*,upstream,sync_datahub}.rs` 的采集写入侧、`qrealtime/src/{daily,calendar}.rs` 的实时/补齐源仍读/写原始文件。

## 5. 仍需原始文件的场景

| 场景 | 为什么仍需原始文件 |
|---|---|
| 增量 `data sync`（`rustquant data sync`） | 正常模式扫描原始 Parquet 计算 (size, mtime) 指纹与 `core_source_sig` 并入库；DB-only 下数据根没有新文件时为 no-op，有夸克/备用源暂存的新文件时增量重建对应分片并恢复 `complete="1"` |
| 扩展数据采集 `qupstream ext`（`--what cb/lhb/moneyflow/north/attention/...`） | 采集结果写入 `<data_root>/ext_data/*.parquet`；DB-only 只读运行态不含采集 |
| 夸克网盘自动更新（`qupstream sync-datahub`） | 正常模式下载/替换原始目录文件并写 `manifest.json`；DB-only 下从库内 `source_files` 取已知文件基线（rel 归一化 `quant/` 前缀）只下载新增/变化文件到数据根，随后 `data sync` 增量入库并删除暂存文件，只保留 `.db_only` 与 `manifest.json` |
| 腾讯备用日线（t85 日线卡片） | 拉取后写 `<data_root>/ext_data/spare_daily/daily_YYYYMMDD.parquet` 与 `_meta.json` |
| 新增/更新原始数据后重建分片库 | 正常模式运行 `data sync`；DB-only 下由夸克自动同步暂存新文件后自动触发（DB-only 统一走全量 `sync`，成功才写 `complete=1`） |
| 非 DB-only 模式下的新鲜度校验与回退读取 | 原始文件存在时仍按 `manifest.json`/`core_source_sig` 判新鲜，过期/被锁时回退 Parquet（同 t89 清单） |

DB-only 模式下二进制快照失效后的重建**不再**依赖原始文件：快照 key 只依赖分片库与备用源指纹，直接从分片库重建（t91）。

## 6. 归档/删除原始数据的建议步骤与回滚

### 6.1 建议步骤

1. **先备份**：
   - 保留原始 `行情/quant_data_v2`（或整体归档到备份盘/冷存储）；
   - 给真实分片库（默认 `<workspace>/.cache/db`，约 92 GB）做完整副本，例如 `cp -a .cache/db .cache/db.bak-YYYYMMDD`，或至少确认可整体拷贝恢复。
2. **确认分片库完整**（原始文件仍在时）：以正常模式（原始文件仍在、尚无 `.db_only` 标记）运行一次**全量** `rustquant data sync`，
   让真实库 `meta.complete` 落为 `"1"`（部分 `sync_datasets` 不会写 1；旧库缺该键时 `db_only_fresh` 按 legacy 兼容视为完整，但新库语义更明确），
   再运行 `rustquant data-check` 确认核心数据集已同步、`shard_sql_fp` 覆盖核心分片，并记录 `data-check` 行数基线。
3. **放标记**：在数据根写入 `<data_root>/.db_only`（§2.1）。此时原始文件仍在也可先放标记——标记优先，运行时立即走 DB-only 判定。
4. **验证 DB-only**：用只含 `.db_only` 的空目录（`RUSTQUANT_DATA_ROOT=<空标记目录>`）+ `RUSTQUANT_DB=<库副本>` 先跑一遍：
   - `rustquant data-check`（应 EXIT=0，读取路径显示「分片数据库（DB 自足 · 无原始文件）」）；
   - `rustquant data ext`、`rustquant screen --strategy lowvol`、`rustquant backtest --strategy lowvol --start 2026-01-01 --end 2026-06-30`；
   - `rustquant multifactor --start 2025-01-01 --end 2026-06-30`、`rustquant cb --start 2018-01-04 --end 2026-06-30`；
   - `rustquant paper list`（及虚拟资金池运行）与桌面端数据管理/复盘/个股详情页。
   确认输出与步骤 2 基线一致后再动真实原始目录。
5. **归档/删除原始数据**：确认无误后归档（推荐）或删除原始 Parquet；只保留 `<data_root>/.db_only`（`manifest.json` 可一并归档，
   夸克卡片与 `manifest_version` 会从库内回退）。

### 6.2 回滚

- **原始数据仍在/已归档**：删除 `<data_root>/.db_only` 并恢复原始文件（`manifest.json`、`stock/`、`reference/`、`index/`、`ext_data/` 等）即回到普通模式；
  分片库无需重建，`data-check` 会重新按原始文件指纹判新鲜（如源文件变化则运行 `rustquant data sync` 增量同步）。
- **原始数据已删除**：仅删除 `.db_only` 不够——`manifest.json` 与 `stock/` 均缺失时仍会自动判定 DB-only。
  需从备份恢复原始数据后再删除标记；或直接保留 DB-only 运行。
- **分片库损坏/误删**：用步骤 1 的完整副本恢复 `<workspace>/.cache/db`（或 `RUSTQUANT_DB` 指向的目录）；库与原始文件相互独立，可分别恢复。

## 7. 代码索引

| 位置 | 内容 |
|---|---|
| `crates/qcore/src/paths.rs:18-64` | `.db_only` 标记常量/路径/判定/内容生成，`is_data_root` 接受标记目录 |
| `crates/qcore/src/paths.rs:120` | `resolve_data_root`（参数/环境变量/向上查找均接受标记目录） |
| `crates/qdata/src/lib.rs:281` | `Store::manifest_version`（manifest → sync_state → meta.raw_version） |
| `crates/qdata/src/lib.rs:310` | `Store::is_db_only` |
| `crates/qdata/src/db.rs:25` | `SCHEMA_VERSION = "2"` |
| `crates/qdata/src/db.rs:958` | `FRESH_READONLY_RETRY_DELAYS_MS = [150, 300, 450, 700]` |
| `crates/qdata/src/db.rs:1124` | `needs_sync_fast`（DB-only 转 `db_only_fresh`） |
| `crates/qdata/src/db.rs:1160` | `db_only_fresh`（meta 信任条件 + `complete` 键语义） |
| `crates/qdata/src/db.rs:2520` | `open_fresh_readonly`（只读打开 + 锁重试 + `is_fresh`） |
| `crates/qdata/src/ext.rs:452/457` | `scan_ext_freshness` / `scan_ext_freshness_for`（DB 优先，DB-only 缺失占位） |
| `crates/qengine/src/market.rs:13/21` | `is_db_only_store` / `snapshot_identity` |
| `crates/qengine/src/market.rs:238/247` | `load_snapshot_or_db` / `load_impl`（快照 → DB → Parquet；DB-only 不回退） |
| `crates/qdesk/src/pages/quark.rs:630` | 本地数据版本/时间：manifest 缺失时回退分片库 `sync_state`/`meta` |
| `crates/qdesk/src/pages/daily_sync.rs:47` | 日线新鲜度检查 DB 优先 |
| `crates/qcli/src/main.rs:541/579` | CLI 数据根接受 `.db_only`；`data-check` DB 自足模式输出与报错 |
| `crates/qdesk/src/params.rs:505` | `ensure_data`（滚动验证等使用 `load_snapshot_or_db`，不回退 Parquet） |

## 8. 分钟线按需压缩存储与库体积优化（2026-12-30）

### 8.1 库体积优化

- 旧分片库约 92GB（1699 个 DuckDB 分片），其中 `stock_1m` 1351 个分片 63.9GB、`index_1m` 82 个分片 0.1GB；大量分片存在空闲块。
- 第一步全量重写分片（`_scratch/compact_shards.py`）：91.09GiB → 67.44GiB（-23.65GiB，0 错误）。
- 第二步把分钟线改为按需读取的 ZSTD Parquet（`_scratch/minute_to_parquet.py`，1433 个分片）：
  逐分片 `ATTACH` 旧库 → `COPY ... (FORMAT PARQUET, COMPRESSION ZSTD)` → 校验行数/`min(ts)`/`max(ts)`/`sum(ts)`/`sum(close)`/`sum(volume)`/`sum(amount)` → 原子替换并删除旧 `.duckdb` → 更新 `meta.shards.bytes`。
  实测 1433/1433 成功、0 失败；分钟线 63.9GB → 39.6GB（约 -38%），整库 67.4GiB → 41.3GB（约 40.3GiB，`data status` 显示 41270.4 MB，最大分片 64.5 MB）。
- 运行时读取：`qdata::db::Db::read_minute_rows` 优先读取 `{part}.parquet`（仅打开命中月份的压缩分片，`read_parquet` 谓词下推），迁移前旧 `{part}.duckdb` 仍兼容回退；`qengine::intraday::latest_minute_date` 在 DB 可用时按 `stock_1m` 实际最大交易日返回，避免日线新于分钟线时默认区间落到无分钟数据的日期。

### 8.2 代码索引

| 位置 | 内容 |
|---|---|
| `crates/qdata/src/db.rs:43` | `is_parquet_minute_dataset`（`stock_1m` / `index_1m`） |
| `crates/qdata/src/db.rs:1958` | `build_shard` 对分钟线转 `build_parquet_shard` |
| `crates/qdata/src/db.rs:2015` | `build_parquet_shard`（直接写 ZSTD Parquet，超 100MiB 拆 `__pNN.parquet`） |
| `crates/qdata/src/db.rs:3124` | `read_minute_rows`（Parquet 优先、旧 DuckDB 回退） |
| `crates/qdata/src/db.rs:3175` | `query_minute_rows`（谓词/代码过滤 + `(symbol, ts)` 排序） |
| `crates/qengine/src/intraday.rs:1708` | `latest_minute_date`（DB 实际最大分钟线交易日） |

### 8.3 验证（2026-12-30）

- `rustquant data-check`（DB-only，`RUSTQUANT_DB=rustquant/.cache/db`、`RUSTQUANT_DATA_ROOT=行情/quant_data_v2` 仅含 `.db_only`）：通过；`分片数据库 ... 1699 个分片, 41270.4 MB, 最大分片 64.5 MB, schema v2, 已同步`。
- `rustquant data status`：分片 1699 个，库大小 41270.4 MB，未同步变更 0。
- `rustquant data ext`：6 个扩展数据源新鲜度全部从分片库读取正常。
- `rustquant backtest --strategy momentum --start 2026-01-01 --end 2026-12-28 ...`：正常输出持仓与报告。
- `cargo test -p qdata --release`：26 passed；`cargo test -p qengine --release --lib`：42 passed（1 ignored）。
- `cargo test -p qengine --release real_data_smoke -- --ignored --nocapture`（真实 DB-only 数据、2026-12-15..2026-12-25 分钟级回测 + 2026-12-25 盘中预测）：通过，`signals=90 trades=65`，预测 `universe=60 top=10` 来源均为分钟线。
