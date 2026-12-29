fn main() {
    println!("cargo:rerun-if-env-changed=RUSTQUANT_BUILD_TAG");
    // CI 发版时注入 v0.1.<run_number>；本地构建回退到 Cargo 包版本。
    let tag = std::env::var("RUSTQUANT_BUILD_TAG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("v{}", env!("CARGO_PKG_VERSION")));
    println!("cargo:rustc-env=RUSTQUANT_BUILD_TAG={tag}");
}
