//! AArch64 (A64, ARMv8.0-A baseline plus optional FEAT_LSE `casal`) instruction encoder.
//!
//! Every instruction is a single 32-bit little-endian word, so jumps and literal loads are patched cleanly in place
//! without variable-length relaxation.

#![allow(dead_code, clippy::too_many_arguments)]

pub(crate) const X0: u8 = 0;
pub(crate) const X1: u8 = 1;
pub(crate) const X2: u8 = 2;
pub(crate) const X3: u8 = 3;
pub(crate) const X4: u8 = 4;
pub(crate) const X5: u8 = 5;
pub(crate) const X16: u8 = 16;
pub(crate) const X17: u8 = 17;
pub(crate) const X18: u8 = 18;
pub(crate) const X26: u8 = 26;
pub(crate) const X27: u8 = 27;
pub(crate) const X28: u8 = 28;
pub(crate) const FP: u8 = 29;
pub(crate) const LR: u8 = 30;
pub(crate) const SP: u8 = 31;
pub(crate) const XZR: u8 = 31;

pub(crate) const NOP: u32 = 0xd503_201f;

/// A64 condition codes (4 bits). Flipping bit 0 gives the exact opposite.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Cc {
    Eq = 0x0,
    Ne = 0x1,
    Hs = 0x2, // unsigned >= (CS)
    Lo = 0x3, // unsigned <  (CC)
    Mi = 0x4, // negative / FP ordered <
    Pl = 0x5, // non-negative / FP >= or unordered
    Vs = 0x6, // overflow / FP unordered
    Vc = 0x7, // no overflow / FP ordered
    Hi = 0x8, // unsigned >
    Ls = 0x9, // unsigned <= / FP ordered <=
    Ge = 0xa, // signed >=
    Lt = 0xb, // signed <
    Gt = 0xc, // signed >
    Le = 0xd, // signed <=
}

impl Cc {
    pub fn not(self) -> Self {
        match self as u8 ^ 1 {
            0x0 => Cc::Eq,
            0x1 => Cc::Ne,
            0x2 => Cc::Hs,
            0x3 => Cc::Lo,
            0x4 => Cc::Mi,
            0x5 => Cc::Pl,
            0x6 => Cc::Vs,
            0x7 => Cc::Vc,
            0x8 => Cc::Hi,
            0x9 => Cc::Ls,
            0xa => Cc::Ge,
            0xb => Cc::Lt,
            0xc => Cc::Gt,
            _ => Cc::Le,
        }
    }
}

/// Shift kind for shifted-register integer instructions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Shift {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
    Ror = 3,
}

/// Register-offset extension kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Extend {
    Uxtw = 0b010,
    Lsl = 0b011, // also Uxtx
    Sxtw = 0b110,
    Sxtx = 0b111,
}

/// Bitwise logical operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Logic {
    And,
    Bic,
    Orr,
    Orn,
    Eor,
    Eon,
    Ands,
}

/// Scalar two-operand floating-point operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Fp {
    Mul = 0,
    Div = 1,
    Add = 2,
    Sub = 3,
}

/// A branch instruction written before its target offset is known.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fixup {
    /// Byte offset of the instruction word in `Asm::code`.
    pub at: usize,
    pub kind: FixupKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FixupKind {
    /// `b` / `bl` (±128 MiB, imm26 << 2).
    B26,
    /// `b.cond` / `cbz` / `cbnz` / `ldr literal` (±1 MiB, imm19 << 2).
    B19,
    /// `tbz` / `tbnz` (±32 KiB, imm14 << 2).
    B14,
}

/// Maximum signed displacement reachable by `b` / `bl`, in bytes.
pub(crate) const B26_RANGE: usize = 128 << 20;

/// Encodes `val` as a 13-bit A64 logical immediate `(N << 12) | (immr << 6) | imms`.
pub(crate) fn encode_logical_imm(wide: bool, val: u64) -> Option<u32> {
    let size = if wide { 64u32 } else { 32u32 };
    let full = if wide { u64::MAX } else { u64::from(u32::MAX) };
    let v = val & full;
    if v == 0 || v == full {
        return None;
    }
    // Find the smallest repeating element width `esize` in {2, 4, 8, 16, 32, 64}.
    let mut esize = size;
    while esize > 2 {
        let half = esize / 2;
        let mask = (1u64 << half) - 1;
        if (v & mask) != ((v >> half) & mask) {
            break;
        }
        esize = half;
    }
    let emask = if esize == 64 { u64::MAX } else { (1u64 << esize) - 1 };
    let elem = v & emask;
    let ones = elem.count_ones();
    let ones_mask = (1u64 << ones) - 1;
    let immr = if elem & 1 == 0 {
        let tz = elem.trailing_zeros();
        if (elem >> tz) != ones_mask {
            return None;
        }
        esize - tz
    } else {
        let inv = (!elem) & emask;
        let tz_inv = inv.trailing_zeros();
        let zeros = esize - ones;
        let zeros_mask = (1u64 << zeros) - 1;
        if (inv >> tz_inv) != zeros_mask {
            return None;
        }
        // `inv` occupies `[tz_inv, tz_inv + zeros)`; the remaining 1s sit at the top of `elem`.
        esize - (tz_inv + zeros)
    };
    let (n, imms) = if esize == 64 { (1u32, ones - 1) } else { (0u32, ((!(esize * 2 - 1)) & 0x3f) | (ones - 1)) };
    Some((n << 12) | (immr << 6) | imms)
}

/// Returns whether `imm` fits in a single `add`/`sub` immediate (12-bit unsigned, optionally shifted left by 12).
pub(crate) fn encode_add_imm(imm: u32) -> Option<(bool, u32)> {
    if imm < 4096 {
        Some((false, imm))
    } else if imm & 0xfff == 0 && (imm >> 12) < 4096 {
        Some((true, imm >> 12))
    } else {
        None
    }
}

/// Encodes a `b` or `bl` instruction targeting `to` from `at`, returning `None` if outside ±128 MiB.
pub(crate) fn encode_branch26(link: bool, at: usize, to: usize) -> Option<u32> {
    let diff = (to as i64).wrapping_sub(at as i64);
    if diff & 3 != 0 {
        return None;
    }
    let imm = diff >> 2;
    if !(-(1 << 25)..(1 << 25)).contains(&imm) {
        return None;
    }
    let base = if link { 0x9400_0000 } else { 0x1400_0000 };
    Some(base | (imm as u32 & 0x03ff_ffff))
}

#[inline]
fn sf(wide: bool) -> u32 {
    u32::from(wide) << 31
}

#[inline]
fn r(reg: u8) -> u32 {
    debug_assert!(reg < 32);
    u32::from(reg & 31)
}

/// Emitted A64 machine code buffer.
#[derive(Default)]
pub(crate) struct Asm {
    pub code: Vec<u8>,
    /// Runtime address of byte 0, when known (enables `adrp`/`adr` for nearby addresses).
    pub base: Option<usize>,
}

impl Asm {
    pub fn here(&self) -> usize {
        self.code.len()
    }

    #[inline]
    pub fn w(&mut self, word: u32) {
        self.code.extend_from_slice(&word.to_le_bytes());
    }

    pub fn read_word(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap())
    }

    pub fn write_word(&mut self, at: usize, word: u32) {
        self.code[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }

    pub fn align(&mut self, to: usize) {
        while !self.code.len().is_multiple_of(to) {
            self.w(NOP);
        }
    }

    pub fn nop(&mut self) {
        self.w(NOP);
    }

    pub fn dmb_ish(&mut self) {
        self.w(0xd503_3bbf);
    }

    pub fn clrex(&mut self) {
        self.w(0xd503_3f5f);
    }

    // ---- Move & immediates ----

    pub fn movz(&mut self, wide: bool, rd: u8, imm16: u16, shift: u8) {
        debug_assert!(shift % 16 == 0 && shift < if wide { 64 } else { 32 });
        let hw = u32::from(shift / 16);
        self.w(sf(wide) | 0x5280_0000 | (hw << 21) | (u32::from(imm16) << 5) | r(rd));
    }

    pub fn movn(&mut self, wide: bool, rd: u8, imm16: u16, shift: u8) {
        debug_assert!(shift % 16 == 0 && shift < if wide { 64 } else { 32 });
        let hw = u32::from(shift / 16);
        self.w(sf(wide) | 0x1280_0000 | (hw << 21) | (u32::from(imm16) << 5) | r(rd));
    }

    pub fn movk(&mut self, wide: bool, rd: u8, imm16: u16, shift: u8) {
        debug_assert!(shift % 16 == 0 && shift < if wide { 64 } else { 32 });
        let hw = u32::from(shift / 16);
        self.w(sf(wide) | 0x7280_0000 | (hw << 21) | (u32::from(imm16) << 5) | r(rd));
    }

    /// Moves GPR `rn` to `rd` (32-bit zero-extends upper half). Never use when `rd` or `rn` is `SP`.
    pub fn mov(&mut self, wide: bool, rd: u8, rn: u8) {
        debug_assert!(rd != SP && rn != SP);
        if wide && rd == rn {
            return;
        }
        self.orr_shifted(wide, rd, XZR, rn, Shift::Lsl, 0);
    }

    /// Moves between `rd` and `rn` where either or both may be `SP`.
    pub fn mov_sp(&mut self, rd: u8, rn: u8) {
        if rd == rn {
            return;
        }
        self.add_imm(true, rd, rn, 0, false);
    }

    /// Materializes a constant in `rd` using the shortest `movz`/`movn`/`orr #imm`/`movk` sequence.
    /// Zero-extends when `val` fits in 32 bits.
    pub fn imm(&mut self, rd: u8, val: u64) {
        debug_assert!(rd != SP);
        let wide = val >> 32 != 0;
        if val == 0 {
            self.movz(false, rd, 0, 0);
            return;
        }
        if !wide {
            let v = val as u32;
            let (lo, hi) = (v as u16, (v >> 16) as u16);
            if hi == 0 {
                self.movz(false, rd, lo, 0);
            } else if lo == 0 {
                self.movz(false, rd, hi, 16);
            } else if hi == 0xffff {
                self.movn(false, rd, !lo, 0);
            } else if lo == 0xffff {
                self.movn(false, rd, !hi, 16);
            } else if let Some(enc) = encode_logical_imm(false, val) {
                self.logic_imm_raw(false, 0x3200_0000, rd, XZR, enc);
            } else {
                self.movz(false, rd, lo, 0);
                self.movk(false, rd, hi, 16);
            }
            return;
        }
        let chunks = [val as u16, (val >> 16) as u16, (val >> 32) as u16, (val >> 48) as u16];
        let zeros = chunks.iter().filter(|&&c| c == 0).count();
        let ones = chunks.iter().filter(|&&c| c == 0xffff).count();
        if zeros >= 3 {
            let i = chunks.iter().position(|&c| c != 0).unwrap();
            self.movz(true, rd, chunks[i], (i * 16) as u8);
            return;
        }
        if ones >= 3 {
            if let Some(i) = chunks.iter().position(|&c| c != 0xffff) {
                self.movn(true, rd, !chunks[i], (i * 16) as u8);
            } else {
                self.movn(true, rd, 0, 0);
            }
            return;
        }
        if let Some(enc) = encode_logical_imm(true, val) {
            self.logic_imm_raw(true, 0x3200_0000, rd, XZR, enc);
            return;
        }
        // Choose `movz` vs `movn` to minimize `movk` instructions.
        if ones > zeros {
            let first = chunks.iter().position(|&c| c != 0xffff).unwrap();
            self.movn(true, rd, !chunks[first], (first * 16) as u8);
            for (i, &c) in chunks.iter().enumerate() {
                if i != first && c != 0xffff {
                    self.movk(true, rd, c, (i * 16) as u8);
                }
            }
        } else {
            let first = chunks.iter().position(|&c| c != 0).unwrap();
            self.movz(true, rd, chunks[first], (first * 16) as u8);
            for (i, &c) in chunks.iter().enumerate() {
                if i != first && c != 0 {
                    self.movk(true, rd, c, (i * 16) as u8);
                }
            }
        }
    }

    /// Emits a fixed-width 4-instruction `movz` + 3 `movk` placeholder for later patching via [`Self::patch_u64`].
    /// Returns the byte offset of the first instruction.
    pub fn imm64_patchable(&mut self, rd: u8) -> usize {
        let at = self.here();
        self.movz(true, rd, 0, 0);
        self.movk(true, rd, 0, 16);
        self.movk(true, rd, 0, 32);
        self.movk(true, rd, 0, 48);
        at
    }

    /// Patches the 4-instruction `movz`/`movk` sequence starting at `at` with `val`.
    pub fn patch_u64(&mut self, at: usize, val: u64) {
        for i in 0..4usize {
            let word = self.read_word(at + i * 4);
            let imm = ((val >> (i * 16)) as u32) & 0xffff;
            self.write_word(at + i * 4, (word & !(0xffff << 5)) | (imm << 5));
        }
    }

    /// Emits `adrp` + `add` to materialize `target` if within ±4 GiB of `self.base + here`, else falls back to `imm`.
    pub fn addr(&mut self, rd: u8, target: usize) {
        if let Some(base) = self.base {
            let pc = base + self.here();
            let diff = (target as i64).wrapping_sub(pc as i64);
            if (-(1 << 20)..(1 << 20)).contains(&diff) {
                self.adr(rd, diff as i32);
                return;
            }
            let page_diff = ((target as i64) >> 12) - ((pc as i64) >> 12);
            if (-(1 << 20)..(1 << 20)).contains(&page_diff) {
                self.adrp(rd, page_diff as i32);
                let lo = (target & 0xfff) as u32;
                if lo != 0 {
                    self.add_imm(true, rd, rd, lo, false);
                }
                return;
            }
        }
        self.imm(rd, target as u64);
    }

    pub fn adr(&mut self, rd: u8, imm21: i32) {
        let u = imm21 as u32;
        self.w(0x1000_0000 | ((u & 3) << 29) | (((u >> 2) & 0x7_ffff) << 5) | r(rd));
    }

    pub fn adrp(&mut self, rd: u8, page_diff: i32) {
        let u = page_diff as u32;
        self.w(0x9000_0000 | ((u & 3) << 29) | (((u >> 2) & 0x7_ffff) << 5) | r(rd));
    }

    // ---- Integer add / sub / compare ----

    pub fn add_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        self.w(sf(wide) | 0x1100_0000 | (u32::from(shift12) << 22) | (imm12 << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn adds_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        self.w(sf(wide) | 0x3100_0000 | (u32::from(shift12) << 22) | (imm12 << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn sub_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        self.w(sf(wide) | 0x5100_0000 | (u32::from(shift12) << 22) | (imm12 << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn subs_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u32, shift12: bool) {
        debug_assert!(imm12 < 4096);
        self.w(sf(wide) | 0x7100_0000 | (u32::from(shift12) << 22) | (imm12 << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn add_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8) {
        debug_assert!(shift != Shift::Ror && amt < if wide { 64 } else { 32 });
        let op = sf(wide) | 0x0b00_0000 | (u32::from(shift as u8) << 22) | (r(rm) << 16) | (u32::from(amt) << 10);
        self.w(op | (r(rn) << 5) | r(rd));
    }

    pub fn adds_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8) {
        debug_assert!(shift != Shift::Ror && amt < if wide { 64 } else { 32 });
        let op = sf(wide) | 0x2b00_0000 | (u32::from(shift as u8) << 22) | (r(rm) << 16) | (u32::from(amt) << 10);
        self.w(op | (r(rn) << 5) | r(rd));
    }

    pub fn sub_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8) {
        debug_assert!(shift != Shift::Ror && amt < if wide { 64 } else { 32 });
        let op = sf(wide) | 0x4b00_0000 | (u32::from(shift as u8) << 22) | (r(rm) << 16) | (u32::from(amt) << 10);
        self.w(op | (r(rn) << 5) | r(rd));
    }

    pub fn subs_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8) {
        debug_assert!(shift != Shift::Ror && amt < if wide { 64 } else { 32 });
        let op = sf(wide) | 0x6b00_0000 | (u32::from(shift as u8) << 22) | (r(rm) << 16) | (u32::from(amt) << 10);
        self.w(op | (r(rn) << 5) | r(rd));
    }

    pub fn add_ext(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, ext: Extend, shift: u8) {
        debug_assert!(shift <= 4);
        let op = sf(wide) | 0x0b20_0000 | (r(rm) << 16) | (u32::from(ext as u8) << 13) | (u32::from(shift) << 10);
        self.w(op | (r(rn) << 5) | r(rd));
    }

    pub fn sub_ext(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, ext: Extend, shift: u8) {
        debug_assert!(shift <= 4);
        let op = sf(wide) | 0x4b20_0000 | (r(rm) << 16) | (u32::from(ext as u8) << 13) | (u32::from(shift) << 10);
        self.w(op | (r(rn) << 5) | r(rd));
    }

    pub fn subs_ext(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, ext: Extend, shift: u8) {
        debug_assert!(shift <= 4);
        let op = sf(wide) | 0x6b20_0000 | (r(rm) << 16) | (u32::from(ext as u8) << 13) | (u32::from(shift) << 10);
        self.w(op | (r(rn) << 5) | r(rd));
    }

    pub fn add(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) {
        if rd == SP || rn == SP {
            self.add_ext(wide, rd, rn, rm, Extend::Lsl, 0);
        } else {
            self.add_shifted(wide, rd, rn, rm, Shift::Lsl, 0);
        }
    }

    pub fn sub(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) {
        if rd == SP || rn == SP {
            self.sub_ext(wide, rd, rn, rm, Extend::Lsl, 0);
        } else {
            self.sub_shifted(wide, rd, rn, rm, Shift::Lsl, 0);
        }
    }

    pub fn neg(&mut self, wide: bool, rd: u8, rm: u8) {
        self.sub_shifted(wide, rd, XZR, rm, Shift::Lsl, 0);
    }

    pub fn cmp(&mut self, wide: bool, rn: u8, rm: u8) {
        if rn == SP {
            self.subs_ext(wide, XZR, rn, rm, Extend::Lsl, 0);
        } else {
            self.subs_shifted(wide, XZR, rn, rm, Shift::Lsl, 0);
        }
    }

    pub fn cmp_imm(&mut self, wide: bool, rn: u8, imm12: u32, shift12: bool) {
        self.subs_imm(wide, XZR, rn, imm12, shift12);
    }

    pub fn cmn_imm(&mut self, wide: bool, rn: u8, imm12: u32, shift12: bool) {
        self.adds_imm(wide, XZR, rn, imm12, shift12);
    }

    /// Adds signed `delta` to `rn` into `rd`, using `scratch` (which must differ from `rn` and `rd` if `delta` doesn't fit)
    /// when `delta` cannot be encoded directly.
    pub fn add_const(&mut self, wide: bool, rd: u8, rn: u8, delta: i64, scratch: u8) {
        let delta = if wide { delta } else { delta as i32 as i64 };
        if delta == 0 {
            if wide {
                self.mov_sp(rd, rn);
            } else {
                self.mov(false, rd, rn);
            }
            return;
        }
        if delta > 0 && delta <= u32::MAX as i64 {
            let u = delta as u32;
            if let Some((sh, imm)) = encode_add_imm(u) {
                self.add_imm(wide, rd, rn, imm, sh);
                return;
            }
            if u < (1 << 24) {
                self.add_imm(wide, rd, rn, u >> 12, true);
                self.add_imm(wide, rd, rd, u & 0xfff, false);
                return;
            }
        }
        if delta < 0
            && let Ok(u) = u32::try_from(delta.unsigned_abs())
        {
            if let Some((sh, imm)) = encode_add_imm(u) {
                self.sub_imm(wide, rd, rn, imm, sh);
                return;
            }
            if u < (1 << 24) {
                self.sub_imm(wide, rd, rn, u >> 12, true);
                self.sub_imm(wide, rd, rd, u & 0xfff, false);
                return;
            }
        }
        debug_assert!(scratch != rn || rd == scratch);
        if scratch == rn {
            // `delta` is huge and `rn` equals `scratch`; caller should use a distinct scratch.
            panic!("add_const scratch aliases rn ({rn})");
        }
        self.imm(scratch, if wide { delta as u64 } else { u64::from(delta as u32) });
        self.add(wide, rd, rn, scratch);
    }

    /// Compares `rn` with `imm` (signed 32-bit for `wide = false`, arbitrary 64-bit for `wide = true`).
    pub fn cmp_const(&mut self, wide: bool, rn: u8, imm: u64, scratch: u8) {
        let s = if wide { imm as i64 } else { imm as i32 as i64 };
        if s >= 0
            && s <= u32::MAX as i64
            && let Some((sh, v)) = encode_add_imm(s as u32)
        {
            self.cmp_imm(wide, rn, v, sh);
            return;
        }
        if s < 0
            && let Some((sh, v)) = u32::try_from(s.unsigned_abs()).ok().and_then(encode_add_imm)
        {
            self.cmn_imm(wide, rn, v, sh);
            return;
        }
        debug_assert_ne!(scratch, rn);
        self.imm(scratch, if wide { imm } else { u64::from(imm as u32) });
        self.cmp(wide, rn, scratch);
    }

    // ---- Logical & bitfield ----

    pub fn logic_imm_raw(&mut self, wide: bool, base: u32, rd: u8, rn: u8, imm13: u32) {
        self.w(sf(wide) | base | (imm13 << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn logic_imm(&mut self, op: Logic, wide: bool, rd: u8, rn: u8, val: u64) -> bool {
        let Some(enc) = encode_logical_imm(wide, val) else { return false };
        let base = match op {
            Logic::And => 0x1200_0000,
            Logic::Orr => 0x3200_0000,
            Logic::Eor => 0x5200_0000,
            Logic::Ands => 0x7200_0000,
            _ => return false,
        };
        self.logic_imm_raw(wide, base, rd, rn, enc);
        true
    }

    pub fn logic_const(&mut self, op: Logic, wide: bool, rd: u8, rn: u8, val: u64, scratch: u8) {
        if self.logic_imm(op, wide, rd, rn, val) {
            return;
        }
        let full = if wide { u64::MAX } else { u64::from(u32::MAX) };
        let v = val & full;
        if v == 0 {
            match op {
                Logic::And => self.movz(false, rd, 0, 0),
                Logic::Orr | Logic::Eor => self.mov(wide, rd, rn),
                Logic::Ands => self.cmp_imm(wide, XZR, 0, false),
                _ => unreachable!(),
            }
            return;
        }
        if v == full {
            match op {
                Logic::And => self.mov(wide, rd, rn),
                Logic::Orr => self.imm(rd, full),
                Logic::Eor => self.logic_shifted(Logic::Orn, wide, rd, XZR, rn, Shift::Lsl, 0),
                Logic::Ands => self.tst(wide, rn, rn),
                _ => unreachable!(),
            }
            return;
        }
        debug_assert_ne!(scratch, rn);
        self.imm(scratch, v);
        self.logic_shifted(op, wide, rd, rn, scratch, Shift::Lsl, 0);
    }

    pub fn logic_shifted(&mut self, op: Logic, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8) {
        debug_assert!(amt < if wide { 64 } else { 32 });
        let base = match op {
            Logic::And => 0x0a00_0000,
            Logic::Bic => 0x0a20_0000,
            Logic::Orr => 0x2a00_0000,
            Logic::Orn => 0x2a20_0000,
            Logic::Eor => 0x4a00_0000,
            Logic::Eon => 0x4a20_0000,
            Logic::Ands => 0x6a00_0000,
        };
        let w = sf(wide) | base | (u32::from(shift as u8) << 22) | (r(rm) << 16) | (u32::from(amt) << 10);
        self.w(w | (r(rn) << 5) | r(rd));
    }

    pub fn orr_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, amt: u8) {
        self.logic_shifted(Logic::Orr, wide, rd, rn, rm, shift, amt);
    }

    pub fn tst(&mut self, wide: bool, rn: u8, rm: u8) {
        self.logic_shifted(Logic::Ands, wide, XZR, rn, rm, Shift::Lsl, 0);
    }

    pub fn tst_const(&mut self, wide: bool, rn: u8, mask: u64, scratch: u8) {
        self.logic_const(Logic::Ands, wide, XZR, rn, mask, scratch);
    }

    pub fn sbfm(&mut self, wide: bool, rd: u8, rn: u8, immr: u8, imms: u8) {
        let n = u32::from(wide) << 22;
        self.w(sf(wide) | 0x1300_0000 | n | (u32::from(immr) << 16) | (u32::from(imms) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn ubfm(&mut self, wide: bool, rd: u8, rn: u8, immr: u8, imms: u8) {
        let n = u32::from(wide) << 22;
        self.w(sf(wide) | 0x5300_0000 | n | (u32::from(immr) << 16) | (u32::from(imms) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn extr(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, lsb: u8) {
        let n = u32::from(wide) << 22;
        self.w(sf(wide) | 0x1380_0000 | n | (r(rm) << 16) | (u32::from(lsb) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn shift_imm(&mut self, shift: Shift, wide: bool, rd: u8, rn: u8, amt: u8) {
        let w = if wide { 64 } else { 32 };
        let amt = amt % w;
        if amt == 0 {
            self.mov(wide, rd, rn);
            return;
        }
        match shift {
            Shift::Lsl => self.ubfm(wide, rd, rn, w - amt, w - 1 - amt),
            Shift::Lsr => self.ubfm(wide, rd, rn, amt, w - 1),
            Shift::Asr => self.sbfm(wide, rd, rn, amt, w - 1),
            Shift::Ror => self.extr(wide, rd, rn, rn, amt),
        }
    }

    pub fn sext(&mut self, bytes: u8, wide: bool, rd: u8, rn: u8) {
        match bytes {
            1 => self.sbfm(wide, rd, rn, 0, 7),
            2 => self.sbfm(wide, rd, rn, 0, 15),
            4 => self.sbfm(true, rd, rn, 0, 31),
            _ => unreachable!("sext {bytes}"),
        }
    }

    pub fn zext(&mut self, bytes: u8, rd: u8, rn: u8) {
        match bytes {
            1 => self.ubfm(false, rd, rn, 0, 7),
            2 => self.ubfm(false, rd, rn, 0, 15),
            4 => self.mov(false, rd, rn),
            _ => unreachable!("zext {bytes}"),
        }
    }

    // ---- 1-source, 2-source, 3-source integer ----

    pub fn clz(&mut self, wide: bool, rd: u8, rn: u8) {
        self.w(sf(wide) | 0x5ac0_1000 | (r(rn) << 5) | r(rd));
    }

    pub fn rev(&mut self, wide: bool, rd: u8, rn: u8) {
        let base = if wide { 0xdac0_0c00 } else { 0x5ac0_0800 };
        self.w(base | (r(rn) << 5) | r(rd));
    }

    pub fn rev16(&mut self, wide: bool, rd: u8, rn: u8) {
        self.w(sf(wide) | 0x5ac0_0400 | (r(rn) << 5) | r(rd));
    }

    pub fn rev32(&mut self, rd: u8, rn: u8) {
        self.w(0xdac0_0800 | (r(rn) << 5) | r(rd));
    }

    pub fn shift_reg(&mut self, shift: Shift, wide: bool, rd: u8, rn: u8, rm: u8) {
        let base = match shift {
            Shift::Lsl => 0x1ac0_2000,
            Shift::Lsr => 0x1ac0_2400,
            Shift::Asr => 0x1ac0_2800,
            Shift::Ror => 0x1ac0_2c00,
        };
        self.w(sf(wide) | base | (r(rm) << 16) | (r(rn) << 5) | r(rd));
    }

    pub fn sdiv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) {
        self.w(sf(wide) | 0x1ac0_0c00 | (r(rm) << 16) | (r(rn) << 5) | r(rd));
    }

    pub fn udiv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) {
        self.w(sf(wide) | 0x1ac0_0800 | (r(rm) << 16) | (r(rn) << 5) | r(rd));
    }

    pub fn madd(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, ra: u8) {
        self.w(sf(wide) | 0x1b00_0000 | (r(rm) << 16) | (r(ra) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn msub(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, ra: u8) {
        self.w(sf(wide) | 0x1b00_8000 | (r(rm) << 16) | (r(ra) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn mul(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) {
        self.madd(wide, rd, rn, rm, XZR);
    }

    pub fn smull(&mut self, rd: u8, rn: u8, rm: u8) {
        self.w(0x9b20_0000 | (r(rm) << 16) | (r(XZR) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn umull(&mut self, rd: u8, rn: u8, rm: u8) {
        self.w(0x9ba0_0000 | (r(rm) << 16) | (r(XZR) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn smulh(&mut self, rd: u8, rn: u8, rm: u8) {
        self.w(0x9b40_7c00 | (r(rm) << 16) | (r(rn) << 5) | r(rd));
    }

    pub fn umulh(&mut self, rd: u8, rn: u8, rm: u8) {
        self.w(0x9bc0_7c00 | (r(rm) << 16) | (r(rn) << 5) | r(rd));
    }

    pub fn csel(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, cc: Cc) {
        self.w(sf(wide) | 0x1a80_0000 | (r(rm) << 16) | (u32::from(cc as u8) << 12) | (r(rn) << 5) | r(rd));
    }

    pub fn cset(&mut self, wide: bool, rd: u8, cc: Cc) {
        self.w(sf(wide) | 0x1a80_0400 | (r(XZR) << 16) | (u32::from(cc.not() as u8) << 12) | (r(XZR) << 5) | r(rd));
    }

    // ---- Branches & patching ----

    pub fn b(&mut self) -> Fixup {
        let at = self.here();
        self.w(0x1400_0000);
        Fixup { at, kind: FixupKind::B26 }
    }

    pub fn bl(&mut self) -> Fixup {
        let at = self.here();
        self.w(0x9400_0000);
        Fixup { at, kind: FixupKind::B26 }
    }

    pub fn b_cc(&mut self, cc: Cc) -> Fixup {
        let at = self.here();
        self.w(0x5400_0000 | u32::from(cc as u8));
        Fixup { at, kind: FixupKind::B19 }
    }

    pub fn cbz(&mut self, wide: bool, rt: u8) -> Fixup {
        let at = self.here();
        self.w(sf(wide) | 0x3400_0000 | r(rt));
        Fixup { at, kind: FixupKind::B19 }
    }

    pub fn cbnz(&mut self, wide: bool, rt: u8) -> Fixup {
        let at = self.here();
        self.w(sf(wide) | 0x3500_0000 | r(rt));
        Fixup { at, kind: FixupKind::B19 }
    }

    pub fn tbz(&mut self, rt: u8, bit: u8) -> Fixup {
        let at = self.here();
        let b5 = u32::from(bit >> 5) << 31;
        let b40 = u32::from(bit & 31) << 19;
        self.w(b5 | 0x3600_0000 | b40 | r(rt));
        Fixup { at, kind: FixupKind::B14 }
    }

    pub fn tbnz(&mut self, rt: u8, bit: u8) -> Fixup {
        let at = self.here();
        let b5 = u32::from(bit >> 5) << 31;
        let b40 = u32::from(bit & 31) << 19;
        self.w(b5 | 0x3700_0000 | b40 | r(rt));
        Fixup { at, kind: FixupKind::B14 }
    }

    pub fn b_to(&mut self, to: usize) {
        let f = self.b();
        self.patch(f, to);
    }

    pub fn b_cc_to(&mut self, cc: Cc, to: usize) {
        let f = self.b_cc(cc);
        self.patch(f, to);
    }

    pub fn cbz_to(&mut self, wide: bool, rt: u8, to: usize) {
        let f = self.cbz(wide, rt);
        self.patch(f, to);
    }

    pub fn cbnz_to(&mut self, wide: bool, rt: u8, to: usize) {
        let f = self.cbnz(wide, rt);
        self.patch(f, to);
    }

    pub fn br(&mut self, rn: u8) {
        self.w(0xd61f_0000 | (r(rn) << 5));
    }

    pub fn blr(&mut self, rn: u8) {
        self.w(0xd63f_0000 | (r(rn) << 5));
    }

    pub fn ret(&mut self) {
        self.w(0xd65f_0000 | (r(LR) << 5));
    }

    pub fn patch(&mut self, fix: Fixup, to: usize) {
        let diff = (to as i64).wrapping_sub(fix.at as i64);
        assert_eq!(diff & 3, 0, "branch target not 4-byte aligned");
        let imm = diff >> 2;
        let word = self.read_word(fix.at);
        let patched = match fix.kind {
            FixupKind::B26 => {
                assert!((-(1 << 25)..(1 << 25)).contains(&imm), "branch26 out of range: {diff}");
                (word & !0x03ff_ffff) | (imm as u32 & 0x03ff_ffff)
            }
            FixupKind::B19 => {
                assert!((-(1 << 18)..(1 << 18)).contains(&imm), "branch19 out of range: {diff}");
                (word & !(0x7_ffff << 5)) | ((imm as u32 & 0x7_ffff) << 5)
            }
            FixupKind::B14 => {
                assert!((-(1 << 13)..(1 << 13)).contains(&imm), "branch14 out of range: {diff}");
                (word & !(0x3fff << 5)) | ((imm as u32 & 0x3fff) << 5)
            }
        };
        self.write_word(fix.at, patched);
    }

    pub fn land(&mut self, fix: Fixup) {
        self.patch(fix, self.here());
    }

    // ---- Loads and stores ----

    fn ldst_fields(bytes: u8, load: bool, signed: bool, wide: bool, float: bool) -> (u32, u32, u32, u8) {
        if float {
            match bytes {
                4 => (2, 1, u32::from(load), 2),
                8 => (3, 1, u32::from(load), 3),
                16 => (0, 1, if load { 3 } else { 2 }, 4),
                _ => unreachable!("float access {bytes}"),
            }
        } else {
            let (size, scale) = match bytes {
                1 => (0, 0),
                2 => (1, 1),
                4 => (2, 2),
                8 => (3, 3),
                _ => unreachable!("int access {bytes}"),
            };
            let opc = if !load {
                0
            } else if !signed {
                1
            } else if bytes == 4 {
                debug_assert!(wide);
                2
            } else if wide {
                2
            } else {
                3
            };
            (size, 0, opc, scale)
        }
    }

    pub fn ldst_uoff(
        &mut self,
        bytes: u8,
        load: bool,
        signed: bool,
        wide: bool,
        float: bool,
        rt: u8,
        rn: u8,
        off: u32,
    ) {
        let (size, v, opc, scale) = Self::ldst_fields(bytes, load, signed, wide, float);
        debug_assert_eq!(off & ((1 << scale) - 1), 0);
        let imm12 = off >> scale;
        debug_assert!(imm12 < 4096);
        self.w((size << 30) | 0x3900_0000 | (v << 26) | (opc << 22) | (imm12 << 10) | (r(rn) << 5) | r(rt));
    }

    pub fn ldst_unscaled(
        &mut self,
        bytes: u8,
        load: bool,
        signed: bool,
        wide: bool,
        float: bool,
        rt: u8,
        rn: u8,
        off: i32,
    ) {
        debug_assert!((-256..=255).contains(&off));
        let (size, v, opc, _) = Self::ldst_fields(bytes, load, signed, wide, float);
        let imm9 = (off as u32) & 0x1ff;
        self.w((size << 30) | 0x3800_0000 | (v << 26) | (opc << 22) | (imm9 << 12) | (r(rn) << 5) | r(rt));
    }

    pub fn ldst_reg(
        &mut self,
        bytes: u8,
        load: bool,
        signed: bool,
        wide: bool,
        float: bool,
        rt: u8,
        rn: u8,
        rm: u8,
        ext: Extend,
        scaled: bool,
    ) {
        let (size, v, opc, _) = Self::ldst_fields(bytes, load, signed, wide, float);
        let s = u32::from(scaled);
        let w = (size << 30) | 0x3820_0800 | (v << 26) | (opc << 22) | (r(rm) << 16);
        self.w(w | (u32::from(ext as u8) << 13) | (s << 12) | (r(rn) << 5) | r(rt));
    }

    /// Returns whether `off` can be encoded directly as a single `ldr`/`str`/`ldur`/`stur` instruction.
    pub fn ldst_offset_fits(bytes: u8, off: i64) -> bool {
        let scale = bytes.trailing_zeros();
        let align_mask = (1i64 << scale) - 1;
        (off >= 0 && (off & align_mask) == 0 && (off >> scale) < 4096) || (-256..=255).contains(&off)
    }

    /// Emits a load or store at `[rn + off]`, using `scratch` (distinct from `rn` and, for stores, `rt`) if out of range.
    #[allow(clippy::too_many_arguments)]
    pub fn ldst_off(
        &mut self,
        bytes: u8,
        load: bool,
        signed: bool,
        wide: bool,
        float: bool,
        rt: u8,
        rn: u8,
        off: i64,
        scratch: u8,
    ) {
        let scale = bytes.trailing_zeros();
        let align_mask = (1i64 << scale) - 1;
        if off >= 0 && (off & align_mask) == 0 && (off >> scale) < 4096 {
            self.ldst_uoff(bytes, load, signed, wide, float, rt, rn, off as u32);
        } else if (-256..=255).contains(&off) {
            self.ldst_unscaled(bytes, load, signed, wide, float, rt, rn, off as i32);
        } else {
            debug_assert!(scratch != rn && (load || float || scratch != rt));
            // For positive aligned offsets up to 16 MiB, fold the high 12 bits into `add` and low 12 bits into `ldr`/`str`.
            if off > 0 && (off & align_mask) == 0 && off < (4096i64 << scale) + (4095i64 << 12) && off < (1 << 24) {
                let hi = (off as u32) & 0x00ff_f000;
                let lo = (off as u32) & 0xfff;
                if hi != 0 {
                    self.add_imm(true, scratch, rn, hi >> 12, true);
                    self.ldst_uoff(bytes, load, signed, wide, float, rt, scratch, lo);
                    return;
                }
            }
            self.add_const(true, scratch, rn, off, scratch);
            self.ldst_uoff(bytes, load, signed, wide, float, rt, scratch, 0);
        }
    }

    /// Convenience wrapper for loading a 32/64-bit integer at `[rn + off]`.
    pub fn ldr(&mut self, wide: bool, rt: u8, rn: u8, off: i64, scratch: u8) {
        self.ldst_off(if wide { 8 } else { 4 }, true, false, wide, false, rt, rn, off, scratch);
    }

    /// Convenience wrapper for storing a 32/64-bit integer at `[rn + off]`.
    pub fn str(&mut self, bytes: u8, rt: u8, rn: u8, off: i64, scratch: u8) {
        self.ldst_off(bytes, false, false, bytes == 8, false, rt, rn, off, scratch);
    }

    pub fn ldr_lit_q(&mut self, vt: u8) -> Fixup {
        let at = self.here();
        self.w(0x9c00_0000 | r(vt));
        Fixup { at, kind: FixupKind::B19 }
    }

    pub fn ldr_lit_x(&mut self, xt: u8) -> Fixup {
        let at = self.here();
        self.w(0x5800_0000 | r(xt));
        Fixup { at, kind: FixupKind::B19 }
    }

    fn pair(&mut self, mode: u32, opc: u32, v: u32, load: bool, rt: u8, rt2: u8, rn: u8, off: i32, shift: u8) {
        debug_assert_eq!(off & ((1 << shift) - 1), 0);
        let imm7 = off >> shift;
        debug_assert!((-64..=63).contains(&imm7), "pair offset {off} out of range");
        let w = (opc << 30) | mode | (v << 26) | (u32::from(load) << 22) | (((imm7 as u32) & 0x7f) << 15);
        self.w(w | (r(rt2) << 10) | (r(rn) << 5) | r(rt));
    }

    pub fn stp_x(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2900_0000, 2, 0, false, rt, rt2, rn, off, 3);
    }
    pub fn stp_x_pre(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2980_0000, 2, 0, false, rt, rt2, rn, off, 3);
    }
    pub fn ldp_x(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2900_0000, 2, 0, true, rt, rt2, rn, off, 3);
    }
    pub fn ldp_x_post(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2880_0000, 2, 0, true, rt, rt2, rn, off, 3);
    }
    pub fn stp_d(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2900_0000, 1, 1, false, rt, rt2, rn, off, 3);
    }
    pub fn ldp_d(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2900_0000, 1, 1, true, rt, rt2, rn, off, 3);
    }
    pub fn stp_q(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2900_0000, 2, 1, false, rt, rt2, rn, off, 4);
    }
    pub fn ldp_q(&mut self, rt: u8, rt2: u8, rn: u8, off: i32) {
        self.pair(0x2900_0000, 2, 1, true, rt, rt2, rn, off, 4);
    }

    // ---- Atomics ----

    fn atomic_size(bytes: u8) -> u32 {
        match bytes {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => unreachable!("atomic {bytes}"),
        }
    }

    pub fn ldaxr(&mut self, bytes: u8, rt: u8, rn: u8) {
        self.w((Self::atomic_size(bytes) << 30) | 0x085f_fc00 | (r(rn) << 5) | r(rt));
    }

    pub fn stlxr(&mut self, bytes: u8, rs: u8, rt: u8, rn: u8) {
        debug_assert!(rs != rt && rs != rn);
        self.w((Self::atomic_size(bytes) << 30) | 0x0800_fc00 | (r(rs) << 16) | (r(rn) << 5) | r(rt));
    }

    /// FEAT_LSE `casal[b|h] rs, rt, [rn]`.
    pub fn casal(&mut self, bytes: u8, rs: u8, rt: u8, rn: u8) {
        self.w((Self::atomic_size(bytes) << 30) | 0x08e0_fc00 | (r(rs) << 16) | (r(rn) << 5) | r(rt));
    }

    // ---- FP status/control ----

    pub fn mrs_fpcr(&mut self, rt: u8) {
        self.w(0xd53b_4400 | r(rt));
    }
    pub fn msr_fpcr(&mut self, rt: u8) {
        self.w(0xd51b_4400 | r(rt));
    }
    pub fn mrs_fpsr(&mut self, rt: u8) {
        self.w(0xd53b_4420 | r(rt));
    }
    pub fn msr_fpsr(&mut self, rt: u8) {
        self.w(0xd51b_4420 | r(rt));
    }

    // ---- Scalar floating point ----

    pub fn fp(&mut self, op: Fp, double: bool, rd: u8, rn: u8, rm: u8) {
        let ftype = u32::from(double) << 22;
        self.w(0x1e20_0800 | ftype | (r(rm) << 16) | (u32::from(op as u8) << 12) | (r(rn) << 5) | r(rd));
    }

    pub fn fp1(&mut self, opcode: u8, double: bool, rd: u8, rn: u8) {
        let ftype = u32::from(double) << 22;
        self.w(0x1e20_4000 | ftype | (u32::from(opcode) << 15) | (r(rn) << 5) | r(rd));
    }

    /// Scalar `fmov s/d, s/d` (clears upper bits of the destination vector register).
    pub fn fmov_scalar(&mut self, double: bool, rd: u8, rn: u8) {
        self.fp1(0, double, rd, rn);
    }

    pub fn fneg_scalar(&mut self, double: bool, rd: u8, rn: u8) {
        self.fp1(2, double, rd, rn);
    }

    pub fn fsqrt_scalar(&mut self, double: bool, rd: u8, rn: u8) {
        self.fp1(3, double, rd, rn);
    }

    /// `mode`: 0=nearest (`frintn`), 1=floor (`frintm`), 2=ceil (`frintp`), 3=trunc (`frintz`).
    pub fn frint_scalar(&mut self, mode: u8, double: bool, rd: u8, rn: u8) {
        let opcode = match mode {
            0 => 8,  // frintn
            1 => 10, // frintm
            2 => 9,  // frintp
            _ => 11, // frintz
        };
        self.fp1(opcode, double, rd, rn);
    }

    pub fn fcvt(&mut self, to_double: bool, rd: u8, rn: u8) {
        let base = if to_double { 0x1e22_c000 } else { 0x1e62_4000 };
        self.w(base | (r(rn) << 5) | r(rd));
    }

    pub fn fcmp(&mut self, double: bool, rn: u8, rm: u8) {
        let ftype = u32::from(double) << 22;
        self.w(0x1e20_2000 | ftype | (r(rm) << 16) | (r(rn) << 5));
    }

    pub fn fcsel(&mut self, double: bool, rd: u8, rn: u8, rm: u8, cc: Cc) {
        let ftype = u32::from(double) << 22;
        self.w(0x1e20_0c00 | ftype | (r(rm) << 16) | (u32::from(cc as u8) << 12) | (r(rn) << 5) | r(rd));
    }

    /// Scalar fused multiply-add:
    /// - `(false, false)`: `fmadd`  = `ra + rn * rm`
    /// - `(false, true)`:  `fmsub`  = `ra - rn * rm`
    /// - `(true, false)`:  `fnmadd` = `-ra - rn * rm`
    /// - `(true, true)`:   `fnmsub` = `rn * rm - ra`
    pub fn fma_scalar(&mut self, o1: bool, o0: bool, double: bool, rd: u8, rn: u8, rm: u8, ra: u8) {
        let w = 0x1f00_0000 | (u32::from(double) << 22) | (u32::from(o1) << 21) | (r(rm) << 16);
        self.w(w | (u32::from(o0) << 15) | (r(ra) << 10) | (r(rn) << 5) | r(rd));
    }

    pub fn scvtf_scalar(&mut self, wide_int: bool, double: bool, rd: u8, rn: u8) {
        self.w(sf(wide_int) | 0x1e22_0000 | (u32::from(double) << 22) | (r(rn) << 5) | r(rd));
    }

    pub fn fcvtzs_scalar(&mut self, wide_int: bool, double: bool, rd: u8, rn: u8) {
        self.w(sf(wide_int) | 0x1e38_0000 | (u32::from(double) << 22) | (r(rn) << 5) | r(rd));
    }

    pub fn fmov_from_gpr(&mut self, wide: bool, vd: u8, rn: u8) {
        let base = if wide { 0x9e67_0000 } else { 0x1e27_0000 };
        self.w(base | (r(rn) << 5) | r(vd));
    }

    pub fn fmov_to_gpr(&mut self, wide: bool, rd: u8, vn: u8) {
        let base = if wide { 0x9e66_0000 } else { 0x1e26_0000 };
        self.w(base | (r(vn) << 5) | r(rd));
    }

    // ---- NEON (Advanced SIMD, 128-bit Q=1 unless noted) ----

    /// `mov vd.16b, vn.16b` (encoded as `orr vd.16b, vn.16b, vn.16b`).
    pub fn vmov(&mut self, vd: u8, vn: u8) {
        if vd != vn {
            self.vorr(vd, vn, vn);
        }
    }

    /// `movi vd.2d, #0` (all 128 bits zero).
    pub fn vzero(&mut self, vd: u8) {
        self.w(0x6f00_e400 | r(vd));
    }

    /// `movi vd.16b, #imm8`.
    pub fn vmovi_b(&mut self, vd: u8, imm8: u8) {
        let abc = u32::from(imm8 >> 5) & 7;
        let defgh = u32::from(imm8 & 0x1f);
        self.w(0x4f00_e400 | (abc << 16) | (defgh << 5) | r(vd));
    }

    /// `movi vd.4s, #imm8`.
    pub fn vmovi_s(&mut self, vd: u8, imm8: u8) {
        let abc = u32::from(imm8 >> 5) & 7;
        let defgh = u32::from(imm8 & 0x1f);
        self.w(0x4f00_0400 | (abc << 16) | (defgh << 5) | r(vd));
    }

    pub fn vand(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x4e20_1c00 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }
    pub fn vbic(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x4e60_1c00 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }
    pub fn vorr(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x4ea0_1c00 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }
    pub fn vorn(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x4ee0_1c00 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }
    pub fn veor(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x6e20_1c00 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }
    /// `bsl vd.16b, vn.16b, vm.16b`: `vd = (vd & vn) | (!vd & vm)`.
    pub fn vbsl(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x6e60_1c00 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }
    pub fn vnot(&mut self, vd: u8, vn: u8) {
        self.w(0x6e20_5800 | (r(vn) << 5) | r(vd));
    }

    pub fn v3same(&mut self, u: bool, size: u8, opcode: u8, vd: u8, vn: u8, vm: u8) {
        let w = 0x4e20_0400 | (u32::from(u) << 29) | (u32::from(size) << 22) | (r(vm) << 16);
        self.w(w | (u32::from(opcode) << 11) | (r(vn) << 5) | r(vd));
    }

    pub fn v2misc(&mut self, u: bool, size: u8, opcode: u8, vd: u8, vn: u8) {
        let w = 0x4e20_0800 | (u32::from(u) << 29) | (u32::from(size) << 22);
        self.w(w | (u32::from(opcode) << 12) | (r(vn) << 5) | r(vd));
    }

    pub fn vadd(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        self.v3same(false, sz, 0b10000, vd, vn, vm);
    }
    pub fn vsub(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, sz, 0b10000, vd, vn, vm);
    }
    pub fn vmul(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        debug_assert!(sz <= 2);
        self.v3same(false, sz, 0b10011, vd, vn, vm);
    }
    pub fn vsmin(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        debug_assert!(sz <= 2);
        self.v3same(false, sz, 0b01101, vd, vn, vm);
    }
    pub fn vumin(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        debug_assert!(sz <= 2);
        self.v3same(true, sz, 0b01101, vd, vn, vm);
    }
    pub fn vsmax(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        debug_assert!(sz <= 2);
        self.v3same(false, sz, 0b01100, vd, vn, vm);
    }
    pub fn vumax(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        debug_assert!(sz <= 2);
        self.v3same(true, sz, 0b01100, vd, vn, vm);
    }
    pub fn vcmeq(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, sz, 0b10001, vd, vn, vm);
    }
    pub fn vcmgt(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        self.v3same(false, sz, 0b00110, vd, vn, vm);
    }
    pub fn vcmhs(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, sz, 0b00111, vd, vn, vm);
    }
    pub fn vushl(&mut self, sz: u8, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, sz, 0b01000, vd, vn, vm);
    }
    pub fn vabs(&mut self, sz: u8, vd: u8, vn: u8) {
        self.v2misc(false, sz, 0b01011, vd, vn);
    }
    pub fn vneg(&mut self, sz: u8, vd: u8, vn: u8) {
        self.v2misc(true, sz, 0b01011, vd, vn);
    }

    /// `xtn vd.2s, vn.2d` (`sz = 2`).
    pub fn vxtn(&mut self, sz: u8, vd: u8, vn: u8) {
        self.w(0x0e21_2800 | (u32::from(sz) << 22) | (r(vn) << 5) | r(vd));
    }
    /// `smull vd.2d, vn.2s, vm.2s` / `umull`.
    pub fn vmull(&mut self, unsigned: bool, sz: u8, vd: u8, vn: u8, vm: u8) {
        self.w(0x0e20_c000
            | (u32::from(unsigned) << 29)
            | (u32::from(sz) << 22)
            | (r(vm) << 16)
            | (r(vn) << 5)
            | r(vd));
    }
    /// `sxtl` / `uxtl` (`sshll` / `ushll` with shift 0). `sz` is source lane size: 0=8->16, 1=16->32, 2=32->64.
    pub fn vxtl(&mut self, unsigned: bool, sz: u8, vd: u8, vn: u8) {
        let immh = 1u32 << sz;
        self.w(0x0f00_a400 | (u32::from(unsigned) << 29) | (immh << 19) | (r(vn) << 5) | r(vd));
    }

    /// Vector shift by immediate (`n` in `1..=bits` for right shifts, `0..bits` for left shift).
    pub fn vshl_imm(&mut self, sz: u8, vd: u8, vn: u8, n: u8) {
        let bits = 8u8 << sz;
        debug_assert!(n < bits);
        let imm = u32::from(bits + n);
        self.w(0x4f00_5400 | (imm << 16) | (r(vn) << 5) | r(vd));
    }
    pub fn vshr_imm(&mut self, signed: bool, sz: u8, vd: u8, vn: u8, n: u8) {
        let bits = 8u8 << sz;
        debug_assert!((1..=bits).contains(&n));
        let imm = u32::from(2 * bits - n);
        self.w(0x4f00_0400 | (u32::from(!signed) << 29) | (imm << 16) | (r(vn) << 5) | r(vd));
    }

    // Vector FP (sz: 0=4s, 1=2d).
    pub fn vfadd(&mut self, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(false, u8::from(double), 0b11010, vd, vn, vm);
    }
    pub fn vfsub(&mut self, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(false, 2 | u8::from(double), 0b11010, vd, vn, vm);
    }
    pub fn vfmul(&mut self, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, u8::from(double), 0b11011, vd, vn, vm);
    }
    pub fn vfdiv(&mut self, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, u8::from(double), 0b11111, vd, vn, vm);
    }
    /// `fmla vd, vn, vm` (`vd += vn * vm`) / `fmls` (`vd -= vn * vm`).
    pub fn vfmla(&mut self, sub: bool, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(false, (u8::from(sub) << 1) | u8::from(double), 0b11001, vd, vn, vm);
    }
    pub fn vfcmeq(&mut self, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(false, u8::from(double), 0b11100, vd, vn, vm);
    }
    pub fn vfcmge(&mut self, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, u8::from(double), 0b11100, vd, vn, vm);
    }
    pub fn vfcmgt(&mut self, double: bool, vd: u8, vn: u8, vm: u8) {
        self.v3same(true, 2 | u8::from(double), 0b11100, vd, vn, vm);
    }
    pub fn vfneg(&mut self, double: bool, vd: u8, vn: u8) {
        self.v2misc(true, 2 | u8::from(double), 0b01111, vd, vn);
    }
    pub fn vfsqrt(&mut self, double: bool, vd: u8, vn: u8) {
        self.v2misc(true, 2 | u8::from(double), 0b11111, vd, vn);
    }
    /// `mode`: 0=nearest, 1=floor, 2=ceil, 3=trunc.
    pub fn vfrint(&mut self, mode: u8, double: bool, vd: u8, vn: u8) {
        let d = u8::from(double);
        match mode {
            0 => self.v2misc(false, d, 0b11000, vd, vn),     // frintn
            1 => self.v2misc(false, d, 0b11001, vd, vn),     // frintm
            2 => self.v2misc(false, 2 | d, 0b11000, vd, vn), // frintp
            _ => self.v2misc(false, 2 | d, 0b11001, vd, vn), // frintz
        }
    }
    pub fn vscvtf(&mut self, double: bool, vd: u8, vn: u8) {
        self.v2misc(false, u8::from(double), 0b11101, vd, vn);
    }
    pub fn vfcvtzs(&mut self, double: bool, vd: u8, vn: u8) {
        self.v2misc(false, 2 | u8::from(double), 0b11011, vd, vn);
    }
    /// `uminv s_d, vn.4s` (unsigned minimum across 4x32-bit lanes).
    pub fn vuminv_s(&mut self, vd: u8, vn: u8) {
        self.w(0x6eb1_a800 | (r(vn) << 5) | r(vd));
    }

    // Permute / copy / table.
    pub fn vrev16(&mut self, vd: u8, vn: u8) {
        self.v2misc(false, 0, 0b00001, vd, vn);
    }
    pub fn vrev32(&mut self, sz: u8, vd: u8, vn: u8) {
        self.v2misc(true, sz, 0b00000, vd, vn);
    }
    pub fn vrev64(&mut self, sz: u8, vd: u8, vn: u8) {
        self.v2misc(false, sz, 0b00000, vd, vn);
    }
    pub fn vext(&mut self, vd: u8, vn: u8, vm: u8, index: u8) {
        debug_assert!(index < 16);
        self.w(0x6e00_0000 | (r(vm) << 16) | (u32::from(index) << 11) | (r(vn) << 5) | r(vd));
    }
    pub fn vperm2(&mut self, sz: u8, opcode: u8, vd: u8, vn: u8, vm: u8) {
        self.w(0x4e00_0800 | (u32::from(sz) << 22) | (r(vm) << 16) | (u32::from(opcode) << 12) | (r(vn) << 5) | r(vd));
    }
    pub fn vtbl1(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x4e00_0000 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }
    pub fn vtbl2(&mut self, vd: u8, vn: u8, vm: u8) {
        self.w(0x4e00_2000 | (r(vm) << 16) | (r(vn) << 5) | r(vd));
    }

    fn imm5(sz: u8, index: u8) -> u32 {
        (u32::from(index) << (sz + 1)) | (1u32 << sz)
    }

    /// `dup vd.t, rn` (general-purpose register to all lanes).
    pub fn vdup_gpr(&mut self, sz: u8, vd: u8, rn: u8) {
        let imm5 = 1u32 << sz;
        self.w(0x4e00_0c00 | (imm5 << 16) | (r(rn) << 5) | r(vd));
    }
    /// `dup vd.t, vn.t[index]` (vector lane to all lanes).
    pub fn vdup_lane(&mut self, sz: u8, vd: u8, vn: u8, index: u8) {
        let imm5 = Self::imm5(sz, index);
        self.w(0x4e00_0400 | (imm5 << 16) | (r(vn) << 5) | r(vd));
    }
    /// Scalar `dup v_d, vn.s/d[index]` (clears upper bits of `vd`).
    pub fn vdup_scalar(&mut self, sz: u8, vd: u8, vn: u8, index: u8) {
        let imm5 = Self::imm5(sz, index);
        self.w(0x5e00_0400 | (imm5 << 16) | (r(vn) << 5) | r(vd));
    }
    /// `umov rd, vn.t[index]` (zero-extends to 32/64 bits; `q=1` only for `sz=3`).
    pub fn vumov(&mut self, sz: u8, rd: u8, vn: u8, index: u8) {
        let q = u32::from(sz == 3) << 30;
        let imm5 = Self::imm5(sz, index);
        self.w(0x0e00_3c00 | q | (imm5 << 16) | (r(vn) << 5) | r(rd));
    }
    /// `ins vd.t[index], rn`.
    pub fn vins_gpr(&mut self, sz: u8, vd: u8, index: u8, rn: u8) {
        let imm5 = Self::imm5(sz, index);
        self.w(0x4e00_1c00 | (imm5 << 16) | (r(rn) << 5) | r(vd));
    }
    /// `ins vd.t[dst], vn.t[src]`.
    pub fn vins_lane(&mut self, sz: u8, vd: u8, dst: u8, vn: u8, src: u8) {
        let imm5 = Self::imm5(sz, dst);
        let imm4 = u32::from(src) << sz;
        self.w(0x6e00_0400 | (imm5 << 16) | (imm4 << 11) | (r(vn) << 5) | r(vd));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::Command;

    /// Reference ARMv8-A `DecodeBitMasks` (for `immediate = true`).
    fn decode_logical_imm(wide: bool, imm13: u32) -> Option<u64> {
        let n = (imm13 >> 12) & 1;
        let immr = (imm13 >> 6) & 0x3f;
        let imms = imm13 & 0x3f;
        if !wide && n != 0 {
            return None;
        }
        let len_bits = (n << 6) | ((!imms) & 0x3f);
        if len_bits == 0 {
            return None;
        }
        let len = 31 - len_bits.leading_zeros();
        if len < 1 {
            return None;
        }
        let levels = (1u32 << len) - 1;
        let s = imms & levels;
        let r = immr & levels;
        if s == levels {
            return None;
        }
        let esize = 1u32 << len;
        let welem = (1u64 << (s + 1)) - 1;
        let rotated = if r == 0 { welem } else { (welem >> r) | (welem << (esize - r)) };
        let emask = if esize == 64 { u64::MAX } else { (1u64 << esize) - 1 };
        let mut pat = rotated & emask;
        let mut cur = esize;
        let m = if wide { 64 } else { 32 };
        while cur < m {
            pat |= pat << cur;
            cur *= 2;
        }
        Some(pat)
    }

    #[test]
    fn logical_immediates_roundtrip() {
        for wide in [false, true] {
            let mut valid = std::collections::HashSet::new();
            for imm13 in 0..(1u32 << 13) {
                if let Some(val) = decode_logical_imm(wide, imm13)
                    && valid.insert(val)
                {
                    let enc = encode_logical_imm(wide, val).unwrap_or_else(|| panic!("missed {wide} {val:#x}"));
                    assert_eq!(decode_logical_imm(wide, enc), Some(val), "wrong {wide} {val:#x}: {enc:#x}");
                }
            }
            assert_eq!(valid.len(), if wide { 5334 } else { 1302 });
            assert_eq!(encode_logical_imm(wide, 0), None);
            assert_eq!(encode_logical_imm(wide, u64::MAX), None);
        }
        assert_eq!(encode_logical_imm(false, 0x1234_5678), None);
        assert_eq!(encode_logical_imm(true, 0x0123_4567_89ab_cdef), None);
    }

    #[test]
    fn add_immediates_and_branch26() {
        assert_eq!(encode_add_imm(0), Some((false, 0)));
        assert_eq!(encode_add_imm(4095), Some((false, 4095)));
        assert_eq!(encode_add_imm(4096), Some((true, 1)));
        assert_eq!(encode_add_imm(4097), None);
        assert_eq!(encode_add_imm(0x00ff_f000), Some((true, 4095)));
        assert_eq!(encode_add_imm(0x0100_0000), None);
        assert_eq!(encode_branch26(false, 0x1000, 0x1004), Some(0x1400_0001));
        assert_eq!(encode_branch26(true, 0x1004, 0x1000), Some(0x97ff_ffff));
        assert!(encode_branch26(false, 0, 1 << 27).is_none());
        assert!(encode_branch26(false, 1 << 27, 0).is_some());
        assert!(encode_branch26(false, 0, 1).is_none());
    }

    /// Disassembles a snippet with `clang` + `llvm-objdump` when installed, skipping only if missing.
    fn disassemble(words: &[u32]) -> Option<Vec<String>> {
        let dir = std::env::temp_dir().join(format!("dragoon-a64-asm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let asm_path = dir.join("code.s");
        let obj_path = dir.join("code.o");
        {
            let mut f = std::fs::File::create(&asm_path).ok()?;
            writeln!(f, ".text").ok()?;
            for &w in words {
                writeln!(f, ".inst {w:#010x}").ok()?;
            }
        }
        let assembled = match Command::new("clang")
            .args(["--target=aarch64-linux-gnu", "-c", "-x", "assembler"])
            .arg(&asm_path)
            .arg("-o")
            .arg(&obj_path)
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("clang: {e}"),
        };
        let _ = std::fs::remove_file(&asm_path);
        assert!(assembled.status.success(), "clang: {}", String::from_utf8_lossy(&assembled.stderr));
        let out = match Command::new("llvm-objdump")
            .args(["-d", "--mattr=+lse", "--no-show-raw-insn"])
            .arg(&obj_path)
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&obj_path);
                return None;
            }
            Err(e) => panic!("llvm-objdump: {e}"),
        };
        let _ = std::fs::remove_file(&obj_path);
        assert!(out.status.success(), "llvm-objdump: {}", String::from_utf8_lossy(&out.stderr));
        let text = String::from_utf8(out.stdout).unwrap();
        let lines = text
            .lines()
            .filter_map(|l| {
                let (_, rest) = l.split_once(": ")?;
                let rest = rest.split_once("//").map_or(rest, |(head, _)| head);
                Some(rest.split_whitespace().collect::<Vec<_>>().join(" "))
            })
            .collect();
        Some(lines)
    }

    #[test]
    fn encodings_match_llvm() {
        let mut a = Asm::default();
        let mut want: Vec<&str> = vec![];
        let mut check = |expected: &'static str, f: &dyn Fn(&mut Asm)| {
            let before = a.here();
            f(&mut a);
            assert_eq!(a.here() - before, 4, "expected 1 word for {expected}");
            want.push(expected);
        };
        check("nop", &|a| a.nop());
        check("dmb ish", &|a| a.dmb_ish());
        check("mov w3, #0x1234", &|a| a.movz(false, 3, 0x1234, 0));
        check("mov x3, #0x123400000000", &|a| a.movz(true, 3, 0x1234, 32));
        check("movk x3, #0x5678, lsl #16", &|a| a.movk(true, 3, 0x5678, 16));
        check("mov x4, #-0x1", &|a| a.movn(true, 4, 0, 0));
        check("mov x5, sp", &|a| a.mov_sp(5, SP));
        check("add x1, x2, #0x10", &|a| a.add_imm(true, 1, 2, 0x10, false));
        check("adds x1, x2, #0x1, lsl #12", &|a| a.adds_imm(true, 1, 2, 1, true));
        check("sub sp, sp, #0x20", &|a| a.sub_imm(true, SP, SP, 0x20, false));
        check("cmp sp, x16", &|a| a.cmp(true, SP, X16));
        check("cmn x26, #0x5", &|a| a.cmn_imm(true, X26, 5, false));
        check("and sp, x16, #0xffffffffffffe000", &|a| {
            assert!(a.logic_imm(Logic::And, true, SP, X16, !(0x1fffu64)));
        });
        check("bic x1, x2, x3", &|a| a.logic_shifted(Logic::Bic, true, 1, 2, 3, Shift::Lsl, 0));
        check("orn w1, w2, w3, lsr #4", &|a| a.logic_shifted(Logic::Orn, false, 1, 2, 3, Shift::Lsr, 4));
        check("eon x1, x2, x3, asr #2", &|a| a.logic_shifted(Logic::Eon, true, 1, 2, 3, Shift::Asr, 2));
        check("lsl x1, x2, #3", &|a| a.shift_imm(Shift::Lsl, true, 1, 2, 3));
        check("lsr w1, w2, #5", &|a| a.shift_imm(Shift::Lsr, false, 1, 2, 5));
        check("asr x1, x2, #7", &|a| a.shift_imm(Shift::Asr, true, 1, 2, 7));
        check("ror x1, x2, #0x20", &|a| a.shift_imm(Shift::Ror, true, 1, 2, 32));
        check("sxtb x1, w2", &|a| a.sext(1, true, 1, 2));
        check("sxth w1, w2", &|a| a.sext(2, false, 1, 2));
        check("sxtw x1, w2", &|a| a.sext(4, true, 1, 2));
        check("uxtb w1, w2", &|a| a.zext(1, 1, 2));
        check("uxth w1, w2", &|a| a.zext(2, 1, 2));
        check("clz x1, x2", &|a| a.clz(true, 1, 2));
        check("rev x1, x2", &|a| a.rev(true, 1, 2));
        check("rev w1, w2", &|a| a.rev(false, 1, 2));
        check("rev16 w1, w2", &|a| a.rev16(false, 1, 2));
        check("rev32 x1, x2", &|a| a.rev32(1, 2));
        check("sdiv x1, x2, x3", &|a| a.sdiv(true, 1, 2, 3));
        check("udiv w1, w2, w3", &|a| a.udiv(false, 1, 2, 3));
        check("lsl w1, w2, w3", &|a| a.shift_reg(Shift::Lsl, false, 1, 2, 3));
        check("lsr x1, x2, x3", &|a| a.shift_reg(Shift::Lsr, true, 1, 2, 3));
        check("asr x1, x2, x3", &|a| a.shift_reg(Shift::Asr, true, 1, 2, 3));
        check("ror w1, w2, w3", &|a| a.shift_reg(Shift::Ror, false, 1, 2, 3));
        check("mul x1, x2, x3", &|a| a.mul(true, 1, 2, 3));
        check("msub x1, x2, x3, x4", &|a| a.msub(true, 1, 2, 3, 4));
        check("smull x1, w2, w3", &|a| a.smull(1, 2, 3));
        check("umull x1, w2, w3", &|a| a.umull(1, 2, 3));
        check("smulh x1, x2, x3", &|a| a.smulh(1, 2, 3));
        check("umulh x1, x2, x3", &|a| a.umulh(1, 2, 3));
        check("csel x1, x2, x3, mi", &|a| a.csel(true, 1, 2, 3, Cc::Mi));
        check("cset w1, ls", &|a| a.cset(false, 1, Cc::Ls));
        check("ldr x1, [x2, x2]", &|a| a.ldst_reg(8, true, false, true, false, 1, 2, 2, Extend::Lsl, false));
        check("ldr w1, [x2, w3, uxtw #2]", &|a| a.ldst_reg(4, true, false, false, false, 1, 2, 3, Extend::Uxtw, true));
        check("ldur q1, [x2, #-0x10]", &|a| a.ldst_unscaled(16, true, false, false, true, 1, 2, -16));
        check("str q1, [x2, #0x20]", &|a| a.ldst_uoff(16, false, false, false, true, 1, 2, 32));
        check("ldrsw x1, [x2, #0x4]", &|a| a.ldst_uoff(4, true, true, true, false, 1, 2, 4));
        check("ldrsb x1, [x2, #0x1]", &|a| a.ldst_uoff(1, true, true, true, false, 1, 2, 1));
        check("ldrsh w1, [x2, #0x2]", &|a| a.ldst_uoff(2, true, true, false, false, 1, 2, 2));
        check("stp x29, x30, [sp, #-0x10]!", &|a| a.stp_x_pre(FP, LR, SP, -16));
        check("ldp x29, x30, [sp], #0x10", &|a| a.ldp_x_post(FP, LR, SP, 16));
        check("stp d8, d9, [sp, #0x10]", &|a| a.stp_d(8, 9, SP, 16));
        check("ldp q0, q1, [sp, #0x20]", &|a| a.ldp_q(0, 1, SP, 32));
        check("ldaxr w1, [x2]", &|a| a.ldaxr(4, 1, 2));
        check("stlxr w17, w3, [x2]", &|a| a.stlxr(4, X17, 3, 2));
        check("casalb w1, w3, [x2]", &|a| a.casal(1, 1, 3, 2));
        check("casalh w1, w3, [x2]", &|a| a.casal(2, 1, 3, 2));
        check("casal w1, w3, [x2]", &|a| a.casal(4, 1, 3, 2));
        check("casal x1, x3, [x2]", &|a| a.casal(8, 1, 3, 2));
        check("mrs x1, FPCR", &|a| a.mrs_fpcr(1));
        check("msr FPCR, x1", &|a| a.msr_fpcr(1));
        check("mrs x1, FPSR", &|a| a.mrs_fpsr(1));
        check("msr FPSR, x1", &|a| a.msr_fpsr(1));
        check("fadd s1, s2, s3", &|a| a.fp(Fp::Add, false, 1, 2, 3));
        check("fsub d1, d2, d3", &|a| a.fp(Fp::Sub, true, 1, 2, 3));
        check("fmul s1, s2, s3", &|a| a.fp(Fp::Mul, false, 1, 2, 3));
        check("fdiv d1, d2, d3", &|a| a.fp(Fp::Div, true, 1, 2, 3));
        check("fsqrt d1, d2", &|a| a.fsqrt_scalar(true, 1, 2));
        check("frintn s1, s2", &|a| a.frint_scalar(0, false, 1, 2));
        check("frintm s1, s2", &|a| a.frint_scalar(1, false, 1, 2));
        check("frintp s1, s2", &|a| a.frint_scalar(2, false, 1, 2));
        check("frintz d1, d2", &|a| a.frint_scalar(3, true, 1, 2));
        check("fcvt d1, s2", &|a| a.fcvt(true, 1, 2));
        check("fcvt s1, d2", &|a| a.fcvt(false, 1, 2));
        check("fcmp s1, s2", &|a| a.fcmp(false, 1, 2));
        check("fcsel d1, d2, d3, eq", &|a| a.fcsel(true, 1, 2, 3, Cc::Eq));
        check("fmadd d1, d2, d3, d4", &|a| a.fma_scalar(false, false, true, 1, 2, 3, 4));
        check("fmsub d1, d2, d3, d4", &|a| a.fma_scalar(false, true, true, 1, 2, 3, 4));
        check("fnmadd s1, s2, s3, s4", &|a| a.fma_scalar(true, false, false, 1, 2, 3, 4));
        check("fnmsub s1, s2, s3, s4", &|a| a.fma_scalar(true, true, false, 1, 2, 3, 4));
        check("scvtf d1, w2", &|a| a.scvtf_scalar(false, true, 1, 2));
        check("scvtf s1, x2", &|a| a.scvtf_scalar(true, false, 1, 2));
        check("fcvtzs w1, s2", &|a| a.fcvtzs_scalar(false, false, 1, 2));
        check("fcvtzs x1, d2", &|a| a.fcvtzs_scalar(true, true, 1, 2));
        check("fmov s1, w2", &|a| a.fmov_from_gpr(false, 1, 2));
        check("fmov x1, d2", &|a| a.fmov_to_gpr(true, 1, 2));
        check("movi v1.2d, #0000000000000000", &|a| a.vzero(1));
        check("movi v1.16b, #0xff", &|a| a.vmovi_b(1, 0xff));
        check("movi v1.4s, #0x20", &|a| a.vmovi_s(1, 32));
        check("and v1.16b, v2.16b, v3.16b", &|a| a.vand(1, 2, 3));
        check("bic v1.16b, v2.16b, v3.16b", &|a| a.vbic(1, 2, 3));
        check("orr v1.16b, v2.16b, v3.16b", &|a| a.vorr(1, 2, 3));
        check("orn v1.16b, v2.16b, v3.16b", &|a| a.vorn(1, 2, 3));
        check("eor v1.16b, v2.16b, v3.16b", &|a| a.veor(1, 2, 3));
        check("bsl v1.16b, v2.16b, v3.16b", &|a| a.vbsl(1, 2, 3));
        check("mvn v1.16b, v2.16b", &|a| a.vnot(1, 2));
        check("add v1.4s, v2.4s, v3.4s", &|a| a.vadd(2, 1, 2, 3));
        check("sub v1.2d, v2.2d, v3.2d", &|a| a.vsub(3, 1, 2, 3));
        check("mul v1.8h, v2.8h, v3.8h", &|a| a.vmul(1, 1, 2, 3));
        check("smin v1.16b, v2.16b, v3.16b", &|a| a.vsmin(0, 1, 2, 3));
        check("umin v1.4s, v2.4s, v3.4s", &|a| a.vumin(2, 1, 2, 3));
        check("smax v1.8h, v2.8h, v3.8h", &|a| a.vsmax(1, 1, 2, 3));
        check("umax v1.16b, v2.16b, v3.16b", &|a| a.vumax(0, 1, 2, 3));
        check("cmeq v1.2d, v2.2d, v3.2d", &|a| a.vcmeq(3, 1, 2, 3));
        check("cmgt v1.2d, v2.2d, v3.2d", &|a| a.vcmgt(3, 1, 2, 3));
        check("cmhs v1.2d, v2.2d, v3.2d", &|a| a.vcmhs(3, 1, 2, 3));
        check("ushl v1.4s, v2.4s, v3.4s", &|a| a.vushl(2, 1, 2, 3));
        check("abs v1.4s, v2.4s", &|a| a.vabs(2, 1, 2));
        check("neg v1.4s, v2.4s", &|a| a.vneg(2, 1, 2));
        check("xtn v1.2s, v2.2d", &|a| a.vxtn(2, 1, 2));
        check("smull v1.2d, v2.2s, v3.2s", &|a| a.vmull(false, 2, 1, 2, 3));
        check("umull v1.2d, v2.2s, v3.2s", &|a| a.vmull(true, 2, 1, 2, 3));
        check("sshll v1.8h, v2.8b, #0x0", &|a| a.vxtl(false, 0, 1, 2));
        check("ushll v1.2d, v2.2s, #0x0", &|a| a.vxtl(true, 2, 1, 2));
        check("shl v1.16b, v2.16b, #0x3", &|a| a.vshl_imm(0, 1, 2, 3));
        check("sshr v1.2d, v2.2d, #0x7", &|a| a.vshr_imm(true, 3, 1, 2, 7));
        check("ushr v1.8h, v2.8h, #0x4", &|a| a.vshr_imm(false, 1, 1, 2, 4));
        check("fadd v1.4s, v2.4s, v3.4s", &|a| a.vfadd(false, 1, 2, 3));
        check("fsub v1.2d, v2.2d, v3.2d", &|a| a.vfsub(true, 1, 2, 3));
        check("fmul v1.4s, v2.4s, v3.4s", &|a| a.vfmul(false, 1, 2, 3));
        check("fdiv v1.2d, v2.2d, v3.2d", &|a| a.vfdiv(true, 1, 2, 3));
        check("fmla v1.4s, v2.4s, v3.4s", &|a| a.vfmla(false, false, 1, 2, 3));
        check("fmls v1.2d, v2.2d, v3.2d", &|a| a.vfmla(true, true, 1, 2, 3));
        check("fcmeq v1.4s, v2.4s, v3.4s", &|a| a.vfcmeq(false, 1, 2, 3));
        check("fcmge v1.2d, v2.2d, v3.2d", &|a| a.vfcmge(true, 1, 2, 3));
        check("fcmgt v1.4s, v2.4s, v3.4s", &|a| a.vfcmgt(false, 1, 2, 3));
        check("fneg v1.2d, v2.2d", &|a| a.vfneg(true, 1, 2));
        check("fsqrt v1.4s, v2.4s", &|a| a.vfsqrt(false, 1, 2));
        check("frintn v1.4s, v2.4s", &|a| a.vfrint(0, false, 1, 2));
        check("frintm v1.2d, v2.2d", &|a| a.vfrint(1, true, 1, 2));
        check("frintp v1.4s, v2.4s", &|a| a.vfrint(2, false, 1, 2));
        check("frintz v1.2d, v2.2d", &|a| a.vfrint(3, true, 1, 2));
        check("scvtf v1.4s, v2.4s", &|a| a.vscvtf(false, 1, 2));
        check("fcvtzs v1.4s, v2.4s", &|a| a.vfcvtzs(false, 1, 2));
        check("uminv s1, v2.4s", &|a| a.vuminv_s(1, 2));
        check("rev16 v1.16b, v2.16b", &|a| a.vrev16(1, 2));
        check("rev32 v1.16b, v2.16b", &|a| a.vrev32(0, 1, 2));
        check("rev32 v1.8h, v2.8h", &|a| a.vrev32(1, 1, 2));
        check("rev64 v1.4s, v2.4s", &|a| a.vrev64(2, 1, 2));
        check("ext v1.16b, v2.16b, v3.16b, #0x5", &|a| a.vext(1, 2, 3, 5));
        check("uzp1 v1.4s, v2.4s, v3.4s", &|a| a.vperm2(2, 1, 1, 2, 3));
        check("trn1 v1.4s, v2.4s, v3.4s", &|a| a.vperm2(2, 2, 1, 2, 3));
        check("zip1 v1.4s, v2.4s, v3.4s", &|a| a.vperm2(2, 3, 1, 2, 3));
        check("uzp2 v1.4s, v2.4s, v3.4s", &|a| a.vperm2(2, 5, 1, 2, 3));
        check("trn2 v1.4s, v2.4s, v3.4s", &|a| a.vperm2(2, 6, 1, 2, 3));
        check("zip2 v1.4s, v2.4s, v3.4s", &|a| a.vperm2(2, 7, 1, 2, 3));
        check("tbl v1.16b, { v2.16b }, v3.16b", &|a| a.vtbl1(1, 2, 3));
        check("tbl v1.16b, { v30.16b, v31.16b }, v3.16b", &|a| a.vtbl2(1, 30, 3));
        check("dup v1.4s, w2", &|a| a.vdup_gpr(2, 1, 2));
        check("dup v1.2d, x2", &|a| a.vdup_gpr(3, 1, 2));
        check("dup v1.4s, v2.s[3]", &|a| a.vdup_lane(2, 1, 2, 3));
        check("mov s1, v2.s[2]", &|a| a.vdup_scalar(2, 1, 2, 2));
        check("umov w1, v2.b[5]", &|a| a.vumov(0, 1, 2, 5));
        check("mov w1, v2.s[1]", &|a| a.vumov(2, 1, 2, 1));
        check("mov x1, v2.d[1]", &|a| a.vumov(3, 1, 2, 1));
        check("mov v1.h[3], w2", &|a| a.vins_gpr(1, 1, 3, 2));
        check("mov v1.d[1], v2.d[0]", &|a| a.vins_lane(3, 1, 1, 2, 0));

        let words: Vec<u32> = a.code.as_chunks::<4>().0.iter().copied().map(u32::from_le_bytes).collect();
        let Some(got) = disassemble(&words) else {
            return;
        };
        assert_eq!(got.len(), want.len());
        let mut bad = vec![];
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            if g.to_lowercase() != w.to_lowercase() {
                bad.push(format!("  {i} ({:#010x}): got `{g}`, want `{w}`", words[i]));
            }
        }
        assert!(bad.is_empty(), "disassembly mismatches:\n{}", bad.join("\n"));
    }
}
