//! A tiny emulator whose memory works like Cemu-Poyo's: every address is somewhere in one window of host memory, accesses
//! may start anywhere, and the tables lie next to the window, so that several cores can share all of it.

#![allow(dead_code)]

mod interpreter;
#[path = "../../../dragoon-ir/tests/toy/paper.rs"]
mod paper;
pub mod programs;

use dragoon_ir::guest::*;
use dragoon_ir::ir::{Access, Assumption, Leave, Op, Type};
use dragoon_ir::verify::verify;
use dragoon_ir::{Around, Function};
use dragoon_ppc::{FLOATS, INTERPRET, Liveness, NONE, Offsets, PS0, PS1, field, guest, lift_with};
use dragoon_runtime::*;
use dragoon_testing::{Linking, Mode, Totals};
use std::collections::{HashMap, HashSet};
use std::mem::offset_of;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::*};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// Returning here ends a run.
pub const HALT: u64 = 0xffff_fff0;
pub const PAGE: u8 = 12;
const LINE: u8 = 6;
/// What protects a page: it has compiled code, or it is the last one.
const CODE: u8 = 1;
const LAST: u8 = 2;

/// One core.
#[repr(C, align(64))]
pub struct State {
    pub gpr: [u32; 32],
    pub fpr: [[u64; 2]; 32],
    pub cr: [u64; 8],
    pub lr: u32,
    pub ctr: u32,
    pub ca: u32,
    pub gqr: [u32; 8],
    /// The address that is reserved, and what was there.
    pub reserve: u32,
    pub reserved: u32,
    /// Changes with every instruction the decoder does not know.
    pub odd: u32,
    pub cycles: u64,
    pub deadline: u64,
    pub pc: u64,
    next: u64,
    window: *mut u8,
    /// Shared, too.
    links: *mut u64,
    /// Compiled code's own.
    pub calls: u64,
    _limit: [u8; 7],
    pub stop: AtomicU8,
    plan: Plan,
    /// Pages with compiled code that a store has changed.
    changed: Vec<u32>,
    /// How long stores to protected memory without code take.
    pub device: Duration,
}

// The window is shared, and only changed as an emulator would.
unsafe impl Send for State {}
unsafe impl Sync for State {}

const OFFSETS: Offsets = Offsets {
    gpr: offset_of!(State, gpr) as u32,
    fpr: offset_of!(State, fpr) as u32,
    cr: offset_of!(State, cr) as u32,
    lr: offset_of!(State, lr) as u32,
    ctr: offset_of!(State, ctr) as u32,
    ca: offset_of!(State, ca) as u32,
    gqr: offset_of!(State, gqr) as u32,
    reserve: offset_of!(State, reserve) as u32,
    reserved: offset_of!(State, reserved) as u32,
};

/// Where things are in host memory: before the window the links, behind it a spare page and the tables.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// log2 of the window's size.
    pub bits: u8,
    /// Where the addresses with links start. There is one link for every instruction in the window.
    pub start: u32,
}

impl Plan {
    fn links(self) -> Direct {
        let table = offset_of!(State, links) as i32;
        Direct { table, start: self.start.into(), count: 1 << (self.bits - 2), shift: 2, twice: false }
    }

    /// Bytes before the window.
    fn before(self) -> usize {
        self.links().count as usize * 8
    }

    fn protect(self) -> ByteMap {
        ByteMap { base: Base::Memory, offset: (1 << self.bits) + 4096, shift: PAGE, beyond: 0 }
    }

    fn dirty(self) -> ByteMap {
        ByteMap { offset: self.protect().offset + (1 << (self.bits - PAGE)) + 64, shift: LINE, ..self.protect() }
    }

    pub fn guest(self) -> Guest {
        let memory = Space {
            name: "memory".into(),
            addr: Type::I32,
            check_mask: 0,
            check_value: 0,
            offset_mask: (1 << self.bits) - 1,
            storage: Storage::Bytes,
            unaligned: true,
            margin: false,
            guarded: false,
            dirty: Some(self.dirty()),
            protect: Some(self.protect()),
        };
        guest(OFFSETS, memory)
    }

    pub fn layout(self) -> Layout {
        Layout {
            cycles: offset_of!(State, cycles) as i32,
            deadline: offset_of!(State, deadline) as i32,
            pc: offset_of!(State, pc) as i32,
            next: offset_of!(State, next) as i32,
            bases: vec![offset_of!(State, window) as i32],
            stop: Some(offset_of!(State, stop) as i32),
            links: Some(Links::Direct(self.links())),
            patch: false,
            counts: true,
            calls: None,
        }
    }
}

/// For exits, which only need the state's part of it.
static LAYOUT: LazyLock<Layout> = LazyLock::new(|| Plan { bits: 16, start: 0 }.layout());

impl State {
    /// Uses another table of links.
    pub fn use_links(&mut self, links: *mut u64) {
        self.links = links;
    }

    /// Pages with compiled code that stores have changed since the last time. They are no longer protected.
    pub fn changed(&mut self) -> Vec<u32> {
        let changed = std::mem::take(&mut self.changed);
        for page in &changed {
            let last = *page == (1 << (self.plan.bits - PAGE)) - 1;
            self.entry(self.plan.protect(), (*page as usize) << PAGE).store(if last { LAST } else { 0 }, SeqCst);
        }
        changed
    }

    /// An instruction, for a compiler. From here on, stores to its page have to tell.
    pub fn code(&self, pc: u32) -> u32 {
        self.entry(self.plan.protect(), self.at(pc)).store(CODE, SeqCst);
        self.load(pc, 4) as u32
    }

    fn at(&self, addr: u32) -> usize {
        (addr & ((1 << self.plan.bits) - 1)) as usize
    }

    fn entry(&self, map: ByteMap, at: usize) -> &AtomicU8 {
        unsafe { AtomicU8::from_ptr(self.window.offset(map.offset as isize).add(at >> map.shift)) }
    }

    fn link(&self, pc: u32) -> Option<&AtomicU64> {
        let i = self.plan.links().index(pc.into())?;
        Some(unsafe { AtomicU64::from_ptr(self.links.add(i)) })
    }

    pub fn load(&self, addr: u32, bytes: usize) -> u64 {
        let at = self.at(addr);
        (at..at + bytes).fold(0, |x, i| x << 8 | u64::from(unsafe { *self.window.add(i) }))
    }

    pub fn store(&mut self, addr: u32, bytes: usize, value: u64) {
        let at = self.at(addr);
        for i in 0..bytes {
            unsafe { *self.window.add(at + i) = (value >> (8 * (bytes - 1 - i))) as u8 };
        }
        for at in [at, at + bytes - 1] {
            self.entry(self.plan.dirty(), at).store(1, Relaxed);
            if self.entry(self.plan.protect(), at).load(Relaxed) == CODE {
                self.changed.push((at >> PAGE) as u32);
            }
        }
    }

    /// The byte so many bytes behind an address, even if that is behind the window's end.
    fn load_near(&self, (addr, more): (u32, usize)) -> u8 {
        self.load(addr, more + 1) as u8
    }

    fn store_near(&mut self, (addr, more): (u32, usize), byte: u8) {
        let before = self.load(addr, more + 1) & !0xff;
        self.store(addr, more + 1, before | u64::from(byte));
    }

    /// Whether the next instruction is a reserved store.
    fn reserves(&self) -> bool {
        self.load(self.pc as u32, 4) & 0xfc00_07ff == 31 << 26 | 150 << 1 | 1
    }

    /// Runs with the interpreter until the deadline passes or the pc is [`HALT`].
    pub fn interpret(&mut self) {
        while self.pc != HALT && !self.step() {}
    }
}

unsafe extern "C" fn slow_load(_: *mut u8, _: *const Exit, _: u64) -> Loaded {
    unreachable!("no load can miss the window")
}

/// Leaves if the store changes code. The interpreter then does it, and the regions go.
unsafe extern "C" fn slow_store(state: *mut u8, exit: *const Exit, addr: u64, value: u64) -> u64 {
    let (s, exit) = unsafe { (&mut *state.cast::<State>(), &*exit) };
    unsafe { exit.apply(state, &LAYOUT) };
    let Why::Slow(Access { bytes, big, .. }) = exit.why else { unreachable!() };
    let at = s.at(addr as u32);
    if [at, at + usize::from(bytes) - 1].iter().any(|&at| s.entry(s.plan.protect(), at).load(Relaxed) == CODE) {
        return 1;
    }
    let value = if big { value } else { value.swap_bytes() >> (64 - 8 * u32::from(bytes)) };
    s.store(addr as u32, bytes.into(), value);
    let start = Instant::now();
    while start.elapsed() < s.device {
        std::hint::spin_loop();
    }
    unsafe { exit.resume(state, &LAYOUT) };
    0
}

unsafe extern "C" fn reciprocal(_: *mut u8, _: *const Exit, x: u64, _: u64, _: u64, _: u64) -> u64 {
    interpreter::reciprocal(x)
}

unsafe extern "C" fn root(_: *mut u8, _: *const Exit, x: u64, _: u64, _: u64, _: u64) -> u64 {
    interpreter::root(x)
}

struct Compiled {
    region: Region,
    pages: Vec<u32>,
}

/// The emulator's functions.
pub fn handlers() -> Handlers {
    Handlers { load: slow_load, store: slow_store, helpers: vec![reciprocal, root] }
}

/// The compiled code of one window.
pub struct Jit {
    guest: Guest,
    mode: Mode,
    compiler: Box<dyn Backend>,
    memory: Memory,
    entry: Entry,
    /// By pc, and whether they had to do without merged checks.
    /// Each region is here for every pc where it can be entered, unless there was one already.
    regions: HashMap<(u32, bool), Arc<Compiled>>,
    /// Regions that are no longer valid. Another core may still be in them, so they stay where they are.
    old: Vec<Arc<Compiled>>,
    /// The code that may be compiled.
    code: std::ops::Range<u32>,
    pub totals: Totals,
    /// Whether several cores use this at the same time.
    pub several: bool,
    linker: Linker,
    /// Pages that were not protected a moment ago. A core may have looked at their entries before that, and store later.
    /// So their code must not be read until every core has been out of compiled code. Whoever saw to that clears this.
    pub fresh: HashSet<u32>,
    /// Stores that changed compiled code, and stops that were asked for.
    pub changed: u64,
    pub stopped: u64,
    /// How often a quantization register had another format than expected, by the pc where it happened.
    pub formats: HashMap<u32, u32>,
    /// Dead-register omission level.
    pub liveness: Liveness,
}

// Regions only have plain data and code.
unsafe impl Send for Jit {}

/// Some of the code is on a page that was not protected before. See [`Jit::fresh`].
#[derive(Debug)]
pub struct NotYet;

/// What the emulator has to do after a region came back.
pub enum Next {
    /// Look the pc up again.
    Enter,
    /// The same, but in a region without merged checks.
    Careful,
    /// The same, but with new code. See [`Jit::reformat`].
    Reformat,
    /// Interpret one instruction.
    Step,
    /// The deadline has passed.
    Stop,
}

impl Jit {
    pub fn new(mode: Mode, plan: Plan, code: std::ops::Range<u32>) -> Self {
        assert!(!mode.guard, "every address is plain memory here");
        let mode = mode.possible();
        let (guest, mut memory) = (plan.guest(), Memory::new(64 << 20));
        let calls = (mode.link == Linking::Calls).then_some(offset_of!(State, calls) as i32);
        let layout = Layout { patch: mode.link >= Linking::Patch, calls, ..plan.layout() };
        let mut compiler = mode.how.compiler(Setup { guest: guest.clone(), layout, handlers: handlers() });
        Self {
            guest,
            mode,
            entry: compiler.entry(&mut memory),
            compiler,
            memory,
            regions: HashMap::new(),
            linker: Linker::default(),
            old: vec![],
            code,
            totals: Totals::default(),
            changed: 0,
            stopped: 0,
            several: false,
            fresh: HashSet::new(),
            formats: HashMap::new(),
            liveness: Liveness::Exact,
        }
    }

    /// Moves the code compiled from now on.
    pub fn shift(&mut self, bytes: usize) {
        self.memory.add(&vec![0xcc; bytes]);
    }

    #[cold]
    fn compile(&mut self, s: &State, pc: u32, careful: bool) -> Result<Compiled, NotYet> {
        let start = Instant::now();
        let pages = std::cell::RefCell::new(vec![]);
        let first = pc;
        let fresh = std::cell::RefCell::new(std::mem::take(&mut self.fresh));
        let fetch = |pc: u32| {
            // A region ends where another one starts, or most code would be compiled several times.
            if !self.code.contains(&pc) || pc != first && self.regions.contains_key(&(pc, careful)) {
                return None;
            }
            // From here on, stores have to tell. Only then is it safe to look at the code.
            let (at, mut pages) = (s.at(pc), pages.borrow_mut());
            let page = (at >> PAGE) as u32;
            if s.entry(s.plan.protect(), at).swap(CODE, SeqCst) != CODE && self.several {
                fresh.borrow_mut().insert(page);
            }
            if !pages.contains(&page) {
                pages.push(page);
            }
            let w = s.load(pc, 4) as u32;
            Some(w)
        };
        // Where the formats change again and again, every one of these instructions is left to the interpreter.
        let formats = (self.formats.get(&pc) < Some(&3)).then_some(s.gqr);
        let mut f = lift_with(&self.guest, &fetch, &Around::NONE, formats, pc, self.mode.shape, self.liveness);
        let guest = &self.guest;
        let valid = |f: &Function| verify(guest, f).unwrap_or_else(|e| panic!("{e}\n{}", f.display(guest)));
        valid(&f);
        self.fresh = fresh.into_inner();
        if pages.borrow().iter().any(|p| self.fresh.contains(p)) {
            return Err(NotYet);
        }
        if self.mode.merge && !careful {
            dragoon_ir::checks::merge(&self.guest, &mut f, &|_| false);
            valid(&f);
            if let Some(least) = self.mode.polls {
                dragoon_ir::polls::merge(&mut f, least);
                valid(&f);
            }
        }
        let lift = start.elapsed();
        let region = self.compiler.compile(&f, &mut self.memory);
        self.totals.region(&f, lift, region.cost);
        dragoon_testing::dump(&self.guest, &f, &region);
        // This emulator never turns floating point off.
        let written = f.maps.iter().flatten().map(|w| w.0);
        let read = f.insts.iter().filter_map(|i| if let Op::Get(r) = i.op { Some(r) } else { None });
        let floats = written.chain(read).any(|r| (PS0..PS1 + 32).contains(&r.0));
        assert!(!floats || !region.assumptions.is_empty());
        assert!(region.assumptions.iter().all(|a| matches!(a, Assumption { key: FLOATS, value: 1, .. })));
        Ok(Compiled { region, pages: pages.into_inner() })
    }

    /// The region at the state's pc, and the way into it, if there may be one.
    pub fn find(&mut self, s: &State, careful: bool) -> Result<Option<(Entry, usize)>, NotYet> {
        let pc = s.pc as u32;
        if u64::from(pc) != s.pc || !self.code.contains(&pc) {
            return Ok(None);
        }
        let careful = careful && self.mode.merge;
        if !self.regions.contains_key(&(pc, careful)) {
            let new = self.compile(s, pc, careful)?;
            unsafe { self.linker.add(&new.region) };
            let new = Arc::new(new);
            for (pc, code) in new.region.entries.iter().map(|e| (e.0 as u32, e.1)) {
                if self.regions.contains_key(&(pc, careful)) {
                    continue;
                }
                self.regions.insert((pc, careful), new.clone());
                if self.mode.link != Linking::Never && !careful {
                    self.link(s, pc, Some(code));
                }
            }
        }
        self.totals.entered += 1;
        Ok(self.regions[&(pc, careful)].region.at(pc.into()).map(|code| (self.entry, code)))
    }

    /// Runs a region.
    ///
    /// # Safety
    /// It must come from [`Self::find`] for this state, and its `Jit` must still exist.
    pub unsafe fn enter(s: &mut State, (entry, code): (Entry, usize)) -> Next {
        match unsafe { entry.run_at(code, (&raw mut *s).cast(), &LAYOUT) } {
            Why::Deadline if s.cycles > s.deadline => Next::Stop,
            // It was asked to stop.
            Why::Deadline => Next::Enter,
            Why::Left(Leave::Stop(INTERPRET)) | Why::Slow(_) => Next::Step,
            Why::Left(_) => Next::Enter,
            Why::Check | Why::Fault => Next::Careful,
            // Reserved stores leave like this if they are misaligned or go to a page with code.
            Why::Guard if s.reserves() => Next::Step,
            Why::Guard => Next::Reformat,
            Why::Call => unreachable!(),
        }
    }

    /// Forgets the region at the state's pc, whose first instruction found a format that it was not compiled for.
    pub fn reformat(&mut self, s: &State) {
        let pc = s.pc as u32;
        *self.formats.entry(pc).or_default() += 1;
        let gone = [false, true].iter().filter_map(|&careful| self.regions.remove_entry(&(pc, careful))).collect();
        self.unlink(s, gone);
    }

    /// Forgets the regions with code in the pages that a store has changed.
    pub fn forget(&mut self, s: &mut State) {
        for page in s.changed() {
            self.changed += 1;
            let gone: Vec<_> = self.regions.extract_if(|_, c| c.pages.contains(&page)).collect();
            self.unlink(s, gone);
        }
    }

    /// Forgets all regions, which other cores may be running at this moment. Only good if no code has changed.
    pub fn evict(&mut self, s: &State) {
        let gone = self.regions.drain().collect();
        self.unlink(s, gone);
    }

    fn unlink(&mut self, s: &State, gone: Vec<((u32, bool), Arc<Compiled>)>) {
        for ((pc, careful), c) in gone {
            if !careful {
                self.link(s, pc, None);
            }
            unsafe { c.region.retire() };
            self.old.push(c);
        }
    }

    /// Makes other regions go to `code` for `pc`, or leave.
    fn link(&mut self, s: &State, pc: u32, code: Option<usize>) {
        if let Some(link) = s.link(pc) {
            link.store(code.unwrap_or(0) as u64, Release);
        }
        unsafe { self.linker.link(pc.into(), code) };
    }

    /// Runs until the deadline passes or the pc is [`HALT`].
    pub fn run(&mut self, s: &mut State) {
        let mut careful = false;
        while s.pc != HALT {
            if let Ok(Some(region)) = self.find(s, careful) {
                careful = false;
                match unsafe { Self::enter(s, region) } {
                    Next::Enter => {
                        self.stopped += u64::from(s.stop.swap(0, Relaxed));
                        continue;
                    }
                    Next::Careful => {
                        self.totals.failed += 1;
                        careful = true;
                        continue;
                    }
                    Next::Reformat => {
                        self.reformat(s);
                        continue;
                    }
                    Next::Step => {}
                    Next::Stop => return,
                }
            }
            careful = false;
            self.totals.stepped += 1;
            let due = s.step();
            self.forget(s);
            if due {
                return;
            }
        }
    }
}

/// Memory for one or more cores.
pub struct Window {
    plan: Plan,
    all: Vec<u64>,
}

impl Window {
    pub fn new(plan: Plan) -> Self {
        let bytes = plan.before() + plan.dirty().offset as usize + (1 << (plan.bits - LINE)) + 64;
        let mut w = Self { plan, all: vec![0; bytes / 8] };
        w.reset();
        w
    }

    fn base(&mut self) -> *mut u8 {
        unsafe { self.all.as_mut_ptr().cast::<u8>().add(self.plan.before()) }
    }

    /// The window and the bytes behind it that an access can reach.
    pub fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.base(), (1 << self.plan.bits) + 8) }
    }

    fn table(&mut self, map: ByteMap) -> &mut [u8] {
        let entries = (1 << (self.plan.bits - map.shift)) + 1;
        unsafe { std::slice::from_raw_parts_mut(self.base().offset(map.offset as isize), entries) }
    }

    /// Forgets everything about compiled code.
    pub fn reset(&mut self) {
        self.all[..self.plan.links().count as usize].fill(0);
        let protect = self.table(self.plan.protect());
        protect.fill(0);
        protect[protect.len() - 2] = LAST;
    }

    /// Becomes the same as `other`, but without compiled code.
    pub fn copy(&mut self, other: &mut Self) {
        self.bytes().copy_from_slice(other.bytes());
        let map = self.plan.dirty();
        self.table(map).copy_from_slice(other.table(map));
        self.reset();
    }

    /// A core that uses this memory. The window must outlive it.
    pub fn core(&mut self) -> Box<State> {
        Box::new(State {
            gpr: [0; 32],
            fpr: [[0; 2]; 32],
            cr: [0; 8],
            lr: HALT as u32,
            ctr: 0,
            ca: 0,
            gqr: [0; 8],
            reserve: NONE,
            reserved: 0,
            odd: 0,
            cycles: 0,
            deadline: i64::MAX as u64,
            pc: 0,
            next: NO_NEXT,
            window: self.base(),
            links: self.all.as_mut_ptr(),
            _limit: [0; 7],
            stop: AtomicU8::new(0),
            plan: self.plan,
            changed: vec![],
            calls: 0,
            device: Duration::ZERO,
        })
    }

    /// Panics if a store is missing here that `other` has.
    pub fn compare(&mut self, other: &mut Self, what: &dyn std::fmt::Display) {
        let at = self.bytes().iter().zip(other.bytes().iter()).position(|(a, b)| a != b);
        assert!(at.is_none(), "{what}: memory differs at {at:x?}");
        // Merged checks may mark a little more.
        let map = self.plan.dirty();
        let marked = self.table(map).iter().zip(other.table(map).iter()).all(|(a, b)| a >= b);
        assert!(marked, "{what}: a store did not mark its line");
    }
}

impl State {
    /// Becomes the same as `other`, but in its own window.
    pub fn copy(&mut self, other: &Self) {
        (self.gpr, self.fpr, self.cr) = (other.gpr, other.fpr, other.cr);
        (self.lr, self.ctr, self.ca, self.odd) = (other.lr, other.ctr, other.ca, other.odd);
        (self.cycles, self.deadline, self.pc) = (other.cycles, other.deadline, other.pc);
        (self.gqr, self.reserve, self.reserved) = (other.gqr, other.reserve, other.reserved);
        self.changed.clear();
    }

    /// Panics if the two differ.
    pub fn compare(&self, other: &Self, what: &dyn std::fmt::Display) {
        for i in 0..32 {
            let (a, b) = (self.gpr[i], other.gpr[i]);
            assert!(a == b, "{what}: r{i} is {a:#x} and {b:#x}");
        }
        for i in 0..32 {
            let (a, b) = (self.fpr[i], other.fpr[i]);
            assert!(a == b, "{what}: f{i} is {a:x?} and {b:x?}");
        }
        for i in 0..8 {
            let (a, b) = (field(self.cr[i]), field(other.cr[i]));
            assert!(a == b, "{what}: cr{i} is {a:04b} and {b:04b}");
        }
        let rest = |s: &Self| (s.pc, s.next, s.lr, s.ctr, s.ca, s.odd, s.cycles, s.deadline);
        assert!(rest(self) == rest(other), "{what}: {:x?} and {:x?}", rest(self), rest(other));
        let rest = |s: &Self| (s.gqr, s.reserve, s.reserved);
        assert!(rest(self) == rest(other), "{what}: {:x?} and {:x?}", rest(self), rest(other));
    }
}
