//! The random toy programs of `dragoon-ir`, compiled: machine code against the toy's own interpreter.

#![allow(unsafe_code)]

#[path = "../../dragoon-ir/tests/toy/mod.rs"]
mod toy;

use dragoon_cranelift::*;
use dragoon_ir::eval::{self, Host, Machine, Slow};
use dragoon_ir::guest::HelperId;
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

fn programs(tuning: Tuning, seeds: std::ops::Range<u64>) {
    let g = guest();
    let handlers = Handlers { load, store, helpers: vec![mix] };
    let mut compiler = Compiler::new(tuning);
    let (mut ram, mut pad) = (vec![0u64; 512], vec![0u64; 32]);
    let mut out = Outside { world: World::default() };
    let mut state = State {
        regs: [0; 16],
        cycles: 0,
        deadline: 0,
        pc: 0,
        next: 0,
        bases: [ram.as_mut_ptr().cast(), pad.as_mut_ptr().cast()],
        outside: &raw mut out,
        pad: [0; 9],
        dirty: [0; 256],
        protect: [0; 16],
    };
    let mut seen = Seen::default();
    for seed in seeds.clone() {
        let mut rng = Rng(seed);
        let code = program(&mut rng);
        let want = Emu::new(&code, &mut rng);
        let shapes = [(1, false), (1 + rng.below(12) as usize, false), (64, false), (64, true)];
        for (size, sync) in shapes {
            let (mut want, mut got) = (want.clone(), want.clone());
            let mut memory = Memory::new(1 << 20);
            let entry = compiler.entry(&mut memory);
            let (mut regions, mut cache) = (HashMap::new(), HashMap::new());
            let mut rng = Rng(seed ^ 77);
            for stop in 0..5 {
                let deadline = want.m.cycles + rng.below(400);
                (want.m.deadline, got.m.deadline) = (deadline, deadline);
                want.interpret();
                let mut engine = |key, f: &_, m: &mut Machine, w: &mut World| {
                    let region =
                        regions.entry(key).or_insert_with(|| compiler.compile(&g, f, &LAYOUT, &handlers, &mut memory));
                    to_state(m, &mut state);
                    out.world = std::mem::take(w);
                    let exit = unsafe { entry.run(region, (&raw mut state).cast(), &LAYOUT) };
                    to_machine(&state, m);
                    *w = std::mem::take(&mut out.world);
                    match exit.why {
                        Why::Left(how) => eval::Exit::Left(how),
                        Why::Deadline => eval::Exit::Deadline,
                        Why::Guard => eval::Exit::Guard,
                        Why::Slow(_) => eval::Exit::Slow,
                        Why::Call => unreachable!(),
                    }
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

#[test]
fn plain() {
    programs(Tuning { optimize: false, thorough_registers: false }, 0..150);
}

#[test]
fn optimized() {
    programs(Tuning { optimize: true, thorough_registers: true }, 150..300);
}

#[test]
fn mixed() {
    programs(Tuning { optimize: false, thorough_registers: true }, 300..450);
}
