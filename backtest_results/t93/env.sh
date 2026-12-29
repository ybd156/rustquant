#!/usr/bin/env bash
# t93 验证环境：WSL 原生工具链（_scratch/sysroot + cargo）
export S=/root/workspaces/量化学习/_scratch/sysroot
export B=/root/workspaces/量化学习/_scratch/bin
export LD_LIBRARY_PATH=/root/workspaces/量化学习/rustquant-t93/target/release/build/libduckdb-sys/432d1409c19402db/out:$S/usr/lib/x86_64-linux-gnu
export PATH=/root/workspaces/量化学习/_scratch/cargo/bin:$B:$PATH
export CARGO_HOME=/root/workspaces/量化学习/_scratch/cargo
export RUSTUP_HOME=/root/workspaces/量化学习/_scratch/rustup
export CC=$B/cc CXX=$B/c++ AR=/usr/bin/ar
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=$B/cc
