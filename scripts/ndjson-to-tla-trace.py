#!/usr/bin/env python3
import json, sys, pathlib

TLC_SAFE_INT_LIMIT = 2_000_000_000

def tla_str(v: str) -> str:
    return '"' + v.replace('\\', '\\\\').replace('"', '\\"') + '"'

def tla_bool(v: bool) -> str:
    return "TRUE" if v else "FALSE"

def main():
    if len(sys.argv) != 4:
        print("usage: ndjson-to-tla-trace.py <ndjson> <module_name> <out_tla>", file=sys.stderr)
        sys.exit(2)
    ndjson_path, mod_name, out_path = sys.argv[1], sys.argv[2], sys.argv[3]
    events = []
    with open(ndjson_path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            events.append(json.loads(line))

    # Order-preserving compression for integers exceeding TLC's 32-bit signed int range
    large_ints = sorted({
        v
        for ev in events
        for v in ev.values()
        if isinstance(v, int) and not isinstance(v, bool) and v > TLC_SAFE_INT_LIMIT
    })
    large_map = {v: TLC_SAFE_INT_LIMIT + i for i, v in enumerate(large_ints)}

    rows = []
    for ev in events:
        fields = []
        for k, v in ev.items():
            if isinstance(v, bool):
                val = tla_bool(v)
            elif isinstance(v, int):
                val = str(large_map.get(v, v))
            else:
                val = tla_str(str(v))
            fields.append(f"{k} |-> {val}")
        rows.append("    [ " + ", ".join(fields) + " ]")

    tla = (
        f"---- MODULE {mod_name} ----\n"
        f"(* Auto-generated from {ndjson_path} ({len(events)} events) *)\n"
        f"EXTENDS Sequences, Naturals\n\n"
        f"TraceEvents == <<\n"
        + ",\n".join(rows)
        + "\n>>\n====\n"
    )
    pathlib.Path(out_path).write_text(tla, encoding="utf-8")
    print(f"Wrote {out_path} with {len(events)} events")

if __name__ == "__main__":
    main()
