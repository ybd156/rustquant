# qdesk — 桌面端（egui）

本文件只说明「数据管理 → 夸克网盘自动更新」模块（`src/pages/quark.rs`）。总览见仓库根 `README.md`。

## 夸克网盘自动更新（a-stock-quark）

数据来源：`insogao/a-stock-quark` 的公开夸克网盘分享链接（默认 `https://pan.quark.cn/s/363de4ac7e04?pwd=D7f8`，主数据集，每个交易日收盘后刷新）。
同步脚本：`scripts/sync_datahub.py`（上游 `sync_datahub.py` 的适配版）——只下载本地 `manifest.json` 中 qdata 核心数据集用到的文件前缀（`stock/1d/`、`stock/adj_factor/`、`index/1d/`、`reference/price_limits/`、`reference/share_capital_daily/`、`reference/st_history.parquet`、`reference/securities_master.parquet`、`reference/trade_calendar.parquet`），逐个校验 SHA256，单文件 >50 MB 跳过，不删除本地已有文件。

### 运行前提

1. 已安装 `quarkclouddrive` 技能（提供 `quark-drive.cjs`，默认 `%USERPROFILE%\.dsh\skills\quarkclouddrive\scripts\quark-drive.cjs`）。
2. 本机有 Node.js（PATH 或 dsh 运行时）与 Python 3（PATH、dsh 运行时或 uv 目录；WindowsApps 存根会被过滤）。
3. 首次使用需点「登录夸克网盘」，在浏览器完成授权（登录状态保存在夸克 CLI 自己的会话中，后续同步复用）。

### 界面与行为

- 卡片位置：数据管理页底部。展示：登录状态、上次同步时间与摘要、数据最新日期、自动同步开关、网盘分享链接（可改）、「立即同步 / 检测登录 / 登录夸克网盘」、实时日志（最新在上）、授权链接兜底。
- 后台线程执行同步/登录，界面不阻塞；每交易日 `auto_time`（默认 16:30）后、周一至周五、已登录且当天未自动同步过时自动触发（调度线程每 30 秒检查一次）。
- 同步成功后自动重新体检并触发 qdata 分片库同步（`App::start_info` / `App::start_db_sync(false)`）。
- 配置：`.cache/settings.json` 的 `quark` 段：`auto_sync`（默认 true）、`auto_time`（默认 `16:30`）、`share_url`、`python_path`、`node_path`、`cli_path`、`last_sync_at`、`last_sync_summary`、`last_auto_date`。环境变量 `RUSTQUANT_PYTHON` / `RUSTQUANT_NODE` / `RUSTQUANT_QUARK_CLI` 可覆盖程序路径。

### 手动运行（不经界面）

```bash
python scripts/sync_datahub.py --local-dir ../行情/quant_data_v2          # 增量同步核心数据集
python scripts/sync_datahub.py --local-dir ../行情/quant_data_v2 --all    # 同步 manifest 中全部文件
python scripts/test_sync_datahub.py                                       # 离线单测（无需 pytest）
```

脚本 stdout 为单行 JSON 摘要（`downloaded` / `skipped_up_to_date` / `skipped_over_50mb` / `skipped_missing_remote` / `failed_checksum` / `manifest_version`），进度写 stderr（`[quark] ...`）。

### 上游同步

`.github/workflows/upstream-sync-quark.yml` 每周一运行 `scripts/upstream_sync_quark.py`，更新 `crates/qdesk/UPSTREAM_QUARK.json`（commit、文件 sha256、`data_status.json` 最新数据日期）并开 PR。若上游 `sync_datahub.py` 或 `data_status.json` 指纹变化，PR 标题标 ⚠：人工对照上游脚本与 `scripts/sync_datahub.py` 的差异（CLI 参数、前缀、输出格式），必要时同步修改后重跑 `scripts/test_sync_datahub.py`。不下载数据文件或二进制进 git。
