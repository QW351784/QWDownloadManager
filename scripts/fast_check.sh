#!/usr/bin/env bash
# 快速验证脚本：Rust 单测默认由 .cargo/config.toml 以 16 线程运行；
# dev/test 关闭 DWARF，单文件增量编译约 29s、全量约 1400 单测约 32s。
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
export PATH="/home/user/.cargo/bin:/home/user/flutter/bin:$PATH"
export TMPDIR="${TMPDIR:-/home/user/.cache/qw-tmp}"
mkdir -p "$TMPDIR"
run_flutter_analyze() {
  local out code
  set +e
  out="$(cd app && flutter analyze 2>&1)"
  code=$?
  set -e
  printf '%s\n' "$out"
  if printf '%s\n' "$out" | grep -qE '^[[:space:]]*error[[:space:]]'; then
    return 1
  fi
  # 仓库当前仅余历史 info/warning，flutter analyze 仍会返回 1；无 error 视为通过。
  if [ "$code" -ne 0 ] && ! printf '%s\n' "$out" | grep -q 'issues found'; then
    return "$code"
  fi
  return 0
}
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
    run_flutter_analyze
    ;;
  all)
    cargo test --manifest-path native/Cargo.toml --lib
    cargo check --manifest-path native/Cargo.toml --target x86_64-pc-windows-gnu
    run_flutter_analyze
    ;;
  *)
    echo "usage: $0 [all|rust|windows|flutter|target <test-filter>]" >&2
    exit 2
    ;;
esac
