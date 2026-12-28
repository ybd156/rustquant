#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""t61：统一 ext_data/etf/1d 的 volume 单位（旧 12 文件「手」→「份」，×100）。

背景（见 rustquant/backtest_results/t61/REPORT.md）：
  - 旧 12 个 ETF parquet（159628/159915/159949/510050/510180/510300/510500/
    512100/512170/512760/515220/588000，2026-12-26 14:59 写入）的 volume 单位为
    「手」（=100 份），与东财 push2his kline 的 f56 原值一致；
  - 新 34 个 ETF parquet（2026-12-26 15:19 后写入）的 volume 单位为「份」，
    = 东财 f56 × 100；
  - 两类文件的 amount（元）与 close（前复权）完全一致，**amount 没有被放大**。
  volume 跨文件差 100 倍会让 etf_daily 分片里成交量的横截面比较/因子失真，故把
  旧 12 文件 volume ×100 对齐到新 34 文件口径；amount / 价格 / pct_chg / turn 不动。

安全约束：
  - 改前先把当前（t50 规范化后的）旧 12 文件备份到 --backup-dir，并校验 sha256；
  - 幂等：若某文件 amount/(volume*close) 中位数已 < 10（说明已是「份」）则跳过；
  - 原地写临时文件后 os.replace，写前后校验行数、日期范围、amount 合计不变、
    volume 合计 ×100。

用法（在仓库根目录 / 任一工作树）：
  python scripts/research/fix_etf_volume_unit.py \
      --data-root D:/Documents/量化学习/行情/quant_data_v2 \
      --backup-dir D:/Documents/量化学习/行情/_t61_backup/etf_old12_hand [--dry-run]
"""
import argparse
import hashlib
import os
import shutil
import sys
from pathlib import Path

import duckdb

OLD12 = [
    "159628", "159915", "159949", "510050", "510180", "510300",
    "510500", "512100", "512170", "512760", "515220", "588000",
]
COLS = ["date", "open", "high", "low", "close", "volume", "amount", "turn", "pct_chg"]


def sha256(p: Path) -> str:
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def q(con, sql, p=None):
    return con.execute(sql.format(p=str(p).replace("\\", "/"))).fetchone()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--data-root", required=True)
    ap.add_argument("--backup-dir", required=True)
    ap.add_argument("--dry-run", action="store_true")
    a = ap.parse_args()

    root = Path(a.data_root) / "ext_data" / "etf" / "1d"
    backup = Path(a.backup_dir)
    con = duckdb.connect()
    print(f"etf dir: {root}")
    changed = skipped = 0
    for code in OLD12:
        p = root / f"{code}.parquet"
        if not p.is_file():
            print(f"[MISS] {code}: {p} 不存在")
            return 1
        cols = [r[0] for r in con.execute(
            f"DESCRIBE SELECT * FROM read_parquet('{p.as_posix()}')").fetchall()]
        if cols != COLS:
            print(f"[FAIL] {code}: 列名/列序不符合预期 {cols}（期望 {COLS}），拒绝修改")
            return 1
        ratio = q(con, "SELECT median(amount/(volume*close)) FROM read_parquet('{p}') WHERE volume>0 AND close>0 AND amount>0", p)[0]
        if ratio is None or ratio < 10:
            print(f"[SKIP] {code}: ratio={ratio!r}（已按「份」计，幂等跳过）")
            skipped += 1
            continue
        before = q(con, "SELECT count(*), min(date)::VARCHAR, max(date)::VARCHAR, sum(amount), sum(volume), sum(turn), sum(pct_chg) FROM read_parquet('{p}')", p)
        print(f"[FIX ] {code}: rows={before[0]} {before[1]}..{before[2]} ratio={ratio:.1f} vol_sum={before[4]:.0f} amt_sum={before[3]:.2f}")
        if a.dry_run:
            continue
        backup.mkdir(parents=True, exist_ok=True)
        bdst = backup / f"{code}.parquet"
        sha_before = sha256(p)
        if not bdst.exists():
            shutil.copy2(p, bdst)
        if sha256(bdst) != sha_before:
            print(f"[FAIL] {code}: 备份 sha256 不一致，停止")
            return 1
        tmp = p.with_name(p.name + ".tmp")
        if tmp.exists():
            tmp.unlink()
        # volume ×100（手→份）；其余列值原样保留
        con.execute(
            "COPY (SELECT date, open, high, low, close, CAST(volume * 100 AS BIGINT) AS volume, "
            "amount, turn, pct_chg FROM read_parquet('{}') ORDER BY date) "
            "TO '{}' (FORMAT PARQUET, COMPRESSION ZSTD)".format(p.as_posix(), tmp.as_posix())
        )
        after = q(con, "SELECT count(*), min(date)::VARCHAR, max(date)::VARCHAR, sum(amount), sum(volume), sum(turn), sum(pct_chg) FROM read_parquet('{p}')", tmp)
        ok = (
            after[0] == before[0]
            and after[1] == before[1]
            and after[2] == before[2]
            and abs(after[3] - before[3]) < 1e-3
            and abs(after[4] - before[4] * 100) < 1.0
            and abs(after[5] - before[5]) < 1e-3
            and abs(after[6] - before[6]) < 1e-3
        )
        if not ok:
            tmp.unlink(missing_ok=True)
            print(f"[FAIL] {code}: 校验不通过 before={before} after={after}")
            return 1
        new_cols = [r[0] for r in con.execute(
            f"DESCRIBE SELECT * FROM read_parquet('{tmp.as_posix()}')").fetchall()]
        new_ratio = q(con, "SELECT median(amount/(volume*close)) FROM read_parquet('{p}') WHERE volume>0 AND close>0 AND amount>0", tmp)[0]
        if new_cols != COLS:
            tmp.unlink(missing_ok=True)
            print(f"[FAIL] {code}: 新列序 {new_cols}")
            return 1
        os.replace(tmp, p)
        print(f"[ OK ] {code}: 已替换，ratio {ratio:.1f} → {new_ratio:.2f}，sha256 {sha_before[:12]} → {sha256(p)[:12]}")
        changed += 1
    print(f"完成：changed={changed} skipped={skipped} dry_run={a.dry_run}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
