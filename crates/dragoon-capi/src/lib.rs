//! Dragoon for emulators in C and C++. `include/dragoon.h` describes everything here.

// It takes raw pointers from C.
#![allow(unsafe_code)]

mod arm64;
#[cfg(windows)]
mod heaps;
mod ppc;

pub use arm64::*;
use dragoon_engine::{Begin, Config, Decoder, Engine, Event, Fetch, Hook, Replacement};
use dragoon_ir::Shape;
use dragoon_runtime::{Direct, Exit, Handlers, Layout, Links, Loaded};
use dragoon_x64::{Compiler, Tuning};
pub use ppc::*;
use std::ffi::c_void;

#[cfg(windows)]
#[global_allocator]
static HEAPS: heaps::Heaps = heaps::Heaps;

/// `dragoon_layout`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[expect(missing_docs, reason = "the header has them")]
pub struct Offsets {
    pub cycles: i32,
    pub deadline: i32,
    pub pc: i32,
    pub next: i32,
    pub stop: i32,
    pub table: i32,
    pub memory: i32,
    pub calls: i32,
}

/// `dragoon_options`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[expect(missing_docs, reason = "the header has them")]
pub struct Options {
    pub layout: Offsets,
    pub user: *mut c_void,
    pub fetch: Fetch,
    pub memory: u64,
    pub threads: u32,
    pub margin: bool,
    pub uncounted: bool,
    pub begin: Option<Begin>,
}

/// `dragoon_event`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[expect(missing_docs, reason = "the header has them")]
pub struct Happened {
    pub kind: u32,
    pub reason: u32,
}

impl From<Event> for Happened {
    fn from(event: Event) -> Self {
        let (kind, reason) = match event {
            Event::Deadline => (0, 0),
            Event::Stopped => (1, 0),
            Event::Interpret => (2, 0),
            Event::Hook(reason) => (3, reason),
        };
        Self { kind, reason }
    }
}

/// `dragoon_stats`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[expect(missing_docs, reason = "the header has them")]
pub struct Stats {
    pub regions: u64,
    pub instructions: u64,
    pub code: u64,
    pub tables: u64,
    pub wasted: u64,
    pub changed: u64,
    pub context: u64,
    pub flushes: u64,
    pub nanoseconds: u64,
    pub longest: u64,
    pub entered: u64,
    pub waiting: u64,
    pub late: u64,
    pub late_nanoseconds: u64,
}

/// `dragoon_compute`.
pub type Compute = unsafe extern "C" fn(*mut u8, *const Exit, u64, u64, u64, u64) -> u64;

unsafe extern "C" fn no_load(_: *mut u8, _: *const Exit, _: u64) -> Loaded {
    unreachable!("every address is plain memory")
}

unsafe extern "C" fn no_store(_: *mut u8, _: *const Exit, _: u64, _: u64) -> u64 {
    unreachable!("every address is plain memory")
}

/// An engine on this machine, for a guest whose addresses are all plain memory. Its code is in the 4 GiB from `start` on.
fn x64(decoder: Box<dyn Decoder>, options: &Options, start: u64, helpers: Vec<Compute>) -> *mut Engine {
    let at = options.layout;
    let layout = Layout {
        cycles: at.cycles,
        deadline: at.deadline,
        pc: at.pc,
        next: at.next,
        bases: decoder.guest().spaces.iter().filter(|s| !s.flat()).map(|_| at.memory).collect(),
        stop: Some(at.stop),
        links: Some(Links::Direct(Direct { table: at.table, start, count: 1 << 30, shift: 2 })),
        patch: true,
        counts: !options.uncounted,
        calls: (at.calls != 0).then_some(at.calls),
    };
    let config = Config {
        layout,
        handlers: Handlers { load: no_load, store: no_store, helpers },
        fetch: (options.fetch, options.user),
        shape: Shape::BEST,
        polls: None,
        memory: options.memory as usize,
        threads: options.threads as usize,
        begin: options.begin,
        backend: Box::new(|setup| Box::new(Compiler::new(setup, Tuning { thorough_registers: true }))),
    };
    Box::into_raw(Box::new(Engine::new(decoder, config)))
}

/// Ends an engine.
///
/// # Safety
/// See `dragoon.h`. That goes for all functions here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_free(engine: *mut Engine) {
    if !engine.is_null() {
        drop(unsafe { Box::from_raw(engine) });
    }
}

/// The table of links.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_table(engine: &Engine) -> *mut u64 {
    engine.table()
}

/// Runs the guest.
///
/// # Safety
/// See [`Engine::run`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_run(engine: &Engine, state: *mut u8) -> Happened {
    unsafe { engine.run(state) }.into()
}

/// Runs the guest, but not a hook at its pc.
///
/// # Safety
/// See [`Engine::run`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_run_original(engine: &Engine, state: *mut u8) -> Happened {
    unsafe { engine.run_original(state) }.into()
}

/// Puts a hook at a pc.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_hook_stop(engine: &Engine, pc: u64, reason: u32) {
    engine.hook(pc, Some(Hook::Stop(reason)));
}

/// Puts a hook at a pc that calls a function.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_hook_call(engine: &Engine, pc: u64, function: Replacement, user: *mut c_void) {
    engine.hook(pc, Some(Hook::Call(function, user)));
}

/// Takes a hook away.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_unhook(engine: &Engine, pc: u64) {
    engine.hook(pc, None);
}

/// Drops regions whose code has changed.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_invalidate(engine: &Engine, start: u64, bytes: u64) -> u64 {
    engine.invalidate(start, bytes) as u64
}

/// Drops regions if their code has changed.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_check(engine: &Engine, start: u64, bytes: u64) -> u64 {
    engine.check(start, bytes) as u64
}

/// Compiles regions on other threads.
///
/// # Safety
/// `pcs` must have `count` numbers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_precompile(
    engine: &Engine,
    pcs: *const u64,
    count: usize,
    context: Option<&[u32; 8]>,
) {
    if count > 0 {
        let pcs = unsafe { std::slice::from_raw_parts(pcs, count) };
        engine.precompile(pcs.iter().copied(), context.copied().unwrap_or_default());
    }
}

/// Where the regions begin that there are now.
///
/// # Safety
/// `pcs` must have room for `room` numbers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_regions(engine: &Engine, pcs: *mut u64, room: usize) -> usize {
    let all = engine.regions();
    let some = all.len().min(room);
    if some > 0 {
        unsafe { std::ptr::copy_nonoverlapping(all.as_ptr(), pcs, some) };
    }
    all.len()
}

/// Waits for what is compiled ahead.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_wait(engine: &Engine) {
    engine.wait();
}

/// Drops all regions.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_flush(engine: &Engine) {
    engine.flush();
}

/// What the engine has done so far.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_get_stats(engine: &Engine) -> Stats {
    let s = engine.stats();
    Stats {
        regions: s.regions,
        instructions: s.instructions,
        code: s.code,
        tables: s.tables,
        wasted: s.wasted,
        changed: s.changed,
        context: s.context,
        flushes: s.flushes,
        nanoseconds: s.time.as_nanos() as u64,
        longest: s.longest.as_nanos() as u64,
        entered: s.entered,
        waiting: s.waiting,
        late: s.late,
        late_nanoseconds: s.late_time.as_nanos() as u64,
    }
}

/// Whose machine code this is.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_whose(engine: &Engine, code: *const c_void) -> u64 {
    engine.whose(code as usize).unwrap_or(u64::MAX)
}
