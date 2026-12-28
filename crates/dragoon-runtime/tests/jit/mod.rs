//! The random toy programs of `dragoon-ir`, compiled: machine code against the toy's own interpreter. For every backend.

#[path = "../../../dragoon-ir/tests/toy/mod.rs"]
mod toy;

use dragoon_ir::builder::Builder;
use dragoon_ir::eval::{self, Host, Machine, Slow};
use dragoon_ir::guest::{HelperId, Reg, SpaceId};
use dragoon_ir::ir::*;
use dragoon_runtime::*;
use std::arch::asm;
use std::cell::Cell;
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
    bases: [*mut u8; 3],
    outside: *mut Outside,
    stop: u8,
    /// To the table of links, if they are direct.
    links: *mut u64,
    /// Compiled code's own, with calls.
    calls: u64,
    pad: [u64; 5],
    protect: [u8; 16],
}

const _: () = assert!(std::mem::offset_of!(State, regs) == 0 && std::mem::offset_of!(State, protect) == 0x100);

/// How regions may go to each other.
#[allow(dead_code, reason = "not every backend can do all of it")]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Linking {
    /// Through a table, if at all.
    Table,
    /// Also with jumps that a linker changes.
    Patch,
    /// And guest calls are calls of the host.
    Calls,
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
    bases: (0..3).map(|i| std::mem::offset_of!(State, bases) as i32 + i * 8).collect(),
    stop: Some(std::mem::offset_of!(State, stop) as i32),
    links: None,
    patch: false,
    counts: true,
    calls: None,
});

/// Guest byte order to host words and back.
fn words(bytes: &[u8]) -> Vec<u8> {
    (0..bytes.len()).map(|i| bytes[i ^ 3]).collect()
}

/// Where the window's bytes, dirty and protection tables are from its pointer, and their sizes. As `toy::guest` says.
const WINDOW_PARTS: [(isize, usize); 3] = [(0, WINDOW + SPARE), (0x1040, WINDOW / 64 + 1), (-0x40, WINDOW / 256 + 1)];

fn window(m: &mut eval::Memory) -> [&mut Vec<u8>; 3] {
    [&mut m.bytes, &mut m.dirty, &mut m.protect]
}

fn to_state(m: &Machine, s: &mut State) {
    s.regs.copy_from_slice(&m.regs);
    (s.cycles, s.deadline, s.pc, s.next) = (m.cycles, m.deadline, m.pc, m.next.unwrap_or(NO_NEXT));
    s.protect.copy_from_slice(&m.spaces[0].protect);
    unsafe {
        s.bases[0].copy_from_nonoverlapping(words(&m.spaces[0].bytes).as_ptr(), 4096);
        s.bases[0].add(4096).copy_from_nonoverlapping(m.spaces[0].dirty.as_ptr(), 64);
        s.bases[1].copy_from_nonoverlapping(m.spaces[1].bytes.as_ptr(), 256);
        for ((from, n), part) in WINDOW_PARTS.into_iter().zip(window(&mut m.spaces[2].clone())) {
            s.bases[2].offset(from).copy_from_nonoverlapping(part.as_ptr(), n);
        }
    }
}

fn to_machine(s: &State, m: &mut Machine) {
    // Compiled code writes only the low half of a 32-bit register.
    m.regs = s.regs.iter().zip(&guest().regs).map(|(&x, d)| d.ty.cut(x)).collect();
    (m.cycles, m.deadline, m.pc) = (s.cycles, s.deadline, s.pc);
    m.next = (s.next != NO_NEXT).then_some(s.next);
    m.spaces[0].protect = s.protect.to_vec();
    unsafe {
        m.spaces[0].bytes = words(std::slice::from_raw_parts(s.bases[0], 4096));
        m.spaces[0].dirty = std::slice::from_raw_parts(s.bases[0].add(4096), 64).to_vec();
        m.spaces[1].bytes = std::slice::from_raw_parts(s.bases[1], 256).to_vec();
        for ((from, n), part) in WINDOW_PARTS.into_iter().zip(window(&mut m.spaces[2])) {
            *part = std::slice::from_raw_parts(s.bases[2].offset(from), n).to_vec();
        }
    }
}

/// Runs `f` on the exact state, as the evaluator would.
unsafe fn outside<T>(state: *mut u8, exit: *const Exit, f: impl FnOnce(&Exit, &mut Machine, &mut World) -> T) -> T {
    let exit = unsafe { &*exit };
    unsafe { exit.apply(state, &LAYOUT) };
    let s = unsafe { &mut *state.cast::<State>() };
    let mut m = Machine { spaces: vec![Default::default(); 3], ..Default::default() };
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
    use_registers();
    r
}

unsafe extern "C" fn blend64(state: *mut u8, exit: *const Exit, w: u64, n: u64, k: u64, _: u64) -> u64 {
    assert!(state.is_null() && exit.is_null() && n >> 32 == 0 && k >> 32 == 0);
    use_registers();
    blend(w, n as u32, k as u32)
}

unsafe extern "C" fn blend32(state: *mut u8, exit: *const Exit, n: u64, w: u64, _: u64, _: u64) -> u64 {
    assert!(state.is_null() && exit.is_null() && n >> 32 == 0);
    use_registers();
    // Whatever is above the result's bits means nothing.
    blend(w, n as u32, n as u32)
}

/// Overwrites every register that a function may, and asks for the stack that it may ask for.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn use_registers() {
    #[repr(align(16))]
    struct Aligned(#[allow(dead_code)] u128);
    let on_stack = std::hint::black_box(&raw const *std::hint::black_box(&Aligned(0)));
    assert!(on_stack.addr().is_multiple_of(16), "the stack is not aligned");
    macro_rules! all {
        ([$($int:tt)*] [$($float:tt)*]) => {
            unsafe {
                asm!(
                    $(concat!("mov ", $int, ", -7"),)*
                    $(concat!("pcmpeqd ", $float, ", ", $float),)*
                    $(out($int) _,)* $(out($float) _,)*
                )
            }
        };
    }
    all!(["rax" "rcx" "rdx" "rsi" "rdi" "r8" "r9" "r10" "r11"]
         ["xmm0" "xmm1" "xmm2" "xmm3" "xmm4" "xmm5" "xmm6" "xmm7"
          "xmm8" "xmm9" "xmm10" "xmm11" "xmm12" "xmm13" "xmm14" "xmm15"]);
}

/// Overwrites every caller-saved register (plus the upper 64 bits of `v8..v15`, which AAPCS64 leaves caller-saved),
/// leaving `x18` untouched, and checks 16-byte stack alignment.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn use_registers() {
    #[repr(align(16))]
    struct Aligned(#[allow(dead_code)] u128);
    let on_stack = std::hint::black_box(&raw const *std::hint::black_box(&Aligned(0)));
    assert!(on_stack.addr().is_multiple_of(16), "the stack is not aligned");
    macro_rules! all {
        ([$($int:tt)*] [$($float:tt)*] [$($high:tt)*]) => {
            unsafe {
                asm!(
                    $(concat!("mov ", $int, ", #-7"),)*
                    $(concat!("movi ", $float, ".16b, #0xff"),)*
                    $(concat!("mov ", $high, ".d[1], x16"),)*
                    $(out($int) _,)* $(out($float) _,)*
                    clobber_abi("C"),
                )
            }
        };
    }
    all!(["x0" "x1" "x2" "x3" "x4" "x5" "x6" "x7" "x8" "x9" "x10" "x11" "x12" "x13" "x14" "x15" "x16" "x17"]
         ["v0" "v1" "v2" "v3" "v4" "v5" "v6" "v7" "v16" "v17" "v18" "v19" "v20" "v21" "v22" "v23"
          "v24" "v25" "v26" "v27" "v28" "v29" "v30" "v31"]
         ["v8" "v9" "v10" "v11" "v12" "v13" "v14" "v15"]);
}

/// Runs `f` with the processor told to do floating point as `mode` says (MXCSR on x86-64, FPCR on AArch64).
fn floating<T>(mode: u32, f: impl FnOnce() -> T) -> T {
    #[cfg(target_arch = "x86_64")]
    let set = |mode: u32| unsafe { asm!("ldmxcsr [{}]", in(reg) &mode, options(nostack, readonly)) };
    #[cfg(target_arch = "aarch64")]
    let set = |mode: u32| unsafe { asm!("msr fpcr, {:x}", in(reg) u64::from(mode), options(nostack, nomem)) };
    set(mode);
    let r = f();
    set(NORMAL);
    r
}

/// Rounds to nearest and keeps tiny numbers, as every thread does at first.
#[cfg(target_arch = "x86_64")]
const NORMAL: u32 = 0x1f80;
/// Results that are tiny become zero.
#[cfg(target_arch = "x86_64")]
const FLUSH: u32 = NORMAL | 1 << 15;
/// Rounds up.
#[cfg(target_arch = "x86_64")]
const UP: u32 = NORMAL | 2 << 13;

/// Rounds to nearest and keeps tiny numbers, as every thread does at first (`FPCR = 0`).
#[cfg(target_arch = "aarch64")]
const NORMAL: u32 = 0;
/// Rounds toward +infinity (`FPCR.RMode = 01`, bits 23:22). Note `FPCR.FZ` (bit 24) flushes both subnormal inputs and
/// outputs on AArch64, which violates `FWiden`'s precondition in `docs/ir.md`.
#[cfg(target_arch = "aarch64")]
const UP: u32 = 1 << 22;

/// A backend, the memory for its code, and a state to run it on.
struct Runner {
    compiler: Box<dyn Backend>,
    memory: Memory,
    entry: Entry,
    state: Box<State>,
    out: Box<Outside>,
    /// What the state points to.
    _spaces: [Vec<u64>; 3],
}

impl Runner {
    fn new(backend: impl FnOnce(Setup) -> Box<dyn Backend>, links: Option<Links>, link: Linking) -> Self {
        let handlers = Handlers { load, store, helpers: vec![mix, blend64, blend32] };
        let patch = link != Linking::Table;
        let calls = (link == Linking::Calls).then_some(std::mem::offset_of!(State, calls) as i32);
        let mut compiler =
            backend(Setup { guest: guest(), layout: Layout { links, patch, calls, ..LAYOUT.clone() }, handlers });
        let mut spaces = [vec![0u64; 512 + 8], vec![0u64; 32], vec![0u64; 0x1100 / 8]];
        let mut out = Box::new(Outside { world: World::default() });
        let mut state = Box::new(State {
            regs: [0; 16],
            cycles: 0,
            deadline: 0,
            pc: 0,
            next: 0,
            bases: spaces.each_mut().map(|s| s.as_mut_ptr().cast()),
            outside: &raw mut *out,
            stop: 0,
            links: std::ptr::null_mut(),
            calls: 0,
            pad: [0; 5],
            protect: [0; 16],
        });
        let mut memory = Memory::new(1 << 20);
        let entry = compiler.entry(&mut memory);
        // One of its tables comes before the window.
        state.bases[2] = unsafe { state.bases[2].add(0x40) };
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
            Why::Check | Why::Fault => eval::Exit::Check,
            Why::Slow(_) => eval::Exit::Slow,
            Why::Call => unreachable!(),
        }
    }
}

/// Runs the programs of these seeds.
pub fn programs(backend: impl FnOnce(Setup) -> Box<dyn Backend>, seeds: std::ops::Range<u64>) {
    let g = guest();
    let mut runner = Runner::new(backend, None, Linking::Table);
    let mut seen = Seen::default();
    for seed in seeds.clone() {
        let mut rng = Rng(seed);
        let code = program(&mut rng);
        let want = Emu::new(&code, &mut rng);
        let few = 1 + rng.below(12) as usize;
        let shapes = [(1, false, false), (few, false, true), (64, false, true), (64, true, false), (64, true, true)];
        for (size, sync, merge) in shapes {
            let shape = Shape { size, sync, merge };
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
                got.regions(&g, shape, &mut cache, &mut engine, &mut seen);
                // Compiled code does not log its fast stores, but memory shows them.
                got.world.stores.clear();
                want.world.stores.clear();
                settle(&mut got.m, &want.m);
                assert!(got.m == want.m && got.world == want.world, "seed {seed}, stop {stop}, {shape:?}");
            }
        }
    }
    println!("{seen:?}");
    for n in
        [seen.deadline, seen.guard, seen.slow, seen.left, seen.loops, seen.params, seen.known, seen.ahead, seen.check]
    {
        assert!(n > 100, "{seen:?}");
    }
}

/// Leaves regions for pcs that have a link and for others: beyond the table, misaligned, with an empty entry, or with
/// another pc's. Unless only by table, also through jumps that are linked before or after there is a region, and unlinked.
/// With calls, those by table are returns that belong to no call.
pub fn links(mut backend: impl FnMut(Setup) -> Box<dyn Backend>, link: Linking) {
    let patch = link != Linking::Table;
    let how = if link == Linking::Calls { Leave::Return } else { Leave::Jump };
    const MADE: Leave = Leave::Stop(9);
    let g = guest();
    // The hashed table is in the memory of the second space, whose pointer then serves for it.
    let mut places = [0u64; 18];
    let table = std::mem::offset_of!(State, links) as i32;
    let direct = |start| Links::Direct(Direct { table, start, count: 16, shift: 2, twice: false });
    let table = std::mem::offset_of!(State, bases) as i32 + 8;
    let hashed = Links::Hashed(Hashed { table, bits: 4, shift: 2 });
    let starts = [0, 0x8000_1000, 0xffff_ffff_8000_1000];
    for (start, links) in starts.into_iter().flat_map(|s| [(s, direct(s)), (s, hashed)]) {
        let mut r = Runner::new(&mut backend, Some(links), link);
        let mut b = Builder::new(&g, 0x40);
        let v = b.iconst(Type::I32, 77);
        b.write(Reg(3), v);
        b.leave(MADE);
        let made = r.compile(&b.finish());
        let target = made.entries[0].1;
        let place = |i: usize| if i == 3 { 0 } else { target };
        let pc = |i: usize| start + i as u64 * 4;
        for i in 0..16 {
            unsafe {
                match links {
                    Links::Direct(d) => {
                        assert_eq!(d.index(pc(i)), Some(i));
                        // What lies around the table looks like links, but is none.
                        (places[0], places[17]) = (target as u64, target as u64);
                        places[i + 1] = place(i) as u64;
                        r.state.links = places.as_mut_ptr().add(1);
                    }
                    Links::Hashed(h) => {
                        let link = Link { pc: if i == 3 { 1 } else { pc(i) }, code: place(i) };
                        *r.state.bases[1].cast::<Link>().add(h.index(pc(i))) = link;
                    }
                }
            }
        }
        let mut linker = Linker::default();
        // The first ones are there before any jump, the others come later.
        (0..6).filter(|&i| i != 3).for_each(|i| unsafe { linker.link(pc(i), Some(target)) });
        let near = (0..70).map(|i| (start + i).wrapping_sub(3));
        let far = [1 << 6, 1 << 31, 1 << 32, 1 << 33, 1 << 63].map(|x| start ^ x);
        for to in near.chain(far) {
            for (computed, wide) in [(false, true), (true, true), (true, false)] {
                if !wide && to >> 32 != 0 {
                    continue;
                }
                let mut b = Builder::new(&g, 0x80);
                let v = b.read(Reg(if wide { 8 } else { 0 }));
                b.cycles(5);
                if computed {
                    b.leave_to(how, v);
                } else {
                    b.at(to);
                    b.leave(how);
                }
                let region = r.compile(&b.finish());
                let place = (0..16).find(|&i| pc(i) == to);
                assert_eq!(region.jumps.len(), usize::from(patch && !computed));
                let mut check = |linked, when| {
                    r.state.regs = [0; 16];
                    (r.state.regs[0], r.state.regs[8]) = (to, to);
                    r.state.cycles = 0;
                    let why = unsafe { r.entry.run(&region, (&raw mut *r.state).cast(), &LAYOUT) };
                    let want = if linked { (Why::Left(MADE), 0x40, 77) } else { (Why::Left(how), to, 0) };
                    let got = (why, r.state.pc, r.state.regs[3]);
                    assert_eq!(got, want, "{links:?}, {start:x} to {to:x}, computed {computed}, wide {wide}, {when}");
                    assert_eq!(r.state.cycles, 5, "{when}");
                };
                let linked = place.is_some_and(|i| i != 3);
                if region.jumps.is_empty() {
                    check(linked, "by table");
                    continue;
                }
                check(false, "not yet linked");
                unsafe { linker.add(&region) };
                check(linked && place < Some(6), "added");
                unsafe { linker.link(to, Some(target)) };
                check(true, "linked");
                unsafe { linker.link(to, None) };
                check(false, "unlinked");
                linker.forget(&region);
                unsafe { linker.link(to, Some(target)) };
                check(false, "forgotten");
                if !linked || place >= Some(6) {
                    unsafe { linker.link(to, None) };
                }
            }
        }
    }
}

/// Guest calls as calls of the host. The table is empty, so a return that goes on has found its way without it.
#[allow(dead_code, reason = "not every backend has them")]
pub fn calls(backend: impl FnOnce(Setup) -> Box<dyn Backend>) {
    const CALLER: u64 = 0x100;
    const BACK: u64 = 0x110;
    const FUNCTION: u64 = 0x200;
    const ELSEWHERE: u64 = 0x300;
    const DEEP: u64 = 0x400;
    const DONE: Leave = Leave::Stop(9);
    let g = guest();
    let mut places = [0u64; 0x200];
    let table = std::mem::offset_of!(State, links) as i32;
    let links = Links::Direct(Direct { table, start: 0, count: 0x200, shift: 2, twice: false });
    let mut r = Runner::new(backend, Some(links), Linking::Calls);
    r.state.links = places.as_mut_ptr();
    // How often each piece ran is in a register of its own.
    let count = |b: &mut Builder, n: u16| {
        let v = b.read(Reg(n));
        let v = b.bin_imm(Bin::Add, v, 1);
        b.write(Reg(n), v);
        b.cycles(1);
    };
    // Goes to where the ninth register says.
    let mut b = Builder::new(&g, FUNCTION);
    count(&mut b, 1);
    let v = b.read(Reg(9));
    b.leave_to(Leave::Return, v);
    let function = r.compile(&b.finish());
    let caller = |to: Option<Reg>, back: bool| {
        let mut b = Builder::new(&g, CALLER);
        let (first, second) = (b.block(), b.block());
        b.enter(&[(CALLER, first), (if back { BACK } else { ELSEWHERE }, second)]);
        b.switch(first);
        count(&mut b, 0);
        match to {
            Some(to) => {
                let to = b.read(to);
                b.leave_to(Leave::Call(BACK), to);
            }
            None => {
                b.at(FUNCTION);
                b.leave(Leave::Call(BACK));
            }
        }
        b.switch(second);
        count(&mut b, 2);
        b.at(if back { BACK } else { ELSEWHERE });
        b.leave(DONE);
        b.finish()
    };
    let mut linker = Linker::default();
    unsafe { linker.link(FUNCTION, Some(function.address)) };
    let run = |r: &mut Runner, region: &Region, to: u64| {
        r.state.regs = [0; 16];
        (r.state.regs[8], r.state.regs[9], r.state.cycles) = (FUNCTION, to, 0);
        let why = unsafe { r.entry.run(region, (&raw mut *r.state).cast(), &LAYOUT) };
        let times = [0, 1, 2].map(|i| r.state.regs[i]);
        assert_eq!(r.state.cycles, times.iter().sum());
        assert_eq!(r.state.next, NO_NEXT);
        (why, r.state.pc, times)
    };
    // First one that the linker knows, then one that only the table does.
    for to in [None, Some(Reg(8))] {
        if to.is_some() {
            places[FUNCTION as usize / 4] = function.address as u64;
        }
        let region = r.compile(&caller(to, true));
        assert_eq!((region.jumps.len(), region.landings.len()), (usize::from(to.is_none()), 1));
        let left = Why::Left(Leave::Call(BACK));
        if to.is_none() {
            assert_eq!(run(&mut r, &region, BACK), (left, FUNCTION, [1, 0, 0]), "not linked");
        }
        unsafe { linker.add(&region) };
        let good = (Why::Left(DONE), BACK, [1, 1, 1]);
        assert_eq!(run(&mut r, &region, BACK), good);
        let lost = |pc| (Why::Left(Leave::Return), pc, [1, 1, 0]);
        for wrong in [ELSEWHERE, BACK + 4, BACK ^ 1 << 32, 0, u64::MAX] {
            assert_eq!(run(&mut r, &region, wrong), lost(wrong), "back to somewhere else");
        }
        assert_eq!(run(&mut r, &region, BACK), good, "after that");
        places[ELSEWHERE as usize / 4] = region.at(BACK).unwrap() as u64;
        assert_eq!(run(&mut r, &region, ELSEWHERE), good, "there is a region somewhere else");
        places[ELSEWHERE as usize / 4] = 0;
        unsafe { region.retire() };
        assert_eq!(run(&mut r, &region, BACK), lost(BACK), "not valid any more");
        // Without a place of its own to come back to, it goes where the linker says.
        let region = r.compile(&caller(to, false));
        assert_eq!((region.jumps.len(), region.landings.len()), (1 + usize::from(to.is_none()), 0));
        unsafe { linker.add(&region) };
        assert_eq!(run(&mut r, &region, BACK), lost(BACK), "nothing to come back to");
        unsafe { linker.link(BACK, region.at(ELSEWHERE)) };
        assert_eq!(run(&mut r, &region, BACK), (Why::Left(DONE), ELSEWHERE, [1, 1, 1]), "it is there now");
        unsafe { linker.link(BACK, None) };
        assert_eq!(run(&mut r, &region, BACK), lost(BACK), "gone again");
    }
    // Two calls one after the other. After the first the region goes on itself, after the second another one has to.
    for order in [[CALLER, BACK], [BACK, CALLER]] {
        let mut b = Builder::new(&g, order[0]);
        let blocks = order.map(|pc| (pc, b.block()));
        b.enter(&blocks);
        for (pc, block) in blocks {
            let back = if pc == CALLER { BACK } else { ELSEWHERE };
            b.switch(block);
            count(&mut b, 0);
            let to = b.iconst(Type::I64, back);
            b.write(Reg(9), to);
            b.at(FUNCTION);
            b.leave(Leave::Call(back));
        }
        let region = r.compile(&b.finish());
        assert_eq!((region.jumps.len(), region.landings.len()), (3, 1));
        unsafe { linker.add(&region) };
        r.state.regs = [0; 16];
        r.state.cycles = 0;
        let why = unsafe { r.entry.run_at(region.at(CALLER).unwrap(), (&raw mut *r.state).cast(), &LAYOUT) };
        assert_eq!((why, r.state.pc), (Why::Left(Leave::Return), ELSEWHERE));
        assert_eq!((r.state.regs[0], r.state.regs[1], r.state.cycles), (2, 2, 4), "{order:x?}");
    }
    // A function that calls itself. When there is no room for more calls, those so far are forgotten.
    let mut b = Builder::new(&g, DEEP);
    let (first, second) = (b.block(), b.block());
    b.enter(&[(DEEP, first), (BACK, second)]);
    b.switch(first);
    let (more, end) = (b.block(), b.block());
    let left = b.read(Reg(3));
    let zero = b.iconst(Type::I32, 0);
    let any = b.cmp(Cmp::Ne, left, zero);
    b.branch(any, more, end);
    b.switch(more);
    let left = b.bin_imm(Bin::Sub, left, 1);
    b.write(Reg(3), left);
    b.at(DEEP);
    b.leave(Leave::Call(BACK));
    for (block, n) in [(end, 1), (second, 2)] {
        b.switch(block);
        count(&mut b, n);
        let v = b.read(Reg(9));
        b.leave_to(Leave::Return, v);
    }
    let region = r.compile(&b.finish());
    unsafe { linker.add(&region) };
    unsafe { linker.link(DEEP, Some(region.address)) };
    for n in [0, 1, 2, 100, 254, 255, 256, 257, 510, 511, 10_000] {
        r.state.regs = [0; 16];
        (r.state.regs[3], r.state.regs[9], r.state.cycles) = (n, BACK, 0);
        let why = unsafe { r.entry.run_at(region.at(DEEP).unwrap(), (&raw mut *r.state).cast(), &LAYOUT) };
        let known = if n == 0 { 0 } else { (n - 1) % 255 + 1 };
        assert_eq!((why, r.state.pc), (Why::Left(Leave::Return), BACK));
        assert_eq!([1, 2, 3].map(|i| r.state.regs[i]), [1, known, 0], "{n} deep");
    }
}

/// Runs small regions that together have every operation, on every pair of [`AWKWARD`] values, in registers and as
/// constants, against the evaluator.
pub fn operations(backend: impl FnOnce(Setup) -> Box<dyn Backend>) {
    let g = guest();
    let mut r = Runner::new(backend, None, Linking::Table);
    let (narrow, wide) = AWKWARD;
    let wide_values = wide;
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
    let mode = Cell::new(NORMAL);
    let mut compare = |f: &Function, inputs: &mut dyn Iterator<Item = [u64; 4]>| {
        let mode = mode.get();
        r.clear();
        let region = r.compile(f);
        for x in inputs {
            let mut want = Machine { deadline: 1 << 40, ..fresh.clone() };
            [want.regs[0], want.regs[1], want.regs[8], want.regs[9]] = x;
            let (mut got, mut w) = (want.clone(), [World::default(), World::default()]);
            let how = floating(mode, || eval::run(&g, f, &mut want, &mut w[0]));
            let same = how == floating(mode, || r.run(&region, &mut got, &mut w[1])) && got == want;
            w.iter_mut().for_each(|w| w.stores.clear());
            let first = || {
                let regs = (0..16).find(|&i| got.regs[i] != want.regs[i]);
                let memory = got
                    .spaces
                    .iter()
                    .zip(&want.spaces)
                    .map(|(a, b)| (0..4096).find(|&i| a.bytes.get(i) != b.bytes.get(i)));
                format!("the first difference is in register {regs:?}, memory {:?}", memory.collect::<Vec<_>>())
            };
            assert!(same && w[0] == w[1], "{x:x?}, floating point {mode:#x}: {}\n{}", first(), f.display(&g));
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
        let f = finish(b);
        // AArch64 `FPCR.FZ` flushes subnormal *inputs* as well as outputs, violating `FWiden`'s precondition (`docs/ir.md`).
        #[cfg(target_arch = "x86_64")]
        let modes: &[u32] = &[FLUSH, UP, NORMAL];
        #[cfg(target_arch = "aarch64")]
        let modes: &[u32] = &[UP, NORMAL];
        for &how in modes {
            mode.set(how);
            compare(&f, &mut every());
        }
        for (i, side) in pairs().filter(|p| p.1 < 2) {
            let mut b = Builder::new(&g, 0);
            let mut x = [operand(&mut b, w, 0); 2];
            x[side] = b.iconst(ty(w), if w { wide[i] } else { narrow[i].into() });
            all(&mut b, x, &mut 0);
            b.leave(Leave::Jump);
            compare(&finish(b), &mut (0..26).map(|i| [narrow[i].into(), 0, wide[i], 0]));
        }
        // A poll asks about the counter, whatever other instructions did since it changed.
        for op in BINS {
            let mut b = Builder::new(&g, 0);
            let x = [0, 1].map(|i| operand(&mut b, w, i));
            b.cycles(3);
            b.poll();
            let v = b.bin(op, x[0], x[1]);
            put(&mut b, &mut 0, v);
            let v = b.bin(op, x[1], x[0]);
            b.write(Reg(if w { 9 } else { 1 }), v);
            b.poll();
            b.leave(Leave::Jump);
            compare(&finish(b), &mut every());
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

    // Copies of numbers, from either kind of register and to either.
    for float in [false, true] {
        let mut b = Builder::new(&g, 0);
        let (n, w) = (operand(&mut b, false, 0), operand(&mut b, true, 0));
        let wide = b.cast(Cast::FWiden, Type::I64, n);
        let there = b.cast(Cast::FCut, Type::I32, w);
        let back = b.cast(Cast::FCut, Type::I32, wide);
        let again = b.cast(Cast::FWiden, Type::I64, there);
        for v in [wide, there, back, again] {
            put(&mut b, &mut (v.0 as i32 * 8), v);
            let twice = b.bin(if float { Bin::FAdd } else { Bin::Add }, v, v);
            put(&mut b, &mut (v.0 as i32 * 8 + 0x400), twice);
        }
        b.leave(Leave::Jump);
        let f = finish(b);
        // AArch64 `FPCR.FZ` flushes subnormal *inputs* as well as outputs, violating `FWiden`'s precondition (`docs/ir.md`).
        #[cfg(target_arch = "x86_64")]
        let modes: &[u32] = &[FLUSH, UP, NORMAL];
        #[cfg(target_arch = "aarch64")]
        let modes: &[u32] = &[UP, NORMAL];
        for &how in modes {
            mode.set(how);
            let narrow = numbers(Type::I32).chain(narrow.map(u64::from)).map(|x| [x, 0, 0, 0]);
            compare(&f, &mut narrow.chain(numbers(Type::I64).chain(wide_values).map(|x| [0, 0, x, 0])));
        }
    }

    // Three operands: two of n0, n1 and w0 or of w0, w1 and the other two together, and maybe a constant.
    let triples = |k: usize| (0..26 * 26 * k).map(move |i| [i / k / 26, i / k % 26, i % k]);
    for (w, sub, constant) in (0..16).map(|k| (k & 1 != 0, k & 2 != 0, k >> 2)) {
        for fixed in if constant == 3 { 0..1 } else { 0..26 } {
            let mut b = Builder::new(&g, 0);
            let mut x = if w {
                let [low, high] = [0, 1].map(|i| {
                    let v = operand(&mut b, false, i);
                    b.cast(Cast::ZExt, Type::I64, v)
                });
                let high = b.bin_imm(Bin::Shl, high, 32);
                [operand(&mut b, true, 0), operand(&mut b, true, 1), b.bin(Bin::Or, low, high)]
            } else {
                let third = operand(&mut b, true, 0);
                [operand(&mut b, false, 0), operand(&mut b, false, 1), b.cast(Cast::Trunc, Type::I32, third)]
            };
            if constant < 3 {
                x[constant] = b.iconst(ty(w), if w { wide[fixed] } else { narrow[fixed].into() });
            }
            let v = b.fma(sub, x[0], x[1], x[2]);
            put(&mut b, &mut 0, v);
            b.leave(Leave::Jump);
            compare(
                &finish(b),
                &mut triples(if constant == 3 { 26 } else { 1 }).map(|[i, j, k]| match w {
                    true => [wide[k] & 0xffff_ffff, wide[k] >> 32, wide[i], wide[j]],
                    false => [narrow[i].into(), narrow[j].into(), narrow[k].into(), 0],
                }),
            );
        }
    }

    // The same from double to single precision, rounded once. All three are spread over the registers.
    for (sub, same) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut b = Builder::new(&g, 0);
        let [low, high] = [0, 1].map(|i| {
            let v = operand(&mut b, false, i);
            b.cast(Cast::ZExt, Type::I64, v)
        });
        let high = b.bin_imm(Bin::Shl, high, 32);
        let x = [operand(&mut b, true, 0), operand(&mut b, true, 1), b.bin(Bin::Or, low, high)];
        // Others that have to survive, enough for all vector registers.
        let mut others = vec![b.fma(sub, x[0], x[1], x[2]), high];
        for op in [Bin::FAdd, Bin::FMul, Bin::FSub, Bin::FDiv] {
            others.extend([(0, 1), (1, 2), (2, 0), (1, 1)].map(|(i, k)| b.bin(op, x[i], x[k])));
        }
        let v = b.fma_single(sub, x[0], x[1], if same { x[0] } else { x[2] });
        others.into_iter().chain(x).chain([v]).zip(0..).for_each(|(v, i)| put(&mut b, &mut (i * 8), v));
        b.leave(Leave::Jump);
        let f = finish(b);
        // AArch64 `FPCR.FZ` flushes subnormal *inputs* as well as outputs, violating `FWiden`'s precondition (`docs/ir.md`).
        #[cfg(target_arch = "x86_64")]
        let modes: &[u32] = &[FLUSH, UP, NORMAL];
        #[cfg(target_arch = "aarch64")]
        let modes: &[u32] = &[UP, NORMAL];
        for &how in modes {
            mode.set(how);
            let any = triples(26).step_by(3).map(|x| x.map(|i| wide[i]));
            compare(&f, &mut middles().chain(any).map(|[x, y, z]| [z & 0xffff_ffff, z >> 32, x, y]));
        }
    }

    // Memory. n0 is the address in RAM, with something above it, and w0 the one in the scratch memory; w1 is stored.
    let ram = [0x8000_0100, 0x8000_0108, 0x8000_0ff8, 0x8000_1000, 0x8000_0101, 0x9000_0000, 4, u32::MAX - 3];
    let pad = [0, 8, 1 << 63, 0xff00_0000_0000_0040, 0xf8];
    // The window takes any address: across entries of either table, into the protected end, and beyond it.
    let win = [0, 0x3fd, 0x13b, 0xf00, 0xefe, 0xffd, 0x7fff_f1ff, u32::MAX];
    let address = |space: u8, i: usize| match space {
        0 => ram[i % ram.len()].into(),
        1 => pad[i % pad.len()],
        _ => u64::from(win[i % win.len()]),
    };
    let shapes = (0..96u32).map(|k| ((k / 32) as u8, 1 << (k & 3), k & 4 != 0, k & 8 != 0, k & 16 != 0));
    for (space, bytes, big, signed, w) in shapes.clone().filter(|&(_, bytes, .., w)| w || bytes < 8) {
        for offset in [0, 8, -8] {
            let acc = Access { space: SpaceId(space), bytes, big, signed };
            let base = |b: &mut Builder| {
                let a = operand(b, true, 0);
                if space == 1 { a } else { b.cast(Cast::Trunc, Type::I32, a) }
            };
            let mut inputs = (0..ram.len() * 26).map(|i| {
                let above = if space == 1 { 0 } else { wide[i / ram.len()] << 32 };
                [0, 0, address(space, i) | above, wide[i / ram.len()].rotate_left(i as u32)]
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
                let mut inputs = (0..=ram.len()).map(|i| {
                    let low = if (space, i) == (0, ram.len()) { 0x8000_0300 } else { address(space, i) };
                    [0, 0, low | if space == 1 { 0 } else { 0x5555 << 32 }, 0xfedc_ba98_7654_3210]
                });
                compare(&finish(b), &mut inputs);
            }
        }
    }

    // An exchange: w0 is the address, or a constant, w1 is stored if n1 or a part of memory is there.
    let mut exchange = |(space, bytes, big, _, w): (u8, u8, bool, bool, bool), fixed: Option<u64>, equal: bool| {
        let acc = Access { space: SpaceId(space), bytes, big, signed: false };
        let addr = if space == 1 { Type::I64 } else { Type::I32 };
        let mut b = Builder::new(&g, 0);
        let a = match fixed {
            Some(x) => b.iconst(addr, x),
            None => {
                let a = operand(&mut b, true, 0);
                if space == 1 { a } else { b.cast(Cast::Trunc, Type::I32, a) }
            }
        };
        let new = operand(&mut b, true, 1);
        let new = if w { new } else { b.cast(Cast::Trunc, Type::I32, new) };
        // What is above the size does not count.
        let old = if equal { b.load(acc, ty(w), a, 0) } else { new };
        let old = if bytes == 8 { old } else { b.bin_imm(Bin::Or, old, ty(w).cut(!0 << (bytes * 8 - 1) << 1)) };
        b.at(4);
        b.cycles(2);
        let v = b.cas(acc, a, old, new);
        b.write(Reg(if w { 10 } else { 2 }), v);
        let v = b.cas(acc, a, new, new);
        b.write(Reg(if w { 11 } else { 3 }), v);
        b.leave(Leave::Jump);
        let above = if space == 1 { 0 } else { 0x5555 << 32 };
        let places = (0..8).map(|i| [0, 0, address(space, i) | above, 0xfedc_ba98_7654_3210]);
        let more = [0x8000_0302, 0x8000_0301, 0x8000_0304].map(|x| [0, 0, x | above, 0x8000_0000_0000_0080]);
        compare(&finish(b), &mut places.chain(more));
    };
    for (kind, equal) in shapes.clone().filter(|&(_, n, .., w)| w || n < 8).flat_map(|k| [(k, false), (k, true)]) {
        exchange(kind, None, equal);
        (0..8).for_each(|i| exchange(kind, Some(address(kind.0, i)), equal));
    }

    // Helpers, with other values around that they must not touch.
    for (first, constant, call) in (0..20).map(|k| (k & 1 != 0, k >> 1 & 1 != 0, k >> 2)) {
        let mut b = Builder::new(&g, 0);
        let mut n: Vec<Value> = (0..8).map(|r| b.read(Reg(r))).collect();
        let mut w: Vec<Value> = (8..12).map(|r| b.read(Reg(r))).collect();
        for i in 0..8 {
            n.push(b.bin(Bin::Add, n[i], n[(i + 1) % 8]));
            n.push(b.bin(Bin::FAdd, n[i], n[(i + 3) % 8]));
            w.push(b.bin(Bin::FMul, w[i % 4], w[(i + 1) % 4]));
        }
        let fixed = [b.iconst(Type::I32, 0x8000_0003), b.iconst(Type::I64, !5)];
        let (x, y) = if constant { (fixed[0], fixed[1]) } else { (n[1], w[1]) };
        // No instruction is at an odd address, such as the one that stands for none.
        let place = b.bin_imm(Bin::And, w[5], !3);
        // The same value as several arguments, or nearly.
        let y = if first { b.cast(Cast::ZExt, Type::I64, x) } else { y };
        b.cycles(3);
        b.at(12);
        let v = match call {
            0 => b.compute(HelperId(2), &[x, y]),
            1 => b.compute(HelperId(1), &[y, x, if first { x } else { n[2] }]),
            _ => {
                // In a delay slot, too.
                match call {
                    3 => b.at_delayed(12, Pc::Const(0x1_2345_6789)),
                    4 => b.at_delayed(12, Pc::Value(place)),
                    _ => {}
                }
                b.write(Reg(4), n[9]);
                b.write(Reg(1), n[10]);
                b.call(HelperId(0), &[x]).unwrap()
            }
        };
        let mut at = 0;
        put(&mut b, &mut at, v);
        n.into_iter().chain(w).for_each(|v| put(&mut b, &mut at, v));
        let v = b.read(Reg(1));
        put(&mut b, &mut at, v);
        b.at(16);
        b.poll();
        b.leave(Leave::Jump);
        compare(&finish(b), &mut every().step_by(7));
    }

    // The same with constant addresses.
    for (space, bytes, big, signed, w) in shapes.filter(|&(_, bytes, .., w)| w || bytes < 8) {
        let acc = Access { space: SpaceId(space), bytes, big, signed };
        let addr = if space == 1 { Type::I64 } else { Type::I32 };
        let places = (0..8).map(|i| address(space, i));
        for (i, offset) in places.flat_map(|x| [(x, 0), (x.wrapping_add(8), -8)]) {
            let mut b = Builder::new(&g, 0);
            let a = b.iconst(addr, addr.cut(i));
            let v = operand(&mut b, true, 1);
            let v = if w { v } else { b.cast(Cast::Trunc, Type::I32, v) };
            let old = b.load(acc, ty(w), a, offset);
            b.write(Reg(if w { 10 } else { 2 }), old);
            b.store(acc, a, offset, v);
            let new = b.load(acc, ty(w), a, offset);
            let new = b.bin(Bin::FAdd, new, new);
            b.write(Reg(if w { 11 } else { 3 }), new);
            b.store(acc, a, offset, new);
            let x = b.iconst(ty(w), ty(w).cut(0x0123_4567_89ab_cdef));
            b.store(acc, a, offset, x);
            b.leave(Leave::Jump);
            compare(&finish(b), &mut wide.iter().map(|&x| [0, 0, 0, x]));
        }
    }

    // A check of several accesses, on its own.
    let check = |b: Builder, op: Op| {
        let mut f = b.finish();
        let Term::Leave(_, exit) = f.blocks[0].term else { unreachable!() };
        f.snaps.push(f.snaps[exit.0 as usize]);
        let Op::Check { space, base, lo, hi, align, ask, .. } = op else { unreachable!() };
        let op = Op::Check { space, base, lo, hi, align, ask, exit: Snap(f.snaps.len() as u32 - 1) };
        f.insts.push(Inst { op, ty: None });
        f.blocks[0].insts.push(Value(f.insts.len() as u32 - 1));
        dragoon_ir::verify::verify(&g, &f).unwrap_or_else(|e| panic!("{e}\n{}", f.display(&g)));
        f
    };
    // In the window, where only the tables matter and a range may end behind memory.
    for (n, lo) in [1, 2, 8, 63, 64, 65, 130, 256].into_iter().flat_map(|n| [0, 5, -7, 0x1234].map(|lo| (n, lo))) {
        let starts = win.into_iter().chain([0x100, 0x13f, 0x140, 0x8000_0e01, 0xe00, 0xeff, 0xfff]);
        let bases: Vec<u32> = starts.map(|x| x.wrapping_sub(lo as u32)).collect();
        for constant in [None].into_iter().chain(bases.iter().map(|&x| Some(x))) {
            let mut b = Builder::new(&g, 0);
            let base = match constant {
                Some(x) => b.iconst(Type::I32, x.into()),
                None => operand(&mut b, false, 0),
            };
            b.leave(Leave::Jump);
            let space = SpaceId(2);
            let f = check(b, Op::Check { space, base, lo, hi: lo + n, align: 1, ask: Ask::Tables, exit: Snap(0) });
            let list = if constant.is_some() { &[0][..] } else { &bases[..] };
            compare(&f, &mut list.iter().map(|&b| [b.into(), 0, 0, 0]));
        }
    }

    // Merged checks. The evaluator says for each byte what one comparison and a few table entries have to find out.
    for (n, align, ask, fixed) in (0..11).flat_map(|n| {
        (0..16).map(move |k| (n, 1 << (k & 3), if k & 4 != 0 { Ask::Tables } else { Ask::Address }, k & 8 != 0))
    }) {
        let n = [1, 2, 4, 8, 12, 64, 65, 100, 256, 300, 4096][n];
        for lo in [0, 8, -8, 0x38, 0x7c, -0x104] {
            let entry = |base: u32| {
                let start = base.wrapping_add(lo as u32);
                let inside = start.wrapping_sub(0x8000_0000) <= 4096 - n as u32;
                // Those for tables come after those for addresses.
                ask == Ask::Address || inside && start.is_multiple_of(align.into())
            };
            let near = [0x8000_0000u32, 0x8000_0100, 0x8000_1000, 0x8000_1000 - n as u32, 0x8000_0c40 - n as u32 / 2];
            let bases = near.iter().flat_map(|b| [0, 1, 2, 4, 8, 0x3c].map(|o| b.wrapping_add(o)));
            let bases = bases.flat_map(|b| [b, b.wrapping_sub(lo as u32), b.wrapping_sub(lo as u32 + 1)]);
            let bases: Vec<u32> = bases.filter(|&b| entry(b)).collect();
            let regions: Vec<Option<u32>> = match fixed {
                true => bases.iter().step_by(7).map(|&b| Some(b)).collect(),
                false => vec![None],
            };
            for constant in regions {
                let mut b = Builder::new(&g, 0);
                let base = match constant {
                    Some(x) => b.iconst(Type::I32, x.into()),
                    None => operand(&mut b, false, 0),
                };
                let v = b.iconst(Type::I32, 5);
                b.write(Reg(1), v);
                b.leave(Leave::Jump);
                let space = SpaceId(0);
                let f = check(b, Op::Check { space, base, lo, hi: lo + n, align, ask, exit: Snap(0) });
                let list = if constant.is_some() { &[0][..] } else { &bases[..] };
                compare(&f, &mut list.iter().map(|&b| [b.into(), 0, 0, 0]));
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

    // Another thread's request to stop ends the first poll, as a deadline that has passed would.
    let mut b = Builder::new(&g, 0);
    let v = b.iconst(Type::I32, 5);
    b.write(Reg(1), v);
    b.at(8);
    b.cycles(3);
    b.poll();
    b.write(Reg(2), v);
    b.leave(Leave::Jump);
    let f = finish(b);
    r.clear();
    let region = r.compile(&f);
    for (stop, deadline) in [(0, 1 << 40), (1, 0), (0x80, 0)] {
        r.state.stop = stop;
        let (mut got, mut want) =
            (Machine { deadline: 1 << 40, ..fresh.clone() }, Machine { deadline, ..fresh.clone() });
        let how = eval::run(&g, &f, &mut want, &mut World::default());
        want.deadline = got.deadline;
        assert!(how == r.run(&region, &mut got, &mut World::default()) && got == want, "stop {stop}: {how:?}");
    }
}
