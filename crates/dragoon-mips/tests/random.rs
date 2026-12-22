//! Random R4300 programs: compiled code against the interpreter.

#![allow(unsafe_code)]

mod r4300;

use dragoon_cranelift::{NO_NEXT, Tuning};
use dragoon_mips::Shape;
use r4300::*;

const CODE: u64 = 0x1000;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick(&mut self, from: &[u32]) -> u32 {
        from[self.below(from.len() as u64) as usize]
    }
    /// Mostly the first registers, so that instructions depend on each other. 8 to 11 and 30 hold addresses: only read.
    fn reg(&mut self) -> u32 {
        match self.below(10) {
            0 => 31,
            1 => 12 + self.below(19) as u32,
            2 => self.below(12) as u32,
            _ => self.below(8) as u32,
        }
    }
    fn target(&mut self) -> u32 {
        loop {
            let r = self.reg();
            if !(8..12).contains(&r) && r != 30 {
                return r;
            }
        }
    }
    /// A value of the kinds programs hold: small, 32 bits, or anything.
    fn value(&mut self) -> u64 {
        match self.below(6) {
            0 => self.below(9).wrapping_sub(4),
            1 => u64::MAX,
            2 => self.next() as i32 as u64,
            3 => (i32::MIN as u64).wrapping_sub(self.below(2)),
            4 => (i64::MIN as u64).wrapping_sub(self.below(2)),
            _ => self.next(),
        }
    }
}

/// An instruction that is not a branch.
fn plain(rng: &mut Rng) -> u32 {
    let (rs, rt, rd) = (rng.reg(), rng.reg(), rng.target());
    let imm = |rng: &mut Rng| if rng.below(2) == 0 { rng.below(64) as u32 } else { rng.below(1 << 16) as u32 };
    match rng.below(20) {
        0..=6 => {
            let funct = rng.pick(&[
                0, 2, 3, 4, 6, 7, 15, 20, 22, 23, 32, 33, 33, 34, 35, 35, 36, 37, 37, 38, 39, 42, 43, 44, 45, 46, 47,
                56, 58, 59, 60, 62, 63,
            ]);
            rs << 21 | rt << 16 | rd << 11 | (rng.below(32) as u32) << 6 | funct
        }
        7 => rs << 21 | rt << 16 | (24 + rng.below(8) as u32),
        8 => rng.pick(&[rd << 11 | 16, rd << 11 | 18, rs << 21 | 17, rs << 21 | 19]),
        9..=12 => rng.pick(&[8, 9, 9, 9, 10, 11, 12, 13, 14, 15, 24, 25]) << 26 | rs << 21 | rd << 16 | imm(rng),
        // Something the decoder does not know.
        13 if rng.below(4) == 0 => 0x4000_0000 | rng.below(1 << 25) as u32,
        k => {
            let load = k < 17;
            let op = if load {
                rng.pick(&[32, 33, 34, 35, 35, 36, 37, 38, 39, 55])
            } else {
                rng.pick(&[40, 41, 42, 43, 43, 46, 63])
            };
            let base = if rng.below(30) == 0 { rs } else { 8 + rng.pick(&[0, 0, 0, 1, 1, 2, 3]) };
            let offset = if rng.below(8) == 0 { rng.below(256) } else { rng.below(32) * 8 };
            let offset = if rng.below(4) == 0 { offset.wrapping_neg() } else { offset };
            op << 26 | base << 21 | if load { rd } else { rt } << 16 | (offset as u32 & 0xffff)
        }
    }
}

fn program(rng: &mut Rng) -> Vec<u32> {
    let n = 8 + rng.below(40);
    let mut code = vec![];
    while (code.len() as u64) < n {
        if rng.below(5) != 0 {
            code.push(plain(rng));
            continue;
        }
        let at = code.len() as u64;
        // This may be a delay slot, which then runs as an ordinary instruction.
        let to = rng.below(n);
        let near = (to.wrapping_sub(at + 1) & 0xffff) as u32;
        let (rs, rt) = (rng.reg(), rng.reg());
        code.push(match rng.below(8) {
            0 => rng.pick(&[2, 3]) << 26 | (CODE / 4 + to) as u32,
            1 => 1 << 26 | rs << 21 | rng.pick(&[0, 1, 2, 3, 16, 17, 18, 19]) << 16 | near,
            // Through r30, which the test points at the code.
            2 => 30 << 21 | rng.pick(&[8, 9 | 31 << 11, 9 | 5 << 11, 9 | 30 << 11]),
            3 | 4 => rng.pick(&[4, 5, 20, 21]) << 26 | rs << 21 | rt << 16 | near,
            _ => rng.pick(&[6, 7, 22, 23, 4, 5]) << 26 | rs << 21 | near,
        });
        code.push(plain(rng));
    }
    // Round again. A last branch may have pushed one more than `n`.
    code.extend([2 << 26 | (CODE / 4) as u32, 0]);
    code
}

fn programs(tuning: Tuning, seeds: std::ops::Range<u64>) {
    let (mut start, mut want, mut got) = (Emu::new(), Emu::new(), Emu::new());
    let (mut entered, mut stepped) = (0, 0);
    for seed in seeds {
        let mut rng = Rng(seed);
        let code = program(&mut rng);
        let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_be_bytes()).collect();
        let all = CODE..CODE + bytes.len() as u64;
        start.put(CODE, &bytes);
        let data: Vec<u8> = (0..0x4000).map(|_| rng.next() as u8).collect();
        start.put(0x4000, &data);
        start.s.regs = std::array::from_fn(|_| rng.value());
        start.s.regs[0] = 0;
        start.s.regs[8] = KSEG0 + 0x4800 + rng.below(16) * 8;
        start.s.regs[9] = KSEG0 + 0x5000 + rng.below(16) * 8;
        start.s.regs[10] = KSEG1 + 0x5800 + rng.below(4) * 4;
        start.s.regs[11] = KSEG0 + 0x6000 + rng.below(8);
        start.s.regs[30] = KSEG0 + CODE + rng.below(code.len() as u64 / 2) * 4;
        (start.s.pc, start.s.next, start.s.cycles, start.s.odd) = (KSEG0 + CODE, NO_NEXT, 0, 0);
        start.s.protect[5] = rng.below(2) as u8;
        let some = 1 + rng.below(12) as usize;
        for (size, follow, sync, linked) in [
            (1, true, false, false),
            (some, true, false, false),
            (some, true, true, true),
            (99, false, false, true),
            (99, true, false, true),
            (99, true, true, false),
        ] {
            want.restore(&start, 0..8);
            got.restore(&start, 0..8);
            let mut jit = Jit::new(Shape { size, follow, sync }, tuning, linked, KSEG0 + all.start..KSEG0 + all.end);
            let mut rng = Rng(seed ^ 77);
            for stop in 0..10 {
                let deadline = want.s.cycles + rng.below(200);
                (want.s.deadline, got.s.deadline) = (deadline, deadline);
                for _ in 0..4 {
                    let (r, x) = (1 + rng.below(7) as usize, rng.value());
                    (want.s.regs[r], got.s.regs[r]) = (x, x);
                }
                want.interpret();
                jit.run(&mut got.s);
                got.compare(
                    &want,
                    &format_args!(
                        "seed {seed}, stop {stop}, size {size}, follow {follow}, sync {sync}, linked {linked}"
                    ),
                );
            }
            (entered, stepped) = (entered + jit.entered, stepped + jit.stepped);
        }
    }
    println!("{entered} regions entered, {stepped} instructions interpreted");
}

#[test]
fn plainly() {
    programs(Tuning { optimize: false, thorough_registers: false }, 0..100);
}

#[test]
fn optimized() {
    programs(Tuning { optimize: true, thorough_registers: true }, 100..200);
}
