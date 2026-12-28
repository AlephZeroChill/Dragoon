//! What the interpreter and compiled code have in common cannot be tested by comparing the two: numbers from elsewhere.

#![allow(unsafe_code)]

mod machine;
mod words;

use dragoon_arm64::{FlagsAt, HELPERS, Host, INTERPRET, Memory, NOTHING, Step};
use dragoon_ir::Shape;
use dragoon_ir::hash::Map;
use dragoon_ir::ir::{Leave, Op, Term};
use dragoon_testing::Rng;
use machine::*;
use words::*;

#[test]
fn checksums() {
    // The usual check values of both polynomials, whose first and last value are inverted.
    for (castagnoli, want) in [(0, 0xcbf4_3926), (1 << 8, 0xe306_9283)] {
        let one = |crc: u64, &c: &u8| HELPERS[0](1 | castagnoli, crc, c.into());
        assert_eq!(b"123456789".iter().fold(0xffff_ffff, one) ^ 0xffff_ffff, want);
        let eight = u64::from_le_bytes(*b"12345678");
        assert_eq!(one(HELPERS[0](8 | castagnoli, 0xffff_ffff, eight), &b'9') ^ 0xffff_ffff, want);
    }
}

/// Half precision against the host's instructions, which only differ in what a NaN becomes.
#[test]
#[cfg(target_arch = "x86_64")]
fn half_precision() {
    use std::arch::x86_64::*;
    #[target_feature(enable = "f16c")]
    fn widen(x: u16) -> u32 {
        _mm_cvtsi128_si32(_mm_castps_si128(_mm_cvtph_ps(_mm_cvtsi32_si128(x.into())))) as u32
    }
    #[target_feature(enable = "f16c")]
    fn narrow(x: u32) -> u16 {
        _mm_cvtsi128_si32(_mm_cvtps_ph::<0>(_mm_castsi128_ps(_mm_cvtsi32_si128(x as i32)))) as u16
    }
    let [to_half, to_single] = [1 << 2, 1];
    for x in 0..=u16::MAX {
        assert_eq!(HELPERS[2](to_single, x.into(), 0), unsafe { widen(x) }.into(), "{x:#x}");
    }
    // The numbers around every one that is halfway between two, and any.
    let mut rng = Rng(1);
    let halfway = (0..=u32::MAX >> 12).flat_map(|x| [0, 1, 0xfff].map(|low| x << 12 | low));
    for x in halfway.chain((0..200_000).map(|_| single(&mut rng))) {
        assert_eq!(HELPERS[2](to_half, x.into(), 0), unsafe { narrow(x) }.into(), "{x:#x}");
    }
}

/// Half precision against AArch64's `fcvt` instructions (NaN handling matches ARMv8 directly).
#[test]
#[cfg(target_arch = "aarch64")]
fn half_precision() {
    use std::arch::asm;
    let widen = |x: u16| -> u32 {
        let out: u32;
        unsafe {
            asm!(
                "fmov s0, {x:w}",
                "fcvt s0, h0",
                "fmov {out:w}, s0",
                x = in(reg) u32::from(x),
                out = out(reg) out,
                out("v0") _,
                options(pure, nomem, nostack),
            );
        }
        out
    };
    let narrow = |x: u32| -> u16 {
        let out: u32;
        unsafe {
            asm!(
                "fmov s0, {x:w}",
                "fcvt h0, s0",
                "fmov {out:w}, s0",
                x = in(reg) x,
                out = out(reg) out,
                out("v0") _,
                options(pure, nomem, nostack),
            );
        }
        out as u16
    };
    let [to_half, to_single] = [1 << 2, 1];
    for x in 0..=u16::MAX {
        assert_eq!(HELPERS[2](to_single, x.into(), 0), widen(x).into(), "{x:#x}");
    }
    let mut rng = Rng(1);
    let halfway = (0..=u32::MAX >> 12).flat_map(|x| [0, 1, 0xfff].map(|low| x << 12 | low));
    for x in halfway.chain((0..200_000).map(|_| single(&mut rng))) {
        assert_eq!(HELPERS[2](to_half, x.into(), 0), narrow(x).into(), "{x:#x}");
    }
}

/// The estimates are within 1/256 or so, and these are from the architecture's tables.
#[test]
fn estimates() {
    let [reciprocal, root] =
        [0, 2].map(|how| move |x: f32| f32::from_bits(HELPERS[1](how, x.to_bits().into(), 0) as u32));
    assert_eq!(
        [reciprocal(1.0), reciprocal(1.5), root(1.0), root(2.0)],
        [0.998_046_9, 0.666_015_6, 0.998_046_9, 0.705_078_1]
    );
    for i in 0..20_000 {
        let x = f32::from_bits(0x3e80_0000 + i * 1021);
        let error = (reciprocal(x) * x - 1.0).abs().max(root(x) * root(x) * x - 1.0).abs();
        assert!(error < 1.0 / 128.0, "{x}: {error}");
        // The same in double precision, whose last digits are zeros.
        for (single, how) in [(reciprocal(x), 1), (root(x), 3)] {
            assert_eq!(f64::from_bits(HELPERS[1](how, f64::from(x).to_bits(), 0)), single.into());
        }
    }
}

/// Every estimate of a square root, computed with real numbers instead: the inputs come in steps, of which the middle counts.
#[test]
fn estimates_of_roots() {
    for i in 256..1024_u16 {
        let x = f32::from(i) / 1024.0;
        let step = if x < 0.5 { 512.0 } else { 256.0 };
        let middle = ((f64::from(x) * step).floor() + 0.5) / step;
        let below = (512.0 / middle.sqrt()).ceil() - 1.0;
        let root = f32::from_bits(HELPERS[1](2, x.to_bits().into(), 0) as u32);
        assert_eq!(f64::from(root), (below / 2.0).ceil() / 256.0, "{x}");
    }
}

fn state(x: u64) -> State {
    State {
        v: [0; 32],
        x: [x; 31],
        sp: x,
        flags: [0; 4],
        control: 0,
        status: 0,
        thread: 0,
        thread_read_only: 0,
        exclusive: NOTHING,
        value: [0; 2],
        pc: 0x1000,
        next: 0,
        cycles: 0,
        deadline: 100,
    }
}

/// Every operation on two or three floating-point numbers with every pair of unusual ones, which random programs seldom put
/// together.
#[test]
fn unusual_numbers() {
    // Two scalars and vectors with the operations of three registers, two scalars, and three.
    let mut words = vec![];
    for op in 0..0x40 {
        let bits = |op: u32| (op >> 3 & 7) << 11 | (op >> 1 & 3) << 22 | (op & 1) << 29;
        words.extend([0x4e20_c400, 0x5e20_c400].map(|w| w | bits(op)));
        words.push(0x1e20_0800 | (op & 15) << 12 | (op >> 4) << 22);
        words.push(0x1f00_0000 | (op & 1) << 15 | (op >> 1 & 1) << 21 | (op >> 4) << 22);
    }
    words.sort_unstable();
    words.dedup();
    let ones = [0.0, 1.0, 1.5, 3.0, 0.1, f64::INFINITY, f64::MAX, f64::MIN_POSITIVE, 5e-324, 1.8e154, 1.4e-154];
    let doubles = ones.map(f64::to_bits).into_iter().chain([0x7ff8_0000_0000_0012, 0x7ff0_0000_0000_0034]);
    let ones = [0.0, 1.0, 1.5, 3.0, 0.1, f32::INFINITY, f32::MAX, f32::MIN_POSITIVE, 1e-45, 2.6e19, 1.5e-19];
    let singles = ones.map(f32::to_bits).into_iter().chain([0x7fc0_0012, 0x7f80_0034]);
    let doubles: Vec<_> = doubles.flat_map(|x| [x, x | 1 << 63]).collect();
    let singles: Vec<_> = singles.flat_map(|x| [x, x | 1 << 31]).collect();
    let n = doubles.len();

    let mut runner = Runner::new(20_001, false);
    let memory = Copy::new(&runner.ram);
    let start = state(0);
    let mut known = 0;
    for w in words {
        // Only the operations of three numbers name a third register, at bit 10.
        let w = w | 2 << 16 | 1 << 5 | if w >> 24 == 0x1f { 3 << 10 } else { 0 };
        if { start }.step(&memory, w) != Step::Done {
            continue;
        }
        known += 1;
        let f = runner.lift(&Map::from_iter([(0x1000, w)]), 0x1000, Shape::BEST, FlagsAt::Ends);
        let region = runner.compile(&f);
        for (i, j) in (0..n).flat_map(|i| (0..n).map(move |j| (i, j))) {
            let number = |i: usize| match w >> 22 & 1 {
                0 => (0..4).fold(0, |v, l| v << 32 | u128::from(singles[(i + l * 3) % n])),
                _ => u128::from(doubles[(i + 3) % n]) << 64 | u128::from(doubles[i % n]),
            };
            let mut want = start;
            // The second register's numbers are in another order, for other pairs in the upper lanes.
            (want.v[1], want.v[2]) = (number(i), number(j).rotate_left(64));
            (want.v[0], want.v[3]) = (number(i * j), number(i * j));
            let mut got = want;
            want.step(&memory, w);
            runner.run(&region, &mut got);
            assert_eq!(differences(&want, &got), "", "{w:08x} with {:x?}", &want.v[1..4]);
        }
    }
    assert_eq!(known, 2 * (24 + 9 + 9 + 4));
}

/// Whole numbers that have more bits than a floating-point number are rounded once, to even. Half of one, one bit less and one
/// bit more tell that apart from everything else, and random numbers seldom are any of them.
#[test]
fn large_whole_numbers() {
    let mut numbers = vec![0];
    for (top, digits) in (0..64).flat_map(|top| [(top, 24), (top, 53)]) {
        let half = if top >= digits { 1u64 << (top - digits) } else { 0 };
        for (last, more) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
            let x = (1 << top) + last * 2 * half + half;
            numbers.extend([x, x.wrapping_add(more), x.wrapping_sub(more)].map(|x| [x, x.wrapping_neg()]).concat());
        }
    }
    let mut runner = Runner::new(20_003, false);
    let memory = Copy::new(&runner.ram);
    for (wide, double, unsigned) in (0..8).map(|i| (i & 1 != 0, i & 2 != 0, i & 4 != 0)) {
        // scvtf or ucvtf of x1 or w1 to d0 or s0
        let w = 0x1e22_0020 | u32::from(wide) << 31 | u32::from(double) << 22 | u32::from(unsigned) << 16;
        let f = runner.lift(&Map::from_iter([(0x1000, w)]), 0x1000, Shape::BEST, FlagsAt::Ends);
        let region = runner.compile(&f);
        for &x in &numbers {
            let want = match (wide, double, unsigned) {
                (true, true, true) => (x as f64).to_bits(),
                (true, true, false) => (x as i64 as f64).to_bits(),
                (true, false, true) => (x as f32).to_bits().into(),
                (true, false, false) => (x as i64 as f32).to_bits().into(),
                (false, true, true) => f64::from(x as u32).to_bits(),
                (false, true, false) => f64::from(x as i32).to_bits(),
                (false, false, true) => (x as u32 as f32).to_bits().into(),
                (false, false, false) => (x as i32 as f32).to_bits().into(),
            };
            let (mut one, mut other) = (state(x), state(x));
            assert_eq!(one.step(&memory, w), Step::Done);
            runner.run(&region, &mut other);
            assert_eq!([one.v[0], other.v[0]], [want.into(); 2], "{w:08x} of {x:#x}");
        }
    }
}

/// Shifts of every lane by every number in the other one, with and without sign, whose upper bits must not matter. Compiled code
/// must agree with the interpreter, and that with the manual.
#[test]
fn shifts_by_lanes() {
    const MANY: u128 = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
    let mut runner = Runner::new(20_002, false);
    let memory = Copy::new(&runner.ram);
    let mut forms = 0;
    // One number, half a register, and a whole one.
    for (form, size, sign) in (0..3).flat_map(|f| (0..4).flat_map(move |s| [(f, s, false), (f, s, true)])) {
        let bits = 8 << size;
        // v0, v1, v2
        let w = [0x5e22_4420, 0x0e22_4420, 0x4e22_4420][form] | size << 22 | u32::from(!sign) << 29;
        let known = state(0).step(&memory, w) == Step::Done;
        // Lanes of 64 bits fill a register or are alone, and others are never alone.
        assert_eq!(known, (size == 3) == (form == 0) || form == 2, "{w:08x}");
        if !known {
            continue;
        }
        forms += 1;
        let f = runner.lift(&Map::from_iter([(0x1000, w)]), 0x1000, Shape::BEST, FlagsAt::Ends);
        assert!(!f.blocks[0].insts.is_empty(), "{w:08x} is left to the interpreter");
        let region = runner.compile(&f);
        let used = if form == 0 { 1 } else { (64 << (form - 1)) / bits };
        let low = |x: u128| x & u128::MAX >> (128 - bits);
        for by in 0..256 {
            for value in [MANY, !MANY, 0, !0, 1 << 63, MANY.rotate_left(37), 0x8001_7ffe_807f_01fe * (1 << 64 | 1)] {
                let mut want = state(0);
                want.v[1] = value;
                // Neighbors are shifted by other numbers, and above the lowest byte is anything.
                want.v[2] = (0..128 / bits).fold(0, |v, i| {
                    let more = low(MANY >> (i * 5)) & !0xff;
                    v | (more | u128::from(by as u8 ^ (i * 0x55) as u8)) << (i * bits)
                });
                let mut got = want;
                want.step(&memory, w);
                runner.run(&region, &mut got);
                assert_eq!(differences(&want, &got), "", "{w:08x} with {value:x} by {:x}", want.v[2]);
                let expected = (0..used).fold(0, |v, i| {
                    let x = low(value >> (i * bits));
                    let x = if sign { (x << (128 - bits)) as i128 >> (128 - bits) } else { x as i128 };
                    // Halving one step at a time, or doubling.
                    let n = i32::from((by as u8 ^ (i * 0x55) as u8) as i8);
                    let step = |x: i128, _| if n < 0 { x.div_euclid(2) } else { x.wrapping_mul(2) };
                    v | low((0..n.abs()).fold(x, step) as u128) << (i * bits)
                });
                assert_eq!(want.v[0], expected, "{w:08x} with {value:x} by {:x}", want.v[2]);
            }
        }
    }
    assert_eq!(forms, 2 * (1 + 3 + 4));
}

/// What the interpreter does not know, the decoder must not know either.
#[test]
fn unknown_instructions() {
    let (runner, mut rng) = (Runner::new(20_000, false), Rng(2));
    let memory = Copy::new(&runner.ram);
    let (mut known, mut unknown, mut wrong) = (0, 0, vec![]);
    for _ in 0..200_000 {
        // Some have a bit that no instruction has there.
        let kinds = [KINDS, ACCESSES, BRANCHES][rng.below(3) as usize];
        let w = word(&mut rng, kinds) ^ if rng.below(2) == 0 { 0 } else { 1 << rng.below(32) };
        let mut s = state(runner.ram.start() + 0x8000);
        let step = s.step(&memory, w);
        memory.undo();
        let f = runner.lift(&Map::from_iter([(0x1000, w)]), 0x1000, Shape::BEST, FlagsAt::Ends);
        let left = matches!(f.blocks[0].term, Term::Leave(Leave::Stop(INTERPRET), _)) && f.blocks[0].insts.is_empty();
        if step == Step::Done {
            known += u32::from(!left);
        } else {
            wrong.extend((!left).then_some(w));
            unknown += 1;
        }
    }
    assert!(wrong.is_empty(), "not left to the emulator: {wrong:08x?}");
    assert!(known > 100_000 && unknown > 20_000, "{known} and {unknown}");
}

/// Barriers and ordered accesses. Neither the interpreter nor a processor in QEMU shows if one is missing.
#[test]
fn barriers() {
    let runner = Runner::new(20_004, false);
    // Loads, stores and barriers, on an AArch64 host and on x86-64, which only lets a load pass an earlier store.
    for (w, weak, strong) in [
        (0xf940_0022, "L", "L"),    // ldr x2,[x1]
        (0xf900_0022, "S", "S"),    // str x2,[x1]
        (0xc8df_fc22, "LF", "L"),   // ldar x2,[x1]
        (0xc89f_fc22, "FSF", "SF"), // stlr x2,[x1]
        (0xc85f_7c22, "L", "L"),    // ldxr x2,[x1]
        (0xc85f_fc22, "LF", "L"),   // ldaxr x2,[x1]
        (0xd503_3bbf, "F", "F"),    // dmb ish
        (0xd503_39bf, "F", ""),     // dmb ishld
        (0xd503_3abf, "F", ""),     // dmb ishst
        (0xd503_3fdf, "F", "F"),    // isb
    ] {
        let f = runner.lift(&Map::from_iter([(0x1000, w)]), 0x1000, Shape::BEST, FlagsAt::Ends);
        let kind = |&v| match f.inst(v).op {
            Op::Load { .. } => Some('L'),
            Op::Store { .. } => Some('S'),
            Op::Fence => Some('F'),
            _ => None,
        };
        let got: String = f.blocks[0].insts.iter().filter_map(kind).collect();
        assert_eq!(got, if cfg!(target_arch = "aarch64") { weak } else { strong }, "{w:08x}");
    }
}

/// The interpreter in the process's own memory: accesses of all sizes anywhere, and several threads that count in the same
/// place with exclusive pairs and single registers.
#[test]
fn memory_of_the_process() {
    #[repr(align(64))]
    struct Line {
        bytes: [u8; 64],
    }
    let host = unsafe { Host::new() };
    let mut line = Line { bytes: std::array::from_fn(|i| i as u8) };
    let start = (&raw mut line.bytes) as u64;
    for bytes in [1u32, 2, 4, 8, 16] {
        for at in 0..32 {
            let (value, old) =
                (0x1122_3344_5566_7788_99aa_bbcc_ddee_ff01 >> (128 - bytes * 8), host.load(start + at, bytes));
            let want = (0..bytes).fold(0, |x, i| x | u128::from(at as u8 + i as u8) << (i * 8));
            assert_eq!(old, want);
            host.store(start + at, bytes, value);
            assert_eq!(host.load(start + at, bytes), value);
            assert_eq!(
                [at.wrapping_sub(1) & 63, at + u64::from(bytes)].map(|i| host.load(start + i, 1) as u64),
                [at.wrapping_sub(1) & 63, at + u64::from(bytes)]
            );
            host.store(start + at, bytes, old);
        }
    }

    // 16-byte exchange must compare both 64-bit halves, not only the low one.
    let init = 0x1111_2222_3333_4444_5555_6666_7777_8888u128;
    let next = 0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1234u128;
    host.store(start, 16, init);
    assert_eq!(host.exchange(start, 16, init ^ (1u128 << 64), next), init);
    assert_eq!(host.load(start, 16), init);
    assert_eq!(host.exchange(start, 16, init ^ 1, next), init);
    assert_eq!(host.load(start, 16), init);
    assert_eq!(host.exchange(start, 16, init, next), init);
    assert_eq!(host.load(start, 16), next);

    const EACH: u64 = 100_000;
    for (load, store, sizes) in
        [(0xc87f_8803u32, 0xc825_8803u32, 2), (0xc85f_fc03, 0xc805_fc03, 1), (0x885f_fc03, 0x8805_fc03, 1)]
    {
        // ldaxp x3,x2,[x0], stlxp w5,x3,x2,[x0], and the same for x3 or w3 alone.
        host.store(start, 16, 0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut s = state(start);
                    for _ in 0..EACH {
                        s.x[5] = 1;
                        while s.x[5] != 0 {
                            assert_eq!(s.step(&host, load), Step::Done);
                            // Both halves always change together.
                            assert_eq!(s.x[2], if sizes == 2 { s.x[3] * 3 } else { start });
                            (s.x[3], s.x[2]) = (s.x[3] + 1, if sizes == 2 { s.x[2] + 3 } else { start });
                            assert_eq!(s.step(&host, store), Step::Done);
                        }
                    }
                });
            }
        });
        assert_eq!(host.load(start, 8) as u64, 4 * EACH);
        assert_eq!(host.load(start + 8, 8) as u64, if sizes == 2 { 12 * EACH } else { 0 });
    }
}
