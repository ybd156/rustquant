#!/usr/bin/env bash
# t93 验证矩阵：MODE=dbonly|normal
#  - dbonly: RUSTQUANT_DATA_ROOT=沙箱(仅 .db_only)；RUSTQUANT_DB=T/tmpdb/db(→真实 92G 库)；
#  - normal: RUSTQUANT_DATA_ROOT=真实原始根；RUSTQUANT_DB=T/tmpdb_normal/db(→真实 92G 库，独立 snapshots 目录)；
#            normal 模式不跑 `data sync`（该命令会写入真实库，违反只读约束）。
set -u
MODE=${1:-dbonly}
T=/root/workspaces/量化学习/rustquant-t93/backtest_results/t93
source $T/env.sh
BIN=/root/workspaces/量化学习/rustquant-t93/target/release/rustquant
if [ "$MODE" = dbonly ]; then
  export RUSTQUANT_DATA_ROOT=$T/sandbox/dbonly_root
  export RUSTQUANT_DB=$T/tmpdb/db
else
  export RUSTQUANT_DATA_ROOT=/root/workspaces/量化学习/行情/quant_data_v2
  export RUSTQUANT_DB=$T/tmpdb_normal/db
  mkdir -p $T/tmpdb_normal
  [ -e $T/tmpdb_normal/db ] || ln -s /root/workspaces/量化学习/rustquant/.cache/db $T/tmpdb_normal/db
fi
OUT=$T/out_$MODE
mkdir -p $OUT
export RUSTQUANT_PAPER_DB=$T/paper_$MODE/paper.duckdb
mkdir -p $T/paper_$MODE
run() { # name, args...
  local name=$1; shift
  local log=$OUT/$name.log
  local t0=$(date +%s)
  "$@" > $log 2>&1
  local rc=$?
  local t1=$(date +%s)
  echo "[$MODE] $name EXIT=$rc secs=$((t1-t0))" | tee -a $OUT/summary.txt
  echo "EXIT=$rc" >> $log
  return 0
}
: > $OUT/summary.txt
run data_check $BIN data-check
run data_status $BIN data status
if [ "$MODE" = dbonly ]; then run data_sync_noop $BIN data sync; fi
run screen_lowvol $BIN screen --strategy lowvol --lookback 250 --top 10 --date 2026-12-28
run backtest_lowvol $BIN backtest --strategy lowvol --lookback 250 --top 10 --rebalance 10 --start 2020-01-02 --end 2026-12-24 --out $OUT/backtest_lowvol.json
run multifactor $BIN multifactor --start 2019-01-04 --end 2026-12-24 --out $OUT/multifactor.json
run cb_low $BIN cb --start 2020-01-02 --end 2026-12-24 --out $OUT/cb_low.json
run walkforward $BIN walkforward --start-year 2022 --train-years 2 --test-years 1 --step-years 1 --include-ext true --policy equal --ledger-dir $T/ledger_$MODE --out $OUT/walkforward.json
run paper_create_etf3 $BIN paper create --name etf3-t93 --strategy etf3 --start 2020-01-02 --capital 1000000
run paper_create_b_all5 $BIN paper create --name ball5-t93 --strategy b_all5 --start 2024-01-02 --capital 1000000
run paper_create_cb $BIN paper create --name cblow-t93 --strategy cb_low --start 2024-01-02 --capital 1000000
run paper_run_etf3 $BIN paper run --pool pool-001 --end 2026-12-24
run paper_run_b_all5 $BIN paper run --pool pool-002 --end 2026-12-24
run paper_run_cb $BIN paper run --pool pool-003 --end 2026-12-24
run paper_show_etf3 $BIN paper show --pool pool-001 --nav 5 --orders 5 --trades 5
run paper_show_b_all5 $BIN paper show --pool pool-002 --nav 5 --orders 5 --trades 5
run paper_show_cb $BIN paper show --pool pool-003 --nav 5 --orders 5 --trades 5
run paper_list $BIN paper list
run paper_auto_status $BIN paper auto --status true
run paper_auto_force $BIN paper auto --force true
echo "DONE $MODE" >> $OUT/summary.txt
