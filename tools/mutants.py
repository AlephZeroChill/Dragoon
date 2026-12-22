#!/usr/bin/env python3
"""Puts one deliberate bug at a time into a copy of dragoon-ir and checks that the random tests notice.

usage: mutants.py [WORD]    only bugs whose name contains WORD
"""
import concurrent.futures, os, pathlib, shutil, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORK = ROOT / "build/mutants"

# (name, file in src, text to replace, replacement)
BUGS = [
    ("exits forget registers left dirty by earlier blocks", "builder", "for m in 0..self.maps.len() {", "for m in 0..0 {"),
    ("write does not mark dirty", "builder", "s.dirty[r.0 as usize] = true;", ""),
    ("write keeps a stale exit map", "builder", "s.dirty[r.0 as usize] = true;\n            s.map = None;", "s.dirty[r.0 as usize] = true;"),
    ("registers a helper changed are not read again", "builder", "self.blocks[self.cur].now[r.0 as usize] = Some(g);", "let _ = g;"),
    ("call keeps a stale exit map", "builder", "s.dirty.fill(false);\n        s.map = None;", "s.dirty.fill(false);"),
    ("exit omits pending cycles", "builder", "cycles: self.pending, map", "cycles: 0, map"),
    ("branch drops cycles", "builder", "no: Block) {\n        self.tick();", "no: Block) {\n        self.pending = 0;"),
    ("different incoming values merged", "builder", "_ => Err(()),", "Some(Ok(b)) => Ok(b),\n _ => Err(()),"),
    ("dirty not carried round loops", "builder", "if grew {", "if grew && false {"),
    ("entry reads placed last", "builder", "first.append(&mut self.blocks[0].insts);", "first.splice(0..0, self.blocks[0].insts.drain(..));"),
    ("edge arguments assigned one by one", "eval", "zip(args) {\n            v[p.0 as usize] = a;", "zip(&edge.args) {\n            let _ = &args;\n            v[p.0 as usize] = v[a.0 as usize];"),
    ("poll off by one", "eval", "cycles) > m.deadline", "cycles) >= m.deadline"),
    ("poll ignores pending cycles", "eval", "m.cycles + u64::from(f.snap(exit).0.cycles) > m.deadline", "m.cycles > m.deadline"),
    ("dirty table not set", "eval", "space.dirty[at >> d.shift] = 1;", "let _ = d;"),
    ("protection ignored", "eval", "(!blocked).then_some(at)", "(!blocked || blocked).then_some(at)"),
    ("alignment ignored", "eval", "!addr.is_multiple_of(acc.bytes.into()) || ", ""),
    ("load never sign-extends", "eval", "if acc.signed {", "if false {"),
    ("byte order swapped", "eval", "if acc.big { b.fold", "if !acc.big { b.fold"),
    ("resume keeps pending cycles", "eval", "m.cycles -= u64::from(f.snap(exit).0.cycles);\n            Some(x)", "Some(x)"),
    ("offset not sign-extended", "eval", "wrapping_add(offset as u64)", "wrapping_add(offset as u32 as u64)"),
    ("shift not taken modulo the width", "sem", "(b % u64::from(w)) as u32", "(b % 64) as u32"),
    ("signed remainder by zero", "sem", "Bin::RemS if b == 0 => a", "Bin::RemS if b == 0 => 0"),
    ("leading zeros count the upper half", "sem", "a.leading_zeros() - (64 - ty.bits())", "a.leading_zeros()"),
]


def attempt(bug):
    name, file, old, new = bug
    copy = WORK / name.replace(" ", "-")
    shutil.rmtree(copy, ignore_errors=True)
    shutil.copytree(ROOT, copy, ignore=shutil.ignore_patterns("target", "build", ".git"))
    src = copy / f"crates/dragoon-ir/src/{file}.rs"
    text = src.read_text()
    if old and old not in text:
        return "OUT OF DATE: text to replace not found"
    src.write_text(text.replace(old, new))
    cargo = ["cargo", "test", "-q", "-j2", "--offline", "--test", "random"]
    if subprocess.run(cargo + ["--no-run"], cwd=copy, capture_output=True).returncode:
        return "DOES NOT COMPILE"
    try:
        r = subprocess.run(cargo, cwd=copy, capture_output=True, timeout=60)
    except subprocess.TimeoutExpired:
        return "caught"  # It never left a region.
    finally:
        shutil.rmtree(copy / "target", ignore_errors=True)
    return "caught" if r.returncode else "MISSED"


if __name__ == "__main__":
    if attempt(("no bug", "sem", "", "")) != "MISSED":
        sys.exit("the tests fail without any deliberate bug")
    bugs = [b for b in BUGS if len(sys.argv) < 2 or sys.argv[1] in b[0]]
    with concurrent.futures.ThreadPoolExecutor(max(1, (os.cpu_count() or 2) // 4)) as pool:
        results = list(pool.map(attempt, bugs))
    for bug, result in zip(bugs, results):
        print(f"{result:8} {bug[0]}")
    sys.exit(any(r != "caught" for r in results))
