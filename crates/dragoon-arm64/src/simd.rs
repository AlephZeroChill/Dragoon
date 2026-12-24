//! What instructions on vector registers mean, scalar floating point included.

use crate::decode::{Address, Extended, Insn, R, SP, Word, ZR};
use dragoon_ir::ir::Lane;

/// How much of the result counts. The rest of the register becomes zero.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Size {
    Full,
    Half,
    /// The lowest lane.
    One,
}

/// The second operand.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum With {
    Reg(u8),
    /// One lane for all.
    Lane(u8, u8),
}

/// Operations on two vectors, lane by lane. `true` stands for lanes with a sign.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Same {
    /// Half of the sum, half of it rounded, and half of the difference.
    HalfAdd(bool),
    HalfRound(bool),
    HalfSub(bool),
    /// With results that do not fit replaced by the closest that do.
    AddFull(bool),
    SubFull(bool),
    Greater(bool),
    NotLess(bool),
    /// To the left by the lowest byte of the other lane, or to the right if that is negative.
    Shift(bool),
    Max(bool),
    Min(bool),
    Apart(bool),
    /// The distance added to the destination.
    AddApart(bool),
    Add,
    Sub,
    /// Whether they have a bit in common.
    Common,
    Equal,
    Mul,
    /// The product added to the destination, or subtracted.
    MulAdd,
    MulSub,
    And,
    AndNot,
    Or,
    OrNot,
    Xor,
    /// Bits chosen by the destination, by the second operand, and by its inverse.
    Choose,
    InsertTrue,
    InsertFalse,
    FAdd,
    FSub,
    FMul,
    /// Zero times infinity is 2.
    FMulX,
    FDiv,
    FMax,
    FMin,
    /// A quiet NaN does not count if the other one is a number.
    FMaxNumber,
    FMinNumber,
    FApart,
    FEqual,
    FNotLess,
    FGreater,
    /// Of the absolute values.
    FNotLessAbs,
    FGreaterAbs,
    FMulAdd,
    FMulSub,
    /// Steps of Newton's method: 2 - a * b, and (3 - a * b) / 2.
    ReciprocalStep,
    RootStep,
}

/// How a number becomes a whole one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Round {
    /// To nearest, with ties to even.
    Nearest,
    Up,
    Down,
    Zero,
    /// To nearest, with ties away from zero.
    Away,
}

/// Operations on one vector, lane by lane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Misc {
    /// The bytes of each lane in the opposite order in groups of this size.
    Reverse(Lane),
    /// Sums of neighbors, in lanes twice as wide, and the same added to the destination.
    PairSum(bool),
    AddPairSum(bool),
    LeadingSigns,
    LeadingZeros,
    CountBits,
    Not,
    ReverseBits,
    Greater,
    NotLess,
    Equal,
    NotGreater,
    Less,
    Abs,
    Neg,
    FGreater,
    FNotLess,
    FEqual,
    FNotGreater,
    FLess,
    FAbs,
    FNeg,
    FSqrt,
    FRound(Round),
    /// To an integer and back, with or without a sign, and with this many bits behind the point.
    ToInt(Round, bool, u8),
    FromInt(bool, u8),
    Reciprocal,
    Root,
}

/// How lanes become half as wide: whether the original has a sign, and the result, if what does not fit becomes the closest
/// that does. Otherwise the upper half is dropped.
pub(crate) type Fit = Option<(bool, bool)>;

/// Operations whose result has lanes twice as wide as the operands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Long {
    Add,
    Sub,
    Apart,
    AddApart,
    Mul,
    MulAdd,
    MulSub,
}

/// Operations on all lanes of a vector together, or on neighbors.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Join {
    Add,
    /// The sum in a lane twice as wide.
    AddLong(bool),
    Max(bool),
    Min(bool),
    FAdd,
    FMax,
    FMin,
    FMaxNumber,
    FMinNumber,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Permute {
    /// Lanes with even and odd numbers from both.
    Even,
    Odd,
    /// Lanes from both in turns: of either half, or those with even or odd numbers.
    ZipLow,
    ZipHigh,
    TurnEven,
    TurnOdd,
}

/// Operations on one number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum One {
    Move,
    Abs,
    Neg,
    Sqrt,
    Round(Round),
}

/// Operations on two numbers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Two {
    Mul,
    Div,
    Add,
    Sub,
    Max,
    Min,
    MaxNumber,
    MinNumber,
    /// The product with the opposite sign.
    NegMul,
}

/// What a floating-point comparison compares with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Against {
    Zero,
    Reg(u8),
}

/// `d` is the destination, or for general-purpose registers `r`. `l` is the lane of the operands. With `high`, the operands
/// are in the upper half, or the result goes there and leaves the lower half as it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Simd {
    Same {
        op: Same,
        l: Lane,
        size: Size,
        d: u8,
        n: u8,
        m: With,
    },
    Misc {
        op: Misc,
        l: Lane,
        size: Size,
        d: u8,
        n: u8,
    },
    /// `l` is the lane of the result.
    Narrow {
        fit: Fit,
        shift: u8,
        round: bool,
        l: Lane,
        high: bool,
        one: bool,
        d: u8,
        n: u8,
    },
    Widen {
        signed: bool,
        shift: u8,
        l: Lane,
        high: bool,
        d: u8,
        n: u8,
    },
    /// `wide` is whether the first operand has wide lanes already.
    Long {
        op: Long,
        signed: bool,
        wide: bool,
        l: Lane,
        high: bool,
        d: u8,
        n: u8,
        m: With,
    },
    /// The upper halves of sums or differences. `l` is the lane of the result.
    Upper {
        sub: bool,
        round: bool,
        l: Lane,
        high: bool,
        d: u8,
        n: u8,
        m: u8,
    },
    Left {
        l: Lane,
        size: Size,
        by: u8,
        d: u8,
        n: u8,
    },
    /// Shifts of up to the whole width.
    Right {
        signed: bool,
        round: bool,
        add: bool,
        l: Lane,
        size: Size,
        by: u8,
        d: u8,
        n: u8,
    },
    /// Shifts whose result replaces only the bits that it has.
    InsertLeft {
        l: Lane,
        size: Size,
        by: u8,
        d: u8,
        n: u8,
    },
    InsertRight {
        l: Lane,
        size: Size,
        by: u8,
        d: u8,
        n: u8,
    },
    /// All lanes joined to one.
    Across {
        op: Join,
        l: Lane,
        size: Size,
        d: u8,
        n: u8,
    },
    /// Neighbors joined, first those of `n` and then those of `m`.
    Pairs {
        op: Join,
        l: Lane,
        size: Size,
        d: u8,
        n: u8,
        m: u8,
    },
    /// The two lowest lanes joined to one.
    Pair {
        op: Join,
        l: Lane,
        d: u8,
        n: u8,
    },
    Spread {
        l: Lane,
        size: Size,
        d: u8,
        n: u8,
        i: u8,
    },
    SpreadFrom {
        l: Lane,
        size: Size,
        d: u8,
        r: R,
    },
    Insert {
        l: Lane,
        d: u8,
        to: u8,
        n: u8,
        i: u8,
    },
    InsertFrom {
        l: Lane,
        d: u8,
        to: u8,
        r: R,
    },
    /// A lane to a general-purpose register. `signed` is whether it is extended with its sign, and to 64 bits.
    Take {
        l: Lane,
        i: u8,
        signed: Option<bool>,
        r: R,
        n: u8,
    },
    /// Bytes from `at` on of `n` and `m` in a row.
    Extract {
        size: Size,
        at: u8,
        d: u8,
        n: u8,
        m: u8,
    },
    /// Bytes chosen by `m` from so many registers. `keep` leaves those that are out of range.
    Table {
        size: Size,
        count: u8,
        keep: bool,
        d: u8,
        n: u8,
        m: u8,
    },
    Permute {
        op: Permute,
        l: Lane,
        size: Size,
        d: u8,
        n: u8,
        m: u8,
    },
    Set {
        d: u8,
        value: u128,
    },
    /// The lower half or all of a register changed by a constant.
    SetBits {
        size: Size,
        d: u8,
        value: u128,
    },
    ClearBits {
        size: Size,
        d: u8,
        value: u128,
    },
    One {
        op: One,
        l: Lane,
        d: u8,
        n: u8,
    },
    Two {
        op: Two,
        l: Lane,
        d: u8,
        n: u8,
        m: u8,
    },
    /// `a + n * m`, with the opposite of `n` or of `a`.
    Three {
        l: Lane,
        factor: bool,
        sum: bool,
        d: u8,
        n: u8,
        m: u8,
        a: u8,
    },
    /// Between half (`L16`), single and double precision.
    Convert {
        from: Lane,
        to: Lane,
        d: u8,
        n: u8,
    },
    /// The same for a vector of the narrower ones.
    WidenFloat {
        to: Lane,
        high: bool,
        d: u8,
        n: u8,
    },
    NarrowFloat {
        from: Lane,
        high: bool,
        d: u8,
        n: u8,
    },
    Compare {
        l: Lane,
        n: u8,
        m: Against,
    },
    /// If the condition does not hold, the flags become these.
    CompareIf {
        l: Lane,
        cond: u8,
        n: u8,
        m: u8,
        flags: u8,
    },
    Select {
        l: Lane,
        cond: u8,
        d: u8,
        n: u8,
        m: u8,
    },
    ToInt {
        l: Lane,
        wide: bool,
        signed: bool,
        round: Round,
        bits: u8,
        r: R,
        n: u8,
    },
    FromInt {
        l: Lane,
        wide: bool,
        signed: bool,
        bits: u8,
        d: u8,
        r: R,
    },
    /// Registers with their lanes in turns: `count` of them for each structure, and `repeat` such groups.
    Lanes {
        load: bool,
        l: Lane,
        size: Size,
        count: u8,
        repeat: u8,
        t: u8,
        at: Address,
    },
    /// One lane of each register.
    Lane {
        load: bool,
        l: Lane,
        i: u8,
        count: u8,
        t: u8,
        at: Address,
    },
    /// The same number loaded into all lanes of each register.
    Repeat {
        l: Lane,
        size: Size,
        count: u8,
        t: u8,
        at: Address,
    },
}

const LANES: [Lane; 4] = Lane::ALL;

/// Loads and stores of several registers with their lanes in turns.
pub(crate) fn structure(w: Word) -> Option<Insn> {
    let (full, load, after) = (w.bit(30), w.bit(22), w.bit(23));
    let (n, m, t) = (w.bits(5, 5) as u8, w.bits(16, 5) as u8, w.bits(0, 5) as u8);
    let size = if full { Size::Full } else { Size::Half };
    let at = |bytes: i32| match (after, m) {
        (false, _) => Address::Offset(n, 0),
        (true, 31) => Address::After(n, bytes),
        // The base register changes by another one.
        (true, m) => Address::Index(n, Extended { r: m, bytes: 8, signed: false, shift: 0 }),
    };
    if w.bit(31) || !after && m != 0 {
        return None;
    }
    let l = LANES[w.bits(10, 2) as usize];
    if !w.bit(24) {
        let (count, repeat) = match w.bits(12, 4) {
            0 => (4, 1),
            2 => (1, 4),
            4 => (3, 1),
            6 => (1, 3),
            7 => (1, 1),
            8 => (2, 1),
            10 => (1, 2),
            _ => return None,
        };
        if w.bit(21) || l == Lane::L64 && !full && count > 1 {
            return None;
        }
        let bytes = i32::from(count * repeat) * if full { 16 } else { 8 };
        return Some(Insn::Simd(Simd::Lanes { load, l, size, count, repeat, t, at: at(bytes) }));
    }
    let count = 1 + w.bits(21, 1) as u8 + 2 * w.bits(13, 1) as u8;
    let place = (w.bits(30, 1) << 3 | w.bits(12, 1) << 2 | w.bits(10, 2)) as u8;
    let (l, i) = match (w.bits(14, 2), place & 3) {
        (3, _) if load && !w.bit(12) => {
            let bytes = i32::from(count) * l.bits() as i32 / 8;
            return Some(Insn::Simd(Simd::Repeat { l, size, count, t, at: at(bytes) }));
        }
        (0, _) => (Lane::L8, place),
        (1, 0 | 2) => (Lane::L16, place >> 1),
        (2, 0) => (Lane::L32, place >> 2),
        (2, 1) if place & 4 == 0 => (Lane::L64, place >> 3),
        _ => return None,
    };
    let bytes = i32::from(count) * l.bits() as i32 / 8;
    Some(Insn::Simd(Simd::Lane { load, l, i, count, t, at: at(bytes) }))
}

pub(crate) fn decode(w: Word) -> Option<Insn> {
    let simd = match (w.bits(28, 4), w.bit(24)) {
        (0b0001 | 0b1001, false) if !w.bit(29) => scalar(w)?,
        (0b0001, true) => {
            let l = precision(w)?;
            let [d, n, a, m] = [0, 5, 10, 16].map(|i| w.bits(i, 5) as u8);
            // Negative ones have both signs.
            let (all, sub) = (w.bit(21), w.bit(15));
            Simd::Three { l, factor: sub != all, sum: all, d, n, m, a }
        }
        (0b0000 | 0b0010 | 0b0100 | 0b0110, _) => vector(w)?,
        (0b0101 | 0b0111, _) => lowest(w)?,
        _ => return None,
    };
    Some(Insn::Simd(simd))
}

/// Single or double precision, from the usual place.
fn precision(w: Word) -> Option<Lane> {
    [Some(Lane::L32), Some(Lane::L64), None, None][w.bits(22, 2) as usize]
}

/// A number from eight bits: a sign, three bits of the exponent, and four behind the point.
fn number(l: Lane, x: u32) -> u64 {
    let (sign, exponent, rest) = (u64::from(x >> 7), x >> 4 & 7, u64::from(x & 15));
    // -3 to 4.
    let e = (exponent ^ 4) as i32 - 3;
    match l {
        Lane::L64 => sign << 63 | ((1023 + e) as u64) << 52 | rest << 48,
        _ => sign << 31 | ((127 + e) as u64) << 23 | rest << 19,
    }
}

pub(crate) fn every(l: Lane, x: u64) -> u128 {
    (0..l.count()).fold(0, |all, i| all | u128::from(x) << (i * l.bits()))
}

/// The ways to round that conversions have two bits for.
const MODES: [Round; 4] = [Round::Nearest, Round::Up, Round::Down, Round::Zero];

/// Scalar floating point.
fn scalar(w: Word) -> Option<Simd> {
    let (wide, [d, n, m]) = (w.bit(31), [0, 5, 16].map(|i| w.bits(i, 5) as u8));
    let general = |r: u8| if r == 31 { ZR } else { r };
    let (mode, op) = (w.bits(19, 2), w.bits(16, 3));
    if !w.bit(21) {
        // With a point somewhere in the integer.
        let (l, bits) = (precision(w)?, 64 - w.bits(10, 6) as u8);
        if !wide && bits > 32 {
            return None;
        }
        return match (mode, op) {
            (3, 0 | 1) => Some(Simd::ToInt { l, wide, signed: op == 0, round: Round::Zero, bits, r: general(d), n }),
            (0, 2 | 3) => Some(Simd::FromInt { l, wide, signed: op == 2, bits, d, r: general(n) }),
            _ => None,
        };
    }
    if w.bits(10, 6) == 0 {
        // The upper half of a vector register.
        if wide && w.bits(22, 2) == 2 && mode == 1 {
            return match op {
                6 => Some(Simd::Take { l: Lane::L64, i: 1, signed: None, r: general(d), n }),
                7 => Some(Simd::InsertFrom { l: Lane::L64, d, to: 1, r: general(n) }),
                _ => None,
            };
        }
        let l = precision(w)?;
        return match op {
            0 | 1 => {
                let round = MODES[mode as usize];
                Some(Simd::ToInt { l, wide, signed: op == 0, round, bits: 0, r: general(d), n })
            }
            2 | 3 if mode == 0 => Some(Simd::FromInt { l, wide, signed: op == 2, bits: 0, d, r: general(n) }),
            4 | 5 if mode == 0 => {
                Some(Simd::ToInt { l, wide, signed: op == 4, round: Round::Away, bits: 0, r: general(d), n })
            }
            6 if mode == 0 && wide == (l == Lane::L64) => Some(Simd::Take { l, i: 0, signed: None, r: general(d), n }),
            7 if mode == 0 && wide == (l == Lane::L64) => {
                Some(Simd::SpreadFrom { l, size: Size::One, d, r: general(n) })
            }
            _ => None,
        };
    }
    if wide {
        return None;
    }
    if w.bits(10, 5) == 0b10000 {
        let from = [Some(Lane::L32), Some(Lane::L64), None, Some(Lane::L16)][w.bits(22, 2) as usize]?;
        let op = match w.bits(15, 6) {
            op @ 4..8 => {
                let to = [Lane::L32, Lane::L64, Lane::L8, Lane::L16][op as usize - 4];
                return (to != from && to != Lane::L8).then_some(Simd::Convert { from, to, d, n });
            }
            0 => One::Move,
            1 => One::Abs,
            2 => One::Neg,
            3 => One::Sqrt,
            op @ 8..12 => One::Round(MODES[op as usize - 8]),
            12 => One::Round(Round::Away),
            // As the control register says, which is to nearest wherever compiled code runs.
            14 | 15 => One::Round(Round::Nearest),
            _ => return None,
        };
        return (from != Lane::L16).then_some(Simd::One { op, l: from, d, n });
    }
    let l = precision(w)?;
    let cond = w.bits(12, 4) as u8;
    match w.bits(10, 2) {
        0 if w.bits(10, 6) == 0b1000 => {
            let m = match w.bits(0, 5) & 15 {
                0 => Against::Reg(m),
                8 => Against::Zero,
                _ => return None,
            };
            Some(Simd::Compare { l, n, m })
        }
        0 if w.bits(10, 3) == 0b100 && n == 0 => Some(Simd::Set { d, value: number(l, w.bits(13, 8)).into() }),
        1 => Some(Simd::CompareIf { l, cond, n, m, flags: w.bits(0, 4) as u8 }),
        2 => {
            let all = [
                Two::Mul,
                Two::Div,
                Two::Add,
                Two::Sub,
                Two::Max,
                Two::Min,
                Two::MaxNumber,
                Two::MinNumber,
                Two::NegMul,
            ];
            Some(Simd::Two { op: *all.get(cond as usize)?, l, d, n, m })
        }
        3 => Some(Simd::Select { l, cond, d, n, m }),
        _ => None,
    }
}

/// The other operand of an instruction that multiplies by one lane, and the lane.
fn indexed(w: Word, l: Lane) -> Option<With> {
    let (high, low, more, m) = (w.bits(11, 1), w.bits(21, 1), w.bits(20, 1), w.bits(16, 4));
    let (m, i) = match l {
        Lane::L16 => (m, high << 2 | low << 1 | more),
        Lane::L32 => (more << 4 | m, high << 1 | low),
        Lane::L64 if low == 0 => (more << 4 | m, high),
        _ => return None,
    };
    Some(With::Lane(m as u8, i as u8))
}

/// The lane and the number of an element, from the lowest bit that is set.
fn element(x: u32) -> Option<(Lane, u8)> {
    let l = *LANES.get(x.trailing_zeros() as usize)?;
    Some((l, (x >> (l as u32 + 1)) as u8))
}

/// Instructions on vectors.
fn vector(w: Word) -> Option<Simd> {
    let (full, u) = (w.bit(30), w.bit(29));
    let [d, n, m] = [0, 5, 16].map(|i| w.bits(i, 5) as u8);
    let (l, size) = (LANES[w.bits(22, 2) as usize], if full { Size::Full } else { Size::Half });
    if w.bit(24) {
        if !w.bit(10) {
            return by_lane(w, size);
        }
        return match w.bits(19, 5) {
            0 => constant(w, size),
            1..16 => shift(w, size),
            _ => None,
        };
    }
    if w.bit(21) {
        if w.bit(10) {
            return same(w, size);
        }
        return match (w.bit(11), w.bits(17, 4)) {
            (false, _) => different(w),
            (true, 0) => misc(w, size),
            (true, 8) => across(w, size),
            _ => None,
        };
    }
    if w.bit(15) {
        return None;
    }
    if w.bit(10) {
        // Copies of lanes.
        if w.bits(22, 2) != 0 {
            return None;
        }
        let (r, op) = (if n == 31 { ZR } else { n }, w.bits(11, 4));
        let (l, i) = element(w.bits(16, 5))?;
        return match (u, op) {
            (true, _) if full => Some(Simd::Insert { l, d, to: i, n, i: op as u8 >> l as u8 }),
            (false, 0) if full || l != Lane::L64 => Some(Simd::Spread { l, size, d, n, i }),
            (false, 1) if full || l != Lane::L64 => Some(Simd::SpreadFrom { l, size, d, r }),
            (false, 3) if full => Some(Simd::InsertFrom { l, d, to: i, r }),
            (false, 5) if l < Lane::L32 || full && l == Lane::L32 => {
                Some(Simd::Take { l, i, signed: Some(full), r: general(d), n })
            }
            (false, 7) if full == (l == Lane::L64) => Some(Simd::Take { l, i, signed: None, r: general(d), n }),
            _ => None,
        };
    }
    if u {
        let at = w.bits(11, 4) as u8;
        return (w.bits(22, 2) == 0 && (full || at < 8)).then_some(Simd::Extract { size, at, d, n, m });
    }
    if !w.bit(11) {
        let table = Simd::Table { size, count: w.bits(13, 2) as u8 + 1, keep: w.bit(12), d, n, m };
        return (w.bits(22, 2) == 0).then_some(table);
    }
    use Permute::*;
    let op = [None, Some(Even), Some(TurnEven), Some(ZipLow), None, Some(Odd), Some(TurnOdd), Some(ZipHigh)];
    (full || l != Lane::L64).then_some(Simd::Permute { op: op[w.bits(12, 3) as usize]?, l, size, d, n, m })
}

fn general(r: u8) -> R {
    if r == SP { ZR } else { r }
}

/// Lanes for floating point, from the lower bit of the size.
fn float(w: Word) -> Lane {
    if w.bit(22) { Lane::L64 } else { Lane::L32 }
}

/// Integer operations on two vectors with the same lanes, by their number.
fn integer(op: u32, u: bool, l: Lane) -> Option<Same> {
    use Same::*;
    let (s, small) = (!u, l != Lane::L64);
    Some(match op {
        0 if small => HalfAdd(s),
        1 => AddFull(s),
        2 if small => HalfRound(s),
        3 => {
            let all = [[And, AndNot, Or, OrNot], [Xor, Choose, InsertTrue, InsertFalse]];
            all[usize::from(u)][l as usize]
        }
        4 if small => HalfSub(s),
        5 => SubFull(s),
        6 => Greater(s),
        7 => NotLess(s),
        8 => Shift(s),
        12 if small => Max(s),
        13 if small => Min(s),
        14 if small => Apart(s),
        15 if small => AddApart(s),
        16 => {
            if u {
                Sub
            } else {
                Add
            }
        }
        17 => {
            if u {
                Equal
            } else {
                Common
            }
        }
        18 if small => {
            if u {
                MulSub
            } else {
                MulAdd
            }
        }
        19 if small && s => Mul,
        _ => return None,
    })
}

/// The same for floating point.
fn floating(op: u32, u: bool, high: bool) -> Option<Same> {
    use Same::*;
    Some(match (op, u, high) {
        (24, false, false) => FMaxNumber,
        (24, false, true) => FMinNumber,
        (25, false, false) => FMulAdd,
        (25, false, true) => FMulSub,
        (26, false, false) => FAdd,
        (26, false, true) => FSub,
        (26, true, true) => FApart,
        (27, false, false) => FMulX,
        (27, true, false) => FMul,
        (28, false, false) => FEqual,
        (28, true, false) => FNotLess,
        (28, true, true) => FGreater,
        (29, true, false) => FNotLessAbs,
        (29, true, true) => FGreaterAbs,
        (30, false, false) => FMax,
        (30, false, true) => FMin,
        (31, false, false) => ReciprocalStep,
        (31, false, true) => RootStep,
        (31, true, false) => FDiv,
        _ => return None,
    })
}

fn same(w: Word, size: Size) -> Option<Simd> {
    let (u, l, op) = (w.bit(29), LANES[w.bits(22, 2) as usize], w.bits(11, 5));
    let [d, n, m] = [0, 5, 16].map(|i| w.bits(i, 5) as u8);
    // There are no vectors of one lane.
    let fits = |l| l != Lane::L64 || size == Size::Full;
    if op >= 24 {
        let (l, high) = (float(w), w.bit(23));
        let join = match (op, u, high) {
            (24, true, false) => Some(Join::FMaxNumber),
            (24, true, true) => Some(Join::FMinNumber),
            (26, true, false) => Some(Join::FAdd),
            (30, true, false) => Some(Join::FMax),
            (30, true, true) => Some(Join::FMin),
            _ => None,
        };
        if !fits(l) {
            return None;
        }
        return match join {
            Some(op) => Some(Simd::Pairs { op, l, size, d, n, m }),
            None => Some(Simd::Same { op: floating(op, u, high)?, l, size, d, n, m: With::Reg(m) }),
        };
    }
    let join = match op {
        20 => Some(Join::Max(!u)),
        21 => Some(Join::Min(!u)),
        23 if !u => Some(Join::Add),
        _ => None,
    };
    match join {
        Some(op) if fits(l) && (l != Lane::L64 || op == Join::Add) => Some(Simd::Pairs { op, l, size, d, n, m }),
        Some(_) => None,
        // Of the logical ones, the size is a part of the operation.
        None if op == 3 || fits(l) => Some(Simd::Same { op: integer(op, u, l)?, l, size, d, n, m: With::Reg(m) }),
        None => None,
    }
}

fn different(w: Word) -> Option<Simd> {
    let (high, signed) = (w.bit(30), !w.bit(29));
    let (l, op) = (LANES[w.bits(22, 2) as usize], w.bits(12, 4));
    let [d, n, m] = [0, 5, 16].map(|i| w.bits(i, 5) as u8);
    if l == Lane::L64 {
        return None;
    }
    let (wide, op) = match op {
        0 => (false, Long::Add),
        1 => (true, Long::Add),
        2 => (false, Long::Sub),
        3 => (true, Long::Sub),
        4 | 6 => return Some(Simd::Upper { sub: op == 6, round: !signed, l, high, d, n, m }),
        5 => (false, Long::AddApart),
        7 => (false, Long::Apart),
        8 => (false, Long::MulAdd),
        10 => (false, Long::MulSub),
        12 => (false, Long::Mul),
        _ => return None,
    };
    Some(Simd::Long { op, signed, wide, l, high, d, n, m: With::Reg(m) })
}

/// Operations on one vector that exist for vectors and for the lowest lane.
fn one_of(w: Word) -> Option<(Misc, Lane)> {
    let (u, op, high) = (w.bit(29), w.bits(12, 5), w.bit(23));
    let l = LANES[w.bits(22, 2) as usize];
    let (s, f) = (!u, float(w));
    use Misc::*;
    Some(match (op, u, high) {
        (8, false, _) => (Greater, l),
        (8, true, _) => (NotLess, l),
        (9, false, _) => (Equal, l),
        (9, true, _) => (NotGreater, l),
        (10, false, _) => (Less, l),
        (11, false, _) => (Abs, l),
        (11, true, _) => (Neg, l),
        (12, false, true) => (FGreater, f),
        (12, true, true) => (FNotLess, f),
        (13, false, true) => (FEqual, f),
        (13, true, true) => (FNotGreater, f),
        (14, false, true) => (FLess, f),
        (26 | 27, ..) => (ToInt(MODES[(op as usize - 26) << 1 | usize::from(high)], s, 0), f),
        (28, _, false) => (ToInt(Round::Away, s, 0), f),
        (29, _, false) => (FromInt(s, 0), f),
        (29, false, true) => (Reciprocal, f),
        (29, true, true) => (Root, f),
        _ => return None,
    })
}

fn misc(w: Word, size: Size) -> Option<Simd> {
    let (u, op, high) = (w.bit(29), w.bits(12, 5), w.bit(23));
    let l = LANES[w.bits(22, 2) as usize];
    let [d, n] = [0, 5].map(|i| w.bits(i, 5) as u8);
    let (s, f, full) = (!u, float(w), size == Size::Full);
    use Misc::*;
    let narrow = |fit| Some(Simd::Narrow { fit, shift: 0, round: false, l, high: full, one: false, d, n });
    let (op, l) = match (op, u) {
        (0, _) => (Reverse(if u { Lane::L32 } else { Lane::L64 }), l),
        (1, false) => (Reverse(Lane::L16), l),
        (2, _) => (PairSum(s), l),
        (6, _) => (AddPairSum(s), l),
        (4, false) => (LeadingSigns, l),
        (4, true) => (LeadingZeros, l),
        (5, false) if l == Lane::L8 => (CountBits, l),
        (5, true) if l == Lane::L8 => (Not, l),
        (5, true) if l == Lane::L16 => (ReverseBits, Lane::L8),
        (18 | 20, _) if l == Lane::L64 => return None,
        (18, false) => return narrow(None),
        (18, true) => return narrow(Some((true, false))),
        (20, _) => return narrow(Some((s, s))),
        (19, true) if l != Lane::L64 => {
            return Some(Simd::Widen { signed: false, shift: l.bits() as u8, l, high: full, d, n });
        }
        (22, false) if !high => {
            let from = if f == Lane::L64 { Lane::L64 } else { Lane::L32 };
            return Some(Simd::NarrowFloat { from, high: full, d, n });
        }
        (23, false) if !high => return Some(Simd::WidenFloat { to: f, high: full, d, n }),
        (15, false) if high => (FAbs, f),
        (15, true) if high => (FNeg, f),
        (31, true) if high => (FSqrt, f),
        (24 | 25, false) => (FRound(MODES[(op as usize - 24) << 1 | usize::from(high)]), f),
        (24, true) if !high => (FRound(Round::Away), f),
        // By the control register.
        (25, true) => (FRound(Round::Nearest), f),
        _ => one_of(w)?,
    };
    let least = match op {
        Reverse(group) if l >= group => return None,
        PairSum(_) | AddPairSum(_) | LeadingSigns | LeadingZeros if l == Lane::L64 => return None,
        _ => l,
    };
    (full || least != Lane::L64).then_some(Simd::Misc { op, l, size, d, n })
}

fn across(w: Word, size: Size) -> Option<Simd> {
    let (u, high) = (w.bit(29), w.bit(23));
    let mut l = LANES[w.bits(22, 2) as usize];
    let op = match (w.bits(12, 5), u) {
        (3, _) => Join::AddLong(!u),
        (10, _) => Join::Max(!u),
        (26, _) => Join::Min(!u),
        (27, false) => Join::Add,
        (op @ (12 | 15), true) if size == Size::Full && !w.bit(22) => {
            l = Lane::L32;
            match (op, high) {
                (12, false) => Join::FMaxNumber,
                (12, true) => Join::FMinNumber,
                (_, false) => Join::FMax,
                _ => Join::FMin,
            }
        }
        _ => return None,
    };
    let fits = l < Lane::L32 || l == Lane::L32 && size == Size::Full;
    fits.then_some(Simd::Across { op, l, size, d: w.bits(0, 5) as u8, n: w.bits(5, 5) as u8 })
}

fn by_lane(w: Word, size: Size) -> Option<Simd> {
    let (u, l, op) = (w.bit(29), LANES[w.bits(22, 2) as usize], w.bits(12, 4));
    let [d, n] = [0, 5].map(|i| w.bits(i, 5) as u8);
    let high = w.bit(30);
    if let (1 | 5, false) | (9, _) = (op, u) {
        let l = precision_high(w)?;
        let m = indexed(w, l)?;
        let op = match (op, u) {
            (1, _) => Same::FMulAdd,
            (5, _) => Same::FMulSub,
            (_, false) => Same::FMul,
            _ => Same::FMulX,
        };
        return (l != Lane::L64 || size != Size::Half).then_some(Simd::Same { op, l, size, d, n, m });
    }
    if !matches!(l, Lane::L16 | Lane::L32) || size == Size::One {
        return None;
    }
    let m = indexed(w, l)?;
    let long = |op| Some(Simd::Long { op, signed: !u, wide: false, l, high, d, n, m });
    let op = match (op, u) {
        (0, true) => Same::MulAdd,
        (4, true) => Same::MulSub,
        (8, false) => Same::Mul,
        (2, _) => return long(Long::MulAdd),
        (6, _) => return long(Long::MulSub),
        (10, _) => return long(Long::Mul),
        _ => return None,
    };
    Some(Simd::Same { op, l, size, d, n, m })
}

/// Single or double precision where the upper bit of the size has to be set.
fn precision_high(w: Word) -> Option<Lane> {
    w.bit(23).then(|| float(w))
}

fn shift(w: Word, size: Size) -> Option<Simd> {
    let (u, high, op) = (w.bit(29), w.bit(30), w.bits(11, 5));
    let [d, n] = [0, 5].map(|i| w.bits(i, 5) as u8);
    let x = w.bits(16, 7);
    let l = LANES[(x.ilog2() - 3) as usize];
    let (left, right) = ((x - l.bits()) as u8, (2 * l.bits() - x) as u8);
    let (one, float) = (size == Size::One, matches!(l, Lane::L32 | Lane::L64));
    // Only the narrowing ones have small lanes for a single number, and those have no lanes of 64 bits.
    let narrows = (16..20).contains(&op);
    if narrows || op == 20 {
        if l == Lane::L64 || one && (op == 20 || op < 18 && !u) {
            return None;
        }
        let round = op & 1 != 0;
        return Some(match op {
            20 => Simd::Widen { signed: !u, shift: left, l, high, d, n },
            _ => {
                let fit = match (op, u) {
                    (16 | 17, false) => None,
                    (16 | 17, true) => Some((true, false)),
                    _ => Some((!u, !u)),
                };
                Simd::Narrow { fit, shift: right, round, l, high: high && !one, one, d, n }
            }
        });
    }
    if size == Size::Half && l == Lane::L64 {
        return None;
    }
    if one && l != Lane::L64 && !(op >= 28 && float) {
        return None;
    }
    let by = right;
    Some(match (op, u) {
        (0 | 2 | 4 | 6, _) => Simd::Right { signed: !u, round: op & 4 != 0, add: op & 2 != 0, l, size, by, d, n },
        (8, true) => Simd::InsertRight { l, size, by, d, n },
        (10, true) => Simd::InsertLeft { l, size, by: left, d, n },
        (10, false) => Simd::Left { l, size, by: left, d, n },
        (28, _) if float => Simd::Misc { op: Misc::FromInt(!u, by), l, size, d, n },
        (31, _) if float => Simd::Misc { op: Misc::ToInt(Round::Zero, !u, by), l, size, d, n },
        _ => return None,
    })
}

fn constant(w: Word, size: Size) -> Option<Simd> {
    let (op, mode, d) = (w.bit(29), w.bits(12, 4), w.bits(0, 5) as u8);
    let x = w.bits(16, 3) << 5 | w.bits(5, 5);
    let half = |x: u128| if size == Size::Full { x } else { x as u64 as u128 };
    if w.bit(11) {
        return None;
    }
    let x64 = u64::from(x);
    let value = match mode {
        0..8 => every(Lane::L32, x64 << (8 * (mode >> 1))),
        8..12 => every(Lane::L16, x64 << (8 * (mode >> 1 & 1))),
        12 => every(Lane::L32, x64 << 8 | 0xff),
        13 => every(Lane::L32, x64 << 16 | 0xffff),
        14 if !op => every(Lane::L8, x64),
        14 => every(Lane::L64, (0..8).filter(|i| x >> i & 1 != 0).fold(0, |all, i| all | 0xff << (i * 8))),
        _ if !op => every(Lane::L32, number(Lane::L32, x)),
        _ if size == Size::Full => every(Lane::L64, number(Lane::L64, x)),
        _ => return None,
    };
    // Odd modes below 12 change the register.
    Some(match (mode < 12 && mode & 1 != 0, op) {
        (true, false) => Simd::SetBits { size, d, value: half(value) },
        (true, true) => Simd::ClearBits { size, d, value: half(value) },
        (false, true) if mode < 14 => Simd::Set { d, value: half(!value) },
        _ => Simd::Set { d, value: half(value) },
    })
}

/// Instructions on the lowest lane, with the operations of vectors.
fn lowest(w: Word) -> Option<Simd> {
    let (u, l) = (w.bit(29), LANES[w.bits(22, 2) as usize]);
    let [d, n, m] = [0, 5, 16].map(|i| w.bits(i, 5) as u8);
    let size = Size::One;
    if w.bit(24) {
        if !w.bit(10) {
            return by_lane(w, size);
        }
        return if w.bit(23) || w.bits(19, 4) == 0 { None } else { shift(w, size) };
    }
    if !w.bit(21) {
        // The copy of a lane.
        if u || w.bits(22, 2) != 0 || w.bits(10, 6) != 1 {
            return None;
        }
        let (l, i) = element(w.bits(16, 5))?;
        return Some(Simd::Spread { l, size, d, n, i });
    }
    if w.bit(10) {
        let op = w.bits(11, 5);
        let (op, l) = match op {
            27 | 28 | 29 | 31 => {
                (floating(op, u, w.bit(23)).filter(|op| !matches!(op, Same::FMul | Same::FDiv))?, float(w))
            }
            26 if u && w.bit(23) => (Same::FApart, float(w)),
            1 | 5 => (integer(op, u, l)?, l),
            6..=8 | 16 | 17 if l == Lane::L64 => (integer(op, u, l)?, l),
            _ => return None,
        };
        return Some(Simd::Same { op, l, size, d, n, m: With::Reg(m) });
    }
    if !w.bit(11) {
        return None;
    }
    match w.bits(17, 4) {
        0 => match (w.bits(12, 5), u) {
            (18, true) | (20, _) if l != Lane::L64 => {
                let fit = if w.bits(12, 5) == 18 { Some((true, false)) } else { Some((!u, !u)) };
                Some(Simd::Narrow { fit, shift: 0, round: false, l, high: false, one: true, d, n })
            }
            _ => {
                let (op, l) = one_of(w)?;
                let integer = matches!(
                    op,
                    Misc::Greater | Misc::NotLess | Misc::Equal | Misc::NotGreater | Misc::Less | Misc::Abs | Misc::Neg
                );
                (!integer || l == Lane::L64).then_some(Simd::Misc { op, l, size, d, n })
            }
        },
        8 => {
            let (op, l) = match (w.bits(12, 5), u, w.bit(23)) {
                (27, false, _) if l == Lane::L64 => (Join::Add, l),
                (12, true, false) => (Join::FMaxNumber, float(w)),
                (12, true, true) => (Join::FMinNumber, float(w)),
                (13, true, false) => (Join::FAdd, float(w)),
                (15, true, false) => (Join::FMax, float(w)),
                (15, true, true) => (Join::FMin, float(w)),
                _ => return None,
            };
            Some(Simd::Pair { op, l, d, n })
        }
        _ => None,
    }
}
