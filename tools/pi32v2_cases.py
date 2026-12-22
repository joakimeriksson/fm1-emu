#!/usr/bin/env python3
"""Replay pi32v2-isa's CC0 FM-1 captures on the table, corpus and raw decoders (Python 3.11+).

With the checkout at gen_pi32v2.REV:
    python3 tools/pi32v2_cases.py ../pi32v2-isa > /tmp/fm1.cases
    FM1_CASES=/tmp/fm1.cases cargo test -p fm1-core --test pi32v2 -- --nocapture

pi32v2.cases and pi32v2-corpus.cases contain selected lines of this output. No vendor
tools, generated expectations or Python imports from the checkout are needed.
"""
import json
from pathlib import Path
import sys
import tomllib

from gen_pi32v2 import bit


def partner(row, table):
    # The runner records the second instruction as operands. It is always
    # a short word load or store. Obtain the layout from the same table.
    if "pair_b" not in row:
        return b""
    p = row["pair_b"]
    insn = table[p["id"]]
    assert p["id"] in ("ld.w", "st.w")
    field = insn["fields"]["n"]
    values = {"d": p["d"], "b": p["b"], field["letters"]: p["n"] // field["scale"]}
    raw = 0
    for i, c in reversed(list(enumerate(insn["encoding"][0]))):
        if c in values:
            raw |= (values[c] & 1) << bit(i)
            values[c] >>= 1
        elif c == "1":
            raw |= 1 << bit(i)
    return raw.to_bytes(2, "little")


def records(hw, table):
    for run in ("fm1-2026-10-24", "fm1-2026-10-24-v2", "fm1-2026-10-24-v3",
                "fm1-2026-11-14-bit12", "smk37-2026-12-10-fp-pairs"):
        folder = hw / run
        patterns = {}
        for file in sorted(folder.glob("*patterns.json")):
            patterns.update(json.loads(file.read_text()))
        for file in sorted(folder.glob("*.jsonl")):
            for n, line in enumerate(file.read_text().splitlines(), 1):
                if not line.strip():
                    continue
                r = json.loads(line)
                if any(k in r for k in ("before", "after", "entry", "model")):
                    continue
                name = r["id"]
                if name.startswith("ld.w.npc"):
                    continue  # these read the runner's code, missing from the capture
                code = bytes.fromhex(r["bytes"]) + partner(r, table)
                pc = r.get("stub", 0x1c30000)
                after = r["tgt"] if r.get("exit") else pc + len(code)
                if after is None:
                    continue
                regs = r.get("in_values", r["in"])
                words = patterns.get(r["batch"], [])
                start = r.get("scratch", 0)
                # Retain scratch words near each input pointer and each store.
                addrs = [*regs, *(int(k, 16) for k in r.get("mem", {}))]
                if "pair_b" in r:
                    p = r["pair_b"]
                    addrs.append(regs[p["b"]] + p["n"])
                if name in {"rmw.shl3.r", "rmw.shl3.i", "rmw.and.invr"}:
                    # Include the target even for a write of the old value.
                    v = r["values"]
                    offset = (v["n"] ^ 32) - 32
                    addrs.append(regs[v["r"]] + 4 * offset)
                initial = {}
                for addr in addrs:
                    addr &= ~3
                    if start <= addr < start + 4 * len(words):
                        initial[addr] = words[(addr - start) // 4]
                updates = [f"{i:x}={v:x}" for i, v in enumerate(r["out"]) if regs[i] != v]
                mem = [f"{k:x}:{v:x}" for k, v in sorted(initial.items())]
                changes = [f"{int(k, 16):x}={v:x}" for k, v in r.get("mem", {}).items()]
                yield (f"{run}/{file.name}:{n}", name, code.hex(),
                       *(f"{v & 0xffffffff:x}" for v in [pc, after, r["flags_in"] & 15, r["psr_out"] & 15, *regs]),
                       *updates, *mem, *changes)


if __name__ == "__main__":
    root = Path(sys.argv[1])
    table = tomllib.loads((root / "isa/pi32v2.toml").read_text())
    for record in records(root / "hw", {i["id"]: i for i in table["insn"]}):
        print(*record)
