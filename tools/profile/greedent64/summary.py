#!/usr/bin/env python3
"""Summarise run.py CSVs: summary.py LABEL [START END]"""
import csv, pathlib, statistics as st, sys
out = pathlib.Path(__file__).resolve().parents[3] / "build/profile/out"
def pct(v, q): v = sorted(v); return v[min(len(v) - 1, int(len(v) * q))]
def rows(p): return [{k: (v if k in ("kind", "pc") else int(v)) for k, v in r.items()} for r in csv.DictReader(open(p))]
label = sys.argv[1]; lo, hi = (int(sys.argv[2]), int(sys.argv[3])) if len(sys.argv) > 3 else (0, 1 << 30)
fr = [r for r in rows(out / f"{label}.frames.csv") if lo <= r["frame"] < hi]
co = [r for r in rows(out / f"{label}.compiles.csv") if lo <= r["frame"] < hi]
wall = [r["wall_ns"] / 1e6 for r in fr]
comp = [(r["ns_t0"] + r["ns_t1"] + r["ns_rsp"]) / 1e6 for r in fr]
W, C = sum(wall), sum(r["cpu_ns"] for r in fr) / 1e6
print(f"{label} [{fr[0]['frame']},{fr[-1]['frame']}]: {len(fr)} frames ({sum(r['resim'] for r in fr)} resim), wall {W:.0f} ms, thread cpu {C:.0f} ms, compiling {sum(comp):.0f} ms = {100*sum(comp)/C:.1f}% of cpu")
print(f"  frame ms: mean {st.mean(wall):.3f} p50 {pct(wall,.5):.3f} p99 {pct(wall,.99):.2f} p99.9 {pct(wall,.999):.2f} max {max(wall):.2f}")
print(f"  compile ms/frame: p99 {pct(comp,.99):.2f} p99.9 {pct(comp,.999):.2f} max {max(comp):.2f}; frames compiling >1 ms: {sum(c>1 for c in comp)}, >4 ms: {sum(c>4 for c in comp)}")
for k in ("cpu_t0", "cpu_t1", "rsp"):
    c = [r for r in co if r["kind"] == k]
    if not c: continue
    t = [(r["build_ns"] + r["codegen_ns"] + r["finalize_ns"]) / 1e3 for r in c]; s = lambda f: sum(r[f] for r in c)
    g = s("guest") or 1
    print(f"  {k}: {len(c)} compiles, {sum(t)/1e3:.0f} ms, us each: mean {st.mean(t):.0f} p50 {pct(t,.5):.0f} p99 {pct(t,.99):.0f} max {max(t):.0f}; build/codegen/finalize {100*s('build_ns')/sum(t)/1e3:.0f}/{100*s('codegen_ns')/sum(t)/1e3:.0f}/{100*s('finalize_ns')/sum(t)/1e3:.0f}%"
          + (f"; per guest insn: {sum(t)*1e3/g:.0f} ns, {s('clif')/g:.1f} clif, {s('blocks')/g:.2f} blocks, {s('bytes')/g:.0f} host bytes" if s("guest") else f"; {s('clif')/len(c):.0f} clif, {s('bytes')/len(c):.0f} bytes each"))
