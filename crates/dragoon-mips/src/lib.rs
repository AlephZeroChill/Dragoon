//! Step 4's decoder: R4300 (MIPS III) code to Dragoon IR.
//!
//! Coprocessor 0 and the rare instructions end a region with [`INTERPRET`]: the emulator runs one instruction itself
//! (two, for a branch and its delay slot) and carries on.
//!
//! Floating point is only compiled for the register layout most games use (`Status.FR` = 0). A region that needs it checks
//! that once, at its entry. Rounding is always to nearest, and no exception flags are kept.

mod lift;

use dragoon_ir::Guest;
use dragoon_ir::guest::*;
use dragoon_ir::ir::Type;
pub use lift::lift;

/// The reason in `Leave::Stop` when the emulator must run the next instruction.
pub const INTERPRET: u32 = 0;

/// Index of the HI register. The general-purpose registers are 0 to 31.
pub const HI: u16 = 32;
/// Index of the LO register.
pub const LO: u16 = 33;
/// Index of the first floating-point register. There are 32 of 32 bits: an even one and the next hold a double.
pub const FPR: u16 = 34;
/// Index of the floating-point control register.
pub const FCR31: u16 = 66;
/// Index of coprocessor 0's Status register.
pub const STATUS: u16 = 67;
/// The only memory space so far: RDRAM through its cached, unmapped addresses.
pub const RDRAM: SpaceId = SpaceId(0);
/// Bytes of RDRAM.
pub const RDRAM_SIZE: u64 = 8 << 20;

/// Where the emulator's state structure has what the guest needs, as byte offsets.
#[derive(Clone, Copy, Debug)]
pub struct Offsets {
    /// 34 registers of 64 bits: the general-purpose ones, HI and LO.
    pub regs: u32,
    /// 32 floating-point registers of 64 bits. Only the even ones are used, as pairs of 32 bits.
    pub fpr: u32,
    /// The floating-point control register, 32 bits.
    pub fcr31: u32,
    /// Coprocessor 0's Status register, 32 bits.
    pub status: u32,
    /// A byte for each 4 KiB page of RDRAM: whether it was written.
    pub dirty: u32,
    /// A byte for each 4 KiB page of RDRAM: whether stores need the slow path.
    pub protect: u32,
}

/// The guest, for a state structure with these offsets.
pub fn guest(at: Offsets) -> Guest {
    let Offsets { dirty, protect, .. } = at;
    let reg = |i: u32| match i as u16 {
        HI => ("hi".into(), Type::I64, at.regs + 256),
        LO => ("lo".into(), Type::I64, at.regs + 264),
        FCR31 => ("fcr31".into(), Type::I32, at.fcr31),
        STATUS => ("status".into(), Type::I32, at.status),
        FPR.. => {
            let f = i - u32::from(FPR);
            (format!("f{f}"), Type::I32, at.fpr + (f & !1) * 8 + (f & 1) * 4)
        }
        _ => (format!("r{i}"), Type::I64, at.regs + i * 8),
    };
    let table = |offset: u32| ByteMap { base: Base::State, offset: offset as i32, shift: 12 };
    Guest {
        regs: (0..68).map(reg).map(|(name, ty, offset)| RegDesc { name, ty, offset }).collect(),
        spaces: vec![Space {
            name: "rdram".into(),
            addr: Type::I64,
            check_mask: !(RDRAM_SIZE - 1),
            check_value: 0xffff_ffff_8000_0000,
            offset_mask: RDRAM_SIZE - 1,
            storage: Storage::HostWords,
            unaligned: false,
            dirty: Some(table(dirty)),
            protect: Some(table(protect)),
        }],
        helpers: vec![],
    }
}
