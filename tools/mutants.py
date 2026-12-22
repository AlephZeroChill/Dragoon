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
    ("a condition's opposite is itself", "ir/builder", "(Cmp::Ne, _) => c,", "_ if true => c,"),
    ("opposite of less with the operands in place", "ir/builder", "self.cmp(Cmp::SLe, y, x)", "self.cmp(Cmp::SLe, x, y)"),
    ("opposite of a comparison of numbers that may be NaN", "ir/builder", "(_, Op::Cmp(Cmp::ULt, x, y)) => self.cmp(Cmp::ULe, y, x),", "(_, Op::Cmp(Cmp::ULt, x, y)) => self.cmp(Cmp::ULe, y, x),\n (_, Op::Cmp(Cmp::FLt, x, y)) => self.cmp(Cmp::FLe, y, x),"),
    ("compiled code and critical edges", "x64/lower", "&& preds[e.to.0 as usize] > 1", "&& preds[e.to.0 as usize] > 2"),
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
    ("pending cycles counted twice after a handler", "runtime/lib", "-= u64::from(self.cycles)", "-= 0"),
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
    ("which NaN: the second operand", "ir/sem", "() if is_nan(ty, a) => a | quiet,\n        () if is_nan(ty, b) => b | quiet,", "() if is_nan(ty, b) => b | quiet,\n        () if is_nan(ty, a) => a | quiet,"),
    ("which NaN: the default one is positive", "ir/sem", "1 << (ty.bits() - 1) | exponent | quiet", "exponent | quiet"),
    ("a double's NaN made single drops its payload", "ir/sem", "format(to).1 | payload", "format(to).1 | (payload & 0)"),
    ("nearest rounds halves away from zero", "ir/sem", "x.round_ties_even()", "x.round()"),
    ("truncation undone whatever its type", "ir/builder", "&& self.ty(narrow) == ty", ""),
    ("Cranelift: comparison with NaN", "cranelift/lower", "Cmp::FLe => FloatCC::LessThanOrEqual", "Cmp::FLe => FloatCC::UnorderedOrLessThanOrEqual"),
    ("Cranelift: addition commuted", "cranelift/lower", "self.fb.ins().fadd(a, b)", "self.fb.ins().fadd(b, a)"),
    ("Cranelift: conversion wraps", "cranelift/lower", "self.fb.ins().fcvt_to_sint_sat(ty(to), a)", "{ let x = self.fb.ins().fcvt_to_sint_sat(types::I64, a); if to == Type::I32 { self.fb.ins().ireduce(types::I32, x) } else { x } }"),
    ("floating-point mode not checked", "mips/lift", "\n        b.guard(ok);", "\n        let _ = ok;"),
    ("floating-point mode checked without the size bit", "mips/lift", "status, CU1 | FR", "status, CU1"),
    ("single result keeps the upper half", "mips/lift", "fn set_single(&mut self, r: u16, v: Value) {", "fn set_single(&mut self, r: u16, v: Value) {\n        if true { return self.b.write(Reg(FPR + r), v); }"),
    ("fsub operands swapped", "mips/lift", "Bin::FMul, Bin::FDiv][f as usize], a, b)", "Bin::FMul, Bin::FDiv][f as usize], b, a)"),
    ("ceil and floor swapped", "mips/lift", "Un::FCeil, Un::FFloor]", "Un::FFloor, Un::FCeil]"),
    ("compare ignores unordered", "mips/lift", "(f & 1 != 0).then", "(f & 1 != 0 && f & 6 == 0).then"),
    ("compare keeps the old flag", "mips/lift", "!(1 << FLAG)", "!0"),
    ("flag remembered past a write of the control register", "mips/lift", "self.flag = Some(c);", "self.flag = Some(c); if f & 1 != 0 { self.flag = main; }"),
    ("mov.s copies one half", "mips/lift", "return self.b.write(Reg(FPR + fd + 1), high);", "let _ = high; return;"),

    ("x64: exit forgets a register", "x64/exits", "in &t.map[c.map as usize..][..c.n as usize] {", "in t.map[c.map as usize..][..c.n as usize].iter().skip(1) {"),
    ("x64: exit writes all 64 bits", "x64/exits", "Type::I32 => unsafe { *to.cast() = x as u32 }", "Type::I32 => unsafe { *to.cast() = x }"),
    ("x64: exit reads the wrong spill slot", "x64/exits", ".add(p as usize - 32)", ".add(p as usize - 31)"),
    ("x64: exit loses the next pc", "x64/exits", "if c.next == Place::NONE", "if true"),
    ("x64: counter not read again after a handler", "x64/exits", "f.int[COUNT as usize] = unsafe { (*cycles).wrapping_sub(*deadline) };", ""),
    ("x64: counter not written for a handler", "x64/exits", "unsafe { *cycles = f.int[COUNT as usize].wrapping_add(*deadline) };", ""),
    ("x64: slow load not sign-extended", "x64/exits", "if acc.signed {", "if false {"),
    ("x64: slow load result lost", "x64/exits", "f.set(p, x);", "let _ = (p, x);"),
    ("x64: slow store passes the whole register", "x64/exits", "get(value) & (u64::MAX >> (64 - u32::from(acc.bytes) * 8))", "get(value)"),
    ("x64: slow address not cut", "x64/exits", ".addr.cut(get(base).wrapping_add(offset as u64))", ".addr.cut(u64::MAX).min(get(base).wrapping_add(offset as u64))"),
    ("x64: deeper frame not undone when leaving", "x64/exits", ".offset(t.extra as isize)", ".offset(0)"),
    ("x64: a vector register not saved", "x64/exits", "(0..FTEMP).for_each(|r| a.fstore", "(1..FTEMP).for_each(|r| a.fstore"),
    ("x64: a register lost when the region goes on", "x64/exits", "(0..16).filter(|&r| r != RSP && r != TEMP).for_each(|r| a.load", "(1..16).filter(|&r| r != RSP && r != TEMP).for_each(|r| a.load"),
    ("x64: exits beyond the first group go astray", "x64/emit", "ends.into_iter().for_each(|at| a.patch(at, end));", "ends.into_iter().for_each(|at| a.patch(at, starts[0]));"),
    ("x64: high exit numbers taken as negative", "x64/asm", "if x == i32::from(x as i8) {", "if x < 256 {"),
    ("x64: deadline off by one", "x64/emit", "Rm::R(COUNT), -pending", "Rm::R(COUNT), -pending - 1"),
    ("x64: poll ignores pending cycles", "x64/emit", "Rm::R(COUNT), -pending", "Rm::R(COUNT), 0 & pending"),
    ("x64: deeper frame not undone by a link", "x64/emit", "Alu::Add, true, Rm::R(RSP), extra", "Alu::Add, true, Rm::R(RSP), 0"),
    ("x64: link forgets the registers", "x64/emit", "self.write(s, regs);\n        let extra", "let extra"),
    ("x64: link forgets pending cycles", "x64/emit", "self.tick(snap.cycles);", ""),
    ("x64: link ignores the pc it finds", "x64/emit", "self.cold(Some(Cc::NE));\n        self.exit(s, kind, regs);", "self.cold(Some(Cc::O));\n        self.exit(s, kind, regs);"),
    ("x64: spilled register written as 32 bits", "x64/emit", "a.fload(bytes == 8, FTEMP, slot(from));", "a.fload(false, FTEMP, slot(from));"),
    ("x64: large constant loses its upper half", "x64/emit", "(x >> 32) as i32);\n            }", "0);\n            }"),
    ("x64: address not checked", "x64/emit", "self.big(None, p.wide, p.mask, temp);", "self.big(None, p.wide, 0, temp);"),
    ("x64: alignment ignored", "x64/lower", "let low = u64::from(acc.bytes) - 1;", "let low = 0;"),
    ("x64: protection ignored", "x64/emit", "self.asm().cmp_byte(at, 0);\n            self.cold(Some(Cc::NE));", "self.asm().cmp_byte(at, 0);\n            self.cold(Some(Cc::O));"),
    ("x64: store does not mark dirty", "x64/emit", "self.asm().store_imm(1, at, 1);", "let _ = at;"),
    ("x64: one table index for two sizes", "x64/emit", "index.is_none_or(|i| i.1 != t.shift)", "index.is_none()"),
    ("x64: halves of a doubleword swapped", "x64/lower", "let halves = acc.bytes == 8", "let halves = acc.bytes == 9"),
    ("x64: bytes within a word in host order", "x64/emit", "if p.flip != 0 {", "if p.flip == 9 {"),
    ("x64: constant store in the wrong byte order", "x64/lower", "let x = if p.swap { x.swap_bytes() } else { x >> unused };", "let x = x >> unused;"),
    ("x64: upper half of a truncation taken for zero", "x64/lower", "self.clean[v.0 as usize] = false;", ""),
    ("x64: comparison left out though its value is needed", "x64/lower", "u.all == u.cond", "u.cond > 0"),
    ("x64: comparison swapped but not its condition", "x64/lower", "cc: swapped, ordered: false", "cc, ordered: false"),
    ("x64: equal ignores NaN", "x64/lower", "ordered: op == Cmp::FEq", "ordered: false"),
    ("x64: select takes the other one", "x64/emit", "a.cmov(c.cc.not(), wide", "a.cmov(c.cc, wide"),
    ("x64: select ignores NaN", "x64/emit", "a.cmov(Cc::P, wide, r(0), r(2));", ""),
    ("x64: branch ignores NaN", "x64/emit", "if c.ordered {\n            self.jump(Some(Cc::P), to);", "if false {\n            self.jump(Some(Cc::P), to);"),
    ("x64: jump on equal ignores NaN", "x64/emit", "let over = self.asm().skip(Some(Cc::P));", "let over = self.asm().skip(Some(Cc::NE));"),
    ("x64: divisor in a register that changes", "x64/lower", "OperandKind::Use, OperandPos::Late", "OperandKind::Use, OperandPos::Early"),
    ("x64: division does not say what it changes", "x64/lower", "M::Div { rem, .. } => one(if rem { RAX } else { RDX }),", ""),
    ("x64: high product does not say what it changes", "x64/lower", "M::MulHiS(_) => one(RAX),", ""),
    ("x64: quotient by zero", "x64/emit", "a.mov(wide, RDX, RAX);\n        } else {\n            a.imm(RAX, 0);", "a.mov(wide, RDX, RAX);\n        } else {"),
    ("x64: conversion of NaN", "x64/emit", "a.land(nan);\n        a.imm(d, 0);", "a.land(nan);"),
    ("x64: conversion of a large number", "x64/emit", "let low = a.skip(Some(Cc::AE));", "let low = a.skip(None);"),
    ("x64: edge with moves left out", "x64/emit", ".all(|(_, Edit::Move { from, to })| from == to)", ".all(|_| true)"),
    ("x64: condition sign-extended as itself", "x64/lower", "Cast::SExt if from == Type::I1 => {\n                let a = self.int(x);\n                self.change(M::Neg(wide), a, &[])", "Cast::SExt if from == Type::I1 => {\n                let a = self.int(x);\n                a"),
    ("x64: 64-bit mask treated as 32 bits", "x64/lower", "op == Bin::And && c >> 32 == 0", "op == Bin::And"),
]


def attempt(copy, bug):
    name, file, old, new = bug
    crate, file = file.split("/")
    src = copy / f"crates/dragoon-{crate}/src/{file}.rs"
    text = src.read_text()
    if old and old not in text:
        return "OUT OF DATE: text to replace not found"
    # The MIPS programs test the backends too: the toy guest has no delay slots.
    crates = {"cranelift": [crate, "mips"], "x64": [crate, "mips"], "runtime": ["cranelift", "x64", "mips"], "ir": ["ir", "x64"]}.get(crate, [crate])
    cargo = ["cargo", "test", "-q", "-j2", "--offline", *(f"-pdragoon-{c}" for c in crates), "--test", "random"]
    # Only the tests that run this backend.
    only = {"cranelift": ["--", "--skip", "x64"], "x64": ["--", "--skip", "cranelift"]}.get(crate, [])
    try:
        src.write_text(text.replace(old, new) if old else text)
        if subprocess.run(cargo + ["--no-run"], cwd=copy, capture_output=True).returncode:
            return "DOES NOT COMPILE"
        failed = subprocess.run(cargo + only, cwd=copy, capture_output=True, timeout=20).returncode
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
