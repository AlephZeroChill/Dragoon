//! An invented guest for tests, with the awkward parts of real ones: mixed register widths, two memory spaces, devices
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

#[derive(Clone, Copy, Debug)]
pub enum Insn {
    Alu(Bin, u8, u8, u8),
    AddI(u8, u8, i32),
    Un(Un, u8, u8),
    Widen(u8, u8, bool),
    Narrow(u8, u8),
    /// 1 if the comparison holds, or all ones for a mask.
    Set(Cmp, bool, u8, u8, u8),
    Pick(u8, u8, u8, u8),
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
    /// Faults if the registers are equal.
    Trap(u8, u8),
    /// Calls the helper. The result may be dropped.
    Mix(Option<u8>, u8),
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
                dirty: Some(ByteMap { offset: 0x100, shift: 6 }),
                protect: Some(ByteMap { offset: 0x200, shift: 8 }),
            },
            Space {
                name: "pad".into(),
                addr: Type::I64,
                check_mask: 1 << 63,
                check_value: 0,
                offset_mask: 0xff,
                storage: Storage::Bytes,
                dirty: None,
                protect: None,
            },
        ],
        helpers: vec![Helper {
            name: "mix".into(),
            params: vec![Type::I32],
            ret: Some(Type::I32),
            writes: vec![Reg(1), Reg(W.into())],
        }],
    }
}

fn ty(r: usize) -> Type {
    if r < W as usize || r == CAUSE || r == MODE { Type::I32 } else { Type::I64 }
}

fn cost(at: usize) -> u32 {
    1 + at as u32 % 3
}

const BINS: [Bin; 16] = [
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
const CMPS: [Cmp; 6] = [Cmp::Eq, Cmp::Ne, Cmp::SLt, Cmp::SLe, Cmp::ULt, Cmp::ULe];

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
    let base = if rng.below(5) == 0 { 7 } else { 6 };
    let signed = rng.below(2) == 0;
    match rng.below(42) {
        0..=6 => Insn::Alu(rng.pick(&BINS), nd(rng), n(rng), n(rng)),
        7..=10 => Insn::Alu(rng.pick(&BINS), w(rng), w(rng), w(rng)),
        11..=13 => {
            let d = nd(rng);
            Insn::AddI(d, if d >= 6 { d } else { n(rng) }, rng.below(64) as i32 * 8 - 256)
        }
        14 => Insn::Un(rng.pick(&[Un::Clz, Un::SExt8, Un::SExt16]), nd(rng), n(rng)),
        15 => Insn::Un(rng.pick(&[Un::Clz, Un::SExt8, Un::SExt16]), w(rng), w(rng)),
        16 => Insn::Widen(w(rng), n(rng), signed),
        17 => Insn::Narrow(nd(rng), w(rng)),
        18 => Insn::Set(rng.pick(&CMPS), signed, nd(rng), n(rng), n(rng)),
        19 => Insn::Pick(nd(rng), n(rng), n(rng), n(rng)),
        20 => Insn::AddMode(nd(rng), n(rng)),
        21 if rng.below(3) == 0 => Insn::SetMode(rng.below(3) as u32),
        21..=25 => Insn::Load { d: reg, base, offset, bytes, signed },
        26..=29 => Insn::Store { s: reg, base, offset, bytes },
        30 => Insn::LoadPad { d: reg, base: w(rng), offset, bytes, signed },
        31 => Insn::StorePad { s: reg, base: w(rng), offset, bytes },
        32 => Insn::Trap(n(rng), n(rng)),
        33 if signed => Insn::Mix(None, n(rng)),
        33 => Insn::Mix(Some(nd(rng)), n(rng)),
        34..=37 => Insn::Br(rng.pick(&CMPS), n(rng), n(rng), to(rng)),
        38 if rng.below(2) == 0 => Insn::Jmp(to(rng)),
        38 => Insn::Call(to(rng)),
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
}

impl World {
    fn look(&mut self, m: &Machine) -> u64 {
        for x in m.regs.iter().chain([&m.pc, &m.cycles]) {
            self.seen = (self.seen ^ x).wrapping_mul(0x0100_0000_01b3).rotate_left(23);
        }
        self.seen
    }

    fn fault(&mut self, m: &mut Machine, cause: u64) {
        self.look(m);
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
        let x = self.look(m) ^ self.latch;
        m.cycles += 3;
        Slow::Resume(x >> (64 - u32::from(acc.bytes) * 8))
    }

    fn store(&mut self, m: &mut Machine, acc: Access, addr: u64, value: u64) -> Slow<()> {
        if acc.space == RAM && (!addr.is_multiple_of(acc.bytes.into()) || !(is_ram(addr) || addr >> 28 == DEVICE)) {
            self.fault(m, 2);
            return Slow::Leave;
        }
        self.look(m);
        if acc.space == RAM && is_ram(addr) {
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
        let x = self.look(m);
        m.regs[1] = x >> 40;
        m.regs[W as usize] = x.rotate_left(9);
        m.cycles += 11;
        u64::from(args[0] as u32 ^ x as u32)
    }

    fn assumed(&mut self, key: u64) -> u64 {
        assert_eq!(key, MODE_KEY);
        self.mode
    }

    fn stored(&mut self, acc: Access, addr: u64, value: u64) {
        self.stores.push((acc.bytes, addr, value));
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
    ($name:ident, $u:ty, $s:ty, $uu:ty, $ss:ty) => {
        fn $name(op: Bin, a: $u, b: $u) -> $u {
            let (sa, sb) = (a as $s, b as $s);
            match op {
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
alu!(alu32, u32, i32, u64, i64);
alu!(alu64, u64, i64, u128, i128);

fn holds(op: Cmp, a: u32, b: u32) -> bool {
    match op {
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
        Cmp::SLt => (a as i32) < b as i32,
        Cmp::SLe => a as i32 <= b as i32,
        Cmp::ULt => a < b,
        Cmp::ULe => a <= b,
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
}

/// How to cut a program into regions.
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// The most instructions in one.
    pub size: usize,
    /// Whether every block writes its registers back and the next one reads them again.
    pub sync: bool,
}

/// Regions by pc and mode.
pub type Cache = HashMap<(u64, u64), Function>;
/// Runs a region. The key identifies it.
pub type Engine<'a> = dyn FnMut((u64, u64), &Function, &mut Machine, &mut World) -> Exit + 'a;

/// A toy machine and its program.
#[derive(Clone)]
pub struct Emu<'a> {
    pub code: &'a [Insn],
    pub m: Machine,
    pub world: World,
}

impl<'a> Emu<'a> {
    pub fn new(code: &'a [Insn], rng: &mut Rng) -> Self {
        let mut regs: Vec<u64> = (0..16).map(|r| ty(r).cut(rng.next() >> (rng.below(8) * 8))).collect();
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
        let m = Machine { regs, spaces: vec![ram, pad], ..Default::default() };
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
                }
            }
            Insn::Widen(d, a, s) => m.regs[d as usize] = extend(n(m, a).into(), 4, s),
            Insn::Narrow(d, a) => m.regs[d as usize] = n(m, a).into(),
            Insn::Set(op, mask, d, a, b) => {
                let one = if mask { u64::from(u32::MAX) } else { 1 };
                m.regs[d as usize] = if holds(op, n(m, a), n(m, b)) { one } else { 0 };
            }
            Insn::Pick(d, c, a, b) => m.regs[d as usize] = n(m, if n(m, c) != 0 { a } else { b }).into(),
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
        loop {
            let key = (self.m.pc, self.world.mode);
            let f = cache.entry(key).or_insert_with(|| {
                let f = lift(g, self.code, self.m.pc, self.world.mode, shape);
                if let Err(e) = verify(g, &f) {
                    panic!("{e}\n{}", f.display(g));
                }
                seen.regions += 1;
                seen.params += f.blocks.iter().map(|b| b.params.len()).sum::<usize>();
                let back = |(i, b): &(usize, &BlockData)| b.term.edges().any(|e| e.to.0 as usize <= *i);
                seen.loops += f.blocks.iter().enumerate().filter(back).count();
                f
            });
            match engine(key, f, &mut self.m, &mut self.world) {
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
                    if self.due() {
                        return;
                    }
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

fn ram(bytes: u8, signed: bool) -> Access {
    Access { space: RAM, bytes, big: true, signed }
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
                Insn::Widen(d, a, signed) => {
                    let a = b.read(r(a));
                    let v = b.cast(if signed { Cast::SExt } else { Cast::ZExt }, Type::I64, a);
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
                    let v = b.cast(if mask { Cast::SExt } else { Cast::ZExt }, Type::I32, c);
                    b.write(r(d), v);
                }
                Insn::Pick(d, c, x, y) => {
                    let (c, x, y) = (b.read(r(c)), b.read(r(x)), b.read(r(y)));
                    let zero = b.iconst(Type::I32, 0);
                    let c = b.cmp(Cmp::Ne, c, zero);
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
