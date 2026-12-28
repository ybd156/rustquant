#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""ext_data 扩展数据补采（t43 P0 + t44 P1/P2）：可转债估值 / 龙虎榜 / 资金流历史 / 北向历史 / 关注度快照。

用法（仅标准库 urllib + bin/duckdb.dll 落 parquet，本机无 pyarrow/pandas）：
  python scripts/upstream_sync_ext.py --what moneyflow --since 2025-12-01   # 新浪资金流近 1 年（page1 num=1000 实测覆盖约 4 年）
  python scripts/upstream_sync_ext.py --what north                          # 北向 2014-11-17 起全量 + 季度持仓快照
  python scripts/upstream_sync_ext.py --what attention                      # 人气榜/热榜当日快照（前向积累）
  python scripts/upstream_sync_ext.py --what cb --since 2025-12-01          # 可转债转股价值/溢价率/双低（回填 cb_daily_panel 4 列 + 刷新 cb_list）
  python scripts/upstream_sync_ext.py --what lhb --since 2025-12-01         # 龙虎榜明细/机构/营业部（按年落 ext_data/lhb/lhb_*_YYYY.parquet）
  python scripts/upstream_sync_ext.py --what cb_terms                       # 可转债条款快照（强赎/下修/回售/到期/剩余规模，t55，增量）
  python scripts/upstream_sync_ext.py --what all --since 2025-12-01         # 全部（cb + cb_terms + lhb + moneyflow + north + attention）

落盘（<data-root>/ext_data/，默认 <workspace>/行情/quant_data_v2，可用 --data-root 或 RUSTQUANT_DATA_ROOT 覆盖）：
  cb/cb_daily_panel.parquet              回填 conv_value, premium, transfer_price, dual_low（原 4 列全空）
  cb/cb_list.parquet                     刷新当前转股价 TRANSFER_PRICE <- TRANSFER_VALUE 等字段
  cb/cb_terms.parquet                    可转债条款快照（t55，key=zcode，asof_date=采集日）：集思录 redeem_list/adjust_list/huishou_list + adj_logs 最新下修 + 东财 RPT_BOND_CB_LIST SH/HS 系列
                                          列见 CB_TERMS_COLUMNS；快照字段只可 as-of asof_date 使用，历史回测用 redeem_notice_date/put_notice_date/meeting_date/effective_date 按日截断
  cb/cb_adjust_logs.parquet              下修历史（t55，key=zcode+meeting_date）：股东大会日/下修前/后转股价/新转股价生效日/下修底价
  lhb/lhb_detail_YYYY.parquet            龙虎榜明细（白名单 26 列，含 TRADE_ID；剔除 D1..D30 涨跌幅等未来函数）
  lhb/lhb_org_YYYY.parquet               机构席位买卖（白名单 19 列；key=日期+代码+EXPLANATION）
  lhb/lhb_seat_YYYY.parquet              营业部买卖两侧合并（direction=buy/sell；key 见 LHB_SEAT_KEY）
  moneyflow/mf_daily_YYYY.parquet        列：date, code, symbol, close, pct_chg, turnover, netamount, ratioamount,
                                             r0_net, r0_ratio, r0x_ratio, cnt_r0x_ratio, cate_ra, cate_na
  northbound/north_deal_YYYY.parquet     列：date, mutual_type, net_deal_amt, buy_amt, sell_amt, deal_amt,
                                             accum_deal_amt, hold_market_cap, deal_num, lead_stock_code,
                                             lead_stock_name, index_close_price, index_change_rate, ls_change_rate,
                                             quota_balance_text
  northbound/north_hold_YYYYQq.parquet   列：date, code, secucode, name, mutual_type, close, change_rate, hold_shares,
                                             hold_market_cap, a_shares_ratio, hold_shares_ratio, free_shares_ratio,
                                             total_shares_ratio, hold_mktcap_chg1, hold_mktcap_chg5, hold_mktcap_chg10
  attention/em_pop_YYYYMMDD.parquet      列：date, rank, symbol, code, name, rc, his_rc
  attention/ths_hot_YYYYMMDD.parquet     列：date, rank, symbol, code, name, rate, rise_and_fall, hot_rank_chg,
                                             concept_tag, popularity_tag, analyse_title

口径备注：
  - 新浪 MoneyFlow.ssl_qsfx_zjlrqs：netamount=净流入（元，全部成交口径）；ratioamount=netamount/成交额（小数，
    实测 600000 2026-12-25：netamount 82,964,400.69 / 成交额 438,503,617 = 0.189199 与 ratioamount 完全一致）；
    r0_net=超大单净额（元）；changeratio 为小数（0.00832562=+0.83%），pct_chg 存百分数；turnover 存新浪原始值。
  - 东财 RPT_MUTUAL_DEAL_HISTORY：MUTUAL_TYPE="001" 沪股通 / "003" 深股通；2024-08-19 起 NET_DEAL_AMT/BUY_AMT/
    SELL_AMT/ACCUM_DEAL_AMT/HOLD_MARKET_CAP 为 null，仅 DEAL_AMT/DEAL_NUM 仍有值（落库保留 null，因子脚本需自行规避）。
  - 关注度：东财人气榜 getAllCurrentList 仅 Top100（无历史）；同花顺热榜仅当前快照；只能前向积累。
  - 不触碰东财 push2his 日线资金流（实测连续 3 次即断连封 IP 数分钟）。

限速：新浪 0.3 s/请求（默认 4 线程并发，失败指数退避 2/4/8 s 共 3 次）；东财 datacenter 0.6 s/请求（单线程）。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import threading
import time
import urllib.parse
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import date, timedelta
from pathlib import Path
from typing import Any, Iterable

REPO = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "scripts" / "research"))
from ddb import query as duck_query  # noqa: E402

UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) rustquant-ext-sync"

SINA_MF_URL = (
    "https://vip.stock.finance.sina.com.cn/quotes_service/api/json_v2.php/"
    "MoneyFlow.ssl_qsfx_zjlrqs?page={page}&num={num}&sort=opendate&asc=0&daima={daima}"
)
DC_URL = "https://datacenter-web.eastmoney.com/api/data/v1/get"
DC_TOKEN = "894050c76af8597a853f5b408b759f5d"
EM_POP_URL = "https://emappdata.eastmoney.com/stockrank/getAllCurrentList"
EM_POP_BODY = {
    "appId": "appId01",
    "globalId": "786e4c21-70dc-435a-93bb-38",
    "marketType": "",
    "pageNo": 1,
    "pageSize": 100,
}
THS_HOT_URL = (
    "https://dq.10jqka.com.cn/fuyao/hot_list_data/out/hot_list/v1/stock"
    "?stock_type=a&type=hour&list_type=normal"
)


def _log(msg: str) -> None:
    print(f"[ext] {msg}", file=sys.stderr, flush=True)


def _p(path: Path) -> str:
    return str(path).replace("\\", "/")


def default_data_root() -> Path:
    env = os.environ.get("RUSTQUANT_DATA_ROOT")
    if env:
        return Path(env)
    return REPO.parent / "行情" / "quant_data_v2"


def duck(sql: str) -> list[tuple]:
    return duck_query(sql, ":memory:")


def http_bytes(
    url: str,
    headers: dict[str, str] | None = None,
    data: bytes | None = None,
    timeout: int = 25,
    retries: int = 3,
    backoff: tuple[float, ...] = (2.0, 4.0, 8.0),
) -> bytes:
    """GET/POST 字节流；失败按 2/4/8 s 指数退避，最多 retries 次。"""
    h = {"User-Agent": UA, "Accept": "*/*"}
    h.update(headers or {})
    last: Exception | None = None
    for attempt in range(retries):
        try:
            req = urllib.request.Request(url, headers=h, data=data)
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read()
        except Exception as e:  # noqa: BLE001 - 网络异常统一重试
            last = e
            if attempt < retries - 1:
                time.sleep(backoff[min(attempt, len(backoff) - 1)])
    raise RuntimeError(f"请求失败（{retries} 次）{url[:160]}: {last}")


class JsonlBuckets:
    """按 key 分桶写 JSONL（每桶一个文件），供 DuckDB 转 parquet。"""

    def __init__(self, tmp_dir: Path, prefix: str):
        self.tmp_dir = tmp_dir
        self.prefix = prefix
        self.tmp_dir.mkdir(parents=True, exist_ok=True)
        self.lock = threading.Lock()
        self.handles: dict[str, Any] = {}
        self.counts: dict[str, int] = {}

    def path(self, key: str) -> Path:
        return self.tmp_dir / f"{self.prefix}_{key}.jsonl"

    def write(self, key: str, obj: dict) -> None:
        with self.lock:
            fh = self.handles.get(key)
            if fh is None:
                fh = self.path(key).open("w", encoding="utf-8", newline="\n")
                self.handles[key] = fh
            fh.write(json.dumps(obj, ensure_ascii=False) + "\n")
            self.counts[key] = self.counts.get(key, 0) + 1

    def close(self) -> None:
        for fh in self.handles.values():
            fh.close()
        self.handles.clear()


def jsonl_to_parquet(jsonl: Path, parquet: Path, columns: dict[str, str]) -> int:
    """JSONL → parquet（显式列类型，避免 code 前导零被推断成整数）。"""
    if not jsonl.is_file() or jsonl.stat().st_size == 0:
        return 0
    cols = ", ".join(f"'{k}': '{v}'" for k, v in columns.items())
    parquet.parent.mkdir(parents=True, exist_ok=True)
    tmp = parquet.with_suffix(".parquet.tmp")
    sql = (
        f"COPY (SELECT * FROM read_json('{_p(jsonl)}', format='newline_delimited', columns={{{cols}}})) "
        f"TO '{_p(tmp)}' (FORMAT PARQUET)"
    )
    duck(sql)
    os.replace(tmp, parquet)
    n = duck(f"SELECT COUNT(*) FROM read_parquet('{_p(parquet)}')")
    return int(n[0][0]) if n else 0


def _to_float(v: Any) -> float | None:
    if v is None or v == "":
        return None
    try:
        return float(v)
    except (TypeError, ValueError):
        return None


def _to_int(v: Any) -> int | None:
    if v is None or v == "":
        return None
    try:
        return int(float(v))
    except (TypeError, ValueError):
        return None


def load_master(root: Path) -> tuple[list[tuple[str, str, str]], dict[str, tuple[str, str]]]:
    """返回 ([(code, symbol, exchange)], {code: (symbol, name)})。"""
    master = root / "reference" / "securities_master.parquet"
    rows = duck(
        f"SELECT code, symbol, exchange, name_latest FROM read_parquet('{_p(master)}') ORDER BY symbol"
    )
    universe: list[tuple[str, str, str]] = []
    by_code: dict[str, tuple[str, str]] = {}
    for code, symbol, exchange, name in rows:
        by_code[code] = (symbol, name or "")
        if exchange != "XSHE" and code.startswith("200"):
            continue
        universe.append((code, symbol, exchange))
    return universe, by_code


# ---------------------------------------------------------------------------
# 1) 资金流历史：新浪 MoneyFlow.ssl_qsfx_zjlrqs（2010-03-01 起）
# ---------------------------------------------------------------------------

MF_COLUMNS = {
    "date": "DATE",
    "code": "VARCHAR",
    "symbol": "VARCHAR",
    "close": "DOUBLE",
    "pct_chg": "DOUBLE",
    "turnover": "DOUBLE",
    "netamount": "DOUBLE",
    "ratioamount": "DOUBLE",
    "r0_net": "DOUBLE",
    "r0_ratio": "DOUBLE",
    "r0x_ratio": "DOUBLE",
    "cnt_r0x_ratio": "DOUBLE",
    "cate_ra": "DOUBLE",
    "cate_na": "DOUBLE",
}


def sina_daima(exchange: str, code: str) -> str | None:
    prefix = {"XSHG": "sh", "XSHE": "sz", "XBSE": "bj"}.get(exchange)
    return f"{prefix}{code}" if prefix else None


def fetch_moneyflow_one(
    code: str,
    symbol: str,
    exchange: str,
    since: str,
    num: int,
    max_pages: int,
    interval: float,
) -> list[dict]:
    daima = sina_daima(exchange, code)
    if not daima:
        return []
    out: list[dict] = []
    for page in range(1, max_pages + 1):
        url = SINA_MF_URL.format(page=page, num=num, daima=daima)
        raw = http_bytes(url)
        text = raw.decode("utf-8", "replace").strip()
        if not text or text in ("null", "[]"):
            break
        rows = json.loads(text)
        if not isinstance(rows, list) or not rows:
            break
        reached_since = False
        for r in rows:
            d = r.get("opendate")
            if not d or d < since:
                reached_since = True
                continue
            chg = _to_float(r.get("changeratio"))
            out.append(
                {
                    "date": d,
                    "code": code,
                    "symbol": symbol,
                    "close": _to_float(r.get("trade")),
                    "pct_chg": None if chg is None else round(chg * 100.0, 6),
                    "turnover": _to_float(r.get("turnover")),
                    "netamount": _to_float(r.get("netamount")),
                    "ratioamount": _to_float(r.get("ratioamount")),
                    "r0_net": _to_float(r.get("r0_net")),
                    "r0_ratio": _to_float(r.get("r0_ratio")),
                    "r0x_ratio": _to_float(r.get("r0x_ratio")),
                    "cnt_r0x_ratio": _to_float(r.get("cnt_r0x_ratio")),
                    "cate_ra": _to_float(r.get("cate_ra")),
                    "cate_na": _to_float(r.get("cate_na")),
                }
            )
        if reached_since or len(rows) < num:
            break
        time.sleep(interval)
    time.sleep(interval)
    return out


def run_moneyflow(
    root: Path,
    since: str,
    num: int,
    max_pages: int,
    workers: int,
    interval: float,
    limit: int,
    keep_jsonl: bool,
) -> None:
    out_dir = root / "ext_data" / "moneyflow"
    tmp_dir = out_dir / "_tmp"
    universe, _ = load_master(root)
    targets = [(c, s, e) for (c, s, e) in universe if e in ("XSHG", "XSHE", "XBSE")]
    if limit > 0:
        targets = targets[:limit]
    _log(f"moneyflow: {len(targets)} 只（since={since} num={num} workers={workers}）")
    buckets = JsonlBuckets(tmp_dir, "mf")
    t0 = time.time()
    done = 0
    failed: list[tuple[str, str]] = []
    rows_total = 0
    with ThreadPoolExecutor(max_workers=workers) as ex:
        futs = {
            ex.submit(fetch_moneyflow_one, c, s, e, since, num, max_pages, interval): (c, s)
            for (c, s, e) in targets
        }
        for fut in as_completed(futs):
            code, symbol = futs[fut]
            try:
                recs = fut.result()
            except Exception as e:  # noqa: BLE001
                failed.append((symbol, str(e)[:200]))
                recs = []
            for rec in recs:
                buckets.write(rec["date"][:4], rec)
            rows_total += len(recs)
            done += 1
            if done % 250 == 0 or done == len(targets):
                el = time.time() - t0
                _log(
                    f"moneyflow: {done}/{len(targets)} 行={rows_total} 失败={len(failed)} "
                    f"耗时={el:.0f}s ({done / max(el, 1e-9):.1f} 只/s)"
                )
    buckets.close()
    files = 0
    for key in sorted(buckets.counts):
        jsonl = buckets.path(key)
        parquet = out_dir / f"mf_daily_{key}.parquet"
        n = jsonl_to_parquet(jsonl, parquet, MF_COLUMNS)
        files += 1
        _log(f"moneyflow: 写入 {parquet.name} 行={n}")
    if not keep_jsonl:
        for p in tmp_dir.glob("mf_*.jsonl"):
            p.unlink()
        try:
            tmp_dir.rmdir()
        except OSError:
            pass
    _log(
        f"moneyflow 完成：{done} 只 / {rows_total} 行 / {files} 个年文件 / 失败 {len(failed)} / 耗时 {time.time() - t0:.0f}s"
    )
    if failed:
        (out_dir / "mf_fails.json").write_text(
            json.dumps([{"symbol": s, "error": e} for s, e in failed], ensure_ascii=False, indent=1),
            encoding="utf-8",
        )


# ---------------------------------------------------------------------------
# 2) 北向历史：东财 RPT_MUTUAL_DEAL_HISTORY + RPT_MUTUAL_HOLDSTOCKNORTH_STA
# ---------------------------------------------------------------------------

NORTH_DEAL_COLUMNS = {
    "date": "DATE",
    "mutual_type": "VARCHAR",
    "net_deal_amt": "DOUBLE",
    "buy_amt": "DOUBLE",
    "sell_amt": "DOUBLE",
    "deal_amt": "DOUBLE",
    "accum_deal_amt": "DOUBLE",
    "hold_market_cap": "DOUBLE",
    "deal_num": "BIGINT",
    "lead_stock_code": "VARCHAR",
    "lead_stock_name": "VARCHAR",
    "index_close_price": "DOUBLE",
    "index_change_rate": "DOUBLE",
    "ls_change_rate": "DOUBLE",
    "quota_balance_text": "VARCHAR",
}

NORTH_HOLD_COLUMNS = {
    "date": "DATE",
    "code": "VARCHAR",
    "secucode": "VARCHAR",
    "name": "VARCHAR",
    "mutual_type": "VARCHAR",
    "close": "DOUBLE",
    "change_rate": "DOUBLE",
    "hold_shares": "DOUBLE",
    "hold_market_cap": "DOUBLE",
    "a_shares_ratio": "DOUBLE",
    "hold_shares_ratio": "DOUBLE",
    "free_shares_ratio": "DOUBLE",
    "total_shares_ratio": "DOUBLE",
    "hold_mktcap_chg1": "DOUBLE",
    "hold_mktcap_chg5": "DOUBLE",
    "hold_mktcap_chg10": "DOUBLE",
}


def dc_get(
    report: str,
    filt: str,
    page: int,
    page_size: int = 500,
    sort: str = "TRADE_DATE",
    sort_type: str = "-1",
) -> dict:
    params = {
        "reportName": report,
        "columns": "ALL",
        "pageNumber": str(page),
        "pageSize": str(page_size),
        "sortColumns": sort,
        "sortTypes": sort_type,
        "source": "WEB",
        "token": DC_TOKEN,
    }
    if filt:
        params["filter"] = filt
    url = DC_URL + "?" + urllib.parse.urlencode(params)
    raw = http_bytes(url, {"Referer": "https://data.eastmoney.com/"})
    return json.loads(raw.decode("utf-8", "replace"))


def run_north(root: Path, since: str, interval: float, keep_jsonl: bool) -> None:
    out_dir = root / "ext_data" / "northbound"
    tmp_dir = out_dir / "_tmp"
    buckets = JsonlBuckets(tmp_dir, "north_deal")
    t0 = time.time()
    total = 0
    for mt in ("001", "003"):
        page = 1
        while True:
            j = dc_get("RPT_MUTUAL_DEAL_HISTORY", f'(MUTUAL_TYPE="{mt}")', page)
            res = j.get("result") or {}
            data = res.get("data") or []
            pages = int(res.get("pages") or 0)
            if not data:
                break
            for r in data:
                d = (r.get("TRADE_DATE") or "")[:10]
                if not d or d < since:
                    continue
                buckets.write(
                    d[:4],
                    {
                        "date": d,
                        "mutual_type": r.get("MUTUAL_TYPE"),
                        "net_deal_amt": _to_float(r.get("NET_DEAL_AMT")),
                        "buy_amt": _to_float(r.get("BUY_AMT")),
                        "sell_amt": _to_float(r.get("SELL_AMT")),
                        "deal_amt": _to_float(r.get("DEAL_AMT")),
                        "accum_deal_amt": _to_float(r.get("ACCUM_DEAL_AMT")),
                        "hold_market_cap": _to_float(r.get("HOLD_MARKET_CAP")),
                        "deal_num": _to_int(r.get("DEAL_NUM")),
                        "lead_stock_code": r.get("LEAD_STOCKS_CODE"),
                        "lead_stock_name": r.get("LEAD_STOCKS_NAME"),
                        "index_close_price": _to_float(r.get("INDEX_CLOSE_PRICE")),
                        "index_change_rate": _to_float(r.get("INDEX_CHANGE_RATE")),
                        "ls_change_rate": _to_float(r.get("LS_CHANGE_RATE")),
                        "quota_balance_text": r.get("QUOTA_BALANCE_TEXT"),
                    },
                )
                total += 1
            if page >= pages:
                break
            page += 1
            time.sleep(interval)
        time.sleep(interval)
        _log(f"north deal mutual_type={mt}: 累计 {total} 行（{pages} 页）")
    buckets.close()
    for key in sorted(buckets.counts):
        jsonl = buckets.path(key)
        parquet = out_dir / f"north_deal_{key}.parquet"
        n = jsonl_to_parquet(jsonl, parquet, NORTH_DEAL_COLUMNS)
        _log(f"north: 写入 {parquet.name} 行={n}")
    if not keep_jsonl:
        for p in tmp_dir.glob("north_deal_*.jsonl"):
            p.unlink()

    # 季度持仓快照（北向逐股持股仅季度披露）
    hold_rows: list[dict] = []
    page = 1
    pages = 1
    snap_date = ""
    while page <= pages:
        j = dc_get("RPT_MUTUAL_HOLDSTOCKNORTH_STA", "", page)
        res = j.get("result") or {}
        data = res.get("data") or []
        pages = int(res.get("pages") or 0)
        if not data:
            break
        for r in data:
            d = (r.get("TRADE_DATE") or "")[:10]
            if not d:
                continue
            snap_date = snap_date or d
            hold_rows.append(
                {
                    "date": d,
                    "code": str(r.get("SECURITY_CODE") or ""),
                    "secucode": r.get("SECUCODE"),
                    "name": r.get("SECURITY_NAME"),
                    "mutual_type": r.get("MUTUAL_TYPE"),
                    "close": _to_float(r.get("CLOSE_PRICE")),
                    "change_rate": _to_float(r.get("CHANGE_RATE")),
                    "hold_shares": _to_float(r.get("HOLD_SHARES")),
                    "hold_market_cap": _to_float(r.get("HOLD_MARKET_CAP")),
                    "a_shares_ratio": _to_float(r.get("A_SHARES_RATIO")),
                    "hold_shares_ratio": _to_float(r.get("HOLD_SHARES_RATIO")),
                    "free_shares_ratio": _to_float(r.get("FREE_SHARES_RATIO")),
                    "total_shares_ratio": _to_float(r.get("TOTAL_SHARES_RATIO")),
                    "hold_mktcap_chg1": _to_float(r.get("HOLD_MARKETCAP_CHG1")),
                    "hold_mktcap_chg5": _to_float(r.get("HOLD_MARKETCAP_CHG5")),
                    "hold_mktcap_chg10": _to_float(r.get("HOLD_MARKETCAP_CHG10")),
                }
            )
        page += 1
        time.sleep(interval)
    if hold_rows:
        snap_date = snap_date or hold_rows[0]["date"]
        y, m = int(snap_date[:4]), int(snap_date[5:7])
        quarter = f"{y}Q{(m - 1) // 3 + 1}"
        hold_tmp = tmp_dir / f"north_hold_{quarter}.jsonl"
        hold_tmp.parent.mkdir(parents=True, exist_ok=True)
        with hold_tmp.open("w", encoding="utf-8", newline="\n") as fh:
            for r in hold_rows:
                fh.write(json.dumps(r, ensure_ascii=False) + "\n")
        parquet = out_dir / f"north_hold_{quarter}.parquet"
        n = jsonl_to_parquet(hold_tmp, parquet, NORTH_HOLD_COLUMNS)
        _log(f"north: 写入 {parquet.name} 行={n}（快照日 {snap_date}）")
        if not keep_jsonl:
            hold_tmp.unlink()
    if not keep_jsonl:
        try:
            tmp_dir.rmdir()
        except OSError:
            pass
    _log(f"north 完成：deal {total} 行 + hold {len(hold_rows)} 行 / 耗时 {time.time() - t0:.0f}s")


# ---------------------------------------------------------------------------
# 3) 关注度快照：东财人气榜 Top100 + 同花顺热榜（前向积累）
# ---------------------------------------------------------------------------

EM_POP_COLUMNS = {
    "date": "DATE",
    "rank": "INTEGER",
    "symbol": "VARCHAR",
    "code": "VARCHAR",
    "name": "VARCHAR",
    "rc": "INTEGER",
    "his_rc": "INTEGER",
}

THS_HOT_COLUMNS = {
    "date": "DATE",
    "rank": "INTEGER",
    "symbol": "VARCHAR",
    "code": "VARCHAR",
    "name": "VARCHAR",
    "rate": "DOUBLE",
    "rise_and_fall": "DOUBLE",
    "hot_rank_chg": "INTEGER",
    "concept_tag": "VARCHAR",
    "popularity_tag": "VARCHAR",
    "analyse_title": "VARCHAR",
}


def _symbol_of(sc: str, by_code: dict[str, tuple[str, str]]) -> tuple[str, str]:
    """把 'SZ002212' / '002212' 归一成 (symbol, code)。"""
    s = (sc or "").strip().upper()
    if len(s) > 2 and s[:2] in ("SZ", "SH", "BJ"):
        code = s[2:]
        prefix = {"SZ": "XSHE", "SH": "XSHG", "BJ": "XBSE"}[s[:2]]
        return f"{code}.{prefix}", code
    code = s
    sym = by_code.get(code, ("", ""))[0]
    return (sym or code), code


def run_attention(root: Path, snap_date: str, keep_jsonl: bool) -> None:
    out_dir = root / "ext_data" / "attention"
    tmp_dir = out_dir / "_tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    _, by_code = load_master(root)
    stamp = snap_date.replace("-", "")
    t0 = time.time()

    # 东财人气榜 Top100
    raw = http_bytes(
        EM_POP_URL,
        {"Content-Type": "application/json", "Referer": "https://guba.eastmoney.com/"},
        data=json.dumps(EM_POP_BODY).encode("utf-8"),
    )
    j = json.loads(raw.decode("utf-8", "replace"))
    pop = j.get("data") or []
    pop_rows = []
    for it in pop:
        symbol, code = _symbol_of(it.get("sc") or "", by_code)
        pop_rows.append(
            {
                "date": snap_date,
                "rank": _to_int(it.get("rk")),
                "symbol": symbol,
                "code": code,
                "name": by_code.get(code, ("", ""))[1],
                "rc": _to_int(it.get("rc")),
                "his_rc": _to_int(it.get("hisRc")),
            }
        )
    em_tmp = tmp_dir / f"em_pop_{stamp}.jsonl"
    with em_tmp.open("w", encoding="utf-8", newline="\n") as fh:
        for r in pop_rows:
            fh.write(json.dumps(r, ensure_ascii=False) + "\n")
    em_parquet = out_dir / f"em_pop_{stamp}.parquet"
    n_em = jsonl_to_parquet(em_tmp, em_parquet, EM_POP_COLUMNS)
    if not keep_jsonl:
        em_tmp.unlink()
    _log(f"attention: 写入 {em_parquet.name} 行={n_em}")

    # 同花顺热榜快照
    raw = http_bytes(THS_HOT_URL, {"Referer": "https://eq.10jqka.com.cn/"})
    j = json.loads(raw.decode("utf-8", "replace"))
    items = ((j.get("data") or {}).get("stock_list")) or []
    ths_rows = []
    for it in items:
        code = str(it.get("code") or "").strip()
        symbol = by_code.get(code, ("", ""))[0] or _symbol_of(code, by_code)[0]
        tag = it.get("tag") or {}
        ct = tag.get("concept_tag") or []
        if isinstance(ct, list):
            ct_text = ",".join(str(x) for x in ct)
        else:
            ct_text = str(ct)
        ths_rows.append(
            {
                "date": snap_date,
                "rank": _to_int(it.get("order")),
                "symbol": symbol,
                "code": code,
                "name": it.get("name") or "",
                "rate": _to_float(it.get("rate")),
                "rise_and_fall": _to_float(it.get("rise_and_fall")),
                "hot_rank_chg": _to_int(it.get("hot_rank_chg")),
                "concept_tag": ct_text,
                "popularity_tag": str(tag.get("popularity_tag") or ""),
                "analyse_title": str(it.get("analyse_title") or ""),
            }
        )
    ths_tmp = tmp_dir / f"ths_hot_{stamp}.jsonl"
    with ths_tmp.open("w", encoding="utf-8", newline="\n") as fh:
        for r in ths_rows:
            fh.write(json.dumps(r, ensure_ascii=False) + "\n")
    ths_parquet = out_dir / f"ths_hot_{stamp}.parquet"
    n_ths = jsonl_to_parquet(ths_tmp, ths_parquet, THS_HOT_COLUMNS)
    if not keep_jsonl:
        ths_tmp.unlink()
    _log(f"attention: 写入 {ths_parquet.name} 行={n_ths}")

    try:
        tmp_dir.rmdir()
    except OSError:
        pass
    _log(f"attention 完成：em_pop {n_em} 行 + ths_hot {n_ths} 行 / 耗时 {time.time() - t0:.1f}s")


# ===========================================================================
# P0 数据补采（t43）：可转债估值 + 龙虎榜
# ===========================================================================
# P0-1) 可转债估值：RPTA_WEB_KZZ_LS（日频转股价值/溢价率）+ RPT_BOND_CB_LIST（当前转股价）
#   - 回填 ext_data/cb/cb_daily_panel.parquet 的 4 个空列：
#       conv_value     <- SWAPVALUE（转股价值，元）
#       premium        <- SWAPOR（转股溢价率，百分数 %，如 12.34 表示 12.34%）
#       transfer_price <- 100 * stock_close / conv_value（由转股价值反推的转股价，四舍五入 4 位）
#       dual_low       <- close + premium（双低 = 转债收盘价 + 转股溢价率）
#   - 刷新 ext_data/cb/cb_list.parquet：TRANSFER_PRICE <- TRANSFER_VALUE（当前转股价），日期列截成 DATE。
# P0-2) 龙虎榜：东财 4 张表
#   - ext_data/lhb/lhb_detail_YYYY.parquet  RPT_DAILYBILLBOARD_DETAILSNEW
#   - ext_data/lhb/lhb_org_YYYY.parquet     RPT_ORGANIZATION_TRADE_DETAILS
#   - ext_data/lhb/lhb_seat_YYYY.parquet    RPT_BILLBOARD_DAILYDETAILSBUY/SELL + direction 列
#   - 只落白名单字段：接口返回的 D1..D30_CLOSE_ADJCHRATE / RISE_PROBABILITY_3DAY / TOTAL_*_3DAY
#     等前视字段一律丢弃（LHB_FORBIDDEN 硬断言，防未来函数）。
# ===========================================================================

EM_HEADERS = {"Referer": "https://data.eastmoney.com/", "Accept": "application/json"}
CB_KZZ_COLUMNS = {
    "date": "DATE",
    "code": "VARCHAR",
    "bond_close": "DOUBLE",
    "conv_value": "DOUBLE",
    "premium": "DOUBLE",
    "pure_bond_value": "DOUBLE",
    "pure_bond_premium": "DOUBLE",
}
CB_LIST_COLUMNS = {
    "SECURITY_CODE": "VARCHAR",
    "SECUCODE": "VARCHAR",
    "SECURITY_NAME_ABBR": "VARCHAR",
    "LISTING_DATE": "DATE",
    "DELIST_DATE": "DATE",
    "CONVERT_STOCK_CODE": "VARCHAR",
    "TRANSFER_PRICE": "DOUBLE",
    "TRANSFER_VALUE": "DOUBLE",
    "INITIAL_TRANSFER_PRICE": "DOUBLE",
    "ISSUE_YEAR": "VARCHAR",
    "RATING": "VARCHAR",
    "ACTUAL_ISSUE_SCALE": "DOUBLE",
    "IS_REDEEM": "VARCHAR",
    "IS_SELLBACK": "VARCHAR",
    "REDEEM_TYPE": "VARCHAR",
    "TRADE_MARKET": "VARCHAR",
    "TRANSFER_START_DATE": "DATE",
    "EXECUTE_REASON_HS": "VARCHAR",
    "EXECUTE_PRICE_HS": "DOUBLE",
    "REDEEM_CLAUSE": "VARCHAR",
    "RESALE_CLAUSE": "VARCHAR",
}
# 可转债条款快照（t55）：东财 RPT_BOND_CB_LIST（1072 只，含已退市）∪ 集思录三表（308 只在市）
# 口径：redeem_* = 强赎/到期赎回（东财 SH 列）、put_* = 回售（东财 HS 列）、adjust_* = 下修；asof_date = 采集日。
# 未来函数：整表为 as-of 快照；历史回测请按 redeem_notice_date / redeem_exec_start / put_notice_date /
# put_exec_start / put_exec_end 以及 cb_adjust_logs 的 meeting_date / effective_date 截断。
CB_TERMS_COLUMNS = {
    "zcode": "VARCHAR",
    "bond_name": "VARCHAR",
    "asof_date": "DATE",
    "stock_code": "VARCHAR",
    "stock_name": "VARCHAR",
    "exchange": "VARCHAR",
    "list_date": "DATE",
    "maturity_date": "DATE",
    "delist_date": "DATE",
    "rating": "VARCHAR",
    "orig_iss_amt": "DOUBLE",
    "curr_iss_amt": "DOUBLE",
    "issue_scale": "DOUBLE",
    "convert_price": "DOUBLE",
    "convert_start": "DATE",
    "initial_transfer_price": "DOUBLE",
    "transfer_end_date": "DATE",
    "redeem_status": "VARCHAR",
    "redeem_icon": "VARCHAR",
    "redeem_trigger_price": "DOUBLE",
    "redeem_trigger_ratio": "DOUBLE",
    "redeem_real_price": "DOUBLE",
    "redeem_dt": "DATE",
    "redeem_notice_date": "DATE",
    "redeem_exec_start": "DATE",
    "redeem_record_date": "DATE",
    "redeem_price_exec": "DOUBLE",
    "redeem_reason_code": "VARCHAR",
    "redeem_remain_days": "BIGINT",
    "redeem_real_days": "BIGINT",
    "redeem_total_days": "BIGINT",
    "redeem_count_days": "BIGINT",
    "redeem_count_text": "VARCHAR",
    "at_maturity": "BOOLEAN",
    "adjust_upcoming_date": "DATE",
    "adjust_trigger_price": "DOUBLE",
    "adjust_floor_price": "DOUBLE",
    "adjust_orders": "BIGINT",
    "adjust_remain_days": "BIGINT",
    "adjust_hist_count": "BIGINT",
    "last_adjust_meeting_date": "DATE",
    "last_adjust_prev_price": "DOUBLE",
    "last_adjust_new_price": "DOUBLE",
    "last_adjust_effective_date": "DATE",
    "last_adjust_floor_price": "DOUBLE",
    "put_status": "VARCHAR",
    "put_window_start": "DATE",
    "put_window_end": "DATE",
    "put_next_date": "DATE",
    "put_trigger_price": "DOUBLE",
    "put_convert_ratio": "DOUBLE",
    "put_price": "DOUBLE",
    "put_notice_date": "DATE",
    "put_exec_start": "DATE",
    "put_exec_end": "DATE",
    "put_exec_price": "DOUBLE",
    "put_reason_code": "VARCHAR",
    "em_expire_date": "DATE",
    "em_cease_date": "DATE",
    "in_jisilu": "BOOLEAN",
    "in_eastmoney": "BOOLEAN",
}
# 可转债下修历史（集思录 adj_logs，key = zcode + meeting_date）
CB_ADJ_LOGS_COLUMNS = {
    "zcode": "VARCHAR",
    "bond_name": "VARCHAR",
    "meeting_date": "DATE",
    "prev_transfer_price": "DOUBLE",
    "new_transfer_price": "DOUBLE",
    "effective_date": "DATE",
    "floor_price": "DOUBLE",
    "fetched_at": "DATE",
}
# 龙虎榜白名单（仅落库这些列）
LHB_DETAIL_COLUMNS = {
    "TRADE_DATE": "DATE",
    "SECURITY_CODE": "VARCHAR",
    "SECUCODE": "VARCHAR",
    "SECURITY_NAME_ABBR": "VARCHAR",
    "CLOSE_PRICE": "DOUBLE",
    "CHANGE_RATE": "DOUBLE",
    "TURNOVERRATE": "DOUBLE",
    "BILLBOARD_BUY_AMT": "DOUBLE",
    "BILLBOARD_SELL_AMT": "DOUBLE",
    "BILLBOARD_NET_AMT": "DOUBLE",
    "BILLBOARD_DEAL_AMT": "DOUBLE",
    "ACCUM_AMOUNT": "DOUBLE",
    "DEAL_AMOUNT_RATIO": "DOUBLE",
    "DEAL_NET_RATIO": "DOUBLE",
    "EXPLANATION": "VARCHAR",
    "CHANGE_TYPE": "VARCHAR",
    "TRADE_ID": "BIGINT",
    "BUY_SEAT": "BIGINT",
    "SELL_SEAT": "BIGINT",
    "BUY_RATIO": "DOUBLE",
    "SELL_RATIO": "DOUBLE",
    "MARKET": "VARCHAR",
    "FREE_MARKET_CAP": "DOUBLE",
    "SUM_BUY_AMT": "DOUBLE",
    "SUM_SELL_AMT": "DOUBLE",
    "NET_BS_AMT": "DOUBLE",
}
LHB_ORG_COLUMNS = {
    "TRADE_DATE": "DATE",
    "SECURITY_CODE": "VARCHAR",
    "SECUCODE": "VARCHAR",
    "SECURITY_NAME_ABBR": "VARCHAR",
    "CLOSE_PRICE": "DOUBLE",
    "CHANGE_RATE": "DOUBLE",
    "BUY_AMT": "DOUBLE",
    "SELL_AMT": "DOUBLE",
    "NET_BUY_AMT": "DOUBLE",
    "BUY_TIMES": "BIGINT",
    "SELL_TIMES": "BIGINT",
    "BUY_COUNT": "BIGINT",
    "SELL_COUNT": "BIGINT",
    "RATIO": "DOUBLE",
    "ACCUM_AMOUNT": "DOUBLE",
    "TURNOVERRATE": "DOUBLE",
    "FREECAP": "DOUBLE",
    "EXPLANATION": "VARCHAR",
    "MARKET": "VARCHAR",
}
LHB_SEAT_COLUMNS = {
    "TRADE_DATE": "DATE",
    "SECURITY_CODE": "VARCHAR",
    "SECUCODE": "VARCHAR",
    "direction": "VARCHAR",
    "OPERATEDEPT_CODE": "VARCHAR",
    "OPERATEDEPT_NAME": "VARCHAR",
    "EXPLANATION": "VARCHAR",
    "CHANGE_RATE": "DOUBLE",
    "CLOSE_PRICE": "DOUBLE",
    "ACCUM_AMOUNT": "DOUBLE",
    "ACCUM_VOLUME": "DOUBLE",
    "BUY": "DOUBLE",
    "SELL": "DOUBLE",
    "NET": "DOUBLE",
    "CHANGE_TYPE": "VARCHAR",
    "TRADE_ID": "BIGINT",
}
LHB_FORBIDDEN = ("ADJCHRATE", "RISE_PROBABILITY", "3DAY")
LHB_DETAIL_KEY = ["TRADE_ID"]
LHB_ORG_KEY = ["TRADE_DATE", "SECURITY_CODE", "EXPLANATION"]
LHB_SEAT_KEY = ["TRADE_DATE", "SECURITY_CODE", "direction", "OPERATEDEPT_CODE", "EXPLANATION",
                "CHANGE_TYPE", "BUY", "SELL"]


def _assert_no_future_fields(name: str, columns: dict[str, str]) -> None:
    for c in columns:
        up = c.upper()
        if any(tok in up for tok in LHB_FORBIDDEN):
            raise RuntimeError(f"{name} 白名单包含未来函数字段: {c}（禁止落库）")


for _n, _c in (("LHB_DETAIL_COLUMNS", LHB_DETAIL_COLUMNS), ("LHB_ORG_COLUMNS", LHB_ORG_COLUMNS),
               ("LHB_SEAT_COLUMNS", LHB_SEAT_COLUMNS)):
    _assert_no_future_fields(_n, _c)


def _date10(v: Any) -> str | None:
    if isinstance(v, str) and len(v) >= 10:
        return v[:10]
    return None


def _norm_row(raw: dict, columns: dict[str, str], extra: dict | None = None) -> dict:
    out: dict[str, Any] = {}
    for k, t in columns.items():
        v = raw.get(k)
        if t == "DATE":
            out[k] = _date10(v)
        elif t == "DOUBLE":
            out[k] = _to_float(v)
        elif t == "BIGINT":
            out[k] = _to_int(v)
        else:
            out[k] = None if v is None else str(v)
    if extra:
        out.update(extra)
    return out


def dc_page(
    report: str,
    filt: str,
    page: int,
    page_size: int,
    sort_cols: str,
    sort_types: str,
    interval: float,
) -> tuple[list[dict], int, int]:
    """东财 datacenter 单页；返回 (rows, pages, count)。"""
    params = {
        "reportName": report,
        "columns": "ALL",
        "pageNumber": str(page),
        "pageSize": str(page_size),
        "source": "WEB",
        "token": DC_TOKEN,
    }
    if sort_cols:
        params["sortColumns"] = sort_cols
        params["sortTypes"] = sort_types
    if filt:
        params["filter"] = filt
    url = DC_URL + "?" + urllib.parse.urlencode(params)
    raw = http_bytes(url, EM_HEADERS)
    time.sleep(interval)
    d = json.loads(raw.decode("utf-8", "replace"))
    if not d.get("success"):
        msg = str(d.get("message") or "")
        if "为空" in msg or d.get("code") == 9201:
            return [], 0, 0
        raise RuntimeError(f"东财 {report} 查询失败: {msg} (code={d.get('code')})")
    r = d.get("result") or {}
    return (r.get("data") or []), int(r.get("pages") or 0), int(r.get("count") or 0)


def dc_fetch_all(
    report: str,
    filt: str,
    sort_cols: str,
    sort_types: str,
    page_size: int,
    interval: float,
    label: str,
) -> list[dict]:
    rows, pages, count = dc_page(report, filt, 1, page_size, sort_cols, sort_types, interval)
    out = list(rows)
    for p in range(2, pages + 1):
        r2, _, _ = dc_page(report, filt, p, page_size, sort_cols, sort_types, interval)
        out.extend(r2)
        if p % 25 == 0 or p == pages:
            _log(f"  {label}: page {p}/{pages} rows={len(out)}")
    if count and len(out) != count:
        _log(f"  {label}: 警告 抓到 {len(out)} 行 != 接口 count {count}（抓取期间数据可能有更新）")
    return out


# ---------------------------------------------------------------------------
# P0-1 可转债估值
# ---------------------------------------------------------------------------


def fetch_cb_list(cb_dir: Path, interval: float) -> int:
    """刷新 cb_list.parquet（RPT_BOND_CB_LIST 全量）。"""
    rows = dc_fetch_all("RPT_BOND_CB_LIST", "", "PUBLIC_START_DATE", "-1", 500, interval, "cb_list")
    records = []
    for r in rows:
        rec = _norm_row(r, CB_LIST_COLUMNS)
        # 注：TRANSFER_VALUE 经实测等于 INITIAL_TRANSFER_PRICE（初始转股价，下修过的债不更新），
        # 不能当当前转股价；TRANSFER_PRICE 留给 merge 之后按面板最新一日反推值回填（见 update_cb_list_transfer_price）。
        rec["TRANSFER_VALUE"] = _to_float(r.get("TRANSFER_VALUE"))
        rec["LISTING_DATE"] = _date10(r.get("LISTING_DATE"))
        rec["DELIST_DATE"] = _date10(r.get("DELIST_DATE"))
        rec["TRANSFER_START_DATE"] = _date10(r.get("TRANSFER_START_DATE"))
        records.append(rec)
    tmp_dir = cb_dir / "_tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    jsonl = tmp_dir / "cb_list.jsonl"
    with jsonl.open("w", encoding="utf-8", newline="\n") as fh:
        for rec in records:
            fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
    n = jsonl_to_parquet(jsonl, cb_dir / "cb_list.parquet", CB_LIST_COLUMNS)
    jsonl.unlink(missing_ok=True)
    _log(f"cb_list 刷新：{n} 行（TRANSFER_VALUE 非空 {sum(1 for x in records if x['TRANSFER_VALUE'] is not None)}）")
    return n


def _kzz_ls_fetch(since: str, until: str, page_size: int, interval: float, label: str) -> list[dict]:
    """RPTA_WEB_KZZ_LS 按日期区间全量抓取（不带 zcode in 列表：实测 date-only 过滤一次即可拿全所有债）。"""
    flt = f"(date>='{since}')(date<='{until}')"
    # 用 date,zcode 复合排序保证页间顺序稳定（只按 date 排序时同日并列行顺序不稳，跨页可能重复/漏行）
    rows, pages, count = dc_page("RPTA_WEB_KZZ_LS", flt, 1, page_size, "date,zcode", "1,1", interval)
    out = list(rows)
    for p in range(2, pages + 1):
        r2, _, _ = dc_page("RPTA_WEB_KZZ_LS", flt, p, page_size, "date,zcode", "1,1", interval)
        out.extend(r2)
        if p % 10 == 0 or p == pages:
            _log(f"  {label}: page {p}/{pages} rows={len(out)}")
    if count and len(out) != count:
        _log(f"  {label}: 警告 抓到 {len(out)} 行 != 接口 count {count}")
    return out


def merge_cb_panel(
    panel: Path, val_parquet: Path, interval: float
) -> dict[str, Any]:
    """把 KZZ_LS 估值回填进 cb_daily_panel.parquet（tmp duckdb 文件做 UPDATE，原子替换）。"""
    work = panel.parent / "_tmp" / "_cb_merge.duckdb"
    for suffix in ("", ".wal"):
        p = Path(str(work) + suffix)
        if p.exists():
            p.unlink()
    work.parent.mkdir(parents=True, exist_ok=True)

    def q(sql: str) -> list[tuple]:
        return duck_query(sql, str(work))

    q(f"CREATE TABLE val AS SELECT DISTINCT ON (code, date) * FROM read_parquet('{_p(val_parquet)}')")
    q(f"CREATE TABLE panel AS SELECT * FROM read_parquet('{_p(panel)}')")
    before = q(
        "SELECT count(*), count(conv_value), count(premium), count(transfer_price), count(dual_low) FROM panel"
    )[0]
    n_val = q("SELECT count(*) FROM val")[0][0]
    q(
        "UPDATE panel SET conv_value = v.conv_value, premium = v.premium "
        "FROM val v WHERE panel.code = v.code AND CAST(panel.date AS DATE) = v.date"
    )
    matched = q(
        "SELECT count(*) FROM val v WHERE EXISTS ("
        "SELECT 1 FROM panel p WHERE p.code = v.code AND CAST(p.date AS DATE) = v.date)"
    )[0][0]
    q(
        "UPDATE panel SET transfer_price = ROUND(100.0 * stock_close / conv_value, 4) "
        "WHERE conv_value IS NOT NULL AND conv_value > 0 AND stock_close IS NOT NULL AND stock_close > 0"
    )
    q(
        "UPDATE panel SET dual_low = ROUND(close + premium, 4) "
        "WHERE close IS NOT NULL AND premium IS NOT NULL"
    )
    after = q(
        "SELECT count(*), count(conv_value), count(premium), count(transfer_price), count(dual_low), "
        "CAST(min(date) AS VARCHAR), CAST(max(date) AS VARCHAR) FROM panel"
    )[0]
    val_range = q(
        "SELECT CAST(min(date) AS VARCHAR), CAST(max(date) AS VARCHAR) FROM panel WHERE conv_value IS NOT NULL"
    )[0]
    out_tmp = panel.with_suffix(".parquet.tmp")
    q(f"COPY (SELECT * FROM panel) TO '{_p(out_tmp)}' (FORMAT PARQUET)")
    os.replace(out_tmp, panel)
    for suffix in ("", ".wal"):
        p = Path(str(work) + suffix)
        if p.exists():
            p.unlink()
    return {
        "panel_before": list(before),
        "panel_after": list(after),
        "val_rows": int(n_val),
        "val_matched_panel": int(matched),
        "conv_value_date_min": val_range[0],
        "conv_value_date_max": val_range[1],
    }


def update_cb_list_transfer_price(cb_dir: Path) -> int:
    """用面板最新一日反推的 transfer_price 回填 cb_list.parquet 的 TRANSFER_PRICE（当前转股价）。"""
    panel = cb_dir / "cb_daily_panel.parquet"
    cb_list = cb_dir / "cb_list.parquet"
    work = cb_dir / "_tmp" / "_cb_list_update.duckdb"
    for suffix in ("", ".wal"):
        p = Path(str(work) + suffix)
        if p.exists():
            p.unlink()
    work.parent.mkdir(parents=True, exist_ok=True)

    def q(sql: str) -> list[tuple]:
        return duck_query(sql, str(work))

    q(f"CREATE TABLE cl AS SELECT * FROM read_parquet('{_p(cb_list)}')")
    q(
        "CREATE TABLE lt AS SELECT code, arg_max(transfer_price, date) AS tp "
        f"FROM read_parquet('{_p(panel)}') WHERE transfer_price IS NOT NULL GROUP BY code"
    )
    q("UPDATE cl SET TRANSFER_PRICE = lt.tp FROM lt WHERE cl.SECURITY_CODE = lt.code")
    n = q("SELECT count(*) FROM cl WHERE TRANSFER_PRICE IS NOT NULL")[0][0]
    out_tmp = cb_list.with_suffix(".parquet.tmp")
    q(f"COPY (SELECT * FROM cl) TO '{_p(out_tmp)}' (FORMAT PARQUET)")
    os.replace(out_tmp, cb_list)
    for suffix in ("", ".wal"):
        p = Path(str(work) + suffix)
        if p.exists():
            p.unlink()
    return int(n)


def run_cb(root: Path, since: str, until: str, interval: float, keep_jsonl: bool) -> None:
    cb_dir = root / "ext_data" / "cb"
    panel = cb_dir / "cb_daily_panel.parquet"
    if not panel.is_file():
        raise RuntimeError(f"缺少 {panel}（需先有 cb_daily_panel.parquet 才能回填估值）")
    t0 = time.time()
    _log("== cb：刷新 cb_list（东财 RPT_BOND_CB_LIST）")
    fetch_cb_list(cb_dir, interval)

    if not since:
        mx = duck(f"SELECT CAST(max(date) AS VARCHAR) FROM read_parquet('{_p(panel)}') WHERE conv_value IS NOT NULL")[0][0]
        if mx:
            since = (date.fromisoformat(mx[:10]) - timedelta(days=10)).isoformat()
        else:
            since = (date.today() - timedelta(days=365)).isoformat()
    _log(f"== cb：KZZ_LS 区间 {since} .. {until}")

    rows = _kzz_ls_fetch(since, until, 8000, interval, "kzz_ls")
    tmp_dir = cb_dir / "_tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    val_jsonl = tmp_dir / "kzz_ls_vals.jsonl"
    seen: set[tuple[str, str]] = set()
    n_written = 0
    with val_jsonl.open("w", encoding="utf-8", newline="\n") as fh:
        for r in rows:
            d = _date10(r.get("DATE"))
            code = r.get("ZCODE")
            if not d or not code:
                continue
            key = (str(code), d)
            if key in seen:
                continue
            cv = _to_float(r.get("SWAPVALUE"))
            prem = _to_float(r.get("SWAPOR"))
            if cv is None and prem is None:
                continue
            seen.add(key)
            rec = {
                "date": d,
                "code": str(code),
                "bond_close": _to_float(r.get("FCLOSE")),
                "conv_value": cv,
                "premium": prem,
                "pure_bond_value": _to_float(r.get("PUREBONDVALUE")),
                "pure_bond_premium": _to_float(r.get("PUREBONDOR")),
            }
            fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            n_written += 1
    _log(f"KZZ_LS 抓取完成：原始 {len(rows)} 行，去重并剔除转股价值/溢价率同时为空后写入 {n_written} 行")

    val_parquet = tmp_dir / "kzz_ls_vals.parquet"
    jsonl_to_parquet(val_jsonl, val_parquet, CB_KZZ_COLUMNS)
    stats = merge_cb_panel(panel, val_parquet, interval)
    _log(f"cb 回填完成：{json.dumps(stats, ensure_ascii=False)}")
    n_tp = update_cb_list_transfer_price(cb_dir)
    _log(f"cb_list TRANSFER_PRICE 回填：{n_tp} 行非空")
    if not keep_jsonl:
        for f in (val_jsonl, val_parquet):
            f.unlink(missing_ok=True)
        try:
            tmp_dir.rmdir()
        except OSError:
            pass
    _log(f"cb 完成：耗时 {time.time() - t0:.1f}s")


# ---------------------------------------------------------------------------
# P0-1b 可转债条款（t55）：强赎 / 下修 / 回售 / 到期 / 剩余规模
# ---------------------------------------------------------------------------

JSL_BASE = "https://www.jisilu.cn/data/cbnew"
JSL_HEADERS = {
    "Referer": "https://www.jisilu.cn/data/cbnew/",
    "X-Requested-With": "XMLHttpRequest",
    "Accept": "application/json, text/javascript, */*; q=0.01",
}
_ADJ_TR_RE = re.compile(r"<tr[^>]*>(.*?)</tr>", re.S)
_ADJ_TD_RE = re.compile(r"<td[^>]*>(.*?)</td>", re.S)
_ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


def _strip_html(s: Any) -> str:
    """去 HTML 标签与多余空白（集思录 redeem_count / time / _tips 等字段带标签）。"""
    if s is None:
        return ""
    t = re.sub(r"<[^>]+>", " ", str(s)).replace("&nbsp;", " ")
    return re.sub(r"\s+", " ", t).strip()


def _num(s: Any) -> float | None:
    """'130%' / '15.340' / 0.000 → float；空、'-'、'member' → None（0 由调用方决定是否视为占位）。"""
    if s is None:
        return None
    t = str(s).strip().replace("%", "").replace(",", "")
    if not t or t in ("-", "None", "member"):
        return None
    try:
        return float(t)
    except ValueError:
        return None


def _iso(v: Any) -> Any:
    """date/datetime → 'YYYY-MM-DD'；其余原样（old parquet 行回写 JSON 用）。"""
    iso = getattr(v, "isoformat", None)
    return iso()[:10] if callable(iso) else v


def _jsl_list(name: str) -> dict[str, dict]:
    """集思录免登录列表（redeem_list / adjust_list / huishou_list）：id=6位转债代码 → cell 字典。"""
    raw = http_bytes(f"{JSL_BASE}/{name}/", JSL_HEADERS, timeout=25)
    d = json.loads(raw.decode("utf-8", "replace"))
    out: dict[str, dict] = {}
    for r in d.get("rows") or []:
        c = r.get("cell") or {}
        bid = str(r.get("id") or c.get("bond_id") or "").strip()
        if bid:
            out[bid] = c
    return out


def parse_adj_logs_html(html: str, zcode: str, bond_name: str, fetched_at: str) -> list[dict]:
    """解析集思录 /data/cbnew/adj_logs/ 的 HTML 小表。

    列（实测表头）：转债名称 | 股东大会日 | 下修前转股价 | 下修后转股价 | 新转股价生效日期 | 下修底价。
    无记录时接口返回 '-'（无 <tr> 数据行）→ 返回 []。
    """
    out: list[dict] = []
    for tr in _ADJ_TR_RE.findall(html or ""):
        tds = [_strip_html(td) for td in _ADJ_TD_RE.findall(tr)]
        if len(tds) < 6 or not _ISO_DATE_RE.match(tds[1]):
            continue
        out.append({
            "zcode": zcode,
            "bond_name": bond_name or tds[0],
            "meeting_date": tds[1],
            "prev_transfer_price": _num(tds[2]),
            "new_transfer_price": _num(tds[3]),
            "effective_date": tds[4] if _ISO_DATE_RE.match(tds[4]) else None,
            "floor_price": _num(tds[5]),
            "fetched_at": fetched_at,
        })
    return out


def _jsl_adj_logs(bid: str, bond_name: str, fetched_at: str) -> list[dict]:
    url = f"{JSL_BASE}/adj_logs/?bond_id={urllib.parse.quote(bid)}&adj_type=D"
    raw = http_bytes(url, JSL_HEADERS, timeout=25)
    time.sleep(0.15)  # 限速（并发下每线程各自等待）
    return parse_adj_logs_html(raw.decode("utf-8", "replace"), bid, bond_name, fetched_at)


def _build_cb_terms_rows(
    em_rows: list[dict],
    jsl: dict[str, dict[str, dict]],
    latest_adj: dict[str, dict],
    hist_count: dict[str, int],
    asof_date: str,
) -> list[dict]:
    """东财全量 ∪ 集思录三表 → cb_terms 行（按 zcode 升序）。纯函数（便于离线单测/复用）。"""
    em_map: dict[str, dict] = {}
    for r in em_rows:
        code = str(r.get("SECURITY_CODE") or "").strip()
        if code:
            em_map[code] = r
    redeem_list = jsl.get("redeem_list") or {}
    adjust_list = jsl.get("adjust_list") or {}
    huishou_list = jsl.get("huishou_list") or {}
    codes = sorted(set(em_map) | set(redeem_list) | set(adjust_list) | set(huishou_list))
    records: list[dict] = []
    for code in codes:
        em = em_map.get(code) or {}
        rd = redeem_list.get(code) or {}
        ad = adjust_list.get(code) or {}
        hs = huishou_list.get(code) or {}
        rec: dict[str, Any] = {k: None for k in CB_TERMS_COLUMNS}
        rec["zcode"] = code
        rec["bond_name"] = str(
            em.get("SECURITY_NAME_ABBR") or rd.get("bond_nm") or ad.get("bond_nm") or hs.get("bond_nm") or ""
        ) or None
        rec["asof_date"] = asof_date
        rec["stock_code"] = str(
            em.get("CONVERT_STOCK_CODE") or rd.get("stock_id") or ad.get("stock_id") or hs.get("stock_id") or ""
        ) or None
        rec["stock_name"] = str(rd.get("stock_nm") or ad.get("stock_nm") or hs.get("stock_nm") or "") or None
        secucode = str(em.get("SECUCODE") or "")
        rec["exchange"] = secucode.rsplit(".", 1)[1].upper() if "." in secucode else None
        rec["list_date"] = _date10(em.get("LISTING_DATE"))
        # 合同到期日只取集思录 maturity_dt：东财 EXPIRE_DATE 对已强赎债是赎回退市日（113643：2027-01-15 vs 2028-03-25）
        rec["maturity_date"] = _date10(rd.get("maturity_dt"))
        rec["delist_date"] = _date10(rd.get("delist_dt")) or _date10(em.get("DELIST_DATE"))
        rec["rating"] = str(em.get("RATING") or "") or None
        rec["orig_iss_amt"] = _num(rd.get("orig_iss_amt"))
        rec["curr_iss_amt"] = _num(rd.get("curr_iss_amt"))
        rec["issue_scale"] = _to_float(em.get("ACTUAL_ISSUE_SCALE"))
        rec["convert_price"] = _num(rd.get("convert_price")) or _num(ad.get("convert_price"))
        rec["convert_start"] = _date10(rd.get("convert_dt"))
        rec["initial_transfer_price"] = _to_float(em.get("INITIAL_TRANSFER_PRICE"))
        rec["transfer_end_date"] = _date10(em.get("TRANSFER_END_DATE"))
        # 强赎 / 到期赎回（东财 SH 列 = 赎回；理由码只存原始值：4/5/6 的含义为推断，不硬翻布尔）
        rec["redeem_status"] = str(rd.get("redeem_flag") or "") or None
        rec["redeem_icon"] = str(rd.get("redeem_icon") or "") or None
        rec["redeem_trigger_price"] = _num(rd.get("force_redeem_price"))
        rec["redeem_trigger_ratio"] = _num(rd.get("redeem_price_ratio"))  # '130%' → 130.0
        rec["redeem_real_price"] = _num(rd.get("real_force_redeem_price"))
        rec["redeem_dt"] = _date10(rd.get("redeem_dt"))
        rec["redeem_notice_date"] = _date10(em.get("NOTICE_DATE_SH"))
        rec["redeem_exec_start"] = _date10(em.get("EXECUTE_START_DATESH"))
        rec["redeem_record_date"] = _date10(em.get("RECORD_DATE_SH"))
        rec["redeem_price_exec"] = _to_float(em.get("EXECUTE_PRICE_SH"))
        rec["redeem_reason_code"] = str(em.get("EXECUTE_REASON_SH") or "") or None
        rec["redeem_remain_days"] = _to_int(rd.get("redeem_remain_days"))
        rec["redeem_real_days"] = _to_int(rd.get("redeem_real_days"))
        rec["redeem_total_days"] = _to_int(rd.get("redeem_total_days"))
        rec["redeem_count_days"] = _to_int(rd.get("redeem_count_days"))
        rec["redeem_count_text"] = _strip_html(rd.get("redeem_count")) or None
        rec["at_maturity"] = bool(_to_int(rd.get("at_maturity")))
        # 下修
        adate = _date10(ad.get("adjust_date"))
        rec["adjust_upcoming_date"] = None if adate == "2099-12-31" else adate  # 2099-12-31 是集思录占位
        rec["adjust_trigger_price"] = _num(ad.get("threshold_value"))
        # lower_price_adj 游客口径全为 0.000（不可用）→ 0 视为缺省
        floor = _num(ad.get("lower_price_adj"))
        rec["adjust_floor_price"] = floor if floor else None
        rec["adjust_orders"] = _to_int(ad.get("adjust_orders"))
        rec["adjust_remain_days"] = _to_int(ad.get("adjust_remain_days"))
        rec["adjust_hist_count"] = int(hist_count.get(code, 0)) if (code in redeem_list or hist_count.get(code)) else None
        la = latest_adj.get(code)
        if la:
            rec["last_adjust_meeting_date"] = la.get("meeting_date")
            rec["last_adjust_prev_price"] = la.get("prev_transfer_price")
            rec["last_adjust_new_price"] = la.get("new_transfer_price")
            rec["last_adjust_effective_date"] = la.get("effective_date")
            rec["last_adjust_floor_price"] = la.get("floor_price")
        # 回售（东财 HS 列 = 回售）
        tips = str(hs.get("_tips") or "")
        rec["put_status"] = _strip_html(hs.get("time")) or None
        m = re.search(r"回售期[：:]\s*(\d{4}-\d{2}-\d{2})\s*至\s*(\d{4}-\d{2}-\d{2})", tips)
        if m:
            rec["put_window_start"], rec["put_window_end"] = m.group(1), m.group(2)
        rec["put_next_date"] = _date10(hs.get("next_put_dt"))
        rec["put_trigger_price"] = _num(hs.get("put_convert_price"))
        rec["put_convert_ratio"] = _num(hs.get("put_convert_price_ratio"))
        mp = re.search(r"回售价[：:]\s*([\d.]+)", tips)
        put_price = _num(mp.group(1)) if mp else None
        rec["put_price"] = put_price if put_price is not None else _num(hs.get("put_price"))
        rec["put_notice_date"] = _date10(em.get("NOTICE_DATE_HS"))
        rec["put_exec_start"] = _date10(em.get("EXECUTE_START_DATEHS"))
        rec["put_exec_end"] = _date10(em.get("EXECUTE_END_DATE"))
        rec["put_exec_price"] = _to_float(em.get("EXECUTE_PRICE_HS"))
        rec["put_reason_code"] = str(em.get("EXECUTE_REASON_HS") or "") or None
        rec["em_expire_date"] = _date10(em.get("EXPIRE_DATE"))  # 注意：已强赎债=赎回退市日，不是合同到期日
        rec["em_cease_date"] = _date10(em.get("CEASE_DATE"))
        rec["in_jisilu"] = bool(rd or ad or hs)
        rec["in_eastmoney"] = bool(em)
        records.append(rec)
    return records


def run_cb_terms(
    root: Path,
    asof_date: str,
    interval: float,
    keep_jsonl: bool,
    full_adj: bool = False,
    workers: int = 6,
) -> None:
    """刷新 cb_terms.parquet（条款快照，整表重建）+ 增量合并 cb_adjust_logs.parquet（下修历史）。"""
    t0 = time.time()
    cb_dir = root / "ext_data" / "cb"
    cb_dir.mkdir(parents=True, exist_ok=True)
    tmp_dir = cb_dir / "_tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    try:
        asof_date = date.fromisoformat(asof_date[:10]).isoformat()
    except ValueError:
        raise RuntimeError(f"asof_date 非法（需 YYYY-MM-DD）：{asof_date}")

    _log("== cb_terms：东财 RPT_BOND_CB_LIST 全量（条款 SH/HS 字段）")
    em_rows = dc_fetch_all("RPT_BOND_CB_LIST", "", "PUBLIC_START_DATE", "-1", 500, interval, "cb_terms")

    jsl: dict[str, dict[str, dict]] = {}
    for name in ("redeem_list", "adjust_list", "huishou_list"):
        try:
            jsl[name] = _jsl_list(name)
            _log(f"cb_terms：集思录 {name} {len(jsl[name])} 只")
        except Exception as e:  # noqa: BLE001 - 单表失败该组列留空，不写脏值
            jsl[name] = {}
            _log(f"cb_terms：警告 集思录 {name} 失败（该组列留空）: {e}")

    # ---- adj_logs 增量：state 记录每只债上次抓取日 ----
    logs_path = cb_dir / "cb_adjust_logs.parquet"
    state_path = tmp_dir / "cb_terms_state.json"
    state: dict[str, Any] = {}
    if state_path.is_file():
        try:
            state = json.loads(state_path.read_text(encoding="utf-8"))
        except Exception:  # noqa: BLE001
            state = {}
    adj_map: dict[str, str] = dict(state.get("adj_fetched") or {}) if isinstance(state.get("adj_fetched"), dict) else {}
    existing_logs: list[dict] = []
    if logs_path.is_file():
        try:
            cols_sql = ", ".join(f'"{c}"' for c in CB_ADJ_LOGS_COLUMNS)
            rows_old = duck(f"SELECT {cols_sql} FROM read_parquet('{_p(logs_path)}')")
            existing_logs = [dict(zip(CB_ADJ_LOGS_COLUMNS, r)) for r in rows_old]
        except Exception as e:  # noqa: BLE001
            _log(f"cb_terms：警告 读取旧 cb_adjust_logs 失败（将重建）: {e}")

    today = date.today()
    names: dict[str, str] = {}
    for name in ("redeem_list", "adjust_list", "huishou_list"):
        for k, c in jsl.get(name, {}).items():
            names.setdefault(k, str(c.get("bond_nm") or ""))
    flagged: set[str] = set()
    for bid, c in jsl.get("adjust_list", {}).items():
        if str(c.get("adjust_date") or "").strip() not in ("", "None"):
            flagged.add(bid)
    for bid, c in jsl.get("huishou_list", {}).items():
        if "下修" in _strip_html(c.get("time")):
            flagged.add(bid)
    todo: list[str] = []
    for bid in sorted(names):
        if full_adj or bid in flagged or bid not in adj_map:
            todo.append(bid)
            continue
        try:
            age = (today - date.fromisoformat(str(adj_map[bid])[:10])).days
        except ValueError:
            age = 999
        if age >= 7:
            todo.append(bid)

    fetched: list[dict] = []
    if todo:
        _log(f"cb_terms：adj_logs 抓取 {len(todo)} 只（新债 / 下修中 / 超 7 天 / full_adj），并发 {max(1, workers)}")
        with ThreadPoolExecutor(max_workers=max(1, workers)) as ex:
            futs = {ex.submit(_jsl_adj_logs, bid, names.get(bid, ""), today.isoformat()): bid for bid in todo}
            done = 0
            for fut in as_completed(futs):
                bid = futs[fut]
                done += 1
                try:
                    fetched.extend(fut.result())
                    adj_map[bid] = today.isoformat()
                except Exception as e:  # noqa: BLE001 - 单只失败不影响整体，下次重试
                    _log(f"cb_terms：警告 adj_logs {bid} 失败: {e}")
                if done % 80 == 0:
                    _log(f"  adj_logs: {done}/{len(todo)}")

    merged: dict[tuple[str, str], dict] = {}
    for r in existing_logs:
        z = str(r.get("zcode") or "")
        m = _iso(r.get("meeting_date"))
        m = str(m)[:10] if m else ""
        if z and m:
            merged[(z, m)] = {k: _iso(r.get(k)) for k in CB_ADJ_LOGS_COLUMNS}
    for r in fetched:
        merged[(str(r["zcode"]), str(r["meeting_date"]))] = r
    logs_rows = [merged[k] for k in sorted(merged)]
    logs_jsonl = tmp_dir / "cb_adjust_logs.jsonl"
    with logs_jsonl.open("w", encoding="utf-8", newline="\n") as fh:
        for r in logs_rows:
            fh.write(json.dumps(r, ensure_ascii=False) + "\n")
    n_logs = jsonl_to_parquet(logs_jsonl, logs_path, CB_ADJ_LOGS_COLUMNS)

    latest_adj: dict[str, dict] = {}
    hist_count: dict[str, int] = {}
    for r in logs_rows:
        z = str(r["zcode"])
        hist_count[z] = hist_count.get(z, 0) + 1
        cur = latest_adj.get(z)
        if cur is None or str(r["meeting_date"]) > str(cur["meeting_date"]):
            latest_adj[z] = r
    _log(f"cb_terms：adj_logs 合并后 {n_logs} 条 / {len(latest_adj)} 只（本次新抓 {len(fetched)} 条）")

    records = _build_cb_terms_rows(em_rows, jsl, latest_adj, hist_count, asof_date)
    jsonl = tmp_dir / "cb_terms.jsonl"
    with jsonl.open("w", encoding="utf-8", newline="\n") as fh:
        for rec in records:
            fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
    n = jsonl_to_parquet(jsonl, cb_dir / "cb_terms.parquet", CB_TERMS_COLUMNS)
    state_path.write_text(
        json.dumps({"asof_date": asof_date, "adj_fetched": adj_map}, ensure_ascii=False, indent=1),
        encoding="utf-8",
    )
    if not keep_jsonl:
        for f in (jsonl, logs_jsonl):
            f.unlink(missing_ok=True)
    _log(
        f"cb_terms 完成：{n} 行（集思录 {sum(1 for r in records if r['in_jisilu'])} / 东财 {sum(1 for r in records if r['in_eastmoney'])}；"
        f"已公告强赎 {sum(1 for r in records if r['redeem_status'] == 'Y')}，回售中 {sum(1 for r in records if r['put_status'] == '回售中')}），"
        f"耗时 {time.time() - t0:.1f}s"
    )


# ---------------------------------------------------------------------------
# P0-2 龙虎榜
# ---------------------------------------------------------------------------


def _merge_shard(
    new_parquet: Path, target: Path, columns: dict[str, str], key: list[str]
) -> int:
    """把新抓分片按 key 去重合并进目标（同 key 新抓优先），原子替换并返回总行数。"""
    cols_sql = ", ".join(f'"{c}"' for c in columns)
    key_sql = ", ".join(f'"{c}"' for c in key)
    tmp_out = target.with_suffix(".parquet.tmp")
    work = target.parent / "_tmp" / f"_merge_{target.stem}.duckdb"
    for suffix in ("", ".wal"):
        p = Path(str(work) + suffix)
        if p.exists():
            p.unlink()
    work.parent.mkdir(parents=True, exist_ok=True)

    def q(sql: str) -> list[tuple]:
        return duck_query(sql, str(work))

    news = f"read_parquet('{_p(new_parquet)}')"
    if target.is_file():
        q(f"CREATE TABLE n AS SELECT {cols_sql} FROM {news}")
        q(f"CREATE TABLE o AS SELECT {cols_sql} FROM read_parquet('{_p(target)}')")
        order_sql = "TRADE_DATE, SECURITY_CODE"
        sel = (
            f"SELECT {cols_sql} FROM ("
            f"SELECT {cols_sql}, row_number() OVER (PARTITION BY {key_sql} ORDER BY __pri) AS __rn FROM ("
            f"SELECT {cols_sql}, 0 AS __pri FROM n UNION ALL SELECT {cols_sql}, 1 AS __pri FROM o"
            f")) WHERE __rn = 1 ORDER BY {order_sql}"
        )
        q(f"COPY ({sel}) TO '{_p(tmp_out)}' (FORMAT PARQUET)")
    else:
        q(f"COPY (SELECT {cols_sql} FROM {news} ORDER BY TRADE_DATE, SECURITY_CODE) TO '{_p(tmp_out)}' (FORMAT PARQUET)")
    os.replace(tmp_out, target)
    for suffix in ("", ".wal"):
        p = Path(str(work) + suffix)
        if p.exists():
            p.unlink()
    n = duck(f"SELECT COUNT(*) FROM read_parquet('{_p(target)}')")
    return int(n[0][0]) if n else 0


def _lhb_auto_since(root: Path) -> str:
    lhb_dir = root / "ext_data" / "lhb"
    files = sorted(lhb_dir.glob("lhb_detail_*.parquet"))
    if not files:
        return (date.today() - timedelta(days=365)).isoformat()
    arr = ", ".join(f"'{_p(f)}'" for f in files)
    mx = duck(f"SELECT CAST(max(TRADE_DATE) AS VARCHAR) FROM read_parquet([{arr}])")[0][0]
    if not mx:
        return (date.today() - timedelta(days=365)).isoformat()
    return (date.fromisoformat(mx[:10]) - timedelta(days=3)).isoformat()


def _lhb_fetch_year(
    out_dir: Path,
    tmp_dir: Path,
    kind: str,
    report: str,
    columns: dict[str, str],
    sort_cols: str,
    sort_types: str,
    key: list[str],
    y: int,
    since: str,
    until: str,
    interval: float,
    extra: dict | None = None,
) -> int:
    y_from = max(since, f"{y}-01-01")
    y_to = min(until, f"{y}-12-31")
    if y_from > y_to:
        return 0
    flt = f"(TRADE_DATE>='{y_from}')(TRADE_DATE<='{y_to}')"
    label = f"{kind}/{y}"
    raw = dc_fetch_all(report, flt, sort_cols, sort_types, 500, interval, label)
    jsonl = tmp_dir / f"{kind}_{y}.jsonl"
    n = 0
    with jsonl.open("w", encoding="utf-8", newline="\n") as fh:
        for r in raw:
            rec = _norm_row(r, columns, extra)
            if not rec.get("TRADE_DATE"):
                continue
            fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            n += 1
    new_pq = tmp_dir / f"{kind}_{y}.new.parquet"
    jsonl_to_parquet(jsonl, new_pq, columns)
    target = out_dir / f"{kind}_{y}.parquet"
    total = _merge_shard(new_pq, target, columns, key)
    _log(f"  {kind} {y}: 抓取 {n} 行 → {target.name} 共 {total} 行")
    return total


def run_lhb(root: Path, since: str, until: str, interval: float, keep_jsonl: bool) -> None:
    out_dir = root / "ext_data" / "lhb"
    tmp_dir = out_dir / "_tmp"
    tmp_dir.mkdir(parents=True, exist_ok=True)
    t0 = time.time()
    if not since:
        since = _lhb_auto_since(root)
    if since > until:
        _log(f"lhb：since {since} 晚于 until {until}，无需抓取")
        return
    _log(f"== lhb：区间 {since} .. {until}")
    years = list(range(int(since[:4]), int(until[:4]) + 1))
    for y in years:
        _lhb_fetch_year(
            out_dir, tmp_dir, "lhb_detail", "RPT_DAILYBILLBOARD_DETAILSNEW", LHB_DETAIL_COLUMNS,
            "TRADE_DATE,SECURITY_CODE,TRADE_ID", "1,1,1", LHB_DETAIL_KEY, y, since, until, interval,
        )
        _lhb_fetch_year(
            out_dir, tmp_dir, "lhb_org", "RPT_ORGANIZATION_TRADE_DETAILS", LHB_ORG_COLUMNS,
            "TRADE_DATE,SECURITY_CODE,EXPLANATION", "1,1,1", LHB_ORG_KEY, y, since, until, interval,
        )
        # 营业部买卖两侧先合并到同一临时分片再落 shard（同 key 新抓优先）
        seat_new = tmp_dir / f"lhb_seat_{y}.new.parquet"
        seat_work = tmp_dir / f"_seat_{y}.duckdb"
        for suffix in ("", ".wal"):
            p = Path(str(seat_work) + suffix)
            if p.exists():
                p.unlink()
        y_from = max(since, f"{y}-01-01")
        y_to = min(until, f"{y}-12-31")
        flt = f"(TRADE_DATE>='{y_from}')(TRADE_DATE<='{y_to}')"
        seat_parts = []
        for direction, report in (
            ("buy", "RPT_BILLBOARD_DAILYDETAILSBUY"),
            ("sell", "RPT_BILLBOARD_DAILYDETAILSSELL"),
        ):
            raw = dc_fetch_all(
                report, flt,
                "TRADE_DATE,SECURITY_CODE,OPERATEDEPT_CODE,CHANGE_TYPE,EXPLANATION,BUY,SELL", "1,1,1,1,1,1,1",
                500, interval, f"lhb_seat_{direction}/{y}",
            )
            jl = tmp_dir / f"lhb_seat_{direction}_{y}.jsonl"
            with jl.open("w", encoding="utf-8", newline="\n") as fh:
                for r in raw:
                    rec = _norm_row(r, LHB_SEAT_COLUMNS, {"direction": direction})
                    if not rec.get("TRADE_DATE"):
                        continue
                    fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
            pq = tmp_dir / f"lhb_seat_{direction}_{y}.pq"
            jsonl_to_parquet(jl, pq, LHB_SEAT_COLUMNS)
            seat_parts.append(pq)
        cols_sql = ", ".join(f'"{c}"' for c in LHB_SEAT_COLUMNS)
        union_sql = " UNION ALL ".join(f"SELECT {cols_sql} FROM read_parquet('{_p(p)}')" for p in seat_parts)
        duck_query(f"COPY ({union_sql}) TO '{_p(seat_new)}' (FORMAT PARQUET)", str(seat_work))
        for suffix in ("", ".wal"):
            p = Path(str(seat_work) + suffix)
            if p.exists():
                p.unlink()
        target = out_dir / f"lhb_seat_{y}.parquet"
        total = _merge_shard(seat_new, target, LHB_SEAT_COLUMNS, LHB_SEAT_KEY)
        _log(f"  lhb_seat {y}: → {target.name} 共 {total} 行")
    if not keep_jsonl:
        for f in tmp_dir.glob("*"):
            f.unlink(missing_ok=True)
        try:
            tmp_dir.rmdir()
        except OSError:
            pass
    _log(f"lhb 完成：耗时 {time.time() - t0:.1f}s")


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def main() -> int:
    parser = argparse.ArgumentParser(description="ext_data 扩展数据补采：可转债估值 / 可转债条款 / 龙虎榜 / 资金流 / 北向 / 关注度")
    parser.add_argument("--what", choices=["cb", "cb_terms", "lhb", "moneyflow", "north", "attention", "all"], default="all")
    parser.add_argument("--data-root", type=Path, default=default_data_root())
    parser.add_argument("--since", default="", help="起始日 YYYY-MM-DD（cb 默认从已有面板最大日期前推 10 天；lhb 默认从已有明细最大日期前推 3 天；首次无数据则回退 365 天；moneyflow 默认 2025-12-01；north 默认 2014-11-17）")
    parser.add_argument("--until", default=date.today().isoformat(), help="截止日 YYYY-MM-DD（默认今天）")
    parser.add_argument("--workers", type=int, default=4, help="新浪资金流并发数（默认 4）")
    parser.add_argument("--interval", type=float, default=0.3, help="新浪单线程请求间隔秒（默认 0.3）")
    parser.add_argument("--dc-interval", type=float, default=0.6, help="东财 datacenter 请求间隔秒（默认 0.6）")
    parser.add_argument("--num", type=int, default=1000, help="新浪每页行数（默认 1000 ≈ 4 年）")
    parser.add_argument("--max-pages", type=int, default=6, help="新浪单股最多翻页数（默认 6）")
    parser.add_argument("--limit", type=int, default=0, help="只抓前 N 只（调试用）")
    parser.add_argument("--snapshot-date", default=date.today().isoformat(), help="关注度快照日期（默认今天）")
    parser.add_argument("--keep-jsonl", action="store_true", help="保留中间 JSONL（调试用）")
    parser.add_argument("--full-adj", action="store_true", help="cb_terms：adj_logs 全量重抓（默认只抓新债/下修中/超 7 天）")
    parser.add_argument("--adj-workers", type=int, default=6, help="cb_terms：adj_logs 并发数（默认 6）")
    args = parser.parse_args()

    root: Path = args.data_root
    if not (root / "reference" / "securities_master.parquet").is_file():
        _log(f"数据根目录无效（缺 reference/securities_master.parquet）：{root}")
        return 2
    _log(f"data_root={root}")
    if args.what in ("cb", "all"):
        run_cb(root, since=args.since, until=args.until, interval=args.dc_interval, keep_jsonl=args.keep_jsonl)
    if args.what in ("cb_terms", "all"):
        run_cb_terms(
            root,
            asof_date=args.until,
            interval=args.dc_interval,
            keep_jsonl=args.keep_jsonl,
            full_adj=args.full_adj,
            workers=args.adj_workers,
        )
    if args.what in ("lhb", "all"):
        run_lhb(root, since=args.since, until=args.until, interval=args.dc_interval, keep_jsonl=args.keep_jsonl)
    if args.what in ("moneyflow", "all"):
        run_moneyflow(
            root,
            since=args.since or "2025-12-01",
            num=args.num,
            max_pages=args.max_pages,
            workers=max(1, args.workers),
            interval=args.interval,
            limit=args.limit,
            keep_jsonl=args.keep_jsonl,
        )
    if args.what in ("north", "all"):
        run_north(root, since=args.since or "2014-11-17", interval=args.dc_interval, keep_jsonl=args.keep_jsonl)
    if args.what in ("attention", "all"):
        run_attention(root, snap_date=args.snapshot_date, keep_jsonl=args.keep_jsonl)
    return 0


if __name__ == "__main__":
    sys.exit(main())
