#!/usr/bin/env python3
"""发布 RustQuant 数据 Release（data-latest）：内容寻址的增量分卷 + manifest。

特性：
- 按「数据集/周期」分组打包（如 db/daily/2026、db/stock_1m/2026-12、level2/daily/202609），
  每组一个 zip（<= --max-part-bytes）；组内容不变时沿用旧分卷，不重新打包也不上传。
- 分卷名由组名 + 内容 SHA-256 决定；每次只上传有变化的分卷、更新 manifest，
  并删除已不存在的旧分卷；客户端只下载有变化的分卷（增量更新）。
- 固定 tag data-latest，只保留最新一份；标记 prerelease，不影响程序更新检查。

用法（需要已登录的 gh CLI）：
  python3 scripts/publish_data_release.py --dry-run
  python3 scripts/publish_data_release.py --workspace ../rustquant --root ..
  python3 scripts/publish_data_release.py --skip-upload --previous-manifest old.json
环境变量：GH_BIN 指定 gh 可执行文件；GH_REPO 默认 ybd156/rustquant。
"""
import argparse
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import time
import zipfile
from pathlib import Path

SCHEMA = "rustquant.data_release.v2"
MANIFEST_NAME = "rustquant-data-manifest.json"
DEFAULT_TAG = "data-latest"
DEFAULT_REPO = "ybd156/rustquant"
MAX_PART = 1_900_000_000  # < 2 GiB（GitHub Release 单资产上限）
ZIP_DATE = (1980, 1, 1, 0, 0, 0)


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
    skip_names = {".data_release_version", ".data_release_manifest.json", "realtime.duckdb", "wencai.duckdb"}
    for p, arc in iter_files(db, ".cache/db"):
        if p.name in skip_names or p.name.endswith((".wal", ".tmp")):
            continue
        entries.append((p, arc, "workspace"))
    for sub in ("level2_factors", "A股财经新闻语料库"):
        src = root / "行情" / sub
        if src.is_dir():
            for p, arc in iter_files(src, f"行情/{sub}"):
                if p.name.endswith((".wal", ".tmp")):
                    continue
                entries.append((p, arc, "workspace_parent"))
    return entries


def read_raw_version(workspace: Path):
    try:
        txt = (workspace / ".cache" / "db" / "sync_state").read_text(encoding="utf-8", errors="ignore").strip()
        first = txt.split()[0] if txt else ""
        return first or None
    except OSError:
        return None


def group_key(arc: str, dest: str) -> str:
    """稳定分组键：一个组只含逻辑上一起变化的数据，避免一个文件变化牵动整包。"""
    if dest == "workspace" and arc.startswith(".cache/db/"):
        fn = arc[len(".cache/db/"):]
        if fn in ("meta.duckdb", "sync_state"):
            return "db/_meta"
        stem = fn.rsplit(".", 1)[0]
        if "__" in stem:
            ds, suffix = stem.split("__", 1)
            if ds == "stock_1m":
                m = re.match(r"(\d{4}-\d{2})", suffix)
                suffix = m.group(1) if m else suffix
            elif ds == "index_1m":
                return "db/index_1m"
            else:
                suffix = suffix.split("__", 1)[0]
            return f"db/{ds}/{suffix}"
        return "db/_tables"
    if dest == "workspace_parent":
        m = re.search(r"/level2_factors/daily/date=(\d{6})", arc)
        if m:
            return f"parent/level2_factors/daily/{m.group(1)}"
        return "parent/" + arc.rsplit("/", 1)[0]
    return f"{dest}/_base"


def chunk_entries(entries, max_part: int):
    """按稳定分组，并把超过 max_part 的组顺序切块。"""
    groups = {}
    for src, arc, dest in entries:
        g = group_key(arc, dest)
        groups.setdefault((g, dest), []).append((src, arc))
    chunks = []
    for (g, dest), items in sorted(groups.items()):
        items.sort(key=lambda x: x[1])
        cur, cur_size = [], 0
        idx = 0
        for src, arc in items:
            size = src.stat().st_size
            if size > max_part:
                raise SystemExit(f"单文件超过分卷上限：{arc} {size} 字节")
            if cur and cur_size + size > max_part:
                idx += 1
                chunks.append((g if idx == 1 else f"{g}#{idx}", dest, cur))
                cur, cur_size = [], 0
            cur.append((src, arc))
            cur_size += size
        if cur:
            idx += 1
            chunks.append((g if idx == 1 else f"{g}#{idx}", dest, cur))
    return chunks


def content_digest(items) -> str:
    h = hashlib.sha256()
    for src, arc in items:
        h.update(arc.encode("utf-8"))
        h.update(b"\0")
        h.update(sha256_file(src).encode("ascii"))
        h.update(b"\n")
    return h.hexdigest()


def part_name(gid: str, digest: str) -> str:
    slug = re.sub(r"[^A-Za-z0-9._-]+", "-", gid).strip("-")
    slug = re.sub(r"-+", "-", slug) or "part"
    gid_hash = hashlib.sha1(gid.encode("utf-8")).hexdigest()[:6]
    return f"rustquant-data-{slug}-{gid_hash}-{digest[:12]}.zip"


def write_zip_deterministic(zpath: Path, items):
    with zipfile.ZipFile(zpath, "w", compression=zipfile.ZIP_STORED, allowZip64=True) as zf:
        for src, arc in items:
            zi = zipfile.ZipInfo(arc, date_time=ZIP_DATE)
            zi.compress_type = zipfile.ZIP_STORED
            zi.external_attr = 0o644 << 16
            with open(src, "rb") as fi, zf.open(zi, "w", force_zip64=True) as fo:
                shutil.copyfileobj(fi, fo, 8 * 1024 * 1024)


def package_incremental(entries, stage: Path, version: str, max_part: int, old_manifest):
    """返回 (parts, changed_parts)；未变化的组直接沿用旧 manifest 的分卷元数据。"""
    old_by_group = {}
    if old_manifest:
        for p in old_manifest.get("parts", []):
            if isinstance(p, dict) and p.get("group"):
                old_by_group[p["group"]] = p
    parts, changed = [], []
    chunks = chunk_entries(entries, max_part)
    for i, (gid, dest, items) in enumerate(chunks, 1):
        digest = content_digest(items)
        name = part_name(gid, digest)
        old = old_by_group.get(gid)
        if (
            old
            and old.get("name") == name
            and old.get("content_sha") == digest
            and old.get("sha256")
            and old.get("size")
            and isinstance(old.get("files"), list)
        ):
            parts.append(old)
            print(f"  [{i}/{len(chunks)}] 未变化 {name}", flush=True)
            continue
        zpath = stage / name
        write_zip_deterministic(zpath, items)
        part = {
            "group": gid,
            "name": name,
            "size": zpath.stat().st_size,
            "sha256": sha256_file(zpath),
            "content_sha": digest,
            "dest": dest,
            "files": [arc for _, arc in items],
            "files_count": len(items),
            "uncompressed": sum(src.stat().st_size for src, _ in items),
        }
        parts.append(part)
        changed.append(part)
        print(f"  [{i}/{len(chunks)}] 新分卷 {name}  {part['size'] / 1e9:.2f} GB  files={part['files_count']}", flush=True)
    return parts, changed


def run(cmd, **kw):
    print("+", " ".join(str(c) for c in cmd), flush=True)
    return subprocess.run(cmd, check=True, **kw)


def gh_upload_batches(gh, tag, repo, paths, clobber=True):
    for i in range(0, len(paths), 20):
        batch = paths[i:i + 20]
        cmd = [gh, "release", "upload", tag, *batch, "--repo", repo]
        if clobber:
            cmd.append("--clobber")
        run(cmd)


def gh_assets(gh, tag, repo):
    out = subprocess.run([gh, "release", "view", tag, "--repo", repo, "--json", "assets"],
                         check=True, capture_output=True, text=True).stdout
    return [a.get("name", "") for a in json.loads(out or "{}").get("assets", [])]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--workspace", default=str(Path(__file__).resolve().parent.parent))
    ap.add_argument("--root", default=None, help="工作区上级目录（含 行情/），默认 workspace 的上级")
    ap.add_argument("--repo", default=os.environ.get("GH_REPO", DEFAULT_REPO))
    ap.add_argument("--tag", default=DEFAULT_TAG)
    ap.add_argument("--stage", default=None)
    ap.add_argument("--max-part-bytes", type=int, default=MAX_PART)
    ap.add_argument("--previous-manifest", default=None, help="旧 manifest 路径（增量对比/复用旧分卷；默认上传时从 GitHub 拉取）")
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
    chunks = chunk_entries(entries, args.max_part_bytes)
    print(f"工作区：{workspace}")
    print(f"数据文件：{len(entries)} 个，未压缩 {total / 1e9:.2f} GB；版本 {version}；逻辑分组 {len(chunks)} 个")
    if args.dry_run:
        for gid, dest, items in chunks[:8]:
            print(f"  {gid:45s} dest={dest:16s} files={len(items):3d} size={sum(s.stat().st_size for s,_ in items)/1e6:7.1f} MB")
        if len(chunks) > 8:
            print(f"  ... 共 {len(chunks)} 组")
        return

    gh = os.environ.get("GH_BIN", "gh")
    tmp_dir = None
    old_manifest = None
    if args.previous_manifest:
        try:
            old_manifest = json.loads(Path(args.previous_manifest).read_text(encoding="utf-8"))
        except Exception as e:
            print("读取旧 manifest 失败（按首次发布处理）：", e)
    elif not args.skip_upload:
        tmp_dir = tempfile.mkdtemp(prefix="rq-old-manifest-")
        try:
            subprocess.run([gh, "release", "download", args.tag, "--repo", args.repo,
                            "--pattern", MANIFEST_NAME, "--dir", tmp_dir, "--clobber"],
                           check=True, capture_output=True, text=True)
            old_manifest = json.loads((Path(tmp_dir) / MANIFEST_NAME).read_text(encoding="utf-8"))
            print("已获取旧 manifest，用于增量对比：", len(old_manifest.get("parts", [])), "个分卷")
        except Exception:
            old_manifest = None
            print("未找到旧数据 Release/manifest，按首次发布处理")

    stage.mkdir(parents=True, exist_ok=True)
    t0 = time.time()
    parts, changed = package_incremental(entries, stage, version, args.max_part_bytes, old_manifest)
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
    print(f"打包完成：共 {len(parts)} 个分卷，其中新打包/变化 {len(changed)} 个，用时 {time.time() - t0:.1f}s")
    for p in changed:
        print(f"  CHANGED {p['name']}  {p['size'] / 1e9:.2f} GB  files={p['files_count']}  {p['sha256'][:12]}…")
    if args.skip_upload:
        print(f"跳过上传；manifest：{manifest_path}")
        if tmp_dir:
            shutil.rmtree(tmp_dir, ignore_errors=True)
        return

    notes = (
        f"RustQuant 数据包（只保留最新一份，版本 {version}，原始数据版本 {manifest.get('raw_version')}）。\n"
        f"增量内容寻址分卷：共 {len(parts)} 个分卷，未压缩 {total / 1e9:.2f} GB；本次变化 {len(changed)} 个分卷。\n"
        f"桌面端「设置 → 数据更新」读取 {MANIFEST_NAME}，只下载有变化的分卷并校验 SHA-256 后解压。\n"
        f"本 Release 标记为 prerelease，不参与程序更新检查。"
    )
    old_names = set()
    if old_manifest:
        old_names = {p.get("name", "") for p in old_manifest.get("parts", []) if isinstance(p, dict)}
    try:
        subprocess.run([gh, "release", "view", args.tag, "--repo", args.repo],
                       check=True, capture_output=True, text=True)
        exists = True
    except Exception:
        exists = False
    if not exists:
        run([gh, "release", "create", args.tag, "--repo", args.repo, "--target", "main",
             "--prerelease", "--title", f"RustQuant 数据包 {version}", "--notes", notes])
    else:
        run([gh, "release", "edit", args.tag, "--repo", args.repo, "--prerelease",
             "--title", f"RustQuant 数据包 {version}", "--notes", notes])
    # 先传新分卷，最后更新 manifest（客户端不会看到引用缺失资产的 manifest）
    changed_paths = [str(stage / p["name"]) for p in changed]
    if changed_paths:
        gh_upload_batches(gh, args.tag, args.repo, changed_paths)
    run([gh, "release", "upload", args.tag, str(manifest_path), "--repo", args.repo, "--clobber"])
    # 清理不再使用的旧分卷（以及 release 中残留的其它非 manifest 资产）
    keep = {MANIFEST_NAME} | {p["name"] for p in parts}
    try:
        current_assets = gh_assets(gh, args.tag, args.repo)
    except Exception:
        current_assets = []
    for name in current_assets:
        if name and name not in keep:
            run([gh, "release", "delete-asset", args.tag, name, "--repo", args.repo, "--yes"], check=False)
    # 只保留最新数据 Release：删除其它 data-* tag（保留 data-latest）
    out = subprocess.run([gh, "release", "list", "--repo", args.repo, "--limit", "100", "--json", "tagName"],
                         check=True, capture_output=True, text=True).stdout
    for item in json.loads(out or "[]"):
        tag = item.get("tagName", "")
        if tag.startswith("data-") and tag != args.tag:
            run([gh, "release", "delete", tag, "--repo", args.repo, "--yes", "--cleanup-tag"], check=False)
    if not args.keep_stage:
        shutil.rmtree(stage, ignore_errors=True)
    if tmp_dir:
        shutil.rmtree(tmp_dir, ignore_errors=True)
    print(f"数据 Release 发布完成：{args.tag}（本次上传变化分卷 {len(changed)} 个，复用 {len(parts) - len(changed)} 个）")


if __name__ == "__main__":
    main()
