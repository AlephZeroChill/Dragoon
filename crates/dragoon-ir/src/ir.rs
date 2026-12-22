//! The data structures. Indices instead of pointers, fixed-size instructions, everything owned by one [`Function`].

use crate::guest::{HelperId, Reg, SpaceId};

/// The type of a value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Type {
    /// A condition, 0 or 1.
    I1,
    /// A 32-bit integer.
    I32,
    /// A 64-bit integer.
    I64,
}

impl Type {
    /// Width in bits.
    pub fn bits(self) -> u32 {
        match self {
            Type::I1 => 1,
            Type::I32 => 32,
            Type::I64 => 64,
        }
    }

    /// `x` cut to this type's width.
    pub fn cut(self, x: u64) -> u64 {
        x & (u64::MAX >> (64 - self.bits()))
    }

    /// `x`, a value of this type, sign-extended to 64 bits.
    pub fn signed(self, x: u64) -> i64 {
        let s = 64 - self.bits();
        ((x << s) as i64) >> s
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
/// region runs. A NaN result is the first operand that is NaN, made quiet, or else the negative default NaN.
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

/// Conversions between types.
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

/// The shape of a guest memory access.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Access {
    /// The space accessed.
    pub space: SpaceId,
    /// 1, 2, 4 or 8.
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
    /// double and the result is single precision. A NaN result follows the rule of [`Bin`]; subtracting does not change the
    /// sign of a NaN.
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
    /// What the region assumes.
    pub assumptions: Vec<Assumption>,
    /// The pcs of the guest instructions in it, sorted. Functions compiled into their callers are not listed. An emulator can
    /// use this to tell new code from code that only lacks an entry.
    pub code: Vec<u64>,
}

impl Function {
    /// The pcs where the region can be entered.
    pub fn entries(&self) -> Vec<u64> {
        match &self.blocks[0].term {
            Term::Enter(all) => all.iter().map(|e| e.0).collect(),
            _ => vec![self.entry],
        }
    }

    /// The instruction defining `v`.
    pub fn inst(&self, v: Value) -> &Inst {
        &self.insts[v.0 as usize]
    }

    /// The exit `s` and its register map.
    pub fn snap(&self, s: Snap) -> (&Snapshot, &[(Reg, Value)]) {
        let s = &self.snaps[s.0 as usize];
        (s, &self.maps[s.map as usize])
    }
}

impl Op {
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
            | Op::Tick(_)
            | Op::Poll { .. }
            | Op::CheckCycles { .. }
            | Op::Sync { .. }
            | Op::Call { .. }
            | Op::Compute { .. } => {}
            Op::Un(_, a)
            | Op::Cast(_, a)
            | Op::Load { base: a, .. }
            | Op::Check { base: a, .. }
            | Op::Guard { cond: a, .. } => f(a),
            Op::Bin(_, a, b) | Op::Cmp(_, a, b) | Op::Store { base: a, value: b, .. } => {
                f(a);
                f(b);
            }
            Op::Select(a, b, c) | Op::Fma { a, b, c, .. } | Op::Cas { base: a, old: b, new: c, .. } => {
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
