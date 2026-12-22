#!/usr/bin/env python3
"""Puts one deliberate bug at a time into a copy of the workspace and checks that the random tests notice.

usage: mutants.py [WORD...]    only bugs whose name or file contains one of the words
"""
import concurrent.futures, os, pathlib, queue, shutil, signal, subprocess, sys, time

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
    ("a condition's opposite is itself", "ir/builder", "if op == Cmp::Ne { c } else { self.opposite(c) }", "c"),
    ("opposite of less with the operands in place", "ir/builder", "self.cmp(Cmp::SLe, y, x)", "self.cmp(Cmp::SLe, x, y)"),
    ("opposite of a comparison of numbers that may be NaN", "ir/builder", "Op::Cmp(Cmp::ULt, x, y) => self.cmp(Cmp::ULe, y, x),", "Op::Cmp(Cmp::ULt, x, y) => self.cmp(Cmp::ULe, y, x),\n Op::Cmp(Cmp::FLt, x, y) => self.cmp(Cmp::FLe, y, x),"),
    ("a block that begins in a loop and ends behind it", "ir/shape", " || !b.complete() {", " {"),
    ("the builder does not notice that", "ir/builder", "(to.now, to.dirty, to.complete, to.pending) = (now.clone(), dirty.clone(), complete, pending);", "(to.now, to.dirty, to.complete, to.pending) = (now.clone(), vec![false; dirty.len()], complete, pending);"),
    ("compiled code and critical edges", "x64/lower", "&& preds[e.to.0 as usize] > 1", "&& preds[e.to.0 as usize] > 2"),
    ("sync leaves registers stale", "ir/eval", "for &(r, x) in f.snap(exit).1 {", "for &(r, x) in &f.snap(exit).1[..0] {"),
    ("edge arguments assigned one by one", "ir/eval", "zip(args) {\n            v[p.0 as usize] = a;", "zip(&edge.args) {\n            let _ = &args;\n            v[p.0 as usize] = v[a.0 as usize];"),
    ("poll off by one", "ir/eval", "if m.cycles > m.deadline", "if m.cycles >= m.deadline"),
    ("dirty table not set", "ir/eval", "space.dirty[entries(d, at, acc)].fill(1);", "let _ = d;"),
    ("protection ignored", "ir/eval", "(!blocked).then_some(at)", "(!blocked || blocked).then_some(at)"),
    ("alignment ignored", "ir/eval", "addr.is_multiple_of(s.align(acc.bytes).into()) && ", ""),
    ("load never sign-extends", "ir/eval", "if acc.signed {", "if false {"),
    ("byte order swapped", "ir/eval", "if acc.big { b.fold", "if !acc.big { b.fold"),
    ("resume keeps pending cycles", "ir/eval", "m.cycles -= u64::from(f.snap(exit).0.cycles);\n            Some(x)", "Some(x)"),
    ("offset not sign-extended", "ir/eval", "wrapping_add(offset as u64));\n                    let value", "wrapping_add(offset as u32 as u64));\n                    let value"),
    ("shift not taken modulo the width", "ir/sem", "(b % u64::from(w)) as u32", "(b % 64) as u32"),
    ("tiny operands folded", "ir/sem", "    if small {\n        return None;\n    }\n", "    let _ = small;\n"),
    ("tiny results folded", "ir/sem", "(!float || !tiny(ty?, r)).then_some(r)", "(!float || ty.is_some()).then_some(r)"),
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
    ("compiled code ignores alignment", "cranelift/lower", "let low = u64::from(s.align(acc.bytes)) - 1;", "let low = 0;"),
    ("compiled code ignores protection", "cranelift/lower", "(Some(a), Some(b)) => Some(self.fb.ins().band(a, b)),", "(Some(a), Some(_)) => Some(a),"),
    ("compiled store does not mark dirty", "cranelift/lower", "self.fb.ins().store(TRUSTED, one, e, d.offset);", "let _ = (one, e);"),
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
    ("no poll after a jump", "mips/lift", "self.go_polled(Place { pc: to, ..at }, Leave::Jump);", "self.go(Place { pc: to, ..at }, Leave::Jump);"),
    ("no poll after a register jump", "mips/lift", "self.b.poll_at(to);", ""),
    ("bgez taken only above zero", "mips/lift", "Test::Gez => (Cmp::SLe, true)", "Test::Gez => (Cmp::SLt, true)"),
    ("link register one instruction early", "mips/lift", "let after = pc.wrapping_add(8);", "let after = pc.wrapping_add(4);"),
    ("jalr reads its target after linking", "mips/lift", "let to = self.get(w.rs());\n                if let Some(link) = link {", "if let Some(link) = link {\n let v = self.b.iconst(Type::I64, after);\n self.set(link, v); }\n let to = self.get(w.rs());\n if let Some(link) = link {"),
    ("sra shifts only the low half", "mips/lift", "3 | 7 => {\n                let a = self.get(rt);", "3 | 7 => {\n                let a = self.get32(rt);\n                let a = self.b.cast(Cast::SExt, Type::I64, a);"),
    ("srl keeps the upper half", "mips/lift", "self.set32(rd, v);\n            }\n            // sra", "let v = self.b.cast(Cast::ZExt, Type::I64, v); self.set(rd, v);\n            }\n            // sra"),
    ("signed quotient by zero", "mips/lift", "odd = self.b.select(negative, one, odd);", "let _ = (negative, one);"),
    ("add never traps", "mips/lift", "self.b.cmp(Cmp::Eq, back, r)\n        };\n        self.b.guard(ok);", "self.b.cmp(Cmp::Eq, back, r)\n        };\n        let _ = ok;"),
    ("dsub overflow tested like dadd", "mips/lift", "self.b.bin(Bin::Xor, a, b) };", "self.b.bin(Bin::Xor, b, r) };"),
    ("ori sign-extends", "mips/lift", "imm & 0xffff);", "imm);"),
    ("sltiu zero-extends", "mips/lift", "let b = self.b.iconst(Type::I64, imm);\n                let v = self.b.cmp(", "let b = self.b.iconst(Type::I64, imm & 0xffff);\n                let v = self.b.cmp("),
    ("lwr treated as lwl", "mips/lift", "matches!(w.op(), 34 | 42)", "matches!(w.op(), 34 | 38 | 42)"),
    ("lwu sign-extends", "mips/lift", "39 => (4, false)", "39 => (4, true)"),
    ("r0 can be written", "mips/lift", "if r != 0 {\n            self.b.write", "if true {\n            self.b.write"),
    ("mthi and mtlo swapped", "mips/lift", "w.funct() == 17 { HI }", "w.funct() == 19 { HI }"),
    ("which NaN: the second operand", "ir/sem", "from.iter().find(", "from.iter().rev().find("),
    ("which NaN: the default one is positive", "ir/sem", "1 << (ty.bits() - 1) | exponent | quiet", "exponent | quiet"),
    ("a double's NaN made single drops its payload", "ir/sem", "format(to).1 | payload", "format(to).1 | (payload & 0)"),
    ("nearest rounds halves away from zero", "ir/sem", "x.round_ties_even()", "x.round()"),
    ("truncation undone whatever its type", "ir/builder", "&& self.ty(narrow) == ty", ""),
    ("Cranelift: comparison with NaN", "cranelift/lower", "Cmp::FLe => FloatCC::LessThanOrEqual", "Cmp::FLe => FloatCC::UnorderedOrLessThanOrEqual"),
    ("Cranelift: addition commuted", "cranelift/lower", "self.fb.ins().fadd(a, b)", "self.fb.ins().fadd(b, a)"),
    ("Cranelift: conversion wraps", "cranelift/lower", "self.fb.ins().fcvt_to_sint_sat(ty(to), a)", "{ let x = self.fb.ins().fcvt_to_sint_sat(types::I64, a); if to == Type::I32 { self.fb.ins().ireduce(types::I32, x) } else { x } }"),
    ("floating-point mode not checked", "mips/lift", "b.assume(Type::I32, FLOATS, 1);", ""),
    ("floating-point mode checked without the size bit", "mips/lib", " && status >> 26 & 1 == 0", ""),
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
    ("x64: deeper frame not undone when leaving", "x64/exits", "{ 0 } else { t.extra as isize }", "{ 0 } else { 0 * t.extra as isize }"),
    ("x64: a vector register not saved", "x64/exits", "(0..FTEMP).for_each(|r| a.fstore", "(1..FTEMP).for_each(|r| a.fstore"),
    ("x64: a register lost when the region goes on", "x64/exits", "(0..16).filter(|&r| r != RSP && r != TEMP).for_each(|r| a.load", "(1..16).filter(|&r| r != RSP && r != TEMP).for_each(|r| a.load"),
    ("x64: exits beyond the first group go astray", "x64/emit", "ends.into_iter().for_each(|at| a.patch(at, end));", "ends.into_iter().for_each(|at| a.patch(at, starts[0]));"),
    ("x64: high exit numbers taken as negative", "x64/asm", "if x == i32::from(x as i8) {", "if x < 256 {"),
    ("x64: deadline off by one", "x64/emit", "Rm::R(COUNT), -i32::try_from(cycles).unwrap()", "Rm::R(COUNT), -1 - i32::try_from(cycles).unwrap()"),
    ("x64: poll ignores pending cycles", "x64/emit", "Rm::R(COUNT), -i32::try_from(cycles).unwrap()", "Rm::R(COUNT), 0 * cycles as i32"),
    ("x64: deeper frame not undone by a link", "x64/emit", "Alu::Add, true, Rm::R(RSP), extra", "Alu::Add, true, Rm::R(RSP), 0"),
    ("x64: link forgets the registers", "x64/emit", "self.exit(s, kind, regs);\n        self.write(s, regs);", "self.exit(s, kind, regs);"),
    ("x64: link forgets pending cycles", "x64/emit", "self.tick(snap.cycles);\n        give_back(self.asm());\n        self.asm().jmp_rm", "give_back(self.asm());\n        self.asm().jmp_rm"),
    ("x64: link ignores the pc it finds", "x64/emit", "self.cold(Some(Cc::NE));\n        Rm::M(Mem { disp: entry.disp + 8", "self.cold(Some(Cc::O));\n        Rm::M(Mem { disp: entry.disp + 8"),
    ("x64: spilled register written as 32 bits", "x64/emit", "a.fload(bytes == 8, FTEMP, slot(from));", "a.fload(false, FTEMP, slot(from));"),
    ("x64: large constant loses its upper half", "x64/emit", "(x >> 32) as i32);\n            }", "0);\n            }"),
    ("x64: address not checked", "x64/emit", "self.big(None, p.wide, p.mask, temp);", "self.big(None, p.wide, 0, temp);"),
    ("x64: alignment ignored", "x64/lower", "let low = u64::from(space.align(acc.bytes)) - 1;", "let low = 0;"),
    ("x64: protection ignored", "x64/emit", "self.asm().cmp_byte(at, 0);\n            self.cold(Some(Cc::NE));", "self.asm().cmp_byte(at, 0);\n            self.cold(Some(Cc::O));"),
    ("x64: store does not mark dirty", "x64/emit", "let at = entry(self, t, byte);\n            self.asm().store_imm(1, at, 1);", "let _ = entry(self, t, byte);"),
    ("x64: one table index for two sizes", "x64/emit", "if shifted != Some((t.shift, byte)) {", "if shifted.is_none_or(|x: (u8, i32)| x.1 != byte) {"),
    ("x64: halves of a doubleword swapped", "x64/lower", "let halves = acc.bytes == 8", "let halves = acc.bytes == 9"),
    ("x64: bytes within a word in host order", "x64/emit", "if p.flip != 0 {", "if p.flip == 9 {"),
    ("x64: constant store in the wrong byte order", "x64/lower", "let x = if p.swap { x.swap_bytes() } else { x >> unused };", "let x = x >> unused;"),
    ("x64: upper half of a truncation taken for zero", "x64/lower", "self.c.clean[v.0 as usize] = false;", ""),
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
    ("checks: a value written back later counts as the old one", "ir/checks", "now[r.0 as usize] = Some(same[x.0 as usize])", "{ now[r.0 as usize].get_or_insert(same[x.0 as usize]); }"),
    ("checks: what a helper changes stays known", "ir/checks", "now[r.0 as usize] = None);", "drop(r));"),
    ("checks: what a loop writes stays known", "ir/checks", ".filter(|x| *x.1).for_each(|(a, _)| *a = None);", ".filter(|_| false).for_each(|(a, _)| *a = None);"),
    ("checks: only one way into a block looked at", "ir/checks", "*a = a.filter(|_| a == b)", "drop((a, b))"),
    ("checks: difference taken as a sum", "ir/checks", "moved(a, c.checked_neg()?)", "moved(a, c)"),
    ("checks: cut sums taken as whole ones", "ir/checks", "Some(Origin { cut: true, lo: o.offset, hi: o.offset + 1, ..o })", "Some(Origin { cut: false, lo: o.offset, hi: o.offset + 1, ..o })"),
    ("checks: value a cut sum depends on left out", "ir/checks", "Some(Origin { cut: true, lo: o.offset, hi: o.offset + 1, ..o })", "Some(Origin { cut: true, ..o })"),
    ("checks: weaker alignment follows from any", "ir/checks", "(start - g.phase) % new.align.min(g.align) == 0 && ", ""),
    ("checks: stricter alignment forgotten", "ir/checks", "(g.align, g.phase) = (new.align, new.phase);", ""),
    ("checks: tables before addresses", "ir/checks", "Reverse((g.block, g.at, g.tables))", "Reverse((g.block, g.at, !g.tables))"),
    ("checks: tables where the address is not yet known", "ir/checks", "if a.block == g.block { a.at <= g.at } else { p.cfg.dominates(a.block, g.block) }", "a.block == g.block || a.block != g.block"),
    ("checks: groups cover blocks they do not dominate", "ir/checks", "&& self.cfg.dominates(g.block, new.block)", ""),
    ("checks: groups of another space", "ir/checks", "(g.space, g.tables) == (new.space, new.tables)", "g.tables == new.tables"),
    ("checks: table check covers less than its stores", "ir/checks", "(g.lo, g.hi) = (lo, hi);", "(g.lo, g.hi) = (lo, g.hi);"),
    ("checks: address check dropped under a table check", "ir/checks", "keep[a] |= keep[t];", "let _ = (a, t);"),
    ("checks: stores need no tables", "ir/checks", "(true, _) => Known::Address,", "(true, _) => if faults { Known::Address } else { Known::Fast },"),
    ("checks: start not rounded down", "ir/checks", "g.phase + (g.lo - g.phase).div_euclid(g.align) * g.align", "g.lo"),
    ("checks: end moved with the base", "ir/checks", "hi: (hi - at) as i32", "hi: hi as i32"),
    ("checks: alignment of a table check too strict", "ir/checks", "1 << off.trailing_zeros().min(self.align.trailing_zeros())", "self.align as u8"),
    ("checks: constant addresses not checked", "ir/checks", "s.plain(start).filter(|_| ", "Some(start & s.offset_mask).filter(|_| "),
    ("checks: constant addresses may be misaligned", "ir/checks", ".filter(|_| start.is_multiple_of(align.into()))", ""),
    ("checks: last byte's entry forgotten", "ir/guest", "chain([end])", "chain([lo])"),
    ("checks: entries skipped", "ir/guest", "step_by(1 << self.shift)", "step_by(2 << self.shift)"),
    ("checks: one entry for too long a range", "ir/guest", "hi - lo <= i32::from(align)", "hi - lo <= 8 * i32::from(align)"),
    ("x64: check ends too late", "x64/emit", "space.piece().unwrap() - (i64::from(r.hi) - i64::from(r.lo)) as u64", "space.piece().unwrap() - (i64::from(r.hi) - i64::from(r.lo)) as u64 + 8"),
    ("x64: check ends too early", "x64/emit", "space.piece().unwrap() - (i64::from(r.hi) - i64::from(r.lo)) as u64", "space.piece().unwrap() - (i64::from(r.hi) - i64::from(r.lo)) as u64 - 8"),
    ("x64: check ignores alignment", "x64/emit", "self.asm().rorx(wide, TEMP, Rm::R(TEMP), shift as u8);", "self.asm().shift_imm(Shift::Shr, wide, TEMP, shift as u8);"),
    ("x64: check forgets its offset", "x64/emit", "self.subtract(wide, base.unwrap(), r.lo,", "self.subtract(wide, base.unwrap(), 0,"),
    ("x64: check ignores protection", "x64/emit", "self.asm().cmp_byte(at, 0);\n                    self.cold(Some(Cc::NE));", "let _ = at;"),
    ("x64: check does not mark", "x64/emit", "if mark {\n                    self.asm().store_imm(1, at, 1);", "if mark {\n                    let _ = at;"),
    ("x64: check keeps the index for another table", "x64/emit", "if shifted != Some(t.shift) {\n                    for", "if shifted.is_none() {\n                    for"),
    ("x64: check takes the first entry for all", "x64/emit", "(0..others.len() as i32).map(|i| entry(first, i))", "(0..others.len() as i32).map(|_| entry(first, 0))"),
    ("x64: check of a constant range one entry short", "x64/emit", "let last = at + (r.hi - 1 - r.lo);", "let last = at;"),
    ("x64: check does not say it needs a register", "x64/lower", "two = |t: ByteMap| t.points(r.lo, r.hi, r.align).nth(1).is_some();", "two = |t: ByteMap| t.points(r.lo, r.hi, r.align).nth(2).is_some();"),
    ("x64: byte at a constant address", "x64/emit", "unwrap() ^ i32::from(p.flip)", "unwrap()"),
    ("x64: constant address of a device taken as memory", "x64/lower", "None => Some(Fixed { addr, at: None }),", "None => Some(Fixed { addr, at: Some(0) }),"),
    ("x64: constant address may be misaligned", "x64/lower", ".filter(|_| addr.is_multiple_of(align.into()))", ""),
    ("x64: slow path gets the wrong constant address", "x64/emit", "(self.fixed(to.fixed.unwrap().addr), 0)", "(self.fixed(to.fixed.unwrap().addr), to.offset)"),
    ("x64: checked store ignores protection", "x64/lower", "let looks = store.is_some() && !matches!(to.known, Known::Marked | Known::Fast);", "let looks = store.is_some() && to.known == Known::Nothing;"),
    ("x64: failed check looks like a guard", "x64/exits", "Kind::Check => Why::Check", "Kind::Check => Why::Guard"),
    ("compiled check ignores alignment", "cranelift/lower", "let ok = self.fb.ins().band(inside, aligned);", "let ok = { let _ = aligned; inside };"),
    ("compiled check ends too late", "cranelift/lower", "s.piece().unwrap() - (i64::from(hi)", "s.piece().unwrap() + 8 - (i64::from(hi)"),
    ("compiled check does not mark", "cranelift/lower", "self.fb.ins().store(TRUSTED, one, e, t.offset);", "let _ = (one, e);"),
    ("compiled check ignores protection", "cranelift/lower", "fail_unless(self, ok);\n            }", "let _ = ok;\n            }"),
    ("compiled checked store ignores protection", "cranelift/lower", "target.2 != Known::Fast", "target.2 == Known::Nothing"),

    ("last byte's entry forgotten", "ir/eval", "(at + acc.bytes as usize - 1) >> t.shift", "at >> t.shift"),
    ("which NaN: the sum's before the factors'", "ir/sem", "fix_nan(ty, &[a, b, c], r)", "fix_nan(ty, &[c, a, b], r)"),
    ("checks: range of tables longer than one entry", "ir/checks", "s.protect.map_or(SPAN, |t| 1 << t.shift)", "SPAN"),
    ("loops: registers read again though not written back", "ir/shape", "                if inside.is_none() {\n                    b.reload", "                {\n                    b.reload"),
    ("direct link of a misaligned pc", "runtime/lib", "rotate_right(self.shift.into())", "wrapping_shr(self.shift.into())"),

    ("x64: stop byte ignored", "x64/emit", "self.asm().cmp_byte(state(stop), 0);\n            self.cold(Some(Cc::NE));", "let _ = stop;"),
    ("x64: misaligned store marks one entry", "x64/emit", "in dirty.into_iter().flat_map(|t| ends(t)", "in dirty.into_iter().flat_map(|t| ends(t).take(1)"),
    ("x64: misaligned store looks at one entry", "x64/emit", "in protect.into_iter().flat_map(|t| ends(t)", "in protect.into_iter().flat_map(|t| ends(t).take(1)"),
    ("x64: ends of a constant access share an entry", "x64/emit", "f.at.unwrap() >> t.shift == (f.at.unwrap() + p.last) >> t.shift", "f.at.unwrap() >= 0"),
    ("x64: misaligned store without a register for the index", "x64/lower", "&& !(direct && same && last == 0)", "&& !(direct && same) && (index == 0 || last == 0)"),
    ("x64: computed pc misaligned", "x64/emit", "self.asm().rorx(wide, TEMP, Rm::R(TEMP), links.shift);", "self.asm().shift_imm(Shift::Shr, wide, TEMP, links.shift);"),
    ("x64: computed pc beyond the links", "x64/emit", "links.count as i32);\n                self.cold(Some(Cc::AE));", "links.count as i32);\n                self.cold(Some(Cc::A));"),
    ("x64: links start at 0", "x64/emit", "self.subtract_low(TEMP, pc, 0, links.start)", "self.subtract_low(TEMP, pc, 0, 0)"),
    ("x64: empty link taken", "x64/emit", "self.asm().test(true, TEMP, TEMP);\n        self.cold(Some(Cc::E));", "self.asm().test(true, TEMP, TEMP);\n        self.cold(Some(Cc::O));"),
    ("x64: tables counted from the shifted pointer", "x64/emit", "i64::from(t.offset) + i64::from(self.unbias(space))", "i64::from(t.offset) + i64::from(self.unbias(space) & i32::from(space))"),
    ("x64: check of an open space knows no mirrors", "x64/emit", "if space.open() && space.offset_mask != u32::MAX.into() {", "if false {"),
    ("x64: check does not ask for the space's pointer", "x64/lower", "[r.space != 0 && tables().any(|t| t.base == Base::Memory), ", "[r.space != 0 && tables().all(|t| t.base == Base::State), "),
    ("x64: NaN of the second factor first", "x64/lower", "let from = [b, a, c].map(", "let from = [a, b, c].map("),
    ("x64: fused subtraction adds", "x64/emit", "a.fma(sub, double,", "a.fma(sub && !sub, double,"),
    ("compiled code ignores the stop byte", "cranelift/lower", "ok = self.fb.ins().band(ok, on);", "let _ = on;"),
    ("compiled misaligned store looks at one entry", "cranelift/lower", "if space.unaligned && acc.bytes > 1 {", "if space.unaligned && acc.bytes > 8 {"),
    ("compiled computed pc misaligned", "cranelift/lower", "self.fb.ins().rotr_imm_u(i, i64::from(links.shift))", "self.fb.ins().ushr_imm_u(i, i64::from(links.shift))"),
    ("compiled computed pc beyond the links", "cranelift/lower", "inside.map_or(some, |inside| self.fb.ins().band(inside, some))", "inside.map_or(some, |_| some)"),
    ("compiled empty link taken", "cranelift/lower", "icmp_imm_u(IntCC::NotEqual, code, 0)", "icmp_imm_u(IntCC::NotEqual, code, 1)"),
    ("compiled check of an open space knows no mirrors", "cranelift/lower", "if s.open() {", "if false {"),
    ("compiled tables counted from the wrong space", "cranelift/lower", "Base::Memory => self.bases[space].unwrap()", "Base::Memory => self.bases[space].or(self.bases[0]).filter(|_| space == 0).unwrap_or(self.state)"),
    ("compiled fused operation gives the last NaN", "cranelift/lower", "for x in [c, b, a] {", "for x in [a, b, c] {"),
    ("compiled fused subtraction adds", "cranelift/lower", "let term = if sub {", "let term = if !sub {"),

    ("PowerPC: branch to itself does not poll", "ppc/lift", "if to.pc <= at.pc {", "if to.pc < at.pc {"),
    ("PowerPC: forward branch polls", "ppc/lift", "if to.pc <= at.pc {", "{"),
    ("PowerPC: computed branch does not poll", "ppc/lift", "self.b.poll_at(v);", ""),
    ("PowerPC: branch counts no cycle", "ppc/lift", "self.b.cycles(1);\n        let no", "let no"),
    ("PowerPC: count reaching zero mixed up", "ppc/lift", "if how & 2 != 0 { Cmp::Eq } else { Cmp::Ne }", "if how & 2 != 0 { Cmp::Ne } else { Cmp::Eq }"),
    ("PowerPC: branch on the opposite", "ppc/lift", "if how & 8 != 0 { c }", "if how & 8 == 0 { c }"),
    ("PowerPC: blrl goes where it links", "ppc/lift", "Some(self.b.bin_imm(Bin::And, v, !3))", "Some(if link { self.b.iconst(Type::I32, after.pc) } else { self.b.bin_imm(Bin::And, v, !3) })"),
    ("PowerPC: insertion clears the rest", "ppc/lift", "Bin::And, old, (!mask).into()", "Bin::And, old, 0"),
    ("PowerPC: rotation taken as a shift", "ppc/lift", "if mask & !(u32::MAX << n) == 0 =>", "if mask & !(u32::MAX << n) < 4 =>"),
    ("PowerPC: sraw carries for positive numbers", "ppc/lift", "self.b.bin(Bin::And, lost, negative)", "self.b.bin(Bin::Or, lost, negative)"),
    ("PowerPC: carry of a subtraction to zero", "ppc/lift", "self.b.cmp(Cmp::ULe, x, y)", "self.b.cmp(Cmp::ULt, x, y)"),
    ("PowerPC: carry of an addition of zero", "ppc/lift", "self.b.cmp(Cmp::ULt, v, x)", "self.b.cmp(Cmp::ULe, v, x)"),
    ("PowerPC: impossible quotient is always zero", "ppc/lift", "self.b.bin_imm(Bin::ShrS, x, 31)", "self.b.bin_imm(Bin::ShrU, x, 31)"),
    ("PowerPC: less read from the sign", "ppc/lift", "Bin::And, v, 1 << 62", "Bin::And, v, 1 << 63"),
    ("PowerPC: unordered confused with less", "ppc/lift", "Bin::And, v, 3)", "Bin::And, v, 1)"),
    ("PowerPC: comparison remembered past mcrf", "ppc/lift", "self.known.compared[d as usize] = self.known.compared[s as usize];", ""),
    ("PowerPC: comparison remembered past mtcrf", "ppc/lift", "self.known.compared[field as usize] = Compared::Bits(bits);", ""),
    ("PowerPC: single remembered past a double", "ppc/lift", "self.known.singles[r as usize] = None;", ""),
    ("PowerPC: loaded signaling NaN stored again", "ppc/lift", "Single { v, loaded: true }", "Single { v, loaded: false }"),
    ("PowerPC: base updated before the store", "ppc/lift", "self.b.store(Access { space: MEMORY, bytes, big, signed: false }, base, offset, v);\n                self.update(a, base, offset, update);", "self.update(a, base, offset, update);\n                self.b.store(Access { space: MEMORY, bytes, big, signed: false }, base, offset, v);"),
    ("PowerPC: dcbz where the address says", "ppc/lift", "self.b.bin_imm(Bin::And, base, !31)", "base"),
    ("PowerPC: fsel of zero", "ppc/lift", "self.b.cmp(Cmp::FLe, zero, x)", "self.b.cmp(Cmp::FLt, zero, x)"),
    ("PowerPC: fnmadd changes a NaN's sign", "ppc/lift", "self.b.select(nan, v, other)", "self.b.select(nan, other, other)"),
    ("PowerPC: NaN to an integer", "ppc/lift", "self.b.select(nan, least, v)", "self.b.select(nan, v, v)"),
    ("PowerPC: single result in one half", "ppc/lift", "self.b.write(Reg(PS1 + u16::from(r)), wide);", ""),
    ("PowerPC: floating point without its assumption", "ppc/lift", "b.assume(Type::I32, FLOATS, 1);", ""),
    ("PowerPC: addis forgets to shift", "ppc/decode", "15 => sum(base, high)", "15 => sum(base, signed)"),
    ("PowerPC: r0 as a base", "ppc/decode", "let base = if a == 0 { Imm(0) } else { Reg(a) };\n    let sum = |a, y|", "let base = Reg(a);\n    let sum = |a, y|"),
    ("PowerPC: andi. does not compare", "ppc/decode", "28 => logic(Bin::And, unsigned, true)", "28 => logic(Bin::And, unsigned, false)"),
    ("PowerPC: mask does not go round", "ppc/decode", "else { from | to }", "else { from & to }"),
    ("PowerPC: lha without a sign", "ppc/decode", "5 => load(2, true)", "5 => load(2, false)"),
    ("PowerPC: stfiwx converts", "ppc/decode", "width: Width::Word", "width: Width::Single"),
    ("PowerPC: fnmsub adds", "ppc/decode", "(30, _) => fused(true, true)", "(30, _) => fused(false, true)"),
    ("PowerPC: crandc without the c", "ppc/decode", "129 => logic(Bin::And, true, false)", "129 => logic(Bin::And, false, false)"),
    ("PowerPC: mtcrf from the other end", "ppc/lift", "fields >> (7 - f)", "fields >> f"),
    ("cycles lost on the way to a single block", "ir/builder", "(to.now, to.dirty, to.complete, to.pending) = (now.clone(), dirty.clone(), complete, pending);", "(to.now, to.dirty, to.complete, to.pending) = (now.clone(), dirty.clone(), complete, 0);"),
    ("writes lost on the way to a single block", "ir/builder", "(to.now, to.dirty, to.complete, to.pending) = (now.clone(), dirty.clone(), complete, pending);", "(to.now, to.dirty, to.complete, to.pending) = (now.clone(), to.dirty.clone(), complete, pending);"),
    ("region: a block with two ways in taken for one with one", "ir/shape", "filter(|e| e.1 == 1)", "filter(|e| e.1 <= 2)"),
    ("region: a function returns to its caller whatever it did", "ir/shape", "call.relinked |= n.relinks || n.call.is_some();", "let _ = &call.relinked;"),
    ("region: a call inside does not count as a new return address", "ir/shape", "n.relinks || n.call.is_some()", "n.relinks"),
    ("region: return address changed in a call's delay slot", "ir/shape", "depth, relinked: n.relinks }", "depth, relinked: false }"),
    ("entries: the region's own for every pc", "ir/eval", "all.iter().find(|e| e.0 == m.pc)", "all.iter().find(|e| e.0 == f.entry)"),
    ("entries: registers not read from the state", "ir/builder", "entries.iter().for_each(|e| self.reload(e.1));", ""),
    ("entries: not counted as a way into a block", "ir/shape", "self.entries.iter().map(|&pc| (Place { pc, ..entry }, 1)).collect();", "Map::from_iter([(entry, 1)]);"),
    ("entries: a loop entered without the registers it keeps", "ir/shape", "if self.around(*at).is_some() { b.block() } else { blocks[at] }", "blocks[at]"),
    ("entries: in the middle of a loop that keeps registers", "ir/shape", "o.around(at).is_some_and(|l| l.1 != at.pc)", "o.around(at).is_none() && false"),
    ("loops: registers kept though the guest enters in the middle", "ir/shape", "&& !entered(l)", "&& (!entered(l) || true)"),
    ("entries: none behind calls and what the emulator runs", "ir/shape", "o.add_entry(back.pc);", ""),
    ("entries: a function in its caller gets one", "ir/shape", "while let Some(call) = back.copy.checked_sub(1) {", "while let Some(call) = back.copy.checked_sub(9) {"),
    ("entries: none where paths join", "ir/shape", "c.1 > 1 && !middle", "c.1 > 9 && !middle"),
    ("entries: called function that is compiled into its caller", "ir/shape", "                    leaves = false;\n", ""),
    ("entries: instructions not listed", "ir/builder", "self.f.code = pcs;", ""),
    ("entries: any pc", "ir/verify", "check!(pcs.is_sorted_by(|x, y| x < y)", "check!(pcs.is_sorted()"),
    ("x64: entries: all go to the first block", "x64/emit", "target[c.succs(b)[entry].index()]", "target[c.succs(b)[0 * entry].index()]"),
    ("x64: entries: frame made for the first only", "x64/emit", "if b == 0 && extra > 0 {", "if b == 0 && extra > 0 && entry == 0 {"),
    ("x64: entries: each falls through to the first block", "x64/emit", "if i + 1 == pcs.len() { kept.get(1).copied() } else { None }", "kept.get(1).copied()"),
    ("region: a function goes on where it was called first", "ir/shape", "let call = &self.calls[at.copy.checked_sub(1)? as usize];", "let call = &self.calls[at.copy.checked_sub(1)? as usize * 0];"),
    ("return to the caller not compared", "mips/lift", "self.b.cmp(Cmp::Eq, to, same)", "self.b.cmp(Cmp::Eq, same, same)"),
    ("return address written by a delay slot", "mips/lift", "relinks: slot.writes() == 31", "relinks: false"),
    ("return address written by an instruction", "mips/lift", "relinks: w.writes() == 31", "relinks: false"),
    ("rounding mode ignored", "mips/lift", "self.b.constant(mode).unwrap_or_else(", "self.b.constant(mode).map(|_| 0_u64).unwrap_or_else("),
    ("rounding mode taken for the usual one", "mips/lift", "self.leave_unless_zero(mode);", ""),
    ("mult takes 32 bits of the first number", "mips/lift", "let (a, b) = (self.get(rs), self.get(rt));\n                    let b = self.b.bin_imm(Bin::Shl, b, 29);", "let (a, b) = (self.get32(rs), self.get(rt));\n                    let a = self.b.cast(Cast::SExt, Type::I64, a);\n                    let b = self.b.bin_imm(Bin::Shl, b, 29);"),
    ("mult takes 32 bits of the second number", "mips/lift", "Shl, b, 29);\n                    (a, self.b.bin_imm(Bin::ShrS, b, 29))", "Shl, b, 32);\n                    (a, self.b.bin_imm(Bin::ShrS, b, 32))"),
    ("exceptions of ctc1 ignored", "mips/lift", "self.b.bin(Bin::Or, causes, change)", "change"),
    ("ctc1 does not tell the processor about tiny numbers", "mips/lift", "self.b.bin(Bin::Or, causes, change)", "causes"),
    ("ctc1 takes the rounding mode for unimportant", "mips/lift", "let up = self.b.bin_imm(Bin::And, up, 2);", "let up = self.b.bin_imm(Bin::And, up, 0);"),
    ("every cache instruction does nothing", "mips/lift", "47 => matches!(self.rt(), 0x01 | 0x11 | 0x15 | 0x19),", "47 => true,"),
    ("a cache instruction cannot fault", "mips/lift", "let ok = self.b.cmp(Cmp::Eq, top, unmapped);", "let ok = self.b.cmp(Cmp::Eq, unmapped, unmapped);"),
    ("condition remembered past ctc1", "mips/lift", "self.flag = None;\n                return self.b.write(Reg(FCR31), v);", "return self.b.write(Reg(FCR31), v);"),
    ("ctc1 in a delay slot that both sides share", "mips/lift", "17 => self.rs() == 6 || matches!", "17 => matches!"),
    ("PowerPC: return to the caller not compared", "ppc/lift", "self.b.cmp(Cmp::Eq, v, same)", "self.b.cmp(Cmp::Eq, same, same)"),
    ("PowerPC: return address written by mtlr", "ppc/lift", "relinks: matches!(insn, Insn::ToSpecial { special: LR, .. })", "relinks: false"),
    ("PowerPC: return to the caller does not poll", "ppc/lift", "self.b.at(back.pc);\n                    self.b.poll();", "self.b.at(back.pc);"),
    ("polls: check counts too few cycles", "ir/polls", "cycles: cycles.try_into().unwrap()", "cycles: cycles.saturating_sub(1).try_into().unwrap()"),
    ("polls: gone after a helper call", "ir/polls", "calls.is_some_and(|c| at > c) || ", ""),
    ("polls: gone in loops", "ir/polls", "cfg.rank[p] < rank && ends[p]", "ends[p] || cfg.rank[p] >= rank"),
    ("polls: cycles moved on are lost at an exit", "ir/polls", "if let Some(s) = op.exit() {\n                f.snaps[s.0 as usize].cycles += cycles;", "if let Some(s) = op.exit() {\n                let _ = s;"),
    ("polls: cycles moved on are lost at the end", "ir/polls", "if let Term::Leave(_, s) = f.blocks[b].term {\n            f.snaps[s.0 as usize].cycles += cycles;", "if let Term::Leave(_, s) = f.blocks[b].term {\n            let _ = s;"),
    ("polls: cycles moved on into a block with other ways in", "ir/polls", "cfg.preds[to].len() == 1", "cfg.preds[to].len() >= 1"),
    ("cranelift: check of the cycles ignores them", "cranelift/lower", "if let Op::CheckCycles { cycles, .. } = op { cycles }", "if let Op::CheckCycles { cycles, .. } = op { cycles * 0 }"),
    ("x64: check of the cycles ignores them", "x64/emit", "self.late(cycles);\n                self.exit(exit, Kind::Check", "self.late(cycles * 0);\n                self.exit(exit, Kind::Check"),
    ("x64: flags of an older count", "x64/emit", "e.ticked = false;", ""),
    ("x64: flags of another instruction taken for the count's", "x64/emit", "self.ticked = matches!(m, M::Tick(_));", "self.ticked |= matches!(m, M::Tick(_));"),
    ("x64: patched jump forgets the registers", "x64/emit", "self.write(s, regs);\n            self.tick(snap.cycles);", "self.tick(snap.cycles);"),
    ("x64: patched jump forgets pending cycles", "x64/emit", "self.write(s, regs);\n            self.tick(snap.cycles);", "self.write(s, regs);"),
    ("x64: patched jump keeps a deeper frame", "x64/emit", "self.tick(snap.cycles);\n            give_back(self.asm());", "self.tick(snap.cycles);"),
    ("x64: frame given back twice", "x64/emit", "done: true, resume: 0", "done: false, resume: 0"),
    ("x64: patched jump crosses eight bytes", "x64/asm", "(4..7).contains(&(self.here() % 8))", "false"),
    ("x64: patched jump goes past its target", "x64/exits", "to as i64 - (at as i64 + 4)).expect", "to as i64 - (at as i64 + 3)).expect"),
    ("x64: other bytes changed with a jump", "x64/exits", "group.store(others |", "group.store(others & !0xff00_0000_0000_00ff |"),
    ("x64: two halves stored as one though one is not zero", "x64/emit", "second == Some(0) && self.clean[v.0 as usize]", "second == Some(0)"),
    ("x64: two halves stored as one whatever the second", "x64/emit", "second == Some(0) && self.clean[v.0 as usize]", "second.is_some() && self.clean[v.0 as usize]"),
    ("x64: two constants stored the wrong way round", "x64/emit", "y << 32 | x & 0xffff_ffff", "x << 32 | y & 0xffff_ffff"),
    ("x64: float conversion taken to clear the upper half", "x64/lower", "Op::Cast(Cast::FToF, _) => false,", ""),
    ("x64: distance from the end one short", "x64/emit", "let end = space.check_value + (last << shift);", "let end = space.check_value + (last << shift) - (1 << shift);"),
    ("x64: distance from the end one too far", "x64/emit", "let end = space.check_value + (last << shift);", "let end = space.check_value + (last << shift) + (1 << shift);"),
    ("links: only later jumps go to a region", "runtime/linker", "for jump in &place.jumps {\n            unsafe { (jump.set)(jump.at, place.code.unwrap_or(jump.exit)) };\n        }", ""),
    ("links: only earlier jumps go to a region", "runtime/linker", "if let Some(to) = place.code {", "if let Some(to) = place.code.filter(|_| false) {"),
    ("links: jumps to a region that is gone", "runtime/linker", "unsafe { (jump.set)(jump.at, place.code.unwrap_or(jump.exit)) };", "if let Some(to) = place.code {\n                unsafe { (jump.set)(jump.at, to) };\n            }"),
    ("links: a forgotten region's jumps still change", "runtime/linker", "place.jumps.retain(|j| j.at != jump.at);", ""),
    ("offsets of any size share a check", "ir/checks", "offset.abs() >= FAR || ", ""),
    ("guarded: base of unknown size not checked", "ir/checks", "(_, true) if !g.cut => Ask::Near", "(_, true) if !g.cut && g.align == 9 => Ask::Near"),
    ("guarded: known base vouches for an unknown one", "ir/checks", "&& (new.cut || !g.cut)", "&& (new.cut || !g.cut || self.g.spaces[g.space].guarded)"),
    ("guarded: alignment not checked", "ir/checks", "(_, true) if g.align == 1 => continue", "(_, true) => continue"),
    ("guarded: alignment checked elsewhere", "ir/checks", "Ask::Align | Ask::Near => (g.align, g.phase, g.phase + g.align)", "Ask::Align | Ask::Near => (g.align, g.lo, g.lo + g.align)"),
    ("guarded: a store with known tables has no exit", "ir/checks", "(true, true) if faults && !load => Known::Marked", "(true, true) if faults && !load => Known::Fast"),
    ("guarded: a load has no exit", "ir/checks", "(true, true) if !faults => Known::Fast", "(true, true) => Known::Fast"),
    ("guarded: accesses that faulted get no check", "ir/checks", "if (self.own)(pc))", "if (self.own)(pc) && false)"),
    ("signed: every constant", "ir/signed", "Op::Const(x) => i32::try_from(x as i64).is_ok()", "Op::Const(_) => true"),
    ("signed: registers nobody knows", "ir/signed", "let entry = if b == 0 || last { 0 }", "let entry = if last { 0 }"),
    ("signed: registers a helper changed", "ir/signed", "writes.iter().for_each(|&r| put(&mut state, r, false))", "writes.iter().for_each(|_| ())"),
    ("signed: words without a sign", "ir/signed", "acc.bytes == 4 && acc.signed", "acc.bytes == 4"),
    ("signed: doublewords", "ir/signed", "acc.bytes < 4 || acc.bytes == 4 && acc.signed", "acc.bytes != 4 || acc.signed"),
    ("signed: zero extension", "ir/signed", "f.inst(x).ty == Some(Type::I1)", "f.inst(x).ty != Some(Type::I64)"),
    ("signed: and with any constant", "ir/signed", "if x < 1 << 31)", "if x < 1 << 32)"),
    ("signed: and of one", "ir/signed", "small(x) || small(y) || of(x) && of(y)", "small(x) || small(y) || of(x) || of(y)"),
    ("signed: or of one", "ir/signed", "Op::Bin(Bin::Or | Bin::Xor, x, y) => of(x) && of(y)", "Op::Bin(Bin::Or | Bin::Xor, x, y) => of(x) || of(y)"),
    ("signed: sums", "ir/signed", "Op::Bin(Bin::Or | Bin::Xor, x, y)", "Op::Bin(Bin::Or | Bin::Xor | Bin::Add | Bin::Sub, x, y)"),
    ("signed: shift without sign", "ir/signed", "Op::Bin(Bin::ShrS, x, _)", "Op::Bin(Bin::ShrS | Bin::ShrU, x, _)"),
    ("signed: shift to the left", "ir/signed", "Op::Bin(Bin::ShrS, x, _)", "Op::Bin(Bin::ShrS | Bin::Shl, x, _)"),
    ("signed: either of two", "ir/signed", "Op::Select(_, x, y) => of(x) && of(y)", "Op::Select(_, x, y) => of(x) || of(y)"),
    ("signed: registers forgotten too late", "ir/signed", "put(&mut state, r, all[x.0 as usize])", "put(&mut state, r, true)"),
    ("signed: one round for loops", "ir/signed", "if !changed || last {", "if round == 0 || !changed || last {"),
    ("signed: only one way in", "ir/signed", "let both = all[p.0 as usize] && all[a.0 as usize];", "let both = all[a.0 as usize];"),
    ("near ignores the upper half", "ir/eval", "Ask::Near => return aligned && i32::try_from(base as i64).is_ok()", "Ask::Near => return aligned"),
    ("near ignores alignment", "ir/eval", "Ask::Near => return aligned && ", "Ask::Near => return "),
    ("x64: guarded: base of unknown size", "x64/emit", "self.asm().alu(Alu::Cmp, true, TEMP, base);", "self.asm().alu(Alu::Cmp, false, TEMP, base);"),
    ("x64: guarded: alignment ignored", "x64/emit", "{ TEMP } else { base }, low);\n                self.cold(Some(Cc::NE));", "{ TEMP } else { base }, low);"),
    ("x64: guarded: alignment of the base alone", "x64/emit", "if r.lo & low != 0 { TEMP } else { base }", "base"),
    ("x64: guarded: fault not known", "x64/emit", "self.out.faults.push((self.out.asm.here(), self.out.cold.len()));", ""),
    ("x64: guarded: fault takes another exit", "x64/emit", "self.out.faults.push((self.out.asm.here(), self.out.cold.len()));", "self.out.faults.push((self.out.asm.here(), self.out.cold.len().saturating_sub(1)));"),
    ("x64: guarded: only the lower half of a byte's address", "x64/emit", "self.asm().lea(true, TEMP, Mem { base, index: None, disp: to.offset });", "self.asm().lea(false, TEMP, Mem { base, index: None, disp: to.offset });"),
    ("x64: guarded: a byte's address without its offset", "x64/emit", "self.asm().lea(true, TEMP, Mem { base, index: None, disp: to.offset });", "self.asm().mov(true, TEMP, base);"),
    ("x64: guarded: tables at another entry", "x64/emit", "e.subtract_low(keep, base.unwrap(), to.offset + byte, value);", "e.subtract_low(keep, base.unwrap(), byte, value);"),
    ("x64: guarded: a store with known tables looks again", "x64/lower", "matches!(to.known, Known::Address | Known::Marked) && to.fixed", "matches!(to.known, Known::Marked) && to.fixed"),
    ("x64: guarded: stores that may fault have no exit", "x64/lower", "let exit = mask != 0 || faults || ", "let exit = mask != 0 || "),
    ("faults go on at the next access's slow path", "runtime/faults", "Some(start + sites[i].1 as usize)", "Some(start + sites[(i + 1) % sites.len()].1 as usize)"),
    ("faults of a memory that is gone", "runtime/faults", "retain(|m| m.0 != start)", "retain(|_| true)"),
]


def attempt(copy, bug):
    name, file, old, new = bug
    crate, file = file.split("/")
    src = copy / f"crates/dragoon-{crate}/src/{file}.rs"
    text = src.read_text()
    if old and old not in text:
        return "OUT OF DATE: text to replace not found"
    # The MIPS programs test the backends too: the toy guest has no delay slots.
    crates = {"cranelift": [crate, "mips", "ppc"], "x64": [crate, "mips", "ppc"], "runtime": ["cranelift", "x64", "mips", "ppc"], "ir": ["ir", "x64"]}.get(crate, [crate])
    if file in ("builder", "checks", "polls", "shape", "signed"):
        crates += ["mips", "ppc"]
    cargo = ["cargo", "test", "-q", "-j2", "--offline", *(f"-pdragoon-{c}" for c in crates), "--test", "random"]
    if "ir" in crates:
        cargo += ["--test", "checks", "--test", "rules"]
    # Only the tests that run this backend.
    only = {"cranelift": ["--", "--skip", "x64"], "x64": ["--", "--skip", "cranelift"]}.get(crate, [])
    try:
        src.write_text(text.replace(old, new) if old else text)
        if subprocess.run(cargo + ["--no-run"], cwd=copy, capture_output=True).returncode:
            return "DOES NOT COMPILE"
        quiet = subprocess.DEVNULL
        test = subprocess.Popen(cargo + only, cwd=copy, stdout=quiet, stderr=quiet, start_new_session=True)
        try:
            failed = test.wait(timeout=90)
        finally:
            # Cargo's children too, or a test that never ends would go on after this.
            if test.poll() is None:
                os.killpg(test.pid, signal.SIGKILL)
                test.wait()
        return "caught" if failed else "MISSED" if old else "passes"
    except subprocess.TimeoutExpired:
        return "endless"  # It never left a region.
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
    wrong = [b[0] for b in clean if results[b[0]] != "passes"] + [b[0] for b in bugs if results[b[0]] not in ("caught", "endless")]
    print(f"{len(bugs)} bugs, {len(wrong)} wrong", *wrong, sep="\n  ")
    sys.exit(bool(wrong))
