//! What arithmetic means. The evaluator and the constant folder share these, so folding cannot disagree with running.
//! Values are held zero-extended in a `u64`.

use crate::ir::{Bin, Cast, Cmp, Type, Un};

/// `a op b` in type `ty`.
pub fn bin(op: Bin, ty: Type, a: u64, b: u64) -> u64 {
    let (sa, sb) = (ty.signed(a), ty.signed(b));
    let w = ty.bits();
    let n = (b % u64::from(w)) as u32;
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
    })
}

/// `op a` in type `ty`.
pub fn un(op: Un, ty: Type, a: u64) -> u64 {
    ty.cut(match op {
        Un::Clz => u64::from(a.leading_zeros() - (64 - ty.bits())),
        Un::SExt8 => a as i8 as u64,
        Un::SExt16 => a as i16 as u64,
    })
}

/// `a`, a value of type `from`, converted to `to`.
pub fn cast(op: Cast, from: Type, to: Type, a: u64) -> u64 {
    match op {
        Cast::ZExt => a,
        Cast::SExt => to.cut(from.signed(a) as u64),
        Cast::Trunc => to.cut(a),
    }
}

/// Whether `a op b` holds for values of type `ty`.
pub fn cmp(op: Cmp, ty: Type, a: u64, b: u64) -> bool {
    match op {
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
        Cmp::SLt => ty.signed(a) < ty.signed(b),
        Cmp::SLe => ty.signed(a) <= ty.signed(b),
        Cmp::ULt => a < b,
        Cmp::ULe => a <= b,
    }
}
