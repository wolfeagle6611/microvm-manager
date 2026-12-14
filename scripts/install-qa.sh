#!/usr/bin/env bash
set -euo pipefail

echo "=== 1. 安装官方 rustup 组件 ==="
rustup component add clippy rustfmt llvm-tools-preview
rustup toolchain install nightly --component miri

echo "=== 2. 安装 cargo-binstall (预编译二进制快速安装器) ==="
if ! command -v cargo-binstall &> /dev/null; then
    curl -L --proto '=https' --tlsv1.2 -sSf https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.sh | bash
fi

echo "=== 3. 安装依赖、安全与架构防腐化工具 ==="
cargo binstall -y \
    cargo-deny \
    cargo-audit \
    cargo-machete \
    cargo-modules \
    rust-code-analysis-cli

echo "=== 4. 安装测试、覆盖率与度量工具 ==="
cargo binstall -y \
    cargo-nextest \
    cargo-llvm-cov \
    cargo-mutants \
    cargo-semver-checks \
    cargo-bloat

echo "✅ 所有 Rust 代码质量与架构防腐化工具安装完成！"
