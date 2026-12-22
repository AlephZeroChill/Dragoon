//! Step 4's decoder: R4300 (MIPS III) integer code to Dragoon IR.
//!
//! Floating point, coprocessor 0 and the rare instructions end a region with [`INTERPRET`]: the emulator runs one
//! instruction itself (two, for a branch and its delay slot) and carries on.

mod lift;

use dragoon_ir::Guest;
use dragoon_ir::guest::*;
use dragoon_ir::ir::Type;
pub use lift::{Shape, lift};

/// The reason in `Leave::Stop` when the emulator must run the next instruction.
pub const INTERPRET: u32 = 0;

/// Index of the HI register. The general-purpose registers are 0 to 31.
pub const HI: u16 = 32;
/// Index of the LO register.
pub const LO: u16 = 33;
/// The only memory space so far: RDRAM through its cached, unmapped addresses.
pub const RDRAM: SpaceId = SpaceId(0);
/// Bytes of RDRAM.
pub const RDRAM_SIZE: u64 = 8 << 20;

/// The guest, for a state structure with the registers at `regs` (34 of 64 bits: the general-purpose ones, HI and LO) and
/// byte tables with one entry per 4 KiB page of RDRAM at `dirty` and `protect`.
pub fn guest(regs: u32, dirty: u32, protect: u32) -> Guest {
    let name = |i| match i {
        32 => "hi".into(),
        33 => "lo".into(),
        _ => format!("r{i}"),
    };
    Guest {
        regs: (0..34).map(|i| RegDesc { name: name(i), ty: Type::I64, offset: regs + i * 8 }).collect(),
        spaces: vec![Space {
            name: "rdram".into(),
            addr: Type::I64,
            check_mask: !(RDRAM_SIZE - 1),
            check_value: 0xffff_ffff_8000_0000,
            offset_mask: RDRAM_SIZE - 1,
            storage: Storage::HostWords,
            dirty: Some(ByteMap { offset: dirty, shift: 12 }),
            protect: Some(ByteMap { offset: protect, shift: 12 }),
        }],
        helpers: vec![],
    }
}
