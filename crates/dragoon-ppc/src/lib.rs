//! Step 6's first decoder: 32-bit PowerPC code, as Gekko, Broadway and Espresso run it, to Dragoon IR.
//!
//! It knows integer code, branches, floating point and paired singles. Everything else ends a region with [`INTERPRET`]:
//! the emulator runs one instruction itself and carries on.
//!
//! It is simpler than the hardware in these ways, which an emulator's interpreter has to copy:
//! - XER's summary overflow bit is taken to be 0. Instructions that may set it are left to the emulator.
//! - FPSCR is not kept. Numbers are rounded as the emulator has told the processor, which must be to nearest, because
//!   conversions to an integer do that. It also says whether very small results become zero.
//! - A NaN follows the IR's rule.
//! - `sync`, `eieio` and `isync` do nothing on a host that keeps the order of stores, and of loads, as x86-64 does. That is only
//!   right for code that needs no order between a store and a load. On an AArch64 host, each is a full barrier.
//!
//! Single-precision instructions round once, whatever is in their operands, and a second factor only counts with 25 bits,
//! as in the hardware. The emulator supplies the two estimates, see [`guest`].
//!
//! The format of a quantized access is in a register that hardly ever changes. A region is compiled for what is there at
//! that moment, and leaves with `Why::Guard` if it finds something else. The emulator has to compile it again then.
//!
//! An instruction that accesses memory several times starts again from the beginning if one of its accesses leaves the
//! region. Stores to plain memory then happen twice, with the same values.

mod decode;
mod lift;

use dragoon_ir::Guest;
use dragoon_ir::guest::*;
use dragoon_ir::ir::Type;
pub use lift::{DEAD_AT_CALL, DEAD_AT_RETURN, Liveness, lift, lift_with};

/// The reason in `Leave::Stop` when the emulator must run the next instruction.
pub const INTERPRET: u32 = 0;
/// The key of the assumption that floating-point instructions work, which MSR.FP says. Its value is 1.
pub const FLOATS: u64 = 0;

/// Index of the first half of floating-point register 0. The general-purpose registers are 0 to 31.
pub const PS0: u16 = 32;
/// Index of the second half of floating-point register 0. Single-precision results go to both halves.
pub const PS1: u16 = 64;
/// Index of the condition register's field 0. See [`field`].
pub const CR: u16 = 96;
/// Index of the link register.
pub const LR: u16 = 104;
/// Index of the count register.
pub const CTR: u16 = 105;
/// Index of XER's carry bit, 0 or 1.
pub const CA: u16 = 106;
/// Index of the first of 8 quantization registers.
pub const GQR: u16 = 107;
/// Index of the address that `lwarx` has reserved. [`NONE`] and other odd numbers mean that there is none.
pub const RESERVE: u16 = 115;
/// Index of what was there.
pub const RESERVED: u16 = 116;
/// Optional index of the machine state register (MSR), 32 bits.
pub const MSR: u16 = 117;
/// Optional index of a 32-bit flag that is nonzero while an external interrupt is pending.
pub const PENDING: u16 = 118;
/// See [`RESERVE`].
pub const NONE: u32 = 1;
/// The memory space.
pub const MEMORY: SpaceId = SpaceId(0);

/// Whether the host may change the order of loads, or of stores, as other threads see them. x86-64 does neither.
pub(crate) const WEAK: bool = cfg!(target_arch = "aarch64");

/// Where the emulator's state structure has what the guest needs, as byte offsets.
#[derive(Clone, Copy, Debug)]
pub struct Offsets {
    /// 32 general-purpose registers of 32 bits.
    pub gpr: u32,
    /// 32 floating-point registers of two doubles.
    pub fpr: u32,
    /// The condition register's 8 fields, 64 bits each.
    pub cr: u32,
    /// The link register, 32 bits.
    pub lr: u32,
    /// The count register, 32 bits.
    pub ctr: u32,
    /// XER's carry bit, 32 bits.
    pub ca: u32,
    /// The 8 quantization registers, 32 bits each.
    pub gqr: u32,
    /// The address that `lwarx` has reserved, 32 bits. See [`RESERVE`].
    pub reserve: u32,
    /// What was there, 32 bits.
    pub reserved: u32,
}

/// The guest, for a state structure with these offsets and this memory. Its addresses must have 32 bits.
///
/// It has two helpers that only compute something: what `fres` and `frsqrte` give for a number. Both get and return the
/// bits of a double. Single-precision instructions round the result.
pub fn guest(at: Offsets, memory: Space) -> Guest {
    assert_eq!(memory.addr, Type::I32);
    let reg = |i: u32| match i as u16 {
        LR => ("lr".into(), Type::I32, at.lr),
        CTR => ("ctr".into(), Type::I32, at.ctr),
        CA => ("ca".into(), Type::I32, at.ca),
        RESERVE => ("reserve".into(), Type::I32, at.reserve),
        RESERVED => ("reserved".into(), Type::I32, at.reserved),
        GQR.. => (format!("gqr{}", i - 107), Type::I32, at.gqr + (i - 107) * 4),
        CR.. => (format!("cr{}", i - 96), Type::I64, at.cr + (i - 96) * 8),
        PS1.. => (format!("f{}b", i - 64), Type::I64, at.fpr + (i - 64) * 16 + 8),
        PS0.. => (format!("f{}", i - 32), Type::I64, at.fpr + (i - 32) * 16),
        _ => (format!("r{i}"), Type::I32, at.gpr + i * 4),
    };
    Guest {
        regs: (0..117).map(reg).map(|(name, ty, offset)| RegDesc { name, ty, offset }).collect(),
        spaces: vec![memory],
        helpers: ["fres", "frsqrte"]
            .map(|name| Helper { name: name.into(), params: vec![Type::I64], ret: Some(Type::I64), writes: vec![] })
            .into(),
        ..Default::default()
    }
}

/// Like [`guest`], with the machine state register (`msr`) and an optional external-interrupt pending flag (`pending`)
/// so `mfmsr` and EE-only `mtmsr` run in compiled code.
pub fn guest_with_msr(at: Offsets, memory: Space, msr: u32, pending: Option<u32>) -> Guest {
    let mut g = guest(at, memory);
    g.regs.push(RegDesc { name: "msr".into(), ty: Type::I32, offset: msr });
    if let Some(offset) = pending {
        g.regs.push(RegDesc { name: "pending".into(), ty: Type::I32, offset });
    }
    g
}

/// A field of the condition register as four bits: less, greater, equal, and summary overflow or unordered.
///
/// In the state a field has 64 bits, so that comparing two numbers is one subtraction: it is less if bit 62 is set, greater
/// if the whole is more than 0 with a sign, and equal if the lower 32 bits are 0. Bit 59 without bit 60 is the last one.
pub fn field(x: u64) -> u32 {
    let bit = |b| u32::from(b);
    bit(x >> 62 & 1 != 0) << 3 | bit(x as i64 > 0) << 2 | bit(x as u32 == 0) << 1 | bit(x >> 59 & 3 == 1)
}

/// The opposite of [`field`].
pub fn from_field(bits: u32) -> u64 {
    let bit = |i: u32| u64::from(bits >> i & 1);
    (bit(2) ^ 1) << 63 | bit(3) << 62 | bit(0) << 59 | 1 << 32 | (bit(1) ^ 1)
}

#[test]
fn fields_survive() {
    (0..16).for_each(|x| assert_eq!(field(from_field(x)), x));
}
