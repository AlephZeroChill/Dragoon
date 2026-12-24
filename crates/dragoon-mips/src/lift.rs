use crate::{FCR31, FLOATS, FPR, HI, INTERPRET, LO, RDRAM};
use dragoon_ir::guest::Reg;
use dragoon_ir::hash::Map;
use dragoon_ir::ir::*;
use dragoon_ir::{Around, Builder, Function, Guest, Next, Outline, Place, Shape};
use std::cell::RefCell;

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
            // The usual way to write a jump that is relative.
            4 | 20 if self.rs() == self.rt() => Flow::Jump { to: near, link: false },
            4 => branch(Test::Eq, false, false),
            5 => branch(Test::Ne, false, false),
            6 => branch(Test::Lez, false, false),
            7 => branch(Test::Gtz, false, false),
            20 => branch(Test::Eq, true, false),
            21 => branch(Test::Ne, true, false),
            22 => branch(Test::Lez, true, false),
            23 => branch(Test::Gtz, true, false),
            // bc1f, bc1t, bc1fl, bc1tl
            17 if self.rs() == 8 && self.rt() < 4 => branch(Test::Flag(self.rt() & 1 != 0), self.rt() & 2 != 0, false),
            _ => Flow::Next,
        }
    }

    /// Whether it needs the floating-point unit.
    fn floats(self) -> bool {
        matches!(self.op(), 17 | 49 | 53 | 57 | 61)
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
            // cache: these write lines of the data cache back or drop them. Others change registers or code
            47 => matches!(self.rt(), 0x01 | 0x11 | 0x15 | 0x19),
            49 | 53 | 57 | 61 => true,
            17 => match self.rs() {
                0 | 1 | 4 | 5 => true,
                2 | 6 => self.rd() == 31,
                // Odd registers are the upper halves of even ones, so arithmetic on them makes no sense.
                fmt @ 16..=21 if (self.rt() | self.rd() | self.sa() as u16) & 1 == 0 => matches!(
                    (fmt, self.funct()),
                    (16 | 17, 0..=15 | 36 | 37 | 48..=63) | (16, 33) | (17, 32) | (20 | 21, 32 | 33)
                ),
                _ => false,
            },
            _ => false,
        }
    }

    /// The general-purpose register it writes, for one that is [`Self::known`] and not a branch. 0 if there is none.
    fn writes(self) -> u16 {
        match self.op() {
            0 => self.rd(),
            8..=15 | 24..=27 | 32..=39 | 55 => self.rt(),
            17 if self.rs() < 3 => self.rt(),
            _ => 0,
        }
    }

    /// Whether it may leave the region.
    fn exits(self) -> bool {
        match self.op() {
            0 => matches!(self.funct(), 32 | 34 | 44 | 46),
            8 | 24 | 32.. => true,
            // ctc1, cvt.w, cvt.l
            17 => self.rs() == 6 || matches!((self.rs(), self.funct()), (16 | 17, 36 | 37)),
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
    /// The floating-point condition.
    Flag(bool),
}

enum Flow {
    Next,
    Branch { cond: Test, to: u64, likely: bool, link: bool },
    Jump { to: u64, link: bool },
    Register { link: Option<u16> },
}

/// Decodes the code at `pc`. `fetch` gives the instruction at an address, or nothing if it must not be compiled. `floats`
/// says whether [`FLOATS`] holds. If not, the emulator runs the floating-point instructions. `around` is for
/// [`Outline::new`].
pub fn lift(
    g: &Guest,
    fetch: &dyn Fn(u64) -> Option<u32>,
    around: &Around,
    floats: bool,
    pc: u64,
    shape: Shape,
) -> Function {
    let words = RefCell::new(Map::default());
    let word = |pc| {
        *words.borrow_mut().entry(pc).or_insert_with(|| {
            let w = Word(fetch(pc)?);
            // Any instruction that is not known will do.
            Some(if w.floats() && !floats { Word(16 << 26) } else { w })
        })
    };
    // A branch can only be compiled together with an ordinary delay slot. The two count as one instruction.
    let slot = |pc: u64| word(pc.wrapping_add(4)).filter(|s| matches!(s.flow(0), Flow::Next) && s.known());
    let next = |pc: u64| {
        let w = word(pc)?;
        let after = pc.wrapping_add(8);
        let none = Next { slot: Some(pc.wrapping_add(4)), ..Next::default() };
        Some(match (w.flow(pc), slot(pc)) {
            (Flow::Next, _) if w.known() => {
                Next { plain: none.slot, slot: None, relinks: w.writes() == 31, ..Next::default() }
            }
            // Nothing comes back from an `eret`.
            (Flow::Next, _) => Next { back: none.slot.filter(|_| w.0 != ERET), ..Next::default() },
            (_, None) => Next::default(),
            (flow, Some(slot)) => {
                let none = Next { relinks: slot.writes() == 31, ..none };
                match flow {
                    Flow::Branch { to, link, .. } => {
                        Next { jumps: [Some(after), Some(to)], relinks: link || none.relinks, ..none }
                    }
                    Flow::Jump { to, link: false } => Next { jumps: [Some(to), None], ..none },
                    Flow::Jump { to, link: true } => Next { call: Some(to), back: Some(after), ..none },
                    Flow::Register { link: None } => Next { returns: w.rs() == 31, ..none },
                    Flow::Register { link: Some(_) } | Flow::Next => Next { back: Some(after), ..none },
                }
            }
        })
    };
    let out = Outline::new(shape, pc, &next, around);

    let mut b = Builder::new(g, pc);
    let floats = |at: u64| word(at).is_some_and(Word::floats);
    if out.instructions().any(|at| floats(at.pc) || next(at.pc).is_some_and(|n| n.slot.is_some_and(floats))) {
        b.assume(Type::I32, FLOATS, 1);
    }
    let blocks = out.blocks(&mut b);
    let mut l = Lift { b, blocks, flag: None, later: Map::default(), at: out.starts()[0], out: &out };
    for &start in out.starts() {
        if let Some(&block) = l.blocks.get(&start) {
            l.b.switch(block);
        }
        l.at = start;
        l.flag = l.later.remove(&start);
        loop {
            let pc = l.at.pc;
            l.b.at(pc);
            let Some(w) = word(pc).filter(|_| out.contains(l.at)) else {
                l.b.leave(Leave::Jump);
                break;
            };
            match (w.flow(pc), slot(pc)) {
                (Flow::Next, _) if w.known() => {
                    l.plain(w);
                    l.b.cycles(1);
                    let to = Place { pc: pc.wrapping_add(4), ..l.at };
                    if l.blocks.contains_key(&to) {
                        l.go(to, Leave::Jump);
                        break;
                    }
                    l.at = to;
                }
                (Flow::Next, _) | (_, None) => {
                    l.b.leave(Leave::Stop(INTERPRET));
                    break;
                }
                (flow, Some(slot)) => {
                    l.branch(w, flow, slot);
                    break;
                }
            }
        }
    }
    l.b.finish()
}

struct Lift<'g> {
    b: Builder<'g>,
    out: &'g Outline,
    blocks: Map<Place, Block>,
    /// The instruction being decoded.
    at: Place,
    /// The floating-point condition, if this block set it.
    flag: Option<Value>,
    /// The same for blocks that only one edge goes to.
    later: Map<Place, Value>,
}

/// Returns from an exception.
const ERET: u32 = 0x4200_0018;
/// The bit of FCR31 that comparisons set.
const FLAG: u32 = 23;
/// The bit of FCR31 that makes tiny results zero, unless rounding goes up or down (modes 2 and 3). Then they become the
/// smallest normal number.
const FLUSH: u64 = 24;
/// The bits of FCR31 that raise an exception if they are written together with others.
const CAUSES: u64 = 0x3f000;
/// The bits of FCR31 that can be written.
const WRITABLE: u64 = 0x183_ffff;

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

    /// Continues at `to`, in the region or not, after the instruction decoded now.
    fn go(&mut self, to: Place, how: Leave) {
        self.b.at(to.pc);
        match self.blocks.get(&to) {
            Some(&block) => {
                if let (Some(flag), true) = (self.flag, self.out.single(to)) {
                    self.later.insert(to, flag);
                }
                self.out.go(&mut self.b, self.at, to, block)
            }
            None => self.b.leave(how),
        }
    }

    /// As [`Self::go`] after a branch. The guest polls after every branch, taken or not.
    fn go_polled(&mut self, to: Place, how: Leave) {
        self.b.at(to.pc);
        self.b.poll();
        self.go(to, how);
    }

    fn slot(&mut self, slot: Word, next: Pc) {
        self.b.at_delayed(self.at.pc.wrapping_add(4), next);
        self.plain(slot);
        self.b.cycles(1);
    }

    fn branch(&mut self, w: Word, flow: Flow, slot: Word) {
        let at = self.at;
        let after = at.pc.wrapping_add(8);
        match flow {
            Flow::Next => unreachable!(),
            Flow::Jump { to, link } => {
                if link {
                    let v = self.b.iconst(Type::I64, after);
                    self.set(31, v);
                }
                self.b.cycles(1);
                self.slot(slot, Pc::Const(to));
                if link {
                    self.go_polled(self.out.callee(at, to), Leave::Call(after));
                } else {
                    self.go_polled(Place { pc: to, ..at }, Leave::Jump);
                }
            }
            Flow::Register { link } => {
                let to = self.get(w.rs());
                if let Some(link) = link {
                    let v = self.b.iconst(Type::I64, after);
                    self.set(link, v);
                }
                self.b.cycles(1);
                self.slot(slot, Pc::Value(to));
                let how = match link {
                    Some(_) => Leave::Call(after),
                    None if w.rs() == 31 => Leave::Return,
                    None => Leave::Jump,
                };
                if let (Leave::Return, Some((back, sure))) = (how, self.out.back(at)) {
                    if sure {
                        return self.go_polled(back, how);
                    }
                    let same = self.b.iconst(Type::I64, back.pc);
                    let same = self.b.cmp(Cmp::Eq, to, same);
                    let (yes, no) = (self.b.block(), self.b.block());
                    self.out.split(&mut self.b, [yes, no]);
                    self.b.branch(same, yes, no);
                    self.b.switch(yes);
                    let flag = self.flag;
                    self.go_polled(back, how);
                    self.b.switch(no);
                    self.flag = flag;
                }
                self.b.poll_at(to);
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
                    Test::Flag(set) => (if set { Cmp::Ne } else { Cmp::Eq }, false),
                };
                let (x, y) = match cond {
                    Test::Eq | Test::Ne => (self.get(w.rs()), self.get(w.rt())),
                    Test::Flag(_) => {
                        let x = match self.flag {
                            Some(flag) => self.b.cast(Cast::ZExt, Type::I32, flag),
                            None => {
                                let x = self.b.read(Reg(FCR31));
                                self.b.bin_imm(Bin::And, x, 1 << FLAG)
                            }
                        };
                        (x, self.b.iconst(Type::I32, 0))
                    }
                    _ => (self.get(w.rs()), self.b.iconst(Type::I64, 0)),
                };
                let cond = if flip { self.b.cmp(cmp, y, x) } else { self.b.cmp(cmp, x, y) };
                if link {
                    let v = self.b.iconst(Type::I64, after);
                    self.set(31, v);
                }
                self.b.cycles(1);
                // A slot that cannot leave runs before the branch. Otherwise each side needs its own.
                let shared = !likely && !slot.exits();
                if shared {
                    self.slot(slot, Pc::Const(after));
                }
                let (yes, no) = (self.b.block(), self.b.block());
                self.out.split(&mut self.b, [yes, no]);
                self.b.branch(cond, yes, no);
                let flag = self.flag;
                for (block, next, runs) in [(yes, to, true), (no, after, !likely)] {
                    self.b.switch(block);
                    self.flag = flag;
                    if runs && !shared {
                        self.slot(slot, Pc::Const(next));
                    }
                    self.go_polled(Place { pc: next, ..at }, Leave::Jump);
                }
            }
        }
    }

    fn single(&mut self, r: u16) -> Value {
        self.b.read(Reg(FPR + r))
    }

    /// The upper half becomes zero.
    fn set_single(&mut self, r: u16, v: Value) {
        self.b.write(Reg(FPR + r), v);
        let zero = self.b.iconst(Type::I32, 0);
        self.b.write(Reg(FPR + r + 1), zero);
    }

    fn double(&mut self, r: u16) -> Value {
        let [low, high] = [r & !1, r | 1].map(|r| {
            let v = self.single(r);
            self.b.cast(Cast::ZExt, Type::I64, v)
        });
        let high = self.b.bin_imm(Bin::Shl, high, 32);
        self.b.bin(Bin::Or, low, high)
    }

    fn set_double(&mut self, r: u16, v: Value) {
        let low = self.b.cast(Cast::Trunc, Type::I32, v);
        self.b.write(Reg(FPR + (r & !1)), low);
        let high = self.b.bin_imm(Bin::ShrU, v, 32);
        let high = self.b.cast(Cast::Trunc, Type::I32, high);
        self.b.write(Reg(FPR + (r | 1)), high);
    }

    /// Floating-point instructions other than loads, stores and branches.
    fn cop1(&mut self, w: Word) {
        let (rt, ft, fs, fd) = (w.rt(), w.rt(), w.rd(), w.sa() as u16);
        let wide = match w.rs() {
            // mfc1, dmfc1, cfc1, mtc1, dmtc1, ctc1
            0 => {
                let v = self.single(fs);
                return self.set32(rt, v);
            }
            1 => {
                let v = self.double(fs);
                return self.set(rt, v);
            }
            2 => {
                let v = self.b.read(Reg(FCR31));
                return self.set32(rt, v);
            }
            4 => {
                let v = self.get32(rt);
                return self.b.write(Reg(FPR + fs), v);
            }
            5 => {
                let v = self.get(rt);
                return self.set_double(fs, v);
            }
            6 => {
                let v = self.get32(rt);
                // The emulator does those that may raise an exception, and those that change what becomes of tiny
                // numbers: it tells the processor.
                let causes = self.b.bin_imm(Bin::And, v, CAUSES);
                let old = self.b.read(Reg(FCR31));
                let [new, old] = [v, old].map(|x| {
                    // The bit itself, and the upper bit of the rounding mode if it is set.
                    let up = self.b.bin_imm(Bin::ShrU, x, FLUSH - 1);
                    let up = self.b.bin_imm(Bin::And, up, 2);
                    let which = self.b.bin_imm(Bin::Or, up, 1 << FLUSH);
                    self.b.bin(Bin::And, x, which)
                });
                let change = self.b.bin(Bin::Xor, new, old);
                let special = self.b.bin(Bin::Or, causes, change);
                self.leave_unless_zero(special);
                let v = self.b.bin_imm(Bin::And, v, WRITABLE);
                self.flag = None;
                return self.b.write(Reg(FCR31), v);
            }
            fmt => fmt & 1 != 0,
        };
        let operand = |l: &mut Self, r| if wide { l.double(r) } else { l.single(r) };
        let a = operand(self, fs);
        let v = match w.funct() {
            // cvt.s, cvt.d
            f @ (32 | 33) => {
                let op = if w.rs() < 18 { Cast::FToF } else { Cast::SToF };
                let v = self.b.cast(op, if f == 32 { Type::I32 } else { Type::I64 }, a);
                return if f == 32 { self.set_single(fd, v) } else { self.set_double(fd, v) };
            }
            f @ 0..=3 => {
                let b = operand(self, ft);
                self.b.bin([Bin::FAdd, Bin::FSub, Bin::FMul, Bin::FDiv][f as usize], a, b)
            }
            4 => self.b.un(Un::FSqrt, a),
            // abs, mov, neg
            f @ (5..=7) => {
                let sign = 1 << (if wide { 63 } else { 31 });
                match f {
                    5 => self.b.bin_imm(Bin::And, a, sign - 1),
                    7 => self.b.bin_imm(Bin::Xor, a, sign),
                    // A move copies both halves, whatever its format.
                    _ => {
                        let high = self.single(fs + 1);
                        let low = self.single(fs);
                        self.b.write(Reg(FPR + fd), low);
                        return self.b.write(Reg(FPR + fd + 1), high);
                    }
                }
            }
            // round, trunc, ceil, floor, cvt: to 64 bits, then to 32
            f @ (8..=15 | 36 | 37) => {
                let mode = if f < 16 {
                    f.into()
                } else {
                    let v = self.b.read(Reg(FCR31));
                    let mode = self.b.bin_imm(Bin::And, v, 3);
                    // Games set the mode just before. If that is not in sight, only the usual one is compiled.
                    self.b.constant(mode).unwrap_or_else(|| {
                        self.leave_unless_zero(mode);
                        0
                    })
                };
                let v = self.b.un([Un::FNearest, Un::FTrunc, Un::FCeil, Un::FFloor][mode as usize & 3], a);
                let v = self.b.cast(Cast::FToS, Type::I64, v);
                if matches!(f, 8..=11 | 37) {
                    return self.set_double(fd, v);
                }
                let v = self.b.cast(Cast::Trunc, Type::I32, v);
                return self.set_single(fd, v);
            }
            // c.*: any of unordered, equal and less
            f => {
                let b = operand(self, ft);
                let main = match f & 6 {
                    0 => None,
                    2 => Some(self.b.cmp(Cmp::FEq, a, b)),
                    4 => Some(self.b.cmp(Cmp::FLt, a, b)),
                    _ => Some(self.b.cmp(Cmp::FLe, a, b)),
                };
                let unordered = (f & 1 != 0).then(|| self.b.cmp(Cmp::FUn, a, b));
                let c = match (main, unordered) {
                    (Some(x), Some(y)) => self.b.bin(Bin::Or, x, y),
                    (Some(x), None) | (None, Some(x)) => x,
                    (None, None) => self.b.iconst(Type::I1, 0),
                };
                self.flag = Some(c);
                let old = self.b.read(Reg(FCR31));
                let old = self.b.bin_imm(Bin::And, old, !(1 << FLAG));
                let bit = self.b.cast(Cast::ZExt, Type::I32, c);
                let bit = self.b.bin_imm(Bin::Shl, bit, FLAG.into());
                let v = self.b.bin(Bin::Or, old, bit);
                return self.b.write(Reg(FCR31), v);
            }
        };
        if wide { self.set_double(fd, v) } else { self.set_single(fd, v) }
    }

    /// Leaves so that the emulator runs this instruction, unless `v` is 0.
    fn leave_unless_zero(&mut self, v: Value) {
        let zero = self.b.iconst(Type::I32, 0);
        let ok = self.b.cmp(Cmp::Eq, v, zero);
        self.b.guard(ok);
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
            17 => self.cop1(w),
            // cache: compiled code has none. But a mapped address may fault
            47 => {
                let a = self.get(rs);
                let a = self.b.bin_imm(Bin::Add, a, imm);
                let top = self.b.bin_imm(Bin::ShrU, a, 30);
                let unmapped = self.b.iconst(Type::I64, 0xffff_ffff_8000_0000 >> 30);
                let ok = self.b.cmp(Cmp::Eq, top, unmapped);
                self.b.guard(ok);
            }
            // lwc1, ldc1, swc1, sdc1
            49 | 57 => {
                let a = self.get(rs);
                if w.op() == 49 {
                    let v = self.b.load(Self::mem(4, false), Type::I32, a, w.imm());
                    self.b.write(Reg(FPR + rt), v);
                } else {
                    let v = self.single(rt);
                    self.b.store(Self::mem(4, false), a, w.imm(), v);
                }
            }
            53 | 61 => {
                let a = self.get(rs);
                if w.op() == 53 {
                    let v = self.b.load(Self::mem(8, false), Type::I64, a, w.imm());
                    self.set_double(rt, v);
                } else {
                    let v = self.double(rt);
                    self.b.store(Self::mem(8, false), a, w.imm(), v);
                }
            }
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
                let (a, b) = if w.funct() == 24 {
                    // The hardware takes all of the first number and 35 bits of the second. That only matters if they are not
                    // sign-extended, which the manual forbids.
                    let (a, b) = (self.get(rs), self.get(rt));
                    let b = self.b.bin_imm(Bin::Shl, b, 29);
                    (a, self.b.bin_imm(Bin::ShrS, b, 29))
                } else {
                    let (a, b) = (self.get32(rs), self.get32(rt));
                    (self.b.cast(Cast::ZExt, Type::I64, a), self.b.cast(Cast::ZExt, Type::I64, b))
                };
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
