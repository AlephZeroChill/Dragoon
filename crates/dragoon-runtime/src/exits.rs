//! Compact, O(1) random-access, base-delta encoded exit tables shared by native backends.
//!
//! Each region's cold exits are packed into one flat byte buffer (`data`) indexed by a compact
//! per-exit offset table (`u16` when the buffer fits in 64 KiB, `u32` otherwise).
//!
//! - Every exit decodes in O(1) with zero chunk walks, zero stack buffers, and zero heap
//!   allocations.
//! - Constant PCs are zigzag-delta encoded relative to the region's `base_pc`; `next` and call
//!   return targets are delta encoded relative to the exit's own PC.
//! - Register maps either reference a recent inline full base map directly (exact reuse), apply
//!   a bitmask-filtered base map + delta additions/updates (each live register visited once with
//!   no stale reads), or store a new inline full map when smaller.

use dragoon_ir::Type;
use dragoon_ir::ir::Access;
use std::mem::size_of_val;

/// Mask separating the guest register index from the upper 2-bit extension part (`EXTENDED`).
pub const REG_MASK: u16 = (1 << 14) - 1;
/// Shift to extract the 2-bit extension part (`0..=2`).
pub const PART_SHIFT: u32 = 14;

/// Where a value lives at an exit: physical register, spill slot, or inline constant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loc {
    /// Physical register or spill slot (backend-specific numbering, `< 0x8000`).
    Slot(u16),
    /// Inline 64-bit constant.
    Const64(u64),
    /// Inline 128-bit vector constant (only for `V128` guest registers with `part == 0`).
    Const128(u128),
}

/// What a cold exit is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Unconditional branch to another region.
    Jump,
    /// Guest call with its expected return address.
    Call(Loc),
    /// Guest return.
    Return,
    /// Explicit stop with an emulator-defined reason code.
    Stop(u32),
    /// Cycle deadline or stop-byte poll triggered.
    Deadline,
    /// Failed guard or non-resuming wide memory access.
    Guard,
    /// Failed merged memory check.
    Check,
    /// Slow-path guest memory load that may resume.
    Load {
        /// Memory space, width, byte order, and signedness.
        acc: Access,
        /// IR destination type of the loaded value.
        to: Type,
        /// Base address location.
        base: Loc,
        /// Constant displacement added to `base`.
        offset: i32,
        /// Physical register receiving the loaded value on resume.
        result: u16,
    },
    /// Slow-path guest memory store that may resume.
    Store {
        /// Memory space, width, and byte order.
        acc: Access,
        /// Base address location.
        base: Loc,
        /// Constant displacement added to `base`.
        offset: i32,
        /// Stored value location.
        value: Loc,
    },
}

/// One exit's fields, used for both packing and decoding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry {
    /// Why the region left compiled code.
    pub kind: Kind,
    /// Guest program counter before the exiting instruction.
    pub pc: Loc,
    /// Pending delay-slot target PC, if any.
    pub next: Option<Loc>,
    /// Cycles executed before the exit that are not yet in the counter.
    pub cycles: u32,
    /// Whether the region already released its extra stack frame before exiting.
    pub done: bool,
    /// Whether this exit belongs to a faulting guarded memory access.
    pub faults: bool,
    /// Byte offset from the start of the region where a resuming slow path continues.
    pub resume: u32,
}

#[derive(Debug)]
enum Offsets {
    U16(Box<[u16]>),
    U32(Box<[u32]>),
}

impl Offsets {
    #[inline]
    fn get(&self, index: usize) -> usize {
        if index == 0 {
            return 0;
        }
        match self {
            Self::U16(v) => usize::from(v[index - 1]),
            Self::U32(v) => v[index - 1] as usize,
        }
    }

    fn heap_size(&self) -> usize {
        match self {
            Self::U16(v) => size_of_val(&**v),
            Self::U32(v) => size_of_val(&**v),
        }
    }
}

/// Packed exit tables for a compiled region.
#[derive(Debug)]
pub struct PackedExits {
    /// First constant PC in the region, used as the delta reference for all constant PCs.
    base_pc: u64,
    /// Byte offset into `data` for exit `1..` (exit 0 always starts at offset 0).
    offsets: Offsets,
    /// Flat compressed exit stream.
    data: Box<[u8]>,
}

const LOC_SMALL_MIN: i64 = -16;
const LOC_SMALL_MAX: i64 = 107;
const LOC_SLOT_INLINE_MAX: u16 = 127;
const LOC_TAG_SLOT: u8 = 0xfc;
const LOC_TAG_CONST_VAR: u8 = 0xfd;
const LOC_TAG_CONST_RAW: u8 = 0xfe;
const LOC_TAG_CONST_128: u8 = 0xff;

impl PackedExits {
    /// Packs `exits` (each paired with its register map slice, strictly sorted by register index)
    /// into a compact O(1)-indexed table.
    pub fn pack<'a>(exits: impl ExactSizeIterator<Item = (Entry, &'a [(u16, Loc)])>) -> Self {
        let count = exits.len();
        if count == 0 {
            return Self { base_pc: 0, offsets: Offsets::U16(Box::new([])), data: Box::new([]) };
        }
        let mut items = Vec::with_capacity(count);
        let mut base_pc = None;
        for (entry, map) in exits {
            if base_pc.is_none()
                && let Loc::Const64(pc) = entry.pc
            {
                base_pc = Some(pc);
            }
            items.push((entry, map));
        }
        let base_pc = base_pc.unwrap_or(0);

        let mut offsets = Vec::with_capacity(count.saturating_sub(1));
        let mut data = Vec::with_capacity(count * 10);
        let mut full_buf = Vec::with_capacity(64);
        let mut delta_buf = Vec::with_capacity(64);
        let mut updated = Vec::with_capacity(16);

        // Up to 4 recent inline full maps stored in `data`, available as 1-hop bases for following exits.
        let mut bases: [(usize, &[(u16, Loc)]); 4] = [(0, &[]); 4];
        let mut num_bases = 0usize;
        let mut next_base = 0usize;
        let mut best_updated = Vec::with_capacity(16);

        for (i, &(entry, map)) in items.iter().enumerate() {
            let exit_off = data.len();
            if i > 0 {
                offsets.push(u32::try_from(exit_off).expect("exit table exceeds 4 GiB"));
            }

            // Decide register map mode before writing the header byte.
            let mut exact_back = 0usize;
            let map_mode = if map.is_empty() {
                0u8
            } else if let Some(back) =
                bases[..num_bases].iter().find_map(|&(off, bmap)| (bmap == map).then_some(exit_off - off))
            {
                exact_back = back;
                1u8
            } else {
                // Find the single base map with the fewest changed/added entries (no encoding yet).
                let mut best: Option<(usize, usize, u64)> = None;
                for &(off, bmap) in &bases[..num_bases] {
                    if bmap.len() > 64 {
                        continue;
                    }
                    let skip_mask = diff_against_base(bmap, map, &mut updated);
                    // Promote a fresh full base if the delta is getting long or close to a full map.
                    if updated.len() > 4 || updated.len() >= map.len() {
                        continue;
                    }
                    let score = updated.len() * 2 + usize::from(skip_mask != 0);
                    if best.is_none_or(|(s, _, _)| score < s) {
                        best = Some((score, exit_off - off, skip_mask));
                        std::mem::swap(&mut best_updated, &mut updated);
                        if score <= 2 {
                            break;
                        }
                    }
                }
                if let Some((score, back, skip_mask)) = best {
                    delta_buf.clear();
                    encode_base_delta(&mut delta_buf, back, skip_mask, &best_updated);
                    // Fast path: clearly beats full (~2 bytes/entry) without encoding `full_buf`.
                    if score + 4 < map.len() * 2 {
                        2u8
                    } else {
                        full_buf.clear();
                        encode_full_map(&mut full_buf, map);
                        if delta_buf.len() + 2 < full_buf.len() { 2u8 } else { 3u8 }
                    }
                } else {
                    full_buf.clear();
                    encode_full_map(&mut full_buf, map);
                    3u8
                }
            };

            // Header byte: [map_mode:2][has_next:1][has_cycles:1][tag:4].
            let tag = encode_tag(&entry.kind, entry.done, entry.faults);
            let header =
                (map_mode << 6) | (u8::from(entry.next.is_some()) << 5) | (u8::from(entry.cycles != 0) << 4) | tag;
            data.push(header);
            if tag == 15 {
                let raw = raw_kind(&entry.kind);
                data.push(raw | (u8::from(entry.done) << 4) | (u8::from(entry.faults) << 5));
            }

            // PC (relative to `base_pc`).
            put_pc(&mut data, entry.pc, base_pc);
            let local_ref = match entry.pc {
                Loc::Const64(pc) => pc,
                _ => base_pc,
            };

            // Optional next PC (relative to `local_ref`).
            if let Some(next) = entry.next {
                put_pc(&mut data, next, local_ref);
            }

            // Optional pending cycles.
            if entry.cycles != 0 {
                put_uleb(&mut data, u64::from(entry.cycles));
            }

            // Kind-specific payload.
            match entry.kind {
                Kind::Jump | Kind::Return | Kind::Deadline | Kind::Guard | Kind::Check => {}
                Kind::Call(target) => put_pc(&mut data, target, local_ref),
                Kind::Stop(code) => put_uleb(&mut data, u64::from(code)),
                Kind::Load { acc, to, base, offset, result } => {
                    put_access(&mut data, acc, Some(to));
                    put_loc(&mut data, base);
                    put_uleb(&mut data, u64::from(zigzag_i32(offset)));
                    put_uleb(&mut data, u64::from(result));
                    put_uleb(&mut data, u64::from(entry.resume));
                }
                Kind::Store { acc, base, offset, value } => {
                    put_access(&mut data, acc, None);
                    put_loc(&mut data, base);
                    put_uleb(&mut data, u64::from(zigzag_i32(offset)));
                    put_loc(&mut data, value);
                    put_uleb(&mut data, u64::from(entry.resume));
                }
            }

            // Register map payload.
            match map_mode {
                0 => {}
                1 => put_uleb(&mut data, exact_back as u64),
                2 => data.extend_from_slice(&delta_buf),
                _ => {
                    bases[next_base] = (data.len(), map);
                    next_base = (next_base + 1) % bases.len();
                    num_bases = (num_bases + 1).min(bases.len());
                    data.extend_from_slice(&full_buf);
                }
            }
        }

        let offsets = if offsets.last().copied().unwrap_or(0) <= u32::from(u16::MAX) {
            Offsets::U16(offsets.into_iter().map(|x| x as u16).collect())
        } else {
            Offsets::U32(offsets.into_boxed_slice())
        };
        Self { base_pc, offsets, data: data.into_boxed_slice() }
    }

    /// Decodes exit `index` in O(1), invoking `visit(reg_and_part, loc)` once for each live dirty
    /// register in the exit's map with zero allocations.
    #[inline]
    pub fn decode(&self, index: usize, mut visit: impl FnMut(u16, Loc)) -> Entry {
        let exit_off = self.offsets.get(index);
        let mut cur = &self.data[exit_off..];

        let header = read_u8(&mut cur);
        let tag = header & 0x0f;
        let has_cycles = header & 0x10 != 0;
        let has_next = header & 0x20 != 0;
        let map_mode = header >> 6;

        let (raw, done, faults) = if tag == 15 {
            let b = read_u8(&mut cur);
            (b & 0x0f, b & 0x10 != 0, b & 0x20 != 0)
        } else {
            decode_tag(tag)
        };

        let pc = get_pc(&mut cur, self.base_pc);
        let local_ref = match pc {
            Loc::Const64(addr) => addr,
            _ => self.base_pc,
        };
        let next = has_next.then(|| get_pc(&mut cur, local_ref));
        let cycles = if has_cycles { get_uleb(&mut cur) as u32 } else { 0 };

        let mut resume = 0u32;
        let kind = match raw {
            0 => Kind::Jump,
            1 => Kind::Call(get_pc(&mut cur, local_ref)),
            2 => Kind::Return,
            3 => Kind::Stop(get_uleb(&mut cur) as u32),
            4 => Kind::Deadline,
            5 => Kind::Guard,
            6 => Kind::Check,
            7 => {
                let (acc, to) = get_access(&mut cur, true);
                let base = get_loc(&mut cur);
                let offset = unzigzag_i32(get_uleb(&mut cur) as u32);
                let result = get_uleb(&mut cur) as u16;
                resume = get_uleb(&mut cur) as u32;
                Kind::Load { acc, to, base, offset, result }
            }
            8 => {
                let (acc, _) = get_access(&mut cur, false);
                let base = get_loc(&mut cur);
                let offset = unzigzag_i32(get_uleb(&mut cur) as u32);
                let value = get_loc(&mut cur);
                resume = get_uleb(&mut cur) as u32;
                Kind::Store { acc, base, offset, value }
            }
            _ => unreachable!("invalid exit kind tag"),
        };

        // Decode up to two slices (base map + optional delta entries) through one loop so the caller's
        // register-write closure is emitted only once.
        let mut streams: [(&[u8], usize, u64); 2] = [(&[], 0, 0); 2];
        let mut num_streams = 0usize;
        match map_mode {
            0 => {}
            1 => {
                let back = get_uleb(&mut cur) as usize;
                let mut base = &self.data[exit_off - back..];
                let n = get_uleb(&mut base) as usize;
                streams[0] = (base, n, 0);
                num_streams = 1;
            }
            2 => {
                let back = get_uleb(&mut cur) as usize;
                let head = get_uleb(&mut cur);
                let has_skip = head & 1 != 0;
                let updated_len = (head >> 1) as usize;
                let skip_mask = if has_skip { get_uleb(&mut cur) } else { 0 };
                let mut base = &self.data[exit_off - back..];
                let base_n = get_uleb(&mut base) as usize;
                streams[0] = (base, base_n, skip_mask);
                streams[1] = (cur, updated_len, 0);
                num_streams = 2;
            }
            _ => {
                let n = get_uleb(&mut cur) as usize;
                streams[0] = (cur, n, 0);
                num_streams = 1;
            }
        }
        for &(mut src, n, skip_mask) in &streams[..num_streams] {
            let mut prev_reg = 0u16;
            for idx in 0..n {
                let v = get_uleb(&mut src);
                let part = (v & 3) as u16;
                let reg = prev_reg + (v >> 2) as u16;
                let loc = get_loc(&mut src);
                prev_reg = reg + 1;
                if skip_mask == 0 || idx >= 64 || (skip_mask >> idx) & 1 == 0 {
                    visit(reg | (part << PART_SHIFT), loc);
                }
            }
        }

        Entry { kind, pc, next, cycles, done, faults, resume }
    }

    /// Heap memory owned by this packed table, in bytes (excluding `size_of_val(self)`).
    pub fn heap_size(&self) -> usize {
        self.offsets.heap_size() + size_of_val(&*self.data)
    }
}

#[inline]
fn raw_kind(k: &Kind) -> u8 {
    match k {
        Kind::Jump => 0,
        Kind::Call(_) => 1,
        Kind::Return => 2,
        Kind::Stop(_) => 3,
        Kind::Deadline => 4,
        Kind::Guard => 5,
        Kind::Check => 6,
        Kind::Load { .. } => 7,
        Kind::Store { .. } => 8,
    }
}

#[inline]
fn encode_tag(k: &Kind, done: bool, faults: bool) -> u8 {
    match (raw_kind(k), done, faults) {
        (r @ 0..=8, false, false) => r,
        (7, false, true) => 9,
        (8, false, true) => 10,
        (0, true, false) => 11,
        (1, true, false) => 12,
        (2, true, false) => 13,
        (3, true, false) => 14,
        _ => 15,
    }
}

#[inline]
fn decode_tag(tag: u8) -> (u8, bool, bool) {
    match tag {
        0..=8 => (tag, false, false),
        9 => (7, false, true),
        10 => (8, false, true),
        11 => (0, true, false),
        12 => (1, true, false),
        13 => (2, true, false),
        14 => (3, true, false),
        _ => unreachable!(),
    }
}

#[inline]
fn zigzag_i32(x: i32) -> u32 {
    ((x << 1) ^ (x >> 31)) as u32
}

#[inline]
fn unzigzag_i32(z: u32) -> i32 {
    ((z >> 1) as i32) ^ -((z & 1) as i32)
}

#[inline]
fn zigzag_i64(x: i64) -> u64 {
    ((x << 1) ^ (x >> 63)) as u64
}

#[inline]
fn unzigzag_i64(z: u64) -> i64 {
    ((z >> 1) as i64) ^ -((z & 1) as i64)
}

#[inline]
fn put_uleb(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push((x as u8 & 0x7f) | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

#[inline]
fn read_u8(src: &mut &[u8]) -> u8 {
    let (&b, rest) = src.split_first().expect("truncated exit table");
    *src = rest;
    b
}

#[inline]
fn get_uleb(src: &mut &[u8]) -> u64 {
    let b = read_u8(src);
    if b < 0x80 {
        return u64::from(b);
    }
    let mut x = u64::from(b & 0x7f);
    let mut shift = 7u32;
    loop {
        let b = read_u8(src);
        x |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return x;
        }
        shift += 7;
    }
}

#[inline]
fn put_pc(out: &mut Vec<u8>, loc: Loc, ref_pc: u64) {
    match loc {
        Loc::Const64(addr) => {
            let z = zigzag_i64(addr.wrapping_sub(ref_pc) as i64);
            let lo = ((z & 0x3f) as u8) << 1;
            if z < 0x40 {
                out.push(lo);
            } else {
                out.push(lo | 0x80);
                put_uleb(out, z >> 6);
            }
        }
        Loc::Slot(s) => {
            let lo = (((s & 0x3f) as u8) << 1) | 1;
            if s < 0x40 {
                out.push(lo);
            } else {
                out.push(lo | 0x80);
                put_uleb(out, u64::from(s >> 6));
            }
        }
        Loc::Const128(_) => unreachable!("pc cannot be 128-bit"),
    }
}

#[inline]
fn get_pc(src: &mut &[u8], ref_pc: u64) -> Loc {
    let b0 = read_u8(src);
    let dynamic = b0 & 1 != 0;
    let mut val = u64::from((b0 >> 1) & 0x3f);
    if b0 & 0x80 != 0 {
        val |= get_uleb(src) << 6;
    }
    if dynamic { Loc::Slot(val as u16) } else { Loc::Const64(ref_pc.wrapping_add(unzigzag_i64(val) as u64)) }
}

#[inline]
fn put_loc(out: &mut Vec<u8>, loc: Loc) {
    match loc {
        Loc::Slot(s) if s <= LOC_SLOT_INLINE_MAX => out.push(s as u8),
        Loc::Slot(s) => {
            out.push(LOC_TAG_SLOT);
            put_uleb(out, u64::from(s - (LOC_SLOT_INLINE_MAX + 1)));
        }
        Loc::Const64(c) => {
            let signed = c as i64;
            if (LOC_SMALL_MIN..=LOC_SMALL_MAX).contains(&signed) {
                out.push((0x80 + (signed - LOC_SMALL_MIN)) as u8);
            } else {
                let z = zigzag_i64(signed);
                if z < (1u64 << 56) {
                    out.push(LOC_TAG_CONST_VAR);
                    put_uleb(out, z);
                } else {
                    out.push(LOC_TAG_CONST_RAW);
                    out.extend_from_slice(&c.to_le_bytes());
                }
            }
        }
        Loc::Const128(x) => {
            out.push(LOC_TAG_CONST_128);
            out.extend_from_slice(&x.to_le_bytes());
        }
    }
}

#[inline]
fn get_loc(src: &mut &[u8]) -> Loc {
    let b = read_u8(src);
    match b {
        0x00..=0x7f => Loc::Slot(u16::from(b)),
        0x80..=0xfb => Loc::Const64((LOC_SMALL_MIN + i64::from(b - 0x80)) as u64),
        LOC_TAG_SLOT => Loc::Slot((LOC_SLOT_INLINE_MAX + 1) + get_uleb(src) as u16),
        LOC_TAG_CONST_VAR => Loc::Const64(unzigzag_i64(get_uleb(src)) as u64),
        LOC_TAG_CONST_RAW => {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&src[..8]);
            *src = &src[8..];
            Loc::Const64(u64::from_le_bytes(bytes))
        }
        LOC_TAG_CONST_128 => {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&src[..16]);
            *src = &src[16..];
            Loc::Const128(u128::from_le_bytes(bytes))
        }
    }
}

#[inline]
fn put_access(out: &mut Vec<u8>, acc: Access, to: Option<Type>) {
    let ty_bits = match to {
        None | Some(Type::I1) => 0u8,
        Some(Type::I32) => 1,
        Some(Type::I64) => 2,
        Some(Type::V128) => 3,
    };
    let bytes_log2 = acc.bytes.trailing_zeros() as u8;
    debug_assert!(bytes_log2 < 4, "slow access width must be 1, 2, 4, or 8");
    let space_bits = if acc.space.0 < 3 { acc.space.0 } else { 3 };
    let b = (ty_bits << 6) | (bytes_log2 << 4) | (u8::from(acc.big) << 3) | (u8::from(acc.signed) << 2) | space_bits;
    out.push(b);
    if space_bits == 3 {
        out.push(acc.space.0);
    }
}

#[inline]
fn get_access(src: &mut &[u8], has_type: bool) -> (Access, Type) {
    let b = read_u8(src);
    let space_bits = b & 3;
    let space = if space_bits == 3 { read_u8(src) } else { space_bits };
    let acc = Access {
        space: dragoon_ir::guest::SpaceId(space),
        bytes: 1u8 << ((b >> 4) & 3),
        big: b & 8 != 0,
        signed: b & 4 != 0,
    };
    let to = if !has_type {
        Type::I32
    } else {
        match b >> 6 {
            0 => Type::I1,
            1 => Type::I32,
            2 => Type::I64,
            _ => Type::V128,
        }
    };
    (acc, to)
}

fn encode_entries(out: &mut Vec<u8>, entries: &[(u16, Loc)]) {
    let mut prev_reg = 0u16;
    for &(rp, loc) in entries {
        let reg = rp & REG_MASK;
        let part = rp >> PART_SHIFT;
        let delta = reg - prev_reg;
        put_uleb(out, (u64::from(delta) << 2) | u64::from(part));
        put_loc(out, loc);
        prev_reg = reg + 1;
    }
}

fn encode_full_map(out: &mut Vec<u8>, map: &[(u16, Loc)]) {
    put_uleb(out, map.len() as u64);
    encode_entries(out, map);
}

/// Computes `skip_mask` (bits in `base` that are removed or replaced in `cur`) and fills `updated`
/// with entries added or changed in `cur`. Requires `base.len() <= 64`.
fn diff_against_base(base: &[(u16, Loc)], cur: &[(u16, Loc)], updated: &mut Vec<(u16, Loc)>) -> u64 {
    updated.clear();
    let mut skip_mask = 0u64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < base.len() && j < cur.len() {
        let br = base[i].0 & REG_MASK;
        let cr = cur[j].0 & REG_MASK;
        if br < cr {
            skip_mask |= 1u64 << i;
            i += 1;
        } else if cr < br {
            updated.push(cur[j]);
            j += 1;
        } else {
            if base[i] != cur[j] {
                skip_mask |= 1u64 << i;
                updated.push(cur[j]);
            }
            i += 1;
            j += 1;
        }
    }
    while i < base.len() {
        skip_mask |= 1u64 << i;
        i += 1;
    }
    while j < cur.len() {
        updated.push(cur[j]);
        j += 1;
    }
    skip_mask
}

fn encode_base_delta(out: &mut Vec<u8>, back: usize, skip_mask: u64, updated: &[(u16, Loc)]) {
    put_uleb(out, back as u64);
    let has_skip = skip_mask != 0;
    put_uleb(out, ((updated.len() as u64) << 1) | u64::from(has_skip));
    if has_skip {
        put_uleb(out, skip_mask);
    }
    encode_entries(out, updated);
}

#[cfg(test)]
mod tests {
    use super::*;
    use dragoon_ir::guest::SpaceId;

    fn sample_access(space: u8, bytes: u8, big: bool, signed: bool) -> Access {
        Access { space: SpaceId(space), bytes, big, signed }
    }

    #[test]
    fn roundtrip_edge_cases_and_deltas() {
        let mut entries: Vec<(Entry, Vec<(u16, Loc)>)> = Vec::new();
        let mut pc = 0x8000_1000u64;
        let mut resume = 64u32;

        let mut cur_map: Vec<(u16, Loc)> = vec![
            (0, Loc::Slot(0)),
            (3, Loc::Const64(0)),
            (4, Loc::Const64(1)),
            (5, Loc::Const64((-16i64) as u64)),
            (6, Loc::Const64(107)),
            (7, Loc::Const64(0x1234_5678_9abc_def0)),
            (8, Loc::Const64(u64::MAX)),
            (10 | (1 << PART_SHIFT), Loc::Slot(20)),
            (12 | (2 << PART_SHIFT), Loc::Slot(200)),
            (31, Loc::Const128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210)),
        ];

        for i in 0..40usize {
            let (kind, done, faults, next, cycles) = match i % 12 {
                0 => (Kind::Jump, false, false, None, 0),
                1 => (
                    Kind::Call(Loc::Const64(pc.wrapping_add(8))),
                    false,
                    false,
                    Some(Loc::Const64(pc.wrapping_add(4))),
                    3,
                ),
                2 => (Kind::Return, true, false, None, 0),
                3 => (Kind::Stop(i as u32 * 1000), i % 2 == 0, false, None, 7),
                4 => (Kind::Deadline, false, false, Some(Loc::Slot(5)), 0),
                5 => (Kind::Guard, false, false, None, 1),
                6 => (Kind::Check, false, false, None, 0),
                7 => (
                    Kind::Load {
                        acc: sample_access((i % 5) as u8, 1 << (i % 4), i % 2 == 0, i % 3 == 0),
                        to: [Type::I1, Type::I32, Type::I64, Type::V128][i % 4],
                        base: if i % 2 == 0 { Loc::Slot(3) } else { Loc::Const64(0xdead_beef) },
                        offset: if i % 2 == 0 { -128 } else { 0x1_2345 },
                        result: (i % 30) as u16,
                    },
                    false,
                    i % 4 == 3,
                    None,
                    12,
                ),
                8 => (
                    Kind::Store {
                        acc: sample_access((i % 4) as u8, 1 << (i % 4), i % 2 == 1, false),
                        base: Loc::Slot(150),
                        offset: i32::MIN,
                        value: Loc::Const64(0xfeed_face_cafe_babe),
                    },
                    false,
                    i % 3 == 0,
                    None,
                    255,
                ),
                9 => (Kind::Deadline, true, true, Some(Loc::Slot(130)), 0), // escape header
                10 => (Kind::Call(Loc::Slot(12)), true, false, None, 0),
                _ => (Kind::Jump, true, false, None, 0),
            };

            let exit_pc = match i {
                15 => Loc::Slot(7),
                16 => Loc::Slot(131),
                17 => Loc::Const64(pc.wrapping_add(i64::MIN as u64)),
                _ => Loc::Const64(pc),
            };

            match i % 6 {
                0 => {} // identical to previous
                1 => {
                    if let Some(slot) = cur_map.iter_mut().find(|(r, _)| (*r & REG_MASK) == 3) {
                        slot.1 = Loc::Slot((i % 16) as u16);
                    }
                }
                2 => {
                    if !cur_map.iter().any(|(r, _)| (*r & REG_MASK) == 15) {
                        let pos = cur_map.partition_point(|(r, _)| (*r & REG_MASK) < 15);
                        cur_map.insert(pos, (15, Loc::Const64(i as u64)));
                    }
                }
                3 => {
                    cur_map.retain(|(r, _)| !matches!(*r & REG_MASK, 4 | 15));
                }
                4 => cur_map.clear(),
                _ => {
                    cur_map = vec![(1, Loc::Slot(2)), (3, Loc::Const64(42)), (20 | (1 << PART_SHIFT), Loc::Const64(0))];
                }
            }

            let expected_resume = if matches!(kind, Kind::Load { .. } | Kind::Store { .. }) {
                resume = resume.wrapping_add(if i % 3 == 0 { 24 } else { 100 });
                resume
            } else {
                0
            };

            entries.push((
                Entry { kind, pc: exit_pc, next, cycles, done, faults, resume: expected_resume },
                cur_map.clone(),
            ));
            pc = pc.wrapping_add(if i % 5 == 0 { 4 } else { 12 });
        }

        let packed = PackedExits::pack(entries.iter().map(|(e, m)| (*e, m.as_slice())));
        for (i, (expected_entry, expected_map)) in entries.iter().enumerate() {
            let mut decoded_map = Vec::new();
            let got = packed.decode(i, |r, loc| decoded_map.push((r, loc)));
            assert_eq!(got, *expected_entry, "exit {i} mismatch");
            // Ensure no register was visited twice and the exact set matches.
            let before = decoded_map.len();
            decoded_map.sort_by_key(|&(r, _)| r & REG_MASK);
            decoded_map.dedup_by_key(|(r, _)| *r & REG_MASK);
            assert_eq!(decoded_map.len(), before, "exit {i} visited a register twice");
            assert_eq!(&decoded_map, expected_map, "exit {i} map mismatch");
        }
    }

    #[test]
    fn wide_tables_use_u32_offsets_and_over_64_regs() {
        let mut maps: Vec<Vec<(u16, Loc)>> = Vec::new();
        let mut entries = Vec::new();
        // Distinct 96-register maps (> 64 regs forces full maps) so encoded data exceeds 64 KiB (`Offsets::U32`).
        for i in 0..400u32 {
            let mut m: Vec<(u16, Loc)> = (0..96u16).map(|r| (r, Loc::Slot(r % 32))).collect();
            m[0].1 = Loc::Const64(0x1000 + u64::from(i));
            if i % 2 == 1 {
                m.retain(|(r, _)| r % 3 != 0);
                m.push((100, Loc::Const64(u64::from(i) * 999)));
            }
            maps.push(m);
            entries.push(Entry {
                kind: Kind::Guard,
                pc: Loc::Const64(0x1000 + u64::from(i) * 4),
                next: None,
                cycles: i % 5,
                done: false,
                faults: false,
                resume: 0,
            });
        }
        let packed = PackedExits::pack(entries.iter().zip(&maps).map(|(&e, m)| (e, m.as_slice())));
        assert!(matches!(packed.offsets, Offsets::U32(_)));
        for i in [0, 1, 200, 399] {
            let mut decoded = Vec::new();
            let got = packed.decode(i, |r, loc| decoded.push((r, loc)));
            assert_eq!(got, entries[i]);
            decoded.sort_by_key(|&(r, _)| r & REG_MASK);
            assert_eq!(decoded.as_slice(), maps[i].as_slice());
        }
    }

    #[test]
    fn empty_table_uses_no_heap() {
        let packed = PackedExits::pack(std::iter::empty());
        assert_eq!(packed.heap_size(), 0);
    }
}
