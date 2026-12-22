//! Random instructions, and random states to run them with.

#![allow(dead_code)]

use dragoon_testing::Rng;

/// Kinds of instructions: a name, the bits that are fixed, and what they are. The rest is random.
pub const KINDS: &[(&str, u32, u32)] = &[
    ("adr", 0x1f00_0000, 0x1000_0000),
    ("add constant", 0x1f80_0000, 0x1100_0000),
    ("add extended", 0x1fe0_0000, 0x0b20_0000),
    ("add shifted", 0x1f20_0000, 0x0b00_0000),
    ("logic constant", 0x1f80_0000, 0x1200_0000),
    ("logic", 0x1f00_0000, 0x0a00_0000),
    ("mov", 0x1f80_0000, 0x1280_0000),
    ("bitfield", 0x9fc0_8000, 0x1300_0000),
    ("bitfield", 0x9fc0_0000, 0x9340_0000),
    ("extr", 0xffe0_8000, 0x1380_0000),
    ("extr", 0xffe0_0000, 0x93c0_0000),
    ("adc", 0x1fe0_fc00, 0x1a00_0000),
    ("ccmp", 0x3fe0_0410, 0x3a40_0000),
    ("csel", 0x3fe0_0800, 0x1a80_0000),
    ("one source", 0x7fff_e000, 0x5ac0_0000),
    ("two sources", 0x7fe0_8000, 0x1ac0_0000),
    ("madd", 0x7f00_0000, 0x1b00_0000),
    ("float to fixed", 0x7f20_0000, 0x1e00_0000),
    ("float to integer", 0x7f20_fc00, 0x1e20_0000),
    ("float one", 0xff20_7c00, 0x1e20_4000),
    ("float compare", 0xff20_fc07, 0x1e20_2000),
    ("float constant", 0xff20_1fe0, 0x1e20_1000),
    ("fccmp", 0xff20_0c10, 0x1e20_0400),
    ("float two", 0xff20_0c00, 0x1e20_0800),
    ("fcsel", 0xff20_0c00, 0x1e20_0c00),
    ("fmadd", 0xff00_0000, 0x1f00_0000),
    ("same", 0x9f20_0400, 0x0e20_0400),
    ("same", 0x9f20_c400, 0x0e20_c400),
    ("misc", 0x9f3e_0c00, 0x0e20_0800),
    ("misc", 0x9f3e_0c00, 0x0e20_0800),
    ("across", 0x9f3e_0c00, 0x0e30_0800),
    ("different", 0x9f20_0c00, 0x0e20_0000),
    ("copy", 0x9fe0_8400, 0x0e00_0400),
    ("ext", 0xbfe0_8400, 0x2e00_0000),
    ("tbl", 0xbfe0_8c00, 0x0e00_0000),
    ("permute", 0xbf20_8c00, 0x0e00_0800),
    ("vector constant", 0x9ff8_0c00, 0x0f00_0400),
    ("vector shift", 0x9f80_0400, 0x0f00_0400),
    ("by element", 0x9f00_0400, 0x0f00_0000),
    ("lowest same", 0xdf20_0400, 0x5e20_0400),
    ("lowest misc", 0xdf3e_0c00, 0x5e20_0800),
    ("lowest pair", 0xdf3e_0c00, 0x5e30_0800),
    ("lowest different", 0xdf20_0c00, 0x5e20_0000),
    ("lowest copy", 0xffe0_fc00, 0x5e00_0400),
    ("lowest shift", 0xdf80_0400, 0x5f00_0400),
    ("lowest by element", 0xdf00_0400, 0x5f00_0000),
];

/// The same for memory.
pub const ACCESSES: &[(&str, u32, u32)] = &[
    ("ordered", 0x3fbf_fc00, 0x089f_fc00),
    ("literal", 0x3b00_0000, 0x1800_0000),
    ("pair", 0x3a00_0000, 0x2800_0000),
    ("one", 0x3b20_0000, 0x3800_0000),
    ("offset", 0x3b00_0000, 0x3900_0000),
    ("index", 0x3b20_4c00, 0x3820_4800),
    ("structures", 0xbfbf_0000, 0x0c00_0000),
    ("structures after", 0xbfa0_0000, 0x0c80_0000),
    ("lane", 0xbf9f_0000, 0x0d00_0000),
    ("lane after", 0xbf80_0000, 0x0d80_0000),
    ("dc zva", 0xffff_ffe0, 0xd50b_7420),
];

/// The same for branches.
pub const BRANCHES: &[(&str, u32, u32)] = &[
    ("b", 0x7c00_0000, 0x1400_0000),
    ("b.cond", 0xff00_0010, 0x5400_0000),
    ("cbz", 0x7e00_0000, 0x3400_0000),
    ("tbz", 0x7e00_0000, 0x3600_0000),
    ("br", 0xffff_fc1f, 0xd61f_0000),
    ("blr", 0xffff_fc1f, 0xd63f_0000),
    ("ret", 0xffff_fc1f, 0xd65f_0000),
];

/// An instruction of one of these kinds.
pub fn word(rng: &mut Rng, kinds: &[(&str, u32, u32)]) -> u32 {
    let (_, mask, value) = kinds[rng.below(kinds.len() as u64) as usize];
    rng.any() as u32 & !mask | value
}

/// A number for a general-purpose register. Many are at the ends of their range.
pub fn integer(rng: &mut Rng) -> u64 {
    let x = rng.any();
    // Between two numbers in single or double precision, or almost.
    let tie = |bits: u64| (x | 1 << 63) >> bits << bits | 1 << (bits - 1) | x & 1;
    match rng.below(9) {
        0 => rng.below(4),
        1 => !rng.below(4),
        2 => (x as u32).into(),
        3 => i64::from(x as i32) as u64,
        4 => 1 << (x & 63),
        5 => [i64::MIN as u64, i64::MAX as u64, 0x8000_0000, 0x7fff_ffff, 0xffff_ffff][x as usize % 5],
        6 => tie(if x & 2 == 0 { 11 } else { 40 }),
        _ => x,
    }
}

/// A number in single precision.
pub fn single(rng: &mut Rng) -> u32 {
    let x = rng.any() as u32;
    let sign = x & 1 << 31;
    match rng.below(16) {
        0 => sign,
        1 => sign | 0x7f80_0000,
        2 => sign | 0x7fc0_0000 | x & 0xff,
        3 => sign | 0x7f80_0001 | x & 0xff,
        4 => sign | x & 0x7f_ffff,
        5 => sign | 0x7f7f_ffff,
        6 => ((x as i32 >> 20) as f32 / 2.0).to_bits(),
        7 => (x as i32 as f32).to_bits(),
        8 => sign | 0x3f80_0000,
        9..13 => sign | (0x3e00_0000 + (x & 0x3ff_ffff)),
        _ => x,
    }
}

/// A number in double precision.
pub fn double(rng: &mut Rng) -> u64 {
    let x = rng.any();
    let sign = x & 1 << 63;
    match rng.below(16) {
        0 => sign,
        1 => sign | 0x7ff << 52,
        2 => sign | 0xfff << 51 | x & 0xff,
        3 => sign | 0x7ff << 52 | 1 | x & 0xff,
        4 => sign | x & 0xf_ffff_ffff_ffff,
        5 => sign | ((0x7ff << 52) - 1),
        6 => ((x as i32 >> 20) as f64 / 2.0).to_bits(),
        7 => (x as i64 as f64).to_bits(),
        8 => sign | 0x3ff << 52,
        9 => f64::from(f32::from_bits(single(rng))).to_bits(),
        10..13 => sign | ((0x3f0 << 52) + (x & 0x1f_ffff_ffff_ffff)),
        _ => x,
    }
}

/// A vector of numbers of some kind, or a scalar.
pub fn vector(rng: &mut Rng) -> u128 {
    let two = |a: u64, b: u64| u128::from(a) | u128::from(b) << 64;
    let x = match rng.below(4) {
        0 => {
            let mut one = || u64::from(single(rng)) | u64::from(single(rng)) << 32;
            two(one(), one())
        }
        1 => two(double(rng), double(rng)),
        2 => two(integer(rng), integer(rng)),
        _ => {
            // Small numbers and the ends of the range of a byte.
            let mut one = || rng.pick(&[0, 1, 2, 0x7f, 0x80, 0x81, 0xff, 0x40, 0x1f, 0xf8]) as u8;
            u128::from_le_bytes(std::array::from_fn(|_| one()))
        }
    };
    match rng.below(8) {
        0 => x as u32 as u128,
        1 => x as u64 as u128,
        _ => x,
    }
}
