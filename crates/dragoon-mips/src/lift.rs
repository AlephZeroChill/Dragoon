use crate::{HI, INTERPRET, LO, RDRAM};
use dragoon_ir::guest::Reg;
use dragoon_ir::ir::*;
use dragoon_ir::{Builder, Function, Guest};
use std::collections::{BTreeMap, BTreeSet};

/// How to choose and compile a region.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// The most guest instructions in it.
    pub size: usize,
    /// Whether to follow branches. If not, a region is one basic block.
    pub follow: bool,
    /// Whether every block writes changed registers back and the next one reads them again. For comparison.
    pub sync: bool,
}

/// An instruction word's fields.
#[derive(Clone, Copy)]
struct Word(u32);

impl Word {
    fn op(self) -> u32 {
        self.0 >> 26
    }
    fn rs(self) -> u16 {
        (self.0 >> 21 & 31) as u16
    }
    fn rt(self) -> u16 {
        (self.0 >> 16 & 31) as u16
    }
    fn rd(self) -> u16 {
        (self.0 >> 11 & 31) as u16
    }
    fn sa(self) -> u64 {
        u64::from(self.0 >> 6 & 31)
    }
    fn funct(self) -> u32 {
        self.0 & 63
    }
    fn imm(self) -> i32 {
        i32::from(self.0 as i16)
    }

    fn flow(self, pc: u64) -> Flow {
        let near = pc.wrapping_add(4).wrapping_add((i64::from(self.imm()) * 4) as u64);
        let far = (pc.wrapping_add(4) & !0x0fff_ffff) | u64::from(self.0 & 0x03ff_ffff) << 2;
        let branch = |cond, likely, link| Flow::Branch { cond, to: near, likely, link };
        match self.op() {
            0 if self.funct() == 8 => Flow::Register { link: None },
            0 if self.funct() == 9 => Flow::Register { link: Some(self.rd()) },
            1 => match self.rt() {
                0..=3 | 16..=19 => {
                    let cond = if self.rt() & 1 == 0 { Test::Ltz } else { Test::Gez };
                    branch(cond, self.rt() & 2 != 0, self.rt() & 16 != 0)
                }
                _ => Flow::Next,
            },
            2 => Flow::Jump { to: far, link: false },
            3 => Flow::Jump { to: far, link: true },
            4 => branch(Test::Eq, false, false),
            5 => branch(Test::Ne, false, false),
            6 => branch(Test::Lez, false, false),
            7 => branch(Test::Gtz, false, false),
            20 => branch(Test::Eq, true, false),
            21 => branch(Test::Ne, true, false),
            22 => branch(Test::Lez, true, false),
            23 => branch(Test::Gtz, true, false),
            _ => Flow::Next,
        }
    }

    /// Whether [`Lift::plain`] can decode it.
    fn known(self) -> bool {
        match self.op() {
            0 => {
                matches!(self.funct(), 0 | 2..=4 | 6 | 7 | 15..=20 | 22..=47 | 56 | 58..=60 | 62 | 63)
                    && self.funct() != 40
                    && self.funct() != 41
            }
            8..=15 | 24 | 25 | 32..=43 | 46 | 55 | 63 => true,
            _ => false,
        }
    }

    /// Whether it may leave the region.
    fn exits(self) -> bool {
        match self.op() {
            0 => matches!(self.funct(), 32 | 34 | 44 | 46),
            8 | 24 | 32.. => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
enum Test {
    Eq,
    Ne,
    Lez,
    Gtz,
    Ltz,
    Gez,
}

enum Flow {
    Next,
    Branch { cond: Test, to: u64, likely: bool, link: bool },
    Jump { to: u64, link: bool },
    Register { link: Option<u16> },
}

/// Decodes the code at `pc`. `fetch` gives the instruction at an address, or nothing if it must not be compiled.
pub fn lift(g: &Guest, fetch: &dyn Fn(u64) -> Option<u32>, pc: u64, shape: Shape) -> Function {
    // Find the instructions, and those that need a block. A branch and its delay slot count as one.
    let (mut inside, mut heads, mut todo) = (BTreeSet::new(), BTreeSet::new(), vec![pc]);
    let word = |pc| fetch(pc).map(Word);
    // A branch can only be compiled together with an ordinary delay slot.
    let slot = |pc: u64| word(pc.wrapping_add(4)).filter(|s| matches!(s.flow(0), Flow::Next) && s.known());
    while let Some(at) = todo.pop() {
        if inside.len() >= shape.size || inside.contains(&at) {
            continue;
        }
        inside.insert(at);
        let Some(w) = word(at) else { continue };
        let mut to = |to| {
            heads.insert(to);
            if shape.follow {
                todo.push(to);
            }
        };
        match w.flow(at) {
            Flow::Next if w.known() => todo.push(at.wrapping_add(4)),
            Flow::Branch { to: target, .. } if slot(at).is_some() => {
                to(at.wrapping_add(8));
                to(target);
            }
            Flow::Jump { to: target, link: false } if slot(at).is_some() => to(target),
            _ => {}
        }
    }

    let mut b = Builder::new(g, pc);
    let blocks: BTreeMap<u64, Block> = heads.iter().filter(|h| inside.contains(h)).map(|&h| (h, b.block())).collect();
    let mut first = vec![(pc, Block(0))];
    if let Some(&again) = blocks.get(&pc) {
        b.jump(again);
        first.clear();
    }
    let mut l = Lift { b, blocks, sync: shape.sync };
    for (head, block) in first.into_iter().chain(l.blocks.clone()) {
        if block != Block(0) {
            l.b.switch(block);
        }
        let mut at = head;
        loop {
            l.b.at(at);
            let Some(w) = word(at).filter(|_| inside.contains(&at)) else {
                l.b.leave(Leave::Jump);
                break;
            };
            match (w.flow(at), slot(at)) {
                (Flow::Next, _) if w.known() => {
                    l.plain(w);
                    l.b.cycles(1);
                    at = at.wrapping_add(4);
                    if l.blocks.contains_key(&at) {
                        l.go(at, Leave::Jump);
                        break;
                    }
                }
                (Flow::Next, _) | (_, None) => {
                    l.b.leave(Leave::Stop(INTERPRET));
                    break;
                }
                (flow, Some(slot)) => {
                    l.branch(at, w, flow, slot);
                    break;
                }
            }
        }
    }
    l.b.finish()
}

struct Lift<'g> {
    b: Builder<'g>,
    blocks: BTreeMap<u64, Block>,
    sync: bool,
}

impl Lift<'_> {
    fn get(&mut self, r: u16) -> Value {
        if r == 0 { self.b.iconst(Type::I64, 0) } else { self.b.read(Reg(r)) }
    }

    fn get32(&mut self, r: u16) -> Value {
        let v = self.get(r);
        self.b.cast(Cast::Trunc, Type::I32, v)
    }

    fn set(&mut self, r: u16, v: Value) {
        if r != 0 {
            self.b.write(Reg(r), v);
        }
    }

    /// Sets a register to a sign-extended 32-bit value.
    fn set32(&mut self, r: u16, v: Value) {
        let v = self.b.cast(Cast::SExt, Type::I64, v);
        self.set(r, v);
    }

    /// Continues at `to`, in the region or not.
    fn go(&mut self, to: u64, how: Leave) {
        self.b.at(to);
        match self.blocks.get(&to) {
            Some(&block) => {
                if self.sync {
                    self.b.sync();
                    self.b.reload(block);
                }
                self.b.jump(block);
            }
            None => self.b.leave(how),
        }
    }

    /// As [`Self::go`] after a branch. The guest polls after every branch, taken or not.
    fn go_polled(&mut self, to: u64, how: Leave) {
        self.b.at(to);
        self.b.poll();
        self.go(to, how);
    }

    fn slot(&mut self, pc: u64, slot: Word, next: Pc) {
        self.b.at_delayed(pc.wrapping_add(4), next);
        self.plain(slot);
        self.b.cycles(1);
    }

    fn branch(&mut self, pc: u64, w: Word, flow: Flow, slot: Word) {
        let after = pc.wrapping_add(8);
        match flow {
            Flow::Next => unreachable!(),
            Flow::Jump { to, link } => {
                if link {
                    let v = self.b.iconst(Type::I64, after);
                    self.set(31, v);
                }
                self.b.cycles(1);
                self.slot(pc, slot, Pc::Const(to));
                self.go_polled(to, if link { Leave::Call(after) } else { Leave::Jump });
            }
            Flow::Register { link } => {
                let to = self.get(w.rs());
                if let Some(link) = link {
                    let v = self.b.iconst(Type::I64, after);
                    self.set(link, v);
                }
                self.b.cycles(1);
                self.slot(pc, slot, Pc::Value(to));
                self.b.poll_at(to);
                let how = match link {
                    Some(_) => Leave::Call(after),
                    None if w.rs() == 31 => Leave::Return,
                    None => Leave::Jump,
                };
                self.b.leave_to(how, to);
            }
            Flow::Branch { cond, to, likely, link } => {
                let (cmp, flip) = match cond {
                    Test::Eq => (Cmp::Eq, false),
                    Test::Ne => (Cmp::Ne, false),
                    Test::Lez => (Cmp::SLe, false),
                    Test::Gtz => (Cmp::SLt, true),
                    Test::Ltz => (Cmp::SLt, false),
                    Test::Gez => (Cmp::SLe, true),
                };
                let x = self.get(w.rs());
                let y =
                    if matches!(cond, Test::Eq | Test::Ne) { self.get(w.rt()) } else { self.b.iconst(Type::I64, 0) };
                let cond = if flip { self.b.cmp(cmp, y, x) } else { self.b.cmp(cmp, x, y) };
                if link {
                    let v = self.b.iconst(Type::I64, after);
                    self.set(31, v);
                }
                self.b.cycles(1);
                // A slot that cannot leave runs before the branch. Otherwise each side needs its own.
                let shared = !likely && !slot.exits();
                if shared {
                    self.slot(pc, slot, Pc::Const(after));
                }
                let (yes, no) = (self.b.block(), self.b.block());
                self.b.branch(cond, yes, no);
                for (block, next, runs) in [(yes, to, true), (no, after, !likely)] {
                    self.b.switch(block);
                    if runs && !shared {
                        self.slot(pc, slot, Pc::Const(next));
                    }
                    self.go_polled(next, Leave::Jump);
                }
            }
        }
    }

    fn mem(bytes: u8, signed: bool) -> Access {
        Access { space: RDRAM, bytes, big: true, signed }
    }

    /// Adds and traps on overflow, by letting the emulator run the instruction.
    fn trapping(&mut self, op: Bin, wide: bool, a: Value, b: Value) -> Value {
        let r = self.b.bin(op, a, b);
        let ok = if wide {
            // Overflow if the operands' signs allow it and the result's sign is wrong.
            let x = self.b.bin(Bin::Xor, a, r);
            let y = if op == Bin::Add { self.b.bin(Bin::Xor, b, r) } else { self.b.bin(Bin::Xor, a, b) };
            let bad = self.b.bin(Bin::And, x, y);
            let zero = self.b.iconst(Type::I64, 0);
            self.b.cmp(Cmp::SLe, zero, bad)
        } else {
            // The operands are sign-extended, so the exact sum fits.
            let low = self.b.cast(Cast::Trunc, Type::I32, r);
            let back = self.b.cast(Cast::SExt, Type::I64, low);
            self.b.cmp(Cmp::Eq, back, r)
        };
        self.b.guard(ok);
        r
    }

    /// Any instruction that is not a branch and is [`Word::known`].
    fn plain(&mut self, w: Word) {
        let (rs, rt) = (w.rs(), w.rt());
        let imm = i64::from(w.imm()) as u64;
        match w.op() {
            0 => self.special(w),
            // addi
            8 => {
                let a = self.get32(rs);
                let a = self.b.cast(Cast::SExt, Type::I64, a);
                let b = self.b.iconst(Type::I64, imm);
                let v = self.trapping(Bin::Add, false, a, b);
                self.set(rt, v);
            }
            // addiu
            9 => {
                let a = self.get32(rs);
                let v = self.b.bin_imm(Bin::Add, a, imm);
                self.set32(rt, v);
            }
            // slti, sltiu
            10 | 11 => {
                let a = self.get(rs);
                let b = self.b.iconst(Type::I64, imm);
                let v = self.b.cmp(if w.op() == 10 { Cmp::SLt } else { Cmp::ULt }, a, b);
                let v = self.b.cast(Cast::ZExt, Type::I64, v);
                self.set(rt, v);
            }
            // andi, ori, xori
            12..=14 => {
                let a = self.get(rs);
                let op = [Bin::And, Bin::Or, Bin::Xor][w.op() as usize - 12];
                let v = self.b.bin_imm(op, a, imm & 0xffff);
                self.set(rt, v);
            }
            // lui
            15 => {
                let v = self.b.iconst(Type::I64, imm << 16);
                self.set(rt, v);
            }
            // daddi
            24 => {
                let a = self.get(rs);
                let b = self.b.iconst(Type::I64, imm);
                let v = self.trapping(Bin::Add, true, a, b);
                self.set(rt, v);
            }
            // daddiu
            25 => {
                let a = self.get(rs);
                let v = self.b.bin_imm(Bin::Add, a, imm);
                self.set(rt, v);
            }
            // lb, lh, lw, lbu, lhu, lwu, ld
            32 | 33 | 35 | 36 | 37 | 39 | 55 => {
                let (bytes, signed) = match w.op() {
                    32 => (1, true),
                    33 => (2, true),
                    35 => (4, true),
                    36 => (1, false),
                    37 => (2, false),
                    39 => (4, false),
                    _ => (8, false),
                };
                let a = self.get(rs);
                let v = self.b.load(Self::mem(bytes, signed), Type::I64, a, w.imm());
                self.set(rt, v);
            }
            // sb, sh, sw, sd
            40 | 41 | 43 | 63 => {
                let bytes = [1, 2, 0, 4].get(w.op() as usize - 40).copied().unwrap_or(8);
                let (a, v) = (self.get(rs), self.get(rt));
                self.b.store(Self::mem(bytes, false), a, w.imm(), v);
            }
            // lwl, lwr, swl, swr
            34 | 38 | 42 | 46 => {
                let a = self.get(rs);
                let a = self.b.bin_imm(Bin::Add, a, imm);
                let word = self.b.bin_imm(Bin::And, a, !3);
                let old = self.b.load(Self::mem(4, false), Type::I32, word, 0);
                let low = self.b.cast(Cast::Trunc, Type::I32, a);
                let left = matches!(w.op(), 34 | 42);
                // Bits between the byte addressed and the end of the word it is in.
                let low = if left { low } else { self.b.not(low) };
                let low = self.b.bin_imm(Bin::And, low, 3);
                let bits = self.b.bin_imm(Bin::Shl, low, 3);
                let reg = self.get32(rt);
                let ones = self.b.iconst(Type::I32, 0xffff_ffff);
                let load = matches!(w.op(), 34 | 38);
                let (from, to) = if load { (old, reg) } else { (reg, old) };
                // A left load moves memory up; a left store moves the register down. The right ones do the opposite.
                let shift = if left == load { Bin::Shl } else { Bin::ShrU };
                let moved = self.b.bin(shift, from, bits);
                let mask = self.b.bin(shift, ones, bits);
                let mask = self.b.not(mask);
                let kept = self.b.bin(Bin::And, to, mask);
                let v = self.b.bin(Bin::Or, moved, kept);
                if load {
                    self.set32(rt, v);
                } else {
                    self.b.store(Self::mem(4, false), word, 0, v);
                }
            }
            _ => unreachable!("{:#x}", w.0),
        }
    }

    fn special(&mut self, w: Word) {
        let (rs, rt, rd) = (w.rs(), w.rt(), w.rd());
        match w.funct() {
            // sll, srl, and their variable forms
            0 | 2 | 4 | 6 => {
                if w.0 == 0 {
                    return;
                }
                let a = self.get32(rt);
                let n = if w.funct() < 4 { self.b.iconst(Type::I32, w.sa()) } else { self.get32(rs) };
                let v = self.b.bin(if w.funct() & 2 == 0 { Bin::Shl } else { Bin::ShrU }, a, n);
                self.set32(rd, v);
            }
            // sra, srav: these shift the whole register, then keep the low half
            3 | 7 => {
                let a = self.get(rt);
                let n = if w.funct() == 3 {
                    self.b.iconst(Type::I64, w.sa())
                } else {
                    let n = self.get(rs);
                    self.b.bin_imm(Bin::And, n, 31)
                };
                let v = self.b.bin(Bin::ShrS, a, n);
                let v = self.b.cast(Cast::Trunc, Type::I32, v);
                self.set32(rd, v);
            }
            // sync
            15 => {}
            // mfhi, mthi, mflo, mtlo
            16 | 18 => {
                let v = self.b.read(Reg(if w.funct() == 16 { HI } else { LO }));
                self.set(rd, v);
            }
            17 | 19 => {
                let v = self.get(rs);
                self.set(if w.funct() == 17 { HI } else { LO }, v);
            }
            // dsllv, dsrlv, dsrav
            20 | 22 | 23 => {
                let (a, n) = (self.get(rt), self.get(rs));
                let op = [Bin::Shl, Bin::Shl, Bin::ShrU, Bin::ShrS][w.funct() as usize - 20];
                let v = self.b.bin(op, a, n);
                self.set(rd, v);
            }
            // mult, multu
            24 | 25 => {
                let ext = if w.funct() == 24 { Cast::SExt } else { Cast::ZExt };
                let (a, b) = (self.get32(rs), self.get32(rt));
                let (a, b) = (self.b.cast(ext, Type::I64, a), self.b.cast(ext, Type::I64, b));
                let v = self.b.bin(Bin::Mul, a, b);
                let lo = self.b.cast(Cast::Trunc, Type::I32, v);
                self.set32(LO, lo);
                let hi = self.b.bin_imm(Bin::ShrS, v, 32);
                self.set(HI, hi);
            }
            // dmult, dmultu
            28 | 29 => {
                let (a, b) = (self.get(rs), self.get(rt));
                let lo = self.b.bin(Bin::Mul, a, b);
                let hi = self.b.bin(if w.funct() == 28 { Bin::MulHiS } else { Bin::MulHiU }, a, b);
                self.set(LO, lo);
                self.set(HI, hi);
            }
            // div, divu, ddiv, ddivu
            26 | 27 | 30 | 31 => {
                let (wide, signed) = (w.funct() >= 30, w.funct() & 1 == 0);
                let (a, b) = if wide { (self.get(rs), self.get(rt)) } else { (self.get32(rs), self.get32(rt)) };
                let t = self.b.ty(a);
                let (q, r) = if signed { (Bin::DivS, Bin::RemS) } else { (Bin::DivU, Bin::RemU) };
                let (q, r) = (self.b.bin(q, a, b), self.b.bin(r, a, b));
                // Dividing by zero gives -1, or 1 for a negative signed dividend.
                let zero = self.b.iconst(t, 0);
                let by_zero = self.b.cmp(Cmp::Eq, b, zero);
                let mut odd = self.b.iconst(t, u64::MAX);
                if signed {
                    let negative = self.b.cmp(Cmp::SLt, a, zero);
                    let one = self.b.iconst(t, 1);
                    odd = self.b.select(negative, one, odd);
                }
                let q = self.b.select(by_zero, odd, q);
                if wide {
                    self.set(LO, q);
                    self.set(HI, r);
                } else {
                    self.set32(LO, q);
                    self.set32(HI, r);
                }
            }
            // add, sub
            32 | 34 => {
                let (a, b) = (self.get32(rs), self.get32(rt));
                let (a, b) = (self.b.cast(Cast::SExt, Type::I64, a), self.b.cast(Cast::SExt, Type::I64, b));
                let v = self.trapping(if w.funct() == 32 { Bin::Add } else { Bin::Sub }, false, a, b);
                self.set(rd, v);
            }
            // addu, subu
            33 | 35 => {
                let (a, b) = (self.get32(rs), self.get32(rt));
                let v = self.b.bin(if w.funct() == 33 { Bin::Add } else { Bin::Sub }, a, b);
                self.set32(rd, v);
            }
            // and, or, xor, nor
            36..=39 => {
                let (a, b) = (self.get(rs), self.get(rt));
                // A move is an `or` with r0. The value itself goes over, so later code sees they are equal.
                let v = match w.funct() {
                    37 if rt == 0 => a,
                    37 if rs == 0 => b,
                    36 => self.b.bin(Bin::And, a, b),
                    38 => self.b.bin(Bin::Xor, a, b),
                    _ => self.b.bin(Bin::Or, a, b),
                };
                let v = if w.funct() == 39 { self.b.not(v) } else { v };
                self.set(rd, v);
            }
            // slt, sltu
            42 | 43 => {
                let (a, b) = (self.get(rs), self.get(rt));
                let v = self.b.cmp(if w.funct() == 42 { Cmp::SLt } else { Cmp::ULt }, a, b);
                let v = self.b.cast(Cast::ZExt, Type::I64, v);
                self.set(rd, v);
            }
            // dadd, daddu, dsub, dsubu
            44..=47 => {
                let (a, b) = (self.get(rs), self.get(rt));
                let op = if w.funct() < 46 { Bin::Add } else { Bin::Sub };
                let v = if w.funct() & 1 == 0 { self.trapping(op, true, a, b) } else { self.b.bin(op, a, b) };
                self.set(rd, v);
            }
            // dsll, dsrl, dsra and the forms that add 32
            56 | 58 | 59 | 60 | 62 | 63 => {
                let a = self.get(rt);
                let op = [Bin::Shl, Bin::Shl, Bin::ShrU, Bin::ShrS][w.funct() as usize & 3];
                let v = self.b.bin_imm(op, a, w.sa() + if w.funct() >= 60 { 32 } else { 0 });
                self.set(rd, v);
            }
            _ => unreachable!("{:#x}", w.0),
        }
    }
}
