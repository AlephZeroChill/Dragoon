//! The random toy programs of `dragoon-ir`, compiled: machine code against the toy's own interpreter. For every backend.

#[path = "../../../dragoon-ir/tests/toy/mod.rs"]
mod toy;

use dragoon_ir::builder::Builder;
use dragoon_ir::eval::{self, Host, Machine, Slow};
use dragoon_ir::guest::{HelperId, Reg, SpaceId};
use dragoon_ir::ir::*;
use dragoon_runtime::*;
use std::collections::HashMap;
use std::sync::LazyLock;
use toy::*;

/// The toy's state structure. The offsets of the registers and tables are in `toy::guest`.
#[repr(C, align(64))]
struct State {
    regs: [u64; 16],
    cycles: u64,
    deadline: u64,
    pc: u64,
    next: u64,
    bases: [*mut u8; 2],
    outside: *mut Outside,
    pad: [u64; 9],
    dirty: [u8; 256],
    protect: [u8; 16],
}

/// What handlers need beyond the state.
struct Outside {
    world: World,
}

static LAYOUT: LazyLock<Layout> = LazyLock::new(|| Layout {
    cycles: std::mem::offset_of!(State, cycles) as i32,
    deadline: std::mem::offset_of!(State, deadline) as i32,
    pc: std::mem::offset_of!(State, pc) as i32,
    next: std::mem::offset_of!(State, next) as i32,
    bases: vec![std::mem::offset_of!(State, bases) as i32, std::mem::offset_of!(State, bases) as i32 + 8],
    links: None,
});

/// Guest byte order to host words and back.
fn words(bytes: &[u8]) -> Vec<u8> {
    (0..bytes.len()).map(|i| bytes[i ^ 3]).collect()
}

fn to_state(m: &Machine, s: &mut State) {
    s.regs.copy_from_slice(&m.regs);
    (s.cycles, s.deadline, s.pc, s.next) = (m.cycles, m.deadline, m.pc, m.next.unwrap_or(NO_NEXT));
    s.dirty[..64].copy_from_slice(&m.spaces[0].dirty);
    s.protect.copy_from_slice(&m.spaces[0].protect);
    unsafe {
        s.bases[0].copy_from_nonoverlapping(words(&m.spaces[0].bytes).as_ptr(), 4096);
        s.bases[1].copy_from_nonoverlapping(m.spaces[1].bytes.as_ptr(), 256);
    }
}

fn to_machine(s: &State, m: &mut Machine) {
    // Compiled code writes only the low half of a 32-bit register.
    m.regs = s.regs.iter().zip(&guest().regs).map(|(&x, d)| d.ty.cut(x)).collect();
    (m.cycles, m.deadline, m.pc) = (s.cycles, s.deadline, s.pc);
    m.next = (s.next != NO_NEXT).then_some(s.next);
    m.spaces[0].dirty = s.dirty[..64].to_vec();
    m.spaces[0].protect = s.protect.to_vec();
    unsafe {
        m.spaces[0].bytes = words(std::slice::from_raw_parts(s.bases[0], 4096));
        m.spaces[1].bytes = std::slice::from_raw_parts(s.bases[1], 256).to_vec();
    }
}

/// Runs `f` on the exact state, as the evaluator would.
unsafe fn outside<T>(state: *mut u8, exit: *const Exit, f: impl FnOnce(&Exit, &mut Machine, &mut World) -> T) -> T {
    let exit = unsafe { &*exit };
    unsafe { exit.apply(state, &LAYOUT) };
    let s = unsafe { &mut *state.cast::<State>() };
    let mut m = Machine { spaces: vec![Default::default(); 2], ..Default::default() };
    to_machine(s, &mut m);
    let o = unsafe { &mut *s.outside };
    let r = f(exit, &mut m, &mut o.world);
    to_state(&m, s);
    r
}

unsafe extern "C" fn load(state: *mut u8, exit: *const Exit, addr: u64) -> Loaded {
    let r = unsafe {
        outside(state, exit, |e, m, w| match e.why {
            Why::Slow(acc) => w.load(m, acc, addr),
            _ => unreachable!(),
        })
    };
    match r {
        Slow::Resume(value) => {
            unsafe { (*exit).resume(state, &LAYOUT) };
            Loaded { value, leave: 0 }
        }
        Slow::Leave => Loaded { value: 0, leave: 1 },
    }
}

unsafe extern "C" fn store(state: *mut u8, exit: *const Exit, addr: u64, value: u64) -> u64 {
    let r = unsafe {
        outside(state, exit, |e, m, w| match e.why {
            Why::Slow(acc) => w.store(m, acc, addr, value),
            _ => unreachable!(),
        })
    };
    if r == Slow::Leave {
        return 1;
    }
    unsafe { (*exit).resume(state, &LAYOUT) };
    0
}

unsafe extern "C" fn mix(state: *mut u8, exit: *const Exit, a: u64, _: u64, _: u64, _: u64) -> u64 {
    let r = unsafe { outside(state, exit, |_, m, w| w.call(m, HelperId(0), &[a])) };
    unsafe { (*exit).resume(state, &LAYOUT) };
    r
}

/// A backend, the memory for its code, and a state to run it on.
struct Runner {
    compiler: Box<dyn Backend>,
    memory: Memory,
    entry: Entry,
    state: Box<State>,
    out: Box<Outside>,
    /// What the state points to.
    _spaces: [Vec<u64>; 2],
}

impl Runner {
    fn new(backend: impl FnOnce(Setup) -> Box<dyn Backend>) -> Self {
        let handlers = Handlers { load, store, helpers: vec![mix] };
        let mut compiler = backend(Setup { guest: guest(), layout: LAYOUT.clone(), handlers });
        let mut spaces = [vec![0u64; 512], vec![0u64; 32]];
        let mut out = Box::new(Outside { world: World::default() });
        let state = Box::new(State {
            regs: [0; 16],
            cycles: 0,
            deadline: 0,
            pc: 0,
            next: 0,
            bases: spaces.each_mut().map(|s| s.as_mut_ptr().cast()),
            outside: &raw mut *out,
            pad: [0; 9],
            dirty: [0; 256],
            protect: [0; 16],
        });
        let mut memory = Memory::new(1 << 20);
        let entry = compiler.entry(&mut memory);
        Self { compiler, memory, entry, state, out, _spaces: spaces }
    }

    /// Throws all code away.
    fn clear(&mut self) {
        self.memory = Memory::new(1 << 20);
        self.entry = self.compiler.entry(&mut self.memory);
    }

    fn compile(&mut self, f: &Function) -> Region {
        self.compiler.compile(f, &mut self.memory)
    }

    fn run(&mut self, region: &Region, m: &mut Machine, w: &mut World) -> eval::Exit {
        to_state(m, &mut self.state);
        self.out.world = std::mem::take(w);
        let why = unsafe { self.entry.run(region, (&raw mut *self.state).cast(), &LAYOUT) };
        to_machine(&self.state, m);
        *w = std::mem::take(&mut self.out.world);
        match why {
            Why::Left(how) => eval::Exit::Left(how),
            Why::Deadline => eval::Exit::Deadline,
            Why::Guard => eval::Exit::Guard,
            Why::Slow(_) => eval::Exit::Slow,
            Why::Call => unreachable!(),
        }
    }
}

/// Runs the programs of these seeds.
pub fn programs(backend: impl FnOnce(Setup) -> Box<dyn Backend>, seeds: std::ops::Range<u64>) {
    let g = guest();
    let mut runner = Runner::new(backend);
    let mut seen = Seen::default();
    for seed in seeds.clone() {
        let mut rng = Rng(seed);
        let code = program(&mut rng);
        let want = Emu::new(&code, &mut rng);
        let shapes = [(1, false), (1 + rng.below(12) as usize, false), (64, false), (64, true)];
        for (size, sync) in shapes {
            let (mut want, mut got) = (want.clone(), want.clone());
            runner.clear();
            let (mut regions, mut cache) = (HashMap::new(), HashMap::new());
            let mut rng = Rng(seed ^ 77);
            for stop in 0..5 {
                let deadline = want.m.cycles + rng.below(400);
                (want.m.deadline, got.m.deadline) = (deadline, deadline);
                want.interpret();
                let mut engine = |key, f: &_, m: &mut Machine, w: &mut World| {
                    let region = regions.entry(key).or_insert_with(|| runner.compile(f));
                    runner.run(region, m, w)
                };
                got.regions(&g, Shape { size, sync }, &mut cache, &mut engine, &mut seen);
                // Compiled code does not log its fast stores, but memory shows them.
                got.world.stores.clear();
                want.world.stores.clear();
                assert!(
                    got.m == want.m && got.world == want.world,
                    "seed {seed}, stop {stop}, size {size}, sync {sync}"
                );
            }
        }
    }
    println!("{seen:?}");
    for n in [seen.deadline, seen.guard, seen.slow, seen.left, seen.loops, seen.params] {
        assert!(n > 100, "{seen:?}");
    }
}

/// Runs small regions that together have every operation, on every pair of [`AWKWARD`] values, in registers and as
/// constants, against the evaluator.
pub fn operations(backend: impl FnOnce(Setup) -> Box<dyn Backend>) {
    let g = guest();
    let mut r = Runner::new(backend);
    let (narrow, wide) = AWKWARD;
    let pairs = || (0..26).flat_map(|i| (0..26).map(move |j| (i, j)));
    let ty = |wide: bool| if wide { Type::I64 } else { Type::I32 };
    // n0 and n1, w0 and w1 are the operands.
    let operand = |b: &mut Builder, wide: bool, i: u16| b.read(Reg(if wide { 8 } else { 0 } + i));
    let finish = |b: Builder| {
        let f = b.finish();
        dragoon_ir::verify::verify(&g, &f).unwrap_or_else(|e| panic!("{e}\n{}", f.display(&g)));
        f
    };
    let fresh = Emu::new(&[Insn::Ret], &mut Rng(1)).m;
    let mut compare = |f: &Function, inputs: &mut dyn Iterator<Item = [u64; 4]>| {
        r.clear();
        let region = r.compile(f);
        for x in inputs {
            let mut want = Machine { deadline: 1 << 40, ..fresh.clone() };
            [want.regs[0], want.regs[1], want.regs[8], want.regs[9]] = x;
            let (mut got, mut w) = (want.clone(), [World::default(), World::default()]);
            let how = eval::run(&g, f, &mut want, &mut w[0]);
            let same = how == r.run(&region, &mut got, &mut w[1]) && got == want;
            w.iter_mut().for_each(|w| w.stores.clear());
            assert!(same && w[0] == w[1], "{x:x?}\n{}", f.display(&g));
        }
    };
    let every = || pairs().map(|(i, j)| [narrow[i].into(), narrow[j].into(), wide[i], wide[j]]);

    // Results go to memory, which has room for all of them.
    let put = |b: &mut Builder, at: &mut i32, v: Value| {
        let base = b.iconst(Type::I32, 0x8000_0000);
        let v = if b.ty(v) == Type::I64 { v } else { b.cast(Cast::ZExt, Type::I64, v) };
        b.store(Access { space: SpaceId(0), bytes: 8, big: true, signed: false }, base, *at, v);
        *at += 8;
    };
    let all = |b: &mut Builder, x: [Value; 2], at: &mut i32| {
        for op in BINS {
            let v = b.bin(op, x[0], x[1]);
            put(b, at, v);
        }
        for op in UNS {
            let v = b.un(op, x[0]);
            put(b, at, v);
        }
        for op in CMPS {
            let c = b.cmp(op, x[0], x[1]);
            let (v, s) = (b.select(c, x[0], x[1]), b.cast(Cast::SExt, b.ty(x[0]), c));
            [c, v, s].into_iter().for_each(|v| put(b, at, v));
        }
        let from = b.ty(x[0]);
        for (op, _, to) in conversions().filter(|c| c.1 == from) {
            let v = b.cast(op, to, x[0]);
            put(b, at, v);
        }
    };
    for w in [false, true] {
        let mut b = Builder::new(&g, 0);
        let x = [0, 1].map(|i| operand(&mut b, w, i));
        all(&mut b, x, &mut 0);
        b.leave(Leave::Jump);
        compare(&finish(b), &mut every());
        for (i, side) in pairs().filter(|p| p.1 < 2) {
            let mut b = Builder::new(&g, 0);
            let mut x = [operand(&mut b, w, 0); 2];
            x[side] = b.iconst(ty(w), if w { wide[i] } else { narrow[i].into() });
            all(&mut b, x, &mut 0);
            b.leave(Leave::Jump);
            compare(&finish(b), &mut (0..26).map(|i| [narrow[i].into(), 0, wide[i], 0]));
        }
        // Conditions that decide something: a branch either way round, a guard, and all with the opposite too.
        for (op, not, again) in CMPS.into_iter().flat_map(|op| (0..4).map(move |k| (op, k & 1 != 0, k & 2 != 0))) {
            for shape in 0..3 {
                let mut b = Builder::new(&g, 0);
                let x = [0, 1].map(|i| operand(&mut b, w, i));
                let mut c = b.cmp(op, x[0], x[1]);
                let word = b.cast(Cast::ZExt, Type::I32, c);
                if again {
                    b.write(Reg(2), word);
                }
                if not {
                    let zero = b.iconst(Type::I32, 0);
                    c = b.cmp(Cmp::Eq, word, zero);
                }
                if shape == 2 {
                    b.guard(c);
                } else {
                    let blocks = [b.block(), b.block()];
                    b.branch(c, blocks[shape], blocks[1 - shape]);
                    for (i, block) in blocks.into_iter().enumerate() {
                        b.switch(block);
                        let v = b.iconst(Type::I32, i as u64);
                        b.write(Reg(3), v);
                        b.leave(Leave::Stop(i as u32));
                    }
                }
                if shape == 2 {
                    b.leave(Leave::Jump);
                }
                compare(&finish(b), &mut every());
            }
        }
    }

    // Memory. n0 is the address in RAM, with something above it, and w0 the one in the scratch memory; w1 is stored.
    let ram = [0x8000_0100, 0x8000_0108, 0x8000_0ff8, 0x8000_1000, 0x8000_0101, 0x9000_0000, 4, u32::MAX - 3];
    let pad = [0, 8, 1 << 63, 0xff00_0000_0000_0040, 0xf8];
    let shapes = (0..64).map(|k| (k & 1, 1 << (k >> 1 & 3), k & 8 != 0, k & 16 != 0, k & 32 != 0));
    for (space, bytes, big, signed, w) in shapes.filter(|&(_, bytes, .., w)| w || bytes < 8) {
        for offset in [0, 8, -8] {
            let acc = Access { space: SpaceId(space), bytes, big, signed };
            let base = |b: &mut Builder| {
                let a = operand(b, true, 0);
                if space == 0 { b.cast(Cast::Trunc, Type::I32, a) } else { a }
            };
            let mut inputs = (0..ram.len() * 26).map(|i| {
                let low = if space == 0 {
                    u64::from(ram[i % ram.len()]) | wide[i / ram.len()] << 32
                } else {
                    pad[i % pad.len()]
                };
                [0, 0, low, wide[i / ram.len()].rotate_left(i as u32)]
            });
            let mut b = Builder::new(&g, 0);
            let a = base(&mut b);
            let v = b.load(acc, ty(w), a, offset);
            b.write(Reg(if w { 10 } else { 2 }), v);
            // As floating point, if it can be that.
            let v = b.load(acc, ty(w), a, offset);
            let v = b.bin(Bin::FAdd, v, v);
            b.write(Reg(if w { 11 } else { 3 }), v);
            b.store(acc, a, offset, v);
            b.leave(Leave::Jump);
            compare(&finish(b), &mut inputs);
            for constant in [None, Some(0x0123_4567_89ab_cdef), Some(0xffff_ffff_ffff_ff80)] {
                let mut b = Builder::new(&g, 0);
                let a = base(&mut b);
                let v = match constant {
                    Some(x) => b.iconst(ty(w), ty(w).cut(x)),
                    None => {
                        let v = operand(&mut b, true, 1);
                        if w { v } else { b.cast(Cast::Trunc, Type::I32, v) }
                    }
                };
                b.store(acc, a, offset, v);
                b.leave(Leave::Jump);
                let mut inputs = ram.into_iter().chain([0x8000_0300]).enumerate().map(|(i, x)| {
                    let low = if space == 0 { u64::from(x) | 0x5555 << 32 } else { pad[i % pad.len()] };
                    [0, 0, low, 0xfedc_ba98_7654_3210]
                });
                compare(&finish(b), &mut inputs);
            }
        }
    }

    // More exits than a byte can count, all of them taken: these loads are from a device.
    let mut b = Builder::new(&g, 0);
    let mut sum = operand(&mut b, false, 1);
    for i in 0..300 {
        let a = operand(&mut b, false, 0);
        let x = b.load(Access { space: SpaceId(0), bytes: 4, big: true, signed: false }, Type::I32, a, i * 4);
        sum = b.bin(Bin::Add, sum, x);
        b.write(Reg(1), sum);
    }
    b.leave(Leave::Jump);
    compare(&finish(b), &mut [[0x9000_0000, 1, 0, 0]].into_iter());
}
