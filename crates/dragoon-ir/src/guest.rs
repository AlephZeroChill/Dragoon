//! What an emulator tells Dragoon about its guest. Plain data: it crosses the C API unchanged.

use crate::ir::Type;

/// A guest register, by its index in [`Guest::regs`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Reg(pub u16);

/// A memory space, by its index in [`Guest::spaces`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SpaceId(pub u8);

/// A runtime helper, by its index in [`Guest::helpers`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct HelperId(pub u16);

/// One guest register. Anything the guest can observe and a region may change belongs here, not only the
/// general-purpose registers. The pc and the pending branch of a delay slot are not among them: exits carry those.
#[derive(Clone, Debug)]
pub struct RegDesc {
    /// Display name, used only when printing.
    pub name: String,
    /// The register's type. It is stored in the guest state with this type's size.
    pub ty: Type,
    /// Byte offset in the emulator's state structure.
    pub offset: u32,
}

/// How a memory space's bytes sit in host memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Storage {
    /// Guest byte `a` is host byte `a`.
    Bytes,
    /// The guest is big-endian and each aligned 32-bit word is kept in host order, so on a little-endian host guest
    /// byte `a` is host byte `a ^ 3`.
    HostWords,
}

/// What an offset counts from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Base {
    /// The emulator's state structure.
    State,
    /// The memory space's first byte in host memory, for tables that several guest cores share.
    Memory,
}

/// A byte table with one entry per `1 << shift` bytes of a memory space.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ByteMap {
    /// What `offset` counts from.
    pub base: Base,
    /// Byte offset of the table.
    pub offset: i32,
    /// log2 of the bytes each entry covers.
    pub shift: u8,
}

impl ByteMap {
    /// Offsets in `lo..hi` that together lie in every entry the range touches, if `lo` is where a multiple of `align` is.
    pub fn points(self, lo: i32, hi: i32, align: u8) -> impl Iterator<Item = i32> {
        // A range no longer than its alignment lies in one entry.
        let end = if hi - lo <= i32::from(align) { lo } else { hi - 1 };
        (lo..end).step_by(1 << self.shift).chain([end])
    }
}

/// A guest memory space and its fast path. An access takes the fast path when `address & check_mask == check_value` and
/// it is naturally aligned, unless `unaligned` says that does not matter. It then touches host memory from
/// `address & offset_mask` on. Every other access goes to the emulator's slow path.
#[derive(Clone, Debug)]
pub struct Space {
    /// Display name, used only when printing.
    pub name: String,
    /// Type of an address.
    pub addr: Type,
    /// Address bits that decide whether the access is plain memory.
    pub check_mask: u64,
    /// What those bits must be.
    pub check_value: u64,
    /// Address bits that select the byte.
    pub offset_mask: u64,
    /// Byte layout in host memory.
    pub storage: Storage,
    /// Whether fast accesses may start anywhere. Only for [`Storage::Bytes`]. One at the very end reaches up to 7 bytes
    /// beyond plain memory, and one entry beyond the tables, so the emulator must have something there.
    pub unaligned: bool,
    /// Entries set to 1 by every fast store.
    pub dirty: Option<ByteMap>,
    /// Entries that send a store to the slow path when nonzero.
    pub protect: Option<ByteMap>,
}

impl Space {
    /// The size of plain memory if it is one piece without mirrors, starts at a multiple of its size and has no more than
    /// 4 GiB. Only such spaces can have [`Op::Check`](crate::ir::Op::Check)s.
    pub fn piece(&self) -> Option<u64> {
        let last = self.addr.cut(!self.check_mask);
        let whole = last & (last.wrapping_add(1) | self.check_value | !self.offset_mask) == 0;
        (whole && last <= u32::MAX.into() && last != self.addr.cut(u64::MAX)).then_some(last + 1)
    }

    /// Whether every address is plain memory, repeating every `offset_mask + 1` bytes, and accesses may start anywhere. No
    /// address needs a check then, and an [`Op::Check`](crate::ir::Op::Check) can only be for the tables.
    pub fn open(&self) -> bool {
        let last = self.offset_mask;
        self.unaligned && self.check_mask == 0 && last & last.wrapping_add(1) == 0 && last <= u32::MAX.into()
    }

    /// What the address of an access of this many bytes must be a multiple of.
    pub fn align(&self, bytes: u8) -> u8 {
        if self.unaligned { 1 } else { bytes }
    }

    /// Where `addr` is, as an offset from the start of plain memory, if it is in there.
    pub fn plain(&self, addr: u64) -> Option<u64> {
        (addr & self.check_mask == self.check_value).then_some(addr & self.offset_mask)
    }
}

/// A function in the emulator that compiled code may call.
#[derive(Clone, Debug)]
pub struct Helper {
    /// Display name, used only when printing.
    pub name: String,
    /// Argument types.
    pub params: Vec<Type>,
    /// Result type.
    pub ret: Option<Type>,
    /// Registers the helper may change. It may read all of them.
    pub writes: Vec<Reg>,
}

/// A guest description. One is shared by every region of a guest.
#[derive(Clone, Default, Debug)]
pub struct Guest {
    /// The registers.
    pub regs: Vec<RegDesc>,
    /// The memory spaces.
    pub spaces: Vec<Space>,
    /// The helpers.
    pub helpers: Vec<Helper>,
}

impl Guest {
    /// The type of `r`.
    pub fn reg_type(&self, r: Reg) -> Type {
        self.regs[r.0 as usize].ty
    }
}
