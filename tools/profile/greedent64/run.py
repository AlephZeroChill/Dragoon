#!/usr/bin/env python3
"""Run one instrumented, headless, unthrottled Greedent64 session and leave CSVs (and optionally a perf profile).

usage: run.py LABEL ROM [--slot N] [--frames N] [--tier default|t0|t1] [--rollback DEPTH] [--perf]
Everything lives under build/profile/, which git ignores: ROMs, savestates and results never enter the repository.
"""
import argparse, os, pathlib, subprocess, sys

root = pathlib.Path(__file__).resolve().parents[3]
work = root / "build/profile"
exe = root / "build/greedent64-profile/target/release/greedent64"

p = argparse.ArgumentParser()
p.add_argument("label"); p.add_argument("rom")
p.add_argument("--slot"); p.add_argument("--frames", default="1200")
p.add_argument("--tier", default="default"); p.add_argument("--rollback"); p.add_argument("--perf", action="store_true")
p.add_argument("--timeout", type=float, default=60)
a = p.parse_args()

out = work / "out" / a.label
env = dict(os.environ, XDG_CONFIG_HOME=str(work / "config"), XDG_DATA_HOME=str(work / "data"),
           XDG_CACHE_HOME=str(work / "cache"), SDL_AUDIO_DRIVER="dummy", DRAGOON_OUT=str(out),
           DRAGOON_FRAMES=a.frames, DRAGOON_TIER=a.tier, GREEDENT64_JIT_STATS="1")
if a.rollback:
    env |= {"GREEDENT64_ROLLBACK_TEST": a.rollback, "GREEDENT64_ROLLBACK_TEST_INTERVAL": str(int(a.rollback) + 2)}
cmd = [str(exe), "--disable-speed-limiter", "--rng-seed", "1"]
if a.slot:
    cmd += ["--load-state", a.slot]
cmd.append(str(work / f"{a.rom}.z64"))
if a.perf:
    cmd = ["perf", "record", "-q", "-F", "4000", "-e", "cycles:u", "-o", f"{out}.perf", "--"] + cmd
with open(f"{out}.log", "w") as log:
    r = subprocess.run(["gamescope", "--backend", "headless", "--immediate-flips", "-r", "1000", "-W", "640", "-H", "480",
                        "--"] + cmd, env=env, stdout=log, stderr=log, timeout=a.timeout)
n = sum(1 for _ in open(f"{out}.frames.csv")) - 1
print(f"{a.label}: exit {r.returncode}, {n} frames")
sys.exit(0 if n >= int(a.frames) else 1)
