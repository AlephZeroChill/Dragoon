#!/usr/bin/env python3
"""Puts one deliberate bug at a time into a copy of the workspace and checks that the random tests notice.

usage: mutants.py [WORD...]    only bugs whose name or file contains one of the words
"""
import concurrent.futures, os, pathlib, queue, shutil, subprocess, sys, time

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORK = ROOT / "build/mutants"

# (name, crate/file, text to replace, replacement)
BUGS = [
    ("exits forget registers left dirty by earlier blocks", "ir/builder", "for m in 0..self.maps.len() {", "for m in 0..0 {"),
    ("write does not mark dirty", "ir/builder", "s.dirty[r.0 as usize] = true;", ""),
    ("write keeps a stale exit map", "ir/builder", "s.dirty[r.0 as usize] = true;\n            s.map = None;", "s.dirty[r.0 as usize] = true;"),
    ("registers a helper changed are not read again", "ir/builder", "self.blocks[self.cur].now[r.0 as usize] = Some(g);", "let _ = g;"),
    ("call keeps a stale exit map", "ir/builder", "s.dirty.fill(false);\n        s.map = None;", "s.dirty.fill(false);"),
    ("exit omits pending cycles", "ir/builder", "cycles: self.pending, map", "cycles: 0, map"),
    ("branch drops cycles", "ir/builder", "no: Block) {\n        self.tick();", "no: Block) {\n        self.pending = 0;"),
    ("different incoming values merged", "ir/builder", "_ => Err(()),", "Some(Ok(b)) => Ok(b),\n _ => Err(()),"),
    ("dirty not carried round loops", "ir/builder", "if grew {", "if grew && false {"),
    ("sync leaves registers stale", "ir/eval", "for &(r, x) in f.snap(exit).1 {", "for &(r, x) in &f.snap(exit).1[..0] {"),
    ("entry reads placed last", "ir/builder", "let mut insts = b.gets;\n                insts.extend(b.insts);", "let mut insts = b.insts;\n                insts.extend(b.gets);"),
    ("edge arguments assigned one by one", "ir/eval", "zip(args) {\n            v[p.0 as usize] = a;", "zip(&edge.args) {\n            let _ = &args;\n            v[p.0 as usize] = v[a.0 as usize];"),
    ("poll off by one", "ir/eval", "cycles) > m.deadline", "cycles) >= m.deadline"),
    ("poll ignores pending cycles", "ir/eval", "m.cycles + u64::from(f.snap(exit).0.cycles) > m.deadline", "m.cycles > m.deadline"),
    ("dirty table not set", "ir/eval", "space.dirty[at >> d.shift] = 1;", "let _ = d;"),
    ("protection ignored", "ir/eval", "(!blocked).then_some(at)", "(!blocked || blocked).then_some(at)"),
    ("alignment ignored", "ir/eval", "!addr.is_multiple_of(acc.bytes.into()) || ", ""),
    ("load never sign-extends", "ir/eval", "if acc.signed {", "if false {"),
    ("byte order swapped", "ir/eval", "if acc.big { b.fold", "if !acc.big { b.fold"),
    ("resume keeps pending cycles", "ir/eval", "m.cycles -= u64::from(f.snap(exit).0.cycles);\n            Some(x)", "Some(x)"),
    ("offset not sign-extended", "ir/eval", "wrapping_add(offset as u64)", "wrapping_add(offset as u32 as u64)"),
    ("shift not taken modulo the width", "ir/sem", "(b % u64::from(w)) as u32", "(b % 64) as u32"),
    ("signed remainder by zero", "ir/sem", "Bin::RemS if b == 0 => a", "Bin::RemS if b == 0 => 0"),
    ("leading zeros count the upper half", "ir/sem", "a.leading_zeros() - (64 - ty.bits())", "a.leading_zeros()"),
    ("deadline off by one", "cranelift/lower", "IntCC::UnsignedLessThanOrEqual, c, deadline", "IntCC::UnsignedLessThan, c, deadline"),
    ("compiled poll ignores pending cycles", "cranelift/lower", "0 => c,", "_ if true => c,"),
    ("compiled exit forgets the counter", "cranelift/lower", "self.put(c, self.layout.cycles);", "let _ = c;"),
    ("compiled exit forgets a register", "cranelift/lower", "in self.f.snap(s).1 {", "in self.f.snap(s).1.iter().skip(1) {"),
    ("counter not read again after a handler", "cranelift/lower", "self.fb.def_var(self.count, c);\n        r\n", "let _ = c;\n        r\n"),
    ("pending cycles counted twice after a handler", "cranelift/lib", "-= u64::from(self.cycles)", "-= 0"),
    ("link ignores the pc it finds", "cranelift/lower", "IntCC::Equal, found, pc", "IntCC::NotEqual, found, table"),
    ("link forgets the registers", "cranelift/lower", "self.registers(s);\n        self.tick(snap.cycles);", "self.tick(snap.cycles);"),
    ("link forgets pending cycles", "cranelift/lower", "self.registers(s);\n        self.tick(snap.cycles);", "self.registers(s);"),
    ("link skips the interpreter", "cranelift/lower", "!matches!(how, Leave::Stop(_))", "true"),
    ("computed next pc not written", "cranelift/lower", "(snap.next, self.layout.next)", "(None, self.layout.next)"),
    ("exit applied twice", "cranelift/lower", "as u64 | 1);", "as u64);"),
    ("compiled code ignores alignment", "cranelift/lower", "let low = u64::from(acc.bytes) - 1;", "let low = 0;"),
    ("compiled code ignores protection", "cranelift/lower", "(Some(a), Some(b)) => Some(self.fb.ins().band(a, b)),", "(Some(a), Some(_)) => Some(a),"),
    ("compiled store does not mark dirty", "cranelift/lower", "self.fb.ins().store(TRUSTED, one, e, d.offset as i32);", "let _ = (one, e);"),
    ("halves of a doubleword swapped", "cranelift/lower", "acc.bytes == 8 && self.g", "acc.bytes == 9 && self.g"),
    ("slow load not sign-extended", "cranelift/lower", "let v = self.extend(acc, raw, to);\n            self", "let v = self.extend(Access { signed: false, ..acc }, raw, to);\n            self"),
    ("division overflow not guarded", "cranelift/lower", "bad = l.fb.ins().bor(zero, over);", "let _ = over;"),
    ("quotient by zero", "cranelift/lower", "self.iconst(t, 0) } else { a };", "a } else { a };"),
    ("condition sign-extended as a byte", "cranelift/lower", "self.fb.ins().ineg(x)\n                    }\n                    Cast::SExt", "x\n                    }\n                    Cast::SExt"),
    ("exit table loses the next pc", "cranelift/lib", "next: s.next.map_or(Some(NO_NEXT), fixed)", "next: Some(NO_NEXT)"),
    ("branch counts no cycle", "mips/lift", "self.b.cycles(1);\n                // A slot", "// A slot"),
    ("likely slot runs anyway", "mips/lift", "(no, after, !likely)", "(no, after, true)"),
    ("slot that may leave runs before the branch", "mips/lift", "!likely && !slot.exits()", "!likely"),
    ("slot before a likely branch", "mips/lift", "let shared = !likely && ", "let shared = "),
    ("no poll after a jump", "mips/lift", "self.go_polled(to, if link", "self.go(to, if link"),
    ("no poll after a register jump", "mips/lift", "self.b.poll_at(to);", ""),
    ("bgez taken only above zero", "mips/lift", "Test::Gez => (Cmp::SLe, true)", "Test::Gez => (Cmp::SLt, true)"),
    ("link register one instruction early", "mips/lift", "let after = pc.wrapping_add(8);", "let after = pc.wrapping_add(4);"),
    ("jalr reads its target after linking", "mips/lift", "let to = self.get(w.rs());\n                if let Some(link) = link {", "if let Some(link) = link {\n let v = self.b.iconst(Type::I64, after);\n self.set(link, v); }\n let to = self.get(w.rs());\n if let Some(link) = link {"),
    ("sra shifts only the low half", "mips/lift", "3 | 7 => {\n                let a = self.get(rt);", "3 | 7 => {\n                let a = self.get32(rt);\n                let a = self.b.cast(Cast::SExt, Type::I64, a);"),
    ("srl keeps the upper half", "mips/lift", "self.set32(rd, v);\n            }\n            // sra", "let v = self.b.cast(Cast::ZExt, Type::I64, v); self.set(rd, v);\n            }\n            // sra"),
    ("signed quotient by zero", "mips/lift", "odd = self.b.select(negative, one, odd);", "let _ = (negative, one);"),
    ("add never traps", "mips/lift", "self.b.guard(ok);", "let _ = ok;"),
    ("dsub overflow tested like dadd", "mips/lift", "self.b.bin(Bin::Xor, a, b) };", "self.b.bin(Bin::Xor, b, r) };"),
    ("ori sign-extends", "mips/lift", "imm & 0xffff);", "imm);"),
    ("sltiu zero-extends", "mips/lift", "let b = self.b.iconst(Type::I64, imm);\n                let v = self.b.cmp(", "let b = self.b.iconst(Type::I64, imm & 0xffff);\n                let v = self.b.cmp("),
    ("lwr treated as lwl", "mips/lift", "matches!(w.op(), 34 | 42)", "matches!(w.op(), 34 | 38 | 42)"),
    ("lwu sign-extends", "mips/lift", "39 => (4, false)", "39 => (4, true)"),
    ("r0 can be written", "mips/lift", "if r != 0 {\n            self.b.write", "if true {\n            self.b.write"),
    ("mthi and mtlo swapped", "mips/lift", "w.funct() == 17 { HI }", "w.funct() == 19 { HI }"),
]


def attempt(copy, bug):
    name, file, old, new = bug
    crate, file = file.split("/")
    src = copy / f"crates/dragoon-{crate}/src/{file}.rs"
    text = src.read_text()
    if old and old not in text:
        return "OUT OF DATE: text to replace not found"
    # The MIPS programs test the backend too: the toy guest has no delay slots.
    crates = [crate, "mips"] if crate == "cranelift" else [crate]
    cargo = ["cargo", "test", "-q", "-j2", "--offline", *(f"-pdragoon-{c}" for c in crates), "--test", "random"]
    try:
        src.write_text(text.replace(old, new) if old else text)
        if subprocess.run(cargo + ["--no-run"], cwd=copy, capture_output=True).returncode:
            return "DOES NOT COMPILE"
        failed = subprocess.run(cargo, cwd=copy, capture_output=True, timeout=20).returncode
        return "caught" if failed else "MISSED" if old else "passes"
    except subprocess.TimeoutExpired:
        return "caught"  # It never left a region.
    finally:
        src.write_text(text)


def worker(n, bugs, results):
    """Takes bugs until there are none, all in one copy, so that dependencies are not built again."""
    copy = WORK / str(n)
    shutil.rmtree(copy, ignore_errors=True)
    copy.mkdir(parents=True)
    for part in ["Cargo.toml", "Cargo.lock", "crates", "docs", "target"]:
        if (ROOT / part).exists():
            subprocess.run(["cp", "-a", "--reflink=auto", ROOT / part, copy], check=True)
    while True:
        try:
            bug = bugs.get_nowait()
        except queue.Empty:
            break
        start = time.monotonic()
        results[bug[0]] = attempt(copy, bug)
        print(f"{results[bug[0]]:8} {time.monotonic() - start:5.1f} s  {bug[0]}", flush=True)
    shutil.rmtree(copy, ignore_errors=True)


if __name__ == "__main__":
    bugs = [b for b in BUGS if len(sys.argv) < 2 or any(w in b[0] or w in b[1] for w in sys.argv[1:])]
    clean = [(f"(no bug in {c})", f"{c}/lib", "", "") for c in sorted({b[1].split("/")[0] for b in bugs})]
    todo, results = queue.SimpleQueue(), {}
    for b in clean + bugs:
        todo.put(b)
    subprocess.run(["cargo", "test", "-q", "--offline", "--no-run"], cwd=ROOT, check=True)
    with concurrent.futures.ThreadPoolExecutor(max(1, (os.cpu_count() or 2) // 2)) as pool:
        for f in [pool.submit(worker, n, todo, results) for n in range(pool._max_workers)]:
            f.result()
    # Without a bug the tests must pass; with one they must not.
    wrong = [b[0] for b in clean if results[b[0]] != "passes"] + [b[0] for b in bugs if results[b[0]] != "caught"]
    print(f"{len(bugs)} bugs, {len(wrong)} wrong", *wrong, sep="\n  ")
    sys.exit(bool(wrong))
