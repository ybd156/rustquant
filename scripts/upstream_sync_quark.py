#!/usr/bin/env python3
"""夸克网盘数据上游同步：查询 insogao/a-stock-quark 最新 commit 与关键文件指纹，
更新 crates/qdesk/UPSTREAM_QUARK.json（commit / 文件 sha256 / 检查时间），并输出 PR 描述。

只读 GitHub 公开 API（不下载仓库压缩包、不写任何二进制）；由
.github/workflows/upstream-sync-quark.yml 每周运行。
注意：本脚本**不会**自动改写 scripts/sync_datahub.py——上游 sync_datahub.py 变化时在 PR 描述里
标 ⚠，由人工复核后按 crates/qdesk/README.md「夸克网盘自动更新」一节同步适配。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

REPO = "insogao/a-stock-quark"
API = "https://api.github.com"
TRACKED = [
    "sync_datahub.py",
    "test_sync_datahub.py",
    "data_status.json",
    "README.md",
]
# 这些文件的指纹变化意味着网盘目录结构 / 同步协议 / 分享链接可能改变，PR 里需要醒目提示。
CRITICAL = {"sync_datahub.py", "data_status.json"}


def now_utc() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def fetch_json(url: str, token: str | None) -> object:
    req = urllib.request.Request(
        url,
        headers={"Accept": "application/vnd.github+json", "User-Agent": "rustquant-upstream-sync"},
    )
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def fetch_bytes(url: str, token: str | None) -> bytes | None:
    req = urllib.request.Request(url, headers={"User-Agent": "rustquant-upstream-sync"})
    if token and url.startswith("https://api.github.com"):
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            return resp.read()
    except urllib.error.HTTPError:
        return None


def sync(manifest_path: Path, token: str | None) -> tuple[dict, list[str], bool, bool]:
    old = json.loads(manifest_path.read_text(encoding="utf-8"))
    new = json.loads(json.dumps(old))
    notes: list[str] = []
    critical_changed = False
    ts = now_utc()

    try:
        commits = fetch_json(f"{API}/repos/{REPO}/commits?per_page=1", token)
        if not isinstance(commits, list) or not commits:
            raise RuntimeError("commits 返回为空")
        c = commits[0]
        commit = c.get("sha", "")
        commit_date = ((c.get("commit", {}) or {}).get("committer", {}) or {}).get("date")
        msg = (((c.get("commit", {}) or {}).get("message") or "").splitlines() or [""])[0]

        up = new.setdefault("a_stock_quark", {})
        old_up = old.get("a_stock_quark") or {}
        if commit and commit != old_up.get("commit"):
            notes.append(
                f"- a-stock-quark 新 commit：`{old_up.get('commit') or '—'}` → `{commit}`（{msg}）"
            )
        up["repo"] = REPO
        up["commit"] = commit
        up["commit_date"] = commit_date
        up["commit_message"] = msg
        up["checked_at"] = ts

        files = up.setdefault("files", {})
        old_files = old_up.get("files") or {}
        for rel in TRACKED:
            blob = fetch_bytes(f"https://raw.githubusercontent.com/{REPO}/{commit}/{rel}", token)
            if blob is None:
                notes.append(f"- 文件拉取失败：`{rel}`（可能已被上游移动 / 改名）")
                continue
            sha = hashlib.sha256(blob).hexdigest()
            prev = old_files.get(rel) or {}
            if prev.get("sha256") and prev["sha256"] != sha:
                mark = "⚠ " if rel in CRITICAL else ""
                if rel in CRITICAL:
                    critical_changed = True
                notes.append(f"- {mark}`{rel}` 指纹变化：`{prev['sha256'][:12]}…` → `{sha[:12]}…`")
            entry = dict(prev)
            entry["sha256"] = sha
            entry["size"] = len(blob)
            files[rel] = entry

        # data_status.json 里的最新数据日期 / manifest 版本（便于人工确认上游数据是否在更新）
        ds = fetch_bytes(
            f"https://raw.githubusercontent.com/{REPO}/{commit}/data_status.json", token
        )
        if ds is not None:
            try:
                status = json.loads(ds.decode("utf-8"))
                up["data_latest_date"] = status.get("latest_date")
                up["data_manifest_version"] = status.get("manifest_version")
                up["data_updated_at"] = status.get("updated_at")
            except ValueError:
                pass
    except Exception as e:  # noqa: BLE001
        notes.append(f"- a-stock-quark 查询失败：{e}")

    changed = new != old
    if changed:
        new["updated_at"] = ts
    return new, notes, changed, critical_changed


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--manifest", default="crates/qdesk/UPSTREAM_QUARK.json")
    ap.add_argument("--body-out", default="upstream-sync-quark-body.md")
    args = ap.parse_args()

    manifest_path = Path(args.manifest)
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    new, notes, changed, critical_changed = sync(manifest_path, token)

    if changed:
        manifest_path.write_text(json.dumps(new, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    lines = ["## 夸克网盘数据上游自动同步", "", f"检查时间：{now_utc()}", ""]
    if changed:
        lines.append("### 变更")
        lines += notes or ["- UPSTREAM_QUARK.json 字段更新"]
        lines.append("")
        lines.append("### 涉及文件")
        lines.append("- `crates/qdesk/UPSTREAM_QUARK.json`")
    else:
        lines.append("上游无变化（`crates/qdesk/UPSTREAM_QUARK.json` 未修改）。")
    if critical_changed:
        lines += [
            "",
            "### ⚠ 需要人工复核",
            "`sync_datahub.py` / `data_status.json` 指纹变化：可能涉及网盘目录结构、分享链接或同步协议。",
            "对照上游 `sync_datahub.py` 与 `rustquant/scripts/sync_datahub.py`（适配版：默认前缀、`--cli/--node`、",
            "单行 JSON 摘要与进度输出），必要时同步修改后重跑 `scripts/test_sync_datahub.py`。",
        ]
    lines += [
        "",
        "> 本 PR 由 `.github/workflows/upstream-sync-quark.yml` 自动生成；不含任何数据文件或二进制。",
    ]
    Path(args.body_out).write_text("\n".join(lines) + "\n", encoding="utf-8")

    out = os.environ.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a", encoding="utf-8") as f:
            f.write(f"changed={'true' if changed else 'false'}\n")
            f.write(f"critical_changed={'true' if critical_changed else 'false'}\n")
    print(f"changed={changed} critical_changed={critical_changed}")
    for n in notes:
        print(n)
    return 0


if __name__ == "__main__":
    sys.exit(main())
