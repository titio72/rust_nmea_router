#!/usr/bin/env python3
"""Regenerate the PGN name table in src/bus_explorer/names.rs from pgns.json.

Usage: python3 scripts/gen_pgn_names.py

Rewrites the block between the `BEGIN GENERATED PGN_NAMES` / `END GENERATED PGN_NAMES`
markers. Run it after updating pgns.json; nothing is loaded at runtime.

A PGN with several canboat definitions (proprietary PGNs shared by manufacturers, group
functions, transport-protocol variants) gets one generic label instead of an arbitrary
variant's name.
"""
import json
import re
import sys
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PGNS = ROOT / "pgns.json"
TARGET = ROOT / "src" / "bus_explorer" / "names.rs"
BEGIN = "// BEGIN GENERATED PGN_NAMES (scripts/gen_pgn_names.py)"
END = "// END GENERATED PGN_NAMES"

# Multi-definition PGNs whose variants do not share a "Manufacturer: ..." prefix.
OVERRIDES = {
    60416: "ISO Transport Protocol, Connection Management",
    61184: "Proprietary: Seatalk / Victron",
    126208: "NMEA - Group Function",
    129808: "DSC Call Information",
}

MAX_MAKERS = 4


def generic_name(descriptions):
    makers = []
    for d in descriptions:
        m = re.match(r"([^:]+): ", d)
        if m and m.group(1) not in makers:
            makers.append(m.group(1))
    if not makers:
        raise SystemExit(f"no generic name rule for variants: {descriptions}")
    shown = " / ".join(makers[:MAX_MAKERS])
    return f"Proprietary: {shown}" + (" / ..." if len(makers) > MAX_MAKERS else "")


def build():
    by_pgn = defaultdict(list)
    for p in json.loads(PGNS.read_text())["PGNs"]:
        by_pgn[p["PGN"]].append(p["Description"])
    names = {}
    for pgn, descs in by_pgn.items():
        if len(descs) == 1:
            names[pgn] = descs[0]
        else:
            names[pgn] = OVERRIDES.get(pgn) or generic_name(descs)
    return dict(sorted(names.items()))


def rust_str(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def main():
    names = build()
    lines = [BEGIN, "/// Sorted by PGN. Generated from `pgns.json`; do not edit by hand.", "const PGN_NAMES: &[(u32, &str)] = &["]
    lines += [f"    ({pgn}, {rust_str(name)})," for pgn, name in names.items()]
    lines += ["];", END]
    block = "\n".join(lines)

    src = TARGET.read_text()
    pattern = re.compile(re.escape(BEGIN) + r".*?" + re.escape(END), re.S)
    if not pattern.search(src):
        sys.exit(f"markers not found in {TARGET}")
    TARGET.write_text(pattern.sub(lambda _: block, src, count=1))
    print(f"wrote {len(names)} PGN names to {TARGET.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
