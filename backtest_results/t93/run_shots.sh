#!/usr/bin/env bash
# 用法: run_shots.sh <mode: dbonly|normal> <outdir>
# cwd 使用 $T/fontroot（内含相对路径 C:/Windows/Fonts/* 软链，qdesk 按相对路径加载微软雅黑 → 截图中文可读）
# 桌面端使用独立的 paper 库 $T/paper_desktop/paper.duckdb，避免与 CLI paper 矩阵争锁
set -u
MODE=$1; OUTDIR=$2
T=/root/workspaces/量化学习/rustquant-t93/backtest_results/t93
source $T/env.sh
export DISPLAY=:0 WAYLAND_DISPLAY=wayland-0 XDG_RUNTIME_DIR=/mnt/wslg/runtime-dir VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json WGPU_BACKEND=vulkan
if [ "$MODE" = dbonly ]; then
  export RUSTQUANT_DATA_ROOT=$T/sandbox/dbonly_root
else
  export RUSTQUANT_DATA_ROOT=/root/workspaces/量化学习/行情/quant_data_v2
fi
if [ "$MODE" = dbonly ]; then export RUSTQUANT_DB=$T/tmpdb/db; else export RUSTQUANT_DB=$T/tmpdb_normal/db; fi
export RUSTQUANT_PAPER_DB=$T/paper_desktop_$MODE/paper.duckdb
mkdir -p $OUTDIR "$T/fontroot/C:/Windows/Fonts" "$T/paper_desktop_$MODE"
for f in msyh.ttc Deng.ttf simhei.ttf simsun.ttc consola.ttf; do ln -sf /mnt/c/Windows/Fonts/$f "$T/fontroot/C:/Windows/Fonts/$f"; done
cd "$T/fontroot"
shot() { # name tab [scroll]
  local name=$1 tab=$2 scroll=${3:-0}
  local log=$OUTDIR/shot_$name.log
  local rc=1
  for attempt in 1 2 3; do
    timeout 180 /root/workspaces/量化学习/rustquant-t93/target/release/rustquant-desktop --tab $tab --scroll $scroll --screenshot $OUTDIR/$name.png > $log 2>&1
    rc=$?
    if [ $rc -eq 0 ]; then break; fi
    # WSLg Wayland 合成器偶发 Connection reset：退避后重试
    if grep -q "WinitEventLoop\|Connection reset by peer\|NoCompositor" $log; then sleep 2; else break; fi
  done
  echo "[$MODE] shot $name EXIT=$rc" | tee -a $OUTDIR/shots_summary.txt
  echo "EXIT=$rc" >> $log
}
: > $OUTDIR/shots_summary.txt
for spec in "tab00_backtest 0 0" "tab01_screen 1 0" "tab02_data 2 0" "tab02_data_scroll 2 620" "tab02_data_ext 2 1350" "tab10_paper 10 0" "tab13_daily 13 0" "tab15_factor 15 0" "tab16_kline 16 0" "tab18_review 18 0"; do
  shot $spec
done
echo DONE >> $OUTDIR/shots_summary.txt
