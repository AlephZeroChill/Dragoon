//! Finds the instructions of a region and turns them into IR.

use crate::decode::{Carry, FloatOp, Half, Insn, Operand, To, Width, decode};
use crate::{CA, CR, CTR, FLOATS, GQR, INTERPRET, LR, MEMORY, MSR, NONE, PENDING, PS0, RESERVE, RESERVED, WEAK};
use dragoon_ir::guest::{HelperId, Reg};
use dragoon_ir::hash::{Map, Set};
use dragoon_ir::ir::*;
use dragoon_ir::{Around, Builder, Function, Guest, Next, Outline, Place, Shape};
use std::cell::RefCell;

/// Which registers compiled code may skip writing back to the guest state when nothing will read them.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Liveness {
    /// Write back every changed register at every exit and `sync` (exact guest state everywhere).
    #[default]
    Exact,
    /// Omit registers that later instructions in the same region are sure to overwrite before reading.
    Region,
    /// As [`Self::Region`], and also assume functions follow the PowerPC calling convention at calls and returns.
    Calling,
}

const fn range(from: u16, to: u16) -> u128 {
    let mut x = 0u128;
    let mut r = from;
    while r <= to {
        x |= 1u128 << r;
        r += 1;
    }
    x
}

const fn halves(from: u16, to: u16) -> u128 {
    range(PS0 + from, PS0 + to) | range(PS0 + 32 + from, PS0 + 32 + to)
}

const MIXED_DEAD: u128 =
    range(CR + 5, CR + 7) | range(CR, CR) | range(CA, CA) | range(CTR, CTR) | range(0, 0) | halves(0, 0);

/// Registers assumed dead (not read by the callee) at a call under [`Liveness::Calling`]:
/// `r0`, `cr0`, `cr5`–`cr7`, `ca`, `ctr`, `f0`, `f9`–`f13` (both paired-single halves).
pub const DEAD_AT_CALL: u128 = MIXED_DEAD | halves(9, 13);

/// Registers assumed dead (not read by the caller) at a return under [`Liveness::Calling`]:
/// `r0`, `r5`–`r12`, `cr0`, `cr1`, `cr5`–`cr7`, `ca`, `ctr`, `lr`, `f0`, `f2`–`f13` (both paired-single halves).
pub const DEAD_AT_RETURN: u128 = MIXED_DEAD | range(CR + 1, CR + 1) | range(5, 12) | range(LR, LR) | halves(2, 13);

/// Decodes the code at `pc` with exact register write-back ([`Liveness::Exact`]).
///
/// `fetch` gives the instruction at an address, or nothing if it must not be compiled. `around` is for [`Outline::new`].
///
/// `formats` is what the quantization registers hold now. The region leaves with `Why::Guard` before an instruction that
/// finds another format there. Without them, instructions that need them are left to the emulator.
pub fn lift(
    g: &Guest,
    fetch: &dyn Fn(u32) -> Option<u32>,
    around: &Around,
    formats: Option<[u32; 8]>,
    pc: u32,
    shape: Shape,
) -> Function {
    lift_with(g, fetch, around, formats, pc, shape, Liveness::Exact)
}

/// Like [`lift`], with configurable dead-register write-back omission (`liveness`).
pub fn lift_with(
    g: &Guest,
    fetch: &dyn Fn(u32) -> Option<u32>,
    around: &Around,
    formats: Option<[u32; 8]>,
    pc: u32,
    shape: Shape,
    liveness: Liveness,
) -> Function {
    let formats = formats.map(|all| all.map(|x| [x >> 16, x].map(Format::new)));
    let known = |gqr: u8, store: bool| formats.and_then(|f| f[gqr as usize][usize::from(store)]);
    let has_msr = g.regs.len() > usize::from(MSR);
    let has_pending = g.regs.len() > usize::from(PENDING);
    let read = |pc: u32| {
        Some(match decode(fetch(pc)?, pc) {
            Insn::LoadPair { gqr, .. } if known(gqr, false).is_none() => Insn::Unknown,
            Insn::StorePair { gqr, .. } if known(gqr, true).is_none() => Insn::Unknown,
            Insn::FromMsr { .. } | Insn::ToMsr { .. } if !has_msr => Insn::Unknown,
            insn => insn,
        })
    };
    let decoded = RefCell::new(Map::default());
    let insn = |pc: u32| *decoded.borrow_mut().entry(pc).or_insert_with(|| read(pc));
    let next = |pc: u64| {
        let pc = pc as u32;
        let after = Some(pc.wrapping_add(4).into());
        Some(match insn(pc)? {
            Insn::Unknown => Next { back: after, ..Next::default() },
            Insn::Branch { to, link, how, .. } => {
                let side = after.filter(|_| how & ALWAYS != ALWAYS);
                match (to, link) {
                    (To::Pc(to), false) => Next { jumps: [side, Some(to.into())], ..Next::default() },
                    (To::Pc(to), true) => {
                        Next { jumps: [side, None], call: Some(to.into()), back: after, ..Next::default() }
                    }
                    (_, link) => {
                        let returns = to == To::Link && !link;
                        let back = after.filter(|_| link);
                        Next { jumps: [side, None], returns, back, relinks: link, ..Next::default() }
                    }
                }
            }
            insn => {
                Next { plain: after, relinks: matches!(insn, Insn::ToSpecial { special: LR, .. }), ..Next::default() }
            }
        })
    };
    let mut out = Outline::new(shape, pc.into(), &next, around);
    // Internal join entries (e.g. loop headers) reset single-precision flow and force double-rounding FMA slow paths.
    // Re-outline without join_entries only for regions that perform single-precision / paired-single arithmetic.
    let single_arith = |insn| matches!(insn, Insn::Float { single: true, .. } | Insn::Pair { .. });
    if shape.join_entries
        && out.entries().len() > 1
        && out.instructions().any(|at| insn(at.pc as u32).is_some_and(single_arith))
    {
        out = Outline::new(Shape { join_entries: false, ..shape }, pc.into(), &next, around);
    }

    let mut b = Builder::new(g, pc.into());
    let floats = |insn| {
        use Insn::*;
        matches!(
            insn,
            Float { .. }
                | Pair { .. }
                | FloatCompare { .. }
                | LoadFloat { .. }
                | StoreFloat { .. }
                | LoadPair { .. }
                | StorePair { .. }
        )
    };
    if out.instructions().any(|at| insn(at.pc as u32).is_some_and(floats)) {
        b.assume(Type::I32, FLOATS, 1);
    }
    let blocks = out.blocks(&mut b);
    let flow = single_flow(&out, &insn, &known);
    let LiveInfo { live, exotic, scanned } = analyze_liveness(&out, &insn, liveness);
    let (known, at) = (Known::default(), out.starts()[0]);
    let mut l = Lift {
        b,
        blocks,
        formats: formats.unwrap_or_default(),
        known,
        later: Map::default(),
        at,
        out: &out,
        has_pending,
        liveness,
        live,
        exotic,
        scanned,
    };
    for (bi, &start) in out.starts().iter().enumerate() {
        if let Some(&block) = l.blocks.get(&start) {
            l.b.switch(block);
        }
        l.at = start;
        let (any_single, exact_single) = flow[bi];
        l.known = l.later.remove(&start).unwrap_or_else(|| Known { any_single, exact_single, ..Known::default() });
        l.known.any_single |= any_single;
        l.known.exact_single |= exact_single;
        loop {
            l.b.at(l.at.pc);
            l.b.live(l.live.get(&l.at).copied().unwrap_or(u128::MAX));
            match insn(l.at.pc as u32).filter(|_| out.contains(l.at)) {
                None => {
                    l.b.live(l.exit_live(Leave::Jump, Some(l.at.pc), l.near(4)));
                    l.b.leave(Leave::Jump);
                }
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
    /// For each quantization register, how it says to load and to store.
    formats: [[Option<Format>; 2]; 8],
    /// The instruction being decoded.
    at: Place,
    known: Known,
    /// The same for blocks that only one edge goes to.
    later: Map<Place, Known>,
    /// Whether the guest has a `PENDING` interrupt flag alongside `MSR`.
    has_pending: bool,
    /// Dead-register omission level.
    liveness: Liveness,
    /// Registers that may be read from each instruction on.
    live: Map<Place, u128>,
    /// Call targets whose functions may not follow the usual calling convention (hooked, unknown, or register-save helpers).
    exotic: Set<u64>,
    /// Straight-line `(read_first, written_first)` scan results for outside jump/call/return targets.
    scanned: Map<u32, (u128, u128)>,
}

/// What this block knows about registers.
#[derive(Clone)]
struct Known {
    /// Fields of the condition register.
    compared: [Compared; 8],
    /// Halves of floating-point registers whose value is a single-precision number that this block has at hand.
    singles: [Option<Single>; 64],
    /// Halves of floating-point registers whose value in the guest state is a widened single-precision number.
    any_single: u64,
    /// Subset of `any_single` whose value came from arithmetic (never a signaling NaN).
    exact_single: u64,
    /// Quantization registers that have the expected formats for loads and for stores.
    formats: [[bool; 2]; 8],
}

impl Default for Known {
    fn default() -> Self {
        Self {
            compared: [Compared::No; 8],
            singles: [None; 64],
            any_single: 0,
            exact_single: 0,
            formats: Default::default(),
        }
    }
}

/// Where a cached single-precision number came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Result of single-precision arithmetic: exact bits, never a signaling NaN.
    Exact,
    /// Loaded from memory: exact bits, may be a signaling NaN.
    Loaded,
    /// Narrowed back from a widened loaded number: signaling NaNs have been quieted.
    Quiet,
}

/// A single-precision number.
#[derive(Clone, Copy)]
struct Single {
    v: Value,
    kind: Kind,
}

/// A number for half of a floating-point register, and the same in single precision if it is at hand.
#[derive(Clone, Copy)]
struct Number {
    wide: Value,
    single: Option<Single>,
    any_single: bool,
    exact_single: bool,
}

/// How a quantization register says to load or store.
#[derive(Clone, Copy)]
struct Format {
    /// 0 for a single-precision number. The others are integers: 4 and 6 have one byte, 5 and 7 two, the latter ones have a
    /// sign.
    kind: u32,
    /// log2 of what a number is multiplied by when it is stored.
    scale: i32,
}

impl Format {
    /// The format in the lower half of `x`, unless it does not exist.
    fn new(x: u32) -> Option<Self> {
        let kind = x & 7;
        // The scale has six bits and a sign. Single-precision numbers have none.
        let scale = if kind == 0 { 0 } else { (x << 18) as i32 >> 26 };
        (kind == 0 || kind >= 4).then_some(Self { kind, scale })
    }

    /// The bits that say this, and which ones they are.
    fn bits(self) -> (u32, u32) {
        if self.kind == 0 { (0, 7) } else { (self.kind | (self.scale as u32 & 63) << 8, 0x3f07) }
    }

    fn access(self) -> Access {
        match self.kind {
            0 => WORD,
            kind => Access { bytes: 1 + (kind & 1) as u8, signed: kind >= 6, ..WORD },
        }
    }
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

    /// Registers that may be read after leaving the region via `how` (at `to`, returning to `after` for calls).
    fn exit_live(&self, how: Leave, to: Option<u64>, after: Place) -> u128 {
        if self.liveness == Liveness::Exact {
            return u128::MAX;
        }
        let scan = |pc: u64| self.scanned.get(&(pc as u32)).copied().unwrap_or((0, 0));
        match how {
            Leave::Jump => to.map_or(u128::MAX, |pc| !scan(pc).1),
            Leave::Call(_) => {
                if to.is_some_and(|pc| self.exotic.contains(&pc)) {
                    return u128::MAX;
                }
                let (t_read, t_written) = to.map_or((0, 0), scan);
                if self.liveness != Liveness::Calling {
                    return !t_written;
                }
                let undecided = !(t_read | t_written);
                let after_live = self.live.get(&after).copied().unwrap_or_else(|| !scan(after.pc).1);
                t_read | (undecided & (!DEAD_AT_CALL | after_live))
            }
            Leave::Return => {
                if self.at.copy == 0 {
                    contract(self.liveness, how, false)
                } else {
                    u128::MAX
                }
            }
            Leave::Stop(_) => u128::MAX,
        }
    }

    /// Live registers when transitioning to `to` (which may be in the region or outside it) via `how`.
    fn target_live(&self, to: Place, how: Leave, after: Place) -> u128 {
        match self.blocks.get(&to) {
            Some(_) => {
                let mut mask = self.live.get(&to).copied().unwrap_or(u128::MAX);
                // A non-inlined call into the same region (`to.copy == self.at.copy`) returns via a `blr` that has no
                // `out.back` edge to `after`; keep registers live at `after` so the sync before `to` does not drop them.
                if matches!(how, Leave::Call(_)) && to.copy == self.at.copy && self.liveness != Liveness::Exact {
                    let after_live = self
                        .live
                        .get(&after)
                        .copied()
                        .unwrap_or_else(|| !self.scanned.get(&(after.pc as u32)).copied().unwrap_or((0, 0)).1);
                    mask |= after_live;
                }
                mask
            }
            None => self.exit_live(how, Some(to.pc), after),
        }
    }

    /// Continues at `to`, in the region or not, after the instruction decoded now.
    fn go(&mut self, to: Place, how: Leave) {
        self.b.at(to.pc);
        let after = self.near(4);
        self.b.live(self.target_live(to, how, after));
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
                    self.b.live(self.live.get(&back).copied().unwrap_or(u128::MAX));
                    self.b.at(back.pc);
                    self.b.poll();
                    self.go(back, reason);
                }
                if let Some(other) = other {
                    self.b.switch(other);
                }
                if back.is_none_or(|b| !b.1) {
                    self.b.live(self.exit_live(reason, None, after));
                    self.b.poll_at(v);
                    self.b.leave_to(reason, v);
                }
            }
            (To::Pc(to), _) => {
                let to = to.into();
                let to = if link { self.out.callee(at, to) } else { Place { pc: to, ..at } };
                self.b.at(to.pc);
                if to.pc <= at.pc {
                    self.b.live(self.target_live(to, reason, after));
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
            Insn::Order => {
                if WEAK {
                    self.b.fence();
                }
            }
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
                if (GQR..RESERVE).contains(&special) {
                    self.known.formats[usize::from(special - GQR)] = [false; 2];
                }
            }
            Insn::FromMsr { d } => {
                let v = self.b.read(Reg(MSR));
                self.set(d, v);
            }
            Insn::ToMsr { s } => {
                let old = self.b.read(Reg(MSR));
                let new = self.gpr(s);
                // Any change outside EE (bit 15, 0x8000) stops for the emulator.
                let diff = self.b.bin(Bin::Xor, old, new);
                let other = self.b.bin_imm(Bin::And, diff, u64::from(!0x8000u32));
                // Enabling EE (0 -> 1) also stops if an external interrupt is pending (or always without a pending flag).
                let not_old = self.b.bin_imm(Bin::Xor, old, 0x8000);
                let enable = self.b.bin(Bin::And, not_old, new);
                let enable = self.b.bin_imm(Bin::And, enable, 0x8000);
                let zero = self.b.iconst(Type::I32, 0);
                let need_stop = if self.has_pending {
                    let pend = self.b.read(Reg(PENDING));
                    let any = self.b.cmp(Cmp::Ne, pend, zero);
                    let irq = self.b.select(any, enable, zero);
                    self.b.bin(Bin::Or, other, irq)
                } else {
                    self.b.bin(Bin::Or, other, enable)
                };
                let ok = self.b.cmp(Cmp::Eq, need_stop, zero);
                let [yes, no] = [self.b.block(), self.b.block()];
                self.out.split(&mut self.b, [yes, no]);
                self.b.branch(ok, yes, no);
                self.b.switch(no);
                self.b.leave(Leave::Stop(INTERPRET));
                self.b.switch(yes);
                self.b.write(Reg(MSR), new);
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
            Insn::LoadString { d, a, bytes } => {
                let base = self.get(a);
                let mut all = vec![];
                for at in (0..bytes).step_by(4) {
                    let mut part = |at: u8, bytes: u8| {
                        let v = self.b.load(Access { bytes, ..WORD }, Type::I32, base, at.into());
                        let up = 8 * (4 - at % 4 - bytes);
                        if up == 0 { v } else { self.b.bin_imm(Bin::Shl, v, up.into()) }
                    };
                    all.push(match bytes - at {
                        1 => part(at, 1),
                        2 => part(at, 2),
                        3 => {
                            let (x, y) = (part(at, 2), part(at + 2, 1));
                            self.b.bin(Bin::Or, x, y)
                        }
                        _ => part(at, 4),
                    });
                }
                (d..).zip(all).for_each(|(r, v)| self.set(r % 32, v));
            }
            Insn::StoreString { s, a, bytes } => {
                let base = self.get(a);
                for (r, at) in (s..).zip((0..bytes).step_by(4)) {
                    let v = self.gpr(r % 32);
                    let mut part = |at: u8, bytes: u8| {
                        let down = 8 * (4 - at % 4 - bytes);
                        let v = if down == 0 { v } else { self.b.bin_imm(Bin::ShrU, v, down.into()) };
                        self.b.store(Access { bytes, ..WORD }, base, at.into(), v);
                    };
                    match bytes - at {
                        1 => part(at, 1),
                        2 => part(at, 2),
                        3 => {
                            part(at, 2);
                            part(at + 2, 1);
                        }
                        _ => part(at, 4),
                    }
                }
            }
            Insn::LoadReserved { d, a, y } => {
                let (at, _) = self.address(a, y);
                let v = self.b.load(WORD, Type::I32, at, 0);
                self.b.write(Reg(RESERVE), at);
                self.b.write(Reg(RESERVED), v);
                self.set(d, v);
            }
            Insn::StoreReserved { s, a, y } => {
                let (at, _) = self.address(a, y);
                let reserve = self.b.read(Reg(RESERVE));
                let same = self.b.cmp(Cmp::Eq, reserve, at);
                // If something else is reserved, it fails. The emulator sees to that.
                let [yes, no] = [self.b.block(), self.b.block()];
                self.out.split(&mut self.b, [yes, no]);
                self.b.branch(same, yes, no);
                self.b.switch(no);
                self.b.leave(Leave::Stop(INTERPRET));
                self.b.switch(yes);
                // Whether somebody has changed it is told by the value. If they stored the same one again, nobody can tell.
                let (old, new) = (self.b.read(Reg(RESERVED)), self.gpr(s));
                let found = self.b.cas(WORD, at, old, new);
                let done = self.b.cmp(Cmp::Eq, found, old);
                let none = self.b.iconst(Type::I32, NONE.into());
                self.b.write(Reg(RESERVE), none);
                let zero = self.b.iconst(Type::I1, 0);
                self.set_field(0, [zero, zero, done, zero]);
            }
            Insn::LoadPair { d, a, y, gqr, one, update } => {
                let format = self.format(gqr, false);
                let (base, offset) = self.address(a, y);
                let bytes = i32::from(format.access().bytes);
                let first = self.load_number(format, base, offset);
                let second = if one {
                    let [wide, v] =
                        [(Type::I64, 0x3ff0 << 48), (Type::I32, 0x3f80_0000)].map(|(t, x)| self.b.iconst(t, x));
                    Number { wide, single: Some(Single { v, kind: Kind::Exact }), any_single: true, exact_single: true }
                } else {
                    self.load_number(format, base, offset + bytes)
                };
                self.update(a, base, offset, update);
                self.set_number(d, first);
                self.set_number(d + 32, second);
            }
            Insn::StorePair { s, a, y, gqr, one, update } => {
                let format = self.format(gqr, true);
                let (base, offset) = self.address(a, y);
                let acc = Access { signed: false, ..format.access() };
                for i in 0..if one { 1 } else { 2 } {
                    let v = self.quantized(format, s + i * 32);
                    self.b.store(acc, base, offset + i32::from(i * acc.bytes), v);
                }
                self.update(a, base, offset, update);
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
                    let x = self.single(v, true);
                    self.set_both(d, x);
                } else {
                    let v = self.b.load(Access { bytes: 8, ..WORD }, Type::I64, base, offset);
                    self.update(a, base, offset, update);
                    self.set_number(d, Number { wide: v, single: None, any_single: false, exact_single: false });
                }
            }
            Insn::StoreFloat { s, a, y, width, update } => {
                let (base, offset) = self.address(a, y);
                let (bytes, v) = match width {
                    Width::Single => (4, self.cut(s)),
                    Width::Double => (8, self.number(s).wide),
                    Width::Word => {
                        let v = self.number(s).wide;
                        (4, self.low(v))
                    }
                };
                self.b.store(Access { bytes, ..WORD }, base, offset, v);
                self.update(a, base, offset, update);
            }
            Insn::Float { d, op, from, single } => {
                let x = self.float(op, from, single);
                if single { self.set_both(d, x) } else { self.set_number(d, x) }
            }
            Insn::Pair { d, each } => {
                let [x, y] = each.map(|(op, from)| self.float(op, from, op.rounds()));
                self.set_number(d, x);
                self.set_number(d + 32, y);
            }
            Insn::FloatCompare { field, a, b } => {
                let (x, y) = match [a, b].map(|i| self.number(i)) {
                    [Number { single: Some(x), .. }, Number { single: Some(y), .. }] => (x.v, y.v),
                    [x, y] => (x.wide, y.wide),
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

    fn number(&mut self, i: Half) -> Number {
        Number {
            wide: self.b.read(Reg(PS0 + u16::from(i))),
            single: self.known.singles[i as usize],
            any_single: self.known.any_single >> i & 1 != 0,
            exact_single: self.known.exact_single >> i & 1 != 0,
        }
    }

    fn set_number(&mut self, i: Half, x: Number) {
        self.b.write(Reg(PS0 + u16::from(i)), x.wide);
        self.known.singles[i as usize] = x.single;
        let bit = 1u64 << i;
        if x.any_single {
            self.known.any_single |= bit;
        } else {
            self.known.any_single &= !bit;
        }
        if x.exact_single {
            self.known.exact_single |= bit;
        } else {
            self.known.exact_single &= !bit;
        }
    }

    /// Sets both halves of a register.
    fn set_both(&mut self, r: u8, x: Number) {
        self.set_number(r, x);
        self.set_number(r + 32, x);
    }

    /// A single-precision number.
    fn single(&mut self, v: Value, loaded: bool) -> Number {
        // Results of arithmetic are never signaling NaNs, and converting them is simpler.
        let wide = self.b.cast(if loaded { Cast::FWiden } else { Cast::FToF }, Type::I64, v);
        let kind = if loaded { Kind::Loaded } else { Kind::Exact };
        Number { wide, single: Some(Single { v, kind }), any_single: true, exact_single: !loaded }
    }

    /// A single-precision value suitable for arithmetic (where signaling NaNs are quieted anyway).
    fn as_single(&mut self, i: Half, x: Number) -> Option<Value> {
        if let Some(s) = x.single {
            return Some(s.v);
        }
        if !x.any_single {
            return None;
        }
        let (v, kind) = match self.b.op(x.wide) {
            Op::Cast(Cast::FToF, orig) if self.b.ty(orig) == Type::I32 => {
                (orig, if x.exact_single { Kind::Exact } else { Kind::Quiet })
            }
            Op::Cast(Cast::FWiden, orig) if self.b.ty(orig) == Type::I32 => (orig, Kind::Loaded),
            _ => {
                let v = self.b.cast(Cast::FToF, Type::I32, x.wide);
                (v, if x.exact_single { Kind::Exact } else { Kind::Quiet })
            }
        };
        self.known.singles[i as usize] = Some(Single { v, kind });
        Some(v)
    }

    /// The bits of a number that a single-precision store writes.
    fn cut(&mut self, i: Half) -> Value {
        let x = self.number(i);
        if let Some(s) = x.single.filter(|s| s.kind != Kind::Quiet) {
            return s.v;
        }
        if x.exact_single {
            let v = self.b.cast(Cast::FToF, Type::I32, x.wide);
            self.known.singles[i as usize] = Some(Single { v, kind: Kind::Exact });
            return v;
        }
        self.b.cast(Cast::FCut, Type::I32, x.wide)
    }

    /// How a quantization register says to load or store. The region leaves here if it no longer says what it did when the
    /// region was compiled.
    fn format(&mut self, gqr: u8, store: bool) -> Format {
        let format = self.formats[gqr as usize][usize::from(store)].unwrap();
        if !std::mem::replace(&mut self.known.formats[gqr as usize][usize::from(store)], true) {
            let up = if store { 0 } else { 16 };
            let (bits, mask) = format.bits();
            let v = self.b.read(Reg(GQR + u16::from(gqr)));
            let v = self.b.bin_imm(Bin::And, v, u64::from(mask) << up);
            let want = self.b.iconst(Type::I32, u64::from(bits) << up);
            let same = self.b.cmp(Cmp::Eq, v, want);
            self.b.guard(same);
        }
        format
    }

    fn load_number(&mut self, format: Format, base: Value, offset: i32) -> Number {
        let v = self.b.load(format.access(), Type::I32, base, offset);
        if format.kind == 0 {
            return self.single(v, true);
        }
        // All of this is exact.
        let v = self.b.cast(Cast::SToF, Type::I32, v);
        let v = self.scale(v, -format.scale);
        self.single(v, false)
    }

    /// The bits to store for a number.
    fn quantized(&mut self, format: Format, i: Half) -> Value {
        if format.kind == 0 {
            return self.cut(i);
        }
        let x = self.number(i);
        let v = x.single.map_or_else(|| self.b.cast(Cast::FToF, Type::I32, x.wide), |x| x.v);
        let v = self.scale(v, format.scale);
        // Too large ones become the closest integer here, and then the closest one that fits.
        let mut v = self.b.cast(Cast::FToS, Type::I32, v);
        let bits = 8 * u32::from(format.access().bytes);
        let (least, most) =
            if format.access().signed { (-1 << (bits - 1), (1 << (bits - 1)) - 1) } else { (0, (1 << bits) - 1) };
        let [least, most] = [least, most].map(|x: i32| self.b.iconst(Type::I32, x as u32 as u64));
        let low = self.b.cmp(Cmp::SLt, v, least);
        v = self.b.select(low, least, v);
        let high = self.b.cmp(Cmp::SLt, most, v);
        self.b.select(high, most, v)
    }

    /// A single-precision number times a power of two.
    fn scale(&mut self, v: Value, by: i32) -> Value {
        if by == 0 {
            return v;
        }
        let by = self.b.iconst(Type::I32, u64::from(2f32.powi(by).to_bits()));
        self.b.bin(Bin::FMul, v, by)
    }

    /// The second factor of a single-precision multiplication. The hardware only takes 25 bits of it, rounded.
    fn factor(&mut self, x: Number) -> Value {
        if x.single.is_some() || x.any_single {
            return x.wide;
        }
        let high = self.b.bin_imm(Bin::And, x.wide, !0x7ff_ffff);
        let half = self.b.bin_imm(Bin::And, x.wide, 0x800_0000);
        let v = self.b.bin(Bin::Add, high, half);
        let nan = self.b.cmp(Cmp::FUn, x.wide, x.wide);
        self.b.select(nan, x.wide, v)
    }

    /// The result of an instruction, or of half of it.
    fn float(&mut self, op: FloatOp, from: [Half; 3], single: bool) -> Number {
        let wide = match op {
            FloatOp::Bin(op) => {
                let a = self.number(from[0]);
                let (yi, y) =
                    if op == Bin::FMul { (from[2], self.number(from[2])) } else { (from[1], self.number(from[1])) };
                // With single-precision operands, rounding twice gives the same as rounding once.
                if single && a.any_single && y.any_single {
                    let x = self.as_single(from[0], a).unwrap();
                    let y = self.as_single(yi, y).unwrap();
                    let v = self.b.bin(op, x, y);
                    return self.single(v, false);
                }
                let y = if single && op == Bin::FMul { self.factor(y) } else { y.wide };
                self.b.bin(op, a.wide, y)
            }
            FloatOp::Fused { sub, negate } => {
                let [a, b, c] = from.map(|i| self.number(i));
                let v = if single && a.any_single && c.any_single && b.any_single {
                    let x = self.as_single(from[0], a).unwrap();
                    let y = self.as_single(from[2], c).unwrap();
                    let z = self.as_single(from[1], b).unwrap();
                    self.b.fma(sub, x, y, z)
                } else if single {
                    let y = self.factor(c);
                    self.b.fma_single(sub, a.wide, y, b.wide)
                } else {
                    self.b.fma(sub, a.wide, c.wide, b.wide)
                };
                let v = if negate {
                    // But a NaN keeps its sign.
                    let nan = self.b.cmp(Cmp::FUn, v, v);
                    let other = self.b.bin_imm(Bin::Xor, v, if single { 1 << 31 } else { 1 << 63 });
                    self.b.select(nan, v, other)
                } else {
                    v
                };
                return if single {
                    self.single(v, false)
                } else {
                    Number { wide: v, single: None, any_single: false, exact_single: false }
                };
            }
            FloatOp::Round => {
                let b = self.number(from[1]);
                if b.exact_single {
                    return b;
                }
                b.wide
            }
            FloatOp::ToInt { nearest } => {
                let b = self.number(from[1]);
                let x = b.single.map_or(b.wide, |x| x.v);
                let whole = if nearest { self.b.un(Un::FNearest, x) } else { x };
                let v = self.b.cast(Cast::FToS, Type::I32, whole);
                let nan = self.b.cmp(Cmp::FUn, x, x);
                let least = self.b.iconst(Type::I32, 1 << 31);
                let v = self.b.select(nan, least, v);
                let v = self.wide(v);
                self.b.bin_imm(Bin::Or, v, 0xfff8_0000 << 32)
            }
            FloatOp::Move => return self.number(from[1]),
            FloatOp::Neg | FloatOp::Abs | FloatOp::NegAbs => {
                let b = self.number(from[1]);
                let mut change = |v, sign: u64| match op {
                    FloatOp::Neg => self.b.bin_imm(Bin::Xor, v, sign),
                    FloatOp::Abs => self.b.bin_imm(Bin::And, v, !sign),
                    _ => self.b.bin_imm(Bin::Or, v, sign),
                };
                let single = b.single.map(|x| Single { v: change(x.v, 1 << 31), ..x });
                return Number { wide: change(b.wide, 1 << 63), single, ..b };
            }
            FloatOp::Select => {
                let [a, b, c] = from.map(|i| self.number(i));
                let (x, ty) = a.single.map_or((a.wide, Type::I64), |x| (x.v, Type::I32));
                let zero = self.b.iconst(ty, 0);
                let positive = self.b.cmp(Cmp::FLe, zero, x);
                let single = b.single.zip(c.single).map(|(no, yes)| Single {
                    v: self.b.select(positive, yes.v, no.v),
                    kind: match (no.kind, yes.kind) {
                        (Kind::Exact, Kind::Exact) => Kind::Exact,
                        (Kind::Quiet, _) | (_, Kind::Quiet) => Kind::Quiet,
                        _ => Kind::Loaded,
                    },
                });
                return Number {
                    wide: self.b.select(positive, c.wide, b.wide),
                    single,
                    any_single: b.any_single && c.any_single,
                    exact_single: b.exact_single && c.exact_single,
                };
            }
            FloatOp::Reciprocal => {
                let b = self.number(from[1]);
                self.b.compute(HelperId(0), &[b.wide])
            }
            FloatOp::Root => {
                let b = self.number(from[1]);
                self.b.compute(HelperId(1), &[b.wide])
            }
        };
        if single {
            let v = self.b.cast(Cast::FToF, Type::I32, wide);
            self.single(v, false)
        } else {
            Number { wide, single: None, any_single: false, exact_single: false }
        }
    }
}

/// Registers that may be read after the region has left this way.
fn contract(liveness: Liveness, how: Leave, exotic: bool) -> u128 {
    if liveness != Liveness::Calling || exotic {
        return u128::MAX;
    }
    match how {
        Leave::Return => !DEAD_AT_RETURN,
        Leave::Call(_) => !DEAD_AT_CALL,
        _ => u128::MAX,
    }
}

/// What an instruction reads, and what it certainly writes.
fn effects(insn: Insn) -> (u128, u128) {
    let r = |i: u8| 1u128 << i;
    let get = |x: Operand| if let Operand::Reg(i) = x { r(i) } else { 0 };
    let h = |i: Half| 1u128 << (PS0 + u16::from(i));
    let both = |i: u8| h(i) | h(i + 32);
    let cr = |i: u8| 1u128 << (CR + u16::from(i));
    let one = |i: u16| 1u128 << i;
    let rec = |record: bool| if record { cr(0) } else { 0 };
    let float = |op: FloatOp, [a, b, c]: [Half; 3]| match op {
        FloatOp::Bin(Bin::FMul) => h(a) | h(c),
        FloatOp::Bin(_) => h(a) | h(b),
        FloatOp::Fused { .. } | FloatOp::Select => h(a) | h(b) | h(c),
        _ => h(b),
    };
    let string = |d: u8, bytes: u8| (0..bytes.div_ceil(4)).fold(0, |x, i| x | r((d + i) % 32));
    let up = |a: Operand, update: bool| if update { get(a) } else { 0 };
    match insn {
        Insn::Unknown | Insn::Branch { .. } | Insn::ToMsr { .. } => (u128::MAX, 0),
        Insn::Nop | Insn::Order => (0, 0),
        Insn::Sum { d, a, y, carry, out, record, .. } => {
            let flag = if carry == Carry::Flag { one(CA) } else { 0 };
            (get(a) | get(y) | flag, r(d) | rec(record) | if out || carry == Carry::Flag { one(CA) } else { 0 })
        }
        Insn::Mul { d, a, y, record, .. } => (r(a) | get(y), r(d) | rec(record)),
        Insn::Div { d, a, b, record, .. } => (r(a) | r(b), r(d) | rec(record)),
        Insn::Logic { a, s, y, record, .. } => (r(s) | get(y), r(a) | rec(record)),
        Insn::Shift { a, s, y, op, record } => {
            (r(s) | get(y), r(a) | rec(record) | if op == Bin::ShrS { one(CA) } else { 0 })
        }
        Insn::Rotate { a, s, by, insert, record, .. } => {
            (r(s) | get(by) | if insert { r(a) } else { 0 }, r(a) | rec(record))
        }
        Insn::Unary { a, s, record, .. } => (r(s), r(a) | rec(record)),
        Insn::Compare { field, a, y, .. } => (r(a) | get(y), cr(field)),
        Insn::CrLogic { d, a, b, .. } => (cr(a / 4) | cr(b / 4) | cr(d / 4), cr(d / 4)),
        Insn::CrMove { d, s } => (cr(s), cr(d)),
        Insn::FromCr { d } => (range(CR, CR + 7), r(d)),
        Insn::ToCr { s, fields } => (r(s), (0..8).filter(|f| fields >> (7 - f) & 1 != 0).fold(0, |x, f| x | cr(f))),
        Insn::FromSpecial { d, special } => (one(special), r(d)),
        Insn::ToSpecial { s, special } => (r(s), one(special)),
        Insn::FromMsr { d } => (one(MSR), r(d)),
        Insn::Load { d, a, y, update, .. } => (get(a) | get(y), r(d) | up(a, update)),
        Insn::Store { s, a, y, update, .. } => (r(s) | get(a) | get(y), up(a, update)),
        Insn::LoadAll { d, a, y } => (get(a) | get(y), range(d.into(), 31)),
        Insn::StoreAll { s, a, y } => (get(a) | get(y) | range(s.into(), 31), 0),
        Insn::LoadString { d, a, bytes } => (get(a), string(d, bytes)),
        Insn::StoreString { s, a, bytes } => (get(a) | string(s, bytes), 0),
        Insn::LoadPair { d, a, y, gqr, update, .. } => {
            (get(a) | get(y) | one(GQR + u16::from(gqr)), both(d) | up(a, update))
        }
        Insn::StorePair { s, a, y, gqr, one: single, update } => {
            (get(a) | get(y) | one(GQR + u16::from(gqr)) | if single { h(s) } else { both(s) }, up(a, update))
        }
        Insn::LoadReserved { d, a, y } => (get(a) | get(y), r(d) | one(RESERVE) | one(RESERVED)),
        Insn::StoreReserved { s, a, y } => {
            (r(s) | get(a) | get(y) | one(RESERVE) | one(RESERVED), one(RESERVE) | cr(0))
        }
        Insn::Clear { a, y } => (get(a) | get(y), 0),
        Insn::LoadFloat { d, a, y, width, update } => {
            (get(a) | get(y), up(a, update) | if width == Width::Single { both(d) } else { h(d) })
        }
        Insn::StoreFloat { s, a, y, update, .. } => (h(s) | get(a) | get(y), up(a, update)),
        Insn::Float { d, op, from, single } => (float(op, from), if single { both(d) } else { h(d) }),
        Insn::Pair { d, each } => (float(each[0].0, each[0].1) | float(each[1].0, each[1].1), both(d)),
        Insn::FloatCompare { field, a, b } => (h(a) | h(b), cr(field)),
    }
}

/// Scans up to 16 straight-line instructions from `start` with `effects()`, returning `(read_first, written_first)`.
/// Stops at a branch (recording the branch's own condition/target reads), an unknown instruction, `mtmsr`, or unfetched code.
fn scan_straight(start: u32, insn: &dyn Fn(u32) -> Option<Insn>) -> (u128, u128) {
    let (mut read, mut written) = (0u128, 0u128);
    let mut pc = start;
    for _ in 0..16 {
        let Some(i) = insn(pc) else { break };
        match i {
            Insn::Unknown => break,
            Insn::ToMsr { .. } => {
                read |= !(read | written);
                break;
            }
            Insn::Branch { to, how, bit, .. } => {
                let mut r = 0u128;
                if how & NO_COUNT == 0 {
                    r |= 1u128 << CTR;
                }
                if how & ANY == 0 {
                    r |= 1u128 << (CR + u16::from(bit / 4));
                }
                match to {
                    To::Link => r |= 1u128 << LR,
                    To::Count => r |= 1u128 << CTR,
                    To::Pc(_) => {}
                }
                read |= r & !(read | written);
                break;
            }
            _ => {
                let (r, w) = effects(i);
                let undecided = !(read | written);
                read |= r & undecided;
                written |= w & undecided & !r;
                pc = pc.wrapping_add(4);
            }
        }
    }
    (read, written)
}

struct LiveInfo {
    live: Map<Place, u128>,
    exotic: Set<u64>,
    scanned: Map<u32, (u128, u128)>,
}

/// The registers that may be read from each instruction on before something writes them, plus any call targets
/// whose functions may not follow the usual calling convention (hooked, unknown, or compiler register-save helpers),
/// and straight-line scan results for outside targets.
fn analyze_liveness(out: &Outline, insn: &dyn Fn(u32) -> Option<Insn>, liveness: Liveness) -> LiveInfo {
    let (mut live, mut exotic, mut scanned) = (Map::default(), Set::default(), Map::default());
    if liveness == Liveness::Exact {
        return LiveInfo { live, exotic, scanned };
    }
    struct LiveBlock {
        insns: Vec<(Place, u128, u128)>,
        to: Vec<(usize, u128)>,
        outside: u128,
    }
    const MAX_UPDATES: u8 = 8;
    let starts = out.starts();
    let index: Map<Place, usize> = starts.iter().enumerate().map(|(i, &p)| (p, i)).collect();
    let mut scan = |pc: u64| *scanned.entry(pc as u32).or_insert_with(|| scan_straight(pc as u32, insn));
    // Each block's instructions with their effects; where it goes on in the region; and what is read behind its other ways out.
    let mut blocks: Vec<LiveBlock> = Vec::with_capacity(starts.len());
    for &start in starts {
        let (mut at, mut all, mut to, mut outside) = (start, vec![], vec![], 0u128);
        loop {
            let after = Place { pc: (at.pc as u32).wrapping_add(4).into(), ..at };
            match insn(at.pc as u32).filter(|_| out.contains(at)) {
                None => {
                    outside |= !scan(at.pc).1;
                    break;
                }
                Some(Insn::Unknown) => {
                    outside = u128::MAX;
                    break;
                }
                Some(Insn::Branch { to: dest, link, how, bit }) => {
                    let (mut reads, mut writes) = (0, 0);
                    if how & NO_COUNT == 0 {
                        (reads, writes) = (1u128 << CTR, 1u128 << CTR);
                    }
                    if how & ANY == 0 {
                        reads |= 1u128 << (CR + u16::from(bit / 4));
                    }
                    if link {
                        writes |= 1u128 << LR;
                    }
                    // A conditional way out does not certainly write, but the link register is written either way.
                    let mut add = |place: Place, mask: u128, else_: u128| match index.get(&place) {
                        Some(&j) => to.push((j, mask)),
                        None => outside |= else_,
                    };
                    if how & ALWAYS != ALWAYS {
                        let a_written = if index.contains_key(&after) { 0 } else { scan(after.pc).1 };
                        add(after, u128::MAX, !a_written);
                    }
                    let reason = match dest {
                        _ if link => Leave::Call(after.pc),
                        To::Link => Leave::Return,
                        _ => Leave::Jump,
                    };
                    match dest {
                        To::Pc(pc) => {
                            let place = Place { pc: pc.into(), ..at };
                            let place = if link { out.callee(at, pc.into()) } else { place };
                            if index.contains_key(&place) {
                                add(place, u128::MAX, u128::MAX);
                                if link && place.copy == at.copy {
                                    let a_written = if index.contains_key(&after) { 0 } else { scan(after.pc).1 };
                                    add(after, u128::MAX, !a_written);
                                }
                            } else if !link {
                                outside |= !scan(pc.into()).1;
                            } else {
                                // Helpers of the compiler that save/restore registers get their address in r11 and keep all others.
                                let helper = |i: Insn| match i {
                                    Insn::Unknown => true,
                                    Insn::Load { a, .. }
                                    | Insn::Store { a, .. }
                                    | Insn::LoadFloat { a, .. }
                                    | Insn::StoreFloat { a, .. } => a == Operand::Reg(11),
                                    _ => false,
                                };
                                let is_exotic = insn(pc).is_none_or(helper);
                                if is_exotic {
                                    exotic.insert(pc.into());
                                    outside |= u128::MAX;
                                } else {
                                    let (t_read, t_written) = scan(pc.into());
                                    if liveness != Liveness::Calling {
                                        outside |= !t_written;
                                    } else {
                                        let undecided = !(t_read | t_written);
                                        let need_after = undecided & DEAD_AT_CALL;
                                        if need_after != 0 {
                                            let a_written =
                                                if index.contains_key(&after) { 0 } else { scan(after.pc).1 };
                                            add(after, need_after, need_after & !a_written);
                                        }
                                        outside |= t_read | (undecided & !DEAD_AT_CALL);
                                    }
                                }
                            }
                        }
                        _ => {
                            reads |= 1u128 << if dest == To::Link { LR } else { CTR };
                            if link {
                                if liveness != Liveness::Calling {
                                    outside |= u128::MAX;
                                } else {
                                    let a_written = if index.contains_key(&after) { 0 } else { scan(after.pc).1 };
                                    add(after, DEAD_AT_CALL, DEAD_AT_CALL & !a_written);
                                    outside |= !DEAD_AT_CALL;
                                }
                            } else {
                                let back = out.back(at).filter(|_| reason == Leave::Return);
                                if let Some((back, _)) = back {
                                    add(back, u128::MAX, u128::MAX);
                                }
                                if back.is_none_or(|b| !b.1) {
                                    outside |= if reason == Leave::Return && at.copy != 0 {
                                        u128::MAX
                                    } else {
                                        contract(liveness, reason, false)
                                    };
                                }
                            }
                        }
                    }
                    all.push((at, reads, writes));
                    break;
                }
                Some(i) => {
                    let (reads, writes) = effects(i);
                    all.push((at, reads, writes));
                    if let Some(&j) = index.get(&after) {
                        to.push((j, u128::MAX));
                        break;
                    }
                    at = after;
                }
            }
        }
        blocks.push(LiveBlock { insns: all, to, outside });
    }

    // Precompute each block's (gen, kill) transfer function once: f(end) = (end & !kill) | gen.
    // Visiting blocks in reverse forward order (postorder) settles acyclic graphs in one pass and loops in two;
    // capping updates per block at `MAX_UPDATES` saturates to all-live so compile time is strictly linear in CFG size.
    let transfer: Vec<(u128, u128)> = blocks
        .iter()
        .map(|b| {
            b.insns.iter().rev().fold((0u128, 0u128), |(gen_bits, kill_bits), &(_, reads, writes)| {
                ((gen_bits & !writes) | reads, kill_bits | writes)
            })
        })
        .collect();
    let mut begin = vec![0u128; blocks.len()];
    let mut updates = vec![0u8; blocks.len()];
    let mut preds = vec![vec![]; blocks.len()];
    blocks.iter().enumerate().for_each(|(i, b)| b.to.iter().for_each(|&(j, _)| preds[j].push(i)));
    let (mut work, mut waits): (Vec<usize>, _) = ((0..blocks.len()).collect(), vec![true; blocks.len()]);
    while let Some(i) = work.pop() {
        waits[i] = false;
        let new = if updates[i] >= MAX_UPDATES {
            u128::MAX
        } else {
            let end = blocks[i].to.iter().fold(blocks[i].outside, |x, &(j, mask)| x | (begin[j] & mask));
            let (gen_bits, kill_bits) = transfer[i];
            (end & !kill_bits) | gen_bits
        };
        if new != begin[i] {
            updates[i] = updates[i].saturating_add(1);
            begin[i] = if updates[i] >= MAX_UPDATES { u128::MAX } else { new };
            for &p in &preds[i] {
                if !std::mem::replace(&mut waits[p], true) {
                    work.push(p);
                }
            }
        }
    }
    for (i, b) in blocks.iter().enumerate() {
        let saturated = updates[i] >= MAX_UPDATES;
        let mut x =
            if saturated { u128::MAX } else { b.to.iter().fold(b.outside, |x, &(j, mask)| x | (begin[j] & mask)) };
        for &(at, reads, writes) in b.insns.iter().rev() {
            x = if saturated { u128::MAX } else { (x & !writes) | reads };
            live.insert(at, x);
        }
    }
    for (i, at) in starts.iter().enumerate() {
        live.insert(*at, begin[i]);
    }
    LiveInfo { live, exotic, scanned }
}

/// For each block of `out`, which floating-point halves are guaranteed to hold a widened single-precision number
/// (`any_single`) and which of those came from arithmetic (`exact_single`, never a signaling NaN).
fn single_flow(
    out: &Outline,
    insn: &dyn Fn(u32) -> Option<Insn>,
    known: &dyn Fn(u8, bool) -> Option<Format>,
) -> Vec<(u64, u64)> {
    const MAX_ITERS: usize = 6;
    let starts = out.starts();
    let index: Map<Place, usize> = starts.iter().enumerate().map(|(i, &p)| (p, i)).collect();
    let mut blocks: Vec<(Vec<Insn>, Vec<usize>)> = Vec::with_capacity(starts.len());
    for &start in starts {
        let mut at = start;
        let (mut ops, mut succs) = (vec![], vec![]);
        loop {
            match insn(at.pc as u32).filter(|_| out.contains(at)) {
                None | Some(Insn::Unknown) => break,
                Some(Insn::Branch { to, link, how, .. }) => {
                    let after = Place { pc: (at.pc as u32).wrapping_add(4).into(), ..at };
                    let mut add = |dest: Place| {
                        if let Some(&j) = index.get(&dest) {
                            succs.push(j);
                        }
                    };
                    if how & ALWAYS != ALWAYS {
                        add(after);
                    }
                    match to {
                        To::Pc(dest) => {
                            let dest = dest.into();
                            let dest = if link { out.callee(at, dest) } else { Place { pc: dest, ..at } };
                            add(dest);
                        }
                        To::Link if !link => {
                            if let Some((back, _)) = out.back(at) {
                                add(back);
                            }
                        }
                        _ => {}
                    }
                    break;
                }
                Some(i) => {
                    if matches!(
                        i,
                        Insn::LoadPair { .. } | Insn::LoadFloat { .. } | Insn::Float { .. } | Insn::Pair { .. }
                    ) {
                        ops.push(i);
                    }
                    let to = Place { pc: (at.pc as u32).wrapping_add(4).into(), ..at };
                    if let Some(&j) = index.get(&to) {
                        succs.push(j);
                        break;
                    }
                    at = to;
                }
            }
        }
        blocks.push((ops, succs));
    }

    let entries = out.entries();
    let mut state: Vec<Option<(u64, u64)>> =
        starts.iter().map(|p| (p.copy == 0 && entries.contains(&p.pc)).then_some((0, 0))).collect();
    for _ in 0..MAX_ITERS {
        let mut changed = false;
        for (bi, (ops, succs)) in blocks.iter().enumerate() {
            let Some((mut any, mut exact)) = state[bi] else { continue };
            for &op in ops {
                step_single(op, known, &mut any, &mut exact);
            }
            for &s in succs {
                let next = match state[s] {
                    Some((a, e)) => (a & any, e & exact),
                    None => (any, exact),
                };
                if state[s] != Some(next) {
                    state[s] = Some(next);
                    changed = true;
                }
            }
        }
        if !changed {
            return state.into_iter().map(|s| s.unwrap_or((0, 0))).collect();
        }
    }
    vec![(0, 0); starts.len()]
}

fn float_single(op: FloatOp, from: [Half; 3], single: bool, any: u64, exact: u64) -> (bool, bool) {
    match op {
        FloatOp::Move | FloatOp::Neg | FloatOp::Abs | FloatOp::NegAbs => {
            (any >> from[1] & 1 != 0, exact >> from[1] & 1 != 0)
        }
        FloatOp::Select => ((any >> from[1] & any >> from[2]) & 1 != 0, (exact >> from[1] & exact >> from[2]) & 1 != 0),
        FloatOp::Round if !single => {
            let e = exact >> from[1] & 1 != 0;
            (e, e)
        }
        _ => (single, single),
    }
}

fn set_bit(mask: &mut u64, i: Half, on: bool) {
    let bit = 1u64 << i;
    if on {
        *mask |= bit;
    } else {
        *mask &= !bit;
    }
}

fn step_single(op: Insn, known: &dyn Fn(u8, bool) -> Option<Format>, any: &mut u64, exact: &mut u64) {
    match op {
        Insn::LoadPair { d, gqr, one, .. } => {
            let is_exact = known(gqr, false).is_some_and(|f| f.kind != 0);
            set_bit(any, d, true);
            set_bit(exact, d, is_exact);
            set_bit(any, d + 32, true);
            set_bit(exact, d + 32, one || is_exact);
        }
        Insn::LoadFloat { d, width, .. } => {
            if width == Width::Single {
                set_bit(any, d, true);
                set_bit(exact, d, false);
                set_bit(any, d + 32, true);
                set_bit(exact, d + 32, false);
            } else {
                set_bit(any, d, false);
                set_bit(exact, d, false);
            }
        }
        Insn::Float { d, op, from, single } => {
            let (a, e) = float_single(op, from, single, *any, *exact);
            set_bit(any, d, a);
            set_bit(exact, d, e);
            if single {
                set_bit(any, d + 32, a);
                set_bit(exact, d + 32, e);
            }
        }
        Insn::Pair { d, each } => {
            let [(a0, e0), (a1, e1)] = each.map(|(op, from)| float_single(op, from, op.rounds(), *any, *exact));
            set_bit(any, d, a0);
            set_bit(exact, d, e0);
            set_bit(any, d + 32, a1);
            set_bit(exact, d + 32, e1);
        }
        _ => {}
    }
}

const WORD: Access = Access { space: MEMORY, bytes: 4, big: true, signed: false };
