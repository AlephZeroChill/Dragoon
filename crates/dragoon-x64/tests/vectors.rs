//! Vectors, conditions in registers, and memory at the emulator's own addresses: machine code against the evaluator, whose
//! arithmetic on lanes is plain Rust. Which NaN comes out has a third opinion here.

#![cfg(target_arch = "x86_64")]
#![allow(unsafe_code)]

use dragoon_ir::eval::{self, Host, Machine, Slow};
use dragoon_ir::guest::*;
use dragoon_ir::ir::*;
use dragoon_ir::verify::verify;
use dragoon_ir::{Builder, Function, Guest};
use dragoon_runtime::*;
use dragoon_x64::{Compiler, Tuning};
use std::mem::offset_of;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

/// Registers: eight vectors, eight numbers of 64 bits, four of 32, and four conditions. The first two numbers are
/// addresses, which no program changes.
const V: u16 = 0;
const X: u16 = 8;
const W: u16 = 16;
const C: u16 = 20;
const REGS: usize = 24;

/// Bytes of memory, and those behind its end that an access may reach.
const SIZE: usize = 0x1000;
const SPARE: usize = 16;
const START: u64 = 0x7100_0000;

#[repr(C, align(64))]
struct State {
    v: [u128; 8],
    x: [u64; 8],
    w: [u32; 4],
    /// The rest belongs to nobody.
    c: [u8; 16],
    cycles: u64,
    deadline: u64,
    pc: u64,
    next: u64,
    base: *mut u8,
    dirty: [u8; SIZE / 64 + 1],
    protect: [u8; SIZE / 256 + 1],
    /// Only for the test of links.
    links: *const u64,
}

fn layout(flat: bool) -> Layout {
    Layout {
        cycles: offset_of!(State, cycles) as i32,
        deadline: offset_of!(State, deadline) as i32,
        pc: offset_of!(State, pc) as i32,
        next: offset_of!(State, next) as i32,
        bases: if flat { vec![] } else { vec![offset_of!(State, base) as i32] },
        stop: None,
        links: None,
        patch: false,
        counts: true,
        calls: None,
    }
}

/// `flat` is whether memory has the emulator's addresses. Otherwise accesses need checks, and stores have tables.
fn guest(flat: bool, nan: NanRule) -> Guest {
    let reg = |i: u16| match i {
        X.. => match i {
            C.. => (format!("c{}", i - C), Type::I1, offset_of!(State, c) as u16 + i - C),
            W.. => (format!("w{}", i - W), Type::I32, offset_of!(State, w) as u16 + (i - W) * 4),
            _ => (format!("x{}", i - X), Type::I64, offset_of!(State, x) as u16 + (i - X) * 8),
        },
        _ => (format!("v{i}"), Type::V128, i * 16),
    };
    let table =
        |at: usize, shift| (!flat).then_some(ByteMap { base: Base::State, offset: at as i32, shift, beyond: 0 });
    let space = Space {
        name: "ram".into(),
        addr: Type::I64,
        check_mask: if flat { 0 } else { !(SIZE as u64 - 1) },
        check_value: if flat { 0 } else { START },
        offset_mask: if flat { u64::MAX } else { SIZE as u64 - 1 },
        storage: Storage::Bytes,
        unaligned: true,
        margin: false,
        guarded: false,
        dirty: table(offset_of!(State, dirty), 6),
        protect: table(offset_of!(State, protect), 8),
    };
    let helper = |name: &str, writes| Helper {
        name: name.into(),
        // As many as a helper can have.
        params: vec![Type::I64, Type::I32, Type::I64, Type::I32],
        ret: Some(Type::I64),
        writes,
    };
    Guest {
        regs: (0..REGS as u16).map(reg).map(|(name, ty, offset)| RegDesc { name, ty, offset: offset.into() }).collect(),
        spaces: vec![space],
        helpers: vec![helper("mix", vec![Reg(V + 1), Reg(X + 3), Reg(C + 2)]), helper("blend", vec![])],
        nan,
    }
}

/// The emulator, which lets no access happen outside of memory.
struct World;

impl Host for World {
    fn load(&mut self, _: &mut Machine, _: Access, _: u64) -> Slow<u64> {
        Slow::Leave
    }
    fn store(&mut self, _: &mut Machine, _: Access, _: u64, _: u64) -> Slow<()> {
        Slow::Leave
    }
    fn call(&mut self, m: &mut Machine, _: HelperId, a: &[u64]) -> u64 {
        let sum = m.get(Reg(V + 1)).rotate_left(77) ^ m.get(Reg(V + 2));
        m.set(Reg(V + 1), sum);
        m.set(Reg(X + 3), (sum >> 64) as u64 as u128);
        m.set(Reg(C + 2), sum & 1);
        blend(a)
    }
    fn compute(&mut self, _: HelperId, a: &[u64]) -> u64 {
        blend(a)
    }
    fn assumed(&mut self, key: u64) -> u64 {
        key.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }
}

fn blend(a: &[u64]) -> u64 {
    a.iter().fold(0, |r: u64, &x| r.rotate_left(x as u32 & 63).wrapping_mul(5) ^ x)
}

fn to_state(m: &Machine, s: &mut State) {
    for i in 0..REGS as u16 {
        let x = m.get(Reg(i));
        match i {
            C.. => s.c[(i - C) as usize] = x as u8,
            W.. => s.w[(i - W) as usize] = x as u32,
            X.. => s.x[(i - X) as usize] = x as u64,
            _ => s.v[i as usize] = x,
        }
    }
    (s.cycles, s.deadline, s.pc, s.next) = (m.cycles, m.deadline, m.pc, m.next.unwrap_or(NO_NEXT));
}

fn to_machine(s: &State, m: &mut Machine) {
    (m.regs, m.high) = (vec![0; REGS], vec![0; REGS]);
    for i in 0..REGS as u16 {
        let x = match i {
            C.. => s.c[(i - C) as usize].into(),
            W.. => s.w[(i - W) as usize].into(),
            X.. => s.x[(i - X) as usize].into(),
            _ => s.v[i as usize],
        };
        m.set(Reg(i), x);
    }
    (m.cycles, m.deadline, m.pc) = (s.cycles, s.deadline, s.pc);
    m.next = (s.next != NO_NEXT).then_some(s.next);
}

unsafe extern "C" fn load(state: *mut u8, exit: *const Exit, _: u64) -> Loaded {
    unsafe { (*exit).apply(state, &layout(true)) };
    Loaded { value: 0, leave: 1 }
}

unsafe extern "C" fn store(state: *mut u8, exit: *const Exit, _: u64, _: u64) -> u64 {
    unsafe { (*exit).apply(state, &layout(true)) };
    1
}

unsafe extern "C" fn mix(state: *mut u8, exit: *const Exit, a: u64, b: u64, c: u64, d: u64) -> u64 {
    unsafe {
        (*exit).apply(state, &layout(true));
        let s = &mut *state.cast::<State>();
        let mut m = Machine::default();
        to_machine(s, &mut m);
        let r = World.call(&mut m, HelperId(0), &[a, b & 0xffff_ffff, c, d & 0xffff_ffff]);
        to_state(&m, s);
        (*exit).resume(state, &layout(true));
        use_registers();
        r
    }
}

unsafe extern "C" fn just_blend(_: *mut u8, _: *const Exit, a: u64, b: u64, c: u64, d: u64) -> u64 {
    use_registers();
    blend(&[a, b & 0xffff_ffff, c, d & 0xffff_ffff])
}

/// Overwrites all vector registers, as any function may.
fn use_registers() {
    use std::arch::asm;
    macro_rules! all {
        ($($x:tt)*) => { unsafe { asm!($(concat!("pcmpeqd ", $x, ", ", $x),)* $(out($x) _,)*) } };
    }
    all!("xmm0" "xmm1" "xmm2" "xmm3" "xmm4" "xmm5" "xmm6" "xmm7"
         "xmm8" "xmm9" "xmm10" "xmm11" "xmm12" "xmm13" "xmm14" "xmm15");
}

/// A backend, its memory, and a state to run on.
struct Runner {
    flat: bool,
    layout: Layout,
    guest: Guest,
    compiler: Compiler,
    memory: Memory,
    entry: Entry,
    state: Box<State>,
    ram: Vec<u8>,
}

impl Runner {
    fn new(flat: bool, nan: NanRule, thorough_registers: bool) -> Self {
        Self::with(layout(flat), flat, nan, thorough_registers)
    }

    fn with(layout: Layout, flat: bool, nan: NanRule, thorough_registers: bool) -> Self {
        let handlers = Handlers { load, store, helpers: vec![mix, just_blend] };
        let guest = guest(flat, nan);
        let setup = Setup { guest: guest.clone(), layout: layout.clone(), handlers };
        let mut compiler = Compiler::new(setup, Tuning { thorough_registers });
        let mut memory = Memory::new(1 << 20);
        let entry = compiler.entry(&mut memory);
        let mut ram = vec![0; SIZE + SPARE];
        let state = Box::new(State {
            v: [0; 8],
            x: [0; 8],
            w: [0; 4],
            c: [0; 16],
            cycles: 0,
            deadline: 0,
            pc: 0,
            next: 0,
            base: ram.as_mut_ptr(),
            dirty: [0; SIZE / 64 + 1],
            protect: [0; SIZE / 256 + 1],
            links: std::ptr::null(),
        });
        Self { flat, layout, guest, compiler, memory, entry, state, ram }
    }

    /// Where memory starts.
    fn start(&self) -> u64 {
        if self.flat { self.ram.as_ptr() as u64 } else { START }
    }

    fn compile(&mut self, f: &Function) -> Region {
        self.memory = Memory::new(1 << 20);
        self.entry = self.compiler.entry(&mut self.memory);
        self.compiler.compile(f, &mut self.memory)
    }

    fn run(&mut self, region: &Region, m: &mut Machine) -> eval::Exit {
        let s = &mut *self.state;
        to_state(m, s);
        s.c[4..].fill(0x5a);
        self.ram.copy_from_slice(&m.spaces[0].bytes);
        if !self.flat {
            s.dirty.copy_from_slice(&m.spaces[0].dirty);
            s.protect.copy_from_slice(&m.spaces[0].protect);
        }
        let why = unsafe { self.entry.run(region, (&raw mut *s).cast(), &self.layout) };
        assert!(s.c[4..].iter().all(|&x| x == 0x5a), "wrote beyond a condition");
        to_machine(s, m);
        m.spaces[0].bytes.copy_from_slice(&self.ram);
        if !self.flat {
            m.spaces[0].dirty.copy_from_slice(&s.dirty);
        }
        match why {
            Why::Left(how) => eval::Exit::Left(how),
            Why::Deadline => eval::Exit::Deadline,
            Why::Guard => eval::Exit::Guard,
            Why::Check | Why::Fault => eval::Exit::Check,
            Why::Slow(_) => eval::Exit::Slow,
            Why::Call => unreachable!(),
        }
    }

    /// Runs the region both ways, and gives the evaluator's result.
    fn compare(&mut self, f: &Function, region: &Region, from: &Machine) -> (eval::Exit, Machine) {
        let (mut want, mut got) = (from.clone(), from.clone());
        let how = eval::run(&self.guest, f, &mut want, &mut World);
        let real = self.run(region, &mut got);
        if (real, &got) != (how, &want) {
            let named = |i: usize| (self.guest.regs[i].name.clone(), want.get(Reg(i as u16)), got.get(Reg(i as u16)));
            let differ = (0..REGS).map(named).filter(|(_, x, y)| x != y);
            let differ: Vec<_> = differ.map(|(n, x, y)| format!("{n} {x:#x} but got {y:#x}")).collect();
            let from: Vec<_> = (0..REGS).map(|i| format!("{:#x}", from.get(Reg(i as u16)))).collect();
            let rest = |m: &Machine| (m.pc, m.next, m.cycles);
            panic!(
                "{how:?}, got {real:?}; {differ:#?}, {:?} and {:?}, same memory: {}\nfrom {from:?}\n{}",
                rest(&want),
                rest(&got),
                want.spaces == got.spaces,
                f.display(&self.guest)
            );
        }
        (how, want)
    }

    fn check(&self, f: &Function) {
        verify(&self.guest, f).unwrap_or_else(|e| panic!("{e}\n{}", f.display(&self.guest)));
    }

    /// A state in which nothing has happened.
    fn fresh(&self) -> Machine {
        let tables = |n| if self.flat { vec![] } else { vec![0; n] };
        let ram = eval::Memory {
            bytes: vec![0; SIZE + SPARE],
            start: if self.flat { self.start() } else { 0 },
            dirty: tables(SIZE / 64 + 1),
            protect: tables(SIZE / 256 + 1),
        };
        let (regs, high) = (vec![0; REGS], vec![0; REGS]);
        Machine { regs, high, spaces: vec![ram], deadline: 1 << 40, ..Default::default() }
    }
}

/// Every combination of memory, NaN and register allocator.
fn runners() -> impl Iterator<Item = Runner> {
    (0..8).map(|k| Runner::new(k & 1 == 0, [NanRule::First, NanRule::Signaling][k >> 1 & 1], k & 4 != 0))
}

/// Numbers that some operation treats specially: ends of the integers of each width, and floating-point numbers with
/// awkward halves, magnitudes and NaNs.
fn special(l: Lane) -> Vec<u64> {
    let ends = |bits: u32| {
        let top = 1u64 << (bits - 1);
        [0, 1, 2, top - 1, top, top + 1, top.wrapping_sub(2) | top, top | (top - 1)]
    };
    let numbers = [1.0, 1.5, 2.5, -2.5, 0.5, 3e9, -3e9, 2147483648.0, 1e19, f64::INFINITY, f64::NEG_INFINITY, 0.1];
    match l {
        Lane::L8 => [&ends(8)[..], &[5, 15, 16, 0x7e, 0xaa]].concat(),
        Lane::L16 => [&ends(16)[..], &[0x80, 0xff, 0x100, 0x7f80, 0x3c00, 0xa5a5]].concat(),
        Lane::L32 => {
            let f = numbers.map(|x| (x as f32).to_bits().into());
            let nans = [0x7fc1_2345, 0xffc5_4321, 0xff81_2345, 0x7f8a_bcde, 0x7f7f_ffff, 0x0080_0000, 0x4effffff];
            [&ends(32)[..], &f, &nans].concat()
        }
        Lane::L64 => {
            let f = numbers.map(f64::to_bits);
            let nans = [
                0x7ff8_1234_5678_9abc,
                0xfffc_cba9_8765_4321,
                0xfff0_1234_5678_9abc,
                0x7ff0_dead_beef_0001,
                0x7fef_ffff_ffff_ffff,
                0x0010_0000_0000_0000,
                0xffff_ffff,
                0x8000_0000,
            ];
            [&ends(64)[..], &f, &nans].concat()
        }
    }
}

/// Vectors that together have every pair of special numbers in some lane.
fn pairs(l: Lane) -> Vec<[u128; 2]> {
    let all = special(l);
    let n = all.len();
    let list: Vec<(u64, u64)> = (0..n * n).map(|i| (all[i / n], all[i % n])).collect();
    let join = |x: &[(u64, u64)], of: fn(&(u64, u64)) -> u64| dragoon_ir::sem::join(l, x.iter().map(of));
    list.chunks(l.count() as usize).map(|x| [join(x, |p| p.0), join(x, |p| p.1)]).collect()
}

/// Every special number with numbers to shift it by: some below the width, and more around it than a lane has bits.
fn shifts(l: Lane) -> Vec<[u128; 2]> {
    let all = special(l);
    let by = [0, 1, 8, 16, 31, 32, 33, 47, 63, 64, 65, 128, 255, 256];
    let (n, count) = (all.len(), l.count() as usize);
    // Neighbors differ in both.
    let list: Vec<_> = (0..n * by.len()).map(|i| (all[i % n], by[(i / n + i) % by.len()])).collect();
    let join = |x: &[(u64, u64)], of: fn(&(u64, u64)) -> u64| dragoon_ir::sem::join(l, x.iter().map(of));
    list.chunks(count).map(|x| [join(x, |p| p.0), join(x, |p| p.1)]).collect()
}

fn vbins() -> impl Iterator<Item = (VBin, Lane)> {
    use VBin::*;
    let float = [FAdd, FSub, FMul, FDiv, FMin, FMax, FEq, FLt, FLe, FUn];
    let small = [Add, Sub, Eq, GtS, MinS, MinU, MaxS, MaxU];
    let with = |l: Lane, ops: &[VBin]| ops.iter().map(|&op| (op, l)).collect::<Vec<_>>();
    let all = [
        with(Lane::L8, &small),
        with(Lane::L16, &small),
        with(Lane::L16, &[Mul]),
        with(Lane::L32, &small),
        with(Lane::L32, &[Mul]),
        with(Lane::L32, &[Shl, ShrU]),
        with(Lane::L64, &[Shl, ShrU]),
        with(Lane::L32, &float),
        with(Lane::L64, &[Add, Sub, Eq, GtS, MulLowS, MulLowU]),
        with(Lane::L64, &float),
    ];
    all.into_iter().flatten()
}

fn vuns() -> impl Iterator<Item = (VUn, Lane)> {
    use VUn::*;
    let small = Lane::ALL[..3].iter().flat_map(|&l| [Abs, WidenS, WidenU].map(|op| (op, l)));
    let float = [Lane::L32, Lane::L64].into_iter();
    let float = float.flat_map(|l| [FSqrt, FNearest, FTrunc, FCeil, FFloor].map(|op| (op, l)));
    small.chain(float).chain([(SToF, Lane::L32), (FToS, Lane::L32)])
}

/// Every operation on every pair of special numbers, in registers and as constants.
#[test]
fn operations() {
    for mut r in runners().step_by(2) {
        let g = r.guest.clone();
        let fresh = r.fresh();
        let mut go = |f: &Function, inputs: &mut dyn Iterator<Item = [u128; 3]>| {
            r.check(f);
            let region = r.compile(f);
            for x in inputs {
                let mut m = fresh.clone();
                (0..).zip(x).for_each(|(i, x)| m.set(Reg(V + i), x));
                (0..).zip(x).for_each(|(i, x)| m.set(Reg(X + i), x as u64 as u128));
                (0..).zip(x).for_each(|(i, x)| m.set(Reg(W + i), x as u32 as u128));
                r.compare(f, &region, &m);
            }
        };
        let new = || {
            let mut b = Builder::new(&g, 0);
            let [x, y, z] = [0, 1, 2].map(|i| b.read(Reg(V + i)));
            (b, x, y, z)
        };
        let done = |mut b: Builder, results: &[Value]| {
            let first = V + 8 - results.len() as u16;
            (first..).zip(results).for_each(|(i, &v)| b.write(Reg(i), v));
            b.leave(Leave::Jump);
            b.finish()
        };
        let two = |l| pairs(l).into_iter().map(|[a, b]| [a, b, a ^ b]);

        for (op, l) in vbins() {
            let (mut b, x, y, _) = new();
            let results = [b.vbin(op, l, x, y), b.vbin(op, l, y, x), b.vbin(op, l, x, x)];
            let by = if let VBin::Shl | VBin::ShrU = op { shifts(l) } else { vec![] };
            go(&done(b, &results), &mut two(l).chain(by.iter().map(|&[a, b]| [a, b, 0])));
            // With constants, and with the results of others that may join it.
            let by = by.iter().step_by(9).map(|&[_, c]| [c, 0]);
            for [c, _] in pairs(l).into_iter().step_by(29).chain([[0, 0], [u128::MAX, 0]]).chain(by) {
                let (mut b, x, y, _) = new();
                let c = b.vector(c);
                let mut results = vec![b.vbin(op, l, x, c), b.vbin(op, l, c, x)];
                let ones = b.vector(!0);
                let not = b.vbin(op, l, x, y);
                let not = b.bin(Bin::Xor, not, ones);
                results.extend([not, b.bin(Bin::And, not, y), b.bin(Bin::And, x, not), b.bin(Bin::Or, not, c)]);
                go(&done(b, &results), &mut two(l).step_by(7));
            }
        }
        for (op, l) in vuns() {
            let (mut b, x, y, _) = new();
            let results = [b.vun(op, l, x), b.vun(op, l, y)];
            go(&done(b, &results), &mut two(l));
        }
        for l in Lane::ALL {
            for n in 1..l.bits() as u8 {
                let (mut b, x, _, _) = new();
                let results = [VShift::Shl, VShift::ShrS, VShift::ShrU].map(|op| b.vshift(op, l, x, n));
                go(&done(b, &results), &mut two(l).step_by(3));
            }
            // Lanes to values and back.
            for i in 0..l.count() as u8 {
                let (mut b, x, y, _) = new();
                let narrow = l.ty() == Type::I32;
                let from = b.read(Reg(if narrow { W } else { X } + 1));
                let one = b.extract(l, i, x);
                let other = b.extract(l, l.count() as u8 - 1 - i, y);
                let zero = b.iconst(l.ty(), 0);
                let odd = b.iconst(l.ty(), 0x0123_4567_89ab_cdef & if narrow { 0xffff_ffff } else { u64::MAX });
                let results = [
                    b.splat(l, from),
                    b.splat(l, one),
                    b.insert(l, i, x, from),
                    b.insert(l, i, y, one),
                    b.insert(l, i, x, zero),
                    b.insert(l, i, x, odd),
                ];
                b.write(Reg(if narrow { W } else { X } + 2), one);
                b.write(Reg(if narrow { W } else { X } + 3), other);
                go(&done(b, &results), &mut two(l).step_by(3));
            }
        }
        // What is above a number from another register is zero.
        let (mut b, x, y, _) = new();
        let (n, w) = (b.read(Reg(X)), b.read(Reg(W + 1)));
        let (low, half) = (b.cast(Cast::Trunc, Type::I32, x), b.cast(Cast::Trunc, Type::I64, y));
        let sum = b.bin(Bin::FAdd, low, w);
        let product = b.bin(Bin::FMul, half, n);
        let loose = [n, w, low, half, sum, product].map(|v| b.cast(Cast::ZExt, Type::V128, v));
        go(&done(b, &loose), &mut two(Lane::L32).chain(two(Lane::L64)));

        // Multiply and add, with either sign.
        for k in 0..16 {
            let (l, sub, [negative, less]) = ([Lane::L32, Lane::L64][k & 1], k & 2 != 0, [4, 8].map(|i| k & i != 0));
            let (mut b, x, y, z) = new();
            let sign = 1u64 << (l.bits() - 1);
            let signs = b.vector(dragoon_ir::sem::join(l, [sign; 4].into_iter().take(l.count() as usize)));
            let factor = if negative { b.bin(Bin::Xor, x, signs) } else { x };
            let rest = if less { b.bin(Bin::Xor, z, signs) } else { z };
            let of = [0, 1, 2].map(|i| b.read(Reg(if l == Lane::L32 { W } else { X } + i)));
            let one = if negative { b.bin_imm(Bin::Xor, of[0], sign) } else { of[0] };
            let last = if less { b.bin_imm(Bin::Xor, of[2], sign) } else { of[2] };
            let one = b.fma(sub, one, of[1], last);
            let one = b.cast(Cast::ZExt, Type::V128, one);
            let results = [b.vfma(l, sub, factor, y, rest), b.vfma(l, sub, y, factor, x), one];
            let all = special(l);
            let n = all.len();
            let lane = |i: usize, j: usize, k: usize| [all[i % n], all[j % n], all[k % n]];
            let mut triples = (0..n * n * n).step_by(l.count() as usize).map(|at| {
                let lanes = (at..).take(l.count() as usize).map(|i| lane(i / n / n, i / n, i));
                let lanes: Vec<_> = lanes.collect();
                [0, 1, 2].map(|k| dragoon_ir::sem::join(l, lanes.iter().map(|x| x[k])))
            });
            go(&done(b, &results), &mut triples);
        }
    }
}

/// Every way to choose bytes that has an instruction of its own, others close to it, and any.
#[test]
fn shuffles() {
    let mut r = Runner::new(true, NanRule::First, false);
    let g = r.guest.clone();
    let mut rng = Rng(5);
    let mut from = r.fresh();
    from.set(Reg(V), u128::from_le_bytes(std::array::from_fn(|i| i as u8 + 1)));
    from.set(Reg(V + 1), u128::from_le_bytes(std::array::from_fn(|i| i as u8 + 0x81)));
    let mut plans: Vec<[u8; 16]> = vec![];
    for size in [1, 2, 4, 8] {
        let n = 16 / size;
        // From lanes to bytes.
        let mut add = |lane: &dyn Fn(usize) -> u8| {
            plans.push(std::array::from_fn(|i| match lane(i / size) {
                255 => 255,
                x => x * size as u8 + (i % size) as u8,
            }));
        };
        let m = n as u8;
        for a in [0, m] {
            for b in [0, m, 255] {
                let second = |x: u8| if b == 255 { 255 } else { b + x };
                // Alternating from either half, every other one, pairs across, and one side after the other.
                add(&|i| if i % 2 == 0 { a + i as u8 / 2 } else { second(i as u8 / 2) });
                add(&|i| if i % 2 == 0 { a + m / 2 + i as u8 / 2 } else { second(m / 2 + i as u8 / 2) });
                for odd in [0, 1] {
                    add(&|i| if i < n / 2 { a + 2 * i as u8 + odd } else { second(2 * (i - n / 2) as u8 + odd) });
                    add(&|i| if i % 2 == 0 { a + i as u8 + odd } else { second(i as u8 - 1 + odd) });
                    add(&|i| if i % 2 == odd as usize { a + i as u8 } else { second(i as u8) });
                }
                add(&|i| if i < n / 2 { a + i as u8 } else { second(i as u8) });
                add(&|i| if i < n / 2 { a + i as u8 } else { second(i as u8 - m / 2) });
                add(&|i| if i < n / 2 { a + i as u8 + m / 2 } else { second(i as u8) });
            }
            add(&|i| a + (n - 1 - i) as u8);
            for k in 0..n {
                add(&|_| a + k as u8);
                add(&|i| if i == k { a } else { m - a + i as u8 });
                add(&|i| if i + k < n { a + (i + k) as u8 } else { 255 });
                add(&|i| if i >= k { a + (i - k) as u8 } else { 255 });
                add(&|i| ((i + k) as u8 + a) % (2 * m));
                add(&|i| a + ((i + k) % n) as u8);
            }
            // Turned around within larger lanes.
            for group in [2, 4, 8].into_iter().filter(|&x| x <= n) {
                add(&|i| a + (i ^ (group - 1)) as u8);
            }
        }
        for _ in 0..100 {
            let random: Vec<u8> = (0..n).map(|_| rng.below(2 * n as u64) as u8).collect();
            let one: Vec<u8> = random.iter().map(|x| x % m).collect();
            let holes: Vec<u8> = random.iter().map(|&x| if rng.one_in(4) { 255 } else { x }).collect();
            for x in [random, one, holes] {
                add(&|i| x[i]);
            }
        }
    }
    // One byte different from something regular.
    for i in 0..plans.len() {
        let mut near = plans[i];
        near[rng.below(16) as usize] = rng.below(33) as u8;
        near.iter_mut().filter(|x| **x == 32).for_each(|x| *x = 255);
        plans.push(near);
    }
    for all in plans.chunks(3) {
        let mut b = Builder::new(&g, 0);
        let (x, y) = (b.read(Reg(V)), b.read(Reg(V + 1)));
        for (i, &from) in all.iter().enumerate() {
            let v = b.shuffle(from, x, y);
            b.write(Reg(V + 2 + i as u16), v);
            // The same vector twice.
            let v = b.shuffle(from, y, y);
            b.write(Reg(V + 5 + i as u16), v);
        }
        b.leave(Leave::Jump);
        let f = b.finish();
        r.check(&f);
        let region = r.compile(&f);
        let (_, m) = r.compare(&f, &region, &from);
        // The evaluator is easy enough to say again.
        for (i, plan) in all.iter().enumerate() {
            let byte = |i: u8| if i == 255 { 0 } else { i % 16 + 1 + (i & 16) * 8 };
            assert_eq!(m.get(Reg(V + 2 + i as u16)).to_le_bytes(), plan.map(byte), "{plan:?}");
        }
    }
}

/// Goes straight to another region while more values must reach the state than there are registers. The way there must
/// survive writing each kind of them.
#[test]
fn links_with_many_values() {
    const DONE: Leave = Leave::Stop(5);
    let place = offset_of!(State, links) as i32;
    let direct = Links::Direct(Direct { table: place, start: 0, count: 8, shift: 2, twice: false });
    let hashed = Links::Hashed(Hashed { table: place, bits: 3, shift: 2 });
    for (links, thorough, known) in (0..8).map(|k| ([direct, hashed][k & 1], k & 2 != 0, k & 4 != 0)) {
        let mut r = Runner::with(Layout { links: Some(links), ..layout(true) }, true, NanRule::First, thorough);
        let g = r.guest.clone();
        for first in 0..14 {
            // New values for all numbers and conditions but the address, starting with another one each time.
            let mut b = Builder::new(&g, 0);
            let all: Vec<_> = (X + 2..REGS as u16).map(Reg).collect();
            let old: Vec<_> = all.iter().map(|&reg| b.read(reg)).collect();
            for i in (0..all.len()).map(|i| (i + first) % all.len()) {
                let (x, near) = (old[i], old[(i + 1) % all.len()]);
                let v = match b.ty(x) {
                    Type::I1 => b.cmp(Cmp::ULt, old[i % 4], old[i % 4 + 1]),
                    t if t == b.ty(near) => b.bin(Bin::Add, x, near),
                    t => b.bin_imm(Bin::Add, x, t.bits().into()),
                };
                b.write(all[i], v);
            }
            if known {
                b.at(12);
                b.leave(Leave::Jump);
            } else {
                let to = b.read(Reg(X));
                b.leave_to(Leave::Jump, to);
            }
            let f = b.finish();
            let mut b = Builder::new(&g, 12);
            b.leave(DONE);
            let next = b.finish();
            r.check(&f);
            r.check(&next);
            r.memory = Memory::new(1 << 20);
            r.entry = r.compiler.entry(&mut r.memory);
            let [from, to] = [&f, &next].map(|f| r.compiler.compile(f, &mut r.memory));
            // Every place has a link in it, but only the right one is for this pc.
            let code = to.entries[0].1 as u64;
            let mut table = [1, 0].repeat(8);
            match links {
                Links::Direct(d) => table[d.index(12).unwrap()] = code,
                Links::Hashed(h) => table[h.index(12) * 2..][..2].copy_from_slice(&[12, code]),
            }
            r.state.links = table.as_ptr();
            let mut m = r.fresh();
            let mut rng = Rng(first as u64);
            (V..C).for_each(|i| m.set(Reg(i), if i < X { rng.next().into() } else { (rng.next() >> 33).into() }));
            m.set(Reg(X), 12);
            let mut want = m.clone();
            assert_eq!(eval::run(&g, &f, &mut want, &mut World), eval::Exit::Left(Leave::Jump));
            assert_eq!(eval::run(&g, &next, &mut want, &mut World), eval::Exit::Left(DONE));
            assert_eq!(r.run(&from, &mut m), eval::Exit::Left(DONE), "{links:?}, {thorough}, {known}, {first}");
            assert!(m == want, "{links:?}, {thorough}, {known}, {first}: {m:?} is not {want:?}");
        }
    }
}

/// Which NaN comes out, by the words of [`NanRule`].
#[test]
fn nans() {
    for mut r in runners().step_by(2) {
        let g = r.guest.clone();
        for l in [Lane::L32, Lane::L64] {
            let (ty, wide) = (l.ty(), l == Lane::L64);
            let quiet = if wide { 1u64 << 51 } else { 1 << 22 };
            let sign = 1u64 << (l.bits() - 1);
            let infinity = if wide { f64::INFINITY.to_bits() } else { f32::INFINITY.to_bits().into() };
            let one = if wide { 1f64.to_bits() } else { 1f32.to_bits().into() };
            let values =
                [infinity | quiet | 5, infinity | 6 | sign, infinity | quiet | 7 | sign, infinity | 8, infinity];
            let values = [&values[..], &[0, one, infinity | sign]].concat();
            let nan = |x: u64| x & !sign > infinity;
            // The order in which operands count, and a condition for the default.
            let want = |order: &[u64], other: bool| {
                let first =
                    if g.nan == NanRule::First { None } else { order.iter().find(|&&x| nan(x) && x & quiet == 0) };
                match first.or(order.iter().find(|&&x| nan(x))) {
                    Some(&x) if !other => x | quiet,
                    _ => infinity | quiet | if g.nan == NanRule::First { sign } else { 0 },
                }
            };
            let mut b = Builder::new(&g, 0);
            let kind = if wide { X } else { W };
            let all = [0, 1, 2].map(|i| b.read(Reg(kind + i)));
            let vectors = all.map(|x| b.splat(l, x));
            let bins = [Bin::FAdd, Bin::FSub, Bin::FMul, Bin::FDiv];
            let vbins = [VBin::FAdd, VBin::FSub, VBin::FMul, VBin::FDiv];
            let mut results: Vec<Value> = bins.iter().map(|&op| b.bin(op, all[0], all[1])).collect();
            results.push(b.un(Un::FSqrt, all[0]));
            results.extend([false, true].map(|sub| b.fma(sub, all[0], all[1], all[2])));
            let many = vbins.iter().map(|&op| b.vbin(op, l, vectors[0], vectors[1]));
            let mut many: Vec<Value> = many.collect();
            many.push(b.vun(VUn::FSqrt, l, vectors[0]));
            many.extend([false, true].map(|sub| b.vfma(l, sub, vectors[0], vectors[1], vectors[2])));
            for (i, (&one, &all)) in results.iter().zip(&many).enumerate() {
                let place = b.iconst(Type::I64, 0);
                let place = if r.flat { b.read(Reg(X + 7)) } else { b.bin_imm(Bin::Or, place, START) };
                let acc = |bytes| Access { space: SpaceId(0), bytes, big: false, signed: false };
                b.store(acc(16), place, i as i32 * 32, all);
                b.store(acc(ty.bits() as u8 / 8), place, i as i32 * 32 + 16, one);
            }
            b.leave(Leave::Jump);
            let f = b.finish();
            r.check(&f);
            let region = r.compile(&f);
            let mut m = r.fresh();
            m.set(Reg(X + 7), r.start().into());
            let n = values.len();
            for at in 0..n * n * n {
                let [x, y, z] = [at / n / n, at / n % n, at % n].map(|i| values[i]);
                (0..).zip([x, y, z]).for_each(|(i, x)| m.set(Reg(kind + i), x.into()));
                let (_, done) = r.compare(&f, &region, &m);
                let inf = |x: u64| x & !sign == infinity;
                let zero_times_inf = inf(x) && y & !sign == 0 || inf(y) && x & !sign == 0;
                let fma = match g.nan {
                    NanRule::First => want(&[x, y, z], false),
                    NanRule::Signaling => want(&[z, x, y], zero_times_inf && z & quiet != 0),
                };
                let orders = [vec![x, y], vec![x, y], vec![x, y], vec![x, y], vec![x], vec![x, y, z], vec![x, y, z]];
                for (i, order) in orders.iter().enumerate() {
                    let bytes = &done.spaces[0].bytes[i * 32..][..32];
                    let size = ty.bits() as usize / 8;
                    for one in bytes[..16 + size].chunks(size) {
                        let mut whole = [0; 8];
                        whole[..size].copy_from_slice(one);
                        let got = u64::from_le_bytes(whole);
                        assert!(nan(got) || !order.iter().any(|&x| nan(x)), "{i}: {x:x} {y:x} {z:x} is {got:x}");
                        let want = if i < 5 { want(order, false) } else { fma };
                        assert!(!nan(got) || got == want, "{i}: {x:x} {y:x} {z:x} is {got:x} and not {want:x}");
                    }
                }
            }
        }
    }
}

/// Makes a random region. Every kind of value is used wherever it fits.
struct Maker<'a, 'g> {
    b: Builder<'g>,
    rng: &'a mut Rng,
    flat: bool,
    /// Values that exist here: vectors, both sizes of numbers, and conditions.
    pool: [Vec<Value>; 4],
}

fn kind(t: Type) -> usize {
    match t {
        Type::V128 => 0,
        Type::I64 => 1,
        Type::I32 => 2,
        Type::I1 => 3,
    }
}

impl Maker<'_, '_> {
    fn any(&mut self, t: Type) -> Value {
        let all = &self.pool[kind(t)];
        let n = all.len() as u64;
        // Mostly one of the last.
        let back = if self.rng.one_in(3) { self.rng.below(n) } else { self.rng.below(n.min(4)) };
        all[(n - 1 - back) as usize]
    }

    fn lane(&mut self) -> Lane {
        self.rng.pick(&Lane::ALL)
    }

    fn special(&mut self, l: Lane) -> u64 {
        let all = special(l);
        self.rng.pick(&all)
    }

    fn constant(&mut self) -> Value {
        let l = self.lane();
        let x = self.special(l);
        let x = match self.rng.below(6) {
            0 => 0,
            1 => u128::MAX,
            2 => u128::from(self.rng.next()) << 64 | u128::from(self.rng.next()),
            // Signs, or everything else.
            3 => dragoon_ir::sem::join(l, vec![1 << (l.bits() - 1); l.count() as usize]),
            4 => dragoon_ir::sem::join(l, vec![!(1 << (l.bits() - 1)); l.count() as usize]),
            _ => dragoon_ir::sem::join(l, vec![x; l.count() as usize]),
        };
        self.b.vector(x)
    }

    fn number(&mut self, t: Type) -> Value {
        let x = self.special(if t == Type::I64 { Lane::L64 } else { Lane::L32 });
        let x = if self.rng.one_in(2) { x & 0xff } else { x };
        self.b.iconst(t, x)
    }

    /// An address that is usually good.
    fn address(&mut self) -> (Value, i32) {
        let base = self.b.read(Reg(X + self.rng.below(2) as u16));
        let i = self.any(Type::I64);
        let n = self.rng.below(5);
        let i = self.b.bin_imm(Bin::And, i, 0x3ff >> n);
        let i = if n == 0 { i } else { self.b.bin_imm(Bin::Shl, i, n) };
        let a = match self.rng.below(6) {
            0..3 => base,
            3 => self.b.bin(Bin::Add, i, base),
            _ => self.b.bin(Bin::Add, base, i),
        };
        // Rarely outside, if that is allowed.
        let far = !self.flat && self.rng.one_in(20);
        (a, if far { 0x1000 } else { self.rng.below(0x400) as i32 - 0x200 })
    }

    fn step(&mut self) -> Option<Value> {
        use Type::*;
        let numbers = [I64, I32];
        let v = match self.rng.below(44) {
            0..8 => {
                let all: Vec<_> = vbins().collect();
                let (op, l) = self.rng.pick(&all);
                let (x, y) = (self.any(V128), self.any(V128));
                self.b.vbin(op, l, x, y)
            }
            8..11 => {
                let all: Vec<_> = vuns().collect();
                let (op, l) = self.rng.pick(&all);
                let x = self.any(V128);
                self.b.vun(op, l, x)
            }
            11..13 => {
                let (op, l) = (self.rng.pick(&[VShift::Shl, VShift::ShrS, VShift::ShrU]), self.lane());
                let (x, n) = (self.any(V128), self.rng.below(l.bits().into()) as u8);
                self.b.vshift(op, l, x, n)
            }
            13..15 => {
                let (l, sub) = (self.rng.pick(&[Lane::L32, Lane::L64]), self.rng.one_in(2));
                let [x, y, z] = [0; 3].map(|_| self.any(V128));
                let sign = self.b.vector(dragoon_ir::sem::join(l, vec![1 << (l.bits() - 1); l.count() as usize]));
                let x = if self.rng.one_in(2) { self.b.bin(Bin::Xor, x, sign) } else { x };
                self.b.vfma(l, sub, x, y, z)
            }
            15 => {
                let l = self.lane();
                let x = self.any(l.ty());
                self.b.splat(l, x)
            }
            16..18 => {
                let l = self.lane();
                let (i, x) = (self.rng.below(l.count().into()) as u8, self.any(V128));
                self.b.extract(l, i, x)
            }
            18..20 => {
                let l = self.lane();
                let (i, x, y) = (self.rng.below(l.count().into()) as u8, self.any(V128), self.any(l.ty()));
                self.b.insert(l, i, x, y)
            }
            20..23 => {
                let size = self.rng.pick(&[1, 2, 4, 8]);
                let lanes: Vec<u8> = (0..16 / size).map(|_| self.rng.below(32 / size as u64) as u8).collect();
                let mut from = std::array::from_fn(|i| lanes[i / size] * size as u8 + (i % size) as u8);
                if self.rng.one_in(4) {
                    let at = self.rng.below(16) as usize;
                    from[at..].fill(255);
                }
                let (x, y) = (self.any(V128), self.any(V128));
                self.b.shuffle(from, x, y)
            }
            23 => {
                let (x, y) = (self.any(V128), self.any(V128));
                self.b.lookup(x, y)
            }
            24..28 => {
                let op = self.rng.pick(&[Bin::And, Bin::Or, Bin::Xor]);
                let (x, y) = (self.any(V128), self.any(V128));
                let ones = self.b.vector(!0);
                let y = if self.rng.one_in(3) { self.b.bin(Bin::Xor, y, ones) } else { y };
                if self.rng.one_in(2) { self.b.bin(op, x, y) } else { self.b.bin(op, y, x) }
            }
            28 => self.constant(),
            29..31 => {
                let t = self.rng.pick(&[V128, V128, I64, I32]);
                let (c, x, y) = (self.any(I1), self.any(t), self.any(t));
                self.b.select(c, x, y)
            }
            31 => {
                let t = self.rng.pick(&numbers);
                let x = self.any(V128);
                self.b.cast(Cast::Trunc, t, x)
            }
            32..34 => {
                let t = self.rng.pick(&numbers);
                let x = if self.rng.one_in(8) { self.number(t) } else { self.any(t) };
                self.b.cast(Cast::ZExt, V128, x)
            }
            34..37 => {
                use Bin::*;
                let op = self.rng.pick(&[Add, Sub, And, Or, Xor, Shl, ShrU, FAdd, FSub, FMul, FDiv]);
                let t = self.rng.pick(&numbers);
                let (x, y) = (self.any(t), if self.rng.one_in(3) { self.number(t) } else { self.any(t) });
                self.b.bin(op, x, y)
            }
            37 => {
                let t = self.rng.pick(&numbers);
                let [x, y, z] = [0; 3].map(|_| self.any(t));
                let sub = self.rng.one_in(2);
                let sign = 1 << (t.bits() - 1);
                let x = if self.rng.one_in(2) { self.b.bin_imm(Bin::Xor, x, sign) } else { x };
                self.b.fma(sub, x, y, z)
            }
            38..40 => {
                use Cmp::*;
                let op = self.rng.pick(&[Eq, Ne, SLt, SLe, ULt, ULe, FEq, FLt, FLe, FUn]);
                let t = self.rng.pick(&numbers);
                let (x, y) = (self.any(t), self.any(t));
                self.b.cmp(op, x, y)
            }
            40 => {
                let x = self.b.assume(I64, 3, 3u64.wrapping_mul(0x9e37_79b9_7f4a_7c15));
                if self.rng.one_in(2) { x } else { self.b.cast(Cast::ZExt, V128, x) }
            }
            41 => {
                let args = [I64, I32, I64, I32].map(|t| self.any(t));
                match self.rng.below(3) {
                    0 => self.b.call(HelperId(0), &args).unwrap(),
                    _ => self.b.compute(HelperId(1), &args),
                }
            }
            42 => {
                let c = self.any(I1);
                if self.rng.one_in(12) {
                    self.b.guard(c);
                } else {
                    self.b.fence();
                }
                return None;
            }
            _ => {
                let bytes = self.rng.pick(&[1, 2, 4, 8, 16, 16, 16, 16]);
                let small = bytes < 16;
                let acc = Access {
                    space: SpaceId(0),
                    bytes,
                    big: small && self.rng.one_in(3),
                    signed: small && self.rng.one_in(3),
                };
                let t = match bytes {
                    16 => V128,
                    8 => I64,
                    _ => self.rng.pick(&numbers),
                };
                let (a, offset) = self.address();
                if self.rng.one_in(2) {
                    let x = self.any(t);
                    self.b.store(Access { signed: false, ..acc }, a, offset, x);
                    return None;
                }
                self.b.load(acc, t, a, offset)
            }
        };
        Some(v)
    }

    /// Everything that a block does before it ends.
    fn body(&mut self, steps: u64) {
        for i in 0..steps {
            if self.rng.one_in(6) {
                self.b.at(self.rng.below(1 << 20) * 4);
                self.b.cycles(self.rng.below(3) as u32);
            }
            if self.rng.one_in(5) || i == 0 {
                let r = Reg(self.rng.below(REGS as u64) as u16);
                let v = self.b.read(r);
                self.pool[kind(self.b.ty(v))].push(v);
            }
            if let Some(v) = self.step() {
                let t = self.b.ty(v);
                self.pool[kind(t)].push(v);
                if self.rng.one_in(2) {
                    let (first, n) = [(V, 8), (X + 2, 6), (W, 4), (C, 4)][kind(t)];
                    self.b.write(Reg(first + self.rng.below(n) as u16), v);
                }
            }
        }
    }
}

fn program(rng: &mut Rng, g: &Guest) -> Function {
    let flat = g.spaces[0].flat();
    let mut m = Maker { b: Builder::new(g, 0), rng, flat, pool: Default::default() };
    for i in 0..REGS as u16 {
        let v = m.b.read(Reg(i));
        m.pool[kind(m.b.ty(v))].push(v);
    }
    let count = 1 + m.rng.below(5) as usize;
    let mut blocks = vec![m.b.block()];
    let steps = m.rng.below(12);
    m.body(steps);
    m.b.jump(blocks[0]);
    let first = m.pool.clone();
    let mut i = 0;
    while i < blocks.len() {
        m.b.switch(blocks[i]);
        // What the entry made exists everywhere, but some blocks only use registers.
        if m.rng.one_in(2) {
            m.pool = first.clone();
        } else {
            m.pool = Default::default();
            for r in [V, V + 1, V + 2, X, X + 2, W, W + 1, C, C + 1] {
                let v = m.b.read(Reg(r));
                m.pool[kind(m.b.ty(v))].push(v);
            }
        }
        m.b.at(i as u64 * 4096);
        m.b.cycles(1);
        m.b.poll();
        let steps = m.rng.pick(&[0, 3, 10, 30, 60]);
        m.body(steps);
        m.b.cycles(1);
        // To one that exists, or to a new one.
        let mut target = |m: &mut Maker| {
            let k = m.rng.below(count as u64) as usize;
            if k >= blocks.len() {
                blocks.push(m.b.block());
            }
            blocks[k.min(blocks.len() - 1)]
        };
        i += 1;
        match m.rng.below(6) {
            0 => {
                let to = target(&mut m);
                m.b.jump(to);
            }
            1 => m.b.leave(Leave::Jump),
            2 => {
                let to = m.any(Type::I64);
                m.b.leave_to(Leave::Return, to);
            }
            _ => {
                let (c, yes) = (m.any(Type::I1), target(&mut m));
                if m.rng.one_in(4) {
                    let after = m.b.block();
                    m.b.branch(c, yes, after);
                    m.b.switch(after);
                    m.b.leave(Leave::Stop(1));
                } else {
                    let no = target(&mut m);
                    m.b.branch(c, yes, no);
                }
            }
        }
    }
    let mut f = m.b.finish();
    if m.rng.one_in(2) {
        verify(g, &f).unwrap_or_else(|e| panic!("{e}\n{}", f.display(g)));
        dragoon_ir::checks::merge(g, &mut f, &|_| false);
        dragoon_ir::polls::merge(&mut f, dragoon_ir::polls::LEAST);
    }
    f
}

fn programs(seeds: std::ops::Range<u64>, mut r: Runner) {
    let g = r.guest.clone();
    let mut seen = [0; 6];
    for seed in seeds {
        let mut rng = Rng(seed);
        let f = program(&mut rng, &g);
        r.check(&f);
        let region = r.compile(&f);
        for _ in 0..12 {
            let mut m = r.fresh();
            m.deadline = rng.below(100);
            for i in 0..REGS as u16 {
                let l = rng.pick(&Lane::ALL);
                let all = special(l);
                let x = dragoon_ir::sem::join(l, (0..l.count()).map(|_| rng.pick(&all)));
                // Near the end of memory or far away, if that is allowed.
                let bad = !r.flat && rng.one_in(3);
                let far = if bad { rng.pick(&[0x600, 0x7f8, 0xb00, 0xdf0, 1 << 32]) } else { 0 };
                m.set(
                    Reg(i),
                    match i {
                        C.. => x & 1,
                        W.. => x as u32 as u128,
                        _ if i == X => (r.start() + 0x200 + far).into(),
                        _ if i == X + 1 => (r.start() + 0x7f3 + far / 2).into(),
                        X.. => x as u64 as u128,
                        _ => x,
                    },
                );
            }
            m.spaces[0].bytes.iter_mut().for_each(|x| *x = rng.next() as u8);
            let last = m.spaces[0].protect.len();
            m.spaces[0]
                .protect
                .iter_mut()
                .enumerate()
                .for_each(|(i, x)| *x = u8::from(rng.one_in(20) || i + 2 >= last));
            let (how, _) = r.compare(&f, &region, &m);
            seen[match how {
                eval::Exit::Left(Leave::Return) => 0,
                eval::Exit::Left(_) => 1,
                eval::Exit::Deadline => 2,
                eval::Exit::Guard => 3,
                eval::Exit::Slow => 4,
                eval::Exit::Check => 5,
            }] += 1;
        }
    }
    println!("{seen:?}");
    let least = if r.flat { [50, 50, 50, 10, 0, 0] } else { [50, 50, 50, 10, 10, 10] };
    assert!(seen.iter().zip(least).all(|(&n, least)| n >= least), "{seen:?}");
}

/// One test for each combination, so that they run at the same time.
macro_rules! programs {
    ($($name:ident $k:literal)*) => { $(
        #[test]
        fn $name() {
            programs($k * 1000..$k * 1000 + 600, runners().nth($k).unwrap());
        }
    )* };
}

programs! {
    flat_fast 0 checked_fast 1 flat_signaling_fast 2 checked_signaling_fast 3
    flat_thorough 4 checked_thorough 5 flat_signaling_thorough 6 checked_signaling_thorough 7
}

/// What has never run is behind the rest, and says when it runs after all. Jumps to what is near are short.
#[test]
fn blocks_that_never_ran() {
    let runner = |thorough| Runner::new(true, NanRule::First, thorough);
    let mut usual = [0; 3];
    for (mut r, unseen) in [false, true].into_iter().flat_map(|t| (0..8u32).map(move |unseen| (runner(t), unseen))) {
        let g = r.guest.clone();
        // One of two blocks, each with a number that shows where it is, and then the last one.
        let numbers = [0x1234_5678, 0x2345_6789, 0x3456_789a];
        let pcs = [0x100, 0x200, 0x300];
        let mut b = Builder::new(&g, 0);
        let blocks = [0, 1, 2].map(|_| b.block());
        let which = b.read(Reg(C));
        b.branch(which, blocks[0], blocks[1]);
        for (i, block) in blocks.into_iter().enumerate() {
            b.switch(block);
            b.at(pcs[i]);
            let (old, k) = (b.read(Reg(X + 2 + i as u16)), b.iconst(Type::I64, numbers[i]));
            let v = b.bin(Bin::Xor, old, k);
            b.write(Reg(X + 2 + i as u16), v);
            if i < 2 { b.jump(blocks[2]) } else { b.leave(Leave::Jump) }
        }
        let mut f = b.finish();
        // Far from the code, or within reach of it.
        r.memory = Memory::new(1 << 20);
        let mut far = Box::new([0u8; 3]);
        let near = Memory::new(4096);
        let bytes = if unseen % 2 == 0 { far.as_mut_ptr() } else { near.next() as *mut u8 };
        let which = |pc| pcs.iter().position(|&x| x == pc).filter(|i| unseen >> i & 1 != 0);
        let note = |i| Note { byte: bytes.wrapping_add(i) as usize, bit: i as u8 };
        f.note(|spot| which(spot.pc).map(note));
        r.check(&f);
        let region = r.compile(&f);
        let code = unsafe { std::slice::from_raw_parts(region.address as *const u8, region.cost.bytes) };
        let place = |i: usize| code.windows(4).position(|w| w == (numbers[i] as u32).to_le_bytes()).unwrap();
        // Otherwise they keep their order.
        let mut order = [0, 1, 2];
        order.sort_by_key(|&i| place(i));
        if unseen == 0 {
            usual = order;
        }
        let mut want = usual;
        want.sort_by_key(|i| unseen >> i & 1);
        assert_eq!(order, want, "{unseen}");
        assert!(!code.windows(2).any(|w| w[0] == 0x0f && w[1] & 0xf0 == 0x80), "a long jump");

        let mut ran = 0;
        for taken in [true, true, false] {
            let mut m = r.fresh();
            m.set(Reg(C), taken.into());
            r.compare(&f, &region, &m);
            ran |= if taken { 0b101 } else { 0b110 };
            let set = (0..3).fold(0, |all, i| all | u32::from(unsafe { *bytes.add(i) }));
            assert_eq!(set, ran & unseen);
        }
    }
}

/// Profile weights order hot fall-through chains, and profile counters increment on each executed block.
#[test]
fn profile_weights_order_hot_blocks_and_counts_increment() {
    let numbers = [0x1234_5678u64, 0x2345_6789, 0x3456_789a];
    let pcs = [0x100u64, 0x200, 0x300];
    for favor in [0usize, 1] {
        let mut r = Runner::new(true, NanRule::First, false);
        let g = r.guest.clone();
        let mut b = Builder::new(&g, 0);
        let blocks = [0, 1, 2].map(|_| b.block());
        let which = b.read(Reg(C));
        b.branch(which, blocks[0], blocks[1]);
        for (i, block) in blocks.into_iter().enumerate() {
            b.switch(block);
            b.at(pcs[i]);
            let (old, k) = (b.read(Reg(X + 2 + i as u16)), b.iconst(Type::I64, numbers[i]));
            let v = b.bin(Bin::Xor, old, k);
            b.write(Reg(X + 2 + i as u16), v);
            if i < 2 { b.jump(blocks[2]) } else { b.leave(Leave::Jump) }
        }
        let mut f = b.finish();
        let mut counters = Box::new([0u32; 3]);
        let ptr = counters.as_mut_ptr();
        f.weight(|spot| match spot.pc {
            0x100 => {
                if favor == 0 {
                    950
                } else {
                    50
                }
            }
            0x200 => {
                if favor == 1 {
                    950
                } else {
                    50
                }
            }
            0x300 => 1000,
            _ => 1000,
        });
        f.count(|spot| pcs.iter().position(|&p| p == spot.pc).map(|i| ptr.wrapping_add(i) as usize));
        r.check(&f);
        let region = r.compile(&f);
        let code = unsafe { std::slice::from_raw_parts(region.address as *const u8, region.cost.bytes) };
        let place = |i: usize| code.windows(4).position(|w| w == (numbers[i] as u32).to_le_bytes()).unwrap();
        let (hot, cold) = if favor == 0 { (0, 1) } else { (1, 0) };
        // The favored branch arm falls through into the merge block (2), with the less-favored arm moved behind.
        assert!(place(hot) < place(2) && place(2) < place(cold), "favor={favor}: {:?}", [place(0), place(1), place(2)]);

        for &taken in &[true, true, false] {
            let mut m = r.fresh();
            m.set(Reg(C), taken.into());
            r.compare(&f, &region, &m);
        }
        assert_eq!(*counters, [2, 1, 3]);
    }
}
