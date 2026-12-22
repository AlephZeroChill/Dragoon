//! A tiny emulator: an R4300 integer interpreter written from the manual without looking at the decoder, 8 MiB of RDRAM,
//! and a way to run the same code through Dragoon.

#![allow(dead_code)]

use dragoon_ir::guest::{Base, ByteMap, Guest};
use dragoon_ir::ir::{Access, Leave};
use dragoon_mips::{INTERPRET, Offsets, RDRAM_SIZE, guest, lift};
use dragoon_runtime::*;
use dragoon_testing::{Mode, Totals};
use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::LazyLock;

/// Returning here ends a run.
pub const HALT: u64 = 0xffff_ffff_8000_0100;
pub const KSEG0: u64 = 0xffff_ffff_8000_0000;
pub const KSEG1: u64 = 0xffff_ffff_a000_0000;
const HI: usize = 32;
const LO: usize = 33;
const STATUS: usize = 12;

#[repr(C, align(64))]
pub struct State {
    pub regs: [u64; 34],
    pub fpr: [u64; 32],
    pub fcr31: u64,
    pub cop0: [u64; 32],
    pub cycles: u64,
    pub deadline: u64,
    pub pc: u64,
    pub next: u64,
    ram: *mut u8,
    links: *const Link,
    /// Changes with every fault and every instruction the decoder does not know.
    pub odd: u64,
    pub dirty: [u8; 2048],
    pub protect: [u8; 2048],
}

const LINKS: Hashed = Hashed { table: offset_of!(State, links) as i32, bits: 14, shift: 2 };
const OFFSETS: Offsets = Offsets {
    regs: offset_of!(State, regs) as u32,
    fpr: offset_of!(State, fpr) as u32,
    fcr31: offset_of!(State, fcr31) as u32,
    status: offset_of!(State, cop0) as u32 + STATUS as u32 * 8,
    dirty: offset_of!(State, dirty) as u32,
    protect: offset_of!(State, protect) as u32,
};
const EMPTY: Link = Link { pc: 1, code: 0 };

static LAYOUT: LazyLock<Layout> = LazyLock::new(|| Layout {
    cycles: offset_of!(State, cycles) as i32,
    deadline: offset_of!(State, deadline) as i32,
    pc: offset_of!(State, pc) as i32,
    next: offset_of!(State, next) as i32,
    bases: vec![offset_of!(State, ram) as i32],
    stop: None,
    links: Some(Links::Hashed(LINKS)),
});

impl State {
    /// The offset in RDRAM, unless the access faults.
    fn translate(addr: u64, bytes: u64) -> Option<u64> {
        let at = addr.wrapping_sub(if addr >= KSEG1 { KSEG1 } else { KSEG0 });
        (addr.is_multiple_of(bytes) && at < RDRAM_SIZE).then_some(at)
    }

    fn byte(&self, at: u64) -> *mut u8 {
        assert!(at < RDRAM_SIZE);
        unsafe { self.ram.add(at as usize ^ 3) }
    }

    pub fn load(&self, addr: u64, bytes: u64) -> Option<u64> {
        let at = Self::translate(addr, bytes)?;
        Some((at..at + bytes).fold(0, |x, i| x << 8 | u64::from(unsafe { *self.byte(i) })))
    }

    pub fn store(&mut self, addr: u64, bytes: u64, value: u64) -> Option<()> {
        let at = Self::translate(addr, bytes)?;
        for i in 0..bytes {
            unsafe { *self.byte(at + i) = (value >> (8 * (bytes - 1 - i))) as u8 };
        }
        self.dirty[at as usize >> 12] = 1;
        // Stands in for a device register: an event becomes due soon.
        if addr >= KSEG1 && at & 0xf8 == 0xf8 {
            self.deadline = self.deadline.min(self.cycles + 8);
        }
        Some(())
    }

    /// Runs one instruction. True if it was the end of a branch and the deadline has passed.
    pub fn step(&mut self) -> bool {
        let pc = self.pc;
        let w = self.load(pc, 4).expect("fetch") as u32;
        let slot = self.next != NO_NEXT;
        let after = if slot { std::mem::replace(&mut self.next, NO_NEXT) } else { pc + 4 };
        self.pc = after;

        let field = |shift: u32, bits: u32| (w >> shift & ((1 << bits) - 1)) as usize;
        let (op, rs, rt, rd, sa, funct) =
            (field(26, 6), field(21, 5), field(16, 5), field(11, 5), field(6, 5), field(0, 6));
        let imm = i64::from(w as i16);
        let (s, t) = (self.regs[rs] as i64, self.regs[rt] as i64);
        let ea = s.wrapping_add(imm) as u64;
        let word = |x: i64| Some(i64::from(x as i32));
        let usable = self.cop0[STATUS] >> 29 & 1 != 0;
        // With 16 double registers, an odd number means the upper half of the even one before.
        let halves = self.cop0[STATUS] >> 26 & 1 == 0;
        let half = |r: usize| if halves { (r & !1, 32 * (r as u32 & 1)) } else { (r, 0) };
        let pair = |r: usize| if halves { r & !1 } else { r };

        // Branches first. (taken, target, likely, register to link in)
        let near = (pc as i64 + 4 + imm * 4) as u64;
        let jump = (pc + 4) & !0xfff_ffff | (u64::from(w & 0x3ff_ffff) * 4);
        let flow = match (op, rt, funct) {
            (0, _, 0o10) => Some((true, s as u64, false, 0)),
            (0, _, 0o11) => Some((true, s as u64, false, rd)),
            (1, 0, _) => Some((s < 0, near, false, 0)),
            (1, 1, _) => Some((s >= 0, near, false, 0)),
            (1, 2, _) => Some((s < 0, near, true, 0)),
            (1, 3, _) => Some((s >= 0, near, true, 0)),
            (1, 16, _) => Some((s < 0, near, false, 31)),
            (1, 17, _) => Some((s >= 0, near, false, 31)),
            (1, 18, _) => Some((s < 0, near, true, 31)),
            (1, 19, _) => Some((s >= 0, near, true, 31)),
            (2, ..) => Some((true, jump, false, 0)),
            (3, ..) => Some((true, jump, false, 31)),
            (4, ..) => Some((s == t, near, false, 0)),
            (5, ..) => Some((s != t, near, false, 0)),
            (6, ..) => Some((s <= 0, near, false, 0)),
            (7, ..) => Some((s > 0, near, false, 0)),
            (0o24, ..) => Some((s == t, near, true, 0)),
            (0o25, ..) => Some((s != t, near, true, 0)),
            (0o26, ..) => Some((s <= 0, near, true, 0)),
            (0o27, ..) => Some((s > 0, near, true, 0)),
            (0o21, 0..4, _) if rs == 8 && usable => {
                Some(((self.fcr31 >> 23 & 1) == (rt & 1) as u64, near, rt & 2 != 0, 0))
            }
            // eret
            (0o20, _, 0o30) if rs >= 16 => {
                self.cop0[STATUS] &= !2;
                self.pc = self.cop0[14];
                self.cycles += 1;
                return self.cycles > self.deadline;
            }
            _ => None,
        };
        if let Some((taken, target, likely, link)) = flow {
            assert!(!slot, "a branch in a delay slot");
            if link != 0 {
                self.regs[link] = pc + 8;
            }
            self.cycles += 1;
            if likely && !taken {
                self.pc = pc + 8;
                return self.cycles > self.deadline;
            }
            self.next = if taken { target } else { pc + 8 };
            return false;
        }

        // Everything else writes at most one general-purpose register. `None` is a fault.
        let mut to = if op == 0 { rd } else { rt };
        let result = match op {
            0 => match funct {
                0o00 => word(t << sa),
                0o02 => word(i64::from(t as u32 >> sa)),
                0o03 => word(t >> sa),
                0o04 => word(t << (s & 31)),
                0o06 => word(i64::from(t as u32 >> (s & 31))),
                0o07 => word(t >> (s & 31)),
                0o17 => {
                    to = 0;
                    Some(0)
                }
                0o20 => Some(self.regs[HI] as i64),
                0o22 => Some(self.regs[LO] as i64),
                0o21 | 0o23 => {
                    self.regs[if funct == 0o21 { HI } else { LO }] = s as u64;
                    to = 0;
                    Some(0)
                }
                0o24 => Some(t << (s & 63)),
                0o26 => Some((t as u64 >> (s & 63)) as i64),
                0o27 => Some(t >> (s & 63)),
                0o30..=0o37 => {
                    let (a, b) = (s as i32, t as i32);
                    let narrow = |x: i32| x as i64 as u64;
                    let (lo, hi) = match funct {
                        0o30 => {
                            let p = i64::from(a) * i64::from(b);
                            (narrow(p as i32), narrow((p >> 32) as i32))
                        }
                        0o31 => {
                            let p = u64::from(a as u32) * u64::from(b as u32);
                            (narrow(p as i32), narrow((p >> 32) as i32))
                        }
                        0o32 if b == 0 => (if a < 0 { 1 } else { u64::MAX }, narrow(a)),
                        0o32 => (narrow(a.wrapping_div(b)), narrow(a.wrapping_rem(b))),
                        0o33 if b == 0 => (u64::MAX, narrow(a)),
                        0o33 => (narrow((a as u32 / b as u32) as i32), narrow((a as u32 % b as u32) as i32)),
                        0o34 => {
                            let p = i128::from(s) * i128::from(t);
                            (p as u64, (p >> 64) as u64)
                        }
                        0o35 => {
                            let p = u128::from(s as u64) * u128::from(t as u64);
                            (p as u64, (p >> 64) as u64)
                        }
                        0o36 if t == 0 => (if s < 0 { 1 } else { u64::MAX }, s as u64),
                        0o36 => (s.wrapping_div(t) as u64, s.wrapping_rem(t) as u64),
                        _ if t == 0 => (u64::MAX, s as u64),
                        _ => (s as u64 / t as u64, s as u64 % t as u64),
                    };
                    (self.regs[LO], self.regs[HI]) = (lo, hi);
                    to = 0;
                    Some(0)
                }
                0o40 => (s as i32).checked_add(t as i32).map(i64::from),
                0o41 => word(s.wrapping_add(t)),
                0o42 => (s as i32).checked_sub(t as i32).map(i64::from),
                0o43 => word(s.wrapping_sub(t)),
                0o44 => Some(s & t),
                0o45 => Some(s | t),
                0o46 => Some(s ^ t),
                0o47 => Some(!(s | t)),
                0o52 => Some((s < t).into()),
                0o53 => Some(((s as u64) < t as u64).into()),
                0o54 => s.checked_add(t),
                0o55 => Some(s.wrapping_add(t)),
                0o56 => s.checked_sub(t),
                0o57 => Some(s.wrapping_sub(t)),
                0o70 => Some(t << sa),
                0o72 => Some((t as u64 >> sa) as i64),
                0o73 => Some(t >> sa),
                0o74 => Some(t << (sa + 32)),
                0o76 => Some((t as u64 >> (sa + 32)) as i64),
                0o77 => Some(t >> (sa + 32)),
                _ => self.unknown(w, &mut to),
            },
            0o10 => (s as i32).checked_add(imm as i32).map(i64::from),
            0o11 => word(s.wrapping_add(imm)),
            0o12 => Some((s < imm).into()),
            0o13 => Some(((s as u64) < imm as u64).into()),
            0o14 => Some(s & i64::from(w & 0xffff)),
            0o15 => Some(s | i64::from(w & 0xffff)),
            0o16 => Some(s ^ i64::from(w & 0xffff)),
            0o17 => word(i64::from(w << 16)),
            0o30 => s.checked_add(imm),
            0o31 => Some(s.wrapping_add(imm)),
            0o40 => self.load(ea, 1).map(|x| i64::from(x as i8)),
            0o41 => self.load(ea, 2).map(|x| i64::from(x as i16)),
            0o43 => self.load(ea, 4).map(|x| i64::from(x as i32)),
            0o44 => self.load(ea, 1).map(|x| x as i64),
            0o45 => self.load(ea, 2).map(|x| x as i64),
            0o47 => self.load(ea, 4).map(|x| x as i64),
            0o67 => self.load(ea, 8).map(|x| x as i64),
            // The unaligned ones go byte by byte: from the address to the end of its word, or back to its start.
            0o42 => (0..4 - ea % 4)
                .try_fold(t, |r, i| {
                    let shift = 24 - 8 * i;
                    Some(r & !(0xff << shift) | (self.load(ea + i, 1)? as i64) << shift)
                })
                .and_then(word),
            0o46 => (0..=ea % 4)
                .try_fold(t, |r, i| {
                    let shift = 8 * i;
                    Some(r & !(0xff << shift) | (self.load(ea - i, 1)? as i64) << shift)
                })
                .and_then(word),
            0o50 | 0o51 | 0o53 | 0o77 => {
                to = 0;
                let bytes = match op {
                    0o50 => 1,
                    0o51 => 2,
                    0o53 => 4,
                    _ => 8,
                };
                self.store(ea, bytes, t as u64).map(|()| 0)
            }
            0o52 | 0o56 => {
                to = 0;
                let left = op == 0o52;
                let bytes = if left { 4 - ea % 4 } else { ea % 4 + 1 };
                (0..bytes)
                    .try_for_each(|i| {
                        if left {
                            self.store(ea + i, 1, t as u64 >> (24 - 8 * i))
                        } else {
                            self.store(ea - i, 1, t as u64 >> (8 * i))
                        }
                    })
                    .map(|()| 0)
            }
            0o57 => {
                to = 0;
                Some(0)
            }
            // Coprocessor 0: its registers are only storage here, except the counter.
            0o20 if rs == 0 => word(if rd == 9 { (self.cycles >> 1) as i64 } else { self.cop0[rd] as i64 }),
            0o20 if rs == 4 && !matches!(rd, 9 | 11) => {
                self.cop0[rd] = t as u32 as u64;
                to = 0;
                Some(0)
            }
            0o21 | 0o61 | 0o65 | 0o71 | 0o75 if !usable => None,
            0o61 => self.load(ea, 4).map(|x| {
                let (r, shift) = half(rt);
                self.fpr[r] = self.fpr[r] & !(0xffff_ffff << shift) | x << shift;
                to = 0;
                0
            }),
            0o65 => self.load(ea, 8).map(|x| {
                self.fpr[pair(rt)] = x;
                to = 0;
                0
            }),
            0o71 => {
                to = 0;
                let (r, shift) = half(rt);
                self.store(ea, 4, self.fpr[r] >> shift).map(|()| 0)
            }
            0o75 => {
                to = 0;
                self.store(ea, 8, self.fpr[pair(rt)]).map(|()| 0)
            }
            0o21 => match rs {
                0 => {
                    let (r, shift) = half(rd);
                    word((self.fpr[r] >> shift) as i64)
                }
                1 => Some(self.fpr[pair(rd)] as i64),
                2 if rd == 31 => word(self.fcr31 as i64),
                4 => {
                    let (r, shift) = half(rd);
                    self.fpr[r] = self.fpr[r] & !(0xffff_ffff << shift) | (t as u32 as u64) << shift;
                    to = 0;
                    Some(0)
                }
                5 => {
                    self.fpr[pair(rd)] = t as u64;
                    to = 0;
                    Some(0)
                }
                // Only the plain values: a write that raises an exception is not something this can do.
                6 if rd == 31 && t & 0x3f000 == 0 => {
                    self.fcr31 = t as u64 & 0x183_ffff;
                    to = 0;
                    Some(0)
                }
                16..=21 => match self.float(rs, self.fpr[pair(rd)], self.fpr[rt], funct) {
                    Some(x) => {
                        if let Ok(x) = x {
                            self.fpr[sa] = x;
                        }
                        to = 0;
                        Some(0)
                    }
                    None => self.unknown(w, &mut to),
                },
                _ => self.unknown(w, &mut to),
            },
            _ => self.unknown(w, &mut to),
        };
        match result {
            Some(x) if to != 0 => self.regs[to] = x as u64,
            Some(_) => {}
            None => self.odd = self.odd.wrapping_mul(31).wrapping_add(pc),
        }
        self.cycles += 1;
        slot && self.cycles > self.deadline
    }

    /// Floating-point arithmetic on whole registers: `Ok` is the new value of `fd`, `Err` a comparison's result, which is
    /// already in FCR31.
    fn float(&mut self, format: usize, a: u64, b: u64, funct: usize) -> Option<Result<u64, bool>> {
        // What x86-64 gives if the result is not a number.
        fn single(a: f32, b: f32, r: f32) -> u64 {
            let bits = if a.is_nan() { a.to_bits() } else { b.to_bits() };
            u64::from(if !r.is_nan() {
                r.to_bits()
            } else if a.is_nan() || b.is_nan() {
                bits | 0x40_0000
            } else {
                0xffc0_0000
            })
        }
        fn double(a: f64, b: f64, r: f64) -> u64 {
            let bits = if a.is_nan() { a.to_bits() } else { b.to_bits() };
            if !r.is_nan() {
                r.to_bits()
            } else if a.is_nan() || b.is_nan() {
                bits | 1 << 51
            } else {
                0xfff8 << 48
            }
        }
        let (sa, sb) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
        let (da, db) = (f64::from_bits(a), f64::from_bits(b));
        let whole = |x: f64| match funct & 3 {
            0 => x.round_ties_even(),
            1 => x.trunc(),
            2 => x.ceil(),
            _ => x.floor(),
        } as i64;
        Some(Ok(match (format, funct) {
            (16, 0) => single(sa, sb, sa + sb),
            (16, 1) => single(sa, sb, sa - sb),
            (16, 2) => single(sa, sb, sa * sb),
            (16, 3) => single(sa, sb, sa / sb),
            (16, 4) => single(sa, sa, sa.sqrt()),
            (16, 5) => a & 0x7fff_ffff,
            (16 | 17, 6) => a,
            (16, 7) => (a ^ 0x8000_0000) & 0xffff_ffff,
            (17, 0) => double(da, db, da + db),
            (17, 1) => double(da, db, da - db),
            (17, 2) => double(da, db, da * db),
            (17, 3) => double(da, db, da / db),
            (17, 4) => double(da, da, da.sqrt()),
            (17, 5) => a & !(1 << 63),
            (17, 7) => a ^ 1 << 63,
            (16, 8..=11) => whole(sa.into()) as u64,
            (16, 12..=15) => whole(sa.into()) as u64 & 0xffff_ffff,
            (17, 8..=11) => whole(da) as u64,
            (17, 12..=15) => whole(da) as u64 & 0xffff_ffff,
            (16, 33) if sa.is_nan() => (a >> 31 & 1) << 63 | 0x7ff8 << 48 | (a & 0x3f_ffff) << 29,
            (16, 33) => f64::from(sa).to_bits(),
            (17, 32) if da.is_nan() => (a >> 63) << 31 | 0x7fc0_0000 | (a >> 29 & 0x3f_ffff),
            (17, 32) => (da as f32).to_bits().into(),
            // cvt.w and cvt.l round as FCR31 says.
            (16 | 17, 36 | 37) => {
                let x = if format == 16 { sa.into() } else { da };
                let x = match self.fcr31 & 3 {
                    0 => x.round_ties_even(),
                    1 => x.trunc(),
                    2 => x.ceil(),
                    _ => x.floor(),
                } as i64 as u64;
                if funct == 36 { x & 0xffff_ffff } else { x }
            }
            (20, 32) => (a as i32 as f32).to_bits().into(),
            (20, 33) => f64::from(a as i32).to_bits(),
            (21, 32) => (a as i64 as f32).to_bits().into(),
            (21, 33) => (a as i64 as f64).to_bits(),
            (16 | 17, 48..=63) => {
                let order = if format == 16 { sa.partial_cmp(&sb) } else { da.partial_cmp(&db) };
                let holds = match order {
                    None => funct & 1 != 0,
                    Some(o) => o.is_eq() && funct & 2 != 0 || o.is_lt() && funct & 4 != 0,
                };
                self.fcr31 = self.fcr31 & !(1 << 23) | u64::from(holds) << 23;
                return Some(Err(holds));
            }
            _ => return None,
        }))
    }

    /// Stands in for everything the decoder leaves to the emulator.
    fn unknown(&mut self, w: u32, to: &mut usize) -> Option<i64> {
        self.odd =
            self.odd.wrapping_mul(31).wrapping_add(self.regs.iter().fold(w.into(), |x, r| x.wrapping_mul(7) ^ r));
        *to = 1;
        Some(self.odd as i64)
    }
}

unsafe extern "C" fn slow_load(state: *mut u8, exit: *const Exit, addr: u64) -> Loaded {
    unsafe { (*exit).apply(state, &LAYOUT) };
    match unsafe { (*state.cast::<State>()).load(addr, bytes(exit)) } {
        Some(value) => {
            unsafe { (*exit).resume(state, &LAYOUT) };
            Loaded { value, leave: 0 }
        }
        None => Loaded { value: 0, leave: 1 },
    }
}

unsafe extern "C" fn slow_store(state: *mut u8, exit: *const Exit, addr: u64, value: u64) -> u64 {
    unsafe { (*exit).apply(state, &LAYOUT) };
    if unsafe { (*state.cast::<State>()).store(addr, bytes(exit), value) }.is_none() {
        return 1;
    }
    unsafe { (*exit).resume(state, &LAYOUT) };
    0
}

fn bytes(exit: *const Exit) -> u64 {
    match unsafe { (*exit).why } {
        Why::Slow(Access { bytes, .. }) => bytes.into(),
        _ => unreachable!(),
    }
}

/// The compiled code of one emulator.
pub struct Jit {
    guest: Guest,
    mode: Mode,
    compiler: Box<dyn Backend>,
    memory: Memory,
    entry: Entry,
    /// By pc, and whether they had to do without merged checks.
    regions: HashMap<(u64, bool), Box<Region>>,
    /// Recently used regions, and the same for compiled code, which only gets them if it may link.
    recent: Vec<(u64, *const Region)>,
    links: Vec<Link>,
    /// The code that may be compiled.
    code: std::ops::Range<u64>,
    /// Pages with compiled code. They are protected, as in an emulator that has to notice when code changes.
    pages: Vec<usize>,
    /// Whether compiled code marks pages in a table behind RDRAM. The marks then move to the state's after each run.
    near: bool,
    pub totals: Totals,
}

impl Jit {
    pub fn new(mode: Mode, code: std::ops::Range<u64>, near: bool) -> Self {
        let handlers = Handlers { load: slow_load, store: slow_store, helpers: vec![] };
        let mut guest = guest(OFFSETS);
        if near {
            guest.spaces[0].dirty = Some(ByteMap { base: Base::Memory, offset: RDRAM_SIZE as i32, shift: 12 });
        }
        let setup = Setup { guest: guest.clone(), layout: LAYOUT.clone(), handlers };
        let (mut compiler, mut memory) = (mode.how.compiler(setup), Memory::new(16 << 20));
        Self {
            guest,
            mode,
            entry: compiler.entry(&mut memory),
            compiler,
            memory,
            regions: HashMap::new(),
            recent: vec![(1, std::ptr::null()); 1 << LINKS.bits],
            links: vec![EMPTY; 1 << LINKS.bits],
            code,
            pages: vec![],
            near,
            totals: Totals::default(),
        }
    }

    /// Moves the code compiled from now on.
    pub fn shift(&mut self, bytes: usize) {
        self.memory.add(&vec![0xcc; bytes]);
    }

    #[cold]
    fn compile(&mut self, s: &mut State, pc: u64, careful: bool) -> *const Region {
        if !self.regions.contains_key(&(pc, careful)) {
            let start = std::time::Instant::now();
            let code = self.code.clone();
            let pages = std::cell::RefCell::new(&mut self.pages);
            let fetch = |pc: u64| {
                let word = if code.contains(&pc) { s.load(pc, 4)? as u32 } else { return None };
                let (page, mut pages) = ((pc & (RDRAM_SIZE - 1)) as usize >> 12, pages.borrow_mut());
                if !pages.contains(&page) {
                    pages.push(page);
                }
                Some(word)
            };
            let mut f = lift(&self.guest, &fetch, pc, self.mode.shape);
            self.pages.iter().for_each(|&p| s.protect[p] = 1);
            if self.mode.merge && !careful {
                dragoon_ir::checks::merge(&self.guest, &mut f);
            }
            let lift = start.elapsed();
            let r = self.compiler.compile(&f, &mut self.memory);
            self.totals.region(&f, lift, r.cost);
            self.regions.insert((pc, careful), Box::new(r));
        }
        let r = &raw const *self.regions[&(pc, careful)];
        if careful {
            return r;
        }
        self.recent[LINKS.index(pc)] = (pc, r);
        if self.mode.linked {
            self.links[LINKS.index(pc)] = Link { pc, code: self.regions[&(pc, careful)].address };
        }
        r
    }

    /// Runs until the deadline passes or the pc is [`HALT`].
    pub fn run(&mut self, s: &mut State) {
        self.execute(s);
        if self.near {
            let marks = unsafe { &mut *s.ram.add(RDRAM_SIZE as usize).cast::<[u8; 2048]>() };
            s.dirty.iter_mut().zip(std::mem::replace(marks, [0; 2048])).for_each(|(a, b)| *a |= b);
        }
    }

    fn execute(&mut self, s: &mut State) {
        s.links = self.links.as_ptr();
        self.pages.iter().for_each(|&p| s.protect[p] = 1);
        let mut careful = false;
        while s.pc != HALT {
            if s.next == NO_NEXT && self.code.contains(&s.pc) {
                let (pc, r) = self.recent[LINKS.index(s.pc)];
                let r = if pc == s.pc && !careful { r } else { self.compile(s, s.pc, careful) };
                self.totals.entered += 1;
                match unsafe { self.entry.run(&*r, (&raw mut *s).cast(), &LAYOUT) } {
                    Why::Deadline => return,
                    Why::Left(Leave::Stop(INTERPRET)) | Why::Guard | Why::Slow(_) => {}
                    Why::Left(_) => {
                        careful = false;
                        continue;
                    }
                    Why::Check => {
                        self.totals.failed += 1;
                        careful = true;
                        continue;
                    }
                    Why::Call => unreachable!(),
                }
            }
            careful = false;
            self.totals.stepped += 1;
            if s.step() {
                return;
            }
        }
    }
}

/// An emulator: its state and its memory.
pub struct Emu {
    pub s: Box<State>,
    /// The code that may be compiled.
    pub code: std::ops::Range<u64>,
    ram: Vec<u64>,
}

impl Emu {
    pub fn new() -> Self {
        let mut ram = vec![0u64; (RDRAM_SIZE as usize + 2048) / 8];
        let s = State {
            regs: [0; 34],
            fpr: [0; 32],
            fcr31: 0,
            cop0: [0; 32],
            cycles: 0,
            deadline: i64::MAX as u64,
            pc: 0,
            next: NO_NEXT,
            ram: ram.as_mut_ptr().cast(),
            links: std::ptr::null(),
            odd: 0,
            dirty: [0; 2048],
            protect: [0; 2048],
        };
        Self { s: Box::new(s), code: KSEG0..KSEG0 + RDRAM_SIZE, ram }
    }

    /// Runs with the interpreter until the deadline passes or the pc is [`HALT`].
    pub fn interpret(&mut self) {
        while self.s.pc != HALT && !self.s.step() {}
    }

    /// Puts big-endian bytes in memory.
    pub fn put(&mut self, at: u64, bytes: &[u8]) {
        for (i, &b) in bytes.iter().enumerate() {
            unsafe { *self.s.byte(at + i as u64) = b };
        }
    }

    /// Fills RDRAM from its start, as host words.
    pub fn fill(&mut self, ram: &[u64]) {
        self.ram[..ram.len()].copy_from_slice(ram);
    }

    /// Panics if the two differ. Memory is compared in full.
    pub fn compare(&self, other: &Self, what: &dyn std::fmt::Display) {
        let (a, b) = (&*self.s, &*other.s);
        for i in 0..34 {
            assert!(a.regs[i] == b.regs[i], "{what}: register {i} is {:#x} and {:#x}", a.regs[i], b.regs[i]);
        }
        for i in 0..32 {
            assert!(a.fpr[i] == b.fpr[i], "{what}: f{i} is {:#x} and {:#x}", a.fpr[i], b.fpr[i]);
        }
        assert!(a.cop0 == b.cop0, "{what}: coprocessor 0 differs");
        let rest = |s: &State| (s.pc, s.next, s.cycles, s.deadline, s.odd, s.fcr31);
        assert!(rest(a) == rest(b), "{what}: {:x?} and {:x?}", rest(a), rest(b));
        // Merged checks may mark a little more.
        assert!(a.dirty.iter().zip(&b.dirty).all(|(a, b)| a >= b), "{what}: a store did not mark its page");
        assert!(self.ram == other.ram, "{what}: memory differs");
    }

    /// Becomes the same as `other`.
    pub fn copy(&mut self, other: &Self) {
        self.restore(other, 0..2048);
    }

    /// Copies the pages `other` wrote, and the state.
    pub fn restore(&mut self, other: &Self, pages: std::ops::Range<usize>) {
        let ram = self.s.ram;
        let (dirty, was) = (self.s.dirty, other.s.dirty);
        *self.s = State { ram, ..unsafe { std::ptr::read(&raw const *other.s) } };
        for p in (0..2048).filter(|p| dirty[*p] != 0 || was[*p] != 0 || pages.contains(p)) {
            self.ram[p * 512..][..512].copy_from_slice(&other.ram[p * 512..][..512]);
        }
    }
}
