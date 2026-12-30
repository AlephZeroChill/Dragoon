//! Dragoon IR to machine instructions whose operands are virtual registers.
//!
//! Values that need no code of their own get none: constants are made where they are used, comparisons where they decide
//! something, and a truncation is just its operand, because 32-bit values may have anything in their upper half. A
//! condition is 0 or 1 in the whole register.
//!
//! An instruction that can leave the region lists the values of its exit as extra operands that may be anywhere. That is
//! all an exit costs here: `emit` writes their places in a table.

use crate::Own;
use crate::asm::{Alu, Cc, Fp, R8, R9, R10, RAX, RCX, RDI, RDX, RSI, Shift, V, VShiftOp, v};
use crate::shuffle::{self, How};
use dragoon_ir::guest::{Base, ByteMap, NanRule, Reg, SpaceId, Storage};
use dragoon_ir::ir::*;
use dragoon_ir::{Function, sem};
use dragoon_runtime::Setup;
use regalloc2::{Inst, InstRange, Operand, OperandConstraint, OperandKind, OperandPos, PReg, PRegSet, RegClass, VReg};

type MB = regalloc2::Block;

/// A machine instruction. The comments name the operands in order; `d` is the result, and `d=a` shares its register.
/// `wide` means 64 bits.
#[derive(Clone, Copy, Debug)]
pub(crate) enum M {
    /// d
    Const(u64),
    /// d, floating point
    FZero,
    /// d, a
    ZExt32,
    /// d, a: from this many bytes
    SExt { bytes: u8, wide: bool },
    /// d=a, b
    Alu(Alu, bool),
    /// d=a
    AluImm(Alu, bool, i32),
    /// d, a, b
    Add(bool),
    /// d, a, b: with the last one shifted left
    AddShifted(bool, u8),
    /// d, a
    AddImm(bool, i32),
    /// d=a
    Neg(bool),
    /// d=a, b
    Mul(bool),
    /// d, a
    MulImm(bool, i32),
    /// d, a in rdx, b
    MulHiU(bool),
    /// d in rdx, a in rax, b. Changes rax.
    MulHiS(bool),
    /// d in rax or rdx, a in rax, b. Changes the other one.
    Div { signed: bool, rem: bool, wide: bool },
    /// d=a
    ShiftImm(Shift, bool, u8),
    /// d, a, n
    Shift(Shift, bool),
    /// d=a, n in rcx
    Rotr(bool),
    /// d, a
    Clz(bool),
    /// d, a, b: on one number, or on all lanes
    F(Fp, bool, bool),
    /// d=b, a, c: a * b + c, or minus it, or with the opposite of a. If NaN takes more care, d is not b, and `less` is whether
    /// c is the opposite of what the region has.
    Fma { sub: bool, neg: bool, less: bool, packed: bool, double: bool },
    /// d, b, a, c: of doubles, rounded once to a single
    FmaSingle { sub: bool },
    /// d, a: double, and on all lanes
    FSqrt(bool, bool),
    /// d, a: mode, double
    FRound(u8, bool),
    /// d, a: to double
    FConvert(bool),
    /// d, a
    FWiden,
    /// d, a
    FCut,
    /// d, a
    FromInt { wide: bool, double: bool },
    /// d, a
    ToInt { wide: bool, double: bool },
    /// d, a: the same bits
    ToVector(bool),
    /// d, a
    FromVector(bool),
    /// d, the condition's
    Set(Cond),
    /// d=a, b, the condition's: a if it holds, else b
    Select(Cond, bool),
    /// The same for vector registers.
    SelectVector(Cond),
    /// d, a
    V1(V),
    /// d, a
    V1Imm(V, u8),
    /// d, a, b
    V(V),
    /// d, a, b
    VImm(V, u8),
    /// d, a: with [`Code::pool`] for b
    VPool(V, u32),
    /// d
    VConst(u32),
    /// d: all bits set
    VOnes,
    /// d, a: lanes of so many bits, by so much
    VShift(VShiftOp, u32, u8),
    /// d, b, a, mask: a where the mask has a sign, else b
    VBlend,
    /// d, a: the lowest 32 bits, with zeros above
    VLow32,
    /// d, a
    VExtract(Lane, u8),
    /// d, a, b: with b in one lane
    VInsert(Lane, u8),
    /// none
    Fence,
    /// d
    Get { reg: Reg, float: bool },
    /// d: the pointer to a memory space
    Base(u8),
    /// d, address unless constant, the space's pointer if it has no fixed register, a temporary if the plan says so, the
    /// exit's
    Load { to: Target, ty: Type, float: bool, exit: Snap },
    /// address unless constant, value unless constant, pointer, temporaries, the exit's
    Store { to: Target, value: Stored, exit: Snap },
    /// d in rax, address unless constant, the old value in rax and the new one as they are in host memory, pointer,
    /// temporaries, the exit's
    Cas { to: Target, exit: Snap },
    /// d=a: a value of so many bytes to the order of host memory, or back. Clears the bits above it.
    Order { bytes: u8, swap: bool, halves: bool },
    /// address unless constant, the space's pointer if it `needs` that, a temporary if it `needs` one, the exit's
    Check(Range, Snap),
    /// the condition's, the exit's
    Guard(Cond, Snap),
    /// none
    Tick(u32),
    /// the exit's
    Poll(Snap),
    /// the exit's
    CheckCycles(u32, Snap),
    /// the exit's
    Sync(Snap),
    /// d in rax if there is one, arguments in [`ARGS`], the exit's
    Call { helper: u16, n: u8, ret: bool, exit: Snap },
    /// d in rax, arguments in [`ARGS`]
    Compute(u16),
    /// the exit's
    Leave(Leave, Snap),
    /// none; the target's parameters are passed on the edge
    Jump,
    /// The region's entries. The first block is there once for each.
    Enter,
    /// the condition's
    Branch(Cond),
}

/// Where helpers want their arguments. The state structure and the exit come before them.
const ARGS: [u8; 4] = [RDX, RCX, R8, R9];

/// With a [`Layout::limit`](dragoon_runtime::Layout::limit), a guest return has its pc here.
pub(crate) const RETURN: u8 = RAX;

/// Which memory an access is for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    pub acc: Access,
    pub offset: i32,
    pub known: Known,
    /// If the address is constant.
    pub fixed: Option<Fixed>,
    /// Whether it is an exchange, which has to be aligned everywhere.
    pub cas: bool,
    /// Whether the address is a sum. Its second part comes after the first and is shifted left by this.
    pub index: Option<u8>,
}

/// A constant address.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fixed {
    /// With the offset.
    pub addr: u64,
    /// Where it is in the space, if the access is aligned and in plain memory. Otherwise it always takes the slow path.
    pub at: Option<i32>,
}

/// The memory that a check is for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Range {
    pub space: u8,
    pub lo: i32,
    pub hi: i32,
    pub align: u8,
    /// Whether to check the tables, and not the address.
    pub ask: Ask,
    /// Where `lo` is in the space, if the address is constant.
    pub at: Option<i32>,
}

/// What a store writes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Stored {
    Int,
    Float,
    /// As it is in host memory.
    Const(i32),
    /// Not a store but an exchange. The value is as it is in host memory.
    Exchange,
}

/// How to compute a condition from flags.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cond {
    pub test: Test,
    /// What must hold afterwards.
    pub cc: Cc,
    /// Whether the parity flag must also be clear, which says that no operand is NaN.
    pub ordered: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Test {
    /// a, b
    Regs(bool),
    /// a
    Imm(bool, i32),
    /// a, b
    Float(bool),
}

/// How an access finds its memory. Both this file and `emit` need to know.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Plan {
    /// The address's type is 64 bits.
    pub wide: bool,
    /// Address bits to check, the alignment included, and what they must be.
    pub mask: u64,
    pub value: u64,
    /// The address bits left to select the byte; none if the check leaves exactly those.
    pub cut: Option<u64>,
    /// Added to the byte's offset: the part of `value` that also selects the byte.
    pub plus: i32,
    /// What to exclusive-or the offset with, for bytes and halfwords within a host word.
    pub flip: u8,
    /// Host memory has the bytes in the other order.
    pub swap: bool,
    /// Host memory has the two words of a doubleword in the other order.
    pub halves: bool,
    /// The access can use the guest address itself: the space's pointer makes up for `value`.
    pub direct: bool,
    /// Displacement for a direct access (`to.offset` unless a 32-bit space uses a partial bias).
    pub direct_disp: i32,
    /// Guest addresses are host addresses.
    pub flat: bool,
    /// The address may be wrong, but touching it faults then. All 64 bits of it matter.
    pub faults: bool,
    /// Temporaries a store or a load needs.
    pub temps: usize,
    /// The tables a store has to look at: the one for protection, and the one for dirty marks.
    pub tables: [Option<ByteMap>; 2],
    /// The last of its bytes that may have an entry of its own.
    pub last: i32,
    /// Whether it can take the slow path.
    pub exit: bool,
}

/// Whether the pointer to the first space, which has a register of its own, is moved so that a guest address can be added
/// to it. Gives how far.
pub(crate) fn bias(s: &Own) -> Option<i64> {
    if s.quick.low.is_some() {
        return None;
    }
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
    let piece = space.piece()?;
    let free = !space.check_mask & u64::from(u32::MAX);
    if free & !space.offset_mask != 0 || v & space.offset_mask != 0 {
        return None;
    }
    let max_mem_off = [space.protect, space.dirty]
        .into_iter()
        .flatten()
        .filter(|t| t.base == Base::Memory)
        .map(|t| i64::from(t.offset) + ((piece >> t.shift) as i64) + 16)
        .chain([piece as i64])
        .max()
        .unwrap_or(0);
    let max_unbias = i64::from(i32::MAX) - max_mem_off;
    if max_unbias <= 0 {
        return None;
    }
    let unbias = if (v as i64) <= max_unbias { v as i64 } else { max_unbias & !0xffff };
    if unbias <= 0 || i32::try_from(v as i64 - unbias).is_err() {
        return None;
    }
    Some(-unbias)
}

/// `x` as a 32-bit immediate that is sign-extended to 64 bits.
pub(crate) fn simm(x: u64) -> Option<i32> {
    i32::try_from(x as i64).ok()
}

/// The space's place for the constant address of an access, or of the start of a check. None if it needs a register.
pub(crate) fn fixed(s: &Own, space: SpaceId, addr: u64, align: u8) -> Option<Fixed> {
    let low = (space.0 == 0).then_some(s.quick.low).flatten();
    let moved = if space.0 == 0 { bias(s).unwrap_or(0) } else { 0 };
    let space = &s.guest.spaces[space.0 as usize];
    if space.flat() {
        return None;
    }
    let addr = space.addr.cut(addr);
    match space.plain(addr).filter(|_| addr.is_multiple_of(align.into())) {
        Some(at) => {
            let at = i32::try_from(at).ok()?;
            if let Some(low) = low {
                i32::try_from(i64::from(low) + i64::from(at)).ok()?;
            } else {
                i32::try_from(i64::from(at) - moved).ok()?;
            }
            Some(Fixed { addr, at: Some(at) })
        }
        None => Some(Fixed { addr, at: None }),
    }
}

/// `store` says if it is one of a constant.
pub(crate) fn plan(s: &Own, to: &Target, store: Option<bool>, float: bool) -> Plan {
    let acc = to.acc;
    let index = acc.space.0 as usize;
    let space = &s.guest.spaces[index];
    let align = if to.cas { acc.bytes } else { space.align(acc.bytes) };
    let low = u64::from(align) - 1;
    // Nothing to check if there is no mask at all.
    let known = to.known != Known::Nothing || to.fixed.is_some();
    let (mask, value) = (space.addr.cut(space.check_mask | low), space.check_value & !low);
    let free = space.addr.cut(!mask);
    let mask = if known { 0 } else { mask };
    // The lower half of an address that needs no check says where in the space it is, if that is no larger.
    let wide = space.addr == Type::I64 && !(known && free <= u32::MAX.into());
    let cut = (free & !space.offset_mask != 0).then_some(space.offset_mask);
    let (flip, swap) = match space.storage {
        Storage::Bytes => (0, acc.big && acc.bytes > 1),
        Storage::HostWords if acc.bytes < 4 => (4 - acc.bytes, !acc.big && acc.bytes > 1),
        Storage::HostWords => (0, !acc.big),
    };
    let halves = acc.bytes == 8 && space.storage == Storage::HostWords;
    // Unless only the lower half of the register counts, but `lower` sees to that.
    let flat = space.flat();
    let wrap_safe_32 = || -> Option<()> {
        if space.addr == Type::I32 {
            // 64-bit `base + offset` must match 32-bit wrapping addition whenever the result is in `[v, v + piece)`.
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
    let biased = if index == 0
        && let Some(low) = s.quick.low
    {
        wrap_safe_32()
            .and_then(|()| i32::try_from(i64::from(low) - space.check_value as i64 + i64::from(to.offset)).ok())
    } else {
        (index == 0).then(|| bias(s)).flatten().and_then(|b| {
            let delta = space.check_value as i64 + b;
            wrap_safe_32()?;
            i32::try_from(i64::from(to.offset) - delta).ok()
        })
    };
    let direct = flat || index == 0 && flip == 0 && (biased.is_some() || space.in_margin(to.offset));
    let direct_disp = biased.unwrap_or(to.offset);
    let faults = space.guarded && matches!(to.known, Known::Address | Known::Marked) && to.fixed.is_none();
    // The first one holds large constants and table indexes, the second one a value on its way to memory.
    let fits = |x: u64| !wide || simm(x).is_some();
    let mut temps = usize::from(!fits(mask) || !fits(value) || cut.is_some_and(|c| c >> 32 != 0));
    let looks = store.is_some() && !matches!(to.known, Known::Marked | Known::Fast);
    let tables = [space.protect, space.dirty].map(|t| t.filter(|_| looks));
    let shifts = tables.map(|t| t.map(|t| t.shift));
    let same = shifts[0].is_none() || shifts[1].is_none() || shifts[0] == shifts[1];
    // One mark is enough if it stands for the last byte as well.
    let near = space.protect.is_none() && space.dirty.is_some_and(|t| u16::from(acc.bytes) - 1 <= t.beyond);
    let last = if align == 1 && !near { i32::from(acc.bytes) - 1 } else { 0 };
    if shifts != [None, None] && !flat && !(direct && same && last == 0) {
        temps = 1;
    }
    if halves && store == Some(false) && !float {
        temps = if shifts == [None, None] { temps + 1 } else { 2 };
    }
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

/// Whether a check needs the space's pointer in a register, and a temporary: for a large constant, or if its ends have
/// different places in a table.
pub(crate) fn needs(s: &Setup, r: &Range) -> [bool; 2] {
    let space = &s.guest.spaces[r.space as usize];
    if r.ask != Ask::Address && r.ask != Ask::Tables {
        return [false; 2];
    }
    if r.ask == Ask::Tables {
        let tables = || [space.protect, space.dirty].into_iter().flatten();
        let two = |t: ByteMap| !space.flat() && t.points(r.lo, r.hi, r.align).nth(1).is_some();
        return [r.space != 0 && tables().any(|t| t.base == Base::Memory), r.at.is_none() && tables().any(two)];
    }
    let large = |x| simm(x).is_none();
    [false, space.addr == Type::I64 && (large(space.check_value) || large(space.piece().unwrap()))]
}

/// Whether a check can find something wrong. If not, it only makes marks, and has no exit.
pub(crate) fn fails(s: &Setup, r: &Range) -> bool {
    r.ask != Ask::Tables || s.guest.spaces[r.space as usize].protect.is_some()
}

/// `x`, a value of this many bytes, as it is in host memory; or the other way round.
pub(crate) fn host_order(x: u64, bytes: u8, p: &Plan) -> u64 {
    let unused = 64 - u32::from(bytes) * 8;
    let x = x << unused;
    let x = if p.swap { x.swap_bytes() } else { x >> unused };
    if p.halves { x.rotate_left(32) } else { x }
}

/// A block of machine code. Those that only connect two others come from splitting an edge.
#[derive(Clone, Default, Debug)]
pub(crate) struct MBlock {
    pub insts: (u32, u32),
    succs: (u32, u32),
    preds: (u32, u32),
    params: (u32, u32),
    /// Arguments of the only edge that may have some, or of a branch's two edges.
    args: [(u32, u32); 2],
    pub edge: bool,
    /// What to set when it runs, unless it has before: see [`Function::note`].
    pub note: Option<Note>,
    /// Optional profiled execution weight (`0` = unprofiled): see [`Function::weight`].
    pub weight: u32,
    /// Optional 32-bit profiling counter address: see [`Function::count`].
    pub count: Option<usize>,
    /// Guest spot where this block begins (used for indirect-call profiling/promotion).
    pub spot: Option<Spot>,
}

/// Machine code before register allocation.
#[derive(Default, Debug)]
pub(crate) struct Code {
    pub insts: Vec<M>,
    /// Operands of all instructions, and where each one's end.
    ops: Vec<Operand>,
    ends: Vec<u32>,
    pub blocks: Vec<MBlock>,
    lists: Vec<MB>,
    regs: Vec<VReg>,
    vregs: usize,
    /// For each IR value with 32 bits, whether the upper half of its register is surely zero.
    pub clean: Vec<bool>,
    /// For each IR value in a vector register, whether everything above it is surely zero.
    pub zero: Vec<bool>,
    /// For each IR value, whether it is a vector that only exits need, made from something smaller. They extend that.
    pub extended: Vec<bool>,
    /// Constants near the code.
    pub pool: Vec<u128>,
    /// Whether there are vectors.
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

    /// What an exit needs to know a value: often the value itself.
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
        // An entry's block has no parameters.
        self.blocks[b.index()].args.get(succ).map_or(&[], |&args| &self.regs[range(args)])
    }
    fn inst_operands(&self, i: Inst) -> &[Operand] {
        let from = if i.index() == 0 { 0 } else { self.ends[i.index() - 1] };
        &self.ops[from as usize..self.ends[i.index()] as usize]
    }
    fn inst_clobbers(&self, i: Inst) -> PRegSet {
        let one = |r| PRegSet::empty().with(int(r));
        // What functions need not keep, without the result.
        let call = |ret| {
            let ints = [RCX, RDX, RSI, RDI, R8, R9, R10].map(int).into_iter();
            let all = ints.chain((0..15).map(|r| PReg::new(r, RegClass::Float)));
            all.fold(if ret { PRegSet::empty() } else { one(RAX) }, PRegSet::with)
        };
        match self.insts[i.index()] {
            M::Call { ret, .. } => call(ret),
            M::Compute(_) => call(true),
            M::MulHiS(_) => one(RAX),
            M::Div { rem, .. } => one(if rem { RAX } else { RDX }),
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

/// How a value is used.
#[derive(Clone, Copy, Default)]
struct Uses {
    all: u32,
    /// As a floating-point operand, and as an integer.
    float: u32,
    int: u32,
    /// As a condition, which can be computed on the spot. Or, if it is no condition, as something that another instruction
    /// can do on the side.
    cond: u32,
    /// By an exit.
    exit: u32,
    /// By a hot exit (`Sync`, `Call`, `Leave`) that emits inline register writes.
    hot_exit: u32,
}

/// Working memory.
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
    /// The values that anything depends on.
    needed: &'a mut Vec<bool>,
    uses: &'a mut Vec<Uses>,
    /// The register of each value that has one.
    vals: &'a mut Vec<VReg>,
    /// Pointers to the memory spaces without a register of their own.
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

/// Used, and still there when the result is.
fn kept(v: VReg) -> Operand {
    Operand::new(v, OperandConstraint::Reg, OperandKind::Use, OperandPos::Late)
}

fn made(v: VReg) -> Operand {
    Operand::reg_def(v)
}

/// The same byte 16 times.
fn bytes(x: u8) -> u128 {
    u128::from_le_bytes([x; 16])
}

/// The same lane in the whole vector.
fn lanes(l: Lane, x: u64) -> u128 {
    sem::join(l, std::iter::repeat_n(x, l.count() as usize))
}

impl Lower<'_> {
    /// Finds the values that matter. A loop may hand on a register that nobody reads, and an exit that is never taken needs
    /// no registers.
    fn need(&mut self, order: &[usize], work: &mut Vec<Value>) {
        let (s, f) = (self.s, self.f);
        dragoon_ir::analysis::needed(f, order, |op| Self::op_leaves(s, f, op), self.needed, work);
    }

    /// Whether an instruction with an exit can ever take it.
    fn op_leaves(s: &Own, f: &Function, op: &Op) -> bool {
        let (acc, base, at, store) = match *op {
            Op::Load { acc, base, offset, known, .. } => (acc, base, (offset, known), None),
            Op::Store { acc, base, offset, known, .. } => (acc, base, (offset, known), Some(false)),
            _ => return true,
        };
        let to = Self::access_target(s, f, acc, base, at, false);
        plan(s, &to, store, false).exit
    }

    fn leaves(&self, op: &Op) -> bool {
        Self::op_leaves(self.s, self.f, op)
    }

    // How often each value is used. Blocks come in postorder and are read backwards, so every use of a value that is not a
    // parameter comes before its definition.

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
                Op::Bin(op, x, y) if self.ty(x) == Type::V128 => {
                    // One instruction inverts its first operand and combines it with the second.
                    let not = [y, x].into_iter().find(|&x| op == Bin::And && self.inverted(x).is_some());
                    for x in [x, y] {
                        if Some(x) == not { self.count_cond(x) } else { self.count_float(x) }
                    }
                }
                Op::VBin(_, _, x, y) | Op::Shuffle(_, x, y) | Op::Lookup(x, y) => {
                    [x, y].into_iter().for_each(|x| self.count_float(x))
                }
                Op::VUn(_, _, x) | Op::VShift(_, _, x, _) | Op::Extract(_, _, x) => self.count_float(x),
                Op::Splat(l, x) => self.count_lane(l, x),
                Op::Insert(l, _, x, y) => {
                    self.count_float(x);
                    self.count_lane(l, y);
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
                // A shift that is part of an addition.
                Op::Bin(Bin::Add, x, y) => {
                    self.count_int(x);
                    if self.shifted(y).is_some() && self.constant(x).is_none() {
                        self.count_cond(y)
                    } else {
                        self.count_int(y)
                    }
                }
                Op::Bin(op, x, y) if is_float(op) => {
                    for a in [x, y] {
                        if self.unwidened(a).is_some() { self.count_cond(a) } else { self.count_float(a) }
                    }
                }
                Op::Cmp(Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn, x, y) => {
                    [x, y].into_iter().for_each(|x| self.count_float(x))
                }
                Op::Bin(Bin::And | Bin::Or | Bin::Xor, x, y)
                    if matches!(self.ty(x), Type::I32 | Type::I64)
                        && self.uses[v.0 as usize].float > 0
                        && self.uses[v.0 as usize].int == 0
                        && (self.constant(x).is_some() ^ self.constant(y).is_some()) =>
                {
                    let non_const = if self.constant(x).is_some() { y } else { x };
                    self.count_float(non_const);
                }
                Op::Bin(_, x, y) | Op::Cmp(_, x, y) => [x, y].into_iter().for_each(|x| self.count_int(x)),
                Op::Fma { a, b, c, .. } if f.inst(v).ty != f.inst(a).ty => {
                    [a, b, c].into_iter().for_each(|x| self.count_float(x))
                }
                Op::Fma { a, b, c, .. } => {
                    if self.unwidened(b).is_some() {
                        self.count_cond(b)
                    } else {
                        self.count_float(b)
                    }
                    for x in [a, c] {
                        if self.opposite(op, x).is_some() || self.unwidened(x).is_some() {
                            self.count_cond(x);
                        } else {
                            self.count_float(x);
                        }
                    }
                }
                Op::VFma { a, b, c, .. } => {
                    self.count_float(b);
                    for x in [a, c] {
                        if self.opposite(op, x).is_some() { self.count_cond(x) } else { self.count_float(x) }
                    }
                }
                Op::Un(Un::Clz | Un::SExt8 | Un::SExt16, x) => self.count_int(x),
                Op::Cast(Cast::FToF, _) if self.unwidened(v).is_some() && self.folded(v) => {
                    self.count_float(self.unwidened(v).unwrap());
                }
                Op::Cast(Cast::FToF | Cast::FToS | Cast::FWiden, x) | Op::Un(_, x) => self.count_float(x),
                Op::Cast(_, x) => self.count_int(x),
                Op::Select(c, x, y) => {
                    self.count_cond(c);
                    if self.floats(v) {
                        [x, y].into_iter().for_each(|x| self.count_float(x));
                    } else {
                        [x, y].into_iter().for_each(|x| self.uses[x.0 as usize].all += 1);
                    }
                }
                Op::Guard { cond, .. } => self.count_cond(cond),
                Op::Load { acc, base, offset, .. } => self.count_address(acc, base, offset),
                Op::Check { base, .. } => self.count_int(base),
                Op::Store { acc, base, offset, value, .. } => {
                    self.count_address(acc, base, offset);
                    self.uses[value.0 as usize].all += 1;
                }
                Op::Cas { base, old, new, .. } => [base, old, new].into_iter().for_each(|x| self.count_int(x)),
                Op::Call { args, n, .. } | Op::Compute { args, n, .. } => {
                    f.args[args as usize..][..n as usize].iter().for_each(|&a| self.count_int(a))
                }
                _ => {}
            }
        }
    }

    /// A value that goes into a vector, or into all of its lanes.
    fn count_lane(&mut self, l: Lane, v: Value) {
        if l.bits() < 32 { self.count_int(v) } else { self.count_float(v) }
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

    // What other instructions can do on the side. The code for such a value is left out if all its uses do.

    /// Whether that is so. The value is not a condition.
    fn folded(&self, v: Value) -> bool {
        let u = self.uses[v.0 as usize];
        u.all > 0 && u.all == u.cond
    }

    /// If this is a vector with all bits inverted, the original.
    fn inverted(&self, v: Value) -> Option<Value> {
        match self.f.inst(v).op {
            Op::Bin(Bin::Xor, x, y) if self.vector(y) == Some(u128::MAX) => Some(x),
            _ => None,
        }
    }

    /// If `v` narrows a widened single-precision float back to `i32`, returns the original `i32` value.
    /// Sound for FP arithmetic operands under `NanRule::First` (hardware quiets signaling NaNs identically).
    fn unwidened(&self, v: Value) -> Option<Value> {
        if self.exact() || self.f.inst(v).ty != Some(Type::I32) {
            return None;
        }
        let Op::Cast(Cast::FToF, wide) = self.f.inst(v).op else { return None };
        match self.f.inst(wide).op {
            Op::Cast(Cast::FWiden | Cast::FToF, orig) if self.ty(orig) == Type::I32 => Some(orig),
            _ => None,
        }
    }

    fn unwrap_f32(&self, v: Value) -> Value {
        self.unwidened(v).filter(|_| self.folded(v)).unwrap_or(v)
    }

    /// If this operand of a multiply-add is the opposite of something, that. For NaN it is only the same if the guest's rule
    /// needs a correction anyway.
    fn opposite(&self, op: &Op, v: Value) -> Option<Value> {
        let Op::Bin(Bin::Xor, x, y) = self.f.inst(v).op else { return None };
        let sign = match *op {
            _ if !self.exact() => false,
            Op::VFma { lane, .. } => self.vector(y) == Some(lanes(lane, 1 << (lane.bits() - 1))),
            Op::Fma { .. } => self.constant(y) == Some(1 << (self.ty(v).bits() - 1)),
            _ => false,
        };
        sign.then_some(x)
    }

    /// If this is a number shifted left by 1 to 3, that and by how much.
    fn shifted(&self, v: Value) -> Option<(Value, u8)> {
        let Op::Bin(Bin::Shl, x, n) = self.f.inst(v).op else { return None };
        let n = self.constant(n)? % u64::from(self.ty(v).bits());
        (1..=3).contains(&n).then_some((x, n as u8))
    }

    /// If this address is a sum that an access can compute itself: the first part, the second one, which may be shifted, and
    /// the new offset. Only a flat space needs nothing else from an address.
    fn sum(&self, acc: Access, base: Value, offset: i32) -> Option<(Value, Option<Value>, i32)> {
        let Op::Bin(Bin::Add, x, y) = self.f.inst(base).op else { return None };
        if !self.s.guest.spaces[acc.space.0 as usize].flat() || self.constant(x).is_some() {
            return None;
        }
        match self.constant(y) {
            Some(c) => Some((x, None, simm(c)?.checked_add(offset)?)),
            None => Some((x, Some(y), offset)),
        }
    }

    // Blocks.

    fn blocks(&mut self, order: &[usize]) {
        let f = self.f;
        let mut preds = vec![0u32; f.blocks.len()];
        for b in &f.blocks {
            b.term.edges().for_each(|e| preds[e.to.0 as usize] += 1);
        }
        let split = |b: usize, e: &Edge| f.blocks[b].term.edge(1).is_some() && preds[e.to.0 as usize] > 1;
        // Machine blocks in order, each followed by the ones that split its edges.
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
            let count = |b: usize| f.counts.get(b).copied().flatten();
            let spot = |b: usize| f.begins.get(b).copied().flatten();
            let mut block = MBlock {
                params,
                note: note(b),
                weight: weight(b),
                count: count(b),
                spot: spot(b),
                ..MBlock::default()
            };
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
                    // Arguments may need code, which must come before the branch.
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
            debug_assert_eq!(self.c.blocks.len(), place[b] as usize);
            self.c.blocks.push(block);
            for e in data.term.edges().filter(|e| split(b, e)) {
                let (from, first) = (self.c.insts.len() as u32, self.c.lists.len() as u32);
                self.c.lists.push(MB::new(place[e.to.0 as usize] as usize));
                let args = [self.args(e), (0, 0)];
                self.push(M::Jump, &[]);
                let (insts, succs) = ((from, self.c.insts.len() as u32), (first, first + 1));
                // An edge has run at most as often as what is at its ends.
                let note = note(b).or(note(e.to.0 as usize));
                let w = match (weight(b), weight(e.to.0 as usize)) {
                    (0, y) => y,
                    (x, 0) => x,
                    (x, y) => x.min(y),
                };
                self.c.blocks.push(MBlock { insts, succs, args, edge: true, note, weight: w, ..MBlock::default() });
            }
        }
        // Predecessors, now that every edge is known.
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

    /// Before anything else in the region.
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

    /// The arguments of an edge, in registers of the parameters' classes.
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

    // Instructions.

    fn fresh(&mut self, class: RegClass) -> VReg {
        self.c.vregs += 1;
        VReg::new(self.c.vregs - 1, class)
    }

    fn push(&mut self, m: M, ops: &[Operand]) {
        self.c.insts.push(m);
        self.c.ops.extend(ops);
        self.c.ends.push(self.c.ops.len() as u32);
    }

    /// An instruction that gives a new register from others.
    fn make(&mut self, m: M, class: RegClass, from: &[VReg]) -> VReg {
        let d = self.fresh(class);
        self.c.insts.push(m);
        self.c.ops.push(made(d));
        self.c.ops.extend(from.iter().map(|&r| used(r)));
        self.c.ends.push(self.c.ops.len() as u32);
        d
    }

    /// The same, with the result in the first operand's register.
    fn change(&mut self, m: M, a: VReg, rest: &[VReg]) -> VReg {
        let d = self.fresh(RegClass::Int);
        self.c.insts.push(m);
        self.c.ops.extend([Operand::reg_reuse_def(d, 1), used(a)]);
        self.c.ops.extend(rest.iter().map(|&r| used(r)));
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

    /// The value of a constant vector.
    fn vector(&self, v: Value) -> Option<u128> {
        if let Op::Vector(i) = self.f.inst(v).op { Some(self.f.vectors[i as usize]) } else { None }
    }

    /// Whether the guest's rule for NaN needs care.
    fn exact(&self) -> bool {
        self.s.guest.nan != NanRule::First
    }

    /// Where a constant is in the pool.
    fn pool(&mut self, x: u128) -> u32 {
        // Only among the last ones, so that this takes the same time in a large region.
        let all = &mut self.c.pool;
        let from = all.len().saturating_sub(32);
        let i = all[from..].iter().position(|&y| y == x).map_or(all.len(), |i| from + i);
        if i == all.len() {
            all.push(x);
        }
        i as u32
    }

    /// The value as an immediate operand of its own width.
    fn imm(&self, v: Value) -> Option<i32> {
        let x = self.constant(v)?;
        if self.wide(v) { simm(x) } else { Some(x as i32) }
    }

    /// The value in a general-purpose register.
    fn int(&mut self, v: Value) -> VReg {
        if let Some(x) = self.constant(v) {
            return self.make(M::Const(x), RegClass::Int, &[]);
        }
        let r = self.vals[v.0 as usize];
        match r.class() {
            RegClass::Int => r,
            _ => self.make(M::FromVector(self.wide(v)), RegClass::Int, &[r]),
        }
    }

    /// The value in a vector register.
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
        if self.constant(v).is_none() && r.class() == RegClass::Float {
            return r;
        }
        let r = self.int(v);
        self.make(M::ToVector(self.wide(v)), RegClass::Float, &[r])
    }

    /// Whether [`Self::float`] gives a register whose second word is zero, if the value has only one.
    fn clear(&self, v: Value) -> bool {
        let r = self.vals[v.0 as usize];
        self.constant(v).is_some() || r.class() == RegClass::Int || self.c.clean[v.0 as usize]
    }

    /// Whether [`Self::float`] gives a register with only zeros above the value.
    fn alone(&self, v: Value) -> bool {
        let r = self.vals[v.0 as usize];
        self.constant(v).is_some() || r.class() == RegClass::Int || self.c.zero[v.0 as usize]
    }

    /// The value in a general-purpose register whose upper half is zero if the value is narrower.
    fn whole(&mut self, v: Value) -> VReg {
        let r = self.int(v);
        if self.ty(v) != Type::I32 || r != self.vals[v.0 as usize] || self.c.clean[v.0 as usize] {
            return r;
        }
        self.make(M::ZExt32, RegClass::Int, &[r])
    }

    /// The operands of an exit: its pcs, then the registers it lists, all without the constants. `emit` reads them back in
    /// this order. To look for the next region, code needs the pc in a register. That one comes first because the fast
    /// allocator may otherwise have given all registers to the others.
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
                ops.push(Operand::any_use(self.vals[v.0 as usize]));
            }
        }
    }

    fn cond(&mut self, v: Value) -> (Cond, [VReg; 2]) {
        let none = VReg::invalid();
        if let (Op::Cmp(op, x, y), true) = (self.f.inst(v).op, self.lazy(v)) {
            return self.compare(op, x, y);
        }
        let r = self.int(v);
        (Cond { test: Test::Imm(false, 0), cc: Cc::NE, ordered: false }, [r, none])
    }

    /// Whether the comparison is only computed where it is used.
    fn lazy(&self, v: Value) -> bool {
        let u = self.uses[v.0 as usize];
        u.all == u.cond
    }

    fn compare(&mut self, op: Cmp, x: Value, y: Value) -> (Cond, [VReg; 2]) {
        let wide = self.wide(x);
        // The unsigned conditions are also those of a floating-point comparison, where NaN counts as less.
        let (cc, swapped) = match op {
            Cmp::Eq | Cmp::FEq => (Cc::E, Cc::E),
            Cmp::Ne => (Cc::NE, Cc::NE),
            Cmp::SLt => (Cc::L, Cc::G),
            Cmp::SLe => (Cc::LE, Cc::GE),
            Cmp::ULt | Cmp::FLt => (Cc::B, Cc::A),
            Cmp::ULe | Cmp::FLe => (Cc::BE, Cc::AE),
            Cmp::FUn => (Cc::P, Cc::P),
        };
        if let Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn = op {
            let (x, y) = (self.float(x), self.float(y));
            return (Cond { test: Test::Float(wide), cc: swapped, ordered: op == Cmp::FEq }, [y, x]);
        }
        let none = VReg::invalid();
        if let Some(i) = self.imm(y) {
            let r = self.int(x);
            (Cond { test: Test::Imm(wide, i), cc, ordered: false }, [r, none])
        } else if let Some(i) = self.imm(x) {
            let r = self.int(y);
            (Cond { test: Test::Imm(wide, i), cc: swapped, ordered: false }, [r, none])
        } else {
            (Cond { test: Test::Regs(wide), cc, ordered: false }, [self.int(x), self.int(y)])
        }
    }

    fn inst(&mut self, v: Value) {
        let f = self.f;
        let i = f.inst(v);
        if i.op.is_pure() && self.uses[v.0 as usize].all == 0 {
            return;
        }
        if self.c.extended[v.0 as usize] || i.ty.is_some_and(|t| t != Type::I1) && self.folded(v) {
            return;
        }
        // The same for what is above a value in a vector register.
        self.c.zero[v.0 as usize] = match i.op {
            Op::Bin(op, x, _) if is_float(op) => self.alone(self.unwrap_f32(x)),
            Op::Bin(Bin::And, x, y) if self.float_bit_op(v, x, y) => true,
            Op::Bin(Bin::Or | Bin::Xor, x, y) if self.float_bit_op(v, x, y) => {
                let a = if self.constant(x).is_some() { y } else { x };
                self.alone(a)
            }
            Op::Fma { b, .. } => self.ty(b) == i.ty.unwrap() && self.alone(self.unwrap_f32(b)),
            Op::Un(_, x) | Op::Cast(Cast::FWiden, x) => self.alone(x),
            Op::Cast(Cast::FToF, x) => i.ty == Some(Type::I64) && self.alone(x),
            Op::Select(_, x, y) => self.alone(x) && self.alone(y),
            Op::Load { .. } | Op::Get(_) | Op::Cast(Cast::SToF, _) => true,
            _ => false,
        };
        // Every 32-bit instruction clears the upper half, but for one cast, and vector instructions that take the rest of
        // the register from their first operand.
        self.c.clean[v.0 as usize] = match i.op {
            Op::Bin(op, x, _) if is_float(op) => self.clear(self.unwrap_f32(x)),
            Op::Bin(Bin::Or | Bin::Xor, x, y) if self.float_bit_op(v, x, y) => {
                let a = if self.constant(x).is_some() { y } else { x };
                self.clear(a)
            }
            Op::Fma { b, .. } => self.ty(b) == i.ty.unwrap() && self.clear(self.unwrap_f32(b)),
            Op::Un(Un::FSqrt | Un::FNearest | Un::FFloor | Un::FCeil | Un::FTrunc, x) => self.clear(x),
            Op::Cast(Cast::FToF, _) | Op::Call { .. } | Op::Compute { .. } | Op::Extract(..) => false,
            _ => true,
        };
        let r = match i.op {
            Op::Param => unreachable!(),
            Op::Const(_) | Op::Assumed(_) => return,
            Op::Bin(op, x, y) if is_float(op) => {
                let (x, y) = (self.unwrap_f32(x), self.unwrap_f32(y));
                let op = match op {
                    Bin::FAdd => Fp::Add,
                    Bin::FSub => Fp::Sub,
                    Bin::FMul => Fp::Mul,
                    _ => Fp::Div,
                };
                self.arithmetic(M::F(op, self.wide(x), false), &[x, y])
            }
            Op::Bin(op, x, y) if i.ty == Some(Type::V128) => self.bits(op, x, y),
            Op::VBin(op, l, x, y) => self.vbin(op, l, x, y),
            Op::VUn(op, l, x) => self.vun(op, l, x),
            Op::VShift(op, l, x, n) => self.vshift(op, l, x, n),
            Op::VFma { lane, sub, a, b, c } => self.fma([sub, true, lane == Lane::L64], &i.op, [a, b, c]),
            Op::Vector(_) => return,
            Op::Splat(l, x) => {
                let r = self.lane(l, x);
                self.make(M::V1(v::SPLAT[l as usize]), RegClass::Float, &[r])
            }
            Op::Extract(l, n, x) => {
                let r = self.float(x);
                match l {
                    Lane::L32 if self.floats(v) => self.make(M::V1Imm(v::PICK_WORDS, n * 0x55), RegClass::Float, &[r]),
                    Lane::L64 if self.floats(v) => {
                        self.make(M::V1Imm(v::PICK_WORDS, [0x44, 0xee][n as usize]), RegClass::Float, &[r])
                    }
                    _ => self.make(M::VExtract(l, n), RegClass::Int, &[r]),
                }
            }
            Op::Insert(l, n, x, y) => {
                let a = self.float(x);
                let from = self.vals[y.0 as usize];
                if self.constant(y).is_some() || from.class() == RegClass::Int || l.bits() < 32 {
                    let b = self.int(y);
                    self.make(M::VInsert(l, n), RegClass::Float, &[a, b])
                } else {
                    let m = match (l, n) {
                        (Lane::L32, _) => M::VImm(v::INSERT_FLOAT, n << 4),
                        (_, 0) => M::VImm(v::BLEND32, 3),
                        _ => M::V(v::ZIP_LOW[3]),
                    };
                    self.make(m, RegClass::Float, &[a, from])
                }
            }
            Op::Shuffle(from, x, y) => self.shuffle(f.vectors[from as usize].to_le_bytes(), x, y),
            Op::Lookup(x, y) => {
                // Numbers from 16 on get their highest bit, which makes the instruction give 0.
                let (table, at) = (self.float(x), self.float(y));
                let more = self.pool(bytes(0x70));
                let at = self.make(M::VPool(v::ADD_SAT_U8, more), RegClass::Float, &[at]);
                self.make(M::V(v::PICK_BYTES), RegClass::Float, &[table, at])
            }
            Op::Fence => return self.push(M::Fence, &[]),
            Op::Fma { sub, a, b, c } => {
                if self.ty(a) == i.ty.unwrap() {
                    let [a, b, c] = [a, b, c].map(|x| self.unwrap_f32(x));
                    let r = self.fma([sub, false, i.ty == Some(Type::I64)], &i.op, [a, b, c]);
                    self.vals[v.0 as usize] = r;
                    return;
                }
                // Of several NaNs the processor takes the first in this form's order, which begins with the second operand.
                let from = [b, a, c].map(|x| used(self.float(x)));
                let d = self.fresh(RegClass::Float);
                self.push(M::FmaSingle { sub }, &[made(d), from[0], from[1], from[2]]);
                d
            }
            Op::Bin(op, x, y) => self.bin(v, op, x, y),
            Op::Un(op, x) => self.un(op, x),
            Op::Cast(op, x) => match self.cast(op, x, i.ty.unwrap()) {
                Ok(r) => r,
                Err(r) => {
                    self.c.clean[v.0 as usize] = false;
                    r
                }
            },
            Op::Cmp(..) if self.lazy(v) => return,
            Op::Cmp(op, x, y) => {
                let (cond, regs) = self.compare(op, x, y);
                self.make(M::Set(cond), RegClass::Int, &regs[..cond.regs()])
            }
            Op::Select(c, x, y) if self.selects_vectors(v, x, y) => {
                let regs = [self.float(x), self.float(y)];
                if let (Op::Cmp(op @ (Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn), a, b), true) =
                    (f.inst(c).op, self.lazy(c))
                    && i.ty == f.inst(a).ty
                {
                    let (a, b) = (self.float(a), self.float(b));
                    let compare = M::VImm(v::compare_one(self.wide(x)), condition(op));
                    let mask = self.make(compare, RegClass::Float, &[a, b]);
                    self.make(M::VBlend, RegClass::Float, &[regs[1], regs[0], mask])
                } else {
                    let (cond, from) = self.cond(c);
                    let d = self.fresh(RegClass::Float);
                    let mut ops = vec![Operand::reg_reuse_def(d, 1), used(regs[0]), kept(regs[1])];
                    ops.extend(from[..cond.regs()].iter().map(|&r| used(r)));
                    self.push(M::SelectVector(cond), &ops);
                    d
                }
            }
            Op::Select(c, x, y) => {
                let (x, y) = (self.int(x), self.int(y));
                let (cond, regs) = self.cond(c);
                let rest = [y, regs[0], regs[1]];
                self.change(M::Select(cond, i.ty == Some(Type::I64)), x, &rest[..1 + cond.regs()])
            }
            Op::Get(reg) => {
                let float = self.floats(v);
                self.make(M::Get { reg, float }, class(float), &[])
            }
            Op::Load { acc, base, offset, known, exit } => {
                let ty = i.ty.unwrap();
                let mut ops = vec![];
                let to = self.target(acc, base, (offset, known), false, &mut ops);
                let plain = u32::from(acc.bytes) * 8 == ty.bits() && !plan(self.s, &to, None, true).swap;
                let float = plain && self.floats(v);
                let plan = plan(self.s, &to, None, float);
                self.memory(acc, &plan, &mut ops);
                if plan.exit {
                    self.exit(exit, &mut ops, false);
                }
                let d = self.fresh(class(float));
                ops.insert(0, made(d));
                self.push(M::Load { to, ty, float, exit }, &ops);
                if !float && self.floats(v) {
                    // Now, once, and not at every use.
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
                let plan = plan(self.s, &to, Some(false), false);
                let order = M::Order { bytes: acc.bytes, swap: plan.swap, halves: plan.halves };
                let [old, new] = [old, new].map(|x| {
                    let r = self.int(x);
                    if plan.swap || plan.halves { self.change(order, r, &[]) } else { r }
                });
                ops.extend([Operand::reg_fixed_use(old, int(RAX)), used(new)]);
                self.memory(acc, &plan, &mut ops);
                self.exit(exit, &mut ops, false);
                let d = self.fresh(RegClass::Int);
                ops.insert(0, Operand::reg_fixed_def(d, int(RAX)));
                self.push(M::Cas { to, exit }, &ops);
                self.change(order, d, &[])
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
                    ops.insert(0, Operand::reg_fixed_def(d, int(RAX)));
                }
                self.push(M::Call { helper: helper.0, n, ret: i.ty.is_some(), exit }, &ops);
                d
            }
            Op::Compute { helper, args, n } => {
                let mut ops = self.arguments(&f.args[args as usize..][..n as usize]);
                let d = self.fresh(RegClass::Int);
                ops.insert(0, Operand::reg_fixed_def(d, int(RAX)));
                self.push(M::Compute(helper.0), &ops);
                d
            }
        };
        self.vals[v.0 as usize] = r;
    }

    /// The operands for a helper's arguments. A value may be there twice; the register allocator copies it.
    fn arguments(&mut self, args: &[Value]) -> Vec<Operand> {
        assert!(args.len() <= ARGS.len(), "a helper takes at most four arguments");
        args.iter().zip(ARGS).map(|(&a, to)| Operand::reg_fixed_use(self.whole(a), int(to))).collect()
    }

    /// Whether a value that could be made in either kind of register is better off in a vector register.
    fn floats(&self, v: Value) -> bool {
        let u = self.uses[v.0 as usize];
        self.ty(v) == Type::V128 || u.float > u.int
    }

    /// Whether a scalar bitwise op with a constant is better kept in a vector register (e.g., float sign manipulation).
    fn float_bit_op(&self, v: Value, x: Value, y: Value) -> bool {
        if !matches!(self.ty(x), Type::I32 | Type::I64) || !self.floats(v) {
            return false;
        }
        let non_const = match (self.constant(x), self.constant(y)) {
            (Some(_), None) => y,
            (None, Some(_)) => x,
            _ => return false,
        };
        self.vals[non_const.0 as usize].class() == RegClass::Float
    }

    /// The same for one of two values.
    fn selects_vectors(&self, v: Value, x: Value, y: Value) -> bool {
        let here = |x: Value| self.vals[x.0 as usize].class() == RegClass::Float && self.constant(x).is_none();
        let n = [x, y].into_iter().filter(|&x| here(x)).count();
        let u = self.uses[v.0 as usize];
        self.ty(v) == Type::V128 || n > 0 && u.float > u.int || n == 2 && u.float == u.int
    }

    /// Where an access goes. Adds the address to the operands unless it is constant.
    fn target(
        &mut self,
        acc: Access,
        base: Value,
        (offset, known): (i32, Known),
        cas: bool,
        ops: &mut Vec<Operand>,
    ) -> Target {
        if let (Some((x, y, offset)), true) = (self.sum(acc, base, offset), self.folded(base)) {
            ops.push(used(self.int(x)));
            let index = y.map(|y| {
                let (y, n) = self.shifted(y).filter(|_| self.folded(y)).unwrap_or((y, 0));
                ops.push(used(self.int(y)));
                n
            });
            return Target { acc, offset, known, fixed: None, cas, index };
        }
        let to = self.to(acc, base, (offset, known), cas);
        if to.fixed.is_none() {
            let space = &self.s.guest.spaces[acc.space.0 as usize];
            let whole = space.margin
                || space.guarded && space.addr == Type::I32
                || acc.space.0 == 0
                    && space.addr == Type::I32
                    && (self.s.quick.low.is_some() || bias(self.s).is_some());
            ops.push(used(if whole { self.whole(base) } else { self.int(base) }));
        }
        to
    }

    fn access_target(
        s: &Own,
        f: &Function,
        acc: Access,
        base: Value,
        (offset, known): (i32, Known),
        cas: bool,
    ) -> Target {
        let addr = f.constant(base).map(|x| x.wrapping_add(offset as u64));
        let align = if cas { acc.bytes } else { s.guest.spaces[acc.space.0 as usize].align(acc.bytes) };
        let fixed = addr.and_then(|x| fixed(s, acc.space, x, align));
        Target { acc, offset, known, fixed, cas, index: None }
    }

    fn to(&self, acc: Access, base: Value, at: (i32, Known), cas: bool) -> Target {
        Self::access_target(self.s, self.f, acc, base, at, cas)
    }

    /// The operands after the address and the value that an access needs.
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
        let shape = plan(self.s, &to, Some(true), false);
        // A constant is turned into what host memory will have.
        let constant = self.constant(value).and_then(|x| {
            let x = host_order(x, acc.bytes, &shape);
            if acc.bytes == 8 { simm(x) } else { Some(x as i32) }
        });
        let stored = if let Some(x) = constant {
            Stored::Const(x)
        } else if self.ty(value) == Type::V128 {
            ops.push(used(self.float(value)));
            Stored::Float
        } else {
            let vector = self.constant(value).is_none() && self.vals[value.0 as usize].class() == RegClass::Float;
            if vector && acc.bytes >= 4 && !shape.swap {
                ops.push(used(self.vals[value.0 as usize]));
                Stored::Float
            } else {
                ops.push(used(self.int(value)));
                Stored::Int
            }
        };
        let plan = plan(self.s, &to, Some(constant.is_some()), matches!(stored, Stored::Float));
        self.memory(acc, &plan, &mut ops);
        if plan.exit {
            self.exit(exit, &mut ops, false);
        }
        self.push(M::Store { to, value: stored, exit }, &ops);
    }

    fn bin(&mut self, v: Value, op: Bin, x: Value, y: Value) -> VReg {
        let wide = self.wide(x);
        // Constants to the right.
        let (x, y) = match op {
            Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor if self.constant(x).is_some() => (y, x),
            _ => (x, y),
        };
        let bits = self.ty(x).bits();
        match op {
            Bin::Add => {
                let a = self.int(x);
                match self.imm(y) {
                    Some(i) => self.make(M::AddImm(wide, i), RegClass::Int, &[a]),
                    None if self.shifted(y).is_some() && self.folded(y) => {
                        let (y, n) = self.shifted(y).unwrap();
                        let b = self.int(y);
                        self.make(M::AddShifted(wide, n), RegClass::Int, &[a, b])
                    }
                    None => {
                        let b = self.int(y);
                        self.make(M::Add(wide), RegClass::Int, &[a, b])
                    }
                }
            }
            Bin::Sub if self.constant(x) == Some(0) => {
                let b = self.int(y);
                self.change(M::Neg(wide), b, &[])
            }
            Bin::Sub => {
                let a = self.int(x);
                match self.imm(y).and_then(i32::checked_neg) {
                    Some(i) => self.make(M::AddImm(wide, i), RegClass::Int, &[a]),
                    None => {
                        let b = self.int(y);
                        self.change(M::Alu(Alu::Sub, wide), a, &[b])
                    }
                }
            }
            Bin::And | Bin::Or | Bin::Xor => {
                if let Some(c) = self.constant(y)
                    && self.float_bit_op(v, x, y)
                {
                    let a = self.float(x);
                    let mask = self.pool(u128::from(c));
                    let vop = match op {
                        Bin::And => v::AND,
                        Bin::Or => v::OR,
                        _ => v::XOR,
                    };
                    return self.make(M::VPool(vop, mask), RegClass::Float, &[a]);
                }
                let alu = match op {
                    Bin::And => Alu::And,
                    Bin::Or => Alu::Or,
                    _ => Alu::Xor,
                };
                let a = self.int(x);
                match (self.constant(y), self.imm(y)) {
                    // The upper half becomes zero either way.
                    (Some(c), _) if op == Bin::And && c >> 32 == 0 => {
                        if wide && c == 0xffff_ffff {
                            self.make(M::ZExt32, RegClass::Int, &[a])
                        } else {
                            self.change(M::AluImm(alu, false, c as i32), a, &[])
                        }
                    }
                    (_, Some(i)) => self.change(M::AluImm(alu, wide, i), a, &[]),
                    _ => {
                        let b = self.int(y);
                        self.change(M::Alu(alu, wide), a, &[b])
                    }
                }
            }
            Bin::Mul => {
                let a = self.int(x);
                match self.imm(y) {
                    Some(i) => self.make(M::MulImm(wide, i), RegClass::Int, &[a]),
                    None => {
                        let b = self.int(y);
                        self.change(M::Mul(wide), a, &[b])
                    }
                }
            }
            Bin::MulHiU => {
                let (a, b) = (self.int(x), self.int(y));
                let d = self.fresh(RegClass::Int);
                self.push(M::MulHiU(wide), &[made(d), Operand::reg_fixed_use(a, int(RDX)), used(b)]);
                d
            }
            Bin::MulHiS => {
                let (a, b) = (self.int(x), self.int(y));
                let d = self.fresh(RegClass::Int);
                let ops = [Operand::reg_fixed_def(d, int(RDX)), Operand::reg_fixed_use(a, int(RAX)), used(b)];
                self.push(M::MulHiS(wide), &ops);
                d
            }
            Bin::DivS | Bin::DivU | Bin::RemS | Bin::RemU => {
                let (signed, rem) = (matches!(op, Bin::DivS | Bin::RemS), matches!(op, Bin::RemS | Bin::RemU));
                let (mut a, b) = (self.int(x), self.int(y));
                if a == b {
                    // The two must be in different registers.
                    a = self.make(M::AddImm(true, 0), RegClass::Int, &[a]);
                }
                let d = self.fresh(RegClass::Int);
                let ops = [
                    Operand::reg_fixed_def(d, int(if rem { RDX } else { RAX })),
                    Operand::reg_fixed_use(a, int(RAX)),
                    // Late, so that it is not in a register that changes.
                    Operand::new(b, OperandConstraint::Reg, OperandKind::Use, OperandPos::Late),
                ];
                self.push(M::Div { signed, rem, wide }, &ops);
                d
            }
            Bin::Shl | Bin::ShrS | Bin::ShrU | Bin::Rotr => {
                let shift = match op {
                    Bin::Shl => Shift::Shl,
                    Bin::ShrS => Shift::Sar,
                    Bin::ShrU => Shift::Shr,
                    _ => Shift::Ror,
                };
                let a = self.int(x);
                if let Some(n) = self.constant(y) {
                    let n = (n % u64::from(bits)) as u8;
                    return self.change(M::ShiftImm(shift, wide, n), a, &[]);
                }
                let n = self.int(y);
                if op != Bin::Rotr {
                    return self.make(M::Shift(shift, wide), RegClass::Int, &[a, n]);
                }
                let d = self.fresh(RegClass::Int);
                let ops = [Operand::reg_reuse_def(d, 1), used(a), Operand::reg_fixed_use(n, int(RCX))];
                self.push(M::Rotr(wide), &ops);
                d
            }
            Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv => unreachable!(),
        }
    }

    fn un(&mut self, op: Un, x: Value) -> VReg {
        let wide = self.wide(x);
        let m = match op {
            Un::Clz => M::Clz(wide),
            Un::SExt8 => M::SExt { bytes: 1, wide },
            Un::SExt16 => M::SExt { bytes: 2, wide },
            Un::FSqrt => return self.arithmetic(M::FSqrt(wide, false), &[x]),
            Un::FNearest => M::FRound(0, wide),
            Un::FFloor => M::FRound(1, wide),
            Un::FCeil => M::FRound(2, wide),
            Un::FTrunc => M::FRound(3, wide),
        };
        if let Un::Clz | Un::SExt8 | Un::SExt16 = op {
            let a = self.int(x);
            self.make(m, RegClass::Int, &[a])
        } else {
            let a = self.float(x);
            self.make(m, RegClass::Float, &[a])
        }
    }

    // Floating point and vectors.

    /// An instruction whose result may be NaN. If the guest's rule needs care, it is corrected later, from the operands.
    fn arithmetic(&mut self, m: M, from: &[Value]) -> VReg {
        let use_ = if self.exact() { kept } else { used };
        let from: Vec<Operand> = from.iter().map(|&x| use_(self.float(x))).collect();
        let d = self.fresh(RegClass::Float);
        self.push(m, &[&[made(d)][..], &from].concat());
        d
    }

    fn fma(&mut self, [sub, packed, double]: [bool; 3], op: &Op, [a, b, c]: [Value; 3]) -> VReg {
        let (neg, less) = (self.opposite(op, a), self.opposite(op, c));
        let (neg, less) = (neg.filter(|_| self.folded(a)), less.filter(|_| self.folded(c)));
        let m = M::Fma { sub: sub != less.is_some(), neg: neg.is_some(), less: less.is_some(), packed, double };
        // Of several NaNs the processor takes the first in this form's order, which begins with the second operand.
        let from = [b, neg.unwrap_or(a), less.unwrap_or(c)];
        if self.exact() {
            return self.arithmetic(m, &from);
        }
        let from = from.map(|x| used(self.float(x)));
        let d = self.fresh(RegClass::Float);
        self.push(m, &[Operand::reg_reuse_def(d, 1), from[0], from[1], from[2]]);
        d
    }

    /// `x op y` on vectors. The second operand can come from the pool.
    fn two(&mut self, op: V, x: Value, y: Value) -> VReg {
        let a = self.float(x);
        match self.vector(y).filter(|&y| y != 0 && y != u128::MAX) {
            Some(y) => self.two_pool(op, a, y),
            None => {
                let b = self.float(y);
                self.make(M::V(op), RegClass::Float, &[a, b])
            }
        }
    }

    fn two_pool(&mut self, op: V, a: VReg, y: u128) -> VReg {
        let i = self.pool(y);
        self.make(M::VPool(op, i), RegClass::Float, &[a])
    }

    /// A value on its way into a lane, at the lowest place of a vector register.
    fn lane(&mut self, l: Lane, x: Value) -> VReg {
        if l.bits() >= 32 {
            return self.float(x);
        }
        let r = self.int(x);
        self.make(M::ToVector(false), RegClass::Float, &[r])
    }

    fn bits(&mut self, op: Bin, x: Value, y: Value) -> VReg {
        let (x, y) = if self.vector(x).is_some() { (y, x) } else { (x, y) };
        let v = match op {
            Bin::And => {
                for (x, y) in [(x, y), (y, x)] {
                    if let Some(not) = self.inverted(y).filter(|_| self.folded(y)) {
                        return self.two(v::AND_NOT, not, x);
                    }
                }
                v::AND
            }
            Bin::Or => v::OR,
            _ => v::XOR,
        };
        self.two(v, x, y)
    }

    fn vbin(&mut self, op: VBin, l: Lane, x: Value, y: Value) -> VReg {
        let (i, double) = (l as usize, l == Lane::L64);
        let float = match op {
            VBin::FAdd => Some(Fp::Add),
            VBin::FSub => Some(Fp::Sub),
            VBin::FMul => Some(Fp::Mul),
            VBin::FDiv => Some(Fp::Div),
            _ => None,
        };
        if let Some(op) = float {
            return self.arithmetic(M::F(op, double, true), &[x, y]);
        }
        if let VBin::FEq | VBin::FLt | VBin::FLe | VBin::FUn = op {
            let how = condition(match op {
                VBin::FEq => Cmp::FEq,
                VBin::FLt => Cmp::FLt,
                VBin::FLe => Cmp::FLe,
                _ => Cmp::FUn,
            });
            let (a, b) = (self.float(x), self.float(y));
            return self.make(M::VImm(v::float(v::FCMP, double), how), RegClass::Float, &[a, b]);
        }
        let (op, swaps) = match op {
            VBin::Add => (v::ADD[i], true),
            VBin::Sub => (v::SUB[i], false),
            VBin::Mul => (if l == Lane::L16 { v::MUL16 } else { v::MUL32 }, true),
            VBin::MulLowS => (v::MUL_LOW_S, true),
            VBin::MulLowU => (v::MUL_LOW_U, true),
            VBin::MinS => (v::MIN_S[i], true),
            VBin::MinU => (v::MIN_U[i], true),
            VBin::MaxS => (v::MAX_S[i], true),
            VBin::MaxU => (v::MAX_U[i], true),
            VBin::Eq => (v::EQ[i], true),
            VBin::GtS => (v::GT[i], false),
            VBin::Shl => (v::SHL_BY[usize::from(double)], false),
            VBin::ShrU => (v::SHR_BY[usize::from(double)], false),
            VBin::FMin => (v::float(v::FMIN, double), false),
            _ => (v::float(v::FMAX, double), false),
        };
        let (x, y) = if swaps && self.vector(x).is_some() { (y, x) } else { (x, y) };
        self.two(op, x, y)
    }

    fn vun(&mut self, op: VUn, l: Lane, x: Value) -> VReg {
        let (i, double) = (l as usize, l == Lane::L64);
        if op == VUn::FSqrt {
            return self.arithmetic(M::FSqrt(double, true), &[x]);
        }
        let a = self.float(x);
        let round = |mode: u8| M::V1Imm(v::ROUND[usize::from(double)], 8 | mode);
        let m = match op {
            VUn::Abs => M::V1(v::ABS[i]),
            VUn::WidenS => M::V1(v::WIDEN_S[i]),
            VUn::WidenU => M::V1(v::WIDEN_U[i]),
            VUn::FNearest => round(0),
            VUn::FFloor => round(1),
            VUn::FCeil => round(2),
            VUn::FTrunc => round(3),
            VUn::SToF => M::V1(v::FROM_INT),
            VUn::FToS => {
                // The most negative number for everything that does not fit. If it was too large, all bits change once more.
                let r = self.make(M::V1(v::TO_INT), RegClass::Float, &[a]);
                let end = self.pool(lanes(l, 0x4f00_0000));
                let end = self.make(M::VConst(end), RegClass::Float, &[]);
                let large = self.make(M::VImm(v::float(v::FCMP, false), 0x1d), RegClass::Float, &[a, end]);
                let r = self.make(M::V(v::XOR), RegClass::Float, &[r, large]);
                let nan = M::VImm(v::float(v::FCMP, false), condition(Cmp::FUn));
                let nan = self.make(nan, RegClass::Float, &[a, a]);
                return self.make(M::V(v::AND_NOT), RegClass::Float, &[nan, r]);
            }
            VUn::FSqrt => unreachable!(),
        };
        self.make(m, RegClass::Float, &[a])
    }

    fn vshift(&mut self, op: VShift, l: Lane, x: Value, n: u8) -> VReg {
        let a = self.float(x);
        let signed = op == VShift::ShrS;
        let shift = match op {
            VShift::Shl => VShiftOp::Shl,
            VShift::ShrS if matches!(l, Lane::L16 | Lane::L32) => VShiftOp::Sar,
            _ => VShiftOp::Shr,
        };
        // There is no such shift for bytes, so it takes the wider one and what is left of each byte.
        let mut r = self.make(M::VShift(shift, l.bits().max(16), n), RegClass::Float, &[a]);
        if l == Lane::L8 {
            let left = if op == VShift::Shl { 0xff << n } else { 0xff >> n };
            r = self.two_pool(v::AND, r, bytes(left));
        }
        if signed && shift == VShiftOp::Shr {
            // Where the sign is now. This copies it to all bits above.
            let sign = lanes(l, 1 << (l.bits() - 1) >> n);
            r = self.two_pool(v::XOR, r, sign);
            r = self.two_pool(v::SUB[l as usize], r, sign);
        }
        r
    }

    fn shuffle(&mut self, from: [u8; 16], x: Value, y: Value) -> VReg {
        let from = if x == y { from.map(|i| if i < 32 { i % 16 } else { i }) } else { from };
        let (swap, how) = shuffle::plan(from);
        let (x, y, from) = if swap { (y, x, from.map(|i| if i < 32 { i ^ 16 } else { i })) } else { (x, y, from) };
        if how == How::Zero {
            return self.make(M::FZero, RegClass::Float, &[]);
        }
        let a = self.float(x);
        let part = |start: u8| u128::from_le_bytes(from.map(|i| if i & !15 == start { i % 16 } else { 128 }));
        let m = match how {
            How::Zero => unreachable!(),
            How::Same => return a,
            How::One(op) => M::V1(op),
            How::OneImm(op, n) => M::V1Imm(op, n),
            How::Move(op, n) => M::VShift(op, 128, n),
            How::Low32 => M::VLow32,
            How::Bytes => return self.two_pool(v::PICK_BYTES, a, part(0)),
            How::Two(op) => {
                let b = self.float(y);
                return self.make(M::V(op), RegClass::Float, &[a, b]);
            }
            How::TwoImm(op, n) => {
                let b = self.float(y);
                return self.make(M::VImm(op, n), RegClass::Float, &[a, b]);
            }
            How::Back(op, n) => {
                let b = self.float(y);
                return self.make(M::VImm(op, n), RegClass::Float, &[b, a]);
            }
            How::Any => {
                let b = self.float(y);
                let a = self.two_pool(v::PICK_BYTES, a, part(0));
                let b = self.two_pool(v::PICK_BYTES, b, part(16));
                return self.make(M::V(v::OR), RegClass::Float, &[a, b]);
            }
        };
        self.make(m, RegClass::Float, &[a])
    }

    /// `Err` if the upper half of the result may not be zero.
    fn cast(&mut self, op: Cast, x: Value, to: Type) -> Result<VReg, VReg> {
        let (from, wide) = (self.ty(x), to == Type::I64);
        Ok(match op {
            Cast::ZExt if to == Type::V128 => {
                let (a, alone) = (self.float(x), self.alone(x));
                match from {
                    _ if alone => a,
                    Type::I32 => self.make(M::VLow32, RegClass::Float, &[a]),
                    _ => self.make(M::V1(v::LOW_HALF), RegClass::Float, &[a]),
                }
            }
            Cast::Trunc if from == Type::V128 => return Err(self.float(x)),
            Cast::ZExt => self.whole(x),
            Cast::SExt if from == Type::I1 => {
                let a = self.int(x);
                self.change(M::Neg(wide), a, &[])
            }
            Cast::SExt => {
                let a = self.int(x);
                self.make(M::SExt { bytes: 4, wide }, RegClass::Int, &[a])
            }
            Cast::Trunc if to == Type::I1 => {
                let a = self.int(x);
                self.change(M::AluImm(Alu::And, false, 1), a, &[])
            }
            Cast::Trunc => return Err(self.int(x)),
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
        })
    }
}

/// The byte that chooses a floating-point comparison.
fn condition(op: Cmp) -> u8 {
    match op {
        Cmp::FEq => 0,
        Cmp::FLt => 0x11,
        Cmp::FLe => 0x12,
        _ => 3,
    }
}

fn class(float: bool) -> RegClass {
    if float { RegClass::Float } else { RegClass::Int }
}

impl Cond {
    /// How many operands it has.
    pub fn regs(&self) -> usize {
        match self.test {
            Test::Imm(..) => 1,
            _ => 2,
        }
    }
}
