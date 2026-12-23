//! Floating point by the letter of the architecture, on bit patterns: for the interpreter, and for what compiled code calls.
//!
//! The processor rounds as the emulator has told it, which must be to nearest. Exceptions are not recorded.

/// A format: whether it is double precision. Single-precision numbers are in the lower half.
pub(crate) type Double = bool;

fn infinity(double: Double) -> u64 {
    if double { 0x7ff << 52 } else { 0xff << 23 }
}

fn sign(double: Double) -> u64 {
    if double { 1 << 63 } else { 1 << 31 }
}

fn quiet(double: Double) -> u64 {
    if double { 1 << 51 } else { 1 << 22 }
}

/// The NaN of operations without one among their operands.
fn default(double: Double) -> u64 {
    infinity(double) | quiet(double)
}

pub(crate) fn is_nan(double: Double, x: u64) -> bool {
    x & !sign(double) > infinity(double)
}

fn is_signaling(double: Double, x: u64) -> bool {
    is_nan(double, x) && x & quiet(double) == 0
}

/// The NaN that comes out if one of these is NaN.
fn pick(double: Double, from: &[u64]) -> Option<u64> {
    let signaling = from.iter().find(|&&x| is_signaling(double, x));
    let any = signaling.or(from.iter().find(|&&x| is_nan(double, x)));
    any.map(|x| x | quiet(double))
}

fn single(x: u64) -> f32 {
    f32::from_bits(x as u32)
}

fn wide(x: u64) -> f64 {
    f64::from_bits(x)
}

fn or_default(double: Double, x: u64) -> u64 {
    if is_nan(double, x) { default(double) } else { x }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Op {
    Add,
    Sub,
    Mul,
    /// Zero times infinity is 2, with the sign of the product.
    MulX,
    Div,
    Max,
    Min,
    MaxNumber,
    MinNumber,
}

pub(crate) fn negate(double: Double, x: u64) -> u64 {
    x ^ sign(double)
}

pub(crate) fn absolute(double: Double, x: u64) -> u64 {
    x & !sign(double)
}

pub(crate) fn two(double: Double, op: Op, mut a: u64, mut b: u64) -> u64 {
    if let Op::MaxNumber | Op::MinNumber = op {
        let least = infinity(double) | if op == Op::MaxNumber { sign(double) } else { 0 };
        let quiet = [a, b].map(|x| is_nan(double, x) && !is_signaling(double, x));
        match quiet {
            [true, false] => a = least,
            [false, true] => b = least,
            _ => {}
        }
    }
    if let Some(nan) = pick(double, &[a, b]) {
        return nan;
    }
    let (positive, zero) = ([a, b].map(|x| x & sign(double) == 0), [a, b].map(|x| absolute(double, x) == 0));
    let infinite = [a, b].map(|x| absolute(double, x) == infinity(double));
    if op == Op::MulX && (infinite[0] && zero[1] || infinite[1] && zero[0]) {
        let two = if double { 2f64.to_bits() } else { 2f32.to_bits().into() };
        return two | (a ^ b) & sign(double);
    }
    let less = if double { wide(a) < wide(b) } else { single(a) < single(b) };
    match op {
        // Zeros differ by their sign.
        Op::Max | Op::MaxNumber if zero == [true; 2] => return if positive[0] { a } else { b },
        Op::Min | Op::MinNumber if zero == [true; 2] => return if positive[0] { b } else { a },
        Op::Max | Op::MaxNumber => return if less { b } else { a },
        Op::Min | Op::MinNumber => return if less { a } else { b },
        _ => {}
    }
    macro_rules! compute {
        ($a:expr, $b:expr) => {
            match op {
                Op::Add => $a + $b,
                Op::Sub => $a - $b,
                Op::Div => $a / $b,
                _ => $a * $b,
            }
            .to_bits()
            .into()
        };
    }
    or_default(double, if double { compute!(wide(a), wide(b)) } else { compute!(single(a), single(b)) })
}

/// `sum + a * b`, rounded once.
pub(crate) fn add_product(double: Double, sum: u64, a: u64, b: u64) -> u64 {
    let zero = |x| absolute(double, x) == 0;
    let infinite = |x| absolute(double, x) == infinity(double);
    let invalid = infinite(a) && zero(b) || infinite(b) && zero(a);
    if invalid && is_nan(double, sum) && !is_signaling(double, sum) {
        return default(double);
    }
    if let Some(nan) = pick(double, &[sum, a, b]) {
        return nan;
    }
    let r = if double {
        wide(a).mul_add(wide(b), wide(sum)).to_bits()
    } else {
        single(a).mul_add(single(b), single(sum)).to_bits().into()
    };
    or_default(double, r)
}

/// `2 - a * b`, or half of `3 - a * b`, rounded once.
pub(crate) fn step(double: Double, root: bool, a: u64, b: u64) -> u64 {
    let a = negate(double, a);
    if let Some(nan) = pick(double, &[a, b]) {
        return nan;
    }
    let number = |x: f64| if double { x.to_bits() } else { (x as f32).to_bits().into() };
    let zero = |x| absolute(double, x) == 0;
    let infinite = |x| absolute(double, x) == infinity(double);
    if infinite(a) && zero(b) || infinite(b) && zero(a) {
        return number(if root { 1.5 } else { 2.0 });
    }
    if !root {
        return add_product(double, number(2.0), a, b);
    }
    // Halving is exact unless the result is tiny, which a sum with 3 cannot be: its last place is much larger.
    let r = add_product(double, number(3.0), a, b);
    // But the sum may be too large where half of it is not.
    if infinite(r) && !infinite(a) && !infinite(b) {
        return add_product(double, number(1.5), two(double, Op::Mul, a, number(0.5)), b);
    }
    two(double, Op::Mul, r, number(0.5))
}

pub(crate) fn root(double: Double, x: u64) -> u64 {
    if let Some(nan) = pick(double, &[x]) {
        return nan;
    }
    or_default(double, if double { wide(x).sqrt().to_bits() } else { single(x).sqrt().to_bits().into() })
}

/// Less, equal, greater, or none of them.
pub(crate) fn compare(double: Double, a: u64, b: u64) -> Option<std::cmp::Ordering> {
    if double { wide(a).partial_cmp(&wide(b)) } else { single(a).partial_cmp(&single(b)) }
}

/// Whether to round up, after cutting off a number. `odd` is the last bit that stays, and `rest` compares what was cut off
/// with half of that.
type Decide = fn(negative: bool, odd: bool, rest: std::cmp::Ordering, exact: bool) -> bool;

/// To nearest with ties to even, up, down, towards zero, and to nearest with ties away from zero.
pub(crate) const ROUND: [Decide; 5] = [
    |_, odd, rest, _| rest.is_gt() || rest.is_eq() && odd,
    |negative, _, _, exact| !negative && !exact,
    |negative, _, _, exact| negative && !exact,
    |_, _, _, _| false,
    |_, _, rest, _| rest.is_ge(),
];

/// A finite number as its sign, its digits, and the power of two they count.
fn parts(double: Double, x: u64) -> (bool, u64, i32) {
    let (digits, bias) = if double { (52, 1075) } else { (23, 150) };
    let exponent = (absolute(double, x) >> digits) as i32;
    let rest = x & ((1 << digits) - 1);
    let whole = if exponent == 0 { rest } else { rest | 1 << digits };
    (x & sign(double) != 0, whole, exponent.max(1) - bias)
}

/// The digits as a whole number, moved by `power`.
fn whole(negative: bool, digits: u64, power: i32, how: Decide) -> u128 {
    if power >= 0 {
        // Larger than anything it is compared with.
        return u128::from(digits) << power.min(70);
    }
    let down = -power as u32;
    let kept = if down > 63 { 0 } else { digits >> down };
    // Twice the part that was cut off, compared with one.
    let twice = u128::from(digits) << 1;
    let one = 1u128 << down.min(100);
    let rest = (twice - (u128::from(kept) << (down.min(100) + 1))).cmp(&one);
    let exact = u128::from(digits) == u128::from(kept) << down.min(100);
    u128::from(kept) + u128::from(how(negative, kept & 1 != 0, rest, exact))
}

/// The closest integer of so many bits to `x * 2^point`, after rounding.
pub(crate) fn to_int(double: Double, x: u64, how: Decide, signed: bool, bits: u32, point: u32) -> u64 {
    if is_nan(double, x) {
        return 0;
    }
    let (negative, digits, power) = parts(double, x);
    let huge = absolute(double, x) == infinity(double);
    let size = if huge { 1 << 100 } else { whole(negative, digits, power + point as i32, how) } as i128;
    let value = if negative { -size } else { size };
    let (least, most) =
        if signed { (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1) } else { (0, (1i128 << bits) - 1) };
    value.clamp(least, most) as u64 & (u64::MAX >> (64 - bits))
}

/// An integer of 64 bits, with or without a sign, divided by `2^point`.
pub(crate) fn from_int(double: Double, x: u64, signed: bool, point: u32) -> u64 {
    macro_rules! compute {
        ($f:ty) => {{
            let r = if signed { x as i64 as $f } else { x as $f };
            (r / (2.0 as $f).powi(point as i32)).to_bits().into()
        }};
    }
    if double { compute!(f64) } else { compute!(f32) }
}

/// The closest whole number.
pub(crate) fn round(double: Double, x: u64, how: Decide) -> u64 {
    if let Some(nan) = pick(double, &[x]) {
        return nan;
    }
    let (negative, digits, power) = parts(double, x);
    // Infinity, or without anything behind the point.
    if power >= 0 {
        return x;
    }
    let size = whole(negative, digits, power, how) as u64;
    let r = if double { (size as f64).to_bits() } else { (size as f32).to_bits().into() };
    r | x & sign(double)
}

/// The formats that conversions know, by the number of digits behind the point and the number of bits in the exponent.
const FORMATS: [(u32, u32); 3] = [(10, 5), (23, 8), (52, 11)];

/// From one format to another: 0 is half, 1 is single, and 2 is double precision.
pub(crate) fn convert(from: usize, to: usize, x: u64) -> u64 {
    let ((digits, exponents), (to_digits, to_exponents)) = (FORMATS[from], FORMATS[to]);
    let negative = x >> (digits + exponents) & 1;
    let sign = negative << (to_digits + to_exponents);
    let (exponent, rest) = (x >> digits & ((1 << exponents) - 1), x & ((1 << digits) - 1));
    let infinity = ((1u64 << to_exponents) - 1) << to_digits;
    if exponent == (1 << exponents) - 1 {
        if rest == 0 {
            return sign | infinity;
        }
        // The first digits of a NaN survive, and it becomes quiet.
        let rest = if to_digits > digits { rest << (to_digits - digits) } else { rest >> (digits - to_digits) };
        return sign | infinity | 1 << (to_digits - 1) | rest;
    }
    if exponent == 0 && rest == 0 {
        return sign;
    }
    let whole = if exponent == 0 { rest } else { rest | 1 << digits };
    let power = exponent.max(1) as i32 - (1 << (exponents - 1)) + 1 - digits as i32;
    // The power of two of the first digit, and of the last one that the result can have.
    let first = power + 63 - whole.leading_zeros() as i32;
    let least = 2 - (1 << (to_exponents - 1));
    let last = first.max(least) - to_digits as i32;
    let size = self::whole(negative != 0, whole, power - last, ROUND[0]) as u64;
    if size == 0 {
        return sign;
    }
    // Digits that round up may reach the exponent, which is then right as well.
    let exponent = (first.max(least) - least) as u64;
    let r = (exponent << to_digits) + size;
    // Only a tiny number has no leading digit. The others count theirs in the exponent.
    sign | if r >= infinity { infinity } else { r }
}

/// The estimate of `1 / x`, good for 8 bits.
pub(crate) fn reciprocal(double: Double, x: u64) -> u64 {
    if let Some(nan) = pick(double, &[x]) {
        return nan;
    }
    let (digits, bias) = if double { (52, 1023i64) } else { (23, 127) };
    let (negative, size) = (x & sign(double), absolute(double, x));
    if size == infinity(double) {
        return negative;
    }
    // Too small: the result is infinite.
    if size < 1 << (digits - 2) {
        return negative | infinity(double);
    }
    let mut exponent = (size >> digits) as i64;
    let mut rest = size & ((1 << digits) - 1);
    if exponent == 0 {
        // Tiny numbers get their first digits.
        if rest >> (digits - 1) == 0 {
            exponent = -1;
            rest <<= 2;
        } else {
            rest <<= 1;
        }
        rest &= (1 << digits) - 1;
    }
    let scaled = 256 + (rest >> (digits - 8));
    // The number and its reciprocal are the middles of steps.
    let a = scaled * 2 + 1;
    let estimate = ((1 << 19) / a).div_ceil(2);
    let mut result = (estimate & 255) << (digits - 8);
    let mut to = 2 * bias - 1 - exponent;
    if to <= 0 {
        // A tiny result.
        result = (result | 1 << digits) >> (1 - to);
        to = 0;
    }
    negative | (to as u64) << digits | result
}

/// The estimate of one over the square root of `x`, good for 8 bits.
pub(crate) fn root_reciprocal(double: Double, x: u64) -> u64 {
    if let Some(nan) = pick(double, &[x]) {
        return nan;
    }
    let (digits, bias) = if double { (52, 1023i64) } else { (23, 127) };
    let (negative, size) = (x & sign(double), absolute(double, x));
    if size == 0 {
        return negative | infinity(double);
    }
    if negative != 0 {
        return default(double);
    }
    if size == infinity(double) {
        return 0;
    }
    let mut exponent = (size >> digits) as i64;
    let mut rest = size & ((1 << digits) - 1);
    if exponent == 0 {
        let zeros = i64::from(rest.leading_zeros()) - (63 - digits);
        rest = rest << zeros & ((1 << digits) - 1);
        exponent = 1 - zeros;
    }
    let odd = exponent & 1 != 0;
    // From 0.25 on, in steps of 1/512, and from 0.5 on, in steps of 1/256.
    let scaled = if odd { 128 + (rest >> (digits - 7)) } else { 256 + (rest >> (digits - 8)) };
    let to = (3 * bias - 1 - exponent) >> 1;
    (to as u64) << digits | u64::from(ROOTS[scaled as usize]) << (digits - 8)
}

/// The digits of the estimates for [`root_reciprocal`]. Games ask for thousands of them in a frame.
const ROOTS: [u8; 512] = {
    let mut all = [0; 512];
    let mut scaled = 128;
    while scaled < 512 {
        let a = if scaled < 256 { scaled * 2 + 1 } else { (scaled & !1 | 1) * 2 };
        let mut b: usize = 512;
        while a * (b + 1) * (b + 1) < 1 << 28 {
            b += 1;
        }
        all[scaled] = (b.div_ceil(2) & 255) as u8;
        scaled += 1;
    }
    all
};
