//! t57：数据库锁冲突退避重试的单测（纯逻辑，不依赖真实文件锁）。
use std::cell::{Cell, RefCell};

use qpaper::daily::{describe_db_error, is_db_lock_error, retry_on_db_lock, LOCK_RETRY_DELAYS_MS};

#[test]
fn lock_error_detection_matches_duckdb_messages() {
    let e = anyhow::anyhow!(
        "从本地快照/DuckDB 库载入行情失败: IO Error: Could not set lock on file \"x.duckdb\": Conflicting lock is held in ..."
    );
    assert!(is_db_lock_error(&e));
    let e2 = anyhow::anyhow!("IO Error: 另一个程序正在使用此文件，进程无法访问。");
    assert!(is_db_lock_error(&e2));
    let e3 = anyhow::anyhow!("请求超时");
    assert!(!is_db_lock_error(&e3));
    // 普通 IO 错误（哪怕消息里带 blocked 之类字样）不算锁冲突
    let e4 = anyhow::anyhow!("open blocked_file.txt failed: permission denied");
    assert!(!is_db_lock_error(&e4));
}

#[test]
fn retry_waits_only_for_lock_errors_and_stops_on_success() {
    // 锁冲突 → 短退避重试 → 第 3 次成功
    let calls = Cell::new(0);
    let waits: RefCell<Vec<(usize, u64)>> = RefCell::new(Vec::new());
    let out: anyhow::Result<()> = retry_on_db_lock(
        &[1, 1, 1],
        || {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err(anyhow::anyhow!(
                    "IO Error: Could not set lock on file \"paper.duckdb\""
                ))
            } else {
                Ok(())
            }
        },
        |n, ms, _| waits.borrow_mut().push((n, ms)),
    );
    assert!(out.is_ok());
    assert_eq!(calls.get(), 3);
    assert_eq!(*waits.borrow(), vec![(1, 1), (2, 1)]);

    // 重试耗尽：返回最后一次错误，尝试次数 = 1 + delays.len()，提示里写明重试次数
    let calls2 = Cell::new(0);
    let out2: anyhow::Result<()> = retry_on_db_lock(
        &[1, 1],
        || {
            calls2.set(calls2.get() + 1);
            Err(anyhow::anyhow!("IO Error: Could not set lock on file"))
        },
        |_, _, _| {},
    );
    assert!(out2.is_err());
    assert_eq!(calls2.get(), 3);
    let msg = describe_db_error(&out2.unwrap_err());
    assert!(msg.contains("已退避重试 3 次"), "msg = {msg}");
    assert!(msg.contains("占用"), "msg = {msg}");

    // 非锁错误：只调用一次，不触发重试回调
    let calls3 = Cell::new(0);
    let out3: anyhow::Result<()> = retry_on_db_lock(
        &[1, 1],
        || {
            calls3.set(calls3.get() + 1);
            Err(anyhow::anyhow!("bad json body"))
        },
        |_, _, _| panic!("非锁错误不应触发重试"),
    );
    assert!(out3.is_err());
    assert_eq!(calls3.get(), 1);
    assert_eq!(describe_db_error(&out3.unwrap_err()), "bad json body");
}

#[test]
fn default_backoff_is_bounded() {
    assert_eq!(LOCK_RETRY_DELAYS_MS.len(), 3);
    assert_eq!(LOCK_RETRY_DELAYS_MS.iter().sum::<u64>(), 4500);
}
