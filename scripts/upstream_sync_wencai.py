#!/usr/bin/env python3
"""问财上游同步：查询 HeRiki/pywencai-enhanced 最新 commit，更新 crates/qwencai/UPSTREAM.json
（commit / 文件 sha256 / 检查时间），并输出 PR 描述。

只读 GitHub 公开 API（不下载仓库压缩包、不写任何二进制）；由
.github/workflows/upstream-sync-wencai.yml 每周运行。
注意：本脚本**不会**自动改写 vendor 的 hexin-v.js——上游 hexin-v.js 指纹变化时在 PR 描述里
标 ⚠，由人工复核后按 crates/qwencai/README.md「上游同步」一节的步骤重新裁剪/替换。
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

REPO = "HeRiki/pywencai-enhanced"
API = "https://api.github.com"
TRACKED = [
    "src/pywencai/wencai.py",
    "src/pywencai/headers.py",
    "src/pywencai/convert.py",
    "src/pywencai/hexin-v.js",
    "src/pywencai/hexin-v.bundle.js",
]
# 这些文件的指纹变化意味着接口 / token 算法可能改变，PR 里需要醒目提示。
CRITICAL = {"src/pywencai/wencai.py", "src/pywencai/hexin-v.js"}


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

        up = new.setdefault("pywencai_enhanced", {})
        old_up = old.get("pywencai_enhanced") or {}
        if commit and commit != old_up.get("commit"):
            notes.append(
                f"- pywencai-enhanced 新 commit：`{old_up.get('commit') or '—'}` → `{commit}`（{msg}）"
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
    except Exception as e:  # noqa: BLE001
        notes.append(f"- pywencai-enhanced 查询失败：{e}")

    changed = new != old
    if changed:
        new["updated_at"] = ts
    return new, notes, changed, critical_changed


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--manifest", default="crates/qwencai/UPSTREAM.json")
    ap.add_argument("--body-out", default="upstream-sync-wencai-body.md")
    args = ap.parse_args()

    manifest_path = Path(args.manifest)
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    new, notes, changed, critical_changed = sync(manifest_path, token)

    if changed:
        manifest_path.write_text(json.dumps(new, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    lines = ["## 问财上游自动同步", "", f"检查时间：{now_utc()}", ""]
    if changed:
        lines.append("### 变更")
        lines += notes or ["- UPSTREAM.json 字段更新"]
        lines.append("")
        lines.append("### 涉及文件")
        lines.append("- `crates/qwencai/UPSTREAM.json`")
    else:
        lines.append("上游无变化（`crates/qwencai/UPSTREAM.json` 未修改）。")
    if critical_changed:
        lines += [
            "",
            "### ⚠ 需要人工复核",
            "`wencai.py` / `hexin-v.js` 指纹变化：可能涉及接口路径、请求参数或 token 算法。",
            "按 `crates/qwencai/README.md`「上游同步」一节核对 `client.rs` / `parse.rs`，",
            "并在本机（Node + curl）实测 robot / landing 两个接口后再合并。",
        ]
    lines += [
        "",
        "> 本 PR 由 `.github/workflows/upstream-sync-wencai.yml` 自动生成；不含 vendor JS（vendor 文件在 `crates/qwencai/src/vendor/`，人工同步）。",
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
