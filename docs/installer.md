# RustQuant Windows 安装包

## 下载

每次 `main` 的 CI 通过后，Release 会附带 `RustQuant-Setup-v0.1.<run_number>.exe`（GitHub 上始终只保留最新一个 Release）。下载后双击运行即可，无需管理员权限（默认安装到当前用户目录）。

## 安装向导

1. **目标位置**：默认 `%LOCALAPPDATA%\Programs\RustQuant`（可改）。
2. **选择数据目录（只选一次）**：
   - 默认 `D:\RustQuantData`（D 盘存在时；否则 `%LOCALAPPDATA%\RustQuant\data`），可改。
   - 分片数据库（`.cache\db`）、行情因子（`行情\level2_factors`）、新闻语料（`行情\news`）、下载临时文件（`.cache\data-download`）、`docs`、`backtest_results` 等全部放在这个目录内。
   - 安装程序只写入一个 `data_dir=`，并在该目录创建 `.db_only` 标记（已存在则保留）；不再要求分别选择「工作区」与「行情数据根目录」。
   - 旧版配置（`workspace=` + `data_root=`）升级时自动保留原布局：`/WORKSPACE=`、`/DATAROOT=` 参数或已有 `rustquant.conf` 检测到旧键时不显示数据目录页、按旧格式写回，不迁移数据。
3. **附加任务**：默认勾选创建桌面快捷方式（`checkedonce`），开始菜单始终创建「RustQuant 量化研究平台」与卸载快捷方式。
4. 安装完成可立即启动。首次启动若本地无数据，桌面端从 `data-latest` 数据发布下载并增量更新。

安装程序**不复制、不修改行情数据**；只写入程序目录的 `rustquant.conf`（UTF-8）：

```ini
# RustQuant 安装配置：data_dir 是唯一数据目录（分片库 .cache\db、行情因子、新闻语料都在其中）
data_dir=D:\RustQuantData
version=v0.1.143
```

同时写入 `HKCU\Software\RustQuant` 的 `InstallDir` / `DataDir` / `Workspace` / `DataRoot` / `Version`（新安装后两项旧键为空），供下次升级预填。

## 程序如何读取安装配置

`crates/qcore/src/paths.rs`：

- `unified_data_dir()`：`RUSTQUANT_DATA_DIR` 环境变量 → 程序目录 `rustquant.conf` 的 `data_dir=`。
- `workspace_root()`：`RUSTQUANT_WORKSPACE` → `unified_data_dir()`（统一模式 workspace 即数据目录）→ 旧版 `workspace=` → 当前目录/程序目录向上找 Cargo 工作区 → 数据目录旁的 `rustquant/`。`.cache/db`、`docs/`、`backtest_results/`、`.cache/settings.json` 全部位于所选数据目录内。
- `resolve_data_root()`：`--data-root` → `RUSTQUANT_DATA_ROOT` → `unified_data_dir()`（存在 `.db_only` 或目录已存在即 found）→ 旧版 `data_root=` → 旧版 `workspace=` 推导 → 向上查找。
- 数据更新包中 `workspace_parent` 目标（`行情/level2_factors`、`行情/news` 等）在统一模式下解压到数据目录内；旧版布局仍解压到 workspace 的上级 `行情/`。
- 环境变量 `RUSTQUANT_CONFIG` 可指定其它配置文件路径（测试/多环境）。
- 配置解析兼容 UTF-8（含 BOM）与 UTF-16 LE/BE、CRLF、注释、`[section]`、引号包裹值。

## 升级与卸载

- **自动更新**：桌面端 updater 仍下载 `rustquant-desktop.exe` 替换 `{app}` 下的同名文件并重启；`{localappdata}` 目录用户可写，无需提权，`rustquant.conf` 保留。新版本启动后继续使用原工作区/数据目录。
- **覆盖安装**：再次运行新版安装包会保留原安装目录与快捷方式，并从注册表预填上次工作区；`rustquant.conf` 更新为本次所选。
- **卸载**：Windows「设置 → 应用」或开始菜单卸载项；移除程序、快捷方式、`HKCU\Software\RustQuant`、`rustquant.conf` 与 `.old-*` 更新残留；**不会删除数据工作区**。

## 验证

- **CI 静默安装/卸载冒烟**（`.github/workflows/ci.yml` 的 `Smoke test installer` 步骤，每次 `main` 构建）：在 `windows-latest` 上以 `/DATADIR=<临时目录>\RustQuantData` 静默安装，校验程序目录文件、`rustquant.conf` 的 `data_dir=`、自动创建的 `.db_only` 标记与 `HKCU\Software\RustQuant` 注册表值；再静默卸载，确认程序文件、配置、注册表项全部移除，且数据目录未被改动。
- **程序读取 `rustquant.conf` 的路径解析**：`cargo test -p qcore` 的解析单测（UTF-8 BOM、UTF-16 LE/BE、注释、引号、空值），以及在 Linux 隔离目录只放二进制与 `rustquant.conf`（不设置 `RUSTQUANT_DATA_ROOT` / `RUSTQUANT_WORKSPACE`）运行 `rustquant data-check`，确认自动定位工作区 `.cache/db` 与 DB-only 数据根并显示「分片数据库（DB 自足 · 无原始文件）」。
- 注意：Inno Setup 的 `SaveStringToFile` 会按系统 ANSI 代码页写入，中文路径会变成 `?`；脚本改用 `SaveStringsToUTF8File` 写带 BOM 的 UTF-8。`.iss` 文件本身也必须是 UTF-8 with BOM，否则向导中的中文文案会被编译成问号。
