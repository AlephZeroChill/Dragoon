//! A fused multiply-add worked out bit by bit, as on paper.

/// `x[0] * x[1] + x[2]`, or minus the third, of doubles, rounded once to a single. Nothing if one of them is not finite or
/// the result is zero, for which rounding twice gives the same.
pub fn fma_once(sub: bool, x: [u64; 3]) -> Option<u32> {
    if x.iter().any(|&x| !f64::from_bits(x).is_finite()) {
        return None;
    }
    // Each number as its sign, a whole number, and which bit of the sum its lowest one is. The sum starts at 2^-2200.
    let part = |x: u64| {
        let exponent = x << 1 >> 53;
        let whole = x << 12 >> 12 | u64::from(exponent != 0) << 52;
        (x >> 63 == 1, u128::from(whole), exponent.max(1) as usize + 2200 - 1075)
    };
    let [a, b, c] = x.map(part);
    let product = (a.0 != b.0, a.1 * b.1, a.2 + b.2 - 2200);
    let (mut negative, mut bits) = (false, [0i8; 4600]);
    for (minus, whole, at) in [product, (c.0 != sub, c.1, c.2)] {
        (0..106).for_each(|i| bits[at + i] += (whole >> i & 1) as i8 * if minus { -1 } else { 1 });
    }
    let carry = |bits: &mut [i8; 4600]| {
        let mut over = 0;
        for b in bits {
            let x = *b + over;
            (*b, over) = (x.rem_euclid(2), x.div_euclid(2));
        }
        over
    };
    if carry(&mut bits) < 0 {
        // A negative sum. Turn all of it round, one more for the lowest bit.
        negative = true;
        bits.iter_mut().for_each(|b| *b = 1 - *b);
        bits[0] += 1;
        carry(&mut bits);
    }
    let top = bits.iter().rposition(|&b| b == 1)?;
    // 24 bits stay, or fewer if the lowest would be below 2^-149.
    let low = (top as i32 - 23).max(2200 - 149) as usize;
    let whole = bits[low..].iter().take(25).rev().fold(0u32, |x, &b| x << 1 | b as u32);
    let more = bits[low - 1] == 1 && (whole & 1 == 1 || bits[..low - 1].contains(&1));
    let r = f64::from(whole + u32::from(more)) * 2f64.powi(low as i32 - 2200);
    Some((r as f32).to_bits() | u32::from(negative) << 31)
}
