//! Leaving compiled code, for whatever reason.
//!
//! A region has almost no code for its exits. Whatever cannot go on jumps to the region's end, where about five bytes per
//! exit push its number. They all go on to one stub, which saves every register and calls [`slow`]. That reads from the
//! exit's table where every guest register is, makes the state exact, and does what the exit is for.
//!
//! A call would be the obvious way to tell exits apart. But the processor predicts returns by counting calls, so calls
//! that never return made it mispredict two or three returns per exit, which cost more than everything else here.

use crate::Own;
use crate::asm::*;
use crate::lower::RETURN;
use dragoon_ir::guest::NanRule;
use dragoon_ir::ir::{Access, Lane, Leave, VBin, VUn};
use dragoon_ir::{Type, sem};
use dragoon_runtime::exits::{self as packed, Loc, PackedExits};
use dragoon_runtime::{Enter, Entry, Exit, Link, Links, Memory, NO_NEXT, Setup, Why};
use std::mem::offset_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::*};

/// Holds the state structure's address plus [`STATE_BIAS`].
pub(crate) const STATE: u8 = RBP;
/// So that the first 256 bytes of the state are within reach of a one-byte displacement.
pub(crate) const STATE_BIAS: i32 = 128;
/// Holds the pointer to the first memory space.
pub(crate) const RAM: u8 = RBX;
/// Holds the cycle counter minus the deadline, unless nobody counts ([`Layout::counts`]).
pub(crate) const COUNT: u8 = R15;
/// Free for any one instruction, and for moves between them. So is its vector counterpart.
pub(crate) const TEMP: u8 = R11;
pub(crate) const FTEMP: u8 = 15;

/// Stack space for spilled registers that every region has without asking. One that needs more makes room itself.
pub(crate) fn frame(s: &Setup) -> i32 {
    if calls(s).is_some() { 0 } else { FRAME }
}
const FRAME: i32 = 512;

/// Whether guest calls are calls of the host, and then where the state has the address of [`Base`].
///
/// A guest call pushes the pc that the guest should come back to and calls the next region. So whenever a region begins, the
/// stack has the address of the code to return to, the guest's pc for it, and then the same for the call before. The pc is
/// what counts: a guest return to any other pc, or after compiled code was left and entered again, looks for its region in
/// the table, and all calls so far are forgotten.
pub(crate) fn calls(s: &Setup) -> Option<i32> {
    s.layout.calls.filter(|_| s.layout.patch && s.layout.links.is_some())
}
/// The bit of the stack pointer that is set as long as there is room for another call. That is enough for 255. With a
/// [`Layout::limit`](dragoon_runtime::Layout::limit), the log2 of the bytes above that.
pub(crate) const DEEP: u8 = 12;

/// The end of the stack with [`calls`], where no guest call is open.
#[repr(C)]
struct Base {
    /// Looks for the region of a pc that no call has noted.
    code: usize,
    /// No pc.
    pc: u64,
    exit: *mut Exit,
    /// The stack before.
    stack: usize,
}
/// What compiled code keeps for whoever called it. An even number leaves the stack aligned.
const SAVED: [u8; 6] = [RBP, RBX, R12, R13, R14, R15];

/// Where a value is at an exit: a general-purpose register, a vector register, a spill slot or one of the region's
/// constants.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Place(pub u16);

impl Place {
    pub const NONE: Self = Self(u16::MAX);
    const CONST: u16 = 0x8000;

    pub fn int(r: u8) -> Self {
        Self(r.into())
    }
    pub fn float(r: u8) -> Self {
        Self(16 + u16::from(r))
    }
    pub fn slot(i: usize) -> Self {
        assert!(i < 0x7000, "too many spilled registers");
        Self(32 + i as u16)
    }
    pub fn constant(i: usize) -> Self {
        assert!(i < 0x7fff, "too many constants");
        Self(Self::CONST | i as u16)
    }
}

/// What an exit is for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    Jump,
    /// And where the guest is expected to return to.
    Call(Place),
    Return,
    Stop(u32),
    Deadline,
    Guard,
    Check,
    Load {
        acc: Access,
        to: Type,
        base: Place,
        offset: i32,
        result: Place,
    },
    Store {
        acc: Access,
        base: Place,
        offset: i32,
        value: Place,
        /// Inline pipe path already ran; cold stub only handles buffer-full flush.
        piped: bool,
    },
}

/// One exit.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cold {
    pub kind: Kind,
    /// Its registers in [`Tables::map`].
    pub map: u32,
    pub n: u16,
    pub pc: Place,
    /// [`Place::NONE`] if the guest simply continues after the pc.
    pub next: Place,
    pub cycles: u32,
    /// Whether the region has given its extra stack space back already.
    pub done: bool,
    /// Whether this exit belongs to a faulting guarded memory access.
    pub faults: bool,
    /// Where to continue, from the start of the region.
    pub resume: u32,
}

/// Added to a register's number in [`Tables::map`] if only its lower 32 or 64 bits are there.
pub(crate) const EXTENDED: [u16; 2] = [1 << 14, 2 << 14];

/// Everything a region's exits need.
#[derive(Debug)]
pub(crate) struct Tables {
    pub setup: Arc<Own>,
    pub exits: PackedExits,
    /// Where the region starts.
    pub code: usize,
    /// Stack space beyond [`FRAME`].
    pub extra: i32,
    /// What helpers get to see. Compiled code points to these.
    pub calls: Box<[Exit]>,
}

impl Tables {
    /// Packs the emitted cold exits, register maps and constants into a compact table.
    pub fn pack(
        setup: Arc<Own>,
        cold: Vec<Cold>,
        map: Vec<(u16, Place)>,
        constants: Vec<u64>,
        code: usize,
        extra: i32,
        calls: Vec<Exit>,
    ) -> Self {
        let guest = &setup.guest;
        let resolve = |Place(p): Place| {
            if p >= Place::CONST { Loc::Const64(constants[(p & !Place::CONST) as usize]) } else { Loc::Slot(p) }
        };
        let resolved_map: Vec<(u16, Loc)> = map
            .into_iter()
            .map(|(r, p)| {
                let loc = if p.0 >= Place::CONST {
                    let idx = (p.0 & !Place::CONST) as usize;
                    let (reg, part) = (r as usize % EXTENDED[0] as usize, r / EXTENDED[0]);
                    if guest.regs[reg].ty == Type::V128 && part == 0 {
                        Loc::Const128(u128::from(constants[idx]) | (u128::from(constants[idx + 1]) << 64))
                    } else {
                        Loc::Const64(constants[idx])
                    }
                } else {
                    Loc::Slot(p.0)
                };
                (r, loc)
            })
            .collect();
        let exits = PackedExits::pack(cold.iter().map(|c| {
            let kind = match c.kind {
                Kind::Jump => packed::Kind::Jump,
                Kind::Call(p) => packed::Kind::Call(resolve(p)),
                Kind::Return => packed::Kind::Return,
                Kind::Stop(n) => packed::Kind::Stop(n),
                Kind::Deadline => packed::Kind::Deadline,
                Kind::Guard => packed::Kind::Guard,
                Kind::Check => packed::Kind::Check,
                Kind::Load { acc, to, base, offset, result } => {
                    packed::Kind::Load { acc, to, base: resolve(base), offset, result: result.0 }
                }
                Kind::Store { acc, base, offset, value, .. } => {
                    packed::Kind::Store { acc, base: resolve(base), offset, value: resolve(value) }
                }
            };
            let entry = packed::Entry {
                kind,
                pc: resolve(c.pc),
                next: (c.next != Place::NONE).then(|| resolve(c.next)),
                cycles: c.cycles,
                done: c.done,
                faults: c.faults,
                resume: c.resume,
            };
            (entry, &resolved_map[c.map as usize..][..c.n as usize])
        }));
        Self { setup, exits, code, extra, calls: calls.into_boxed_slice() }
    }

    /// Memory used, in bytes.
    pub fn size(&self) -> usize {
        size_of_val(self) + self.exits.heap_size() + size_of_val(&*self.calls)
    }
}

/// What the stub leaves on the stack.
#[repr(C)]
struct Frame {
    int: [u64; 16],
    float: [u128; 16],
    /// Leaves the stack aligned. For [`correct`], this is where to go on.
    _pad: u64,
    /// Which exit it is. The exit has pushed this.
    exit: usize,
}

impl Frame {
    /// # Safety
    /// This must be the frame of an exit of the region this location belongs to.
    unsafe fn get(&self, loc: Loc) -> u64 {
        match loc {
            Loc::Slot(p @ 0..16) => self.int[p as usize],
            Loc::Slot(p @ 16..32) => self.float[p as usize - 16] as u64,
            Loc::Slot(p) => unsafe { *(&raw const *self).add(1).cast::<u64>().add(p as usize - 32) },
            Loc::Const64(x) => x,
            Loc::Const128(x) => x as u64,
        }
    }

    /// The same for a vector.
    unsafe fn get_wide(&self, loc: Loc) -> u128 {
        match loc {
            Loc::Slot(p @ 16..32) => self.float[p as usize - 16],
            Loc::Slot(p) => {
                // The upper half is in the next slot.
                let [low, high] = [Loc::Slot(p), Loc::Slot(p + 1)].map(|p| u128::from(unsafe { self.get(p) }));
                high << 64 | low
            }
            Loc::Const128(x) => x,
            Loc::Const64(x) => u128::from(x),
        }
    }

    fn set(&mut self, Place(p): Place, x: u64) {
        if p < 16 { self.int[p as usize] = x } else { self.float[p as usize - 16] = x.into() }
    }
}

/// Does what an exit is for. Gives the address where the region goes on, or 0. The region's tables are in [`TEMP`].
unsafe extern "sysv64" fn slow(frame: *mut Frame) -> usize {
    let f = unsafe { &mut *frame };
    let t = unsafe { &*(f.int[TEMP as usize] as *const Tables) };
    let Setup { guest, layout, handlers } = &**t.setup;
    let state = (f.int[STATE as usize] as *mut u8).wrapping_offset(-(STATE_BIAS as isize));
    let at = |offset: i32| unsafe { state.offset(offset as isize) };
    let get = |p| unsafe { f.get(p) };

    let c = t.exits.decode(f.exit, |r, p| {
        let (d, part) = (&guest.regs[r as usize % EXTENDED[0] as usize], r / EXTENDED[0]);
        let (to, x) = (at(d.offset as i32), get(p));
        match d.ty {
            Type::V128 => {
                let x = match part {
                    0 => unsafe { f.get_wide(p) },
                    1 => (x as u32).into(),
                    _ => x.into(),
                };
                unsafe { to.cast::<u128>().write_unaligned(x) };
            }
            Type::I64 => {
                let x = match part {
                    0 => x,
                    1 => f64::from(f32::from_bits(x as u32)).to_bits(),
                    _ => sem::widen(x as u32),
                };
                unsafe { *to.cast() = x };
            }
            Type::I32 => unsafe { *to.cast() = x as u32 },
            Type::I1 => unsafe { *to = x as u8 },
        }
    });
    let (cycles, deadline) = (at(layout.cycles).cast::<u64>(), at(layout.deadline).cast::<u64>());
    if layout.counts {
        unsafe { *cycles = f.int[COUNT as usize].wrapping_add(*deadline) };
    }
    let why = match c.kind {
        packed::Kind::Jump => Why::Left(Leave::Jump),
        packed::Kind::Call(p) => Why::Left(Leave::Call(get(p))),
        packed::Kind::Return => Why::Left(Leave::Return),
        packed::Kind::Stop(n) => Why::Left(Leave::Stop(n)),
        packed::Kind::Deadline => Why::Deadline,
        packed::Kind::Guard => Why::Guard,
        packed::Kind::Check => Why::Check,
        packed::Kind::Load { acc, .. } | packed::Kind::Store { acc, .. } => Why::Slow(acc),
    };
    let next = match c.next {
        None => NO_NEXT,
        Some(p) => get(p),
    };
    // The stack as `entry` left it, where the pointer to the caller's exit is. Writing that one directly matters: a copy
    // would read several fields at once right after they were written one by one, which stalls.
    let (stack, exit) = match calls(&t.setup) {
        Some(offset) => unsafe {
            let base = at(offset).cast::<*mut Base>().read();
            (base.cast(), (*base).exit)
        },
        None => unsafe {
            let stack = frame.add(1).cast::<u8>().offset(if c.done { 0 } else { t.extra as isize });
            (stack, stack.offset(FRAME as isize).cast::<*mut Exit>().read())
        },
    };
    let exit = unsafe { &mut *exit };
    exit.why = if c.faults && t.setup.quick.leave_on_fault { Why::Fault } else { why };
    exit.pc = Some(get(c.pc));
    exit.next = Some(next);
    exit.cycles = c.cycles;
    let exit = &*exit;
    if c.faults && t.setup.quick.leave_on_fault {
        unsafe { exit.apply(state, layout) };
        f.int[RSP as usize] = stack as u64;
        return 0;
    }

    let address = |acc: Access, base, offset: i32| {
        guest.spaces[acc.space.0 as usize].addr.cut(get(base).wrapping_add(offset as u64))
    };
    // The result, if the region goes on.
    let result = match c.kind {
        packed::Kind::Load { acc, to, base, offset, result } => {
            let r = unsafe { (handlers.load)(state, exit, address(acc, base, offset)) };
            let shift = 64 - u32::from(acc.bytes) * 8;
            let x = r.value << shift;
            let x = if acc.signed { ((x as i64) >> shift) as u64 } else { x >> shift };
            (r.leave == 0).then_some(Some((Place(result), to.cut(x))))
        }
        packed::Kind::Store { acc, base, offset, value } => {
            if t.setup.quick.store.is_some() && !c.faults {
                // The region has called the quick store, which asked to leave.
                unsafe { exit.apply(state, layout) };
                None
            } else {
                let x = get(value) & (u64::MAX >> (64 - u32::from(acc.bytes) * 8));
                let leave = unsafe { (handlers.store)(state, exit, address(acc, base, offset), x) };
                (leave == 0).then_some(None)
            }
        }
        _ => {
            unsafe { exit.apply(state, layout) };
            None
        }
    };
    match result {
        Some(result) => {
            if let Some((p, x)) = result {
                f.set(p, x);
            }
            if layout.counts {
                // The handler may have moved either.
                f.int[COUNT as usize] = unsafe { (*cycles).wrapping_sub(*deadline) };
            }
            t.code + c.resume as usize
        }
        None => {
            f.int[RSP as usize] = stack as u64;
            0
        }
    }
}

/// An instruction whose result is NaN, but perhaps not the one that the guest's rule says.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Nan {
    pub op: NanOp,
    pub double: bool,
    /// Whether it works on all lanes. Otherwise the others stay.
    pub packed: bool,
    pub to: u8,
    pub from: [u8; 3],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum NanOp {
    Add,
    Sub,
    Mul,
    Div,
    /// Of the first operand.
    Sqrt,
    /// With the opposite of the first operand if `neg`, and of the third if `less`. The instruction makes up for the latter by
    /// adding instead of subtracting, or the other way: `sub` is what it does.
    Fma {
        sub: bool,
        neg: bool,
        less: bool,
    },
}

impl Nan {
    /// As the one number that fits into an instruction. It is never negative.
    pub fn code(self) -> i32 {
        let op = match self.op {
            NanOp::Add => 0,
            NanOp::Sub => 1,
            NanOp::Mul => 2,
            NanOp::Div => 3,
            NanOp::Sqrt => 4,
            NanOp::Fma { sub, neg, less } => 8 | i32::from(sub) | i32::from(neg) << 1 | i32::from(less) << 2,
        };
        let regs = [self.to, self.from[0], self.from[1], self.from[2]].into_iter();
        let regs = regs.fold(0, |x, r| x << 4 | i32::from(r));
        regs << 6 | op << 2 | i32::from(self.double) << 1 | i32::from(self.packed)
    }

    fn new(code: i32) -> Self {
        let reg = |i: u32| (code >> (6 + 4 * i) & 15) as u8;
        let op = match code >> 2 & 15 {
            0 => NanOp::Add,
            1 => NanOp::Sub,
            2 => NanOp::Mul,
            3 => NanOp::Div,
            4 => NanOp::Sqrt,
            x => NanOp::Fma { sub: x & 1 != 0, neg: x & 2 != 0, less: x & 4 != 0 },
        };
        Self { op, double: code & 2 != 0, packed: code & 1 != 0, to: reg(3), from: [reg(2), reg(1), reg(0)] }
    }

    /// The correct result.
    fn result(self, now: u128, [a, b, c]: [u128; 3]) -> u128 {
        let (lane, rule) = (if self.double { Lane::L64 } else { Lane::L32 }, NanRule::Signaling);
        let sign = 1u64 << (lane.bits() - 1);
        let flip = |x, yes| if yes { sem::join(lane, sem::lanes(lane, x).map(|x| x ^ sign)) } else { x };
        let all = match self.op {
            NanOp::Add => sem::vbin(rule, VBin::FAdd, lane, a, b),
            NanOp::Sub => sem::vbin(rule, VBin::FSub, lane, a, b),
            NanOp::Mul => sem::vbin(rule, VBin::FMul, lane, a, b),
            NanOp::Div => sem::vbin(rule, VBin::FDiv, lane, a, b),
            NanOp::Sqrt => sem::vun(rule, VUn::FSqrt, lane, a),
            NanOp::Fma { sub, neg, less } => sem::vfma(rule, lane, sub != less, flip(a, neg), b, flip(c, less)),
        };
        let one = u128::MAX >> (128 - lane.bits());
        if self.packed { all } else { now & !one | all & one }
    }
}

/// Does what the stub for NaN is for.
unsafe extern "sysv64" fn correct(frame: *mut Frame) {
    let f = unsafe { &mut *frame };
    let nan = Nan::new(f.exit as i32);
    let to = nan.to as usize;
    f.float[to] = nan.result(f.float[to], nan.from.map(|r| f.float[r as usize]));
}

/// Leaves for a pc that has no region, after a guest return. The state has everything already.
unsafe extern "sysv64" fn lost(exit: *mut Exit) {
    unsafe { *exit = Exit { why: Why::Left(Leave::Return), pc: None, next: None, cycles: 0 } };
}

/// Makes the jump whose distance is at `at` go to `to`. For [`Jump`](dragoon_runtime::Jump).
///
/// Other threads run it meanwhile. They see the old or the new distance, but nothing in between, because all of it is in
/// one aligned group of eight bytes. Only one thread at a time may change such a group.
pub(crate) unsafe fn set_jump(at: usize, to: usize) {
    let distance = i32::try_from(to as i64 - (at as i64 + 4)).expect("the regions are too far apart");
    let shift = at % 8 * 8;
    assert!(shift <= 32, "the distance is not in one group");
    let group = unsafe { AtomicU64::from_ptr((at - at % 8) as *mut u64) };
    let others = group.load(Relaxed) & !(u64::from(u32::MAX) << shift);
    group.store(others | u64::from(distance as u32) << shift, Release);
}

/// Code that all regions in a memory use.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Stubs {
    /// What they leave through.
    pub leave: usize,
    /// Fast leave when all guest registers are already in `state` (`RAX` = pc, `RCX` = tag, `RDX` = reason).
    pub leave_clean: usize,
    /// [`Cast::FCut`](dragoon_ir::ir::Cast) for any number, from [`TEMP`] to its lower half. Keeps all other registers.
    pub cut: usize,
    /// The first two numbers on the stack multiplied, plus the third, rounded once to single precision. Gives the result in
    /// [`TEMP`] and keeps all other registers but [`FTEMP`].
    pub fma: usize,
    /// Corrects a result that is NaN. A [`Nan`] is on the stack, and gone afterwards. Keeps all other registers.
    pub nan: usize,
    /// With [`calls`]: goes on at the pc in [`TEMP`], for guest returns to where no call has noted. The state has everything
    /// but that pc.
    pub search: usize,
    /// Stateless slow-path store saving caller-saved integer and float registers, calling [`crate::Quick::store`] directly.
    pub fast_store: usize,
    /// The same for regions that use no floating-point or vector registers.
    pub fast_store_int: usize,
}

/// Before the stack grows by this many bytes at once. Windows adds one page at a time, when the next one is touched. Beyond
/// that an access faults, as if the stack had overflowed.
pub(crate) fn probe(a: &mut Asm, bytes: i32) {
    if cfg!(windows) {
        (1..=bytes / 4096).for_each(|i| a.cmp_byte(Mem { base: RSP, index: None, disp: -i * 4096 }, 0));
    }
}

/// Tags for [`Stubs::leave_clean`].
pub(crate) const CLEAN_STOP: u64 = 0;
pub(crate) const CLEAN_DEADLINE: u64 = 1;
pub(crate) const CLEAN_RETURN: u64 = 2;
pub(crate) const CLEAN_ORIG: u64 = 3;

unsafe extern "C" fn write_clean_exit(exit: *mut Exit, tag: u32, reason: u32, pc: u64) {
    let why = match tag {
        0 => Why::Left(Leave::Stop(reason)),
        1 => Why::Deadline,
        2 => Why::Left(Leave::Return),
        _ => Why::Left(Leave::Call(NO_NEXT)),
    };
    let exit = unsafe { &mut *exit };
    exit.why = why;
    exit.pc = Some(pc);
    exit.next = Some(NO_NEXT);
    exit.cycles = 0;
}

/// The way in, and the stubs.
pub(crate) fn stubs(s: &Own, bias: i64, memory: &mut Memory) -> (Entry, Stubs) {
    let mut a = Asm::default();
    let state = |offset| Mem { base: RDI, index: None, disp: offset };
    SAVED.iter().for_each(|&r| a.push(r));
    a.push(RDX);
    // Where the address of a stub goes.
    let mut search = None;
    if let Some(offset) = calls(s) {
        probe(&mut a, 2 * (2 << DEEP));
        // `DEEP` is right for the numbers from here on, whatever the stack was before.
        a.mov(true, RAX, RSP);
        a.alu_imm(Alu::And, true, Rm::R(RSP), -(2 << DEEP));
        a.push(RAX);
        a.push(RDX);
        a.push_imm(-1);
        a.imm(RAX, u64::MAX / 3);
        search = Some(a.here() - 8);
        a.push(RAX);
        a.store(8, state(offset), RSP);
        if let Some(limit) = s.layout.limit() {
            // All but the last byte, which other threads write.
            a.lea(true, RAX, Mem { base: RSP, index: None, disp: -(1 << DEEP) });
            a.store(4, state(limit), RAX);
            a.shift_imm(Shift::Shr, true, RAX, 24);
            a.store(4, state(limit + 3), RAX);
        }
    } else {
        a.alu_imm(Alu::Sub, true, Rm::R(RSP), FRAME);
    }
    if s.quick.low.is_none()
        && let Some(&offset) = s.layout.bases.first()
    {
        a.imm(TEMP, bias as u64);
        a.load(true, RAM, state(offset));
        a.alu(Alu::Add, true, RAM, TEMP);
    }
    if s.layout.counts {
        a.load(true, COUNT, state(s.layout.cycles));
        a.alu_rm(Alu::Sub, true, COUNT, Rm::M(state(s.layout.deadline)));
    }
    a.lea(true, STATE, state(STATE_BIAS));
    a.jmp_rm(Rm::R(RSI));

    a.code.resize(a.code.len().next_multiple_of(32), 0xcc);
    let stub = a.here();
    // The exit's number is already there.
    let frame = |offset: usize| Mem { base: RSP, index: None, disp: offset as i32 };
    let int = |r: u8| frame(offset_of!(Frame, int) + r as usize * 8);
    let float = |r: u8| frame(offset_of!(Frame, float) + r as usize * 16);
    let size = offset_of!(Frame, exit) as i32;
    a.alu_imm(Alu::Sub, true, Rm::R(RSP), size);
    (0..16).filter(|&r| r != RSP).for_each(|r| a.store(8, int(r), r));
    (0..FTEMP).for_each(|r| a.v_store(float(r), r));
    a.mov(true, RDI, RSP);
    a.imm(RAX, slow as *const () as u64);
    a.call_rm(Rm::R(RAX));
    a.test(true, RAX, RAX);
    let leave = a.jcc(Cc::E);
    a.mov(true, TEMP, RAX);
    (0..FTEMP).for_each(|r| a.v_load(r, Rm::M(float(r))));
    (0..16).filter(|&r| r != RSP && r != TEMP).for_each(|r| a.load(true, r, int(r)));
    a.lea(true, RSP, frame(size as usize + 8));
    a.jmp_rm(Rm::R(TEMP));
    let here = a.here();
    a.patch(leave, here);
    a.load(true, RSP, int(RSP));
    let out = a.here();
    if calls(s).is_some() {
        a.load(true, RSP, frame(offset_of!(Base, stack)));
        a.alu_imm(Alu::Add, true, Rm::R(RSP), 8);
    } else {
        a.alu_imm(Alu::Add, true, Rm::R(RSP), FRAME + 8);
    }
    SAVED.iter().rev().for_each(|&r| a.pop(r));
    a.imm(RAX, 0);
    a.ret();

    // Fast leave when zero guest registers are live (e.g. `Hook::Stop`, `Leave::Stop` with empty snap, and `compile_hook` exits).
    // Inputs: RAX = pc, RCX = tag, RDX = reason.
    a.code.resize(a.code.len().next_multiple_of(32), 0xcc);
    let leave_clean = a.here();
    {
        let st = |offset| Mem { base: STATE, index: None, disp: offset - STATE_BIAS };
        if let Some(offset) = calls(s) {
            a.load(true, RSP, st(offset));
        }
        if s.layout.counts {
            a.mov(true, R8, COUNT);
            a.alu_rm(Alu::Add, true, R8, Rm::M(st(s.layout.deadline)));
            a.store(8, st(s.layout.cycles), R8);
        }
        a.store(8, st(s.layout.pc), RAX);
        a.imm(R8, NO_NEXT);
        a.store(8, st(s.layout.next), R8);
        let exit_at = if calls(s).is_some() { offset_of!(Base, exit) as i32 } else { FRAME };
        if cfg!(windows) {
            a.mov(true, R9, RAX);
            a.mov(false, R8, RDX);
            a.mov(false, RDX, RCX);
            a.load(true, RCX, Mem { base: RSP, index: None, disp: exit_at });
            a.alu_imm(Alu::Sub, true, Rm::R(RSP), 32);
            a.imm(RAX, write_clean_exit as *const () as u64);
            a.call_rm(Rm::R(RAX));
            a.alu_imm(Alu::Add, true, Rm::R(RSP), 32);
        } else {
            a.mov(true, R8, RAX);
            a.load(true, RDI, Mem { base: RSP, index: None, disp: exit_at });
            a.mov(false, RSI, RCX);
            // RDX already holds `reason`.
            a.mov(true, RCX, R8);
            a.imm(RAX, write_clean_exit as *const () as u64);
            a.call_rm(Rm::R(RAX));
        }
        a.back(None, out);
    }

    a.code.resize(a.code.len().next_multiple_of(32), 0xcc);
    let cut = a.here();
    a.push(RAX);
    a.push(RCX);
    a.rorx(true, RAX, Rm::R(TEMP), 52);
    a.alu_imm(Alu::And, false, Rm::R(RAX), 0x7ff);
    a.imm(RCX, 897);
    a.alu(Alu::Sub, false, RCX, RAX);
    // By how much a small number has to move: 1 to 23 bits.
    a.lea(false, RAX, Mem { base: RCX, index: None, disp: -1 });
    a.alu_imm(Alu::Cmp, false, Rm::R(RAX), 23);
    a.rorx(true, RAX, Rm::R(TEMP), 29);
    let other = a.skip(Some(Cc::AE));
    a.alu_imm(Alu::And, false, Rm::R(RAX), 0x7f_ffff);
    a.alu_imm(Alu::Or, false, Rm::R(RAX), 0x80_0000);
    a.shift(Shift::Shr, false, RAX, RAX, RCX);
    a.rorx(true, TEMP, Rm::R(TEMP), 32);
    a.alu_imm(Alu::And, false, Rm::R(TEMP), i32::MIN);
    let done = a.skip(None);
    a.land(other);
    a.alu_imm(Alu::And, false, Rm::R(RAX), 0x3fff_ffff);
    a.rorx(true, TEMP, Rm::R(TEMP), 32);
    a.alu_imm(Alu::And, false, Rm::R(TEMP), 0xc000_0000u32 as i32);
    a.land(done);
    a.alu(Alu::Or, false, TEMP, RAX);
    a.pop(RCX);
    a.pop(RAX);
    a.ret();

    a.code.resize(a.code.len().next_multiple_of(32), 0xcc);
    let fma = a.here();
    let stack = |disp| Mem { base: RSP, index: None, disp };
    // Save RAX, RCX, XMM0..XMM3 and 8 bytes for MXCSR fallback (88 bytes + 8 return address = 96, 16-byte aligned).
    // Incoming operands on caller stack: a at stack(96), b at stack(104), c at stack(112).
    a.alu_imm(Alu::Sub, true, Rm::R(RSP), 88);
    a.store(8, stack(8), RAX);
    a.store(8, stack(16), RCX);
    for i in 0..4u8 {
        a.v_store(stack(24 + i32::from(i) * 16), i);
    }

    // Lock-free exact / TwoSum fast path: avoids serializing `ldmxcsr` whenever rounding is to nearest-even,
    // `a * b` is exact in f64 (always true for 24-bit single-precision factors), and no operand overflows.
    // (No test finds a wrong result with other roundings either, but nobody has proven that there is none.)
    a.mxcsr(true, stack(0));
    a.load(false, RAX, stack(0));
    a.test_imm(false, RAX, 0x6000);
    let slow0 = a.jcc(Cc::NE);
    a.fload(true, FTEMP, stack(96)); // a
    a.fload(true, 0, stack(104)); // b
    a.fload(true, 3, stack(112)); // c
    a.fp(Fp::Mul, true, 1, FTEMP, 0); // u1 = a * b
    a.mov_from_vector(true, RAX, 1);
    a.shift_imm(Shift::Shl, true, RAX, 1);
    let u1_zero = a.skip(Some(Cc::E));
    a.shift_imm(Shift::Shr, true, RAX, 53);
    a.alu_imm(Alu::Sub, false, Rm::R(RAX), 54);
    a.alu_imm(Alu::Cmp, false, Rm::R(RAX), 2045 - 54);
    let slow1 = a.jcc(Cc::A);
    // u2 = fma(a, b, -u1): exact error of a * b when 54 <= exp(u1) <= 2045.
    a.fma([false, true, false], true, FTEMP, 0, Rm::R(1));
    a.mov_from_vector(true, RAX, FTEMP);
    a.shift_imm(Shift::Shl, true, RAX, 1);
    let slow2 = a.jcc(Cc::NE);
    let u1_exact = a.skip(None);

    // If u1 == ±0.0, product is exact iff a == ±0.0 or b == ±0.0 (not underflow).
    a.land(u1_zero);
    a.mov_from_vector(true, RAX, FTEMP);
    a.shift_imm(Shift::Shl, true, RAX, 1);
    let a_zero = a.skip(Some(Cc::E));
    a.mov_from_vector(true, RAX, 0);
    a.shift_imm(Shift::Shl, true, RAX, 1);
    let slow3 = a.jcc(Cc::NE);
    a.land(a_zero);

    a.land(u1_exact);
    // Guard against overflow AND f64 subnormal FTZ/DAZ underflow in TwoSum(u1, c):
    // require c == ±0.0 or 54 <= exp(c) <= 2045, and 54 <= exp(s) <= 2045.
    // Every f32 value (including subnormals >= 2^-149, exp >= 874) easily satisfies exp >= 54.
    a.mov_from_vector(true, RAX, 3);
    a.shift_imm(Shift::Shl, true, RAX, 1);
    let c_zero = a.skip(Some(Cc::E));
    a.shift_imm(Shift::Shr, true, RAX, 53);
    a.alu_imm(Alu::Sub, false, Rm::R(RAX), 54);
    a.alu_imm(Alu::Cmp, false, Rm::R(RAX), 2045 - 54);
    let slow4 = a.jcc(Cc::A);
    a.land(c_zero);

    a.fp(Fp::Add, true, 2, 1, 3); // s = u1 + c
    a.mov_from_vector(true, TEMP, 2);
    a.mov(true, RAX, TEMP);
    a.shift_imm(Shift::Shl, true, RAX, 1);
    a.shift_imm(Shift::Shr, true, RAX, 53);
    a.alu_imm(Alu::Sub, false, Rm::R(RAX), 54);
    a.alu_imm(Alu::Cmp, false, Rm::R(RAX), 2045 - 54);
    let slow5 = a.jcc(Cc::A);

    // Knuth TwoSum: s + e2 == u1 + c == a * b + c exactly.
    a.fp(Fp::Sub, true, 0, 2, 1); // v = s - u1
    a.fp(Fp::Sub, true, FTEMP, 2, 0); // s - v
    a.fp(Fp::Sub, true, 1, 1, FTEMP); // u1 - (s - v)
    a.fp(Fp::Sub, true, 3, 3, 0); // c - v
    a.fp(Fp::Add, true, 1, 1, 3); // e2 = (u1 - (s - v)) + (c - v)

    a.mov_from_vector(true, RAX, 1);
    a.mov(true, RCX, RAX);
    a.shift_imm(Shift::Shl, true, RCX, 1);
    let exact = a.skip(Some(Cc::E));
    // Nonzero exact residual e2: nudge s by 1 f64 ULP in the direction of e2, unless its last bit is set. Then s is not in
    // the middle between two single numbers, not even subnormal ones, but the nudge could put it there.
    a.test_imm(false, TEMP, 1);
    let odd = a.skip(Some(Cc::NE));
    // `xor` clears OF, so `Cc::L` tests SF == 1 (opposite signs).
    a.alu(Alu::Xor, true, RAX, TEMP);
    let opp = a.skip(Some(Cc::L));
    a.alu_imm(Alu::Add, true, Rm::R(TEMP), 1);
    let nudged = a.skip(None);
    a.land(opp);
    a.alu_imm(Alu::Sub, true, Rm::R(TEMP), 1);
    [nudged, odd, exact].into_iter().for_each(|from| a.land(from));
    a.mov_to_vector(true, FTEMP, TEMP);
    a.convert(false, FTEMP, FTEMP);
    a.mov_from_vector(false, TEMP, FTEMP);
    let done = a.skip(None);

    // Fallback for inexact a * b, directed rounding, or extreme exponents: round towards zero with MXCSR sticky bit (round-to-odd).
    let slow_here = a.here();
    [slow0, slow1, slow2, slow3, slow4, slow5].into_iter().for_each(|j| a.patch(j, slow_here));
    a.fload(true, FTEMP, stack(96));
    a.fload(true, 0, stack(104));
    a.mxcsr(true, stack(0));
    a.load(false, RAX, stack(0));
    a.alu_imm(Alu::Or, false, Rm::R(RAX), 0x603f);
    a.alu_imm(Alu::Xor, false, Rm::R(RAX), 0x3f);
    a.store(4, stack(4), RAX);
    a.mxcsr(false, stack(4));
    a.fma([false; 3], true, FTEMP, 0, Rm::M(stack(112)));
    a.mxcsr(true, stack(4));
    a.mxcsr(false, stack(0));
    a.load(false, RAX, stack(4));
    a.shift_imm(Shift::Shr, false, RAX, 5);
    a.alu_imm(Alu::And, false, Rm::R(RAX), 1);
    a.mov_from_vector(true, TEMP, FTEMP);
    a.alu(Alu::Or, true, TEMP, RAX);
    a.mov_to_vector(true, FTEMP, TEMP);
    a.convert(false, FTEMP, FTEMP);
    a.mov_from_vector(false, TEMP, FTEMP);

    a.land(done);
    for i in (0..4u8).rev() {
        a.v_load(i, Rm::M(stack(24 + i32::from(i) * 16)));
    }
    a.load(true, RCX, stack(16));
    a.load(true, RAX, stack(8));
    a.alu_imm(Alu::Add, true, Rm::R(RSP), 88);
    a.ret();

    a.code.resize(a.code.len().next_multiple_of(32), 0xcc);
    let nan = a.here();
    // What the instruction was is there already, and then where to go on.
    a.alu_imm(Alu::Sub, true, Rm::R(RSP), size - 8);
    let changed = [RAX, RCX, RDX, RSI, RDI, R8, R9, R10, TEMP];
    changed.iter().for_each(|&r| a.store(8, int(r), r));
    (0..16).for_each(|r| a.v_store(float(r), r));
    a.mov(true, RDI, RSP);
    a.imm(RAX, correct as *const () as u64);
    a.call_rm(Rm::R(RAX));
    (0..16).for_each(|r| a.v_load(r, Rm::M(float(r))));
    changed.iter().for_each(|&r| a.load(true, r, int(r)));
    a.alu_imm(Alu::Add, true, Rm::R(RSP), size - 8);
    a.ret_pop();

    a.code.resize(a.code.len().next_multiple_of(32), 0xcc);
    let start = a.here();
    if let (Some(place), Some(offset)) = (search, calls(s)) {
        let address = (memory.next() + start) as u64;
        a.code[place..place + 8].copy_from_slice(&address.to_le_bytes());
        find(&mut a, s, offset, out);
    }

    let mut emit_fast_store = |save_fp: bool| -> usize {
        a.code.resize(a.code.len().next_multiple_of(32), 0xcc);
        let here = a.here();
        let Some(fast_fn) = s.quick.store else {
            return here;
        };
        let shadow: i32 = if cfg!(windows) { 32 } else { 0 };
        let gpr_off: i32 = shadow + if save_fp { 240 } else { 0 };
        let rsp_off: i32 = gpr_off + 64;
        let total: i32 = rsp_off + 16; // multiple of 16 bytes
        let saved_gprs = [RAX, RCX, RDX, RSI, RDI, R8, R9, R10];
        let at_rsp = |disp: i32| Mem { base: RSP, index: None, disp };
        let at_orig = |disp: i32| Mem { base: TEMP, index: None, disp };

        a.mov(true, TEMP, RSP);
        a.alu_imm(Alu::And, true, Rm::R(RSP), -16);
        a.alu_imm(Alu::Sub, true, Rm::R(RSP), total);
        a.store(8, at_rsp(rsp_off), TEMP);
        for (i, &r) in saved_gprs.iter().enumerate() {
            a.store(8, at_rsp(gpr_off + i as i32 * 8), r);
        }
        if save_fp {
            for r in 0..FTEMP {
                a.v_store(at_rsp(shadow + r as i32 * 16), r);
            }
        }
        if cfg!(windows) {
            a.imm(RCX, s.quick.user as u64);
            a.load(true, RDX, at_orig(8));
            a.load(true, R8, at_orig(16));
            a.load(false, R9, at_orig(24));
        } else {
            a.imm(RDI, s.quick.user as u64);
            a.load(true, RSI, at_orig(8));
            a.load(true, RDX, at_orig(16));
            a.load(false, RCX, at_orig(24));
        }
        a.imm(RAX, fast_fn as *const () as u64);
        a.call_rm(Rm::R(RAX));
        a.load(true, TEMP, at_rsp(rsp_off));
        a.store(8, at_orig(24), RAX);
        if save_fp {
            for r in 0..FTEMP {
                a.v_load(r, Rm::M(at_rsp(shadow + r as i32 * 16)));
            }
        }
        for (i, &r) in saved_gprs.iter().enumerate() {
            a.load(true, r, at_rsp(gpr_off + i as i32 * 8));
        }
        a.mov(true, RSP, TEMP);
        a.load(true, TEMP, Mem { base: RSP, index: None, disp: 24 });
        a.ret();
        here
    };
    let fast_store = emit_fast_store(true);
    let fast_store_int = emit_fast_store(false);

    let at = memory.add(&a.code);
    // What the code above does with its arguments is what `Entry` says.
    let entry = unsafe { std::mem::transmute::<*const u8, Enter>(at) };
    let [leave, leave_clean, cut, fma, nan, search, fast_store, fast_store_int] =
        [stub, leave_clean, cut, fma, nan, start, fast_store, fast_store_int].map(|x| at as usize + x);
    (Entry(entry), Stubs { leave, leave_clean, cut, fma, nan, search, fast_store, fast_store_int })
}

/// [`Stubs::search`]. `out` is the way back to whoever ran compiled code.
fn find(a: &mut Asm, s: &Setup, calls: i32, out: usize) {
    let state = |offset| Mem { base: STATE, index: None, disp: offset - STATE_BIAS };
    let at = |base, disp| Mem { base, index: None, disp };
    a.load(true, RSP, state(calls));
    let late = s.layout.limit().map(|limit| {
        a.mov(true, TEMP, RETURN);
        // A guest that only goes on this way must stop as well.
        a.alu_rm(Alu::Cmp, true, RSP, Rm::M(state(limit)));
        a.skip(Some(Cc::B))
    });
    let none = match s.layout.links.expect("there are no calls without links") {
        Links::Direct(links) => {
            a.imm(RAX, links.start.wrapping_neg());
            a.alu(Alu::Add, true, RAX, TEMP);
            a.rorx(true, RAX, Rm::R(RAX), links.shift);
            a.alu_imm(Alu::Cmp, true, Rm::R(RAX), links.count as i32);
            let beyond = a.skip(Some(Cc::AE));
            a.load(true, RCX, state(links.table));
            a.load(true, RAX, Mem { index: Some((RAX, 3)), ..at(RCX, 0) });
            a.test(true, RAX, RAX);
            let empty = a.skip(Some(Cc::E));
            a.jmp_rm(Rm::R(RAX));
            [Some(beyond), Some(empty)]
        }
        Links::Hashed(links) => {
            a.rorx(true, RAX, Rm::R(TEMP), links.shift);
            a.alu_imm(Alu::And, false, Rm::R(RAX), (1 << links.bits) - 1);
            a.shift_imm(Shift::Shl, false, RAX, 4);
            a.alu_rm(Alu::Add, true, RAX, Rm::M(state(links.table)));
            a.alu_rm(Alu::Cmp, true, TEMP, Rm::M(at(RAX, offset_of!(Link, pc) as i32)));
            let other = a.skip(Some(Cc::NE));
            a.jmp_rm(Rm::M(at(RAX, offset_of!(Link, code) as i32)));
            [Some(other), None]
        }
    };
    none.into_iter().chain([late]).flatten().for_each(|from| a.land(from));
    a.store(8, state(s.layout.pc), TEMP);
    a.imm(RAX, NO_NEXT);
    a.store(8, state(s.layout.next), RAX);
    if s.layout.counts {
        a.alu_rm(Alu::Add, true, COUNT, Rm::M(state(s.layout.deadline)));
        a.store(8, state(s.layout.cycles), COUNT);
    }
    a.load(true, RDI, at(RSP, offset_of!(Base, exit) as i32));
    a.imm(RAX, lost as *const () as u64);
    a.call_rm(Rm::R(RAX));
    a.back(None, out);
}
