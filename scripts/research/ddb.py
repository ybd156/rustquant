# -*- coding: utf-8 -*-
"""Minimal DuckDB C-API reader via ctypes (no duckdb python package available).

Usage:
    from ddb import query
    rows = query("SELECT ...", db_path)
Returns list of tuples of strings (NULL -> None).
"""
import ctypes
import os
from pathlib import Path

_DLL = None


def _load():
    global _DLL
    if _DLL is not None:
        return _DLL
    root = Path(__file__).resolve().parents[2]
    dll_path = root / "bin" / "duckdb.dll"
    d = ctypes.CDLL(str(dll_path))
    d.duckdb_open.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
    d.duckdb_open.restype = ctypes.c_int
    d.duckdb_connect.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
    d.duckdb_connect.restype = ctypes.c_int
    d.duckdb_disconnect.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
    d.duckdb_close.argtypes = [ctypes.POINTER(ctypes.c_void_p)]

    class DuckdbResult(ctypes.Structure):
        _fields_ = [
            ("deprecated_column_count", ctypes.c_uint64),
            ("deprecated_row_count", ctypes.c_uint64),
            ("deprecated_rows_changed", ctypes.c_uint64),
            ("deprecated_columns", ctypes.c_void_p),
            ("deprecated_error_message", ctypes.c_char_p),
            ("internal_data", ctypes.c_void_p),
        ]

    d.DuckdbResult = DuckdbResult
    d.duckdb_query.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.POINTER(DuckdbResult)]
    d.duckdb_query.restype = ctypes.c_int
    d.duckdb_destroy_result.argtypes = [ctypes.POINTER(DuckdbResult)]
    d.duckdb_column_count.argtypes = [ctypes.POINTER(DuckdbResult)]
    d.duckdb_column_count.restype = ctypes.c_uint64
    d.duckdb_row_count.argtypes = [ctypes.POINTER(DuckdbResult)]
    d.duckdb_row_count.restype = ctypes.c_uint64
    d.duckdb_value_varchar.argtypes = [ctypes.POINTER(DuckdbResult), ctypes.c_uint64, ctypes.c_uint64]
    d.duckdb_value_varchar.restype = ctypes.c_void_p
    d.duckdb_free.argtypes = [ctypes.c_void_p]
    _DLL = d
    return d


def default_db():
    root = Path(__file__).resolve().parents[2]
    env = os.environ.get("RUSTQUANT_DB")
    return env if env else str(root / ".cache" / "quant.duckdb")


def query(sql, db_path=None, max_rows=None):
    d = _load()
    db = ctypes.c_void_p()
    con = ctypes.c_void_p()
    path = (db_path or default_db()).encode("utf-8")
    if d.duckdb_open(path, ctypes.byref(db)) != 0:
        raise RuntimeError("duckdb_open failed: " + str(path))
    if d.duckdb_connect(db, ctypes.byref(con)) != 0:
        raise RuntimeError("duckdb_connect failed")
    res = d.DuckdbResult()
    try:
        rc = d.duckdb_query(con, sql.encode("utf-8"), ctypes.byref(res))
        if rc != 0:
            err = res.deprecated_error_message.decode("utf-8", "replace") if res.deprecated_error_message else "unknown"
            raise RuntimeError("query failed: " + err)
        ncol = d.duckdb_column_count(ctypes.byref(res))
        nrow = d.duckdb_row_count(ctypes.byref(res))
        if max_rows is not None:
            nrow = min(nrow, max_rows)
        out = []
        for r in range(nrow):
            row = []
            for c in range(ncol):
                p = d.duckdb_value_varchar(ctypes.byref(res), c, r)
                if not p:
                    row.append(None)
                else:
                    row.append(ctypes.string_at(p).decode("utf-8", "replace"))
                    d.duckdb_free(p)
            out.append(tuple(row))
        return out
    finally:
        d.duckdb_destroy_result(ctypes.byref(res))
        d.duckdb_disconnect(ctypes.byref(con))
        d.duckdb_close(ctypes.byref(db))


if __name__ == "__main__":
    import sys
    sql = sys.argv[1] if len(sys.argv) > 1 else "SELECT 42 AS answer"
    for row in query(sql)[:20]:
        print("\t".join("" if v is None else v for v in row))
