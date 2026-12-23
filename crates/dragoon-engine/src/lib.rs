//! The part of a JIT around the compiler: it compiles regions when the guest gets to them or ahead of that, keeps them,
//! links them, runs them, and drops them when their code changes. Several guest cores may use it, each on its own thread.
//!
//! It knows no guest. A [`Decoder`] turns guest code into IR, and the emulator does everything that is not compiled:
//! [`Engine::run`] comes back with an [`Event`] for that. While the emulator deals with one, the engine holds nothing.
//! So the emulator may switch to another guest thread's stack then, run other guest code, or throw away what it was doing
//! and go back to an old state.
//!
//! `docs/engine.md` describes all of it from the emulator's side.

// It runs generated code on the emulator's memory.
#![allow(unsafe_code)]

mod regions;
mod table;

use dragoon_ir::guest::{Helper, HelperId, Reg};
use dragoon_ir::ir::{Leave, Type};
use dragoon_ir::{Function, Guest, Shape};
use dragoon_runtime::*;
use regions::{Alone, Compiler, Shared};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;
use table::Table;

/// What regions depend on besides their code, such as the formats of quantized accesses. The guest's state holds it, it
/// hardly ever changes, and a region checks it before it matters. What the words mean is up to the [`Decoder`].
pub type Context = [u32; 8];

/// Knows the guest's instructions.
pub trait Decoder: Send + Sync {
    /// The guest.
    fn guest(&self) -> Guest;

    /// What regions compiled now should be made for.
    ///
    /// # Safety
    /// `state` must be the structure that the guest describes.
    unsafe fn context(&self, state: *const u8) -> Context;

    /// The region that starts at `pc`. If there is no context, it must do without anything that depends on it. It must not
    /// follow code that `fetch` does not give.
    fn lift(
        &self,
        guest: &Guest,
        fetch: &dyn Fn(u64) -> Option<u32>,
        context: Option<&Context>,
        pc: u64,
        shape: Shape,
    ) -> Function;
}

/// Reads an instruction for the engine, on any thread: `(user, pc, word)`. False if there is none.
pub type Fetch = unsafe extern "C" fn(*mut c_void, u64, *mut u32) -> bool;

/// What each of the engine's threads calls first, with the first argument of [`Fetch`].
pub type Begin = unsafe extern "C" fn(*mut c_void);

/// A function of the emulator that runs in place of guest code: `(user, state, pc)`. The state is exact. It may change all
/// of it and gives the pc where the guest goes on, which is usually the return address, or [`ORIGINAL`]. It must not run
/// the engine, switch stacks or unwind. It may add hooks and drop regions.
pub type Replacement = unsafe extern "C" fn(*mut c_void, *mut u8, u64) -> u64;

/// What a [`Replacement`] gives to have the guest's own code run after all.
pub const ORIGINAL: u64 = u64::MAX;

/// The reason in `Leave::Stop` for that. Decoders and hooks must not use it.
const ORIGINALLY: u32 = u32::MAX;
/// Added to a pc, it means the guest's own code there and not the hook. No instruction is at such a pc. Only the jumps that
/// [`Hook::Call`] makes for [`ORIGINAL`] go to one. While there is no region, they leave in a call that returns to
/// [`ORIGINAL`], as nothing else does.
const OWN: u64 = 1;
/// The reason in `Leave::Stop` when the emulator must run the next instruction. All decoders use it.
pub const INTERPRET: u32 = 0;

/// What the emulator has at a pc instead of guest code.
#[derive(Clone, Copy, Debug)]
pub enum Hook {
    /// [`Engine::run`] comes back with this reason, which is neither 0 nor [`u32::MAX`]. The emulator may do anything then.
    Stop(u32),
    /// Compiled code calls a function. That is quicker, but the function may do less.
    Call(Replacement, *mut c_void),
}

// The emulator promises that the function can be called on every thread that runs the guest.
unsafe impl Send for Hook {}
unsafe impl Sync for Hook {}

/// Why [`Engine::run`] came back. The state is exact.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// The deadline has passed.
    Deadline,
    /// Someone has set the state's stop byte, which is clear again. The engine does so too when it runs out of memory, so
    /// the emulator has to expect it at any time.
    Stopped,
    /// The emulator must run the instruction at the pc. After that it should call [`Engine::run`] again, whatever the
    /// deadline says: events wait for the next poll, or the guest would depend on what is compiled.
    Interpret,
    /// The guest has come to a [`Hook::Stop`] with this reason.
    Hook(u32),
}

/// How to run a guest.
pub struct Config {
    /// Where the emulator's state has what. There must be a stop byte. `links` must be [`Links::Direct`], for instructions of
    /// 4 bytes. The engine makes the table.
    pub layout: Layout,
    /// The emulator's functions. The helpers are the guest's.
    pub handlers: Handlers,
    /// Reads instructions, with its first argument.
    pub fetch: (Fetch, *mut c_void),
    /// How to choose regions.
    pub shape: Shape,
    /// Whether to merge polls, and from how many on: see [`dragoon_ir::polls::merge`].
    pub polls: Option<f64>,
    /// Bytes of executable memory, at least 4 MiB for each thread and for the guest. All regions go when it is full.
    pub memory: usize,
    /// Threads for [`Engine::precompile`].
    pub threads: usize,
    /// Prepares each of these threads. For example, it gives them a lower priority.
    pub begin: Option<Begin>,
    /// Makes a compiler.
    pub backend: Box<dyn Fn(Setup) -> Box<dyn Backend + Send> + Send + Sync>,
}

unsafe impl Send for Config {}
unsafe impl Sync for Config {}

/// What the engine has done so far.
#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    /// Regions compiled, hooks included.
    pub regions: u64,
    /// Guest instructions in them.
    pub instructions: u64,
    /// Bytes of machine code.
    pub code: u64,
    /// Bytes of exit tables.
    pub tables: u64,
    /// Regions that were useless: their code had changed meanwhile, or another thread was quicker.
    pub wasted: u64,
    /// Regions dropped because their code changed.
    pub changed: u64,
    /// Regions dropped because their context did.
    pub context: u64,
    /// How often all regions went.
    pub flushes: u64,
    /// Time spent compiling, on all threads together.
    pub time: Duration,
    /// The longest time for one region.
    pub longest: Duration,
    /// How often [`Engine::run`] entered compiled code.
    pub entered: u64,
    /// Regions waiting to be compiled ahead of time.
    pub waiting: u64,
}

/// One thread that runs the guest.
#[derive(Default)]
struct Slot {
    /// The state it runs compiled code with at this moment, or null.
    inside: AtomicPtr<u8>,
    entered: AtomicU64,
}

/// Regions to compile ahead of time.
#[derive(Default)]
struct Queue {
    todo: VecDeque<(u64, Context)>,
    busy: usize,
    end: bool,
}

/// What makes a region at a pc differ from the others there.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    /// The one that others go to: the guest's code, or a hook.
    Usual,
    /// Without merged checks, for the time after one of them has failed.
    Careful,
    /// The guest's code where a hook is. Only its first instruction.
    Original,
}

struct Inner {
    /// Tells engines apart, for each thread's list of its slots.
    id: u64,
    config: Config,
    setup: Setup,
    decoder: Box<dyn Decoder>,
    /// The guest's helper for [`Hook::Call`].
    replace: HelperId,
    table: Table,
    /// The way into compiled code.
    entry: AtomicUsize,
    /// The offset of the stop byte.
    stop: i32,
    /// Whoever changes this holds `shared`, unless all regions are about to go.
    alone: RwLock<Alone>,
    shared: Mutex<Shared>,
    compilers: Mutex<Vec<Compiler>>,
    /// Whether compiled code must not be entered now. Whoever closes it holds `shared`.
    closed: AtomicBool,
    slots: Mutex<Vec<Arc<Slot>>>,
    stats: Mutex<Stats>,
    queue: Mutex<Queue>,
    /// There is something in the queue, or no more will come.
    more: Condvar,
    /// The queue is empty and nobody is busy with it.
    done: Condvar,
}

/// Compiles and runs one guest's code.
pub struct Engine {
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
}

impl Engine {
    /// An engine. The state must have the address of its table: see [`Self::table`].
    pub fn new(decoder: Box<dyn Decoder>, mut config: Config) -> Self {
        static ID: AtomicU64 = AtomicU64::new(0);
        let Some(Links::Direct(links)) = config.layout.links else { panic!("the engine needs a direct table") };
        let stop = config.layout.stop.expect("the engine needs a stop byte");
        assert!(config.memory >> 22 > config.threads, "too little memory for code");
        let mut guest = decoder.guest();
        assert_eq!(guest.helpers.len(), config.handlers.helpers.len(), "a helper is missing");
        let replace = HelperId(guest.helpers.len() as u16);
        guest.helpers.push(Helper {
            name: "replacement".into(),
            params: vec![Type::I64],
            ret: Some(Type::I64),
            writes: (0..guest.regs.len() as u16).map(Reg).collect(),
        });
        config.handlers.helpers.push(regions::replacement);
        let setup = Setup { guest, layout: config.layout.clone(), handlers: config.handlers.clone() };
        let threads = config.threads;
        let inner = Arc::new(Inner {
            id: ID.fetch_add(1, Relaxed),
            shared: Mutex::new(Shared::new(config.memory)),
            config,
            setup,
            decoder,
            replace,
            table: Table::new(links),
            entry: AtomicUsize::new(0),
            stop,
            alone: RwLock::default(),
            compilers: Mutex::default(),
            closed: AtomicBool::new(false),
            slots: Mutex::default(),
            stats: Mutex::default(),
            queue: Mutex::default(),
            more: Condvar::new(),
            done: Condvar::new(),
        });
        let work = |i| {
            let inner = inner.clone();
            let name = format!("dragoon {i}");
            std::thread::Builder::new().name(name).spawn(move || inner.work()).expect("no thread")
        };
        let threads = (0..threads).map(work).collect();
        Self { inner, threads }
    }

    /// What the state has to have at the offset of [`Direct::table`].
    pub fn table(&self) -> *mut u64 {
        self.inner.table.start()
    }

    /// Runs the guest until something happens that the emulator has to see to.
    ///
    /// # Safety
    /// `state` must be the structure that the guest and the layout describe, complete, and not be used by another thread.
    pub unsafe fn run(&self, state: *mut u8) -> Event {
        unsafe { self.inner.run(state, Kind::Usual) }
    }

    /// The same, but begins with the guest's own code if there is a hook at the pc. For after a [`Hook::Stop`].
    ///
    /// # Safety
    /// As for [`Self::run`].
    pub unsafe fn run_original(&self, state: *mut u8) -> Event {
        unsafe { self.inner.run(state, Kind::Original) }
    }

    /// Puts a hook at `pc`, or takes it away. Other threads may run the guest meanwhile. They may still miss it until they
    /// come out of compiled code for the first time.
    pub fn hook(&self, pc: u64, hook: Option<Hook>) {
        assert!(!matches!(hook, Some(Hook::Stop(INTERPRET | ORIGINALLY))), "the engine uses this reason itself");
        self.inner.hook(pc, hook);
    }

    /// Drops all regions with code from this range, because it has changed. Gives their number. For other threads, the rule
    /// is the same as for a hook.
    pub fn invalidate(&self, start: u64, bytes: u64) -> usize {
        self.inner.invalidate(start, bytes, false)
    }

    /// The same if the code may have changed. Regions whose code is still the same stay.
    pub fn check(&self, start: u64, bytes: u64) -> usize {
        self.inner.invalidate(start, bytes, true)
    }

    /// Compiles regions at these pcs on other threads, unless there are some already.
    pub fn precompile(&self, pcs: impl Iterator<Item = u64>, context: Context) {
        self.inner.queue().todo.extend(pcs.map(|pc| (pc, context)));
        self.inner.more.notify_all();
    }

    /// The pcs that regions were compiled for, of those that there are now and in no order. An emulator may keep them to
    /// compile ahead the next time.
    pub fn regions(&self) -> Vec<u64> {
        self.inner.begins()
    }

    /// Waits until everything for [`Self::precompile`] is done.
    pub fn wait(&self) {
        let busy = |q: &mut Queue| !(q.todo.is_empty() && q.busy == 0) && !self.threads.is_empty();
        drop(self.inner.done.wait_while(self.inner.queue(), busy).unwrap());
    }

    /// Drops all regions, and waits until no thread runs any of them.
    pub fn flush(&self) {
        self.inner.flush(None);
    }

    /// What it has done so far.
    pub fn stats(&self) -> Stats {
        let mut s = *self.inner.stats.lock().unwrap();
        s.entered = self.inner.slots.lock().unwrap().iter().map(|s| s.entered.load(Relaxed)).sum();
        let queue = self.inner.queue();
        s.waiting = (queue.todo.len() + queue.busy) as u64;
        s
    }

    /// The first pc of the region that has this machine code, if any. For crash reports, so it never waits.
    pub fn whose(&self, code: usize) -> Option<u64> {
        self.inner.shared.try_lock().ok()?.whose(code)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        {
            let mut queue = self.inner.queue();
            queue.end = true;
            queue.todo.clear();
        }
        self.inner.more.notify_all();
        self.threads.drain(..).for_each(|t| drop(t.join()));
    }
}

impl Inner {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap()
    }

    /// Compiles what is in the queue.
    fn work(&self) {
        if let Some(begin) = self.config.begin {
            unsafe { begin(self.config.fetch.1) };
        }
        let mut queue = self.queue();
        loop {
            queue = self.more.wait_while(queue, |q| q.todo.is_empty() && !q.end).unwrap();
            // Several at once. The next ones are often near this one, and threads that compile neighbors at the same time do
            // not see where the other's region begins: both regions would have the same code in them.
            let n = (queue.todo.len() / (2 * self.config.threads)).clamp(1, 64).min(queue.todo.len());
            let some: Vec<_> = queue.todo.drain(..n).collect();
            queue.busy += n;
            for (pc, context) in some {
                if queue.end {
                    return;
                }
                drop(queue);
                if self.table.get(pc) == Some(0) {
                    self.build(pc, Kind::Usual, Some(context), 0);
                }
                queue = self.queue();
                queue.busy -= 1;
            }
            if queue.todo.is_empty() && queue.busy == 0 {
                self.done.notify_all();
            }
            if queue.end {
                return;
            }
        }
    }

    /// The way into compiled code. Only for a thread that counts as inside.
    fn entry(&self) -> Entry {
        Entry(unsafe { std::mem::transmute::<usize, Enter>(self.entry.load(Acquire)) })
    }

    /// This thread's slot. It stays where it is until the thread ends.
    fn slot(&self) -> &Slot {
        thread_local! {
            static MINE: RefCell<Vec<(u64, Arc<Slot>)>> = const { RefCell::new(vec![]) };
        }
        MINE.with(|mine| {
            let mut mine = mine.borrow_mut();
            let i = mine.iter().position(|s| s.0 == self.id).unwrap_or_else(|| {
                let new = Arc::<Slot>::default();
                let mut all = self.slots.lock().unwrap();
                all.push(new.clone());
                mine.push((self.id, new));
                mine.len() - 1
            });
            unsafe { &*Arc::as_ptr(&mine[i].1) }
        })
    }

    /// Notes that this thread is about to run compiled code. False if it must not now.
    ///
    /// Either [`Self::flush`] sees the note, or this sees that it has closed the door: both sides write first and then read,
    /// in one order that all threads agree on.
    fn enter(&self, slot: &Slot, state: *mut u8) -> bool {
        slot.inside.store(state, SeqCst);
        if self.closed.load(SeqCst) {
            self.leave(slot);
            return false;
        }
        true
    }

    /// Notes that this thread is out of compiled code. If another one waits for that, it may be about to set this state's stop
    /// byte, so this waits until it has.
    fn leave(&self, slot: &Slot) {
        slot.inside.store(std::ptr::null_mut(), SeqCst);
        if self.closed.load(SeqCst) {
            drop(self.shared.lock().unwrap());
        }
    }

    unsafe fn run(&self, state: *mut u8, mut kind: Kind) -> Event {
        let layout = &self.setup.layout;
        let at = |offset: i32| unsafe { *state.offset(offset as isize).cast::<u64>() };
        let slot = self.slot();
        debug_assert!(slot.inside.load(Relaxed).is_null(), "a replacement must not run the engine");
        loop {
            let pc = at(layout.pc);
            // Regions start between instructions, not in a delay slot.
            if at(layout.next) != NO_NEXT {
                return Event::Interpret;
            }
            let mut code = 0;
            if kind == Kind::Usual && self.enter(slot, state) {
                match self.table.get(pc) {
                    Some(0) => self.leave(slot),
                    Some(found) => code = found,
                    None => {
                        self.leave(slot);
                        return Event::Interpret;
                    }
                }
            }
            if code == 0 {
                match unsafe { self.find(slot, state, pc, kind) } {
                    Some(found) => code = found,
                    None => return Event::Interpret,
                }
            }
            slot.entered.store(slot.entered.load(Relaxed) + 1, Relaxed);
            let why = unsafe { self.entry().run_at(code, state, layout) };
            self.leave(slot);
            let was = std::mem::replace(&mut kind, Kind::Usual);
            match why {
                Why::Left(Leave::Stop(INTERPRET)) | Why::Slow(_) => return Event::Interpret,
                Why::Left(Leave::Stop(ORIGINALLY)) => kind = Kind::Original,
                Why::Left(Leave::Call(ORIGINAL)) => {
                    unsafe { *state.offset(layout.pc as isize).cast::<u64>() -= OWN };
                    kind = Kind::Original;
                }
                Why::Left(Leave::Stop(reason)) => return Event::Hook(reason),
                Why::Left(_) => {}
                Why::Deadline if at(layout.cycles) > at(layout.deadline) => return Event::Deadline,
                Why::Deadline => {
                    unsafe { AtomicU8::from_ptr(state.offset(self.stop as isize)) }.store(0, Relaxed);
                    return Event::Stopped;
                }
                Why::Check => kind = Kind::Careful,
                Why::Guard => {
                    let now = at(layout.pc);
                    let outdated = self.outdated(now, &unsafe { self.decoder.context(state) });
                    match now == pc {
                        // The region that begins here may get further.
                        false => {}
                        true if outdated => kind = was,
                        // That was it, and it is for this context. The emulator has to run this instruction.
                        true => return Event::Interpret,
                    }
                }
                Why::Call => unreachable!("no region leaves in a call"),
            }
        }
    }
}
