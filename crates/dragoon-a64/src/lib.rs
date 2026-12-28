//! Native AArch64 (A64) backend for Dragoon IR, using `regalloc2` for register allocation.
//!
//! Targets ARMv8.0-A as its baseline and automatically emits FEAT_LSE atomic `casal` instructions when the host
//! processor supports them. Like `dragoon-x64`, regions are not standalone functions: they share fixed callee-saved
//! registers (`STATE`, `RAM`, `COUNT`), reserve `x18` on all operating systems (for macOS, iOS, and Windows ARM64 ABI
//! compliance), use exit tables for cold exits, and jump directly to one another.

// Generated code is called through raw pointers.
#![allow(unsafe_code)]

mod asm;
mod emit;
mod exits;
mod lower;
mod shuffle;

use asm::{B26_RANGE, encode_branch26};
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
    /// Use the thorough register allocator (`Ion`) instead of the fast one (`Fastalloc`).
    pub thorough_registers: bool,
}

/// Optional ARMv8+ host CPU features used when available.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Features {
    /// FEAT_LSE (`casal` / `casalb` / `casalh`).
    pub lse: bool,
}

impl Features {
    fn detect() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            Self { lse: std::arch::is_aarch64_feature_detected!("lse") }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Self { lse: false }
        }
    }
}

/// What a [`Compiler`] compiles for.
#[derive(Debug)]
struct Own {
    setup: Setup,
    quick: Quick,
    features: Features,
}

impl std::ops::Deref for Own {
    type Target = Setup;
    fn deref(&self) -> &Setup {
        &self.setup
    }
}

/// Compiles Dragoon IR to AArch64 machine code.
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
    /// A compiler for this machine (ARMv8.0-A baseline, auto-detecting optional extensions such as FEAT_LSE).
    pub fn new(setup: Setup, tuning: Tuning) -> Self {
        Self::with(setup, tuning, Quick::default())
    }

    /// Like [`Self::new`], with shorter ways for some stores.
    pub fn with(setup: Setup, tuning: Tuning, quick: Quick) -> Self {
        Self::with_features(setup, tuning, quick, Features::detect())
    }

    /// Like [`Self::with`], forcing or disabling FEAT_LSE (for testing both LL/SC and `casal` lowering).
    pub fn with_lse(setup: Setup, tuning: Tuning, quick: Quick, lse: bool) -> Self {
        Self::with_features(setup, tuning, quick, Features { lse })
    }

    fn with_features(setup: Setup, tuning: Tuning, quick: Quick, features: Features) -> Self {
        assert!(setup.guest.spaces.len() <= 8, "too many memory spaces");
        let whole = |s: &Space| s.open() && s.addr == Type::I32 && s.offset_mask == u32::MAX.into();
        assert!(setup.guest.spaces.iter().all(|s| !s.margin || whole(s)), "this memory space cannot have a margin");
        let mut guarded = setup.guest.spaces.iter().enumerate().filter(|(_, s)| s.guarded);
        assert!(guarded.all(|(i, s)| i == 0 && s.guardable()), "only the first memory space can be guarded, if it can");
        assert!(quick.fast_window.is_none(), "dragoon-a64 does not support fast_window");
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
        assert!(setup.layout.counts || setup.layout.stop.is_some(), "nothing could ever end a loop");
        assert!(setup.layout.limit().is_none_or(|at| at % 8 == 0), "the stop byte has no room before it");
        let set = |class, regs: &[u8]| regs.iter().fold(PRegSet::empty(), |s, &r| s.with(PReg::new(r.into(), class)));
        let none = PRegSet::empty();
        // `RAM` is only needed when space 0 exists and is not flat.
        let free_ram = setup.guest.spaces.is_empty() || matches!(&setup.guest.spaces[..], [s] if s.flat());
        let ram: &[u8] = if free_ram { &[exits::RAM] } else { &[] };
        let count: &[u8] = if setup.layout.counts { &[] } else { &[exits::COUNT] };
        // `x16`/`x17` are scratch, `x18` is platform-reserved (macOS/iOS/Windows), `x26`=`COUNT`, `x27`=`RAM`,
        // `x28`=`STATE`, `x29`=`FP`, `x30`=`LR`, `x31`=`SP`/`XZR`.
        let preferred_int: Vec<u8> = (0..16).collect();
        let non_preferred_int: Vec<u8> = (19..=25).chain(ram.iter().copied()).chain(count.iter().copied()).collect();
        // `v30`/`v31` are scratch. `v0..v7` and `v16..v29` are caller-saved; `d8..d15` are callee-saved in scalar regions.
        let preferred_fp: Vec<u8> = (0..8).chain(16..30).collect();
        let non_preferred_fp: Vec<u8> = (8..16).collect();
        let env = MachineEnv {
            preferred_regs_by_class: [set(RegClass::Int, &preferred_int), set(RegClass::Float, &preferred_fp), none],
            non_preferred_regs_by_class: [
                set(RegClass::Int, &non_preferred_int),
                set(RegClass::Float, &non_preferred_fp),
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
            setup: Arc::new(Own { setup, quick, features }),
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
            let mut checker = regalloc2::checker::Checker::new(&self.code, &self.env);
            checker.prepare(places);
            checker.run().unwrap_or_else(|e| panic!("wrong registers: {e:?}\n{:?}", self.code));
        }
        let code = memory.next();
        // Direct `b`/`bl` reaches ±128 MiB; larger arenas use 8-byte literal target slots (`ldr x17, slot; br x17`).
        let far_jumps = memory.arena().size() >= B26_RANGE;
        let far_stubs = code.abs_diff(self.stubs.leave) + (2 << 20) >= B26_RANGE;
        let out = emit::emit(&self.setup, f, &self.code, places, code, far_jumps, far_stubs);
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
            shared,
            ..
        } = out;

        let (calls, sites) = out.calls.into_iter().unzip::<_, _, Vec<_>, Vec<_>>();
        let tables = Box::new(Tables::pack(self.setup.clone(), cold, map, constants, code, extra, calls));
        asm.patch_u64(pointer, &raw const *tables as u64);
        let mut patch_target = |at: usize, link: bool, target: usize| {
            if far_stubs {
                asm.patch_u64(at, target as u64);
            } else {
                let word = encode_branch26(link, code + at, target).expect("stub out of ±128 MiB range");
                asm.write_word(at, word);
            }
        };
        patch_target(stub, false, self.stubs.leave);
        for (at, link, which) in shared {
            patch_target(at, link, which(&self.stubs));
        }
        tables.calls.iter().zip(sites).for_each(|(exit, at)| asm.patch_u64(at, &raw const *exit as u64));

        // Populate initial cross-region jump slots (or branch displacements) before copying into executable memory.
        for &(_, at, exit, is_call) in &jumps {
            if far_jumps {
                asm.code[at..at + 8].copy_from_slice(&((code + exit) as u64).to_le_bytes());
            } else {
                let word = encode_branch26(is_call, code + at, code + exit).expect("exit out of range");
                asm.write_word(at, word);
            }
        }
        for &(_, at) in &landings[own..] {
            if far_jumps {
                asm.code[at..at + 8].copy_from_slice(&(self.stubs.search as u64).to_le_bytes());
            } else {
                let word = encode_branch26(false, code + at, self.stubs.search).expect("search stub out of range");
                asm.write_word(at, word);
            }
        }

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
        let setter = |is_call: bool| -> unsafe fn(usize, usize) {
            if far_jumps {
                exits::set_slot
            } else if is_call {
                exits::set_call
            } else {
                exits::set_jump
            }
        };
        let mut jumps: Vec<_> = jumps
            .iter()
            .map(|&(pc, at, exit, is_call)| Jump { pc, at: code + at, exit: code + exit, set: setter(is_call) })
            .collect();
        let search = self.stubs.search;
        let landings: Vec<_> =
            landings.iter().map(|&(pc, at)| Jump { pc, at: code + at, exit: search, set: setter(false) }).collect();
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
        use exits::{CLEAN_DEADLINE, CLEAN_ORIG, CLEAN_RETURN, COUNT, STATE, TEMP, TEMP2};

        let layout = &self.setup.layout;
        let Some(Links::Direct(links)) = layout.links else { return None };
        if exits::calls(&self.setup).is_some() || !layout.patch || links.twice {
            return None;
        }
        assert_ne!(self.stubs.leave_clean, 0, "the memory has no entry yet");
        let start = Instant::now();
        let code = memory.next();
        let mut a = Asm { code: vec![], base: Some(code) };

        // Make `state` exact before calling the replacement hook directly.
        if layout.counts {
            a.ldr(true, TEMP, STATE, layout.deadline.into(), TEMP2);
            a.add(true, TEMP, TEMP, COUNT);
            a.str(8, TEMP, STATE, layout.cycles.into(), TEMP2);
        }
        a.imm(X2, pc);
        a.str(8, X2, STATE, layout.pc.into(), TEMP2);
        a.imm(TEMP, NO_NEXT);
        a.str(8, TEMP, STATE, layout.next.into(), TEMP2);

        // Direct call: `function(user, state, pc) -> next_pc`. The fixed registers are callee-saved.
        a.imm(X0, user as usize as u64);
        a.mov(true, X1, STATE);
        a.imm(TEMP, function as usize as u64);
        a.blr(TEMP);

        // Reload the cycle counter in case the hook modified cycles or deadline.
        if layout.counts {
            a.ldr(true, COUNT, STATE, layout.cycles.into(), TEMP2);
            a.ldr(true, TEMP, STATE, layout.deadline.into(), TEMP2);
            a.sub(true, COUNT, COUNT, TEMP);
        }

        // Check for DRAGOON_ORIGINAL (u64::MAX).
        a.cmn_imm(true, X0, 1, false);
        let to_orig = a.b_cc(Cc::Eq);

        // Poll deadline and stop flag, matching `hooked`.
        let mut to_deadline = [None, None];
        if layout.counts {
            a.cmp_imm(true, COUNT, 0, false);
            to_deadline[0] = Some(a.b_cc(Cc::Gt));
        }
        if let Some(stop) = layout.stop {
            a.ldst_off(1, true, false, false, false, TEMP, STATE, stop.into(), TEMP2);
            to_deadline[1] = Some(a.cbnz(false, TEMP));
        }

        // Direct link-table dispatch on `x0`.
        a.add_const(true, TEMP, X0, links.start.wrapping_neg() as i64, TEMP2);
        a.shift_imm(Shift::Ror, true, TEMP, TEMP, links.shift);
        a.cmp_const(true, TEMP, links.count.into(), TEMP2);
        let beyond = a.b_cc(Cc::Hs);
        a.ldr(true, TEMP2, STATE, links.table.into(), TEMP2);
        a.ldst_reg(8, true, false, true, false, TEMP, TEMP2, TEMP, Extend::Lsl, true);
        let empty = a.cbz(true, TEMP);
        a.br(TEMP);

        // Cold exits: no guest register is live, so they leave through `stubs.leave_clean`.
        let leave_clean = self.stubs.leave_clean;
        let leave = |a: &mut Asm, tag| {
            a.imm(X1, tag);
            match encode_branch26(false, code + a.here(), leave_clean) {
                Some(word) => a.w(word),
                None => {
                    a.imm(TEMP2, leave_clean as u64);
                    a.br(TEMP2);
                }
            }
        };
        to_deadline.into_iter().flatten().for_each(|fix| a.land(fix));
        leave(&mut a, CLEAN_DEADLINE);
        [beyond, empty].into_iter().for_each(|fix| a.land(fix));
        leave(&mut a, CLEAN_RETURN);
        let orig_exit = a.here();
        a.imm(X0, original_pc);
        leave(&mut a, CLEAN_ORIG);

        // Patchable jump to the original guest code when the hook returns DRAGOON_ORIGINAL.
        a.land(to_orig);
        let (orig_at, set): (_, unsafe fn(usize, usize)) = if memory.arena().size() >= B26_RANGE {
            let slot = a.ldr_lit_x(TEMP2);
            a.br(TEMP2);
            a.align(8);
            a.land(slot);
            let at = a.here();
            a.code.extend_from_slice(&((code + orig_exit) as u64).to_le_bytes());
            (at, exits::set_slot)
        } else {
            let at = a.here();
            a.b_to(orig_exit);
            (at, exits::set_jump)
        };

        memory.add(&a.code);
        let cost = Cost { codegen: start.elapsed(), bytes: a.code.len(), ..Cost::default() };
        let jumps = vec![Jump { pc: original_pc, at: code + orig_at, exit: code + orig_exit, set }];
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
