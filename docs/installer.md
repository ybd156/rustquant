# RustQuant Windows 安装包

## 下载

每次 `main` 的 CI 通过后，Release 会附带 `RustQuant-Setup-v0.1.<run_number>.exe`（GitHub 上始终只保留最新一个 Release）。下载后双击运行即可，无需管理员权限（默认安装到当前用户目录）。

## 安装向导

1. **目标位置**：默认 `%LOCALAPPDATA%\Programs\RustQuant`（可改）。
2. **选择数据工作区**：
   - 工作区目录：已有的 RustQuant 工作区（包含 `.cache\db` 分片库、`docs`、`backtest_results` 等；开发仓库根目录含 `Cargo.toml` 与 `crates\qdata`）。
   - 行情数据根目录：DB-only 目录（含 `.db_only`），或传统 `quant_data_v2`（含 `manifest.json` 与 `stock\`）。
   - 安装程序自动探测：上次安装的注册表记录 → `文档\量化学习\rustquant` → 安装包所在目录的上级 `rustquant` → 各固定磁盘 `Documents\量化学习\rustquant`、`量化学习\rustquant`、`rustquant`；工作区的行情目录优先取 `工作区\..\行情\quant_data_v2`，其次 `工作区\行情\quant_data_v2`、`工作区\quant_data_v2`。
   - 探测结果可手动修改；若目录缺少工作区/数据标记会弹窗确认，仍可继续安装。
3. **附加任务**：默认勾选创建桌面快捷方式（`checkedonce`），开始菜单始终创建「RustQuant 量化研究平台」与卸载快捷方式。
4. 安装完成可立即启动。

安装程序**不复制、不修改行情数据**；只写入程序目录的 `rustquant.conf`（UTF-8）：

```ini
# RustQuant 安装配置（安装程序生成；自动更新不会覆盖）
workspace=D:\Documents\量化学习\rustquant
data_root=D:\Documents\量化学习\行情\quant_data_v2
version=v0.1.138
```

同时写入 `HKCU\Software\RustQuant` 的 `InstallDir` / `Workspace` / `DataRoot` / `Version`，供下次升级预填。

## 程序如何读取安装配置

`crates/qcore/src/paths.rs`：

- `workspace_root()`：`RUSTQUANT_WORKSPACE` 环境变量 → 程序目录 `rustquant.conf` 的 `workspace=` → 当前目录/程序目录向上找 Cargo 工作区 → 数据目录旁的 `rustquant/`。因此 `.cache/db`、`docs/`、`backtest_results/`、`.cache/settings.json` 全部指向所选工作区。
- `resolve_data_root()`：`--data-root` → `RUSTQUANT_DATA_ROOT` → `rustquant.conf` 的 `data_root=`（缺失时用 `workspace=` 推导相邻行情目录）→ 当前目录/程序目录向上查找。
- 环境变量 `RUSTQUANT_CONFIG` 可指定其它配置文件路径（测试/多环境）。
- 配置解析兼容 UTF-8（含 BOM）与 UTF-16 LE/BE、CRLF、注释、`[section]`、引号包裹值。

## 升级与卸载

- **自动更新**：桌面端 updater 仍下载 `rustquant-desktop.exe` 替换 `{app}` 下的同名文件并重启；`{localappdata}` 目录用户可写，无需提权，`rustquant.conf` 保留。新版本启动后继续使用原工作区/数据目录。
- **覆盖安装**：再次运行新版安装包会保留原安装目录与快捷方式，并从注册表预填上次工作区；`rustquant.conf` 更新为本次所选。
- **卸载**：Windows「设置 → 应用」或开始菜单卸载项；移除程序、快捷方式、`HKCU\Software\RustQuant`、`rustquant.conf` 与 `.old-*` 更新残留；**不会删除数据工作区**。

## 验证

- **CI 静默安装/卸载冒烟**（`.github/workflows/ci.yml` 的 `Smoke test installer` 步骤，每次 `main` 构建）：在 `windows-latest` 上准备临时工作区与含中文路径的 DB-only 数据根 `…\行情\quant_data_v2`，静默安装后校验程序目录文件、`rustquant.conf` 的 `workspace=` / `data_root=` 中文路径与 `HKCU\Software\RustQuant` 注册表值；再静默卸载，确认程序文件、配置、注册表项全部移除，且工作区与数据根未被改动。
- **程序读取 `rustquant.conf` 的路径解析**：`cargo test -p qcore` 的解析单测（UTF-8 BOM、UTF-16 LE/BE、注释、引号、空值），以及在 Linux 隔离目录只放二进制与 `rustquant.conf`（不设置 `RUSTQUANT_DATA_ROOT` / `RUSTQUANT_WORKSPACE`）运行 `rustquant data-check`，确认自动定位工作区 `.cache/db` 与 DB-only 数据根并显示「分片数据库（DB 自足 · 无原始文件）」。
- 注意：Inno Setup 的 `SaveStringToFile` 会按系统 ANSI 代码页写入，中文路径会变成 `?`；脚本改用 `SaveStringsToUTF8File` 写带 BOM 的 UTF-8。`.iss` 文件本身也必须是 UTF-8 with BOM，否则向导中的中文文案会被编译成问号。
