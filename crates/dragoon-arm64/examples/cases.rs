//! Writes random instructions and what the interpreter makes of them to a file, for `tools/arm64/judge.py`.
//!
//! `cases FILE SEED COUNT`

#![allow(unsafe_code)]

#[path = "../tests/words/mod.rs"]
mod words;

use dragoon_arm64::{Memory, NOTHING, Offsets, Registers, Step, step};
use dragoon_testing::Rng;
use std::cell::RefCell;
use std::io::Write;
use words::*;

/// The code. Memory reaches from 2 MiB before it to as many after it.
const CODE: u64 = 0x1020_0000;
/// Where most accesses go.
const DATA: u64 = CODE + 0x10_0000;

#[repr(C)]
#[derive(Clone, Copy)]
struct State {
    v: [u128; 32],
    x: [u64; 31],
    sp: u64,
    flags: [u8; 4],
    control: u32,
    status: u32,
    thread: u64,
    thread_read_only: u64,
    exclusive: u64,
    value: [u64; 2],
}

const AT: Offsets = Offsets {
    x: std::mem::offset_of!(State, x) as u32,
    sp: std::mem::offset_of!(State, sp) as u32,
    v: std::mem::offset_of!(State, v) as u32,
    flags: std::mem::offset_of!(State, flags) as u32,
    control: std::mem::offset_of!(State, control) as u32,
    status: std::mem::offset_of!(State, status) as u32,
    thread: std::mem::offset_of!(State, thread) as u32,
    thread_read_only: std::mem::offset_of!(State, thread_read_only) as u32,
    exclusive: std::mem::offset_of!(State, exclusive) as u32,
    value: std::mem::offset_of!(State, value) as u32,
};

/// Every byte depends on its address, until a store changes it.
#[derive(Default)]
struct Ram {
    changed: RefCell<Vec<(u64, u8)>>,
}

fn initial(a: u64) -> u8 {
    (a.wrapping_mul(0x9e37_79b9) >> 13) as u8
}

impl Memory for Ram {
    fn load(&self, addr: u64, bytes: u32) -> u128 {
        let changed = self.changed.borrow();
        let byte = |a| changed.iter().rev().find(|c| c.0 == a).map_or(initial(a), |c| c.1);
        (0..bytes).fold(0, |x, i| x | u128::from(byte(addr.wrapping_add(i.into()))) << (i * 8))
    }

    fn store(&self, addr: u64, bytes: u32, value: u128) {
        let all = (0..bytes).map(|i| (addr.wrapping_add(i.into()), (value >> (i * 8)) as u8));
        self.changed.borrow_mut().extend(all);
    }

    fn exchange(&self, addr: u64, bytes: u32, old: u128, new: u128) -> u128 {
        let was = self.load(addr, bytes);
        if was == old {
            self.store(addr, bytes, new);
        }
        was
    }
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let (seed, count): (u64, u64) = (args[2].parse().unwrap(), args[3].parse().unwrap());
    let mut out = std::io::BufWriter::new(std::fs::File::create(&args[1]).unwrap());
    let mut rng = Rng(seed);
    for _ in 0..count {
        let r = &mut rng;
        let mut s = State {
            v: std::array::from_fn(|_| vector(r)),
            x: std::array::from_fn(|_| integer(r)),
            sp: integer(r) & !15,
            flags: std::array::from_fn(|_| r.below(2) as u8),
            control: 0,
            status: 0,
            thread: r.any(),
            thread_read_only: r.any(),
            exclusive: NOTHING,
            value: [0; 2],
        };
        let kind = r.below(10);
        let mut code = vec![match kind {
            0 => word(r, BRANCHES),
            1..4 => word(r, ACCESSES),
            4 => {
                // An exclusive load and a store, mostly to the same address.
                let kind = r.pick(&[0x0800_0000, 0x0820_0000]) | r.pick(&[2, 3]) << 30 | 31 << 10;
                let kind = if kind >> 21 & 1 == 0 { kind & 0x3fff_ffff | (r.any() as u32) << 30 } else { kind };
                kind | 1 << 22 | 31 << 16 | r.any() as u32 & 0x83ff | if kind >> 21 & 1 != 0 { 0 } else { 31 << 10 }
            }
            _ => word(r, KINDS),
        }];
        // Two loads to one register are not defined.
        let [first, second] = [0, 10].map(|i| code[0] >> i & 31);
        if code[0] & 0x3a40_0000 == 0x2840_0000 && first == second {
            continue;
        }
        if kind == 4 {
            // Pairs have a second register, and they are not the same.
            if code[0] >> 21 & 1 != 0 {
                code[0] = code[0] & !(31 << 10) | r.below32(32) << 10;
                if code[0] >> 10 & 31 == code[0] & 31 {
                    code[0] ^= 1 << 10;
                }
            }
            let mut store = code[0] & !(1 << 22 | 31 << 16 | 31) | r.below32(32) << 16 | r.below32(32);
            // Its result goes to a register of its own.
            while [store & 31, store >> 5 & 31, store >> 10 & 31].contains(&(store >> 16 & 31))
                && store >> 16 & 31 != 31
                || store >> 16 & 31 == 31 && r.below(2) == 0
            {
                store = store & !(31 << 16) | r.below32(32) << 16;
            }
            code.push(store);
        }
        if (1..=4).contains(&kind) {
            // Bases near the middle, and small distances from there.
            let zero = code[0] >> 24 == 0xd5;
            let base = (code[0] >> if zero { 0 } else { 5 } & 31) as usize;
            let middle = DATA + (r.below(0x1000) & if kind == 4 || r.below(2) == 0 { !15 } else { !0 });
            for (i, x) in s.x.iter_mut().enumerate() {
                if r.below(16) != 0 {
                    *x = r.below(0x2000).wrapping_sub(0x1000);
                }
                if i == base {
                    *x = middle;
                }
            }
            s.sp = middle & !15;
        }
        let (before, mut pc, ram) = (s, CODE, Ram::default());
        let mut known = true;
        for (i, &w) in code.iter().enumerate() {
            let regs = unsafe { Registers::new((&raw mut s).cast(), &AT) };
            known &=
                step(&regs, &ram, &mut pc, w) == Step::Done && (i + 1 == code.len() || pc == CODE + i as u64 * 4 + 4);
        }
        let changed = ram.changed.into_inner();
        // Whether it is known, the code, the states, and the memory that has changed.
        let mut put = |b: &[u8]| out.write_all(b).unwrap();
        put(&[known.into(), code.len() as u8, changed.len() as u8]);
        code.iter().for_each(|w| put(&w.to_le_bytes()));
        for (s, pc) in [(&before, CODE), (&s, pc)] {
            s.v.iter().for_each(|v| put(&v.to_le_bytes()));
            s.x.iter().chain([&s.sp, &pc, &s.thread]).for_each(|x| put(&x.to_le_bytes()));
            put(&s.flags);
        }
        changed.iter().for_each(|&(a, _)| put(&a.to_le_bytes()));
        changed.iter().for_each(|&(a, _)| put(&[last(&changed, a)]));
    }
}

/// What a byte is in the end.
fn last(changed: &[(u64, u8)], a: u64) -> u8 {
    changed.iter().rev().find(|c| c.0 == a).unwrap().1
}
