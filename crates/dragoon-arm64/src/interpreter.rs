//! Runs one instruction at a time. This is what the tests compare compiled code with, and what an emulator uses for the
//! instructions that the decoder leaves to it.
//!
//! It shares nothing with the decoder and takes every instruction apart again on its own. It is written to be compared with
//! the architecture's manual, not to be fast.

// It works on the emulator's structure and memory.
#![allow(unsafe_code)]

use crate::float::{self, Op, ROUND};
use crate::{NOTHING, Offsets};
use std::cmp::Ordering;

/// The memory that the guest sees.
pub trait Memory {
    /// The bytes at an address, little-endian. There are 1, 2, 4, 8 or 16.
    fn load(&self, addr: u64, bytes: u32) -> u128;
    /// Changes them.
    fn store(&self, addr: u64, bytes: u32, value: u128);
    /// Changes them to `new` if they are `old`, all at once for other threads. Gives what was there.
    fn exchange(&self, addr: u64, bytes: u32, old: u128, new: u128) -> u128;
}

/// What the caller has to do after an instruction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// Nothing. The pc is that of the next instruction.
    Done,
    /// A call of the system with this number. The pc is behind it.
    System(u16),
    /// The guest has given up, with this number. The pc is still there.
    Break(u16),
    /// It may have changed the instructions in this line of 64 bytes. The pc is behind it.
    Changed(u64),
    /// Nothing has happened: this instruction is not known, or needs something that the state does not have.
    Unknown,
}

/// The guest's registers in the emulator's structure.
pub struct Registers<'a> {
    state: *mut u8,
    at: &'a Offsets,
}

/// Negative, zero, carry and overflow, the first in the highest bit.
type Flags = u32;

impl<'a> Registers<'a> {
    /// # Safety
    /// `state` must be the structure that `at` describes, for as long as this exists.
    pub unsafe fn new(state: *mut u8, at: &'a Offsets) -> Self {
        Self { state, at }
    }

    fn get<T>(&self, offset: u32) -> T {
        unsafe { self.state.add(offset as usize).cast::<T>().read() }
    }

    fn put<T>(&self, offset: u32, x: T) {
        unsafe { self.state.add(offset as usize).cast::<T>().write(x) }
    }

    /// Register 31 reads as zero.
    fn x(&self, r: u32) -> u64 {
        if r == 31 { 0 } else { self.get(self.at.x + r * 8) }
    }

    /// Register 31 is the stack pointer.
    fn xsp(&self, r: u32) -> u64 {
        if r == 31 { self.get(self.at.sp) } else { self.x(r) }
    }

    fn set_x(&self, r: u32, x: u64) {
        if r != 31 {
            self.put(self.at.x + r * 8, x);
        }
    }

    fn set_xsp(&self, r: u32, x: u64) {
        if r == 31 { self.put(self.at.sp, x) } else { self.set_x(r, x) }
    }

    fn v(&self, r: u32) -> u128 {
        unsafe { self.state.add((self.at.v + r * 16) as usize).cast::<u128>().read_unaligned() }
    }

    fn set_v(&self, r: u32, x: u128) {
        unsafe { self.state.add((self.at.v + r * 16) as usize).cast::<u128>().write_unaligned(x) }
    }

    fn flags(&self) -> Flags {
        let f: [u8; 4] = self.get(self.at.flags);
        f.iter().fold(0, |x, &f| x << 1 | u32::from(f))
    }

    fn set_flags(&self, x: Flags) {
        self.put(self.at.flags, [3, 2, 1, 0].map(|i| (x >> i & 1) as u8));
    }

    fn holds(&self, cond: u32) -> bool {
        let f = self.flags();
        let [n, z, c, v] = [3, 2, 1, 0].map(|i| f >> i & 1 != 0);
        let r = match cond >> 1 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => n == v && !z,
            _ => return true,
        };
        r != (cond & 1 != 0)
    }
}

/// The lowest `n` bits.
fn low(n: u32) -> u64 {
    if n == 0 { 0 } else { u64::MAX >> (64 - n) }
}

/// A number of so many bits, sign-extended.
fn signed(x: u64, bits: u32) -> i64 {
    ((x << (64 - bits)) as i64) >> (64 - bits)
}

/// `a + b + carry`, and the flags.
fn sum(bits: u32, a: u64, b: u64, carry: bool) -> (u64, Flags) {
    let (a, b) = (a & low(bits), b & low(bits));
    let whole = u128::from(a) + u128::from(b) + u128::from(carry);
    let r = whole as u64 & low(bits);
    let real = i128::from(signed(a, bits)) + i128::from(signed(b, bits)) + i128::from(carry);
    let overflow = real != i128::from(signed(r, bits));
    (r, sign_and_zero(bits, r) | u32::from(whole >> bits != 0) << 1 | u32::from(overflow))
}

fn sign_and_zero(bits: u32, r: u64) -> Flags {
    ((r >> (bits - 1)) as u32 & 1) << 3 | u32::from(r & low(bits) == 0) << 2
}

/// A shifted register. The ways are left, right, right with the sign, and around.
fn shift(bits: u32, x: u64, how: u32, by: u32) -> u64 {
    let x = x & low(bits);
    let by = by % bits;
    low(bits)
        & match how {
            0 => x << by,
            1 => x >> by,
            2 => (signed(x, bits) >> by) as u64,
            _ if by == 0 => x,
            _ => x >> by | x << (bits - by),
        }
}

/// An extended register, by the three bits that say how.
fn extend(x: u64, how: u32) -> u64 {
    let bits = 8 << (how & 3);
    if how & 4 != 0 { signed(x, bits) as u64 } else { x & low(bits) }
}

/// The masks of bitfield and logical instructions: which bits rotate into place, and which ones are part of the field.
fn masks(n: u32, imms: u32, immr: u32) -> Option<(u64, u64)> {
    let len = (0..7).rev().find(|&i| (n << 6 | !imms & 63) >> i & 1 != 0)?;
    if len == 0 {
        return None;
    }
    let size = 1u32 << len;
    let (s, r) = (imms & (size - 1), immr & (size - 1));
    let repeat = |x: u64| (0..64 / size).fold(0, |all, i| all | (x & low(size)) << (i * size));
    let ones = low(s + 1);
    let around = if r == 0 { ones } else { ones >> r | ones << (size - r) };
    let top = low((s.wrapping_sub(r) & (size - 1)) + 1);
    Some((repeat(around), repeat(top)))
}

/// CRC-32 with the polynomial's bits in the opposite order.
pub(crate) fn crc(mut crc: u32, value: u64, bytes: u32, castagnoli: bool) -> u32 {
    let polynomial = if castagnoli { 0x82f6_3b78 } else { 0xedb8_8320u32 };
    for i in 0..bytes * 8 {
        let bit = crc ^ (value >> i) as u32;
        crc = crc >> 1 ^ if bit & 1 != 0 { polynomial } else { 0 };
    }
    crc
}

/// Runs the instruction `w` at `pc`, and changes the pc.
pub fn step(r: &Registers, memory: &impl Memory, pc: &mut u64, w: u32) -> Step {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rd, rn, rm) = (at(0, 5), at(5, 5), at(16, 5));
    let (sf, here) = (w >> 31, *pc);
    let bits = 32 << sf;
    let near = |x: u32, n: u32| here.wrapping_add((signed(x.into(), n) * 4) as u64);
    let mut to = here.wrapping_add(4);

    if w & 0x1f00_0000 == 0x1000_0000 {
        // adr, adrp
        let x = signed((at(5, 19) << 2 | at(29, 2)).into(), 21);
        r.set_x(rd, if sf == 0 { here.wrapping_add(x as u64) } else { (here & !0xfff).wrapping_add((x << 12) as u64) });
    } else if w & 0x1f80_0000 == 0x1100_0000 || w & 0x1fe0_0000 == 0x0b20_0000 {
        // add, sub with a constant or an extended register
        let b = if w & 0x1000_0000 != 0 {
            u64::from(at(10, 12)) << (at(22, 1) * 12)
        } else if at(10, 3) > 4 {
            return Step::Unknown;
        } else {
            extend(r.x(rm), at(13, 3)) << at(10, 3)
        };
        let sub = at(30, 1) != 0;
        let (x, flags) = sum(bits, r.xsp(rn), if sub { !b } else { b }, sub);
        if at(29, 1) != 0 {
            r.set_flags(flags);
            r.set_x(rd, x);
        } else {
            r.set_xsp(rd, x);
        }
    } else if w & 0x1f20_0000 == 0x0b00_0000 {
        // add, sub with a shifted register
        if at(22, 2) == 3 || sf == 0 && at(15, 1) != 0 {
            return Step::Unknown;
        }
        let b = shift(bits, r.x(rm), at(22, 2), at(10, 6));
        let sub = at(30, 1) != 0;
        let (x, flags) = sum(bits, r.x(rn), if sub { !b } else { b }, sub);
        if at(29, 1) != 0 {
            r.set_flags(flags);
        }
        r.set_x(rd, x);
    } else if w & 0x1f80_0000 == 0x1200_0000 || w & 0x1f00_0000 == 0x0a00_0000 {
        // and, orr, eor, ands with a constant or a shifted register
        let constant = w & 0x1000_0000 != 0;
        let b = if constant {
            match masks(at(22, 1), at(10, 6), at(16, 6)) {
                // A pattern of ones only has no encoding.
                Some((x, _)) if x & low(bits) != low(bits) && (sf == 1 || at(22, 1) == 0) => x,
                _ => return Step::Unknown,
            }
        } else if sf == 0 && at(15, 1) != 0 {
            return Step::Unknown;
        } else {
            let b = shift(bits, r.x(rm), at(22, 2), at(10, 6));
            if at(21, 1) != 0 { !b } else { b }
        };
        let a = r.x(rn);
        let x = low(bits)
            & match at(29, 2) {
                0 | 3 => a & b,
                1 => a | b,
                _ => a ^ b,
            };
        if at(29, 2) == 3 {
            r.set_flags(sign_and_zero(bits, x));
            r.set_x(rd, x);
        } else if constant {
            r.set_xsp(rd, x);
        } else {
            r.set_x(rd, x);
        }
    } else if w & 0x1f80_0000 == 0x1280_0000 {
        // movn, movz, movk
        let by = at(21, 2) * 16;
        if at(29, 2) == 1 || by >= bits {
            return Step::Unknown;
        }
        let x = u64::from(at(5, 16)) << by;
        r.set_x(
            rd,
            low(bits)
                & match at(29, 2) {
                    0 => !x,
                    2 => x,
                    _ => r.x(rd) & !(0xffff << by) | x,
                },
        );
    } else if w & 0x1f80_0000 == 0x1300_0000 {
        // sbfm, bfm, ubfm
        let (immr, imms) = (at(16, 6), at(10, 6));
        if at(22, 1) != sf || at(29, 2) == 3 || immr >= bits || imms >= bits {
            return Step::Unknown;
        }
        let Some((wmask, tmask)) = masks(sf, imms, immr) else { return Step::Unknown };
        let src = r.x(rn) & low(bits);
        let dst = if at(29, 2) == 1 { r.x(rd) } else { 0 };
        let bottom = dst & !wmask | shift(bits, src, 3, immr) & wmask;
        let top = match at(29, 2) {
            0 if src >> imms & 1 != 0 => u64::MAX,
            1 => dst,
            _ => 0,
        };
        r.set_x(rd, (top & !tmask | bottom & tmask) & low(bits));
    } else if w & 0x7fa0_0000 == 0x1380_0000 {
        // extr
        let lsb = at(10, 6);
        if at(22, 1) != sf || lsb >= bits {
            return Step::Unknown;
        }
        let both = u128::from(r.x(rn) & low(bits)) << bits | u128::from(r.x(rm) & low(bits));
        r.set_x(rd, (both >> lsb) as u64 & low(bits));
    } else if w & 0x7c00_0000 == 0x1400_0000 {
        // b, bl
        if sf != 0 {
            r.set_x(30, to);
        }
        to = near(at(0, 26), 26);
    } else if w & 0xff00_0010 == 0x5400_0000 {
        // b.cond
        if r.holds(at(0, 4)) {
            to = near(at(5, 19), 19);
        }
    } else if w & 0x7e00_0000 == 0x3400_0000 {
        // cbz, cbnz
        if (r.x(rd) & low(bits) == 0) != (at(24, 1) != 0) {
            to = near(at(5, 19), 19);
        }
    } else if w & 0x7e00_0000 == 0x3600_0000 {
        // tbz, tbnz
        if r.x(rd) >> (sf << 5 | at(19, 5)) & 1 == at(24, 1).into() {
            to = near(at(5, 14), 14);
        }
    } else if w & 0xff9f_fc1f == 0xd61f_0000 && at(21, 2) != 3 {
        // br, blr, ret
        let target = r.x(rn);
        if at(21, 2) == 1 {
            r.set_x(30, to);
        }
        to = target;
    } else if w & 0xffe0_001f == 0xd400_0001 {
        *pc = to;
        return Step::System(at(5, 16) as u16);
    } else if w & 0xffe0_001f == 0xd420_0000 {
        return Step::Break(at(5, 16) as u16);
    } else if w & 0xffc0_0000 == 0xd500_0000 {
        match system(r, memory, w) {
            Step::Done => {}
            Step::Changed(line) => {
                *pc = to;
                return Step::Changed(line);
            }
            other => return other,
        }
    } else if w & 0x1fe0_fc00 == 0x1a00_0000 {
        // adc, sbc
        let b = if at(30, 1) != 0 { !r.x(rm) } else { r.x(rm) };
        let (x, flags) = sum(bits, r.x(rn), b, r.flags() & 2 != 0);
        if at(29, 1) != 0 {
            r.set_flags(flags);
        }
        r.set_x(rd, x);
    } else if w & 0x3fe0_0410 == 0x3a40_0000 {
        // ccmn, ccmp
        let b = if at(11, 1) != 0 { rm.into() } else { r.x(rm) };
        let sub = at(30, 1) != 0;
        let (_, flags) = sum(bits, r.x(rn), if sub { !b } else { b }, sub);
        r.set_flags(if r.holds(at(12, 4)) { flags } else { at(0, 4) });
    } else if w & 0x3fe0_0800 == 0x1a80_0000 {
        // csel, csinc, csinv, csneg
        let m = r.x(rm);
        let other = match at(30, 1) << 1 | at(10, 1) {
            0 => m,
            1 => m.wrapping_add(1),
            2 => !m,
            _ => m.wrapping_neg(),
        };
        r.set_x(rd, low(bits) & if r.holds(at(12, 4)) { r.x(rn) } else { other });
    } else if w & 0x7fff_0000 == 0x5ac0_0000 {
        let x = r.x(rn) & low(bits);
        let bytes = |group: u32| {
            let mut b = x.to_le_bytes();
            b.chunks_mut(group as usize).for_each(|c| c.reverse());
            u64::from_le_bytes(b)
        };
        let zeros = |x: u64| u64::from(x.leading_zeros() - (64 - bits));
        let x = match at(10, 6) {
            0 => x.reverse_bits() >> (64 - bits),
            1 => bytes(2),
            2 => bytes(4),
            3 if sf != 0 => bytes(8),
            4 => zeros(x),
            // The bits that differ from the one above them.
            5 => zeros((x ^ x >> 1) & low(bits - 1)) - 1,
            _ => return Step::Unknown,
        };
        r.set_x(rd, x);
    } else if w & 0x7fe0_0000 == 0x1ac0_0000 {
        let (a, b) = (r.x(rn) & low(bits), r.x(rm) & low(bits));
        let op = at(10, 6);
        let x = match op {
            2 => a.checked_div(b).unwrap_or(0),
            3 if b == 0 => 0,
            3 => (i128::from(signed(a, bits)) / i128::from(signed(b, bits))) as u64,
            8..12 => shift(bits, a, op & 3, b as u32 % bits),
            16..24 if (op & 3 == 3) == (sf != 0) => crc(a as u32, r.x(rm), 1 << (op & 3), op >= 20).into(),
            _ => return Step::Unknown,
        };
        r.set_x(rd, x & low(bits));
    } else if w & 0x7f00_0000 == 0x1b00_0000 {
        let (a, b, c) = (r.x(rn), r.x(rm), r.x(at(10, 5)));
        let minus = at(15, 1) != 0;
        let part = |x: u64, how: u32| if how == 0 { i128::from(x as i32) } else { i128::from(x as u32) };
        let all = |x: u64, how: u32| if how == 0 { i128::from(x as i64) } else { i128::from(x) };
        let how = at(23, 1);
        let product = match at(21, 3) {
            0 => a.wrapping_mul(b),
            1 | 5 if sf != 0 => (part(a, how) * part(b, how)) as u64,
            2 | 6 if sf != 0 && !minus => {
                r.set_x(rd, ((all(a, how).wrapping_mul(all(b, how))) >> 64) as u64);
                *pc = to;
                return Step::Done;
            }
            _ => return Step::Unknown,
        };
        r.set_x(rd, low(bits) & if minus { c.wrapping_sub(product) } else { c.wrapping_add(product) });
    } else if w & 0x0a00_0000 == 0x0800_0000 {
        if !access(r, memory, here, w) {
            return Step::Unknown;
        }
    } else if w & 0x0e00_0000 == 0x0e00_0000 {
        let known =
            if w & 0x5f00_0000 == 0x1e00_0000 || w & 0x5f00_0000 == 0x1f00_0000 { scalar(r, w) } else { vector(r, w) };
        if !known {
            return Step::Unknown;
        }
    } else {
        return Step::Unknown;
    }
    *pc = to;
    Step::Done
}

fn system(r: &Registers, memory: &impl Memory, w: u32) -> Step {
    let rt = w & 31;
    let x = r.x(rt);
    match w & 0xffff_ffe0 {
        0xd50b_7420 => (0..4).for_each(|i| memory.store((x & !63) + i * 16, 16, 0)),
        0xd50b_7a20 | 0xd50b_7b20 | 0xd50b_7e20 => {}
        0xd50b_7520 => return Step::Changed(x & !63),
        0xd53b_d040 => r.set_x(rt, r.get(r.at.thread)),
        0xd53b_d060 => r.set_x(rt, r.get(r.at.thread_read_only)),
        0xd51b_d040 => r.put(r.at.thread, x),
        0xd53b_4400 => r.set_x(rt, r.get::<u32>(r.at.control).into()),
        0xd53b_4420 => r.set_x(rt, r.get::<u32>(r.at.status).into()),
        0xd51b_4420 => r.put(r.at.status, x as u32),
        0xd53b_4200 => r.set_x(rt, u64::from(r.flags()) << 28),
        0xd51b_4200 => r.set_flags((x >> 28) as u32 & 15),
        // Lines and blocks of 64 bytes, in the encoding of the register that says so.
        0xd53b_0020 => r.set_x(rt, 0x8444_c004),
        0xd53b_00e0 => r.set_x(rt, 4),
        _ => match w & 0xffff_f01f {
            0xd503_201f => {}
            0xd503_301f => match w >> 5 & 7 {
                2 => r.put(r.at.exclusive, NOTHING),
                4..=6 => std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst),
                _ => return Step::Unknown,
            },
            _ => return Step::Unknown,
        },
    }
    Step::Done
}

/// Loads and stores. False if there is no such instruction.
fn access(r: &Registers, memory: &impl Memory, pc: u64, w: u32) -> bool {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rt, rn, rs, rt2) = (at(0, 5), at(5, 5), at(16, 5), at(10, 5));
    let (size, vector, load) = (at(30, 2), at(26, 1) != 0, at(22, 1) != 0);
    let base = r.xsp(rn);
    if w & 0x3f00_0000 == 0x0800_0000 {
        let (pair, ordered) = (at(21, 1) != 0, at(15, 1) != 0);
        let full = || std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        let bytes = 1 << size;
        if at(23, 1) != 0 {
            if pair || !ordered {
                return false;
            }
            if load {
                r.set_x(rt, memory.load(base, bytes) as u64);
            } else {
                memory.store(base, bytes, (r.x(rt) & low(bytes * 8)).into());
                full();
            }
            return true;
        }
        if pair && size < 2 {
            return false;
        }
        let whole = if pair { bytes * 2 } else { bytes };
        if load {
            let x = memory.load(base, whole);
            r.put(r.at.exclusive, base);
            r.put(r.at.value, [x as u64, (x >> 64) as u64]);
            r.set_x(rt, (x & (u128::MAX >> (128 - bytes * 8))) as u64);
            if pair {
                r.set_x(rt2, (x >> (bytes * 8)) as u64 & low(bytes * 8));
            }
            return true;
        }
        let mut new = u128::from(r.x(rt) & low(bytes * 8));
        if pair {
            new |= u128::from(r.x(rt2) & low(bytes * 8)) << (bytes * 8);
        }
        let value: [u64; 2] = r.get(r.at.value);
        let old = cut(u128::from(value[0]) | u128::from(value[1]) << 64, whole * 8);
        let same = r.get::<u64>(r.at.exclusive) == base && memory.exchange(base, whole, old, new) == old;
        r.put(r.at.exclusive, NOTHING);
        r.set_x(rs, u64::from(!same));
        return true;
    }
    if w & 0x3b00_0000 == 0x1800_0000 {
        // From an address relative to the pc.
        let from = pc.wrapping_add((signed(at(5, 19).into(), 19) * 4) as u64);
        match (vector, size) {
            (true, 3) => return false,
            (true, _) => r.set_v(rt, memory.load(from, 4 << size)),
            (_, 0) => r.set_x(rt, memory.load(from, 4) as u64),
            (_, 1) => r.set_x(rt, memory.load(from, 8) as u64),
            (_, 2) => r.set_x(rt, memory.load(from, 4) as u32 as i32 as u64),
            _ => {}
        }
        return true;
    }
    if w & 0x3a00_0000 == 0x2800_0000 {
        // Two registers.
        let extends = !vector && size == 1;
        if size == 3 || extends && (!load || at(23, 2) == 0) {
            return false;
        }
        let bytes: u32 = match (vector, size) {
            (true, _) => 4 << size,
            (_, 2) => 8,
            _ => 4,
        };
        let by = (signed(at(15, 7).into(), 7) as u64).wrapping_mul(bytes.into());
        let moved = base.wrapping_add(by);
        let from = if at(23, 2) == 1 { base } else { moved };
        let second = from.wrapping_add(bytes.into());
        if load {
            let both = [from, second].map(|a| memory.load(a, bytes));
            for (r2, x) in [(rt, both[0]), (rt2, both[1])] {
                if vector {
                    r.set_v(r2, x);
                } else {
                    r.set_x(r2, if extends { x as u32 as i32 as u64 } else { x as u64 });
                }
            }
        } else {
            for (r2, a) in [(rt, from), (rt2, second)] {
                memory.store(
                    a,
                    bytes,
                    if vector { cut(r.v(r2), bytes * 8) } else { (r.x(r2) & low(bytes * 8)).into() },
                );
            }
        }
        if at(23, 1) != 0 {
            r.set_xsp(rn, moved);
        }
        return true;
    }
    if w & 0x3a00_0000 == 0x3800_0000 {
        let opc = at(22, 2);
        let unprivileged = at(24, 1) == 0 && at(21, 1) == 0 && at(10, 2) == 2;
        let quad = vector && opc >= 2;
        if quad && size != 0 {
            return false;
        }
        let scale = if quad { 4 } else { size };
        let (from, after) = if at(24, 1) != 0 {
            (base.wrapping_add(u64::from(at(10, 12)) << scale), None)
        } else if at(21, 1) != 0 {
            if at(10, 2) != 2 || at(14, 1) == 0 {
                return false;
            }
            let offset = extend(r.x(rs), at(13, 3)) << if at(12, 1) != 0 { scale } else { 0 };
            (base.wrapping_add(offset), None)
        } else {
            let moved = base.wrapping_add(signed(at(12, 9).into(), 9) as u64);
            match at(10, 2) {
                0 => (moved, None),
                2 if !vector => (moved, None),
                1 => (base, Some(moved)),
                3 => (moved, Some(moved)),
                _ => return false,
            }
        };
        let bytes = 1 << scale;
        if vector {
            if opc & 1 != 0 {
                r.set_v(rt, memory.load(from, bytes))
            } else {
                memory.store(from, bytes, cut(r.v(rt), bytes * 8))
            }
        } else {
            match (opc, size) {
                (0, _) => memory.store(from, bytes, (r.x(rt) & low(bytes * 8)).into()),
                (1, _) => r.set_x(rt, memory.load(from, bytes) as u64),
                (2, 3) if after.is_none() && !unprivileged => {}
                (2, 0..3) => r.set_x(rt, signed(memory.load(from, bytes) as u64, bytes * 8) as u64),
                (3, 0 | 1) => r.set_x(rt, signed(memory.load(from, bytes) as u64, bytes * 8) as u32 as u64),
                _ => return false,
            }
        }
        if let Some(after) = after {
            r.set_xsp(rn, after);
        }
        return true;
    }
    if w & 0xbe00_0000 == 0x0c00_0000 {
        return structures(r, memory, w);
    }
    false
}

/// ld1 to ld4 and st1 to st4.
fn structures(r: &Registers, memory: &impl Memory, w: u32) -> bool {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rt, rn, rm) = (at(0, 5), at(5, 5), at(16, 5));
    let (q, load, after) = (at(30, 1), at(22, 1) != 0, at(23, 1) != 0);
    let base = r.xsp(rn);
    let mut addr = base;
    if at(24, 1) == 0 {
        if at(21, 1) != 0 || !after && rm != 0 {
            return false;
        }
        let (rpt, selem) = match at(12, 4) {
            0b0000 => (1, 4),
            0b0010 => (4, 1),
            0b0100 => (1, 3),
            0b0110 => (3, 1),
            0b0111 => (1, 1),
            0b1000 => (1, 2),
            0b1010 => (2, 1),
            _ => return false,
        };
        let esize = 8 << at(10, 2);
        if esize == 64 && q == 0 && selem != 1 {
            return false;
        }
        let all = 64 << q;
        if load {
            // Everything that is loaded replaces the whole register.
            (0..rpt * selem).for_each(|i| r.set_v((rt + i) % 32, 0));
        }
        for i in 0..rpt {
            for e in 0..all / esize {
                for s in 0..selem {
                    let t = (rt + i + s) % 32;
                    if load {
                        let x = memory.load(addr, esize / 8);
                        r.set_v(t, r.v(t) | x << (e * esize));
                    } else {
                        memory.store(addr, esize / 8, cut(r.v(t) >> (e * esize), esize));
                    }
                    addr = addr.wrapping_add((esize / 8).into());
                }
            }
        }
    } else {
        if !after && rm != 0 {
            return false;
        }
        let selem = (at(13, 1) << 1 | at(21, 1)) + 1;
        let (s, size) = (at(12, 1), at(10, 2));
        let (esize, index) = match at(14, 2) {
            3 if load && s == 0 => (8 << size, u32::MAX),
            0 => (8, q << 3 | s << 2 | size),
            1 if size & 1 == 0 => (16, q << 2 | s << 1 | size >> 1),
            2 if size == 0 => (32, q << 1 | s),
            2 if size == 1 && s == 0 => (64, q),
            _ => return false,
        };
        for i in 0..selem {
            let t = (rt + i) % 32;
            if index == u32::MAX {
                let x = memory.load(addr, esize / 8);
                r.set_v(t, (0..(64 << q) / esize).fold(0, |v, e| v | x << (e * esize)));
            } else if load {
                r.set_v(t, put(r.v(t), esize, index, memory.load(addr, esize / 8) as u64));
            } else {
                memory.store(addr, esize / 8, get(r.v(t), esize, index).into());
            }
            addr = addr.wrapping_add((esize / 8).into());
        }
    }
    if after {
        r.set_xsp(rn, if rm == 31 { addr } else { base.wrapping_add(r.x(rm)) });
    }
    true
}

fn cut(x: u128, bits: u32) -> u128 {
    x & (u128::MAX >> (128 - bits))
}

/// A lane of a vector.
fn get(v: u128, bits: u32, i: u32) -> u64 {
    (v >> (i * bits)) as u64 & low(bits)
}

/// The vector with a lane changed.
fn put(v: u128, bits: u32, i: u32, x: u64) -> u128 {
    v & !(u128::from(low(bits)) << (i * bits)) | u128::from(x & low(bits)) << (i * bits)
}

/// The formats for conversions, by the two bits of an instruction's type.
const FORMATS: [usize; 4] = [1, 2, usize::MAX, 0];

/// The flags that a comparison sets.
fn order(x: Option<Ordering>) -> Flags {
    match x {
        Some(Ordering::Less) => 0b1000,
        Some(Ordering::Equal) => 0b0110,
        Some(Ordering::Greater) => 0b0010,
        None => 0b0011,
    }
}

/// The constants that eight bits can say.
fn constant(double: bool, x: u32) -> u64 {
    let (x, sign) = (u64::from(x), u64::from(x >> 7));
    let ones = |n: u32| if x & 64 != 0 { low(n) } else { 0 };
    if double {
        sign << 63 | (x >> 6 & 1 ^ 1) << 62 | ones(8) << 54 | (x & 63) << 48
    } else {
        sign << 31 | (x >> 6 & 1 ^ 1) << 30 | ones(5) << 25 | (x & 63) << 19
    }
}

/// Scalar floating point.
fn scalar(r: &Registers, w: u32) -> bool {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rd, rn, rm, kind) = (at(0, 5), at(5, 5), at(16, 5), at(22, 2));
    let double = kind == 1;
    let bits = if double { 64 } else { 32 };
    let f = |i: u32| r.v(i) as u64 & low(bits);
    let set = |x: u64| r.set_v(rd, x.into());
    let int = if at(31, 1) != 0 { 64 } else { 32 };
    if w & 0x7f20_0000 == 0x1e00_0000 {
        let point = 64 - at(10, 6);
        if kind > 1 || point > int {
            return false;
        }
        match at(16, 5) {
            0b00010 | 0b00011 => {
                let x = if at(16, 1) == 0 { signed(r.x(rn), int) as u64 } else { r.x(rn) & low(int) };
                set(float::from_int(double, x, at(16, 1) == 0, point));
            }
            0b11000 | 0b11001 => r.set_x(rd, float::to_int(double, f(rn), ROUND[3], at(16, 1) == 0, int, point)),
            _ => return false,
        }
        return true;
    }
    if w & 0x7f20_fc00 == 0x1e20_0000 {
        let op = at(16, 5);
        match (op, kind) {
            (0b01110, 2) if int == 64 => r.set_x(rd, (r.v(rn) >> 64) as u64),
            (0b01111, 2) if int == 64 => r.set_v(rd, put(r.v(rd), 64, 1, r.x(rn))),
            (_, 2 | 3) => return false,
            (0b00110, _) if int == bits => r.set_x(rd, f(rn)),
            (0b00111, _) if int == bits => set(r.x(rn) & low(bits)),
            (0b00010 | 0b00011, _) => {
                let x = if op & 1 == 0 { signed(r.x(rn), int) as u64 } else { r.x(rn) & low(int) };
                set(float::from_int(double, x, op & 1 == 0, 0));
            }
            (0b00100 | 0b00101, _) => r.set_x(rd, float::to_int(double, f(rn), ROUND[4], op & 1 == 0, int, 0)),
            _ if op & 6 == 0 => {
                r.set_x(rd, float::to_int(double, f(rn), ROUND[op as usize >> 3], op & 1 == 0, int, 0));
            }
            _ => return false,
        }
        return true;
    }
    if w >> 31 != 0 || at(29, 1) != 0 {
        return false;
    }
    if at(24, 1) != 0 {
        // Four operands.
        if kind > 1 {
            return false;
        }
        let (mut a, mut sum) = (f(rn), f(at(10, 5)));
        let (o1, o0) = (at(21, 1) != 0, at(15, 1) != 0);
        if o1 {
            sum = float::negate(double, sum);
        }
        if o1 != o0 {
            a = float::negate(double, a);
        }
        set(float::add_product(double, sum, a, f(rm)));
        return true;
    }
    if at(10, 5) == 0b10000 {
        let op = at(15, 6);
        if kind == 2 {
            return false;
        }
        if op >> 2 == 1 {
            let (from, to) = (FORMATS[kind as usize], FORMATS[op as usize & 3]);
            if from == to || to == usize::MAX {
                return false;
            }
            let x = r.v(rn) as u64 & [0xffff, 0xffff_ffff, u64::MAX][from];
            set(float::convert(from, to, x));
            return true;
        }
        if kind == 3 {
            return false;
        }
        set(match op {
            0 => f(rn),
            1 => float::absolute(double, f(rn)),
            2 => float::negate(double, f(rn)),
            3 => float::root(double, f(rn)),
            8..=12 => float::round(double, f(rn), ROUND[op as usize - 8]),
            14 | 15 => float::round(double, f(rn), ROUND[0]),
            _ => return false,
        });
        return true;
    }
    if kind > 1 {
        return false;
    }
    match at(10, 2) {
        0 if at(10, 6) == 0b001000 && at(0, 3) == 0 => {
            let b = if at(3, 1) != 0 { 0 } else { f(rm) };
            r.set_flags(order(float::compare(double, f(rn), b)));
        }
        0 if at(5, 8) == 0b10000000 => set(constant(double, at(13, 8))),
        1 => r.set_flags(if r.holds(at(12, 4)) { order(float::compare(double, f(rn), f(rm))) } else { at(0, 4) }),
        2 => {
            let ops = [Op::Mul, Op::Div, Op::Add, Op::Sub, Op::Max, Op::Min, Op::MaxNumber, Op::MinNumber, Op::Mul];
            let Some(&op) = ops.get(at(12, 4) as usize) else { return false };
            let x = float::two(double, op, f(rn), f(rm));
            set(if at(12, 4) == 8 { float::negate(double, x) } else { x });
        }
        3 => set(f(if r.holds(at(12, 4)) { rn } else { rm })),
        _ => return false,
    }
    true
}

/// The closest number that fits into so many bits.
fn fit(x: i128, sign: bool, bits: u32) -> u64 {
    let (least, most) = if sign { (-(1 << (bits - 1)), (1i128 << (bits - 1)) - 1) } else { (0, (1i128 << bits) - 1) };
    x.clamp(least, most) as u64 & low(bits)
}

/// `x / 2^n`, cut off or rounded.
fn right(x: i128, n: u32, rounds: bool) -> i128 {
    if rounds && n > 0 { (x + (1 << (n - 1))) >> n } else { x >> n }
}

/// Shifts by a register, whose lowest byte is a number with a sign.
fn shift_by(x: i128, by: u64, sign: bool, bits: u32, rounds: bool, fits: bool) -> u64 {
    let by = i32::from(by as i8);
    if by < 0 {
        return right(x, (-by).min(127) as u32, rounds) as u64 & low(bits);
    }
    if !fits {
        return if by >= bits as i32 { 0 } else { (x << by) as u64 & low(bits) };
    }
    let huge = if x == 0 { 0 } else { x.signum() << 100 };
    fit(if by >= bits as i32 { huge } else { x << by }, sign, bits)
}

/// Products of polynomials with bits as their coefficients.
fn polynomial(a: u64, b: u64, bits: u32) -> u128 {
    (0..bits).filter(|i| a >> i & 1 != 0).fold(0, |x, i| x ^ u128::from(b) << i)
}

/// Instructions on vectors, and those on the lowest lane that have the same operations.
fn vector(r: &Registers, w: u32) -> bool {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rd, rn, rm) = (at(0, 5), at(5, 5), at(16, 5));
    let (q, u, size, one) = (at(30, 1), at(29, 1) != 0, at(22, 2), at(28, 1) != 0);
    if at(31, 1) != 0 || one && q == 0 {
        return false;
    }
    let datasize = 64 << q;
    let (a, b, d) = (r.v(rn), r.v(rm), r.v(rd));
    let esize = 8 << size;
    // How many lanes there are of a size, and whether that is allowed.
    let count = |esize: u32| if one { 1 } else { datasize / esize };
    let whole = |esize: u32| one || esize < 64 || q == 1;
    let num = |x: u64, esize: u32| if u { i128::from(x) } else { i128::from(signed(x, esize)) };
    let map = |esize: u32, f: &dyn Fn(u32) -> u64| (0..count(esize)).fold(0, |v, i| put(v, esize, i, f(i)));
    let mask = |x: bool| if x { u64::MAX } else { 0 };
    let done = |x: u128| {
        r.set_v(rd, x);
        true
    };

    if w & 0x8f20_0400 == 0x0e20_0400 {
        // Three registers with the same lanes.
        let op = at(11, 5);
        if op >= 24 {
            let double = at(22, 1) != 0;
            let esize = if double { 64 } else { 32 };
            if !whole(esize) {
                return false;
            }
            let pairs = !one && u && matches!(op, 24 | 26 | 30) && !(op == 26 && at(23, 1) != 0);
            let n = count(esize);
            let lane = |i: u32| {
                if pairs {
                    let both = |j| if j < n { get(a, esize, j) } else { get(b, esize, j - n) };
                    (both(2 * i), both(2 * i + 1))
                } else {
                    (get(a, esize, i), get(b, esize, i))
                }
            };
            let is = |x: Option<Ordering>, least: Ordering| mask(x.is_some_and(|x| x >= least));
            let (greater, equal) = (Ordering::Greater, Ordering::Equal);
            let abs = |x| float::absolute(double, x);
            let high = at(23, 1) != 0;
            let two = |op, i| {
                let (x, y) = lane(i);
                float::two(double, op, x, y)
            };
            let cmp = |i| {
                let (x, y) = lane(i);
                float::compare(double, x, y)
            };
            let cmp_abs = |i| {
                let (x, y) = lane(i);
                float::compare(double, abs(x), abs(y))
            };
            let f: &dyn Fn(u32) -> u64 = match (op, u, high) {
                (24, false, false) | (24, true, false) if !one => &|i| two(Op::MaxNumber, i),
                (24, false, true) | (24, true, true) if !one => &|i| two(Op::MinNumber, i),
                (25, false, _) if !one => &|i| {
                    let (x, y) = lane(i);
                    float::add_product(double, get(d, esize, i), if high { float::negate(double, x) } else { x }, y)
                },
                (26, _, false) if !one => &|i| two(Op::Add, i),
                (26, false, true) if !one => &|i| two(Op::Sub, i),
                (26, true, true) => &|i| abs(two(Op::Sub, i)),
                (27, false, false) => &|i| two(Op::MulX, i),
                (27, true, false) if !one => &|i| two(Op::Mul, i),
                (28, false, false) => &|i| mask(cmp(i) == Some(equal)),
                (28, true, false) => &|i| is(cmp(i), equal),
                (28, true, true) => &|i| is(cmp(i), greater),
                (29, true, false) => &|i| is(cmp_abs(i), equal),
                (29, true, true) => &|i| is(cmp_abs(i), greater),
                (30, _, false) if !one => &|i| two(Op::Max, i),
                (30, _, true) if !one => &|i| two(Op::Min, i),
                (31, false, _) => &|i| {
                    let (x, y) = lane(i);
                    float::step(double, high, x, y)
                },
                (31, true, false) if !one => &|i| two(Op::Div, i),
                _ => return false,
            };
            return done(map(esize, f));
        }
        if op == 3 {
            if one {
                return false;
            }
            let x = match (u, size) {
                (false, 0) => a & b,
                (false, 1) => a & !b,
                (false, 2) => a | b,
                (false, _) => a | !b,
                (true, 0) => a ^ b,
                (true, 1) => d & a | !d & b,
                (true, 2) => b & a | !b & d,
                (true, _) => !b & a | b & d,
            };
            return done(cut(x, datasize));
        }
        if !whole(esize) {
            return false;
        }
        let allowed = match op {
            // Only these have a form for the lowest lane, and only those that saturate have lanes of all sizes.
            1 | 5 | 9 | 11 => true,
            6 | 7 | 8 | 10 | 16 | 17 => !one || esize == 64,
            22 => esize == 16 || esize == 32,
            23 => !one && !u,
            _ => !one && esize < 64,
        };
        if !allowed {
            return false;
        }
        let n = count(esize);
        let lane = |i: u32| {
            if matches!(op, 20 | 21 | 23) {
                let both = |j| if j < n { get(a, esize, j) } else { get(b, esize, j - n) };
                (both(2 * i), both(2 * i + 1))
            } else {
                (get(a, esize, i), get(b, esize, i))
            }
        };
        let f = |i: u32| {
            let (x, y) = lane(i);
            let (sx, sy, dst) = (num(x, esize), num(y, esize), get(d, esize, i));
            match op {
                0 => ((sx + sy) >> 1) as u64,
                1 => fit(sx + sy, !u, esize),
                2 => ((sx + sy + 1) >> 1) as u64,
                4 => ((sx - sy) >> 1) as u64,
                5 => fit(sx - sy, !u, esize),
                6 => mask(sx > sy),
                7 => mask(sx >= sy),
                8..=11 => shift_by(sx, y, !u, esize, op & 2 != 0, op & 1 != 0),
                12 | 20 => sx.max(sy) as u64,
                13 | 21 => sx.min(sy) as u64,
                14 => (sx - sy).unsigned_abs() as u64,
                15 => dst.wrapping_add((sx - sy).unsigned_abs() as u64),
                16 if u => x.wrapping_sub(y),
                16 | 23 => x.wrapping_add(y),
                17 if u => mask(x == y),
                17 => mask(x & y != 0),
                18 if u => dst.wrapping_sub(x.wrapping_mul(y)),
                18 => dst.wrapping_add(x.wrapping_mul(y)),
                19 if u => polynomial(x, y, 8) as u64,
                19 => x.wrapping_mul(y),
                _ => {
                    let product = i128::from(signed(x, esize)) * i128::from(signed(y, esize)) * 2;
                    fit(right(product, esize, u), true, esize)
                }
            }
        };
        if op == 19 && u && size != 0 {
            return false;
        }
        return done(map(esize, &f));
    }
    if w & 0x8f3e_0c00 == 0x0e20_0800 {
        return misc(r, w);
    }
    if w & 0x8f3e_0c00 == 0x0e30_0800 {
        // All lanes to one, or the two lowest ones.
        let op = at(12, 5);
        let double = at(22, 1) != 0;
        let join = |esize: u32, n: u32, f: &dyn Fn(u64, u64) -> u64| {
            // In a tree, which matters for which NaN comes out.
            let mut all: Vec<u64> = (0..n).map(|i| get(a, esize, i)).collect();
            while all.len() > 1 {
                all = all.chunks(2).map(|x| f(x[0], x[1])).collect();
            }
            all[0].into()
        };
        let float = |op: Op, double: bool| move |x: u64, y: u64| float::two(double, op, x, y);
        let high = at(23, 1) != 0;
        if one {
            let bits = if double { 64 } else { 32 };
            let x = match (op, u, high) {
                (27, false, _) if size == 3 => join(64, 2, &|x, y| x.wrapping_add(y)),
                (12, true, false) => join(bits, 2, &float(Op::MaxNumber, double)),
                (12, true, true) => join(bits, 2, &float(Op::MinNumber, double)),
                (13, true, false) => join(bits, 2, &float(Op::Add, double)),
                (15, true, false) => join(bits, 2, &float(Op::Max, double)),
                (15, true, true) => join(bits, 2, &float(Op::Min, double)),
                _ => return false,
            };
            return done(x);
        }
        if op == 12 || op == 15 {
            if !u || double || q == 0 {
                return false;
            }
            let op = match (op, high) {
                (12, false) => Op::MaxNumber,
                (12, true) => Op::MinNumber,
                (_, false) => Op::Max,
                _ => Op::Min,
            };
            return done(join(32, 4, &float(op, false)));
        }
        if esize == 64 || esize == 32 && q == 0 {
            return false;
        }
        let all = (0..count(esize)).map(|i| num(get(a, esize, i), esize));
        let x = match op {
            3 => return done(cut(all.sum::<i128>() as u128, esize * 2)),
            10 => all.max(),
            26 => all.min(),
            27 if !u => Some(all.sum()),
            _ => return false,
        };
        return done(cut(x.unwrap() as u128, esize));
    }
    if w & 0x8f20_0c00 == 0x0e20_0000 {
        // Three registers, with wider lanes in some.
        let op = at(12, 4);
        let part = if one { 0 } else { q * 64 };
        let twice = esize * 2;
        if op == 14 {
            if u || one || !matches!(size, 0 | 3) {
                return false;
            }
            let half = |v: u128| (v >> part) as u64;
            if size == 3 {
                return done(polynomial(half(a), half(b), 64));
            }
            let f = |i| polynomial(get(half(a).into(), 8, i), get(half(b).into(), 8, i), 8) as u64;
            return done((0..8).fold(0, |v, i| put(v, 16, i, f(i))));
        }
        let doubles = matches!(op, 9 | 11 | 13);
        if size == 3 || one && !doubles || doubles && (u || size == 0) {
            return false;
        }
        let lanes = if one { 1 } else { 64 / esize };
        let small = |v: u128, i: u32| num(get(v >> part, esize, i), esize);
        let big = |v: u128, i: u32| num(get(v, twice, i), twice);
        if op == 4 || op == 6 {
            let x = (0..lanes).fold(0, |v, i| {
                let y = get(b, twice, i);
                let x = get(a, twice, i);
                let x = if op == 4 { x.wrapping_add(y) } else { x.wrapping_sub(y) };
                let x = if u { x.wrapping_add(1 << (esize - 1)) } else { x };
                put(v, esize, i, x >> esize)
            });
            return done(if q == 0 { x } else { cut(d, 64) | x << 64 });
        }
        let f = |i: u32| {
            let (x, y, dst) = (small(a, i), small(b, i), big(d, i));
            let twofold = || i128::from(signed(fit(x * y * 2, true, twice), twice));
            match op {
                0 => (x + y) as u64,
                1 => (big(a, i) + y) as u64,
                2 => (x - y) as u64,
                3 => (big(a, i) - y) as u64,
                5 => (dst + (x - y).abs()) as u64,
                7 => (x - y).unsigned_abs() as u64,
                8 => (dst + x * y) as u64,
                10 => (dst - x * y) as u64,
                12 => (x * y) as u64,
                9 => fit(dst + twofold(), true, twice),
                11 => fit(dst - twofold(), true, twice),
                _ => twofold() as u64,
            }
        };
        return op != 15 && done((0..lanes).fold(0, |v, i| put(v, twice, i, f(i))));
    }
    if w & 0x8fe0_8400 == 0x0e00_0400 {
        // Copies of lanes.
        let (imm5, imm4) = (at(16, 5), at(11, 4));
        let size = imm5.trailing_zeros();
        if size > 3 {
            return false;
        }
        let (esize, i) = (8 << size, imm5 >> (size + 1));
        if u {
            let from = imm4 >> size;
            return q == 1 && !one && done(put(d, esize, i, get(a, esize, from)));
        }
        if one {
            return imm4 == 0 && done(get(a, esize, i).into());
        }
        match imm4 {
            0 if whole(esize) => return done(map(esize, &|_| get(a, esize, i))),
            1 if whole(esize) => return done(map(esize, &|_| r.x(rn))),
            3 if q == 1 => return done(put(d, esize, i, r.x(rn))),
            5 if esize < 32 || esize == 32 && q == 1 => {
                r.set_x(rd, signed(get(a, esize, i), esize) as u64 & low(32 << q));
                return true;
            }
            7 if (esize == 64) == (q == 1) => {
                r.set_x(rd, get(a, esize, i));
                return true;
            }
            _ => return false,
        }
    }
    let bytes = |v: u128| v.to_le_bytes();
    if w & 0xbfe0_8400 == 0x2e00_0000 {
        let from = at(11, 4);
        if q == 0 && from >= 8 {
            return false;
        }
        let n = datasize / 8;
        let both = |i: u32| if i < n { bytes(a)[i as usize] } else { bytes(b)[(i - n) as usize] };
        return done((0..n).fold(0, |v, i| put(v, 8, i, both(i + from).into())));
    }
    if w & 0xbfe0_8c00 == 0x0e00_0000 {
        let table: Vec<u8> = (0..=at(13, 2)).flat_map(|i| bytes(r.v((rn + i) % 32))).collect();
        let f = |i: u32| {
            let other = if at(12, 1) != 0 { get(d, 8, i) } else { 0 };
            table.get(bytes(b)[i as usize] as usize).map_or(other, |&x| x.into())
        };
        return done((0..datasize / 8).fold(0, |v, i| put(v, 8, i, f(i))));
    }
    if w & 0xbf20_8c00 == 0x0e00_0800 {
        if !whole(esize) {
            return false;
        }
        let (op, n) = (at(12, 3), count(esize));
        let part = op >> 2;
        let both = |i: u32| if i < n { get(a, esize, i) } else { get(b, esize, i - n) };
        let f: &dyn Fn(u32) -> u64 = match op & 3 {
            1 => &|i| both(2 * i + part),
            2 => &|i| get(if i & 1 == 0 { a } else { b }, esize, i / 2 * 2 + part),
            3 => &|i| get(if i & 1 == 0 { a } else { b }, esize, part * n / 2 + i / 2),
            _ => return false,
        };
        return done(map(esize, f));
    }
    if w & 0x9ff8_0400 == 0x0f00_0400 && !one {
        // Constants.
        let (x, mode) = (at(16, 3) << 5 | at(5, 5), at(12, 4));
        let every = |esize: u32, x: u64| (0..128 / esize).fold(0, |v, i| put(v, esize, i, x));
        let wide = u64::from(x);
        let imm = match mode >> 1 {
            i @ 0..=3 => every(32, wide << (8 * i)),
            i @ 4..=5 => every(16, wide << (8 * (i - 4))),
            6 if mode & 1 == 0 => every(32, wide << 8 | 0xff),
            6 => every(32, wide << 16 | 0xffff),
            _ => match (mode & 1, u) {
                (0, false) => every(8, wide),
                (0, true) => (0..8).fold(0, |v, i| put(v, 8, i, mask(x >> i & 1 != 0))) * (1 | 1 << 64),
                (_, false) => every(32, constant(false, x)),
                (_, true) if q == 1 => every(64, constant(true, x)),
                _ => return false,
            },
        };
        if at(11, 1) != 0 {
            return false;
        }
        let x = match (mode < 12 && mode & 1 != 0, u) {
            (true, false) => d | imm,
            (true, true) => d & !imm,
            (false, true) if mode < 14 => !imm,
            _ => imm,
        };
        return done(cut(x, datasize));
    }
    if w & 0x8f80_0400 == 0x0f00_0400 {
        return shift_constant(r, w);
    }
    if w & 0x8f00_0400 == 0x0f00_0000 {
        return by_element(r, w);
    }
    false
}

/// Two registers.
fn misc(r: &Registers, w: u32) -> bool {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rd, rn, op) = (at(0, 5), at(5, 5), at(12, 5));
    let (q, u, size, one) = (at(30, 1), at(29, 1) != 0, at(22, 2), at(28, 1) != 0);
    let (a, d) = (r.v(rn), r.v(rd));
    let esize = 8 << size;
    let count = |esize: u32| if one { 1 } else { (64 << q) / esize };
    let whole = |esize: u32| one || esize < 64 || q == 1;
    let num = |x: u64, esize: u32| if u { i128::from(x) } else { i128::from(signed(x, esize)) };
    let map = |esize: u32, f: &dyn Fn(u64, u64) -> u64| {
        (0..count(esize)).fold(0, |v, i| put(v, esize, i, f(get(a, esize, i), get(d, esize, i))))
    };
    let mask = |x: bool| if x { u64::MAX } else { 0 };
    let done = |x: u128| {
        r.set_v(rd, x);
        true
    };
    let (high, double) = (at(23, 1) != 0, at(22, 1) != 0);
    let fsize = if double { 64 } else { 32 };
    // Where a narrower result goes, and where a narrower operand is.
    let part = if one { 0 } else { q };
    let narrow = |esize: u32, f: &dyn Fn(u64) -> u64| {
        let n = if one { 1 } else { 64 / esize };
        let x = (0..n).fold(0, |v, i| put(v, esize, i, f(get(a, esize * 2, i))));
        done(if part == 0 { x } else { cut(d, 64) | x << 64 })
    };
    match (op, u) {
        (0 | 1, _) if !one => {
            let group = match (op, u) {
                (0, false) => 64,
                (0, true) => 32,
                (_, false) => 16,
                _ => return false,
            };
            let n = group / esize;
            if n < 2 {
                return false;
            }
            done((0..count(esize)).fold(0, |v, i| put(v, esize, i / n * n + (n - 1 - i % n), get(a, esize, i))))
        }
        (2 | 6, _) if !one && size < 3 => {
            let f = |i: u32| {
                let sum = num(get(a, esize, 2 * i), esize) + num(get(a, esize, 2 * i + 1), esize);
                let sum = if op == 6 { sum + i128::from(get(d, esize * 2, i)) } else { sum };
                sum as u64
            };
            done((0..count(esize) / 2).fold(0, |v, i| put(v, esize * 2, i, f(i))))
        }
        // Saturating sums of numbers of which one has a sign and the other has none.
        (3, _) if whole(esize) => done(map(esize, &|x, dst| {
            let (x, dst) = if u {
                (i128::from(signed(x, esize)), i128::from(dst))
            } else {
                (i128::from(x), i128::from(signed(dst, esize)))
            };
            fit(x + dst, !u, esize)
        })),
        (4, _) if !one && size < 3 => done(map(esize, &|x, _| {
            let y = if u { x } else { (x ^ x >> 1) & low(esize - 1) };
            u64::from(y.leading_zeros()) - u64::from(64 - esize) - u64::from(!u)
        })),
        (5, false) if !one && size == 0 => done(map(8, &|x, _| x.count_ones().into())),
        (5, true) if !one && size == 0 => done(map(8, &|x, _| !x)),
        (5, true) if !one && size == 1 => done(map(8, &|x, _| (x as u8).reverse_bits().into())),
        (7, _) if whole(esize) => done(map(esize, &|x, _| {
            let x = i128::from(signed(x, esize));
            fit(if u { -x } else { x.abs() }, true, esize)
        })),
        (8..=11, _) if whole(esize) && (!one || size == 3) => {
            let f: fn(i64) -> bool = match (op, u) {
                (8, false) => |x| x > 0,
                (8, true) => |x| x >= 0,
                (9, false) => |x| x == 0,
                (9, true) => |x| x <= 0,
                (10, false) => |x| x < 0,
                (11, _) => {
                    let f = |x: u64, _| if u { x.wrapping_neg() } else { signed(x, esize).unsigned_abs() };
                    return done(map(esize, &f));
                }
                _ => return false,
            };
            done(map(esize, &|x, _| mask(f(signed(x, esize)))))
        }
        (12..=14, _) if high && whole(fsize) => {
            let f: fn(Ordering) -> bool = match (op, u) {
                (12, false) => |x| x.is_gt(),
                (12, true) => |x| x.is_ge(),
                (13, false) => |x| x.is_eq(),
                (13, true) => |x| x.is_le(),
                (14, false) => |x| x.is_lt(),
                _ => return false,
            };
            done(map(fsize, &|x, _| mask(float::compare(double, x, 0).is_some_and(f))))
        }
        (15, false) if high && whole(fsize) && !one => done(map(fsize, &|x, _| float::absolute(double, x))),
        (15, true) if high && whole(fsize) && !one => done(map(fsize, &|x, _| float::negate(double, x))),
        (18, false) if !one && size < 3 => narrow(esize, &|x| x),
        (18, true) if size < 3 => narrow(esize, &|x| fit(signed(x, esize * 2).into(), false, esize)),
        (20, _) if size < 3 => narrow(esize, &|x| fit(num(x, esize * 2), !u, esize)),
        (19, true) if !one && size < 3 => {
            let half = a >> (part * 64);
            done((0..64 / esize).fold(0, |v, i| put(v, esize * 2, i, get(half, esize, i) << esize)))
        }
        (22, false) if !one && !high => {
            let (to, from) = if double { (1, 2) } else { (0, 1) };
            narrow(fsize / 2, &|x| float::convert(from, to, x))
        }
        (23, false) if !one && !high => {
            let (from, to) = if double { (1, 2) } else { (0, 1) };
            let half = a >> (part * 64);
            let f = |i| float::convert(from, to, get(half, fsize / 2, i));
            done((0..128 / fsize).fold(0, |v, i| put(v, fsize, i, f(i))))
        }
        _ if !whole(fsize) => false,
        (24 | 25, _) if !one => {
            let how = match (op, u, high) {
                (24, false, false) => 0,
                (24, false, true) => 1,
                (25, false, false) => 2,
                (25, false, true) => 3,
                (24, true, false) => 4,
                (25, true, _) => 0,
                _ => return false,
            };
            done(map(fsize, &|x, _| float::round(double, x, ROUND[how])))
        }
        (26..=28, _) if op < 28 || !high => {
            let how = match (op, high) {
                (26, false) => 0,
                (26, true) => 1,
                (27, false) => 2,
                (27, true) => 3,
                _ => 4,
            };
            done(map(fsize, &|x, _| float::to_int(double, x, ROUND[how], !u, fsize, 0)))
        }
        (29, _) if !high => {
            done(map(fsize, &|x, _| float::from_int(double, if u { x } else { signed(x, fsize) as u64 }, !u, 0)))
        }
        (29, false) => done(map(fsize, &|x, _| float::reciprocal(double, x))),
        (29, true) => done(map(fsize, &|x, _| float::root_reciprocal(double, x))),
        (31, true) if high && !one => done(map(fsize, &|x, _| float::root(double, x))),
        _ => false,
    }
}

fn shift_constant(r: &Registers, w: u32) -> bool {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rd, rn, op) = (at(0, 5), at(5, 5), at(11, 5));
    let (q, u, one) = (at(30, 1), at(29, 1) != 0, at(28, 1) != 0);
    let imm = at(16, 7);
    if imm < 8 {
        return false;
    }
    let (a, d) = (r.v(rn), r.v(rd));
    let esize = 8 << (31 - (imm >> 3).leading_zeros());
    let (down, up) = (esize * 2 - imm, imm - esize);
    let num = |x: u64, esize: u32| if u { i128::from(x) } else { i128::from(signed(x, esize)) };
    let done = |x: u128| {
        r.set_v(rd, x);
        true
    };
    if op == 20 {
        if esize == 64 || one {
            return false;
        }
        let half = a >> (q * 64);
        return done(
            (0..64 / esize).fold(0, |v, i| put(v, esize * 2, i, (num(get(half, esize, i), esize) << up) as u64)),
        );
    }
    if (16..20).contains(&op) {
        // Narrower ones, cut off or with the closest that fits.
        if esize == 64 || one && op < 18 && !u {
            return false;
        }
        let f = |i: u32| {
            let x = get(a, esize * 2, i);
            let from = if op >= 18 && u { i128::from(x) } else { i128::from(signed(x, esize * 2)) };
            let x = right(from, down, op & 1 != 0);
            match (op >= 18, u) {
                (false, false) => x as u64,
                (true, false) => fit(x, true, esize),
                _ => fit(x, false, esize),
            }
        };
        let x = (0..if one { 1 } else { 64 / esize }).fold(0, |v, i| put(v, esize, i, f(i)));
        return done(if q == 0 || one { x } else { cut(d, 64) | x << 64 });
    }
    let saturates = op == 14 || op == 12;
    if esize == 64 && q == 0 && !one || one && esize < 64 && op < 28 && !saturates {
        return false;
    }
    if op >= 28 && esize < 32 {
        return false;
    }
    let double = esize == 64;
    let f = |i: u32| {
        let (x, dst) = (get(a, esize, i), get(d, esize, i));
        Some(match (op, u) {
            (0 | 2 | 4 | 6, _) => {
                let x = right(num(x, esize), down, op & 4 != 0) as u64;
                if op & 2 != 0 { dst.wrapping_add(x) } else { x }
            }
            (8, true) => {
                let mask = if down == 64 { 0 } else { low(esize) >> down };
                dst & !mask | if down == 64 { 0 } else { x >> down }
            }
            (10, false) => x << up,
            (10, true) => dst & low(up) | x << up,
            (12, true) => fit(i128::from(signed(x, esize)) << up, false, esize),
            (14, _) => fit(num(x, esize) << up, !u, esize),
            (28, _) => float::from_int(double, if u { x } else { signed(x, esize) as u64 }, !u, down),
            (31, _) => float::to_int(double, x, ROUND[3], !u, esize, down),
            _ => return None,
        })
    };
    let n = if one { 1 } else { (64 << q) / esize };
    match (0..n).try_fold(0, |v, i| Some(put(v, esize, i, f(i)?))) {
        Some(x) => done(x),
        None => false,
    }
}

/// Products with one lane of the second register.
fn by_element(r: &Registers, w: u32) -> bool {
    let at = |low: u32, n: u32| w >> low & ((1 << n) - 1);
    let (rd, rn, op) = (at(0, 5), at(5, 5), at(12, 4));
    let (q, u, size, one) = (at(30, 1), at(29, 1) != 0, at(22, 2), at(28, 1) != 0);
    let (h, l, m) = (at(11, 1), at(21, 1), at(20, 1));
    let (a, d) = (r.v(rn), r.v(rd));
    let done = |x: u128| {
        r.set_v(rd, x);
        true
    };
    if matches!(op, 1 | 5 | 9) {
        let double = size == 3;
        if size < 2 || double && l != 0 || double && q == 0 || u && op != 9 {
            return false;
        }
        let esize = if double { 64 } else { 32 };
        let y = get(r.v(at(16, 5)), esize, if double { h } else { h << 1 | l });
        let f = |i: u32| {
            let (x, dst) = (get(a, esize, i), get(d, esize, i));
            match op {
                1 => float::add_product(double, dst, x, y),
                5 => float::add_product(double, dst, float::negate(double, x), y),
                _ => float::two(double, if u { Op::MulX } else { Op::Mul }, x, y),
            }
        };
        let n = if one { 1 } else { (64 << q) / esize };
        return done((0..n).fold(0, |v, i| put(v, esize, i, f(i))));
    }
    let (y, esize) = match size {
        1 => (get(r.v(at(16, 4)), 16, h << 2 | l << 1 | m), 16),
        2 => (get(r.v(at(16, 5)), 32, h << 1 | l), 32),
        _ => return false,
    };
    let num = |x: u64, esize: u32| if u { i128::from(x) } else { i128::from(signed(x, esize)) };
    let sign = |x: u64| i128::from(signed(x, esize));
    let long = matches!(op, 2 | 3 | 6 | 7 | 10 | 11);
    if long {
        let (twice, part) = (esize * 2, if one { 0 } else { q * 64 });
        let doubles = op & 1 != 0;
        if one && !doubles || doubles && u {
            return false;
        }
        let f = |i: u32| {
            let (x, dst) = (get(a >> part, esize, i), get(d, twice, i));
            let product = num(x, esize) * num(y, esize);
            let twofold = i128::from(signed(fit(product * 2, true, twice), twice));
            let dst_signed = i128::from(signed(dst, twice));
            match op {
                2 => dst.wrapping_add(product as u64),
                6 => dst.wrapping_sub(product as u64),
                10 => product as u64,
                3 => fit(dst_signed + twofold, true, twice),
                7 => fit(dst_signed - twofold, true, twice),
                _ => twofold as u64,
            }
        };
        let n = if one { 1 } else { 64 / esize };
        return done((0..n).fold(0, |v, i| put(v, twice, i, f(i))));
    }
    let f = |x: u64, dst: u64| {
        Some(match (op, u) {
            (0, true) if !one => dst.wrapping_add(x.wrapping_mul(y)),
            (4, true) if !one => dst.wrapping_sub(x.wrapping_mul(y)),
            (8, false) if !one => x.wrapping_mul(y),
            (12 | 13, false) => fit(right(sign(x) * sign(y) * 2, esize, op == 13), true, esize),
            _ => return None,
        })
    };
    let n = if one { 1 } else { (64 << q) / esize };
    match (0..n).try_fold(0, |v, i| Some(put(v, esize, i, f(get(a, esize, i), get(d, esize, i))?))) {
        Some(x) => done(x),
        None => false,
    }
}
