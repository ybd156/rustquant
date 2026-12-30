# 桌面端自动更新与 GitHub 发版

## 发版（GitHub Actions）

`.github/workflows/ci.yml`：

1. `build` job（`windows-latest`）：`cargo build --release --workspace` → `cargo test --release --workspace` → 上传 artifact `rustquant-windows-x64`（`rustquant-desktop.exe`、`rustquant.exe`、`qupstream.exe`、`duckdb.dll`）。workflow 级环境变量 `RUSTQUANT_BUILD_TAG=v0.1.${{ github.run_number }}` 经 `crates/qdesk/build.rs` 嵌入桌面程序，作为「当前版本」。
2. `release` job（仅 `push` 到 `main`，`needs: build`）：下载 artifact，`gh release create v0.1.<run_number>` 发布上述四个资产（tag 指向本次提交）；随后列出全部 Release，删除除本次以外的历史 Release，`--cleanup-tag` 同时删除远端 tag。效果：GitHub 上始终只有最新一个 Release，tag 与资产随新版本自动替换。

PR 与 `workflow_dispatch` 只跑构建/测试，不发版。仓库公开，桌面端匿名访问 `https://api.github.com/repos/ybd156/rustquant/releases/latest` 即可。

## 桌面端更新流程（`crates/qdesk/src/updater.rs`）

1. 启动时 `updater::init`：清理上次更新残留的 `<exe>.old-*`，后台请求最新 Release。
2. 取 `tag_name` 与当前 `RUSTQUANT_BUILD_TAG` 按 `(major, minor, patch)` 数值比较；没有 Release 显示「暂无正式发布版本」，不高于当前显示「已是最新版本」。
3. 有更新：默认自动下载资产 `rustquant-desktop.exe`（非 Windows 本地构建查找 `rustquant-desktop-linux-x64`，不匹配则报缺少资产，不会用 Windows 程序覆盖 Linux 构建）；进度写入设置页卡片；若 Release API 提供 `digest: sha256:...` 则校验 SHA-256，并校验字节数。
4. 安装：当前可执行文件重命名为 `<name>.old-<pid>` → 复制新文件到原路径（Unix 补可执行权限）→ 以原命令行参数、原工作目录启动新进程（环境变量 `RUSTQUANT_UPDATED_TO=<tag>`）→ 旧进程 `exit(0)`。新版本启动后版本号相同，不再重复更新。
5. 失败：恢复旧程序（若已替换），设置页卡片显示错误，可再次点「检查更新」重试。

设置页「软件更新」卡片：当前版本 pill、状态/进度条、错误信息、「检查更新」「立即更新并重启」按钮。

> 通过安装包装到 `%LOCALAPPDATA%\Programs\RustQuant` 的版本同样使用上述更新流程：替换同目录的 `rustquant-desktop.exe`，保留 `rustquant.conf`、快捷方式与数据工作区。安装包本身见 `docs/installer.md`。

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
