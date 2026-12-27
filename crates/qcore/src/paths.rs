//! 路径解析：行情数据目录、工作区目录、导出目录。
//!
//! 目标：无论从哪个工作目录启动（双击 exe、快捷方式、终端、CI），
//! 都能定位到同一份行情数据、同一个缓存库、同一批输出目录，
//! 不再依赖「当前工作目录」这一隐式前提。

use std::path::{Component, Path, PathBuf};

/// 数据根目录候选相对路径（相对某个基准目录）。
pub const DATA_ROOT_CANDIDATES: &[&str] = &["行情/quant_data_v2", "quant_data_v2"];

/// 判断目录是否为 quant_data_v2 数据根。
pub fn is_data_root(p: &Path) -> bool {
    p.join("manifest.json").is_file() && p.join("stock").is_dir()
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
}
