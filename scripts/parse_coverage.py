#!/usr/bin/env python3
"""Summarize production-only line coverage from `cargo llvm-cov --text`.

Tests inside `#[cfg(test)] mod tests` are excluded. A bare `#[cfg(test)]`
before a test helper is not a cutoff, because production code may follow it.
This distinction matters for `sh-app/src/config_store.rs`.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

LINE_RE = re.compile(r"^\s*(\d+)\|(\s*)(\d*)\|(.*)$")
SECTION_RE = re.compile(r"^(.*\.rs):$")


def parse(path: Path) -> tuple[int, int, list[tuple[str, int, int]]]:
    sections: dict[str, list[tuple[str, str]]] = {}
    current: str | None = None
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        match = SECTION_RE.match(line.strip())
        if match:
            current = match.group(1)
            sections[current] = []
            continue
        if current is None:
            continue
        match = LINE_RE.match(line)
        if match:
            sections[current].append((match.group(3), match.group(4)))

    total = covered = 0
    per_file: list[tuple[str, int, int]] = []
    for name, rows in sections.items():
        normalized = name.replace("\\", "/")
        if "/tests/" in normalized:
            continue
        cutoff: int | None = None
        for index, (_, source) in enumerate(rows):
            if source.strip() != "#[cfg(test)]":
                continue
            for _, later in rows[index + 1 :]:
                if later.strip():
                    if later.strip().startswith("mod tests"):
                        cutoff = index
                    break
            if cutoff is not None:
                break

        counted = rows if cutoff is None else rows[:cutoff]
        file_total = sum(1 for count, _ in counted if count != "")
        file_covered = sum(1 for count, _ in counted if count not in ("", "0"))
        total += file_total
        covered += file_covered
        per_file.append((name, file_covered, file_total))
    return total, covered, per_file


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit(f"usage: {Path(sys.argv[0]).name} <llvm-cov-text-output>")
    total, covered, per_file = parse(Path(sys.argv[1]))
    for name, file_covered, file_total in per_file:
        pct = 100.0 * file_covered / file_total if file_total else 0.0
        print(f"{Path(name).name:20} {file_covered:5}/{file_total:5} {pct:6.2f}%")
    pct = 100.0 * covered / total if total else 0.0
    print(f"{'TOTAL':20} {covered:5}/{total:5} {pct:6.2f}%")


if __name__ == "__main__":
    main()
