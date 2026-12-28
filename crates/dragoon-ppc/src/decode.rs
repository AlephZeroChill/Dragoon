//! Instruction words to instructions, with similar ones brought together.

use crate::{CTR, GQR, LR};
use dragoon_ir::ir::{Bin, Un};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Operand {
    Reg(u8),
    Imm(u32),
}
use Operand::*;

/// What a sum starts with.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Carry {
    Zero,
    One,
    /// The carry bit.
    Flag,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum FloatOp {
    /// `a op b`, or `a * c`.
    Bin(Bin),
    /// `a * c + b`, or minus it, maybe negated.
    Fused {
        sub: bool,
        negate: bool,
    },
    /// The rest have one operand, `b`, except for the selection.
    Round,
    ToInt {
        nearest: bool,
    },
    Move,
    Neg,
    Abs,
    NegAbs,
    /// `c` if `a` is at least 0, else `b`.
    Select,
    /// About `1 / b`, and about `1 / sqrt(b)`. The emulator knows exactly what the hardware gives.
    Reciprocal,
    Root,
}

impl FloatOp {
    /// Whether a paired instruction rounds the result. The others copy all bits, whatever they are.
    pub fn rounds(self) -> bool {
        !matches!(self, FloatOp::Move | FloatOp::Neg | FloatOp::Abs | FloatOp::NegAbs | FloatOp::Select)
    }
}

/// Half of a floating-point register: the number of the register, and 32 more for the second half.
pub(crate) type Half = u8;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Width {
    Single,
    Double,
    /// The lower half as it is.
    Word,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum To {
    Pc(u32),
    Link,
    Count,
}

/// `record` means that field 0 of the condition register says how the result compares with 0.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Insn {
    /// Left to the emulator.
    Unknown,
    /// Only matters to caches.
    Nop,
    /// Orders accesses for other processors.
    Order,
    /// `d = a + y + carry`, with all bits of `a` inverted first if `invert`. `out`: sets the carry bit.
    Sum {
        d: u8,
        a: Operand,
        invert: bool,
        y: Operand,
        carry: Carry,
        out: bool,
        record: bool,
    },
    Mul {
        d: u8,
        a: u8,
        y: Operand,
        op: Bin,
        record: bool,
    },
    Div {
        d: u8,
        a: u8,
        b: u8,
        signed: bool,
        record: bool,
    },
    /// `a = s op y`, with `y` inverted first or the result afterwards.
    Logic {
        a: u8,
        s: u8,
        y: Operand,
        op: Bin,
        not_y: bool,
        not: bool,
        record: bool,
    },
    /// Amounts of 32 and more shift everything out. To the right with a sign, it sets the carry bit.
    Shift {
        a: u8,
        s: u8,
        y: Operand,
        op: Bin,
        record: bool,
    },
    /// To the left, then only the bits in the mask. The others are 0, or stay if `insert`.
    Rotate {
        a: u8,
        s: u8,
        by: Operand,
        mask: u32,
        insert: bool,
        record: bool,
    },
    Unary {
        a: u8,
        s: u8,
        op: Un,
        record: bool,
    },
    Compare {
        field: u8,
        a: u8,
        y: Operand,
        signed: bool,
    },
    /// Bits of the condition register.
    CrLogic {
        d: u8,
        a: u8,
        b: u8,
        op: Bin,
        not_b: bool,
        not: bool,
    },
    CrMove {
        d: u8,
        s: u8,
    },
    FromCr {
        d: u8,
    },
    ToCr {
        s: u8,
        fields: u8,
    },
    /// `special` is the register's index in the guest.
    FromSpecial {
        d: u8,
        special: u16,
    },
    ToSpecial {
        s: u8,
        special: u16,
    },
    /// Reads the machine state register (`mfmsr`).
    FromMsr {
        d: u8,
    },
    /// Writes the machine state register (`mtmsr`).
    ToMsr {
        s: u8,
    },
    /// Memory accesses are at `a + y`. `update`: that is `a` afterwards.
    Load {
        d: u8,
        a: Operand,
        y: Operand,
        bytes: u8,
        signed: bool,
        big: bool,
        update: bool,
    },
    Store {
        s: u8,
        a: Operand,
        y: Operand,
        bytes: u8,
        big: bool,
        update: bool,
    },
    /// All registers from this one on.
    LoadAll {
        d: u8,
        a: Operand,
        y: Operand,
    },
    StoreAll {
        s: u8,
        a: Operand,
        y: Operand,
    },
    LoadFloat {
        d: u8,
        a: Operand,
        y: Operand,
        width: Width,
        update: bool,
    },
    StoreFloat {
        s: u8,
        a: Operand,
        y: Operand,
        width: Width,
        update: bool,
    },
    /// So many bytes to or from registers from this one on, four each.
    LoadString {
        d: u8,
        a: Operand,
        bytes: u8,
    },
    StoreString {
        s: u8,
        a: Operand,
        bytes: u8,
    },
    /// Two numbers next to each other in the format that a quantization register says, or only `one`.
    LoadPair {
        d: u8,
        a: Operand,
        y: Operand,
        gqr: u8,
        one: bool,
        update: bool,
    },
    StorePair {
        s: u8,
        a: Operand,
        y: Operand,
        gqr: u8,
        one: bool,
        update: bool,
    },
    /// Loads a word, and stores it if nobody else has changed it since.
    LoadReserved {
        d: u8,
        a: Operand,
        y: Operand,
    },
    StoreReserved {
        s: u8,
        a: Operand,
        y: Operand,
    },
    /// Clears the 32 bytes that the address is in.
    Clear {
        a: Operand,
        y: Operand,
    },
    /// The operands are `a`, `b` and `c`. A `single` result goes to both halves, any other only to the first.
    Float {
        d: u8,
        op: FloatOp,
        from: [Half; 3],
        single: bool,
    },
    /// What each half of `d` gets.
    Pair {
        d: u8,
        each: [(FloatOp, [Half; 3]); 2],
    },
    FloatCompare {
        field: u8,
        a: Half,
        b: Half,
    },
    /// `how` and `bit` are the instruction's BO and BI.
    Branch {
        to: To,
        link: bool,
        how: u8,
        bit: u8,
    },
}

/// The bits from `first` to `last`, counted from the highest. They may go round.
fn mask(first: u32, last: u32) -> u32 {
    let (from, to) = (u32::MAX >> first, u32::MAX << (31 - last));
    if first <= last { from & to } else { from | to }
}

/// The instruction `w` at `pc`.
pub(crate) fn decode(w: u32, pc: u32) -> Insn {
    use Insn::*;
    let field = |shift: u32| (w >> shift & 31) as u8;
    let (d, a, b, c, record) = (field(21), field(16), field(11), field(6), w & 1 != 0);
    let (signed, unsigned) = (Imm(w as i16 as u32), Imm(w & 0xffff));
    let high = Imm(w << 16);
    // Register 0 as a base means the number 0.
    let base = if a == 0 { Imm(0) } else { Reg(a) };
    let sum = |a, y| Sum { d, a, invert: false, y, carry: Carry::Zero, out: false, record: false };
    let logic = |op, y, record| Logic { a, s: d, y, op, not_y: false, not: false, record };
    let branch = |to| Branch { to, link: w & 1 != 0, how: d, bit: a };
    let near = |offset: i32| To::Pc(if w & 2 != 0 { offset as u32 } else { pc.wrapping_add(offset as u32) });
    match w >> 26 {
        4 if !record => paired(w),
        7 => Mul { d, a, y: signed, op: Bin::Mul, record: false },
        8 => Sum { d, a: Reg(a), invert: true, y: signed, carry: Carry::One, out: true, record: false },
        // The lowest bit would ask for 64-bit operands.
        10 | 11 if d & 1 == 0 => {
            let with_sign = w >> 26 == 11;
            Compare { field: d >> 2, a, y: if with_sign { signed } else { unsigned }, signed: with_sign }
        }
        op @ (12 | 13) => {
            Sum { d, a: Reg(a), invert: false, y: signed, carry: Carry::Zero, out: true, record: op == 13 }
        }
        14 => sum(base, signed),
        15 => sum(base, high),
        16 => branch(near(i32::from(w as i16) & !3)),
        18 => Branch { to: near((w << 6) as i32 >> 6 & !3), link: w & 1 != 0, how: 20, bit: 0 },
        19 => special(w, branch),
        20 | 21 => {
            Rotate { a, s: d, by: Imm(b.into()), mask: mask(c.into(), w >> 1 & 31), insert: w >> 26 == 20, record }
        }
        23 => Rotate { a, s: d, by: Reg(b), mask: mask(c.into(), w >> 1 & 31), insert: false, record },
        24 => logic(Bin::Or, unsigned, false),
        25 => logic(Bin::Or, high, false),
        26 => logic(Bin::Xor, unsigned, false),
        27 => logic(Bin::Xor, high, false),
        28 => logic(Bin::And, unsigned, true),
        29 => logic(Bin::And, high, true),
        31 => registers(w),
        // Loads and stores: every second one updates its base register.
        op @ 32..=45 => access(d, a, signed, (op - 32) >> 1, op & 1 != 0),
        46 if a == 0 || a < d => LoadAll { d, a: base, y: signed },
        47 => StoreAll { s: d, a: base, y: signed },
        op @ 48..=55 => float_access(d, a, signed, (op - 48) >> 1, op & 1 != 0),
        op @ (56 | 57 | 60 | 61) => {
            let offset = Imm(((w << 20) as i32 >> 20) as u32);
            pair_access(d, a, offset, (w >> 15 & 1 != 0, w >> 12 & 7), op >= 60, op & 1 != 0)
        }
        op @ (59 | 63) if !record => arithmetic(w, op == 59),
        _ => Unknown,
    }
}

/// Branches to registers, and the condition register's own arithmetic.
fn special(w: u32, branch: impl Fn(To) -> Insn) -> Insn {
    use Insn::*;
    let field = |shift: u32| (w >> shift & 31) as u8;
    let (d, a, b) = (field(21), field(16), field(11));
    let logic = |op, not_b, not| CrLogic { d, a, b, op, not_b, not };
    match w >> 1 & 0x3ff {
        0 => CrMove { d: d >> 2, s: a >> 2 },
        16 => branch(To::Link),
        33 => logic(Bin::Or, false, true),
        129 => logic(Bin::And, true, false),
        // isync, which keeps what follows behind a load that a branch has looked at.
        150 => Order,
        193 => logic(Bin::Xor, false, false),
        225 => logic(Bin::And, false, true),
        257 => logic(Bin::And, false, false),
        289 => logic(Bin::Xor, false, true),
        417 => logic(Bin::Or, true, false),
        449 => logic(Bin::Or, false, false),
        // Counting down the register it goes to is not allowed.
        528 if d & 4 != 0 => branch(To::Count),
        _ => Unknown,
    }
}

/// Opcode 31. A set overflow bit makes a different number, so those are unknown.
fn registers(w: u32) -> Insn {
    use Insn::*;
    let field = |shift: u32| (w >> shift & 31) as u8;
    let (d, a, b, record) = (field(21), field(16), field(11), w & 1 != 0);
    let base = if a == 0 { Imm(0) } else { Reg(a) };
    let sum = |invert, y, carry, out| Sum { d, a: Reg(a), invert, y, carry, out, record };
    let mul = |op| Mul { d, a, y: Reg(b), op, record };
    let logic = |op, not_y, not| Logic { a, s: d, y: Reg(b), op, not_y, not, record };
    let shift = |op, y| Shift { a, s: d, y, op, record };
    let unary = |op| Unary { a, s: d, op, record };
    let compare = |signed| if d & 1 == 0 { Compare { field: d >> 2, a, y: Reg(b), signed } } else { Unknown };
    let which = match u16::from(a) | u16::from(b) << 5 {
        8 => Some(LR),
        9 => Some(CTR),
        // The operating system has other numbers for them.
        n @ (896..=903 | 912..=919) => Some(GQR + (n & 7)),
        _ => None,
    };
    let reversed_load = |bytes| Load { d, a: base, y: Reg(b), bytes, signed: false, big: false, update: false };
    let reversed_store = |bytes| Store { s: d, a: base, y: Reg(b), bytes, big: false, update: false };
    let bytes = if b == 0 { 32 } else { b };
    // The registers that a string goes to must not have its address.
    let apart = a == 0 || (a + 32 - d) % 32 >= bytes.div_ceil(4);
    let (flag, zero, ones) = (Carry::Flag, Imm(0), Imm(u32::MAX));
    match w >> 1 & 0x3ff {
        0 => compare(true),
        32 => compare(false),
        266 => sum(false, Reg(b), Carry::Zero, false),
        10 => sum(false, Reg(b), Carry::Zero, true),
        138 => sum(false, Reg(b), flag, true),
        202 => sum(false, zero, flag, true),
        234 => sum(false, ones, flag, true),
        40 => sum(true, Reg(b), Carry::One, false),
        8 => sum(true, Reg(b), Carry::One, true),
        136 => sum(true, Reg(b), flag, true),
        200 => sum(true, zero, flag, true),
        232 => sum(true, ones, flag, true),
        104 => sum(true, zero, Carry::One, false),
        235 => mul(Bin::Mul),
        75 => mul(Bin::MulHiS),
        11 => mul(Bin::MulHiU),
        491 => Div { d, a, b, signed: true, record },
        459 => Div { d, a, b, signed: false, record },
        28 => logic(Bin::And, false, false),
        60 => logic(Bin::And, true, false),
        476 => logic(Bin::And, false, true),
        444 => logic(Bin::Or, false, false),
        412 => logic(Bin::Or, true, false),
        124 => logic(Bin::Or, false, true),
        316 => logic(Bin::Xor, false, false),
        284 => logic(Bin::Xor, false, true),
        24 => shift(Bin::Shl, Reg(b)),
        536 => shift(Bin::ShrU, Reg(b)),
        792 => shift(Bin::ShrS, Reg(b)),
        824 => shift(Bin::ShrS, Imm(b.into())),
        26 => unary(Un::Clz),
        922 => unary(Un::SExt16),
        954 => unary(Un::SExt8),
        19 => FromCr { d },
        83 => FromMsr { d },
        144 => ToCr { s: d, fields: (w >> 12) as u8 },
        146 => ToMsr { s: d },
        339 => which.map_or(Unknown, |special| FromSpecial { d, special }),
        467 => which.map_or(Unknown, |special| ToSpecial { s: d, special }),
        // dcbst, dcbf, dcbtst, dcbt, dcbi. `icbi` (982) is left to the emulator so it can drop changed code.
        54 | 86 | 246 | 278 | 470 => Nop,
        // sync, eieio
        598 | 854 => Order,
        1014 => Clear { a: base, y: Reg(b) },
        // The same as the instructions with an offset, in the same order.
        x @ (23 | 55 | 87 | 119 | 151 | 183 | 215 | 247 | 279 | 311 | 343 | 375 | 407 | 439) => {
            access(d, a, Reg(b), x >> 6, x & 32 != 0)
        }
        x @ (535 | 567 | 599 | 631 | 663 | 695 | 727 | 759) => float_access(d, a, Reg(b), (x - 512) >> 6, x & 32 != 0),
        983 => StoreFloat { s: d, a: base, y: Reg(b), width: Width::Word, update: false },
        20 => LoadReserved { d, a: base, y: Reg(b) },
        // This one always records.
        150 if record => StoreReserved { s: d, a: base, y: Reg(b) },
        597 if apart => LoadString { d, a: base, bytes },
        725 => StoreString { s: d, a: base, bytes },
        534 => reversed_load(4),
        790 => reversed_load(2),
        662 => reversed_store(4),
        918 => reversed_store(2),
        _ => Unknown,
    }
}

/// A load or store, by the order in which the opcodes have them.
fn access(d: u8, a: u8, y: Operand, which: u32, update: bool) -> Insn {
    let base = if a == 0 { Imm(0) } else { Reg(a) };
    let load = |bytes, signed| Insn::Load { d, a: base, y, bytes, signed, big: true, update };
    let store = |bytes| Insn::Store { s: d, a: base, y, bytes, big: true, update };
    match which {
        _ if update && a == 0 => Insn::Unknown,
        // Both results would go to the same register.
        0 | 1 | 4 | 5 if update && a == d => Insn::Unknown,
        0 => load(4, false),
        1 => load(1, false),
        2 => store(4),
        3 => store(1),
        4 => load(2, false),
        5 => load(2, true),
        _ => store(2),
    }
}

/// The same for floating-point registers.
fn float_access(d: u8, a: u8, y: Operand, which: u32, update: bool) -> Insn {
    let base = if a == 0 { Imm(0) } else { Reg(a) };
    let width = if which & 1 == 0 { Width::Single } else { Width::Double };
    match which {
        _ if update && a == 0 => Insn::Unknown,
        0 | 1 => Insn::LoadFloat { d, a: base, y, width, update },
        _ => Insn::StoreFloat { s: d, a: base, y, width, update },
    }
}

/// And for two numbers at once, or only `one`, in the format that a quantization register says.
fn pair_access(d: u8, a: u8, y: Operand, (one, gqr): (bool, u32), store: bool, update: bool) -> Insn {
    let (base, gqr) = (if a == 0 { Imm(0) } else { Reg(a) }, gqr as u8);
    match store {
        _ if update && a == 0 => Insn::Unknown,
        false => Insn::LoadPair { d, a: base, y, gqr, one, update },
        true => Insn::StorePair { s: d, a: base, y, gqr, one, update },
    }
}

fn arithmetic(w: u32, single: bool) -> Insn {
    let field = |shift: u32| (w >> shift & 31) as u8;
    let (d, a, b, c) = (field(21), field(16), field(11), field(6));
    let from = [a, b, c];
    let float = |op| Insn::Float { d, op, from, single };
    let fused = |sub, negate| float(FloatOp::Fused { sub, negate });
    match (w >> 1 & 31, w >> 1 & 0x3ff) {
        (18, _) => float(FloatOp::Bin(Bin::FDiv)),
        (20, _) => float(FloatOp::Bin(Bin::FSub)),
        (21, _) => float(FloatOp::Bin(Bin::FAdd)),
        (25, _) => float(FloatOp::Bin(Bin::FMul)),
        (28, _) => fused(true, false),
        (29, _) => fused(false, false),
        (30, _) => fused(true, true),
        (31, _) => fused(false, true),
        (24, _) if single => float(FloatOp::Reciprocal),
        _ if single => Insn::Unknown,
        (23, _) => float(FloatOp::Select),
        (26, _) => float(FloatOp::Root),
        (_, 0 | 32) => Insn::FloatCompare { field: d >> 2, a, b },
        (_, 12) => Insn::Float { d, op: FloatOp::Round, from, single: true },
        (_, 14) => float(FloatOp::ToInt { nearest: true }),
        (_, 15) => float(FloatOp::ToInt { nearest: false }),
        (_, 40) => float(FloatOp::Neg),
        (_, 72) => float(FloatOp::Move),
        (_, 136) => float(FloatOp::NegAbs),
        (_, 264) => float(FloatOp::Abs),
        _ => Insn::Unknown,
    }
}

/// Opcode 4, for paired singles: the same for both halves of the registers, or with halves that change places.
fn paired(w: u32) -> Insn {
    let field = |shift: u32| (w >> shift & 31) as u8;
    let (d, a, b, c) = (field(21), field(16), field(11), field(6));
    let (first, second) = ([a, b, c], [a + 32, b + 32, c + 32]);
    let each = |x, y| Insn::Pair { d, each: [x, y] };
    let both = |op| each((op, first), (op, second));
    // The same `c` for both.
    let with = |op, c| each((op, [a, b, c]), (op, [a + 32, b + 32, c]));
    let moves = |x: Half, y: Half| each((FloatOp::Move, [0, x, 0]), (FloatOp::Move, [0, y, 0]));
    let fused = |sub, negate| FloatOp::Fused { sub, negate };
    let access = |store| pair_access(d, a, Reg(b), (w >> 10 & 1 != 0, w >> 7 & 7), store, w & 64 != 0);
    let (add, mul) = (FloatOp::Bin(Bin::FAdd), FloatOp::Bin(Bin::FMul));
    match (w >> 1 & 31, w >> 1 & 0x3ff) {
        (6, _) => access(false),
        (7, _) => access(true),
        // The sum goes to one half, and the other one gets that half of `c`.
        (10, _) => each((add, [a, b + 32, 0]), (FloatOp::Round, [0, c + 32, 0])),
        (11, _) => each((FloatOp::Round, [0, c, 0]), (add, [a, b + 32, 0])),
        (12, _) => with(mul, c),
        (13, _) => with(mul, c + 32),
        (14, _) => with(fused(false, false), c),
        (15, _) => with(fused(false, false), c + 32),
        (18, _) => both(FloatOp::Bin(Bin::FDiv)),
        (20, _) => both(FloatOp::Bin(Bin::FSub)),
        (21, _) => both(add),
        (23, _) => both(FloatOp::Select),
        (24, _) => both(FloatOp::Reciprocal),
        (25, _) => both(mul),
        (26, _) => both(FloatOp::Root),
        (28, _) => both(fused(true, false)),
        (29, _) => both(fused(false, false)),
        (30, _) => both(fused(true, true)),
        (31, _) => both(fused(false, true)),
        (_, 0 | 32) => Insn::FloatCompare { field: d >> 2, a, b },
        (_, 64 | 96) => Insn::FloatCompare { field: d >> 2, a: a + 32, b: b + 32 },
        (_, 40) => both(FloatOp::Neg),
        (_, 72) => both(FloatOp::Move),
        (_, 136) => both(FloatOp::NegAbs),
        (_, 264) => both(FloatOp::Abs),
        (_, 528) => moves(a, b),
        (_, 560) => moves(a, b + 32),
        (_, 592) => moves(a + 32, b),
        (_, 624) => moves(a + 32, b + 32),
        _ => Insn::Unknown,
    }
}
