//! Lowers Dragoon IR (`Function`) to 8-byte threaded bytecode + cold exit tables.
//!
//! Runs in linear time in the size of the IR:
//! 1. Dead-value elimination (omits unused values and dead snapshots of infallible accesses).
//! 2. Constant and pinned-register (`pin0`, `pin1`) analysis.
//! 3. Linear-time loop-aware virtual register slot allocation (`0..249` scalar, `0..62` vector).
//! 4. Single-pass bytecode emission with `acc_i`/`acc_f` register forwarding, built-in
//!    guest-agnostic superinstruction fusion, and custom emulator superinstruction hooks.

mod analysis;
mod emit;
mod fuse;
mod mem;

use crate::ops::{BASE_OP_COUNT, Op, enc, enc_abcd, enc_lohi, enc_raw};
use crate::tables::{
    CColdEval, CColdExit, CRegWrite, LOC_ACC_F, LOC_ACC_I, LOC_CONST, LOC_EVAL, LOC_NONE, LOC_PIN0, LOC_PIN1, LOC_VEC,
    LOC_VREG, OwnedSetup, RegionTables,
};
use dragoon_ir::guest::{NanRule, Reg};
use dragoon_ir::ir::{
    Access, Ask, Bin, Cast, Cmp, Edge, Function, Known, Leave, Op as IrOp, Pc, Snap, Term, Type, Un, VBin, VShift, VUn,
    Value,
};
use dragoon_runtime::{Exit, NO_NEXT, Why};
use std::collections::HashMap;
use std::sync::Arc;

/// Reserved scratch scalar vreg slots (for parallel edge copies & constant materialization).
const MAX_SCALAR_SLOTS: usize = 250;
const SCRATCH_S0: u8 = 250;
const SCRATCH_S1: u8 = 251;
const SCRATCH_S2: u8 = 252;
const SCRATCH_S3: u8 = 253;

/// Reserved scratch vector slot.
const MAX_VEC_SLOTS: usize = 63;
const SCRATCH_V0: u8 = 63;

/// Where an SSA value lives at runtime.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VLoc {
    Dead,
    ColdOnly,
    Const(u64),
    VecConst(u32),
    Pin0,
    Pin1,
    VReg(u8),
    Vec(u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DeferredSync {
    None,
    Pin(u8, u8),
    Put32_2(u8, u16, u8, u16),
    Put32Imm(u32, u32),
    Mov1(u8, u8),
    Mov2(u8, u8, u8, u8),
    Const32(u8, u32),
}

/// Output of lowering a single region, ready to be copied into `Memory`.
pub struct Lowered {
    pub code: Vec<u64>,
    pub entries: Vec<(u64, usize)>,
    pub jumps: Vec<(u64, usize, usize)>,
    pub tables: RegionTables,
    pub inst_count: usize,
}

/// Jump/branch/cold-stub fixup kind.
enum Fixup {
    /// Patch `imm32` of `code[at]` with `target_word - (at + 1)`.
    Imm32(usize, Target),
    /// Patch `hi16` of `code[at]` with `target_word - (at + 1)`.
    Hi16(usize, Target),
    /// Patch `hi16` of 2-word `code[at]` with `target_word - (at + 2)`.
    Hi16W2(usize, Target),
    /// Patch `lo16` of `code[at]` with `target_word - (at + 1)`.
    Lo16(usize, Target),
    /// Patch upper 32 bits of `code[at]` (second word of `CheckAddr32Fast`) with `target_word - (at + 1)`.
    Upper32(usize, Target),
    /// Patch lower 32 bits of `code[at]` (second word of `CheckTablesFast`) with `target_word - (at + 1)`.
    Lower32(usize, Target),
}

#[derive(Clone, Copy)]
enum Target {
    Block(usize),
    ColdStub(usize),
    Label(usize),
}

/// Cold stub emitted at the end of the region (`DI_OP_LEAVE_COLD` + `ColdExit*`).
struct ColdStub {
    cold_idx: usize,
    word_pos: usize,
}

/// Reusable scratch buffers for lowering.
#[derive(Default)]
pub struct Scratch {
    order: Vec<usize>,
    pos: Vec<usize>,
    hot_needed: Vec<bool>,
    needed: Vec<bool>,
    cold_only: Vec<bool>,
    elided_cast: Vec<bool>,
    uses: Vec<u32>,
    snap_or_edge_uses: Vec<u32>,
    locs: Vec<VLoc>,
    sched_insts: Vec<Value>,
    sched_ranges: Vec<(usize, usize)>,
}

/// Lowers `f` into bytecode and cold tables.
pub fn lower(setup: &Arc<OwnedSetup>, f: &Function, scratch: &mut Scratch) -> Lowered {
    let mut ctx = Lowerer::new(setup, f, scratch);
    ctx.run()
}

struct Lowerer<'a> {
    setup: &'a Arc<OwnedSetup>,
    f: &'a Function,
    scratch: &'a mut Scratch,

    code: Vec<u64>,
    inst_count: usize,
    entries: Vec<(u64, usize)>,
    jumps: Vec<(u64, usize, usize)>,

    exits: Vec<Exit>,
    cold: Vec<CColdExit>,
    writes: Vec<CRegWrite>,
    evals: Vec<CColdEval>,
    consts: Vec<u64>,
    const_map: HashMap<u64, u16>,
    vec_consts: Vec<u8>,
    vec_const_map: HashMap<u32, usize>,

    cold_patches: Vec<(usize, usize)>,
    vec_const_patches: Vec<(usize, usize)>,
    fixups: Vec<Fixup>,
    cold_stubs: Vec<ColdStub>,
    block_pos: Vec<usize>,
    labels: Vec<usize>,

    /// Values currently mirrored in `acc_i` / `acc_f` inside the active basic block.
    live_acc_i: Option<Value>,
    live_acc_f: Option<Value>,
    /// Set when the last emitted op wrote ONLY to `acc_i` / `acc_f` (skipped `vregs[dst]`),
    /// so the very next op must go directly to `emit_inst_acc` (not intercepted by a fusion).
    acc_only_pending: bool,

    /// Set of blocks that are entry targets (need `setup_ptr` word before first instruction).
    is_entry_block: Vec<bool>,
    /// Predecessor count per block (for safe tick hoisting / latch fusion).
    pred_count: Vec<u32>,
    /// Amount of tick hoisted out of each block into its unique predecessor.
    hoisted_tick: Vec<u32>,
    /// `(word_pos, raw_op_id)` emitted since the last block/label boundary (for direct chaining).
    block_ops: Vec<(usize, u16)>,
    /// True when a sound upper bound on total region words fits in `i16`, so 16-bit relative
    /// branch/jump/cold-stub fixups (`Hi16`/`Hi16W2`/`Lo16`) can never overflow or panic.
    i16_jumps_safe: bool,
}

impl<'a> Lowerer<'a> {
    fn new(setup: &'a Arc<OwnedSetup>, f: &'a Function, scratch: &'a mut Scratch) -> Self {
        let nb = f.blocks.len();
        Self {
            setup,
            f,
            scratch,
            code: Vec::with_capacity(f.insts.len() * 2 + 16),
            inst_count: 0,
            entries: Vec::new(),
            jumps: Vec::new(),
            exits: Vec::new(),
            cold: Vec::new(),
            writes: Vec::new(),
            evals: Vec::new(),
            consts: Vec::new(),
            const_map: HashMap::new(),
            vec_consts: Vec::new(),
            vec_const_map: HashMap::new(),
            cold_patches: Vec::new(),
            vec_const_patches: Vec::new(),
            fixups: Vec::new(),
            cold_stubs: Vec::new(),
            block_pos: vec![usize::MAX; nb],
            labels: Vec::new(),
            live_acc_i: None,
            live_acc_f: None,
            acc_only_pending: false,
            is_entry_block: vec![false; nb],
            pred_count: vec![0; nb],
            hoisted_tick: vec![0; nb],
            block_ops: Vec::new(),
            i16_jumps_safe: true,
        }
    }

    fn compute_i16_jumps_safe(&mut self) {
        let mut bound = 0usize;
        for data in &self.f.blocks {
            bound = bound.saturating_add(14);
            for e in data.term.edges() {
                bound = bound.saturating_add(e.args.len().saturating_mul(2));
            }
            for &v in &data.insts {
                let idx = v.0 as usize;
                if !self.scratch.needed[idx] || self.scratch.cold_only[idx] || self.scratch.elided_cast[idx] {
                    continue;
                }
                match self.f.inst(v).op {
                    IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Param | IrOp::Vector(_) => {}
                    IrOp::Sync { exit } => {
                        bound = bound.saturating_add(self.f.snap(exit).1.len().saturating_mul(2).saturating_add(2));
                    }
                    IrOp::Call { exit, .. } => {
                        bound = bound.saturating_add(self.f.snap(exit).1.len().saturating_mul(2).saturating_add(10));
                    }
                    _ => {
                        bound = bound.saturating_add(8);
                    }
                }
            }
        }
        self.i16_jumps_safe = bound <= i16::MAX as usize;
    }

    fn run(&mut self) -> Lowered {
        self.compute_order();
        self.compute_needed_and_uses();
        self.schedule_blocks();
        self.allocate_locs();
        self.compute_i16_jumps_safe();

        // Mark entry blocks and count block predecessors.
        match &self.f.blocks[0].term {
            Term::Enter(all) => {
                for (_, e) in all {
                    self.is_entry_block[e.to.0 as usize] = true;
                }
            }
            _ => {
                self.is_entry_block[0] = true;
            }
        }
        for data in &self.f.blocks {
            for e in data.term.edges() {
                self.pred_count[e.to.0 as usize] += 1;
            }
        }

        // Emit blocks in layout order (hot blocks first, blocks with notes last).
        let order = self.scratch.order.clone();
        let start_idx = if matches!(self.f.blocks[0].term, Term::Enter(_)) { 1 } else { 0 };
        for idx in start_idx..order.len() {
            let b = order[idx];
            let next_b = order.get(idx + 1).copied();
            self.block_ops.clear();
            self.emit_block(b, next_b);
            self.apply_chains();
        }

        // Emit cold exit stubs at the end of the region.
        for i in 0..self.cold_stubs.len() {
            let stub_pos = self.code.len();
            self.cold_stubs[i].word_pos = stub_pos;
            let cold_idx = self.cold_stubs[i].cold_idx;
            self.push_op(enc(Op::LeaveCold, 0, 0, 0));
            let patch_pos = self.code.len();
            self.code.push(0);
            self.cold_patches.push((patch_pos, cold_idx));
        }

        // Record entry points.
        match &self.f.blocks[0].term {
            Term::Enter(all) => {
                for &(pc, ref e) in all {
                    self.entries.push((pc, self.block_pos[e.to.0 as usize]));
                }
            }
            _ => {
                self.entries.push((self.f.entry, self.block_pos[0]));
            }
        }

        // Resolve all relative branch/jump/cold fixups.
        for fixup in &self.fixups {
            match *fixup {
                Fixup::Imm32(at, target) => {
                    let to = self.resolve_target(target);
                    let delta = (to as isize - (at as isize + 1)) as i32;
                    self.code[at] = (self.code[at] & 0xffff_ffff) | ((delta as u32 as u64) << 32);
                }
                Fixup::Hi16(at, target) => {
                    let to = self.resolve_target(target);
                    let delta = i16::try_from(to as isize - (at as isize + 1)).expect("branch delta exceeds i16");
                    self.code[at] = (self.code[at] & 0x0000_ffff_ffff_ffff) | ((delta as u16 as u64) << 48);
                }
                Fixup::Hi16W2(at, target) => {
                    let to = self.resolve_target(target);
                    let delta = i16::try_from(to as isize - (at as isize + 2)).expect("branch delta exceeds i16");
                    self.code[at] = (self.code[at] & 0x0000_ffff_ffff_ffff) | ((delta as u16 as u64) << 48);
                }
                Fixup::Lo16(at, target) => {
                    let to = self.resolve_target(target);
                    let delta = i16::try_from(to as isize - (at as isize + 1)).expect("jump delta exceeds i16");
                    self.code[at] = (self.code[at] & 0xffff_0000_ffff_ffff) | ((delta as u16 as u64) << 32);
                }
                Fixup::Upper32(at, target) => {
                    let to = self.resolve_target(target);
                    let delta = (to as isize - (at as isize + 1)) as i32;
                    self.code[at] = (self.code[at] & 0xffff_ffff) | ((delta as u32 as u64) << 32);
                }
                Fixup::Lower32(at, target) => {
                    let to = self.resolve_target(target);
                    let delta = (to as isize - (at as isize + 1)) as i32;
                    self.code[at] = (self.code[at] & 0xffff_ffff_0000_0000) | (delta as u32 as u64);
                }
            }
        }

        // Finalize pinned RegionTables and patch pointers into code & cold descriptors.
        let exits = std::mem::take(&mut self.exits).into_boxed_slice();
        let mut cold = std::mem::take(&mut self.cold).into_boxed_slice();
        let writes = std::mem::take(&mut self.writes).into_boxed_slice();
        let evals = std::mem::take(&mut self.evals).into_boxed_slice();
        let consts = std::mem::take(&mut self.consts).into_boxed_slice();
        let vec_consts = std::mem::take(&mut self.vec_consts).into_boxed_slice();

        let writes_base = writes.as_ptr();
        let evals_base = evals.as_ptr();
        let consts_base = consts.as_ptr();
        let vec_base = vec_consts.as_ptr();
        for (i, c) in cold.iter_mut().enumerate() {
            c.runtime_exit = &raw const exits[i];
            let write_start = c.writes as usize;
            c.writes = if c.write_count > 0 { unsafe { writes_base.add(write_start) } } else { std::ptr::null() };
            let eval_start = c.evals as usize;
            c.evals = if c.eval_count > 0 { unsafe { evals_base.add(eval_start) } } else { std::ptr::null() };
            c.consts = if consts.is_empty() { std::ptr::null() } else { consts_base };
            c.vec_consts = if vec_consts.is_empty() { std::ptr::null() } else { vec_base };
        }

        for &(word_idx, cold_idx) in &self.cold_patches {
            self.code[word_idx] = (&raw const cold[cold_idx]) as usize as u64;
        }
        for &(word_idx, byte_off) in &self.vec_const_patches {
            self.code[word_idx] = unsafe { vec_base.add(byte_off) } as usize as u64;
        }

        let tables = RegionTables { _setup: self.setup.clone(), exits, cold, writes, evals, consts, vec_consts };

        Lowered {
            code: std::mem::take(&mut self.code),
            entries: std::mem::take(&mut self.entries),
            jumps: std::mem::take(&mut self.jumps),
            tables,
            inst_count: self.inst_count,
        }
    }

    fn resolve_target(&self, t: Target) -> usize {
        match t {
            Target::Block(b) => self.block_pos[b],
            Target::ColdStub(i) => self.cold_stubs[i].word_pos,
            Target::Label(l) => self.labels[l],
        }
    }

    fn new_label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(0);
        id
    }

    fn bind_label(&mut self, id: usize) {
        self.apply_chains();
        self.labels[id] = self.code.len();
    }

    fn apply_chains(&mut self) {
        if self.setup.chain2_map.is_empty() && self.setup.chain3_map.is_empty() {
            self.block_ops.clear();
            return;
        }
        let n = self.block_ops.len();
        let mut i = 0;
        while i + 1 < n {
            let (pos0, op0) = self.block_ops[i];
            let (_, op1) = self.block_ops[i + 1];
            if i + 2 < n
                && let Some(&enc3) = self.setup.chain3_map.get(&(op0, op1, self.block_ops[i + 2].1))
            {
                self.code[pos0] = (self.code[pos0] & !0xffff) | u64::from(enc3);
                i += 3;
                continue;
            }
            if let Some(&enc2) = self.setup.chain2_map.get(&(op0, op1)) {
                self.code[pos0] = (self.code[pos0] & !0xffff) | u64::from(enc2);
                i += 2;
                continue;
            }
            i += 1;
        }
        self.block_ops.clear();
    }

    fn push_op(&mut self, word: u64) {
        let raw_op = (word & 0xffff) as u16;
        let enc_op = u64::from(self.setup.op_enc[raw_op as usize]);
        let pos = self.code.len();
        self.code.push((word & !0xffff) | enc_op);
        self.inst_count += 1;
        if !self.setup.chain2_map.is_empty() || !self.setup.chain3_map.is_empty() {
            self.block_ops.push((pos, raw_op));
        }
    }

    /// Interns a 64-bit constant for cold descriptors.
    fn intern_const(&mut self, val: u64) -> u16 {
        if let Some(&idx) = self.const_map.get(&val) {
            return idx;
        }
        let idx = u16::try_from(self.consts.len()).expect("too many cold constants");
        self.consts.push(val);
        self.const_map.insert(val, idx);
        idx
    }

    /// Interns a 128-bit constant vector and returns its byte offset in `vec_consts`.
    fn intern_vec_const(&mut self, vec_idx: u32) -> usize {
        if let Some(&off) = self.vec_const_map.get(&vec_idx) {
            return off;
        }
        let off = self.vec_consts.len();
        self.vec_consts.extend_from_slice(&self.f.vectors[vec_idx as usize].to_le_bytes());
        self.vec_const_map.insert(vec_idx, off);
        off
    }

    /// Describes where `v` is located for cold exit / helper / slow memory descriptors.
    fn cold_loc(&mut self, v: Value) -> (u8, u16) {
        match self.scratch.locs[v.0 as usize] {
            VLoc::VReg(s) => (LOC_VREG, u16::from(s)),
            VLoc::Pin0 => (LOC_PIN0, 0),
            VLoc::Pin1 => (LOC_PIN1, 0),
            VLoc::Const(c) => (LOC_CONST, self.intern_const(c)),
            VLoc::Vec(s) => (LOC_VEC, u16::from(s)),
            VLoc::VecConst(vi) => {
                let off = self.intern_vec_const(vi);
                (LOC_CONST, (off / 16) as u16)
            }
            VLoc::Dead | VLoc::ColdOnly => (LOC_NONE, 0),
        }
    }

    /// Like `cold_loc`, but also emits `CColdEval` entries for `VLoc::ColdOnly` expressions.
    fn cold_loc_eval(&mut self, v: Value, eval_start: usize, eval_map: &mut HashMap<Value, u16>) -> (u8, u16) {
        if self.scratch.locs[v.0 as usize] != VLoc::ColdOnly {
            return self.cold_loc(v);
        }
        if let Some(&idx) = eval_map.get(&v) {
            return (LOC_EVAL, idx);
        }
        let inst = *self.f.inst(v);
        let to = inst.ty.unwrap();
        let (kind, flags, a_v, b_v, c_v) = match inst.op {
            IrOp::Cast(Cast::ZExt, a) => (0u8, 0u8, a, None, None),
            IrOp::Cast(Cast::SExt, a) => {
                let from = self.f.inst(a).ty.unwrap();
                let fl = match (from, to) {
                    (Type::I1, Type::I32) => 0u8,
                    (Type::I1, Type::I64) => 1,
                    _ => 2,
                };
                (1, fl, a, None, None)
            }
            IrOp::Cast(Cast::Trunc, a) => (2, u8::from(to != Type::I1), a, None, None),
            IrOp::Cast(Cast::FToF, a) => (3, u8::from(to == Type::I32), a, None, None),
            IrOp::Cast(Cast::FWiden, a) => (4, 0, a, None, None),
            IrOp::Cast(Cast::FCut, a) => (5, 0, a, None, None),
            IrOp::Cast(Cast::SToF, a) => {
                let from = self.f.inst(a).ty.unwrap();
                let fl = u8::from(from == Type::I64) | (u8::from(to == Type::I64) << 1);
                (6, fl, a, None, None)
            }
            IrOp::Cast(Cast::FToS, a) => {
                let from = self.f.inst(a).ty.unwrap();
                let fl = u8::from(from == Type::I64) | (u8::from(to == Type::I64) << 1);
                (7, fl, a, None, None)
            }
            IrOp::Un(op, a) => {
                let wide = to == Type::I64;
                let fl = match (op, wide) {
                    (Un::Clz, false) => 0u8,
                    (Un::Clz, true) => 1,
                    (Un::SExt8, false) => 2,
                    (Un::SExt16, false) => 3,
                    (Un::SExt8, true) => 4,
                    (Un::SExt16, true) => 5,
                    _ => unreachable!(),
                };
                (8, fl, a, None, None)
            }
            IrOp::Bin(op, a, b) => {
                let k = if to == Type::I64 { 10u8 } else { 9u8 };
                let fl = match op {
                    Bin::Add => 0u8,
                    Bin::Sub => 1,
                    Bin::Mul => 2,
                    Bin::And => 3,
                    Bin::Or => 4,
                    Bin::Xor => 5,
                    Bin::Shl => 6,
                    Bin::ShrS => 7,
                    Bin::ShrU => 8,
                    Bin::Rotr => 9,
                    _ => unreachable!(),
                };
                (k, fl, a, Some(b), None)
            }
            IrOp::Cmp(op, a, b) => {
                let k = if self.f.inst(a).ty == Some(Type::I64) { 12u8 } else { 11u8 };
                (k, cmp_code(op), a, Some(b), None)
            }
            IrOp::Select(cond, a, b) => (13, 0, cond, Some(a), Some(b)),
            _ => unreachable!("unexpected cold_only op {:?}", inst.op),
        };
        let (a_kind, a_slot) = self.cold_loc_eval(a_v, eval_start, eval_map);
        let (b_kind, b_slot) = match b_v {
            Some(bv) => self.cold_loc_eval(bv, eval_start, eval_map),
            None => (LOC_NONE, 0),
        };
        let (c_kind, c_slot) = match c_v {
            Some(cv) => self.cold_loc_eval(cv, eval_start, eval_map),
            None => (LOC_NONE, 0),
        };
        let local_idx = u16::try_from(self.evals.len() - eval_start).expect("too many cold evals");
        self.evals.push(CColdEval { kind, flags, a_kind, b_kind, c_kind, _pad: 0, a_slot, b_slot, c_slot, _pad2: 0 });
        eval_map.insert(v, local_idx);
        (LOC_EVAL, local_idx)
    }

    fn ty_code(ty: Type) -> u8 {
        match ty {
            Type::I1 => 0,
            Type::I32 => 1,
            Type::I64 => 2,
            Type::V128 => 3,
        }
    }

    /// Builds a `CColdExit` + `Exit` pair for `snap` and returns its index in `self.cold`.
    fn add_cold_exit(&mut self, why: Why, snap: Snap) -> usize {
        let (s, map) = self.f.snap(snap);
        let write_start = self.writes.len();
        let eval_start = self.evals.len();
        let mut eval_map = HashMap::new();
        let pin_regs = self.setup.tuning.pinned;
        let guest = &self.setup.setup.guest;
        for &(r, v) in map {
            let d = &guest.regs[r.0 as usize];
            let (loc_kind, slot) = self.cold_loc_eval(v, eval_start, &mut eval_map);
            let pin_idx = if pin_regs[0] == Some(r) {
                1
            } else if pin_regs[1] == Some(r) {
                2
            } else {
                0
            };
            self.writes.push(CRegWrite {
                state_off: d.offset,
                reg_ty: Self::ty_code(d.ty),
                loc_kind,
                slot,
                pin_idx,
                _pad: [0; 3],
            });
        }
        let write_count = (self.writes.len() - write_start) as u32;

        let (pc_const, pc_loc_kind, pc_slot) = match s.pc {
            Pc::Const(p) => (Some(p), LOC_NONE, 0),
            Pc::Value(v) => {
                let (k, sl) = self.cold_loc_eval(v, eval_start, &mut eval_map);
                (None, k, sl)
            }
        };
        let (next_const, next_loc_kind, next_slot) = match s.next {
            None => (Some(NO_NEXT), LOC_NONE, 0),
            Some(Pc::Const(p)) => (Some(p), LOC_NONE, 0),
            Some(Pc::Value(v)) => {
                let (k, sl) = self.cold_loc_eval(v, eval_start, &mut eval_map);
                (None, k, sl)
            }
        };
        let eval_count = (self.evals.len() - eval_start) as u32;

        let idx = self.cold.len();
        self.exits.push(Exit { why, pc: pc_const, next: next_const, cycles: s.cycles });
        self.cold.push(CColdExit {
            writes: write_start as *const CRegWrite,
            evals: eval_start as *const CColdEval,
            write_count,
            eval_count,
            pc_loc_kind,
            next_loc_kind,
            pc_slot,
            next_slot,
            ..Default::default()
        });
        idx
    }

    fn add_cold_stub(&mut self, cold_idx: usize) -> usize {
        let id = self.cold_stubs.len();
        self.cold_stubs.push(ColdStub { cold_idx, word_pos: 0 });
        id
    }

    /// Ensures `v` is in a scalar `vregs` slot (returning that slot; uses `scratch` if `v` is Const/Pin).
    fn ensure_vreg(&mut self, v: Value, scratch: u8) -> u8 {
        match self.scratch.locs[v.0 as usize] {
            VLoc::VReg(s) => s,
            VLoc::Pin0 => {
                self.push_op(enc(Op::MovP0ToV, scratch, 0, 0));
                scratch
            }
            VLoc::Pin1 => {
                self.push_op(enc(Op::MovP1ToV, scratch, 0, 0));
                scratch
            }
            VLoc::Const(c) => {
                self.emit_const_to_v(scratch, c);
                scratch
            }
            VLoc::Dead | VLoc::ColdOnly | VLoc::Vec(_) | VLoc::VecConst(_) => {
                unreachable!("expected scalar value v{}", v.0)
            }
        }
    }

    fn ensure_vec(&mut self, v: Value, scratch: u8) -> u8 {
        match self.scratch.locs[v.0 as usize] {
            VLoc::Vec(s) => s,
            VLoc::VecConst(vi) => {
                let off = self.intern_vec_const(vi);
                self.push_op(enc(Op::VecConst, scratch, 0, 0));
                let p = self.code.len();
                self.code.push(0);
                self.vec_const_patches.push((p, off));
                scratch
            }
            _ => unreachable!("expected vector value v{}", v.0),
        }
    }

    fn emit_const_to_v(&mut self, dst: u8, c: u64) {
        if c <= u32::MAX as u64 {
            self.push_op(enc(Op::Const32ToV, dst, 0, c as u32));
        } else {
            self.push_op(enc(Op::Const64ToV, dst, 0, 0));
            self.code.push(c);
        }
        self.live_acc_i = None;
    }

    fn vreg_dst(&self, v: Value) -> u8 {
        match self.scratch.locs[v.0 as usize] {
            VLoc::VReg(s) => s,
            _ => unreachable!("expected VReg dst for v{}", v.0),
        }
    }

    fn vec_dst(&self, v: Value) -> u8 {
        match self.scratch.locs[v.0 as usize] {
            VLoc::Vec(s) => s,
            _ => unreachable!("expected Vec dst for v{}", v.0),
        }
    }

    fn const_val(&self, v: Value) -> Option<u64> {
        match self.scratch.locs[v.0 as usize] {
            VLoc::Const(c) => Some(c),
            _ => None,
        }
    }

    /// True if `v` is an `Op::Cmp` defined in `b` whose ONLY use is the branch terminator.
    fn is_single_use(&self, v: Value) -> bool {
        self.scratch.uses[v.0 as usize] == 1 && self.scratch.snap_or_edge_uses[v.0 as usize] == 0
    }

    /// True if `v` is a `Get(r)` that reads directly from `pin0`/`pin1` or a shadowed `vregs` slot (0 instructions).
    fn is_elided_get(&self, v: Value) -> bool {
        if let IrOp::Get(r) = self.f.inst(v).op {
            matches!(self.scratch.locs[v.0 as usize], VLoc::Pin0 | VLoc::Pin1)
                || self.setup.reg_shadow[r.0 as usize].is_some_and(|s| self.scratch.locs[v.0 as usize] == VLoc::VReg(s))
        } else {
            false
        }
    }
}

fn cmp_code(op: Cmp) -> u8 {
    match op {
        Cmp::Eq => 0,
        Cmp::Ne => 1,
        Cmp::SLt => 2,
        Cmp::SLe => 3,
        Cmp::ULt => 4,
        Cmp::ULe => 5,
        Cmp::FEq => 6,
        Cmp::FLt => 7,
        Cmp::FLe => 8,
        Cmp::FUn => 9,
    }
}

fn vbin_code(op: VBin) -> u8 {
    match op {
        VBin::Add => 0,
        VBin::Sub => 1,
        VBin::Mul => 2,
        VBin::MulLowS => 3,
        VBin::MulLowU => 4,
        VBin::MinS => 5,
        VBin::MinU => 6,
        VBin::MaxS => 7,
        VBin::MaxU => 8,
        VBin::Eq => 9,
        VBin::GtS => 10,
        VBin::Shl => 11,
        VBin::ShrU => 12,
        VBin::FAdd => 13,
        VBin::FSub => 14,
        VBin::FMul => 15,
        VBin::FDiv => 16,
        VBin::FMin => 17,
        VBin::FMax => 18,
        VBin::FEq => 19,
        VBin::FLt => 20,
        VBin::FLe => 21,
        VBin::FUn => 22,
    }
}

fn vun_code(op: VUn) -> u8 {
    match op {
        VUn::Abs => 0,
        VUn::WidenS => 1,
        VUn::WidenU => 2,
        VUn::FSqrt => 3,
        VUn::FNearest => 4,
        VUn::FTrunc => 5,
        VUn::FCeil => 6,
        VUn::FFloor => 7,
        VUn::SToF => 8,
        VUn::FToS => 9,
    }
}

fn vshift_code(op: VShift) -> u8 {
    match op {
        VShift::Shl => 0,
        VShift::ShrS => 1,
        VShift::ShrU => 2,
    }
}

/// Public helper for custom superinstruction matchers to encode an 8-byte word.
pub fn encode_custom(op_id: u16, a: u8, b: u8, imm32: u32) -> u64 {
    enc_raw(op_id, a, b, imm32)
}
