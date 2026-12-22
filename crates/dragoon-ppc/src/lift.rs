//! Finds the instructions of a region and turns them into IR.

use crate::decode::{Carry, FloatOp, Insn, Operand, To, Width, decode};
use crate::{CA, CR, CTR, FLOATS, INTERPRET, LR, MEMORY, PS0, PS1};
use dragoon_ir::guest::Reg;
use dragoon_ir::hash::Map;
use dragoon_ir::ir::*;
use dragoon_ir::{Builder, Function, Guest, Next, Outline, Place, Shape};
use std::cell::RefCell;

/// Decodes the code at `pc`. `fetch` gives the instruction at an address, or nothing if it must not be compiled.
pub fn lift(g: &Guest, fetch: &dyn Fn(u32) -> Option<u32>, pc: u32, shape: Shape) -> Function {
    let decoded = RefCell::new(Map::default());
    let insn = |pc: u32| *decoded.borrow_mut().entry(pc).or_insert_with(|| Some(decode(fetch(pc)?, pc)));
    let next = |pc: u64| {
        let pc = pc as u32;
        let after = Some(pc.wrapping_add(4).into());
        Some(match insn(pc)? {
            Insn::Unknown => Next::default(),
            Insn::Branch { to, link, how, .. } => {
                let side = after.filter(|_| how & ALWAYS != ALWAYS);
                match (to, link) {
                    (To::Pc(to), false) => Next { jumps: [side, Some(to.into())], ..Next::default() },
                    (To::Pc(to), true) => {
                        Next { jumps: [side, None], call: after.map(|a| (to.into(), a)), ..Next::default() }
                    }
                    (_, link) => {
                        let returns = to == To::Link && !link;
                        Next { jumps: [side, None], returns, relinks: link, ..Next::default() }
                    }
                }
            }
            insn => {
                Next { plain: after, relinks: matches!(insn, Insn::ToSpecial { special: LR, .. }), ..Next::default() }
            }
        })
    };
    let out = Outline::new(shape, pc.into(), &next);

    let mut b = Builder::new(g, pc.into());
    if out.instructions().any(|at| {
        matches!(
            insn(at.pc as u32),
            Some(Insn::Float { .. } | Insn::FloatCompare { .. } | Insn::LoadFloat { .. } | Insn::StoreFloat { .. })
        )
    }) {
        b.assume(Type::I32, FLOATS, 1);
    }
    let mut blocks = Map::default();
    for &start in out.starts() {
        // The first block of all cannot be a target.
        if start != out.starts()[0] || out.again() {
            blocks.insert(start, b.block());
        }
    }
    if let Some(&again) = blocks.get(&out.starts()[0]) {
        out.enter(&mut b, again);
    }
    let mut l = Lift { b, blocks, known: Known::default(), later: Map::default(), at: out.starts()[0], out: &out };
    for &start in out.starts() {
        if let Some(&block) = l.blocks.get(&start) {
            l.b.switch(block);
        }
        l.at = start;
        l.known = l.later.remove(&start).unwrap_or_default();
        loop {
            l.b.at(l.at.pc);
            match insn(l.at.pc as u32).filter(|_| out.contains(l.at)) {
                None => l.b.leave(Leave::Jump),
                Some(Insn::Unknown) => l.b.leave(Leave::Stop(INTERPRET)),
                Some(Insn::Branch { to, link, how, bit }) => l.branch(to, link, (how, bit)),
                Some(insn) => {
                    l.plain(insn);
                    l.b.cycles(1);
                    let to = l.near(4);
                    if !l.blocks.contains_key(&to) {
                        l.at = to;
                        continue;
                    }
                    l.go(to, Leave::Jump);
                }
            }
            break;
        }
    }
    l.b.finish()
}

/// What this block knows about a field of the condition register.
#[derive(Clone, Copy)]
enum Compared {
    No,
    /// It compared two numbers.
    Int(bool, Value, Value),
    Float(Value, Value),
    /// It computed each bit.
    Bits([Value; 4]),
}

struct Lift<'g> {
    b: Builder<'g>,
    out: &'g Outline,
    blocks: Map<Place, Block>,
    /// The instruction being decoded.
    at: Place,
    known: Known,
    /// The same for blocks that only one edge goes to.
    later: Map<Place, Known>,
}

/// What this block knows about registers.
#[derive(Clone)]
struct Known {
    /// Fields of the condition register.
    compared: [Compared; 8],
    /// Floating-point registers whose value is a single-precision number that this block has at hand.
    singles: [Option<Single>; 32],
}

impl Default for Known {
    fn default() -> Self {
        Self { compared: [Compared::No; 8], singles: [None; 32] }
    }
}

/// A single-precision number. A loaded one may be a signaling NaN, which the register has as a quiet one.
#[derive(Clone, Copy)]
struct Single {
    v: Value,
    loaded: bool,
}

/// The bits of a branch's BO: it does not look at the condition, does not count, or both.
const ANY: u8 = 16;
const NO_COUNT: u8 = 4;
const ALWAYS: u8 = ANY | NO_COUNT;

impl Lift<'_> {
    fn get(&mut self, x: Operand) -> Value {
        match x {
            Operand::Reg(r) => self.b.read(Reg(r.into())),
            Operand::Imm(x) => self.b.iconst(Type::I32, x.into()),
        }
    }

    fn gpr(&mut self, r: u8) -> Value {
        self.get(Operand::Reg(r))
    }

    fn set(&mut self, r: u8, v: Value) {
        self.b.write(Reg(r.into()), v);
    }

    /// Sets a register, and field 0 if the instruction asks for that.
    fn result(&mut self, r: u8, v: Value, record: bool) {
        self.set(r, v);
        if record {
            let zero = self.b.iconst(Type::I32, 0);
            self.compare(0, true, v, zero);
        }
    }

    fn wide(&mut self, v: Value) -> Value {
        self.b.cast(Cast::ZExt, Type::I64, v)
    }

    fn low(&mut self, v: Value) -> Value {
        self.b.cast(Cast::Trunc, Type::I32, v)
    }

    // The condition register.

    fn compare(&mut self, field: u8, signed: bool, x: Value, y: Value) {
        let extend = if signed { Cast::SExt } else { Cast::ZExt };
        let [a, b] = [x, y].map(|v| self.b.cast(extend, Type::I64, v));
        let v = self.b.bin(Bin::Sub, a, b);
        self.b.write(Reg(CR + u16::from(field)), v);
        self.known.compared[field as usize] = Compared::Int(signed, x, y);
    }

    /// Whether bit `i` of the condition register is set.
    fn bit(&mut self, i: u8) -> Value {
        let (field, i) = (i / 4, i % 4);
        match (self.known.compared[field as usize], i) {
            (Compared::Int(_, x, y), 2) => self.b.cmp(Cmp::Eq, x, y),
            (Compared::Int(..), 3) => self.b.iconst(Type::I1, 0),
            (Compared::Int(signed, x, y), _) => {
                let less = if signed { Cmp::SLt } else { Cmp::ULt };
                if i == 0 { self.b.cmp(less, x, y) } else { self.b.cmp(less, y, x) }
            }
            (Compared::Float(x, y), 0) => self.b.cmp(Cmp::FLt, x, y),
            (Compared::Float(x, y), 1) => self.b.cmp(Cmp::FLt, y, x),
            (Compared::Float(x, y), 2) => self.b.cmp(Cmp::FEq, x, y),
            (Compared::Float(x, y), _) => self.b.cmp(Cmp::FUn, x, y),
            (Compared::Bits(bits), _) => bits[i as usize],
            (Compared::No, _) => {
                // As `crate::field`.
                let v = self.b.read(Reg(CR + u16::from(field)));
                let zero = self.b.iconst(Type::I64, 0);
                match i {
                    0 => {
                        let v = self.b.bin_imm(Bin::And, v, 1 << 62);
                        self.b.cmp(Cmp::Ne, v, zero)
                    }
                    1 => self.b.cmp(Cmp::SLt, zero, v),
                    2 => {
                        let v = self.low(v);
                        let zero = self.b.iconst(Type::I32, 0);
                        self.b.cmp(Cmp::Eq, v, zero)
                    }
                    _ => {
                        let v = self.b.bin_imm(Bin::ShrU, v, 59);
                        let v = self.b.bin_imm(Bin::And, v, 3);
                        let one = self.b.iconst(Type::I64, 1);
                        self.b.cmp(Cmp::Eq, v, one)
                    }
                }
            }
        }
    }

    /// Sets a field to these bits, as `crate::from_field`.
    fn set_field(&mut self, field: u8, bits: [Value; 4]) {
        let not = |l: &mut Self, c| l.b.opposite(c);
        let parts = [(bits[0], 62), (not(self, bits[1]), 63), (not(self, bits[2]), 0), (bits[3], 59)];
        let mut v = self.b.iconst(Type::I64, 1 << 32);
        for (c, shift) in parts {
            let c = self.wide(c);
            let c = if shift == 0 { c } else { self.b.bin_imm(Bin::Shl, c, shift) };
            v = self.b.bin(Bin::Or, v, c);
        }
        self.b.write(Reg(CR + u16::from(field)), v);
        self.known.compared[field as usize] = Compared::Bits(bits);
    }

    // Branches.

    /// The place so many bytes after the instruction decoded now.
    fn near(&self, bytes: u32) -> Place {
        Place { pc: (self.at.pc as u32).wrapping_add(bytes).into(), ..self.at }
    }

    /// Continues at `to`, in the region or not, after the instruction decoded now.
    fn go(&mut self, to: Place, how: Leave) {
        self.b.at(to.pc);
        match self.blocks.get(&to) {
            Some(&block) => {
                if self.out.single(to) {
                    self.later.insert(to, self.known.clone());
                }
                self.out.go(&mut self.b, self.at, to, block)
            }
            None => self.b.leave(how),
        }
    }

    /// The guest polls after every branch it takes that is computed or does not go forward.
    fn branch(&mut self, to: To, link: bool, (how, bit): (u8, u8)) {
        let (at, after) = (self.at, self.near(4));
        let computed = match to {
            To::Pc(_) => None,
            _ => {
                let v = self.b.read(Reg(if to == To::Link { LR } else { CTR }));
                Some(self.b.bin_imm(Bin::And, v, !3))
            }
        };
        let mut taken = None;
        if how & NO_COUNT == 0 {
            let v = self.b.read(Reg(CTR));
            let v = self.b.bin_imm(Bin::Sub, v, 1);
            self.b.write(Reg(CTR), v);
            let zero = self.b.iconst(Type::I32, 0);
            taken = Some(self.b.cmp(if how & 2 != 0 { Cmp::Eq } else { Cmp::Ne }, v, zero));
        }
        if how & ANY == 0 {
            let c = self.bit(bit);
            let c = if how & 8 != 0 { c } else { self.b.opposite(c) };
            taken = Some(taken.map_or(c, |t| self.b.bin(Bin::And, t, c)));
        }
        if link {
            let v = self.b.iconst(Type::I32, after.pc);
            self.b.write(Reg(LR), v);
        }
        self.b.cycles(1);
        let no = taken.map(|c| self.split(c));
        let reason = match to {
            _ if link => Leave::Call(after.pc),
            To::Link => Leave::Return,
            _ => Leave::Jump,
        };
        match (to, computed) {
            (_, Some(v)) => {
                let back = self.out.back(at).filter(|_| reason == Leave::Return);
                let mut other = None;
                if let Some((back, sure)) = back {
                    if !sure {
                        let same = self.b.iconst(Type::I32, back.pc);
                        let same = self.b.cmp(Cmp::Eq, v, same);
                        other = Some(self.split(same));
                    }
                    self.b.at(back.pc);
                    self.b.poll();
                    self.go(back, reason);
                }
                if let Some(other) = other {
                    self.b.switch(other);
                }
                if back.is_none_or(|b| !b.1) {
                    self.b.poll_at(v);
                    self.b.leave_to(reason, v);
                }
            }
            (To::Pc(to), _) => {
                let to = to.into();
                let to = if link { self.out.callee(at, to) } else { Place { pc: to, ..at } };
                self.b.at(to.pc);
                if to.pc <= at.pc {
                    self.b.poll();
                }
                self.go(to, reason);
            }
            _ => unreachable!(),
        }
        if let Some(no) = no {
            self.b.switch(no);
            self.go(after, Leave::Jump);
        }
    }

    /// Goes on in a new block if `c` holds, and gives the block for the other case.
    fn split(&mut self, c: Value) -> Block {
        let (yes, no) = (self.b.block(), self.b.block());
        self.out.split(&mut self.b, [yes, no]);
        self.b.branch(c, yes, no);
        self.b.switch(yes);
        no
    }

    // Everything else.

    fn plain(&mut self, insn: Insn) {
        match insn {
            Insn::Unknown | Insn::Branch { .. } => unreachable!(),
            Insn::Nop => {}
            Insn::Sum { d, a, invert, y, carry, out, record } => {
                let v = self.sum(a, invert, y, carry, out);
                self.result(d, v, record);
            }
            Insn::Mul { d, a, y, op, record } => {
                let (x, y) = (self.gpr(a), self.get(y));
                let v = self.b.bin(op, x, y);
                self.result(d, v, record);
            }
            Insn::Div { d, a, b, signed, record } => {
                let v = self.div(a, b, signed);
                self.result(d, v, record);
            }
            Insn::Logic { a, s, y, op, not_y, not, record } => {
                let x = self.gpr(s);
                // Many are moves, or combine a register with itself.
                let v = if op == Bin::Or && (y == Operand::Reg(s) || y == Operand::Imm(0)) && !not_y {
                    x
                } else {
                    let mut y = self.get(y);
                    if not_y {
                        y = self.b.not(y);
                    }
                    self.b.bin(op, x, y)
                };
                let v = if not { self.b.not(v) } else { v };
                self.result(a, v, record);
            }
            Insn::Shift { a, s, y, op, record } => {
                let v = self.shift(s, y, op);
                self.result(a, v, record);
            }
            Insn::Rotate { a, s, by, mask, insert, record } => {
                let mut v = self.rotate(s, by, mask);
                if insert {
                    let old = self.gpr(a);
                    let old = self.b.bin_imm(Bin::And, old, (!mask).into());
                    v = self.b.bin(Bin::Or, old, v);
                }
                self.result(a, v, record);
            }
            Insn::Unary { a, s, op, record } => {
                let v = self.gpr(s);
                let v = self.b.un(op, v);
                self.result(a, v, record);
            }
            Insn::Compare { field, a, y, signed } => {
                let (x, y) = (self.gpr(a), self.get(y));
                self.compare(field, signed, x, y);
            }
            Insn::CrLogic { d, a, b, op, not_b, not } => {
                let (x, y) = (self.bit(a), self.bit(b));
                let y = if not_b { self.b.opposite(y) } else { y };
                let v = self.b.bin(op, x, y);
                let v = if not { self.b.opposite(v) } else { v };
                let field = d / 4;
                let bits = std::array::from_fn(|i| if i as u8 == d % 4 { v } else { self.bit(field * 4 + i as u8) });
                self.set_field(field, bits);
            }
            Insn::CrMove { d, s } => {
                let v = self.b.read(Reg(CR + u16::from(s)));
                self.b.write(Reg(CR + u16::from(d)), v);
                self.known.compared[d as usize] = self.known.compared[s as usize];
            }
            Insn::FromCr { d } => {
                let mut v = self.b.iconst(Type::I32, 0);
                for i in 0..32 {
                    let c = self.bit(i);
                    let c = self.b.cast(Cast::ZExt, Type::I32, c);
                    let c = self.b.bin_imm(Bin::Shl, c, 31 - u64::from(i));
                    v = self.b.bin(Bin::Or, v, c);
                }
                self.set(d, v);
            }
            Insn::ToCr { s, fields } => {
                let v = self.gpr(s);
                for field in (0..8).filter(|f| fields >> (7 - f) & 1 != 0) {
                    let bits = std::array::from_fn(|i| {
                        let v = self.b.bin_imm(Bin::And, v, 1 << (31 - u32::from(field) * 4 - i as u32));
                        let zero = self.b.iconst(Type::I32, 0);
                        self.b.cmp(Cmp::Ne, v, zero)
                    });
                    self.set_field(field, bits);
                }
            }
            Insn::FromSpecial { d, special } => {
                let v = self.b.read(Reg(special));
                self.set(d, v);
            }
            Insn::ToSpecial { s, special } => {
                let v = self.gpr(s);
                self.b.write(Reg(special), v);
            }
            Insn::Load { d, a, y, bytes, signed, big, update } => {
                let (base, offset) = self.address(a, y);
                let acc = Access { space: MEMORY, bytes, big, signed };
                let v = self.b.load(acc, Type::I32, base, offset);
                self.update(a, base, offset, update);
                self.set(d, v);
            }
            Insn::Store { s, a, y, bytes, big, update } => {
                let (base, offset) = self.address(a, y);
                let v = self.gpr(s);
                self.b.store(Access { space: MEMORY, bytes, big, signed: false }, base, offset, v);
                self.update(a, base, offset, update);
            }
            Insn::LoadAll { d, a, y } => {
                let (base, offset) = self.address(a, y);
                // The registers change only after every access is done.
                let all: Vec<Value> =
                    (d..32).map(|r| self.b.load(WORD, Type::I32, base, offset + i32::from(r - d) * 4)).collect();
                (d..32).zip(all).for_each(|(r, v)| self.set(r, v));
            }
            Insn::StoreAll { s, a, y } => {
                let (base, offset) = self.address(a, y);
                for r in s..32 {
                    let v = self.gpr(r);
                    self.b.store(WORD, base, offset + i32::from(r - s) * 4, v);
                }
            }
            Insn::Clear { a, y } => {
                let (base, offset) = self.address(a, y);
                let base = self.b.bin_imm(Bin::Add, base, offset as u32 as u64);
                let base = self.b.bin_imm(Bin::And, base, !31);
                let zero = self.b.iconst(Type::I64, 0);
                (0..4).for_each(|i| self.b.store(Access { bytes: 8, ..WORD }, base, i * 8, zero));
            }
            Insn::LoadFloat { d, a, y, width, update } => {
                let (base, offset) = self.address(a, y);
                if width == Width::Single {
                    let v = self.b.load(WORD, Type::I32, base, offset);
                    self.update(a, base, offset, update);
                    self.set_single(d, Single { v, loaded: true });
                } else {
                    let v = self.b.load(Access { bytes: 8, ..WORD }, Type::I64, base, offset);
                    self.update(a, base, offset, update);
                    self.set_double(d, v);
                }
            }
            Insn::StoreFloat { s, a, y, width, update } => {
                let (base, offset) = self.address(a, y);
                let (bytes, v) = match (width, self.known.singles[s as usize]) {
                    (Width::Single, Some(Single { v, loaded: false })) => (4, v),
                    (Width::Single, _) => {
                        let v = self.fpr(s);
                        (4, self.b.cast(Cast::FToF, Type::I32, v))
                    }
                    (Width::Double, _) => (8, self.fpr(s)),
                    (Width::Word, _) => {
                        let v = self.fpr(s);
                        (4, self.low(v))
                    }
                };
                self.b.store(Access { bytes, ..WORD }, base, offset, v);
                self.update(a, base, offset, update);
            }
            Insn::Float { d, a, b, c, op, single } => self.float(d, [a, b, c], op, single),
            Insn::FloatCompare { field, a, b } => {
                let (x, y) = match [a, b].map(|r| self.known.singles[r as usize]) {
                    [Some(x), Some(y)] => (x.v, y.v),
                    _ => (self.fpr(a), self.fpr(b)),
                };
                // The same numbers as `crate::from_field` would give, or any with the same meaning.
                let [less, greater, equal] =
                    [(Cmp::FLt, x, y), (Cmp::FLt, y, x), (Cmp::FEq, x, y)].map(|(op, x, y)| self.b.cmp(op, x, y));
                let [mut v, one, zero, minus] =
                    [1 << 63 | 1 << 59 | 1, 1, 0, u64::MAX].map(|x| self.b.iconst(Type::I64, x));
                for (c, x) in [(equal, zero), (greater, one), (less, minus)] {
                    v = self.b.select(c, x, v);
                }
                self.b.write(Reg(CR + u16::from(field)), v);
                self.known.compared[field as usize] = Compared::Float(x, y);
            }
        }
    }

    /// The parts of an access's address. A constant one stays apart, which helps to see what accesses have in common.
    fn address(&mut self, a: Operand, y: Operand) -> (Value, i32) {
        match (a, y) {
            (_, Operand::Imm(y)) => (self.get(a), y as i32),
            (Operand::Imm(0), _) => (self.get(y), 0),
            _ => {
                let (a, y) = (self.get(a), self.get(y));
                (self.b.bin(Bin::Add, a, y), 0)
            }
        }
    }

    fn update(&mut self, a: Operand, base: Value, offset: i32, update: bool) {
        if let (Operand::Reg(a), true) = (a, update) {
            let v = if offset == 0 { base } else { self.b.bin_imm(Bin::Add, base, offset as u32 as u64) };
            self.set(a, v);
        }
    }

    fn set_carry(&mut self, c: Value) {
        let c = self.b.cast(Cast::ZExt, Type::I32, c);
        self.b.write(Reg(CA), c);
    }

    fn sum(&mut self, a: Operand, invert: bool, y: Operand, carry: Carry, out: bool) -> Value {
        let (x, y) = (self.get(a), self.get(y));
        match carry {
            Carry::Flag => {
                let x = if invert { self.b.not(x) } else { x };
                let flag = self.b.read(Reg(CA));
                let [x, y, flag] = [x, y, flag].map(|v| self.wide(v));
                let v = self.b.bin(Bin::Add, x, y);
                let v = self.b.bin(Bin::Add, v, flag);
                let high = self.b.bin_imm(Bin::ShrU, v, 32);
                let high = self.low(high);
                self.b.write(Reg(CA), high);
                self.low(v)
            }
            // Inverted and with one more, it is subtracted.
            Carry::One => {
                debug_assert!(invert);
                if out {
                    let c = self.b.cmp(Cmp::ULe, x, y);
                    self.set_carry(c);
                }
                self.b.bin(Bin::Sub, y, x)
            }
            Carry::Zero => {
                debug_assert!(!invert);
                let v = self.b.bin(Bin::Add, x, y);
                if out {
                    let c = self.b.cmp(Cmp::ULt, v, x);
                    self.set_carry(c);
                }
                v
            }
        }
    }

    /// The manual leaves open what a quotient that does not exist is. The processors give 0 or, for a negative number with a
    /// sign, -1.
    fn div(&mut self, a: u8, b: u8, signed: bool) -> Value {
        let (x, y) = (self.gpr(a), self.gpr(b));
        if !signed {
            return self.b.bin(Bin::DivU, x, y);
        }
        let v = self.b.bin(Bin::DivS, x, y);
        let [zero, minus, least] = [0, u64::MAX, 1 << 31].map(|x| self.b.iconst(Type::I32, x));
        let none = self.b.cmp(Cmp::Eq, y, zero);
        let [large, minus] = [(x, least), (y, minus)].map(|(x, y)| self.b.cmp(Cmp::Eq, x, y));
        let large = self.b.bin(Bin::And, large, minus);
        let bad = self.b.bin(Bin::Or, none, large);
        let sign = self.b.bin_imm(Bin::ShrS, x, 31);
        self.b.select(bad, sign, v)
    }

    fn shift(&mut self, s: u8, y: Operand, op: Bin) -> Value {
        let x = self.gpr(s);
        // Amounts go up to 63, just as in 64 bits, where the result's lower half is what is wanted.
        let wide = self.b.cast(if op == Bin::ShrS { Cast::SExt } else { Cast::ZExt }, Type::I64, x);
        let n = self.get(y);
        let n = self.wide(n);
        let v = match y {
            Operand::Imm(n) => self.b.bin_imm(op, x, n.into()),
            Operand::Reg(_) => {
                let v = self.b.bin(op, wide, n);
                self.low(v)
            }
        };
        if op == Bin::ShrS {
            // Set if the number is negative and has lost ones. Shifting back shows that.
            let (back, was) = match y {
                Operand::Imm(n) => (self.b.bin_imm(Bin::Shl, v, n.into()), x),
                Operand::Reg(_) => {
                    let v = self.b.cast(Cast::SExt, Type::I64, v);
                    (self.b.bin(Bin::Shl, v, n), wide)
                }
            };
            let lost = self.b.cmp(Cmp::Ne, back, was);
            let zero = self.b.iconst(Type::I32, 0);
            let negative = self.b.cmp(Cmp::SLt, x, zero);
            let c = self.b.bin(Bin::And, lost, negative);
            self.set_carry(c);
        }
        v
    }

    fn rotate(&mut self, s: u8, by: Operand, mask: u32) -> Value {
        let x = self.gpr(s);
        let (v, rest) = match by {
            Operand::Reg(by) => {
                // To the left is the other way round.
                let by = self.gpr(by);
                let zero = self.b.iconst(Type::I32, 0);
                let by = self.b.bin(Bin::Sub, zero, by);
                (self.b.bin(Bin::Rotr, x, by), u32::MAX)
            }
            Operand::Imm(0) => (x, u32::MAX),
            // Often the mask only keeps what a shift would.
            Operand::Imm(n) if mask & !(u32::MAX << n) == 0 => (self.b.bin_imm(Bin::Shl, x, n.into()), u32::MAX << n),
            Operand::Imm(n) if mask & (u32::MAX << n) == 0 => {
                (self.b.bin_imm(Bin::ShrU, x, 32 - u64::from(n)), !(u32::MAX << n))
            }
            Operand::Imm(n) => (self.b.bin_imm(Bin::Rotr, x, 32 - u64::from(n)), u32::MAX),
        };
        if mask == rest { v } else { self.b.bin_imm(Bin::And, v, mask.into()) }
    }

    // Floating point.

    fn fpr(&mut self, r: u8) -> Value {
        self.b.read(Reg(PS0 + u16::from(r)))
    }

    fn set_double(&mut self, r: u8, v: Value) {
        self.b.write(Reg(PS0 + u16::from(r)), v);
        self.known.singles[r as usize] = None;
    }

    /// Sets both halves to a single-precision number.
    fn set_single(&mut self, r: u8, single: Single) {
        let wide = self.b.cast(Cast::FToF, Type::I64, single.v);
        self.b.write(Reg(PS0 + u16::from(r)), wide);
        self.b.write(Reg(PS1 + u16::from(r)), wide);
        self.known.singles[r as usize] = Some(single);
    }

    fn float(&mut self, d: u8, [a, b, c]: [u8; 3], op: FloatOp, single: bool) {
        const SIGN: u64 = 1 << 63;
        let v = match op {
            FloatOp::Bin(op) => {
                let y = if op == Bin::FMul { c } else { b };
                // With single-precision operands, rounding twice gives the same as rounding once.
                if let (true, [Some(x), Some(y)]) = (single, [a, y].map(|r| self.known.singles[r as usize])) {
                    let v = self.b.bin(op, x.v, y.v);
                    return self.set_single(d, Single { v, loaded: false });
                }
                let (x, y) = (self.fpr(a), self.fpr(y));
                self.b.bin(op, x, y)
            }
            FloatOp::Fused { sub, negate } => {
                let [x, y, z] = [a, c, b].map(|r| self.fpr(r));
                let v = self.b.fma(sub, x, y, z);
                if negate {
                    // But a NaN keeps its sign.
                    let nan = self.b.cmp(Cmp::FUn, v, v);
                    let other = self.b.bin_imm(Bin::Xor, v, SIGN);
                    self.b.select(nan, v, other)
                } else {
                    v
                }
            }
            FloatOp::Round => match self.known.singles[b as usize] {
                Some(single) => return self.set_single(d, single),
                None => self.fpr(b),
            },
            FloatOp::ToInt { nearest } => {
                let x = self.fpr(b);
                let whole = if nearest { self.b.un(Un::FNearest, x) } else { x };
                let v = self.b.cast(Cast::FToS, Type::I32, whole);
                let nan = self.b.cmp(Cmp::FUn, x, x);
                let least = self.b.iconst(Type::I32, 1 << 31);
                let v = self.b.select(nan, least, v);
                let v = self.wide(v);
                self.b.bin_imm(Bin::Or, v, 0xfff8_0000 << 32)
            }
            FloatOp::Move => self.fpr(b),
            FloatOp::Neg | FloatOp::Abs | FloatOp::NegAbs => {
                let x = self.fpr(b);
                match op {
                    FloatOp::Neg => self.b.bin_imm(Bin::Xor, x, SIGN),
                    FloatOp::Abs => self.b.bin_imm(Bin::And, x, !SIGN),
                    _ => self.b.bin_imm(Bin::Or, x, SIGN),
                }
            }
            FloatOp::Select => {
                let [x, y, z] = [a, c, b].map(|r| self.fpr(r));
                let zero = self.b.iconst(Type::I64, 0);
                let positive = self.b.cmp(Cmp::FLe, zero, x);
                self.b.select(positive, y, z)
            }
        };
        if single {
            let v = self.b.cast(Cast::FToF, Type::I32, v);
            self.set_single(d, Single { v, loaded: false });
        } else {
            self.set_double(d, v);
        }
    }
}

const WORD: Access = Access { space: MEMORY, bytes: 4, big: true, signed: false };
