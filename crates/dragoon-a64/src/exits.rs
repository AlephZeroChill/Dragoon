//! Entry adapter, shared runtime stubs, exit tables, and concurrent link patching for AArch64.

use crate::Own;
use crate::asm::*;
use dragoon_ir::guest::NanRule;
use dragoon_ir::ir::{Access, Lane, Leave, VBin, VUn};
use dragoon_ir::{Type, sem};
use dragoon_runtime::exits::{self as packed, Loc, PackedExits};
use dragoon_runtime::{Enter, Entry, Exit, Link, Links, Memory, NO_NEXT, Setup, Why, os};
use std::mem::offset_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::*};

/// Guest state structure pointer (callee-saved).
pub(crate) const STATE: u8 = X28;
/// Pointer to the first memory space, biased so guest addresses index directly (callee-saved).
pub(crate) const RAM: u8 = X27;
/// Cycle counter minus deadline, unless `!Layout::counts` (callee-saved).
pub(crate) const COUNT: u8 = X26;
/// Primary and secondary scratch GPRs (never allocated by `regalloc2` except `TEMP` as move-resolver scratch).
pub(crate) const TEMP: u8 = X16;
pub(crate) const TEMP2: u8 = X17;
/// Primary and secondary scratch vector registers.
pub(crate) const FTEMP: u8 = 30;
pub(crate) const FTEMP2: u8 = 31;
/// With `Layout::limit()`, a guest return carries its target pc here.
pub(crate) const RETURN: u8 = X0;
/// Where helpers take their 4 user arguments (after `state` in `x0` and `exit` in `x1`).
pub(crate) const ARGS: [u8; 4] = [X2, X3, X4, X5];

/// Callee-saved GPRs preserved across [`Entry`] (6 pairs = 96 bytes).
const SAVED_GPRS: [(u8, u8); 6] = [(19, 20), (21, 22), (23, 24), (25, 26), (27, 28), (FP, LR)];
/// Bytes reserved by `entry` for saved GPRs (96) + `d8..d15` (64).
const PROLOGUE_BYTES: i32 = 160;

/// Stack space for spilled registers pre-allocated by `entry` when `calls` is disabled.
pub(crate) fn frame(s: &Setup) -> i32 {
    if calls(s).is_some() { 0 } else { FRAME }
}
const FRAME: i32 = 512;

/// Whether guest calls use host `bl`/`ret`, and if so the offset in `state` holding the pointer to [`Base`].
pub(crate) fn calls(s: &Setup) -> Option<i32> {
    s.layout.calls.filter(|_| s.layout.patch && s.layout.links.is_some())
}

/// log2 of the active call-stack window (4 KiB = 255 16-byte `(saved_lr, back_pc)` frames).
pub(crate) const DEEP: u8 = 12;

/// Bottom sentinel of the call stack in `calls` mode (32 bytes, 16-byte aligned).
#[repr(C, align(16))]
struct Base {
    /// `stubs.search` address.
    code: usize,
    /// Sentinel pc (`u64::MAX`) that never matches a real return address.
    pc: u64,
    exit: *mut Exit,
    /// Stack pointer right below `entry`'s 16-byte exit slot.
    stack: usize,
}

/// Where a value lives at an exit: GPR `0..32`, vector `32..64`, spill slot `64 + i`, or constant `0x8000 | i`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Place(pub u16);

impl Place {
    pub const NONE: Self = Self(u16::MAX);
    pub const CONST: u16 = 0x8000;
    pub const SLOT: u16 = 64;

    pub fn int(r: u8) -> Self {
        Self(r.into())
    }
    pub fn float(r: u8) -> Self {
        Self(32 + u16::from(r))
    }
    pub fn slot(i: usize) -> Self {
        assert!(i < 0x7000, "too many spilled registers");
        Self(Self::SLOT + i as u16)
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
    Call(Place),
    Return,
    Stop(u32),
    Deadline,
    Guard,
    Check,
    Load { acc: Access, to: Type, base: Place, offset: i32, result: Place },
    Store { acc: Access, base: Place, offset: i32, value: Place, piped: bool },
}

/// One cold exit entry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cold {
    pub kind: Kind,
    pub map: u32,
    pub n: u16,
    pub pc: Place,
    pub next: Place,
    pub cycles: u32,
    pub done: bool,
    pub faults: bool,
    pub resume: u32,
}

/// Added to a register index in [`Tables::map`] when only a narrower or single-precision value is recorded.
pub(crate) const EXTENDED: [u16; 2] = [1 << 14, 2 << 14];

/// Exit tables owned by a compiled region.
#[derive(Debug)]
pub(crate) struct Tables {
    pub setup: Arc<Own>,
    pub exits: PackedExits,
    pub code: usize,
    pub extra: i32,
    pub calls: Box<[Exit]>,
}

impl Tables {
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

    pub fn size(&self) -> usize {
        size_of_val(self) + self.exits.heap_size() + size_of_val(&*self.calls)
    }
}

/// Saved register state pushed by `stubs.leave` (784 bytes, 16-byte aligned).
/// Region exit tails push `(exit, tables)` at `[sp + 768]`, then `stubs.leave` reserves 768 bytes below.
#[repr(C, align(16))]
struct Frame {
    int: [u64; 32],
    float: [u128; 32],
    exit: usize,
    tables: *const Tables,
}

const _: () = assert!(size_of::<Frame>() == 784 && offset_of!(Frame, exit) == 768);

impl Frame {
    unsafe fn get(&self, loc: Loc) -> u64 {
        match loc {
            Loc::Slot(p @ 0..32) => self.int[p as usize],
            Loc::Slot(p @ 32..64) => self.float[p as usize - 32] as u64,
            Loc::Slot(p) => unsafe { *(&raw const *self).add(1).cast::<u64>().add(p as usize - Place::SLOT as usize) },
            Loc::Const64(x) => x,
            Loc::Const128(x) => x as u64,
        }
    }

    unsafe fn get_wide(&self, loc: Loc) -> u128 {
        match loc {
            Loc::Slot(p @ 32..64) => self.float[p as usize - 32],
            Loc::Slot(p) => {
                let [low, high] = [Loc::Slot(p), Loc::Slot(p + 1)].map(|p| u128::from(unsafe { self.get(p) }));
                (high << 64) | low
            }
            Loc::Const128(x) => x,
            Loc::Const64(x) => u128::from(x),
        }
    }

    fn set(&mut self, Place(p): Place, x: u64) {
        if p < 32 {
            self.int[p as usize] = x;
        } else {
            self.float[p as usize - 32] = x.into();
        }
    }
}

/// Handles a cold exit. Returns the address to resume at, or 0 to return from `Entry`.
unsafe extern "C" fn slow(frame: *mut Frame) -> usize {
    let f = unsafe { &mut *frame };
    let t = unsafe { &*f.tables };
    let Setup { guest, layout, handlers } = &**t.setup;
    let state = f.int[STATE as usize] as *mut u8;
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
                unsafe { to.cast::<u64>().write_unaligned(x) };
            }
            Type::I32 => unsafe { to.cast::<u32>().write_unaligned(x as u32) },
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
    let (stack, exit) = match calls(&t.setup) {
        Some(offset) => unsafe {
            let base = at(offset).cast::<*mut Base>().read();
            (base.cast::<u8>(), (*base).exit)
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
        f.int[SP as usize] = stack as u64;
        return 0;
    }

    let address = |acc: Access, base, offset: i32| {
        guest.spaces[acc.space.0 as usize].addr.cut(get(base).wrapping_add(offset as u64))
    };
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
                f.int[COUNT as usize] = unsafe { (*cycles).wrapping_sub(*deadline) };
            }
            t.code + c.resume as usize
        }
        None => {
            f.int[SP as usize] = stack as u64;
            0
        }
    }
}

/// Describes a floating-point instruction whose result is NaN and must follow `rule`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Nan {
    pub op: NanOp,
    pub rule: NanRule,
    pub double: bool,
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
    Sqrt,
    Fma { sub: bool, neg: bool, less: bool },
}

impl Nan {
    /// Packs into 27 bits: `[to:5][a:5][b:5][c:5][op:4][rule:1][double:1][packed:1]`.
    pub fn code(self) -> u32 {
        let op = match self.op {
            NanOp::Add => 0u32,
            NanOp::Sub => 1,
            NanOp::Mul => 2,
            NanOp::Div => 3,
            NanOp::Sqrt => 4,
            NanOp::Fma { sub, neg, less } => 8 | u32::from(sub) | (u32::from(neg) << 1) | (u32::from(less) << 2),
        };
        let regs = [self.to, self.from[0], self.from[1], self.from[2]].into_iter();
        let regs = regs.fold(0u32, |x, r| (x << 5) | u32::from(r & 31));
        let rule = u32::from(self.rule == NanRule::Signaling);
        (regs << 7) | (op << 3) | (rule << 2) | (u32::from(self.double) << 1) | u32::from(self.packed)
    }

    fn new(code: u32) -> Self {
        let reg = |i: u32| ((code >> (7 + 5 * i)) & 31) as u8;
        let op = match (code >> 3) & 15 {
            0 => NanOp::Add,
            1 => NanOp::Sub,
            2 => NanOp::Mul,
            3 => NanOp::Div,
            4 => NanOp::Sqrt,
            x => NanOp::Fma { sub: x & 1 != 0, neg: x & 2 != 0, less: x & 4 != 0 },
        };
        let rule = if code & 4 != 0 { NanRule::Signaling } else { NanRule::First };
        Self { op, rule, double: code & 2 != 0, packed: code & 1 != 0, to: reg(3), from: [reg(2), reg(1), reg(0)] }
    }

    fn result(self, [a, b, c]: [u128; 3]) -> u128 {
        let lane = if self.double { Lane::L64 } else { Lane::L32 };
        let sign = 1u64 << (lane.bits() - 1);
        let flip = |x, yes| if yes { sem::join(lane, sem::lanes(lane, x).map(|x| x ^ sign)) } else { x };
        let all = match self.op {
            NanOp::Add => sem::vbin(self.rule, VBin::FAdd, lane, a, b),
            NanOp::Sub => sem::vbin(self.rule, VBin::FSub, lane, a, b),
            NanOp::Mul => sem::vbin(self.rule, VBin::FMul, lane, a, b),
            NanOp::Div => sem::vbin(self.rule, VBin::FDiv, lane, a, b),
            NanOp::Sqrt => sem::vun(self.rule, VUn::FSqrt, lane, a),
            NanOp::Fma { sub, neg, less } => sem::vfma(self.rule, lane, sub != less, flip(a, neg), b, flip(c, less)),
        };
        let one = u128::MAX >> (128 - lane.bits());
        // On AArch64 scalar FP operations always zero the upper bits of the destination vector register.
        if self.packed { all } else { all & one }
    }
}

/// Frame passed to [`correct`] by `stubs.nan`.
#[repr(C, align(16))]
struct NanFrame {
    float: [u128; 32],
}

unsafe extern "C" fn correct(frame: *mut NanFrame, code: u32) {
    let f = unsafe { &mut *frame };
    let nan = Nan::new(code);
    f.float[nan.to as usize] = nan.result(nan.from.map(|r| f.float[r as usize]));
}

unsafe extern "C" fn lost(exit: *mut Exit) {
    unsafe { *exit = Exit { why: Why::Left(Leave::Return), pc: None, next: None, cycles: 0 } };
}

/// Tags for [`Stubs::leave_clean`].
pub(crate) const CLEAN_STOP: u64 = 0;
pub(crate) const CLEAN_DEADLINE: u64 = 1;
pub(crate) const CLEAN_RETURN: u64 = 2;
pub(crate) const CLEAN_ORIG: u64 = 3;

unsafe extern "C" fn write_clean_exit(exit: *mut Exit, tag: u32, reason: u32, pc: u64) {
    let why = match u64::from(tag) {
        CLEAN_STOP => Why::Left(Leave::Stop(reason)),
        CLEAN_DEADLINE => Why::Deadline,
        CLEAN_RETURN => Why::Left(Leave::Return),
        _ => Why::Left(Leave::Call(NO_NEXT)),
    };
    let exit = unsafe { &mut *exit };
    exit.why = why;
    exit.pc = Some(pc);
    exit.next = Some(NO_NEXT);
    exit.cycles = 0;
}

/// Atomically patches a 32-bit `b` instruction at `at` to jump to `to`, flushing I-cache.
pub(crate) unsafe fn set_jump(at: usize, to: usize) {
    let word = encode_branch26(false, at, to).expect("the regions are too far apart");
    os::with_writable_code(|| unsafe { AtomicU32::from_ptr(at as *mut u32).store(word, Release) });
    unsafe { os::flush_icache(at as *const u8, 4) };
}

/// Atomically patches a 32-bit `bl` instruction at `at` to call `to`, flushing I-cache.
pub(crate) unsafe fn set_call(at: usize, to: usize) {
    let word = encode_branch26(true, at, to).expect("the regions are too far apart");
    os::with_writable_code(|| unsafe { AtomicU32::from_ptr(at as *mut u32).store(word, Release) });
    unsafe { os::flush_icache(at as *const u8, 4) };
}

/// Atomically updates an 8-byte indirect jump target slot (used when the code arena is `>= 128 MiB`).
pub(crate) unsafe fn set_slot(at: usize, to: usize) {
    os::with_writable_code(|| unsafe { AtomicU64::from_ptr(at as *mut u64).store(to as u64, Release) });
}

/// Shared stubs emitted once per `Memory` piece.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Stubs {
    pub leave: usize,
    /// Fast leave when all guest registers are already in `state` (`x0` = pc, `w1` = tag, `w2` = reason).
    /// Only there without `calls`.
    pub leave_clean: usize,
    /// `Cast::FCut` slow path: input `u64` in `TEMP`, result `u32` in `TEMP`. Preserves all other GPRs and FP regs.
    pub cut: usize,
    /// Double-to-single FMA slow path: `a, b, c` at `[sp, #0], [sp, #8], [sp, #16]`. Result `f32` bits in `TEMP`.
    /// Preserves all allocatable GPRs and FP regs; clobbers `TEMP`, `TEMP2`, `FTEMP`, `FTEMP2`.
    pub fma: usize,
    /// NaN correction: packed `Nan::code()` in `w16` (`TEMP`). Preserves all allocatable GPRs and updates `to` FP reg.
    pub nan: usize,
    /// With `calls`: looks up `TEMP` (or `RETURN` when `Layout::limit()` is active) after a return miss/retire.
    pub search: usize,
    /// Stateless slow-store stub saving caller-saved GPRs and `v0..v29`.
    /// Caller pushes 32 bytes: `[addr, value, packed, _]`; stub writes `Quick::store` return value into `[sp + 16]`.
    pub fast_store: usize,
    /// Same as `fast_store`, saving no FP/vector registers (for scalar integer-only regions).
    pub fast_store_int: usize,
}

/// Touches each 4 KiB guard page when growing the stack by more than a page on Windows.
pub(crate) fn probe(a: &mut Asm, bytes: i32) {
    if cfg!(windows) {
        let pages = bytes / 4096;
        for i in 1..=pages {
            a.ldst_off(4, true, false, false, false, XZR, SP, -(i64::from(i) * 4096), TEMP2);
        }
    }
}

/// Emits the entry adapter and all shared stubs into `memory`.
pub(crate) fn stubs(s: &Own, bias: i64, memory: &mut Memory) -> (Entry, Stubs) {
    let mut a = Asm { code: vec![], base: Some(memory.next()) };
    let mem_base = memory.next();

    // ---- Entry: (x0 = state, x1 = code, x2 = out_exit) -> usize ----
    a.sub_imm(true, SP, SP, PROLOGUE_BYTES as u32, false);
    for (i, &(r0, r1)) in SAVED_GPRS.iter().enumerate() {
        a.stp_x(r0, r1, SP, i as i32 * 16);
    }
    a.add_imm(true, FP, SP, (SAVED_GPRS.len() as u32 - 1) * 16, false);
    for i in 0..4u8 {
        a.stp_d(8 + i * 2, 9 + i * 2, SP, 96 + i32::from(i) * 16);
    }
    // Push caller's `out_exit` pointer (16 bytes for alignment).
    a.stp_x_pre(X2, XZR, SP, -16);

    let mut search_patch = None;
    if let Some(offset) = calls(s) {
        probe(&mut a, 2 * (2 << DEEP));
        a.mov_sp(TEMP, SP);
        let mask = !(u64::from(2u32 << DEEP) - 1);
        assert!(a.logic_imm(Logic::And, true, SP, TEMP, mask));
        // Push `Base`: (code = search, pc = u64::MAX, exit = x2, stack = TEMP).
        a.stp_x_pre(X2, TEMP, SP, -16);
        a.imm(TEMP2, u64::MAX);
        search_patch = Some(a.imm64_patchable(LR));
        a.stp_x_pre(LR, TEMP2, SP, -16);
        a.mov_sp(TEMP, SP);
        a.str(8, TEMP, X0, i64::from(offset), TEMP2);
        if let Some(limit) = s.layout.limit() {
            // Write the 7 low bytes of `sp - (1 << DEEP)`, leaving `stop` (byte 7) for atomic cross-thread stores.
            let (sh, imm) = encode_add_imm(1 << DEEP).unwrap();
            a.sub_imm(true, TEMP, SP, imm, sh);
            a.str(4, TEMP, X0, i64::from(limit), TEMP2);
            a.shift_imm(Shift::Lsr, true, TEMP, TEMP, 24);
            a.str(4, TEMP, X0, i64::from(limit + 3), TEMP2);
        }
    } else {
        a.sub_imm(true, SP, SP, FRAME as u32, false);
    }

    if let Some(low) = s.quick.low {
        a.imm(RAM, (i64::from(low) + bias) as u64);
    } else if let Some(&offset) = s.layout.bases.first() {
        a.ldr(true, RAM, X0, i64::from(offset), TEMP2);
        if bias != 0 {
            a.add_const(true, RAM, RAM, bias, TEMP);
        }
    }
    if s.layout.counts {
        a.ldr(true, COUNT, X0, i64::from(s.layout.cycles), TEMP2);
        a.ldr(true, TEMP, X0, i64::from(s.layout.deadline), TEMP2);
        a.sub(true, COUNT, COUNT, TEMP);
    }
    a.mov(true, STATE, X0);
    a.br(X1);

    // ---- Shared leave stub ----
    // Incoming: `(exit, tables)` already pushed at `[sp, #0]` and `[sp, #8]`.
    a.align(16);
    let stub = a.here();
    let frame_body = offset_of!(Frame, exit) as i32; // 768
    a.sub_imm(true, SP, SP, frame_body as u32, false);
    for i in (0..30u8).step_by(2) {
        a.stp_x(i, i + 1, SP, i32::from(i) * 8);
    }
    a.str(8, LR, SP, 30 * 8, TEMP2);
    // `v30`/`v31` are scratch.
    for i in (0..FTEMP).step_by(2) {
        a.stp_q(i, i + 1, SP, 256 + i32::from(i) * 16);
    }
    a.mov_sp(X0, SP);
    a.imm(TEMP, slow as *const () as u64);
    a.blr(TEMP);
    let leave_out = a.cbz(true, X0);
    a.mov(true, TEMP2, X0);
    for i in (0..FTEMP).step_by(2) {
        a.ldp_q(i, i + 1, SP, 256 + i32::from(i) * 16);
    }
    for i in (0..30u8).step_by(2) {
        if i == 16 {
            // `x17` holds the resume target; only restore `x16` (scratch anyway, skipped cleanly).
            continue;
        }
        a.ldp_x(i, i + 1, SP, i32::from(i) * 8);
    }
    a.ldr(true, LR, SP, 30 * 8, TEMP);
    a.add_imm(true, SP, SP, size_of::<Frame>() as u32, false);
    a.br(TEMP2);

    a.land(leave_out);
    a.ldr(true, TEMP, SP, SP as i64 * 8, TEMP2);
    a.mov_sp(SP, TEMP);
    let out = a.here();
    if calls(s).is_some() {
        a.ldr(true, TEMP, SP, offset_of!(Base, stack) as i64, TEMP2);
        a.add_imm(true, SP, TEMP, 16, false);
    } else {
        a.add_imm(true, SP, SP, (FRAME + 16) as u32, false);
    }
    for i in 0..4u8 {
        a.ldp_d(8 + i * 2, 9 + i * 2, SP, 96 + i32::from(i) * 16);
    }
    for (i, &(r0, r1)) in SAVED_GPRS.iter().enumerate() {
        a.ldp_x(r0, r1, SP, i as i32 * 16);
    }
    a.add_imm(true, SP, SP, PROLOGUE_BYTES as u32, false);
    a.movz(true, X0, 0, 0);
    a.ret();

    // ---- Fast leave when no guest register is live (`Leave::Stop` without a map, and `compile_hook`) ----
    // Incoming: `x0` = pc, `w1` = tag, `w2` = reason, and the stack as `entry` left it.
    a.align(16);
    let leave_clean = a.here();
    if calls(s).is_none() {
        if s.layout.counts {
            a.ldr(true, TEMP, STATE, i64::from(s.layout.deadline), TEMP2);
            a.add(true, TEMP, TEMP, COUNT);
            a.str(8, TEMP, STATE, i64::from(s.layout.cycles), TEMP2);
        }
        a.str(8, X0, STATE, i64::from(s.layout.pc), TEMP2);
        a.imm(TEMP, NO_NEXT);
        a.str(8, TEMP, STATE, i64::from(s.layout.next), TEMP2);
        a.mov(true, X3, X0);
        a.ldr(true, X0, SP, i64::from(FRAME), TEMP2);
        a.imm(TEMP, write_clean_exit as *const () as u64);
        a.blr(TEMP);
        a.b_to(out);
    }

    // ---- Shared `Cast::FCut` slow stub ----
    // Input `x: u64` in `TEMP` (`x16`), output `u32` in `TEMP`. Preserves all other registers except `TEMP2`.
    a.align(16);
    let cut = a.here();
    a.stp_x_pre(X0, X1, SP, -16);
    a.ubfm(true, X0, TEMP, 52, 62); // exponent = (x >> 52) & 0x7ff
    a.imm(X1, 897);
    a.sub(false, X1, X1, X0); // shift = 897 - exponent (1..=23 for subnormals)
    a.sub_imm(false, TEMP2, X1, 1, false);
    a.cmp_imm(false, TEMP2, 23, false);
    let other = a.b_cc(Cc::Hs);
    // Subnormal f32.
    a.ubfm(true, X0, TEMP, 29, 51); // mantissa low 23 bits
    a.logic_const(Logic::Orr, false, X0, X0, 0x80_0000, TEMP2);
    a.shift_reg(Shift::Lsr, false, X0, X0, X1);
    a.shift_imm(Shift::Lsr, true, TEMP, TEMP, 32);
    a.logic_const(Logic::And, false, TEMP, TEMP, 0x8000_0000, TEMP2);
    let cut_done = a.b();
    a.land(other);
    a.ubfm(true, X0, TEMP, 29, 58); // (x >> 29) & 0x3fff_ffff
    a.shift_imm(Shift::Lsr, true, TEMP, TEMP, 32);
    a.logic_const(Logic::And, false, TEMP, TEMP, 0xc000_0000, TEMP2);
    a.land(cut_done);
    a.logic_shifted(Logic::Orr, false, TEMP, TEMP, X0, Shift::Lsl, 0);
    a.ldp_x_post(X0, X1, SP, 16);
    a.ret();

    // ---- Shared `FmaSingle` slow stub ----
    // Incoming: `a, b, c` (f64) at `[sp, #0], [sp, #8], [sp, #16]`. Output `f32` bits in `w16` (`TEMP`).
    a.align(16);
    let fma = a.here();
    // Save x0, x1 (16 bytes) and d0..d3 (32 bytes) -> 48 bytes (16-byte aligned).
    // Incoming `a, b, c` are at `sp + 48, 56, 64`.
    a.sub_imm(true, SP, SP, 48, false);
    a.stp_x(X0, X1, SP, 0);
    a.stp_d(0, 1, SP, 16);
    a.stp_d(2, 3, SP, 32);

    a.mrs_fpcr(X0);
    // Require RN (`RMode == 00`, bits 23:22) and no flush-to-zero (`FZ == 0`, bit 24) for lock-free TwoSum.
    a.tst_const(false, X0, (3 << 22) | (1 << 24), TEMP2);
    let slow0 = a.b_cc(Cc::Ne);
    a.ldst_uoff(8, true, false, true, true, FTEMP, SP, 48); // a
    a.ldst_uoff(8, true, false, true, true, 0, SP, 56); // b
    a.ldst_uoff(8, true, false, true, true, 3, SP, 64); // c
    a.fp(Fp::Mul, true, 1, FTEMP, 0); // u1 = a * b
    a.fmov_to_gpr(true, TEMP, 1);
    a.shift_imm(Shift::Lsl, true, TEMP, TEMP, 1);
    let u1_zero = a.cbz(true, TEMP);
    a.shift_imm(Shift::Lsr, true, TEMP, TEMP, 53);
    a.sub_imm(false, TEMP, TEMP, 54, false);
    a.cmp_imm(false, TEMP, 2045 - 54, false);
    let slow1 = a.b_cc(Cc::Hi);
    // u2 = a * b - u1 (`fnmsub FTEMP, FTEMP, d0, d1`).
    a.fma_scalar(true, true, true, FTEMP, FTEMP, 0, 1);
    a.fmov_to_gpr(true, TEMP, FTEMP);
    a.shift_imm(Shift::Lsl, true, TEMP, TEMP, 1);
    let slow2 = a.cbnz(true, TEMP);
    let u1_exact = a.b();

    a.land(u1_zero);
    a.fmov_to_gpr(true, TEMP, FTEMP);
    a.shift_imm(Shift::Lsl, true, TEMP, TEMP, 1);
    let a_zero = a.cbz(true, TEMP);
    a.fmov_to_gpr(true, TEMP, 0);
    a.shift_imm(Shift::Lsl, true, TEMP, TEMP, 1);
    let slow3 = a.cbnz(true, TEMP);
    a.land(a_zero);

    a.land(u1_exact);
    a.fmov_to_gpr(true, TEMP, 3);
    a.shift_imm(Shift::Lsl, true, TEMP, TEMP, 1);
    let c_zero = a.cbz(true, TEMP);
    a.shift_imm(Shift::Lsr, true, TEMP, TEMP, 53);
    a.sub_imm(false, TEMP, TEMP, 54, false);
    a.cmp_imm(false, TEMP, 2045 - 54, false);
    let slow4 = a.b_cc(Cc::Hi);
    a.land(c_zero);

    a.fp(Fp::Add, true, 2, 1, 3); // s = u1 + c
    a.fmov_to_gpr(true, TEMP, 2);
    a.ubfm(true, TEMP2, TEMP, 52, 62);
    a.sub_imm(false, TEMP2, TEMP2, 54, false);
    a.cmp_imm(false, TEMP2, 2045 - 54, false);
    let slow5 = a.b_cc(Cc::Hi);

    // Knuth TwoSum: s + e2 == u1 + c exactly.
    a.fp(Fp::Sub, true, 0, 2, 1); // v = s - u1
    a.fp(Fp::Sub, true, FTEMP, 2, 0); // s - v
    a.fp(Fp::Sub, true, 1, 1, FTEMP); // u1 - (s - v)
    a.fp(Fp::Sub, true, 3, 3, 0); // c - v
    a.fp(Fp::Add, true, 1, 1, 3); // e2
    a.fmov_to_gpr(true, TEMP2, 1);
    a.shift_imm(Shift::Lsl, true, X1, TEMP2, 1);
    let exact = a.cbz(true, X1);
    let odd = a.tbnz(TEMP, 0);
    a.logic_shifted(Logic::Eor, true, TEMP2, TEMP2, TEMP, Shift::Lsl, 0);
    let opp = a.tbnz(TEMP2, 63);
    a.add_imm(true, TEMP, TEMP, 1, false);
    let nudged = a.b();
    a.land(opp);
    a.sub_imm(true, TEMP, TEMP, 1, false);
    [nudged, odd, exact].into_iter().for_each(|f| a.land(f));
    a.fmov_from_gpr(true, FTEMP, TEMP);
    a.fcvt(false, FTEMP, FTEMP);
    a.fmov_to_gpr(false, TEMP, FTEMP);
    let fma_done = a.b();

    // Fallback: round-towards-zero (`RMode = 11`) with sticky `FPSR.IXC` (bit 4) -> round-to-odd.
    let slow_here = a.here();
    [slow0, slow1, slow2, slow3, slow4, slow5].into_iter().for_each(|f| a.patch(f, slow_here));
    a.ldst_uoff(8, true, false, true, true, FTEMP, SP, 48);
    a.ldst_uoff(8, true, false, true, true, 0, SP, 56);
    a.ldst_uoff(8, true, false, true, true, 1, SP, 64);
    a.mrs_fpsr(X1);
    a.logic_const(Logic::Orr, false, TEMP2, X0, 3 << 22, TEMP);
    a.msr_fpcr(TEMP2);
    a.logic_const(Logic::And, false, TEMP2, X1, !(1u64 << 4), TEMP);
    a.msr_fpsr(TEMP2);
    a.fma_scalar(false, false, true, FTEMP, FTEMP, 0, 1);
    a.mrs_fpsr(TEMP2);
    a.msr_fpcr(X0);
    a.logic_shifted(Logic::Orr, false, X1, X1, TEMP2, Shift::Lsl, 0);
    a.msr_fpsr(X1);
    a.ubfm(false, TEMP2, TEMP2, 4, 4); // IXC -> bit 0
    a.fmov_to_gpr(true, TEMP, FTEMP);
    a.logic_shifted(Logic::Orr, true, TEMP, TEMP, TEMP2, Shift::Lsl, 0);
    a.fmov_from_gpr(true, FTEMP, TEMP);
    a.fcvt(false, FTEMP, FTEMP);
    a.fmov_to_gpr(false, TEMP, FTEMP);

    a.land(fma_done);
    a.ldp_d(2, 3, SP, 32);
    a.ldp_d(0, 1, SP, 16);
    a.ldp_x(X0, X1, SP, 0);
    a.add_imm(true, SP, SP, 48, false);
    a.ret();

    // ---- Shared NaN-correction stub ----
    // Incoming: `Nan::code()` in `w16` (`TEMP`). Preserves `x0..x15`, `x30`, and updates `to` FP reg.
    a.align(16);
    let nan = a.here();
    // 512 bytes for `v0..v31` + 144 bytes for `x0..x15, x30, xzr` = 656 bytes (16-byte aligned).
    a.sub_imm(true, SP, SP, 656, false);
    for i in (0..32u8).step_by(2) {
        a.stp_q(i, i + 1, SP, i32::from(i) * 16);
    }
    a.add_imm(true, TEMP2, SP, 512, false);
    for i in (0..16u8).step_by(2) {
        a.stp_x(i, i + 1, TEMP2, i32::from(i) * 8);
    }
    a.str(8, LR, SP, 512 + 128, TEMP2);
    a.mov_sp(X0, SP);
    a.mov(false, X1, TEMP);
    a.imm(TEMP2, correct as *const () as u64);
    a.blr(TEMP2);
    for i in (0..32u8).step_by(2) {
        a.ldp_q(i, i + 1, SP, i32::from(i) * 16);
    }
    a.add_imm(true, TEMP2, SP, 512, false);
    for i in (0..16u8).step_by(2) {
        a.ldp_x(i, i + 1, TEMP2, i32::from(i) * 8);
    }
    a.ldr(true, LR, SP, 512 + 128, TEMP2);
    a.add_imm(true, SP, SP, 656, false);
    a.ret();

    // ---- Shared `search` stub (for `calls` mode) ----
    a.align(16);
    let start = a.here();
    if let (Some(place), Some(offset)) = (search_patch, calls(s)) {
        a.patch_u64(place, (mem_base + start) as u64);
        find(&mut a, s, offset, out);
    }

    // ---- Shared stateless `fast_store` stubs ----
    let mut emit_fast_store = |save_fp: bool| -> usize {
        a.align(16);
        let here = a.here();
        let Some(fast_fn) = s.quick.store else {
            return here;
        };
        // Save `x0..x15` (128 bytes) + `x30` (16 bytes), then `v0..v29` (480 bytes) if `save_fp`.
        let fp_bytes: i32 = if save_fp { 480 } else { 0 };
        let total: i32 = 144 + fp_bytes;
        a.sub_imm(true, SP, SP, total as u32, false);
        for i in (0..16u8).step_by(2) {
            a.stp_x(i, i + 1, SP, i32::from(i) * 8);
        }
        a.str(8, LR, SP, 128, TEMP2);
        if save_fp {
            for i in (0..FTEMP).step_by(2) {
                a.stp_q(i, i + 1, SP, 144 + i32::from(i) * 16);
            }
        }
        a.imm(X0, s.quick.user as u64);
        a.ldr(true, X1, SP, i64::from(total), TEMP2);
        a.ldr(true, X2, SP, i64::from(total + 8), TEMP2);
        a.ldr(false, X3, SP, i64::from(total + 16), TEMP2);
        a.imm(TEMP, fast_fn as *const () as u64);
        a.blr(TEMP);
        a.str(8, X0, SP, i64::from(total + 16), TEMP2);
        if save_fp {
            for i in (0..FTEMP).step_by(2) {
                a.ldp_q(i, i + 1, SP, 144 + i32::from(i) * 16);
            }
        }
        for i in (0..16u8).step_by(2) {
            a.ldp_x(i, i + 1, SP, i32::from(i) * 8);
        }
        a.ldr(true, LR, SP, 128, TEMP2);
        a.add_imm(true, SP, SP, total as u32, false);
        a.ret();
        here
    };
    let fast_store = emit_fast_store(true);
    let fast_store_int = emit_fast_store(false);

    let at = memory.add(&a.code);
    let entry = unsafe { std::mem::transmute::<*const u8, Enter>(at) };
    let [leave, leave_clean, cut, fma, nan, search, fast_store, fast_store_int] =
        [stub, leave_clean, cut, fma, nan, start, fast_store, fast_store_int].map(|x| at as usize + x);
    (Entry(entry), Stubs { leave, leave_clean, cut, fma, nan, search, fast_store, fast_store_int })
}

fn find(a: &mut Asm, s: &Setup, calls_off: i32, out: usize) {
    // Discard all call notes and restore `sp = &Base` and `lr = Base.code` (`stubs.search`).
    a.ldr(true, TEMP2, STATE, i64::from(calls_off), X1);
    a.mov_sp(SP, TEMP2);
    a.ldr(true, LR, SP, offset_of!(Base, code) as i64, X1);
    let late = s.layout.limit().map(|limit| {
        a.mov(true, TEMP, RETURN);
        a.ldr(true, X1, STATE, i64::from(limit), X2);
        a.cmp(true, SP, X1);
        a.b_cc(Cc::Lo)
    });
    let none = match s.layout.links.expect("there are no calls without links") {
        Links::Direct(links) => {
            if links.start != 0 {
                a.imm(X0, links.start.wrapping_neg());
                a.add(true, X0, X0, TEMP);
            } else {
                a.mov(true, X0, TEMP);
            }
            a.shift_imm(Shift::Ror, true, X0, X0, links.shift);
            a.cmp_const(true, X0, u64::from(links.count), X1);
            let beyond = a.b_cc(Cc::Hs);
            a.ldr(true, X1, STATE, i64::from(links.table), X2);
            a.ldst_reg(8, true, false, true, false, X0, X1, X0, Extend::Lsl, true);
            let empty = a.cbz(true, X0);
            a.br(X0);
            [Some(beyond), Some(empty)]
        }
        Links::Hashed(links) => {
            a.shift_imm(Shift::Lsr, true, X0, TEMP, links.shift);
            a.logic_const(Logic::And, false, X0, X0, (1u64 << links.bits) - 1, X1);
            a.ldr(true, X1, STATE, i64::from(links.table), X2);
            a.add_shifted(true, X0, X1, X0, Shift::Lsl, 4);
            a.ldr(true, X2, X0, offset_of!(Link, pc) as i64, X1);
            a.cmp(true, TEMP, X2);
            let other = a.b_cc(Cc::Ne);
            a.ldr(true, X0, X0, offset_of!(Link, code) as i64, X1);
            a.br(X0);
            [Some(other), None]
        }
    };
    none.into_iter().chain([late]).flatten().for_each(|f| a.land(f));
    a.str(8, TEMP, STATE, i64::from(s.layout.pc), X1);
    a.imm(X0, NO_NEXT);
    a.str(8, X0, STATE, i64::from(s.layout.next), X1);
    if s.layout.counts {
        a.ldr(true, X1, STATE, i64::from(s.layout.deadline), X2);
        a.add(true, COUNT, COUNT, X1);
        a.str(8, COUNT, STATE, i64::from(s.layout.cycles), X1);
    }
    a.ldr(true, X0, SP, offset_of!(Base, exit) as i64, X1);
    a.imm(X1, lost as *const () as u64);
    a.blr(X1);
    a.b_to(out);
}
