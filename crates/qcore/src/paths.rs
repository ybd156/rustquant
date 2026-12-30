//! 路径解析：行情数据目录、工作区目录、导出目录。
//!
//! 目标：无论从哪个工作目录启动（双击 exe、快捷方式、终端、CI），
//! 都能定位到同一份行情数据、同一个缓存库、同一批输出目录，
//! 不再依赖「当前工作目录」这一隐式前提。

use std::path::{Component, Path, PathBuf};

/// 数据根目录候选相对路径（相对某个基准目录）。
pub const DATA_ROOT_CANDIDATES: &[&str] = &["行情/quant_data_v2", "quant_data_v2"];

/// DB-only 标记文件名：`<data_root>/.db_only`。
///
/// 原始行情 parquet（`quant_data_v2`）归档/删除后，只要数据根目录里保留这个
/// 极小标记文件，分片库（DuckDB）就是运行时唯一真源。标记内容为 JSON：
/// `{"schema":"rustquant.db_only.v1","raw_version":"v2.20261228.180438","note":"..."}`，
/// 其中 `raw_version` 可选（与分片库 `sync_state` 首段一致）。
pub const DB_ONLY_MARKER: &str = ".db_only";

/// 安装器写入的程序目录配置文件：`<exe目录>/rustquant.conf`。
///
/// 安装包把桌面端装到独立目录后，程序目录向上不再能找到开发工作区，
/// 因此由安装器在 exe 旁写入：
/// ```text
/// workspace=D:\Documents\量化学习\rustquant
/// data_root=D:\Documents\量化学习\行情\quant_data_v2
/// ```
/// 用于定位 `.cache/db`、`docs/`、输出目录与 DB-only 行情根目录。
/// 环境变量 `RUSTQUANT_CONFIG` 可指定其它配置文件（测试/多环境用）。
pub const INSTALL_CONFIG_FILE: &str = "rustquant.conf";

/// 读取程序目录安装配置的原始文本（兼容 UTF-8（含 BOM）与 UTF-16 LE/BE）。
pub fn install_config_text() -> Option<String> {
    let path = if let Some(p) = std::env::var_os("RUSTQUANT_CONFIG") {
        if p.is_empty() { None } else { Some(PathBuf::from(p)) }
    } else {
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join(INSTALL_CONFIG_FILE)))
    }?;
    let bytes = std::fs::read(path).ok()?;
    Some(decode_config_bytes(&bytes))
}

fn decode_config_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let u: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// 解析安装配置（纯函数）：`key=value` 行，忽略空行、`#`/`;` 注释、`[section]`；
/// 键名大小写不敏感；值去除首尾空白与成对引号；空值视为未配置。
pub fn parse_install_config(text: &str, key: &str) -> Option<String> {
    let want = key.trim();
    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        if !k.trim().eq_ignore_ascii_case(want) {
            continue;
        }
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
        {
            &v[1..v.len() - 1]
        } else {
            v
        };
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

/// 读取安装配置中的一个键（优先 `RUSTQUANT_CONFIG`，否则 exe 旁的 `rustquant.conf`）。
pub fn install_config_value(key: &str) -> Option<String> {
    parse_install_config(&install_config_text()?, key)
}

/// 统一数据目录：安装器只让用户选一次数据目录，写入 `rustquant.conf` 的 `data_dir`。
///
/// 该目录同时充当工作区（`.cache/db`、回测输出、文档）与数据根（`.db_only`），
/// 行情因子、新闻语料、下载临时目录也全部位于其下，不再需要 workspace + data_root 两个路径。
/// 环境变量 `RUSTQUANT_DATA_DIR` 可覆盖配置（测试/多环境用）。
pub fn unified_data_dir() -> Option<PathBuf> {
    if let Some(env) = std::env::var_os("RUSTQUANT_DATA_DIR") {
        if !env.is_empty() {
            return Some(normalize_path(Path::new(&env)));
        }
    }
    install_config_value("data_dir").map(|s| normalize_path(Path::new(&s)))
}

/// 数据根下的 DB-only 标记文件路径。
pub fn db_only_marker_path(p: &Path) -> PathBuf {
    p.join(DB_ONLY_MARKER)
}

/// 目录是否带 DB-only 标记（`.db_only` 为普通文件）。
pub fn is_db_only_root(p: &Path) -> bool {
    db_only_marker_path(p).is_file()
}

/// 生成 DB-only 标记文件内容（JSON 示例；`raw_version` 可选）。
pub fn db_only_marker_content(raw_version: Option<&str>) -> String {
    fn esc(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 8);
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out
    }
    let mut fields = vec![
        "\"schema\":\"rustquant.db_only.v1\"".to_string(),
    ];
    if let Some(v) = raw_version.filter(|s| !s.trim().is_empty()) {
        fields.push(format!("\"raw_version\":\"{}\"", esc(v.trim())));
    }
    fields.push(format!(
        "\"note\":\"{}\"",
        esc("原始 parquet 已归档/删除；分片库（DuckDB）为运行时唯一真源")
    ));
    format!("{{{}}}", fields.join(","))
}

/// 判断目录是否为合法数据根：
/// - 传统原始数据根：`manifest.json` 文件 + `stock/` 目录；或
/// - DB-only 数据根：存在 `<p>/.db_only` 文件（即使 `manifest.json` / `stock/` 均已删除）。
pub fn is_data_root(p: &Path) -> bool {
    (p.join("manifest.json").is_file() && p.join("stock").is_dir()) || is_db_only_root(p)
}

/// 词法规范化路径：去掉 `.`，折叠 `..`（不访问文件系统）。
pub fn normalize_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// 从 `start` 开始逐级向上（含自身，最多 `max_up` 级）查找行情数据根。
pub fn find_data_root_up(start: &Path, max_up: usize) -> Option<PathBuf> {
    let mut cur = Some(normalize_path(start));
    for _ in 0..=max_up {
        let base = cur?;
        if is_data_root(&base) {
            return Some(base);
        }
        for c in DATA_ROOT_CANDIDATES {
            let cand = base.join(c);
            if is_data_root(&cand) {
                return Some(cand);
            }
        }
        cur = base.parent().map(|p| p.to_path_buf());
    }
    None
}

/// 数据根目录解析结果。
pub struct DataRootResolution {
    pub path: PathBuf,
    pub found: bool,
    pub source: String,
    pub searched: Vec<String>,
}

/// 解析行情数据根目录。
///
/// 顺序：`--data-root` 显式参数 → 环境变量 `RUSTQUANT_DATA_ROOT` →
/// 当前工作目录向上查找 → 可执行文件所在目录向上查找。
pub fn resolve_data_root(explicit: Option<&str>) -> DataRootResolution {
    let mut searched = Vec::new();
    if let Some(e) = explicit {
        let p = normalize_path(Path::new(e));
        let found = is_data_root(&p);
        searched.push(format!("参数 --data-root {}", p.display()));
        return DataRootResolution {
            path: p,
            found,
            source: "--data-root".into(),
            searched,
        };
    }
    if let Some(env) = std::env::var_os("RUSTQUANT_DATA_ROOT") {
        if !env.is_empty() {
            let p = normalize_path(Path::new(&env));
            let found = is_data_root(&p);
            searched.push(format!("环境变量 RUSTQUANT_DATA_ROOT={}", p.display()));
            return DataRootResolution {
                path: p,
                found,
                source: "RUSTQUANT_DATA_ROOT".into(),
                searched,
            };
        }
    }
    // 统一数据目录（新安装器只写 data_dir）：workspace 与 data_root 合二为一。
    if let Some(p) = unified_data_dir() {
        let found = is_data_root(&p) || p.is_dir();
        searched.push(format!("安装配置 data_dir {}", p.display()));
        return DataRootResolution {
            path: p,
            found,
            source: "安装配置(data_dir)".into(),
            searched,
        };
    }
    // 旧版安装器配置：先读显式 data_root；没有则用配置的 workspace 推导相邻行情目录。
    if let Some(p) = install_config_value("data_root") {
        let p = normalize_path(Path::new(&p));
        searched.push(format!("安装配置 data_root {}", p.display()));
        if is_data_root(&p) {
            return DataRootResolution {
                path: p,
                found: true,
                source: "安装配置".into(),
                searched,
            };
        }
    }
    if let Some(ws) = install_config_value("workspace") {
        let ws = normalize_path(Path::new(&ws));
        let mut cands = vec![ws.join("行情").join("quant_data_v2"), ws.join("quant_data_v2")];
        if let Some(parent) = ws.parent() {
            cands.push(parent.join("行情").join("quant_data_v2"));
            cands.push(parent.join("quant_data_v2"));
        }
        for c in cands {
            if is_data_root(&c) {
                return DataRootResolution {
                    path: c,
                    found: true,
                    source: "安装配置(workspace)".into(),
                    searched,
                };
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd = normalize_path(&cwd);
        searched.push(format!("工作目录 {}", cwd.display()));
        if let Some(p) = find_data_root_up(&cwd, 5) {
            return DataRootResolution {
                path: p,
                found: true,
                source: "工作目录".into(),
                searched,
            };
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let dir = normalize_path(dir);
            searched.push(format!("程序目录 {}", dir.display()));
            if let Some(p) = find_data_root_up(&dir, 5) {
                return DataRootResolution {
                    path: p,
                    found: true,
                    source: "程序目录".into(),
                    searched,
                };
            }
        }
    }
    let fallback = std::env::current_dir()
        .map(|c| normalize_path(&c.join("..").join("行情").join("quant_data_v2")))
        .unwrap_or_else(|_| PathBuf::from("../行情/quant_data_v2"));
    DataRootResolution {
        path: fallback,
        found: false,
        source: "未找到".into(),
        searched,
    }
}

/// 从 `start` 向上查找 rustquant 工作区根目录（含 Cargo.toml 与 crates/qdata）。
pub fn find_workspace_up(start: &Path, max_up: usize) -> Option<PathBuf> {
    let mut cur = Some(normalize_path(start));
    for _ in 0..=max_up {
        let base = cur?;
        if base.join("Cargo.toml").is_file() && base.join("crates").join("qdata").is_dir() {
            return Some(base);
        }
        cur = base.parent().map(|p| p.to_path_buf());
    }
    None
}

/// 定位 rustquant 工作区根目录：工作目录向上 → 程序目录向上 → 数据目录旁的 `rustquant/`。
pub fn workspace_root() -> Option<PathBuf> {
    if let Some(env) = std::env::var_os("RUSTQUANT_WORKSPACE") {
        if !env.is_empty() {
            let p = normalize_path(Path::new(&env));
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    if let Some(p) = unified_data_dir() {
        return Some(p);
    }
    if let Some(ws) = install_config_value("workspace") {
        let p = normalize_path(Path::new(&ws));
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(p) = find_workspace_up(&cwd, 5) {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if let Some(p) = find_workspace_up(dir, 5) {
                return Some(p);
            }
        }
    }
    let r = resolve_data_root(None);
    if r.found {
        let mut cur = r.path.parent().map(|p| p.to_path_buf());
        for _ in 0..4 {
            let dir = match cur {
                Some(d) => d,
                None => break,
            };
            let cand = dir.join("rustquant");
            if find_workspace_up(&cand, 0).is_some() {
                return Some(cand);
            }
            cur = dir.parent().map(|p| p.to_path_buf());
        }
    }
    None
}

/// 导出目录：优先 `<工作区>/<name>`（不随启动目录漂移），否则 `<程序目录>/<name>`，最后 `./<name>`。
pub fn resolve_output_dir(name: &str) -> PathBuf {
    if let Some(ws) = workspace_root() {
        return ws.join(name);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join(name);
        }
    }
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rq_paths_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_data_dir_from_install_config() {
        let text = "\u{feff}# RustQuant\r\ndata_dir = \"D:\\RustQuantData\"\r\nversion=v0.1.143\r\n";
        assert_eq!(parse_install_config(text, "data_dir").as_deref(), Some("D:\\RustQuantData"));
        assert_eq!(parse_install_config(text, "DATA_DIR").as_deref(), Some("D:\\RustQuantData"));
        assert_eq!(parse_install_config(text, "workspace"), None);
    }

    #[test]
    fn normalize_collapses_dots() {
        assert_eq!(
            normalize_path(Path::new("a/b/../c/./d")),
            PathBuf::from("a/c/d")
        );
        assert_eq!(normalize_path(Path::new("./a")), PathBuf::from("a"));
    }

    #[test]
    fn is_data_root_requires_manifest_and_stock() {
        let d = tmp_dir("root");
        assert!(!is_data_root(&d));
        fs::write(d.join("manifest.json"), "{}").unwrap();
        assert!(!is_data_root(&d));
        fs::create_dir_all(d.join("stock")).unwrap();
        assert!(is_data_root(&d));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn is_data_root_accepts_db_only_marker() {
        let d = tmp_dir("dbonly");
        // 只有 .db_only 标记、没有任何原始目录/清单也算合法数据根
        assert!(!is_data_root(&d));
        fs::write(
            db_only_marker_path(&d),
            db_only_marker_content(Some("v2.20261228.180438")),
        )
        .unwrap();
        assert!(is_db_only_root(&d));
        assert!(is_data_root(&d));
        // 标记内容是 JSON 文本：raw_version 可省略
        let with_ver = db_only_marker_content(Some("v2.20261228.180438"));
        assert!(with_ver.contains("\"schema\":\"rustquant.db_only.v1\""));
        assert!(with_ver.contains("\"raw_version\":\"v2.20261228.180438\""));
        let without_ver = db_only_marker_content(None);
        assert!(without_ver.contains("\"schema\":\"rustquant.db_only.v1\""));
        assert!(!without_ver.contains("raw_version"));
        // 目录（而非文件）不能当标记
        let d2 = tmp_dir("dbonly_dir");
        fs::create_dir_all(db_only_marker_path(&d2)).unwrap();
        assert!(!is_data_root(&d2));
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&d2);
    }

    #[test]
    fn resolve_data_root_accepts_db_only_explicit_dir() {
        let d = tmp_dir("resolve_dbonly");
        fs::write(db_only_marker_path(&d), db_only_marker_content(None)).unwrap();
        let r = resolve_data_root(Some(&d.to_string_lossy()));
        assert!(r.found, "DB-only marker dir should resolve as found");
        assert_eq!(r.source, "--data-root");
        // 既无 manifest+stock 也无 .db_only → 仍未找到
        let empty = tmp_dir("resolve_empty");
        let r2 = resolve_data_root(Some(&empty.to_string_lossy()));
        assert!(!r2.found);
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn find_data_root_walks_up_to_db_only_marker() {
        let ws = tmp_dir("ws_dbonly");
        let root = ws.join("行情").join("quant_data_v2");
        fs::create_dir_all(&root).unwrap();
        fs::write(db_only_marker_path(&root), db_only_marker_content(None)).unwrap();
        let deep = ws.join("rustquant").join("bin");
        fs::create_dir_all(&deep).unwrap();
        let found = find_data_root_up(&deep, 5).unwrap();
        assert_eq!(found, normalize_path(&root));
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn find_data_root_walks_up_from_nested_dir() {
        let ws = tmp_dir("ws");
        let root = ws.join("行情").join("quant_data_v2");
        fs::create_dir_all(root.join("stock")).unwrap();
        fs::write(root.join("manifest.json"), "{}").unwrap();
        let deep = ws.join("rustquant").join("bin");
        fs::create_dir_all(&deep).unwrap();

        // 程序目录在 bin/，向上两级找到 行情/quant_data_v2
        let found = find_data_root_up(&deep, 5).unwrap();
        assert_eq!(found, normalize_path(&root));
        // 基准目录本身就是数据根
        assert_eq!(find_data_root_up(&root, 0).unwrap(), normalize_path(&root));
        // 无关目录找不到
        let other = tmp_dir("other");
        assert!(find_data_root_up(&other, 2).is_none());

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn find_workspace_up_detects_cargo_layout() {
        let ws = tmp_dir("cargo");
        fs::write(ws.join("Cargo.toml"), "[workspace]").unwrap();
        fs::create_dir_all(ws.join("crates").join("qdata")).unwrap();
        let bin = ws.join("target").join("debug");
        fs::create_dir_all(&bin).unwrap();
        assert_eq!(
            find_workspace_up(&bin, 4).unwrap(),
            normalize_path(&ws)
        );
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn parse_install_config_handles_bom_sections_comments_and_quotes() {
        let text = "\u{feff}[Install]\r\n# 安装器写入\r\nworkspace = D:\\Documents\\量化学习\\rustquant \r\n\
                    ; 注释\r\ndata_root=\"D:\\Documents\\量化学习\\行情\\quant_data_v2\"\r\n\
                    version=v0.1.138\r\nempty=\r\n";
        assert_eq!(
            parse_install_config(text, "workspace").as_deref(),
            Some("D:\\Documents\\量化学习\\rustquant")
        );
        assert_eq!(
            parse_install_config(text, "DATA_ROOT").as_deref(),
            Some("D:\\Documents\\量化学习\\行情\\quant_data_v2")
        );
        assert_eq!(parse_install_config(text, "version").as_deref(), Some("v0.1.138"));
        assert_eq!(parse_install_config(text, "empty"), None);
        assert_eq!(parse_install_config(text, "missing"), None);
    }

    #[test]
    fn decode_config_bytes_supports_utf8_bom_and_utf16le() {
        let s = "workspace=C:\\量化\\rustquant\n";
        let mut utf8 = vec![0xEF, 0xBB, 0xBF];
        utf8.extend_from_slice(s.as_bytes());
        assert_eq!(decode_config_bytes(&utf8), s);
        let mut le = vec![0xFF, 0xFE];
        for u in s.encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_config_bytes(&le), s);
        assert_eq!(
            parse_install_config(&decode_config_bytes(&le), "workspace").as_deref(),
            Some("C:\\量化\\rustquant")
        );
    }
}
