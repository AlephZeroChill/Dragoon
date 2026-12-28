//! The data structures. Indices instead of pointers, fixed-size instructions, everything owned by one [`Function`].

use crate::guest::{Guest, HelperId, Reg, SpaceId};

/// The type of a value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Type {
    /// A condition, 0 or 1.
    I1,
    /// A 32-bit integer.
    I32,
    /// A 64-bit integer.
    I64,
    /// 128 bits: a vector of [`Lane`]s. Which ones is up to each operation.
    V128,
}

impl Type {
    /// Width in bits.
    pub fn bits(self) -> u32 {
        match self {
            Type::I1 => 1,
            Type::I32 => 32,
            Type::I64 => 64,
            Type::V128 => 128,
        }
    }

    /// `x` cut to this type's width. Of a vector, this is the lower half.
    pub fn cut(self, x: u64) -> u64 {
        x & (u64::MAX >> 64u32.saturating_sub(self.bits()))
    }

    /// `x`, a value of this type, sign-extended to 64 bits.
    pub fn signed(self, x: u64) -> i64 {
        let s = 64u32.saturating_sub(self.bits());
        ((x << s) as i64) >> s
    }
}

/// How an operation divides a vector. Lane 0 has the lowest bits, and is first in memory for a little-endian access.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum Lane {
    /// 16 lanes of 8 bits.
    L8,
    /// 8 lanes of 16 bits.
    L16,
    /// 4 lanes of 32 bits.
    L32,
    /// 2 lanes of 64 bits.
    L64,
}

impl Lane {
    /// All of them.
    pub const ALL: [Self; 4] = [Self::L8, Self::L16, Self::L32, Self::L64];

    /// Width in bits.
    pub fn bits(self) -> u32 {
        8 << self as u32
    }

    /// How many there are.
    pub fn count(self) -> u32 {
        128 / self.bits()
    }

    /// The type of a value that comes from one or goes into one. Smaller ones are zero-extended.
    pub fn ty(self) -> Type {
        if self == Lane::L64 { Type::I64 } else { Type::I32 }
    }
}

/// A value: the index of the instruction that defines it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Value(pub u32);

/// A block. Block 0 is the region's entry and has no predecessors.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Block(pub u32);

/// An exit table entry, by its index in [`Function::snaps`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Snap(pub u32);

/// Two-operand arithmetic. No operation has undefined results.
///
/// Floating-point values are IEEE 754 bit patterns: single precision in an `i32`, double in an `i64`. How results are
/// rounded, and whether tiny ones become zero, is what the emulator has told the processor. That must not change while a
/// region runs. Which NaN a result is follows the guest's [`NanRule`](crate::guest::NanRule).
///
/// The only ones for vectors are `And`, `Or` and `Xor`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum Bin {
    Add,
    Sub,
    Mul,
    /// High half of the signed product.
    MulHiS,
    /// High half of the unsigned product.
    MulHiU,
    /// Signed quotient; 0 for a zero divisor, the dividend for the most negative number over -1.
    DivS,
    /// Unsigned quotient; 0 for a zero divisor.
    DivU,
    /// Signed remainder; the dividend for a zero divisor, 0 for the most negative number over -1.
    RemS,
    /// Unsigned remainder; the dividend for a zero divisor.
    RemU,
    And,
    Or,
    Xor,
    /// Shifts and rotates take their amount modulo the width.
    Shl,
    ShrS,
    ShrU,
    Rotr,
    FAdd,
    FSub,
    FMul,
    FDiv,
}

/// One-operand operations that keep the type.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum Un {
    /// Leading zeros; the width for zero.
    Clz,
    /// Sign-extends the low byte.
    SExt8,
    /// Sign-extends the low 16 bits.
    SExt16,
    FSqrt,
    /// Rounds to a whole number: to nearest with ties to even, towards zero, up or down. These four are always the same.
    FNearest,
    FTrunc,
    FCeil,
    FFloor,
}

/// Conversions between types. For vectors there are only `ZExt`, from a type of 32 or 64 bits, and `Trunc`, to one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum Cast {
    ZExt,
    SExt,
    Trunc,
    /// Between single and double precision.
    FToF,
    /// Single to double precision, for guests that keep single numbers in double registers. Every bit survives, even those
    /// of a NaN that is not quiet.
    FWiden,
    /// The way back, which gives exactly what was widened. Of other numbers it drops the bits that do not fit: the lowest
    /// ones, and the three after the first of the exponent.
    FCut,
    /// A signed integer to floating point.
    SToF,
    /// Floating point to a signed integer, towards zero. The closest one if it does not fit; 0 for NaN.
    FToS,
}

/// Comparisons, giving an [`Type::I1`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum Cmp {
    Eq,
    Ne,
    SLt,
    SLe,
    ULt,
    ULe,
    /// These three are false if either operand is NaN.
    FEq,
    FLt,
    FLe,
    /// Whether either operand is NaN.
    FUn,
}

/// Two-operand arithmetic on each pair of lanes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum VBin {
    Add,
    Sub,
    /// For lanes of 16 and 32 bits.
    Mul,
    /// The lower halves multiplied, for lanes of 64 bits.
    MulLowS,
    MulLowU,
    /// These four are not for lanes of 64 bits.
    MinS,
    MinU,
    MaxS,
    MaxU,
    /// Comparisons set all bits of a lane or none.
    Eq,
    GtS,
    /// From here on, lanes have 32 or 64 bits.
    ///
    /// Shifts by the whole lane of the other vector, without a sign. From the width on, the result is zero.
    Shl,
    ShrU,
    FAdd,
    FSub,
    FMul,
    FDiv,
    /// `a < b ? a : b`, so `b` if either is NaN or both are zero.
    FMin,
    /// `a > b ? a : b`, likewise.
    FMax,
    FEq,
    FLt,
    FLe,
    FUn,
}

/// One-operand arithmetic on each lane.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum VUn {
    /// The absolute value, not for lanes of 64 bits.
    Abs,
    /// The lower half of the lanes, each extended to twice its width. Not for lanes of 64 bits.
    WidenS,
    WidenU,
    /// From here on, lanes have 32 or 64 bits.
    FSqrt,
    FNearest,
    FTrunc,
    FCeil,
    FFloor,
    /// These two are only for lanes of 32 bits, and convert to and from numbers of the same width as [`Cast`] does.
    SToF,
    FToS,
}

/// Shifts of each lane by a constant smaller than its width.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum VShift {
    Shl,
    ShrS,
    ShrU,
}

/// The shape of a guest memory access.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Access {
    /// The space accessed.
    pub space: SpaceId,
    /// 1, 2, 4 or 8, or 16 for a vector. A vector is always little-endian, and has no slow path that resumes: the emulator
    /// has to run the instruction itself.
    pub bytes: u8,
    /// Whether the first byte is the most significant.
    pub big: bool,
    /// Loads: whether to sign-extend to the result's type instead of zero-extending.
    pub signed: bool,
}

/// What an earlier [`Op::Check`] has established about an access.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Known {
    /// Nothing.
    #[default]
    Nothing,
    /// The address is aligned and in plain memory. A store may still find its memory protected. In a guarded space the
    /// address may also be wrong, if touching it faults. It then takes the slow path.
    Address,
    /// Only in a guarded space: if the address is right, it takes the fast path, and the dirty marks of a store are made.
    Marked,
    /// It takes the fast path, so it has no exit. The dirty marks of a store are made.
    Fast,
}

/// What an [`Op::Check`] asks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ask {
    /// Whether all of the range is plain memory, and its start a multiple of the alignment.
    Address,
    /// Whether the start is a multiple of the alignment. For a guarded space, if the base is known to be near.
    Align,
    /// The same, and whether the base is a sign-extended 32-bit number. For a guarded space.
    Near,
    /// Whether the range is unprotected. Also marks it dirty. The answers to the others are known by then, or always yes. In
    /// a guarded space, wrong addresses have entries of their own, of which nothing depends on what they say.
    Tables,
}

/// An instruction. At most one result, whose type is in [`Inst::ty`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Op {
    /// A block parameter: the value the taken edge passes. Only in [`BlockData::params`].
    Param,
    /// A constant.
    Const(u64),
    /// A constant only while the emulator says so: `Function::assumptions[i]`.
    Assumed(u32),
    /// Two-operand arithmetic.
    Bin(Bin, Value, Value),
    /// One-operand arithmetic.
    Un(Un, Value),
    /// Type conversion.
    Cast(Cast, Value),
    /// Comparison.
    Cmp(Cmp, Value, Value),
    /// The first two operands multiplied, plus the third, or minus it if `sub`. Rounded only once, even if the operands are
    /// double and the result is single precision. Subtracting does not change the sign of a NaN.
    Fma {
        /** Whether to subtract. */
        sub: bool,
        /** A factor. */
        a: Value,
        /** The other one. */
        b: Value,
        /** What is added or subtracted. */
        c: Value,
    },
    /// Two-operand arithmetic on lanes.
    VBin(VBin, Lane, Value, Value),
    /// One-operand arithmetic on lanes.
    VUn(VUn, Lane, Value),
    /// Lanes shifted by a constant.
    VShift(VShift, Lane, Value, u8),
    /// As [`Op::Fma`], for lanes of 32 or 64 bits.
    VFma {
        /** Lanes. */
        lane: Lane,
        /** Whether to subtract. */
        sub: bool,
        /** A factor. */
        a: Value,
        /** The other one. */
        b: Value,
        /** What is added or subtracted. */
        c: Value,
    },
    /// A constant vector: `Function::vectors[i]`.
    Vector(u32),
    /// Every lane is this value, cut to its width.
    Splat(Lane, Value),
    /// One lane as a value of [`Lane::ty`].
    Extract(Lane, u8, Value),
    /// The vector with one lane replaced by a value, cut to its width.
    Insert(Lane, u8, Value, Value),
    /// Bytes chosen from two vectors. Byte `i` of `Function::vectors[index]` says where byte `i` comes from: 0 to 15 are the
    /// first vector's, 16 to 31 the second's, and 255 is a zero.
    Shuffle(u32, Value, Value),
    /// Each byte of the second operand replaced by the byte with that number of the first, or by 0 from 16 on.
    Lookup(Value, Value),
    /// The second operand if the first is 1, else the third.
    Select(Value, Value, Value),
    /// Reads a guest register from the guest state. Only valid while the state holds its current value.
    Get(Reg),
    /// Reads guest memory at `base + offset`.
    Load {
        /** Shape. */
        acc: Access,
        /** Address. */
        base: Value,
        /** Added to it. */
        offset: i32,
        /** What needs no check. */
        known: Known,
        /** State before the instruction. */
        exit: Snap,
    },
    /// Writes guest memory at `base + offset`.
    Store {
        /** Shape. */
        acc: Access,
        /** Address. */
        base: Value,
        /** Added to it. */
        offset: i32,
        /** Value written, cut to the access size. */
        value: Value,
        /** What needs no check. */
        known: Known,
        /** State before the instruction. */
        exit: Snap,
    },
    /// Writes `new` to guest memory if `old` is there, all at once for other threads. Gives what was there, zero-extended.
    /// It has to be aligned in every space, and marks its dirty entry even if it writes nothing.
    /// Without a fast path it leaves the region like a guard, and nothing has happened yet: the emulator has to run the
    /// instruction itself.
    Cas {
        /** Shape. */
        acc: Access,
        /** Address. */
        base: Value,
        /** What must be there, cut to the access size. */
        old: Value,
        /** Value written, cut to the access size. */
        new: Value,
        /** State before the instruction. */
        exit: Snap,
    },
    /// Checks `base + lo` up to `base + hi` for several accesses at once, and leaves the region if anything is wrong.
    /// Nothing has happened yet then. The emulator goes on at the same pc, but without merged checks.
    Check {
        /** The memory space. */
        space: SpaceId,
        /** An address. */
        base: Value,
        /** The first byte. */
        lo: i32,
        /** The byte after the last. */
        hi: i32,
        /** 1, 2, 4 or 8. */
        align: u8,
        /** The question. */
        ask: Ask,
        /** State to leave with. */
        exit: Snap,
    },
    /// Leaves the region if this many more cycles could take the counter past the deadline, so that the polls until then
    /// need not look. Nothing has happened yet. The emulator goes on at the same pc, but without merged polls.
    CheckCycles {
        /** The cycles. */
        cycles: u32,
        /** State to leave with. It has no pending cycles. */
        exit: Snap,
    },
    /// Leaves the region unless the condition holds.
    Guard {
        /** The condition. */
        cond: Value,
        /** State to leave with. */
        exit: Snap,
    },
    /// All accesses before this one happen before all after it, for other threads.
    Fence,
    /// Adds to the cycle counter.
    Tick(u32),
    /// Leaves the region when the cycle counter, plus the exit's pending cycles, is past the deadline.
    Poll {
        /** State to leave with. */
        exit: Snap,
    },
    /// Writes every register in `exit` to the guest state, so that all are clean. The pc and cycles do not matter.
    Sync {
        /// The registers.
        exit: Snap,
    },
    /// Brings the guest state up to date from `exit`, then calls a helper. Arguments are `Function::args[args..][..n]`.
    Call {
        /** The helper. */
        helper: HelperId,
        /** First argument. */
        args: u32,
        /** Argument count. */
        n: u8,
        /** State the helper sees. */
        exit: Snap,
    },
    /// Calls a helper that only computes something from its arguments. It sees no state and changes none.
    Compute {
        /** The helper. */
        helper: HelperId,
        /** First argument. */
        args: u32,
        /** Argument count. */
        n: u8,
    },
}

/// An instruction and the type of its result.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Inst {
    /// What it does.
    pub op: Op,
    /// The type of its result, if it has one.
    pub ty: Option<Type>,
}
const _: () = assert!(size_of::<Inst>() <= 32);

/// A guest pc in an exit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pc {
    /// Known at compile time.
    Const(u64),
    /// Computed.
    Value(Value),
}

/// One exit table entry: how to make the guest state exact at one point in the region. Registers that are not in the
/// map are clean: the guest state already holds their current value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Snapshot {
    /// The guest pc.
    pub pc: Pc,
    /// Where the guest goes after the instruction at `pc`, if that is not simply the next one: in a delay slot, the
    /// target of the branch before it.
    pub next: Option<Pc>,
    /// Cycles run but not yet added to the counter.
    pub cycles: u32,
    /// Index in [`Function::maps`]. Neighboring exits usually share one.
    pub map: u32,
}

/// Where control goes, and the arguments for the target's parameters.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Edge {
    /// Target.
    pub to: Block,
    /// One value per parameter of the target.
    pub args: Vec<Value>,
}

/// Why a region is left. Everything but `Stop` continues at the exit's pc; `Call` and `Return` only help prediction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Leave {
    /// Continue at the pc.
    Jump,
    /// A guest call that is expected to return to this pc.
    Call(u64),
    /// A guest return.
    Return,
    /// Hand control to the emulator, with a reason of its choosing.
    Stop(u32),
}

/// How a block ends.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Term {
    /// Go to another block.
    Jump(Edge),
    /// Go to the first edge if the condition is 1, else the second.
    Branch(Value, Edge, Edge),
    /// Leave the region.
    Leave(Leave, Snap),
    /// Go to the block for the pc where the region was entered. Only block 0 may end like this. It gives the region several
    /// entries, of which [`Function::entry`] is the first.
    Enter(Vec<(u64, Edge)>),
}

/// A basic block.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BlockData {
    /// Its parameters.
    pub params: Vec<Value>,
    /// Its instructions, in order.
    pub insts: Vec<Value>,
    /// How it ends.
    pub term: Term,
}

/// Something the emulator says is constant for now. Dragoon reports it with the compiled region; the emulator must
/// discard the region before running it with any other value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Assumption {
    /// The emulator's name for it.
    pub key: u64,
    /// Its value.
    pub value: u64,
}

/// Where a block begins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Spot {
    /// The first instruction in it, or the branch that it belongs to.
    pub pc: u64,
    /// For a branch: 1 for the side where its condition holds, 2 for the other. Otherwise 0.
    pub side: u8,
}

/// What a block sets when it runs, for whoever wants to know that.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Note {
    /// The address of a byte. Other threads may change its other bits, and it does not matter if one of them gets lost.
    pub byte: usize,
    /// The bit in there, from 0 to 7.
    pub bit: u8,
}

/// One region of guest code.
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct Function {
    /// Guest pc of the entry, or of the first one.
    pub entry: u64,
    /// Every instruction ever made; a [`Value`] is an index here.
    pub insts: Vec<Inst>,
    /// The blocks.
    pub blocks: Vec<BlockData>,
    /// The exit table.
    pub snaps: Vec<Snapshot>,
    /// Register maps of exits, each sorted by register.
    pub maps: Vec<Vec<(Reg, Value)>>,
    /// Arguments of helper calls.
    pub args: Vec<Value>,
    /// Constant vectors.
    pub vectors: Vec<u128>,
    /// What the region assumes.
    pub assumptions: Vec<Assumption>,
    /// The pcs of the guest instructions in it, sorted. Functions compiled into their callers are not listed. An emulator can
    /// use this to tell new code from code that only lacks an entry.
    pub code: Vec<u64>,
    /// Pcs where the guest probably goes on some time after it has left the region, besides those that its exits name. They
    /// only help to compile ahead.
    pub onward: Vec<u64>,
    /// Where each block begins. None if the decoder made it for a part of an instruction.
    pub begins: Vec<Option<Spot>>,
    /// Those of which nobody knows whether they ever run: see [`Self::note`]. Empty if nobody wants to know.
    pub notes: Vec<Option<Note>>,
    /// Optional per-block execution weights for profile-guided intra-region block layout: see [`Self::weight`].
    /// Empty when no profile weights were supplied. Never changes guest semantics.
    pub weights: Vec<u32>,
    /// Optional per-block 32-bit counter addresses incremented when recording a dynamic profile: see [`Self::count`].
    /// Empty outside profiling runs. Never changes guest semantics.
    pub counts: Vec<Option<usize>>,
    /// True if the decoder used [`crate::Builder::live`] to omit dead registers from snapshots and `sync`s.
    pub partial_exits: bool,
}

impl Function {
    /// The pcs where the region can be entered.
    pub fn entries(&self) -> Vec<u64> {
        match &self.blocks[0].term {
            Term::Enter(all) => all.iter().map(|e| e.0).collect(),
            _ => vec![self.entry],
        }
    }

    /// Finds out which blocks ever run, so that code for the others can be out of the way. `find` says what code for a block that
    /// begins there has to set, or None if it has run before. This lists them for all blocks.
    ///
    /// Backends may ignore that. The guest does the same, whatever has run.
    pub fn note(&mut self, find: impl Fn(Spot) -> Option<Note>) {
        // Parts of an instruction have run if anything before them has. They come after that.
        let mut notes: Vec<_> = self.begins.iter().map(|spot| spot.map(&find)).collect();
        for b in 0..notes.len() {
            let own = *notes[b].get_or_insert(None);
            for to in self.blocks[b].term.edges().map(|e| e.to.0 as usize) {
                if to > b && self.begins[to].is_none() {
                    notes[to] = Some(notes[to].map_or(own, |other| own.and(other)));
                }
            }
        }
        self.notes = notes.into_iter().map(Option::flatten).collect();
    }

    /// Assigns optional per-block execution weights (`0` = unprofiled, positive = relative frequency)
    /// for profile-guided intra-region block layout.
    ///
    /// Backends may ignore weights. The guest does the same regardless of block order.
    pub fn weight(&mut self, find: impl Fn(Spot) -> u32) {
        let mut weights: Vec<u32> = self.begins.iter().map(|spot| spot.map_or(0, &find)).collect();
        for b in 0..weights.len() {
            let own = weights[b];
            if own == 0 {
                continue;
            }
            for to in self.blocks[b].term.edges().map(|e| e.to.0 as usize) {
                if to > b && self.begins[to].is_none() {
                    weights[to] = weights[to].max(own);
                }
            }
        }
        self.weights = if weights.iter().any(|&w| w != 0) { weights } else { vec![] };
    }

    /// Assigns optional per-block 32-bit counter addresses for dynamic profile recording.
    ///
    /// Backends may ignore counts. Incrementing counters never changes what the guest does.
    pub fn count(&mut self, find: impl Fn(Spot) -> Option<usize>) {
        let counts: Vec<Option<usize>> = self.begins.iter().map(|spot| spot.and_then(&find)).collect();
        self.counts = if counts.iter().any(Option::is_some) { counts } else { vec![] };
    }

    /// The instruction defining `v`.
    pub fn inst(&self, v: Value) -> &Inst {
        &self.insts[v.0 as usize]
    }

    /// The constant value of `v`, if it is [`Op::Const`] or [`Op::Assumed`].
    pub fn constant(&self, v: Value) -> Option<u64> {
        match self.inst(v).op {
            Op::Const(x) => Some(x),
            Op::Assumed(i) => Some(self.assumptions[i as usize].value),
            _ => None,
        }
    }

    /// The exit `s` and its register map.
    pub fn snap(&self, s: Snap) -> (&Snapshot, &[(Reg, Value)]) {
        let s = &self.snaps[s.0 as usize];
        (s, &self.maps[s.map as usize])
    }

    /// Calls `f` on every direct value operand of `op`, including call arguments in [`Self::args`].
    pub fn visit_operands(&self, mut op: Op, mut f: impl FnMut(Value)) {
        match op {
            Op::Call { args, n, .. } | Op::Compute { args, n, .. } => {
                for &a in &self.args[args as usize..][..n as usize] {
                    f(a);
                }
            }
            _ => op.operands_mut(|v| f(*v)),
        }
    }

    /// Calls `f` on every value referenced by snapshot `s` (its register map plus any computed pc / delay-slot target).
    pub fn visit_snap(&self, s: Snap, mut f: impl FnMut(Value)) {
        let (snap, map) = self.snap(s);
        for &(_, v) in map {
            f(v);
        }
        if let Pc::Value(v) = snap.pc {
            f(v);
        }
        if let Some(Pc::Value(v)) = snap.next {
            f(v);
        }
    }

    /// Depth-first postorder of reachable blocks, placing the region's primary entry last so it comes first in reverse.
    pub fn postorder(&self, out: &mut Vec<usize>) {
        out.clear();
        let (mut seen, mut stack) = (vec![false; self.blocks.len()], vec![(0usize, 0usize)]);
        seen[0] = true;
        while let Some((b, i)) = stack.pop() {
            let term = &self.blocks[b].term;
            // Visit `Enter` entries in reverse so the region's own entry is visited last and lands first in RPO.
            let edge = match term {
                Term::Enter(all) => all.len().checked_sub(i + 1).and_then(|j| term.edge(j)),
                _ => term.edge(i),
            };
            match edge {
                Some(e) => {
                    stack.push((b, i + 1));
                    let to = e.to.0 as usize;
                    if !std::mem::replace(&mut seen[to], true) {
                        stack.push((to, 0));
                    }
                }
                None => out.push(b),
            }
        }
    }

    /// Reverse postorder of reachable blocks, moving cold (never-run, [`Self::notes`]) blocks to the end.
    pub fn rpo(&self, out: &mut Vec<usize>) {
        self.postorder(out);
        out.reverse();
        if !self.notes.is_empty() {
            // Keep block 0 first, move blocks with notes (never-run blocks) to the end.
            let mut hot = Vec::with_capacity(out.len());
            let mut cold = Vec::new();
            for &b in out.iter() {
                if b != 0 && self.notes.get(b).copied().flatten().is_some() {
                    cold.push(b);
                } else {
                    hot.push(b);
                }
            }
            hot.extend(cold);
            *out = hot;
        }
    }
}

impl Op {
    /// Whether this instruction matters only for its SSA result value and has no side effects or exit.
    pub fn is_pure(&self) -> bool {
        use Op::*;
        matches!(
            self,
            Param
                | Const(_)
                | Assumed(_)
                | Bin(..)
                | Un(..)
                | Cast(..)
                | Cmp(..)
                | Fma { .. }
                | VBin(..)
                | VUn(..)
                | VShift(..)
                | VFma { .. }
                | Vector(_)
                | Splat(..)
                | Extract(..)
                | Insert(..)
                | Shuffle(..)
                | Lookup(..)
                | Select(..)
                | Get(_)
                | Compute { .. }
        )
    }

    /// Whether an instruction's exit can ever be taken given the guest's memory space properties.
    pub fn can_leave(&self, guest: &Guest) -> bool {
        match *self {
            Op::Load { known: Known::Fast, .. } | Op::Store { known: Known::Fast, .. } => false,
            Op::Load { acc, known, .. } => {
                let s = &guest.spaces[acc.space.0 as usize];
                !(s.open() || s.flat() || (matches!(known, Known::Address | Known::Marked) && !s.guarded))
            }
            Op::Store { acc, known, .. } => {
                let s = &guest.spaces[acc.space.0 as usize];
                !((known == Known::Marked && !s.guarded)
                    || ((s.open() || s.flat() || (known == Known::Address && !s.guarded)) && s.protect.is_none()))
            }
            _ => self.exit().is_some(),
        }
    }
    /// The exit this instruction may take, if any.
    pub fn exit(&self) -> Option<Snap> {
        match *self {
            Op::Load { known: Known::Fast, .. } | Op::Store { known: Known::Fast, .. } => None,
            Op::Load { exit, .. }
            | Op::Store { exit, .. }
            | Op::Cas { exit, .. }
            | Op::Check { exit, .. }
            | Op::CheckCycles { exit, .. }
            | Op::Guard { exit, .. }
            | Op::Poll { exit }
            | Op::Sync { exit }
            | Op::Call { exit, .. } => Some(exit),
            _ => None,
        }
    }

    /// Calls `f` on every value operand held in the instruction itself. A call's arguments are in [`Function::args`].
    pub fn operands_mut(&mut self, mut f: impl FnMut(&mut Value)) {
        match self {
            Op::Param
            | Op::Const(_)
            | Op::Assumed(_)
            | Op::Get(_)
            | Op::Vector(_)
            | Op::Fence
            | Op::Tick(_)
            | Op::Poll { .. }
            | Op::CheckCycles { .. }
            | Op::Sync { .. }
            | Op::Call { .. }
            | Op::Compute { .. } => {}
            Op::Un(_, a)
            | Op::Cast(_, a)
            | Op::VUn(_, _, a)
            | Op::VShift(_, _, a, _)
            | Op::Splat(_, a)
            | Op::Extract(_, _, a)
            | Op::Load { base: a, .. }
            | Op::Check { base: a, .. }
            | Op::Guard { cond: a, .. } => f(a),
            Op::Bin(_, a, b)
            | Op::Cmp(_, a, b)
            | Op::VBin(_, _, a, b)
            | Op::Insert(_, _, a, b)
            | Op::Shuffle(_, a, b)
            | Op::Lookup(a, b)
            | Op::Store { base: a, value: b, .. } => {
                f(a);
                f(b);
            }
            Op::Select(a, b, c)
            | Op::Fma { a, b, c, .. }
            | Op::VFma { a, b, c, .. }
            | Op::Cas { base: a, old: b, new: c, .. } => {
                f(a);
                f(b);
                f(c);
            }
        }
    }
}

impl Term {
    /// The edge with this number, in the order of [`Self::edges`]. This takes no longer for a region with many entries.
    pub fn edge(&self, i: usize) -> Option<&Edge> {
        match (self, i) {
            (Term::Jump(e), 0) | (Term::Branch(_, e, _), 0) | (Term::Branch(_, _, e), 1) => Some(e),
            (Term::Enter(all), _) => all.get(i).map(|e| &e.1),
            _ => None,
        }
    }

    /// The edges to other blocks.
    pub fn edges(&self) -> impl Iterator<Item = &Edge> {
        let (a, b, all) = match self {
            Term::Jump(e) => (Some(e), None, &[][..]),
            Term::Branch(_, t, f) => (Some(t), Some(f), &[][..]),
            Term::Leave(..) => (None, None, &[][..]),
            Term::Enter(all) => (None, None, &all[..]),
        };
        a.into_iter().chain(b).chain(all.iter().map(|e| &e.1))
    }

    /// The edges to other blocks.
    pub fn edges_mut(&mut self) -> impl Iterator<Item = &mut Edge> {
        let (a, b, all) = match self {
            Term::Jump(e) => (Some(e), None, &mut [][..]),
            Term::Branch(_, t, f) => (Some(t), Some(f), &mut [][..]),
            Term::Leave(..) => (None, None, &mut [][..]),
            Term::Enter(all) => (None, None, &mut all[..]),
        };
        a.into_iter().chain(b).chain(all.iter_mut().map(|e| &mut e.1))
    }
}
