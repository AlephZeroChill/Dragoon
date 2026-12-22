//! Step 4's decoder: R4300 (MIPS III) code to Dragoon IR.
//!
//! Coprocessor 0 and the rare instructions end a region with [`INTERPRET`]: the emulator runs one instruction itself
//! (two, for a branch and its delay slot) and carries on.
//!
//! Floating point is only compiled for the register layout most games use (`Status.FR` = 0). A region that needs it assumes
//! [`FLOATS`]. Arithmetic always rounds to nearest, whatever the guest's mode, and keeps no exception flags. Only
//! conversions to an integer follow the mode.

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
/// The key of the assumption that floating-point instructions can be compiled, which [`floats`] tells. Its value is 1.
pub const FLOATS: u64 = 0;
/// The only memory space so far: RDRAM through its cached, unmapped addresses.
pub const RDRAM: SpaceId = SpaceId(0);
/// Where the emulator's state structure has what the guest needs, as byte offsets.
#[derive(Clone, Copy, Debug)]
pub struct Offsets {
    /// The 32 general-purpose registers of 64 bits.
    pub regs: u32,
    /// HI, 64 bits.
    pub hi: u32,
    /// LO, 64 bits.
    pub lo: u32,
    /// 32 floating-point registers of 64 bits. Only the even ones are used, as pairs of 32 bits.
    pub fpr: u32,
    /// The floating-point control register, 32 bits.
    pub fcr31: u32,
    /// Which parts of RDRAM were written.
    pub dirty: ByteMap,
    /// Which parts of RDRAM need the slow path for stores. Games keep data next to code, so small parts pay.
    pub protect: ByteMap,
}

/// Whether [`FLOATS`] holds for this value of coprocessor 0's Status register: the floating-point unit may be used (CU1), and
/// it has 16 registers of 64 bits (FR).
pub fn floats(status: u32) -> bool {
    status >> 29 & 1 == 1 && status >> 26 & 1 == 0
}

/// The guest, for a state structure with these offsets and `ram` bytes of RDRAM, a power of two.
pub fn guest(at: Offsets, ram: u64) -> Guest {
    let reg = |i: u32| match i as u16 {
        HI => ("hi".into(), Type::I64, at.hi),
        LO => ("lo".into(), Type::I64, at.lo),
        FCR31 => ("fcr31".into(), Type::I32, at.fcr31),
        FPR.. => {
            let f = i - u32::from(FPR);
            (format!("f{f}"), Type::I32, at.fpr + (f & !1) * 8 + (f & 1) * 4)
        }
        _ => (format!("r{i}"), Type::I64, at.regs + i * 8),
    };
    Guest {
        regs: (0..67).map(reg).map(|(name, ty, offset)| RegDesc { name, ty, offset }).collect(),
        spaces: vec![Space {
            name: "rdram".into(),
            addr: Type::I64,
            check_mask: !(ram - 1),
            check_value: 0xffff_ffff_8000_0000,
            offset_mask: ram - 1,
            storage: Storage::HostWords,
            unaligned: false,
            margin: false,
            guarded: false,
            dirty: Some(at.dirty),
            protect: Some(at.protect),
        }],
        ..Default::default()
    }
}
