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

/// A byte table with one entry per `1 << shift` bytes of a memory space.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ByteMap {
    /// Byte offset of the table from the emulator's state structure.
    pub offset: u32,
    /// log2 of the bytes each entry covers.
    pub shift: u8,
}

/// A guest memory space and its fast path. An access takes the fast path when it is naturally aligned and
/// `address & check_mask == check_value`; it then touches host memory at `address & offset_mask`. Every other access
/// goes to the emulator's slow path.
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
    /// Entries set to 1 by every fast store.
    pub dirty: Option<ByteMap>,
    /// Entries that send a store to the slow path when nonzero.
    pub protect: Option<ByteMap>,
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
