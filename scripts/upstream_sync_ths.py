#!/usr/bin/env python3
"""同花顺上游同步：查询 luffy953/ths-trade 最新 commit 与 jyApiZx/thsapi 最新 release，
更新 crates/qths/UPSTREAM.json（版本 / 资产 URL / sha256 / 时间），并输出 PR 描述。

只读 GitHub 公开 API；不把任何二进制写入仓库（sha256 优先取 release asset 的 digest 字段，
缺失时下载到临时目录计算后即删）。由 .github/workflows/upstream-sync-ths.yml 每周运行。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import tempfile
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

THS_TRADE_REPO = "luffy953/ths-trade"
THS_TRADE_BRANCH = "main"
THSAPI_REPO = "jyApiZx/thsapi"
API = "https://api.github.com"


def now_utc() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def fetch_json(url: str, token: str | None) -> object:
    req = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json", "User-Agent": "rustquant-upstream-sync"})
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def fetch_text(url: str, token: str | None) -> str | None:
    req = urllib.request.Request(url, headers={"User-Agent": "rustquant-upstream-sync"})
    if token and url.startswith("https://api.github.com"):
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError:
        return None


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def sha256_url(url: str, token: str | None) -> str:
    """下载到临时文件计算 sha256（不进仓库），随后删除。"""
    req = urllib.request.Request(url, headers={"User-Agent": "rustquant-upstream-sync"})
    if token and url.startswith("https://api.github.com"):
        req.add_header("Authorization", f"Bearer {token}")
    h = hashlib.sha256()
    fd, tmp = tempfile.mkstemp(prefix="thsapi-", suffix=".zip")
    try:
        with os.fdopen(fd, "wb") as f, urllib.request.urlopen(req, timeout=120) as resp:
            while True:
                chunk = resp.read(1 << 16)
                if not chunk:
                    break
                f.write(chunk)
                h.update(chunk)
        return h.hexdigest()
    finally:
        try:
            os.remove(tmp)
        except OSError:
            pass


def parse_endpoints(readme: str) -> list[str]:
    out: list[str] = []
    for line in readme.splitlines():
        s = line.strip().strip("|` ").strip()
        up = s.upper()
        if up.startswith("GET /V1/") or up.startswith("POST /V1/"):
            tok = s.split()[0].upper() + " " + s.split()[1]
            if tok not in out:
                out.append(tok)
    return out


def sync(manifest_path: Path, token: str | None) -> tuple[dict, list[str], bool, bool]:
    old = json.loads(manifest_path.read_text(encoding="utf-8"))
    new = json.loads(json.dumps(old))
    notes: list[str] = []
    api_doc_changed = False
    ts = now_utc()

    # ---- luffy953/ths-trade ----
    try:
        commits = fetch_json(f"{API}/repos/{THS_TRADE_REPO}/commits?sha={THS_TRADE_BRANCH}&per_page=1", token)
        if isinstance(commits, list) and commits:
            c = commits[0]
            commit = c.get("sha", "")
            date = (c.get("commit", {}).get("committer", {}) or {}).get("date")
            msg = ((c.get("commit", {}).get("message") or "").splitlines() or [""])[0]
            tt = new.setdefault("ths_trade", {})
            old_commit = (old.get("ths_trade") or {}).get("commit")
            if commit and commit != old_commit:
                notes.append(f"- ths-trade 新 commit：`{old_commit or '—'}` → `{commit}`（{msg}）")
            tt["repo"] = THS_TRADE_REPO
            tt["branch"] = THS_TRADE_BRANCH
            tt["commit"] = commit
            tt["commit_date"] = date
            tt["commit_message"] = msg
            tt["checked_at"] = ts
            # README / sdk 指纹：变化说明 API 文档可能有变，PR 描述里标出
            readme = fetch_text(f"https://raw.githubusercontent.com/{THS_TRADE_REPO}/{commit}/README.md", token)
            sdk = fetch_text(f"https://raw.githubusercontent.com/{THS_TRADE_REPO}/{commit}/sdk/shipan.py", token)
            if readme is not None:
                rh = sha256_text(readme)
                if tt.get("readme_sha256") and tt["readme_sha256"] != rh:
                    api_doc_changed = True
                    notes.append("- ⚠ ths-trade README.md 有变化（可能涉及 API 文档 / 接口说明），请核对 qths 客户端与 `UPSTREAM.json` 的 `endpoints`。")
                tt["readme_sha256"] = rh
                eps = parse_endpoints(readme)
                if eps:
                    old_eps = set(tt.get("endpoints") or [])
                    if old_eps and old_eps != set(eps):
                        api_doc_changed = True
                        added = sorted(set(eps) - old_eps)
                        removed = sorted(old_eps - set(eps))
                        notes.append(f"- ⚠ 接口列表变化：新增 {added or '无'}；移除 {removed or '无'}")
                    tt["endpoints"] = eps
            if sdk is not None:
                sh = sha256_text(sdk)
                if tt.get("sdk_sha256") and tt["sdk_sha256"] != sh:
                    api_doc_changed = True
                    notes.append("- ⚠ ths-trade sdk/shipan.py 有变化（Python SDK 调用方式可能改变），请核对请求 / 响应字段。")
                tt["sdk_sha256"] = sh
            tt.setdefault("gateway_default_url", "http://127.0.0.1:19312")
            tt.setdefault("gateway_distributed_by_author", True)
    except Exception as e:  # noqa: BLE001
        notes.append(f"- ths-trade 查询失败：{e}")

    # ---- jyApiZx/thsapi ----
    try:
        rel = fetch_json(f"{API}/repos/{THSAPI_REPO}/releases/latest", token)
        if isinstance(rel, dict):
            tag = rel.get("tag_name") or ""
            ta = new.setdefault("thsapi", {})
            old_tag = (old.get("thsapi") or {}).get("release_tag")
            if tag and tag != old_tag:
                notes.append(f"- thsapi 新版本：`{old_tag or '—'}` → `{tag}`")
            ta["repo"] = THSAPI_REPO
            ta["release_tag"] = tag
            ta["published_at"] = rel.get("published_at")
            ta["checked_at"] = ts
            old_assets = (old.get("thsapi") or {}).get("assets") or {}
            assets = {}
            for key in ("x64", "x32"):
                cand = None
                for a in rel.get("assets") or []:
                    name = a.get("name") or ""
                    if f"_{key}" in name and name.endswith(".zip"):
                        cand = a
                        break
                if not cand:
                    continue
                digest = (cand.get("digest") or "").strip()
                sha = digest.split(":", 1)[1] if digest.startswith("sha256:") else ""
                if not sha:
                    prev = old_assets.get(key) or {}
                    if prev.get("name") == cand.get("name") and prev.get("sha256"):
                        sha = prev["sha256"]
                    else:
                        try:
                            sha = sha256_url(cand.get("browser_download_url", ""), token)
                        except Exception as e:  # noqa: BLE001
                            notes.append(f"- thsapi {key} 资产 sha256 计算失败：{e}")
                assets[key] = {
                    "name": cand.get("name", ""),
                    "url": cand.get("browser_download_url", ""),
                    "sha256": sha,
                    "size": cand.get("size", 0),
                }
                prev = old_assets.get(key) or {}
                if prev and prev.get("sha256") and sha and prev.get("sha256") != sha:
                    notes.append(f"- ⚠ thsapi {key} 资产 sha256 变化：`{prev.get('sha256')[:12]}…` → `{sha[:12]}…`")
            if assets:
                ta["assets"] = assets
    except Exception as e:  # noqa: BLE001
        notes.append(f"- thsapi 查询失败：{e}")

    changed = new != old
    if changed:
        new["updated_at"] = ts
    return new, notes, changed, api_doc_changed


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--manifest", default="crates/qths/UPSTREAM.json")
    ap.add_argument("--body-out", default="upstream-sync-ths-body.md")
    args = ap.parse_args()

    manifest_path = Path(args.manifest)
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    new, notes, changed, api_doc_changed = sync(manifest_path, token)

    if changed:
        manifest_path.write_text(json.dumps(new, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    lines = ["## 同花顺上游自动同步", "", f"检查时间：{now_utc()}", ""]
    if changed:
        lines.append("### 变更")
        lines += notes or ["- UPSTREAM.json 字段更新"]
        lines.append("")
        lines.append("### 涉及文件")
        lines.append("- `crates/qths/UPSTREAM.json`")
    else:
        lines.append("上游无变化（`crates/qths/UPSTREAM.json` 未修改）。")
    if api_doc_changed:
        lines += ["", "### ⚠ API 文档 / SDK 变化", "ths-trade README 或 sdk/shipan.py 指纹变化，请人工核对 `qths` 客户端请求 / 响应字段是否仍与上游一致。"]
    lines += ["", "> 本 PR 由 `.github/workflows/upstream-sync-ths.yml` 自动生成；不包含任何二进制文件（thsapi 发行版由桌面端「同花顺连接」页按需下载到 `.cache/upstream/thsapi/`）。"]
    Path(args.body_out).write_text("\n".join(lines) + "\n", encoding="utf-8")

    out = os.environ.get("GITHUB_OUTPUT")
    if out:
        with open(out, "a", encoding="utf-8") as f:
            f.write(f"changed={'true' if changed else 'false'}\n")
            f.write(f"api_doc_changed={'true' if api_doc_changed else 'false'}\n")
    print(f"changed={changed} api_doc_changed={api_doc_changed}")
    for n in notes:
        print(n)
    return 0


if __name__ == "__main__":
    sys.exit(main())
