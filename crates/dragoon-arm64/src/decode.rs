//! What instruction words mean, except for those that work on vector registers: see [`simd`](crate::simd).

use crate::WEAK;
use crate::simd::{self, Simd};

/// A general-purpose register: 0 to 30, [`SP`] or [`ZR`].
pub(crate) type R = u8;
/// The stack pointer.
pub(crate) const SP: R = 31;
/// Reads as zero, and writes to it do nothing.
pub(crate) const ZR: R = 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shift {
    Left,
    Right,
    Signed,
    Rotate,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Operand {
    Imm(u64),
    Reg(R),
    /// A register shifted by a constant.
    Shifted(R, Shift, u8),
    Extended(Extended),
}

/// The lower bytes of a register, extended and then shifted left.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Extended {
    pub r: R,
    pub bytes: u8,
    pub signed: bool,
    pub shift: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Logic {
    And,
    Or,
    Xor,
}

/// What a bitfield instruction does with the rest of the destination.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rest {
    Zero,
    Sign,
    Keep,
}

/// What a conditional selection does with its second operand.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Other {
    Same,
    PlusOne,
    Not,
    Negative,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Unary {
    /// All bits in the opposite order.
    Bits,
    /// The bytes of every group of this many in the opposite order.
    Bytes(u8),
    LeadingZeros,
    LeadingSigns,
}

/// What a conditional branch tests.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Test {
    /// The flags, by the number of the condition.
    Flags(u8),
    Zero {
        wide: bool,
        r: R,
        not: bool,
    },
    Bit {
        r: R,
        bit: u8,
        set: bool,
    },
}

/// Special registers that the state has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Special {
    Thread,
    ThreadReadOnly,
    FloatControl,
    FloatStatus,
}

/// Where an access goes, and what the base register is afterwards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Address {
    Offset(R, i32),
    /// The base becomes the address.
    Before(R, i32),
    /// The base changes after the access.
    After(R, i32),
    Index(R, Extended),
    Fixed(u64),
}

/// A load or store of one register, or of two next to each other.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Memory {
    pub load: bool,
    pub bytes: u8,
    /// Whether a load extends the sign, and whether to 64 bits.
    pub signed: bool,
    pub wide: bool,
    /// Whether `t` is a vector register.
    pub vector: bool,
    pub t: u8,
    pub second: Option<u8>,
    pub at: Address,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Insn {
    /// The emulator has to run it.
    Unknown,
    Nop,
    /// Orders all accesses. The kinds for only some of them need nothing if the host keeps that order, see [`WEAK`].
    Fence,
    /// Forgets the exclusive address.
    ClearExclusive,
    Set {
        d: R,
        value: u64,
    },
    /// Changes 16 bits.
    Keep {
        wide: bool,
        d: R,
        value: u16,
        shift: u8,
    },
    Add {
        wide: bool,
        sub: bool,
        flags: bool,
        d: R,
        n: R,
        b: Operand,
    },
    Logic {
        wide: bool,
        op: Logic,
        not: bool,
        flags: bool,
        d: R,
        n: R,
        b: Operand,
    },
    /// Bits `low..=high` of `n` go to the lowest place, or if `low > high`, the lowest ones to bit `width - low`.
    Field {
        wide: bool,
        rest: Rest,
        d: R,
        n: R,
        low: u8,
        high: u8,
    },
    Extract {
        wide: bool,
        d: R,
        n: R,
        m: R,
        low: u8,
    },
    Select {
        wide: bool,
        cond: u8,
        other: Other,
        d: R,
        n: R,
        m: R,
    },
    /// Sets the flags by a comparison if the condition holds, or else to these.
    Compare {
        wide: bool,
        sub: bool,
        cond: u8,
        n: R,
        b: Operand,
        flags: u8,
    },
    Carry {
        wide: bool,
        sub: bool,
        flags: bool,
        d: R,
        n: R,
        m: R,
    },
    /// `long` is for operands of 32 bits, and whether they have a sign.
    MulAdd {
        wide: bool,
        sub: bool,
        long: Option<bool>,
        d: R,
        n: R,
        m: R,
        a: R,
    },
    MulHigh {
        signed: bool,
        d: R,
        n: R,
        m: R,
    },
    Divide {
        wide: bool,
        signed: bool,
        d: R,
        n: R,
        m: R,
    },
    Shift {
        wide: bool,
        how: Shift,
        d: R,
        n: R,
        m: R,
    },
    Unary {
        wide: bool,
        op: Unary,
        d: R,
        n: R,
    },
    Crc {
        bytes: u8,
        castagnoli: bool,
        d: R,
        n: R,
        m: R,
    },
    Jump {
        to: u64,
        link: bool,
    },
    If {
        test: Test,
        to: u64,
    },
    JumpTo {
        n: R,
        link: bool,
        returns: bool,
    },
    Read {
        d: R,
        from: Special,
    },
    Write {
        n: R,
        to: Special,
    },
    /// Clears a block of 64 bytes.
    ZeroBlock {
        n: R,
    },
    Memory(Memory),
    /// A load or store that others cannot overtake.
    Ordered {
        load: bool,
        bytes: u8,
        t: R,
        n: R,
    },
    /// Loads for an exchange, or stores if nothing has changed since. `s` gets whether that failed.
    Exclusive {
        load: bool,
        ordered: bool,
        bytes: u8,
        t: R,
        n: R,
        s: R,
    },
    Simd(Simd),
}

/// Bits of an instruction word.
#[derive(Clone, Copy)]
pub(crate) struct Word(pub u32);

impl Word {
    /// `n` bits from `low` on.
    pub fn bits(self, low: u32, n: u32) -> u32 {
        self.0 >> low & ((1 << n) - 1)
    }

    pub fn bit(self, i: u32) -> bool {
        self.0 >> i & 1 != 0
    }

    /// The same bits as a number with a sign.
    pub fn signed(self, low: u32, n: u32) -> i32 {
        (self.0 << (32 - low - n)) as i32 >> (32 - n)
    }

    /// A register where 31 is the zero register.
    fn zr(self, low: u32) -> R {
        let r = self.bits(low, 5) as u8;
        if r == 31 { ZR } else { r }
    }

    /// A register where 31 is the stack pointer.
    fn sp(self, low: u32) -> R {
        self.bits(low, 5) as u8
    }
}

/// The instruction at `pc`.
pub(crate) fn decode(word: u32, pc: u64) -> Insn {
    let w = Word(word);
    let insn = match w.bits(25, 4) {
        0b1000 | 0b1001 => immediate(w, pc),
        0b1010 | 0b1011 => control(w, pc),
        0b0101 | 0b1101 => registers(w),
        0b0111 | 0b1111 => simd::decode(w),
        0b0100 | 0b0110 | 0b1100 | 0b1110 => memory(w, pc),
        _ => None,
    };
    insn.unwrap_or(Insn::Unknown)
}

/// The mask that a logical instruction has as an immediate.
pub(crate) fn mask(wide: bool, n: u32, rotate: u32, ones: u32) -> Option<u64> {
    // The size of the pattern is in the leading ones of the inverted field.
    let size = 31u32.checked_sub((n << 6 | (!ones & 63)).leading_zeros())?;
    if size == 0 || !wide && n == 1 {
        return None;
    }
    let size = 1 << size;
    let (rotate, ones) = (rotate % size, ones % size);
    if ones == size - 1 {
        return None;
    }
    let one = (1u64 << (ones + 1)) - 1;
    let all = if size == 64 { u64::MAX } else { (1 << size) - 1 };
    let one = if rotate == 0 { one } else { (one >> rotate | one << (size - rotate)) & all };
    let every = (0..64 / size).fold(0, |x, i| x | one << (i * size));
    Some(if wide { every } else { every as u32 as u64 })
}

fn immediate(w: Word, pc: u64) -> Option<Insn> {
    let (wide, d, n) = (w.bit(31), w.zr(0), w.zr(5));
    Some(match w.bits(23, 3) {
        0b000 | 0b001 => {
            let by = i64::from(w.signed(5, 19)) << 2 | i64::from(w.bits(29, 2));
            // Of this address or of its page.
            let value = if wide { (pc & !0xfff).wrapping_add((by << 12) as u64) } else { pc.wrapping_add(by as u64) };
            Insn::Set { d, value }
        }
        0b010 => {
            let imm = u64::from(w.bits(10, 12)) << (12 * w.bits(22, 1));
            let flags = w.bit(29);
            let d = if flags { d } else { w.sp(0) };
            Insn::Add { wide, sub: w.bit(30), flags, d, n: w.sp(5), b: Operand::Imm(imm) }
        }
        0b100 => {
            let (op, flags) = logic(w.bits(29, 2));
            let b = Operand::Imm(mask(wide, w.bits(22, 1), w.bits(16, 6), w.bits(10, 6))?);
            Insn::Logic { wide, op, not: false, flags, d: if flags { d } else { w.sp(0) }, n, b }
        }
        0b101 => {
            let (value, shift) = (w.bits(5, 16) as u16, w.bits(21, 2) as u8 * 16);
            if !wide && shift > 16 {
                return None;
            }
            let x = u64::from(value) << shift;
            let cut = |x: u64| if wide { x } else { x as u32 as u64 };
            match w.bits(29, 2) {
                0 => Insn::Set { d, value: cut(!x) },
                2 => Insn::Set { d, value: x },
                3 => Insn::Keep { wide, d, value, shift },
                _ => return None,
            }
        }
        0b110 => {
            let (low, high) = (w.bits(16, 6) as u8, w.bits(10, 6) as u8);
            let rest = [Rest::Sign, Rest::Keep, Rest::Zero].get(w.bits(29, 2) as usize).copied()?;
            if w.bit(22) != wide || !wide && (low | high) >= 32 {
                return None;
            }
            Insn::Field { wide, rest, d, n, low, high }
        }
        0b111 => {
            let low = w.bits(10, 6) as u8;
            if w.bits(29, 2) != 0 || w.bit(21) || w.bit(22) != wide || !wide && low >= 32 {
                return None;
            }
            Insn::Extract { wide, d, n, m: w.zr(16), low }
        }
        _ => return None,
    })
}

fn logic(op: u32) -> (Logic, bool) {
    [(Logic::And, false), (Logic::Or, false), (Logic::Xor, false), (Logic::And, true)][op as usize]
}

fn control(w: Word, pc: u64) -> Option<Insn> {
    let to = |by: i32| pc.wrapping_add((i64::from(by) * 4) as u64);
    if w.bits(26, 5) == 0b00101 {
        return Some(Insn::Jump { to: to(w.signed(0, 26)), link: w.bit(31) });
    }
    if w.bits(25, 6) == 0b011010 {
        let test = Test::Zero { wide: w.bit(31), r: w.zr(0), not: w.bit(24) };
        return Some(Insn::If { test, to: to(w.signed(5, 19)) });
    }
    if w.bits(25, 6) == 0b011011 {
        let bit = (w.bits(31, 1) << 5 | w.bits(19, 5)) as u8;
        return Some(Insn::If { test: Test::Bit { r: w.zr(0), bit, set: w.bit(24) }, to: to(w.signed(5, 14)) });
    }
    if w.0 & 0xff00_0010 == 0x5400_0000 {
        return Some(Insn::If { test: Test::Flags(w.bits(0, 4) as u8), to: to(w.signed(5, 19)) });
    }
    let n = w.zr(5);
    match w.0 & !(31 << 5) {
        0xd61f_0000 => return Some(Insn::JumpTo { n, link: false, returns: false }),
        0xd63f_0000 => return Some(Insn::JumpTo { n, link: true, returns: false }),
        // Only through the register that calls write. Another one may hold anything.
        0xd65f_0000 => return Some(Insn::JumpTo { n, link: false, returns: n == 30 }),
        _ => {}
    }
    // Hints do nothing, not even those of later versions.
    if w.0 & 0xffff_f01f == 0xd503_201f {
        return Some(Insn::Nop);
    }
    let r = w.zr(0);
    match w.0 & 0xffff_f0ff {
        0xd503_305f => return Some(Insn::ClearExclusive),
        // Data barriers for loads or for stores only.
        0xd503_309f | 0xd503_30bf => {
            return Some(if matches!(w.bits(8, 2), 1 | 2) && !WEAK { Insn::Nop } else { Insn::Fence });
        }
        0xd503_30df => return Some(Insn::Fence),
        _ => {}
    }
    // Caches are up to the emulator only if instructions have changed.
    match w.0 & !31 {
        0xd50b_7420 => return Some(Insn::ZeroBlock { n: r }),
        0xd50b_7a20 | 0xd50b_7b20 | 0xd50b_7e20 => return Some(Insn::Nop),
        _ => {}
    }
    let special = match w.bits(5, 15) {
        0x5e82 => Special::Thread,
        0x5e83 => Special::ThreadReadOnly,
        0x5a20 => Special::FloatControl,
        0x5a21 => Special::FloatStatus,
        _ => return None,
    };
    match (w.bits(20, 12), special) {
        (0xd53, from) => Some(Insn::Read { d: r, from }),
        // The other one is read-only, and the control register changes how numbers are rounded.
        (0xd51, to @ (Special::Thread | Special::FloatStatus)) => Some(Insn::Write { n: r, to }),
        _ => None,
    }
}

fn registers(w: Word) -> Option<Insn> {
    let (wide, d, n, m) = (w.bit(31), w.zr(0), w.zr(5), w.zr(16));
    if !w.bit(28) {
        let how = [Shift::Left, Shift::Right, Shift::Signed, Shift::Rotate][w.bits(22, 2) as usize];
        let by = w.bits(10, 6) as u8;
        if w.bit(24) && w.bit(21) {
            // An extended register.
            let shift = w.bits(10, 3) as u8;
            if shift > 4 || w.bits(22, 2) != 0 {
                return None;
            }
            let flags = w.bit(29);
            let b = Operand::Extended(Extended { r: m, bytes: 1 << w.bits(13, 2), signed: w.bit(15), shift });
            let d = if flags { d } else { w.sp(0) };
            return Some(Insn::Add { wide, sub: w.bit(30), flags, d, n: w.sp(5), b });
        }
        if !wide && by >= 32 {
            return None;
        }
        let b = if by == 0 { Operand::Reg(m) } else { Operand::Shifted(m, how, by) };
        if w.bit(24) {
            return (how != Shift::Rotate).then_some(Insn::Add { wide, sub: w.bit(30), flags: w.bit(29), d, n, b });
        }
        let (op, flags) = logic(w.bits(29, 2));
        return Some(Insn::Logic { wide, op, not: w.bit(21), flags, d, n, b });
    }
    if w.bit(24) {
        let (a, sub) = (w.zr(10), w.bit(15));
        return match (w.bits(29, 2), w.bits(21, 3)) {
            (0, 0) => Some(Insn::MulAdd { wide, sub, long: None, d, n, m, a }),
            (0, 1 | 5) if wide => Some(Insn::MulAdd { wide, sub, long: Some(!w.bit(23)), d, n, m, a }),
            (0, 2 | 6) if wide && !sub => Some(Insn::MulHigh { signed: !w.bit(23), d, n, m }),
            _ => None,
        };
    }
    let (sub, flags) = (w.bit(30), w.bit(29));
    match w.bits(21, 3) {
        0 if w.bits(10, 6) == 0 => Some(Insn::Carry { wide, sub, flags, d, n, m }),
        2 if flags && !w.bit(10) && !w.bit(4) => {
            let b = if w.bit(11) { Operand::Imm(w.bits(16, 5).into()) } else { Operand::Reg(m) };
            Some(Insn::Compare { wide, sub, cond: w.bits(12, 4) as u8, n, b, flags: w.bits(0, 4) as u8 })
        }
        4 if !flags && !w.bit(11) => {
            let other = [[Other::Same, Other::PlusOne], [Other::Not, Other::Negative]];
            let other = other[usize::from(sub)][w.bits(10, 1) as usize];
            Some(Insn::Select { wide, cond: w.bits(12, 4) as u8, other, d, n, m })
        }
        6 if !flags && sub && w.bits(16, 5) == 0 => {
            let op = match w.bits(10, 6) {
                0 => Unary::Bits,
                1 => Unary::Bytes(2),
                2 => Unary::Bytes(4),
                3 if wide => Unary::Bytes(8),
                4 => Unary::LeadingZeros,
                5 => Unary::LeadingSigns,
                _ => return None,
            };
            Some(Insn::Unary { wide, op, d, n })
        }
        6 if !flags && !sub => Some(match w.bits(10, 6) {
            op @ (2 | 3) => Insn::Divide { wide, signed: op == 3, d, n, m },
            op @ 8..12 => {
                let how = [Shift::Left, Shift::Right, Shift::Signed, Shift::Rotate][op as usize - 8];
                Insn::Shift { wide, how, d, n, m }
            }
            op @ 16..24 if wide == (op & 3 == 3) => Insn::Crc { bytes: 1 << (op & 3), castagnoli: op >= 20, d, n, m },
            _ => return None,
        }),
        _ => None,
    }
}

fn memory(w: Word, pc: u64) -> Option<Insn> {
    let (size, vector, n) = (w.bits(30, 2), w.bit(26), w.sp(5));
    let t = if vector { w.bits(0, 5) as u8 } else { w.zr(0) };
    let one = Memory {
        load: true,
        bytes: 1 << size,
        signed: false,
        wide: false,
        vector,
        t,
        second: None,
        at: Address::Fixed(0),
    };
    match w.bits(27, 3) {
        0b001 if vector => simd::structure(w),
        0b001 if w.bits(24, 2) == 0 => {
            let (load, bytes, ordered) = (w.bit(22), 1 << size, w.bit(15));
            match w.bits(21, 3) & 0b101 {
                0 => Some(Insn::Exclusive { load, ordered, bytes, t, n, s: w.zr(16) }),
                4 if ordered => Some(Insn::Ordered { load, bytes, t, n }),
                _ => None,
            }
        }
        0b011 if w.bits(24, 2) == 0 => {
            let at = Address::Fixed(pc.wrapping_add((i64::from(w.signed(5, 19)) * 4) as u64));
            let bytes = if vector { 4 << size } else { [4, 8, 4, 0][size as usize] };
            match (vector, size) {
                (true, 3) => None,
                (false, 3) => Some(Insn::Nop),
                _ => Some(Insn::Memory(Memory { bytes, signed: !vector && size == 2, wide: size == 2, at, ..one })),
            }
        }
        0b101 if !w.bit(25) => {
            let load = w.bit(22);
            let signed = !vector && size == 1;
            if size == 3 || signed && !load {
                return None;
            }
            let bytes: u8 = if vector { 4 << size } else { 4 << (size >> 1) };
            let by = w.signed(15, 7) * i32::from(bytes);
            let at = match w.bits(23, 2) {
                1 => Address::After(n, by),
                3 => Address::Before(n, by),
                _ => Address::Offset(n, by),
            };
            if signed && w.bits(23, 2) == 0 {
                return None;
            }
            let second = Some(if vector { w.bits(10, 5) as u8 } else { w.zr(10) });
            Some(Insn::Memory(Memory { load, bytes, signed, wide: signed, second, at, ..one }))
        }
        0b111 => {
            let op = w.bits(22, 2);
            let unprivileged = w.bits(24, 2) == 0 && !w.bit(21) && w.bits(10, 2) == 2;
            let quad = vector && op >= 2;
            if quad && size != 0 {
                return None;
            }
            let shift = if quad { 4 } else { size };
            let (bytes, by) = (1 << shift, w.signed(12, 9));
            let at = match (w.bits(24, 2), w.bit(21), w.bits(10, 2)) {
                (1, ..) => Address::Offset(n, (w.bits(10, 12) << shift) as i32),
                (0, false, 0) => Address::Offset(n, by),
                (0, false, 1) => Address::After(n, by),
                (0, false, 3) => Address::Before(n, by),
                (0, false, 2) if !vector => Address::Offset(n, by),
                (0, true, 2) if w.bit(14) => {
                    let shift = if w.bit(12) { shift as u8 } else { 0 };
                    let bytes = if w.bit(13) { 8 } else { 4 };
                    Address::Index(n, Extended { r: w.zr(16), bytes, signed: w.bit(15), shift })
                }
                _ => return None,
            };
            let one = Memory { bytes, at, ..one };
            if vector {
                return Some(Insn::Memory(Memory { load: op & 1 != 0, ..one }));
            }
            Some(match (op, size) {
                (0 | 1, _) => Insn::Memory(Memory { load: op == 1, ..one }),
                // Loads ahead of time change nothing. They have no other forms than with an offset.
                (2, 3) if matches!(at, Address::Offset(..) | Address::Index(..)) && !unprivileged => Insn::Nop,
                (2, 0..3) => Insn::Memory(Memory { signed: true, wide: true, ..one }),
                (3, 0 | 1) => Insn::Memory(Memory { signed: true, ..one }),
                _ => return None,
            })
        }
        _ => None,
    }
}
