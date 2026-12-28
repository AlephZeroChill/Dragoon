//! Which NEON instructions choose bytes from one or two 128-bit vectors.

/// Single-vector unary permute instruction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VPerm1 {
    Rev16,
    Rev32,
    Rev64,
    /// `rev64` on bytes (size 0).
    Rev64B,
    /// `rev64` on halfwords (size 1).
    Rev64H,
    /// `rev32` on bytes (size 0).
    Rev32B,
    /// Zero-extend low half of lanes (`size` = 0, 1, 2).
    Uxtl(u8),
}

/// Two-vector NEON permute instruction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VPerm2 {
    Zip1(u8),
    Zip2(u8),
    Uzp1(u8),
    Uzp2(u8),
    Trn1(u8),
    Trn2(u8),
}

/// How to choose bytes from the first vector `a` and the second `b`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum How {
    /// All zeros (`movi d.2d, #0`).
    Zero,
    /// `a` unchanged.
    Same,
    /// Lowest 32 bits of `a`, zeros above (`fmov s_d, s_a`).
    Low32,
    /// Lowest 64 bits of `a`, zeros above (`fmov d_d, d_a`).
    Low64,
    /// Broadcast one lane `(size, index)` of `a` (`dup vd.t, va.t[index]`).
    Dup(u8, u8),
    /// Single unary NEON permute of `a`.
    One(VPerm1),
    /// Shift `a` right by `n` bytes, filling upper bytes with zero (`movi z, #0; ext d, a, z, #n`).
    ShiftRight(u8),
    /// Shift `a` left by `n` bytes, filling lower bytes with zero (`movi z, #0; ext d, z, a, #(16-n)`).
    ShiftLeft(u8),
    /// Arbitrary bytes from `a` via `tbl d.16b, {a.16b}, pat.16b`.
    Table1,
    /// Concatenate `a` and `b` and extract 16 bytes starting at byte `n` (`ext d.16b, a.16b, b.16b, #n`).
    Ext(u8),
    /// Single two-vector NEON permute of `(a, b)`.
    Two(VPerm2),
    /// Copy `a` and replace one lane `(size, dst_lane)` with `b`'s `src_lane` (`ins d.t[dst], b.t[src]`).
    Ins { size: u8, dst: u8, src: u8 },
    /// Arbitrary bytes from both `a` and `b` via 2-register `tbl`.
    Table2,
}

const ZERO: u8 = 255;

/// Finds a compact NEON lowering for `from`. Returns `(swap, how)` where `swap` means swap `a` and `b`.
pub(crate) fn plan(from: [u8; 16]) -> (bool, How) {
    let swapped = from.map(|x| if x == ZERO { x } else { x ^ 16 });
    let inside = |p: &[u8; 16]| p.iter().all(|&x| x < 16 || x == ZERO);
    if inside(&from) {
        return (false, one(&from));
    }
    if inside(&swapped) {
        return (true, one(&swapped));
    }
    match (two(&from), two(&swapped)) {
        (Some(how), _) => (false, how),
        (None, Some(how)) => (true, how),
        (None, None) => (false, How::Table2),
    }
}

fn is(from: &[u8; 16], pattern: impl Fn(u8) -> u8) -> bool {
    (0..16).all(|i| from[i as usize] == pattern(i))
}

fn one(from: &[u8; 16]) -> How {
    let shown = |yes: bool, x: u8| if yes { x } else { ZERO };
    if is(from, |_| ZERO) {
        return How::Zero;
    }
    if is(from, |i| i) {
        return How::Same;
    }
    if is(from, |i| shown(i < 4, i)) {
        return How::Low32;
    }
    if is(from, |i| shown(i < 8, i)) {
        return How::Low64;
    }
    // Broadcast a single lane (largest lane size first so `dup.2d` / `dup.4s` matches cleanly).
    for size in (0..4u8).rev() {
        let n = 1u8 << size;
        let base = from[0];
        if base < 16 && base.is_multiple_of(n) && is(from, |i| base + i % n) {
            return How::Dup(size, base / n);
        }
    }
    // Zero-extend lower half of lanes (`uxtl`).
    for size in 0..3u8 {
        let n = 1u8 << size;
        if is(from, |i| shown((i / n) % 2 == 0, (i / n / 2) * n + i % n)) {
            return How::One(VPerm1::Uxtl(size));
        }
    }
    // Element reversals.
    if is(from, |i| i ^ 1) {
        return How::One(VPerm1::Rev16);
    }
    if is(from, |i| (i & !3) | (3 - (i & 3))) {
        return How::One(VPerm1::Rev32B);
    }
    if is(from, |i| (i & !3) | ((i & 3) ^ 2)) {
        return How::One(VPerm1::Rev32);
    }
    if is(from, |i| (i & !7) | (7 - (i & 7))) {
        return How::One(VPerm1::Rev64B);
    }
    if is(from, |i| (i & !7) | ((i & 7) ^ 6)) {
        return How::One(VPerm1::Rev64H);
    }
    if is(from, |i| (i & !7) | ((i & 7) ^ 4)) {
        return How::One(VPerm1::Rev64);
    }
    for n in 1..16 {
        if is(from, |i| shown(i + n < 16, i.wrapping_add(n))) {
            return How::ShiftRight(n);
        }
        if is(from, |i| shown(i >= n, i.wrapping_sub(n))) {
            return How::ShiftLeft(n);
        }
    }
    How::Table1
}

fn two(from: &[u8; 16]) -> Option<How> {
    if let Some(n) = (1..16).find(|&n| is(from, |i| i + n)) {
        return Some(How::Ext(n));
    }
    for size in 0..4u8 {
        let n = 1u8 << size;
        let zip = |start: u8| is(from, |i| start + (i / n / 2) * n + i % n + ((i / n) % 2) * 16);
        if zip(0) {
            return Some(How::Two(VPerm2::Zip1(size)));
        }
        if zip(8) {
            return Some(How::Two(VPerm2::Zip2(size)));
        }
        let uzp = |odd: u8| {
            is(from, |i| {
                let lane = i / n;
                let half = 8 / n;
                let (src_vec, src_lane) = if lane < half { (0, lane * 2 + odd) } else { (16, (lane - half) * 2 + odd) };
                src_vec + src_lane * n + i % n
            })
        };
        if uzp(0) {
            return Some(How::Two(VPerm2::Uzp1(size)));
        }
        if uzp(1) {
            return Some(How::Two(VPerm2::Uzp2(size)));
        }
        let trn = |odd: u8| {
            is(from, |i| {
                let lane = i / n;
                let pair = lane & !1;
                let src_vec = (lane & 1) * 16;
                src_vec + (pair + odd) * n + i % n
            })
        };
        if trn(0) {
            return Some(How::Two(VPerm2::Trn1(size)));
        }
        if trn(1) {
            return Some(How::Two(VPerm2::Trn2(size)));
        }
    }
    // Single lane inserted from `b` into `a` (check largest lane sizes first).
    for size in (1..4u8).rev() {
        let n = 1u8 << size;
        let count = 16 / n;
        let mut diff = None;
        let mut ok = true;
        for lane in 0..count {
            let start = lane * n;
            let same = (0..n).all(|k| from[(start + k) as usize] == start + k);
            if same {
                continue;
            }
            if diff.is_some() {
                ok = false;
                break;
            }
            let first = from[start as usize];
            if (16..32).contains(&first)
                && (first - 16).is_multiple_of(n)
                && (0..n).all(|k| from[(start + k) as usize] == first + k)
            {
                diff = Some((lane, (first - 16) / n));
            } else {
                ok = false;
                break;
            }
        }
        if ok && let Some((dst, src)) = diff {
            return Some(How::Ins { size, dst, src });
        }
    }
    None
}
