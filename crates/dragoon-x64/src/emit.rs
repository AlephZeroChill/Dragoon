//! Machine instructions with allocated registers to bytes, and exits to tables.

use crate::Own;
use crate::asm::*;
use crate::exits::{COUNT, Cold, DEEP, EXTENDED, FTEMP, Kind, Nan, NanOp, Place, RAM, STATE, STATE_BIAS, Stubs, TEMP};
use crate::exits::{calls, frame, probe};
use crate::icp;
use crate::lower::{
    Code, Cond, M, Plan, RETURN, Range, Stored, Target, Test, bias, fails, host_order, needs, plan, range, simm,
};
use dragoon_ir::guest::{Base, ByteMap, NanRule, Reg};
use dragoon_ir::ir::{Access, Ask, Bin, Cast, Function, Leave, Op, Pc, Snap, Spot, Type, Value};
use dragoon_runtime::{Direct, Exit, Hashed, Links, NO_NEXT, Why, layout};
use regalloc2::{Allocation, AllocationKind, Block, Edit, Inst, InstOrEdit, Output, ProgPoint, RegClass};

/// Picks one of the pieces of code that all regions share.
type Shared = fn(&Stubs) -> usize;

/// What becomes of a region.
#[derive(Default)]
pub(crate) struct Emitted {
    pub asm: Asm,
    pub cold: Vec<Cold>,
    pub map: Vec<(u16, Place)>,
    pub constants: Vec<u64>,
    /// Where the pointer to the tables goes.
    pub pointer: usize,
    /// The jump to the stub.
    pub stub: usize,
    pub extra: i32,
    /// Accesses that may fault: where they are, and their exits, which become the places where those begin.
    pub faults: Vec<(usize, usize)>,
    /// Jumps to other regions: the pc, where the distance is, and where the exit is.
    pub jumps: Vec<(u64, usize, usize)>,
    /// Jumps to where the guest comes back to from calls: the pc and where the distance is. Those that the region has an
    /// entry for go there already, and come first.
    pub landings: Vec<(u64, usize)>,
    /// How many those are.
    pub own: usize,
    /// The region's entries: the pc and where the code is.
    pub entries: Vec<(u64, usize)>,
    /// What helpers get to see, and where the code has its address.
    pub calls: Vec<(Exit, usize)>,
    /// Calls of code that all regions share, and which.
    pub shared: Vec<(usize, Shared)>,
    /// Which jumps ahead inside the region could be short ones.
    near: Vec<bool>,
    /// One that is short should not be.
    failed: bool,
}

/// Rare parts of instructions, which come after everything else.
#[derive(Clone, Copy, Debug)]
enum Rare {
    /// There is no room for another guest call, so those before are forgotten.
    Deep,
    /// [`M::FWiden`] for a NaN: the result, the operand, and whether to preserve `TEMP`.
    Widen(u8, u8, bool),
    /// [`M::FCut`] for a small number.
    Cut(u8, u8),
    /// [`M::FmaSingle`] for a midpoint or subnormal single result, which is in `FTEMP`.
    Fma { sub: bool, to: u8, from: [u8; 3], second: Option<usize> },
    /// [`M::ToInt`] overflow or NaN.
    Trunc { wide: bool, double: bool, d: u8, x: u8 },
    /// An instruction whose result is NaN, if the guest's rule is not the processor's.
    Nan(Nan),
    /// Out-of-line fallback when a promoted indirect call/jump misses its predicted target.
    IcpMiss { pc_reg: u8, wide: bool, exit: u32, back: Option<u64>, quick: bool },
}

struct Emit<'a> {
    s: &'a Own,
    f: &'a Function,
    c: &'a Code,
    out: Emitted,
    /// Where instructions with a constant from the pool end, how many bytes follow its distance, and which one it is.
    pool: Vec<(usize, usize, u32)>,
    /// Jumps to exits and to blocks that still need their distance.
    exits: Vec<(usize, u32)>,
    jumps: Vec<(usize, usize)>,
    /// See [`once`].
    near: Vec<bool>,
    blocks: Vec<usize>,
    /// Jumps to rare parts, and where those go on.
    rare: Vec<(usize, Rare, usize)>,
    /// Constants that [`Emit::write`] still has to write, and whether each is a vector.
    large: Vec<(Mem, bool, u128)>,
    /// Added to a guest address to make up for the first space's moved pointer.
    unbias: i32,
    /// Whether the instruction before, in the same block, counted cycles: the flags then compare the counter with the
    /// deadline.
    ticked: bool,
    /// For each entry that a guest call may come back to without a jump: the pc and the block. Empty if entries need code.
    back: Vec<(u64, usize)>,
    /// Set by a call that comes back to such a block, which must be next.
    falls: Option<usize>,
    /// Whether this region allocates any floating-point or vector register.
    uses_floats: bool,
    /// Guest spot of the block currently being emitted.
    cur_spot: Option<Spot>,
}

const UNKNOWN: usize = usize::MAX;

pub(crate) fn emit(s: &Own, f: &Function, c: &Code, o: &Output, base: usize) -> Emitted {
    let far = once(s, f, c, o, base, vec![]);
    if !far.near.iter().any(|&near| near) {
        return far;
    }
    // Nothing gets longer the second time, but for a few prefixes. If those are too many after all, all jumps stay long.
    let near = once(s, f, c, o, base, far.near.clone());
    if near.failed { far } else { near }
}

/// `near` says which jumps ahead inside the region take two bytes, in order. None do if it is empty.
fn once(s: &Own, f: &Function, c: &Code, o: &Output, base: usize, near: Vec<bool>) -> Emitted {
    // Spill slots beyond what every region has. The stack stays aligned to 16 bytes.
    let extra = (o.num_spillslots * 8).saturating_sub(frame(s) as usize).next_multiple_of(16) as i32;
    let unbias = bias(s).map_or(0, |b| -b as i32);
    let out = Emitted { extra, asm: Asm { base: Some(base), ..Asm::default() }, ..Emitted::default() };
    let mut e = Emit {
        s,
        f,
        c,
        out,
        pool: vec![],
        exits: vec![],
        jumps: vec![],
        near,
        rare: vec![],
        large: vec![],
        blocks: vec![UNKNOWN; c.blocks.len()],
        unbias,
        ticked: false,
        back: vec![],
        falls: None,
        uses_floats: false,
        cur_spot: None,
    };
    // Blocks that only connect two others, and turned out to have no moves, are left out.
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
    // What has never run comes last, so that what runs is close together in the processor's caches.
    kept[1..].sort_by_key(|&b| c.blocks[b].note.is_some());
    let pcs = f.entries();
    // An entry has no code but for the stack.
    let bare = matches!(c.insts[range(c.blocks[0].insts)], [M::Enter]);
    if bare && s.layout.limit().is_some() {
        e.back = pcs.iter().zip(c.succs(0)).map(|(&pc, to)| (pc, target[to.index()])).collect();
    }
    let straight = bare && extra == 0;
    order_hot(&mut kept, c, &target, &e.back, straight);
    let mut block = |b: usize, entry: usize, after: Option<usize>| {
        e.blocks[b] = e.out.asm.here();
        e.ticked = false;
        e.cur_spot = c.blocks[b].spot;
        if b == 0 && extra > 0 {
            probe(e.asm(), extra);
            e.asm().alu_imm(Alu::Sub, true, Rm::R(RSP), extra);
        }
        if let Some(note) = c.blocks[b].note.filter(|_| !c.blocks[b].edge) {
            e.asm().set_bits(note.byte, 1 << note.bit, TEMP);
        }
        if let Some(addr) = c.blocks[b].count.filter(|_| !c.blocks[b].edge) {
            e.asm().inc_u32(addr, TEMP);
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
                                e.jump(None, to);
                            }
                        }
                        M::Branch(cond) => {
                            let [t, u] = [0, 1].map(|i| target[c.succs(b)[i].index()]);
                            e.test(&cond, allocs);
                            if Some(t) == after {
                                e.jump_unless(&cond, u);
                            } else {
                                e.jump_if(&cond, t);
                                if Some(u) != after {
                                    e.jump(None, u);
                                }
                            }
                        }
                        m => e.inst(m, allocs),
                    }
                }
            }
        }
        if let Some(to) = e.falls.take().filter(|&to| Some(to) != after) {
            e.jump(None, to);
        }
        e.blocks[b]
    };
    // The first block does the same for every entry, up to where it goes. It often does nothing but that. Then the guest can
    // go straight there.
    let mut entries = vec![];
    if !straight {
        entries.push((pcs[0], block(0, 0, kept.get(1).copied())));
    }
    for (i, &b) in kept.iter().enumerate().skip(1) {
        block(b, 0, kept.get(i + 1).copied());
    }
    if !straight {
        entries.extend(pcs.iter().enumerate().skip(1).map(|(i, &pc)| (pc, block(0, i, None))));
    }
    if straight {
        entries = pcs.iter().zip(c.succs(0)).map(|(&pc, to)| (pc, e.blocks[target[to.index()]])).collect();
    }
    e.out.entries = entries;
    e.land();
    e.finish()
}

fn int(a: Allocation) -> u8 {
    a.as_reg().filter(|r| r.class() == RegClass::Int).unwrap().hw_enc() as u8
}

/// Orders the leading hot blocks in `kept` (keeping cold `note.is_some()` blocks untouched at the tail)
/// using `dragoon_runtime::layout::order`.
///
/// When `straight` is false, block `0` (`kept[0]`) is emitted at the start and falls through into `kept[1]`,
/// so it is included in the layout problem with `pin_first = true`. When `straight` is true, block `0` is a
/// bare `M::Enter` that is not emitted, so only `kept[1..]` is ordered.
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

fn slot(a: Allocation) -> Mem {
    Mem { base: RSP, index: None, disp: a.as_stack().unwrap().index() as i32 * 8 }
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

/// Something in the state structure.
fn state(offset: i32) -> Mem {
    Mem { base: STATE, index: None, disp: offset - STATE_BIAS }
}

impl Emit<'_> {
    fn asm(&mut self) -> &mut Asm {
        &mut self.out.asm
    }

    /// A move the register allocator asked for. It does not know how much of the register matters.
    fn shuffle(&mut self, from: Allocation, to: Allocation) {
        let vectors = self.c.vectors;
        let a = &mut self.out.asm;
        match (from.as_reg(), to.as_reg()) {
            _ if from == to => {}
            (Some(x), Some(_)) if x.class() == RegClass::Int => a.mov(true, int(to), int(from)),
            (Some(_), Some(_)) => a.fmov(float(to), float(from)),
            (Some(x), None) if x.class() == RegClass::Int => a.store(8, slot(to), int(from)),
            (Some(_), None) if vectors => a.v_store(slot(to), float(from)),
            (Some(_), None) => a.fstore(true, slot(to), float(from)),
            (None, Some(x)) if x.class() == RegClass::Int => a.load(true, int(to), slot(from)),
            (None, Some(_)) if vectors => a.v_load(float(to), Rm::M(slot(from))),
            (None, Some(_)) => a.fload(true, float(to), slot(from)),
            (None, None) => unreachable!("the allocator makes no such move"),
        }
    }

    // Control flow.

    fn jump(&mut self, cc: Option<Cc>, to: usize) {
        if self.blocks[to] != UNKNOWN {
            let at = self.blocks[to];
            return self.asm().back(cc, at);
        }
        let near = self.near.get(self.jumps.len()).copied().unwrap_or(false);
        let a = &mut self.out.asm;
        let at = match cc {
            _ if near => a.skip(cc),
            Some(cc) => a.jcc(cc),
            None => a.jmp(),
        };
        self.jumps.push((at, to));
    }

    fn jump_if(&mut self, c: &Cond, to: usize) {
        if c.ordered {
            let over = self.asm().skip(Some(Cc::P));
            // A jump back may be short, so both sizes must fit.
            self.jump(Some(c.cc), to);
            self.asm().land(over);
        } else {
            self.jump(Some(c.cc), to);
        }
    }

    fn jump_unless(&mut self, c: &Cond, to: usize) {
        self.jump(Some(c.cc.not()), to);
        if c.ordered {
            self.jump(Some(Cc::P), to);
        }
    }

    /// Jumps to the exit made next.
    fn cold(&mut self, cc: Option<Cc>) {
        let at = match cc {
            Some(cc) => self.asm().jcc(cc),
            None => self.asm().jmp(),
        };
        let exit = self.out.cold.len() as u32;
        self.exits.push((at, exit));
    }

    /// Sets the flags. The operands come first in `regs`.
    fn test(&mut self, c: &Cond, regs: &[Allocation]) {
        let a = &mut self.out.asm;
        match c.test {
            Test::Regs(wide) => a.alu(Alu::Cmp, wide, int(regs[0]), int(regs[1])),
            Test::Imm(wide, 0) => a.test(wide, int(regs[0]), int(regs[0])),
            Test::Imm(wide, x) => a.alu_imm(Alu::Cmp, wide, Rm::R(int(regs[0])), x),
            Test::Float(double) => a.ucomis(double, float(regs[0]), float(regs[1])),
        }
    }

    // Exits.

    fn constant(&self, v: Value) -> Option<u64> {
        match self.f.inst(v).op {
            Op::Const(x) => Some(x),
            Op::Assumed(i) => Some(self.f.assumptions[i as usize].value),
            _ => None,
        }
    }

    fn vector(&self, v: Value) -> Option<u128> {
        if let Op::Vector(i) = self.f.inst(v).op { Some(self.f.vectors[i as usize]) } else { None }
    }

    /// Both halves, one after the other.
    fn fixed_wide(&mut self, x: u128) -> Place {
        self.out.constants.extend([x as u64, (x >> 64) as u64]);
        Place::constant(self.out.constants.len() - 2)
    }

    fn fixed(&mut self, x: u64) -> Place {
        // Neighbors often share theirs.
        let list = &mut self.out.constants;
        let recent = list.len().saturating_sub(8);
        let i = list[recent..].iter().position(|&y| y == x).map_or(list.len(), |i| recent + i);
        if i == list.len() {
            list.push(x);
        }
        Place::constant(i)
    }

    /// Adds an exit to the tables. `regs` starts with the exit's operands, in the order `lower` made them.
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
        let (map, n) = (from as u32, map.len() as u16);
        self.out.cold.push(Cold { kind, map, n, pc, next, cycles: snap.cycles, done: false, faults: false, resume });
    }

    /// What an exit has of a value, and what to add to the register's number in the tables.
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

    /// Writes an exit's registers to the state. Changes the vector temporary and `free`, but that only when it has read all
    /// of `regs`.
    ///
    /// `free` has the constant `last` afterwards, if there is one.
    fn write(&mut self, s: Snap, regs: &[Allocation], free: u8, last: Option<u64>) {
        let (snap, map) = self.f.snap(s);
        let mut large = std::mem::take(&mut self.large);
        let mut deferred: Vec<(Mem, Value, Allocation)> = vec![];
        let pcs = [Some(snap.pc), snap.next].iter().filter(|pc| matches!(pc, Some(Pc::Value(_)))).count();
        let mut regs = regs[pcs..].iter();
        let mut map = map.iter().peekable();
        while let Some(&(Reg(r), v)) = map.next() {
            let guest = &self.s.guest.regs;
            let d = &guest[r as usize];
            let to = state(d.offset as i32);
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
            // Two halves of eight bytes, of which the second is constant. That is what floating-point registers look like
            // after an operation with single precision.
            let second = map.peek().and_then(|&&(Reg(r), v)| {
                let n = &guest[r as usize];
                let pair = d.ty == Type::I32 && n.ty == Type::I32 && n.offset == d.offset + 4;
                self.constant(v).filter(|_| pair)
            });
            if let Some(mut x) = self.constant(v) {
                if let Some(both) = second.map(|y| y << 32 | x & 0xffff_ffff).filter(|&both| simm(both).is_some()) {
                    (bytes, x) = (8, both);
                    map.next();
                }
                match (bytes, simm(x)) {
                    (8, None) => large.push((to, false, x.into())),
                    _ => self.asm().store_imm(bytes, to, x as i32),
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
                Some(r) if r.class() == RegClass::Int => a.store(bytes, to, int(from)),
                Some(_) => a.fstore(bytes == 8, to, float(from)),
                None if bytes == 1 => {
                    a.fload(false, FTEMP, slot(from));
                    a.v_imm(v::EXTRACT[0], FTEMP, 0, Rm::M(to), 0);
                }
                None => {
                    a.fload(bytes == 8, FTEMP, slot(from));
                    a.fstore(bytes == 8, to, FTEMP);
                }
            }
        }
        // Emit deferred f32 -> f64 exit stores grouped by value so paired halves sharing one value convert once.
        if !deferred.is_empty() {
            deferred.sort_by_key(|x| x.1.0);
            let mut last: Option<Value> = None;
            for (to, v, from) in deferred {
                if last != Some(v) {
                    let widen = matches!(self.f.inst(v).op, Op::Cast(Cast::FWiden, _));
                    let a = &mut self.out.asm;
                    let src = match from.as_reg() {
                        Some(r) if r.class() == RegClass::Int => {
                            a.mov_to_vector(false, FTEMP, int(from));
                            FTEMP
                        }
                        Some(_) => float(from),
                        None => {
                            a.fload(false, FTEMP, slot(from));
                            FTEMP
                        }
                    };
                    if widen {
                        a.ucomis(false, src, src);
                        let nan = a.jcc(Cc::P);
                        a.convert(true, FTEMP, src);
                        let next = a.here();
                        self.rare.push((nan, Rare::Widen(FTEMP, src, true), next));
                    } else {
                        a.convert(true, FTEMP, src);
                    }
                    last = Some(v);
                }
                self.out.asm.fstore(true, to, FTEMP);
            }
        }
        // One store each. Whoever reads the register next, such as a function its return address, would have to wait for
        // two halves to reach the cache.
        if let Some(i) = large.iter().position(|&(_, wide, x)| !wide && last == Some(x as u64)) {
            large[i..].rotate_left(1);
        }
        let a = &mut self.out.asm;
        let mut has = None;
        for (to, wide, x) in large.drain(..) {
            let (low, high) = (x as u64, (x >> 64) as u64);
            a.imm(free, low);
            has = (!wide).then_some(low);
            if !wide {
                a.store(8, to, free);
                continue;
            }
            a.mov_to_vector(true, FTEMP, free);
            if high == low {
                a.v(v::ZIP_LOW[3], FTEMP, FTEMP, Rm::R(FTEMP));
            } else if high != 0 {
                a.imm(free, high);
                a.v_imm(v::INSERT[3], FTEMP, FTEMP, Rm::R(free), 1);
            }
            a.v_store(to, FTEMP);
        }
        if let Some(x) = last.filter(|_| has != last) {
            a.imm(free, x);
        }
        self.large = large;
    }

    /// Writes a vector, or something smaller with zeros above it. That is a constant if it has no place, and given back
    /// unless it is 0.
    fn write_wide(&mut self, to: Mem, v: Value, from: Option<Allocation>) -> Option<u128> {
        let wide = self.f.inst(v).ty != Some(Type::I32);
        let whole = self.f.inst(v).ty == Some(Type::V128);
        let constant = self.vector(v).or(self.constant(v).map(u128::from));
        let zero = self.c.zero[v.0 as usize];
        let a = &mut self.out.asm;
        let mut reg = FTEMP;
        match (constant, from) {
            (Some(0), _) => a.fzero(FTEMP),
            // Like the exit's own constants, this one is not among those that `lower` knows.
            (Some(x), _) => return Some(x),
            (_, Some(from)) => match from.as_reg() {
                Some(r) if r.class() == RegClass::Int => a.mov_to_vector(wide, FTEMP, int(from)),
                Some(_) if whole || zero => reg = float(from),
                Some(_) if wide => a.v(v::LOW_HALF, FTEMP, 0, Rm::R(float(from))),
                Some(_) => a.v_imm(v::INSERT_FLOAT, FTEMP, float(from), Rm::R(float(from)), 14),
                None if whole => a.v_load(FTEMP, Rm::M(slot(from))),
                None => a.fload(wide, FTEMP, slot(from)),
            },
            (None, None) => unreachable!(),
        }
        a.v_store(to, reg);
        None
    }

    /// The end of a region: straight to the next one if the emulator's table has it.
    fn leave(&mut self, how: Leave, s: Snap, regs: &[Allocation]) {
        let (snap, _) = self.f.snap(s);
        let kind = match how {
            Leave::Jump => Kind::Jump,
            Leave::Call(to) => Kind::Call(self.fixed(to)),
            Leave::Return => Kind::Return,
            Leave::Stop(why) => Kind::Stop(why),
        };
        let extra = self.out.extra;
        let give_back = |a: &mut Asm| {
            if extra > 0 {
                a.alu_imm(Alu::Add, true, Rm::R(RSP), extra);
            }
        };
        let stop = matches!(how, Leave::Stop(_));
        let calls = calls(self.s).is_some();
        // The engine uses a call that returns nowhere as a jump.
        let back = if let Leave::Call(to) = how { Some(to).filter(|&to| calls && to != NO_NEXT) } else { None };
        if let (Some(limit), None, false) = (self.s.layout.limit(), snap.next, stop) {
            return self.quick(kind, back, state(limit), s, regs);
        }
        if let (Leave::Stop(reason), false, Pc::Const(pc), None) = (how, calls, snap.pc, snap.next)
            && self.f.snap(s).1.is_empty()
            && snap.cycles == 0
        {
            give_back(self.asm());
            let a = &mut self.out.asm;
            a.imm(RAX, pc);
            a.imm(RCX, crate::exits::CLEAN_STOP);
            a.imm(RDX, u64::from(reason));
            self.out.shared.push((a.jmp(), |s| s.leave_clean));
            return;
        }
        if let (Leave::Return, true, Pc::Value(_), None) = (how, calls, snap.pc, snap.next) {
            self.write(s, regs, TEMP, None);
            self.tick(snap.cycles);
            give_back(self.asm());
            let a = &mut self.out.asm;
            a.mov(true, TEMP, int(regs[0]));
            a.alu_rm(Alu::Cmp, true, TEMP, Rm::M(Mem { base: RSP, index: None, disp: 8 }));
            self.out.shared.push((a.jcc(Cc::NE), |s| s.search));
            return a.ret();
        }
        if let (true, Pc::Const(to), None, false) = (self.s.layout.patch, snap.pc, snap.next, stop) {
            // The exit comes last, when there is nothing left to save.
            self.write(s, regs, TEMP, back);
            self.tick(snap.cycles);
            give_back(self.asm());
            let at = match back {
                Some(back) => {
                    self.note(TEMP);
                    let at = self.asm().call_later();
                    self.come_back(back);
                    at
                }
                None => self.asm().jmp_later(),
            };
            let exit = self.out.cold.len();
            self.exits.push((at, exit as u32));
            self.out.jumps.push((to, at, exit));
            let pc = self.fixed(to);
            let none =
                Cold { kind, map: 0, n: 0, pc, next: Place::NONE, cycles: 0, done: true, faults: false, resume: 0 };
            return self.out.cold.push(none);
        }
        let (Some(links), None, false) = (self.s.layout.links, snap.next, stop) else {
            self.cold(None);
            return self.exit(s, kind, regs);
        };
        if let (true, Pc::Value(v)) = (self.s.layout.patch && !matches!(how, Leave::Return), snap.pc)
            && let Some(spot) = self.cur_spot
        {
            let is_call = matches!(how, Leave::Call(_));
            let rec = icp::record_slot(spot.pc, spot.side, is_call);
            let hot = icp::promoted_target(spot.pc, spot.side, is_call);
            if rec.is_some() || hot.is_some() {
                let pc_reg = int(regs[0]);
                let wide = self.f.inst(v).ty == Some(Type::I64);
                self.write(s, regs, TEMP, back);
                self.tick(snap.cycles);
                give_back(self.asm());
                if let Some(slot_addr) = rec {
                    self.emit_icp_record(pc_reg, wide, slot_addr);
                }
                if let Some(hot_pc) = hot {
                    let scratch = if pc_reg == RAX { RCX } else { RAX };
                    if !wide {
                        self.asm().alu_imm(Alu::Cmp, false, Rm::R(pc_reg), hot_pc as i32);
                    } else if let Ok(imm32) = i32::try_from(hot_pc as i64) {
                        self.asm().alu_imm(Alu::Cmp, true, Rm::R(pc_reg), imm32);
                    } else {
                        self.asm().imm(scratch, hot_pc);
                        self.asm().alu(Alu::Cmp, true, pc_reg, scratch);
                    }
                    let miss = self.asm().jcc(Cc::NE);
                    let fast_at = match back {
                        Some(back) => {
                            self.note(TEMP);
                            let at = self.asm().call_later();
                            self.come_back(back);
                            at
                        }
                        None => self.asm().jmp_later(),
                    };
                    let fast_exit = self.out.cold.len();
                    self.exits.push((fast_at, fast_exit as u32));
                    self.out.jumps.push((hot_pc, fast_at, fast_exit));
                    let hot_place = self.fixed(hot_pc);
                    self.out.cold.push(Cold {
                        kind,
                        map: 0,
                        n: 0,
                        pc: hot_place,
                        next: Place::NONE,
                        cycles: 0,
                        done: true,
                        faults: false,
                        resume: 0,
                    });
                    let slow_exit = self.out.cold.len();
                    self.out.cold.push(Cold {
                        kind,
                        map: 0,
                        n: 0,
                        pc: Place::int(pc_reg),
                        next: Place::NONE,
                        cycles: 0,
                        done: true,
                        faults: false,
                        resume: 0,
                    });
                    let after = self.asm().here();
                    self.rare.push((
                        miss,
                        Rare::IcpMiss { pc_reg, wide, exit: slow_exit as u32, back, quick: false },
                        after,
                    ));
                    return;
                }
                if !wide {
                    self.asm().mov(false, pc_reg, pc_reg);
                }
                let slow_exit = self.out.cold.len();
                self.out.cold.push(Cold {
                    kind,
                    map: 0,
                    n: 0,
                    pc: Place::int(pc_reg),
                    next: Place::NONE,
                    cycles: 0,
                    done: true,
                    faults: false,
                    resume: 0,
                });
                let found = self.look_up(pc_reg, slow_exit as u32);
                if let Some(back) = back {
                    self.note(TEMP);
                    self.asm().call_rm(Rm::R(found));
                    self.come_back(back);
                } else {
                    self.asm().jmp_rm(Rm::R(found));
                }
                return;
            }
        }
        let to = match links {
            Links::Hashed(links) => self.hashed(links, snap.pc, regs),
            Links::Direct(links) => match self.direct(links, snap.pc, regs) {
                Some(to) => to,
                None => {
                    self.cold(None);
                    return self.exit(s, kind, regs);
                }
            },
        };
        self.exit(s, kind, regs);
        // `to` may need the temporary. Nobody needs the other registers any more.
        self.write(s, regs, RAX, back);
        self.tick(snap.cycles);
        give_back(self.asm());
        if let Some(back) = back {
            self.note(RAX);
            self.asm().call_rm(to);
            self.come_back(back);
        } else {
            self.asm().jmp_rm(to);
        }
    }

    /// The end of a region with a [`Layout::limit`](dragoon_runtime::Layout::limit). Its exit is only for when everything is
    /// in the state.
    fn quick(&mut self, kind: Kind, back: Option<u64>, limit: Mem, s: Snap, regs: &[Allocation]) {
        let pc = self.f.snap(s).0.pc;
        let extra = self.out.extra;
        let give_back = |a: &mut Asm| {
            if extra > 0 {
                a.alu_imm(Alu::Add, true, Rm::R(RSP), extra);
            }
        };
        let returns = matches!(kind, Kind::Return);
        // `noted` gets the pc to come back to. Unless this is a call, or that takes a longer constant, nobody needs it.
        let (to, noted) = match pc {
            Pc::Const(to) => (Err(to), RAX),
            Pc::Value(_) => (Ok(int(regs[0])), TEMP),
        };
        self.write(s, regs, noted, back);
        give_back(self.asm());
        if let (Ok(to), true) = (to, returns) {
            debug_assert_eq!(to, RETURN);
            let a = &mut self.out.asm;
            a.alu_rm(Alu::Cmp, true, to, Rm::M(Mem { base: RSP, index: None, disp: 8 }));
            self.out.shared.push((a.jcc(Cc::NE), |s| s.search));
            return a.ret();
        }
        // Whether there is room for a call, and nobody wants the thread to stop.
        self.asm().alu_rm(Alu::Cmp, true, RSP, Rm::M(limit));
        self.cold(Some(Cc::B));
        let exit = self.out.cold.len();
        let pc = match to {
            Ok(to) => Place::int(to),
            Err(to) => self.fixed(to),
        };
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
        match to {
            Err(to) => {
                if back.is_some() {
                    self.asm().push(noted);
                }
                let at = if back.is_some() { self.asm().call_later() } else { self.asm().jmp_later() };
                self.exits.push((at, exit as u32));
                self.out.jumps.push((to, at, exit));
            }
            Ok(to) => {
                let is_call = matches!(kind, Kind::Call(_));
                let rec = self.cur_spot.and_then(|sp| icp::record_slot(sp.pc, sp.side, is_call));
                let hot = self.cur_spot.and_then(|sp| icp::promoted_target(sp.pc, sp.side, is_call));
                if let Some(slot_addr) = rec {
                    self.emit_icp_record(to, true, slot_addr);
                }
                if let Some(hot_pc) = hot {
                    let scratch = if to == RAX { RCX } else { RAX };
                    if let Ok(imm32) = i32::try_from(hot_pc as i64) {
                        self.asm().alu_imm(Alu::Cmp, true, Rm::R(to), imm32);
                    } else {
                        self.asm().imm(scratch, hot_pc);
                        self.asm().alu(Alu::Cmp, true, to, scratch);
                    }
                    let miss = self.asm().jcc(Cc::NE);
                    if back.is_some() {
                        self.asm().push(noted);
                    }
                    let fast_at = if back.is_some() { self.asm().call_later() } else { self.asm().jmp_later() };
                    let fast_exit = self.out.cold.len();
                    self.exits.push((fast_at, fast_exit as u32));
                    self.out.jumps.push((hot_pc, fast_at, fast_exit));
                    let hot_place = self.fixed(hot_pc);
                    self.out.cold.push(Cold {
                        kind,
                        map: 0,
                        n: 0,
                        pc: hot_place,
                        next: Place::NONE,
                        cycles: 0,
                        done: true,
                        faults: false,
                        resume: 0,
                    });
                    let after = self.asm().here();
                    self.rare.push((
                        miss,
                        Rare::IcpMiss { pc_reg: to, wide: true, exit: exit as u32, back, quick: true },
                        after,
                    ));
                } else {
                    let found = self.look_up(to, exit as u32);
                    let a = &mut self.out.asm;
                    if back.is_some() {
                        a.push(noted);
                        a.call_rm(Rm::R(found));
                    } else {
                        a.jmp_rm(Rm::R(found));
                    }
                }
            }
        }
        if let Some(back) = back {
            // Whoever returns has the pc in this register, too. The stub finds it there if there is no region.
            self.asm().pop(RETURN);
            match self.back.iter().find(|x| x.0 == back) {
                Some(&(_, block)) => {
                    if extra > 0 {
                        self.asm().alu_imm(Alu::Sub, true, Rm::R(RSP), extra);
                    }
                    self.falls = Some(block);
                }
                None => {
                    let at = self.asm().jmp_later();
                    self.out.landings.push((back, at));
                }
            }
        }
    }

    /// Emits an inline Boyer-Moore majority-target recorder for computed leaves (only when `DRAGOON_ICP_SAVE` is set).
    fn emit_icp_record(&mut self, pc_reg: u8, wide: bool, slot_addr: u64) {
        let mut scratch = [RAX, RCX, RDX].into_iter().filter(|&r| r != pc_reg);
        let r_ptr = scratch.next().unwrap();
        let r_val = scratch.next().unwrap();
        let m_target = Mem { base: r_ptr, index: None, disp: 0 };
        let m_hits = Mem { base: r_ptr, index: None, disp: 8 };
        let m_total = Mem { base: r_ptr, index: None, disp: 12 };
        let a = self.asm();
        a.imm(r_ptr, slot_addr);
        a.mov(wide, r_val, pc_reg);
        a.alu_imm(Alu::Add, false, Rm::M(m_total), 1);
        a.alu_rm(Alu::Cmp, true, r_val, Rm::M(m_target));
        let hit = a.skip(Some(Cc::E));
        a.alu_imm(Alu::Cmp, false, Rm::M(m_hits), 0);
        let dec = a.skip(Some(Cc::NE));
        a.store(8, m_target, r_val);
        a.store_imm(4, m_hits, 1);
        let done1 = a.skip(None);
        a.land(dec);
        a.alu_imm(Alu::Sub, false, Rm::M(m_hits), 1);
        let done2 = a.skip(None);
        a.land(hit);
        a.alu_imm(Alu::Add, false, Rm::M(m_hits), 1);
        a.land(done1);
        a.land(done2);
    }

    /// Finds the code for the pc in a register, which stays as it is, or goes to an exit. Changes any other register but
    /// the temporary.
    fn look_up(&mut self, pc: u8, exit: u32) -> u8 {
        let found = if pc == RAX { RCX } else { RAX };
        let mut none = |a: &mut Asm, cc| self.exits.push((a.jcc(cc), exit));
        let a = &mut self.out.asm;
        match self.s.layout.links.expect("there are no calls without links") {
            Links::Direct(links) if links.twice => {
                // The lowest two bits come right above the upper 30.
                a.rorx(true, found, Rm::R(pc), 34);
                a.alu_imm(Alu::Cmp, false, Rm::R(found), (links.start >> 34) as i32);
                none(a, Cc::NE);
                a.load(true, found, Mem { base: pc, index: Some((pc, 0)), disp: 0 });
            }
            Links::Direct(links) => {
                a.imm(found, links.start.wrapping_neg());
                a.alu(Alu::Add, true, found, pc);
                // A misaligned pc becomes a very large number.
                a.rorx(true, found, Rm::R(found), links.shift);
                a.alu_imm(Alu::Cmp, true, Rm::R(found), links.count as i32);
                none(a, Cc::AE);
                a.shift_imm(Shift::Shl, true, found, 3);
                a.alu_rm(Alu::Add, true, found, Rm::M(state(links.table)));
                a.load(true, found, Mem { base: found, index: None, disp: 0 });
            }
            Links::Hashed(links) => {
                a.rorx(true, found, Rm::R(pc), links.shift);
                a.alu_imm(Alu::And, false, Rm::R(found), (1 << links.bits) - 1);
                // An entry has 16 bytes.
                a.shift_imm(Shift::Shl, true, found, 4);
                a.alu_rm(Alu::Add, true, found, Rm::M(state(links.table)));
                a.alu_rm(Alu::Cmp, true, pc, Rm::M(Mem { base: found, index: None, disp: 0 }));
                none(a, Cc::NE);
                a.load(true, found, Mem { base: found, index: None, disp: 8 });
                return found;
            }
        }
        a.test(true, found, found);
        none(a, Cc::E);
        found
    }

    /// Before a guest call: notes the pc in this register as the one to come back to.
    fn note(&mut self, pc: u8) {
        let a = &mut self.out.asm;
        a.test_bit(RSP, DEEP);
        let at = a.jcc(Cc::AE);
        self.rare.push((at, Rare::Deep, a.here()));
        a.push(pc);
    }

    /// After a guest call: goes on at the pc it has come back to.
    fn come_back(&mut self, pc: u64) {
        let a = &mut self.out.asm;
        // For the stub, if there is no region.
        a.pop(TEMP);
        let at = a.jmp_later();
        self.out.landings.push((pc, at));
    }

    /// Has guest calls come back to the region's own entries, where it has them.
    fn land(&mut self) {
        let own = |&(pc, at): &(u64, usize)| Some((at, self.out.entries.iter().find(|e| e.0 == pc)?.1));
        let linked: Vec<_> = self.out.landings.iter().filter_map(own).collect();
        linked.iter().for_each(|&(at, to)| self.out.asm.patch(at, to));
        let entries = &self.out.entries;
        self.out.landings.sort_by_key(|&(pc, _)| !entries.iter().any(|e| e.0 == pc));
        self.out.own = linked.len();
    }

    /// Finds the region for a pc, which is in the first register if it is not constant, or goes to the exit made next.
    /// Gives where the address is. May use the temporary for that.
    fn hashed(&mut self, links: Hashed, pc: Pc, regs: &[Allocation]) -> Rm {
        let table = state(links.table);
        let entry = match pc {
            Pc::Const(pc) => {
                let at = Mem { base: TEMP, index: None, disp: links.index(pc) as i32 * 16 };
                self.asm().load(true, TEMP, table);
                if let Some(x) = simm(pc) {
                    self.asm().alu_imm(Alu::Cmp, true, Rm::M(at), x);
                } else {
                    self.asm().alu_imm(Alu::Cmp, false, Rm::M(at), pc as i32);
                    self.cold(Some(Cc::NE));
                    self.asm().alu_imm(Alu::Cmp, false, Rm::M(Mem { disp: at.disp + 4, ..at }), (pc >> 32) as i32);
                }
                at
            }
            Pc::Value(_) => {
                let pc = int(regs[0]);
                // An entry has 16 bytes.
                let a = self.asm();
                a.mov(true, TEMP, pc);
                match 4 - i32::from(links.shift) {
                    0 => {}
                    n @ 1.. => a.shift_imm(Shift::Shl, true, TEMP, n as u8),
                    n => a.shift_imm(Shift::Shr, true, TEMP, -n as u8),
                }
                a.alu_imm(Alu::And, false, Rm::R(TEMP), ((1 << links.bits) - 1) << 4);
                a.alu_rm(Alu::Add, true, TEMP, Rm::M(table));
                let at = Mem { base: TEMP, index: None, disp: 0 };
                a.alu_rm(Alu::Cmp, true, pc, Rm::M(at));
                at
            }
        };
        self.cold(Some(Cc::NE));
        Rm::M(Mem { disp: entry.disp + 8, ..entry })
    }

    /// Whether a pc obviously has 32 bits and ends in this many zeros.
    fn aligned(&self, pc: Value, bits: u8) -> bool {
        let Op::Bin(Bin::And, _, m) = self.f.inst(pc).op else { return false };
        self.constant(m).is_some_and(|m| m >> 32 == 0 && m.trailing_zeros() >= bits.into())
    }

    /// The same for a table with one entry for each pc. None if this one has no entry.
    fn direct(&mut self, links: Direct, pc: Pc, regs: &[Allocation]) -> Option<Rm> {
        let table = state(links.table);
        let at = |disp| Mem { base: TEMP, index: None, disp };
        match pc {
            Pc::Const(pc) => {
                let disp = i32::try_from(links.index(pc)? * 8).ok()?;
                self.asm().load(true, TEMP, table);
                self.asm().load(true, TEMP, at(disp));
            }
            // With an entry for every address, there is nothing to check. All of its register is the pc.
            Pc::Value(v) if links.whole() && self.aligned(v, links.shift) => {
                self.asm().load(true, TEMP, table);
                self.asm().load(true, TEMP, Mem { index: Some((int(regs[0]), 3 - links.shift)), ..at(0) });
            }
            Pc::Value(v) => {
                let (pc, wide) = (int(regs[0]), self.f.inst(v).ty == Some(Type::I64));
                match i32::try_from((links.start as i64).wrapping_neg()) {
                    _ if !wide => self.subtract_low(TEMP, pc, 0, links.start),
                    Ok(disp) => self.asm().lea(true, TEMP, Mem { base: pc, index: None, disp }),
                    Err(_) => {
                        self.asm().imm(TEMP, links.start.wrapping_neg());
                        self.asm().alu(Alu::Add, true, TEMP, pc);
                    }
                }
                // A misaligned pc becomes a very large number.
                self.asm().rorx(wide, TEMP, Rm::R(TEMP), links.shift);
                self.asm().alu_imm(Alu::Cmp, wide, Rm::R(TEMP), links.count as i32);
                self.cold(Some(Cc::AE));
                self.asm().shift_imm(Shift::Shl, true, TEMP, 3);
                self.asm().alu_rm(Alu::Add, true, TEMP, Rm::M(table));
                self.asm().load(true, TEMP, at(0));
            }
        }
        self.asm().test(true, TEMP, TEMP);
        self.cold(Some(Cc::E));
        Some(Rm::R(TEMP))
    }

    /// Goes to the exit made next if this many more cycles are past the deadline, or another thread asks for it.
    fn late(&mut self, cycles: u32) {
        if let Some(limit) = self.s.layout.limit() {
            // It leaves as well if the stack is too low for another call. That does no harm.
            self.asm().alu_rm(Alu::Cmp, true, RSP, Rm::M(state(limit)));
            return self.cold(Some(Cc::B));
        }
        if self.s.layout.counts {
            // Often the counter was the last to change, and the flags are there.
            if !self.ticked || cycles != 0 {
                self.asm().alu_imm(Alu::Cmp, true, Rm::R(COUNT), -i32::try_from(cycles).unwrap());
            }
            self.cold(Some(Cc::G));
        }
        if let Some(stop) = self.s.layout.stop {
            self.asm().cmp_byte(state(stop), 0);
            self.cold(Some(Cc::NE));
        }
    }

    fn tick(&mut self, n: u32) {
        if n != 0 {
            assert!(self.s.layout.counts, "the region still counts cycles");
            self.asm().alu_imm(Alu::Add, true, Rm::R(COUNT), n.try_into().unwrap());
        }
    }

    // Guest memory.

    /// Computes with a constant of any size. `temp` is only there if the plan asked for it.
    fn big(&mut self, op: Option<Alu>, wide: bool, x: u64, temp: Option<u8>) {
        let a = &mut self.out.asm;
        let short = if wide { simm(x) } else { Some(x as i32) };
        match (op, short) {
            (Some(op), Some(x)) => a.alu_imm(op, wide, Rm::R(TEMP), x),
            (None, Some(x)) => a.test_imm(wide, TEMP, x),
            (op, None) => {
                a.imm(temp.unwrap(), x);
                match op {
                    Some(op) => a.alu(op, true, TEMP, temp.unwrap()),
                    None => a.test(true, TEMP, temp.unwrap()),
                }
            }
        }
    }

    /// Sets the temporary to an address minus the value its upper bits must have. For plain memory that is the offset.
    fn subtract(&mut self, wide: bool, base: u8, offset: i32, value: u64, temp: Option<u8>) {
        if !wide {
            return self.subtract_low(TEMP, base, offset, value);
        }
        let a = &mut self.out.asm;
        let start = |disp| Mem { base, index: None, disp };
        match i32::try_from(i64::from(offset) - value as i64) {
            Ok(0) => a.mov(true, TEMP, base),
            Ok(disp) => a.lea(true, TEMP, start(disp)),
            Err(_) => {
                if offset == 0 {
                    a.mov(true, TEMP, base);
                } else {
                    a.lea(true, TEMP, start(offset));
                }
                self.big(Some(Alu::Sub), true, value, temp);
            }
        }
    }

    /// Sets the temporary to how far an address is before `end`, if that takes one instruction where [`Self::subtract`] by
    /// `value` would take two.
    fn before(&mut self, base: u8, offset: i32, value: u64, end: u64) -> bool {
        let disp = |x: u64| i32::try_from(i64::from(offset) - x as i64);
        let (Err(_), Ok(disp)) = (disp(value), disp(end)) else { return false };
        self.asm().lea(true, TEMP, Mem { base, index: None, disp });
        self.asm().neg(true, TEMP);
        true
    }

    /// The lower half of that, in any register.
    fn subtract_low(&mut self, to: u8, base: u8, offset: i32, value: u64) {
        match offset.wrapping_sub(value as i32) {
            0 => self.asm().mov(false, to, base),
            disp => self.asm().lea(false, to, Mem { base, index: None, disp }),
        }
    }

    /// Finds an access in host memory, after checking its address if it needs that. None if it is never in plain memory.
    /// Leaves the offset in the temporary if the access has to compute that, or if `keep` asks for it.
    fn locate(&mut self, to: &Target, p: &Plan, base: Option<u8>, temp: Option<u8>, keep: bool) -> bool {
        let Some(base) = base else { return to.fixed.unwrap().at.is_some() };
        if p.faults {
            // Nothing to check. The tables compute their index themselves.
            if !p.direct {
                self.asm().lea(true, TEMP, Mem { base, index: None, disp: to.offset });
            }
            return true;
        }
        if p.mask != 0 && p.direct && p.wide && !keep {
            // The last address that is good. All others are a smaller multiple of the alignment before it. The bits that
            // must be zero are the same for these distances as for offsets.
            let last = p.value + (!p.mask & self.s.guest.spaces[to.acc.space.0 as usize].offset_mask);
            if self.before(base, to.offset, p.value, last) {
                self.big(None, true, p.mask, temp);
                self.cold(Some(Cc::NE));
                return true;
            }
        }
        if p.mask != 0 || !p.direct || keep {
            self.subtract(p.wide, base, to.offset, p.value, temp);
        }
        if p.mask != 0 {
            // The bits that must be zero are the same after a subtraction as after an exclusive or, because `value` has
            // no others.
            self.big(None, p.wide, p.mask, temp);
            self.cold(Some(Cc::NE));
        }
        self.cut(p, temp);
        true
    }

    /// How far a space's pointer is from its first byte.
    fn unbias(&self, space: u8) -> i32 {
        if space == 0 { self.unbias } else { 0 }
    }

    /// Fixed host address below 2 GiB for `space`, if configured.
    fn low(&self, space: u8) -> Option<i32> {
        (space == 0).then_some(self.s.quick.low).flatten()
    }

    /// The table's first entry. `pointer` is the space's.
    fn table(&self, t: ByteMap, space: u8, pointer: u8) -> Mem {
        let (base, disp) = match t.base {
            Base::State => (STATE, t.offset - STATE_BIAS),
            Base::Memory => {
                if let Some(low) = self.low(space) {
                    (ABS, low + t.offset)
                } else {
                    let disp = i64::from(t.offset) + i64::from(self.unbias(space));
                    (pointer, disp.try_into().expect("a table is too far from its memory"))
                }
            }
            Base::Zero => unreachable!("only flat memory has its tables there"),
        };
        Mem { base, index: None, disp }
    }

    /// Marks the entry for an address, whose table always has the same place.
    fn mark(&mut self, t: ByteMap, to: Mem) {
        self.asm().lea(true, TEMP, to);
        self.asm().shift_imm(Shift::Shr, true, TEMP, t.shift);
        self.asm().store_imm(1, Mem { base: TEMP, index: None, disp: t.offset }, 1);
    }

    /// Where the access goes in host memory. May change the temporary, which has the offset.
    fn host(&mut self, to: &Target, p: &Plan, base: Option<u8>, pointer: u8) -> Mem {
        let space = to.acc.space.0;
        let low = self.low(space);
        let unbias = self.unbias(space);
        let Some(base) = base else {
            let at = to.fixed.unwrap().at.unwrap() ^ i32::from(p.flip);
            if let Some(low) = low {
                return Mem { base: ABS, index: None, disp: low + at };
            }
            return Mem { base: pointer, index: None, disp: at + unbias };
        };
        if p.flat {
            return Mem { base, index: None, disp: to.offset };
        }
        if p.direct {
            let host_base = if low.is_some() { ABS } else { RAM };
            return Mem { base: host_base, index: Some((base, 0)), disp: p.direct_disp };
        }
        if p.flip != 0 {
            self.asm().alu_imm(Alu::Xor, p.faults, Rm::R(TEMP), p.flip.into());
        }
        let fault_disp = || {
            let s = &self.s.guest.spaces[space as usize];
            let v = if s.addr == Type::I64 { s.check_value as i64 } else { s.check_value as u32 as i64 };
            i32::try_from(i64::from(low.unwrap_or(unbias)) - v).expect("guarded space displacement fits in i32")
        };
        if let Some(low) = low {
            let disp = if p.faults { fault_disp() } else { low + p.plus };
            return Mem { base: ABS, index: Some((TEMP, 0)), disp };
        }
        // The whole address goes with the pointer that makes up for its upper bits.
        Mem { base: pointer, index: Some((TEMP, 0)), disp: if p.faults { fault_disp() } else { p.plus + unbias } }
    }

    /// The address of an access as its exit needs it: what has the base, and what to add.
    fn address(&mut self, to: &Target, base: Option<u8>) -> (Place, i32) {
        match base {
            Some(r) => (Place::int(r), to.offset),
            None => (self.fixed(to.fixed.unwrap().addr), 0),
        }
    }

    fn cut(&mut self, p: &Plan, temp: Option<u8>) {
        if let Some(mask) = p.cut {
            if mask >> 32 == 0 {
                self.asm().alu_imm(Alu::And, false, Rm::R(TEMP), mask as i32);
            } else {
                self.big(Some(Alu::And), true, mask, temp);
            }
        }
    }

    fn load(&mut self, m: M, regs: &[Allocation]) {
        let M::Load { to, ty, float: vector, exit } = m else { unreachable!() };
        let (p, acc) = (plan(self.s, &to, None, vector), to.acc);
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
        let temp = take(p.temps);
        if self.locate(&to, &p, base, temp, false) {
            let from = self.host(&to, &p, base, pointer);
            let from = Mem { index: index.zip(to.index).or(from.index), ..from };
            self.may_fault(&p);
            self.read(acc, &p, ty, vector, d, from);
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

    /// Notes that the next machine instruction may fault. The exit made next is the one to take then.
    fn may_fault(&mut self, p: &Plan) {
        if p.faults {
            self.out.faults.push((self.out.asm.here(), self.out.cold.len()));
        }
    }

    /// The first instruction is the one that touches memory.
    fn read(&mut self, acc: Access, p: &Plan, ty: Type, vector: bool, d: Allocation, from: Mem) {
        let a = &mut self.out.asm;
        let wide = ty == Type::I64;
        if acc.bytes == 16 {
            a.v_load(float(d), Rm::M(from));
        } else if vector {
            a.fload(acc.bytes == 8, float(d), from);
            if p.halves {
                a.fswap(float(d), Rm::R(float(d)));
            }
        } else {
            let d = int(d);
            match (acc.bytes, p.swap) {
                (1, _) | (2, false) => a.load_extend(acc.bytes, acc.signed, wide, d, Rm::M(from)),
                (2, true) => {
                    a.movbe(2, false, d, from);
                    a.load_extend(2, acc.signed, wide, d, Rm::R(d));
                }
                (4, false) if acc.signed && wide => a.load_extend(4, true, true, d, Rm::M(from)),
                (4, false) => a.load(false, d, from),
                (4, true) => {
                    a.movbe(4, false, d, from);
                    if acc.signed && wide {
                        a.load_extend(4, true, true, d, Rm::R(d));
                    }
                }
                (_, false) if p.halves => a.rorx(true, d, Rm::M(from), 32),
                (_, false) => a.load(true, d, from),
                (_, true) => {
                    a.movbe(8, false, d, from);
                    if p.halves {
                        a.rorx(true, d, Rm::R(d), 32);
                    }
                }
            }
        }
    }

    fn store(&mut self, m: M, regs: &[Allocation]) {
        let M::Store { to, value, exit } = m else { unreachable!() };
        let (acc, constant) = (to.acc, matches!(value, Stored::Const(_)));
        let p = plan(self.s, &to, Some(constant), matches!(value, Stored::Float));
        let mut rest = regs;
        let mut take = |n: usize| {
            let (now, later) = rest.split_at(n);
            rest = later;
            now
        };
        let base = take(usize::from(to.fixed.is_none())).first().map(|&r| int(r));
        let index = take(usize::from(to.index.is_some())).first().map(|&r| int(r));
        let from = take(usize::from(!constant)).first().copied();
        let pointer = take(usize::from(acc.space.0 != 0)).first().map_or(RAM, |&r| int(r));
        let temps = take(p.temps);
        let temp = temps.first().map(|&r| int(r));
        let mut piped = false;
        if self.locate(&to, &p, base, temp, p.tables != [None, None] && !p.flat) {
            self.write_memory(&to, &p, (value, from), (base, index), pointer, temps);
        } else if let Some(pipe) = self.s.quick.pipe
            && let Some(f) = to.fixed
            && acc.bytes <= 8
            && !p.halves
            && (f.addr & pipe.mask) == pipe.value
            && from.is_none_or(|r| r.as_reg().is_some())
        {
            let a = &mut self.out.asm;
            a.load(true, TEMP, state(pipe.cur));
            a.alu_rm(Alu::Cmp, true, TEMP, Rm::M(state(pipe.end)));
            self.cold(Some(Cc::AE));
            let dst = Mem { base: TEMP, index: None, disp: 0 };
            let a = &mut self.out.asm;
            match (value, from) {
                (Stored::Const(x), _) => a.store_imm(acc.bytes, dst, x),
                (Stored::Float, Some(r)) => a.fstore(acc.bytes == 8, dst, float(r)),
                (_, Some(r)) => {
                    let r = int(r);
                    if p.swap {
                        a.movbe(acc.bytes, true, r, dst);
                    } else {
                        a.store(acc.bytes, dst, r);
                    }
                }
                _ => unreachable!(),
            }
            a.alu_imm(Alu::Add, true, Rm::R(TEMP), i32::from(acc.bytes));
            a.store(8, state(pipe.cur), TEMP);
            piped = true;
        } else {
            self.cold(None);
        }
        if p.exit && acc.bytes == 16 {
            self.exit(exit, Kind::Guard, rest);
        } else if p.exit {
            let value = match value {
                // The slow path wants the guest's value again.
                Stored::Const(x) => self.fixed(host_order(x as i64 as u64, acc.bytes, &p)),
                _ => place(from.unwrap()),
            };
            let (base, offset) = self.address(&to, base);
            self.exit(exit, Kind::Store { acc, base, offset, value, piped }, rest);
        }
    }

    fn cas(&mut self, to: Target, exit: Snap, regs: &[Allocation]) {
        let (acc, p) = (to.acc, plan(self.s, &to, Some(false), false));
        let (address, regs) = regs[1..].split_at(usize::from(to.fixed.is_none()));
        let (new, regs) = (regs[1], &regs[2..]);
        let (pointer, regs) = regs.split_at(usize::from(acc.space.0 != 0));
        let (temps, rest) = regs.split_at(p.temps);
        let base = address.first().map(|&r| int(r));
        let pointer = pointer.first().map_or(RAM, |&r| int(r));
        if self.locate(&to, &p, base, temps.first().map(|&r| int(r)), p.tables != [None, None] && !p.flat) {
            self.write_memory(&to, &p, (Stored::Exchange, Some(new)), (base, None), pointer, temps);
        } else {
            self.cold(None);
        }
        self.exit(exit, Kind::Guard, rest);
    }

    /// The part of a store that follows once its address is known to be good.
    fn write_memory(
        &mut self,
        to: &Target,
        p: &Plan,
        (value, from): (Stored, Option<Allocation>),
        (base, index): (Option<u8>, Option<u8>),
        pointer: u8,
        temps: &[Allocation],
    ) {
        // An index in the tables stays good if both use the same. It takes the offset's register if nothing else needs that.
        let keep = temps.first().map_or(TEMP, |&r| int(r));
        let space = to.acc.space.0;
        let mut shifted = None;
        // The entry for one of the access's bytes.
        let mut entry = |e: &mut Self, t: ByteMap, byte: i32| {
            let Mem { base: table, disp, .. } = e.table(t, space, pointer);
            if let Some(f) = to.fixed {
                return Mem { base: table, index: None, disp: disp + ((f.at.unwrap() + byte) >> t.shift) };
            }
            if shifted != Some((t.shift, byte)) {
                match byte {
                    _ if p.faults => {
                        let value = e.s.guest.spaces[space as usize].check_value;
                        e.subtract_low(keep, base.unwrap(), to.offset + byte, value);
                    }
                    0 if keep == TEMP => {}
                    0 => e.asm().mov(true, keep, TEMP),
                    _ => e.asm().lea(true, keep, Mem { base: TEMP, index: None, disp: byte }),
                }
                e.asm().shift_imm(Shift::Shr, true, keep, t.shift);
                shifted = Some((t.shift, byte));
            }
            Mem { base: table, index: Some((keep, 0)), disp: disp + (p.plus as u32 >> t.shift) as i32 }
        };
        // Both ends of an access that may be misaligned, unless they are known to share an entry.
        let ends = |t: ByteMap| {
            let one = p.last == 0
                || to.fixed.is_some_and(|f| f.at.unwrap() >> t.shift == (f.at.unwrap() + p.last) >> t.shift);
            [Some(0), (!one).then_some(p.last)].into_iter().flatten()
        };
        let [protect, dirty] = p.tables;
        for (t, byte) in protect.into_iter().flat_map(|t| ends(t).map(move |b| (t, b))) {
            let at = entry(self, t, byte);
            self.asm().cmp_byte(at, 0);
            self.cold(Some(Cc::NE));
        }
        let bytes = to.acc.bytes;
        let shift = to.index;
        let to = self.host(to, p, base, pointer);
        let to = Mem { index: index.zip(shift).or(to.index), ..to };
        // For flat non-faulting spaces, mark dirty before the store so copy-on-first-mark handlers observe pre-write bytes.
        let dirty = if p.flat && !p.faults {
            if let Some(t) = dirty {
                for byte in ends(t) {
                    self.mark(t, Mem { disp: to.disp.wrapping_add(byte), ..to });
                }
            }
            None
        } else {
            dirty
        };
        // The two words of a doubleword change places first.
        match (value, from) {
            (Stored::Int, Some(r)) if p.halves => self.asm().rorx(true, int(*temps.last().unwrap()), Rm::R(int(r)), 32),
            (Stored::Float, Some(r)) if p.halves => self.asm().fswap(FTEMP, Rm::R(float(r))),
            _ => {}
        }
        self.may_fault(p);
        let a = &mut self.out.asm;
        match (value, from) {
            (Stored::Const(x), _) => a.store_imm(bytes, to, x),
            (Stored::Exchange, Some(r)) => a.exchange(bytes, to, int(r)),
            (Stored::Float, Some(r)) if bytes == 16 => a.v_store(to, float(r)),
            (Stored::Float, Some(r)) => a.fstore(bytes == 8, to, if p.halves { FTEMP } else { float(r) }),
            (_, r) => {
                let r = if p.halves { int(*temps.last().unwrap()) } else { int(r.unwrap()) };
                if p.swap { a.movbe(bytes, true, r, to) } else { a.store(bytes, to, r) }
            }
        }
        for (t, byte) in dirty.into_iter().flat_map(|t| ends(t).map(move |b| (t, b))) {
            if p.flat {
                self.mark(t, Mem { disp: to.disp.wrapping_add(byte), ..to });
            } else {
                let at = entry(self, t, byte);
                self.asm().store_imm(1, at, 1);
            }
        }
    }

    /// One check for several accesses.
    fn check(&mut self, r: Range, exit: Snap, regs: &[Allocation]) {
        let space = &self.s.guest.spaces[r.space as usize];
        let (base, regs) = regs.split_at(usize::from(r.at.is_none()));
        let [pointer, temp] = needs(self.s, &r).map(usize::from);
        let (pointer, regs) = regs.split_at(pointer);
        let (temp, regs) = regs.split_at(temp);
        let [base, pointer, temp] = [base, pointer, temp].map(|r| r.first().map(|&r| int(r)));
        if r.ask == Ask::Tables {
            self.check_tables(r, base, pointer.unwrap_or(RAM), temp.unwrap_or(TEMP));
            if !fails(self.s, &r) {
                return;
            }
        } else if matches!(r.ask, Ask::Align | Ask::Near) {
            let (base, low) = (base.unwrap(), i32::from(r.align) - 1);
            let a = self.asm();
            if r.lo & low != 0 {
                a.lea(false, TEMP, Mem { base, index: None, disp: r.lo });
            }
            if low != 0 {
                a.test_imm(false, if r.lo & low != 0 { TEMP } else { base }, low);
                self.cold(Some(Cc::NE));
            }
            if r.ask == Ask::Near {
                self.asm().load_extend(4, true, true, TEMP, Rm::R(base));
                self.asm().alu(Alu::Cmp, true, TEMP, base);
                self.cold(Some(Cc::NE));
            }
        } else {
            let wide = space.addr == Type::I64;
            // Where the range may start at most.
            let shift = r.align.trailing_zeros();
            let last = (space.piece().unwrap() - (i64::from(r.hi) - i64::from(r.lo)) as u64) >> shift;
            let end = space.check_value + (last << shift);
            if !wide || !self.before(base.unwrap(), r.lo, space.check_value, end) {
                self.subtract(wide, base.unwrap(), r.lo, space.check_value, temp);
            }
            // A misaligned start becomes a very large number.
            if shift != 0 {
                self.asm().rorx(wide, TEMP, Rm::R(TEMP), shift as u8);
            }
            self.big(Some(Alu::Cmp), wide, last, temp);
            self.cold(Some(Cc::A));
        }
        self.exit(exit, Kind::Check, regs);
    }

    /// Checks and marks the entries for a range of plain memory. `first` is for the index of the first entry, if there are
    /// more. The one of the last goes in the temporary.
    fn check_tables(&mut self, r: Range, base: Option<u8>, pointer: u8, first: u8) {
        let space = &self.s.guest.spaces[r.space as usize];
        if let (true, Some(t)) = (space.flat(), space.dirty) {
            for disp in t.points(r.lo, r.hi, r.align) {
                self.mark(t, Mem { base: base.unwrap(), index: None, disp });
            }
            return;
        }
        let mut shifted = None;
        // Nothing may be marked before everything is known to be unprotected.
        for (t, mark) in [(space.protect, false), (space.dirty, true)].into_iter().filter_map(|(t, m)| Some((t?, m))) {
            let start = self.table(t, r.space, pointer);
            let entries: Vec<Mem> = if let Some(at) = r.at {
                let last = at + (r.hi - 1 - r.lo);
                (at >> t.shift..=last >> t.shift).map(|i| Mem { disp: start.disp + i, ..start }).collect()
            } else {
                let points: Vec<i32> = t.points(r.lo, r.hi, r.align).collect();
                let (&last, others) = points.split_last().unwrap();
                if shifted != Some(t.shift) {
                    for (reg, offset) in others.first().map(|&o| (first, o)).into_iter().chain([(TEMP, last)]) {
                        self.subtract_low(reg, base.unwrap(), offset, space.check_value);
                        if space.open() && space.offset_mask != u32::MAX.into() {
                            self.asm().alu_imm(Alu::And, false, Rm::R(reg), space.offset_mask as i32);
                        }
                        self.asm().shift_imm(Shift::Shr, false, reg, t.shift);
                    }
                    shifted = Some(t.shift);
                }
                let plus = ((space.check_value & space.offset_mask) >> t.shift) as i32;
                let entry = |index, i| Mem { index: Some((index, 0)), disp: start.disp + plus + i, ..start };
                (0..others.len() as i32).map(|i| entry(first, i)).chain([entry(TEMP, 0)]).collect()
            };
            for at in entries {
                if mark {
                    self.asm().store_imm(1, at, 1);
                } else {
                    self.asm().cmp_byte(at, 0);
                    self.cold(Some(Cc::NE));
                }
            }
        }
    }

    // Everything else.

    fn inst(&mut self, m: M, regs: &[Allocation]) {
        self.one(m, regs);
        // The moves that the register allocator puts between two instructions leave the flags alone.
        self.ticked = matches!(m, M::Tick(_));
    }

    fn one(&mut self, m: M, regs: &[Allocation]) {
        let a = &mut self.out.asm;
        let r = |i: usize| int(regs[i]);
        let x = |i: usize| float(regs[i]);
        match m {
            M::Const(c) => a.imm(r(0), c),
            M::FZero => a.fzero(x(0)),
            M::ZExt32 => a.mov(false, r(0), r(1)),
            M::SExt { bytes, wide } => a.load_extend(bytes, true, wide, r(0), Rm::R(r(1))),
            M::Alu(op, wide) => a.alu(op, wide, r(0), r(2)),
            M::AluImm(op, wide, c) => a.alu_imm(op, wide, Rm::R(r(0)), c),
            M::Add(wide) => match (r(0), r(1), r(2)) {
                (d, s, t) if d == s => a.alu(Alu::Add, wide, d, t),
                (d, s, t) if d == t => a.alu(Alu::Add, wide, d, s),
                (d, s, t) => a.lea(wide, d, Mem { base: s, index: Some((t, 0)), disp: 0 }),
            },
            M::AddShifted(wide, n) => a.lea(wide, r(0), Mem { base: r(1), index: Some((r(2), n)), disp: 0 }),
            M::AddImm(wide, 0) => a.mov(wide, r(0), r(1)),
            M::AddImm(wide, c) if r(0) == r(1) => a.alu_imm(Alu::Add, wide, Rm::R(r(0)), c),
            M::AddImm(wide, c) => a.lea(wide, r(0), Mem { base: r(1), index: None, disp: c }),
            M::Neg(wide) => a.neg(wide, r(0)),
            M::Mul(wide) => a.imul(wide, r(0), r(2)),
            M::MulImm(wide, c) => a.imul_imm(wide, r(0), r(1), c),
            M::MulHiU(wide) => a.mulx(wide, r(0), TEMP, r(2)),
            M::MulHiS(wide) => a.imul_high(wide, r(2)),
            M::Div { signed, rem, wide } => self.div(signed, rem, wide, r(2)),
            M::ShiftImm(op, wide, n) => a.shift_imm(op, wide, r(0), n),
            M::Shift(op, wide) => a.shift(op, wide, r(0), r(1), r(2)),
            M::Rotr(wide) => a.ror_cl(wide, r(0)),
            M::Clz(wide) => a.lzcnt(wide, r(0), r(1)),
            M::F(op, double, packed) => {
                if packed {
                    a.v(v::float(op as u8, double), x(0), x(1), Rm::R(x(2)));
                } else {
                    a.fp(op, double, x(0), x(1), x(2));
                }
                let op = match op {
                    Fp::Add => NanOp::Add,
                    Fp::Sub => NanOp::Sub,
                    Fp::Mul => NanOp::Mul,
                    _ => NanOp::Div,
                };
                self.nan(Nan { op, double, packed, to: x(0), from: [x(1), x(2), 0] });
            }
            M::Fma { sub, neg, less, packed, double } => {
                let op = NanOp::Fma { sub, neg, less };
                if self.exact() {
                    self.asm().fmov(x(0), x(1));
                }
                self.asm().fma([neg, sub, packed], double, x(0), x(2), Rm::R(x(3)));
                self.nan(Nan { op, double, packed, to: x(0), from: [x(2), x(1), x(3)] });
            }
            M::FmaSingle { sub } => {
                a.fmov(FTEMP, x(1));
                a.fma([false, sub, false], true, FTEMP, x(2), Rm::R(x(3)));
                a.mov_from_vector(true, TEMP, FTEMP);
                // Only an exact midpoint between two single numbers (bits[28:0] == 1<<28) or a nonzero subnormal single
                // (0 < |r| < 2^-126, exp <= 896) can double-round differently. Exact 0.0 and normal singles stay inline.
                a.alu_imm(Alu::Xor, false, Rm::R(TEMP), 1 << 28);
                a.test_imm(false, TEMP, (1 << 29) - 1);
                let mid = a.jcc(Cc::E);
                a.mov_from_vector(true, TEMP, FTEMP);
                a.lea(true, TEMP, Mem { base: TEMP, index: Some((TEMP, 0)), disp: -1 });
                a.shift_imm(Shift::Shr, true, TEMP, 53);
                a.alu_imm(Alu::Cmp, false, Rm::R(TEMP), 896);
                let small = a.jcc(Cc::BE);
                a.convert(false, x(0), FTEMP);
                let next = a.here();
                self.rare.push((mid, Rare::Fma { sub, to: x(0), from: [x(2), x(1), x(3)], second: Some(small) }, next));
            }
            M::FSqrt(double, packed) => {
                if packed {
                    a.v(v::float(Fp::Sqrt as u8, double), x(0), 0, Rm::R(x(1)));
                } else {
                    a.fp(Fp::Sqrt, double, x(0), x(1), x(1));
                }
                self.nan(Nan { op: NanOp::Sqrt, double, packed, to: x(0), from: [x(1), 0, 0] });
            }
            M::V1(op) => a.v(op, x(0), 0, Rm::R(x(1))),
            M::V1Imm(op, n) => a.v_imm(op, x(0), 0, Rm::R(x(1)), n),
            M::V(op) => a.v(op, x(0), x(1), Rm::R(x(2))),
            M::VImm(op, n) => a.v_imm(op, x(0), x(1), Rm::R(x(2)), n),
            M::VPool(op, i) => {
                a.v(op, x(0), x(1), Rm::Pool);
                self.pool.push((a.here(), 0, i));
            }
            M::VConst(i) => {
                a.v_load(x(0), Rm::Pool);
                self.pool.push((a.here(), 0, i));
            }
            M::VOnes => a.v(v::EQ[2], x(0), x(0), Rm::R(x(0))),
            M::VShift(op, bits, n) => a.v_shift(op, bits, x(0), x(1), n),
            M::VBlend => a.v_imm(v::BLEND_BY, x(0), x(1), Rm::R(x(2)), x(3) << 4),
            M::VLow32 => a.v_imm(v::INSERT_FLOAT, x(0), x(1), Rm::R(x(1)), 14),
            M::VExtract(l, n) => a.v_imm(v::EXTRACT[l as usize], x(1), 0, Rm::R(r(0)), n),
            M::VInsert(l, n) => a.v_imm(v::INSERT[l as usize], x(0), x(1), Rm::R(r(2)), n),
            M::Fence => a.fence(),
            M::FRound(mode, double) => a.round(mode, double, x(0), x(1)),
            M::FConvert(double) => a.convert(double, x(0), x(1)),
            M::FWiden => {
                a.ucomis(false, x(1), x(1));
                let nan = a.jcc(Cc::P);
                a.convert(true, x(0), x(1));
                let next = a.here();
                self.rare.push((nan, Rare::Widen(x(0), x(1), false), next));
            }
            M::FCut => {
                let (to, from) = (r(0), r(1));
                // Twice the number without its sign, minus one, so that zero is not a small number.
                a.lea(true, TEMP, Mem { base: from, index: Some((from, 0)), disp: -1 });
                a.shift_imm(Shift::Shr, true, TEMP, 53);
                a.alu_imm(Alu::Cmp, false, Rm::R(TEMP), 896);
                let small = a.jcc(Cc::BE);
                a.rorx(true, TEMP, Rm::R(from), 29);
                a.alu_imm(Alu::And, false, Rm::R(TEMP), 0x3fff_ffff);
                a.rorx(true, to, Rm::R(from), 32);
                a.alu_imm(Alu::And, false, Rm::R(to), 0xc000_0000u32 as i32);
                a.alu(Alu::Or, false, to, TEMP);
                let next = a.here();
                self.rare.push((small, Rare::Cut(to, from), next));
            }
            M::FromInt { wide, double } => {
                // The rest of the register comes from somewhere. Zero does not make this wait for an unrelated value.
                a.fzero(FTEMP);
                a.cvt_from_int(wide, double, x(0), FTEMP, r(1));
            }
            M::ToInt { wide, double } => self.truncate(wide, double, r(0), x(1)),
            M::ToVector(wide) => a.mov_to_vector(wide, x(0), r(1)),
            M::FromVector(wide) => a.mov_from_vector(wide, r(0), x(1)),
            M::Set(c) => {
                self.test(&c, &regs[1..]);
                let a = &mut self.out.asm;
                a.setcc(c.cc, r(0));
                if c.ordered {
                    a.setcc(Cc::NP, TEMP);
                    a.alu(Alu::And, false, r(0), TEMP);
                }
                a.load_extend(1, false, false, r(0), Rm::R(r(0)));
            }
            M::Select(c, wide) => {
                self.test(&c, &regs[3..]);
                let a = &mut self.out.asm;
                a.cmov(c.cc.not(), wide, r(0), r(2));
                if c.ordered {
                    a.cmov(Cc::P, wide, r(0), r(2));
                }
            }
            M::SelectVector(c) => {
                self.test(&c, &regs[3..]);
                let a = &mut self.out.asm;
                let nan = c.ordered.then(|| a.skip(Some(Cc::P)));
                let over = a.skip(Some(c.cc));
                nan.into_iter().for_each(|at| a.land(at));
                a.fmov(x(0), x(2));
                a.land(over);
            }
            M::Get { reg, float: vector } => {
                let d = &self.s.guest.regs[reg.0 as usize];
                let (wide, from) = (d.ty == Type::I64, state(d.offset as i32));
                match d.ty {
                    Type::V128 => a.v_load(x(0), Rm::M(from)),
                    Type::I1 => a.load_extend(1, false, false, r(0), Rm::M(from)),
                    _ if vector => a.fload(wide, x(0), from),
                    _ => a.load(wide, r(0), from),
                }
            }
            M::Base(i) => {
                let from = state(self.s.layout.bases[i as usize]);
                a.load(true, r(0), from);
            }
            M::Load { .. } => self.load(m, regs),
            M::Store { .. } => self.store(m, regs),
            M::Cas { to, exit } => self.cas(to, exit, regs),
            M::Order { bytes, swap, halves } => {
                match bytes {
                    2 if swap => a.swap_low(r(0)),
                    4 | 8 if swap => a.bswap(bytes == 8, r(0)),
                    _ => {}
                }
                if halves {
                    a.rorx(true, r(0), Rm::R(r(0)), 32);
                }
                match bytes {
                    1 | 2 => a.load_extend(bytes, false, false, r(0), Rm::R(r(0))),
                    4 if !swap => a.mov(false, r(0), r(0)),
                    _ => {}
                }
            }
            M::Guard(c, exit) => {
                self.test(&c, regs);
                self.cold(Some(c.cc.not()));
                if c.ordered {
                    self.cold(Some(Cc::P));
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
                a.imm(RDI, 0);
                a.imm(RSI, 0);
                self.helper(helper);
            }
            M::Leave(how, exit) => self.leave(how, exit, regs),
            M::Jump | M::Branch(_) | M::Enter => unreachable!("handled with the blocks"),
        }
    }

    /// Calls a helper with the state up to date but for what the exit says. Its arguments are where they belong. `regs` are
    /// the exit's.
    fn call(&mut self, helper: u16, s: Snap, regs: &[Allocation]) {
        self.write(s, regs, TEMP, None);
        let (snap, _) = self.f.snap(s);
        let layout = &self.s.layout;
        let mut computed = regs.iter();
        // The pcs that the exit does not know.
        let mut known = |e: &mut Self, pc: Pc, to: i32| match pc {
            Pc::Const(x) => Some(x),
            Pc::Value(_) => {
                let from = *computed.next().unwrap();
                match from.as_reg() {
                    Some(_) => e.asm().store(8, state(to), int(from)),
                    None => {
                        e.asm().fload(true, FTEMP, slot(from));
                        e.asm().fstore(true, state(to), FTEMP);
                    }
                }
                None
            }
        };
        let pc = known(self, snap.pc, layout.pc);
        let next = snap.next.map_or(Some(NO_NEXT), |next| known(self, next, layout.next));
        let (cycles, deadline) = (state(layout.cycles), state(layout.deadline));
        let a = &mut self.out.asm;
        if layout.counts {
            a.mov(true, RAX, COUNT);
            a.alu_rm(Alu::Add, true, RAX, Rm::M(deadline));
            a.store(8, cycles, RAX);
        }
        a.lea(true, RDI, state(0));
        // Any number that takes all eight bytes.
        a.imm(RSI, u64::MAX / 3);
        self.out.calls.push((Exit { why: Why::Call, pc, next, cycles: snap.cycles }, a.here() - 8));
        self.helper(helper);
        let a = &mut self.out.asm;
        if layout.counts {
            // The helper may have moved either.
            a.load(true, COUNT, cycles);
            a.alu_rm(Alu::Sub, true, COUNT, Rm::M(deadline));
        }
    }

    /// Calls a helper. Its six arguments are where Linux has them.
    fn helper(&mut self, helper: u16) {
        let to = self.s.handlers.helpers[helper as usize] as usize as u64;
        let a = &mut self.out.asm;
        // Windows has four in other registers and the rest on the stack, above 32 bytes for the function's own use.
        let stack = |disp| Mem { base: RSP, index: None, disp };
        const ROOM: i32 = 48;
        if cfg!(windows) {
            a.alu_imm(Alu::Sub, true, Rm::R(RSP), ROOM);
            a.store(8, stack(40), R9);
            a.store(8, stack(32), R8);
            [(R9, RCX), (R8, RDX), (RDX, RSI), (RCX, RDI)].iter().for_each(|&(to, from)| a.mov(true, to, from));
        }
        a.imm(RAX, to);
        a.call_rm(Rm::R(RAX));
        if cfg!(windows) {
            a.alu_imm(Alu::Add, true, Rm::R(RSP), ROOM);
        }
    }

    /// Whether the guest's rule for NaN is not the processor's.
    fn exact(&self) -> bool {
        self.s.guest.nan != NanRule::First
    }

    /// Looks at a result that may be NaN, and corrects it out of the way.
    fn nan(&mut self, what: Nan) {
        if !self.exact() {
            return;
        }
        let a = &mut self.out.asm;
        let at = if what.packed {
            a.v_imm(v::float(v::FCMP, what.double), FTEMP, what.to, Rm::R(what.to), 3);
            a.v_signs(FTEMP);
            a.jcc(Cc::NE)
        } else {
            a.ucomis(what.double, what.to, what.to);
            a.jcc(Cc::P)
        };
        let next = a.here();
        self.rare.push((at, Rare::Nan(what), next));
    }

    /// Division never traps: x / 0 is 0 with remainder x, and the one quotient that does not fit wraps around.
    fn div(&mut self, signed: bool, rem: bool, wide: bool, by: u8) {
        let a = &mut self.out.asm;
        a.test(wide, by, by);
        let zero = a.skip(Some(Cc::E));
        let minus = signed.then(|| {
            a.alu_imm(Alu::Cmp, wide, Rm::R(by), -1);
            a.skip(Some(Cc::E))
        });
        if signed {
            a.cqo(wide);
        } else {
            a.imm(RDX, 0);
        }
        a.div(wide, signed, by);
        let done = [
            Some(a.skip(None)),
            minus.map(|from| {
                a.land(from);
                if rem {
                    a.imm(RDX, 0);
                } else {
                    a.neg(wide, RAX);
                }
                a.skip(None)
            }),
        ];
        a.land(zero);
        if rem {
            a.mov(wide, RDX, RAX);
        } else {
            a.imm(RAX, 0);
        }
        done.into_iter().flatten().for_each(|from| a.land(from));
    }

    /// Conversion towards zero. The instruction gives the most negative number for everything that does not fit.
    fn truncate(&mut self, wide: bool, double: bool, d: u8, x: u8) {
        let a = &mut self.out.asm;
        a.cvt_to_int(wide, double, d, x);
        // Only that number overflows here.
        a.alu_imm(Alu::Cmp, wide, Rm::R(d), 1);
        let overflow = a.jcc(Cc::O);
        let next = a.here();
        self.rare.push((overflow, Rare::Trunc { wide, double, d, x }, next));
    }

    /// Instructions that do rare things.
    fn rare(&mut self) {
        for (at, rare, next) in std::mem::take(&mut self.rare) {
            let a = &mut self.out.asm;
            let start = a.here();
            a.patch(at, start);
            match rare {
                Rare::Deep => a.load(true, RSP, state(calls(self.s).unwrap())),
                Rare::Widen(to, from, save) => {
                    if save {
                        a.push(TEMP);
                    }
                    a.mov_from_vector(false, TEMP, from);
                    a.convert(true, to, from);
                    // The conversion has made it quiet.
                    a.test_imm(false, TEMP, 1 << 22);
                    let quiet = a.skip(Some(Cc::NE));
                    a.mov_from_vector(true, TEMP, to);
                    a.clear_bit(TEMP, 51);
                    a.mov_to_vector(true, to, TEMP);
                    a.land(quiet);
                    if save {
                        a.pop(TEMP);
                    }
                }
                Rare::Trunc { wide, double, d, x } => {
                    a.ucomis(double, x, x);
                    let nan = a.skip(Some(Cc::P));
                    a.fzero(FTEMP);
                    a.ucomis(double, FTEMP, x);
                    a.back(Some(Cc::AE), next);
                    a.imm(d, if wide { i64::MAX as u64 } else { i32::MAX as u64 });
                    a.back(None, next);
                    a.land(nan);
                    a.imm(d, 0);
                }
                Rare::Nan(what) => {
                    a.push_imm(what.code());
                    self.out.shared.push((a.call(), |s| s.nan));
                }
                Rare::Cut(to, from) => {
                    a.mov(true, TEMP, from);
                    self.out.shared.push((a.call(), |s| s.cut));
                    a.mov(false, to, TEMP);
                }
                Rare::Fma { sub, to, from, second } => {
                    if let Some(at) = second {
                        a.patch(at, start);
                    }
                    for (i, x) in from.into_iter().enumerate().rev() {
                        a.mov_from_vector(true, TEMP, x);
                        if sub && i == 2 {
                            a.flip_bit(TEMP, 63);
                        }
                        a.push(TEMP);
                    }
                    self.out.shared.push((a.call(), |s| s.fma));
                    a.alu_imm(Alu::Add, true, Rm::R(RSP), 24);
                    a.mov_to_vector(false, to, TEMP);
                }
                Rare::IcpMiss { pc_reg, wide, exit, back, quick } => {
                    if !wide {
                        a.mov(false, pc_reg, pc_reg);
                    }
                    let found = self.look_up(pc_reg, exit);
                    if quick {
                        let a = &mut self.out.asm;
                        if back.is_some() {
                            a.push(TEMP);
                            a.call_rm(Rm::R(found));
                        } else {
                            a.jmp_rm(Rm::R(found));
                            continue;
                        }
                    } else if let Some(back) = back {
                        self.note(TEMP);
                        self.asm().call_rm(Rm::R(found));
                        self.come_back(back);
                        continue;
                    } else {
                        self.asm().jmp_rm(Rm::R(found));
                        continue;
                    }
                }
            }
            self.out.asm.back(None, next);
        }
    }

    fn finish(mut self) -> Emitted {
        self.rare();
        let a = &mut self.out.asm;
        let n = self.out.cold.len();
        // Every exit says which it is and goes to the end, in groups so that short jumps are enough.
        let (mut starts, mut group, mut ends) = (vec![], vec![], vec![]);
        for i in 0..n {
            starts.push(a.here());
            a.push_imm(i as i32);
            if i % 16 < 15 && i + 1 < n {
                group.push(a.skip(None));
            } else {
                group.drain(..).for_each(|from| a.land(from));
                if i + 1 < n {
                    ends.push(a.jmp());
                }
            }
        }
        let end = a.here();
        ends.into_iter().for_each(|at| a.patch(at, end));
        // Any number that takes all eight bytes.
        a.imm(TEMP, u64::MAX / 3);
        self.out.pointer = a.here() - 8;
        self.out.stub = a.jmp();

        for &(_, i) in &self.out.faults {
            self.out.cold[i].faults = true;
        }
        // Stateless fast slow-store stubs and optional inline write-gather pipe.
        if self.s.quick.store.is_some() || self.s.quick.pipe.is_some() {
            let load_place = |a: &mut Asm, constants: &[u64], to: u8, Place(p): Place, pushed: i32| match p {
                0..16 => a.mov(true, to, p as u8),
                16..32 => a.mov_from_vector(true, to, (p - 16) as u8),
                p if p >= 0x8000 => a.imm(to, constants[(p & !0x8000) as usize]),
                _ => a.load(true, to, Mem { base: RSP, index: None, disp: (p as i32 - 32) * 8 + pushed }),
            };
            let stub: Shared = if self.uses_floats { |s| s.fast_store } else { |s| s.fast_store_int };
            for i in 0..n {
                let Kind::Store { acc, base, offset, value, piped } = self.out.cold[i].kind else { continue };
                let space = &self.s.guest.spaces[acc.space.0 as usize];
                if self.out.cold[i].faults || acc.bytes > 8 {
                    continue;
                }
                let slow_start = starts[i];
                let wide = space.addr == Type::I64;
                let entry_start = a.here();
                let mut pipe_misses = [None, None];
                if !piped
                    && let Some(pipe) = self.s.quick.pipe
                    && (!wide || (simm(pipe.mask).is_some() && simm(pipe.value).is_some()))
                {
                    load_place(a, &self.out.constants, TEMP, base, 0);
                    if offset != 0 {
                        a.lea(wide, TEMP, Mem { base: TEMP, index: None, disp: offset });
                    } else if !wide {
                        a.mov(false, TEMP, TEMP);
                    }
                    a.alu_imm(Alu::And, wide, Rm::R(TEMP), pipe.mask as i32);
                    a.alu_imm(Alu::Cmp, wide, Rm::R(TEMP), pipe.value as i32);
                    pipe_misses[0] = Some(a.skip(Some(Cc::NE)));
                    a.load(true, TEMP, state(pipe.cur));
                    a.alu_rm(Alu::Cmp, true, TEMP, Rm::M(state(pipe.end)));
                    pipe_misses[1] = Some(a.skip(Some(Cc::AE)));
                    let dst = Mem { base: TEMP, index: None, disp: 0 };
                    let write_reg = |a: &mut Asm, r: u8| {
                        if acc.big && acc.bytes > 1 {
                            a.movbe(acc.bytes, true, r, dst);
                        } else {
                            a.store(acc.bytes, dst, r);
                        }
                    };
                    if value.0 < 16 {
                        write_reg(a, value.0 as u8);
                    } else if value.0 >= 0x8000 && acc.bytes <= 4 {
                        let raw = self.out.constants[(value.0 & !0x8000) as usize];
                        let x = match (acc.bytes, acc.big) {
                            (1, _) => raw as u8 as i32,
                            (2, true) => (raw as u16).swap_bytes() as i32,
                            (2, false) => raw as u16 as i32,
                            (4, true) => (raw as u32).swap_bytes() as i32,
                            _ => raw as i32,
                        };
                        a.store_imm(acc.bytes, dst, x);
                    } else if value.0 < 32 && !acc.big {
                        a.fstore(acc.bytes == 8, dst, (value.0 - 16) as u8);
                    } else {
                        a.push(RAX);
                        load_place(a, &self.out.constants, RAX, value, 8);
                        write_reg(a, RAX);
                        a.pop(RAX);
                    }
                    a.alu_imm(Alu::Add, true, Rm::R(TEMP), i32::from(acc.bytes));
                    a.store(8, state(pipe.cur), TEMP);
                    a.back(None, self.out.cold[i].resume as usize);
                    for from in pipe_misses.into_iter().flatten() {
                        a.land(from);
                    }
                }
                if self.s.quick.store.is_some() {
                    let packed = u32::from(acc.bytes) | (u32::from(acc.big) << 8);
                    a.push_imm(packed as i32);
                    load_place(a, &self.out.constants, TEMP, value, 8);
                    match acc.bytes {
                        1 => a.alu_imm(Alu::And, false, Rm::R(TEMP), 0xff),
                        2 => a.alu_imm(Alu::And, false, Rm::R(TEMP), 0xffff),
                        4 => a.mov(false, TEMP, TEMP),
                        _ => {}
                    }
                    a.push(TEMP);
                    load_place(a, &self.out.constants, TEMP, base, 16);
                    if offset != 0 {
                        a.lea(wide, TEMP, Mem { base: TEMP, index: None, disp: offset });
                    } else if !wide {
                        a.mov(false, TEMP, TEMP);
                    }
                    a.push(TEMP);
                    self.out.shared.push((a.call(), stub));
                    a.alu_imm(Alu::Add, true, Rm::R(RSP), 24);
                    a.test(true, TEMP, TEMP);
                    a.back(Some(Cc::E), self.out.cold[i].resume as usize);
                }
                a.back(None, slow_start);
                starts[i] = entry_start;
            }
        }

        for (at, exit) in self.exits {
            a.patch(at, starts[exit as usize]);
        }
        let (jumps, faults) =
            (self.out.jumps.iter_mut().map(|j| &mut j.2), self.out.faults.iter_mut().map(|f| &mut f.1));
        jumps.chain(faults).for_each(|exit| *exit = starts[*exit]);
        for (i, (at, block)) in self.jumps.into_iter().enumerate() {
            let to = self.blocks[block];
            if self.near.get(i) == Some(&true) {
                let distance = to - at;
                self.out.failed |= distance > 127;
                a.code[at - 1] = distance as u8;
            } else {
                a.patch(at, to);
                // The room is for prefixes.
                self.out.near.push(to - (at + 4) <= 127 - 12);
            }
        }
        if !self.pool.is_empty() {
            a.code.resize(a.code.len().next_multiple_of(16), 0xcc);
            let start = a.here();
            self.c.pool.iter().for_each(|x| a.code.extend(x.to_le_bytes()));
            for (end, after, i) in self.pool {
                a.patch_pool(end, after, start + 16 * i as usize);
            }
        }
        self.out
    }
}
