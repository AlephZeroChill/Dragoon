//! What arithmetic means. The evaluator and the constant folder share these, so folding cannot disagree with running.
//! Values are held zero-extended in a `u64`, and vectors in a `u128`.

use crate::guest::NanRule;
use crate::ir::{Bin, Cast, Cmp, Function, Lane, Op, Type, Un, VBin, VShift, VUn, Value};

/// `a op b` in type `ty`, which is not a vector.
pub fn bin(rule: NanRule, op: Bin, ty: Type, a: u64, b: u64) -> u64 {
    let (sa, sb) = (ty.signed(a), ty.signed(b));
    let w = ty.bits();
    let n = (b % u64::from(w)) as u32;
    if let Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv = op {
        let r = match ty {
            Type::I32 => {
                let (a, b) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
                let r = match op {
                    Bin::FAdd => a + b,
                    Bin::FSub => a - b,
                    Bin::FMul => a * b,
                    _ => a / b,
                };
                r.to_bits().into()
            }
            _ => {
                let (a, b) = (f64::from_bits(a), f64::from_bits(b));
                let r = match op {
                    Bin::FAdd => a + b,
                    Bin::FSub => a - b,
                    Bin::FMul => a * b,
                    _ => a / b,
                };
                r.to_bits()
            }
        };
        return fix_nan(rule, ty, &[a, b], r);
    }
    ty.cut(match op {
        Bin::Add => a.wrapping_add(b),
        Bin::Sub => a.wrapping_sub(b),
        Bin::Mul => a.wrapping_mul(b),
        Bin::MulHiS => ((i128::from(sa) * i128::from(sb)) >> w) as u64,
        Bin::MulHiU => ((u128::from(a) * u128::from(b)) >> w) as u64,
        Bin::DivS if b == 0 => 0,
        Bin::DivS => sa.wrapping_div(sb) as u64,
        Bin::DivU => a.checked_div(b).unwrap_or(0),
        Bin::RemS if b == 0 => a,
        Bin::RemS => sa.wrapping_rem(sb) as u64,
        Bin::RemU => a.checked_rem(b).unwrap_or(a),
        Bin::And => a & b,
        Bin::Or => a | b,
        Bin::Xor => a ^ b,
        Bin::Shl => a << n,
        Bin::ShrS => (sa >> n) as u64,
        Bin::ShrU => a >> n,
        Bin::Rotr if n == 0 => a,
        Bin::Rotr => (a >> n) | (a << (w - n)),
        Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv => unreachable!(),
    })
}

/// `a * b + c`, or `a * b - c` if `sub`, for operands of type `ty`, rounded once to type `to`.
pub fn fma(rule: NanRule, sub: bool, (ty, to): (Type, Type), a: u64, b: u64, c: u64) -> u64 {
    let r = match ty {
        Type::I32 => {
            let [a, b, c] = [a, b, c].map(|x| f32::from_bits(x as u32));
            a.mul_add(b, if sub { -c } else { c }).to_bits().into()
        }
        _ => {
            let [a, b, c] = [a, b, c].map(f64::from_bits);
            a.mul_add(b, if sub { -c } else { c }).to_bits()
        }
    };
    let r = match rule {
        NanRule::First => fix_nan(rule, ty, &[a, b, c], r),
        NanRule::Signaling => {
            let quiet = is_nan(ty, c) && c & format(ty).1 != 0;
            let default =
                quiet && ![a, b].into_iter().any(|x| is_nan(ty, x)) && is_nan(ty, bin(rule, Bin::FMul, ty, a, b));
            fix_nan(rule, ty, &[c, a, b][if default { 3 } else { 0 }..], r)
        }
    };
    if ty == to {
        return r;
    }
    // This is rounded already, and rounding again may go the wrong way from the middle between two single numbers. It
    // cannot if the lowest bit says that something is missing. So take the odd one of the two numbers around the exact one.
    let finite = |x| !is_nan(ty, x) && x << 1 >> 53 != 0x7ff;
    let error = if r << 1 != 0 && [a, b, c, r].into_iter().all(finite) { missing(sub, a, b, c, r) } else { 0 };
    let odd = match (r & 1, error) {
        (1, _) | (_, 0) => r,
        _ if (error > 0) == (r >> 63 == 0) => r + 1,
        _ => r - 1,
    };
    cast(Cast::FToF, ty, to, odd)
}

/// The sign of `a * b + c - r`, or with `- c`, worked out with whole numbers. All of them are finite.
fn missing(sub: bool, a: u64, b: u64, c: u64, r: u64) -> i32 {
    // The sign, a whole number and a power of two.
    let parts = |x: u64| {
        let (exponent, rest) = ((x >> 52 & 0x7ff) as i32, x & ((1 << 52) - 1));
        let sign = if x >> 63 == 1 { -1i64 } else { 1 };
        if exponent == 0 { (sign, rest, -1074) } else { (sign, rest | 1 << 52, exponent - 1075) }
    };
    let ((sa, ma, ea), (sb, mb, eb), (sc, mc, ec), (sr, mr, er)) = (parts(a), parts(b), parts(c), parts(r));
    let product = (sa * sb, u128::from(ma) * u128::from(mb), ea + eb);
    // Digits of 32 bits. The first one stands for 2^-2200, which is below everything here.
    let mut digits = [0i64; 142];
    for (sign, m, e) in [product, (if sub { -sc } else { sc }, mc.into(), ec), (-sr, mr.into(), er)] {
        let shift = (e + 2200) as usize;
        for i in 0..4 {
            let part = u64::from((m >> (32 * i)) as u32) << (shift % 32);
            digits[shift / 32 + i] += sign * (part & 0xffff_ffff) as i64;
            digits[shift / 32 + i + 1] += sign * (part >> 32) as i64;
        }
    }
    let (mut carry, mut any) = (0, false);
    for d in digits {
        any |= (d + carry) & 0xffff_ffff != 0;
        carry = (d + carry) >> 32;
    }
    if carry < 0 { -1 } else { any.into() }
}

/// The result of `op`, of type `ty`, if all its operands are constants. Floating-point arithmetic stays, because only the
/// processor that runs the region knows how the emulator wants it done.
pub fn fold(f: &Function, op: Op, ty: Option<Type>) -> Option<u64> {
    let x = |v: Value| if let Op::Const(x) = f.inst(v).op { Some(x) } else { None };
    let of = |v: Value| f.inst(v).ty.unwrap();
    if ty == Some(Type::V128) {
        return None;
    }
    if let Op::Bin(Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv, ..)
    | Op::Cmp(Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn, ..)
    | Op::Un(Un::FSqrt | Un::FNearest | Un::FTrunc | Un::FCeil | Un::FFloor, _)
    | Op::Cast(Cast::FToF | Cast::SToF | Cast::FToS, _) = op
    {
        return None;
    }
    Some(match op {
        Op::Bin(op, a, b) => bin(NanRule::First, op, of(a), x(a)?, x(b)?),
        Op::Un(op, a) => un(NanRule::First, op, of(a), x(a)?),
        Op::Cast(op, a) => cast(op, of(a), ty?, x(a)?),
        Op::Cmp(op, a, b) => cmp(op, of(a), x(a)?, x(b)?).into(),
        Op::Select(c, a, b) => x(if x(c)? == 1 { a } else { b })?,
        _ => return None,
    })
}

/// Exponent bits and the quiet bit of a floating-point format.
fn format(ty: Type) -> (u64, u64) {
    if ty == Type::I32 { (0x7f80_0000, 1 << 22) } else { (0x7ff0 << 48, 1 << 51) }
}

fn is_nan(ty: Type, x: u64) -> bool {
    x & (ty.cut(u64::MAX) >> 1) > format(ty).0
}

/// `r`, computed from `from`, unless it is NaN: Rust does not promise which NaN an operation gives.
fn fix_nan(rule: NanRule, ty: Type, from: &[u64], r: u64) -> u64 {
    let (exponent, quiet) = format(ty);
    let mut nans = from.iter().copied().filter(|&x| is_nan(ty, x));
    let (found, sign) = match rule {
        NanRule::First => (nans.next(), 1 << (ty.bits() - 1)),
        NanRule::Signaling => (nans.clone().find(|x| x & quiet == 0).or_else(|| nans.next()), 0),
    };
    match found {
        Some(x) => x | quiet,
        None if is_nan(ty, r) => sign | exponent | quiet,
        None => r,
    }
}

/// `x` as a whole number. Rust's own function asks the processor, which may have been told to round in another way.
fn nearest(x: f64) -> f64 {
    let whole = x.trunc();
    let rest = (x - whole).abs();
    let away = rest > 0.5 || rest == 0.5 && whole % 2.0 != 0.0;
    if away { whole + 1f64.copysign(x) } else { whole }
}

/// `op a` in type `ty`, which is not a vector.
pub fn un(rule: NanRule, op: Un, ty: Type, a: u64) -> u64 {
    if let Un::FSqrt | Un::FNearest | Un::FTrunc | Un::FCeil | Un::FFloor = op {
        // Single precision is exact in double, and none of these round differently there.
        let x = if ty == Type::I32 { f32::from_bits(a as u32).into() } else { f64::from_bits(a) };
        let r = match op {
            Un::FSqrt => x.sqrt(),
            Un::FNearest => nearest(x),
            Un::FTrunc => x.trunc(),
            Un::FCeil => x.ceil(),
            _ => x.floor(),
        };
        return fix_nan(rule, ty, &[a], if ty == Type::I32 { (r as f32).to_bits().into() } else { r.to_bits() });
    }
    ty.cut(match op {
        Un::Clz => u64::from(a.leading_zeros() - (64 - ty.bits())),
        Un::SExt8 => a as i8 as u64,
        Un::SExt16 => a as i16 as u64,
        _ => unreachable!(),
    })
}

/// `a`, a value of type `from`, converted to `to`. Neither is a vector.
pub fn cast(op: Cast, from: Type, to: Type, a: u64) -> u64 {
    match op {
        Cast::ZExt => a,
        Cast::SExt => to.cut(from.signed(a) as u64),
        Cast::Trunc => to.cut(a),
        Cast::FToF if is_nan(from, a) => {
            // The sign and the upper payload bits stay.
            let (sign, payload) = (a >> (from.bits() - 1), a & ((format(from).0 & format(from).0.wrapping_neg()) - 1));
            let payload = if from == Type::I32 { payload << 29 } else { payload >> 29 };
            sign << (to.bits() - 1) | format(to).0 | format(to).1 | payload
        }
        Cast::FToF if from == Type::I32 => f64::from(f32::from_bits(a as u32)).to_bits(),
        Cast::FToF => (f64::from_bits(a) as f32).to_bits().into(),
        Cast::FWiden => widen(a as u32),
        Cast::FCut => cut(a).into(),
        Cast::SToF if to == Type::I32 => (from.signed(a) as f32).to_bits().into(),
        Cast::SToF => (from.signed(a) as f64).to_bits(),
        Cast::FToS => {
            let x = if from == Type::I32 { f32::from_bits(a as u32).into() } else { f64::from_bits(a) };
            to.cut(if to == Type::I32 { x as i32 as u64 } else { x as i64 as u64 })
        }
    }
}

/// [`Cast::FWiden`], without asking the processor.
pub fn widen(x: u32) -> u64 {
    let (sign, exponent, rest) = (u64::from(x >> 31) << 63, x >> 23 & 0xff, u64::from(x & 0x7f_ffff));
    let bits = match (exponent, rest) {
        (0, 0) => 0,
        // The highest bit becomes the one that a normal number does not show.
        (0, _) => {
            let up = rest.leading_zeros() - 40;
            u64::from(1023 - 126 - up) << 52 | (rest << up & 0x7f_ffff) << 29
        }
        (0xff, _) => 0x7ff << 52 | rest << 29,
        _ => u64::from(exponent + 1023 - 127) << 52 | rest << 29,
    };
    sign | bits
}

/// [`Cast::FCut`], without asking the processor.
pub fn cut(x: u64) -> u32 {
    let exponent = x >> 52 & 0x7ff;
    if (874..=896).contains(&exponent) {
        // Too small for a normal number, but not for the others.
        let whole = 1 << 23 | (x >> 29 & 0x7f_ffff) as u32;
        return ((x >> 63) as u32) << 31 | whole >> (897 - exponent);
    }
    (x >> 32) as u32 & 0xc000_0000 | (x >> 29) as u32 & 0x3fff_ffff
}

/// Whether `a op b` holds for values of type `ty`.
pub fn cmp(op: Cmp, ty: Type, a: u64, b: u64) -> bool {
    let float = |x| if ty == Type::I32 { f32::from_bits(x as u32).into() } else { f64::from_bits(x) };
    match op {
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
        Cmp::SLt => ty.signed(a) < ty.signed(b),
        Cmp::SLe => ty.signed(a) <= ty.signed(b),
        Cmp::ULt => a < b,
        Cmp::ULe => a <= b,
        Cmp::FEq => float(a) == float(b),
        Cmp::FLt => float(a) < float(b),
        Cmp::FLe => float(a) <= float(b),
        Cmp::FUn => is_nan(ty, a) || is_nan(ty, b),
    }
}

/// The lanes of a vector, zero-extended, from the lowest on.
pub fn lanes(l: Lane, x: u128) -> impl Iterator<Item = u64> + Clone {
    (0..l.count()).map(move |i| (x >> (i * l.bits())) as u64 & (u64::MAX >> (64 - l.bits())))
}

/// The vector with these lanes, each cut to its width. The rest is zero.
pub fn join(l: Lane, lanes: impl IntoIterator<Item = u64>) -> u128 {
    let one = |(i, x): (usize, u64)| u128::from(x & (u64::MAX >> (64 - l.bits()))) << (i as u32 * l.bits());
    lanes.into_iter().enumerate().map(one).fold(0, |a, b| a | b)
}

/// A lane, sign-extended.
fn signed(l: Lane, x: u64) -> i64 {
    ((x << (64 - l.bits())) as i64) >> (64 - l.bits())
}

/// `a op b` for each pair of lanes.
pub fn vbin(rule: NanRule, op: VBin, l: Lane, a: u128, b: u128) -> u128 {
    let mask = |x: bool| if x { u64::MAX } else { 0 };
    join(
        l,
        lanes(l, a).zip(lanes(l, b)).map(|(a, b)| {
            let (sa, sb) = (signed(l, a), signed(l, b));
            match op {
                VBin::Add => a.wrapping_add(b),
                VBin::Sub => a.wrapping_sub(b),
                VBin::Mul => a.wrapping_mul(b),
                VBin::MulLowS => (i64::from(a as i32) * i64::from(b as i32)) as u64,
                VBin::MulLowU => u64::from(a as u32) * u64::from(b as u32),
                VBin::MinS => sa.min(sb) as u64,
                VBin::MinU => a.min(b),
                VBin::MaxS => sa.max(sb) as u64,
                VBin::MaxU => a.max(b),
                VBin::Eq => mask(a == b),
                VBin::GtS => mask(sa > sb),
                VBin::Shl | VBin::ShrU if b >= l.bits().into() => 0,
                VBin::Shl => a << b,
                VBin::ShrU => a >> b,
                VBin::FAdd => bin(rule, Bin::FAdd, l.ty(), a, b),
                VBin::FSub => bin(rule, Bin::FSub, l.ty(), a, b),
                VBin::FMul => bin(rule, Bin::FMul, l.ty(), a, b),
                VBin::FDiv => bin(rule, Bin::FDiv, l.ty(), a, b),
                VBin::FMin => {
                    if cmp(Cmp::FLt, l.ty(), a, b) {
                        a
                    } else {
                        b
                    }
                }
                VBin::FMax => {
                    if cmp(Cmp::FLt, l.ty(), b, a) {
                        a
                    } else {
                        b
                    }
                }
                VBin::FEq => mask(cmp(Cmp::FEq, l.ty(), a, b)),
                VBin::FLt => mask(cmp(Cmp::FLt, l.ty(), a, b)),
                VBin::FLe => mask(cmp(Cmp::FLe, l.ty(), a, b)),
                VBin::FUn => mask(cmp(Cmp::FUn, l.ty(), a, b)),
            }
        }),
    )
}

/// `op a` for each lane.
pub fn vun(rule: NanRule, op: VUn, l: Lane, a: u128) -> u128 {
    if let VUn::WidenS | VUn::WidenU = op {
        let twice = Lane::ALL[l as usize + 1];
        let half = lanes(l, a).take(twice.count() as usize);
        return join(twice, half.map(|x| if op == VUn::WidenS { signed(l, x) as u64 } else { x }));
    }
    let ty = l.ty();
    join(
        l,
        lanes(l, a).map(|x| match op {
            VUn::Abs => signed(l, x).unsigned_abs(),
            VUn::FSqrt => un(rule, Un::FSqrt, ty, x),
            VUn::FNearest => un(rule, Un::FNearest, ty, x),
            VUn::FTrunc => un(rule, Un::FTrunc, ty, x),
            VUn::FCeil => un(rule, Un::FCeil, ty, x),
            VUn::FFloor => un(rule, Un::FFloor, ty, x),
            VUn::SToF => cast(Cast::SToF, ty, ty, x),
            VUn::FToS => cast(Cast::FToS, ty, ty, x),
            VUn::WidenS | VUn::WidenU => unreachable!(),
        }),
    )
}

/// Each lane shifted by `n`.
pub fn vshift(op: VShift, l: Lane, a: u128, n: u8) -> u128 {
    join(
        l,
        lanes(l, a).map(|x| match op {
            VShift::Shl => x << n,
            VShift::ShrS => (signed(l, x) >> n) as u64,
            VShift::ShrU => x >> n,
        }),
    )
}

/// [`fma`] for each lane.
pub fn vfma(rule: NanRule, l: Lane, sub: bool, a: u128, b: u128, c: u128) -> u128 {
    let all = lanes(l, a).zip(lanes(l, b)).zip(lanes(l, c));
    join(l, all.map(|((a, b), c)| fma(rule, sub, (l.ty(), l.ty()), a, b, c)))
}

/// [`Op::Shuffle`].
pub fn shuffle(from: u128, a: u128, b: u128) -> u128 {
    let byte = |i: u8| match i {
        0..16 => a.to_le_bytes()[i as usize],
        16..32 => b.to_le_bytes()[i as usize - 16],
        _ => 0,
    };
    u128::from_le_bytes(from.to_le_bytes().map(byte))
}

/// [`Op::Lookup`].
pub fn lookup(a: u128, b: u128) -> u128 {
    let table = a.to_le_bytes();
    u128::from_le_bytes(b.to_le_bytes().map(|i| table.get(i as usize).copied().unwrap_or(0)))
}
