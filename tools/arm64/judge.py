"""Checks the AArch64 interpreter against Unicorn, which has QEMU's.

    python3 -m venv build/oracle/venv && build/oracle/venv/bin/pip install unicorn
    cargo build --release -p dragoon-arm64 --example cases
    build/oracle/venv/bin/python tools/arm64/judge.py [CASES [SEED]]

`cases` writes random instructions, what was in the registers and memory, and what the interpreter made of it. This runs the
same instructions with Unicorn. It shows the first differences, and which instructions only one of the two knows.
"""

import collections
import concurrent.futures
import os
import pathlib
import struct
import subprocess
import sys
import tempfile

import unicorn
from unicorn import arm64_const as A

ROOT = pathlib.Path(__file__).resolve().parents[2]
BASE, SIZE = 0x1000_0000, 0x40_0000
CODE = BASE + SIZE // 2
STATE = struct.Struct("<" + "16s" * 32 + "34Q4B")
V = [getattr(A, f"UC_ARM64_REG_Q{i}") for i in range(32)]
X = [getattr(A, f"UC_ARM64_REG_X{i}") for i in range(31)]
REST = [A.UC_ARM64_REG_SP, A.UC_ARM64_REG_PC, A.UC_ARM64_REG_TPIDR_EL0]
INITIAL = bytes((a * 0x9E3779B9 >> 13) & 0xFF for a in range(BASE, BASE + SIZE))


def run(path):
    """Gives the differences in a file: the code and what differs."""
    uc = unicorn.Uc(unicorn.UC_ARCH_ARM64, unicorn.UC_MODE_ARM)
    uc.ctl_set_cpu_model(A.UC_CPU_ARM64_A57)
    uc.mem_map(BASE, SIZE)
    uc.mem_write(BASE, INITIAL)
    # Floating point has to be switched on, and dc zva allowed.
    uc.reg_write(A.UC_ARM64_REG_CPACR_EL1, 3 << 20)
    written = []
    uc.hook_add(unicorn.UC_HOOK_MEM_WRITE, lambda uc, access, addr, size, value, data: written.append((addr, size)))
    data = pathlib.Path(path).read_bytes()
    at, wrong, ours, theirs, count = 0, [], collections.Counter(), collections.Counter(), 0
    while at < len(data):
        known, n, changed = data[at : at + 3]
        at += 3
        code = data[at : at + 4 * n]
        at += 4 * n
        before = STATE.unpack_from(data, at)
        after = STATE.unpack_from(data, at + STATE.size)
        at += 2 * STATE.size
        addrs = struct.unpack_from(f"<{changed}Q", data, at)
        at += 8 * changed
        memory = dict(zip(addrs, data[at : at + changed]))
        at += changed
        count += 1
        words = struct.unpack(f"<{n}I", code)
        # Self-made code is new every time.
        uc.mem_write(CODE, code)
        uc.ctl_remove_cache(CODE, CODE + 64)
        for r, v in zip(V, before[:32]):
            uc.reg_write(r, int.from_bytes(v, "little"))
        for r, x in zip(X + REST, before[32:66]):
            uc.reg_write(r, x)
        uc.reg_write(A.UC_ARM64_REG_NZCV, sum(f << (31 - i) for i, f in enumerate(before[66:])))
        uc.reg_write(A.UC_ARM64_REG_FPCR, 0)
        written.clear()
        try:
            uc.emu_start(CODE, (1 << 64) - 1, count=n)
            fine = True
        except unicorn.UcError as e:
            # A branch to nowhere is one that worked.
            fine = e.errno in (unicorn.UC_ERR_FETCH_UNMAPPED, unicorn.UC_ERR_FETCH_PROT)
        if fine != bool(known):
            (theirs if fine else ours)[words] += 1
        elif fine:
            now = [uc.reg_read(r).to_bytes(16, "little") for r in V] + [uc.reg_read(r) for r in X + REST]
            flags = uc.reg_read(A.UC_ARM64_REG_NZCV)
            now += [flags >> (31 - i) & 1 for i in range(4)]
            names = [f"v{i}" for i in range(32)] + [f"x{i}" for i in range(31)] + ["sp", "pc", "tpidr", *"nzcv"]
            show = lambda x: x[::-1].hex() if isinstance(x, bytes) else hex(x)
            bad = [f"{r}: {show(a)}, not {show(b)}" for r, a, b in zip(names, after, now) if a != b]
            stored = {a + i for a, size in written for i in range(size)} | set(memory)
            for a in sorted(stored):
                there = uc.mem_read(a, 1)[0]
                mine = memory.get(a, INITIAL[a - BASE])
                if there != mine:
                    bad.append(f"[{a:#x}]: {mine:#x}, not {there:#x}")
            if bad:
                wrong.append((words, bad, [(r, show(x)) for r, x in zip(names, before)]))
        for a, size in written:
            uc.mem_write(a, INITIAL[a - BASE : a - BASE + size])
        uc.mem_write(CODE, INITIAL[CODE - BASE : CODE - BASE + 4 * n])
    return count, wrong, ours, theirs


def name(words):
    text = " ".join(f"{b:#x}" for w in words for b in w.to_bytes(4, "little"))
    args = ["llvm-mc", "-triple=aarch64", "-mattr=+all", "-disassemble"]
    try:
        out = subprocess.run(args, input=text, capture_output=True, text=True).stdout
    except FileNotFoundError:
        return "?"
    lines = [x.strip().replace("\t", " ") for x in out.splitlines()]
    return "; ".join(x for x in lines if not x.startswith(".")) or "?"


def main():
    cases = int(sys.argv[1]) if len(sys.argv) > 1 else 200_000
    seed = int(sys.argv[2]) if len(sys.argv) > 2 else 1
    jobs = max(1, (os.cpu_count() or 2) // 2)
    exe = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "release/examples/cases"
    with tempfile.TemporaryDirectory(dir=ROOT / "build") as d:
        files = [f"{d}/{i}" for i in range(jobs)]
        for i, f in enumerate(files):
            subprocess.run([exe, f, str((seed << 32) + (i << 24)), str(cases // jobs)], check=True)
        with concurrent.futures.ProcessPoolExecutor(jobs) as pool:
            all = list(pool.map(run, files))
    count = sum(r[0] for r in all)
    wrong = [w for r in all for w in r[1]]
    ours, theirs = (sum((r[i] for r in all), collections.Counter()) for i in (2, 3))
    print(f"{count} cases, {len(wrong)} differences")
    kinds = collections.defaultdict(list)
    for w in wrong:
        kinds[name(w[0]).split(" ")[0]].append(w)
    for kind, some in sorted(kinds.items(), key=lambda x: -len(x[1])):
        words, bad, before = min(some, key=lambda w: len(w[1]))
        print(f"{len(some):6} {kind}: {name(words)}  ({' '.join(f'{w:08x}' for w in words)})")
        print("         " + "; ".join(bad[:4]))
        used = {f"{k}{w >> i & 31}" for w in words for i in (0, 5, 10, 16) for k in "xv"} | set("nzcv")
        print("         before: " + ", ".join(f"{r}={x}" for r, x in before if r in used))
    for title, some in ("only the interpreter knows", ours), ("only Unicorn knows", theirs):
        names = collections.Counter()
        example = {}
        for words, n in list(some.items())[:6000]:
            k = name(words).split(" ")[0]
            names[k] += n
            example[k] = " ".join(f"{w:08x}" for w in words)
        print(f"{title}: " + ", ".join(f"{k} {n} ({example[k]})" for k, n in names.most_common()))


if __name__ == "__main__":
    main()
