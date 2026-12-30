#!/usr/bin/env python3
"""发布 RustQuant 数据 Release（data-latest）：分卷 zip + manifest，并只保留最新一份数据 Release。

用法（在能访问 GitHub 的机器上运行，需要已登录的 gh CLI）：
  python3 scripts/publish_data_release.py --dry-run          # 只列清单，不写文件不上传
  python3 scripts/publish_data_release.py                    # 打包到 .cache/data-release-stage 并上传
  python3 scripts/publish_data_release.py --skip-upload      # 只打包校验
环境变量：GH_BIN 指定 gh 可执行文件；GH_REPO 默认 ybd156/rustquant。
数据 Release 标记为 prerelease，不会成为 GitHub “latest release”，因此不会干扰程序 Release 的更新检查。
"""
import argparse
import datetime as dt
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time
import zipfile
from pathlib import Path

SCHEMA = "rustquant.data_release.v1"
MANIFEST_NAME = "rustquant-data-manifest.json"
DEFAULT_TAG = "data-latest"
DEFAULT_REPO = "ybd156/rustquant"
MAX_PART = 1_900_000_000  # < 2 GiB（GitHub Release 单资产上限）


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            b = f.read(8 * 1024 * 1024)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def iter_files(src: Path, arc_prefix: str):
    if not src.exists():
        return
    if src.is_file():
        yield src, arc_prefix
        return
    for dirpath, dirnames, filenames in os.walk(src):
        dirnames[:] = sorted(d for d in dirnames if d not in ("data-download", ".tmp"))
        for fn in sorted(filenames):
            p = Path(dirpath) / fn
            rel = p.relative_to(src).as_posix()
            yield p, f"{arc_prefix}/{rel}"


def build_entries(workspace: Path, root: Path):
    entries = []
    db = workspace / ".cache" / "db"
    if not db.is_dir():
        raise SystemExit(f"未找到分片数据库：{db}")
    # 排除本机运行态/个人数据：实时行情库、问财选股池、数据版本标记、下载临时文件
    skip_names = {".data_release_version", "realtime.duckdb", "wencai.duckdb"}
    for p, arc in iter_files(db, ".cache/db"):
        if p.name in skip_names or p.name.endswith((".wal", ".tmp")):
            continue
        entries.append((p, arc, "workspace"))
    for sub in ("level2_factors", "A股财经新闻语料库"):
        src = root / "行情" / sub
        if src.is_dir():
            for p, arc in iter_files(src, f"行情/{sub}"):
                entries.append((p, arc, "workspace_parent"))
    return entries


def read_raw_version(workspace: Path):
    try:
        txt = (workspace / ".cache" / "db" / "sync_state").read_text(encoding="utf-8", errors="ignore").strip()
        first = txt.split()[0] if txt else ""
        return first or None
    except OSError:
        return None


def package(entries, stage: Path, version: str, max_part: int):
    parts = []
    part_idx = 0
    cur = None
    cur_size = 0
    cur_files = 0
    cur_uncompressed = 0
    cur_name = ""
    cur_dest = None

    def close_cur():
        nonlocal cur, cur_name, cur_size, cur_files, cur_uncompressed, cur_dest
        if cur is not None:
            cur.close()
            zpath = stage / cur_name
            parts.append({
                "name": cur_name,
                "size": zpath.stat().st_size,
                "sha256": sha256_file(zpath),
                "dest": cur_dest,
                "files": cur_files,
                "uncompressed": cur_uncompressed,
            })
            cur = None
            cur_size = 0
            cur_files = 0
            cur_uncompressed = 0

    def open_cur(dest):
        nonlocal cur, cur_name, cur_dest, part_idx
        part_idx += 1
        cur_name = f"rustquant-data-{version}-{part_idx:03d}.zip"
        cur_dest = dest
        cur = zipfile.ZipFile(stage / cur_name, "w", compression=zipfile.ZIP_STORED, allowZip64=True)

    for src, arc, dest in entries:
        size = src.stat().st_size
        if cur is not None and (cur_size + size > max_part or cur_dest != dest):
            close_cur()
        if cur is None:
            open_cur(dest)
        cur.write(src, arc)
        cur_size += size
        cur_files += 1
        cur_uncompressed += size
    close_cur()
    return parts


def run(cmd, **kw):
    print("+", " ".join(str(c) for c in cmd), flush=True)
    subprocess.run(cmd, check=True, **kw)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--workspace", default=str(Path(__file__).resolve().parent.parent))
    ap.add_argument("--root", default=None, help="工作区上级目录（含 行情/），默认 workspace 的上级")
    ap.add_argument("--repo", default=os.environ.get("GH_REPO", DEFAULT_REPO))
    ap.add_argument("--tag", default=DEFAULT_TAG)
    ap.add_argument("--stage", default=None)
    ap.add_argument("--max-part-bytes", type=int, default=MAX_PART)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--skip-upload", action="store_true")
    ap.add_argument("--keep-stage", action="store_true")
    args = ap.parse_args()

    workspace = Path(args.workspace).resolve()
    root = Path(args.root).resolve() if args.root else workspace.parent
    stage = Path(args.stage).resolve() if args.stage else workspace / ".cache" / "data-release-stage"
    version = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    entries = build_entries(workspace, root)
    total = sum(p.stat().st_size for p, _, _ in entries)
    print(f"工作区：{workspace}")
    print(f"数据文件：{len(entries)} 个，未压缩 {total / 1e9:.2f} GB；版本 {version}")
    by_dest = {}
    for _, _, dest in entries:
        by_dest[dest] = by_dest.get(dest, 0) + 1
    print("按目标目录：", by_dest)
    if args.dry_run:
        for p, arc, dest in entries[:5]:
            print("  ", dest, arc, p.stat().st_size)
        print("  ...")
        return

    stage.mkdir(parents=True, exist_ok=True)
    t0 = time.time()
    parts = package(entries, stage, version, args.max_part_bytes)
    manifest = {
        "schema": SCHEMA,
        "version": version,
        "created_at": dt.datetime.now().astimezone().isoformat(timespec="seconds"),
        "raw_version": read_raw_version(workspace),
        "total_uncompressed": total,
        "parts": parts,
    }
    manifest_path = stage / MANIFEST_NAME
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"打包完成：{len(parts)} 个分卷，用时 {time.time() - t0:.1f}s")
    for p in parts:
        print(f"  {p['name']}  {p['size'] / 1e9:.2f} GB  files={p['files']}  {p['sha256'][:12]}…")
    if args.skip_upload:
        print(f"跳过上传；manifest：{manifest_path}")
        return

    gh = os.environ.get("GH_BIN", "gh")
    # 数据 Release 用固定 tag data-latest，每次重建，旧资产自动消失；其他 data-* Release 也清理。
    try:
        run([gh, "release", "delete", args.tag, "--repo", args.repo, "--yes", "--cleanup-tag"], check=False)
    except Exception as e:
        print("删除旧数据 Release（忽略）：", e)
    assets = [str(manifest_path)] + [str(stage / p["name"]) for p in parts]
    notes = (
        f"RustQuant 数据包（只保留最新一份，版本 {version}，原始数据版本 {manifest.get('raw_version')}）。\n"
        f"共 {len(parts)} 个分卷，未压缩 {total / 1e9:.2f} GB；桌面端「设置 → 数据更新」会自动读取 "
        f"{MANIFEST_NAME} 并下载分卷、校验 SHA-256 后解压。\n本 Release 标记为 prerelease，不参与程序更新检查。"
    )
    run([gh, "release", "create", args.tag, *assets, "--repo", args.repo, "--target", "main",
         "--prerelease", "--title", f"RustQuant 数据包 {version}", "--notes", notes])
    # 只保留最新数据 Release：删除其它 data-* tag（保留 data-latest）
    out = subprocess.run([gh, "release", "list", "--repo", args.repo, "--limit", "100", "--json", "tagName"],
                         check=True, capture_output=True, text=True).stdout
    for item in json.loads(out or "[]"):
        tag = item.get("tagName", "")
        if tag.startswith("data-") and tag != args.tag:
            run([gh, "release", "delete", tag, "--repo", args.repo, "--yes", "--cleanup-tag"], check=False)
    if not args.keep_stage:
        shutil.rmtree(stage, ignore_errors=True)
    print("数据 Release 发布完成：", args.tag)


if __name__ == "__main__":
    main()
