//! Dragoon IR to AArch64 machine instructions with virtual registers.

use crate::Own;
use crate::asm::{Cc, Fp, Logic, Shift, X0, encode_add_imm, encode_logical_imm};
use crate::exits::{ARGS, RETURN};
use crate::shuffle::{self, How, VPerm1, VPerm2};
use dragoon_ir::guest::{Base, ByteMap, NanRule, Reg, SpaceId, Storage};
use dragoon_ir::ir::*;
use dragoon_ir::{Function, sem};
use dragoon_runtime::Setup;
use regalloc2::{Inst, InstRange, Operand, OperandConstraint, OperandKind, OperandPos, PReg, PRegSet, RegClass, VReg};

type MB = regalloc2::Block;

/// A machine instruction. Operands follow `d, inputs...`; `d` is freely allocated unless noted.
#[derive(Clone, Copy, Debug)]
pub(crate) enum M {
    /// d
    Const(u64),
    /// d (float)
    FZero,
    /// d (float): all bits set (`movi d.16b, #0xff`)
    VOnes,
    /// d, a
    ZExt32,
    /// d, a
    SExt { bytes: u8, wide: bool },
    /// d, a, b
    Add { wide: bool, sub: bool },
    /// d, a
    AddImm { wide: bool, imm: i64 },
    /// d, a, b (shifted by `amt`)
    AddShifted { wide: bool, sub: bool, shift: Shift, amt: u8 },
    /// d, a
    Neg(bool),
    /// d, a, b
    Logic(Logic, bool),
    /// d, a, b (shifted by `amt`)
    LogicShifted(Logic, bool, Shift, u8),
    /// d, a
    LogicImm(Logic, bool, u64),
    /// d, a, b
    Mul(bool),
    /// d, a, b
    MulHi { signed: bool, wide: bool },
    /// d, a, b (branchless `sdiv`/`udiv`)
    Div { signed: bool, wide: bool },
    /// d, a, b (branchless `sdiv`/`udiv` + `msub`)
    Rem { signed: bool, wide: bool },
    /// d, a
    ShiftImm(Shift, bool, u8),
    /// d, a, n
    Shift(Shift, bool),
    /// d, a
    Clz(bool),
    /// d, a, b (scalar or packed FP; operands are `kept` when NaN check runs)
    F(Fp, bool, bool),
    /// d, a, b, c: `(neg ? -a : a) * b + (sub ? -c : c)` (`orig_sub` / `less` tracked for exact NaN stub)
    Fma { sub: bool, neg: bool, less: bool, packed: bool, double: bool, check_nan: bool },
    /// d, a, b, c (all `kept`): double-precision FMA rounded once to single precision
    FmaSingle { sub: bool },
    /// d, a
    FSqrt(bool, bool),
    /// d, a: mode (0=nearest, 1=floor, 2=ceil, 3=trunc), double
    FRound(u8, bool),
    /// d, a
    FConvert(bool),
    /// d, a
    FWiden,
    /// d, a
    FCut,
    /// d, a
    FromInt { wide: bool, double: bool },
    /// d, a (single `fcvtzs`, saturating with NaN -> 0)
    ToInt { wide: bool, double: bool },
    /// d, a: GPR -> scalar FP (zeros upper bits)
    ToVector(bool),
    /// d, a: scalar FP -> GPR
    FromVector(bool),
    /// d, cond operands
    Set(Cond),
    /// d, a, b, cond operands
    Select(Cond, bool),
    /// d, a, b, cond operands (scalar FP `fcsel`, zeros upper bits)
    SelectFloat(Cond, bool),
    /// d=a, b (`kept`), cond operands (128-bit vector)
    SelectVector(Cond),
    /// d
    VConst(u32),
    /// d, a: clear upper bits above 32 or 64 (`fmov s/d, s/d`)
    VLow(bool),
    /// d, a, b: whole-vector bitwise op
    VBits(VBitOp),
    /// d, a, b: lane-wise vector binary op
    VBin(VBin, Lane),
    /// d, a: lane-wise vector unary op
    VUn(VUn, Lane),
    /// d, a: lane-wise constant shift (`n >= 1`)
    VShift(VShift, Lane, u8),
    /// d, a (from GPR or FP reg)
    VSplat { lane: Lane, from_fp: bool },
    /// d, a
    VExtract { lane: Lane, index: u8, to_fp: bool },
    /// d=a, b
    VInsert { lane: Lane, index: u8, from_fp: bool },
    /// d, a
    VDupLane { size: u8, index: u8 },
    /// d, a
    VPerm1(VPerm1),
    /// d, a, b
    VPerm2(VPerm2),
    /// d, a, b
    VExt(u8),
    /// d, a: byte shift with zero fill
    VShiftBytes { left: bool, n: u8 },
    /// d=a, b: single lane insert from `b`
    VShuffleIns { size: u8, dst: u8, src: u8 },
    /// d, a: single-vector `tbl` with pool pattern
    VTable1(u32),
    /// d, a, b: two-vector `tbl` with pool pattern
    VTable2(u32),
    /// d, a, b: `Op::Lookup` (`tbl d.16b, {a.16b}, b.16b`)
    VLookup,
    /// none (`dmb ish`)
    Fence,
    /// d
    Get { reg: Reg, float: bool },
    /// d: pointer to memory space `i`
    Base(u8),
    /// d, address unless constant, [index], [space ptr], [temps], exit operands
    Load { to: Target, ty: Type, float: bool, exit: Snap },
    /// address unless constant, [index], [value], [space ptr], [temps], exit operands
    Store { to: Target, value: Stored, exit: Snap },
    /// d (early def), address unless constant, old, new, [space ptr], [temps], exit operands
    Cas { to: Target, exit: Snap },
    /// d, a: convert a value of `bytes` to/from host byte order and zero-extend above `bytes`
    Order { bytes: u8, swap: bool, halves: bool },
    /// address unless constant, [space ptr], [temps], exit operands
    Check(Range, Snap),
    /// cond operands, exit operands
    Guard(Cond, Snap),
    /// none (`adds COUNT, COUNT, #n`)
    Tick(u32),
    /// exit operands
    Poll(Snap),
    /// exit operands
    CheckCycles(u32, Snap),
    /// exit operands
    Sync(Snap),
    /// [d in x0], args in `ARGS`, exit operands
    Call { helper: u16, n: u8, ret: bool, exit: Snap },
    /// d in x0, args in `ARGS`
    Compute(u16),
    /// exit operands
    Leave(Leave, Snap),
    /// none
    Jump,
    /// region multi-entry dispatch
    Enter,
    /// cond operands
    Branch(Cond),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VBitOp {
    And,
    Bic,
    Orr,
    Orn,
    Eor,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    pub acc: Access,
    pub offset: i32,
    pub known: Known,
    pub fixed: Option<Fixed>,
    pub cas: bool,
    pub index: Option<u8>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Fixed {
    pub addr: u64,
    pub at: Option<i32>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Range {
    pub space: u8,
    pub lo: i32,
    pub hi: i32,
    pub align: u8,
    pub ask: Ask,
    pub at: Option<i32>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stored {
    Int,
    Float,
    /// Constant zero (`str xzr/wzr/strb wzr/strh wzr`).
    Zero,
    /// Constant already in host byte order.
    Const(u64),
    Exchange,
}

/// Condition evaluated from flags (all A64 FP comparisons map to a single condition code).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cond {
    pub test: Test,
    pub cc: Cc,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Test {
    Regs(bool),
    Imm(bool, u64),
    Float(bool),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Plan {
    pub wide: bool,
    pub mask: u64,
    pub value: u64,
    pub cut: Option<u64>,
    pub plus: i32,
    pub flip: u8,
    pub swap: bool,
    pub halves: bool,
    pub direct: bool,
    pub direct_disp: i64,
    pub flat: bool,
    pub faults: bool,
    pub temps: usize,
    pub tables: [Option<ByteMap>; 2],
    pub last: i32,
    pub exit: bool,
}

/// Bias added to space 0's base pointer in `RAM` so guest addresses index directly.
pub(crate) fn bias(s: &Own) -> Option<i64> {
    let space = s.guest.spaces.first()?;
    let v = space.check_value;
    if space.addr == Type::I64 {
        let free = !space.check_mask;
        return (free & !space.offset_mask == 0 && v & space.offset_mask == 0 && simm(v).is_some())
            .then(|| -(v as i64));
    }
    if space.open() || v == 0 {
        return None;
    }
    let _piece = space.piece()?;
    let free = !space.check_mask & u64::from(u32::MAX);
    if free & !space.offset_mask != 0 || v & space.offset_mask != 0 {
        return None;
    }
    // On AArch64 `RAM` is a 64-bit pointer without x86-64's i32-displacement restriction, so subtracting `v` directly
    // works even when `v == 0x8000_0000` (table offsets add `unbias` cleanly in 64-bit).
    Some(-(v as i64))
}

pub(crate) fn simm(x: u64) -> Option<i32> {
    i32::try_from(x as i64).ok()
}

pub(crate) fn fixed(s: &Own, space: SpaceId, addr: u64, align: u8) -> Option<Fixed> {
    let space = &s.guest.spaces[space.0 as usize];
    if space.flat() {
        return None;
    }
    let addr = space.addr.cut(addr);
    match space.plain(addr).filter(|_| addr.is_multiple_of(align.into())) {
        Some(at) => Some(Fixed { addr, at: Some(i32::try_from(at).ok()?) }),
        None => Some(Fixed { addr, at: None }),
    }
}

pub(crate) fn plan(s: &Own, to: &Target, store: Option<bool>) -> Plan {
    let acc = to.acc;
    let index = acc.space.0 as usize;
    let space = &s.guest.spaces[index];
    let align = if to.cas { acc.bytes } else { space.align(acc.bytes) };
    let low = u64::from(align) - 1;
    let known = to.known != Known::Nothing || to.fixed.is_some();
    let (mask, value) = (space.addr.cut(space.check_mask | low), space.check_value & !low);
    let free = space.addr.cut(!mask);
    let mask = if known { 0 } else { mask };
    let wide = space.addr == Type::I64 && !(known && free <= u32::MAX.into());
    let cut = (free & !space.offset_mask != 0).then_some(space.offset_mask);
    let (flip, swap) = match space.storage {
        Storage::Bytes => (0, acc.big && acc.bytes > 1),
        Storage::HostWords if acc.bytes < 4 => (4 - acc.bytes, !acc.big && acc.bytes > 1),
        Storage::HostWords => (0, !acc.big),
    };
    let halves = acc.bytes == 8 && space.storage == Storage::HostWords;
    let flat = space.flat();
    let wrap_safe_32 = || -> Option<()> {
        if space.addr == Type::I32 {
            let piece = space.piece()? as i64;
            let off = i64::from(to.offset);
            let v = space.check_value as i64;
            if off >= 0 {
                if off > v {
                    return None;
                }
            } else if -off > (1i64 << 32) - (v + piece) {
                return None;
            }
        }
        Some(())
    };
    let biased = (index == 0).then(|| bias(s)).flatten().and_then(|b| {
        let delta = space.check_value as i64 + b;
        wrap_safe_32()?;
        Some(i64::from(to.offset) - delta)
    });
    let direct = flat || (index == 0 && flip == 0 && (biased.is_some() || space.in_margin(to.offset)));
    let direct_disp = biased.unwrap_or(i64::from(to.offset));
    let faults = space.guarded && matches!(to.known, Known::Address | Known::Marked) && to.fixed.is_none();
    let looks = store.is_some() && !matches!(to.known, Known::Marked | Known::Fast);
    let tables = [space.protect, space.dirty].map(|t| t.filter(|_| looks));
    let near = space.protect.is_none() && space.dirty.is_some_and(|t| u16::from(acc.bytes) - 1 <= t.beyond);
    let last = if align == 1 && !near { i32::from(acc.bytes) - 1 } else { 0 };
    // Keep one dedicated temp for non-flat table-checked/marked stores so `TEMP` and `TEMP2` stay free for `str`/swaps.
    let temps = usize::from(tables != [None, None] && !flat && to.fixed.is_none());
    let plus = (value & space.offset_mask) as i32;
    let exit = mask != 0 || faults || to.fixed.is_some_and(|f| f.at.is_none()) || tables[0].is_some();
    Plan {
        wide,
        mask,
        value,
        cut,
        plus,
        flip,
        swap,
        halves,
        direct,
        direct_disp,
        flat,
        faults,
        temps,
        tables,
        last,
        exit,
    }
}

pub(crate) fn needs(s: &Setup, r: &Range) -> [bool; 2] {
    let space = &s.guest.spaces[r.space as usize];
    if r.ask != Ask::Tables {
        return [false; 2];
    }
    let tables = || [space.protect, space.dirty].into_iter().flatten();
    let two = |t: ByteMap| !space.flat() && t.points(r.lo, r.hi, r.align).nth(1).is_some();
    let need_ptr = r.space != 0 && tables().any(|t| t.base == Base::Memory);
    let need_tmp = r.at.is_none() && (tables().any(two) || (space.protect.is_some() && space.dirty.is_some()));
    [need_ptr, need_tmp]
}

pub(crate) fn fails(s: &Setup, r: &Range) -> bool {
    r.ask != Ask::Tables || s.guest.spaces[r.space as usize].protect.is_some()
}

pub(crate) fn host_order(x: u64, bytes: u8, p: &Plan) -> u64 {
    let unused = 64 - u32::from(bytes) * 8;
    let x = x << unused;
    let x = if p.swap { x.swap_bytes() } else { x >> unused };
    if p.halves { x.rotate_left(32) } else { x }
}

#[derive(Clone, Default, Debug)]
pub(crate) struct MBlock {
    pub insts: (u32, u32),
    succs: (u32, u32),
    preds: (u32, u32),
    params: (u32, u32),
    args: [(u32, u32); 2],
    pub edge: bool,
    pub note: Option<Note>,
    pub weight: u32,
}

#[derive(Default, Debug)]
pub(crate) struct Code {
    pub insts: Vec<M>,
    ops: Vec<Operand>,
    ends: Vec<u32>,
    pub blocks: Vec<MBlock>,
    lists: Vec<MB>,
    regs: Vec<VReg>,
    vregs: usize,
    /// For 32-bit IR values, whether bits `[63:32]` of their register are guaranteed zero.
    pub clean: Vec<bool>,
    /// For values in FP registers, whether all bits above their type width are guaranteed zero.
    pub zero: Vec<bool>,
    /// For values that are widened/extended solely for exits and rematerialized on exit.
    pub extended: Vec<bool>,
    /// 128-bit constants placed in the region's literal pool.
    pub pool: Vec<u128>,
    /// Whether this region uses any 128-bit `V128` values (determines whether `v8..v15` upper halves must be clobbered).
    pub vectors: bool,
}

pub(crate) fn range(r: (u32, u32)) -> std::ops::Range<usize> {
    r.0 as usize..r.1 as usize
}

impl Code {
    fn clear(&mut self) {
        self.insts.clear();
        self.ops.clear();
        self.ends.clear();
        self.blocks.clear();
        self.lists.clear();
        self.regs.clear();
        self.pool.clear();
        self.vregs = 0;
    }

    pub fn source(&self, f: &Function, v: Value) -> Value {
        match f.inst(v).op {
            Op::Cast(_, x) if self.extended[v.0 as usize] => x,
            _ => v,
        }
    }

    pub fn succs(&self, b: usize) -> &[MB] {
        &self.lists[range(self.blocks[b].succs)]
    }
}

impl regalloc2::Function for Code {
    fn num_insts(&self) -> usize {
        self.insts.len()
    }
    fn num_blocks(&self) -> usize {
        self.blocks.len()
    }
    fn entry_block(&self) -> MB {
        MB::new(0)
    }
    fn block_insns(&self, b: MB) -> InstRange {
        let (from, to) = self.blocks[b.index()].insts;
        InstRange::new(Inst::new(from as usize), Inst::new(to as usize))
    }
    fn block_succs(&self, b: MB) -> &[MB] {
        self.succs(b.index())
    }
    fn block_preds(&self, b: MB) -> &[MB] {
        &self.lists[range(self.blocks[b.index()].preds)]
    }
    fn block_params(&self, b: MB) -> &[VReg] {
        &self.regs[range(self.blocks[b.index()].params)]
    }
    fn is_ret(&self, i: Inst) -> bool {
        matches!(self.insts[i.index()], M::Leave(..))
    }
    fn is_branch(&self, i: Inst) -> bool {
        matches!(self.insts[i.index()], M::Jump | M::Branch(_) | M::Enter)
    }
    fn branch_blockparams(&self, b: MB, _: Inst, succ: usize) -> &[VReg] {
        self.blocks[b.index()].args.get(succ).map_or(&[], |&args| &self.regs[range(args)])
    }
    fn inst_operands(&self, i: Inst) -> &[Operand] {
        let from = if i.index() == 0 { 0 } else { self.ends[i.index() - 1] };
        &self.ops[from as usize..self.ends[i.index()] as usize]
    }
    fn inst_clobbers(&self, i: Inst) -> PRegSet {
        let call = |ret: bool| {
            let mut set = PRegSet::empty();
            for r in (if ret { 1 } else { 0 })..16 {
                set = set.with(int(r));
            }
            for r in 0..8 {
                set = set.with(PReg::new(r, RegClass::Float));
            }
            if self.vectors {
                // AAPCS64 only preserves the low 64 bits (`d8..d15`) of `v8..v15`.
                for r in 8..16 {
                    set = set.with(PReg::new(r, RegClass::Float));
                }
            }
            for r in 16..30 {
                set = set.with(PReg::new(r, RegClass::Float));
            }
            set
        };
        match self.insts[i.index()] {
            M::Call { ret, .. } => call(ret),
            M::Compute(_) => call(true),
            _ => PRegSet::empty(),
        }
    }
    fn num_vregs(&self) -> usize {
        self.vregs
    }
    fn spillslot_size(&self, class: RegClass) -> usize {
        if self.vectors && class == RegClass::Float { 2 } else { 1 }
    }
}

pub(crate) fn int(r: u8) -> PReg {
    PReg::new(r.into(), RegClass::Int)
}

#[derive(Clone, Copy, Default)]
struct Uses {
    all: u32,
    float: u32,
    int: u32,
    cond: u32,
    exit: u32,
    hot_exit: u32,
}

#[derive(Default)]
pub(crate) struct Scratch {
    needed: Vec<bool>,
    work: Vec<Value>,
    uses: Vec<Uses>,
    vals: Vec<VReg>,
    order: Vec<usize>,
}

struct Lower<'a> {
    s: &'a Own,
    f: &'a Function,
    c: &'a mut Code,
    needed: &'a mut Vec<bool>,
    uses: &'a mut Vec<Uses>,
    vals: &'a mut Vec<VReg>,
    bases: [VReg; 8],
}

pub(crate) fn lower(s: &Own, f: &Function, c: &mut Code, scratch: &mut Scratch) {
    c.clear();
    let Scratch { needed, work, uses, vals, order } = scratch;
    needed.clear();
    needed.resize(f.insts.len(), false);
    uses.clear();
    uses.resize(f.insts.len(), Uses::default());
    vals.clear();
    vals.resize(f.insts.len(), VReg::invalid());
    c.clean.clear();
    c.clean.resize(f.insts.len(), false);
    c.zero.clear();
    c.zero.resize(f.insts.len(), false);
    c.extended.clear();
    c.extended.resize(f.insts.len(), false);
    c.vectors = f.insts.iter().any(|i| i.ty == Some(Type::V128));
    f.postorder(order);
    let mut l = Lower { s, f, c, needed, uses, vals, bases: [VReg::invalid(); 8] };
    l.need(order, work);
    order.iter().for_each(|&b| l.count(b));
    order.reverse();
    l.blocks(order);
}

fn is_float(op: Bin) -> bool {
    matches!(op, Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv)
}

fn used(v: VReg) -> Operand {
    Operand::reg_use(v)
}

fn kept(v: VReg) -> Operand {
    Operand::new(v, OperandConstraint::Reg, OperandKind::Use, OperandPos::Late)
}

fn made(v: VReg) -> Operand {
    Operand::reg_def(v)
}

fn lanes(l: Lane, x: u64) -> u128 {
    sem::join(l, std::iter::repeat_n(x, l.count() as usize))
}

fn fits_add_sub_imm(wide: bool, val: u64) -> Option<i64> {
    let s = if wide { val as i64 } else { val as i32 as i64 };
    u32::try_from(s.unsigned_abs()).ok().and_then(encode_add_imm).map(|_| s)
}

impl Lower<'_> {
    /// Finds the values that matter. An exit that is never taken needs no registers.
    fn need(&mut self, order: &[usize], work: &mut Vec<Value>) {
        let mut needed = std::mem::take(self.needed);
        dragoon_ir::analysis::needed(self.f, order, |op| self.leaves(op), &mut needed, work);
        *self.needed = needed;
    }

    fn leaves(&self, op: &Op) -> bool {
        let (acc, base, at, store) = match *op {
            Op::Load { acc, base, offset, known, .. } => (acc, base, (offset, known), None),
            Op::Store { acc, base, offset, known, .. } => (acc, base, (offset, known), Some(false)),
            _ => return true,
        };
        plan(self.s, &self.to(acc, base, at, false), store).exit
    }

    fn count(&mut self, b: usize) {
        let f = self.f;
        let data = &f.blocks[b];
        match &data.term {
            Term::Branch(c, ..) => self.count_cond(*c),
            Term::Leave(_, s) => self.count_exit(*s, true),
            Term::Jump(_) | Term::Enter(_) => {}
        }
        for e in data.term.edges() {
            for (&a, _) in
                e.args.iter().zip(&f.blocks[e.to.0 as usize].params).filter(|(_, p)| self.needed[p.0 as usize])
            {
                self.uses[a.0 as usize].all += 1;
            }
        }
        for &v in data.insts.iter().rev() {
            let op = &f.inst(v).op;
            if op.is_pure() && self.uses[v.0 as usize].all == 0 {
                continue;
            }
            if let Some(s) = op.exit().filter(|_| self.leaves(op)) {
                let hot = matches!(op, Op::Sync { .. } | Op::Call { .. });
                self.count_exit(s, hot);
            }
            match *op {
                Op::Bin(Bin::And | Bin::Or, x, y) if self.ty(x) == Type::V128 => {
                    let not = (x != y).then(|| [y, x].into_iter().find(|&z| self.inverted_vec(z).is_some())).flatten();
                    for z in [x, y] {
                        if Some(z) == not { self.count_cond(z) } else { self.count_float(z) }
                    }
                }
                Op::Bin(_, x, y) if self.ty(x) == Type::V128 => {
                    [x, y].into_iter().for_each(|z| self.count_float(z));
                }
                Op::VBin(_, _, x, y) | Op::Shuffle(_, x, y) | Op::Lookup(x, y) => {
                    [x, y].into_iter().for_each(|z| self.count_float(z));
                }
                Op::VUn(_, _, x) | Op::VShift(_, _, x, _) | Op::Extract(_, _, x) => self.count_float(x),
                Op::Splat(_, x) => self.uses[x.0 as usize].all += 1,
                Op::Insert(_, _, x, y) => {
                    self.count_float(x);
                    self.uses[y.0 as usize].all += 1;
                }
                Op::Cast(Cast::Trunc, x) if self.ty(x) == Type::V128 => self.count_float(x),
                Op::Cast(Cast::ZExt, x) if f.inst(v).ty == Some(Type::V128) => {
                    let u = self.uses[v.0 as usize];
                    if u.all > 0 && u.all == u.exit {
                        self.c.extended[v.0 as usize] = true;
                        self.uses[x.0 as usize].all += 1;
                    } else if u.all > 0 {
                        self.count_float(x);
                    }
                }
                Op::Cast(Cast::FToF | Cast::FWiden, x)
                    if f.inst(v).ty == Some(Type::I64) && self.ty(x) == Type::I32 =>
                {
                    let u = self.uses[v.0 as usize];
                    if u.all > 0 && u.all == u.exit && u.hot_exit <= 2 && self.constant(x).is_none() {
                        self.c.extended[v.0 as usize] = true;
                        self.uses[x.0 as usize].all += 1;
                    } else if u.all > 0 {
                        self.count_float(x);
                    }
                }
                Op::Bin(Bin::Add, x, y) => {
                    let (x, y) = if self.constant(x).is_some() { (y, x) } else { (x, y) };
                    if !self.folded(v) && self.shifted(y, false).is_some() {
                        self.count_int(x);
                        self.count_cond(y);
                    } else if !self.folded(v) && self.shifted(x, false).is_some() && self.constant(y).is_none() {
                        self.count_cond(x);
                        self.count_int(y);
                    } else {
                        self.count_int(x);
                        self.count_int(y);
                    }
                }
                Op::Bin(Bin::Sub, x, y) => {
                    self.count_int(x);
                    if self.constant(x) != Some(0) && self.shifted(y, false).is_some() {
                        self.count_cond(y);
                    } else {
                        self.count_int(y);
                    }
                }
                Op::Bin(Bin::And | Bin::Or | Bin::Xor, x, y) => {
                    let (x, y) = if self.constant(x).is_some() { (y, x) } else { (x, y) };
                    if self.inverted_int(y).is_some() || self.shifted(y, true).is_some() {
                        self.count_int(x);
                        self.count_cond(y);
                    } else if (self.inverted_int(x).is_some() || self.shifted(x, true).is_some())
                        && self.constant(y).is_none()
                    {
                        self.count_cond(x);
                        self.count_int(y);
                    } else {
                        self.count_int(x);
                        self.count_int(y);
                    }
                }
                Op::Bin(op, x, y) if is_float(op) => [x, y].into_iter().for_each(|z| self.count_float(z)),
                Op::Cmp(Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn, x, y) => {
                    [x, y].into_iter().for_each(|z| self.count_float(z));
                }
                Op::Bin(_, x, y) | Op::Cmp(_, x, y) => [x, y].into_iter().for_each(|z| self.count_int(z)),
                Op::Fma { a, b, c, .. } if f.inst(v).ty != f.inst(a).ty => {
                    [a, b, c].into_iter().for_each(|z| self.count_float(z));
                }
                Op::Fma { a, b, c, .. } | Op::VFma { a, b, c, .. } => {
                    self.count_float(b);
                    for z in [a, c] {
                        if self.opposite(op, z).is_some() { self.count_cond(z) } else { self.count_float(z) }
                    }
                }
                Op::Un(Un::Clz | Un::SExt8 | Un::SExt16, x) => self.count_int(x),
                Op::Cast(Cast::FToF | Cast::FToS | Cast::FWiden, x) | Op::Un(_, x) => self.count_float(x),
                Op::Cast(_, x) => self.count_int(x),
                Op::Select(c, x, y) => {
                    self.count_cond(c);
                    [x, y].into_iter().for_each(|z| self.uses[z.0 as usize].all += 1);
                }
                Op::Guard { cond, .. } => self.count_cond(cond),
                Op::Load { acc, base, offset, .. } => self.count_address(acc, base, offset),
                Op::Check { base, .. } => self.count_int(base),
                Op::Store { acc, base, offset, value, .. } => {
                    self.count_address(acc, base, offset);
                    self.uses[value.0 as usize].all += 1;
                }
                Op::Cas { base, old, new, .. } => [base, old, new].into_iter().for_each(|z| self.count_int(z)),
                Op::Call { args, n, .. } | Op::Compute { args, n, .. } => {
                    f.args[args as usize..][..n as usize].iter().for_each(|&a| self.count_int(a));
                }
                _ => {}
            }
        }
    }

    fn count_address(&mut self, acc: Access, base: Value, offset: i32) {
        if self.sum(acc, base, offset).is_some() { self.count_cond(base) } else { self.count_int(base) }
    }
    fn count_exit_value(&mut self, v: Value) {
        let u = &mut self.uses[v.0 as usize];
        u.all += 1;
        u.exit += 1;
    }
    fn count_int(&mut self, v: Value) {
        let u = &mut self.uses[v.0 as usize];
        u.all += 1;
        u.int += 1;
    }
    fn count_float(&mut self, v: Value) {
        let u = &mut self.uses[v.0 as usize];
        u.all += 1;
        u.float += 1;
    }
    fn count_cond(&mut self, v: Value) {
        let u = &mut self.uses[v.0 as usize];
        u.all += 1;
        u.cond += 1;
    }

    fn count_exit(&mut self, s: Snap, hot: bool) {
        let (snap, map) = self.f.snap(s);
        for &(_, v) in map {
            self.count_exit_value(v);
            if hot {
                self.uses[v.0 as usize].hot_exit += 1;
            }
        }
        for pc in [Some(snap.pc), snap.next].into_iter().flatten() {
            if let Pc::Value(v) = pc {
                self.count_int(v);
            }
        }
    }

    fn folded(&self, v: Value) -> bool {
        let u = self.uses[v.0 as usize];
        u.all > 0 && u.all == u.cond
    }

    fn inverted_vec(&self, v: Value) -> Option<Value> {
        match self.f.inst(v).op {
            Op::Bin(Bin::Xor, x, y) if self.vector(y) == Some(u128::MAX) => Some(x),
            Op::Bin(Bin::Xor, x, y) if self.vector(x) == Some(u128::MAX) => Some(y),
            _ => None,
        }
    }

    fn inverted_int(&self, v: Value) -> Option<Value> {
        let all_ones = self.ty(v).cut(u64::MAX);
        match self.f.inst(v).op {
            Op::Bin(Bin::Xor, x, y) if self.constant(y) == Some(all_ones) => Some(x),
            Op::Bin(Bin::Xor, x, y) if self.constant(x) == Some(all_ones) => Some(y),
            _ => None,
        }
    }

    fn shifted(&self, v: Value, allow_ror: bool) -> Option<(Value, Shift, u8)> {
        let Op::Bin(op, x, n) = self.f.inst(v).op else { return None };
        let shift = match op {
            Bin::Shl => Shift::Lsl,
            Bin::ShrU => Shift::Lsr,
            Bin::ShrS => Shift::Asr,
            Bin::Rotr if allow_ror => Shift::Ror,
            _ => return None,
        };
        let bits = self.ty(v).bits();
        let n = (self.constant(n)? % u64::from(bits)) as u8;
        (n > 0 && self.constant(x).is_none()).then_some((x, shift, n))
    }

    fn opposite(&self, op: &Op, v: Value) -> Option<Value> {
        let Op::Bin(Bin::Xor, x, y) = self.f.inst(v).op else { return None };
        let sign = match *op {
            Op::VFma { lane, .. } => self.vector(y) == Some(lanes(lane, 1 << (lane.bits() - 1))),
            Op::Fma { .. } => self.constant(y) == Some(1 << (self.ty(v).bits() - 1)),
            _ => false,
        };
        sign.then_some(x)
    }

    fn sum(&self, acc: Access, base: Value, offset: i32) -> Option<(Value, Option<Value>, i32)> {
        let Op::Bin(Bin::Add, x, y) = self.f.inst(base).op else { return None };
        if !self.s.guest.spaces[acc.space.0 as usize].flat() || self.constant(x).is_some() {
            return None;
        }
        match self.constant(y) {
            Some(c) => Some((x, None, simm(c)?.checked_add(offset)?)),
            None if offset == 0 => Some((x, Some(y), 0)),
            None => None,
        }
    }

    /// Whether the guest's NaN rule differs from AArch64's native `NanRule::Signaling`.
    fn need_nan(&self) -> bool {
        self.s.guest.nan != NanRule::Signaling
    }

    fn blocks(&mut self, order: &[usize]) {
        let f = self.f;
        let mut preds = vec![0u32; f.blocks.len()];
        for b in &f.blocks {
            b.term.edges().for_each(|e| preds[e.to.0 as usize] += 1);
        }
        let split = |b: usize, e: &Edge| f.blocks[b].term.edge(1).is_some() && preds[e.to.0 as usize] > 1;
        let mut place = vec![0u32; f.blocks.len()];
        let mut n = 0;
        for &b in order {
            place[b] = n;
            n += 1 + f.blocks[b].term.edges().filter(|e| split(b, e)).count() as u32;
        }
        for &p in f.blocks.iter().flat_map(|b| &b.params) {
            if self.needed[p.0 as usize] {
                let class = class(self.floats(p));
                self.vals[p.0 as usize] = self.fresh(class);
                self.c.clean[p.0 as usize] = class == RegClass::Int;
            }
        }
        for &b in order {
            let data = &f.blocks[b];
            let from = self.c.insts.len() as u32;
            let params = self.params(b);
            if b == 0 {
                self.entry();
            }
            for &v in &data.insts {
                self.inst(v);
            }
            let first = self.c.lists.len() as u32;
            let note = |b: usize| f.notes.get(b).copied().flatten();
            let weight = |b: usize| f.weights.get(b).copied().unwrap_or(0);
            let mut block = MBlock { params, note: note(b), weight: weight(b), ..MBlock::default() };
            match &data.term {
                Term::Leave(how, s) => {
                    let mut ops = vec![];
                    self.exit(*s, &mut ops, true);
                    let (snap, _) = f.snap(*s);
                    if let (Leave::Return, Pc::Value(_), Some(_)) = (*how, snap.pc, self.s.layout.limit()) {
                        ops[0] = Operand::reg_fixed_use(ops[0].vreg(), int(RETURN));
                    }
                    self.push(M::Leave(*how, *s), &ops);
                }
                Term::Jump(e) => {
                    self.c.lists.push(MB::new(place[e.to.0 as usize] as usize));
                    block.args[0] = self.args(e);
                    self.push(M::Jump, &[]);
                }
                Term::Branch(c, t, e) => {
                    let (cond, regs) = self.cond(*c);
                    let mut next = place[b] + 1;
                    for (i, e) in [t, e].into_iter().enumerate() {
                        let to = if split(b, e) {
                            next += 1;
                            next - 1
                        } else {
                            block.args[i] = self.args(e);
                            place[e.to.0 as usize]
                        };
                        self.c.lists.push(MB::new(to as usize));
                    }
                    self.push(M::Branch(cond), &regs.map(used)[..cond.regs()]);
                }
                Term::Enter(all) => {
                    let mut next = place[b] + 1;
                    for (_, e) in all {
                        let to = if split(b, e) {
                            next += 1;
                            next - 1
                        } else {
                            place[e.to.0 as usize]
                        };
                        self.c.lists.push(MB::new(to as usize));
                    }
                    self.push(M::Enter, &[]);
                }
            }
            block.succs = (first, self.c.lists.len() as u32);
            block.insts = (from, self.c.insts.len() as u32);
            self.c.blocks.push(block);
            for e in data.term.edges().filter(|e| split(b, e)) {
                let (from, first) = (self.c.insts.len() as u32, self.c.lists.len() as u32);
                self.c.lists.push(MB::new(place[e.to.0 as usize] as usize));
                let args = [self.args(e), (0, 0)];
                self.push(M::Jump, &[]);
                let (insts, succs) = ((from, self.c.insts.len() as u32), (first, first + 1));
                let note = note(b).or(note(e.to.0 as usize));
                let w = match (weight(b), weight(e.to.0 as usize)) {
                    (0, y) => y,
                    (x, 0) => x,
                    (x, y) => x.min(y),
                };
                self.c.blocks.push(MBlock { insts, succs, args, edge: true, note, weight: w, ..MBlock::default() });
            }
        }
        let mut lists = vec![vec![]; self.c.blocks.len()];
        for b in 0..self.c.blocks.len() {
            self.c.succs(b).iter().for_each(|s| lists[s.index()].push(MB::new(b)));
        }
        for (b, list) in lists.iter().enumerate() {
            let from = self.c.lists.len() as u32;
            self.c.lists.extend(list);
            self.c.blocks[b].preds = (from, self.c.lists.len() as u32);
        }
    }

    fn entry(&mut self) {
        for b in &self.f.blocks {
            for &v in &b.insts {
                if let Op::Load { acc: Access { space, .. }, .. }
                | Op::Store { acc: Access { space, .. }, .. }
                | Op::Cas { acc: Access { space, .. }, .. }
                | Op::Check { space, .. } = self.f.inst(v).op
                {
                    let i = space.0 as usize;
                    if i != 0 && self.bases[i] == VReg::invalid() {
                        self.bases[i] = self.make(M::Base(i as u8), RegClass::Int, &[]);
                    }
                }
            }
        }
    }

    fn params(&mut self, b: usize) -> (u32, u32) {
        let from = self.c.regs.len() as u32;
        let params = self.f.blocks[b].params.iter().map(|p| p.0 as usize).filter(|&p| self.needed[p]);
        self.c.regs.extend(params.map(|p| self.vals[p]));
        (from, self.c.regs.len() as u32)
    }

    fn args(&mut self, e: &Edge) -> (u32, u32) {
        let params = &self.f.blocks[e.to.0 as usize].params;
        let mut regs = vec![];
        for (&a, p) in e.args.iter().zip(params) {
            if self.needed[p.0 as usize] {
                regs.push(match self.vals[p.0 as usize].class() {
                    RegClass::Float => self.float(a),
                    _ => self.whole(a),
                });
            }
        }
        let from = self.c.regs.len() as u32;
        self.c.regs.extend(regs);
        (from, self.c.regs.len() as u32)
    }

    fn fresh(&mut self, class: RegClass) -> VReg {
        self.c.vregs += 1;
        VReg::new(self.c.vregs - 1, class)
    }

    fn push(&mut self, m: M, ops: &[Operand]) {
        self.c.insts.push(m);
        self.c.ops.extend(ops);
        self.c.ends.push(self.c.ops.len() as u32);
    }

    fn make(&mut self, m: M, class: RegClass, from: &[VReg]) -> VReg {
        let d = self.fresh(class);
        self.c.insts.push(m);
        self.c.ops.push(made(d));
        self.c.ops.extend(from.iter().map(|&r| used(r)));
        self.c.ends.push(self.c.ops.len() as u32);
        d
    }

    fn ty(&self, v: Value) -> Type {
        self.f.inst(v).ty.unwrap()
    }
    fn wide(&self, v: Value) -> bool {
        self.ty(v) == Type::I64
    }

    fn constant(&self, v: Value) -> Option<u64> {
        self.f.constant(v)
    }

    fn vector(&self, v: Value) -> Option<u128> {
        if let Op::Vector(i) = self.f.inst(v).op { Some(self.f.vectors[i as usize]) } else { None }
    }

    fn pool(&mut self, x: u128) -> u32 {
        let all = &mut self.c.pool;
        let from = all.len().saturating_sub(32);
        let i = all[from..].iter().position(|&y| y == x).map_or(all.len(), |i| from + i);
        if i == all.len() {
            all.push(x);
        }
        i as u32
    }

    fn int(&mut self, v: Value) -> VReg {
        if let Some(x) = self.constant(v) {
            return self.make(M::Const(x), RegClass::Int, &[]);
        }
        let r = self.vals[v.0 as usize];
        debug_assert_ne!(r, VReg::invalid(), "unlowered int value {v:?}: {:?}", self.f.inst(v).op);
        match r.class() {
            RegClass::Int => r,
            _ => self.make(M::FromVector(self.wide(v)), RegClass::Int, &[r]),
        }
    }

    fn float(&mut self, v: Value) -> VReg {
        match self.vector(v) {
            None => {}
            Some(0) => return self.make(M::FZero, RegClass::Float, &[]),
            Some(u128::MAX) => return self.make(M::VOnes, RegClass::Float, &[]),
            Some(x) => {
                let i = self.pool(x);
                return self.make(M::VConst(i), RegClass::Float, &[]);
            }
        }
        if self.constant(v) == Some(0) {
            return self.make(M::FZero, RegClass::Float, &[]);
        }
        let r = self.vals[v.0 as usize];
        if self.constant(v).is_none() {
            debug_assert_ne!(r, VReg::invalid(), "unlowered float value {v:?}: {:?}", self.f.inst(v).op);
        }
        if self.constant(v).is_none() && r.class() == RegClass::Float {
            return r;
        }
        let r = self.int(v);
        self.make(M::ToVector(self.wide(v)), RegClass::Float, &[r])
    }

    fn alone(&self, v: Value) -> bool {
        let r = self.vals[v.0 as usize];
        self.constant(v).is_some() || r.class() == RegClass::Int || self.c.zero[v.0 as usize]
    }

    fn whole(&mut self, v: Value) -> VReg {
        let r = self.int(v);
        if self.ty(v) != Type::I32 || r != self.vals[v.0 as usize] || self.c.clean[v.0 as usize] {
            return r;
        }
        self.make(M::ZExt32, RegClass::Int, &[r])
    }

    fn exit(&mut self, s: Snap, ops: &mut Vec<Operand>, link: bool) {
        let (snap, map) = self.f.snap(s);
        for pc in [Some(snap.pc), snap.next].into_iter().flatten() {
            if let Pc::Value(v) = pc {
                let r = self.whole(v);
                ops.push(if link { used(r) } else { Operand::any_use(r) });
            }
        }
        for &(_, v) in map {
            let v = self.c.source(self.f, v);
            if self.constant(v).is_none() && self.vector(v).is_none() {
                let r = self.vals[v.0 as usize];
                debug_assert_ne!(r, VReg::invalid(), "unlowered exit value {v:?}: {:?}", self.f.inst(v).op);
                ops.push(Operand::any_use(r));
            }
        }
    }

    fn lazy(&self, v: Value) -> bool {
        let u = self.uses[v.0 as usize];
        u.all == u.cond
    }

    fn cond(&mut self, v: Value) -> (Cond, [VReg; 2]) {
        let none = VReg::invalid();
        if let (Op::Cmp(op, x, y), true) = (self.f.inst(v).op, self.lazy(v)) {
            return self.compare(op, x, y);
        }
        let r = self.int(v);
        (Cond { test: Test::Imm(false, 0), cc: Cc::Ne }, [r, none])
    }

    fn compare(&mut self, op: Cmp, x: Value, y: Value) -> (Cond, [VReg; 2]) {
        let wide = self.wide(x);
        if let Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn = op {
            let cc = match op {
                Cmp::FEq => Cc::Eq,
                Cmp::FLt => Cc::Mi, // strictly `<` (false on NaN, unlike `Lt`)
                Cmp::FLe => Cc::Ls, // `<=` (false on NaN, unlike `Le`)
                _ => Cc::Vs,        // unordered (either NaN)
            };
            return (Cond { test: Test::Float(wide), cc }, [self.float(x), self.float(y)]);
        }
        let (cc, swapped) = match op {
            Cmp::Eq => (Cc::Eq, Cc::Eq),
            Cmp::Ne => (Cc::Ne, Cc::Ne),
            Cmp::SLt => (Cc::Lt, Cc::Gt),
            Cmp::SLe => (Cc::Le, Cc::Ge),
            Cmp::ULt => (Cc::Lo, Cc::Hi),
            Cmp::ULe => (Cc::Ls, Cc::Hs),
            _ => unreachable!(),
        };
        let none = VReg::invalid();
        if let Some(c) = self.constant(y)
            && fits_add_sub_imm(wide, c).is_some()
        {
            let r = self.int(x);
            (Cond { test: Test::Imm(wide, c), cc }, [r, none])
        } else if let Some(c) = self.constant(x)
            && fits_add_sub_imm(wide, c).is_some()
        {
            let r = self.int(y);
            (Cond { test: Test::Imm(wide, c), cc: swapped }, [r, none])
        } else {
            (Cond { test: Test::Regs(wide), cc }, [self.int(x), self.int(y)])
        }
    }

    fn inst(&mut self, v: Value) {
        let f = self.f;
        let i = f.inst(v);
        if i.op.is_pure() && self.uses[v.0 as usize].all == 0 {
            return;
        }
        if self.c.extended[v.0 as usize] || (i.ty.is_some_and(|t| t != Type::I1) && self.folded(v)) {
            return;
        }
        // On AArch64, every scalar FP instruction automatically zeros bits above its width.
        self.c.zero[v.0 as usize] = match i.op {
            Op::Bin(op, ..) => is_float(op),
            Op::Fma { .. } | Op::Un(..) | Op::Cast(Cast::FToF | Cast::FWiden | Cast::SToF, _) => true,
            Op::Load { acc, .. } => acc.bytes < 16,
            Op::Get(r) => self.s.guest.reg_type(r) != Type::V128,
            Op::Extract(Lane::L32 | Lane::L64, ..) => true,
            Op::Select(_, x, y) => i.ty != Some(Type::V128) || (self.alone(x) && self.alone(y)),
            _ => false,
        };
        // Every 32-bit GPR write and every 32-bit scalar FP instruction clears bits `[63:32]`.
        self.c.clean[v.0 as usize] = !matches!(i.op, Op::Call { .. } | Op::Compute { .. } | Op::Cast(Cast::Trunc, _));

        let r = match i.op {
            Op::Param => unreachable!(),
            Op::Const(_) | Op::Assumed(_) | Op::Vector(_) => return,
            Op::Bin(op, x, y) if is_float(op) => {
                let fp = match op {
                    Bin::FAdd => Fp::Add,
                    Bin::FSub => Fp::Sub,
                    Bin::FMul => Fp::Mul,
                    _ => Fp::Div,
                };
                self.arithmetic(M::F(fp, self.wide(x), false), &[x, y], self.need_nan())
            }
            Op::Bin(op, x, y) if i.ty == Some(Type::V128) => self.vbits(op, x, y),
            Op::VBin(op, l, x, y) => self.vbin(op, l, x, y),
            Op::VUn(op, l, x) => self.vun(op, l, x),
            Op::VShift(op, l, x, n) => {
                let a = self.float(x);
                if n == 0 { a } else { self.make(M::VShift(op, l, n), RegClass::Float, &[a]) }
            }
            Op::VFma { lane, sub, a, b, c } => self.fma([sub, true, lane == Lane::L64], &i.op, [a, b, c]),
            Op::Splat(l, x) => {
                let in_fp = self.constant(x).is_none() && self.vals[x.0 as usize].class() == RegClass::Float;
                let (src, from_fp) = if in_fp { (self.vals[x.0 as usize], true) } else { (self.int(x), false) };
                self.make(M::VSplat { lane: l, from_fp }, RegClass::Float, &[src])
            }
            Op::Extract(l, n, x) => {
                let a = self.float(x);
                let to_fp = matches!(l, Lane::L32 | Lane::L64) && self.floats(v);
                self.make(M::VExtract { lane: l, index: n, to_fp }, class(to_fp), &[a])
            }
            Op::Insert(l, n, x, y) => {
                let a = self.float(x);
                let in_fp = self.constant(y).is_none() && self.vals[y.0 as usize].class() == RegClass::Float;
                let (b, from_fp) = if in_fp { (self.vals[y.0 as usize], true) } else { (self.int(y), false) };
                let d = self.fresh(RegClass::Float);
                self.push(M::VInsert { lane: l, index: n, from_fp }, &[Operand::reg_reuse_def(d, 1), used(a), used(b)]);
                d
            }
            Op::Shuffle(from, x, y) => self.shuffle(f.vectors[from as usize].to_le_bytes(), x, y),
            Op::Lookup(x, y) => {
                let (a, b) = (self.float(x), self.float(y));
                self.make(M::VLookup, RegClass::Float, &[a, b])
            }
            Op::Fence => return self.push(M::Fence, &[]),
            Op::Fma { sub, a, b, c } => {
                if self.ty(a) == i.ty.unwrap() {
                    let r = self.fma([sub, false, i.ty == Some(Type::I64)], &i.op, [a, b, c]);
                    self.vals[v.0 as usize] = r;
                    return;
                }
                let from = [a, b, c].map(|z| kept(self.float(z)));
                let d = self.fresh(RegClass::Float);
                self.push(M::FmaSingle { sub }, &[made(d), from[0], from[1], from[2]]);
                d
            }
            Op::Bin(op, x, y) => self.bin(op, x, y),
            Op::Un(op, x) => self.un(op, x),
            Op::Cast(op, x) => self.cast(op, x, i.ty.unwrap()),
            Op::Cmp(..) if self.lazy(v) => return,
            Op::Cmp(op, x, y) => {
                let (cond, regs) = self.compare(op, x, y);
                self.make(M::Set(cond), RegClass::Int, &regs[..cond.regs()])
            }
            Op::Select(c, x, y) if self.selects_vectors(v, x, y) => {
                let (a, b) = (self.float(x), self.float(y));
                let (cond, from) = self.cond(c);
                let d = self.fresh(RegClass::Float);
                if i.ty == Some(Type::V128) {
                    let mut ops = vec![Operand::reg_reuse_def(d, 1), used(a), kept(b)];
                    ops.extend(from[..cond.regs()].iter().map(|&r| used(r)));
                    self.push(M::SelectVector(cond), &ops);
                } else {
                    let mut ops = vec![made(d), used(a), used(b)];
                    ops.extend(from[..cond.regs()].iter().map(|&r| used(r)));
                    self.push(M::SelectFloat(cond, i.ty == Some(Type::I64)), &ops);
                }
                d
            }
            Op::Select(c, x, y) => {
                let (a, b) = (self.int(x), self.int(y));
                let (cond, from) = self.cond(c);
                let mut ops = vec![made(VReg::invalid()), used(a), used(b)];
                ops.extend(from[..cond.regs()].iter().map(|&r| used(r)));
                let d = self.fresh(RegClass::Int);
                ops[0] = made(d);
                self.push(M::Select(cond, i.ty == Some(Type::I64)), &ops);
                d
            }
            Op::Get(reg) => {
                let float = self.floats(v);
                self.make(M::Get { reg, float }, class(float), &[])
            }
            Op::Load { acc, base, offset, known, exit } => {
                let ty = i.ty.unwrap();
                let mut ops = vec![];
                let to = self.target(acc, base, (offset, known), false, &mut ops);
                let p = plan(self.s, &to, None);
                let plain = u32::from(acc.bytes) * 8 == ty.bits() && !p.swap && !p.halves;
                let float = plain && self.floats(v);
                self.memory(acc, &p, &mut ops);
                if p.exit {
                    self.exit(exit, &mut ops, false);
                }
                let d = self.fresh(class(float));
                ops.insert(0, made(d));
                self.push(M::Load { to, ty, float, exit }, &ops);
                if !float && self.floats(v) {
                    self.make(M::ToVector(ty == Type::I64), RegClass::Float, &[d])
                } else {
                    d
                }
            }
            Op::Store { acc, base, offset, value, known, exit } => {
                let mut ops = vec![];
                let to = self.target(acc, base, (offset, known), false, &mut ops);
                self.store(to, value, exit, ops);
                return;
            }
            Op::Cas { acc, base, old, new, exit } => {
                let mut ops = vec![];
                let to = self.target(acc, base, (0, Known::Nothing), true, &mut ops);
                let p = plan(self.s, &to, Some(false));
                let order = M::Order { bytes: acc.bytes, swap: p.swap, halves: p.halves };
                let [old, new] = [old, new].map(|z| {
                    let r = self.int(z);
                    if p.swap || p.halves || acc.bytes < 4 {
                        self.make(order, RegClass::Int, &[r])
                    } else if acc.bytes == 4 && self.ty(z) == Type::I64 {
                        self.make(M::ZExt32, RegClass::Int, &[r])
                    } else {
                        r
                    }
                });
                ops.extend([used(old), used(new)]);
                self.memory(acc, &p, &mut ops);
                self.exit(exit, &mut ops, false);
                let d = self.fresh(RegClass::Int);
                // Early def ensures `d` never aliases `base`, `old`, `new`, `pointer`, or `temps` in the LL/SC loop.
                ops.insert(0, Operand::new(d, OperandConstraint::Reg, OperandKind::Def, OperandPos::Early));
                self.push(M::Cas { to, exit }, &ops);
                if p.swap || p.halves || acc.bytes < 4 || (acc.bytes == 4 && i.ty == Some(Type::I64)) {
                    self.make(order, RegClass::Int, &[d])
                } else {
                    d
                }
            }
            Op::Check { space, base, lo, hi, align, ask, exit } => {
                let start = self.constant(base).map(|x| x.wrapping_add(lo as u64));
                let at = start.filter(|_| ask == Ask::Tables).and_then(|x| fixed(self.s, space, x, 1)?.at);
                let range = Range { space: space.0, lo, hi, align, ask, at };
                let mut ops = vec![];
                if at.is_none() {
                    ops.push(used(self.int(base)));
                }
                let [pointer, temp] = needs(self.s, &range);
                if pointer {
                    ops.push(used(self.bases[space.0 as usize]));
                }
                if temp {
                    let t = self.fresh(RegClass::Int);
                    ops.push(Operand::reg_temp(t));
                }
                if fails(self.s, &range) {
                    self.exit(exit, &mut ops, false);
                }
                self.push(M::Check(range, exit), &ops);
                return;
            }
            Op::Guard { cond, exit } => {
                let (cond, regs) = self.cond(cond);
                let mut ops = regs.map(used)[..cond.regs()].to_vec();
                self.exit(exit, &mut ops, false);
                self.push(M::Guard(cond, exit), &ops);
                return;
            }
            Op::Tick(n) => {
                if n != 0 {
                    self.push(M::Tick(n), &[]);
                }
                return;
            }
            Op::Poll { exit } | Op::Sync { exit } | Op::CheckCycles { exit, .. } => {
                let mut ops = vec![];
                self.exit(exit, &mut ops, false);
                let m = match i.op {
                    Op::Poll { .. } => M::Poll(exit),
                    Op::CheckCycles { cycles, .. } => M::CheckCycles(cycles, exit),
                    _ => M::Sync(exit),
                };
                self.push(m, &ops);
                return;
            }
            Op::Call { helper, args, n, exit } => {
                let mut ops = self.arguments(&f.args[args as usize..][..n as usize]);
                self.exit(exit, &mut ops, false);
                let d = self.fresh(RegClass::Int);
                if i.ty.is_some() {
                    ops.insert(0, Operand::reg_fixed_def(d, int(X0)));
                }
                self.push(M::Call { helper: helper.0, n, ret: i.ty.is_some(), exit }, &ops);
                d
            }
            Op::Compute { helper, args, n } => {
                let mut ops = self.arguments(&f.args[args as usize..][..n as usize]);
                let d = self.fresh(RegClass::Int);
                ops.insert(0, Operand::reg_fixed_def(d, int(X0)));
                self.push(M::Compute(helper.0), &ops);
                d
            }
        };
        self.vals[v.0 as usize] = r;
    }

    fn arguments(&mut self, args: &[Value]) -> Vec<Operand> {
        assert!(args.len() <= ARGS.len(), "a helper takes at most four arguments");
        args.iter().zip(ARGS).map(|(&a, to)| Operand::reg_fixed_use(self.whole(a), int(to))).collect()
    }

    fn floats(&self, v: Value) -> bool {
        let u = self.uses[v.0 as usize];
        self.ty(v) == Type::V128 || u.float > u.int
    }

    fn selects_vectors(&self, v: Value, x: Value, y: Value) -> bool {
        let here = |z: Value| self.vals[z.0 as usize].class() == RegClass::Float && self.constant(z).is_none();
        let n = [x, y].into_iter().filter(|&z| here(z)).count();
        let u = self.uses[v.0 as usize];
        self.ty(v) == Type::V128 || (n > 0 && u.float > u.int) || (n == 2 && u.float == u.int)
    }

    fn target(
        &mut self,
        acc: Access,
        base: Value,
        (offset, known): (i32, Known),
        cas: bool,
        ops: &mut Vec<Operand>,
    ) -> Target {
        if !cas && let (Some((x, y, offset)), true) = (self.sum(acc, base, offset), self.folded(base)) {
            ops.push(used(self.int(x)));
            let index = y.map(|y| {
                ops.push(used(self.int(y)));
                0
            });
            return Target { acc, offset, known, fixed: None, cas, index };
        }
        let to = self.to(acc, base, (offset, known), cas);
        if to.fixed.is_none() {
            let space = &self.s.guest.spaces[acc.space.0 as usize];
            let whole = space.margin
                || (space.guarded && space.addr == Type::I32)
                || (acc.space.0 == 0 && space.addr == Type::I32 && bias(self.s).is_some());
            ops.push(used(if whole { self.whole(base) } else { self.int(base) }));
        }
        to
    }

    fn to(&self, acc: Access, base: Value, (offset, known): (i32, Known), cas: bool) -> Target {
        let addr = self.constant(base).map(|x| x.wrapping_add(offset as u64));
        let align = if cas { acc.bytes } else { self.s.guest.spaces[acc.space.0 as usize].align(acc.bytes) };
        let fixed = addr.and_then(|x| fixed(self.s, acc.space, x, align));
        Target { acc, offset, known, fixed, cas, index: None }
    }

    fn memory(&mut self, acc: Access, plan: &Plan, ops: &mut Vec<Operand>) {
        if acc.space.0 != 0 {
            ops.push(used(self.bases[acc.space.0 as usize]));
        }
        for _ in 0..plan.temps {
            let t = self.fresh(RegClass::Int);
            ops.push(Operand::reg_temp(t));
        }
    }

    fn store(&mut self, to: Target, value: Value, exit: Snap, mut ops: Vec<Operand>) {
        let acc = to.acc;
        let shape = plan(self.s, &to, Some(true));
        let stored = if let Some(raw) = self.constant(value) {
            let x = host_order(raw, acc.bytes, &shape);
            if x == 0 { Stored::Zero } else { Stored::Const(x) }
        } else if self.ty(value) == Type::V128 {
            ops.push(used(self.float(value)));
            Stored::Float
        } else {
            let in_fp = self.constant(value).is_none() && self.vals[value.0 as usize].class() == RegClass::Float;
            if in_fp && acc.bytes >= 4 && !shape.swap && !shape.halves {
                ops.push(used(self.vals[value.0 as usize]));
                Stored::Float
            } else {
                ops.push(used(self.int(value)));
                Stored::Int
            }
        };
        let is_const = matches!(stored, Stored::Zero | Stored::Const(_));
        let p = plan(self.s, &to, Some(is_const));
        self.memory(acc, &p, &mut ops);
        if p.exit {
            self.exit(exit, &mut ops, false);
        }
        self.push(M::Store { to, value: stored, exit }, &ops);
    }

    fn bin(&mut self, op: Bin, x: Value, y: Value) -> VReg {
        let wide = self.wide(x);
        let (x, y) = match op {
            Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor if self.constant(x).is_some() => (y, x),
            _ => (x, y),
        };
        let bits = self.ty(x).bits();
        match op {
            Bin::Add => {
                if let Some(c) = self.constant(y)
                    && let Some(imm) = fits_add_sub_imm(wide, c)
                {
                    let a = self.int(x);
                    return self.make(M::AddImm { wide, imm }, RegClass::Int, &[a]);
                }
                if let Some((yy, sh, amt)) = self.shifted(y, false).filter(|_| self.folded(y)) {
                    let (a, b) = (self.int(x), self.int(yy));
                    return self.make(M::AddShifted { wide, sub: false, shift: sh, amt }, RegClass::Int, &[a, b]);
                }
                if let Some((xx, sh, amt)) = self.shifted(x, false).filter(|_| self.folded(x)) {
                    let (a, b) = (self.int(y), self.int(xx));
                    return self.make(M::AddShifted { wide, sub: false, shift: sh, amt }, RegClass::Int, &[a, b]);
                }
                let (a, b) = (self.int(x), self.int(y));
                self.make(M::Add { wide, sub: false }, RegClass::Int, &[a, b])
            }
            Bin::Sub if self.constant(x) == Some(0) => {
                let b = self.int(y);
                self.make(M::Neg(wide), RegClass::Int, &[b])
            }
            Bin::Sub => {
                if let Some(c) = self.constant(y)
                    && let Some(imm) = fits_add_sub_imm(wide, c).and_then(i64::checked_neg)
                    && fits_add_sub_imm(wide, imm as u64).is_some()
                {
                    let a = self.int(x);
                    return self.make(M::AddImm { wide, imm }, RegClass::Int, &[a]);
                }
                if let Some((yy, sh, amt)) = self.shifted(y, false).filter(|_| self.folded(y)) {
                    let (a, b) = (self.int(x), self.int(yy));
                    return self.make(M::AddShifted { wide, sub: true, shift: sh, amt }, RegClass::Int, &[a, b]);
                }
                let (a, b) = (self.int(x), self.int(y));
                self.make(M::Add { wide, sub: true }, RegClass::Int, &[a, b])
            }
            Bin::And | Bin::Or | Bin::Xor => {
                let (plain, inv) = match op {
                    Bin::And => (Logic::And, Logic::Bic),
                    Bin::Or => (Logic::Orr, Logic::Orn),
                    _ => (Logic::Eor, Logic::Eon),
                };
                if let Some(c) = self.constant(y) {
                    if op == Bin::And && wide && c == u64::from(u32::MAX) {
                        let a = self.int(x);
                        return self.make(M::ZExt32, RegClass::Int, &[a]);
                    }
                    let use_wide = wide && !(op == Bin::And && c >> 32 == 0);
                    if encode_logical_imm(use_wide, c).is_some() {
                        let a = self.int(x);
                        return self.make(M::LogicImm(plain, use_wide, c), RegClass::Int, &[a]);
                    }
                }
                for (lhs, rhs) in [(x, y), (y, x)] {
                    if let Some(orig) = self.inverted_int(rhs).filter(|_| self.folded(rhs)) {
                        let (a, b) = (self.int(lhs), self.int(orig));
                        return self.make(M::Logic(inv, wide), RegClass::Int, &[a, b]);
                    }
                    if let Some((rr, sh, amt)) = self.shifted(rhs, true).filter(|_| self.folded(rhs)) {
                        let (a, b) = (self.int(lhs), self.int(rr));
                        return self.make(M::LogicShifted(plain, wide, sh, amt), RegClass::Int, &[a, b]);
                    }
                }
                let (a, b) = (self.int(x), self.int(y));
                self.make(M::Logic(plain, wide), RegClass::Int, &[a, b])
            }
            Bin::Mul => {
                let (a, b) = (self.int(x), self.int(y));
                self.make(M::Mul(wide), RegClass::Int, &[a, b])
            }
            Bin::MulHiS | Bin::MulHiU => {
                let (a, b) = (self.int(x), self.int(y));
                self.make(M::MulHi { signed: op == Bin::MulHiS, wide }, RegClass::Int, &[a, b])
            }
            Bin::DivS | Bin::DivU => {
                let (a, b) = (self.int(x), self.int(y));
                self.make(M::Div { signed: op == Bin::DivS, wide }, RegClass::Int, &[a, b])
            }
            Bin::RemS | Bin::RemU => {
                let (a, b) = (self.int(x), self.int(y));
                self.make(M::Rem { signed: op == Bin::RemS, wide }, RegClass::Int, &[a, b])
            }
            Bin::Shl | Bin::ShrS | Bin::ShrU | Bin::Rotr => {
                let sh = match op {
                    Bin::Shl => Shift::Lsl,
                    Bin::ShrS => Shift::Asr,
                    Bin::ShrU => Shift::Lsr,
                    _ => Shift::Ror,
                };
                let a = self.int(x);
                if let Some(n) = self.constant(y) {
                    let n = (n % u64::from(bits)) as u8;
                    return self.make(M::ShiftImm(sh, wide, n), RegClass::Int, &[a]);
                }
                let n = self.int(y);
                self.make(M::Shift(sh, wide), RegClass::Int, &[a, n])
            }
            Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv => unreachable!(),
        }
    }

    fn un(&mut self, op: Un, x: Value) -> VReg {
        let wide = self.wide(x);
        match op {
            Un::Clz => {
                let a = self.int(x);
                self.make(M::Clz(wide), RegClass::Int, &[a])
            }
            Un::SExt8 => {
                let a = self.int(x);
                self.make(M::SExt { bytes: 1, wide }, RegClass::Int, &[a])
            }
            Un::SExt16 => {
                let a = self.int(x);
                self.make(M::SExt { bytes: 2, wide }, RegClass::Int, &[a])
            }
            Un::FSqrt => self.arithmetic(M::FSqrt(wide, false), &[x], self.need_nan()),
            Un::FNearest | Un::FFloor | Un::FCeil | Un::FTrunc => {
                let mode = match op {
                    Un::FNearest => 0,
                    Un::FFloor => 1,
                    Un::FCeil => 2,
                    _ => 3,
                };
                let a = self.float(x);
                self.make(M::FRound(mode, wide), RegClass::Float, &[a])
            }
        }
    }

    fn arithmetic(&mut self, m: M, from: &[Value], check_nan: bool) -> VReg {
        let mut ops = vec![made(VReg::invalid())];
        for &z in from {
            let r = self.float(z);
            ops.push(if check_nan { kept(r) } else { used(r) });
        }
        let d = self.fresh(RegClass::Float);
        ops[0] = made(d);
        self.push(m, &ops);
        d
    }

    fn fma(&mut self, [orig_sub, packed, double]: [bool; 3], op: &Op, [a, b, c]: [Value; 3]) -> VReg {
        let neg = self.opposite(op, a).filter(|_| self.folded(a));
        let less = self.opposite(op, c).filter(|_| self.folded(c));
        let sub = orig_sub != less.is_some();
        // On AArch64, `FMADD`/`FMSUB` (and `FMLA`/`FMLS`) match `NanRule::Signaling` directly for `+ c`, while
        // subtracting `c` flips `c`'s NaN sign unless corrected (and `NanRule::First` always needs NaN checks).
        let check_nan = self.need_nan() || orig_sub || less.is_some();
        let m = M::Fma { sub, neg: neg.is_some(), less: less.is_some(), packed, double, check_nan };
        self.arithmetic(m, &[neg.unwrap_or(a), b, less.unwrap_or(c)], check_nan)
    }

    fn vbits(&mut self, op: Bin, x: Value, y: Value) -> VReg {
        match op {
            Bin::And => {
                for (lhs, rhs) in [(x, y), (y, x)] {
                    if let Some(orig) = self.inverted_vec(rhs).filter(|_| self.folded(rhs)) {
                        let (a, b) = (self.float(lhs), self.float(orig));
                        return self.make(M::VBits(VBitOp::Bic), RegClass::Float, &[a, b]);
                    }
                }
                let (a, b) = (self.float(x), self.float(y));
                self.make(M::VBits(VBitOp::And), RegClass::Float, &[a, b])
            }
            Bin::Or => {
                for (lhs, rhs) in [(x, y), (y, x)] {
                    if let Some(orig) = self.inverted_vec(rhs).filter(|_| self.folded(rhs)) {
                        let (a, b) = (self.float(lhs), self.float(orig));
                        return self.make(M::VBits(VBitOp::Orn), RegClass::Float, &[a, b]);
                    }
                }
                let (a, b) = (self.float(x), self.float(y));
                self.make(M::VBits(VBitOp::Orr), RegClass::Float, &[a, b])
            }
            _ => {
                let (a, b) = (self.float(x), self.float(y));
                self.make(M::VBits(VBitOp::Eor), RegClass::Float, &[a, b])
            }
        }
    }

    fn vbin(&mut self, op: VBin, l: Lane, x: Value, y: Value) -> VReg {
        let double = l == Lane::L64;
        if let Some(fp) = match op {
            VBin::FAdd => Some(Fp::Add),
            VBin::FSub => Some(Fp::Sub),
            VBin::FMul => Some(Fp::Mul),
            VBin::FDiv => Some(Fp::Div),
            _ => None,
        } {
            return self.arithmetic(M::F(fp, double, true), &[x, y], self.need_nan());
        }
        let (a, b) = (self.float(x), self.float(y));
        self.make(M::VBin(op, l), RegClass::Float, &[a, b])
    }

    fn vun(&mut self, op: VUn, l: Lane, x: Value) -> VReg {
        if op == VUn::FSqrt {
            return self.arithmetic(M::FSqrt(l == Lane::L64, true), &[x], self.need_nan());
        }
        let a = self.float(x);
        self.make(M::VUn(op, l), RegClass::Float, &[a])
    }

    fn shuffle(&mut self, from: [u8; 16], x: Value, y: Value) -> VReg {
        let from = if x == y { from.map(|i| if i < 32 { i % 16 } else { i }) } else { from };
        let (swap, how) = shuffle::plan(from);
        let (x, y, from) = if swap { (y, x, from.map(|i| if i < 32 { i ^ 16 } else { i })) } else { (x, y, from) };
        if how == How::Zero {
            return self.make(M::FZero, RegClass::Float, &[]);
        }
        let a = self.float(x);
        match how {
            How::Zero => unreachable!(),
            How::Same => a,
            How::Low32 => self.make(M::VLow(false), RegClass::Float, &[a]),
            How::Low64 => self.make(M::VLow(true), RegClass::Float, &[a]),
            How::Dup(size, index) => self.make(M::VDupLane { size, index }, RegClass::Float, &[a]),
            How::One(p) => self.make(M::VPerm1(p), RegClass::Float, &[a]),
            How::ShiftRight(n) => self.make(M::VShiftBytes { left: false, n }, RegClass::Float, &[a]),
            How::ShiftLeft(n) => self.make(M::VShiftBytes { left: true, n }, RegClass::Float, &[a]),
            How::Table1 => {
                let i = self.pool(u128::from_le_bytes(from));
                self.make(M::VTable1(i), RegClass::Float, &[a])
            }
            How::Ext(n) => {
                let b = self.float(y);
                self.make(M::VExt(n), RegClass::Float, &[a, b])
            }
            How::Two(p) => {
                let b = self.float(y);
                self.make(M::VPerm2(p), RegClass::Float, &[a, b])
            }
            How::Ins { size, dst, src } => {
                let b = self.float(y);
                let d = self.fresh(RegClass::Float);
                self.push(M::VShuffleIns { size, dst, src }, &[Operand::reg_reuse_def(d, 1), used(a), used(b)]);
                d
            }
            How::Table2 => {
                let b = self.float(y);
                let i = self.pool(u128::from_le_bytes(from));
                self.make(M::VTable2(i), RegClass::Float, &[a, b])
            }
        }
    }

    fn cast(&mut self, op: Cast, x: Value, to: Type) -> VReg {
        let (from, wide) = (self.ty(x), to == Type::I64);
        match op {
            Cast::ZExt if to == Type::V128 => {
                let (a, alone) = (self.float(x), self.alone(x));
                if alone { a } else { self.make(M::VLow(from == Type::I64), RegClass::Float, &[a]) }
            }
            Cast::Trunc if from == Type::V128 => self.float(x),
            Cast::ZExt => self.whole(x),
            Cast::SExt if from == Type::I1 => {
                let a = self.int(x);
                self.make(M::Neg(wide), RegClass::Int, &[a])
            }
            Cast::SExt => {
                let a = self.int(x);
                self.make(M::SExt { bytes: 4, wide }, RegClass::Int, &[a])
            }
            Cast::Trunc if to == Type::I1 => {
                let a = self.int(x);
                self.make(M::LogicImm(Logic::And, false, 1), RegClass::Int, &[a])
            }
            Cast::Trunc => self.int(x),
            Cast::FToF => {
                let a = self.float(x);
                self.make(M::FConvert(wide), RegClass::Float, &[a])
            }
            Cast::FWiden => {
                let a = self.float(x);
                self.make(M::FWiden, RegClass::Float, &[a])
            }
            Cast::FCut => {
                let a = self.int(x);
                self.make(M::FCut, RegClass::Int, &[a])
            }
            Cast::SToF => {
                let a = self.int(x);
                self.make(M::FromInt { wide: from == Type::I64, double: wide }, RegClass::Float, &[a])
            }
            Cast::FToS => {
                let a = self.float(x);
                self.make(M::ToInt { wide, double: from == Type::I64 }, RegClass::Int, &[a])
            }
        }
    }
}

fn class(float: bool) -> RegClass {
    if float { RegClass::Float } else { RegClass::Int }
}

impl Cond {
    pub fn regs(&self) -> usize {
        match self.test {
            Test::Imm(..) => 1,
            _ => 2,
        }
    }
}
