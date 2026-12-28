//! Makes a region. A decoder reads and writes guest registers as if they were variables; the builder turns them into
//! SSA values, works out which are dirty at each exit, and fills in the exit table.
//!
//! Blocks may be made and filled in any order: joins are resolved in [`Builder::finish`]. A decoder that breaks a rule
//! (a missing terminator, a type mismatch) is a bug, so the builder panics.

use crate::guest::{Guest, HelperId, Reg};
use crate::ir::*;
use crate::sem;

/// Rounds of redundant-parameter removal. Two settle almost every region; stopping early only leaves extra parameters.
const PARAM_ROUNDS: usize = 8;

struct State {
    /// Each register's current value, if the block has read or written it.
    now: Vec<Option<Value>>,
    /// Each register's value at the block's start, if anything asked.
    entry: Vec<Option<Value>>,
    /// Registers written since the block's start or its last helper call.
    dirty: Vec<bool>,
    /// The first pc that [`Builder::at`] gave, or what [`Builder::sides`] did.
    begin: Option<Spot>,
    /// Whether a helper call has brought the guest state up to date in this block.
    synced: bool,
    /// The exit map for the current registers, if made, and the registers it may list.
    map: Option<(u32, u128)>,
    params: Vec<(Reg, Value)>,
    /// Cycles of the block before that still have to be charged.
    pending: u32,
    /// Whether registers are read from the guest state at the start, instead of coming from the predecessors.
    reload: bool,
    /// Whether `now` has every register that is dirty by now, because none was at the start.
    complete: bool,
    /// Those reads.
    gets: Vec<Value>,
    insts: Vec<Value>,
    term: Option<Term>,
}

/// See the [module](self).
pub struct Builder<'g> {
    guest: &'g Guest,
    f: Function,
    blocks: Vec<State>,
    /// For each exit map, its block, whether that block had synced by then, and which registers it may list.
    maps: Vec<(usize, bool, u128)>,
    /// Registers (among the first 128) that later code may read; the others need not be written back.
    live: u128,
    /// Parameters whose incoming values have not been looked up yet.
    open: Vec<(usize, Reg)>,
    cur: usize,
    pc: u64,
    next: Option<Pc>,
    pending: u32,
}

impl<'g> Builder<'g> {
    /// Starts a region at guest pc `entry`, in block 0. Nothing may jump to block 0, so a region that loops to its
    /// entry starts with a jump to a second block.
    pub fn new(guest: &'g Guest, entry: u64) -> Self {
        let f = Function { entry, ..Default::default() };
        let mut b = Self {
            guest,
            f,
            blocks: vec![],
            maps: vec![],
            live: u128::MAX,
            open: vec![],
            cur: 0,
            pc: entry,
            next: None,
            pending: 0,
        };
        b.block();
        b
    }

    /// Makes an empty block.
    pub fn block(&mut self) -> Block {
        let n = self.guest.regs.len();
        self.blocks.push(State {
            now: vec![None; n],
            entry: vec![None; n],
            dirty: vec![false; n],
            begin: None,
            synced: false,
            map: None,
            params: vec![],
            pending: 0,
            reload: self.blocks.is_empty(),
            complete: self.blocks.is_empty(),
            gets: vec![],
            insts: vec![],
            term: None,
        });
        Block(self.blocks.len() as u32 - 1)
    }

    /// Continues in `b`. The block being left must have ended.
    pub fn switch(&mut self, b: Block) {
        assert!(self.blocks[self.cur].term.is_some(), "block {} has no terminator", self.cur);
        assert!(self.blocks[b.0 as usize].term.is_none(), "block {} already ended", b.0);
        self.cur = b.0 as usize;
        self.pending = self.blocks[self.cur].pending;
    }

    /// Sets which of the first 128 registers later exits and [`Self::sync`]s have to write back.
    ///
    /// Registers at index 128 and above are always written back. Helper [`Self::call`]s always write back every dirty
    /// register regardless of this mask.
    pub fn live(&mut self, live: u128) {
        self.live = live;
        if live != u128::MAX {
            self.f.partial_exits = true;
        }
    }

    /// Sets the guest pc that later exits report.
    pub fn at(&mut self, pc: u64) {
        (self.pc, self.next) = (pc, None);
        self.blocks[self.cur].begin.get_or_insert(Spot { pc, side: 0 });
    }

    /// As [`Self::at`], for an instruction after which the guest goes to `next`.
    pub fn at_delayed(&mut self, pc: u64, next: Pc) {
        (self.pc, self.next) = (pc, Some(next));
    }

    /// Makes `b` read registers from the guest state when it starts. Every predecessor must end with all of them clean,
    /// for example after [`Self::sync`].
    pub fn reload(&mut self, b: Block) {
        let b = &mut self.blocks[b.0 as usize];
        (b.reload, b.complete) = (true, true);
    }

    /// Ends the first block so that the region can be entered at each of these pcs, the first of which is the region's. The
    /// blocks read registers from the guest state, and other blocks may go to them as well.
    pub fn enter(&mut self, entries: &[(u64, Block)]) {
        assert!(self.cur == 0 && self.pending == 0, "the entries belong to the first block");
        entries.iter().for_each(|e| self.reload(e.1));
        let edge = |&(pc, to): &(u64, Block)| (pc, Edge { to, args: vec![] });
        self.end(Term::Enter(entries.iter().map(edge).collect()));
    }

    /// Says which guest instructions the region has: [`Function::code`].
    pub fn code(&mut self, mut pcs: Vec<u64>) {
        pcs.sort_unstable();
        self.f.code = pcs;
    }

    /// Sets [`Function::onward`].
    pub fn onward(&mut self, pcs: Vec<u64>) {
        self.f.onward = pcs;
    }

    /// Whether the current block knows every register that is dirty by now. Otherwise some may be from the blocks before it,
    /// and only [`Self::sync`] can clean those.
    pub fn complete(&self) -> bool {
        self.blocks[self.cur].complete
    }

    /// Lets the blocks this one will go to go on with its registers and pending cycles, as if they were part of it. Nothing
    /// else may go to them, and they must be empty so far.
    pub fn pass(&mut self, blocks: &[Block]) {
        let from = &self.blocks[self.cur];
        let (now, dirty, complete) = (from.now.clone(), from.dirty.clone(), from.complete);
        let pending = std::mem::take(&mut self.pending);
        for b in blocks {
            let to = &mut self.blocks[b.0 as usize];
            assert!(to.insts.is_empty() && to.gets.is_empty() && to.term.is_none(), "block {} is not empty", b.0);
            assert!(complete || !to.reload, "block {} would read a register that may be dirty", b.0);
            (to.now, to.dirty, to.complete, to.pending) = (now.clone(), dirty.clone(), complete, pending);
        }
    }

    /// Says that these blocks are what follows the branch at the current pc: where its condition holds, and where not.
    pub fn sides(&mut self, blocks: [Block; 2]) {
        for (side, b) in (1..).zip(blocks) {
            self.blocks[b.0 as usize].begin = Some(Spot { pc: self.pc, side });
        }
    }

    /// Writes all dirty registers to the guest state.
    pub fn sync(&mut self) {
        let exit = self.exit();
        self.push(Op::Sync { exit }, None);
        self.clean();
        let live = self.live;
        if live != u128::MAX {
            let now = &mut self.blocks[self.cur].now;
            for (r, slot) in now.iter_mut().enumerate().take(128) {
                if live >> r & 1 == 0 {
                    *slot = None;
                }
            }
        }
    }

    fn clean(&mut self) {
        let s = &mut self.blocks[self.cur];
        (s.synced, s.complete) = (true, true);
        s.dirty.fill(false);
        s.map = None;
    }

    /// Charges cycles for guest instructions that have run.
    pub fn cycles(&mut self, n: u32) {
        self.pending += n;
    }

    /// The type of `v`.
    pub fn ty(&self, v: Value) -> Type {
        self.f.inst(v).ty.expect("instruction has no result")
    }

    /// The current value of guest register `r`.
    pub fn read(&mut self, r: Reg) -> Value {
        let (b, i) = (self.cur, r.0 as usize);
        if let Some(v) = self.blocks[b].now[i] {
            return v;
        }
        // As late as possible, so that a value takes up a host register only from here on.
        let late = self.blocks[b].reload && self.blocks[b].entry[i].is_none();
        let v = if late { self.push(Op::Get(r), Some(self.guest.reg_type(r))) } else { self.at_entry(b, r) };
        self.blocks[b].now[i] = Some(v);
        v
    }

    /// Sets guest register `r`.
    pub fn write(&mut self, r: Reg, v: Value) {
        assert_eq!(self.ty(v), self.guest.reg_type(r), "type of register {}", r.0);
        let s = &mut self.blocks[self.cur];
        if s.now[r.0 as usize] != Some(v) {
            s.now[r.0 as usize] = Some(v);
            s.dirty[r.0 as usize] = true;
            s.map = None;
        }
    }

    /// A constant.
    pub fn iconst(&mut self, ty: Type, x: u64) -> Value {
        self.push(Op::Const(ty.cut(x)), Some(ty))
    }

    /// The value of `v`, if it is a constant.
    pub fn constant(&self, v: Value) -> Option<u64> {
        if let Op::Const(x) = self.f.inst(v).op { Some(x) } else { None }
    }

    /// The operation that produced `v`.
    pub fn op(&self, v: Value) -> Op {
        self.f.inst(v).op
    }

    /// A constant that holds only while the emulator's `key` has this value.
    pub fn assume(&mut self, ty: Type, key: u64, value: u64) -> Value {
        let a = Assumption { key, value: ty.cut(value) };
        let i = self.f.assumptions.iter().position(|x| *x == a).unwrap_or_else(|| {
            self.f.assumptions.push(a);
            self.f.assumptions.len() - 1
        });
        self.push(Op::Assumed(i as u32), Some(ty))
    }

    /// `a op b`.
    pub fn bin(&mut self, op: Bin, a: Value, b: Value) -> Value {
        // Decoders write these without thinking, for example to compare something with 0.
        if let Bin::Add | Bin::Sub | Bin::Or | Bin::Xor | Bin::Shl | Bin::ShrS | Bin::ShrU | Bin::Rotr = op
            && self.constant(b) == Some(0)
        {
            return a;
        }
        if let (Bin::Add | Bin::Or | Bin::Xor, Some(0)) = (op, self.constant(a)) {
            return b;
        }
        let ty = self.ty(a);
        self.push(Op::Bin(op, a, b), Some(ty))
    }

    /// `a op x`, for a constant `x`.
    pub fn bin_imm(&mut self, op: Bin, a: Value, x: u64) -> Value {
        let ty = self.ty(a);
        let b = self.iconst(ty, x);
        self.bin(op, a, b)
    }

    /// `op a`.
    pub fn un(&mut self, op: Un, a: Value) -> Value {
        let ty = self.ty(a);
        self.push(Op::Un(op, a), Some(ty))
    }

    /// All bits of `a` inverted.
    pub fn not(&mut self, a: Value) -> Value {
        self.bin_imm(Bin::Xor, a, u64::MAX)
    }

    /// `a` converted to `ty`.
    pub fn cast(&mut self, op: Cast, ty: Type, a: Value) -> Value {
        // Guests with registers wider than most of their arithmetic extend every result and cut it again.
        if let (Cast::Trunc, Op::Cast(how @ (Cast::ZExt | Cast::SExt), narrow)) = (op, self.f.inst(a).op) {
            return match self.ty(narrow) {
                t if t == ty => narrow,
                t if t.bits() > ty.bits() => self.cast(Cast::Trunc, ty, narrow),
                _ => self.cast(how, ty, narrow),
            };
        }
        if let (Cast::Trunc, Op::Vector(i)) = (op, self.f.inst(a).op) {
            return self.iconst(ty, self.f.vectors[i as usize] as u64);
        }
        if let (Cast::FCut, Op::Cast(Cast::FWiden, orig)) = (op, self.f.inst(a).op) {
            return orig;
        }
        if let (Cast::ZExt, Type::V128, Some(x)) = (op, ty, self.constant(a)) {
            return self.vector(x.into());
        }
        self.push(Op::Cast(op, a), Some(ty))
    }

    /// Whether `a op b`.
    pub fn cmp(&mut self, op: Cmp, a: Value, b: Value) -> Value {
        // Guests without conditions keep them in registers and compare those with 0.
        if let (Cmp::Eq | Cmp::Ne, Op::Cast(Cast::ZExt, c), Op::Const(0)) = (op, self.f.inst(a).op, self.f.inst(b).op)
            && self.ty(c) == Type::I1
        {
            return if op == Cmp::Ne { c } else { self.opposite(c) };
        }
        self.push(Op::Cmp(op, a, b), Some(Type::I1))
    }

    /// The opposite of a condition.
    pub fn opposite(&mut self, c: Value) -> Value {
        match self.f.inst(c).op {
            Op::Cmp(Cmp::Eq, x, y) => self.cmp(Cmp::Ne, x, y),
            Op::Cmp(Cmp::Ne, x, y) => self.cmp(Cmp::Eq, x, y),
            Op::Cmp(Cmp::SLt, x, y) => self.cmp(Cmp::SLe, y, x),
            Op::Cmp(Cmp::SLe, x, y) => self.cmp(Cmp::SLt, y, x),
            Op::Cmp(Cmp::ULt, x, y) => self.cmp(Cmp::ULe, y, x),
            Op::Cmp(Cmp::ULe, x, y) => self.cmp(Cmp::ULt, y, x),
            // Not less is not the same as greater or equal if a number is NaN.
            _ => {
                let no = self.iconst(Type::I1, 0);
                self.push(Op::Cmp(Cmp::Eq, c, no), Some(Type::I1))
            }
        }
    }

    /// `a * b + c`, or `a * b - c` if `sub`, rounded once.
    pub fn fma(&mut self, sub: bool, a: Value, b: Value, c: Value) -> Value {
        let ty = self.ty(a);
        self.push(Op::Fma { sub, a, b, c }, Some(ty))
    }

    /// The same in single precision for operands in double precision, still rounded once.
    pub fn fma_single(&mut self, sub: bool, a: Value, b: Value, c: Value) -> Value {
        self.push(Op::Fma { sub, a, b, c }, Some(Type::I32))
    }

    /// `a` if `cond`, else `b`.
    pub fn select(&mut self, cond: Value, a: Value, b: Value) -> Value {
        let ty = self.ty(a);
        self.push(Op::Select(cond, a, b), Some(ty))
    }

    /// A constant vector.
    pub fn vector(&mut self, x: u128) -> Value {
        let i = self.table(x);
        self.push(Op::Vector(i), Some(Type::V128))
    }

    /// Where `x` is in [`Function::vectors`].
    fn table(&mut self, x: u128) -> u32 {
        // Only among the last ones, so that this takes the same time in a large region.
        let all = &mut self.f.vectors;
        let from = all.len().saturating_sub(32);
        let i = all[from..].iter().position(|&y| y == x).map_or(all.len(), |i| from + i);
        if i == all.len() {
            all.push(x);
        }
        i as u32
    }

    /// The value of `v`, if it is a constant vector.
    pub fn constant_vector(&self, v: Value) -> Option<u128> {
        if let Op::Vector(i) = self.f.inst(v).op { Some(self.f.vectors[i as usize]) } else { None }
    }

    /// `a op b` on lanes.
    pub fn vbin(&mut self, op: VBin, l: Lane, a: Value, b: Value) -> Value {
        self.push(Op::VBin(op, l, a, b), Some(Type::V128))
    }

    /// `op a` on lanes.
    pub fn vun(&mut self, op: VUn, l: Lane, a: Value) -> Value {
        self.push(Op::VUn(op, l, a), Some(Type::V128))
    }

    /// Lanes shifted by a constant.
    pub fn vshift(&mut self, op: VShift, l: Lane, a: Value, n: u8) -> Value {
        if n == 0 { a } else { self.push(Op::VShift(op, l, a, n), Some(Type::V128)) }
    }

    /// `a * b + c`, or `a * b - c` if `sub`, on lanes, each rounded once.
    pub fn vfma(&mut self, lane: Lane, sub: bool, a: Value, b: Value, c: Value) -> Value {
        self.push(Op::VFma { lane, sub, a, b, c }, Some(Type::V128))
    }

    /// A vector with this value in every lane.
    pub fn splat(&mut self, l: Lane, a: Value) -> Value {
        match self.constant(a) {
            Some(x) => self.vector(sem::join(l, std::iter::repeat_n(x, l.count() as usize))),
            None => self.push(Op::Splat(l, a), Some(Type::V128)),
        }
    }

    /// One lane as a value, zero-extended.
    pub fn extract(&mut self, l: Lane, i: u8, a: Value) -> Value {
        if i == 0 && l.ty().bits() == l.bits() {
            return self.cast(Cast::Trunc, l.ty(), a);
        }
        self.push(Op::Extract(l, i, a), Some(l.ty()))
    }

    /// The vector with one lane replaced.
    pub fn insert(&mut self, l: Lane, i: u8, a: Value, x: Value) -> Value {
        self.push(Op::Insert(l, i, a, x), Some(Type::V128))
    }

    /// Bytes chosen from two vectors: 0 to 15 are the first one's, 16 to 31 the second's, and 255 is a zero.
    pub fn shuffle(&mut self, from: [u8; 16], a: Value, b: Value) -> Value {
        let from = self.table(u128::from_le_bytes(from));
        self.push(Op::Shuffle(from, a, b), Some(Type::V128))
    }

    /// Each byte of `b` replaced by the byte of `a` with that number, or by 0 from 16 on.
    pub fn lookup(&mut self, a: Value, b: Value) -> Value {
        self.push(Op::Lookup(a, b), Some(Type::V128))
    }

    /// Keeps the accesses before this in order with those after it.
    pub fn fence(&mut self) {
        self.push(Op::Fence, None);
    }

    /// Reads guest memory. The exit is the state as it is now, before the guest instruction has any effect.
    pub fn load(&mut self, acc: Access, ty: Type, base: Value, offset: i32) -> Value {
        let exit = self.exit();
        self.push(Op::Load { acc, base, offset, known: Known::Nothing, exit }, Some(ty))
    }

    /// Writes guest memory. The exit is the state as it is now, before the guest instruction has any effect.
    pub fn store(&mut self, acc: Access, base: Value, offset: i32, value: Value) {
        let exit = self.exit();
        self.push(Op::Store { acc, base, offset, value, known: Known::Nothing, exit }, None);
    }

    /// Writes `new` to guest memory if `old` is there, and gives what was there. The exit is the state as it is now. The
    /// emulator runs the guest instruction itself if it takes that.
    pub fn cas(&mut self, acc: Access, base: Value, old: Value, new: Value) -> Value {
        let (exit, ty) = (self.exit(), self.ty(new));
        self.push(Op::Cas { acc, base, old, new, exit }, Some(ty))
    }

    /// Leaves the region here unless `cond` holds.
    pub fn guard(&mut self, cond: Value) {
        let exit = self.exit();
        self.push(Op::Guard { cond, exit }, None);
    }

    /// Leaves the region here if the deadline has passed.
    pub fn poll(&mut self) {
        self.tick();
        let exit = self.exit();
        self.push(Op::Poll { exit }, None);
    }

    /// As [`Self::poll`], at a computed pc.
    pub fn poll_at(&mut self, pc: Value) {
        self.tick();
        let exit = self.exit();
        self.go_to(exit, pc);
        self.push(Op::Poll { exit }, None);
    }

    /// Calls a helper that may read every guest register and change those it declares.
    pub fn call(&mut self, helper: HelperId, args: &[Value]) -> Option<Value> {
        let exit = self.exit_live(u128::MAX);
        let first = self.f.args.len() as u32;
        self.f.args.extend_from_slice(args);
        let guest = self.guest;
        let h = &guest.helpers[helper.0 as usize];
        let v = self.push(Op::Call { helper, args: first, n: args.len() as u8, exit }, h.ret);
        self.clean();
        for &r in &h.writes {
            let g = self.push(Op::Get(r), Some(guest.reg_type(r)));
            self.blocks[self.cur].now[r.0 as usize] = Some(g);
        }
        h.ret.map(|_| v)
    }

    /// Calls a helper that only computes something from its arguments.
    pub fn compute(&mut self, helper: HelperId, args: &[Value]) -> Value {
        let first = self.f.args.len() as u32;
        self.f.args.extend_from_slice(args);
        let ret = self.guest.helpers[helper.0 as usize].ret;
        self.push(Op::Compute { helper, args: first, n: args.len() as u8 }, ret)
    }

    /// Ends the block by going to `to`.
    pub fn jump(&mut self, to: Block) {
        self.tick();
        self.end(Term::Jump(Edge { to, args: vec![] }));
    }

    /// Ends the block by going to `yes` if `cond`, else `no`.
    pub fn branch(&mut self, cond: Value, yes: Block, no: Block) {
        self.tick();
        self.end(Term::Branch(cond, Edge { to: yes, args: vec![] }, Edge { to: no, args: vec![] }));
    }

    /// Ends the block by leaving the region at the current pc.
    pub fn leave(&mut self, how: Leave) {
        let exit = self.exit();
        self.pending = 0;
        self.end(Term::Leave(how, exit));
    }

    /// Ends the block by leaving the region at a computed pc.
    pub fn leave_to(&mut self, how: Leave, pc: Value) {
        let exit = self.exit();
        self.go_to(exit, pc);
        self.pending = 0;
        self.end(Term::Leave(how, exit));
    }

    fn go_to(&mut self, exit: Snap, pc: Value) {
        let s = &mut self.f.snaps[exit.0 as usize];
        (s.pc, s.next) = (Pc::Value(pc), None);
    }

    fn push(&mut self, op: Op, ty: Option<Type>) -> Value {
        assert!(self.blocks[self.cur].term.is_none(), "block {} already ended", self.cur);
        let op = sem::fold(&self.f, op, ty).map_or(op, Op::Const);
        let v = self.make(op, ty);
        self.blocks[self.cur].insts.push(v);
        v
    }

    fn make(&mut self, op: Op, ty: Option<Type>) -> Value {
        self.f.insts.push(Inst { op, ty });
        Value(self.f.insts.len() as u32 - 1)
    }

    fn end(&mut self, t: Term) {
        assert!(t.edges().all(|e| e.to.0 != 0), "the entry block cannot be a target");
        let old = self.blocks[self.cur].term.replace(t);
        assert!(old.is_none(), "block {} already ended", self.cur);
    }

    fn tick(&mut self) {
        if self.pending != 0 {
            self.push(Op::Tick(self.pending), None);
            self.pending = 0;
        }
    }

    fn exit(&mut self) -> Snap {
        self.exit_live(self.live)
    }

    fn exit_live(&mut self, live: u128) -> Snap {
        let s = &mut self.blocks[self.cur];
        if s.map.is_some_and(|m| m.1 != live) {
            s.map = None;
        }
        let map = s
            .map
            .get_or_insert_with(|| {
                let regs = (0..s.dirty.len()).filter(|&r| s.dirty[r] && (r >= 128 || live >> r & 1 != 0));
                self.f.maps.push(regs.map(|r| (Reg(r as u16), s.now[r].unwrap())).collect());
                self.maps.push((self.cur, s.synced, live));
                (self.maps.len() as u32 - 1, live)
            })
            .0;
        self.f.snaps.push(Snapshot { pc: Pc::Const(self.pc), next: self.next, cycles: self.pending, map });
        Snap(self.f.snaps.len() as u32 - 1)
    }

    /// The value of `r` when `b` starts.
    fn at_entry(&mut self, b: usize, r: Reg) -> Value {
        if let Some(v) = self.blocks[b].entry[r.0 as usize] {
            return v;
        }
        let ty = Some(self.guest.reg_type(r));
        let v = if self.blocks[b].reload {
            let v = self.make(Op::Get(r), ty);
            self.blocks[b].gets.push(v);
            v
        } else {
            let v = self.make(Op::Param, ty);
            self.blocks[b].params.push((r, v));
            self.open.push((b, r));
            v
        };
        self.blocks[b].entry[r.0 as usize] = Some(v);
        v
    }

    /// The value of `r` when `b` ends.
    fn at_end(&mut self, b: usize, r: Reg) -> Value {
        self.blocks[b].now[r.0 as usize].unwrap_or_else(|| self.at_entry(b, r))
    }

    /// Registers that may be dirty when each block starts: those dirty at the end of any predecessor.
    fn dirty_at_entry(&self) -> (Vec<u64>, usize) {
        let words = self.guest.regs.len().div_ceil(64);
        let mut local = vec![0u64; self.blocks.len() * words];
        for (b, s) in self.blocks.iter().enumerate() {
            let row = &mut local[b * words..(b + 1) * words];
            for (r, &d) in s.dirty.iter().enumerate() {
                if d {
                    row[r / 64] |= 1u64 << (r % 64);
                }
            }
        }
        let mut dirty = vec![0u64; self.blocks.len() * words];
        let mut in_work = vec![true; self.blocks.len()];
        let mut work: Vec<usize> = (0..self.blocks.len()).rev().collect();
        while let Some(b) = work.pop() {
            in_work[b] = false;
            let s = &self.blocks[b];
            let base = b * words;
            for e in s.term.as_ref().unwrap().edges() {
                let to = e.to.0 as usize;
                let dst = to * words;
                let mut grew = false;
                for w in 0..words {
                    let out = local[base + w] | if s.synced { 0 } else { dirty[base + w] };
                    let prev = dirty[dst + w];
                    let next = prev | out;
                    if next != prev {
                        dirty[dst + w] = next;
                        grew = true;
                    }
                }
                if grew && !in_work[to] {
                    in_work[to] = true;
                    work.push(to);
                }
            }
        }
        (dirty, words)
    }

    /// Resolves joins and completes the exit table.
    pub fn finish(mut self) -> Function {
        for (i, b) in self.blocks.iter().enumerate() {
            assert!(b.term.is_some(), "block {i} has no terminator");
        }

        // An exit must also list registers left dirty by earlier blocks.
        let (dirty, words) = self.dirty_at_entry();
        for m in 0..self.maps.len() {
            let (b, synced, live) = self.maps[m];
            if synced {
                continue;
            }
            for w in 0..words {
                let mut bits = dirty[b * words + w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let r = Reg((w * 64 + tz) as u16);
                    if r.0 < 128 && live >> r.0 & 1 == 0 {
                        continue;
                    }
                    if let Err(i) = self.f.maps[m].binary_search_by_key(&r, |x| x.0) {
                        let v = self.at_entry(b, r);
                        self.f.maps[m].insert(i, (r, v));
                    }
                }
            }
        }

        // Every parameter needs a value from every predecessor, which may need parameters of its own.
        let mut preds = vec![vec![]; self.blocks.len()];
        for (i, b) in self.blocks.iter().enumerate() {
            b.term.as_ref().unwrap().edges().for_each(|e| preds[e.to.0 as usize].push(i));
        }
        while let Some((b, r)) = self.open.pop() {
            for &p in &preds[b] {
                self.at_end(p, r);
            }
        }
        for b in 0..self.blocks.len() {
            let mut term = self.blocks[b].term.take().unwrap();
            for e in term.edges_mut() {
                let params: Vec<Reg> = self.blocks[e.to.0 as usize].params.iter().map(|p| p.0).collect();
                e.args = params.into_iter().map(|r| self.at_end(b, r)).collect();
            }
            self.blocks[b].term = Some(term);
        }

        self.f.begins = self.blocks.iter().map(|b| b.begin).collect();
        self.f.blocks = self
            .blocks
            .into_iter()
            .map(|b| {
                // Only the next blocks need these.
                let mut insts = b.insts;
                insts.extend(b.gets);
                BlockData { params: b.params.iter().map(|p| p.1).collect(), insts, term: b.term.unwrap() }
            })
            .collect();
        remove_redundant_params(&mut self.f);
        self.f
    }
}

/// Removes parameters that receive the same value on every edge (or themselves, around a loop).
fn remove_redundant_params(f: &mut Function) {
    fn find(to: &[Option<Value>], mut v: Value) -> Value {
        while let Some(w) = to[v.0 as usize] {
            v = w;
        }
        v
    }
    let mut to: Vec<Option<Value>> = vec![None; f.insts.len()];
    for _ in 0..PARAM_ROUNDS {
        // What each parameter receives: nothing yet, one value, or several.
        let mut seen: Vec<Option<Result<Value, ()>>> = vec![None; f.insts.len()];
        for e in f.blocks.iter().flat_map(|b| b.term.edges()) {
            for (&p, &a) in f.blocks[e.to.0 as usize].params.iter().zip(&e.args) {
                let a = find(&to, a);
                let s = &mut seen[p.0 as usize];
                if a != p {
                    *s = Some(match *s {
                        None => Ok(a),
                        Some(Ok(b)) if a == b => Ok(a),
                        _ => Err(()),
                    });
                }
            }
        }
        let mut changed = false;
        for p in f.blocks.iter().flat_map(|b| &b.params) {
            if let (None, Some(Ok(a))) = (to[p.0 as usize], seen[p.0 as usize])
                && find(&to, a) != *p
            {
                to[p.0 as usize] = Some(a);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let keep: Vec<Vec<bool>> =
        f.blocks.iter().map(|b| b.params.iter().map(|p| to[p.0 as usize].is_none()).collect()).collect();
    let fix = |v: &mut Value| *v = find(&to, *v);
    f.insts.iter_mut().for_each(|i| i.op.operands_mut(fix));
    f.args.iter_mut().for_each(fix);
    f.maps.iter_mut().flatten().for_each(|(_, v)| fix(v));
    for s in &mut f.snaps {
        for pc in [Some(&mut s.pc), s.next.as_mut()].into_iter().flatten() {
            if let Pc::Value(v) = pc {
                fix(v);
            }
        }
    }
    for (b, keep) in f.blocks.iter_mut().zip(&keep) {
        let mut k = keep.iter();
        b.params.retain(|_| *k.next().unwrap());
    }
    for b in &mut f.blocks {
        if let Term::Branch(c, ..) = &mut b.term {
            fix(c);
        }
        for e in b.term.edges_mut() {
            let mut k = keep[e.to.0 as usize].iter();
            e.args.retain(|_| *k.next().unwrap());
            e.args.iter_mut().for_each(fix);
        }
    }
}
