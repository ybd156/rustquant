//! `qupstream`：RustQuant 上游同步 / 只读查询命令行。
//!
//! 子命令：
//! - `sync-datahub`：夸克网盘 a-stock-quark 增量同步（原 `scripts/sync_datahub.py`）
//! - `upstream-sync --kind quark|ths|wencai`：GitHub 上游清单同步（原 `scripts/upstream_sync_*.py`）
//! - `ddb [SQL]`：只读 DuckDB 查询（原 `scripts/research/ddb.py`）
//! - `ext`：ext_data 扩展数据补采（原 `scripts/upstream_sync_ext.py`）

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(feature = "ddb")]
use qupstream::ddb;
use qupstream::sync_datahub::{self, SyncOptions};
use qupstream::upstream;

fn usage() -> String {
    [
        "qupstream — RustQuant 上游同步 / 只读查询",
        "",
        "用法：",
        "  qupstream sync-datahub [--cli PATH] [--node PATH] [--share-url URL] [--passcode CODE]",
        "                        [--save-dir NAME] [--prefix PREFIX]... [--all] [--local-dir DIR]",
        "  qupstream upstream-sync --kind quark|ths|wencai [--manifest PATH] [--body-out PATH] [--now TS]",
        "  qupstream ddb [SQL] [--db PATH] [--max-rows N]",
        "  qupstream ext [--what cb|cb_terms|lhb|moneyflow|north|attention|all] [--data-root DIR] [--since YYYY-MM-DD] [--until YYYY-MM-DD]",
        "  qupstream --help | --version",
    ]
    .join("\n")
}

fn run_sync_datahub(args: &[String]) -> u8 {
    let mut cli: Option<PathBuf> = None;
    let mut node: Option<String> = None;
    let mut share_url: Option<String> = None;
    let mut passcode = String::new();
    let mut save_dir: Option<String> = None;
    let mut prefixes: Vec<String> = Vec::new();
    let mut all = false;
    let mut local_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut take = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("参数 {a} 缺少取值"))
        };
        let r: Result<(), String> = (|| {
            match a {
                "--cli" => cli = Some(PathBuf::from(take(&mut i)?)),
                "--node" => node = Some(take(&mut i)?),
                "--share-url" => share_url = Some(take(&mut i)?),
                "--passcode" => passcode = take(&mut i)?,
                "--save-dir" => save_dir = Some(take(&mut i)?),
                "--prefix" => {
                    for p in take(&mut i)?.split(',') {
                        if !p.trim().is_empty() {
                            prefixes.push(p.trim().to_string());
                        }
                    }
                }
                "--all" => all = true,
                "--local-dir" => local_dir = Some(PathBuf::from(take(&mut i)?)),
                other => return Err(format!("未知参数 {other}")),
            }
            Ok(())
        })();
        if let Err(e) = r {
            let _ = writeln!(std::io::stderr(), "[quark] {e}");
            println!("{}", serde_json::json!({"ok": false, "error": e}));
            return 1;
        }
        i += 1;
    }
    let opts = SyncOptions {
        cli: cli.unwrap_or_else(sync_datahub::default_cli_path),
        node: node.unwrap_or_else(sync_datahub::default_node),
        share_url: share_url.unwrap_or_else(|| sync_datahub::DEFAULT_SHARE_URL.to_string()),
        passcode,
        save_dir: save_dir.unwrap_or_else(|| sync_datahub::DEFAULT_SAVE_DIR.to_string()),
        prefixes,
        all,
        local_dir: local_dir.unwrap_or_else(sync_datahub::default_local_dir),
        known_files: Vec::new(),
    };
    let mut progress = |line: &str| {
        let _ = writeln!(std::io::stderr(), "[quark] {line}");
    };
    match sync_datahub::run_sync(&opts, &mut progress) {
        Ok(summary) => {
            println!("{}", summary.to_json());
            if summary.ok() {
                0
            } else {
                2
            }
        }
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "[quark] 错误：{e}");
            println!("{}", serde_json::json!({"ok": false, "error": e}));
            1
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(|s| s.as_str()) else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };
    let rest = &args[1..];
    let code = match cmd {
        "--help" | "-h" | "help" => {
            println!("{}", usage());
            0
        }
        "--version" | "-V" => {
            println!("qupstream {}", env!("CARGO_PKG_VERSION"));
            0
        }
        "sync-datahub" => run_sync_datahub(rest),
        "upstream-sync" => match upstream::run_upstream_sync_cli(rest) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("upstream-sync 失败：{e}");
                1
            }
        },
        "ddb" => {
            #[cfg(feature = "ddb")]
            {
                match ddb::run_ddb_cli(rest) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("ddb 失败：{e}");
                        1
                    }
                }
            }
            #[cfg(not(feature = "ddb"))]
            {
                let _ = rest;
                eprintln!("qupstream 未启用 ddb 特性（需要 libduckdb）：请不带 --no-default-features 构建");
                2
            }
        }
        "ext" => {
            #[cfg(feature = "ddb")]
            {
                match qupstream::ext::run_ext_cli(rest) {
                    Ok(code) => code,
                    Err(e) => {
                        eprintln!("ext 失败：{e}");
                        1
                    }
                }
            }
            #[cfg(not(feature = "ddb"))]
            {
                let _ = rest;
                eprintln!("qupstream 未启用 ddb 特性（需要 libduckdb）：请不带 --no-default-features 构建");
                2
            }
        }
        other => {
            eprintln!("未知子命令 {other}\n\n{}", usage());
            2
        }
    };
    ExitCode::from(code)
}
