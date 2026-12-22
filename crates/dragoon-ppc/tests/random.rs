//! Random PowerPC programs: compiled code against the interpreter.

#![allow(unsafe_code)]

mod espresso;

use dragoon_cranelift::Tuning;
use dragoon_ir::{Live, Shape};
use dragoon_ppc::from_field;
use dragoon_testing::{How, Linking, Mode, Rng};
use espresso::*;
use std::sync::atomic::Ordering::Relaxed;

const PLAN: Plan = Plan { bits: 16, start: 0 };
const START: u32 = 0x1000;
/// The registers that hold addresses of data, and the one with an address of code.
const DATA: [u32; 4] = [8, 9, 10, 11];
const PLACE: u32 = 30;

trait Random {
    fn reg(&mut self) -> u32;
    fn target(&mut self) -> u32;
    fn field(&mut self) -> u32;
    fn value(&mut self) -> u32;
    fn small(&mut self) -> f32;
    fn double(&mut self) -> u64;
    fn single(&mut self) -> u32;
}

impl Random for Rng {
    /// Mostly the first registers, so that instructions depend on each other.
    fn reg(&mut self) -> u32 {
        match self.below32(10) {
            0 => self.below32(32),
            1 => self.below32(12),
            _ => self.below32(8),
        }
    }
    fn target(&mut self) -> u32 {
        loop {
            let r = self.reg();
            if !DATA.contains(&r) && r != PLACE {
                return r;
            }
        }
    }
    /// A field of the condition register, mostly one of the first two.
    fn field(&mut self) -> u32 {
        if self.below32(4) == 0 { self.below32(8) } else { self.below32(2) }
    }
    /// A value of the kinds programs hold: small, close to the ends, or anything.
    fn value(&mut self) -> u32 {
        match self.below32(5) {
            0 | 1 => self.below32(9).wrapping_sub(4),
            2 => (1u32 << 31).wrapping_sub(self.below32(2)),
            _ => self.any() as u32,
        }
    }
    fn small(&mut self) -> f32 {
        (self.below32(4000) as f32 - 2000.0) / [1.0, 2.0, 16.0, 100.0][self.below32(4) as usize]
    }
    /// The bits of a double: mostly an ordinary single-precision number, or anything.
    fn double(&mut self) -> u64 {
        match self.below32(12) {
            0 => self.any(),
            1 => f64::from(self.small()).to_bits() | self.any() >> 20,
            2 => [0, 1 << 63, 0x7ff0 << 48, 0xfff0 << 48, 0x7ff8 << 48 | 5, 0xfff0 << 48 | 9, 1]
                [self.below32(7) as usize],
            3 => f64::from(self.any() as i32).to_bits(),
            _ => f64::from(self.small()).to_bits(),
        }
    }
    /// The bits of a single.
    fn single(&mut self) -> u32 {
        match self.below32(12) {
            0 => self.any() as u32,
            1 | 2 => self.pick(&[0, 1 << 31, 0x7f80_0000, 0xff80_0000, 0x7fc0_0007, 0xff80_0003, 0x7f80_0100, 1]),
            _ => self.small().to_bits(),
        }
    }
}

/// A quantization register: mostly formats that exist, and scales that leave something of ordinary numbers.
fn format(rng: &mut Rng) -> u32 {
    let mut half = || match rng.below32(12) {
        0 => rng.any() as u32 & 0xffff,
        1..=3 => rng.pick(&[0, 0x3f00]),
        _ => rng.pick(&[4, 5, 6, 7]) | rng.pick(&[0, 0, 1, 4, 8, 15, 62, 63]) << 8,
    };
    half() << 16 | half()
}

/// Paired singles.
fn pair(rng: &mut Rng) -> u32 {
    let [d, a, b, c] = std::array::from_fn(|_| rng.below32(8));
    let op = |number: u32| 4 << 26 | d << 21 | a << 16 | b << 11 | c << 6 | number << 1;
    match rng.below32(12) {
        0..=3 => op(rng.pick(&[18, 20, 21, 25, 21, 25])),
        4 | 5 => op(28 + rng.below32(4)),
        6 | 7 => op(10 + rng.below32(6)),
        8 => op(rng.pick(&[23, 24, 26])),
        9 => 4 << 26 | rng.field() << 23 | a << 16 | b << 11 | rng.below32(4) << 6,
        10 => 4 << 26 | d << 21 | b << 11 | rng.pick(&[40, 72, 136, 264]) << 1,
        _ => 4 << 26 | d << 21 | a << 16 | b << 11 | (528 + rng.below32(4) * 32) << 1,
    }
}

fn float(rng: &mut Rng) -> u32 {
    if rng.below32(3) == 0 {
        return pair(rng);
    }
    let [d, a, b, c] = std::array::from_fn(|_| rng.below32(8));
    let op = |major: u32, number: u32| major << 26 | d << 21 | a << 16 | b << 11 | c << 6 | number << 1;
    let major = rng.pick(&[59, 59, 63]);
    match rng.below32(11) {
        10 => rng.pick(&[op(59, 24), op(63, 26)]),
        0..=3 => op(major, rng.pick(&[18, 20, 21, 25, 20, 21, 25])),
        4 | 5 => op(major, 28 + rng.below32(4)),
        6 => op(63, 23),
        7 => 63 << 26 | rng.field() << 23 | a << 16 | b << 11 | rng.pick(&[0, 32]) << 1,
        8 => 63 << 26 | d << 21 | b << 11 | rng.pick(&[12, 12, 14, 15, 14, 15]) << 1,
        _ => 63 << 26 | d << 21 | b << 11 | rng.pick(&[40, 72, 136, 264]) << 1,
    }
}

fn memory(rng: &mut Rng) -> u32 {
    let base = if rng.below32(40) == 0 { rng.reg() } else { DATA[rng.pick(&[0, 0, 0, 1, 1, 2, 3]) as usize] };
    let offset = if rng.below32(4) == 0 { rng.below32(256) } else { rng.below32(32) * 4 };
    let offset = if rng.below32(4) == 0 { offset.wrapping_neg() & 0xffff } else { offset };
    // An index is small only by luck, so most of those go anywhere. Some take the address from it alone.
    let indexed = |rng: &mut Rng, d: u32, number: u32| {
        let (a, b) = if rng.below32(2) == 0 { (0, base) } else { (base, rng.reg()) };
        31 << 26 | d << 21 | a << 16 | b << 11 | number << 1
    };
    let (load, store, any) = (rng.target(), rng.reg(), rng.below32(8));
    // Mostly the first two formats, and sometimes only one number.
    let which = if rng.below32(4) == 0 { rng.below32(16) } else { rng.below32(2) };
    match rng.below32(27) {
        20..=22 => rng.pick(&[56, 56, 57]) << 26 | any << 21 | base << 16 | which << 12 | offset & 0xfff,
        23 | 24 => rng.pick(&[60, 60, 61]) << 26 | any << 21 | base << 16 | which << 12 | offset & 0xfff,
        25 => {
            let number = rng.pick(&[6, 7, 38, 39]);
            indexed(rng, any, number) & !(31 << 26) | 4 << 26 | (which & 7) << 7 | (which >> 3) << 10
        }
        26 => {
            // Strings. Those that are loaded may go round to the first registers, but not to the ones with addresses: the
            // instruction does not exist if it would overwrite its own.
            let (load, bytes) = (rng.pick(&[12, 13, 20, 30, 31, 8]), rng.below32(32));
            let load = if bytes == 0 || bytes > 16 { 12 } else { load };
            match rng.below32(2) {
                0 => 31 << 26 | load << 21 | base << 16 | bytes << 11 | 597 << 1,
                _ => 31 << 26 | rng.below32(32) << 21 | base << 16 | bytes << 11 | 725 << 1,
            }
        }
        0..=5 => rng.pick(&[32, 32, 34, 40, 42, 33, 35, 41, 43]) << 26 | load << 21 | base << 16 | offset,
        6..=10 => rng.pick(&[36, 36, 38, 44, 37, 39, 45]) << 26 | store << 21 | base << 16 | offset,
        11..=13 => rng.pick(&[48, 48, 50, 49, 51]) << 26 | any << 21 | base << 16 | offset,
        14 | 15 => rng.pick(&[52, 52, 54, 53, 55]) << 26 | any << 21 | base << 16 | offset,
        16 => {
            let number = rng.pick(&[23, 55, 87, 119, 279, 311, 343, 375, 534, 790]);
            indexed(rng, load, number)
        }
        17 => {
            let number = rng.pick(&[151, 183, 215, 247, 407, 439, 662, 918]);
            indexed(rng, store, number)
        }
        18 => {
            let number = rng.pick(&[535, 567, 599, 631, 663, 695, 727, 759, 983]);
            indexed(rng, any, number)
        }
        _ => match rng.below32(4) {
            0 => 46 << 26 | rng.pick(&[31, 31, 31, 27]) << 21 | base << 16 | offset,
            1 | 2 => 47 << 26 | (24 + rng.below32(8)) << 21 | base << 16 | offset,
            _ => indexed(rng, 0, 1014),
        },
    }
}

/// An instruction that is not a branch.
fn plain(rng: &mut Rng) -> u32 {
    let (d, a, b, s, field) = (rng.target(), rng.reg(), rng.reg(), rng.reg(), rng.field());
    let (record, bits) = (u32::from(rng.below32(4) == 0), rng.any() as u32);
    let imm = match rng.below32(4) {
        0 | 1 => rng.below32(16),
        2 => rng.below32(16).wrapping_neg() & 0xffff,
        _ => bits & 0xffff,
    };
    let three = |x: u32, y: u32, z: u32, number: u32| 31 << 26 | x << 21 | y << 16 | z << 11 | number << 1;
    match rng.below32(24) {
        0..=3 => rng.pick(&[7, 8, 12, 13, 14, 14, 14, 15]) << 26 | d << 21 | a << 16 | imm,
        4 => rng.pick(&[24, 25, 26, 27, 28, 29]) << 26 | s << 21 | d << 16 | imm,
        5 | 6 => rng.pick(&[20, 21, 21, 23]) << 26 | s << 21 | d << 16 | b << 11 | (bits & 0x3ff) << 1 | record,
        7 | 8 => {
            let number = rng.pick(&[266, 10, 138, 202, 234, 40, 8, 136, 200, 232, 104, 235, 75, 11, 491, 459]);
            three(d, a, b, number) | record
        }
        9 | 10 => three(s, d, b, rng.pick(&[28, 60, 476, 444, 444, 412, 124, 316, 284, 26, 922, 954])) | record,
        11 => three(s, d, b, rng.pick(&[24, 536, 792, 824, 824])) | record,
        12 | 13 => match rng.below32(4) {
            0 => rng.pick(&[10, 11]) << 26 | field << 23 | a << 16 | imm,
            1 => 11 << 26 | field << 23 | a << 16,
            _ => three(field << 2, a, b, rng.pick(&[0, 32])),
        },
        14 => {
            let number = rng.pick(&[33, 129, 193, 225, 257, 289, 417, 449, 0, 150]);
            let [d, a, b] = std::array::from_fn(|_| rng.field() << 2 | rng.below32(4));
            19 << 26 | d << 21 | a << 16 | b << 11 | number << 1
        }
        15 => match rng.below32(8) {
            0 => three(d, 0, 0, 19),
            1 => 31 << 26 | s << 21 | (bits & 0xff | 0x80 >> field) << 12 | 144 << 1,
            2 | 3 => three(d, rng.pick(&[8, 9]), 0, 339),
            // Mostly the link register gets an address of code and the counter anything.
            4 | 5 => three(PLACE, 8, 0, 467),
            6 if bits & 3 == 0 => three(s, 9, 0, 467),
            // Quantization registers, with either number.
            6 if bits & 4 == 0 => three(d, rng.below32(8) | bits & 16, 28, 339),
            6 => three(s, rng.below32(2) | bits & 16, 28, 467),
            _ => three(0, a, b, rng.pick(&[54, 86, 246, 278, 470, 598, 854, 982])),
        },
        // Something the decoder does not know, or anything at all.
        16 if rng.below32(4) == 0 => rng.pick(&[4, 31, 19, 60, 63]) << 26 | bits & 0x3ff_ffff,
        17..=19 => float(rng),
        _ => memory(rng),
    }
}

/// The first of three registers that only [`close`] sets.
const CLOSE: u32 = 8;

/// Instructions that only do something of interest together.
fn special(rng: &mut Rng, code: &mut Vec<u32>) {
    let (from, to, offset) = (rng.pick(&DATA), rng.pick(&DATA), rng.below32(32) * 4);
    match rng.below32(5) {
        // A number copied through a floating-point register, whatever it is. Sometimes a double takes its place, or it goes
        // through instructions that keep it in single precision.
        0 | 1 => {
            let r = rng.below32(8);
            code.push(48 << 26 | r << 21 | from << 16 | offset);
            if rng.below32(4) == 0 {
                code.push(50 << 26 | r << 21 | from << 16 | (rng.below32(16) * 8));
            }
            for _ in 0..rng.below32(3) {
                let number = rng.pick(&[12, 12, 40, 72, 136, 264, 23]);
                let major = if number == 12 { 63 } else { rng.pick(&[4, 63]) };
                let select = if number == 23 { rng.below32(8) << 16 | r << 6 } else { 0 };
                code.push(major << 26 | r << 21 | select | r << 11 | number << 1);
            }
            code.push(52 << 26 | r << 21 | to << 16 | (rng.below32(32) * 4));
        }
        // A reserved load and its store, sometimes with something else between, or to another place, or again.
        2 => {
            let d = rng.target();
            let store = |s: u32, base: u32| 31 << 26 | s << 21 | base << 11 | 150 << 1 | 1;
            code.push(31 << 26 | d << 21 | from << 11 | 20 << 1);
            match rng.below32(4) {
                0 => code.push(plain(rng)),
                1 => code.push(36 << 26 | rng.reg() << 21 | from << 16),
                _ => {}
            }
            let base = if rng.below32(6) == 0 { to } else { from };
            code.push(store(if rng.below32(2) == 0 { d } else { rng.reg() }, base));
            match rng.below32(4) {
                0 => code.push(store(rng.reg(), base)),
                // Whether it worked.
                1 | 2 => code.push(31 << 26 | rng.target() << 21 | 19 << 1),
                _ => {}
            }
        }
        // Two quantized accesses, and a new format between them.
        3 => {
            let mut access = |base: u32| rng.pick(&[56, 60]) << 26 | rng.below32(8) << 21 | base << 16 | offset;
            let (first, second) = (access(from), access(to));
            code.extend([first, 31 << 26 | rng.reg() << 21 | 28 << 11 | 467 << 1, second]);
        }
        _ => {
            let (a, c, b) = (CLOSE, CLOSE + 1, CLOSE + 2);
            let (major, number) = (rng.pick(&[4, 59, 63]), 28 + rng.below32(4));
            code.push(major << 26 | rng.below32(8) << 21 | a << 16 | b << 11 | c << 6 | number << 1);
        }
    }
}

/// `a`, `c` and `b`, for which rounding `a * c + b` twice to single precision is wrong more often than not.
fn close(rng: &mut Rng) -> [u64; 3] {
    let up = [0, 0, 5, -100, -126, -140][rng.below32(6) as usize];
    let a = f64::from((1 << 24) + rng.below32(1 << 10)) * 2f64.powi(up - 24);
    let b = [0.0, 1.0, -1.0][rng.below32(3) as usize] * 2f64.powi(up - 60);
    [a, [1.0, 1.0, -1.0, 3.0][rng.below32(4) as usize], b].map(f64::to_bits)
}

fn program(rng: &mut Rng) -> Vec<u32> {
    let n = 8 + rng.below32(50);
    let (mut code, mut calls) = (vec![], vec![]);
    while (code.len() as u32) < n {
        if rng.below32(5) != 0 {
            code.push(plain(rng));
            continue;
        }
        // Several stores next to each other, as at the start of a function.
        if rng.below32(4) == 0 {
            let (base, offset) = (rng.pick(&DATA), rng.below32(32) * 4);
            code.extend((0..3 + rng.below32(3)).map(|i| 36 << 26 | rng.reg() << 21 | base << 16 | (offset + i * 4)));
            continue;
        }
        if rng.below32(4) == 0 {
            special(rng, &mut code);
            continue;
        }
        let (to, link) = (rng.below32(n), u32::from(rng.below32(6) == 0));
        let near = |at: u32| to.wrapping_sub(at).wrapping_mul(4);
        // Any condition, or one after counting down, or neither.
        let how = rng.pick(&[12, 4, 12, 4, 16, 18, 0, 2, 8, 10, 20]) << 21 | (rng.field() << 2 | rng.below32(4)) << 16;
        match rng.below32(13) {
            0..=6 => code.push(16 << 26 | how | near(code.len() as u32) & 0xfffc | link),
            7 => code.push(18 << 26 | near(code.len() as u32) & 0x3ff_fffc | link),
            8 => code.push(18 << 26 | (START + to * 4) | 2 | link),
            9 | 10 => code.push(19 << 26 | how | 16 << 1 | link),
            // The functions come later.
            11 if rng.below32(2) == 0 => {
                calls.push(code.len());
                code.push(rng.below32(3));
            }
            _ => {
                code.push(31 << 26 | PLACE << 21 | 9 << 16 | 467 << 1);
                code.push(19 << 26 | (how | 4 << 21) | 528 << 1 | link);
            }
        }
    }
    // Round again.
    code.push(18 << 26 | START | 2);
    // Small functions. Some call the next one, and keep the return address in a register meanwhile.
    let mut entries = [0; 3];
    for (i, entry) in entries.iter_mut().enumerate() {
        *entry = code.len() as u32;
        let body = |rng: &mut Rng, code: &mut Vec<u32>| (0..rng.below32(4)).for_each(|_| code.push(plain(rng)));
        let back = |how: u32| 19 << 26 | how | 16 << 1;
        body(rng, &mut code);
        if rng.below32(2) == 0 {
            // A branch over some of it, or another way out.
            let how = rng.pick(&[12, 4, 16]) << 21 | (rng.field() << 2 | rng.below32(4)) << 16;
            code.push(if rng.below32(2) == 0 { back(how) } else { 16 << 26 | how | ((1 + rng.below32(3)) * 4) });
        }
        body(rng, &mut code);
        if i < 2 && rng.below32(2) == 0 {
            let keep = rng.pick(&[12, 13, 14]);
            code.push(31 << 26 | keep << 21 | 8 << 16 | 339 << 1);
            calls.push(code.len());
            code.push(i as u32 + 1);
            // Without this it returns to where it is, again and again.
            if rng.below32(6) != 0 {
                code.push(31 << 26 | keep << 21 | 8 << 16 | 467 << 1);
            }
        } else if rng.below32(4) == 0 {
            // It returns to somewhere else.
            code.push(31 << 26 | PLACE << 21 | 8 << 16 | 467 << 1);
        }
        code.push(back(20 << 21));
    }
    for at in calls {
        code[at] = 18 << 26 | entries[code[at] as usize].wrapping_sub(at as u32).wrapping_mul(4) & 0x3ff_fffc | 1;
    }
    code
}

fn programs(how: How, seeds: std::ops::Range<u64>) {
    let [mut first, mut left, mut right] = std::array::from_fn(|_| Window::new(PLAN));
    let (mut start, mut want, mut got) = (first.core(), left.core(), right.core());
    let (mut entered, mut stepped, mut failed, mut changed, mut stopped, mut formats) = (0, 0, 0, 0, 0, 0);
    for seed in seeds {
        let mut rng = Rng(seed);
        let code = program(&mut rng);
        for b in first.bytes().chunks_mut(4) {
            let x = if rng.below32(2) == 0 { rng.single() } else { rng.any() as u32 };
            b.copy_from_slice(&x.to_be_bytes());
        }
        let end = START + code.len() as u32 * 4;
        let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_be_bytes()).collect();
        first.bytes()[START as usize..end as usize].copy_from_slice(&bytes);
        start.gpr = std::array::from_fn(|_| rng.value());
        start.gpr[8] = 0x4800 + rng.below32(16) * 4;
        start.gpr[9] = 0x8000_5000 + rng.below32(16) * 4;
        // Around the window's end, and sometimes in the code.
        start.gpr[10] = 0xffc0 + rng.below32(80);
        start.gpr[11] = if rng.below32(8) == 0 { START + rng.below32(256) } else { 0x6000 + rng.below32(8) };
        start.gpr[PLACE as usize] = START + rng.below32(code.len() as u32) * 4;
        start.fpr = std::array::from_fn(|_| [rng.double(), rng.double()]);
        start.cr = std::array::from_fn(|_| from_field(rng.below32(16)));
        start.lr = start.gpr[PLACE as usize];
        (start.ctr, start.ca, start.odd) = (rng.below32(20), rng.below32(2), 0);
        start.gqr = std::array::from_fn(|_| format(&mut rng));
        (start.pc, start.cycles) = (START.into(), 0);
        let some = 1 + rng.below32(12) as usize;
        for (i, (size, inline, live, merge, link)) in [
            (1, 0, Live::Everywhere, false, Linking::Never),
            (some, 9, Live::Everywhere, true, Linking::Never),
            (some, 0, Live::Nowhere, false, Linking::Patch),
            (some, 20, Live::Loops, true, Linking::Patch),
            (99, 20, Live::Nowhere, true, Linking::Table),
            (99, 0, Live::Nowhere, true, Linking::Table),
            (99, 9, Live::Nowhere, true, Linking::Never),
            (200, 20, Live::Loops, false, Linking::Patch),
        ]
        .into_iter()
        .enumerate()
        {
            let shape = Shape { size, follow: i != 4, live, inline, entries: (seed + i as u64).is_multiple_of(2) };
            left.copy(&mut first);
            right.copy(&mut first);
            want.copy(&start);
            got.copy(&start);
            let polls = merge.then_some(1.0);
            let mut jit = Jit::new(Mode { shape, merge, guard: false, polls, link, how }, PLAN, START..end);
            let mut rng = Rng(seed ^ 77);
            for stop in 0..10 {
                let deadline = want.cycles + u64::from(rng.below32(200));
                (want.deadline, got.deadline) = (deadline, deadline);
                for _ in 0..4 {
                    let (r, x) = (rng.below32(8) as usize, rng.value());
                    (want.gpr[r], got.gpr[r]) = (x, x);
                    let (r, x) = (rng.below32(8) as usize, rng.double());
                    (want.fpr[r][0], got.fpr[r][0]) = (x, x);
                }
                for half in 0..2 {
                    for (r, x) in (CLOSE as usize..).zip(close(&mut rng)) {
                        (want.fpr[r][half], got.fpr[r][half]) = (x, x);
                    }
                }
                if rng.below32(3) == 0 {
                    let (r, x) = (rng.below32(3) as usize, format(&mut rng));
                    (want.gqr[r], got.gqr[r]) = (x, x);
                }
                if want.pc < START.into() || want.pc >= end.into() {
                    (want.pc, got.pc) = (START.into(), START.into());
                }
                got.stop.store(u8::from(rng.below32(3) == 0), Relaxed);
                want.interpret();
                jit.run(&mut got);
                let what = format_args!("seed {seed}, stop {stop}, {shape:?}, merge {merge}, link {link:?}");
                got.compare(&want, &what);
                right.compare(&mut left, &what);
                if jit.changed > 200 {
                    // It changes its code all the time. More of the same only takes long to compile.
                    break;
                }
            }
            entered += jit.totals.entered;
            stepped += jit.totals.stepped;
            failed += jit.totals.failed;
            changed += jit.changed;
            stopped += jit.stopped;
            formats += jit.formats.values().sum::<u32>();
        }
    }
    println!(
        "{entered} regions entered, {stepped} instructions interpreted, {failed} merged checks failed, \
         {changed} stores changed code, {stopped} stops, {formats} other formats"
    );
    assert!(failed > 100 && changed > 100 && stopped > 100 && formats > 100);
}

#[test]
fn cranelift_plain() {
    programs(How::Cranelift(Tuning { optimize: false, thorough_registers: false }), 0..100);
}

#[test]
fn cranelift_optimized() {
    programs(How::Cranelift(Tuning { optimize: true, thorough_registers: true }), 100..200);
}

#[test]
fn x64_quick() {
    programs(How::X64(dragoon_x64::Tuning { thorough_registers: false }), 200..400);
}

#[test]
fn x64_thorough() {
    programs(How::X64(dragoon_x64::Tuning { thorough_registers: true }), 400..600);
}
