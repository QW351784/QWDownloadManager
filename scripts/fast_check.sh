#!/usr/bin/env bash
# 快速验证脚本：Rust 单测默认由 .cargo/config.toml 以 16 线程运行；
# dev/test 关闭 DWARF，单文件增量编译约 29s、全量 1397 单测约 32s。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="/home/user/.cargo/bin:/home/user/flutter/bin:$PATH"
export TMPDIR="${TMPDIR:-/home/user/.cache/qw-tmp}"
mkdir -p "$TMPDIR"
mode="${1:-all}"
if [ "$mode" = "target" ]; then
  shift
  exec cargo test --manifest-path native/Cargo.toml --lib -- "$@"
fi
cargo fmt --manifest-path native/Cargo.toml -- --check
case "$mode" in
  rust)
    cargo test --manifest-path native/Cargo.toml --lib
    ;;
  windows)
    cargo check --manifest-path native/Cargo.toml --target x86_64-pc-windows-gnu
    ;;
  flutter)
    (cd app && flutter analyze)
    ;;
  all)
    cargo test --manifest-path native/Cargo.toml --lib
    cargo check --manifest-path native/Cargo.toml --target x86_64-pc-windows-gnu
    (cd app && flutter analyze)
    ;;
  *)
    echo "usage: $0 [all|rust|windows|flutter|target <test-filter>]" >&2
    exit 2
    ;;
esac
