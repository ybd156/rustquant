# 可转债条款风险数据源探测报告（t55）

> 探测时间：2026-12-28 12:5x–13:2x（北京时间）；探测方式：Python urllib 直连（无登录、无 API Key）。
> 目标：为 t45 双低/低价策略的「强赎 / 下修 / 回售 / 到期」排除规则提供条款数据，落 `ext_data/cb/`，不含未来函数。

## 0. 结论摘要

| 数据 | 主源 | 备用/补充 | 结论 |
|---|---|---|---|
| 强赎触发价 / 已公告强赎状态 / 强赎计数 / 最后交易日 | 集思录 `redeem_list`（308 只，当前快照） | 东财 `RPT_BOND_CB_LIST` 的 `SH` 系列字段（公告日/执行日/赎回价，含 764 只已退市债） | 可用，字段齐全 |
| 下修（触发价/底价/待股东大会）+ 历史下修记录 | 集思录 `adjust_list` + `adj_logs`（91 只 149 条历史记录） | 东财列表无下修字段 | 可用；「董事会提议日」无免费源 → 以股东大会日/生效日为界 |
| 回售（触发价/回售价/回售期/执行） | 集思录 `huishou_list` | 东财 `RPT_BOND_CB_LIST` 的 `HS` 系列字段（公告日/回售期/回售价，307 只） | 可用 |
| 到期日 | 集思录 `maturity_dt`（308 只，合同到期日） | 东财 `EXPIRE_DATE`/`CEASE_DATE` | 东财 `EXPIRE_DATE` 对已强赎债是赎回退市日，**不能当合同到期日** |
| 剩余规模 | 集思录 `curr_iss_amt`（亿元，308 只快照） | 东财只有发行规模 `ACTUAL_ISSUE_SCALE` | 可用（仅快照） |
| 公告日（强赎/回售） | 东财 `NOTICE_DATE_SH` / `NOTICE_DATE_HS` | — | 可用（历史覆盖 2008 起） |
| 东财公告列表 API | — | — | **不可用**：`np-anotice-stock` 忽略 `stock_list`，返回全市场公告 |
| `RPTA_WEB_KZZ_LS`（日频估值） | — | 已被 `cb_daily_panel` 使用 | **不含公告日/条款字段**，只含日频估值（SWAPVALUE/SWAPOR/PUREBONDVALUE 等） |

## 1. 东财 `RPT_BOND_CB_LIST`（datacenter，token 同 upstream_sync_ext.py）

- 全量 1072 行（已含 764 只已退市债），一页 500 翻 3 页；单只过滤 `filter=(SECURITY_CODE="113643")` 可用。
- 72 个字段，与条款相关的非空计数（1072 行）：
  - `NOTICE_DATE_SH` 829（赎回公告日，2008-02-27 起）、`EXECUTE_START_DATESH` 735（赎回日/最后交易日）、`EXECUTE_PRICE_SH` 737（赎回价）、`EXECUTE_REASON_SH` 829（4=596，5=141，6=92）、`RECORD_DATE_SH` 732（赎回登记日）
  - `NOTICE_DATE_HS` 307（回售公告日，2008-09-24 起）、`EXECUTE_START_DATEHS` 307、`EXECUTE_END_DATE` 307（回售期止）、`EXECUTE_PRICE_HS` 307、`EXECUTE_REASON_HS` 307（3=187，1=119，7=1）
  - `DELIST_DATE` 764、`EXPIRE_DATE` 1072、`CEASE_DATE` 1072、`LISTING_DATE` 1067、`INITIAL_TRANSFER_PRICE` 1057、`TRANSFER_START_DATE` 1057、`TRANSFER_END_DATE` 1057、`ACTUAL_ISSUE_SCALE` 1072（亿元，发行规模）、`RATING` 1070
  - `TRANSFER_PRICE` / `REDEEM_TRIG_PRICE` / `RESALE_TRIG_PRICE` 全空（0 行非空）
- 语义判定（交叉验证集思录）：
  - **`SH` 列 = 赎回（shu hui）事件，`HS` 列 = 回售（hui shou）事件，不是「沪/深」**。例：113643 风语转债（沪市）`SH` 理由 4 / 公告 2026-12-16 / 价 101.6219 = 集思录 `real_force_redeem_price` 101.622（强赎）；113042 上银转债 `SH` 理由 5 / 价 112.00（到期赎回）；118064 联瑞转债 `HS` 理由 3 / 2026-12-24~12-30 / 价 100.1（回售，集思录 `time=回售中`）；127045 牧原转债 `HS` 3 / 2024-12-20~12-26（回售）。
  - 理由码为**推断**（无官方字段说明）：`EXECUTE_REASON_SH` 4=强赎实施、5=到期赎回、6=不赎回公告；`EXECUTE_REASON_HS` 1/3/7=回售。落库只存原始码，不翻译成布尔。
  - `EXPIRE_DATE` 对已强赎债等于赎回退市日（113643：`EXPIRE_DATE=2027-01-15`，而合同到期日 = 集思录 `maturity_dt=2028-03-25`）→ **到期日取集思录 `maturity_dt`**，东财到期/退市列原名落库并标注。
- `RPTA_WEB_KZZ_LS`（1172750 行）：字段 `DATE, ZCODE, SWAPPRICE, SWAPVALUE, PUREBONDVALUE, PUREBONDOR, SWAPOR, FCLOSE, FLOORPRICE_PREMIUM_RATIO_CB, SYFE, USWAPTRATE, USWAPTVOL, SECUCODE, SECURITYVARIETYCODE, BOND_NAME_ABBR`，**无公告日/条款列**（日频估值，已用于 cb_daily_panel）。
- 东财公告 API `https://np-anotice-stock.eastmoney.com/api/security/ann?stock_list=113643...` 实测忽略 `stock_list`，返回全市场最新公告（`total_hits=50000`）→ 不用。

## 2. 集思录（免登录，UA + Referer `https://www.jisilu.cn/data/cbnew/`）

- `GET /data/cbnew/redeem_list/`、`/adjust_list/`、`/huishou_list/`：各 308 行（当前在市转债），`rows[].id` = 6 位转债代码，`rows[].cell` = 字段字典。**游客可见**；`/data/cbnew/cb_list_new/` 游客只有 30 行（warn=308）→ 不用。
- `redeem_list`（强赎/到期）：`redeem_flag`（Y=已公告强赎 1，N=28，X=其余 279）、`redeem_icon`（R=2：已满足强赎条件/临近到期，G=28，''=278）、`force_redeem_price`（强赎触发价=转股价×130%）、`redeem_price_ratio`（'130%' 304 行、'120%' 4 行，字符串需去 %）、`real_force_redeem_price`（实际赎回价）、`redeem_price`、`redeem_dt`（仅 1 行非空）、`delist_dt`（2 行）、`maturity_dt`（308 全有 = 合同到期日）、`redeem_remain_days/redeem_real_days/redeem_total_days/redeem_count_days/redeem_orders`、`redeem_count`（含 HTML 的计数文本，如 `0/15 | 30`、`已满足强赎条件!12/15 | 30`）、`at_maturity`（1=临近到期）、`recount_dt`、`curr_iss_amt`（剩余规模 亿元，308 全有）、`orig_iss_amt`、`convert_dt`（转股起始日）、`convert_price`（当前转股价）、`stock_id`/`stock_nm`、`price`。
- `adjust_list`（下修）：`threshold_value`（下修触发价）、`lower_price_adj`（游客全 `0.000` → 不可用，落 null）、`adjust_price_ratio`（如 85）、`adjust_orders`、`adjust_date`（9 行非空 = 待股东大会日，其中 `2099-12-31` 是占位 → 置空）、`adjust_remain_days`、`convert_price`、`readjust_dt`/`adjust_count` 游客为 `'member'`（不可用）、`adjust_tips`。
- `huishou_list`（回售）：`time`（`回售中` 7 行、含 `(下修中)` 7 行（= 正股触发下修计数的待股东大会债，与 adjust_date 9 行基本一致）、`-` 279 行、数字若干）、`_days`、`_tips`（`回售期：2026-12-24 至 2026-12-30`，7 行；下修中为 `股东大会日：...`）、`put_convert_price`（回售触发价）、`put_convert_price_ratio`（'70.000'）、`put_price`（回售价 100.000，实际以 `_tips` 中「回售价：x 元」为准）、`next_put_dt`、`put_tc`（条款原文）。
- `GET /data/cbnew/adj_logs/?bond_id=<6位>&adj_type=D`：HTML 小表 `<table class="tablesorter">`，列：转债名称 | 股东大会日 | 下修前转股价 | 下修后转股价 | 新转股价生效日期 | 下修底价。308 只全量实测 0 失败（串行 0.2s 间隔约 125 s；本次将用并发+限速），**91 只共 149 条记录**，最早 2018 年；`adj_type=U`（上修）无数据返回 `-`（不采）。

## 3. 未来函数风险与口径约定

- 集思录三表与东财 `RPT_BOND_CB_LIST` 都是**当前快照**，落库写 `asof_date`（采集日）：
  - `cb_terms.parquet` 是「as-of `asof_date` 的条款状态表」，**只可用于 asof_date 当日/之后的筛选**（实时盘面、前向模拟、当日选股）。
  - 回测中若用「已公告强赎」等状态，必须用带日期的字段按 `<= 回测日` 过滤：`redeem_notice_date`（= 东财 `NOTICE_DATE_SH`，强赎/到期赎回公告日）、`redeem_exec_start`（最后交易日/赎回日）、`put_notice_date`（回售公告日）、`put_exec_start`/`put_exec_end`，以及 `cb_adjust_logs.parquet` 的 `meeting_date`（股东大会日）/`effective_date`（新转股价生效日）。这些日期都是历史事实（公告日之前未知，公告日之后已知），**按日期截断即可做到无未来函数**。
  - `put_next_date`（`next_put_dt`）集思录给的是「下一回售年度起算日」，`put_window_start/end` 才是实际回售期（仅回售中/刚结束的 7 只有），不可混用。
  - 不使用任何「未来收益」字段；东财 `RPT_BOND_CB_LIST` 不含收益预测类列（与 LHB 不同，无需 `LHB_FORBIDDEN` 过滤）。
- 已公告强赎的推荐排除判定（写进 README）：`asof` 当日 `redeem_notice_date <= asof AND (asof <= redeem_exec_start OR redeem_exec_start IS NULL)` 或快照 `redeem_status='Y'`；`redeem_exec_start` 之后债已退市。

## 4. 落库 schema

`ext_data/cb/cb_terms.parquet`（key = `zcode`，行数 = 东财 1072 ∪ 集思录 308 = 1074，共 61 列）：`zcode, bond_name, asof_date, stock_code, stock_name, exchange, list_date, maturity_date, delist_date, rating, orig_iss_amt, curr_iss_amt, issue_scale, convert_price, convert_start, initial_transfer_price, transfer_end_date, redeem_status, redeem_icon, redeem_trigger_price, redeem_trigger_ratio, redeem_real_price, redeem_dt, redeem_notice_date, redeem_exec_start, redeem_record_date, redeem_price_exec, redeem_reason_code, redeem_remain_days, redeem_real_days, redeem_total_days, redeem_count_days, redeem_count_text, at_maturity, adjust_upcoming_date, adjust_trigger_price, adjust_floor_price, adjust_orders, adjust_remain_days, adjust_hist_count, last_adjust_meeting_date, last_adjust_prev_price, last_adjust_new_price, last_adjust_effective_date, last_adjust_floor_price, put_status, put_window_start, put_window_end, put_next_date, put_trigger_price, put_convert_ratio, put_price, put_notice_date, put_exec_start, put_exec_end, put_exec_price, put_reason_code, em_expire_date, em_cease_date, in_jisilu, in_eastmoney`。

`ext_data/cb/cb_adjust_logs.parquet`（key = `zcode, meeting_date`）：`zcode, bond_name, meeting_date, prev_transfer_price, new_transfer_price, effective_date, floor_price, fetched_at`。

## 5. 增量与限速（`--what cb_terms`）

- 东财 `RPT_BOND_CB_LIST` 全量刷新（3 页，间隔 `--dc-interval`）；集思录 redeem/adjust/huishou 三表 = 3 次请求。
- `adj_logs` 增量：`ext_data/cb/_tmp/cb_terms_state.json` 记录每只债上次抓取日；默认只重抓 ① 新债（无记录）② 状态含「下修中」或 `adjust_date` 非空 ③ 超过 7 天未抓；`--full-adj` 强制全量（308 只，并发 6 + 0.15s 限速约 10–20 s）。
- 幂等：`cb_terms` 全量重建（同 asof_date 重复跑行数/值不变）；`cb_adjust_logs` 按 `(zcode, meeting_date)` 去重合并（新抓优先）。
- 任何单一源失败只记日志并继续（东财失败保留旧 cb_terms 不覆盖；集思录某表失败则该组列留空/沿用旧值不写脏值），不写半截文件（先写 tmp 再 `os.replace`）。

## 6. 已知缺口 / 替代方案

- **下修「董事会提议公告日」无免费源**：`adj_logs` 只有股东大会日/生效日。→ 回测以 `meeting_date`（股东大会日，已知时点为当日）或 `effective_date` 为界；提前 1–2 周的「提议下修」博弈不在本表覆盖范围（如需可从公告全文检索，本次不做）。
- 集思录 `lower_price_adj`（下修底价）/`readjust_dt`/`adjust_count` 游客不可用 → `adjust_floor_price` 只给历史 `adj_logs` 的 `last_adjust_floor_price`。
- 剩余规模/赎回计数/强赎触发价只有当前快照（无历史序列）→ 历史回测请用股数/规模历史自行重建，或仅作当日过滤。
- 回售仅 7 只处于回售中；`put_status` 原样保留集思录文本（含 `-`）。

## 7. 复现

```bash
python ../_scratch/research/upstream_sync_ext.py --what cb_terms --data-root <root>            # 增量（默认）
python ../_scratch/research/upstream_sync_ext.py --what cb_terms --data-root <root> --full-adj # adj_logs 全量重抓
python ../_scratch/research/upstream_sync_ext.py --what all --data-root <root>                 # all 已含 cb_terms
```
