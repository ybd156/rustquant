# Level2 逐笔数据落库方案：Parquet (ZSTD) + DuckDB 查询层

> 任务 t74 · 数据源：`行情/A股Level2数据_2026年9-11月/`（59 个交易日、80 个 7z 归档）
> 试点脚本：`D:\Documents\量化学习\_scratch\data-engineer\ingest_level2.py`（仓库外；按团队规则 `rustquant` 仓库内不保留 `.py`）
> 输出目录：`D:\Documents\量化学习\行情\level2_parquet\`（`date=YYYYMMDD/code=XXXXXX/{quote,trade,order}.parquet` + `_manifest/date=YYYYMMDD.json` + `views.sql`）
> 原始 7z 只读解包到临时目录，未修改任何原始文件。

## 1. 结论摘要

- **格式**：Parquet / ZSTD level 19 / 字典编码 / 行组 1,000,000 行；按 `date=YYYYMMDD/code=XXXXXX` 分区；
  canonical 三表 `quote.parquet`（56 列，含 10 档盘口）、`trade.parquet`（8 列）、`order.parquet`（6 列），
  代码/时间/价格/数量全部类型化（int），去掉逐行重复与恒空冗余列（见 §4）。
- **试点（20260901，6 只证券）实际压缩比 0.136**：133.3 MB 原始 CSV → 17.46 MB Parquet（7z `-mx5` 对同一份数据实测 2.20 MB；000001 三 CSV 22.9 MB → 7z mx5 2,201,649 B vs Parquet 3.13 MB，Parquet 比 7z 大约 1.4× 是预期，换来的是**列裁剪 + 谓词下推 + 零解压的 DuckDB 直查**）。
- **全量估算（59 个 CSV 归档，325.6 GB 个 7z）**：原始解压后约 **2,905.6 GB** → Parquet 约 **400 GB**（分类别压缩比 400.0 GB；平均比 395.4 GB），
  **与任务预估 330–400 GB 一致（落在上限）**。
- **磁盘约束**：D 盘当前仅剩 **299.8 GB**，放不下全量 400 GB → 必须外置盘/释放空间，或按月分批（09 月 ~131 GB → 10 月 +120 GB → 11 月 +149 GB，见 §7）。
- **正确性**：9 个证券日（20260901 六只 + 20261102 三只）DuckDB 全量校验 PASS：行数 = manifest = parquet 扫描值、sha256 一致、
  **逐笔成交（非撤单，主时段）数量求和 == 行情最终 `cum_volume`（整数完全相等）**、成交额误差 ≤ 0.5 元（可转债 ×10 口径）、时间戳全部单调。
- **关键数据陷阱（已处理并写入 manifest）**：① 2026-11 股票 CSV 包个别日 行情 成交量/成交额 全 0 → 用 `当日累计` 差分精确重建（已用 `parquet_股票` 包交叉验证）；
  ② 目录后缀不可信（`510050.SZ`/`113042.SZ` 实为沪市）→ 按 `逐笔委托.委托类型` 风格嗅探交易所；
  ③ 可转债成交额 = 价 × 手数 × 10（`amount_factor=10, volume_unit=lot`）；
  ④ 盘后成交（如 510050 20261102 15:05–15:28 共 15 笔 71,500 份）不计入 `cum_volume`，对账须限主时段 ≤ 15:05:00。
- **2026-11 的 `parquet_股票` 包**（21 个归档，143.3 GB）：实测内部仍是 **UTF-8 CSV 文本且列布局完全不同**（行情 75 列 / 时间网格不同 / 价格 ×100 / 逐笔委托 11 列含负值委托编号），
  **仅用于交叉验证，不入库**；2026-11 股票同样用 CSV 包（含 ETF/可转债）+ 成交量修复，避免重复入库。
- **查询层**：DuckDB 直接 `read_parquet('.../date=*/code=*/quote.parquet', hive_partitioning=true)`，`views.sql` 给出 `level2_quote` / `level2_trade` / `level2_order` / `level2_quote_yuan` 视图（§6）。
  ClickHouse（Docker，单机→分布式/冷热分层）对照与迁移路径见 §8。

## 2. 数据源盘点

| 目录 | 归档数 | 大小 | 说明 |
|---|---:|---:|---|
| `2026-09/csv_含ETF与可转债` | 21 | 99.4 GiB | 股票 + ETF + 可转债（每证券 3 个 GBK CSV） |
| `2026-10/csv_含ETF与可转债` | 17 | 90.9 GiB | 同上（10 月交易日 17 天） |
| `2026-11/csv_含ETF与可转债` | 21 | 113.0 GiB | 同上（股票也在其中） |
| `2026-11/parquet_股票` | 21 | 143.3 GiB | 实测内部是 UTF-8 CSV（不同布局），只做交叉验证 |
| **合计** | **80** | **446.5 GiB ≈ 479.5 GB** | 与 `说明.md` 一致；CSV 包合计 325,627,078,892 B（59 归档） |

- 单个归档示例 `20260901.7z` = 5,523,955,917 B；`7z l -slt` 清单：**7,895 个证券目录**，每目录 `行情.csv` / `逐笔成交.csv` / `逐笔委托.csv`（共 23,685 个 CSV）。
- 该日 CSV 解压后 **49.29 GB**（由清单 `Size` 求和）→ 7z 压缩比 **8.92×**（LZMA2:16）。
- 目录命名为 `6 位代码 + .SH/.SZ`，但**后缀不可信**：`510050.SZ`（上证 50ETF）、`113042.SZ`（沪市可转债）实际都是沪市，须按数据内容判定交易所（§5.2）。
- 60/68/9 开头写 `.SH`，其余（含 00/30/5x/1xx 等）一律写 `.SZ`；沪深可转债/ETF 代码段在目录后缀上无法区分。

### 2.1 CSV 包两种微布局（列名相同，语义风格不同）

| | 深市风格（SZ：000/001/002/003/300/301/159/…） | 沪市风格（SH：600/601/603/605/688/510/113/…） |
|---|---|---|
| 逐笔委托 `委托类型` | `'0'` 限价、`'1'` 撤单、`'U'` | `'A'` 新增、`'D'` 撤单、`'S'` 状态 |
| 逐笔委托 `委托代码`（方向） | `'B'` / `'S'` | `'B'`/`'S'`/`'I'`/`'O'`/`'J'`/`'C'` |
| 逐笔成交 `成交代码` | `'0'` 成交、`'C'` 撤单 | 恒为 `'\x00'`（全部为成交） |
| 逐笔成交 `BS标志` | `'B'`/`'S'`/`' '`（撤单行为空格） | `'B'`/`'S'` |
| 逐笔成交 撤单行 | 成交价 = 0、数量 = 原委托量 | 无撤单行 |
| 行情 时间范围 | 09:15:00–15:00:00（含集合竞价快照） | 09:14:02–15:00:14（快照网格约 3s） |

- 逐笔成交 `委托代码` 在两类风格里都是垃圾（SZ 恒 0/空、SH 恒 `'\x00'`）；逐笔委托 `委托编号` 恒 0 → 均丢弃。
- `交易所代码` 列不可用（SZ 为 1，SH 为代码本身）；`成交标志`、`BS标志`（行情里的）、`IOPV`（股票）、`不加权指数`、`品种总数/上涨/下跌/持平品种数` 在样本里恒空或恒 0 → 丢弃。

## 3. 试点实测（20260901 + 20261102）

### 3.1 20260901（6 只：深市主板/沪市主板/科创板/沪市 ETF/沪市可转债/深市 ETF）

| 代码 | 目录 | 交易所(判定) | quote 行/字节 | trade 行/字节 | order 行/字节 | Parquet 合计 | 原始 CSV | 压缩比 | 耗时 |
|---|---|---|---|---:|---:|---:|---:|---:|---:|
| 000001 | 000001.SZ | SZ | 4,824 / 327,591 | 139,848 / 1,624,017 | 152,352 / 1,174,244 | 3,125,852 | 22,896,918 | 0.1365 | 2.88s |
| 600000 | 600000.SH | SH | 4,994 / 299,887 | 101,965 / 1,072,147 | 119,720 / 904,125 | 2,276,159 | 17,650,990 | 0.1290 | 2.05s |
| 688001 | 688001.SH | SH | 4,581 / 332,615 | 23,057 / 319,983 | 45,416 / 388,310 | 1,040,908 | 6,395,397 | 0.1628 | 1.10s |
| 510050 | 510050.SZ | SH | 4,995 / 412,311 | 18,363 / 245,688 | 174,305 / 1,340,612 | 1,998,611 | 14,723,120 | 0.1357 | 1.11s |
| 113042 | 113042.SZ | SH | 4,832 / 354,511 | 29,061 / 411,260 | 90,147 / 739,673 | 1,505,444 | 9,770,123 | 0.1541 | 0.96s |
| 159915 | 159915.SZ | SZ | 4,837 / 579,135 | 393,344 / 4,108,607 | 415,991 / 2,822,540 | 7,510,282 | 56,845,909 | 0.1321 | 5.65s |
| **合计** | | | **29,063 / 2,306,050** | **705,638 / 7,781,702** | **997,931 / 7,369,504** | **17,457,256** | **128,282,457** | **0.1361** | **27.9s（单线程）** |

> 任务描述的「000001.SZ 22.9MB → 1.79MB」是更窄列子集/早期试点的数字；本方案保留 **10 档盘口**（56 列）后为 3.13 MB，属合理增量。同一份 000001 三 CSV 用 7z `-mx5` 重压实测 2,201,649 B（2.20 MB）。

### 3.2 20261102（2026-11 CSV 包，3 只；验证 2026-11 股票布局与成交量修复）

| 代码 | 交易所 | quote 行/字节 | trade 行/字节 | order 行/字节 | Parquet 合计 | 原始 CSV | 压缩比 | 修复标记 |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| 000001 | SZ | 4,829 / 336,543 | 191,811 / 2,141,740 | 206,031 / 1,442,088 | 3,920,371 | 30,349,653 | 0.1292 | `quote_volume_from_cum_diff`, `quote_amount_from_cum_diff` |
| 113042 | SH | 4,915 / 427,125 | 51,526 / 703,366 | 119,100 / 1,054,862 | 2,185,353 | 14,192,590 | 0.1540 | — |
| 510050 | SH | 5,045 / 491,320 | 26,517 / 355,216 | 275,414 / 2,119,733 | 2,966,269 | 23,804,464 | 0.1246 | —（含盘后 15 笔 71,500 份，见 §5.4） |
| **合计** | | **14,789 / 1,254,988** | **269,854 / 3,200,322** | **600,545 / 4,616,683** | **9,071,993** | **68,336,707** | **0.1328** | |

### 3.3 manifest 字段（`_manifest/date=YYYYMMDD.json`）

`date / archive / archive_bytes / generated_at / compression(zstd:19) / row_group_size(1000000) / schema_version=1`；
`entries[code] = {code, source_dir, exchange, exchange_basis, layout:"csv", anomalies[], amount_factor, volume_unit,
sorted{quote,trade,order}, elapsed_s, read_s, write_s,
tables{quote,trade,order: {rows, bytes, sha256, src_bytes, src_sha256}}}`；`totals` 为当日汇总量。
**源文件大小、源 sha256、行数、Parquet 大小、Parquet sha256 全部记录**；增量重复入库按 code 覆盖 entry（幂等）。

## 4. Canonical Schema 与规范化规则

单位约定：**价格 ×1e4 的 int32**（元 = 值 / 10000；例如 11.73 元 → 117300）；**时间 `HHMMSSmmm` int32**（93015123 = 09:30:15.123）；
**数量 int64**（股票/ETF 为 股/份；可转债为 手，1 手 = 10 张，`volume_unit=lot`）；**金额 int64 元**；`trades` 成交笔数 int32。

### 4.1 `quote.parquet`（56 列，来自 行情.csv 67 列）

`time_ms, last_px, volume, amount, trades, high_px, low_px, open_px, prev_close_px,`
`ask_px_1..ask_px_10, ask_vol_1..ask_vol_10, bid_px_1..bid_px_10, bid_vol_1..bid_vol_10,`
`ask_vwap_px, bid_vwap_px, ask_vol_total, bid_vol_total, cum_volume, cum_amount, iopv`

- 原名映射：`时间→time_ms, 成交价→last_px, 成交量→volume, 成交额→amount, 成交笔数→trades, 最高价/最低价/开盘价/前收盘→high/low/open/prev_close_px,
  申卖价N→ask_px_N, 申卖量N→ask_vol_N, 申买价N→bid_px_N, 申买量N→bid_vol_N, 加权平均叫卖价/叫买价→ask/bid_vwap_px, 叫卖总量/叫买总量→ask/bid_vol_total,
  当日累计成交量→cum_volume, 当日成交额→cum_amount, IOPV→iopv`。
- **丢弃 11 列**：`万得代码, 交易所代码, 自然日, 成交标志, BS标志, 不加权指数, 品种总数, 上涨品种数, 下跌品种数, 持平品种数, 尾随空列`。
- 空字段 → 0（pyarrow 显式 int64 读入后 cast）；`time_ms` 等 int32 列安全（最大 16:00:00.000 = 160000000 < 2^31）。

### 4.2 `trade.parquet`（8 列，来自 逐笔成交.csv 12 列）

`time_ms, trade_no, trade_code, bs_flag, price, qty, ask_no, bid_no`

- `成交编号→trade_no, 成交代码→trade_code, BS标志→bs_flag, 成交价格→price, 成交数量→qty, 叫卖序号→ask_no, 叫买序号→bid_no`。
- 丢弃 5 列：`万得代码, 交易所代码, 自然日, 委托代码, 尾随空列`。
- 字符串清理：`\x00` → 空串；首尾空白 trim（`' '` → `''`）。因此 SH 的 `trade_code` = `''`（全部为成交），SZ 为 `'0'`（成交）/`'C'`（撤单）；
  SZ 撤单行 `bs_flag` = `''`（原为空格），`price` = 0。
- 序号类字段（`ask_no/bid_no`）空值读为 **0**（不是 NULL；如 159915 撤单 `'C'` 行 141,616 条 `ask_no=0`）。

### 4.3 `order.parquet`（6 列，来自 逐笔委托.csv 10 列）

`time_ms, order_no, order_type, side, price, qty`

- `交易所委托号→order_no, 委托类型→order_type, 委托代码→side, 委托价格→price, 委托数量→qty`。
- 丢弃 5 列：`万得代码, 交易所代码, 自然日, 委托编号（恒 0）, 尾随空列`。

### 4.4 分区与文件布局

```
level2_parquet/
  views.sql
  _manifest/date=YYYYMMDD.json
  date=20260901/code=000001/quote.parquet | trade.parquet | order.parquet
  ...
```
- 分区键即目录名（hive）：`date`（YYYYMMDD，读入为 BIGINT）、`code`（6 位，VARCHAR）。
- 不建议按 `code` 再嵌套多级前缀：单层 `date/code` 在 DuckDB 上分区裁剪简单直接（`WHERE date_int = ? AND code = ?`）。

## 5. 数据质量陷阱与处理（实测证据）

### 5.1 2026-11 CSV 包：股票 行情 成交量/成交额 个别日全 0 → `当日累计` 差分重建

- 现象：`20261102` 的 `000001.SZ` 行情 4,829 行中 `成交量`/`成交额` **全为 0**，而 `当日累计成交量`/`当日成交额` 正常；
  `000001.SZ` 全 59 个 CSV 交易日扫描：坏日 = `['20261102', '20261123']`，其余 57 日正常；同日 `600000`/`688001` 等股票同样全 0（ETF/可转债不受影响）。
- 交叉验证（用 `parquet_股票` 包 20261102 的 000001，UTF-8 布局）：
  - CSV `diff(当日累计成交量)` 全行求和 = **159,436,145** == stk11 `成交总量` 最大值 159,436,145；
  - 4,829 个共同时刻上 `cum_volume` **全部相等（4829/4829）**；15:00:00 行 diff = 989,596 == stk11 该分钟成交量 989,596；
  - CSV 正常日（20260901 的 000001/600000/510050/159915）上 `成交量 == diff(当日累计成交量)`、`成交额 == diff(当日成交额)` **逐行精确成立** → 差分重建是**精确整数重建**，无舍入。
- 处理：`repair_quote_volume()` —— `volume.max()==0 且 cum_volume.max()>0` 时 `volume = diff(cum_volume, prepend=0)`（负差截 0 防御），`amount` 同理；manifest 写 `anomalies: ["quote_volume_from_cum_diff","quote_amount_from_cum_diff"]`。
- 其它列（`trades`、盘口、`cum_*`、`last_px`）在坏日正常，未动。

### 5.2 交易所判定：目录后缀不可信 → 逐笔委托 `委托类型` 风格嗅探

- `510050.SZ`（沪市 ETF）、`113042.SZ`（沪市转债）目录后缀错误；数据本身是沪市风格（`委托类型` = A/D/S）。
- `detect_exchange()`：读 `逐笔委托.csv` 的 `委托类型` 去重值——含 `A/D/S` 且不含 `0/1/U` → **SH**；含 `0/1/U` 且不含 `A/D/S` → **SZ**；
  读不到时兜底：`4/8/92` 开头 → BJ，其余按 6/5/9/11/12/13/15/18/19/20/24/27 前缀 → SH，否则 SZ。`exchange_basis` 记 `order_type_style` / `prefix_fallback`。
- 实测 6 只试点与 3 只 20261102 全部 `order_type_style` 判定成功。模糊前缀实测（逐笔委托 `委托类型`）：`204001/019536/018003/120303/132024/152268/184014/235882/240630/271064/110075` → SH（A/D/S 或仅 S）；`123071/127055/201872` → SZ（0/1/U）。

### 5.3 可转债成交额口径（×10）：`volume_unit=lot, amount_factor=10`

- `113042` 20260901：逐笔成交 `sum(price×qty)` = 409,085,826,310（×1e4 口径）→ /1e4 = 40,908,582.6 元，而 `cum_amount` = 409,085,826 元 → **正好 10 倍**（`amount_factor = cum_amount / (sum(price×qty)/1e4) = 10.0`）。
  首行验算：`last_px=1173190`（117.319 元/张）× `volume=22` 手 × 10 = 25,810 元 == 行情 `amount=25810`。→ **沪市可转债 成交数量单位是 手（1 手 = 10 张）**，成交额 = 价 × 手数 × 10。
- 股票/ETF：`amount_factor ≈ 1.0`（如 000001 `amt_diff=-0.14 元`、159915 `-0.35 元`、510050 `+0.19 元`、600000 `-0.35 元`、688001 `-0.21 元`，均为整型价×量四舍五入到分的 ±0.5 元内）。
- 处理：**数值不改**（保持源单位：手 / 元），manifest 记 `amount_factor` 与 `volume_unit`（`lot` / `share`），下游按 `volume_unit` 换算。

### 5.4 盘前/盘后快照与盘后成交（不计入 `cum_volume`）

- 20261102 `113042`：行情首行 `08:35:06.311`（全 0 快照），末行 `15:05:00.315`；20261102 `510050`：`08:45:20` 全 0 快照 + **15:05–15:30:20 共 52 行快照**；逐笔成交另有 **15 笔**（15:05:00.020–15:28:47.090，合计 71,500 份）盘后成交，
  `cum_volume` 停在 903,831,500 = 主时段（≤15:05:00）非撤单成交量之和（903,831,500）——盘后 15 笔**不计入**。
- 处理：**原始行全部保留不裁剪**；`verify` 对账时主时段取 `time_ms <= 150500000`，盘后行/时段外快照只统计（`after_hours=15 tr/71500 qty`、`off_hours_quote=52`）不判错；真正非法时间（< 08:00 或 > 16:00）才判 FAIL。
- 20260901 六只证券 `after_hours=0`，`off_hours_quote` 各 0–1（09:14:02 集合竞价快照被 09:15 阈值算作时段外，属正常）。

### 5.5 2026-11 `parquet_股票` 包：不入库（仅交叉验证）

- 实测内部为 **UTF-8 CSV**（非真 parquet），布局与 CSV 包不同：
  - `行情快照` 75 列（`交易所代码, 自然日, 时间, 成交价, 成交量, 成交额, 申卖价1..10, … 委卖笔数1..10, 委买笔数1..10, 未成交委买总量, 未成交委卖总量, 成交总量, 成交总金额, 间隔内成交笔数, 累计成交笔数, 卖方加权平均委卖价, 买方加权平均委买价, 快照间隔`），
    时间 `91300000..150400000`（与 CSV 包网格不同），成交价 ×100（最大 1174 = 11.74 元），成交额/加权价 float，委卖/委买笔数恒 0；
    `成交总量`/`累计成交笔数` == CSV 包 `cum_volume`/`trades` 终值（159,436,145 / 154,191）；
  - `逐笔成交` 11 列（`交易所代码, 自然日, 时间, 成交编号, 叫买序号, 叫卖序号, 成交价格, 成交数量, 方向, 行情频道号, 流水号`），价格 ×100，数量 float，`方向 ∈ {-11,-1,0,1}`；
  - `逐笔委托` 11 列（`… 订单时间, 交易所委托号, 委托编号, 委托类型, 委托价格, 委托数量, 前成交价格, 行情频道号, 流水号`），`委托编号 ∈ [-99,-9]`，`委托类型 ∈ [-11,13]`（整数编码），`行情频道号=2012`；另有 `逐笔委托原始` 10 列。
- 结论：统一入 CSV 包（2026-11 股票同样在 `csv_含ETF与可转债` 内），`parquet_股票` 只用于 §5.1 交叉验证 → **零重复入库**。

### 5.6 其它观察

- 时间范围（主时段）：000001 09:15:00–15:00:00（集合竞价 09:15–09:30 有 62 行快照）；600000 09:14:02–15:00:02；510050 09:14:02–15:00:14；688001 09:14:00–15:00:03；113042 09:15:01–15:00:01；159915 09:15:00–15:00:30。
- 逐笔委托最早 09:15（沪市集合竞价 A 单），深市 09:25 起；`time_ms` 全部单调不减（`sorted` 三项均 True，9 个证券日全部通过）。
- 逐笔成交撤单行：SZ `trade_code='C'`、`price=0`、`qty=原委托量`、`bs_flag=''`；`trade_no` 连续编号；SH 无撤单行（全部成交）。

## 6. DuckDB 查询层

`views.sql`（脚本 `views` 子命令生成，随输出目录保存）：

```sql
CREATE OR REPLACE VIEW level2_quote AS
SELECT * EXCLUDE ("date"),
       CAST("date" AS INTEGER) AS date_int,
       CAST(strptime(CAST("date" AS VARCHAR), '%Y%m%d') AS DATE) AS trade_date
FROM read_parquet('.../level2_parquet/date=*/code=*/quote.parquet', hive_partitioning = true, union_by_name = true);
-- level2_trade / level2_order 同构；另附 level2_quote_yuan（价格/10000 的元口径视图）
```

用法示例：

```sql
-- 单证券单日逐笔成交（分区裁剪：只看 date=20260901/code=000001 一个文件）
SELECT time_ms, price/10000.0 AS px, qty, trade_code, bs_flag
FROM level2_trade WHERE date_int = 20260901 AND code = '000001' LIMIT 20;

-- 某日全部证券 1 分钟成交额（行组 + min/max 统计下推）
SELECT code, time_ms/100000 AS hhmm, SUM(price * qty / 10000.0) AS amt_yuan
FROM level2_trade WHERE date_int = 20260901 GROUP BY 1, 2 ORDER BY amt_yuan DESC LIMIT 20;

-- 某证券某日 10 档盘口时间序列
SELECT time_ms, last_px/10000.0, ask_px_1/10000.0, ask_vol_1, bid_px_1/10000.0, bid_vol_1
FROM level2_quote WHERE date_int = 20260901 AND code = '000001' ORDER BY time_ms;
```

- DuckDB 对 `date=*/code=*/…parquet` 的通配扫描具备 hive 分区裁剪 + 行组 min/max 跳过；单证券单日只读 3 个小文件（KB–MB 级），适合回测逐笔重放。
- 读取口径：`volume_unit=share` → 股/份；`volume_unit=lot`（债券）→ 手（×10 张，成交额 ×10 口径见 §5.3）。

## 7. 体积 / 耗时估算

| 指标 | 数值 | 依据 |
|---|---:|---|
| 试点压缩比（20260901 六只） | **0.1361** | 17.46 MB / 128.28 MB |
| 分类别压缩比 | stock 0.1372 / fund 0.1329 / bond 0.1541 | 000001,600000,688001 / 510050,159915 / 113042 |
| 20260901 解压原始字节 | 49.29 GB | 清单 Size 求和 |
| 20260901 估算 Parquet | **6.79 GB**（分类别）/ 6.71 GB（平均比） | 49.29 GB × 压缩比 |
| 59 个 CSV 归档（325.6 GB 个 7z） | 原始 ≈ **2,905.6 GB** → Parquet ≈ **400.0 GB**（分类别）/ 395.4 GB（平均） | 325.6 GB × 8.923（当日 raw/7z 比） |
| 单日耗时（jobs=3） | 8.1s / 6 只 × 133 MB → 推算 **~50 分钟/日**（7,895 只，49.3 GB） | 线性外推，实际受磁盘 I/O 影响 |
| 全量 59 日耗时（jobs=3） | 约 **49 小时**（单线程约 3h/日 → 约 7 天） | 外推；建议 jobs=3–4 |
| 磁盘余量（D:） | **299.8 GB 可用**（Used 1,426 GB） | 放不下全量 400 GB |

**按月分批**（用 59 归档字节占比折算，便于分盘/分阶段）：2026-09（21 日）≈ 131 GB、2026-10（17 日）≈ 120 GB、2026-11（21 日，仅 CSV 包）≈ 149 GB。
建议：① 外置盘（≥ 600 GB 余量）或清出空间后全量；② 或先入 2026-09（131 GB）做研究，再按月追加；③ 逐日 `ingest` + `verify` 流水线，失败只重跑当日。

## 8. ClickHouse 方案对照与迁移路径

### 8.1 对照

| 维度 | 当前：Parquet(ZSTD) + DuckDB 直查 | ClickHouse（Docker 单机） | ClickHouse 分布式 + 冷热分层 |
|---|---|---|---|
| 部署/运维 | 0 服务、0 运维；文件即数据 | 1 容器（`clickhouse/clickhouse-server`），需端口/磁盘/内存配置 | Keeper/ZK + N shard × 2 replica + 冷存储（S3/MinIO 或 JBOD） |
| 体积 | ~400 GB（与 7z 原件 325.6 GB 同量级） | 预计相近或略小（Delta/ZSTD 编码，未实测） | 热层 SSD（近 20–30 日 ~130–200 GB）+ 冷层对象存储全量 |
| 查询 | 单文件/分区扫描极快（回测友好）；高并发多查询争内存 | 列存 + 主键排序（`ORDER BY (code, date_int, time_ms)`）+ 跳数索引，亚秒级聚合；多查询并发好 | 跨 shard 并行；适合多用户/在线面板 |
| 写入 | 每日批处理写文件（原子 rename + manifest），无锁 | `INSERT INTO … SELECT FROM file('…parquet')` 或 `clickhouse-client --query "INSERT … FORMAT Parquet"`；MergeTree 后台合并 | 分布式表 + 分片键 `cityHash64(code)` |
| 成熟度/复杂度 | 低（DuckDB 单文件，qdata 已在用） | 中（需导入/维护，DuckDB 仍可继续读 Parquet 做底层） | 高（运维成本，建议数据量/并发需要时再上） |
| 适用 | 研究/回测/离线分析（当前阶段） | 单机在线查询、多用户面板、频繁聚合 | 生产级数据服务、多节点/多用户/容灾 |

### 8.2 迁移路径（Parquet 为冷层/湖，CH 为热查询层）

1. **Parquet 保持唯一数据源**（本方案输出），ClickHouse 只做查询加速层，可随时重建。
2. Docker 单机跑 `clickhouse/clickhouse-server`（挂载数据目录到外置盘），建库表：
   ```sql
   CREATE TABLE level2.trade (
     date_int UInt32, code LowCardinality(String), time_ms UInt32,
     trade_no UInt64, trade_code LowCardinality(String), bs_flag LowCardinality(String),
     price Int32, qty Int64, ask_no Int64, bid_no Int64
   ) ENGINE = MergeTree
   PARTITION BY toYYYYMM(toDate(toString(date_int), 'YYYYMMDD'))
   ORDER BY (code, date_int, time_ms, trade_no);
   -- quote / order 同构（order: ORDER BY (code, date_int, time_ms, order_no)）
   ```
3. 导入：按日 `INSERT INTO level2.trade SELECT … FROM file('…/date=20260901/code=*/trade.parquet')`（或 `clickhouse-local` / `clickhouse-client --query "INSERT … FORMAT Parquet"`）；
   增量按日追加，重复日先 `ALTER TABLE … DROP PARTITION` 再导入（幂等）。
4. 查询接入：`qdata` 增加 `level2` 数据源，走 CH HTTP 接口（`http://localhost:8123/?query=…`）或 `clickhouse` crate；DuckDB 直查 Parquet 保留给回测。
5. 冷热分层（数据 > 1 年或查询并发上来后）：热层本地 SSD 保留近 20–30 日；冷层 `ALTER TABLE … MOVE PARTITION … TO DISK 'cold'`（S3/MinIO）或继续 Parquet 对象存储 + `clickhouse-local` 临时查询；
   多节点再上 2 shard × 2 replica（`Distributed` 表，分片键 `cityHash64(code)`）。
6. **建议**：现阶段先不做 ClickHouse —— 400 GB 单机 Parquet + DuckDB 已满足回测/研究；当出现「多用户并发查询」「秒级在线聚合」需求时按上面的路径 1–4 步上线单机 CH。

## 9. 复现

```powershell
$py = "C:\Users\Z\.dsh\dsh-runtimes\dsh-primary-runtime\dependencies\python\python.exe"
$env:PYTHONIOENCODING='utf-8'
$s  = "D:\Documents\量化学习\_scratch\data-engineer\ingest_level2.py"
$out= "D:\Documents\量化学习\行情\level2_parquet"
$csv= "D:\Documents\量化学习\行情\A股Level2数据_2026年9-11月\2026-09\csv_含ETF与可转债\20260901.7z"

& $py $s --out $out ingest --archive $csv --codes "000001.SZ,600000.SH,688001.SH,510050.SZ,113042.SZ,159915.SZ" --jobs 3
& $py $s --out $out verify --date 20260901
& $py $s --out $out verify --date 20261102
& $py $s --out $out estimate --listing "D:\Documents\量化学习\行情\level2_work\20260901_list.txt" --date 20260901 --archive-bytes 5523951917 --full-7z-bytes 325627078892
```

- 子命令：`list`（列 7z 内容）/ `ingest`（抽取→解析→规范化→写 Parquet→更新 manifest）/ `views`（重生成视图 SQL）/ `verify`（DuckDB+manifest 对账）/ `estimate`（试点压缩比外推全量）。
- 依赖：Python 3 + `pyarrow` + `duckdb`（脚本用 `pyarrow.csv` GBK 读入 + `pyarrow.parquet` ZSTD 写出；`verify/estimate` 用 duckdb；`7z` 位于 `C:\ProgramData\chocolatey\bin\7z.exe`，可用 `SEVENZIP` 环境变量覆盖）。
- `ingest` 参数：`--codes`（目录名或 6 位代码，逗号分隔）、`--date`（默认取归档名 8 位日期）、`--level`（zstd 级别，默认 19）、`--row-group`（默认 1,000,000）、`--jobs`（默认 1）、`--keep-tmp`。
- `ingest` 只读解包到系统临时目录（`%TEMP%\l2_ingest_*`），结束即删；输出目录可用 `--out` 指定（默认 `行情/level2_parquet`）。

### 9.1 verify 实测输出（全部 PASS）

```
20260901: 000001 PASS trade(非C,主时段)=152316453 cum_vol=152316453 amt_factor=1.000 amt_diff=-0.14
          113042 PASS 347200==347200 amt_factor=10.000 amt_diff=+0.31
          159915 PASS 1208862590==1208862590 amt_factor=1.000 amt_diff=-0.35
          510050 PASS 458522705==458522705 amt_factor=1.000 amt_diff=+0.19  (off_hours_quote=1)
          600000 PASS 102669612==102669612 amt_factor=1.000 amt_diff=-0.35  (off_hours_quote=1)
          688001 PASS 7097364==7097364 amt_factor=1.000 amt_diff=-0.21   (off_hours_quote=1)
20261102: 000001 PASS 159436145==159436145 (anomalies 修复) amt_diff=-0.04
          113042 PASS 1433726==1433726 amt_factor=10.000 amt_diff=+0.06 (off_hours_quote=2)
          510050 PASS 903831500==903831500 amt_factor=1.000 amt_diff=+0.44 after_hours=15 tr/71500 qty off_hours_quote=52
OVERALL PASS (两日)
```
校验项：① 文件 bytes/sha256 == manifest；② DuckDB 扫描行数 == manifest rows；③ 价格/数量非负、时间在 08:00–16:00 内；④ 主时段逐笔成交（非撤单）数量之和 == `cum_volume`（整数相等）；⑤ 成交额（含可转债 ×10 口径）误差 ≤ 0.5 元；⑥ `sorted` 全部 True。

## 10. 风险与建议

1. **磁盘**：全量 400 GB > D 盘剩余 299.8 GB。优先外置盘/清空间，或按月分批（§7）。
2. **修复依赖**：2026-11 股票 CSV 包的成交量/成交额修复只在 `000001` 20261102 与 `parquet_股票` 包做了逐时刻交叉验证（4829/4829 一致 + 终值一致）；其余股票/20261123 无第二数据源，但判据是「整列全 0 且 `cum_volume` 正常」时按 `diff(cum)` 重建——正常日逐行精确成立（4 只证券 19,650 行验证），可放心；manifest 有 `anomalies` 可审计。
3. **盘后成交**：`level2_trade` 含盘后行（>15:05:00），做「日成交量」对账或日内因子时注意 `time_ms <= 150500000` 或按 `trade_code <> 'C'` 过滤，且别把盘后笔数计入主时段。
4. **债券单位**：`volume_unit=lot` 的证券（可转债）数量为手、成交额为 `价×量×10`，下游务必按 manifest 的 `amount_factor/volume_unit` 处理，不要统一当「股」。
5. **交易所**：一律以 manifest 的 `exchange`/`exchange_basis` 为准，勿用目录后缀。
6. **数据许可/合规**：原始 Level2 行情包仅本地研究使用，勿外传/二次分发。
7. **建议下一步**：① 扩容后按月全量 ingest + 逐日 verify；② `qdata` 增加 Level2 查询入口（DuckDB 视图或按 code/date 的 parquet 读取）；③ 研究侧先用 20260901 试点做微观结构探针（订单流不平衡、大单、撤单率、封单），再决定是否全量。

## 11. 交付物清单

| 路径 | 内容 |
|---|---|
| `rustquant/docs/level2-storage.md`（本文件） | 方案 + 实测数字 + schema + 异常处置 + 估算 + ClickHouse 对照 + 复现 |
| `D:\Documents\量化学习\_scratch\data-engineer\ingest_level2.py` | 可复现脚本（仓库外，按规则不放入 rustquant） |
| `D:\Documents\量化学习\行情\level2_parquet\` | 试点数据：20260901 六只 + 20261102 三只（27 个 parquet / 25.3 MB）+ `_manifest/` + `views.sql` |
| `D:\Documents\量化学习\行情\level2_work\20260901_list.txt` | 20260901 归档 7z 清单（estimate 输入） |
