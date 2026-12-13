#!/usr/bin/env python3
"""移植进度审计：按上游目录统计源码规模、函数数量和 Rust 对应规模。

用法：
  python3 scripts/port_audit.py
  python3 scripts/port_audit.py --scratch /path/to/scratch

上游源码只放在 scratch，不进仓库；本脚本用行数与函数数量给出可核对的
进度基线，避免每次靠记忆汇报“完成了多少”。
"""

from __future__ import annotations

import argparse
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SCRATCH = Path("/home/user/Doubao/chats/38457206647048450/scratch")

# name: (上游相对目录, Rust 目录, 上游扩展名, 上游函数/方法正则)
ENGINES = {
    "ghost": (
        "ghost-upstream/features/http_pack",
        "native/src/engines/ghost",
        (".py",),
        re.compile(r"^\s*(?:async\s+)?def\s+\w+", re.M),
    ),
    "gopeed": (
        "gopeed-upstream/internal/protocol/http",
        "native/src/engines/gopeed",
        (".go",),
        re.compile(r"^func\s+", re.M),
    ),
    "ab": (
        "ab-upstream/downloader/core/src/commonMain/kotlin/ir/amirab/downloader",
        "native/src/engines/ab",
        (".kt",),
        re.compile(r"^\s*(?:private\s+|internal\s+|public\s+|override\s+|suspend\s+)*fun\s+", re.M),
    ),
}


def count_files(directory: Path, suffixes: tuple[str, ...]) -> tuple[int, int]:
    files = [p for p in directory.rglob("*") if p.suffix in suffixes and p.is_file()]
    return len(files), sum(len(p.read_text(errors="ignore").splitlines()) for p in files)


def count_rust_functions(directory: Path) -> int:
    pattern = re.compile(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+\w+", re.M)
    return sum(
        len(pattern.findall(p.read_text(errors="ignore")))
        for p in directory.rglob("*.rs")
        if p.is_file()
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--scratch", type=Path, default=DEFAULT_SCRATCH)
    args = parser.parse_args()

    print(f"{'引擎':<8}{'上游文件':>8}{'上游行数':>10}{'上游函数':>10}"
          f"{'Rust文件':>10}{'Rust行数':>10}{'Rust函数':>10}")
    totals = [0, 0, 0, 0, 0, 0]
    for name, (upstream_rel, rust_rel, suffixes, function_re) in ENGINES.items():
        upstream = args.scratch / upstream_rel
        rust = ROOT / rust_rel
        if not upstream.exists() or not rust.exists():
            print(f"{name:<8}{'缺失':>8}")
            continue
        up_files, up_lines = count_files(upstream, suffixes)
        up_functions = sum(
            len(function_re.findall(p.read_text(errors="ignore")))
            for p in upstream.rglob("*")
            if p.suffix in suffixes and p.is_file()
        )
        rust_files, rust_lines = count_files(rust, (".rs",))
        rust_functions = count_rust_functions(rust)
        print(f"{name:<8}{up_files:>8}{up_lines:>10}{up_functions:>10}"
              f"{rust_files:>10}{rust_lines:>10}{rust_functions:>10}")
        for index, value in enumerate(
            (up_files, up_lines, up_functions, rust_files, rust_lines, rust_functions)
        ):
            totals[index] += value
    print(f"{'合计':<8}{totals[0]:>8}{totals[1]:>10}{totals[2]:>10}"
          f"{totals[3]:>10}{totals[4]:>10}{totals[5]:>10}")


if __name__ == "__main__":
    main()
