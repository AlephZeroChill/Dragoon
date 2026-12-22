#!/usr/bin/env python3
"""Shows where a benchmark spends its time: the hottest regions' machine code, with each instruction's share.

usage: hot.py [-n REGIONS] [-m PERCENT] COMMAND...
    -n  how many regions to show (1)
    -m  leave out blocks of instructions below this share of the region (0)

Example: MODES=best LAYOUTS=1 RUNS=99 tools/profile/hot.py target/release/examples/kernels run sort

Needs perf and objdump. The benchmark has to compile everything only once, so use one mode and one layout.
"""
import argparse, bisect, collections, os, pathlib, subprocess, tempfile

args = argparse.ArgumentParser(usage=__doc__)
args.add_argument("-n", type=int, default=1)
args.add_argument("-m", type=float, default=0)
args.add_argument("command", nargs=argparse.REMAINDER)
args = args.parse_args()

with tempfile.TemporaryDirectory() as d:
    d = pathlib.Path(d)
    record = ["perf", "record", "-q", "-e", "cycles:u", "-c", "20011", "-o", d / "perf"]
    subprocess.run(record + args.command, env=os.environ | {"DUMP": str(d)}, check=True, stdout=subprocess.DEVNULL)
    ips = subprocess.run(["perf", "script", "-i", d / "perf", "-F", "ip"], capture_output=True, text=True, check=True)
    hits = collections.Counter(int(x, 16) for x in ips.stdout.split())
    regions = sorted((int(p.stem, 16), p.stat().st_size, p) for p in d.glob("*.bin"))
    starts, total, by = [r[0] for r in regions], sum(hits.values()), collections.defaultdict(dict)
    for ip, n in hits.items():
        i = bisect.bisect(starts, ip) - 1
        if i >= 0 and ip < starts[i] + regions[i][1]:
            by[i][ip] = n
    inside = sum(sum(h.values()) for h in by.values())
    print(f"{total} samples, {inside / total:.0%} in {len(by)} of {len(regions)} regions")
    for i, h in sorted(by.items(), key=lambda x: -sum(x[1].values()))[: args.n]:
        start, size, path = regions[i]
        share = sum(h.values())
        print(f"\n=== {share / total:.1%} at {start:x}\n{path.with_suffix('.ir').read_text()}")
        dis = ["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", "-M", "intel", "--no-show-raw-insn"]
        out = subprocess.run(dis + [f"--adjust-vma={start}", path], capture_output=True, text=True, check=True).stdout
        for line in out.splitlines()[7:]:
            at = int(line.split(":")[0], 16)
            part = h.get(at, 0) / share * 100
            if part >= args.m:
                print(f"{part or 0:5.1f} {line.strip()}" if part else f"      {line.strip()}")
