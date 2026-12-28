# t43 — P0 数据补采：可转债估值 + 龙虎榜

PR: https://github.com/ybd156/rustquant/pull/4 （feat/t43-p0-ext-data @ ae8fe62，CI run 52216755970 success，已合入 main adac85e）

## 1. 可转债（`ext_data/cb/`）
- 采集：`python ../_scratch/research/upstream_sync_ext.py --what cb [--since YYYY-MM-DD] [--until YYYY-MM-DD]`
  - 东财 `RPTA_WEB_KZZ_LS`（date-only 过滤，`sortColumns=date,zcode`，pageSize=8000）：`SWAPVALUE`→`conv_value`（转股价值），`SWAPOR`→`premium`（溢价率 %），`FCLOSE`→参考价。
  - `RPT_BOND_CB_LIST`：刷新 `cb_list.parquet` 全量字段；`TRANSFER_PRICE`（当前转股价）由面板最新 `transfer_price` 回写。
  - 口径：`transfer_price = ROUND(100 * stock_close / conv_value, 4)`（`stock_close` 为面板已有正股价）；`dual_low = ROUND(close + premium, 4)`。
  - 注意：`RPT_BOND_CB_LIST.TRANSFER_VALUE` 实测等于 `INITIAL_TRANSFER_PRICE`（初始转股价，下修债不更新），不用于当前转股价。
  - 默认增量：面板 `conv_value` 最新日 − 10 天；一次 `--since` 指定日期区间重抓（幂等）。
- 落盘结果（`行情/quant_data_v2/ext_data/cb/`，旧文件备份于 `行情/_t43_backup/`）：
  - 拉到 KZZ_LS 2025-12-01..2026-12-28 共 108,788 行（14 页），过滤停牌全空行后写入 JSONL 行。
  - `cb_daily_panel.parquet`：总 805,203 行不变；`conv_value` / `premium` / `transfer_price` / `dual_low` **各 86,708 行非空**，覆盖 2025-12-01..2026-12-25，475 只转债。
  - `cb_list.parquet`：1,072 行，`TRANSFER_PRICE` 475 行非空。
  - 样例（113052 兴业转债 2026-12-25）：close 110.702 / stock_close 19.89 / conv_value 98.8077 / premium 12.0378 / transfer_price 20.13 / dual_low 122.7398。
  - 未匹配：KZZ_LS 中约 2 万行属于面板与 cb_list 不含的 71 只新债/EB（137xxx/117xxx/810xxx 等），未纳入。

## 2. 龙虎榜（`ext_data/lhb/`）
- 采集：`python ../_scratch/research/upstream_sync_ext.py --what lhb [--since YYYY-MM-DD] [--until YYYY-MM-DD]`
  - `RPT_DAILYBILLBOARD_DETAILSNEW` → `lhb_detail_{YYYY}.parquet`（26 列白名单，主键 TRADE_ID）
  - `RPT_ORGANIZATION_TRADE_DETAILS` → `lhb_org_{YYYY}.parquet`（19 列，键 TRADE_DATE+SECURITY_CODE+EXPLANATION）
  - `RPT_BILLBOARD_DAILYDETAILSBUY` + `...SELL` → `lhb_seat_{YYYY}.parquet`（16 列，含 `direction`=buy/sell）
  - **未来函数剔除**：白名单外一律不落盘（原始表含 `D1..D30_CLOSE_ADJCHRATE`、`RISE_PROBABILITY_3DAY`、`TOTAL_*_3DAY` 等）；脚本模块加载时硬断言列名不含 `ADJCHRATE`/`RISE_PROBABILITY`/`3DAY`。
  - 按年 JSONL→Parquet→与已有文件按 key 去重合并（新抓优先），原子替换。
- 落盘结果（2025-12-01..2026-12-25）：
  - `lhb_detail`：21,981 行（2025: 1,781；2026: 20,200），TRADE_ID 唯一，3,745 只/261 交易日；列中无任何未来函数字段。
  - `lhb_org`：13,034 行（2025: 1,039；2026: 11,995），3,010 只。
  - `lhb_seat`：219,582 行（buy 109,811 / sell 109,771；2025: 17,796；2026: 201,786）。

## 3. qdata 接入（`crates/qdata/src/db.rs`）
- `Ds` 新增：`CbValuation`（→ shard `cb_valuation`，源 `ext_data/cb/cb_daily_panel.parquet`）、`LhbDetail`/`LhbOrg`/`LhbSeat`（源 `ext_data/lhb/lhb_{detail,org,seat}_{YYYY}.parquet` → shard `lhb_*__{YYYY}`）。
- `collect_source_files` 加 cb 面板与 lhb 按年路径规则（`parse_lhb_shard_name` 纯函数 + 单测）；`shard_sql` 直通 `SELECT *`；`CORE_DATASETS` 不含新数据集（仅全量 `data sync` 构建）。

## 4. 验证
- CI：https://github.com/ybd156/rustquant/actions/runs/52216755970 Build & Test (Windows) success（commit ae8fe62）。
- 用 CI artifact（`rustquant.exe` + `duckdb.dll`）在隔离数据根 `行情/_t43_dbcheck`（manifest.json + stock/ + reference/securities_master.parquet + 新 ext_data）跑：
  - `rustquant.exe data sync --data-root 行情/_t43_dbcheck --db 行情/_t43_dbcheck/db` → 重建 97 分片，73.6s，0 错误（含 news 源，因 news 根为共享路径）。
  - `rustquant.exe data status` → `源文件 98 个，未同步变更 0 个 → 已最新`；行数：`cb_valuation 805,203`、`lhb_detail 21,981`、`lhb_org 13,034`、`lhb_seat 219,582`。
- 原始日志：`backtest_results/t43/cb_fetch.log`、`backtest_results/t43/lhb_fetch.log`。

## 5. 后续
- 共享真数据根 `行情/quant_data_v2` 的分片库尚未重建新 4 个 Ds：合入后执行 `rustquant data sync`（或等 t48 每日自动更新）即可生成 `cb_valuation`/`lhb_*` 分片。
- 龙虎榜历史目前只抓 2025-12-01 起 13 个月；如需 2014 起全历史：`--what lhb --since 2014-11-17`（约 30–40 分钟）。
- t44 的 moneyflow/northbound/attention 数据集（Ds 与采集已在其分支）将在其 rebase 后并入同一 `db.rs` / 扩展采集脚本（仓库外 `_scratch/research/upstream_sync_ext.py`）。
