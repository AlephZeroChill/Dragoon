//! Finds the instructions of a region and turns them into IR: branches, integer code and memory. See `vector.rs` for the
//! rest.

use crate::decode::*;
use crate::simd::Simd;
use crate::{CRC, EXCLUSIVE, FLAGS, INTERPRET, MEMORY, NOTHING, STATUS, THREAD, THREAD_READ_ONLY, V0, VALUE, WEAK};
use dragoon_ir::guest::Reg;
use dragoon_ir::hash::Map;
use dragoon_ir::ir::*;
use dragoon_ir::{Around, Builder, Function, Guest, Next, Outline, Place, Shape};
use std::cell::RefCell;

/// How far to look for an instruction that needs the flags or sets them.
const AHEAD: u32 = 32;
/// How many instructions before the jump of a `switch` may be part of it.
const BEFORE: u64 = 64;
/// How many bytes from its jump a case may be.
const FAR: u64 = 1 << 18;
/// The most cases of a `switch` to look at.
const MOST: u64 = 1024;

/// Where the flags in the guest state are right.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlagsAt {
    /// Where a later instruction of the same function may need them. Functions do not get flags from their callers and do not
    /// return any, as the calling convention has it.
    Functions,
    /// Where any later instruction may need them. Functions may get flags and return them. Some compilers make code smaller by
    /// moving what several places have in common into functions of their own, even between a comparison and its branch.
    Calls,
    /// Wherever a region ends.
    Ends,
}

/// Decodes the code at `pc`. `fetch` gives the instruction at an address, or nothing if it must not be compiled. `around` is
/// for [`Outline::new`].
///
/// `data` gives four bytes of memory, or nothing if there is none. It finds the cases of a `switch`, which are then compiled
/// with it. That only saves time: what the code does never depends on it.
///
/// `flags` says where the flags in the guest state are right.
pub fn lift(
    g: &Guest,
    fetch: &dyn Fn(u64) -> Option<u32>,
    around: &Around,
    data: &dyn Fn(u64) -> Option<u32>,
    pc: u64,
    shape: Shape,
    flags: FlagsAt,
) -> Function {
    let decoded = RefCell::new(Map::default());
    let insn = |pc: u64| *decoded.borrow_mut().entry(pc).or_insert_with(|| fetch(pc).map(|w| decode(w, pc)));
    let next = |pc: u64| {
        let after = Some(pc.wrapping_add(4));
        let here = insn(pc)?;
        Some(match here {
            Insn::Unknown => Next { back: after, ..Next::default() },
            Insn::Jump { to, link: false } | Insn::If { test: Test::Flags(14..), to } => {
                Next { jumps: [None, Some(to)], ..Next::default() }
            }
            Insn::Jump { to, link: true } => Next { call: Some(to), back: after, ..Next::default() },
            Insn::If { to, .. } => Next { jumps: [after, Some(to)], ..Next::default() },
            Insn::JumpTo { n, link: false, returns: false } => {
                Next { cases: cases(&insn, data, pc, n), ..Next::default() }
            }
            Insn::JumpTo { link, returns, .. } => {
                Next { returns, back: after.filter(|_| link), relinks: link, ..Next::default() }
            }
            _ => Next { plain: after, relinks: writes_link(here), ..Next::default() },
        })
    };
    let out = Outline::new(shape, pc, &next, around);
    let ahead = Ahead { insn: &insn, known: RefCell::default(), right: flags };

    let mut b = Builder::new(g, pc);
    let blocks = out.blocks(&mut b);
    let at = out.starts()[0];
    let mut l = Lift { b, blocks, flags: Flags::Registers, later: Map::default(), at, out: &out, ahead: &ahead };
    for &start in out.starts() {
        if let Some(&block) = l.blocks.get(&start) {
            l.b.switch(block);
        }
        l.at = start;
        l.flags = l.later.remove(&start).unwrap_or(Flags::Registers);
        loop {
            l.b.at(l.at.pc);
            match insn(l.at.pc).filter(|_| out.contains(l.at)) {
                None => {
                    l.settle(l.at.pc);
                    l.b.leave(Leave::Jump);
                }
                Some(Insn::Unknown) => {
                    l.settle(l.at.pc);
                    l.b.leave(Leave::Stop(INTERPRET));
                }
                Some(Insn::Jump { to, link }) => l.jump(to, link),
                Some(Insn::If { test, to }) => l.branch(test, to),
                Some(Insn::JumpTo { n, link, returns }) => l.jump_to(n, link, returns),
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

/// Whether an instruction that is not a branch may change the register with the return address.
fn writes_link(insn: Insn) -> bool {
    let is = |r: R| r == 30;
    let moves = |at: Address| matches!(at, Address::Before(30, _) | Address::After(30, _) | Address::Index(30, _));
    match insn {
        Insn::Unknown | Insn::Jump { .. } | Insn::If { .. } | Insn::JumpTo { .. } => true,
        Insn::Nop | Insn::Fence | Insn::ClearExclusive | Insn::Compare { .. } => false,
        Insn::Write { .. } | Insn::ZeroBlock { .. } => false,
        Insn::Set { d, .. }
        | Insn::Keep { d, .. }
        | Insn::Add { d, .. }
        | Insn::Logic { d, .. }
        | Insn::Field { d, .. }
        | Insn::Extract { d, .. }
        | Insn::Select { d, .. }
        | Insn::Carry { d, .. }
        | Insn::MulAdd { d, .. }
        | Insn::MulHigh { d, .. }
        | Insn::Divide { d, .. }
        | Insn::Shift { d, .. }
        | Insn::Unary { d, .. }
        | Insn::Crc { d, .. }
        | Insn::Read { d, .. } => is(d),
        Insn::Memory(m) => moves(m.at) || m.load && !m.vector && (is(m.t) || m.second.is_some_and(is)),
        Insn::Ordered { load, t, .. } => load && is(t),
        Insn::Exclusive { load, t, s, .. } => is(if load { t } else { s }),
        Insn::Simd(Simd::Take { r, .. } | Simd::ToInt { r, .. }) => is(r),
        Insn::Simd(Simd::Lanes { at, .. } | Simd::Lane { at, .. } | Simd::Repeat { at, .. }) => moves(at),
        Insn::Simd(_) => false,
    }
}

/// Where the jump at `pc` to the address in register `n` goes, if that is a `switch`. Compilers make a table of the distances
/// from the table to the cases:
///
/// `cmp w8, last; b.hi default; adrp x9, table; add x9, x9, table; ldrsw x8, [x9, x8, lsl #2]; add x8, x8, x9; br x8`
///
/// Other instructions may be in between. This looks at all of them in order, whatever jumps there, so it may be wrong. But it
/// only decides what is compiled together.
fn cases(insn: &dyn Fn(u64) -> Option<Insn>, data: &dyn Fn(u64) -> Option<u32>, pc: u64, n: R) -> Vec<u64> {
    let mut before = (1..=BEFORE).map_while(|i| insn(pc.wrapping_sub(4 * i)));
    let (mut sum, mut base, mut page, mut table, mut last) = (None, None, None, None, None);
    while table.is_none() || last.is_none() {
        let Some(insn) = before.next() else { return vec![] };
        match insn {
            Insn::Add { wide: true, sub: false, flags: false, d, n: a, b: Operand::Reg(b) }
                if sum.is_none() && d == n =>
            {
                sum = Some([(a, b), (b, a)]);
            }
            Insn::Memory(Memory {
                load: true,
                bytes: 4,
                signed: true,
                t,
                second: None,
                at: Address::Index(from, by),
                ..
            }) if base.is_none() && by.shift == 2 && sum.is_some_and(|s| s.contains(&(t, from))) => {
                base = Some(from);
            }
            Insn::Add { wide: true, sub: false, flags: false, d, n, b: Operand::Imm(low) }
                if table.is_none() && page.is_none() && base == Some(d) =>
            {
                page = Some((n, low));
            }
            Insn::Set { d, value }
                if table.is_none() && (page.map(|p| p.0) == Some(d) || page.is_none() && base == Some(d)) =>
            {
                table = Some(value.wrapping_add(page.map_or(0, |p| p.1)));
            }
            Insn::Add { sub: true, flags: true, d: ZR, b: Operand::Imm(most), .. }
                if base.is_some() && last.is_none() =>
            {
                last = Some(most);
            }
            _ => {}
        }
    }
    let (Some(table), Some(last)) = (table, last) else { return vec![] };
    let case = |i: u64| Some(table.wrapping_add(data(table.wrapping_add(4 * i))? as i32 as u64));
    let mut cases: Vec<u64> = (0..=last.min(MOST)).map_while(case).collect();
    if cases.iter().any(|&to| to % 4 != 0 || to.abs_diff(pc) > FAR) {
        return vec![];
    }
    cases.sort_unstable();
    cases.dedup();
    cases
}

/// Finds out where the flags matter.
struct Ahead<'a> {
    insn: &'a dyn Fn(u64) -> Option<Insn>,
    known: RefCell<Map<u64, bool>>,
    right: FlagsAt,
}

impl Ahead<'_> {
    /// Whether an instruction from `pc` on may need the flags that are there now.
    fn needs(&self, pc: u64, left: &mut u32) -> bool {
        if self.right == FlagsAt::Ends {
            return true;
        }
        let (mut at, mut on_the_way) = (pc, vec![]);
        let answer = loop {
            if let Some(&known) = self.known.borrow().get(&at) {
                break known;
            }
            if *left == 0 {
                break true;
            }
            *left -= 1;
            on_the_way.push(at);
            let after = at.wrapping_add(4);
            at = match (self.insn)(at) {
                // The emulator's own instruction may be a move of the flags.
                None | Some(Insn::Unknown) => break true,
                Some(Insn::If { test: Test::Flags(14..), to } | Insn::Jump { to, link: false }) => to,
                Some(Insn::If { test: Test::Flags(_), .. }) => break true,
                Some(Insn::Select { cond: ..14, .. } | Insn::Compare { cond: ..14, .. } | Insn::Carry { .. }) => {
                    break true;
                }
                Some(Insn::Simd(Simd::Select { cond: ..14, .. } | Simd::CompareIf { cond: ..14, .. })) => break true,
                Some(Insn::Add { flags: true, .. } | Insn::Logic { flags: true, .. } | Insn::Compare { .. }) => {
                    break false;
                }
                Some(Insn::Simd(Simd::Compare { .. } | Simd::CompareIf { .. })) => break false,
                Some(Insn::Jump { .. }) => break self.right != FlagsAt::Functions,
                // Nobody knows who gets them after another computed jump.
                Some(Insn::JumpTo { link, returns, .. }) => {
                    break self.right != FlagsAt::Functions || !link && !returns;
                }
                Some(Insn::If { to, .. }) => {
                    if self.needs(to, left) {
                        break true;
                    }
                    after
                }
                Some(_) => after,
            };
        };
        self.known.borrow_mut().extend(on_the_way.into_iter().map(|at| (at, answer)));
        answer
    }
}

/// What set the flags.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Compared {
    Sub(Value, Value),
    /// The operands of a sum, and the sum.
    Add(Value, Value, Value),
    /// A result alone. Carry and overflow are clear.
    Logic(Value),
    Float(Value, Value),
}

/// What this block knows about the flags.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Flags {
    /// They are in their registers.
    Registers,
    By(Compared),
    /// The comparison if the condition held, or else these.
    If(Value, Compared, u8),
    /// Negative, zero, carry and overflow.
    Bits([Value; 4]),
}

pub(crate) struct Lift<'a> {
    pub b: Builder<'a>,
    out: &'a Outline,
    blocks: Map<Place, Block>,
    /// The instruction being decoded.
    at: Place,
    pub flags: Flags,
    /// The same for blocks that only one edge goes to.
    later: Map<Place, Flags>,
    ahead: &'a Ahead<'a>,
}

fn ty(wide: bool) -> Type {
    if wide { Type::I64 } else { Type::I32 }
}

/// How to access so many bytes.
pub(crate) fn access(bytes: u8) -> Access {
    Access { space: MEMORY, bytes, big: false, signed: false }
}

/// Whether a condition holds for constant flags.
fn holds(flags: u8, cond: u8) -> bool {
    let [n, z, c, v] = [3, 2, 1, 0].map(|i| flags >> i & 1 != 0);
    let r = [z, c, n, v, c && !z, n == v, n == v && !z, true][usize::from(cond >> 1)];
    r != (cond & 1 != 0) || cond >= 14
}

impl Lift<'_> {
    /// A general-purpose register, or its lower half.
    pub fn get(&mut self, r: R, wide: bool) -> Value {
        if r == ZR {
            return self.b.iconst(ty(wide), 0);
        }
        let v = self.b.read(Reg(r.into()));
        if wide { v } else { self.b.cast(Cast::Trunc, Type::I32, v) }
    }

    /// Sets a general-purpose register. The upper half becomes zero if the value has none.
    pub fn set(&mut self, r: R, v: Value) {
        if r != ZR {
            let v = self.long(v);
            self.b.write(Reg(r.into()), v);
        }
    }

    /// A number as 64 bits.
    pub fn long(&mut self, v: Value) -> Value {
        if self.b.ty(v) == Type::I64 { v } else { self.b.cast(Cast::ZExt, Type::I64, v) }
    }

    fn zero(&mut self, wide: bool) -> Value {
        self.b.iconst(ty(wide), 0)
    }

    fn extended(&mut self, x: Extended, wide: bool) -> Value {
        let v = match (x.bytes, x.signed) {
            (4, _) if wide => {
                let v = self.get(x.r, false);
                self.b.cast(if x.signed { Cast::SExt } else { Cast::ZExt }, Type::I64, v)
            }
            (4 | 8, _) => self.get(x.r, wide),
            (bytes, signed) => {
                let v = self.get(x.r, wide);
                match (bytes, signed) {
                    (1, true) => self.b.un(Un::SExt8, v),
                    (_, true) => self.b.un(Un::SExt16, v),
                    _ => self.b.bin_imm(Bin::And, v, (1 << (bytes * 8)) - 1),
                }
            }
        };
        self.b.bin_imm(Bin::Shl, v, x.shift.into())
    }

    fn operand(&mut self, x: Operand, wide: bool) -> Value {
        match x {
            Operand::Imm(x) => self.b.iconst(ty(wide), x),
            Operand::Reg(r) => self.get(r, wide),
            Operand::Shifted(r, how, by) => {
                let v = self.get(r, wide);
                self.b.bin_imm(shift(how), v, by.into())
            }
            Operand::Extended(x) => self.extended(x, wide),
        }
    }

    // The flags.

    /// A condition without its lowest bit, which would invert it.
    fn compared(&mut self, by: Compared, cond: u8) -> Value {
        let b = &mut self.b;
        match by {
            Compared::Sub(x, y) => match cond {
                0 => b.cmp(Cmp::Eq, x, y),
                1 => b.cmp(Cmp::ULe, y, x),
                4 => b.cmp(Cmp::ULt, y, x),
                5 => b.cmp(Cmp::SLe, y, x),
                6 => b.cmp(Cmp::SLt, y, x),
                _ => {
                    let mut v = b.bin(Bin::Sub, x, y);
                    if cond == 3 {
                        // The operands had different signs, and the result has not that of the first.
                        let (different, changed) = (b.bin(Bin::Xor, x, y), b.bin(Bin::Xor, x, v));
                        v = b.bin(Bin::And, different, changed);
                    }
                    self.below_zero(v)
                }
            },
            Compared::Add(x, y, v) => {
                let zero = b.iconst(b.ty(v), 0);
                match cond {
                    0 => b.cmp(Cmp::Eq, v, zero),
                    1 => b.cmp(Cmp::ULt, v, x),
                    2 => b.cmp(Cmp::SLt, v, zero),
                    4 => {
                        let (carry, some) = (b.cmp(Cmp::ULt, v, x), b.cmp(Cmp::Ne, v, zero));
                        b.bin(Bin::And, carry, some)
                    }
                    _ => {
                        let (first, second) = (b.bin(Bin::Xor, x, v), b.bin(Bin::Xor, y, v));
                        let overflow = b.bin(Bin::And, first, second);
                        if cond == 3 {
                            return b.cmp(Cmp::SLt, overflow, zero);
                        }
                        let same = b.bin(Bin::Xor, overflow, v);
                        let same = b.cmp(Cmp::SLe, zero, same);
                        if cond == 5 {
                            return same;
                        }
                        let some = b.cmp(Cmp::Ne, v, zero);
                        b.bin(Bin::And, same, some)
                    }
                }
            }
            Compared::Logic(v) => {
                let zero = b.iconst(b.ty(v), 0);
                match cond {
                    0 => b.cmp(Cmp::Eq, v, zero),
                    2 => b.cmp(Cmp::SLt, v, zero),
                    5 => b.cmp(Cmp::SLe, zero, v),
                    6 => b.cmp(Cmp::SLt, zero, v),
                    _ => b.iconst(Type::I1, 0),
                }
            }
            Compared::Float(x, y) => match cond {
                0 => b.cmp(Cmp::FEq, x, y),
                // Greater, equal or unordered.
                1 => {
                    let less = b.cmp(Cmp::FLt, x, y);
                    b.opposite(less)
                }
                2 => b.cmp(Cmp::FLt, x, y),
                3 => b.cmp(Cmp::FUn, x, y),
                4 => {
                    let not = b.cmp(Cmp::FLe, x, y);
                    b.opposite(not)
                }
                5 => b.cmp(Cmp::FLe, y, x),
                _ => b.cmp(Cmp::FLt, y, x),
            },
        }
    }

    fn below_zero(&mut self, v: Value) -> Value {
        let zero = self.b.iconst(self.b.ty(v), 0);
        self.b.cmp(Cmp::SLt, v, zero)
    }

    /// Whether a condition holds.
    pub fn cond(&mut self, cond: u8) -> Value {
        if cond >= 14 {
            return self.b.iconst(Type::I1, 1);
        }
        let which = cond >> 1;
        let v = match self.flags {
            Flags::By(by) => self.compared(by, which),
            Flags::If(held, by, other) => {
                let v = self.compared(by, which);
                let v = if cond & 1 != 0 { self.b.opposite(v) } else { v };
                return if holds(other, cond) {
                    let not = self.b.opposite(held);
                    self.b.bin(Bin::Or, not, v)
                } else {
                    self.b.bin(Bin::And, held, v)
                };
            }
            Flags::Bits(bits) => self.of_bits(bits, which),
            Flags::Registers => {
                let bits = [0, 1, 2, 3].map(|i| self.b.read(Reg(FLAGS + i)));
                self.of_bits(bits, which)
            }
        };
        if cond & 1 != 0 { self.b.opposite(v) } else { v }
    }

    fn of_bits(&mut self, [n, z, c, v]: [Value; 4], cond: u8) -> Value {
        let b = &mut self.b;
        match cond {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => {
                let some = b.opposite(z);
                b.bin(Bin::And, c, some)
            }
            _ => {
                let same = b.cmp(Cmp::Eq, n, v);
                if cond == 5 {
                    return same;
                }
                let some = b.opposite(z);
                b.bin(Bin::And, same, some)
            }
        }
    }

    /// Writes the flags to their registers if something from `pc` on may need them there.
    fn settle(&mut self, pc: u64) {
        if self.ahead.needs(pc, &mut { AHEAD }) {
            self.write_flags();
        }
    }

    fn write_flags(&mut self) {
        if matches!(self.flags, Flags::Registers) {
            return;
        }
        let bits = [2, 0, 1, 3].map(|which| self.cond(which * 2));
        for (i, v) in bits.into_iter().enumerate() {
            self.b.write(Reg(FLAGS + i as u16), v);
        }
        self.flags = Flags::Registers;
    }

    // Branches.

    /// The place so many bytes after the instruction decoded now.
    fn near(&self, bytes: u64) -> Place {
        Place { pc: self.at.pc.wrapping_add(bytes), ..self.at }
    }

    /// Continues at `to`, in the region or not, after the instruction decoded now.
    fn go(&mut self, to: Place, how: Leave) {
        self.b.at(to.pc);
        let block = self.blocks.get(&to).copied();
        if block.is_some() && self.out.single(to) {
            self.later.insert(to, self.flags);
        } else {
            self.settle(to.pc);
        }
        match block {
            Some(block) => self.out.go(&mut self.b, self.at, to, block),
            None => self.b.leave(how),
        }
    }

    /// The same after a branch that is taken. The guest polls after each that is computed or does not go forward.
    fn take(&mut self, to: Place, how: Leave) {
        self.b.at(to.pc);
        if to.pc <= self.at.pc {
            self.settle(to.pc);
            self.b.poll();
        }
        self.go(to, how);
    }

    fn jump(&mut self, to: u64, link: bool) {
        let after = self.near(4);
        self.b.cycles(1);
        if link {
            let v = self.b.iconst(Type::I64, after.pc);
            self.set(30, v);
            self.take(self.out.callee(self.at, to), Leave::Call(after.pc));
        } else {
            self.take(Place { pc: to, ..self.at }, Leave::Jump);
        }
    }

    fn branch(&mut self, test: Test, to: u64) {
        let c = match test {
            Test::Flags(14..) => return self.jump(to, false),
            Test::Flags(cond) => self.cond(cond),
            Test::Zero { wide, r, not } => {
                let (v, zero) = (self.get(r, wide), self.zero(wide));
                self.b.cmp(if not { Cmp::Ne } else { Cmp::Eq }, v, zero)
            }
            Test::Bit { r, bit, set } => {
                let wide = bit >= 32;
                let (v, zero) = (self.get(r, wide), self.zero(wide));
                let v = self.b.bin_imm(Bin::And, v, 1 << bit);
                self.b.cmp(if set { Cmp::Ne } else { Cmp::Eq }, v, zero)
            }
        };
        self.b.cycles(1);
        let flags = self.flags;
        let no = self.split(c);
        self.take(Place { pc: to, ..self.at }, Leave::Jump);
        self.b.switch(no);
        self.flags = flags;
        self.go(self.near(4), Leave::Jump);
    }

    fn jump_to(&mut self, n: R, link: bool, returns: bool) {
        let after = self.near(4);
        let v = self.get(n, true);
        if link {
            let after = self.b.iconst(Type::I64, after.pc);
            self.set(30, after);
        }
        self.b.cycles(1);
        let how = match (link, returns) {
            (true, _) => Leave::Call(after.pc),
            (_, true) => Leave::Return,
            _ => Leave::Jump,
        };
        if let Some((back, sure)) = self.out.back(self.at).filter(|_| returns) {
            let mut other = None;
            let flags = self.flags;
            if !sure {
                let same = self.b.iconst(Type::I64, back.pc);
                let same = self.b.cmp(Cmp::Eq, v, same);
                other = Some(self.split(same));
            }
            self.settle(back.pc);
            self.b.at(back.pc);
            self.b.poll();
            self.go(back, how);
            let Some(other) = other else { return };
            self.b.switch(other);
            self.flags = flags;
        }
        if !link && !returns || self.ahead.right != FlagsAt::Functions {
            self.write_flags();
        }
        self.b.poll_at(v);
        self.b.leave_to(how, v);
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
            Insn::Unknown | Insn::Jump { .. } | Insn::If { .. } | Insn::JumpTo { .. } => unreachable!(),
            Insn::Nop => {}
            Insn::Fence => self.b.fence(),
            Insn::ClearExclusive => self.forget(),
            Insn::Set { d, value } => {
                let v = self.b.iconst(Type::I64, value);
                self.set(d, v);
            }
            Insn::Keep { wide, d, value, shift } => {
                let v = self.get(d, wide);
                let v = self.b.bin_imm(Bin::And, v, !(0xffff << shift));
                let v = self.b.bin_imm(Bin::Or, v, u64::from(value) << shift);
                self.set(d, v);
            }
            Insn::Add { wide, sub, flags, d, n, b } => {
                let (x, y) = (self.get(n, wide), self.operand(b, wide));
                let sum = |l: &mut Self| l.b.bin(if sub { Bin::Sub } else { Bin::Add }, x, y);
                if !flags {
                    let v = sum(self);
                    return self.set(d, v);
                }
                // Adding a constant is mostly the same as subtracting its opposite.
                let opposite = self.b.constant(y).filter(|&y| !sub && y << (64 - ty(wide).bits()) << 1 != 0);
                let v = (d != ZR || !sub && opposite.is_none()).then(|| sum(self));
                self.flags = Flags::By(match (sub, opposite) {
                    (true, _) => Compared::Sub(x, y),
                    (_, Some(y)) => Compared::Sub(x, self.b.iconst(ty(wide), y.wrapping_neg())),
                    _ => Compared::Add(x, y, v.unwrap()),
                });
                if let Some(v) = v {
                    self.set(d, v);
                }
            }
            Insn::Logic { wide, op, not, flags, d, n, b } => {
                let (x, mut y) = (self.get(n, wide), self.operand(b, wide));
                if not {
                    y = self.b.not(y);
                }
                let v = match op {
                    // Two ways to test a register.
                    Logic::And | Logic::Or if b == Operand::Reg(n) && !not => x,
                    Logic::And => self.b.bin(Bin::And, x, y),
                    Logic::Or => self.b.bin(Bin::Or, x, y),
                    Logic::Xor => self.b.bin(Bin::Xor, x, y),
                };
                if flags {
                    self.flags = Flags::By(Compared::Logic(v));
                }
                self.set(d, v);
            }
            Insn::Field { wide, rest, d, n, low, high } => self.field(wide, rest, (d, n), low.into(), high.into()),
            Insn::Extract { wide, d, n, m, low } => {
                let (x, y, low) = (self.get(n, wide), self.get(m, wide), u64::from(low));
                let v = if n == m {
                    self.b.bin_imm(Bin::Rotr, x, low)
                } else if low == 0 {
                    y
                } else {
                    let upper = self.b.bin_imm(Bin::Shl, x, u64::from(ty(wide).bits()) - low);
                    let lower = self.b.bin_imm(Bin::ShrU, y, low);
                    self.b.bin(Bin::Or, upper, lower)
                };
                self.set(d, v);
            }
            Insn::Select { wide, cond, other, d, n, m } => {
                let v = self.select(wide, cond, other, n, m);
                self.set(d, v);
            }
            Insn::Compare { wide, sub, cond, n, b, flags } => {
                let held = self.cond(cond);
                let (x, y) = (self.get(n, wide), self.operand(b, wide));
                let by = if sub { Compared::Sub(x, y) } else { Compared::Add(x, y, self.b.bin(Bin::Add, x, y)) };
                self.flags = if cond < 14 { Flags::If(held, by, flags) } else { Flags::By(by) };
            }
            Insn::Carry { wide, sub, flags, d, n, m } => {
                // Whether the carry flag is set.
                let c = self.cond(2);
                let c = self.b.cast(Cast::ZExt, ty(wide), c);
                let (x, mut y) = (self.get(n, wide), self.get(m, wide));
                if sub {
                    y = self.b.not(y);
                }
                let first = self.b.bin(Bin::Add, x, y);
                let v = self.b.bin(Bin::Add, first, c);
                if flags {
                    let (one, two) = (self.b.cmp(Cmp::ULt, first, x), self.b.cmp(Cmp::ULt, v, first));
                    let carry = self.b.bin(Bin::Or, one, two);
                    let by = Compared::Add(x, y, v);
                    self.flags = Flags::Bits([2, 0, 1, 3].map(|c| if c == 1 { carry } else { self.compared(by, c) }));
                }
                self.set(d, v);
            }
            Insn::MulAdd { wide, sub, long, d, n, m, a } => {
                let [x, y] = [n, m].map(|r| match long {
                    None => self.get(r, wide),
                    Some(signed) => {
                        let v = self.get(r, false);
                        self.b.cast(if signed { Cast::SExt } else { Cast::ZExt }, Type::I64, v)
                    }
                });
                let v = self.b.bin(Bin::Mul, x, y);
                let a = self.get(a, wide);
                let v = self.b.bin(if sub { Bin::Sub } else { Bin::Add }, a, v);
                self.set(d, v);
            }
            Insn::MulHigh { signed, d, n, m } => {
                let (x, y) = (self.get(n, true), self.get(m, true));
                let v = self.b.bin(if signed { Bin::MulHiS } else { Bin::MulHiU }, x, y);
                self.set(d, v);
            }
            Insn::Divide { wide, signed, d, n, m } => {
                let (x, y) = (self.get(n, wide), self.get(m, wide));
                let v = self.b.bin(if signed { Bin::DivS } else { Bin::DivU }, x, y);
                self.set(d, v);
            }
            Insn::Shift { wide, how, d, n, m } => {
                let (x, y) = (self.get(n, wide), self.get(m, wide));
                let v = self.b.bin(shift(how), x, y);
                self.set(d, v);
            }
            Insn::Unary { wide, op, d, n } => {
                let x = self.get(n, wide);
                let v = match op {
                    Unary::LeadingZeros => self.b.un(Un::Clz, x),
                    Unary::LeadingSigns => {
                        // The bits that differ from the one above them. The first never does.
                        let above = self.b.bin_imm(Bin::ShrS, x, 1);
                        let v = self.b.bin(Bin::Xor, x, above);
                        let v = self.b.un(Un::Clz, v);
                        self.b.bin_imm(Bin::Sub, v, 1)
                    }
                    Unary::Bits | Unary::Bytes(_) => self.reversed(op, x),
                };
                self.set(d, v);
            }
            Insn::Crc { bytes, castagnoli, d, n, m } => {
                let (x, y) = (self.get(n, true), self.get(m, true));
                let how = self.b.iconst(Type::I64, u64::from(bytes) | u64::from(castagnoli) << 8);
                let v = self.b.compute(CRC, &[how, x, y]);
                self.set(d, v);
            }
            Insn::Read { d, from } => {
                let v = self.b.read(Reg(special(from)));
                self.set(d, v);
            }
            Insn::Write { n, to } => {
                let v = self.get(n, to == Special::Thread);
                self.b.write(Reg(special(to)), v);
            }
            Insn::ZeroBlock { n } => {
                let (at, zero) = (self.get(n, true), self.b.vector(0));
                let at = self.b.bin_imm(Bin::And, at, !63);
                (0..4).for_each(|i| self.b.store(access(16), at, i * 16, zero));
            }
            Insn::Memory(m) => self.memory(m),
            Insn::Ordered { load, bytes, t, n } => {
                let at = self.get(n, true);
                if load {
                    let v = self.b.load(access(bytes), ty(bytes == 8), at, 0);
                    // Nothing after it may come before it.
                    self.order(WEAK);
                    self.set(t, v);
                } else {
                    let v = self.get(t, bytes == 8);
                    // Nor may it come before anything that is before it.
                    self.order(WEAK);
                    self.b.store(access(bytes), at, 0, v);
                    // Nothing after it may come before it, as if it were an exchange.
                    self.b.fence();
                }
            }
            Insn::Exclusive { load: true, ordered, bytes, t, n, .. } => {
                let at = self.get(n, true);
                let v = self.b.load(access(bytes), ty(bytes == 8), at, 0);
                self.order(ordered && WEAK);
                let v = self.long(v);
                self.set(t, v);
                self.b.write(Reg(EXCLUSIVE), at);
                self.b.write(Reg(VALUE), v);
            }
            // The exchange has the order that both kinds of store need.
            Insn::Exclusive { bytes, t, n, s, .. } => {
                let at = self.get(n, true);
                let expected = self.b.read(Reg(EXCLUSIVE));
                let same = self.b.cmp(Cmp::Eq, expected, at);
                let flags = self.flags;
                // If the last load was elsewhere, it fails. The emulator sees to that.
                let [yes, no] = [self.b.block(), self.b.block()];
                self.out.split(&mut self.b, [yes, no]);
                self.b.branch(same, yes, no);
                self.b.switch(no);
                self.settle(self.at.pc);
                self.b.leave(Leave::Stop(INTERPRET));
                self.b.switch(yes);
                self.flags = flags;
                self.settle(self.at.pc);
                let (old, new) = (self.b.read(Reg(VALUE)), self.get(t, bytes == 8));
                let mut old = if bytes == 8 { old } else { self.b.cast(Cast::Trunc, Type::I32, old) };
                if bytes < 4 {
                    // The load may have been a larger one.
                    old = self.b.bin_imm(Bin::And, old, (1 << (bytes * 8)) - 1);
                }
                let found = self.b.cas(access(bytes), at, old, new);
                let failed = self.b.cmp(Cmp::Ne, found, old);
                self.forget();
                self.set(s, failed);
            }
            Insn::Simd(simd) => self.simd(simd),
        }
    }

    /// A barrier, if there has to be one.
    fn order(&mut self, needed: bool) {
        if needed {
            self.b.fence();
        }
    }

    fn forget(&mut self) {
        let none = self.b.iconst(Type::I64, NOTHING);
        self.b.write(Reg(EXCLUSIVE), none);
    }

    /// Bits `low..=high` go to the lowest place, or if `low > high`, the lowest ones to bit `width - low`.
    fn field(&mut self, wide: bool, rest: Rest, (d, n): (R, R), low: u32, high: u32) {
        let bits = ty(wide).bits();
        let x = self.get(n, wide);
        let count = if low <= high { high - low + 1 } else { high + 1 };
        // Where they go.
        let to = if low <= high { 0 } else { bits - low };
        let ones = u64::MAX >> (64 - count);
        let v = match rest {
            Rest::Sign => match (low, high) {
                (0, 7) => self.b.un(Un::SExt8, x),
                (0, 15) => self.b.un(Un::SExt16, x),
                (0, 31) if wide => {
                    let v = self.get(n, false);
                    self.b.cast(Cast::SExt, Type::I64, v)
                }
                _ => {
                    // To the top, and back to its place.
                    let v = self.b.bin_imm(Bin::Shl, x, (bits - 1 - high).into());
                    self.b.bin_imm(Bin::ShrS, v, (bits - count - to).into())
                }
            },
            Rest::Zero | Rest::Keep => {
                let mut v = if low <= high { self.b.bin_imm(Bin::ShrU, x, low.into()) } else { x };
                // Shifts drop the bits that leave the register.
                if if low <= high { high < bits - 1 } else { count + to < bits } {
                    v = self.b.bin_imm(Bin::And, v, ones);
                }
                let v = self.b.bin_imm(Bin::Shl, v, to.into());
                if rest == Rest::Zero {
                    v
                } else {
                    let old = self.get(d, wide);
                    let old = self.b.bin_imm(Bin::And, old, !(ones << to));
                    self.b.bin(Bin::Or, old, v)
                }
            }
        };
        self.set(d, v);
    }

    fn select(&mut self, wide: bool, cond: u8, other: Other, n: R, m: R) -> Value {
        let c = self.cond(cond);
        if n == ZR && m == ZR && matches!(other, Other::PlusOne | Other::Not) {
            // The condition as a number.
            let not = self.b.opposite(c);
            let how = if other == Other::Not { Cast::SExt } else { Cast::ZExt };
            return self.b.cast(how, ty(wide), not);
        }
        let (x, y) = (self.get(n, wide), self.get(m, wide));
        let y = match other {
            Other::Same => y,
            Other::PlusOne => self.b.bin_imm(Bin::Add, y, 1),
            Other::Not => self.b.not(y),
            Other::Negative => {
                let zero = self.zero(wide);
                self.b.bin(Bin::Sub, zero, y)
            }
        };
        self.b.select(c, x, y)
    }

    /// The base, what to add to it, and what becomes of the base register.
    pub fn address(&mut self, at: Address) -> (Value, i32, Option<(R, Value)>) {
        match at {
            Address::Offset(n, by) => (self.get(n, true), by, None),
            Address::Before(n, by) | Address::After(n, by) => {
                let base = self.get(n, true);
                let after = self.b.bin_imm(Bin::Add, base, i64::from(by) as u64);
                (base, if at == Address::Before(n, by) { by } else { 0 }, Some((n, after)))
            }
            Address::Index(n, x) => {
                let base = self.get(n, true);
                let index = self.extended(x, true);
                (self.b.bin(Bin::Add, base, index), 0, None)
            }
            Address::Fixed(at) => (self.b.iconst(Type::I64, at), 0, None),
        }
    }

    fn memory(&mut self, m: Memory) {
        let (base, offset, after) = self.address(m.at);
        let places = [Some((m.t, offset)), m.second.map(|t| (t, offset + i32::from(m.bytes)))];
        let access = Access { signed: m.signed, ..access(m.bytes) };
        let kind = match m.bytes {
            16 => Type::V128,
            8 => Type::I64,
            _ => ty(m.signed && m.wide),
        };
        if m.load {
            // Both before a register changes, because the first may be the base.
            let loaded = places.map(|p| p.map(|(t, offset)| (t, self.b.load(access, kind, base, offset))));
            for (t, v) in loaded.into_iter().flatten() {
                if m.vector { self.set_vector(t, v) } else { self.set(t, v) }
            }
        } else {
            for (t, offset) in places.into_iter().flatten() {
                let v = if m.vector {
                    let v = self.b.read(Reg(V0 + u16::from(t)));
                    if kind == Type::V128 { v } else { self.b.cast(Cast::Trunc, kind, v) }
                } else {
                    self.get(t, kind == Type::I64)
                };
                self.b.store(access, base, offset, v);
            }
        }
        if let Some((n, v)) = after {
            self.set(n, v);
        }
    }
}

fn shift(how: Shift) -> Bin {
    match how {
        Shift::Left => Bin::Shl,
        Shift::Right => Bin::ShrU,
        Shift::Signed => Bin::ShrS,
        Shift::Rotate => Bin::Rotr,
    }
}

fn special(r: Special) -> u16 {
    match r {
        Special::Thread => THREAD,
        Special::ThreadReadOnly => THREAD_READ_ONLY,
        Special::FloatControl => crate::CONTROL,
        Special::FloatStatus => STATUS,
    }
}
