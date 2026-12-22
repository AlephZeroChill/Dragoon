//! What arithmetic means. The evaluator and the constant folder share these, so folding cannot disagree with running.
//! Values are held zero-extended in a `u64`.

use crate::ir::{Bin, Cast, Cmp, Function, Op, Type, Un, Value};

/// `a op b` in type `ty`.
pub fn bin(op: Bin, ty: Type, a: u64, b: u64) -> u64 {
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
        return fix_nan(ty, &[a, b], r);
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

/// `a * b + c`, or `a * b - c` if `sub`, in type `ty`, rounded once.
pub fn fma(sub: bool, ty: Type, a: u64, b: u64, c: u64) -> u64 {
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
    fix_nan(ty, &[a, b, c], r)
}

/// The result of `op`, of type `ty`, if all its operands are constants. Floating-point operations with tiny numbers stay,
/// because the emulator may have told the processor to take those for zero.
pub fn fold(f: &Function, op: Op, ty: Option<Type>) -> Option<u64> {
    let x = |v: Value| if let Op::Const(x) = f.inst(v).op { Some(x) } else { None };
    let of = |v: Value| f.inst(v).ty.unwrap();
    let any = |vs: &[Value]| vs.iter().any(|&v| x(v).is_some_and(|x| tiny(of(v), x)));
    let small = match op {
        Op::Bin(Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv, a, b)
        | Op::Cmp(Cmp::FEq | Cmp::FLt | Cmp::FLe, a, b) => any(&[a, b]),
        Op::Un(Un::FSqrt | Un::FNearest | Un::FTrunc | Un::FCeil | Un::FFloor, a) | Op::Cast(Cast::FToF, a) => {
            any(&[a])
        }
        Op::Fma { a, b, c, .. } => any(&[a, b, c]),
        _ => false,
    };
    if small {
        return None;
    }
    let r = match op {
        Op::Bin(op, a, b) => bin(op, of(a), x(a)?, x(b)?),
        Op::Un(op, a) => un(op, of(a), x(a)?),
        Op::Cast(op, a) => cast(op, of(a), ty?, x(a)?),
        Op::Cmp(op, a, b) => cmp(op, of(a), x(a)?, x(b)?).into(),
        Op::Fma { sub, a, b, c } => fma(sub, of(a), x(a)?, x(b)?, x(c)?),
        Op::Select(c, a, b) => x(if x(c)? == 1 { a } else { b })?,
        _ => return None,
    };
    let float = matches!(op, Op::Bin(Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv, ..) | Op::Fma { .. })
        || matches!(op, Op::Cast(Cast::FToF, _));
    (!float || !tiny(ty?, r)).then_some(r)
}

/// Whether a floating-point number is smaller than all normal ones, or was before rounding.
fn tiny(ty: Type, x: u64) -> bool {
    let exponent = format(ty).0;
    let least = exponent.isolate_lowest_one();
    (1..=least).contains(&(x & (ty.cut(u64::MAX) >> 1)))
}

/// Exponent bits and the quiet bit of a floating-point format.
fn format(ty: Type) -> (u64, u64) {
    if ty == Type::I32 { (0x7f80_0000, 1 << 22) } else { (0x7ff0 << 48, 1 << 51) }
}

fn is_nan(ty: Type, x: u64) -> bool {
    x & (ty.cut(u64::MAX) >> 1) > format(ty).0
}

/// `r`, computed from `from`, unless it is NaN: Rust does not promise which NaN an operation gives.
fn fix_nan(ty: Type, from: &[u64], r: u64) -> u64 {
    let (exponent, quiet) = format(ty);
    match from.iter().find(|&&x| is_nan(ty, x)) {
        Some(x) => x | quiet,
        None if is_nan(ty, r) => 1 << (ty.bits() - 1) | exponent | quiet,
        None => r,
    }
}

/// `op a` in type `ty`.
pub fn un(op: Un, ty: Type, a: u64) -> u64 {
    if let Un::FSqrt | Un::FNearest | Un::FTrunc | Un::FCeil | Un::FFloor = op {
        // Single precision is exact in double, and none of these round differently there.
        let x = if ty == Type::I32 { f32::from_bits(a as u32).into() } else { f64::from_bits(a) };
        let r = match op {
            Un::FSqrt => x.sqrt(),
            Un::FNearest => x.round_ties_even(),
            Un::FTrunc => x.trunc(),
            Un::FCeil => x.ceil(),
            _ => x.floor(),
        };
        return fix_nan(ty, &[a], if ty == Type::I32 { (r as f32).to_bits().into() } else { r.to_bits() });
    }
    ty.cut(match op {
        Un::Clz => u64::from(a.leading_zeros() - (64 - ty.bits())),
        Un::SExt8 => a as i8 as u64,
        Un::SExt16 => a as i16 as u64,
        _ => unreachable!(),
    })
}

/// `a`, a value of type `from`, converted to `to`.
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
        Cast::SToF if to == Type::I32 => (from.signed(a) as f32).to_bits().into(),
        Cast::SToF => (from.signed(a) as f64).to_bits(),
        Cast::FToS => {
            let x = if from == Type::I32 { f32::from_bits(a as u32).into() } else { f64::from_bits(a) };
            to.cut(if to == Type::I32 { x as i32 as u64 } else { x as i64 as u64 })
        }
    }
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
