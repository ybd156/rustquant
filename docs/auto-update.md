# 桌面端自动更新与 GitHub 发版

## 发版（GitHub Actions）

`.github/workflows/ci.yml`：

1. `build` job（`windows-latest`）：`cargo build --release --workspace` → `cargo test --release --workspace` → 上传 artifact `rustquant-windows-x64`（`rustquant-desktop.exe`、`rustquant.exe`、`qupstream.exe`、`duckdb.dll`）。workflow 级环境变量 `RUSTQUANT_BUILD_TAG=v0.1.${{ github.run_number }}` 经 `crates/qdesk/build.rs` 嵌入桌面程序，作为「当前版本」。
2. `release` job（仅 `push` 到 `main`，`needs: build`）：下载 artifact，`gh release create v0.1.<run_number>` **只发布一个安装包 `RustQuant-Setup-v0.1.<run_number>.exe`**（不再散装发布 exe/dll）；随后列出全部程序 Release，删除除本次以外的历史程序 Release（`--cleanup-tag` 同时删除远端 tag），但保留单独的 `data-*` 数据 Release。效果：程序 Release 始终只有最新一个安装包。

PR 与 `workflow_dispatch` 只跑构建/测试，不发版。仓库公开，桌面端匿名访问 `https://api.github.com/repos/ybd156/rustquant/releases/latest` 即可。

## 桌面端更新流程（`crates/qdesk/src/updater.rs`）

1. 启动时 `updater::init`：清理上次更新残留的 `<exe>.old-*`，后台请求最新 Release。
2. 取 `tag_name` 与当前 `RUSTQUANT_BUILD_TAG` 按 `(major, minor, patch)` 数值比较；没有 Release 显示「暂无正式发布版本」，不高于当前显示「已是最新版本」。
3. 有更新：Windows 默认匹配并下载资产 `RustQuant-Setup-*.exe`（非 Windows 本地构建仍查找 `rustquant-desktop-linux-x64`，不匹配则报缺少资产，不会用 Windows 安装包覆盖 Linux 构建）；进度写入设置页卡片；若 Release API 提供 `digest: sha256:...` 则校验 SHA-256，并校验字节数。
4. 安装（Windows）：读取安装目录 `rustquant.conf` 中的 `workspace=` / `data_root=`，启动后台 PowerShell 等待安装包以 `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /SP- /DIR=<安装目录> /WORKSPACE=<工作区> /DATAROOT=<数据根>` 静默安装（保留配置与数据），安装成功后重新启动 `rustquant-desktop.exe`（环境变量 `RUSTQUANT_UPDATED_TO=<tag>`），旧进程立即退出；失败时设置页卡片显示错误，可重试。
5. 非 Windows 开发环境：沿用替换可执行文件并重启的流程（用于本地 mock 测试）。
6. 新版本启动后版本号相同，不再重复更新。

设置页「软件更新」卡片：当前版本 pill、状态/进度条、错误信息、「检查更新」「立即更新并重启」按钮。

> 通过安装包装到 `%LOCALAPPDATA%\Programs\RustQuant` 的版本使用上述静默安装更新流程：重新运行新安装包覆盖程序目录，保留 `rustquant.conf`、快捷方式与数据工作区。安装包本身见 `docs/installer.md`。

## 数据 Release（单独存放，只保留最新）

- 数据不进 git 仓库，也不与程序安装包混在同一个 Release：`scripts/publish_data_release.py` 把工作区 `.cache/db`（DuckDB 分片库）与 `行情/level2_factors`、`行情/A股财经新闻语料库` 打成若干 **分卷 zip**（每卷 < 2 GiB，manifest 记录 SHA-256），上传到固定 tag **`data-latest`** 的 Release（标记为 prerelease，不会被 `/releases/latest` 当作程序最新版）。
- 每次发布重建 `data-latest`，并删除其它 `data-*` Release，只保留最新一份数据；CI 的程序 Release 清理循环也会跳过 `data-*`。
- 桌面端启动时（`RUSTQUANT_DATA_CHECK=0` 可跳过）后台查询 `data-latest` 的 `rustquant-data-manifest.json`；设置页「数据更新」卡片显示本地数据版本与可用更新，点击「下载并更新数据」后按分卷下载、校验 SHA-256、用系统 `tar.exe -xf` 解压到工作区/工作区上级/数据根，最后写入 `.cache/db/.data_release_version` 与 `.db_only` 标记。环境变量 `RUSTQUANT_DATA_API_URL` 可覆盖 API 地址用于本地 mock 测试。

## 环境变量

| 变量 | 作用 |
|---|---|
| `RUSTQUANT_BUILD_TAG` | 构建期注入（由 `build.rs` 读取）；本地不设时回退 `v<Cargo 包版本>`（当前 `v0.1.0`） |
| `RUSTQUANT_UPDATE_CHECK=0` | 跳过启动自动检查（截屏/离线调试用） |
| `RUSTQUANT_UPDATE_AUTO=0` | 启动检查但发现新版本只提示，不自动下载安装（点「立即更新并重启」才安装） |
| `RUSTQUANT_UPDATE_API_URL` | 覆盖 latest Release API 地址（本地 mock 测试用） |
| `RUSTQUANT_UPDATE_ASSET` | 覆盖要下载的资产名（跨平台测试用） |

## 实测

- `cargo test -p qdesk --release updater`：版本解析/比较、临时文件名清洗 3 项通过。
- 本地 mock Release 端到端（Linux）：旧构建 `v0.1.0` 指向本地 HTTP mock（最新 `v0.1.2`，资产为 `v0.1.2` 构建、带 sha256），启动后自动下载校验、`rustquant-desktop` 被替换为 `v0.1.2`、生成 `.old-<pid>`、新进程以原参数重启；重启后设置页「软件更新」显示「当前 v0.1.2 · 已是最新版本（GitHub 最新 v0.1.2）」，见 `_scratch/updtest/shot.png`。
