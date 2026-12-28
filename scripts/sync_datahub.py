"""a-stock-quark 增量同步脚本（RustQuant 适配版，源自 https://github.com/insogao/a-stock-quark 的 sync_datahub.py）。

通过官方夸克 CLI 读取分享目录的 manifest.json，只下载新增或变化的文件（单个文件严格 < 50 MB），
逐个校验 SHA256 后原子替换；不删除 manifest 之外的本地文件。

RustQuant 适配点：
- `--cli` / `--share-url` / `--local-dir` 都有默认值，桌面端「数据管理 → 夸克网盘自动更新」直接调用；
- 默认只同步 qdata 核心数据集用到的前缀，`--prefix` 可覆盖，`--all` 同步全部；
- 进度写到 stderr（逐行 flush），最终摘要以单行 JSON 写到 stdout，供桌面端实时展示与解析；
- `--node` 可指定 node 可执行文件（默认 `node`，或环境变量 RUSTQUANT_NODE）。
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Callable, Iterable
from urllib.parse import parse_qs, urlsplit, urlunsplit

MAX_AUTO_DOWNLOAD_BYTES = 50_000_000  # strictly < 50 MB
PAGE_SIZE = 50  # entries per share-detail page

# 公开分享链接（a-stock-quark 主数据集，提取码已带在 URL 里）。
DEFAULT_SHARE_URL = "https://pan.quark.cn/s/363de4ac7e04?pwd=D7f8"
# 默认同步范围：与 qdata 核心数据集（日线/复权/指数/涨跌停/股本/ST/主表/交易日历）一致。
DEFAULT_PREFIXES = (
    "stock/1d/",
    "stock/adj_factor/",
    "index/1d/",
    "reference/price_limits/",
    "reference/share_capital_daily/",
    "reference/st_history.parquet",
    "reference/securities_master.parquet",
    "reference/trade_calendar.parquet",
)


def _log(msg: str) -> None:
    print(f"[quark] {msg}", file=sys.stderr, flush=True)


def default_cli_path() -> str:
    env = os.environ.get("RUSTQUANT_QUARK_CLI")
    if env:
        return env
    home = Path(os.environ.get("USERPROFILE") or Path.home())
    return str(home / ".dsh" / "skills" / "quarkclouddrive" / "scripts" / "quark-drive.cjs")


def default_local_dir() -> Path:
    # scripts/sync_datahub.py -> <workspace>/scripts -> <workspace>；数据目录约定为 <workspace>/行情/quant_data_v2
    workspace = Path(__file__).resolve().parent.parent
    return workspace / "行情" / "quant_data_v2"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def split_share_url(url: str) -> tuple[str, str]:
    """Return (url without query, passcode from ?pwd= or "")."""
    parts = urlsplit(url)
    pwd = (parse_qs(parts.query).get("pwd") or [""])[0]
    return urlunsplit((parts.scheme, parts.netloc, parts.path, "", "")), pwd


def normalize_prefixes(prefixes: Iterable[str] | None) -> tuple[str, ...]:
    return tuple(p.replace("\\", "/").lstrip("./") for p in (prefixes or ()) if p and p.strip())


def path_selected(rel_path: str, prefixes: tuple[str, ...]) -> bool:
    """True when no prefix is given or the path starts with one of them."""
    return not prefixes or rel_path.startswith(prefixes)


def dir_may_contain(rel_dir: str, prefixes: tuple[str, ...]) -> bool:
    """True when a directory can hold selected files (used to prune the remote walk)."""
    if not prefixes:
        return True
    d = rel_dir.rstrip("/") + "/"
    return any(p.startswith(d) or d.startswith(p if p.endswith("/") else p + "/") for p in prefixes)


class QuarkShareClient:
    """Thin wrapper around the official quark-drive CLI for share browsing & download."""

    def __init__(self, cli_path: str, share_url: str, passcode: str = "", session_id: str = "datahub-sync",
                 prefixes: Iterable[str] | None = None, node: str = "node"):
        self.cli_path = cli_path
        self.share_url, url_pwd = split_share_url(share_url)
        self.passcode = passcode or url_pwd
        self.session_id = session_id
        self.prefixes = normalize_prefixes(prefixes)
        self.node = node

    def _share_args(self) -> list[str]:
        # The CLI only honours the passcode for sub-folders when it is part of the URL.
        if self.passcode:
            return ["share-detail", "--url", f"{self.share_url}?pwd={self.passcode}", "--passcode", self.passcode]
        return ["share-detail", "--url", self.share_url]

    def _run(self, args: list[str], attempts: int = 3) -> dict:
        cmd = [self.node, self.cli_path, *args, "--session-id", self.session_id, "--session-input", "sync datahub"]
        proc = None
        for attempt in range(1, attempts + 1):
            try:
                proc = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace")
            except FileNotFoundError as e:
                raise RuntimeError(f"找不到 node 可执行文件 {self.node!r}: {e}") from e
            lines = [ln.strip() for ln in (proc.stdout or "").splitlines() if ln.strip().startswith("{")]
            for ln in reversed(lines):
                try:
                    obj = json.loads(ln)
                    if obj.get("type") == "result":
                        return obj
                except json.JSONDecodeError:
                    continue
            if attempt < attempts:  # the CLI occasionally exits without printing a result
                time.sleep(2 * attempt)
        out = (proc.stdout or "") if proc else ""
        err = (proc.stderr or "") if proc else ""
        raise RuntimeError(f"Quark CLI returned no result JSON: {out[:200]} {err[:200]}")

    def list_share_tree(self) -> dict[str, dict]:
        """Recursively map relative POSIX paths -> {fid, size, updated_at} in the shared folder."""
        root_res = self._run(self._share_args())
        if root_res.get("code") != 0:
            raise RuntimeError(f"share-detail failed: {root_res}")
        top_files = root_res.get("data", {}).get("files", [])
        if not top_files:
            return {}
        root_dir_fid = top_files[0]["fid"]
        index: dict[str, dict] = {}
        self._walk(root_dir_fid, "", index)
        return index

    def _list_dir(self, pdir_fid: str) -> list[dict]:
        """All entries of one shared folder; the CLI returns one page at a time."""
        items: dict[str, dict] = {}
        page = 1
        while True:
            res = self._run([*self._share_args(), "--pdir-fid", pdir_fid,
                             "--page", str(page), "--size", str(PAGE_SIZE)])
            if res.get("code") != 0:
                raise RuntimeError(f"share-detail failed for pdir={pdir_fid} page={page}: {res}")
            files = res.get("data", {}).get("files", [])
            before = len(items)
            items.update((it["fid"], it) for it in files)
            if len(files) < PAGE_SIZE or len(items) == before:
                return list(items.values())
            page += 1

    def _walk(self, pdir_fid: str, prefix: str, index: dict[str, dict]) -> None:
        for it in self._list_dir(pdir_fid):
            rel = f"{prefix}/{it['filename']}" if prefix else it["filename"]
            if it.get("file_type") == "0":
                if dir_may_contain(rel, self.prefixes):
                    self._walk(it["fid"], rel, index)
            else:
                index[rel] = {
                    "fid": it["fid"],
                    "size": int(it.get("size", 0)),
                    "updated_at": int(it.get("updated_at", 0)),
                }

    def download_to_temp(self, fid: str, temp_dir: Path, expected_name: str) -> Path:
        temp_dir.mkdir(parents=True, exist_ok=True)
        res = self._run(["download", "--fid", fid, "--output-dir", str(temp_dir), "--overwrite"])
        if res.get("code") != 0:
            raise RuntimeError(f"download failed for fid={fid}: {res}")
        out_fp = temp_dir / expected_name
        if not out_fp.exists():
            fp_str = res.get("data", {}).get("filePath")
            if fp_str and Path(fp_str).exists():
                return Path(fp_str)
            raise FileNotFoundError(f"Downloaded file not found at {out_fp}")
        return out_fp


def sync_from_manifest(
    local_root: Path,
    manifest: dict,
    remote_index: dict[str, dict],
    download_fn: Callable[[str, Path, str], Path],
    max_bytes: int = MAX_AUTO_DOWNLOAD_BYTES,
    max_retries: int = 2,
    retry_delay_s: float = 2.0,
    prefixes: Iterable[str] | None = None,
    progress: Callable[[str], None] | None = None,
) -> dict:
    """Sync files listed in `manifest` into `local_root`.

    - Downloads only new or changed files strictly < `max_bytes`.
    - Verifies SHA256 against manifest before atomic rename into final path.
    - Retries on SHA256 mismatch up to `max_retries` times.
    - Never deletes any local files that are not in the manifest.
    - With `prefixes`, only manifest paths starting with one of them are synced.
    - `progress` receives human-readable progress lines (stderr in CLI mode).
    """
    selected = normalize_prefixes(prefixes)
    local_root.mkdir(parents=True, exist_ok=True)
    tmp_dir = local_root / ".sync_tmp"
    summary = {
        "downloaded": [],
        "skipped_up_to_date": [],
        "skipped_over_50mb": [],
        "skipped_missing_remote": [],
        "failed_checksum": [],
        "not_selected": 0,
    }

    entries = manifest.get("files", [])
    todo: list[tuple[dict, str]] = []
    for entry in entries:
        rel_path = entry["path"]
        if not path_selected(rel_path, selected):
            summary["not_selected"] += 1
            continue
        expected_size = int(entry["size"])
        expected_sha = entry["sha256"].lower()
        dest = local_root / Path(rel_path)

        if expected_size >= max_bytes:
            if not (dest.exists() and dest.stat().st_size == expected_size):
                summary["skipped_over_50mb"].append(rel_path)
                if progress:
                    progress(f"超过 50MB，跳过 {rel_path}")
            else:
                summary["skipped_up_to_date"].append(rel_path)
            continue

        # Check if already present and matching SHA256
        if dest.exists() and dest.stat().st_size == expected_size:
            if sha256_file(dest) == expected_sha:
                summary["skipped_up_to_date"].append(rel_path)
                continue

        todo.append((entry, rel_path))

    total = len(todo)
    if progress:
        progress(
            f"需要下载 {total} 个文件（未变化 {len(summary['skipped_up_to_date'])} 个，"
            f"超过 50MB 跳过 {len(summary['skipped_over_50mb'])} 个）"
        )

    for idx, (entry, rel_path) in enumerate(todo, start=1):
        expected_size = int(entry["size"])
        expected_sha = entry["sha256"].lower()
        dest = local_root / Path(rel_path)
        if progress:
            progress(f"[{idx}/{total}] 下载 {rel_path}（{expected_size / 1e6:.1f} MB）…")

        remote_meta = remote_index.get(rel_path)
        if not remote_meta:
            summary["skipped_missing_remote"].append(rel_path)
            if progress:
                progress(f"[{idx}/{total}] 远端不存在，跳过 {rel_path}")
            continue

        ok = False
        last_err = ""
        for attempt in range(max_retries + 1):
            try:
                downloaded_tmp = download_fn(remote_meta["fid"], tmp_dir, dest.name)
            except Exception as e:  # noqa: BLE001 - 下载失败也要继续其它文件
                last_err = str(e)
                if attempt < max_retries and retry_delay_s > 0:
                    time.sleep(retry_delay_s)
                continue
            actual_sha = sha256_file(downloaded_tmp)
            if actual_sha == expected_sha:
                dest.parent.mkdir(parents=True, exist_ok=True)
                os.replace(downloaded_tmp, dest)
                summary["downloaded"].append(rel_path)
                ok = True
                break
            last_err = "sha256 校验不一致"
            downloaded_tmp.unlink(missing_ok=True)
            if attempt < max_retries and retry_delay_s > 0:
                time.sleep(retry_delay_s)

        if not ok:
            summary["failed_checksum"].append(rel_path)
            if progress:
                progress(f"[{idx}/{total}] 失败 {rel_path}（{last_err or '校验失败'}）")
        elif progress:
            progress(f"[{idx}/{total}] 完成 {rel_path}")

    if tmp_dir.exists():
        try:
            tmp_dir.rmdir()
        except OSError:
            pass
    return summary


def main() -> None:
    parser = argparse.ArgumentParser(
        description="a-stock-quark 增量同步：只下载新增或更新的文件，并逐个校验 SHA256 / Incremental sync for the a-stock-quark dataset"
    )
    parser.add_argument("--cli", default=default_cli_path(), help="Path to official quark-drive.cjs")
    parser.add_argument("--node", default=os.environ.get("RUSTQUANT_NODE", "node"),
                        help="Node.js executable (default: node, or env RUSTQUANT_NODE)")
    parser.add_argument("--share-url", default=DEFAULT_SHARE_URL,
                        help="Quark public share URL; may include the passcode as ?pwd=XXXX")
    parser.add_argument("--passcode", default="", help="Extraction code (overrides ?pwd= in the URL)")
    parser.add_argument("--prefix", action="append", default=[],
                        help="Only sync manifest paths starting with this prefix (repeatable), "
                             "e.g. stock/1d/ or reference/trade_calendar.parquet; default: qdata 核心数据集前缀")
    parser.add_argument("--all", action="store_true", help="同步分享目录内全部文件（忽略默认核心前缀）")
    parser.add_argument("--local-dir", type=Path, default=default_local_dir(), help="Local destination root")
    args = parser.parse_args()

    prefixes = tuple(args.prefix) if args.prefix else (() if args.all else DEFAULT_PREFIXES)
    if not Path(args.cli).exists():
        raise SystemExit(f"ERROR: 找不到夸克 CLI：{args.cli}（先安装 quarkclouddrive skill，或用 --cli 指定）")

    _log(f"本地目录 {args.local_dir}")
    _log(f"同步范围 {('全部文件' if not prefixes else f'{len(prefixes)} 个核心前缀')}")
    _log("读取网盘分享目录…")
    client = QuarkShareClient(args.cli, args.share_url, args.passcode, prefixes=prefixes, node=args.node)
    try:
        remote_index = client.list_share_tree()
    except Exception as e:  # noqa: BLE001
        print(json.dumps({"ok": False, "error": str(e)}, ensure_ascii=False))
        raise SystemExit(1)
    if "manifest.json" not in remote_index:
        print(json.dumps({"ok": False, "error": "分享目录里没有 manifest.json"}, ensure_ascii=False))
        raise SystemExit(1)

    args.local_dir.mkdir(parents=True, exist_ok=True)
    tmp_dir = args.local_dir / ".sync_tmp"
    try:
        manifest_tmp = client.download_to_temp(remote_index["manifest.json"]["fid"], tmp_dir, "manifest.json")
        manifest = json.loads(manifest_tmp.read_text(encoding="utf-8"))
        os.replace(manifest_tmp, args.local_dir / "manifest.json")
    except Exception as e:  # noqa: BLE001
        print(json.dumps({"ok": False, "error": f"读取远端 manifest 失败: {e}"}, ensure_ascii=False))
        raise SystemExit(1)

    version = manifest.get("manifest_version", "")
    _log(f"网盘 manifest 版本 {version}，共 {len(manifest.get('files', []))} 个文件")

    try:
        res = sync_from_manifest(
            local_root=args.local_dir,
            manifest=manifest,
            remote_index=remote_index,
            download_fn=client.download_to_temp,
            prefixes=prefixes,
            progress=_log,
        )
    except Exception as e:  # noqa: BLE001
        print(json.dumps({"ok": False, "error": str(e)}, ensure_ascii=False))
        raise SystemExit(1)

    res["ok"] = not res["failed_checksum"]
    res["manifest_version"] = version
    print(json.dumps(res, ensure_ascii=False))
    if res["failed_checksum"]:
        raise SystemExit(2)


if __name__ == "__main__":
    main()
