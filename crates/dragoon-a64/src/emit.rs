//! Allocated AArch64 machine instructions to bytes, plus exit tables and literal pools.

use crate::Own;
use crate::asm::*;
use crate::exits::{
    CLEAN_STOP, COUNT, Cold, DEEP, EXTENDED, FTEMP, FTEMP2, Kind, Nan, NanOp, Place, RAM, RETURN, STATE, Stubs, TEMP,
    TEMP2, calls, frame, probe,
};
use crate::lower::{
    Code, Cond, M, Plan, Range, Stored, Target, Test, VBitOp, bias, fails, host_order, needs, plan, range,
};
use crate::shuffle::{VPerm1, VPerm2};
use dragoon_ir::guest::{Base, ByteMap, Reg};
use dragoon_ir::ir::{Access, Ask, Cast, Function, Lane, Leave, Op, Pc, Snap, Type, VBin, VShift, VUn, Value};
use dragoon_runtime::{Direct, Exit, Hashed, Links, NO_NEXT, Why, layout};
use regalloc2::{Allocation, AllocationKind, Block, Edit, Inst, InstOrEdit, Output, ProgPoint, RegClass};

pub(crate) type Shared = fn(&Stubs) -> usize;

/// Output of emitting one region.
#[derive(Default)]
pub(crate) struct Emitted {
    pub asm: Asm,
    pub cold: Vec<Cold>,
    pub map: Vec<(u16, Place)>,
    pub constants: Vec<u64>,
    /// Start of the 4-instruction `movz`/`movk` loading `&Tables`.
    pub pointer: usize,
    /// Offset of the `b stubs.leave` (or 4-instruction `movz`/`movk` when `far_stubs`).
    pub stub: usize,
    pub extra: i32,
    /// `(faulting_insn_offset, cold_exit_start_offset)`.
    pub faults: Vec<(usize, usize)>,
    /// `(pc, patch_offset, cold_exit_start_offset, is_call)`.
    pub jumps: Vec<(u64, usize, usize, bool)>,
    /// `(pc, patch_offset)` for guest-call landings; own entries come first.
    pub landings: Vec<(u64, usize)>,
    pub own: usize,
    pub entries: Vec<(u64, usize)>,
    /// `(exit, patch_offset_of_movz_movk)` for helper calls.
    pub calls: Vec<(Exit, usize)>,
    /// `(patch_offset, is_call, which_stub)` for calls/jumps to shared stubs.
    pub shared: Vec<(usize, bool, Shared)>,
}

#[derive(Clone, Copy, Debug)]
enum Rare {
    Deep,
    Widen(u8, u8, bool),
    Cut(u8, u8),
    Fma { sub: bool, to: u8, from: [u8; 3], second: Fixup },
    Nan { what: Nan, then_cvt_to: Option<u8> },
}

/// Effective memory address with optional un-materialized displacement or scaled index.
#[derive(Clone, Copy, Debug)]
enum Addr {
    Off(u8, i64),
    Reg(u8, u8, Extend, bool),
    /// `base + idx` (or shifted `idx`) plus `disp`.
    Full(u8, u8, u8, i64),
}

struct Emit<'a> {
    s: &'a Own,
    f: &'a Function,
    c: &'a Code,
    out: Emitted,
    far_jumps: bool,
    far_stubs: bool,
    /// `(ldr_lit_q_fixup, pool_index)`.
    pool: Vec<(Fixup, u32)>,
    /// Pending jump-target literal slots (only populated when `far_jumps`).
    /// Each entry is `(ldr_lit_x_fixup, slot_kind)`.
    slots: Vec<(Fixup, SlotKind)>,
    exits: Vec<(Fixup, u32)>,
    jumps: Vec<(Fixup, usize)>,
    search_fixups: Vec<Fixup>,
    blocks: Vec<usize>,
    rare: Vec<(Fixup, Rare, usize)>,
    large: Vec<(i64, bool, u128)>,
    unbias: i64,
    ticked: bool,
    back: Vec<(u64, usize)>,
    falls: Option<usize>,
    uses_floats: bool,
}

#[derive(Clone, Copy)]
enum SlotKind {
    Jump(usize),
    Landing(usize),
}

const UNKNOWN: usize = usize::MAX;

pub(crate) fn emit(
    s: &Own,
    f: &Function,
    c: &Code,
    o: &Output,
    base: usize,
    far_jumps: bool,
    far_stubs: bool,
) -> Emitted {
    let extra = (o.num_spillslots * 8).saturating_sub(frame(s) as usize).next_multiple_of(16) as i32;
    let unbias = bias(s).map_or(0, |b| -b);
    let out = Emitted { extra, asm: Asm { base: Some(base), ..Asm::default() }, ..Emitted::default() };
    let mut e = Emit {
        s,
        f,
        c,
        out,
        far_jumps,
        far_stubs,
        pool: vec![],
        slots: vec![],
        exits: vec![],
        jumps: vec![],
        search_fixups: vec![],
        blocks: vec![UNKNOWN; c.blocks.len()],
        rare: vec![],
        large: vec![],
        unbias,
        ticked: false,
        back: vec![],
        falls: None,
        uses_floats: false,
    };

    // Elide empty critical-edge split blocks that received no register moves.
    let mut target: Vec<usize> = (0..c.blocks.len()).collect();
    for (b, block) in c.blocks.iter().enumerate().filter(|(_, b)| b.edge && b.insts.1 - b.insts.0 == 1) {
        let at = ProgPoint::before(Inst::new(block.insts.0 as usize));
        let from = o.edits.partition_point(|e| e.0 < at);
        let moves = o.edits[from..].iter().take_while(|e| e.0.inst() == at.inst());
        if moves.into_iter().all(|(_, Edit::Move { from, to })| from == to) {
            target[b] = c.succs(b)[0].index();
        }
    }
    let mut kept: Vec<usize> = (0..c.blocks.len()).filter(|&b| target[b] == b).collect();
    // Place blocks that have never run at the end of the region.
    kept[1..].sort_by_key(|&b| c.blocks[b].note.is_some());
    let pcs = f.entries();
    let bare = matches!(c.insts[range(c.blocks[0].insts)], [M::Enter]);
    if bare && s.layout.limit().is_some() {
        e.back = pcs.iter().zip(c.succs(0)).map(|(&pc, to)| (pc, target[to.index()])).collect();
    }
    let straight = bare && extra == 0;
    order_hot(&mut kept, c, &target, &e.back, straight);

    let mut block = |b: usize, entry: usize, after: Option<usize>| {
        e.blocks[b] = e.out.asm.here();
        e.ticked = false;
        if b == 0 && extra > 0 {
            probe(e.asm(), extra);
            e.asm().add_const(true, SP, SP, -i64::from(extra), TEMP2);
        }
        if let Some(note) = c.blocks[b].note.filter(|_| !c.blocks[b].edge) {
            e.asm().addr(TEMP, note.byte);
            e.asm().ldst_uoff(1, true, false, false, false, TEMP2, TEMP, 0);
            assert!(e.asm().logic_imm(Logic::Orr, false, TEMP2, TEMP2, 1u64 << note.bit));
            e.asm().ldst_uoff(1, false, false, false, false, TEMP2, TEMP, 0);
        }
        for x in o.block_insts_and_edits(c, Block::new(b)) {
            match x {
                InstOrEdit::Edit(Edit::Move { from, to }) => {
                    if from.as_reg().is_some_and(|r| r.class() == RegClass::Float)
                        || to.as_reg().is_some_and(|r| r.class() == RegClass::Float)
                    {
                        e.uses_floats = true;
                    }
                    e.shuffle(*from, *to);
                }
                InstOrEdit::Inst(i) => {
                    let allocs = o.inst_allocs(i);
                    if !e.uses_floats && allocs.iter().any(|a| a.as_reg().is_some_and(|r| r.class() == RegClass::Float))
                    {
                        e.uses_floats = true;
                    }
                    match c.insts[i.index()] {
                        M::Jump | M::Enter => {
                            let to = target[c.succs(b)[entry].index()];
                            if Some(to) != after {
                                e.jump_uncond(to);
                            }
                        }
                        M::Branch(cond) => {
                            let [t, u] = [0, 1].map(|i| target[c.succs(b)[i].index()]);
                            if Some(t) == after {
                                e.branch_cond(&cond, true, allocs, u);
                            } else {
                                e.branch_cond(&cond, false, allocs, t);
                                if Some(u) != after {
                                    e.jump_uncond(u);
                                }
                            }
                        }
                        m => e.inst(m, allocs),
                    }
                }
            }
        }
        if let Some(to) = e.falls.take().filter(|&to| Some(to) != after) {
            e.jump_uncond(to);
        }
        e.blocks[b]
    };

    let mut entries = vec![];
    if !straight {
        entries.push((pcs[0], block(0, 0, kept.get(1).copied())));
    }
    for (i, &b) in kept.iter().enumerate().skip(1) {
        block(b, 0, kept.get(i + 1).copied());
    }
    if !straight {
        entries.extend(pcs.iter().enumerate().skip(1).map(|(i, &pc)| (pc, block(0, i, None))));
    } else {
        entries = pcs.iter().zip(c.succs(0)).map(|(&pc, to)| (pc, e.blocks[target[to.index()]])).collect();
    }
    e.out.entries = entries;
    e.land();
    e.finish()
}

fn int(a: Allocation) -> u8 {
    a.as_reg().filter(|r| r.class() == RegClass::Int).unwrap().hw_enc() as u8
}

fn order_hot(kept: &mut [usize], c: &Code, target: &[usize], back: &[(u64, usize)], straight: bool) {
    let start = usize::from(straight);
    let hot_rest = kept[1..].iter().take_while(|&&b| c.blocks[b].note.is_none()).count();
    let end = 1 + hot_rest;
    let hot = &mut kept[start..end];
    if hot.len() <= 2 || !hot.iter().any(|&b| c.blocks[b].weight != 0) {
        return;
    }
    let mut hot_idx = vec![usize::MAX; c.blocks.len()];
    for (i, &b) in hot.iter().enumerate() {
        hot_idx[b] = i;
    }

    let blocks: Vec<layout::Block> = hot
        .iter()
        .map(|&b| {
            let insts = (c.blocks[b].insts.1 - c.blocks[b].insts.0).max(1);
            layout::Block { size: insts * 4, weight: c.blocks[b].weight }
        })
        .collect();

    let mut edges = Vec::with_capacity(hot.len() * 2);
    for (u_pos, &b) in hot.iter().enumerate() {
        let end = c.blocks[b].insts.1 as usize;
        if end == c.blocks[b].insts.0 as usize {
            continue;
        }
        let own_w = c.blocks[b].weight;
        let base_w = own_w.max(1);
        match c.insts[end - 1] {
            M::Jump | M::Enter => {
                let to = target[c.succs(b)[0].index()];
                let v = hot_idx[to];
                if v != usize::MAX {
                    let w = if own_w > 0 { own_w } else { c.blocks[to].weight.max(1) };
                    edges.push(layout::Edge { from: u_pos as u32, to: v as u32, weight: w });
                }
            }
            M::Branch(_) => {
                let [t, u] = [0, 1].map(|i| target[c.succs(b)[i].index()]);
                let [vt, vu] = [hot_idx[t], hot_idx[u]];
                match (vt != usize::MAX, vu != usize::MAX) {
                    (true, false) => {
                        edges.push(layout::Edge { from: u_pos as u32, to: vt as u32, weight: base_w });
                    }
                    (false, true) => {
                        edges.push(layout::Edge { from: u_pos as u32, to: vu as u32, weight: base_w });
                    }
                    (true, true) => {
                        let [wt_raw, wu_raw] = [c.blocks[t].weight, c.blocks[u].weight];
                        let (wt, wu) = if wt_raw > 0 || wu_raw > 0 {
                            if own_w > 0 {
                                let sum = u64::from(wt_raw) + u64::from(wu_raw);
                                let wt = ((u64::from(own_w) * u64::from(wt_raw) + sum / 2) / sum).max(1) as u32;
                                let wu = ((u64::from(own_w) * u64::from(wu_raw) + sum / 2) / sum).max(1) as u32;
                                (wt, wu)
                            } else {
                                (wt_raw.max(1), wu_raw.max(1))
                            }
                        } else if vt <= u_pos && vu > u_pos {
                            ((base_w * 4 / 5).max(1), (base_w / 5).max(1))
                        } else if vu <= u_pos && vt > u_pos {
                            ((base_w / 5).max(1), (base_w * 4 / 5).max(1))
                        } else {
                            ((base_w * 35 / 100).max(1), (base_w * 65 / 100).max(1))
                        };
                        edges.push(layout::Edge { from: u_pos as u32, to: vt as u32, weight: wt });
                        edges.push(layout::Edge { from: u_pos as u32, to: vu as u32, weight: wu });
                    }
                    (false, false) => {}
                }
            }
            M::Leave(Leave::Call(ret_pc), _) if !back.is_empty() => {
                if let Some(&(_, to)) = back.iter().find(|&&(pc, _)| pc == ret_pc) {
                    let v = hot_idx[to];
                    if v != usize::MAX {
                        edges.push(layout::Edge { from: u_pos as u32, to: v as u32, weight: (base_w * 4 / 5).max(1) });
                    }
                }
            }
            _ => {}
        }
    }

    let perm = layout::order(&blocks, &edges, !straight);
    let snapshot: Vec<usize> = hot.to_vec();
    for (dst, src_idx) in hot.iter_mut().zip(perm) {
        *dst = snapshot[src_idx];
    }
}

fn float(a: Allocation) -> u8 {
    a.as_reg().filter(|r| r.class() == RegClass::Float).unwrap().hw_enc() as u8
}

fn slot_off(a: Allocation) -> i64 {
    a.as_stack().unwrap().index() as i64 * 8
}

fn place(a: Allocation) -> Place {
    match a.kind() {
        AllocationKind::Stack => Place::slot(a.as_stack().unwrap().index()),
        _ => match a.as_reg().unwrap() {
            r if r.class() == RegClass::Int => Place::int(r.hw_enc() as u8),
            r => Place::float(r.hw_enc() as u8),
        },
    }
}

impl Emit<'_> {
    fn asm(&mut self) -> &mut Asm {
        &mut self.out.asm
    }

    fn shuffle(&mut self, from: Allocation, to: Allocation) {
        let vectors = self.c.vectors;
        let a = &mut self.out.asm;
        match (from.as_reg(), to.as_reg()) {
            _ if from == to => {}
            (Some(x), Some(_)) if x.class() == RegClass::Int => a.mov(true, int(to), int(from)),
            (Some(_), Some(_)) if vectors => a.vmov(float(to), float(from)),
            (Some(_), Some(_)) => a.fmov_scalar(true, float(to), float(from)),
            (Some(x), None) if x.class() == RegClass::Int => a.str(8, int(from), SP, slot_off(to), TEMP2),
            (Some(_), None) => {
                let bytes = if vectors { 16 } else { 8 };
                a.ldst_off(bytes, false, false, bytes == 8, true, float(from), SP, slot_off(to), TEMP2);
            }
            (None, Some(x)) if x.class() == RegClass::Int => a.ldr(true, int(to), SP, slot_off(from), TEMP2),
            (None, Some(_)) => {
                let bytes = if vectors { 16 } else { 8 };
                a.ldst_off(bytes, true, false, bytes == 8, true, float(to), SP, slot_off(from), TEMP2);
            }
            (None, None) => unreachable!("the allocator makes no stack-to-stack move"),
        }
    }

    fn emit_jump(&mut self, fix: Fixup, to: usize) {
        if self.blocks[to] != UNKNOWN {
            self.out.asm.patch(fix, self.blocks[to]);
        } else {
            self.jumps.push((fix, to));
        }
    }

    fn jump_uncond(&mut self, to: usize) {
        let fix = self.out.asm.b();
        self.emit_jump(fix, to);
    }

    fn branch_cond(&mut self, c: &Cond, invert: bool, regs: &[Allocation], to: usize) {
        let cc = if invert { c.cc.not() } else { c.cc };
        if let Test::Imm(wide, 0) = c.test
            && matches!(cc, Cc::Eq | Cc::Ne)
        {
            let r = int(regs[0]);
            let fix = if cc == Cc::Eq { self.asm().cbz(wide, r) } else { self.asm().cbnz(wide, r) };
            self.emit_jump(fix, to);
            return;
        }
        self.test(c, regs);
        let fix = self.asm().b_cc(cc);
        self.emit_jump(fix, to);
    }

    fn cold(&mut self, cc: Option<Cc>) {
        let fix = match cc {
            Some(cc) => self.asm().b_cc(cc),
            None => self.asm().b(),
        };
        let exit = self.out.cold.len() as u32;
        self.exits.push((fix, exit));
    }

    fn cold_fix(&mut self, fix: Fixup) {
        let exit = self.out.cold.len() as u32;
        self.exits.push((fix, exit));
    }

    fn call_shared(&mut self, which: Shared) {
        let save_lr = calls(self.s).is_some();
        if save_lr {
            self.asm().stp_x_pre(LR, XZR, SP, -16);
        }
        if self.far_stubs {
            let at = self.asm().imm64_patchable(TEMP2);
            self.out.shared.push((at, true, which));
            self.asm().blr(TEMP2);
        } else {
            let fix = self.asm().bl();
            self.out.shared.push((fix.at, true, which));
        }
        if save_lr {
            self.asm().ldp_x_post(LR, XZR, SP, 16);
        }
    }

    fn jump_shared(&mut self, which: Shared) -> usize {
        if self.far_stubs {
            let at = self.asm().imm64_patchable(TEMP2);
            self.asm().br(TEMP2);
            self.out.shared.push((at, false, which));
            at
        } else {
            let fix = self.asm().b();
            self.out.shared.push((fix.at, false, which));
            fix.at
        }
    }

    fn test(&mut self, c: &Cond, regs: &[Allocation]) {
        let a = &mut self.out.asm;
        match c.test {
            Test::Regs(wide) => a.cmp(wide, int(regs[0]), int(regs[1])),
            Test::Imm(wide, x) => a.cmp_const(wide, int(regs[0]), x, TEMP2),
            Test::Float(double) => a.fcmp(double, float(regs[0]), float(regs[1])),
        }
    }

    // ---- Exits & state writeback ----

    fn constant(&self, v: Value) -> Option<u64> {
        self.f.constant(v)
    }

    fn vector(&self, v: Value) -> Option<u128> {
        if let Op::Vector(i) = self.f.inst(v).op { Some(self.f.vectors[i as usize]) } else { None }
    }

    fn fixed_wide(&mut self, x: u128) -> Place {
        self.out.constants.extend([x as u64, (x >> 64) as u64]);
        Place::constant(self.out.constants.len() - 2)
    }

    fn fixed(&mut self, x: u64) -> Place {
        let list = &mut self.out.constants;
        let recent = list.len().saturating_sub(8);
        let i = list[recent..].iter().position(|&y| y == x).map_or(list.len(), |i| recent + i);
        if i == list.len() {
            list.push(x);
        }
        Place::constant(i)
    }

    fn exit(&mut self, s: Snap, kind: Kind, regs: &[Allocation]) {
        let (snap, map) = self.f.snap(s);
        let mut regs = regs.iter().copied();
        let mut pc = |e: &mut Self, pc| match pc {
            None => Place::NONE,
            Some(Pc::Value(_)) => place(regs.next().unwrap()),
            Some(Pc::Const(x)) => e.fixed(x),
        };
        let (pc, next) = (pc(self, Some(snap.pc)), pc(self, snap.next));
        let from = self.out.map.len();
        for &(Reg(r), v) in map {
            let (v, part) = self.source(v);
            let p = match (self.constant(v), self.vector(v)) {
                (Some(x), _) => self.fixed(x),
                (_, Some(x)) => self.fixed_wide(x),
                _ => place(regs.next().unwrap()),
            };
            self.out.map.push((r + part, p));
        }
        let resume = self.out.asm.here() as u32;
        self.out.cold.push(Cold {
            kind,
            map: from as u32,
            n: map.len() as u16,
            pc,
            next,
            cycles: snap.cycles,
            done: false,
            faults: false,
            resume,
        });
    }

    fn source(&self, v: Value) -> (Value, u16) {
        let from = self.c.source(self.f, v);
        let part = if from == v {
            0
        } else {
            match self.f.inst(v).op {
                Op::Cast(Cast::FToF, _) => EXTENDED[0],
                Op::Cast(Cast::FWiden, _) => EXTENDED[1],
                _ => match self.f.inst(from).ty {
                    Some(Type::I32) => EXTENDED[0],
                    _ => EXTENDED[1],
                },
            }
        };
        (from, part)
    }

    /// Writes an exit's dirty registers into `state`. Clobbers `FTEMP`, `TEMP2`, and (after reading all `regs`) `free`.
    /// Leaves `last` in `free` if `Some`.
    fn write(&mut self, s: Snap, regs: &[Allocation], free: u8, last: Option<u64>) {
        debug_assert_ne!(free, TEMP2);
        let (snap, map) = self.f.snap(s);
        let mut large = std::mem::take(&mut self.large);
        let mut deferred: Vec<(i64, Value, Allocation)> = vec![];
        let pcs = [Some(snap.pc), snap.next].iter().filter(|pc| matches!(pc, Some(Pc::Value(_)))).count();
        let mut regs = regs[pcs..].iter();
        let mut map = map.iter().peekable();
        while let Some(&(Reg(r), v)) = map.next() {
            let guest = &self.s.guest.regs;
            let d = &guest[r as usize];
            let to = i64::from(d.offset);
            let mut bytes = match d.ty {
                Type::V128 => {
                    let (from, _) = self.source(v);
                    let known = self.constant(from).is_some() || self.vector(from).is_some();
                    let reg = if known { None } else { regs.next().copied() };
                    large.extend(self.write_wide(to, from, reg).map(|x| (to, true, x)));
                    continue;
                }
                Type::I64 if self.c.extended[v.0 as usize] => {
                    deferred.push((to, v, *regs.next().unwrap()));
                    continue;
                }
                Type::I64 => 8,
                Type::I32 => 4,
                Type::I1 => 1,
            };
            let second = map.peek().and_then(|&&(Reg(r2), v2)| {
                let n = &guest[r2 as usize];
                let pair = d.ty == Type::I32 && n.ty == Type::I32 && n.offset == d.offset + 4;
                self.constant(v2).filter(|_| pair)
            });
            if let Some(mut x) = self.constant(v) {
                if let Some(both) = second.map(|y| (y << 32) | (x & 0xffff_ffff)) {
                    (bytes, x) = (8, both);
                    map.next();
                }
                let cut = match bytes {
                    1 => x & 0xff,
                    4 => x & 0xffff_ffff,
                    _ => x,
                };
                if cut == 0 {
                    self.asm().str(bytes, XZR, STATE, to, TEMP2);
                } else {
                    large.push((to, false, u128::from(cut) | (u128::from(bytes) << 120)));
                }
                continue;
            }
            if second == Some(0) && self.c.clean[v.0 as usize] {
                bytes = 8;
                map.next();
            }
            let from = *regs.next().unwrap();
            let a = &mut self.out.asm;
            match from.as_reg() {
                Some(r) if r.class() == RegClass::Int => a.str(bytes, int(from), STATE, to, TEMP2),
                Some(_) => a.ldst_off(bytes, false, false, bytes == 8, true, float(from), STATE, to, TEMP2),
                None if bytes == 1 => {
                    a.ldst_off(1, true, false, false, false, TEMP2, SP, slot_off(from), TEMP2);
                    if Asm::ldst_offset_fits(1, to) {
                        a.str(1, TEMP2, STATE, to, TEMP2);
                    } else {
                        a.fmov_from_gpr(false, FTEMP, TEMP2);
                        a.add_const(true, TEMP2, STATE, to, TEMP2);
                        a.stp_x_pre(X0, XZR, SP, -16);
                        a.fmov_to_gpr(false, X0, FTEMP);
                        a.ldst_uoff(1, false, false, false, false, X0, TEMP2, 0);
                        a.ldp_x_post(X0, XZR, SP, 16);
                    }
                }
                None => {
                    a.ldst_off(bytes, true, false, bytes == 8, true, FTEMP, SP, slot_off(from), TEMP2);
                    a.ldst_off(bytes, false, false, bytes == 8, true, FTEMP, STATE, to, TEMP2);
                }
            }
        }
        if !deferred.is_empty() {
            deferred.sort_by_key(|x| x.1.0);
            let mut prev: Option<Value> = None;
            for (to, v, from) in deferred {
                if prev != Some(v) {
                    let widen = matches!(self.f.inst(v).op, Op::Cast(Cast::FWiden, _));
                    let a = &mut self.out.asm;
                    let src = match from.as_reg() {
                        Some(r) if r.class() == RegClass::Int => {
                            a.fmov_from_gpr(false, FTEMP, int(from));
                            FTEMP
                        }
                        Some(_) => float(from),
                        None => {
                            a.ldst_off(4, true, false, false, true, FTEMP, SP, slot_off(from), TEMP2);
                            FTEMP
                        }
                    };
                    if widen {
                        a.fcmp(false, src, src);
                        let nan = a.b_cc(Cc::Vs);
                        a.fcvt(true, FTEMP, src);
                        let next = a.here();
                        self.rare.push((nan, Rare::Widen(FTEMP, src, true), next));
                    } else {
                        a.fcvt(true, FTEMP, src);
                    }
                    prev = Some(v);
                }
                self.asm().ldst_off(8, false, false, true, true, FTEMP, STATE, to, TEMP2);
            }
        }
        // Now all `regs` (except `regs[0]` pc if `free != regs[0]`) have been consumed; emit constant stores.
        if let Some(i) = large.iter().position(|&(_, wide, x)| !wide && (x >> 120) == 8 && last == Some(x as u64)) {
            large[i..].rotate_left(1);
        }
        let mut has = None;
        let a = &mut self.out.asm;
        for (to, wide, x) in large.drain(..) {
            if !wide {
                let bytes = (x >> 120) as u8;
                let val = x as u64;
                if has != Some(val) {
                    a.imm(free, val);
                    has = Some(val);
                }
                a.str(bytes, free, STATE, to, TEMP2);
                continue;
            }
            let (lo, hi) = (x as u64, (x >> 64) as u64);
            if has != Some(lo) {
                a.imm(free, lo);
                has = Some(lo);
            }
            if hi == lo {
                a.vdup_gpr(3, FTEMP, free);
            } else {
                a.fmov_from_gpr(true, FTEMP, free);
                if hi != 0 {
                    a.imm(free, hi);
                    has = Some(hi);
                    a.vins_gpr(3, FTEMP, 1, free);
                }
            }
            a.ldst_off(16, false, false, false, true, FTEMP, STATE, to, TEMP2);
        }
        if let Some(x) = last
            && has != Some(x)
        {
            a.imm(free, x);
        }
        self.large = large;
    }

    fn write_wide(&mut self, to: i64, v: Value, from: Option<Allocation>) -> Option<u128> {
        let wide = self.f.inst(v).ty != Some(Type::I32);
        let whole = self.f.inst(v).ty == Some(Type::V128);
        let constant = self.vector(v).or(self.constant(v).map(u128::from));
        let zero = self.c.zero[v.0 as usize];
        let a = &mut self.out.asm;
        let mut reg = FTEMP;
        match (constant, from) {
            (Some(0), _) => a.vzero(FTEMP),
            (Some(x), _) => return Some(x),
            (_, Some(from)) => match from.as_reg() {
                Some(r) if r.class() == RegClass::Int => a.fmov_from_gpr(wide, FTEMP, int(from)),
                Some(_) if whole || zero => reg = float(from),
                Some(_) => a.fmov_scalar(wide, FTEMP, float(from)),
                None if whole => a.ldst_off(16, true, false, false, true, FTEMP, SP, slot_off(from), TEMP2),
                None => {
                    let bytes = if wide { 8 } else { 4 };
                    a.ldst_off(bytes, true, false, wide, true, FTEMP, SP, slot_off(from), TEMP2);
                }
            },
            (None, None) => unreachable!(),
        }
        a.ldst_off(16, false, false, false, true, reg, STATE, to, TEMP2);
        None
    }

    /// Emits a patchable jump or call placeholder and records it in `self.out.jumps`.
    fn emit_patchable_jump(&mut self, to: u64, exit: usize, is_call: bool) {
        if self.far_jumps {
            let fix = self.asm().ldr_lit_x(TEMP2);
            if is_call {
                self.asm().blr(TEMP2);
            } else {
                self.asm().br(TEMP2);
            }
            let idx = self.out.jumps.len();
            self.slots.push((fix, SlotKind::Jump(idx)));
            self.out.jumps.push((to, 0, exit, is_call));
        } else {
            let fix = if is_call { self.asm().bl() } else { self.asm().b() };
            self.out.jumps.push((to, fix.at, exit, is_call));
        }
    }

    fn emit_landing(&mut self, pc: u64) {
        if self.far_jumps {
            let fix = self.asm().ldr_lit_x(TEMP2);
            self.asm().br(TEMP2);
            let idx = self.out.landings.len();
            self.slots.push((fix, SlotKind::Landing(idx)));
            self.out.landings.push((pc, 0));
        } else {
            let fix = self.asm().b();
            self.out.landings.push((pc, fix.at));
        }
    }

    fn leave(&mut self, how: Leave, s: Snap, regs: &[Allocation]) {
        let (snap, _) = self.f.snap(s);
        let kind = match how {
            Leave::Jump => Kind::Jump,
            Leave::Call(to) => Kind::Call(self.fixed(to)),
            Leave::Return => Kind::Return,
            Leave::Stop(why) => Kind::Stop(why),
        };
        let extra = self.out.extra;
        let stop = matches!(how, Leave::Stop(_));
        let has_calls = calls(self.s).is_some();
        let back = if let Leave::Call(to) = how { Some(to).filter(|&to| has_calls && to != NO_NEXT) } else { None };
        if let (Some(limit), None, false) = (self.s.layout.limit(), snap.next, stop) {
            return self.quick(kind, back, limit, s, regs);
        }
        if let (Leave::Stop(reason), false, Pc::Const(pc), None) = (how, has_calls, snap.pc, snap.next)
            && self.f.snap(s).1.is_empty()
            && snap.cycles == 0
        {
            let a = &mut self.out.asm;
            if extra > 0 {
                a.add_const(true, SP, SP, i64::from(extra), TEMP2);
            }
            a.imm(X0, pc);
            a.imm(X1, CLEAN_STOP);
            a.imm(X2, u64::from(reason));
            self.jump_shared(|s| s.leave_clean);
            return;
        }
        if let (Leave::Return, true, Pc::Value(_), None) = (how, has_calls, snap.pc, snap.next) {
            self.write(s, regs, TEMP, None);
            self.tick(snap.cycles);
            if extra > 0 {
                self.asm().add_const(true, SP, SP, i64::from(extra), TEMP2);
            }
            self.asm().mov(true, TEMP, int(regs[0]));
            self.asm().ldr(true, TEMP2, SP, 8, X1);
            self.asm().cmp(true, TEMP, TEMP2);
            let miss = self.asm().b_cc(Cc::Ne);
            self.search_fixups.push(miss);
            return self.asm().ret();
        }
        if let (true, Pc::Const(to), None, false) = (self.s.layout.patch, snap.pc, snap.next, stop) {
            self.write(s, regs, TEMP, back);
            self.tick(snap.cycles);
            if extra > 0 {
                self.asm().add_const(true, SP, SP, i64::from(extra), TEMP2);
            }
            let exit = self.out.cold.len();
            if let Some(back) = back {
                self.note(TEMP);
                self.emit_patchable_jump(to, exit, true);
                self.come_back(back);
            } else {
                self.emit_patchable_jump(to, exit, false);
            }
            let pc = self.fixed(to);
            self.out.cold.push(Cold {
                kind,
                map: 0,
                n: 0,
                pc,
                next: Place::NONE,
                cycles: 0,
                done: true,
                faults: false,
                resume: 0,
            });
            return;
        }
        let (Some(links), None, false) = (self.s.layout.links, snap.next, stop) else {
            self.cold(None);
            return self.exit(s, kind, regs);
        };
        let found = match links {
            Links::Hashed(links) => self.hashed(links, snap.pc, regs),
            Links::Direct(links) => match self.direct(links, snap.pc, regs) {
                Some(r) => r,
                None => {
                    self.cold(None);
                    return self.exit(s, kind, regs);
                }
            },
        };
        // `found` is in `TEMP` (`x16`). Preserve it across `write` (which only clobbers `X0`, `TEMP2`, `FTEMP`).
        self.exit(s, kind, regs);
        self.write(s, regs, X0, back);
        self.tick_with(snap.cycles, TEMP2);
        if extra > 0 {
            self.asm().add_const(true, SP, SP, i64::from(extra), TEMP2);
        }
        if let Some(back) = back {
            self.note(X0);
            self.asm().blr(found);
            self.come_back(back);
        } else {
            self.asm().br(found);
        }
    }

    fn quick(&mut self, kind: Kind, back: Option<u64>, limit: i32, s: Snap, regs: &[Allocation]) {
        let pc = self.f.snap(s).0.pc;
        let extra = self.out.extra;
        let returns = matches!(kind, Kind::Return);
        let (to, noted) = match pc {
            Pc::Const(to) => (Err(to), X0),
            Pc::Value(_) => (Ok(int(regs[0])), TEMP),
        };
        self.write(s, regs, noted, back);
        if extra > 0 {
            self.asm().add_const(true, SP, SP, i64::from(extra), TEMP2);
        }
        if let (Ok(to), true) = (to, returns) {
            debug_assert_eq!(to, RETURN);
            self.asm().ldr(true, TEMP2, SP, 8, TEMP);
            self.asm().cmp(true, to, TEMP2);
            let miss = self.asm().b_cc(Cc::Ne);
            self.search_fixups.push(miss);
            return self.asm().ret();
        }
        self.asm().ldr(true, TEMP2, STATE, i64::from(limit), if noted == X0 { X1 } else { X0 });
        self.asm().cmp(true, SP, TEMP2);
        self.cold(Some(Cc::Lo));
        let exit = self.out.cold.len();
        let pc_place = match to {
            Ok(r) => Place::int(r),
            Err(c) => self.fixed(c),
        };
        self.out.cold.push(Cold {
            kind,
            map: 0,
            n: 0,
            pc: pc_place,
            next: Place::NONE,
            cycles: 0,
            done: true,
            faults: false,
            resume: 0,
        });
        match to {
            Err(to) => {
                if back.is_some() {
                    self.asm().stp_x_pre(LR, noted, SP, -16);
                }
                self.emit_patchable_jump(to, exit, back.is_some());
            }
            Ok(to) => {
                let found = self.look_up(to, exit as u32);
                if back.is_some() {
                    self.asm().stp_x_pre(LR, noted, SP, -16);
                    self.asm().blr(found);
                } else {
                    self.asm().br(found);
                }
            }
        }
        if let Some(back) = back {
            self.asm().ldp_x_post(LR, RETURN, SP, 16);
            match self.back.iter().find(|x| x.0 == back) {
                Some(&(_, block)) => {
                    if extra > 0 {
                        self.asm().add_const(true, SP, SP, -i64::from(extra), TEMP2);
                    }
                    self.falls = Some(block);
                }
                None => self.emit_landing(back),
            }
        }
    }

    fn look_up(&mut self, pc: u8, exit: u32) -> u8 {
        let found = if pc == X0 { X1 } else { X0 };
        let a = &mut self.out.asm;
        match self.s.layout.links.expect("no calls without links") {
            Links::Direct(links) if links.twice => {
                a.shift_imm(Shift::Ror, true, found, pc, 34);
                a.cmp_const(false, found, links.start >> 34, TEMP2);
                self.exits.push((a.b_cc(Cc::Ne), exit));
                a.ldst_reg(8, true, false, true, false, found, pc, pc, Extend::Lsl, false);
            }
            Links::Direct(links) => {
                a.add_const(true, found, pc, links.start.wrapping_neg() as i64, TEMP2);
                a.shift_imm(Shift::Ror, true, found, found, links.shift);
                a.cmp_const(true, found, u64::from(links.count), TEMP2);
                self.exits.push((a.b_cc(Cc::Hs), exit));
                a.ldr(true, TEMP2, STATE, i64::from(links.table), TEMP2);
                a.ldst_reg(8, true, false, true, false, found, TEMP2, found, Extend::Lsl, true);
            }
            Links::Hashed(links) => {
                a.shift_imm(Shift::Lsr, true, found, pc, links.shift);
                a.logic_const(Logic::And, false, found, found, (1u64 << links.bits) - 1, TEMP2);
                a.ldr(true, TEMP2, STATE, i64::from(links.table), TEMP2);
                a.add_shifted(true, found, TEMP2, found, Shift::Lsl, 4);
                a.ldst_uoff(8, true, false, true, false, TEMP2, found, 0);
                a.cmp(true, pc, TEMP2);
                self.exits.push((a.b_cc(Cc::Ne), exit));
                a.ldst_uoff(8, true, false, true, false, found, found, 8);
                return found;
            }
        }
        self.exits.push((a.cbz(true, found), exit));
        found
    }

    fn note(&mut self, pc: u8) {
        let a = &mut self.out.asm;
        a.mov_sp(TEMP2, SP);
        assert!(a.logic_imm(Logic::Ands, true, XZR, TEMP2, 1u64 << DEEP));
        let at = a.b_cc(Cc::Eq);
        self.rare.push((at, Rare::Deep, a.here()));
        a.stp_x_pre(LR, pc, SP, -16);
    }

    fn come_back(&mut self, pc: u64) {
        self.asm().ldp_x_post(LR, TEMP, SP, 16);
        self.emit_landing(pc);
    }

    fn land(&mut self) {
        let own = |&(pc, _): &(u64, usize)| self.out.entries.iter().find(|e| e.0 == pc).map(|e| e.1);
        let mut owned = vec![];
        let mut rest = vec![];
        for (idx, item) in self.out.landings.iter().copied().enumerate() {
            if let Some(to) = own(&item) {
                owned.push((idx, item, to));
            } else {
                rest.push((idx, item));
            }
        }
        let mut remap = vec![0usize; self.out.landings.len()];
        let mut new_landings = Vec::with_capacity(self.out.landings.len());
        for (old_idx, item, to) in &owned {
            if !self.far_jumps {
                self.out.asm.patch(Fixup { at: item.1, kind: FixupKind::B26 }, *to);
            }
            remap[*old_idx] = new_landings.len();
            new_landings.push(*item);
        }
        let own_count = new_landings.len();
        for (old_idx, item) in &rest {
            remap[*old_idx] = new_landings.len();
            new_landings.push(*item);
        }
        for (_, kind) in &mut self.slots {
            if let SlotKind::Landing(i) = kind {
                *i = remap[*i];
            }
        }
        self.out.landings = new_landings;
        self.out.own = own_count;
    }

    /// Loads target address into `TEMP` or branches to the next exit. Preserves `regs`.
    fn hashed(&mut self, links: Hashed, pc: Pc, regs: &[Allocation]) -> u8 {
        match pc {
            Pc::Const(pc) => {
                let disp = i64::from(links.index(pc) as i32) * 16;
                self.asm().ldr(true, TEMP, STATE, i64::from(links.table), TEMP2);
                self.asm().add_const(true, TEMP, TEMP, disp, TEMP2);
                self.asm().ldst_uoff(8, true, false, true, false, TEMP2, TEMP, 0);
                // Compare 64-bit `pc` with `TEMP2` without clobbering `regs`.
                if fits_cmp_imm(true, pc) {
                    self.asm().cmp_const(true, TEMP2, pc, TEMP2);
                    self.cold(Some(Cc::Ne));
                } else {
                    self.asm().cmp_const_preserve(TEMP2, pc);
                    self.cold(Some(Cc::Ne));
                }
                self.asm().ldst_uoff(8, true, false, true, false, TEMP, TEMP, 8);
            }
            Pc::Value(_) => {
                let pc = int(regs[0]);
                self.asm().shift_imm(Shift::Lsr, true, TEMP, pc, links.shift);
                self.asm().logic_const(Logic::And, false, TEMP, TEMP, (1u64 << links.bits) - 1, TEMP2);
                self.asm().ldr(true, TEMP2, STATE, i64::from(links.table), TEMP2);
                self.asm().add_shifted(true, TEMP, TEMP2, TEMP, Shift::Lsl, 4);
                self.asm().ldst_uoff(8, true, false, true, false, TEMP2, TEMP, 0);
                self.asm().cmp(true, pc, TEMP2);
                self.cold(Some(Cc::Ne));
                self.asm().ldst_uoff(8, true, false, true, false, TEMP, TEMP, 8);
            }
        }
        TEMP
    }

    fn direct(&mut self, links: Direct, pc: Pc, regs: &[Allocation]) -> Option<u8> {
        match pc {
            Pc::Const(pc) => {
                let disp = i64::try_from(links.index(pc)? * 8).ok()?;
                self.asm().ldr(true, TEMP, STATE, i64::from(links.table), TEMP2);
                self.asm().ldr(true, TEMP, TEMP, disp, TEMP2);
            }
            Pc::Value(v) => {
                let (pc_reg, wide) = (int(regs[0]), self.f.inst(v).ty == Some(Type::I64));
                self.asm().add_const(wide, TEMP, pc_reg, links.start.wrapping_neg() as i64, TEMP2);
                self.asm().shift_imm(Shift::Ror, wide, TEMP, TEMP, links.shift);
                self.asm().cmp_const(wide, TEMP, u64::from(links.count), TEMP2);
                self.cold(Some(Cc::Hs));
                self.asm().ldr(true, TEMP2, STATE, i64::from(links.table), TEMP2);
                self.asm().ldst_reg(8, true, false, true, false, TEMP, TEMP2, TEMP, Extend::Lsl, true);
            }
        }
        let empty = self.asm().cbz(true, TEMP);
        self.cold_fix(empty);
        Some(TEMP)
    }

    fn late(&mut self, cycles: u32) {
        if let Some(limit) = self.s.layout.limit() {
            self.asm().ldr(true, TEMP, STATE, i64::from(limit), TEMP2);
            self.asm().cmp(true, SP, TEMP);
            return self.cold(Some(Cc::Lo));
        }
        if self.s.layout.counts {
            if !self.ticked || cycles != 0 {
                if let Some((sh, imm)) = encode_add_imm(cycles) {
                    self.asm().cmn_imm(true, COUNT, imm, sh);
                } else {
                    self.asm().imm(TEMP, u64::from(cycles));
                    self.asm().adds_shifted(true, XZR, COUNT, TEMP, Shift::Lsl, 0);
                }
            }
            self.cold(Some(Cc::Gt));
        }
        if let Some(stop) = self.s.layout.stop {
            self.asm().ldst_off(1, true, false, false, false, TEMP, STATE, i64::from(stop), TEMP2);
            let set = self.asm().cbnz(false, TEMP);
            self.cold_fix(set);
        }
    }

    fn tick(&mut self, n: u32) {
        self.tick_with(n, TEMP);
    }

    fn tick_with(&mut self, n: u32, scratch: u8) {
        if n != 0 {
            assert!(self.s.layout.counts, "the region still counts cycles");
            if let Some((sh, imm)) = encode_add_imm(n) {
                self.asm().adds_imm(true, COUNT, COUNT, imm, sh);
            } else {
                self.asm().imm(scratch, u64::from(n));
                self.asm().adds_shifted(true, COUNT, COUNT, scratch, Shift::Lsl, 0);
            }
        }
    }

    // ---- Guest memory ----

    fn subtract(&mut self, wide: bool, rd: u8, base: u8, offset: i32, value: u64) {
        let delta = if wide {
            i64::from(offset).wrapping_sub(value as i64)
        } else {
            i64::from(offset.wrapping_sub(value as i32))
        };
        self.asm().add_const(wide, rd, base, delta, TEMP2);
    }

    fn locate(&mut self, to: &Target, p: &Plan, base: Option<u8>, keep: bool) -> bool {
        let Some(base) = base else { return to.fixed.unwrap().at.is_some() };
        if p.faults {
            if !p.direct {
                self.asm().add_const(true, TEMP, base, i64::from(to.offset), TEMP2);
            }
            return true;
        }
        if p.mask != 0 || !p.direct || keep {
            self.subtract(p.wide, TEMP, base, to.offset, p.value);
        }
        if p.mask != 0 {
            self.asm().tst_const(p.wide, TEMP, p.mask, TEMP2);
            self.cold(Some(Cc::Ne));
        }
        if let Some(mask) = p.cut {
            let use_wide = mask >> 32 != 0;
            self.asm().logic_const(Logic::And, use_wide, TEMP, TEMP, mask, TEMP2);
        }
        true
    }

    fn unbias(&self, space: u8) -> i64 {
        if space == 0 { self.unbias } else { 0 }
    }

    fn table(&self, t: ByteMap, space: u8, pointer: u8) -> (u8, i64) {
        match t.base {
            Base::State => (STATE, i64::from(t.offset)),
            Base::Memory => (pointer, i64::from(t.offset) + self.unbias(space)),
            Base::Zero => unreachable!("only flat memory has Base::Zero tables"),
        }
    }

    fn mark_flat(&mut self, t: ByteMap, addr: Addr, extra_disp: i64) {
        // Compute effective address into `TEMP`, shift right, add `t.offset`, store 1.
        match addr {
            Addr::Off(b, d) => self.asm().add_const(true, TEMP, b, d + extra_disp, TEMP2),
            Addr::Reg(b, i, Extend::Lsl, false) => {
                self.asm().add(true, TEMP, b, i);
                if extra_disp != 0 {
                    self.asm().add_const(true, TEMP, TEMP, extra_disp, TEMP2);
                }
            }
            Addr::Full(b, i, sh, d) => {
                self.asm().add_shifted(true, TEMP, b, i, Shift::Lsl, sh);
                if d + extra_disp != 0 {
                    self.asm().add_const(true, TEMP, TEMP, d + extra_disp, TEMP2);
                }
            }
            Addr::Reg(b, i, ext, _) => {
                self.asm().add_ext(true, TEMP, b, i, ext, 0);
                if extra_disp != 0 {
                    self.asm().add_const(true, TEMP, TEMP, extra_disp, TEMP2);
                }
            }
        }
        self.asm().shift_imm(Shift::Lsr, true, TEMP, TEMP, t.shift);
        self.asm().add_const(true, TEMP, TEMP, i64::from(t.offset), TEMP2);
        self.asm().movz(false, TEMP2, 1, 0);
        self.asm().ldst_uoff(1, false, false, false, false, TEMP2, TEMP, 0);
    }

    /// Computes the host address. Must not clobber `TEMP2`. When `keep_temp` is true, does not assume `TEMP` stays intact
    /// if caller already saved offset in `keep`; actually `host` reads `TEMP` when `!direct && !flat && fixed.is_none()`.
    fn host(&mut self, to: &Target, p: &Plan, base: Option<u8>, index: Option<u8>, pointer: u8, off_reg: u8) -> Addr {
        let space = to.acc.space.0;
        let unbias = self.unbias(space);
        let Some(base) = base else {
            let at = to.fixed.unwrap().at.unwrap() ^ i32::from(p.flip);
            return Addr::Off(pointer, i64::from(at) + unbias);
        };
        if p.flat {
            if let Some(idx) = index {
                let sh = to.index.unwrap_or(0);
                return Addr::Full(base, idx, sh, i64::from(to.offset));
            }
            return Addr::Off(base, i64::from(to.offset));
        }
        if p.direct {
            return Addr::Full(RAM, base, 0, p.direct_disp);
        }
        if p.flip != 0 {
            self.asm().logic_const(Logic::Eor, p.faults, TEMP, off_reg, u64::from(p.flip), TEMP2);
        } else if off_reg != TEMP {
            self.asm().mov(true, TEMP, off_reg);
        }
        let disp = if p.faults {
            let s = &self.s.guest.spaces[space as usize];
            let v = if s.addr == Type::I64 { s.check_value as i64 } else { s.check_value as u32 as i64 };
            unbias - v
        } else {
            i64::from(p.plus) + unbias
        };
        if disp == 0 { Addr::Reg(pointer, TEMP, Extend::Lsl, false) } else { Addr::Full(pointer, TEMP, 0, disp) }
    }

    /// Resolves `addr` so the very next emitted instruction is a single `ldr`/`str`/`ldur`/`stur`.
    /// Uses `scratch` (which may equal the `idx` or `base` only when `addr` holds it already in `scratch`).
    fn prepare_addr(&mut self, bytes: u8, addr: Addr, scratch: u8, aux: u8) -> ResolvedAddr {
        let scale = bytes.trailing_zeros() as u8;
        match addr {
            Addr::Off(b, d) => {
                if Asm::ldst_offset_fits(bytes, d) {
                    ResolvedAddr::Off(b, d)
                } else {
                    if b == scratch {
                        self.asm().add_const(true, scratch, b, d, aux);
                    } else {
                        self.asm().add_const(true, scratch, b, d, scratch);
                    }
                    ResolvedAddr::Off(scratch, 0)
                }
            }
            Addr::Reg(b, i, ext, scaled) => ResolvedAddr::Reg(b, i, ext, scaled),
            Addr::Full(b, i, sh, d) => {
                if d == 0 && (sh == 0 || sh == scale) {
                    ResolvedAddr::Reg(b, i, Extend::Lsl, sh != 0)
                } else if sh == 0 && Asm::ldst_offset_fits(bytes, d) {
                    self.asm().add(true, scratch, b, i);
                    ResolvedAddr::Off(scratch, d)
                } else {
                    self.asm().add_shifted(true, scratch, b, i, Shift::Lsl, sh);
                    if Asm::ldst_offset_fits(bytes, d) {
                        ResolvedAddr::Off(scratch, d)
                    } else {
                        self.asm().add_const(true, scratch, scratch, d, aux);
                        ResolvedAddr::Off(scratch, 0)
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ldst_resolved(
        &mut self,
        bytes: u8,
        load: bool,
        signed: bool,
        wide: bool,
        float: bool,
        rt: u8,
        addr: ResolvedAddr,
    ) {
        match addr {
            ResolvedAddr::Off(b, d) => self.asm().ldst_off(bytes, load, signed, wide, float, rt, b, d, TEMP2),
            ResolvedAddr::Reg(b, i, ext, scaled) => {
                self.asm().ldst_reg(bytes, load, signed, wide, float, rt, b, i, ext, scaled)
            }
        }
    }

    fn address(&mut self, to: &Target, base: Option<u8>) -> (Place, i32) {
        match base {
            Some(r) => (Place::int(r), to.offset),
            None => (self.fixed(to.fixed.unwrap().addr), 0),
        }
    }

    fn may_fault(&mut self, p: &Plan) {
        if p.faults {
            self.out.faults.push((self.out.asm.here(), self.out.cold.len()));
        }
    }

    fn load(&mut self, m: M, regs: &[Allocation]) {
        let M::Load { to, ty, float: vector, exit } = m else { unreachable!() };
        let (p, acc) = (plan(self.s, &to, None), to.acc);
        let d = regs[0];
        let mut rest = &regs[1..];
        let mut take = |n: usize| {
            let (now, later) = rest.split_at(n);
            rest = later;
            now.first().map(|&r| int(r))
        };
        let base = take(usize::from(to.fixed.is_none()));
        let index = take(usize::from(to.index.is_some()));
        let pointer = take(usize::from(acc.space.0 != 0)).unwrap_or(RAM);
        let _temps = take(p.temps);
        if self.locate(&to, &p, base, false) {
            let from = self.host(&to, &p, base, index, pointer, TEMP);
            let resolved = self.prepare_addr(acc.bytes, from, TEMP, TEMP2);
            self.may_fault(&p);
            self.read(acc, &p, ty, vector, d, resolved);
        } else {
            self.cold(None);
        }
        if p.exit {
            let (base, offset) = self.address(&to, base);
            let kind = match acc.bytes {
                16 => Kind::Guard,
                _ => Kind::Load { acc, to: ty, base, offset, result: place(d) },
            };
            self.exit(exit, kind, rest);
        }
    }

    fn read(&mut self, acc: Access, p: &Plan, ty: Type, vector: bool, d: Allocation, from: ResolvedAddr) {
        let wide = ty == Type::I64;
        if acc.bytes == 16 || vector {
            self.emit_ldst_resolved(acc.bytes, true, false, acc.bytes == 8, true, float(d), from);
            return;
        }
        let d = int(d);
        match (acc.bytes, p.swap) {
            (1, _) | (2, false) => self.emit_ldst_resolved(acc.bytes, true, acc.signed, wide, false, d, from),
            (2, true) => {
                self.emit_ldst_resolved(2, true, false, false, false, d, from);
                self.asm().rev16(false, d, d);
                if acc.signed {
                    self.asm().sext(2, wide, d, d);
                }
            }
            (4, false) => self.emit_ldst_resolved(4, true, acc.signed && wide, wide, false, d, from),
            (4, true) => {
                self.emit_ldst_resolved(4, true, false, false, false, d, from);
                self.asm().rev(false, d, d);
                if acc.signed && wide {
                    self.asm().sext(4, true, d, d);
                }
            }
            (8, false) => {
                self.emit_ldst_resolved(8, true, false, true, false, d, from);
                if p.halves {
                    self.asm().shift_imm(Shift::Ror, true, d, d, 32);
                }
            }
            (8, true) => {
                self.emit_ldst_resolved(8, true, false, true, false, d, from);
                if p.halves {
                    self.asm().rev32(d, d);
                } else {
                    self.asm().rev(true, d, d);
                }
            }
            _ => unreachable!(),
        }
    }

    fn store(&mut self, m: M, regs: &[Allocation]) {
        let M::Store { to, value, exit } = m else { unreachable!() };
        let is_const = matches!(value, Stored::Zero | Stored::Const(_));
        let acc = to.acc;
        let p = plan(self.s, &to, Some(is_const));
        let mut rest = regs;
        let mut take = |n: usize| {
            let (now, later) = rest.split_at(n);
            rest = later;
            now
        };
        let base = take(usize::from(to.fixed.is_none())).first().map(|&r| int(r));
        let index = take(usize::from(to.index.is_some())).first().map(|&r| int(r));
        let from = take(usize::from(!is_const)).first().copied();
        let pointer = take(usize::from(acc.space.0 != 0)).first().map_or(RAM, |&r| int(r));
        let temps = take(p.temps);
        let mut piped = false;
        if self.locate(&to, &p, base, p.tables != [None, None] && !p.flat && !p.faults) {
            self.write_memory(&to, &p, (value, from), (base, index), pointer, temps, None);
        } else if let Some(pipe) = self.s.quick.pipe
            && let Some(f) = to.fixed
            && acc.bytes <= 8
            && !p.halves
            && (f.addr & pipe.mask) == pipe.value
            && from.is_none_or(|r| r.as_reg().is_some())
        {
            self.asm().ldr(true, TEMP, STATE, i64::from(pipe.cur), TEMP2);
            self.asm().ldr(true, TEMP2, STATE, i64::from(pipe.end), TEMP2);
            self.asm().cmp(true, TEMP, TEMP2);
            self.cold(Some(Cc::Hs));
            match (value, from) {
                (Stored::Zero, _) => self.asm().ldst_uoff(acc.bytes, false, false, acc.bytes == 8, false, XZR, TEMP, 0),
                (Stored::Const(x), _) => {
                    self.asm().imm(TEMP2, x);
                    self.asm().ldst_uoff(acc.bytes, false, false, acc.bytes == 8, false, TEMP2, TEMP, 0);
                }
                (Stored::Float, Some(r)) => {
                    self.asm().ldst_uoff(acc.bytes, false, false, acc.bytes == 8, true, float(r), TEMP, 0);
                }
                (_, Some(r)) => {
                    let src = self.prepare_store_int(acc.bytes, int(r), p.swap, false);
                    self.asm().ldst_uoff(acc.bytes, false, false, acc.bytes == 8, false, src, TEMP, 0);
                }
                _ => unreachable!(),
            }
            self.asm().add_imm(true, TEMP, TEMP, u32::from(acc.bytes), false);
            self.asm().str(8, TEMP, STATE, i64::from(pipe.cur), TEMP2);
            piped = true;
        } else {
            self.cold(None);
        }
        if p.exit && acc.bytes == 16 {
            self.exit(exit, Kind::Guard, rest);
        } else if p.exit {
            let value = match value {
                Stored::Zero => self.fixed(0),
                Stored::Const(x) => self.fixed(host_order(x, acc.bytes, &p)),
                _ => place(from.unwrap()),
            };
            let (base, offset) = self.address(&to, base);
            self.exit(exit, Kind::Store { acc, base, offset, value, piped }, rest);
        }
    }

    fn cas(&mut self, to: Target, exit: Snap, regs: &[Allocation]) {
        let (acc, p) = (to.acc, plan(self.s, &to, Some(false)));
        let d = int(regs[0]);
        let (address, regs) = regs[1..].split_at(usize::from(to.fixed.is_none()));
        let (old, new, regs) = (int(regs[0]), int(regs[1]), &regs[2..]);
        let (pointer, regs) = regs.split_at(usize::from(acc.space.0 != 0));
        let (temps, rest) = regs.split_at(p.temps);
        let base = address.first().map(|&r| int(r));
        let pointer = pointer.first().map_or(RAM, |&r| int(r));
        if self.locate(&to, &p, base, p.tables != [None, None] && !p.flat && !p.faults) {
            self.write_memory(&to, &p, (Stored::Exchange, None), (base, None), pointer, temps, Some((d, old, new)));
        } else {
            self.cold(None);
        }
        self.exit(exit, Kind::Guard, rest);
    }

    fn prepare_store_int(&mut self, bytes: u8, r: u8, swap: bool, halves: bool) -> u8 {
        if !swap && !halves {
            return r;
        }
        match (bytes, swap, halves) {
            (2, true, _) => self.asm().rev16(false, TEMP2, r),
            (4, true, _) => self.asm().rev(false, TEMP2, r),
            (8, true, false) => self.asm().rev(true, TEMP2, r),
            (8, true, true) => self.asm().rev32(TEMP2, r),
            (8, false, true) => self.asm().shift_imm(Shift::Ror, true, TEMP2, r, 32),
            _ => return r,
        }
        TEMP2
    }

    #[allow(clippy::too_many_arguments)]
    fn write_memory(
        &mut self,
        to: &Target,
        p: &Plan,
        (value, from): (Stored, Option<Allocation>),
        (base, index): (Option<u8>, Option<u8>),
        pointer: u8,
        temps: &[Allocation],
        cas: Option<(u8, u8, u8)>,
    ) {
        let space = to.acc.space.0;
        let keep = temps.first().map(|&r| int(r));
        let off_reg = if let Some(k) = keep
            && !p.faults
            && !p.flat
            && to.fixed.is_none()
        {
            self.asm().mov(true, k, TEMP);
            k
        } else {
            TEMP
        };
        let ends = |t: ByteMap| {
            let one = p.last == 0
                || to.fixed.is_some_and(|f| f.at.unwrap() >> t.shift == (f.at.unwrap() + p.last) >> t.shift);
            [Some(0), (!one).then_some(p.last)].into_iter().flatten()
        };
        let [protect, dirty] = p.tables;
        let same_shift = protect.is_some()
            && dirty.is_some()
            && protect.unwrap().shift == dirty.unwrap().shift
            && p.last == 0
            && (p.direct || p.faults || to.fixed.is_some());
        let mut cached_idx = false;
        let mut compute_entry_addr = |e: &mut Self, t: ByteMap, byte: i32, out_reg: u8| {
            let (tbl_base, disp) = e.table(t, space, pointer);
            if let Some(f) = to.fixed {
                let d = disp + i64::from((f.at.unwrap() + byte) >> t.shift);
                return Addr::Off(tbl_base, d);
            }
            let idx_reg = if same_shift && cached_idx {
                keep.unwrap()
            } else if p.faults {
                let val = e.s.guest.spaces[space as usize].check_value;
                let idx = if same_shift { keep.unwrap() } else { out_reg };
                e.subtract(false, idx, base.unwrap(), to.offset + byte, val);
                e.asm().shift_imm(Shift::Lsr, false, idx, idx, t.shift);
                if same_shift {
                    cached_idx = true;
                }
                idx
            } else {
                let idx = if same_shift { keep.unwrap() } else { out_reg };
                if byte == 0 {
                    e.asm().shift_imm(Shift::Lsr, true, idx, off_reg, t.shift);
                } else {
                    e.asm().add_const(true, idx, off_reg, i64::from(byte), TEMP2);
                    e.asm().shift_imm(Shift::Lsr, true, idx, idx, t.shift);
                }
                if same_shift {
                    cached_idx = true;
                }
                idx
            };
            let plus = i64::from((p.plus as u32 >> t.shift) as i32);
            Addr::Full(tbl_base, idx_reg, 0, disp + plus)
        };
        for (t, byte) in protect.into_iter().flat_map(|t| ends(t).map(move |b| (t, b))) {
            let addr = compute_entry_addr(self, t, byte, TEMP);
            let res = self.prepare_addr(1, addr, TEMP, TEMP2);
            self.emit_ldst_resolved(1, true, false, false, false, TEMP2, res);
            let blocked = self.asm().cbnz(false, TEMP2);
            self.cold_fix(blocked);
        }
        if p.faults
            && !p.direct
            && protect.is_some()
            && let Some(b) = base
        {
            self.asm().add_const(true, TEMP, b, i64::from(to.offset), TEMP2);
        }
        let bytes = to.acc.bytes;
        let host_addr = self.host(to, p, base, index, pointer, off_reg);
        if let Some((d, old, new)) = cas {
            let ptr = match self.prepare_addr(bytes, host_addr, TEMP, TEMP2) {
                ResolvedAddr::Off(b, 0) => b,
                ResolvedAddr::Off(b, off) => {
                    self.asm().add_const(true, TEMP, b, off, TEMP2);
                    TEMP
                }
                ResolvedAddr::Reg(b, i, ext, scaled) => {
                    let sh = if scaled { bytes.trailing_zeros() as u8 } else { 0 };
                    self.asm().add_ext(true, TEMP, b, i, ext, sh);
                    TEMP
                }
            };
            // Nothing is known about its address, so it has been checked.
            debug_assert!(!p.faults);
            if self.s.features.lse {
                self.asm().mov(bytes == 8, d, old);
                self.asm().casal(bytes, d, new, ptr);
            } else {
                let loop_top = self.asm().here();
                self.asm().ldaxr(bytes, d, ptr);
                self.asm().cmp(bytes == 8, d, old);
                let miss = self.asm().b_cc(Cc::Ne);
                self.asm().stlxr(bytes, TEMP2, new, ptr);
                self.asm().cbnz_to(false, TEMP2, loop_top);
                self.asm().land(miss);
            }
        } else {
            let resolved = self.prepare_addr(bytes, host_addr, TEMP, TEMP2);
            // Prepare stored value into `TEMP2` (or keep original reg) BEFORE `may_fault` so `str` is the exact fault PC.
            let prepared_int = match (value, from) {
                (Stored::Zero, _) => Some(XZR),
                (Stored::Const(x), _) => {
                    self.asm().imm(TEMP2, x);
                    Some(TEMP2)
                }
                (Stored::Int, Some(r)) => Some(self.prepare_store_int(bytes, int(r), p.swap, p.halves)),
                _ => None,
            };
            self.may_fault(p);
            match (value, from, prepared_int) {
                (Stored::Float, Some(r), _) => {
                    self.emit_ldst_resolved(bytes, false, false, bytes == 8, true, float(r), resolved);
                }
                (_, _, Some(src)) => {
                    self.emit_ldst_resolved(bytes, false, false, bytes == 8, false, src, resolved);
                }
                _ => unreachable!(),
            }
        }
        for (t, byte) in dirty.into_iter().flat_map(|t| ends(t).map(move |b| (t, b))) {
            if p.flat {
                self.mark_flat(t, host_addr, i64::from(byte));
            } else {
                let addr = compute_entry_addr(self, t, byte, TEMP);
                let res = self.prepare_addr(1, addr, TEMP, TEMP2);
                self.asm().movz(false, TEMP2, 1, 0);
                // Ensure `TEMP2` isn't used as address inside `res` (only `TEMP` or original regs can be).
                self.emit_ldst_resolved(1, false, false, false, false, TEMP2, res);
            }
        }
    }

    fn check(&mut self, r: Range, exit: Snap, regs: &[Allocation]) {
        let space = &self.s.guest.spaces[r.space as usize];
        let (base, regs) = regs.split_at(usize::from(r.at.is_none()));
        let [pointer, temp] = needs(self.s, &r).map(usize::from);
        let (pointer, regs) = regs.split_at(pointer);
        let (temp, regs) = regs.split_at(temp);
        let [base, pointer, temp] = [base, pointer, temp].map(|r| r.first().map(|&r| int(r)));
        if r.ask == Ask::Tables {
            self.check_tables(r, base, pointer.unwrap_or(RAM), temp);
            if !fails(self.s, &r) {
                return;
            }
        } else if matches!(r.ask, Ask::Align | Ask::Near) {
            let (base, low) = (base.unwrap(), u64::from(r.align) - 1);
            if r.lo & (low as i32) != 0 {
                self.asm().add_const(false, TEMP, base, i64::from(r.lo), TEMP2);
            }
            if low != 0 {
                let target = if r.lo & (low as i32) != 0 { TEMP } else { base };
                self.asm().tst_const(false, target, low, TEMP2);
                self.cold(Some(Cc::Ne));
            }
            if r.ask == Ask::Near {
                self.asm().sext(4, true, TEMP, base);
                self.asm().cmp(true, TEMP, base);
                self.cold(Some(Cc::Ne));
            }
        } else {
            let wide = space.addr == Type::I64;
            let shift = r.align.trailing_zeros() as u8;
            let last = (space.piece().unwrap() - (i64::from(r.hi) - i64::from(r.lo)) as u64) >> shift;
            self.subtract(wide, TEMP, base.unwrap(), r.lo, space.check_value);
            if shift != 0 {
                self.asm().shift_imm(Shift::Ror, wide, TEMP, TEMP, shift);
            }
            self.asm().cmp_const(wide, TEMP, last, TEMP2);
            self.cold(Some(Cc::Hi));
        }
        self.exit(exit, Kind::Check, regs);
    }

    fn check_tables(&mut self, r: Range, base: Option<u8>, pointer: u8, temp: Option<u8>) {
        let space = &self.s.guest.spaces[r.space as usize];
        if let (true, Some(t)) = (space.flat(), space.dirty) {
            for disp in t.points(r.lo, r.hi, r.align) {
                self.mark_flat(t, Addr::Off(base.unwrap(), i64::from(disp)), 0);
            }
            return;
        }
        let first_reg = temp.unwrap_or(TEMP);
        let mut shifted = None;
        for (t, mark) in [(space.protect, false), (space.dirty, true)].into_iter().filter_map(|(t, m)| Some((t?, m))) {
            let (tbl_base, disp) = self.table(t, r.space, pointer);
            if let Some(at) = r.at {
                let last = at + (r.hi - 1 - r.lo);
                for i in (at >> t.shift)..=(last >> t.shift) {
                    let res = self.prepare_addr(1, Addr::Off(tbl_base, disp + i64::from(i)), TEMP, TEMP2);
                    if mark {
                        self.asm().movz(false, TEMP2, 1, 0);
                        self.emit_ldst_resolved(1, false, false, false, false, TEMP2, res);
                    } else {
                        self.emit_ldst_resolved(1, true, false, false, false, TEMP2, res);
                        let bad = self.asm().cbnz(false, TEMP2);
                        self.cold_fix(bad);
                    }
                }
                continue;
            }
            let points: Vec<i32> = t.points(r.lo, r.hi, r.align).collect();
            let (&last, others) = points.split_last().unwrap();
            let plus = i64::from(((space.check_value & space.offset_mask) >> t.shift) as i32);
            if others.is_empty() {
                if shifted != Some(t.shift) {
                    self.subtract(false, first_reg, base.unwrap(), last, space.check_value);
                    if space.open() && space.offset_mask != u32::MAX.into() {
                        self.asm().logic_const(Logic::And, false, first_reg, first_reg, space.offset_mask, TEMP2);
                    }
                    self.asm().shift_imm(Shift::Lsr, false, first_reg, first_reg, t.shift);
                    if temp.is_some() {
                        shifted = Some(t.shift);
                    }
                }
                let res = self.prepare_addr(1, Addr::Full(tbl_base, first_reg, 0, disp + plus), TEMP, TEMP2);
                if mark {
                    self.asm().movz(false, TEMP2, 1, 0);
                    self.emit_ldst_resolved(1, false, false, false, false, TEMP2, res);
                } else {
                    self.emit_ldst_resolved(1, true, false, false, false, TEMP2, res);
                    let bad = self.asm().cbnz(false, TEMP2);
                    self.cold_fix(bad);
                }
            } else {
                // Compute `first_idx` into `first_reg` (dedicated temp).
                if shifted != Some(t.shift) {
                    self.subtract(false, first_reg, base.unwrap(), others[0], space.check_value);
                    if space.open() && space.offset_mask != u32::MAX.into() {
                        self.asm().logic_const(Logic::And, false, first_reg, first_reg, space.offset_mask, TEMP2);
                    }
                    self.asm().shift_imm(Shift::Lsr, false, first_reg, first_reg, t.shift);
                    shifted = Some(t.shift);
                }
                for i in 0..others.len() as i64 {
                    let res = self.prepare_addr(1, Addr::Full(tbl_base, first_reg, 0, disp + plus + i), TEMP, TEMP2);
                    if mark {
                        self.asm().movz(false, TEMP2, 1, 0);
                        self.emit_ldst_resolved(1, false, false, false, false, TEMP2, res);
                    } else {
                        self.emit_ldst_resolved(1, true, false, false, false, TEMP2, res);
                        let bad = self.asm().cbnz(false, TEMP2);
                        self.cold_fix(bad);
                    }
                }
                // Compute `last_idx` into `TEMP`.
                self.subtract(false, TEMP, base.unwrap(), last, space.check_value);
                if space.open() && space.offset_mask != u32::MAX.into() {
                    self.asm().logic_const(Logic::And, false, TEMP, TEMP, space.offset_mask, TEMP2);
                }
                self.asm().shift_imm(Shift::Lsr, false, TEMP, TEMP, t.shift);
                let res = self.prepare_addr(1, Addr::Full(tbl_base, TEMP, 0, disp + plus), TEMP, TEMP2);
                if mark {
                    self.asm().movz(false, TEMP2, 1, 0);
                    self.emit_ldst_resolved(1, false, false, false, false, TEMP2, res);
                } else {
                    self.emit_ldst_resolved(1, true, false, false, false, TEMP2, res);
                    let bad = self.asm().cbnz(false, TEMP2);
                    self.cold_fix(bad);
                }
            }
        }
    }

    // ---- Instructions ----

    fn inst(&mut self, m: M, regs: &[Allocation]) {
        self.one(m, regs);
        self.ticked = matches!(m, M::Tick(_));
    }

    fn one(&mut self, m: M, regs: &[Allocation]) {
        let a = &mut self.out.asm;
        let r = |i: usize| int(regs[i]);
        let x = |i: usize| float(regs[i]);
        match m {
            M::Const(c) => a.imm(r(0), c),
            M::FZero => a.vzero(x(0)),
            M::VOnes => a.vmovi_b(x(0), 0xff),
            M::ZExt32 => a.mov(false, r(0), r(1)),
            M::SExt { bytes, wide } => a.sext(bytes, wide, r(0), r(1)),
            M::Add { wide, sub: false } => a.add(wide, r(0), r(1), r(2)),
            M::Add { wide, sub: true } => a.sub(wide, r(0), r(1), r(2)),
            M::AddImm { wide, imm } => a.add_const(wide, r(0), r(1), imm, TEMP2),
            M::AddShifted { wide, sub: false, shift, amt } => a.add_shifted(wide, r(0), r(1), r(2), shift, amt),
            M::AddShifted { wide, sub: true, shift, amt } => a.sub_shifted(wide, r(0), r(1), r(2), shift, amt),
            M::Neg(wide) => a.neg(wide, r(0), r(1)),
            M::Logic(op, wide) => a.logic_shifted(op, wide, r(0), r(1), r(2), Shift::Lsl, 0),
            M::LogicShifted(op, wide, sh, amt) => a.logic_shifted(op, wide, r(0), r(1), r(2), sh, amt),
            M::LogicImm(op, wide, c) => a.logic_const(op, wide, r(0), r(1), c, TEMP2),
            M::Mul(wide) => a.mul(wide, r(0), r(1), r(2)),
            M::MulHi { signed, wide: true } => {
                if signed {
                    a.smulh(r(0), r(1), r(2));
                } else {
                    a.umulh(r(0), r(1), r(2));
                }
            }
            M::MulHi { signed, wide: false } => {
                if signed {
                    a.smull(r(0), r(1), r(2));
                } else {
                    a.umull(r(0), r(1), r(2));
                }
                a.shift_imm(Shift::Lsr, true, r(0), r(0), 32);
            }
            M::Div { signed, wide } => {
                // AArch64 `sdiv`/`udiv` return 0 on divide-by-zero and `INT_MIN` on `INT_MIN / -1` without trapping.
                if signed {
                    a.sdiv(wide, r(0), r(1), r(2));
                } else {
                    a.udiv(wide, r(0), r(1), r(2));
                }
            }
            M::Rem { signed, wide } => {
                if signed {
                    a.sdiv(wide, TEMP, r(1), r(2));
                } else {
                    a.udiv(wide, TEMP, r(1), r(2));
                }
                a.msub(wide, r(0), TEMP, r(2), r(1));
            }
            M::ShiftImm(sh, wide, n) => a.shift_imm(sh, wide, r(0), r(1), n),
            M::Shift(sh, wide) => a.shift_reg(sh, wide, r(0), r(1), r(2)),
            M::Clz(wide) => a.clz(wide, r(0), r(1)),
            M::F(op, double, packed) => {
                if packed {
                    match op {
                        Fp::Add => a.vfadd(double, x(0), x(1), x(2)),
                        Fp::Sub => a.vfsub(double, x(0), x(1), x(2)),
                        Fp::Mul => a.vfmul(double, x(0), x(1), x(2)),
                        Fp::Div => a.vfdiv(double, x(0), x(1), x(2)),
                    }
                } else {
                    a.fp(op, double, x(0), x(1), x(2));
                }
                if self.s.guest.nan != dragoon_ir::guest::NanRule::Signaling {
                    let op = match op {
                        Fp::Add => NanOp::Add,
                        Fp::Sub => NanOp::Sub,
                        Fp::Mul => NanOp::Mul,
                        Fp::Div => NanOp::Div,
                    };
                    self.nan(Nan { op, rule: self.s.guest.nan, double, packed, to: x(0), from: [x(1), x(2), 0] }, None);
                }
            }
            M::Fma { sub, neg, less, packed, double, check_nan } => {
                let (d, fa, fb, fc) = (x(0), x(1), x(2), x(3));
                if packed {
                    let acc = if !check_nan && d != fa && d != fb { d } else { FTEMP };
                    if sub {
                        a.vfneg(double, acc, fc);
                    } else {
                        a.vmov(acc, fc);
                    }
                    a.vfmla(neg, double, acc, fa, fb);
                    if acc != d {
                        a.vmov(d, acc);
                    }
                } else {
                    a.fma_scalar(sub, neg != sub, double, d, fa, fb, fc);
                }
                if check_nan {
                    self.nan(
                        Nan {
                            op: NanOp::Fma { sub, neg, less },
                            rule: self.s.guest.nan,
                            double,
                            packed,
                            to: d,
                            from: [fa, fb, fc],
                        },
                        None,
                    );
                }
            }
            M::FmaSingle { sub } => {
                let (d, fa, fb, fc) = (x(0), x(1), x(2), x(3));
                // Compute `fa * fb + (sub ? -fc : fc)` in `FTEMP` (double).
                a.fma_scalar(sub, sub, true, FTEMP, fa, fb, fc);
                // Fix NaN before narrowing when host NaN propagation differs from guest's rule.
                let nan_idx = if self.s.guest.nan != dragoon_ir::guest::NanRule::Signaling || sub {
                    let i = self.rare.len();
                    self.nan(
                        Nan {
                            op: NanOp::Fma { sub, neg: false, less: false },
                            rule: self.s.guest.nan,
                            double: true,
                            packed: false,
                            to: FTEMP,
                            from: [fa, fb, fc],
                        },
                        Some(d),
                    );
                    Some(i)
                } else {
                    None
                };
                let a = &mut self.out.asm;
                a.fmov_to_gpr(true, TEMP, FTEMP);
                // Detect exact f32 midpoints (`bits[28:0] == 1 << 28`) and nonzero f32 subnormals (`0 < |r| < 2^-126`).
                a.logic_const(Logic::Eor, false, TEMP2, TEMP, 1 << 28, TEMP2);
                a.tst_const(false, TEMP2, (1 << 29) - 1, TEMP2);
                let mid = a.b_cc(Cc::Eq);
                a.shift_imm(Shift::Lsl, true, TEMP2, TEMP, 1);
                a.sub_imm(true, TEMP2, TEMP2, 1, false);
                a.shift_imm(Shift::Lsr, true, TEMP2, TEMP2, 53);
                a.cmp_imm(false, TEMP2, 896, false);
                let small = a.b_cc(Cc::Ls);
                a.fcvt(false, d, FTEMP);
                let next = a.here();
                if let Some(i) = nan_idx {
                    self.rare[i].2 = next;
                }
                self.rare.push((mid, Rare::Fma { sub, to: d, from: [fa, fb, fc], second: small }, next));
            }
            M::FSqrt(double, packed) => {
                if packed {
                    a.vfsqrt(double, x(0), x(1));
                } else {
                    a.fsqrt_scalar(double, x(0), x(1));
                }
                if self.s.guest.nan != dragoon_ir::guest::NanRule::Signaling {
                    self.nan(
                        Nan { op: NanOp::Sqrt, rule: self.s.guest.nan, double, packed, to: x(0), from: [x(1), 0, 0] },
                        None,
                    );
                }
            }
            M::FRound(mode, double) => a.frint_scalar(mode, double, x(0), x(1)),
            M::FConvert(to_double) => a.fcvt(to_double, x(0), x(1)),
            M::FWiden => {
                a.fcmp(false, x(1), x(1));
                let nan = a.b_cc(Cc::Vs);
                a.fcvt(true, x(0), x(1));
                let next = a.here();
                self.rare.push((nan, Rare::Widen(x(0), x(1), false), next));
            }
            M::FCut => {
                let (to, from) = (r(0), r(1));
                a.shift_imm(Shift::Lsl, true, TEMP, from, 1);
                a.sub_imm(true, TEMP, TEMP, 1, false);
                a.shift_imm(Shift::Lsr, true, TEMP, TEMP, 53);
                a.cmp_imm(false, TEMP, 896, false);
                let small = a.b_cc(Cc::Ls);
                a.ubfm(true, TEMP, from, 29, 58);
                a.shift_imm(Shift::Lsr, true, TEMP2, from, 32);
                assert!(a.logic_imm(Logic::And, false, TEMP2, TEMP2, 0xc000_0000));
                a.logic_shifted(Logic::Orr, false, to, TEMP2, TEMP, Shift::Lsl, 0);
                let next = a.here();
                self.rare.push((small, Rare::Cut(to, from), next));
            }
            M::FromInt { wide, double } => a.scvtf_scalar(wide, double, x(0), r(1)),
            M::ToInt { wide, double } => a.fcvtzs_scalar(wide, double, r(0), x(1)),
            M::ToVector(wide) => a.fmov_from_gpr(wide, x(0), r(1)),
            M::FromVector(wide) => a.fmov_to_gpr(wide, r(0), x(1)),
            M::Set(c) => {
                self.test(&c, &regs[1..]);
                self.asm().cset(false, r(0), c.cc);
            }
            M::Select(c, wide) => {
                self.test(&c, &regs[3..]);
                self.asm().csel(wide, r(0), r(1), r(2), c.cc);
            }
            M::SelectFloat(c, double) => {
                self.test(&c, &regs[3..]);
                self.asm().fcsel(double, x(0), x(1), x(2), c.cc);
            }
            M::SelectVector(c) => {
                self.test(&c, &regs[3..]);
                let keep = self.asm().b_cc(c.cc);
                self.asm().vmov(x(0), x(2));
                self.asm().land(keep);
            }
            M::VConst(i) => {
                let fix = a.ldr_lit_q(x(0));
                self.pool.push((fix, i));
            }
            M::VLow(double) => a.fmov_scalar(double, x(0), x(1)),
            M::VBits(op) => match op {
                VBitOp::And => a.vand(x(0), x(1), x(2)),
                VBitOp::Bic => a.vbic(x(0), x(1), x(2)),
                VBitOp::Orr => a.vorr(x(0), x(1), x(2)),
                VBitOp::Orn => a.vorn(x(0), x(1), x(2)),
                VBitOp::Eor => a.veor(x(0), x(1), x(2)),
            },
            M::VBin(op, l) => self.emit_vbin(op, l, x(0), x(1), x(2)),
            M::VUn(op, l) => {
                let (sz, double) = (l as u8, l == Lane::L64);
                match op {
                    VUn::Abs => a.vabs(sz, x(0), x(1)),
                    VUn::WidenS => a.vxtl(false, sz, x(0), x(1)),
                    VUn::WidenU => a.vxtl(true, sz, x(0), x(1)),
                    VUn::FNearest => a.vfrint(0, double, x(0), x(1)),
                    VUn::FFloor => a.vfrint(1, double, x(0), x(1)),
                    VUn::FCeil => a.vfrint(2, double, x(0), x(1)),
                    VUn::FTrunc => a.vfrint(3, double, x(0), x(1)),
                    VUn::SToF => a.vscvtf(false, x(0), x(1)),
                    VUn::FToS => a.vfcvtzs(false, x(0), x(1)),
                    VUn::FSqrt => unreachable!(),
                }
            }
            M::VShift(op, l, n) => {
                let sz = l as u8;
                match op {
                    VShift::Shl => a.vshl_imm(sz, x(0), x(1), n),
                    VShift::ShrS => a.vshr_imm(true, sz, x(0), x(1), n),
                    VShift::ShrU => a.vshr_imm(false, sz, x(0), x(1), n),
                }
            }
            M::VSplat { lane, from_fp: true } => a.vdup_lane(lane as u8, x(0), x(1), 0),
            M::VSplat { lane, from_fp: false } => a.vdup_gpr(lane as u8, x(0), r(1)),
            M::VExtract { lane, index, to_fp: true } => {
                if index == 0 {
                    a.fmov_scalar(lane == Lane::L64, x(0), x(1));
                } else {
                    a.vdup_scalar(lane as u8, x(0), x(1), index);
                }
            }
            M::VExtract { lane, index, to_fp: false } => a.vumov(lane as u8, r(0), x(1), index),
            M::VInsert { lane, index, from_fp: true } => a.vins_lane(lane as u8, x(0), index, x(2), 0),
            M::VInsert { lane, index, from_fp: false } => a.vins_gpr(lane as u8, x(0), index, r(2)),
            M::VDupLane { size, index } => a.vdup_lane(size, x(0), x(1), index),
            M::VPerm1(p) => match p {
                VPerm1::Rev16 => a.vrev16(x(0), x(1)),
                VPerm1::Rev32B => a.vrev32(0, x(0), x(1)),
                VPerm1::Rev32 => a.vrev32(1, x(0), x(1)),
                VPerm1::Rev64B => a.vrev64(0, x(0), x(1)),
                VPerm1::Rev64H => a.vrev64(1, x(0), x(1)),
                VPerm1::Rev64 => a.vrev64(2, x(0), x(1)),
                VPerm1::Uxtl(sz) => a.vxtl(true, sz, x(0), x(1)),
            },
            M::VPerm2(p) => {
                let (sz, op) = match p {
                    VPerm2::Uzp1(s) => (s, 1),
                    VPerm2::Trn1(s) => (s, 2),
                    VPerm2::Zip1(s) => (s, 3),
                    VPerm2::Uzp2(s) => (s, 5),
                    VPerm2::Trn2(s) => (s, 6),
                    VPerm2::Zip2(s) => (s, 7),
                };
                a.vperm2(sz, op, x(0), x(1), x(2));
            }
            M::VExt(n) => a.vext(x(0), x(1), x(2), n),
            M::VShiftBytes { left, n } => {
                a.vzero(FTEMP);
                if left {
                    a.vext(x(0), FTEMP, x(1), 16 - n);
                } else {
                    a.vext(x(0), x(1), FTEMP, n);
                }
            }
            M::VShuffleIns { size, dst, src } => a.vins_lane(size, x(0), dst, x(2), src),
            M::VTable1(i) => {
                let fix = a.ldr_lit_q(FTEMP);
                self.pool.push((fix, i));
                a.vtbl1(x(0), x(1), FTEMP);
            }
            M::VTable2(i) => {
                let (d, fa, fb) = (x(0), x(1), x(2));
                a.vmov(FTEMP, fa);
                a.vmov(FTEMP2, fb);
                let fix = a.ldr_lit_q(d);
                self.pool.push((fix, i));
                a.vtbl2(d, FTEMP, d);
            }
            M::VLookup => a.vtbl1(x(0), x(1), x(2)),
            M::Fence => a.dmb_ish(),
            M::Get { reg, float: vector } => {
                let d = &self.s.guest.regs[reg.0 as usize];
                let off = i64::from(d.offset);
                match d.ty {
                    Type::V128 => a.ldst_off(16, true, false, false, true, x(0), STATE, off, TEMP2),
                    Type::I1 => a.ldst_off(1, true, false, false, false, r(0), STATE, off, TEMP2),
                    _ if vector => {
                        let bytes = if d.ty == Type::I64 { 8 } else { 4 };
                        a.ldst_off(bytes, true, false, bytes == 8, true, x(0), STATE, off, TEMP2);
                    }
                    _ => a.ldr(d.ty == Type::I64, r(0), STATE, off, TEMP2),
                }
            }
            M::Base(i) => a.ldr(true, r(0), STATE, i64::from(self.s.layout.bases[i as usize]), TEMP2),
            M::Load { .. } => self.load(m, regs),
            M::Store { .. } => self.store(m, regs),
            M::Cas { to, exit } => self.cas(to, exit, regs),
            M::Order { bytes, swap, halves } => {
                let (d, s) = (r(0), r(1));
                match (bytes, swap, halves) {
                    (1, _, _) => a.zext(1, d, s),
                    (2, true, _) => {
                        a.zext(2, d, s);
                        a.rev16(false, d, d);
                    }
                    (2, false, _) => a.zext(2, d, s),
                    (4, true, _) => a.rev(false, d, s),
                    (4, false, _) => a.mov(false, d, s),
                    (8, true, true) => a.rev32(d, s),
                    (8, true, false) => a.rev(true, d, s),
                    (8, false, true) => a.shift_imm(Shift::Ror, true, d, s, 32),
                    (8, false, false) => a.mov(true, d, s),
                    _ => unreachable!(),
                }
            }
            M::Guard(c, exit) => {
                if let Test::Imm(wide, 0) = c.test
                    && matches!(c.cc, Cc::Eq | Cc::Ne)
                {
                    let fix = if c.cc == Cc::Eq { self.asm().cbnz(wide, r(0)) } else { self.asm().cbz(wide, r(0)) };
                    self.cold_fix(fix);
                } else {
                    self.test(&c, regs);
                    self.cold(Some(c.cc.not()));
                }
                self.exit(exit, Kind::Guard, &regs[c.regs()..]);
            }
            M::Check(range, exit) => self.check(range, exit, regs),
            M::Tick(n) => self.tick(n),
            M::Poll(exit) => {
                self.late(0);
                self.exit(exit, Kind::Deadline, regs);
            }
            M::CheckCycles(cycles, exit) => {
                self.late(cycles);
                self.exit(exit, Kind::Check, regs);
            }
            M::Sync(exit) => self.write(exit, regs, TEMP, None),
            M::Call { helper, n, ret, exit } => self.call(helper, exit, &regs[usize::from(ret) + n as usize..]),
            M::Compute(helper) => {
                a.movz(true, X0, 0, 0);
                a.movz(true, X1, 0, 0);
                self.helper(helper);
            }
            M::Leave(how, exit) => self.leave(how, exit, regs),
            M::Jump | M::Branch(_) | M::Enter => unreachable!(),
        }
    }

    fn emit_vbin(&mut self, op: VBin, l: Lane, d: u8, va: u8, vb: u8) {
        let a = &mut self.out.asm;
        let (sz, double) = (l as u8, l == Lane::L64);
        match op {
            VBin::Add => a.vadd(sz, d, va, vb),
            VBin::Sub => a.vsub(sz, d, va, vb),
            VBin::Mul => a.vmul(sz, d, va, vb),
            VBin::MulLowS | VBin::MulLowU => {
                a.vxtn(2, FTEMP, va);
                a.vxtn(2, FTEMP2, vb);
                a.vmull(op == VBin::MulLowU, 2, d, FTEMP, FTEMP2);
            }
            VBin::MinS => a.vsmin(sz, d, va, vb),
            VBin::MinU => a.vumin(sz, d, va, vb),
            VBin::MaxS => a.vsmax(sz, d, va, vb),
            VBin::MaxU => a.vumax(sz, d, va, vb),
            VBin::Eq => a.vcmeq(sz, d, va, vb),
            VBin::GtS => a.vcmgt(sz, d, va, vb),
            VBin::Shl | VBin::ShrU => {
                // Dragoon defines lane shift >= width as 0; clamp `vb` to `width` before `ushl`.
                if l == Lane::L32 {
                    a.vmovi_s(FTEMP, 32);
                    a.vumin(2, FTEMP, vb, FTEMP);
                    if op == VBin::ShrU {
                        a.vneg(2, FTEMP, FTEMP);
                    }
                    a.vushl(2, d, va, FTEMP);
                } else {
                    a.movz(true, TEMP, 64, 0);
                    a.vdup_gpr(3, FTEMP, TEMP);
                    a.vcmhs(3, FTEMP2, vb, FTEMP);
                    a.vbsl(FTEMP2, FTEMP, vb);
                    if op == VBin::ShrU {
                        a.vneg(3, FTEMP2, FTEMP2);
                    }
                    a.vushl(3, d, va, FTEMP2);
                }
            }
            VBin::FMin => {
                // `a < b ? a : b` (matches IR semantics for NaN and ±0.0).
                a.vfcmgt(double, FTEMP, vb, va);
                a.vbsl(FTEMP, va, vb);
                a.vmov(d, FTEMP);
            }
            VBin::FMax => {
                // `a > b ? a : b`.
                a.vfcmgt(double, FTEMP, va, vb);
                a.vbsl(FTEMP, va, vb);
                a.vmov(d, FTEMP);
            }
            VBin::FEq => a.vfcmeq(double, d, va, vb),
            VBin::FLt => a.vfcmgt(double, d, vb, va),
            VBin::FLe => a.vfcmge(double, d, vb, va),
            VBin::FUn => {
                a.vfcmeq(double, FTEMP, va, va);
                a.vfcmeq(double, FTEMP2, vb, vb);
                a.vand(d, FTEMP, FTEMP2);
                a.vnot(d, d);
            }
            VBin::FAdd | VBin::FSub | VBin::FMul | VBin::FDiv => unreachable!(),
        }
    }

    fn call(&mut self, helper: u16, s: Snap, regs: &[Allocation]) {
        self.write(s, regs, TEMP, None);
        let (snap, _) = self.f.snap(s);
        let layout = &self.s.layout;
        let mut computed = regs.iter();
        let mut known = |e: &mut Self, pc: Pc, to: i32| match pc {
            Pc::Const(x) => Some(x),
            Pc::Value(_) => {
                let from = *computed.next().unwrap();
                match from.as_reg() {
                    Some(_) => e.asm().str(8, int(from), STATE, i64::from(to), TEMP2),
                    None => {
                        e.asm().ldst_off(8, true, false, true, true, FTEMP, SP, slot_off(from), TEMP2);
                        e.asm().ldst_off(8, false, false, true, true, FTEMP, STATE, i64::from(to), TEMP2);
                    }
                }
                None
            }
        };
        let pc = known(self, snap.pc, layout.pc);
        let next = snap.next.map_or(Some(NO_NEXT), |next| known(self, next, layout.next));
        if layout.counts {
            self.asm().ldr(true, TEMP, STATE, i64::from(layout.deadline), TEMP2);
            self.asm().add(true, TEMP, COUNT, TEMP);
            self.asm().str(8, TEMP, STATE, i64::from(layout.cycles), TEMP2);
        }
        self.asm().mov(true, X0, STATE);
        let site = self.asm().imm64_patchable(X1);
        self.out.calls.push((Exit { why: Why::Call, pc, next, cycles: snap.cycles }, site));
        self.helper(helper);
        if layout.counts {
            self.asm().ldr(true, COUNT, STATE, i64::from(layout.cycles), TEMP2);
            self.asm().ldr(true, TEMP, STATE, i64::from(layout.deadline), TEMP2);
            self.asm().sub(true, COUNT, COUNT, TEMP);
        }
    }

    fn helper(&mut self, helper: u16) {
        let to = self.s.handlers.helpers[helper as usize] as usize as u64;
        let save_lr = calls(self.s).is_some();
        if save_lr {
            self.asm().stp_x_pre(LR, XZR, SP, -16);
        }
        self.asm().imm(TEMP, to);
        self.asm().blr(TEMP);
        if save_lr {
            self.asm().ldp_x_post(LR, XZR, SP, 16);
        }
    }

    fn nan(&mut self, what: Nan, then_cvt_to: Option<u8>) {
        let a = &mut self.out.asm;
        let at = if what.packed {
            a.vfcmeq(what.double, FTEMP, what.to, what.to);
            // If every lane is ordered, all 4 32-bit words of `FTEMP` are `0xffff_ffff`.
            a.vuminv_s(FTEMP, FTEMP);
            a.fmov_to_gpr(false, TEMP, FTEMP);
            a.cbz(false, TEMP)
        } else {
            a.fcmp(what.double, what.to, what.to);
            a.b_cc(Cc::Vs)
        };
        let next = a.here();
        self.rare.push((at, Rare::Nan { what, then_cvt_to }, next));
    }

    fn rare(&mut self) {
        for (at, rare, next) in std::mem::take(&mut self.rare) {
            let start = self.asm().here();
            self.asm().patch(at, start);
            match rare {
                Rare::Deep => {
                    let off = calls(self.s).unwrap();
                    self.asm().ldr(true, TEMP2, STATE, i64::from(off), TEMP2);
                    self.asm().mov_sp(SP, TEMP2);
                    self.asm().ldr(true, LR, SP, 0, TEMP2);
                }
                Rare::Widen(to, from, _save) => {
                    // Use `TEMP2` so `TEMP` is preserved if `save` is true (e.g. `write` during `leave`).
                    self.asm().fmov_to_gpr(false, TEMP2, from);
                    self.asm().fcvt(true, to, from);
                    let quiet = self.asm().tbnz(TEMP2, 22);
                    self.asm().fmov_to_gpr(true, TEMP2, to);
                    assert!(self.asm().logic_imm(Logic::And, true, TEMP2, TEMP2, !(1u64 << 51)));
                    self.asm().fmov_from_gpr(true, to, TEMP2);
                    self.asm().land(quiet);
                }
                Rare::Cut(to, from) => {
                    self.asm().mov(true, TEMP, from);
                    self.call_shared(|s| s.cut);
                    self.asm().mov(false, to, TEMP);
                }
                Rare::Fma { sub, to, from, second } => {
                    self.asm().patch(second, start);
                    let save_lr = calls(self.s).is_some();
                    self.asm().sub_imm(true, SP, SP, 32, false);
                    for (i, x) in from.into_iter().enumerate() {
                        if sub && i == 2 {
                            self.asm().fneg_scalar(true, FTEMP, x);
                            self.asm().ldst_uoff(8, false, false, true, true, FTEMP, SP, 16);
                        } else {
                            self.asm().ldst_uoff(8, false, false, true, true, x, SP, i as u32 * 8);
                        }
                    }
                    if save_lr {
                        self.asm().str(8, LR, SP, 24, TEMP2);
                    }
                    if self.far_stubs {
                        let at = self.asm().imm64_patchable(TEMP2);
                        self.out.shared.push((at, true, |s| s.fma));
                        self.asm().blr(TEMP2);
                    } else {
                        let fix = self.asm().bl();
                        self.out.shared.push((fix.at, true, |s| s.fma));
                    }
                    if save_lr {
                        self.asm().ldr(true, LR, SP, 24, TEMP2);
                    }
                    self.asm().add_imm(true, SP, SP, 32, false);
                    self.asm().fmov_from_gpr(false, to, TEMP);
                }
                Rare::Nan { what, then_cvt_to } => {
                    self.asm().imm(TEMP, u64::from(what.code()));
                    self.call_shared(|s| s.nan);
                    if let Some(d) = then_cvt_to {
                        self.asm().fcvt(false, d, what.to);
                    }
                }
            }
            self.asm().b_to(next);
        }
        if !self.search_fixups.is_empty() {
            let here = self.asm().here();
            for fix in std::mem::take(&mut self.search_fixups) {
                self.asm().patch(fix, here);
            }
            self.jump_shared(|s| s.search);
        }
    }

    fn finish(mut self) -> Emitted {
        self.rare();
        let n = self.out.cold.len();
        let mut starts = Vec::with_capacity(n);
        let mut to_end = Vec::with_capacity(n);
        for i in 0..n {
            starts.push(self.asm().here());
            self.asm().imm(TEMP, i as u64);
            if i + 1 < n {
                to_end.push(self.asm().b());
            }
        }
        let end = self.asm().here();
        for fix in to_end {
            self.asm().patch(fix, end);
        }
        self.out.pointer = self.asm().imm64_patchable(TEMP2);
        self.asm().stp_x_pre(TEMP, TEMP2, SP, -16);
        self.out.stub = if self.far_stubs {
            let at = self.asm().imm64_patchable(TEMP2);
            self.asm().br(TEMP2);
            at
        } else {
            self.asm().b().at
        };

        for &(_, i) in &self.out.faults {
            self.out.cold[i].faults = true;
        }

        // Stateless fast slow-store stubs and dynamic inline write-gather pipe.
        if self.s.quick.store.is_some() || self.s.quick.pipe.is_some() {
            let load_place = |a: &mut Asm, constants: &[u64], to: u8, Place(p): Place, pushed: i64, scratch: u8| match p
            {
                0..32 => a.mov(true, to, p as u8),
                32..64 => a.fmov_to_gpr(true, to, (p - 32) as u8),
                p if p >= Place::CONST => a.imm(to, constants[(p & !Place::CONST) as usize]),
                _ => a.ldr(true, to, SP, (i64::from(p) - i64::from(Place::SLOT)) * 8 + pushed, scratch),
            };
            let stub: Shared = if self.uses_floats { |s| s.fast_store } else { |s| s.fast_store_int };
            let save_lr = calls(self.s).is_some();
            for i in 0..n {
                let Kind::Store { acc, base, offset, value, piped } = self.out.cold[i].kind else { continue };
                let space = &self.s.guest.spaces[acc.space.0 as usize];
                if self.out.cold[i].faults || acc.bytes > 8 {
                    continue;
                }
                let slow_start = starts[i];
                let wide = space.addr == Type::I64;
                let entry_start = self.out.asm.here();
                let mut pipe_misses = [None, None];
                if !piped && let Some(pipe) = self.s.quick.pipe {
                    let a = &mut self.out.asm;
                    load_place(a, &self.out.constants, TEMP, base, 0, TEMP2);
                    if offset != 0 {
                        a.add_const(wide, TEMP, TEMP, i64::from(offset), TEMP2);
                    } else if !wide {
                        a.mov(false, TEMP, TEMP);
                    }
                    a.logic_const(Logic::And, wide, TEMP, TEMP, pipe.mask, TEMP2);
                    a.cmp_const(wide, TEMP, pipe.value, TEMP2);
                    pipe_misses[0] = Some(a.b_cc(Cc::Ne));
                    a.ldr(true, TEMP, STATE, i64::from(pipe.cur), TEMP2);
                    a.ldr(true, TEMP2, STATE, i64::from(pipe.end), TEMP2);
                    a.cmp(true, TEMP, TEMP2);
                    pipe_misses[1] = Some(a.b_cc(Cc::Hs));
                    if value.0 < 32 {
                        let src = self.prepare_store_int(acc.bytes, value.0 as u8, acc.big && acc.bytes > 1, false);
                        self.asm().ldst_uoff(acc.bytes, false, false, acc.bytes == 8, false, src, TEMP, 0);
                    } else if value.0 >= Place::CONST {
                        let raw = self.out.constants[(value.0 & !Place::CONST) as usize];
                        let x = match (acc.bytes, acc.big) {
                            (1, _) => u64::from(raw as u8),
                            (2, true) => u64::from((raw as u16).swap_bytes()),
                            (2, false) => u64::from(raw as u16),
                            (4, true) => u64::from((raw as u32).swap_bytes()),
                            (4, false) => u64::from(raw as u32),
                            (8, true) => raw.swap_bytes(),
                            _ => raw,
                        };
                        self.asm().imm(TEMP2, x);
                        self.asm().ldst_uoff(acc.bytes, false, false, acc.bytes == 8, false, TEMP2, TEMP, 0);
                    } else if value.0 < 64 && !acc.big && acc.bytes >= 4 {
                        self.asm().ldst_uoff(
                            acc.bytes,
                            false,
                            false,
                            acc.bytes == 8,
                            true,
                            (value.0 - 32) as u8,
                            TEMP,
                            0,
                        );
                    } else {
                        let a = &mut self.out.asm;
                        load_place(a, &self.out.constants, TEMP2, value, 0, TEMP2);
                        let src = self.prepare_store_int(acc.bytes, TEMP2, acc.big && acc.bytes > 1, false);
                        self.asm().ldst_uoff(acc.bytes, false, false, acc.bytes == 8, false, src, TEMP, 0);
                    }
                    self.asm().add_imm(true, TEMP, TEMP, u32::from(acc.bytes), false);
                    self.asm().str(8, TEMP, STATE, i64::from(pipe.cur), TEMP2);
                    let resume = self.out.cold[i].resume as usize;
                    self.asm().b_to(resume);
                    for f in pipe_misses.into_iter().flatten() {
                        self.asm().land(f);
                    }
                }
                if self.s.quick.store.is_some() {
                    let packed = u64::from(u32::from(acc.bytes) | (u32::from(acc.big) << 8));
                    let a = &mut self.out.asm;
                    a.sub_imm(true, SP, SP, 32, false);
                    if save_lr {
                        a.str(8, LR, SP, 24, TEMP2);
                    }
                    load_place(a, &self.out.constants, TEMP, base, 32, TEMP2);
                    if offset != 0 {
                        a.add_const(wide, TEMP, TEMP, i64::from(offset), TEMP2);
                    } else if !wide {
                        a.mov(false, TEMP, TEMP);
                    }
                    a.str(8, TEMP, SP, 0, TEMP2);
                    load_place(a, &self.out.constants, TEMP, value, 32, TEMP2);
                    match acc.bytes {
                        1 => a.zext(1, TEMP, TEMP),
                        2 => a.zext(2, TEMP, TEMP),
                        4 => a.mov(false, TEMP, TEMP),
                        _ => {}
                    }
                    a.str(8, TEMP, SP, 8, TEMP2);
                    a.imm(TEMP, packed);
                    a.str(8, TEMP, SP, 16, TEMP2);
                    if self.far_stubs {
                        let at = a.imm64_patchable(TEMP2);
                        self.out.shared.push((at, true, stub));
                        a.blr(TEMP2);
                    } else {
                        let fix = a.bl();
                        self.out.shared.push((fix.at, true, stub));
                    }
                    if save_lr {
                        a.ldr(true, LR, SP, 24, TEMP2);
                    }
                    a.ldr(true, TEMP, SP, 16, TEMP2);
                    a.add_imm(true, SP, SP, 32, false);
                    a.cbz_to(true, TEMP, self.out.cold[i].resume as usize);
                }
                self.asm().b_to(slow_start);
                starts[i] = entry_start;
            }
        }

        for (fix, exit) in self.exits {
            self.out.asm.patch(fix, starts[exit as usize]);
        }
        for j in &mut self.out.jumps {
            j.2 = starts[j.2];
        }
        for f in &mut self.out.faults {
            f.1 = starts[f.1];
        }
        for (fix, block) in self.jumps {
            self.out.asm.patch(fix, self.blocks[block]);
        }

        if !self.c.pool.is_empty() {
            self.out.asm.align(16);
            let start = self.out.asm.here();
            for &x in &self.c.pool {
                self.out.asm.code.extend_from_slice(&x.to_le_bytes());
            }
            for (fix, i) in self.pool {
                self.out.asm.patch(fix, start + 16 * i as usize);
            }
        }
        if !self.slots.is_empty() {
            self.out.asm.align(8);
            let base = self.out.asm.base.unwrap();
            for (fix, kind) in self.slots {
                let slot_at = self.out.asm.here();
                let init: u64 = match kind {
                    SlotKind::Jump(idx) => {
                        self.out.jumps[idx].1 = slot_at;
                        0
                    }
                    SlotKind::Landing(idx) => {
                        let (pc, _) = self.out.landings[idx];
                        self.out.landings[idx].1 = slot_at;
                        if idx < self.out.own {
                            (base + self.out.entries.iter().find(|e| e.0 == pc).unwrap().1) as u64
                        } else {
                            0
                        }
                    }
                };
                self.out.asm.code.extend_from_slice(&init.to_le_bytes());
                self.out.asm.patch(fix, slot_at);
            }
        }
        self.out
    }
}

#[derive(Clone, Copy)]
enum ResolvedAddr {
    Off(u8, i64),
    Reg(u8, u8, Extend, bool),
}

fn fits_cmp_imm(wide: bool, imm: u64) -> bool {
    let s = if wide { imm as i64 } else { imm as i32 as i64 };
    u32::try_from(s.unsigned_abs()).ok().and_then(encode_add_imm).is_some()
}

trait CmpPreserve {
    /// Compares `rn` with arbitrary 64-bit `pc` without clobbering any register except `rn` (which holds a scratch copy).
    fn cmp_const_preserve(&mut self, rn: u8, pc: u64);
}

impl CmpPreserve for Asm {
    fn cmp_const_preserve(&mut self, rn: u8, pc: u64) {
        // Store `pc` in `FTEMP` via `stp`/`ldp` or compare by subtracting `pc` pieces, preserving all GPRs!
        // Actually `rn` is `TEMP2`, so xor/sub in `TEMP2` against `pc` leaves `TEMP2 == 0` iff equal:
        // `eor` doesn't cover arbitrary 16-bit chunks directly; save `x0` briefly in `FTEMP` (`fmov d30, x0`)!
        self.fmov_from_gpr(true, FTEMP, X0);
        self.imm(X0, pc);
        self.cmp(true, rn, X0);
        self.fmov_to_gpr(true, X0, FTEMP);
    }
}
