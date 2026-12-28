//! 64-bit Arm code (AArch64, version 8.0 as the Cortex-A57 runs it) to Dragoon IR, and an interpreter for it.
//!
//! The decoder knows integer code, branches, loads and stores, exclusives, scalar floating point and most of the
//! instructions on vectors. Everything else ends a region with [`INTERPRET`]: the emulator runs one instruction itself, for
//! which [`step`] is there, and carries on. System calls are among them.
//!
//! It is simpler than the hardware in these ways, and so is the interpreter:
//! - Numbers are rounded as the emulator has told the processor, which must be to nearest. FPSR gets no exceptions, and
//!   neither trapping nor default NaNs exist. If the guest asks FPCR for one of those, the emulator has to refuse or live
//!   with it. Whether tiny numbers become zero is up to what the emulator tells the processor as well.
//! - An exclusive store succeeds if memory still has the value that the exclusive load found, even if it has changed in
//!   between.
//! - A host that keeps the order of stores, and of loads, as x86-64 does, gets no code for barriers and ordered loads that ask
//!   for no more than that. An AArch64 host gets a full barrier for each of them.

// The helpers are called from compiled code.
#![allow(unsafe_code)]

mod decode;
mod float;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod host;
mod interpreter;
mod lift;
mod simd;
mod vector;

use dragoon_ir::Guest;
use dragoon_ir::guest::*;
use dragoon_ir::ir::Type;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub use host::Host;
pub use interpreter::{Memory, Registers, Step, step};
pub use lift::{FlagsAt, lift};

/// The reason in `Leave::Stop` when the emulator must run the next instruction.
pub const INTERPRET: u32 = 0;

/// Index of the stack pointer. The general-purpose registers are 0 to 30.
pub const SP: u16 = 31;
/// Index of vector register 0.
pub const V0: u16 = 32;
/// Index of the flags: negative, zero, carry and overflow.
pub const FLAGS: u16 = 64;
/// Index of FPCR.
pub const CONTROL: u16 = 68;
/// Index of FPSR.
pub const STATUS: u16 = 69;
/// Index of TPIDR_EL0.
pub const THREAD: u16 = 70;
/// Index of TPIDRRO_EL0.
pub const THREAD_READ_ONLY: u16 = 71;
/// Index of the address of the last exclusive load. [`NOTHING`] if there is none.
pub const EXCLUSIVE: u16 = 72;
/// Index of what was there.
pub const VALUE: u16 = 73;
/// No address of an exclusive load, because it is odd.
pub const NOTHING: u64 = !0;
/// The memory space.
pub const MEMORY: SpaceId = SpaceId(0);

/// Whether the host may change the order of loads, or of stores, as other threads see them. x86-64 does neither.
pub(crate) const WEAK: bool = cfg!(target_arch = "aarch64");

const CRC: HelperId = HelperId(0);
const ESTIMATE: HelperId = HelperId(1);
const CONVERT: HelperId = HelperId(2);

/// What the guest's helpers do, in order. They only compute something.
pub const HELPERS: [fn(u64, u64, u64) -> u64; 3] = [
    |how, crc, x| interpreter::crc(crc as u32, x, how as u32 & 0xff, how >> 8 != 0).into(),
    |how, x, _| if how & 2 != 0 { float::root_reciprocal(how & 1 != 0, x) } else { float::reciprocal(how & 1 != 0, x) },
    |how, x, _| float::convert(how as usize >> 2, how as usize & 3, x),
];

/// Where the emulator's state structure has what the guest needs, as byte offsets.
#[derive(Clone, Copy, Debug)]
pub struct Offsets {
    /// 31 general-purpose registers of 64 bits.
    pub x: u32,
    /// The stack pointer, 64 bits.
    pub sp: u32,
    /// 32 vector registers of 128 bits.
    pub v: u32,
    /// Four bytes that are 0 or 1: negative, zero, carry and overflow.
    pub flags: u32,
    /// FPCR, 32 bits.
    pub control: u32,
    /// FPSR, 32 bits.
    pub status: u32,
    /// TPIDR_EL0, 64 bits.
    pub thread: u32,
    /// TPIDRRO_EL0, 64 bits.
    pub thread_read_only: u32,
    /// The address of the last exclusive load, 64 bits. [`NOTHING`] if there is none. The emulator has to start with that,
    /// and to set it whenever another thread gets the processor.
    pub exclusive: u32,
    /// What was there, 128 bits.
    pub value: u32,
}

/// The guest, for a state structure with these offsets and this memory. Its addresses must have 64 bits.
pub fn guest(at: Offsets, memory: Space) -> Guest {
    assert_eq!(memory.addr, Type::I64);
    let reg = |i: u16| {
        let n = u32::from(i);
        match i {
            VALUE => ("value".into(), Type::I64, at.value),
            EXCLUSIVE => ("exclusive".into(), Type::I64, at.exclusive),
            THREAD_READ_ONLY => ("tpidrro".into(), Type::I64, at.thread_read_only),
            THREAD => ("tpidr".into(), Type::I64, at.thread),
            STATUS => ("fpsr".into(), Type::I32, at.status),
            CONTROL => ("fpcr".into(), Type::I32, at.control),
            FLAGS.. => (["n", "z", "c", "v"][n as usize - 64].into(), Type::I1, at.flags + n - 64),
            V0.. => (format!("v{}", n - 32), Type::V128, at.v + (n - 32) * 16),
            SP => ("sp".into(), Type::I64, at.sp),
            _ => (format!("x{n}"), Type::I64, at.x + n * 8),
        }
    };
    Guest {
        regs: (0..=VALUE).map(reg).map(|(name, ty, offset)| RegDesc { name, ty, offset }).collect(),
        spaces: vec![memory],
        helpers: [("crc", 3), ("estimate", 2), ("convert", 2)]
            .map(|(name, n)| Helper {
                name: name.into(),
                params: vec![Type::I64; n],
                ret: Some(Type::I64),
                writes: vec![],
            })
            .into(),
        nan: NanRule::Signaling,
    }
}
