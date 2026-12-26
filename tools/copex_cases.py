#!/usr/bin/env python3
"""Write crates/fm1-core/tests/copex.cases from pi32v2-isa's FM-1 copex capture.

Keeps the records in the domain of capture's verify.py (its formulas say nothing outside it),
up to PER_MODE per mode spread over the capture, as `mode x y even odd` in hex.
tests/pi32v2.rs (copex_fm1_capture) checks the emulator against them within verify.py's limits.

    python3 tools/copex_cases.py ~/pi32v2-isa/hw/fm1-2026-12-23-copex
"""
import collections
import sys
from pathlib import Path

PER_MODE = 40
PINNED = "252f224d3f35598d65120ec32558a6cc2166785e"


def main(capture_dir):
    capture_dir = Path(capture_dir)
    sys.path.insert(0, str(capture_dir))
    import verify  # noqa: E402  (pi32v2-isa, MIT-0)

    by_mode = collections.defaultdict(list)
    for line in (capture_dir / "capture.txt").read_text().splitlines():
        if line.startswith("#"):
            continue
        mode, *w = line.split()
        mode, (x, y, lo, hi, _) = int(mode), (int(v, 16) for v in w)
        if verify.expect(mode, x, y) is not None:
            by_mode[mode].append(f"{mode} {x:08x} {y:08x} {lo:08x} {hi:08x}")
    out = [
        "# SPDX-FileCopyrightText: 2026 Julius Vitkauskas",
        "# SPDX-License-Identifier: MIT-0",
        f"# pi32v2-isa {PINNED} hw/fm1-2026-12-23-copex/capture.txt, written by tools/copex_cases.py:",
        "# the records in the domain of its verify.py, mode, source x and y, result even and odd word (hex)",
    ]
    for mode in sorted(by_mode):
        rows = by_mode[mode]
        step = max(1, len(rows) / PER_MODE)
        out += [rows[int(i * step)] for i in range(min(PER_MODE, len(rows)))]
    dest = Path(__file__).resolve().parent.parent / "crates/fm1-core/tests/copex.cases"
    dest.write_text("\n".join(out) + "\n")
    print(f"{dest}: {len(out) - 4} records, {len(by_mode)} modes")


if __name__ == "__main__":
    main(sys.argv[1])
