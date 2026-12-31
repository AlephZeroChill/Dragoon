//! Step 5's backend: Dragoon IR to x86-64 machine code, with registers from `regalloc2`.
//!
//! Its regions are not functions. They share fixed registers for the state structure, the first memory space and the cycle
//! counter, need no code to begin, and jump straight to each other. Whatever makes a region stop, or needs the emulator's
//! help, is described in a table instead of compiled: see `exits`.
//!
//! It needs a processor of level x86-64-v3, which has AVX2, BMI, FMA, LZCNT and MOVBE.

#![cfg(target_arch = "x86_64")]
// Generated code is called through raw pointers.
#![allow(unsafe_code)]

mod asm;
mod emit;
mod exits;
mod icp;
mod lower;
mod shuffle;

use dragoon_ir::guest::{Base, Space};
use dragoon_ir::{Function, Type};
use dragoon_runtime::{Backend, Cost, Entry, Jump, Memory, Region, Setup};
pub use dragoon_runtime::{FastWindow, Pipe, Quick};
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

/// Flushes any active offline ICP recording profile (`DRAGOON_ICP_SAVE`).
pub fn flush_icp() {
    icp::flush();
}

impl Drop for Compiler {
    fn drop(&mut self) {
        icp::flush();
    }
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
        assert!(quick.fast_window.is_none(), "dragoon-x64 does not support fast_window");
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

    fn shrink(&mut self) {
        self.code = Default::default();
        self.scratch = Default::default();
        self.registers = Default::default();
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
        let tables = Box::new(Tables::pack(self.setup.clone(), cold, map, constants, code, extra, calls));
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

    fn compile_hook(
        &mut self,
        pc: u64,
        original_pc: u64,
        function: unsafe extern "C" fn(*mut std::ffi::c_void, *mut u8, u64) -> u64,
        user: *mut std::ffi::c_void,
        _reads: Option<&[(u32, u32)]>,
        _writes: Option<&[(u32, u32)]>,
        memory: &mut Memory,
    ) -> Option<Region> {
        use asm::*;
        use dragoon_runtime::{Links, NO_NEXT};
        use exits::{CLEAN_DEADLINE, CLEAN_ORIG, CLEAN_RETURN, COUNT, STATE, STATE_BIAS, TEMP};

        let layout = &self.setup.layout;
        if !layout.patch {
            return None;
        }
        let has_calls = exits::calls(&self.setup).is_some();
        let direct = if has_calls {
            None
        } else {
            match layout.links {
                Some(Links::Direct(links)) if !links.twice => Some(links),
                _ => return None,
            }
        };
        assert_ne!(self.stubs.leave_clean, 0, "the memory has no entry yet");
        let start = Instant::now();
        let mut a = Asm::default();
        let st = |offset| Mem { base: STATE, index: None, disp: offset - STATE_BIAS };

        // Make `state` exact before calling the replacement hook directly.
        if layout.counts {
            a.mov(true, RAX, COUNT);
            a.alu_rm(Alu::Add, true, RAX, Rm::M(st(layout.deadline)));
            a.store(8, st(layout.cycles), RAX);
        }
        a.imm(RAX, pc);
        a.store(8, st(layout.pc), RAX);
        a.imm(RAX, NO_NEXT);
        a.store(8, st(layout.next), RAX);

        // Direct call: `function(user, state, pc) -> next_pc`.
        if cfg!(windows) {
            a.alu_imm(Alu::Sub, true, Rm::R(RSP), 32);
            a.imm(RCX, user as usize as u64);
            a.lea(true, RDX, st(0));
            a.imm(R8, pc);
            a.imm(RAX, function as usize as u64);
            a.call_rm(Rm::R(RAX));
            a.alu_imm(Alu::Add, true, Rm::R(RSP), 32);
        } else {
            a.imm(RDI, user as usize as u64);
            a.lea(true, RSI, st(0));
            a.imm(RDX, pc);
            a.imm(RAX, function as usize as u64);
            a.call_rm(Rm::R(RAX));
        }

        // Reload cycle counter in case the hook modified cycles or deadline.
        if layout.counts {
            a.load(true, COUNT, st(layout.cycles));
            a.alu_rm(Alu::Sub, true, COUNT, Rm::M(st(layout.deadline)));
        }

        // Check for DRAGOON_ORIGINAL (u64::MAX).
        a.alu_imm(Alu::Cmp, true, Rm::R(RAX), -1);
        let to_orig = a.jcc(Cc::E);

        // Poll deadline and stop flag, matching `hooked`.
        let mut to_deadline = [None, None];
        if layout.counts {
            a.test(true, COUNT, COUNT);
            to_deadline[0] = Some(a.jcc(Cc::G));
        }
        if let Some(stop) = layout.stop {
            a.cmp_byte(st(stop), 0);
            to_deadline[1] = Some(a.jcc(Cc::NE));
        }

        // Dispatch on `RAX` (`to`): with `layout.calls`, fast-path matching caller LR via x86 `ret`
        // to preserve RSB prediction; otherwise dispatch directly through the link table.
        let mut to_search = None;
        let mut to_ret = None;
        if has_calls {
            a.alu_rm(Alu::Cmp, true, RAX, Rm::M(Mem { base: RSP, index: None, disp: 8 }));
            to_search = Some(a.jcc(Cc::NE));
            a.ret();
        } else if let Some(links) = direct {
            if links.start == 0 {
                a.rorx(true, TEMP, Rm::R(RAX), links.shift);
            } else {
                a.imm(TEMP, links.start.wrapping_neg());
                a.alu(Alu::Add, true, TEMP, RAX);
                a.rorx(true, TEMP, Rm::R(TEMP), links.shift);
            }
            if let Ok(c) = i32::try_from(links.count) {
                a.alu_imm(Alu::Cmp, true, Rm::R(TEMP), c);
            } else {
                a.imm(RCX, u64::from(links.count));
                a.alu(Alu::Cmp, true, TEMP, RCX);
            }
            let to_ret0 = a.jcc(Cc::AE);
            a.load(true, RCX, st(links.table));
            a.load(true, TEMP, Mem { base: RCX, index: Some((TEMP, 3)), disp: 0 });
            a.test(true, TEMP, TEMP);
            let to_ret1 = a.jcc(Cc::E);
            a.jmp_rm(Rm::R(TEMP));
            to_ret = Some((to_ret0, to_ret1));
        }

        // Patchable jump to the original guest code when hook returns DRAGOON_ORIGINAL.
        let orig_site = a.here();
        a.patch(to_orig, orig_site);
        let orig_at = a.jmp_later();

        let code = memory.next();
        let leave_rel = self.stubs.leave_clean.wrapping_sub(code);

        // Cold exits: zero live guest registers -> jump straight to `stubs.leave_clean`.
        let orig_exit = a.here();
        a.patch(orig_at, orig_exit);
        a.imm(RAX, original_pc);
        a.imm(RCX, CLEAN_ORIG);
        let j0 = a.jmp();
        a.patch(j0, leave_rel);

        let dl_exit = a.here();
        for at in to_deadline.into_iter().flatten() {
            a.patch(at, dl_exit);
        }
        a.imm(RCX, CLEAN_DEADLINE);
        let j1 = a.jmp();
        a.patch(j1, leave_rel);

        if let Some(miss) = to_search {
            let search_exit = a.here();
            a.patch(miss, search_exit);
            if layout.limit().is_none() {
                a.mov(true, TEMP, RAX);
            }
            let js = a.jmp();
            a.patch(js, self.stubs.search.wrapping_sub(code));
        } else if let Some((to_ret0, to_ret1)) = to_ret {
            let ret_exit = a.here();
            a.patch(to_ret0, ret_exit);
            a.patch(to_ret1, ret_exit);
            a.imm(RCX, CLEAN_RETURN);
            let j2 = a.jmp();
            a.patch(j2, leave_rel);
        }

        memory.add(&a.code);
        let cost = Cost { codegen: start.elapsed(), bytes: a.code.len(), ..Cost::default() };
        let jumps = vec![Jump { pc: original_pc, at: code + orig_at, exit: code + orig_exit, set: exits::set_jump }];
        Some(Region {
            address: code,
            entries: vec![(pc, code)],
            assumptions: vec![],
            cost,
            jumps,
            landings: vec![],
            tables: Box::new(()),
        })
    }
}
