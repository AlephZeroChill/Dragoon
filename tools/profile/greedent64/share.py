#!/usr/bin/env python3
"""Where the emulation thread's user-mode cycles go: share.py LABEL"""
import collections, pathlib, re, subprocess, sys
out = pathlib.Path(__file__).resolve().parents[3] / "build/profile/out"
f = out / f"{sys.argv[1]}.perf"
t = subprocess.run(["perf", "script", "-i", f, "-F", "tid,period,ip,sym,dso", "--no-inline"], capture_output=True, text=True).stdout
th = collections.defaultdict(collections.Counter)
for l in t.splitlines():
    m = re.match(r"\s*(\d+)\s+(\d+)\s+([0-9a-f]+)\s+(.*?)\s+\((.*)\)\s*$", l)
    if m: th[m[1]][(re.sub(r"\+0x[0-9a-f]+$", "", m[4]), m[5])] += int(m[2])
def cat(s, d):
    if s.startswith("jit_"): return "generated code: " + s.rsplit("_", 1)[0][4:]
    if re.search(r"cranelift|regalloc2|compile_block|compile_cfg|emit_cpu|emit_fast|emit_rsp|emit_cop1|FunctionBuilder|GprCache|discover_|gimli|bumpalo|smallvec|emit_vte|target_lexicon", s): return "compiling"
    if re.search(r"cold_block|cold_jit_op|interpreter_one|cpu_instructions|fpu_instructions|cache::", s): return "cold-block interpreter"
    if re.search(r"jit::cpu|cpu_helper", s): return "JIT dispatch and helpers"
    if re.search(r"rsp", s, re.I): return "RSP outside generated code"
    if re.search(r"rollback|snapshot|hash|savestate", s): return "rollback"
    if re.search(r"RDP|Vulkan|Granite|vulkan|radv|anv|vk", s) or any(g in d for g in ("vulkan", "mesa", "radeon", "nvidia", "intel")): return "RDP and Vulkan"
    if "libc" in d and re.search("mem(cpy|move|set)", s): return "memcpy/memset"
    return "other"
main = max(th, key=lambda k: sum(v for (s, _), v in th[k].items() if s.startswith("jit_")))
c = th[main]; T = sum(c.values()); g = collections.Counter()
for (s, d), v in c.items(): g[cat(s, d)] += v
print(f"{sys.argv[1]}: emulation thread, {T/1e9:.1f}G user cycles ({100*T/sum(sum(x.values()) for x in th.values()):.0f}% of the process)")
for k, v in g.most_common(): print(f"  {100*v/T:5.1f}%  {k}")
print("  top 'other':", ", ".join(f"{s[:50]} {100*v/T:.1f}%" for (s, d), v in c.most_common() if cat(s, d) == "other")[:600])
