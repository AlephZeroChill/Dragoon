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
    /// Address 0 of the emulator: the table always has the same place. Only for a [`flat`](Space::flat) space, whose addresses
    /// are too large for the others. Entry 0 may then lie below address 0, where nothing is.
    Zero,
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
    /// How many bytes after its own an entry stands for as well. Only for dirty marks, and less than an entry's own bytes. A
    /// small access or a group of them then has one mark, wherever it starts.
    pub beyond: u16,
}

impl ByteMap {
    /// Offsets in `lo..hi` whose entries together stand for the whole range, if `lo` is where a multiple of `align` is.
    pub fn points(self, lo: i32, hi: i32, align: u8) -> impl Iterator<Item = i32> {
        // A range no longer than its alignment lies in one entry.
        let end = if hi - lo <= i32::from(align) { lo } else { (hi - 1 - i32::from(self.beyond)).max(lo) };
        (lo..end).step_by(1 << self.shift).chain([end])
    }
}

/// How far host memory must be guarded on both sides of the start of plain memory. It is enough for everything that is
/// [`near`].
pub const REACH: u64 = 6 << 30;

/// Whether an access that leaves a wrong address to a fault may have this base and offset. The base is a sign-extended
/// 32-bit number, or at most 32 MiB away from one, and the offset is less than 1 GiB. Two such numbers are less than 4 GiB
/// apart, so the address is always within [`REACH`].
pub fn near(base: u64, offset: i32) -> bool {
    let (most, slack) = (1 << 31, 32 << 20);
    base.wrapping_add(most + slack) < 2 * (most + slack) && offset.unsigned_abs() < 1 << 30
}

/// How far an access may reach beyond a window with a [`margin`](Space::margin).
pub const MARGIN: i32 = 64 << 10;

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
    /// beyond plain memory, or 15 if it is a vector, and one entry beyond the tables, so the emulator must have something there.
    pub unaligned: bool,
    /// Whether an address may leave the window instead of going round to its other end, by up to [`MARGIN`] bytes. Either host
    /// memory has the same there as at the other end, or no guest does this. Only for an [`open`](Self::open) space with all
    /// 32-bit addresses.
    pub margin: bool,
    /// Whether nothing but plain memory can be reached from an address near it: from [`REACH`] bytes before its start to as
    /// many after it, touching anything else in host memory faults, and the emulator sends such faults to the slow path.
    /// Merged checks then leave wrong addresses to the processor. Only for some spaces: see [`Self::guardable`].
    pub guarded: bool,
    /// Entries set to 1 by every fast store. In a [`flat`](Self::flat) space, the emulator has to have one for every address
    /// the guest may write to.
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
        (whole && last <= u32::MAX.into() && last != self.addr.cut(u64::MAX)).then(|| last + 1)
    }

    /// Whether every address is plain memory, repeating every `offset_mask + 1` bytes, and accesses may start anywhere. That
    /// is up to 4 GiB, or all 64-bit addresses. No address needs a check then, and an [`Op::Check`](crate::ir::Op::Check) can
    /// only be for the tables.
    pub fn open(&self) -> bool {
        let last = self.offset_mask;
        let size = last <= u32::MAX.into() || last == u64::MAX;
        self.unaligned && self.check_mask == 0 && last & last.wrapping_add(1) == 0 && size
    }

    /// Whether the guest has the emulator's own addresses: the space is [`open`](Self::open) with all 64-bit ones. An address
    /// needs no work at all then, and the emulator answers for those that are wrong.
    pub fn flat(&self) -> bool {
        self.open() && self.offset_mask == u64::MAX
    }

    /// Whether an access may have an address this far from one in the window, wherever that is.
    pub fn in_margin(&self, offset: i32) -> bool {
        // It also needs room for itself.
        self.margin && offset.unsigned_abs() < MARGIN as u32 - 16
    }

    /// Whether the space can be [`guarded`](Self::guarded): its plain memory is one piece (`check_value` a sign-extended
    /// 32-bit number for 64-bit addresses, or at most `0x8000_0000` for 32-bit addresses), and its tables are in the state.
    /// They have entries for 4 GiB then.
    pub fn guardable(&self) -> bool {
        let tables = [self.dirty, self.protect];
        let ok_addr = match self.addr {
            Type::I64 => i32::try_from(self.check_value as i64).is_ok(),
            Type::I32 => i32::try_from(-(self.check_value as i64)).is_ok(),
            _ => false,
        };
        ok_addr
            && self.piece().is_some()
            && self.check_value & self.offset_mask == 0
            && tables.iter().flatten().all(|t| t.base == Base::State)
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

/// Which NaN floating-point arithmetic gives.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum NanRule {
    /// The first operand that is NaN, made quiet, or else the negative default NaN. The factors of a multiply-add count
    /// before the number that is added. The backend's processor does this by itself, so it costs nothing.
    #[default]
    First,
    /// The first operand that is a signaling NaN, made quiet, or else the first that is a quiet one, or else the positive
    /// default NaN. The number that is added counts before the factors of a multiply-add. But if it is a quiet NaN and the
    /// factors are zero and infinity, the result is the default NaN.
    Signaling,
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
    /// Which NaN floating-point arithmetic gives.
    pub nan: NanRule,
}

impl Guest {
    /// The type of `r`.
    pub fn reg_type(&self, r: Reg) -> Type {
        self.regs[r.0 as usize].ty
    }
}
