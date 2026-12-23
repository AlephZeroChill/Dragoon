//! Step 4's backend: Dragoon IR to machine code through Cranelift.
//!
//! A compiled region is a function of the emulator's state structure. It either jumps to the region that comes next, if
//! the emulator's [`Links`] have it, or returns the [`Exit`] it left through. Exits are plain data, so compiled code writes
//! back only what a table cannot know: the registers, the cycle counter and a computed pc.

// Generated code is called through raw pointers.
#![allow(unsafe_code)]

mod lower;

use cranelift_codegen::isa::OwnedTargetIsa;
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{Context, control::ControlPlane};
use cranelift_frontend::FunctionBuilderContext;
use dragoon_ir::Function;
use dragoon_ir::ir::{Op, Pc, Term};
use dragoon_runtime::{Backend, Cost, Entry, Exit, Memory, NO_NEXT, Region, Setup, Why};
use std::time::Instant;

/// How to use Cranelift.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tuning {
    /// Run Cranelift's optimizer (`opt_level=speed`).
    pub optimize: bool,
    /// Use the thorough register allocator (`backtracking`) instead of the fast one.
    pub thorough_registers: bool,
}

/// Compiles through Cranelift.
pub struct Compiler {
    setup: Setup,
    isa: OwnedTargetIsa,
    ctx: Context,
    frontend: FunctionBuilderContext,
}

impl Compiler {
    /// A compiler for this machine.
    pub fn new(setup: Setup, tuning: Tuning) -> Self {
        assert!(setup.guest.spaces.iter().all(|s| !s.guarded), "this backend does not support guarded memory");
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
        Self { setup, isa, ctx: Context::new(), frontend: FunctionBuilderContext::new() }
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

impl Backend for Compiler {
    fn entry(&mut self, memory: &mut Memory) -> Entry {
        self.ctx.clear();
        lower::entry(&mut self.ctx.func, &mut self.frontend, &*self.isa);
        let (at, _) = self.assemble(memory);
        // The signature is the one `lower::entry` declares, but for the last argument, which compiled code ignores.
        Entry(unsafe { std::mem::transmute::<*const u8, unsafe extern "C" fn(*mut u8, usize, *mut _) -> usize>(at) })
    }

    fn compile(&mut self, f: &Function, memory: &mut Memory) -> Region {
        let start = Instant::now();
        let exits = exit_table(f);
        self.ctx.clear();
        lower::lower(&mut self.ctx.func, &mut self.frontend, &*self.isa, f, &self.setup, &exits);
        let insts = self.ctx.func.dfg.num_insts();
        let lowered = Instant::now();
        let (at, bytes) = self.assemble(memory);
        let cost = Cost {
            lower: lowered - start,
            codegen: lowered.elapsed(),
            insts,
            bytes,
            tables: size_of_val(&*exits),
            ..Cost::default()
        };
        Region {
            address: at as usize,
            entries: vec![(f.entry, at as usize)],
            assumptions: f.assumptions.clone(),
            cost,
            jumps: vec![],
            landings: vec![],
            tables: Box::new(exits),
        }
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
                    Op::Guard { .. } | Op::Cas { .. } => Why::Guard,
                    Op::Check { .. } | Op::CheckCycles { .. } => Why::Check,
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
