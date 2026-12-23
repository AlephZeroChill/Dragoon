//! The engine: random programs against the interpreter while hooks come and go, and several cores that share one engine while
//! others change what it has.

#![allow(unsafe_code)]

mod espresso;

use dragoon_engine::*;
use dragoon_ir::{Function, Guest, Live, Shape};
use dragoon_testing::Rng;
use dragoon_x64::{Compiler, Tuning};
use espresso::programs::*;
use espresso::*;
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering::*};
use std::time::Duration;

const PLAN: Plan = Plan { bits: 16, start: 0 };

struct Decode;

impl Decoder for Decode {
    fn guest(&self) -> Guest {
        PLAN.guest()
    }

    unsafe fn context(&self, state: *const u8) -> Context {
        unsafe { (*state.cast::<State>()).gqr }
    }

    fn lift(
        &self,
        guest: &Guest,
        fetch: &dyn Fn(u64) -> Option<u32>,
        context: Option<&Context>,
        pc: u64,
        shape: Shape,
    ) -> Function {
        dragoon_ppc::lift(guest, &|pc| fetch(pc.into()), context.copied(), pc as u32, shape)
    }
}

/// The code that may be compiled.
struct Code {
    core: *const State,
    range: std::ops::Range<u32>,
}

unsafe extern "C" fn fetch(code: *mut c_void, pc: u64, word: *mut u32) -> bool {
    let code = unsafe { &*code.cast::<Code>() };
    let there = code.range.contains(&(pc as u32));
    if there {
        unsafe { *word = (*code.core).code(pc as u32) };
    }
    there
}

fn engine(code: &Code, shape: Shape, polls: Option<f64>, memory: usize, threads: usize) -> Engine {
    engine_with(Box::new(Decode), code, shape, polls, memory, threads, true)
}

fn engine_with(
    decoder: Box<dyn Decoder>,
    code: &Code,
    shape: Shape,
    polls: Option<f64>,
    memory: usize,
    threads: usize,
    calls: bool,
) -> Engine {
    let calls = calls.then_some(std::mem::offset_of!(State, calls) as i32);
    let layout = dragoon_runtime::Layout { patch: true, calls, ..PLAN.layout() };
    let config = Config {
        layout,
        handlers: handlers(),
        fetch: (fetch, (&raw const *code).cast_mut().cast()),
        shape,
        polls,
        memory,
        threads,
        begin: None,
        backend: Box::new(|setup| Box::new(Compiler::new(setup, Tuning { thorough_registers: false }))),
    };
    Engine::new(decoder, config)
}

/// What a hook does here. None of them changes what the program computes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Instead {
    /// The engine stops, and the emulator runs the instruction, or goes on with the original code.
    Stop,
    /// Compiled code calls the emulator, which runs the instruction. There is one more poll after that.
    Call,
    /// Compiled code calls the emulator, which has it run the instruction itself.
    Original,
}

unsafe extern "C" fn step(engine: *mut c_void, state: *mut u8, pc: u64) -> u64 {
    let (engine, s) = unsafe { (&*engine.cast::<Engine>(), &mut *state.cast::<State>()) };
    assert_eq!(s.pc, pc);
    s.step();
    forget(engine, s);
    s.pc
}

unsafe extern "C" fn original(count: *mut c_void, state: *mut u8, pc: u64) -> u64 {
    assert_eq!(unsafe { (*state.cast::<State>()).pc }, pc);
    unsafe { &*count.cast::<AtomicU64>() }.fetch_add(1, Relaxed);
    ORIGINAL
}

/// Drops what a store has changed.
fn forget(engine: &Engine, s: &mut State) -> usize {
    s.changed().iter().map(|&page| engine.invalidate(u64::from(page) << PAGE, 1 << PAGE)).sum()
}

/// How often each event came, by its number.
type Events = [u64; 4];

/// Runs until the deadline passes or the pc is [`HALT`]. The hooks' reason is their pc.
fn run(engine: &Engine, s: &mut State, events: &mut Events) {
    let mut again = false;
    while s.pc != HALT {
        let at = (&raw mut *s).cast();
        let event = unsafe { if again { engine.run_original(at) } else { engine.run(at) } };
        again = false;
        let (i, step) = match event {
            Event::Deadline => (0, false),
            Event::Stopped => {
                assert_eq!(s.stop.load(Relaxed), 0);
                (1, false)
            }
            Event::Interpret => (2, s.pc != HALT),
            Event::Hook(at) => {
                assert_eq!(u64::from(at), s.pc);
                again = at / 4 % 2 == 0;
                (3, !again)
            }
        };
        events[i] += 1;
        if step {
            let due = s.step();
            forget(engine, s);
            if due {
                return;
            }
        }
        if event == Event::Deadline {
            assert!(s.cycles > s.deadline);
            return;
        }
    }
}

/// The same with the interpreter.
fn interpret(s: &mut State, hooks: &HashMap<u32, Instead>) {
    while s.pc != HALT {
        let polls = hooks.get(&(s.pc as u32)) == Some(&Instead::Call);
        if s.step() || polls && s.cycles > s.deadline {
            return;
        }
    }
}

fn programs(seeds: std::ops::Range<u64>) {
    let [mut first, mut left, mut right] = std::array::from_fn(|_| Window::new(PLAN));
    let (mut start, mut want, mut got) = (first.core(), left.core(), right.core());
    let (mut events, mut sum, mut ran) = (Events::default(), Stats::default(), 0);
    for seed in seeds {
        let mut rng = Rng(seed);
        let end = begin(&mut rng, &mut first, &mut start);
        let some = 1 + rng.below32(12) as usize;
        for (size, live, polls) in [(some, Live::Loops, Some(1.0)), (1024, Live::Loops, None)] {
            let entries = rng.below32(2) == 0;
            let shape = Shape { size, follow: true, live, inline: 20, entries };
            left.copy(&mut first);
            right.copy(&mut first);
            want.copy(&start);
            got.copy(&start);
            let code = Code { core: &raw const *got, range: START..end };
            let engine = engine_with(Box::new(Decode), &code, shape, polls, 8 << 20, 1, seed % 4 > 0);
            got.use_links(engine.table());
            let mut hooks = HashMap::new();
            let count = AtomicU64::new(0);
            for stop in 0..10 {
                let deadline = want.cycles + u64::from(rng.below32(200));
                (want.deadline, got.deadline) = (deadline, deadline);
                go_on(&mut rng, [&mut want, &mut got], end);
                got.stop.store(u8::from(rng.below32(3) == 0), Relaxed);
                let anywhere = |rng: &mut Rng| START + rng.below32((end - START) / 4) * 4;
                for _ in 0..rng.below32(3) {
                    let pc = anywhere(&mut rng);
                    let engine_at = (&raw const engine).cast_mut().cast();
                    let (hook, new) = match rng.below32(4) {
                        0 => (Some(Hook::Stop(pc)), Some(Instead::Stop)),
                        1 => (Some(Hook::Call(step, engine_at)), Some(Instead::Call)),
                        2 => (Some(Hook::Call(original, count.as_ptr().cast())), Some(Instead::Original)),
                        _ => (None, None),
                    };
                    engine.hook(pc.into(), hook);
                    match new {
                        Some(new) => hooks.insert(pc, new),
                        None => hooks.remove(&pc),
                    };
                }
                match rng.below32(6) {
                    0 => engine.flush(),
                    1 => _ = engine.invalidate(anywhere(&mut rng).into(), 4),
                    // Nothing is different.
                    2 => assert_eq!(engine.check(0, 1 << 16), 0),
                    3 => {
                        let pcs: Vec<_> = (0..4).map(|_| anywhere(&mut rng).into()).collect();
                        engine.precompile(pcs.into_iter(), got.gqr);
                        engine.wait();
                        assert_eq!(engine.stats().waiting, 0);
                    }
                    _ => {}
                }
                interpret(&mut want, &hooks);
                run(&engine, &mut got, &mut events);
                let what = format_args!("seed {seed}, stop {stop}, {shape:?}, polls {polls:?}, hooks {hooks:x?}");
                got.compare(&want, &what);
                right.compare(&mut left, &what);
                if engine.stats().changed > 200 {
                    // It changes its code all the time. More of the same only takes long to compile.
                    break;
                }
            }
            let s = engine.stats();
            sum.regions += s.regions;
            sum.changed += s.changed;
            sum.context += s.context;
            sum.flushes += s.flushes;
            sum.entered += s.entered;
            ran += count.into_inner();
        }
    }
    println!("deadline, stopped, interpret, hook: {events:?}; {ran} times the original; {sum:?}");
    assert!(events.iter().all(|&n| n > 100) && ran > 100);
    assert!(sum.changed > 100 && sum.context > 100 && sum.flushes > 10);
}

#[test]
fn random() {
    programs(1000..1100);
}

/// A program for several cores: `r3` counts calls of a function, `r5` rounds of the loop, both up to `ctr`.
const LOOP: u32 = 0x1000;
const FUNCTION: u32 = 0x2000;
const BLR: u32 = 0x4e80_0020;
/// `li r4, N`, the function's first instruction. The number changes.
const NUMBER: u32 = 14 << 26 | 4 << 21;

fn shared() -> Window {
    let mut w = Window::new(PLAN);
    let mut put = |at: u32, words: &[u32]| {
        for (i, x) in words.iter().enumerate() {
            w.bytes()[at as usize + i * 4..][..4].copy_from_slice(&x.to_be_bytes());
        }
    };
    let addi = |d: u32, a: u32, x: u32| 14 << 26 | d << 21 | a << 16 | x;
    let back = (-8i32 as u32) & 0xfffc;
    put(
        LOOP,
        &[
            31 << 26 | 6 << 21 | 8 << 16 | 339 << 1,
            18 << 26 | (FUNCTION - LOOP - 4) | 1,
            addi(5, 5, 1),
            // bdnz
            16 << 26 | 16 << 21 | back,
            31 << 26 | 6 << 21 | 8 << 16 | 467 << 1,
            BLR,
        ],
    );
    put(FUNCTION, &[NUMBER, addi(3, 3, 1), BLR]);
    w
}

unsafe extern "C" fn count(engine: *mut c_void, state: *mut u8, pc: u64) -> u64 {
    let s = unsafe { &mut *state.cast::<State>() };
    s.gpr[3] += 1;
    if s.gpr[3].is_multiple_of(64) {
        // Drops the region that called this, among others. Someone may be waiting for all cores to leave compiled code.
        unsafe { &*engine.cast::<Engine>() }.invalidate(pc, 4);
    }
    // The function's number is unknown here, so this stays what it was.
    s.cycles += 3;
    s.lr.into()
}

/// Four cores run while another thread drops, hooks and compiles. All of them have to count right.
///
/// On a busy computer the other thread may hardly get a turn, so they go on until it has done enough.
#[test]
fn several_cores() {
    const ROUNDS: u32 = 10_000_000;
    const PASSES: u32 = 20;
    let mut w = shared();
    let watch = w.core();
    let code = Code { core: &raw const *watch, range: LOOP..FUNCTION + 12 };
    let engine = engine(&code, Shape::BEST, None, 32 << 20, 2);
    let mut cores: Vec<_> = (0..4).map(|_| w.core()).collect();
    let (left, calls) = (AtomicU32::new(4), AtomicU64::new(0));
    let enough = || {
        let s = engine.stats();
        s.flushes > 5 && s.changed > 5 && calls.load(Relaxed) > 100
    };
    let mut passes = [1; 4];
    std::thread::scope(|scope| {
        for (i, (s, passes)) in cores.iter_mut().zip(&mut passes).enumerate() {
            let (engine, left, calls, enough) = (&engine, &left, &calls, &enough);
            scope.spawn(move || {
                s.use_links(engine.table());
                (s.pc, s.ctr) = (LOOP.into(), ROUNDS);
                loop {
                    if s.pc == HALT {
                        if *passes == PASSES || enough() {
                            break;
                        }
                        *passes += 1;
                        (s.pc, s.ctr) = (LOOP.into(), ROUNDS);
                    }
                    // One of them only leaves compiled code when it is asked to.
                    s.deadline = s.cycles + [500, 1000, 1500, 1 << 40][i];
                    match unsafe { engine.run((&raw mut **s).cast()) } {
                        Event::Deadline | Event::Stopped => {}
                        Event::Interpret => assert_eq!(s.pc, HALT),
                        Event::Hook(7) => {
                            assert_eq!(s.pc, FUNCTION.into());
                            calls.fetch_add(1, Relaxed);
                            s.gpr[3] += 1;
                            s.pc = s.lr.into();
                        }
                        e => panic!("{e:?}"),
                    }
                }
                left.fetch_sub(1, Relaxed);
            });
        }
        let mut rng = Rng(5);
        while left.load(Relaxed) > 0 {
            let at = [LOOP, LOOP + 8, FUNCTION, FUNCTION + 4][rng.below32(4) as usize];
            match rng.below32(8) {
                0 => engine.flush(),
                1 => _ = engine.invalidate(at.into(), 4),
                2 => engine.hook(FUNCTION.into(), Some(Hook::Stop(7))),
                3 => engine.hook(FUNCTION.into(), Some(Hook::Call(count, (&raw const engine).cast_mut().cast()))),
                4 | 5 => engine.hook(FUNCTION.into(), None),
                6 => assert_eq!(engine.check(0, 1 << 16), 0),
                _ => engine.precompile([at.into()].into_iter(), [0; 8]),
            }
            std::thread::sleep(Duration::from_micros(rng.below(100)));
        }
    });
    println!("{} calls, {passes:?} passes, {:?}", calls.load(Relaxed), engine.stats());
    for (s, passes) in cores.iter().zip(passes) {
        assert_eq!((s.gpr[3], s.gpr[5]), (passes * ROUNDS, passes * ROUNDS));
    }
    assert!(enough());
}

/// Drops everything whenever a region of more than 16 instructions is being made.
struct Interrupted {
    engine: Arc<AtomicPtr<Engine>>,
    regions: AtomicU32,
}

impl Decoder for Interrupted {
    fn guest(&self) -> Guest {
        Decode.guest()
    }

    unsafe fn context(&self, state: *const u8) -> Context {
        unsafe { Decode.context(state) }
    }

    fn lift(
        &self,
        guest: &Guest,
        fetch: &dyn Fn(u64) -> Option<u32>,
        context: Option<&Context>,
        pc: u64,
        shape: Shape,
    ) -> Function {
        assert!(self.regions.fetch_add(1, Relaxed) < 1000, "it gets nowhere");
        let count = Cell::new(0);
        let counted = |pc| {
            count.set(count.get() + 1);
            fetch(pc)
        };
        let f = Decode.lift(guest, &counted, context, pc, shape);
        if count.get() > 16 {
            unsafe { &*self.engine.load(Relaxed) }.flush();
        }
        f
    }
}

/// Code goes on even if everything is dropped again before a large region is ready.
#[test]
fn dropped_before_it_is_ready() {
    const LONG: u32 = 300;
    let mut w = shared();
    let words = (0..LONG).map(|_| 14 << 26 | 3 << 21 | 3 << 16 | 1).chain([BLR]);
    for (x, at) in words.zip(w.bytes()[LOOP as usize..].as_chunks_mut().0) {
        *at = u32::to_be_bytes(x);
    }
    let [watch, mut s] = std::array::from_fn(|_| w.core());
    let code = Code { core: &raw const *watch, range: LOOP..LOOP + LONG * 4 + 4 };
    let place = Arc::new(AtomicPtr::default());
    let decoder = Interrupted { engine: place.clone(), regions: AtomicU32::new(0) };
    let engine = engine_with(Box::new(decoder), &code, Shape::BEST, None, 32 << 20, 0, true);
    place.store((&raw const engine).cast_mut(), Relaxed);
    s.use_links(engine.table());
    (s.pc, s.lr, s.deadline) = (LOOP.into(), HALT as u32, 1 << 40);
    while s.pc != HALT {
        assert!(matches!(unsafe { engine.run((&raw mut *s).cast()) }, Event::Interpret));
    }
    assert_eq!(s.gpr[3], LONG);
    assert!(engine.stats().flushes > 2);
}

/// Lets a core out of a hook when someone says so.
#[derive(Default)]
struct Gate {
    came: AtomicU32,
    open: AtomicBool,
}

unsafe extern "C" fn wait(gate: *mut c_void, state: *mut u8, _: u64) -> u64 {
    let gate = unsafe { &*gate.cast::<Gate>() };
    gate.came.fetch_add(1, SeqCst);
    while !gate.open.load(SeqCst) {
        std::thread::yield_now();
    }
    unsafe { (*state.cast::<State>()).lr.into() }
}

/// While a flush waits for one core, no other gets into the code that is about to go.
#[test]
fn a_flush_keeps_others_out() {
    let mut w = shared();
    let [watch, mut first, mut second] = std::array::from_fn(|_| w.core());
    let code = Code { core: &raw const *watch, range: LOOP..FUNCTION + 12 };
    let engine = engine(&code, Shape::BEST, None, 32 << 20, 0);
    let gate = Gate::default();
    engine.hook(FUNCTION.into(), Some(Hook::Call(wait, (&raw const gate).cast_mut().cast())));
    let run = |s: &mut State| {
        s.use_links(engine.table());
        (s.pc, s.lr) = (FUNCTION.into(), HALT as u32);
        while s.pc != HALT {
            unsafe { engine.run((&raw mut *s).cast()) };
        }
    };
    let stop = unsafe { AtomicU8::from_ptr(first.stop.as_ptr()) };
    let (known, go) = (AtomicBool::new(false), AtomicBool::new(false));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // The engine has to know the thread already, or it would wait for another reason.
            second.pc = HALT;
            assert_eq!(unsafe { engine.run((&raw mut *second).cast()) }, Event::Interpret);
            known.store(true, SeqCst);
            while !go.load(SeqCst) {
                std::thread::yield_now();
            }
            run(&mut second);
        });
        scope.spawn(|| run(&mut first));
        while gate.came.load(SeqCst) == 0 || !known.load(SeqCst) {
            std::thread::yield_now();
        }
        let flush = scope.spawn(|| engine.flush());
        // This is how it asks the first core to leave.
        while stop.load(Relaxed) == 0 {
            std::thread::yield_now();
        }
        go.store(true, SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        let good = gate.came.load(SeqCst) == 1 && !flush.is_finished();
        gate.open.store(true, SeqCst);
        assert!(good);
    });
    assert_eq!((gate.came.into_inner(), engine.stats().flushes), (2, 1));
}

unsafe extern "C" fn number(n: *mut c_void, state: *mut u8, _: u64) -> u64 {
    let s = unsafe { &mut *state.cast::<State>() };
    s.gpr[4] = n as u32;
    s.lr.into()
}

/// A core changes a function's code, or has a hook there. Once the engine has dropped it and every core has been out of
/// compiled code, all of them have to see the new one.
#[test]
fn new_code_is_seen() {
    let mut w = shared();
    let watch = w.core();
    let code = Code { core: &raw const *watch, range: LOOP..FUNCTION + 12 };
    let engine = engine(&code, Shape::BEST, None, 32 << 20, 1);
    let (seen, stop, runs) = (AtomicU32::new(0), AtomicBool::new(false), AtomicU64::new(0));
    // Odd while there is wrong code and no hook yet. A core may run it then.
    let wrong = AtomicU32::new(0);
    let mut cores: Vec<_> = (0..3).map(|_| w.core()).collect();
    let mut writer = w.core();
    std::thread::scope(|scope| {
        for s in &mut cores {
            let (engine, seen, stop, runs, wrong) = (&engine, &seen, &stop, &runs, &wrong);
            scope.spawn(move || {
                s.use_links(engine.table());
                while !stop.load(Relaxed) {
                    let (least, times) = (seen.load(SeqCst), wrong.load(SeqCst));
                    (s.pc, s.lr, s.deadline) = (FUNCTION.into(), HALT as u32, u64::MAX >> 1);
                    while s.pc != HALT {
                        assert_ne!(unsafe { engine.run((&raw mut **s).cast()) }, Event::Deadline);
                    }
                    let excused = s.gpr[4] == 0 && (times % 2 == 1 || times != wrong.load(SeqCst));
                    assert!(s.gpr[4] >= least || excused, "{} is older than {least}", s.gpr[4]);
                    runs.fetch_add(1, Relaxed);
                }
            });
        }
        for n in 1..=4000 {
            writer.store(FUNCTION, 4, (NUMBER | n).into());
            match n % 4 {
                0 => engine.flush(),
                1 => _ = engine.invalidate(FUNCTION.into(), 4),
                2 => _ = engine.check(LOOP.into(), 1 << 16),
                _ => {
                    wrong.fetch_add(1, SeqCst);
                    writer.store(FUNCTION, 4, NUMBER.into());
                    engine.invalidate(FUNCTION.into(), 4);
                    engine.hook(FUNCTION.into(), Some(Hook::Call(number, n as usize as *mut c_void)));
                    wrong.fetch_add(1, SeqCst);
                }
            }
            if n % 4 == 0 {
                engine.hook(FUNCTION.into(), None);
            }
            seen.store(n, SeqCst);
            let before = runs.load(Relaxed);
            while runs.load(Relaxed) < before + 2 {
                std::hint::spin_loop();
            }
        }
        stop.store(true, Relaxed);
    });
    println!("{:?}", engine.stats());
}

/// A hook that only looks is called every time, without leaving compiled code. The code behind it may change, and it is
/// gone as soon as it is taken away.
#[test]
fn a_hook_that_only_looks() {
    const ROUNDS: u32 = 1000;
    let mut w = shared();
    let [watch, mut s, mut writer] = std::array::from_fn(|_| w.core());
    let code = Code { core: &raw const *watch, range: LOOP..FUNCTION + 12 };
    let engine = engine(&code, Shape::BEST, None, 32 << 20, 0);
    let looked = AtomicU64::new(0);
    engine.hook(FUNCTION.into(), Some(Hook::Call(original, (&raw const looked).cast_mut().cast())));
    s.use_links(engine.table());
    let mut entered = 0;
    for (n, looks) in [(1, 1), (2, 2), (3, 2)] {
        writer.store(FUNCTION, 4, (NUMBER | n).into());
        engine.invalidate(FUNCTION.into(), 4);
        if n == 3 {
            engine.hook(FUNCTION.into(), None);
        }
        (s.pc, s.lr, s.ctr, s.deadline) = (LOOP.into(), HALT as u32, ROUNDS, 1 << 40);
        while s.pc != HALT {
            assert_ne!(unsafe { engine.run((&raw mut *s).cast()) }, Event::Deadline);
        }
        assert_eq!((s.gpr[3], s.gpr[4]), (n * ROUNDS, n));
        assert_eq!(looked.load(Relaxed), u64::from(looks * ROUNDS));
        let now = engine.stats().entered;
        assert!(now - entered < 20, "{} times into compiled code", now - entered);
        entered = now;
    }
}

/// One on an instruction that goes back to itself is called every time as well.
#[test]
fn a_hook_on_a_loop_of_one() {
    const ROUNDS: u32 = 100;
    let mut w = shared();
    let [watch, mut s, mut writer] = std::array::from_fn(|_| w.core());
    // bdnz to itself
    writer.store(LOOP, 4, 16 << 26 | 16 << 21);
    writer.store(LOOP + 4, 4, BLR.into());
    let code = Code { core: &raw const *watch, range: LOOP..LOOP + 8 };
    let engine = engine(&code, Shape::BEST, None, 32 << 20, 0);
    let looked = AtomicU64::new(0);
    engine.hook(LOOP.into(), Some(Hook::Call(original, (&raw const looked).cast_mut().cast())));
    s.use_links(engine.table());
    (s.pc, s.lr, s.ctr, s.deadline) = (LOOP.into(), HALT as u32, ROUNDS, 1 << 40);
    while s.pc != HALT {
        assert_ne!(unsafe { engine.run((&raw mut *s).cast()) }, Event::Deadline);
    }
    assert_eq!((s.ctr, looked.load(Relaxed)), (0, ROUNDS.into()));
}

/// Changes the instruction that the function comes back to, which adds how often it was called so far.
unsafe extern "C" fn change(x: *mut c_void, state: *mut u8, _: u64) -> u64 {
    let (engine, writer, n) = unsafe { &mut *x.cast::<(*const Engine, *mut State, u32)>() };
    *n += 1;
    unsafe { &mut **writer }.store(LOOP + 8, 4, (14 << 26 | 5 << 21 | 5 << 16 | *n).into());
    unsafe { &**engine }.invalidate((LOOP + 8).into(), 4);
    unsafe { (*state.cast::<State>()).lr.into() }
}

/// A function changes the code that called it, and comes back to the new one.
#[test]
fn the_caller_changes_during_a_call() {
    const ROUNDS: u32 = 100;
    let mut w = shared();
    let [watch, mut s, mut writer] = std::array::from_fn(|_| w.core());
    let code = Code { core: &raw const *watch, range: LOOP..FUNCTION + 12 };
    let engine = engine(&code, Shape::BEST, None, 32 << 20, 0);
    let mut x = (&raw const engine, &raw mut *writer, 0u32);
    engine.hook(FUNCTION.into(), Some(Hook::Call(change, (&raw mut x).cast())));
    s.use_links(engine.table());
    (s.pc, s.lr, s.ctr, s.deadline) = (LOOP.into(), HALT as u32, ROUNDS, 1 << 40);
    while s.pc != HALT {
        assert_ne!(unsafe { engine.run((&raw mut *s).cast()) }, Event::Deadline);
    }
    assert_eq!((x.2, s.gpr[5]), (ROUNDS, ROUNDS * (ROUNDS + 1) / 2));
}

/// A loop loads numbers in one format and then in another. That must not keep the compiler busy forever.
#[test]
fn formats_that_keep_changing() {
    let mut w = Window::new(PLAN);
    let mut s = w.core();
    let format = |r: u32| 31 << 26 | r << 21 | (912 & 31) << 16 | (912 >> 5) << 11 | 467 << 1;
    let load = |d: u32| 56 << 26 | d << 21 | 8 << 16;
    // Two formats for loads: bytes and halves.
    (s.gpr[4], s.gpr[5], s.gpr[8]) = (4 << 16, 5 << 16, 0x4000);
    s.store(0x4000, 4, 0x0102_0304);
    let code = [format(4), load(1), format(5), load(2), 16 << 26 | 16 << 21 | (-16i32 as u32) & 0xfffc, BLR];
    for (i, x) in code.into_iter().enumerate() {
        s.store(START + i as u32 * 4, 4, x.into());
    }
    let code = Code { core: &raw const *s, range: START..START + 24 };
    let engine = engine(&code, Shape::BEST, None, 4 << 20, 0);
    s.use_links(engine.table());
    (s.pc, s.ctr) = (START.into(), 1000);
    let mut events = Events::default();
    run(&engine, &mut s, &mut events);
    println!("{events:?}, {:?}", engine.stats());
    assert_eq!(s.fpr[1], [1f64, 2.0].map(f64::to_bits));
    assert_eq!(s.fpr[2], [f64::from(0x102), f64::from(0x304)].map(f64::to_bits));
    assert!(engine.stats().regions < 30);
}

/// Regions keep coming until the memory is full.
#[test]
fn memory_runs_out() {
    let mut w = Window::new(PLAN);
    let mut s = w.core();
    let far = START + 0x2000;
    for at in (START..far).step_by(4) {
        // Something that needs plenty of code, then a loop.
        s.store(at, 4, (31 << 26 | (at >> 2 & 7) << 21 | (at >> 5 & 7) << 16 | 3 << 11 | 235 << 1 | 1).into());
    }
    s.store(far, 4, (18 << 26 | START.wrapping_sub(far) & 0x3ff_fffc).into());
    let code = Code { core: &raw const *s, range: START..far + 4 };
    let engine = engine(&code, Shape::BEST, None, 4 << 20, 0);
    s.use_links(engine.table());
    s.pc = START.into();
    while engine.stats().flushes < 3 {
        s.deadline = s.cycles + 5000;
        assert_eq!(unsafe { engine.run((&raw mut *s).cast()) }, Event::Deadline);
        engine.invalidate(START.into(), 0x2000);
    }
    let s = engine.stats();
    println!("{s:?}");
    assert!(s.code < 12 << 20 && s.code > 5 << 20);
}
