//! An invented guest for tests, with the awkward parts of real ones: mixed register widths, three memory spaces, devices
//! that see the exact state, faults, traps, a helper that rewrites registers, and a mode that changes what code means.
//!
//! [`Emu::step`] is its interpreter and the source of truth. It must not use `dragoon_ir::sem`, or a mistake there would
//! hide itself. [`lift`] is its decoder.

use dragoon_ir::eval::{Exit, Host, Machine, Memory, Slow};
use dragoon_ir::guest::*;
use dragoon_ir::ir::*;
use dragoon_ir::verify::verify;
use dragoon_ir::{Builder, Function, Guest};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// First 64-bit register; the 32-bit ones are 0..8.
pub const W: u8 = 8;
const LINK: usize = 12;
const CAUSE: usize = 13;
const EPC: usize = 14;
const MODE: usize = 15;
const MODE_KEY: u64 = 0x6d6f_6465;
const RAM: SpaceId = SpaceId(0);
const PAD: SpaceId = SpaceId(1);
const WIN: SpaceId = SpaceId(2);
/// Bytes of the window, and those behind its end that an access may reach.
pub const WINDOW: usize = 0x1000;
pub const SPARE: usize = 8;
const RAM_BASE: u64 = 0x8000_0000;
const DEVICE: u64 = 0x9;

pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u64) as usize]
    }
}

/// Values that some operation treats specially, as 32 and as 64 bits: small numbers, the ends of the integers, and zeros,
/// halves, infinities, NaNs and the smallest numbers that are not integers any more.
pub const AWKWARD: ([u32; 26], [u64; 26]) = {
    let f = [1.0, 1.5, 2.5, -2.5, 0.5, 3e9, -3e9, 1e19, f64::INFINITY, f64::NEG_INFINITY, 0.1];
    let narrow: [u32; 15] = [
        0,
        1,
        2,
        7,
        31,
        33,
        0x7fff_ffff,
        1 << 31,
        (1 << 31) + 1,
        !0,
        !1,
        0x7fc1_2345,
        0xff81_2345,
        0x7f7f_ffff,
        0x8080,
    ];
    let wide: [u64; 15] = [
        0,
        1,
        2,
        7,
        63,
        65,
        !0 >> 1,
        1 << 63,
        (1 << 63) + 1,
        !0,
        !1,
        0x7ff8_1234_5678_9abc,
        0xfff0_1234_5678_9abc,
        0xffff_ffff,
        1 << 31,
    ];
    let (mut a, mut b, mut i) = ([0; 26], [0; 26], 0);
    while i < 26 {
        (a[i], b[i]) = if i < 15 { (narrow[i], wide[i]) } else { ((f[i - 15] as f32).to_bits(), f[i - 15].to_bits()) };
        i += 1;
    }
    (a, b)
};

/// A value of the type of register `r`, often one that some operation treats specially.
fn value(rng: &mut Rng, r: usize) -> u64 {
    let any = rng.next() >> (rng.below(8) * 8);
    let k = rng.below(16);
    // NaNs with something in them, infinities, and numbers around the edges.
    let (narrow, wide) = match k {
        0 => (0x7fc0_0000 | any as u32 >> 12, 0x7ff8 << 48 | any >> 16),
        1 => (0xff80_0000 | any as u32 >> 12 | 1, 0xfff0 << 48 | any >> 16 | 1),
        2 => (0x7f80_0000, 0x7ff0 << 48),
        3 => (0x8000_0000, 1 << 63),
        4 => (u32::MAX, u64::MAX),
        5 => (any as u32 & 3, any & 3),
        _ => (any as u32, any),
    };
    if ty(r) == Type::I32 { narrow.into() } else { wide }
}

#[derive(Clone, Copy, Debug)]
pub enum Insn {
    Const(u8, u64),
    Alu(Bin, u8, u8, u8),
    AddI(u8, u8, i32),
    Un(Un, u8, u8),
    /// The product of the first two, plus or minus the third. The result may be narrower than all of them.
    Fma(bool, u8, [u8; 3]),
    Widen(u8, u8, bool),
    Narrow(u8, u8),
    /// To or from floating point, or between its formats.
    Convert(Cast, u8, u8),
    /// 1 if the comparison holds, or all ones for a mask.
    Set(Cmp, bool, u8, u8, u8),
    /// The first or the second register, by a comparison of two others.
    Pick(Cmp, u8, [u8; 2], u8, u8),
    /// Adds the mode.
    AddMode(u8, u8),
    SetMode(u32),
    Load {
        d: u8,
        base: u8,
        offset: i32,
        bytes: u8,
        signed: bool,
    },
    Store {
        s: u8,
        base: u8,
        offset: i32,
        bytes: u8,
    },
    /// Little-endian scratch memory. It ignores the low address bits; the top half of its address space is a device.
    LoadPad {
        d: u8,
        base: u8,
        offset: i32,
        bytes: u8,
        signed: bool,
    },
    StorePad {
        s: u8,
        base: u8,
        offset: i32,
        bytes: u8,
    },
    /// Memory that repeats all over the address space and takes any address. Its last part is never plain for stores.
    LoadWin {
        d: u8,
        base: u8,
        offset: i32,
        bytes: u8,
        signed: bool,
    },
    StoreWin {
        s: u8,
        base: u8,
        offset: i32,
        bytes: u8,
    },
    /// Stores `new` if memory holds `old`, which then gets what was there. Any of the three memories, but not a device.
    Cas {
        space: u8,
        old: u8,
        new: u8,
        base: u8,
        bytes: u8,
    },
    /// Faults if the registers are equal.
    Trap(u8, u8),
    /// Calls the helper. The result may be dropped.
    Mix(Option<u8>, u8),
    /// Something that only a helper can compute, from a 64-bit and a 32-bit register.
    Blend(u8, u8, u8),
    Swap(u8, u8),
    Br(Cmp, u8, u8, u32),
    Jmp(u32),
    Call(u32),
    Ret,
}

pub fn guest() -> Guest {
    let names =
        ["n0", "n1", "n2", "n3", "n4", "n5", "n6", "n7", "w0", "w1", "w2", "w3", "link", "cause", "epc", "mode"];
    let regs = names.iter().enumerate().map(|(i, n)| RegDesc { name: n.to_string(), ty: ty(i), offset: i as u32 * 8 });
    Guest {
        regs: regs.collect(),
        spaces: vec![
            Space {
                name: "ram".into(),
                addr: Type::I32,
                check_mask: 0xffff_f000,
                check_value: RAM_BASE,
                offset_mask: 0xfff,
                storage: Storage::HostWords,
                unaligned: false,
                guarded: false,
                dirty: Some(ByteMap { base: Base::Memory, offset: 0x1000, shift: 6 }),
                protect: Some(ByteMap { base: Base::State, offset: 0x100, shift: 8 }),
            },
            Space {
                name: "pad".into(),
                addr: Type::I64,
                check_mask: 1 << 63,
                check_value: 0,
                offset_mask: 0xff,
                storage: Storage::Bytes,
                unaligned: false,
                guarded: false,
                dirty: None,
                protect: None,
            },
            Space {
                name: "window".into(),
                addr: Type::I32,
                check_mask: 0,
                check_value: 0,
                offset_mask: WINDOW as u64 - 1,
                storage: Storage::Bytes,
                unaligned: true,
                guarded: false,
                dirty: Some(ByteMap { base: Base::Memory, offset: 0x1040, shift: 6 }),
                protect: Some(ByteMap { base: Base::Memory, offset: -0x40, shift: 8 }),
            },
        ],
        helpers: vec![
            Helper {
                name: "mix".into(),
                params: vec![Type::I32],
                ret: Some(Type::I32),
                writes: vec![Reg(1), Reg(W.into())],
            },
            Helper {
                name: "blend".into(),
                params: vec![Type::I64, Type::I32, Type::I32],
                ret: Some(Type::I64),
                writes: vec![],
            },
            Helper { name: "blend32".into(), params: vec![Type::I32, Type::I64], ret: Some(Type::I32), writes: vec![] },
        ],
    }
}

/// What [`Insn::Blend`] computes.
pub fn blend(w: u64, n: u32, k: u32) -> u64 {
    w.rotate_left(n % 61) ^ u64::from(k) << 13
}

fn ty(r: usize) -> Type {
    if r < W as usize || r == CAUSE || r == MODE { Type::I32 } else { Type::I64 }
}

fn cost(at: usize) -> u32 {
    1 + at as u32 % 3
}

pub const BINS: [Bin; 20] = [
    Bin::FAdd,
    Bin::FSub,
    Bin::FMul,
    Bin::FDiv,
    Bin::Add,
    Bin::Sub,
    Bin::Mul,
    Bin::MulHiS,
    Bin::MulHiU,
    Bin::DivS,
    Bin::DivU,
    Bin::RemS,
    Bin::RemU,
    Bin::And,
    Bin::Or,
    Bin::Xor,
    Bin::Shl,
    Bin::ShrS,
    Bin::ShrU,
    Bin::Rotr,
];
pub const CMPS: [Cmp; 10] =
    [Cmp::Eq, Cmp::Ne, Cmp::SLt, Cmp::SLe, Cmp::ULt, Cmp::ULe, Cmp::FEq, Cmp::FLt, Cmp::FLe, Cmp::FUn];
pub const UNS: [Un; 8] = [Un::Clz, Un::SExt8, Un::SExt16, Un::FSqrt, Un::FNearest, Un::FTrunc, Un::FCeil, Un::FFloor];

/// A random program. n6 usually points at memory and n7 at the device.
pub fn program(rng: &mut Rng) -> Vec<Insn> {
    let len = 8 + rng.below(40);
    let mut code: Vec<Insn> = (0..len).map(|_| insn(rng, len)).collect();
    code.push(Insn::Jmp(rng.below(len) as u32));
    code
}

fn insn(rng: &mut Rng, len: u64) -> Insn {
    let n = |r: &mut Rng| r.below(8) as u8;
    let nd = |r: &mut Rng| if r.below(30) == 0 { 6 + r.below(2) as u8 } else { r.below(6) as u8 };
    let w = |r: &mut Rng| W + r.below(4) as u8;
    let to = |r: &mut Rng| r.below(len) as u32;
    let bytes = rng.pick(&[1, 2, 4, 8]);
    let reg = if bytes == 8 || rng.below(3) == 0 { w(rng) } else { nd(rng) };
    let aligned = if rng.below(40) == 0 { 1 } else { u64::from(bytes) };
    let offset = (rng.below(256) / aligned * aligned) as i32 - if rng.below(4) == 0 { 128 } else { 0 };
    let base = if rng.below(20) == 0 { n(rng) } else { 6 + u8::from(rng.below(5) == 0) };
    let signed = rng.below(2) == 0;
    match rng.below(50) {
        0..=6 => Insn::Alu(rng.pick(&BINS), nd(rng), n(rng), n(rng)),
        7..=10 => Insn::Alu(rng.pick(&BINS), w(rng), w(rng), w(rng)),
        11..=13 => {
            let d = nd(rng);
            Insn::AddI(d, if d >= 6 { d } else { n(rng) }, rng.below(64) as i32 * 8 - 256)
        }
        14 => Insn::Un(rng.pick(&UNS), nd(rng), n(rng)),
        15 => Insn::Un(rng.pick(&UNS), w(rng), w(rng)),
        16 if signed => match rng.below(8) {
            0 => Insn::Convert(Cast::FToF, w(rng), n(rng)),
            1 => Insn::Convert(Cast::FToF, nd(rng), w(rng)),
            2 => Insn::Convert(Cast::FWiden, w(rng), n(rng)),
            3 => Insn::Convert(Cast::FCut, nd(rng), w(rng)),
            k => {
                let (d, a) = (rng.below(12) as u8, rng.below(12) as u8);
                Insn::Convert(if k < 6 { Cast::SToF } else { Cast::FToS }, d, a)
            }
        },
        16 => Insn::Widen(w(rng), n(rng), rng.below(2) == 0),
        17 => Insn::Narrow(nd(rng), w(rng)),
        18 => {
            let d = if rng.below(2) == 0 { nd(rng) } else { w(rng) };
            Insn::Set(rng.pick(&CMPS), signed, d, n(rng), n(rng))
        }
        19 => Insn::Pick(rng.pick(&CMPS), nd(rng), [n(rng), n(rng)], n(rng), n(rng)),
        20 if signed => Insn::AddMode(nd(rng), n(rng)),
        20 => Insn::Blend(if bytes > 2 { nd(rng) } else { w(rng) }, w(rng), n(rng)),
        21 if rng.below(3) == 0 => Insn::SetMode(rng.below(3) as u32),
        21..=25 => Insn::Load { d: reg, base, offset, bytes, signed },
        26..=29 => Insn::Store { s: reg, base, offset, bytes },
        30 => Insn::LoadPad { d: reg, base: w(rng), offset, bytes, signed },
        31 => Insn::StorePad { s: reg, base: w(rng), offset, bytes },
        32 if signed => Insn::Trap(n(rng), n(rng)),
        32 => {
            let (space, wide) = (rng.below(3) as u8, bytes == 8 || rng.below(3) == 0);
            let [old, new] = [0; 2].map(|_| if wide { w(rng) } else { nd(rng) });
            Insn::Cas { space, old, new, base: if space == 1 { w(rng) } else { base }, bytes }
        }
        33 if signed => Insn::Mix(None, n(rng)),
        33 => Insn::Mix(Some(nd(rng)), n(rng)),
        34..=37 => Insn::Br(rng.pick(&CMPS), n(rng), n(rng), to(rng)),
        38 if rng.below(2) == 0 => Insn::Jmp(to(rng)),
        38 => Insn::Call(to(rng)),
        45 | 46 => Insn::LoadWin { d: reg, base, offset: offset + rng.below(9) as i32 / 8, bytes, signed },
        47 | 48 => Insn::StoreWin { s: reg, base, offset: offset + rng.below(9) as i32 / 8, bytes },
        49 if bytes == 8 => Insn::Fma(signed, w(rng), [w(rng), w(rng), w(rng)]),
        49 if bytes == 4 => Insn::Fma(signed, nd(rng), [w(rng), w(rng), w(rng)]),
        49 => Insn::Fma(signed, nd(rng), [n(rng), n(rng), n(rng)]),
        // A pointer to a place known in advance.
        42 if signed => Insn::Const(6, RAM_BASE + rng.below(0x1e0) * 8),
        42..=44 => {
            let d = if signed { nd(rng) } else { w(rng) };
            Insn::Const(d, value(rng, d.into()))
        }
        39..=40 => Insn::Swap(rng.below(6) as u8, rng.below(6) as u8),
        _ => Insn::Ret,
    }
}

/// The guest's surroundings. Everything it sees goes into `seen`, so that two runs agree only if every slow path had
/// the same exact state.
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct World {
    pub stores: Vec<(u8, u64, u64)>,
    seen: u64,
    latch: u64,
    mode: u64,
    /// Whether devices must leave the region instead of adding cycles or scheduling an event, as merged polls ask for.
    leaves: bool,
    /// Whether one did, and the instruction still has to run.
    left: bool,
}

impl World {
    /// Takes note of the state, and of what the guest asks for.
    fn look(&mut self, m: &Machine, asked: &[u64]) -> u64 {
        for x in m.regs.iter().chain([&m.pc, &m.next.unwrap_or(1), &m.cycles]).chain(asked) {
            self.seen = (self.seen ^ x).wrapping_mul(0x0100_0000_01b3).rotate_left(23);
        }
        self.seen
    }

    fn fault(&mut self, m: &mut Machine, cause: u64) {
        self.look(m, &[cause]);
        m.regs[EPC] = m.pc;
        m.regs[CAUSE] = cause;
        m.cycles += 5;
        m.pc = 0;
    }
}

fn is_ram(addr: u64) -> bool {
    addr & 0xffff_f000 == RAM_BASE
}

impl Host for World {
    fn load(&mut self, m: &mut Machine, acc: Access, addr: u64) -> Slow<u64> {
        if acc.space == RAM && (!addr.is_multiple_of(acc.bytes.into()) || addr >> 28 != DEVICE) {
            self.fault(m, 1);
            return Slow::Leave;
        }
        if self.leaves {
            self.left = true;
            return Slow::Leave;
        }
        let x = self.look(m, &[addr]) ^ self.latch;
        m.cycles += 3;
        Slow::Resume(x >> (64 - u32::from(acc.bytes) * 8))
    }

    fn store(&mut self, m: &mut Machine, acc: Access, addr: u64, value: u64) -> Slow<()> {
        if acc.space == RAM && (!addr.is_multiple_of(acc.bytes.into()) || !(is_ram(addr) || addr >> 28 == DEVICE)) {
            self.fault(m, 2);
            return Slow::Leave;
        }
        if self.leaves && acc.space != WIN && !(acc.space == RAM && is_ram(addr)) {
            self.left = true;
            return Slow::Leave;
        }
        self.look(m, &[addr, value]);
        if acc.space == WIN {
            let at = (addr & 0xfff) as usize;
            for entry in [at >> 8, (at + acc.bytes as usize - 1) >> 8].into_iter().filter(|&e| e != 15) {
                m.spaces[2].protect[entry] = 0;
            }
            put_window(m, at, acc.bytes, value);
        } else if acc.space == RAM && is_ram(addr) {
            let at = (addr & 0xfff) as usize;
            m.spaces[0].protect[at >> 8] = 0;
            put_ram(m, at, acc.bytes, value);
        } else {
            // Schedules an event.
            self.latch = value;
            m.deadline = m.deadline.min(m.cycles + value % 50);
        }
        self.stores.push((acc.bytes, addr, value));
        Slow::Resume(())
    }

    fn call(&mut self, m: &mut Machine, _: HelperId, args: &[u64]) -> u64 {
        let x = self.look(m, args);
        m.regs[1] = x >> 40;
        m.regs[W as usize] = x.rotate_left(9);
        m.cycles += 11;
        u64::from(args[0] as u32 ^ x as u32)
    }

    fn compute(&mut self, helper: HelperId, args: &[u64]) -> u64 {
        match helper.0 {
            1 => blend(args[0], args[1] as u32, args[2] as u32),
            2 => blend(args[1], args[0] as u32, args[0] as u32),
            _ => unreachable!(),
        }
    }

    fn assumed(&mut self, key: u64) -> u64 {
        assert_eq!(key, MODE_KEY);
        self.mode
    }

    fn stored(&mut self, acc: Access, addr: u64, value: u64) {
        self.stores.push((acc.bytes, addr, value));
    }
}

fn put_window(m: &mut Machine, at: usize, bytes: u8, value: u64) {
    for (i, b) in (at..).zip(&value.to_be_bytes()[8 - bytes as usize..]) {
        m.spaces[2].bytes[i] = *b;
        m.spaces[2].dirty[i / 64] = 1;
    }
}

fn put_ram(m: &mut Machine, at: usize, bytes: u8, value: u64) {
    let n = bytes as usize;
    m.spaces[0].bytes[at..at + n].copy_from_slice(&value.to_be_bytes()[8 - n..]);
    m.spaces[0].dirty[at >> 6] = 1;
}

fn extend(raw: u64, bytes: u8, signed: bool) -> u64 {
    match (bytes, signed) {
        (1, true) => raw as i8 as u64,
        (2, true) => raw as i16 as u64,
        (4, true) => raw as i32 as u64,
        _ => raw,
    }
}

macro_rules! alu {
    ($name:ident, $u:ty, $s:ty, $uu:ty, $ss:ty, $f:ty) => {
        fn $name(op: Bin, a: $u, b: $u) -> $u {
            let (sa, sb) = (a as $s, b as $s);
            // Floating point. The sign bit and the exponent are the top bits; the next one makes a NaN quiet.
            let (fa, fb) = (<$f>::from_bits(a), <$f>::from_bits(b));
            let quiet = |x: $u| x | 1 << (<$f>::MANTISSA_DIGITS - 2);
            let nan = |r: $f| match (fa.is_nan(), fb.is_nan()) {
                (true, _) => quiet(a),
                (_, true) => quiet(b),
                _ if r.is_nan() => quiet((-<$f>::INFINITY).to_bits()),
                _ => r.to_bits(),
            };
            match op {
                Bin::FAdd => nan(fa + fb),
                Bin::FSub => nan(fa - fb),
                Bin::FMul => nan(fa * fb),
                Bin::FDiv => nan(fa / fb),
                Bin::Add => a.wrapping_add(b),
                Bin::Sub => a.wrapping_sub(b),
                Bin::Mul => a.wrapping_mul(b),
                Bin::MulHiS => ((sa as $ss * sb as $ss) >> <$u>::BITS) as $u,
                Bin::MulHiU => ((a as $uu * b as $uu) >> <$u>::BITS) as $u,
                Bin::DivS => {
                    if b == 0 {
                        0
                    } else {
                        sa.wrapping_div(sb) as $u
                    }
                }
                Bin::DivU => {
                    if b == 0 {
                        0
                    } else {
                        a / b
                    }
                }
                Bin::RemS => {
                    if b == 0 {
                        a
                    } else {
                        sa.wrapping_rem(sb) as $u
                    }
                }
                Bin::RemU => {
                    if b == 0 {
                        a
                    } else {
                        a % b
                    }
                }
                Bin::And => a & b,
                Bin::Or => a | b,
                Bin::Xor => a ^ b,
                Bin::Shl => a.wrapping_shl(b as u32),
                Bin::ShrS => sa.wrapping_shr(b as u32) as $u,
                Bin::ShrU => a.wrapping_shr(b as u32),
                Bin::Rotr => a.rotate_right(b as u32 % <$u>::BITS),
            }
        }
    };
}
alu!(alu32, u32, i32, u64, i64, f32);
alu!(alu64, u64, i64, u128, i128, f64);

fn fma32(sub: bool, x: [u32; 3]) -> u32 {
    let [a, b, c] = x.map(f32::from_bits);
    let r = if sub { a.mul_add(b, -c) } else { a.mul_add(b, c) };
    match x.into_iter().find(|&x| f32::from_bits(x).is_nan()) {
        Some(nan) => nan | 0x40_0000,
        None if r.is_nan() => 0xffc0_0000,
        None => r.to_bits(),
    }
}

fn fma64(sub: bool, x: [u64; 3]) -> u64 {
    let [a, b, c] = x.map(f64::from_bits);
    let r = if sub { a.mul_add(b, -c) } else { a.mul_add(b, c) };
    match x.into_iter().find(|&x| f64::from_bits(x).is_nan()) {
        Some(nan) => nan | 8 << 48,
        None if r.is_nan() => 0xfff8 << 48,
        None => r.to_bits(),
    }
}

/// The same for a result in single precision, rounded once: worked out bit by bit, as on paper.
pub fn fma_once(sub: bool, x: [u64; 3]) -> u32 {
    let about = fma64(sub, x);
    if [x[0], x[1], x[2], about].iter().any(|&x| !f64::from_bits(x).is_finite()) {
        return convert(Cast::FToF, (false, true), about) as u32;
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
    let Some(top) = bits.iter().rposition(|&b| b == 1) else { return convert(Cast::FToF, (false, true), about) as u32 };
    // 24 bits stay, or fewer if the lowest would be below 2^-149.
    let low = (top as i32 - 23).max(2200 - 149) as usize;
    let whole = bits[low..].iter().take(25).rev().fold(0u32, |x, &b| x << 1 | b as u32);
    let more = bits[low - 1] == 1 && (whole & 1 == 1 || bits[..low - 1].contains(&1));
    let r = f64::from(whole + u32::from(more)) * 2f64.powi(low as i32 - 2200);
    (r as f32).to_bits() | u32::from(negative) << 31
}

fn holds(op: Cmp, a: u32, b: u32) -> bool {
    match op {
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
        Cmp::SLt => (a as i32) < b as i32,
        Cmp::SLe => a as i32 <= b as i32,
        Cmp::ULt => a < b,
        Cmp::ULe => a <= b,
        _ => {
            let order = f32::from_bits(a).partial_cmp(&f32::from_bits(b));
            match op {
                Cmp::FEq => order.is_some_and(|o| o.is_eq()),
                Cmp::FLt => order.is_some_and(|o| o.is_lt()),
                Cmp::FLe => order.is_some_and(|o| o.is_le()),
                _ => order.is_none(),
            }
        }
    }
}

/// A one-operand floating-point operation. Written differently from `sem`, which goes through double precision.
fn float32(op: Un, a: u32) -> u32 {
    let x = f32::from_bits(a);
    match op {
        _ if x.is_nan() => a | 0x40_0000,
        Un::FSqrt if x < 0.0 => 0xffc0_0000,
        Un::FSqrt => x.sqrt().to_bits(),
        Un::FNearest => x.round_ties_even().to_bits(),
        Un::FTrunc => x.trunc().to_bits(),
        Un::FCeil => x.ceil().to_bits(),
        _ => x.floor().to_bits(),
    }
}

fn float64(op: Un, a: u64) -> u64 {
    let x = f64::from_bits(a);
    match op {
        _ if x.is_nan() => a | 8 << 48,
        Un::FSqrt if x < 0.0 => 0xfff8 << 48,
        Un::FSqrt => x.sqrt().to_bits(),
        Un::FNearest => x.round_ties_even().to_bits(),
        Un::FTrunc => x.trunc().to_bits(),
        Un::FCeil => x.ceil().to_bits(),
        _ => x.floor().to_bits(),
    }
}

/// `a` converted from 32 or 64 bits (`narrow.0`) to 32 or 64 bits (`narrow.1`).
fn convert(op: Cast, narrow: (bool, bool), a: u64) -> u64 {
    let (s, d) = (f32::from_bits(a as u32), f64::from_bits(a));
    match (op, narrow) {
        (Cast::FToF, (true, _)) if s.is_nan() => (a >> 31) << 63 | 0x7ff8 << 48 | (a & 0x7f_ffff) << 29,
        (Cast::FToF, (true, _)) => f64::from(s).to_bits(),
        (Cast::FToF, _) if d.is_nan() => (a >> 63) << 31 | 0x7fc0_0000 | a << 12 >> 41,
        (Cast::FToF, _) => (d as f32).to_bits().into(),
        (Cast::FWiden, _) if s.is_nan() => (a >> 31) << 63 | 0x7ff << 52 | (a & 0x7f_ffff) << 29,
        (Cast::FWiden, _) => f64::from(s).to_bits(),
        // Between the smallest single number and the smallest normal one: how many of the former fit.
        (Cast::FCut, _) if (2f64.powi(-149)..2f64.powi(-126)).contains(&d.abs()) => {
            (a >> 63) << 31 | (d.abs() * 2f64.powi(149)) as u64
        }
        (Cast::FCut, _) => (a >> 62) << 30 | a << 5 >> 34,
        (Cast::SToF, (true, true)) => (a as i32 as f32).to_bits().into(),
        (Cast::SToF, (true, false)) => f64::from(a as i32).to_bits(),
        (Cast::SToF, (false, true)) => (a as i64 as f32).to_bits().into(),
        (Cast::SToF, (false, false)) => (a as i64 as f64).to_bits(),
        (_, (true, true)) => (s as i32 as u32).into(),
        (_, (true, false)) => s as i64 as u64,
        (_, (false, true)) => (d as i32 as u32).into(),
        (_, (false, false)) => d as i64 as u64,
    }
}

/// How often each thing happened, so that a test can show it was not empty.
#[derive(Default, Debug)]
pub struct Seen {
    pub regions: usize,
    pub deadline: usize,
    pub guard: usize,
    pub slow: usize,
    pub left: usize,
    pub loops: usize,
    pub params: usize,
    /// Regions with merged polls.
    pub ahead: usize,
    /// Accesses that need no check any more, and merged checks that failed.
    pub known: usize,
    pub check: usize,
}

/// How to cut a program into regions.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// The most instructions in one.
    pub size: usize,
    /// Whether every block writes its registers back and the next one reads them again.
    pub sync: bool,
    /// Whether to merge checks.
    pub merge: bool,
}

/// Regions by pc and mode, and whether they had to do without merged checks.
pub type Key = (u64, u64, bool);
pub type Cache = HashMap<Key, Function>;
/// Runs a region. The key identifies it.
pub type Engine<'a> = dyn FnMut(Key, &Function, &mut Machine, &mut World) -> Exit + 'a;

/// A toy machine and its program.
#[derive(Clone)]
pub struct Emu<'a> {
    pub code: &'a [Insn],
    pub m: Machine,
    pub world: World,
}

impl<'a> Emu<'a> {
    pub fn new(code: &'a [Insn], rng: &mut Rng) -> Self {
        let mut regs: Vec<u64> = (0..16).map(|r| value(rng, r)).collect();
        regs[6] = RAM_BASE + 0x400;
        regs[7] = DEVICE << 28;
        regs[LINK] = rng.below(code.len() as u64) * 4;
        regs[MODE] = 0;
        let ram = Memory {
            bytes: (0..4096).map(|_| rng.next() as u8).collect(),
            dirty: vec![0; 64],
            protect: (0..16).map(|_| rng.below(3) as u8 / 2).collect(),
        };
        let pad = Memory { bytes: (0..256).map(|_| rng.next() as u8).collect(), ..Default::default() };
        let window = Memory {
            bytes: (0..WINDOW + SPARE).map(|_| rng.next() as u8).collect(),
            dirty: vec![0; WINDOW / 64 + 1],
            protect: (0..WINDOW / 256 + 1).map(|i| if i == 15 { 1 } else { rng.below(3) as u8 / 2 }).collect(),
        };
        let m = Machine { regs, spaces: vec![ram, pad, window], ..Default::default() };
        Self { code, m, world: World::default() }
    }

    fn due(&self) -> bool {
        self.m.cycles > self.m.deadline
    }

    /// Runs one instruction. True if it polled and the deadline has passed. The guest polls after every taken transfer
    /// that does not go forward, every return and every fault.
    fn step(&mut self) -> bool {
        let at = self.m.pc as usize / 4;
        let m = &mut self.m;
        let n = |m: &Machine, r: u8| m.regs[r as usize] as u32;
        let mut next = at + 1;
        let mut poll = false;
        let mut go = |to: u32| {
            next = to as usize;
            poll = next <= at;
        };
        match self.code[at] {
            Insn::Alu(op, d, a, b) if d < W => m.regs[d as usize] = alu32(op, n(m, a), n(m, b)).into(),
            Insn::Alu(op, d, a, b) => m.regs[d as usize] = alu64(op, m.regs[a as usize], m.regs[b as usize]),
            Insn::AddI(d, a, i) => m.regs[d as usize] = n(m, a).wrapping_add(i as u32).into(),
            Insn::Un(op, d, a) => {
                let x = m.regs[a as usize];
                m.regs[d as usize] = match (op, d < W) {
                    (Un::Clz, true) => (x as u32).leading_zeros().into(),
                    (Un::Clz, false) => x.leading_zeros().into(),
                    (Un::SExt8, true) => (x as i8 as u32).into(),
                    (Un::SExt8, false) => x as i8 as u64,
                    (Un::SExt16, true) => (x as i16 as u32).into(),
                    (Un::SExt16, false) => x as i16 as u64,
                    (_, true) => float32(op, x as u32).into(),
                    (_, false) => float64(op, x),
                }
            }
            Insn::Fma(sub, d, x) => {
                m.regs[d as usize] = if d < W && x[0] >= W {
                    fma_once(sub, x.map(|r| m.regs[r as usize])).into()
                } else if d < W {
                    fma32(sub, x.map(|r| n(m, r))).into()
                } else {
                    fma64(sub, x.map(|r| m.regs[r as usize]))
                }
            }
            Insn::Widen(d, a, s) => m.regs[d as usize] = extend(n(m, a).into(), 4, s),
            Insn::Narrow(d, a) => m.regs[d as usize] = n(m, a).into(),
            Insn::Convert(op, d, a) => m.regs[d as usize] = convert(op, (a < W, d < W), m.regs[a as usize]),
            Insn::Set(op, mask, d, a, b) => {
                let one = if mask { ty(d.into()).cut(u64::MAX) } else { 1 };
                m.regs[d as usize] = if holds(op, n(m, a), n(m, b)) { one } else { 0 };
            }
            Insn::Const(d, x) => m.regs[d as usize] = x,
            Insn::Pick(op, d, [x, y], a, b) => {
                m.regs[d as usize] = n(m, if holds(op, n(m, x), n(m, y)) { a } else { b }).into()
            }
            Insn::AddMode(d, a) => m.regs[d as usize] = n(m, a).wrapping_add(m.regs[MODE] as u32).into(),
            Insn::SetMode(x) => {
                m.regs[MODE] = x.into();
                self.world.mode = x.into();
            }
            Insn::Load { d, base, offset, bytes, signed } => {
                let addr = u64::from(n(m, base).wrapping_add(offset as u32));
                let (k, p) = (bytes as usize, (addr & 0xfff) as usize);
                let raw = if is_ram(addr) && addr % u64::from(bytes) == 0 {
                    m.spaces[0].bytes[p..p + k].iter().fold(0, |x, &b| x << 8 | u64::from(b))
                } else {
                    match self.world.load(m, ram(bytes, signed), addr) {
                        Slow::Resume(x) => x,
                        Slow::Leave => return self.due(),
                    }
                };
                m.regs[d as usize] = ty(d.into()).cut(extend(raw, bytes, signed));
            }
            Insn::Store { s, base, offset, bytes } => {
                let addr = u64::from(n(m, base).wrapping_add(offset as u32));
                let p = (addr & 0xfff) as usize;
                let value = m.regs[s as usize] & (u64::MAX >> (64 - 8 * u32::from(bytes)));
                if is_ram(addr) && addr % u64::from(bytes) == 0 && m.spaces[0].protect[p >> 8] == 0 {
                    put_ram(m, p, bytes, value);
                    self.world.stores.push((bytes, addr, value));
                } else if self.world.store(m, ram(bytes, false), addr, value) == Slow::Leave {
                    return self.due();
                }
            }
            Insn::LoadPad { d, base, offset, bytes, signed } => {
                let addr = m.regs[base as usize].wrapping_add(offset as u64) & !(u64::from(bytes) - 1);
                let p = (addr & 0xff) as usize;
                let raw = if addr >> 63 == 0 {
                    (0..bytes as usize).map(|i| u64::from(m.spaces[1].bytes[p + i]) << (8 * i)).sum()
                } else {
                    let Slow::Resume(x) = self.world.load(m, pad(bytes, signed), addr) else { unreachable!() };
                    x
                };
                m.regs[d as usize] = ty(d.into()).cut(extend(raw, bytes, signed));
            }
            Insn::StorePad { s, base, offset, bytes } => {
                let addr = m.regs[base as usize].wrapping_add(offset as u64) & !(u64::from(bytes) - 1);
                let p = (addr & 0xff) as usize;
                let value = m.regs[s as usize] & (u64::MAX >> (64 - 8 * u32::from(bytes)));
                if addr >> 63 == 0 {
                    let n = bytes as usize;
                    m.spaces[1].bytes[p..p + n].copy_from_slice(&value.to_le_bytes()[..n]);
                    self.world.stores.push((bytes, addr, value));
                } else {
                    assert_eq!(self.world.store(m, pad(bytes, false), addr, value), Slow::Resume(()));
                }
            }
            Insn::LoadWin { d, base, offset, bytes, signed } => {
                let p = n(m, base).wrapping_add(offset as u32) as usize % WINDOW;
                let raw = m.spaces[2].bytes[p..p + bytes as usize].iter().fold(0, |x, &b| x << 8 | u64::from(b));
                m.regs[d as usize] = ty(d.into()).cut(extend(raw, bytes, signed));
            }
            Insn::StoreWin { s, base, offset, bytes } => {
                let addr = u64::from(n(m, base).wrapping_add(offset as u32));
                let p = addr as usize % WINDOW;
                let value = m.regs[s as usize] & (u64::MAX >> (64 - 8 * u32::from(bytes)));
                if (p..p + bytes as usize).all(|i| m.spaces[2].protect[i / 256] == 0) {
                    put_window(m, p, bytes, value);
                    self.world.stores.push((bytes, addr, value));
                } else {
                    assert_eq!(self.world.store(m, window(bytes, false), addr, value), Slow::Resume(()));
                }
            }
            Insn::Cas { space, old, new, base, bytes } => {
                let (k, all) = (bytes as usize, u64::MAX >> (64 - 8 * u32::from(bytes)));
                let mut addr = m.regs[base as usize];
                let bad = match space {
                    0 => !is_ram(addr) || !addr.is_multiple_of(bytes.into()),
                    1 => addr >> 63 == 1,
                    _ => false,
                };
                if bad {
                    self.world.fault(m, 4);
                    return self.due();
                }
                if space == 1 {
                    addr &= !(u64::from(bytes) - 1);
                }
                let p = addr as usize & [0xfff, 0xff, 0xfff][space as usize];
                let last = p + k - 1;
                if space != 1 {
                    let protect = &mut m.spaces[space as usize].protect;
                    [p >> 8, last >> 8].into_iter().filter(|&e| space == 0 || e != 15).for_each(|e| protect[e] = 0);
                }
                let there = m.spaces[space as usize].bytes[p..=last].iter();
                let found = match space {
                    1 => there.rev().fold(0, |x, &b| x << 8 | u64::from(b)),
                    _ => there.fold(0, |x, &b| x << 8 | u64::from(b)),
                };
                if found == m.regs[old as usize] & all {
                    let value = m.regs[new as usize] & all;
                    match space {
                        0 => put_ram(m, p, bytes, value),
                        1 => m.spaces[1].bytes[p..=last].copy_from_slice(&value.to_le_bytes()[..k]),
                        _ => put_window(m, p, bytes, value),
                    }
                    self.world.stores.push((bytes, addr, value));
                }
                m.regs[old as usize] = found;
            }
            Insn::Trap(a, b) => {
                if n(m, a) == n(m, b) {
                    self.world.fault(m, 3);
                    return self.due();
                }
            }
            Insn::Mix(d, a) => {
                let x = self.world.call(m, HelperId(0), &[n(m, a).into()]);
                if let Some(d) = d {
                    m.regs[d as usize] = x;
                }
            }
            Insn::Blend(d, w, a) => m.regs[d as usize] = ty(d.into()).cut(blend(m.regs[w as usize], n(m, a), n(m, a))),
            Insn::Swap(a, b) => m.regs.swap(a.into(), b.into()),
            Insn::Br(op, a, b, to) => {
                if holds(op, n(m, a), n(m, b)) {
                    go(to);
                }
            }
            Insn::Jmp(to) => go(to),
            Insn::Call(to) => {
                m.regs[LINK] = (at as u64 + 1) * 4;
                go(to);
            }
            Insn::Ret => {
                next = m.regs[LINK] as usize / 4;
                poll = true;
            }
        }
        m.cycles += u64::from(cost(at));
        m.pc = next as u64 * 4;
        poll && self.due()
    }

    /// Interprets until a poll finds the deadline passed.
    pub fn interpret(&mut self) {
        while !self.step() {}
    }

    /// The same through regions, each built on demand and then run by `engine`.
    pub fn regions(&mut self, g: &Guest, shape: Shape, cache: &mut Cache, engine: &mut Engine, seen: &mut Seen) {
        let mut careful = !shape.merge;
        loop {
            let key = (self.m.pc, self.world.mode, std::mem::replace(&mut careful, !shape.merge));
            let f = cache.entry(key).or_insert_with(|| {
                let mut f = lift(g, self.code, self.m.pc, self.world.mode, shape);
                if !key.2 && dragoon_ir::checks::merge(g, &mut f, &|_| false) {
                    seen.known += f.insts.iter().filter(|i| is_known(i.op)).count();
                }
                if !key.2 && dragoon_ir::polls::merge(&mut f, 0.0) {
                    seen.ahead += 1;
                }
                if let Err(e) = verify(g, &f) {
                    panic!("{e}\n{}", f.display(g));
                }
                seen.regions += 1;
                seen.params += f.blocks.iter().map(|b| b.params.len()).sum::<usize>();
                let back = |(i, b): &(usize, &BlockData)| b.term.edges().any(|e| e.to.0 as usize <= *i);
                seen.loops += f.blocks.iter().enumerate().filter(back).count();
                f
            });
            self.world.leaves = !key.2;
            let exit = engine(key, f, &mut self.m, &mut self.world);
            self.world.leaves = false;
            match exit {
                Exit::Deadline => {
                    seen.deadline += 1;
                    return;
                }
                Exit::Left(how) => {
                    seen.left += 1;
                    if let Leave::Stop(_) = how {
                        self.world.mode = self.m.regs[MODE];
                    }
                }
                Exit::Slow => {
                    seen.slow += 1;
                    let due = if std::mem::take(&mut self.world.left) { self.step() } else { self.due() };
                    if due {
                        return;
                    }
                }
                Exit::Check => {
                    assert!(!key.2, "a region that should have no merged checks failed one");
                    seen.check += 1;
                    careful = true;
                }
                Exit::Guard => {
                    seen.guard += 1;
                    if self.step() {
                        return;
                    }
                }
            }
        }
    }
}

fn is_known(op: Op) -> bool {
    matches!(op, Op::Load { known: Known::Fast, .. } | Op::Store { known: Known::Fast | Known::Address, .. })
}

/// Merged checks mark memory dirty a little early, and sometimes more than is written. Checks that nothing is missing from
/// `got`, then takes the difference out.
pub fn settle(got: &mut Machine, want: &Machine) {
    for (a, b) in got.spaces.iter_mut().zip(&want.spaces) {
        assert!(a.dirty.iter().zip(&b.dirty).all(|(a, b)| a >= b), "a store did not mark its memory");
        a.dirty.clone_from(&b.dirty);
    }
}

fn ram(bytes: u8, signed: bool) -> Access {
    Access { space: RAM, bytes, big: true, signed }
}

fn window(bytes: u8, signed: bool) -> Access {
    Access { space: WIN, bytes, big: true, signed }
}

fn pad(bytes: u8, signed: bool) -> Access {
    Access { space: PAD, bytes, big: false, signed }
}

/// Decodes the instructions reachable from `pc` into one region.
pub fn lift(g: &Guest, code: &[Insn], pc: u64, mode: u64, shape: Shape) -> Function {
    // Find the instructions, and those that need a block of their own.
    let entry = pc as usize / 4;
    let (mut inside, mut heads, mut todo) = (BTreeSet::new(), BTreeSet::new(), vec![entry]);
    while let Some(at) = todo.pop() {
        if inside.len() == shape.size || !inside.insert(at) {
            continue;
        }
        let (falls, to) = match code[at] {
            Insn::Br(.., to) => (true, Some(to)),
            Insn::Jmp(to) | Insn::Call(to) => (false, Some(to)),
            Insn::Ret | Insn::SetMode(_) => (false, None),
            _ => (true, None),
        };
        if let Some(to) = to {
            heads.extend([to as usize, at + 1]);
            todo.push(to as usize);
        }
        if falls {
            todo.push(at + 1);
        }
    }

    let mut b = Builder::new(g, pc);
    let blocks: BTreeMap<usize, Block> = heads.iter().filter(|h| inside.contains(h)).map(|&h| (h, b.block())).collect();
    // The entry needs a second block only if something in the region comes back to it.
    if let Some(&again) = blocks.get(&entry) {
        b.jump(again);
    }
    let first = (!blocks.contains_key(&entry)).then_some((entry, Block(0)));

    // Goes to the instruction `to`, inside the region or not.
    let go = |b: &mut Builder, at: usize, to: usize, how: Leave| {
        b.at(to as u64 * 4);
        if to <= at {
            b.poll();
        }
        match blocks.get(&to) {
            Some(&t) => {
                if shape.sync {
                    b.sync();
                    b.reload(t);
                }
                b.jump(t)
            }
            None => b.leave(how),
        }
    };
    for (head, block) in first.into_iter().chain(blocks.iter().map(|(&h, &b)| (h, b))) {
        if block != Block(0) {
            b.switch(block);
        }
        let mut at = head;
        loop {
            b.at(at as u64 * 4);
            let r = |x: u8| Reg(x.into());
            match code[at] {
                Insn::Alu(op, d, x, y) => {
                    let (x, y) = (b.read(r(x)), b.read(r(y)));
                    let v = b.bin(op, x, y);
                    b.write(r(d), v);
                }
                Insn::AddI(d, a, i) => {
                    let a = b.read(r(a));
                    let v = b.bin_imm(Bin::Add, a, i as u64);
                    b.write(r(d), v);
                }
                Insn::Un(op, d, a) => {
                    let a = b.read(r(a));
                    let v = b.un(op, a);
                    b.write(r(d), v);
                }
                Insn::Fma(sub, d, x) => {
                    let single = d < W && x[0] >= W;
                    let [x, y, z] = x.map(|x| b.read(r(x)));
                    let v = if single { b.fma_single(sub, x, y, z) } else { b.fma(sub, x, y, z) };
                    b.write(r(d), v);
                }
                Insn::Widen(d, a, signed) => {
                    let a = b.read(r(a));
                    let v = b.cast(if signed { Cast::SExt } else { Cast::ZExt }, Type::I64, a);
                    b.write(r(d), v);
                }
                Insn::Convert(op, d, a) => {
                    let a = b.read(r(a));
                    let v = b.cast(op, if d < W { Type::I32 } else { Type::I64 }, a);
                    b.write(r(d), v);
                }
                Insn::Narrow(d, a) => {
                    let a = b.read(r(a));
                    let v = b.cast(Cast::Trunc, Type::I32, a);
                    b.write(r(d), v);
                }
                Insn::Set(op, mask, d, x, y) => {
                    let (x, y) = (b.read(r(x)), b.read(r(y)));
                    let c = b.cmp(op, x, y);
                    let v = b.cast(if mask { Cast::SExt } else { Cast::ZExt }, ty(d.into()), c);
                    b.write(r(d), v);
                }
                Insn::Const(d, x) => {
                    let v = b.iconst(ty(d.into()), x);
                    b.write(r(d), v);
                }
                Insn::Pick(op, d, c, x, y) => {
                    let c = c.map(|c| b.read(r(c)));
                    let (x, y) = (b.read(r(x)), b.read(r(y)));
                    let c = b.cmp(op, c[0], c[1]);
                    let v = b.select(c, x, y);
                    b.write(r(d), v);
                }
                Insn::AddMode(d, a) => {
                    let a = b.read(r(a));
                    let x = b.assume(Type::I32, MODE_KEY, mode);
                    let v = b.bin(Bin::Add, a, x);
                    b.write(r(d), v);
                }
                Insn::SetMode(x) => {
                    let v = b.iconst(Type::I32, x.into());
                    b.write(Reg(MODE as u16), v);
                    b.cycles(cost(at));
                    b.at(at as u64 * 4 + 4);
                    b.leave(Leave::Stop(0));
                    break;
                }
                Insn::Load { d, base, offset, bytes, signed } => {
                    let a = b.read(r(base));
                    let v = b.load(ram(bytes, signed), ty(d.into()), a, offset);
                    b.write(r(d), v);
                }
                Insn::Store { s, base, offset, bytes } => {
                    let (a, v) = (b.read(r(base)), b.read(r(s)));
                    b.store(ram(bytes, false), a, offset, v);
                }
                Insn::LoadPad { d, base, offset, bytes, signed } => {
                    let (a, o) = pad_addr(&mut b, r(base), offset, bytes);
                    let v = b.load(pad(bytes, signed), ty(d.into()), a, o);
                    b.write(r(d), v);
                }
                Insn::StorePad { s, base, offset, bytes } => {
                    let (a, o) = pad_addr(&mut b, r(base), offset, bytes);
                    let v = b.read(r(s));
                    b.store(pad(bytes, false), a, o, v);
                }
                Insn::LoadWin { d, base, offset, bytes, signed } => {
                    let a = b.read(r(base));
                    let v = b.load(window(bytes, signed), ty(d.into()), a, offset);
                    b.write(r(d), v);
                }
                Insn::StoreWin { s, base, offset, bytes } => {
                    let (a, v) = (b.read(r(base)), b.read(r(s)));
                    b.store(window(bytes, false), a, offset, v);
                }
                Insn::Cas { space, old, new, base, bytes } => {
                    let a = if space == 1 { pad_addr(&mut b, r(base), 0, bytes).0 } else { b.read(r(base)) };
                    let (x, y) = (b.read(r(old)), b.read(r(new)));
                    let v = b.cas([ram, pad, window][space as usize](bytes, false), a, x, y);
                    b.write(r(old), v);
                }
                Insn::Blend(d, w, n) => {
                    let (w, n) = (b.read(r(w)), b.read(r(n)));
                    let v = if d < W { b.compute(HelperId(2), &[n, w]) } else { b.compute(HelperId(1), &[w, n, n]) };
                    b.write(r(d), v);
                }
                Insn::Trap(x, y) => {
                    let (x, y) = (b.read(r(x)), b.read(r(y)));
                    let c = b.cmp(Cmp::Ne, x, y);
                    b.guard(c);
                }
                Insn::Mix(d, a) => {
                    let a = b.read(r(a));
                    let v = b.call(HelperId(0), &[a]).unwrap();
                    if let Some(d) = d {
                        b.write(r(d), v);
                    }
                }
                Insn::Swap(x, y) => {
                    let (vx, vy) = (b.read(r(x)), b.read(r(y)));
                    b.write(r(x), vy);
                    b.write(r(y), vx);
                }
                Insn::Br(op, x, y, to) => {
                    let (x, y) = (b.read(r(x)), b.read(r(y)));
                    let c = b.cmp(op, x, y);
                    b.cycles(cost(at));
                    // Straight to both, if nothing has to happen on the way. Unlike in the general case below, the blocks may
                    // have other predecessors.
                    let near = [to as usize, at + 1].map(|t| blocks.get(&t).filter(|_| t > at && !shape.sync));
                    if let [Some(&yes), Some(&no)] = near {
                        b.branch(c, yes, no);
                        break;
                    }
                    let (yes, no) = (b.block(), b.block());
                    b.branch(c, yes, no);
                    b.switch(yes);
                    go(&mut b, at, to as usize, Leave::Jump);
                    b.switch(no);
                    go(&mut b, at, at + 1, Leave::Jump);
                    break;
                }
                Insn::Jmp(to) => {
                    b.cycles(cost(at));
                    go(&mut b, at, to as usize, Leave::Jump);
                    break;
                }
                Insn::Call(to) => {
                    let ret = at as u64 * 4 + 4;
                    let v = b.iconst(Type::I64, ret);
                    b.write(Reg(LINK as u16), v);
                    b.cycles(cost(at));
                    go(&mut b, at, to as usize, Leave::Call(ret));
                    break;
                }
                Insn::Ret => {
                    let to = b.read(Reg(LINK as u16));
                    b.cycles(cost(at));
                    b.poll_at(to);
                    b.leave_to(Leave::Return, to);
                    break;
                }
            }
            b.cycles(cost(at));
            at += 1;
            if blocks.contains_key(&at) || !inside.contains(&at) {
                go(&mut b, at - 1, at, Leave::Jump);
                break;
            }
        }
    }
    b.finish()
}

/// Aligns the address, or leaves the offset to the access if there is nothing to align.
fn pad_addr(b: &mut Builder, base: Reg, offset: i32, bytes: u8) -> (Value, i32) {
    let a = b.read(base);
    if bytes == 1 {
        return (a, offset);
    }
    let a = b.bin_imm(Bin::Add, a, offset as u64);
    (b.bin_imm(Bin::And, a, !(u64::from(bytes) - 1)), 0)
}

/// Whether the operations mean the same in `sem` as in the interpreter above, which was written separately.
#[allow(dead_code)]
pub fn check_operations() {
    use dragoon_ir::sem;
    let (narrow, wide) = AWKWARD;
    let i32s = narrow.map(u64::from);
    let same = |op: &dyn std::fmt::Debug, args: &[u64], x: u64, y: u64| {
        assert!(x == y, "{op:?} {args:x?} is {x:#x} and {y:#x}");
    };
    for (i, j) in (0..26).flat_map(|i| (0..26).map(move |j| (i, j))) {
        for op in BINS {
            let x = sem::bin(op, Type::I32, i32s[i], i32s[j]);
            same(&op, &[i32s[i], i32s[j]], x, alu32(op, narrow[i], narrow[j]).into());
            same(&op, &[wide[i], wide[j]], sem::bin(op, Type::I64, wide[i], wide[j]), alu64(op, wide[i], wide[j]));
        }
        for op in CMPS {
            let x = sem::cmp(op, Type::I32, i32s[i], i32s[j]);
            same(&op, &[i32s[i], i32s[j]], x.into(), holds(op, narrow[i], narrow[j]).into());
        }
    }
    for (i, j, sub) in (0..26 * 26).flat_map(|i| (0..52).map(move |j| (i, j / 2, j % 2 == 0))) {
        let at = [i / 26, i % 26, j];
        let (x, y) = (at.map(|i| i32s[i]), at.map(|i| wide[i]));
        let same_type = |ty| (ty, ty);
        let got = sem::fma(sub, same_type(Type::I32), x[0], x[1], x[2]);
        same(&"fma", &x, got, fma32(sub, at.map(|i| narrow[i])).into());
        same(&"fma", &y, sem::fma(sub, same_type(Type::I64), y[0], y[1], y[2]), fma64(sub, y));
    }
    let near =
        middles().chain((0..26 * 26 * 26).step_by(5).map(|i| [i / 26 / 26, i / 26 % 26, i % 26].map(|i| wide[i])));
    for (i, x) in near.enumerate() {
        let sub = i % 2 == 0;
        let got = sem::fma(sub, (Type::I64, Type::I32), x[0], x[1], x[2]);
        same(&"fma to single", &x, got, fma_once(sub, x).into());
    }
    for op in &UNS[3..] {
        (0..26).for_each(|i| same(op, &[i32s[i]], sem::un(*op, Type::I32, i32s[i]), float32(*op, narrow[i]).into()));
        (0..26).for_each(|i| same(op, &[wide[i]], sem::un(*op, Type::I64, wide[i]), float64(*op, wide[i])));
    }
    for (op, from, to) in conversions().filter(|c| !matches!(c.0, Cast::ZExt | Cast::SExt | Cast::Trunc)) {
        let numbers = numbers(from);
        for a in if from == Type::I32 { i32s } else { wide }.into_iter().chain(numbers) {
            let y = convert(op, (from == Type::I32, to == Type::I32), a);
            same(&(op, from, to), &[a], sem::cast(op, from, to, a), y);
        }
    }
    for a in numbers(Type::I32) {
        same(&"there and back", &[a], sem::cut(sem::widen(a as u32)).into(), a);
    }
}

/// Factors and a third number whose sum is close to the middle between two single-precision numbers.
#[allow(dead_code)]
pub fn middles() -> impl Iterator<Item = [u64; 3]> {
    // Its last bit decides which of the two is even. The exponent goes down to where fewer bits are left.
    let whole = [1u64 << 24 | 1, 1 << 24 | 3, (1 << 25) - 1, 1 << 23 | 1, 3 << 22, 1 << 24, 0x155_5555];
    let scales = [-24, 0, 90, 103, 104, -149, -150, -151, -152, -160, -173, -174, -175, -176, -190];
    let little = [0.0, 2f64.powi(-80), -(2f64.powi(-80)), 2f64.powi(-30), -(2f64.powi(-29)), 1.0, -0.375];
    whole.into_iter().flat_map(move |m| {
        scales.into_iter().flat_map(move |s| {
            little.into_iter().flat_map(move |l| {
                [1.0, -3.0]
                    .map(|b| [(m as f64 * 2f64.powi(s)).to_bits(), f64::to_bits(b), (l * 2f64.powi(s)).to_bits()])
            })
        })
    })
}

/// Floating-point numbers with every exponent.
#[allow(dead_code)]
pub fn numbers(ty: Type) -> impl Iterator<Item = u64> {
    let (exponents, bits) = if ty == Type::I32 { (0x100, 23) } else { (0x800, 52) };
    let all = (1u64 << bits) - 1;
    let rests = [0, 1, all, all >> 1, 1 << (bits - 1), 0x5555_5555_5555_5555 & all];
    (0..exponents).flat_map(move |e| {
        rests.into_iter().flat_map(move |r| [0, 1].map(|sign| (sign << (ty.bits() - 1 - bits) | e) << bits | r))
    })
}

/// Every conversion between numbers.
#[allow(dead_code)]
pub fn conversions() -> impl Iterator<Item = (Cast, Type, Type)> {
    use Type::{I32, I64};
    let floats = [Cast::SToF, Cast::FToS].into_iter().flat_map(|op| {
        [(I32, I32), (I32, I64), (I64, I32), (I64, I64)].into_iter().map(move |(from, to)| (op, from, to))
    });
    let widths = [(Cast::ZExt, I32, I64), (Cast::SExt, I32, I64), (Cast::Trunc, I64, I32)];
    let formats = [(Cast::FToF, I32, I64), (Cast::FToF, I64, I32), (Cast::FWiden, I32, I64), (Cast::FCut, I64, I32)];
    floats.chain(widths).chain(formats)
}
