//! Step 4's backend: Dragoon IR to machine code through Cranelift.
//!
//! A compiled region is a function of the emulator's state structure. It either jumps to the region that comes next, if
//! the emulator's [`Links`] have it, or returns the [`Exit`] it left through. Exits are plain data, so compiled code writes
//! back only what a table cannot know: the registers, the cycle counter and a computed pc.

// Generated code is called through raw pointers.
#![allow(unsafe_code)]

mod lower;
mod memory;

use cranelift_codegen::isa::OwnedTargetIsa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{Context, control::ControlPlane};
use cranelift_frontend::FunctionBuilderContext;
use dragoon_ir::ir::{Access, Assumption, Op, Pc, Term};
use dragoon_ir::{Function, Guest};
pub use memory::Memory;
use std::time::{Duration, Instant};

/// Where the emulator keeps things, as byte offsets from its state structure. Guest registers and the dirty and
/// protection tables have theirs in [`Guest`].
#[derive(Clone, Debug)]
pub struct Layout {
    /// The cycle counter, 64 bits.
    pub cycles: i32,
    /// The deadline, 64 bits.
    pub deadline: i32,
    /// The guest pc, 64 bits. Compiled code writes it only if it had to be computed.
    pub pc: i32,
    /// Where the guest goes after `pc`, 64 bits, or [`NO_NEXT`]. Written like the pc.
    pub next: i32,
    /// For each memory space, a pointer to its bytes.
    pub bases: Vec<i32>,
    /// How regions find each other, if they may.
    pub links: Option<Links>,
}

/// A table of [`Link`]s that regions look the next pc up in. A pc has one place: `(pc >> shift) % 2^bits`.
///
/// The emulator fills it. Whatever is in it may run at any time, so an entry must go before its region stops being valid:
/// when its code changes or one of its assumptions no longer holds.
#[derive(Clone, Copy, Debug)]
pub struct Links {
    /// Offset in the state structure of a pointer to the table.
    pub table: i32,
    /// The number of entries, as a power of two.
    pub bits: u8,
    /// Low pc bits that are always zero.
    pub shift: u8,
}

impl Links {
    /// Where `pc` belongs.
    pub fn index(&self, pc: u64) -> usize {
        (pc >> self.shift) as usize & ((1 << self.bits) - 1)
    }
}

/// An entry of the table. A `pc` that never occurs marks it empty.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Link {
    /// The guest pc.
    pub pc: u64,
    /// [`Region::address`].
    pub code: usize,
}

/// In [`Layout::next`]: the guest simply continues after the instruction at the pc.
pub const NO_NEXT: u64 = u64::MAX;

/// What a slow load gives back to compiled code.
#[repr(C)]
#[derive(Debug)]
pub struct Loaded {
    /// The raw value, zero-extended.
    pub value: u64,
    /// Nonzero to leave the region.
    pub leave: u64,
}

/// The emulator's functions. Each gets its state structure and the exit. It must call [`Exit::apply`] first, which makes
/// the state exact, and may then do what `docs/ir.md` allows. Unless it leaves the region, it must call [`Exit::resume`]
/// last.
#[derive(Clone, Debug)]
pub struct Handlers {
    /// A load that missed the fast path: `(state, exit, address)`.
    pub load: unsafe extern "C" fn(*mut u8, *const Exit, u64) -> Loaded,
    /// A store that missed the fast path: `(state, exit, address, value)`. Nonzero to leave the region.
    pub store: unsafe extern "C" fn(*mut u8, *const Exit, u64, u64) -> u64,
    /// The guest's helpers, in order: `(state, exit, arguments)`.
    pub helpers: Vec<unsafe extern "C" fn(*mut u8, *const Exit, u64, u64, u64, u64) -> u64>,
}

/// Why compiled code may leave at a point.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// The region ended.
    Left(dragoon_ir::ir::Leave),
    /// The deadline has passed.
    Deadline,
    /// A guard failed.
    Guard,
    /// A memory access took the slow path.
    Slow(Access),
    /// A helper call. The region never leaves here.
    Call,
}

/// An entry of a region's exit table.
#[derive(Clone, Debug)]
pub struct Exit {
    /// The reason.
    pub why: Why,
    /// The pc, unless compiled code wrote it.
    pub pc: Option<u64>,
    /// What follows the pc, unless compiled code wrote it.
    pub next: Option<u64>,
    /// Cycles not yet in the counter.
    pub cycles: u32,
}

impl Exit {
    /// Completes the state after compiled code has written the registers and the counter.
    ///
    /// # Safety
    /// `state` must be the structure `layout` describes.
    pub unsafe fn apply(&self, state: *mut u8, layout: &Layout) {
        let at = |offset: i32| unsafe { &mut *state.offset(offset as isize).cast::<u64>() };
        if let Some(pc) = self.pc {
            *at(layout.pc) = pc;
        }
        if let Some(next) = self.next {
            *at(layout.next) = next;
        }
        *at(layout.cycles) += u64::from(self.cycles);
    }

    /// Takes back the cycles that compiled code will add itself.
    ///
    /// # Safety
    /// As for [`Self::apply`].
    pub unsafe fn resume(&self, state: *mut u8, layout: &Layout) {
        unsafe { *state.offset(layout.cycles as isize).cast::<u64>() -= u64::from(self.cycles) };
    }
}

/// How to use Cranelift.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tuning {
    /// Run Cranelift's optimizer (`opt_level=speed`).
    pub optimize: bool,
    /// Use the thorough register allocator (`backtracking`) instead of the fast one.
    pub thorough_registers: bool,
}

/// What one compile cost and produced.
#[derive(Clone, Copy, Default, Debug)]
pub struct Cost {
    /// Lowering Dragoon IR to Cranelift IR.
    pub lower: Duration,
    /// Everything inside Cranelift.
    pub codegen: Duration,
    /// Cranelift instructions.
    pub clif: usize,
    /// Machine code size.
    pub bytes: usize,
}

/// A compiled region.
#[derive(Debug)]
pub struct Region {
    code: usize,
    /// The exit table. Compiled code points into it.
    exits: Box<[Exit]>,
    /// What must hold whenever the region is entered.
    pub assumptions: Vec<Assumption>,
    /// What it cost.
    pub cost: Cost,
}

/// The way into compiled code. Regions use a calling convention that lets them jump to each other, which Rust has not.
#[derive(Clone, Copy, Debug)]
pub struct Entry(unsafe extern "C" fn(*mut u8, usize) -> usize);

impl Entry {
    /// Runs a region, and those it links to. The state is exact afterwards. Gives the exit taken, which may belong to
    /// another region.
    ///
    /// # Safety
    /// `state` must be the structure the region was compiled for, with its pc at the region's entry. The [`Memory`] of
    /// the regions must still exist, and the exit is gone when its region is.
    pub unsafe fn run<'a>(self, region: &'a Region, state: *mut u8, layout: &Layout) -> &'a Exit {
        let at = unsafe { (self.0)(state, region.code) };
        // A slow path has already applied its exit, and may have changed the state since.
        let exit = unsafe { &*((at & !1) as *const Exit) };
        if at & 1 == 0 {
            unsafe { exit.apply(state, layout) };
        }
        exit
    }
}

/// A compiler for one guest. Reuse it: it keeps its working memory.
pub struct Compiler {
    isa: OwnedTargetIsa,
    ctx: Context,
    frontend: FunctionBuilderContext,
}

impl Compiler {
    /// A compiler for this machine.
    pub fn new(tuning: Tuning) -> Self {
        let mut flags = settings::builder();
        let mut set = |k, v| flags.set(k, v).unwrap();
        set("opt_level", if tuning.optimize { "speed" } else { "none" });
        set("regalloc_algorithm", if tuning.thorough_registers { "backtracking" } else { "single_pass" });
        set("enable_verifier", if cfg!(debug_assertions) { "true" } else { "false" });
        set("enable_probestack", "false");
        set("unwind_info", "false");
        // Cranelift's tail calls rely on them.
        set("preserve_frame_pointers", "true");
        let isa = cranelift_native::builder().unwrap().finish(settings::Flags::new(flags)).unwrap();
        Self { isa, ctx: Context::new(), frontend: FunctionBuilderContext::new() }
    }

    /// Compiles `f` into `memory`.
    pub fn compile(
        &mut self,
        g: &Guest,
        f: &Function,
        layout: &Layout,
        handlers: &Handlers,
        memory: &mut Memory,
    ) -> Region {
        let start = Instant::now();
        let exits = exit_table(f);
        self.ctx.clear();
        lower::lower(&mut self.ctx.func, &mut self.frontend, &*self.isa, g, f, layout, handlers, &exits);
        let clif = self.ctx.func.dfg.num_insts();
        let lowered = Instant::now();
        let (at, bytes) = self.assemble(memory);
        let cost = Cost { lower: lowered - start, codegen: lowered.elapsed(), clif, bytes };
        Region { code: at as usize, exits, assumptions: f.assumptions.clone(), cost }
    }

    /// Compiles the way in. One serves every region.
    pub fn entry(&mut self, memory: &mut Memory) -> Entry {
        self.ctx.clear();
        lower::entry(&mut self.ctx.func, &mut self.frontend, &*self.isa);
        let (at, _) = self.assemble(memory);
        // The signature is the one `lower::entry` declares.
        Entry(unsafe { std::mem::transmute::<*const u8, unsafe extern "C" fn(*mut u8, usize) -> usize>(at) })
    }

    /// Machine code for the function in the context: where it is, and its size.
    fn assemble(&mut self, memory: &mut Memory) -> (*const u8, usize) {
        let code = match self.ctx.compile(&*self.isa, &mut ControlPlane::default()) {
            Ok(code) => code,
            Err(e) => panic!("{:?}\n{}", e.inner, e.func.display()),
        };
        assert!(code.buffer.relocs().is_empty(), "compiled code must not need relocations");
        (memory.add(code.code_buffer()), code.code_buffer().len())
    }

    /// The Cranelift IR of the last region compiled.
    pub fn clif(&self) -> String {
        self.ctx.func.display().to_string()
    }
}

impl Region {
    /// The exit table.
    pub fn exits(&self) -> &[Exit] {
        &self.exits
    }

    /// Where the code starts, for [`Link`]s and profilers.
    pub fn address(&self) -> usize {
        self.code
    }
}

fn exit_table(f: &Function) -> Box<[Exit]> {
    let fixed = |pc| match pc {
        Pc::Const(pc) => Some(pc),
        Pc::Value(_) => None,
    };
    let exit = |s: &dragoon_ir::ir::Snapshot| Exit {
        why: Why::Deadline,
        pc: fixed(s.pc),
        next: s.next.map_or(Some(NO_NEXT), fixed),
        cycles: s.cycles,
    };
    let mut exits: Box<[Exit]> = f.snaps.iter().map(exit).collect();
    for b in &f.blocks {
        for &v in &b.insts {
            let op = f.inst(v).op;
            if let Some(s) = op.exit() {
                exits[s.0 as usize].why = match op {
                    Op::Load { acc, .. } | Op::Store { acc, .. } => Why::Slow(acc),
                    Op::Guard { .. } => Why::Guard,
                    Op::Call { .. } => Why::Call,
                    _ => Why::Deadline,
                };
            }
        }
        if let Term::Leave(how, s) = b.term {
            exits[s.0 as usize].why = Why::Left(how);
        }
    }
    exits
}
