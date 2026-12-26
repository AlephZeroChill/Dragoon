//! Step 5's backend: Dragoon IR to x86-64 machine code, with registers from `regalloc2`.
//!
//! Its regions are not functions. They share fixed registers for the state structure, the first memory space and the cycle
//! counter, need no code to begin, and jump straight to each other. Whatever makes a region stop, or needs the emulator's
//! help, is described in a table instead of compiled: see `exits`.
//!
//! It needs a processor of level x86-64-v3, which has AVX2, BMI, FMA, LZCNT and MOVBE.

// Generated code is called through raw pointers.
#![allow(unsafe_code)]

mod asm;
mod emit;
mod exits;
mod lower;
mod shuffle;

use dragoon_ir::guest::{Base, Space};
use dragoon_ir::{Function, Type};
use dragoon_runtime::{Backend, Cost, Entry, Jump, Memory, Region, Setup};
use exits::Tables;
use regalloc2::{Algorithm, MachineEnv, PReg, PRegSet, RegClass, RegallocOptions};
use std::sync::Arc;
use std::time::Instant;

/// How to compile.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tuning {
    /// Use the thorough register allocator instead of the fast one.
    pub thorough_registers: bool,
}

/// Shorter ways to the emulator for stores that miss the fast path. None of this is needed.
#[derive(Clone, Copy, Default, Debug)]
pub struct Quick {
    /// The first argument of [`Self::store`].
    pub user: usize,
    /// Replaces [`Handlers::store`](dragoon_runtime::Handlers::store) where a space is not guarded and the store has at
    /// most 8 bytes: `(user, address, value, acc)`, where `acc` is the number of bytes, plus 256 for big-endian. It gets no
    /// state, which is out of date by then. Nonzero to leave with [`Why::Slow`](dragoon_runtime::Why::Slow).
    pub store: Option<unsafe extern "C" fn(usize, u64, u64, u32) -> u64>,
    /// Comes before both.
    pub pipe: Option<Pipe>,
    /// Fixed host address of space 0 below 2 GiB, if plain memory and any `Base::Memory` tables fit below 2 GiB.
    /// Lets x86-64 address space 0 without a base register, freeing `RBX` for register allocation.
    pub low: Option<i32>,
    /// When true, a faulting guarded memory access leaves immediately with [`dragoon_runtime::Why::Fault`] instead of
    /// calling the slow-path handler, so an engine can unmerge the faulting pc on its first fault.
    pub leave_on_fault: bool,
}

/// A place in the guest's memory that collects what is written there.
///
/// If a store's address satisfies `address & mask == value`, compiled code appends the bytes at `*cur`, in the guest's
/// order, and moves `cur` past them. If `cur` has reached `end`, the store takes the usual way. `cur` and `end` are offsets
/// of `*mut u8` in the state. The buffer needs 8 more bytes behind `end`.
#[derive(Clone, Copy, Debug)]
pub struct Pipe {
    /// The bits of the address to compare.
    pub mask: u64,
    /// What they are for this place.
    pub value: u64,
    /// Where the state has the address for the next byte.
    pub cur: i32,
    /// Where the state has the end of the buffer.
    pub end: i32,
}

/// What a [`Compiler`] compiles for.
#[derive(Debug)]
struct Own {
    setup: Setup,
    quick: Quick,
}

impl std::ops::Deref for Own {
    type Target = Setup;
    fn deref(&self) -> &Setup {
        &self.setup
    }
}

/// Compiles to x86-64.
pub struct Compiler {
    setup: Arc<Own>,
    env: MachineEnv,
    options: RegallocOptions,
    stubs: exits::Stubs,
    code: lower::Code,
    scratch: lower::Scratch,
    registers: regalloc2::Ctx,
}

impl Compiler {
    /// A compiler for this machine. Panics if it is too old.
    pub fn new(setup: Setup, tuning: Tuning) -> Self {
        Self::with(setup, tuning, Quick::default())
    }

    /// Like [`Self::new`], with shorter ways for some stores.
    pub fn with(setup: Setup, tuning: Tuning, quick: Quick) -> Self {
        let new = is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("bmi1")
            && is_x86_feature_detected!("bmi2")
            && is_x86_feature_detected!("fma")
            && is_x86_feature_detected!("lzcnt")
            && is_x86_feature_detected!("movbe");
        assert!(new, "this processor is not x86-64-v3");
        assert!(setup.guest.spaces.len() <= 8, "too many memory spaces");
        let whole = |s: &Space| s.open() && s.addr == Type::I32 && s.offset_mask == u32::MAX.into();
        assert!(setup.guest.spaces.iter().all(|s| !s.margin || whole(s)), "this memory space cannot have a margin");
        let mut guarded = setup.guest.spaces.iter().enumerate().filter(|(_, s)| s.guarded);
        assert!(guarded.all(|(i, s)| i == 0 && s.guardable()), "only the first memory space can be guarded, if it can");
        if let Some(low) = quick.low {
            let s = setup.guest.spaces.first().expect("low address requires a memory space");
            let piece = s.piece().expect("low address requires a single-piece space");
            assert!(s.addr == Type::I32 && low >= 0, "low address must be non-negative for a 32-bit space");
            assert!(i64::from(low) + piece as i64 <= i64::from(i32::MAX), "low memory reaches past 2 GiB");
            assert!(i32::try_from(i64::from(low) - s.check_value as i64).is_ok(), "low address bias overflows i32");
            for t in [s.protect, s.dirty].into_iter().flatten().filter(|t| t.base == Base::Memory) {
                let end = i64::from(low) + i64::from(t.offset) + ((piece >> t.shift) as i64) + 16;
                assert!((0..=i64::from(i32::MAX)).contains(&end), "low table reaches past 2 GiB");
            }
        }
        let set = |class, regs: &[u8]| regs.iter().fold(PRegSet::empty(), |s, &r| s.with(PReg::new(r.into(), class)));
        let none = PRegSet::empty();
        // Nothing needs the address of the first memory space if the guest has the emulator's addresses or a fixed low base.
        let ram: &[u8] =
            if matches!(&setup.guest.spaces[..], [s] if s.flat() || quick.low.is_some()) { &[exits::RAM] } else { &[] };
        assert!(setup.layout.counts || setup.layout.stop.is_some(), "nothing could ever end a loop");
        assert!(setup.layout.limit().is_none_or(|at| at % 8 == 0), "the stop byte has no room before it");
        let count: &[u8] = if setup.layout.counts { &[] } else { &[exits::COUNT] };
        let env = MachineEnv {
            // The first ones make for shorter code.
            preferred_regs_by_class: [
                set(RegClass::Int, &[0, 1, 2, 6, 7]),
                set(RegClass::Float, &[0, 1, 2, 3, 4, 5, 6, 7]),
                none,
            ],
            non_preferred_regs_by_class: [
                set(RegClass::Int, &[&[8, 9, 10, 12, 13, 14], ram, count].concat()),
                set(RegClass::Float, &[8, 9, 10, 11, 12, 13, 14]),
                none,
            ],
            scratch_by_class: [
                Some(PReg::new(exits::TEMP.into(), RegClass::Int)),
                Some(PReg::new(exits::FTEMP.into(), RegClass::Float)),
                None,
            ],
            fixed_stack_slots: vec![],
        };
        let algorithm = if tuning.thorough_registers { Algorithm::Ion } else { Algorithm::Fastalloc };
        let options = RegallocOptions { verbose_log: false, validate_ssa: cfg!(debug_assertions), algorithm };
        Self {
            setup: Arc::new(Own { setup, quick }),
            env,
            options,
            stubs: Default::default(),
            code: Default::default(),
            scratch: Default::default(),
            registers: Default::default(),
        }
    }
}

impl Backend for Compiler {
    fn entry(&mut self, memory: &mut Memory) -> Entry {
        let bias = lower::bias(&self.setup).unwrap_or(0);
        let (entry, stubs) = exits::stubs(&self.setup, bias, memory);
        self.stubs = stubs;
        entry
    }

    fn compile(&mut self, f: &Function, memory: &mut Memory) -> Region {
        assert_ne!(self.stubs.leave, 0, "the memory has no entry yet");
        let start = Instant::now();
        lower::lower(&self.setup, f, &mut self.code, &mut self.scratch);
        let lowered = Instant::now();
        let places = match regalloc2::run_with_ctx(&self.code, &self.env, &self.options, &mut self.registers) {
            Ok(places) => places,
            Err(e) => panic!("{e}\n{}\n{:?}", f.display(&self.setup.guest), self.code),
        };
        let registers = lowered.elapsed();
        if cfg!(debug_assertions) {
            // Follows every value through the registers and stack slots it was given.
            let mut checker = regalloc2::checker::Checker::new(&self.code, &self.env);
            checker.prepare(places);
            checker.run().unwrap_or_else(|e| panic!("wrong registers: {e:?}\n{:?}", self.code));
        }
        let out = emit::emit(&self.setup, f, &self.code, places, memory.next());
        let emit::Emitted {
            mut asm,
            cold,
            map,
            constants,
            pointer,
            stub,
            extra,
            faults,
            jumps,
            landings,
            own,
            entries,
            ..
        } = out;

        let code = memory.next();
        let (calls, sites) = out.calls.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();
        let tables = Box::new(Tables { setup: self.setup.clone(), cold, map, constants, code, extra, calls });
        asm.patch(stub, self.stubs.leave.wrapping_sub(code));
        out.shared.into_iter().for_each(|(at, stub)| asm.patch(at, stub(&self.stubs).wrapping_sub(code)));
        let mut point = |at: usize, to: u64| asm.code[at..at + 8].copy_from_slice(&to.to_le_bytes());
        point(pointer, &raw const *tables as u64);
        tables.calls.iter().zip(sites).for_each(|(exit, at)| point(at, &raw const *exit as u64));
        memory.add(&asm.code);
        memory.faults(faults.iter().map(|&(at, exit)| (code + at, code + exit)));
        let cost = Cost {
            lower: lowered - start,
            codegen: lowered.elapsed(),
            registers,
            insts: self.code.insts.len(),
            bytes: asm.code.len(),
            tables: tables.size(),
        };
        let jump =
            |&(pc, at, exit): &(u64, usize, usize)| Jump { pc, at: code + at, exit: code + exit, set: exits::set_jump };
        let mut jumps: Vec<_> = jumps.iter().map(jump).collect();
        let search = self.stubs.search;
        let landing = |&(pc, at): &(u64, usize)| Jump { pc, at: code + at, exit: search, set: exits::set_jump };
        let landings: Vec<_> = landings.iter().map(landing).collect();
        // Those without a region yet. Nobody runs this one before all are done.
        landings[own..].iter().for_each(|l| unsafe { (l.set)(l.at, l.exit) });
        jumps.extend(&landings[own..]);
        let landings = landings[..own].to_vec();
        let entries = entries.iter().map(|&(pc, at)| (pc, code + at)).collect();
        Region { address: code, entries, assumptions: f.assumptions.clone(), cost, jumps, landings, tables }
    }
}
