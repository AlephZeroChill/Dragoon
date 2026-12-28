//! An x86-64 encoder with only the instructions the backend uses. It needs x86-64-v3 (AVX2, BMI, MOVBE and LZCNT).
//!
//! Registers are hardware numbers: 0 to 15 for both the general-purpose and the vector registers.

pub(crate) const RAX: u8 = 0;
pub(crate) const RCX: u8 = 1;
pub(crate) const RDX: u8 = 2;
pub(crate) const RBX: u8 = 3;
pub(crate) const RSP: u8 = 4;
pub(crate) const RBP: u8 = 5;
pub(crate) const RSI: u8 = 6;
pub(crate) const RDI: u8 = 7;
pub(crate) const R8: u8 = 8;
pub(crate) const R9: u8 = 9;
pub(crate) const R10: u8 = 10;
pub(crate) const R11: u8 = 11;
pub(crate) const R12: u8 = 12;
pub(crate) const R13: u8 = 13;
pub(crate) const R14: u8 = 14;
pub(crate) const R15: u8 = 15;

/// `[base + index + disp]`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mem {
    pub base: u8,
    /// A register, and by which power of two it is multiplied.
    pub index: Option<(u8, u8)>,
    pub disp: i32,
}

/// Pseudo-base meaning no base register: `[disp32]` (below 2 GiB) or `[index * scale + disp32]`.
pub(crate) const ABS: u8 = 0x80;

/// Rewrites `[ABS + index*1 + disp]` to `[index + disp]` so it needs no SIB byte.
fn near(rm: Rm) -> Rm {
    match rm {
        M(Mem { base: ABS, index: Some((i, 0)), disp }) => M(Mem { base: i, index: None, disp }),
        _ => rm,
    }
}

/// The operand that can be a register or memory.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Rm {
    R(u8),
    M(Mem),
    /// Memory near the code. Its distance is filled in with [`Asm::patch_pool`].
    Pool,
}
use Rm::{M, Pool, R};

/// Two-operand arithmetic; the value is the `/n` of the immediate form and selects the opcode of the others.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Alu {
    Add = 0,
    Or = 1,
    And = 4,
    Sub = 5,
    Xor = 6,
    Cmp = 7,
}

/// Shifts; the value is the `/n`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shift {
    Ror = 1,
    Shl = 4,
    Shr = 5,
    Sar = 7,
}

/// Conditions, by number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Cc {
    O = 0,
    NO = 1,
    /// Unsigned less.
    B = 2,
    AE = 3,
    E = 4,
    NE = 5,
    BE = 6,
    A = 7,
    P = 10,
    NP = 11,
    /// Signed less.
    L = 12,
    GE = 13,
    LE = 14,
    G = 15,
}

impl Cc {
    /// The opposite.
    pub fn not(self) -> Self {
        use Cc::*;
        match self {
            O => NO,
            NO => O,
            B => AE,
            AE => B,
            E => NE,
            NE => E,
            BE => A,
            A => BE,
            P => NP,
            NP => P,
            L => GE,
            GE => L,
            LE => G,
            G => LE,
        }
    }
}

/// Scalar floating-point arithmetic, by opcode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fp {
    Add = 0x58,
    Mul = 0x59,
    Sub = 0x5c,
    Div = 0x5e,
    Sqrt = 0x51,
}

/// An instruction on 128-bit vectors.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct V {
    prefix: u8,
    map: u8,
    wide: bool,
    opcode: u8,
}

/// The vector instructions by name, some of them for lanes of 8, 16, 32 and 64 bits.
#[rustfmt::skip]
pub(crate) mod v {
    use super::{M0F, M0F3A, M0F38, NONE, V};

    const fn op(prefix: u8, map: u8, opcode: u8) -> V {
        V { prefix, map, wide: false, opcode }
    }
    const fn wide(prefix: u8, map: u8, opcode: u8) -> V {
        V { prefix, map, wide: true, opcode }
    }
    const fn int(opcode: u8) -> V {
        op(0x66, M0F, opcode)
    }
    const fn more(opcode: u8) -> V {
        op(0x66, M0F38, opcode)
    }

    pub const ADD: [V; 4] = [int(0xfc), int(0xfd), int(0xfe), int(0xd4)];
    pub const SUB: [V; 4] = [int(0xf8), int(0xf9), int(0xfa), int(0xfb)];
    pub const MUL16: V = int(0xd5);
    pub const MUL32: V = more(0x40);
    pub const MUL_LOW_S: V = more(0x28);
    pub const MUL_LOW_U: V = int(0xf4);
    pub const MIN_S: [V; 3] = [more(0x38), int(0xea), more(0x39)];
    pub const MIN_U: [V; 3] = [int(0xda), more(0x3a), more(0x3b)];
    pub const MAX_S: [V; 3] = [more(0x3c), int(0xee), more(0x3d)];
    pub const MAX_U: [V; 3] = [int(0xde), more(0x3e), more(0x3f)];
    pub const EQ: [V; 4] = [int(0x74), int(0x75), int(0x76), more(0x29)];
    pub const GT: [V; 4] = [int(0x64), int(0x65), int(0x66), more(0x37)];
    /// Shifts by a number in each lane, for lanes of 32 and 64 bits.
    pub const SHL_BY: [V; 2] = [more(0x47), wide(0x66, M0F38, 0x47)];
    pub const SHR_BY: [V; 2] = [more(0x45), wide(0x66, M0F38, 0x45)];
    pub const ADD_SAT_U8: V = int(0xdc);
    pub const AND: V = op(NONE, M0F, 0x54);
    /// Not the first, and the second.
    pub const AND_NOT: V = op(NONE, M0F, 0x55);
    pub const OR: V = op(NONE, M0F, 0x56);
    pub const XOR: V = op(NONE, M0F, 0x57);

    pub const ABS: [V; 3] = [more(0x1c), more(0x1d), more(0x1e)];
    /// The lower lanes extended to the next width.
    pub const WIDEN_S: [V; 3] = [more(0x20), more(0x23), more(0x25)];
    pub const WIDEN_U: [V; 3] = [more(0x30), more(0x33), more(0x35)];
    /// The lowest lane in all of them.
    pub const SPLAT: [V; 4] = [more(0x78), more(0x79), more(0x58), more(0x59)];
    /// The lower half with zeros above it.
    pub const LOW_HALF: V = op(0xf3, M0F, 0x7e);

    /// The lower or upper lanes of both, in turns.
    pub const ZIP_LOW: [V; 4] = [int(0x60), int(0x61), int(0x62), int(0x6c)];
    pub const ZIP_HIGH: [V; 4] = [int(0x68), int(0x69), int(0x6a), int(0x6d)];
    pub const PICK_BYTES: V = more(0x00);
    // These have one more byte.
    pub const PICK_WORDS: V = int(0x70);
    pub const PICK_BOTH: V = op(NONE, M0F, 0xc6);
    pub const BYTES_FROM: V = op(0x66, M0F3A, 0x0f);
    pub const BLEND16: V = op(0x66, M0F3A, 0x0e);
    pub const BLEND32: V = op(0x66, M0F3A, 0x0c);
    /// The register for the mask is in the byte.
    pub const BLEND_BY: V = op(0x66, M0F3A, 0x4a);
    pub const INSERT_FLOAT: V = op(0x66, M0F3A, 0x21);
    /// From a general-purpose register.
    pub const INSERT: [V; 4] = [op(0x66, M0F3A, 0x20), int(0xc4), op(0x66, M0F3A, 0x22), wide(0x66, M0F3A, 0x22)];
    /// To one, which is the last operand.
    pub const EXTRACT: [V; 4] =
        [op(0x66, M0F3A, 0x14), op(0x66, M0F3A, 0x15), op(0x66, M0F3A, 0x16), wide(0x66, M0F3A, 0x16)];

    /// Floating-point arithmetic by the opcode of [`Fp`](super::Fp), and that of the least and the greatest.
    pub const fn float(opcode: u8, double: bool) -> V {
        op(if double { 0x66 } else { NONE }, M0F, opcode)
    }
    pub const FMIN: u8 = 0x5d;
    pub const FMAX: u8 = 0x5f;
    /// With the comparison in the byte.
    pub const FCMP: u8 = 0xc2;
    /// The same for the lowest lane only.
    pub const fn compare_one(double: bool) -> V {
        op(if double { 0xf2 } else { 0xf3 }, M0F, FCMP)
    }
    pub const FROM_INT: V = op(NONE, M0F, 0x5b);
    pub const TO_INT: V = op(0xf3, M0F, 0x5b);
    /// With the direction in the byte.
    pub const ROUND: [V; 2] = [op(0x66, M0F3A, 0x08), op(0x66, M0F3A, 0x09)];
}

/// Shifts of vectors by a constant, for lanes of 16, 32 and 64 bits, and of the whole one by bytes. The value is the `/n`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VShiftOp {
    Shr = 2,
    BytesDown = 3,
    /// Not for lanes of 64 bits.
    Sar = 4,
    Shl = 6,
    BytesUp = 7,
}

/// Bytes being assembled.
#[derive(Default, Debug)]
pub(crate) struct Asm {
    pub code: Vec<u8>,
    /// Where the first byte will be, if that is known.
    pub base: Option<usize>,
}

/// No mandatory prefix.
const NONE: u8 = 0;
const M0F: u8 = 1;
const M0F38: u8 = 2;
const M0F3A: u8 = 3;

impl Asm {
    fn b(&mut self, x: u8) {
        self.code.push(x);
    }

    fn d(&mut self, x: i32) {
        self.code.extend(x.to_le_bytes());
    }

    pub fn here(&self) -> usize {
        self.code.len()
    }

    /// The ModRM byte and what follows it.
    fn modrm(&mut self, reg: u8, rm: Rm) {
        let reg = (reg & 7) << 3;
        let rm = near(rm);
        match rm {
            R(r) => self.b(0xc0 | reg | (r & 7)),
            Pool => {
                self.b(reg | 5);
                self.d(0);
            }
            M(Mem { base: ABS, index: None, disp }) => {
                self.b(reg | 4);
                self.b(0x25);
                self.d(disp);
            }
            M(Mem { base: ABS, index: Some((index, scale)), disp }) => {
                self.b(reg | 4);
                self.b(scale << 6 | (index & 7) << 3 | 5);
                self.d(disp);
            }
            M(Mem { base, index, disp }) => {
                // rbp and r13 as a base always need a displacement.
                let mode = match disp {
                    0 if base & 7 != RBP => 0,
                    -128..=127 => 0x40,
                    _ => 0x80,
                };
                if index.is_some() || base & 7 == RSP {
                    let (index, scale) = index.unwrap_or((RSP, 0));
                    self.b(mode | reg | 4);
                    self.b(scale << 6 | (index & 7) << 3 | (base & 7));
                } else {
                    self.b(mode | reg | (base & 7));
                }
                match mode {
                    0 => {}
                    0x40 => self.b(disp as u8),
                    _ => self.d(disp),
                }
            }
        }
    }

    fn rex_bits(reg: u8, rm: Rm) -> u8 {
        let (x, b) = match near(rm) {
            R(r) => (0, r),
            Pool => (0, 0),
            M(Mem { base: ABS, index, .. }) => {
                debug_assert!(index.is_none_or(|i| i.0 != RSP && i.1 < 4));
                (index.map_or(0, |i| i.0), 0)
            }
            M(m) => {
                debug_assert!(m.index.is_none_or(|i| i.0 != RSP && i.1 < 4));
                (m.index.map_or(0, |i| i.0), m.base)
            }
        };
        (reg >> 3) << 2 | (x >> 3) << 1 | b >> 3
    }

    /// A legacy instruction. `bytes` says whether a register is used as a byte, which needs a REX prefix for some.
    #[allow(clippy::too_many_arguments)]
    fn op(&mut self, prefix: u8, wide: bool, map: u8, opcode: u8, reg: u8, rm: Rm, bytes: bool) {
        if prefix != NONE {
            self.b(prefix);
        }
        let low = |r: u8| (4..8).contains(&r);
        let byte = bytes && (low(reg) || matches!(rm, R(r) if low(r)));
        let rex = u8::from(wide) << 3 | Self::rex_bits(reg, rm);
        if rex != 0 || byte {
            self.b(0x40 | rex);
        }
        match map {
            NONE => {}
            M0F => self.b(0x0f),
            M0F38 => self.code.extend([0x0f, 0x38]),
            _ => unreachable!(),
        }
        self.b(opcode);
        self.modrm(reg, rm);
    }

    /// A VEX instruction on scalars or 128 bits. `prefix` is the legacy prefix it stands for.
    #[allow(clippy::too_many_arguments)]
    fn vex(&mut self, prefix: u8, map: u8, wide: bool, opcode: u8, reg: u8, v: u8, rm: Rm) {
        let pp = match prefix {
            NONE => 0,
            0x66 => 1,
            0xf3 => 2,
            _ => 3,
        };
        let rex = !Self::rex_bits(reg, rm);
        let v = (!v & 15) << 3 | pp;
        if map == M0F && !wide && rex & 3 == 3 {
            self.b(0xc5);
            self.b((rex & 4) << 5 | v);
        } else {
            self.b(0xc4);
            self.b((rex & 7) << 5 | map);
            self.b(u8::from(wide) << 7 | v);
        }
        self.b(opcode);
        self.modrm(reg, rm);
    }

    // Moves.

    pub fn mov(&mut self, wide: bool, to: u8, from: u8) {
        self.op(NONE, wide, NONE, 0x8b, to, R(from), false);
    }

    pub fn load(&mut self, wide: bool, to: u8, from: Mem) {
        self.op(NONE, wide, NONE, 0x8b, to, M(from), false);
    }

    /// Loads 1 or 2 bytes, extended; or 4, sign-extended to 64 bits.
    pub fn load_extend(&mut self, bytes: u8, signed: bool, wide: bool, to: u8, from: Rm) {
        match (bytes, signed) {
            (1, false) => self.op(NONE, false, M0F, 0xb6, to, from, matches!(from, R(_))),
            (2, false) => self.op(NONE, false, M0F, 0xb7, to, from, false),
            (1, true) => self.op(NONE, wide, M0F, 0xbe, to, from, matches!(from, R(_))),
            (2, true) => self.op(NONE, wide, M0F, 0xbf, to, from, false),
            _ => self.op(NONE, true, NONE, 0x63, to, from, false),
        }
    }

    pub fn store(&mut self, bytes: u8, to: Mem, from: u8) {
        match bytes {
            1 => self.op(NONE, false, NONE, 0x88, from, M(to), true),
            2 => self.op(0x66, false, NONE, 0x89, from, M(to), false),
            _ => self.op(NONE, bytes == 8, NONE, 0x89, from, M(to), false),
        }
    }

    /// Stores a constant. Eight bytes only take one that fits in 32 bits with a sign.
    pub fn store_imm(&mut self, bytes: u8, to: Mem, x: i32) {
        let prefix = if bytes == 2 { 0x66 } else { NONE };
        self.op(prefix, bytes == 8, NONE, if bytes == 1 { 0xc6 } else { 0xc7 }, 0, M(to), false);
        match bytes {
            1 => self.b(x as u8),
            2 => self.code.extend((x as i16).to_le_bytes()),
            _ => self.d(x),
        }
    }

    /// Sets bits of the byte at an address. Changes `temp` if that is far away.
    pub fn set_bits(&mut self, at: usize, bits: u8, temp: u8) {
        if let Some(near) = self.distance(at as u64) {
            self.code.extend([0x80, 0x0d]);
            self.d(near);
        } else {
            self.imm(temp, at as u64);
            self.op(NONE, false, NONE, 0x80, 1, M(Mem { base: temp, index: None, disp: 0 }), false);
        }
        self.b(bits);
    }

    /// Increments the 32-bit counter at an address. Always uses `temp`.
    pub fn inc_u32(&mut self, at: usize, temp: u8) {
        self.imm(temp, at as u64);
        self.op(NONE, false, NONE, 0xff, 0, M(Mem { base: temp, index: None, disp: 0 }), false);
    }

    /// Loads or stores 2, 4 or 8 bytes in the other byte order. A 2-byte load keeps the rest of the register.
    pub fn movbe(&mut self, bytes: u8, store: bool, reg: u8, mem: Mem) {
        let prefix = if bytes == 2 { 0x66 } else { NONE };
        self.op(prefix, bytes == 8, M0F38, 0xf0 | u8::from(store), reg, M(mem), false);
    }

    /// The shortest way to a constant. Changes the flags for 0.
    pub fn imm(&mut self, to: u8, x: u64) {
        if x == 0 {
            self.alu(Alu::Xor, false, to, to);
        } else if x >> 32 == 0 || x as i64 == i64::from(x as i32) {
            let wide = x >> 32 != 0;
            if wide {
                self.op(NONE, true, NONE, 0xc7, 0, R(to), false);
            } else {
                if to > 7 {
                    self.b(0x41);
                }
                self.b(0xb8 | (to & 7));
            }
            self.d(x as i32);
        } else if let Some(near) = self.distance(x) {
            // Three bytes less than the whole number.
            self.op(NONE, true, NONE, 0x8d, to, Pool, false);
            let at = self.code.len() - 4;
            self.code[at..].copy_from_slice(&near.to_le_bytes());
        } else {
            self.b(0x48 | to >> 3);
            self.b(0xb8 | (to & 7));
            self.code.extend(x.to_le_bytes());
        }
    }

    /// How far an address is from the end of an instruction of seven bytes, if that takes only four.
    fn distance(&self, x: u64) -> Option<i32> {
        let end = self.base? + self.code.len() + 7;
        i32::try_from(x.wrapping_sub(end as u64) as i64).ok()
    }

    // Integer arithmetic.

    pub fn alu(&mut self, op: Alu, wide: bool, to: u8, b: u8) {
        self.alu_rm(op, wide, to, R(b));
    }

    pub fn alu_rm(&mut self, op: Alu, wide: bool, to: u8, b: Rm) {
        self.op(NONE, wide, NONE, (op as u8) << 3 | 3, to, b, false);
    }

    pub fn alu_imm(&mut self, op: Alu, wide: bool, to: Rm, x: i32) {
        let short = i32::from(x as i8) == x;
        self.op(NONE, wide, NONE, if short { 0x83 } else { 0x81 }, op as u8, to, false);
        if short { self.b(x as u8) } else { self.d(x) }
    }

    /// Compares a byte in memory with a constant.
    pub fn cmp_byte(&mut self, a: Mem, x: u8) {
        self.op(NONE, false, NONE, 0x80, 7, M(a), false);
        self.b(x);
    }

    pub fn test(&mut self, wide: bool, a: u8, b: u8) {
        self.op(NONE, wide, NONE, 0x85, b, R(a), false);
    }

    pub fn test_imm(&mut self, wide: bool, a: u8, x: i32) {
        if (0..128).contains(&x) {
            self.op(NONE, false, NONE, 0xf6, 0, R(a), a > 3);
            self.b(x as u8);
        } else {
            self.op(NONE, wide, NONE, 0xf7, 0, R(a), false);
            self.d(x);
        }
    }

    pub fn lea(&mut self, wide: bool, to: u8, m: Mem) {
        self.op(NONE, wide, NONE, 0x8d, to, M(m), false);
    }

    pub fn neg(&mut self, wide: bool, a: u8) {
        self.op(NONE, wide, NONE, 0xf7, 3, R(a), false);
    }

    pub fn imul(&mut self, wide: bool, to: u8, b: u8) {
        self.op(NONE, wide, M0F, 0xaf, to, R(b), false);
    }

    pub fn imul_imm(&mut self, wide: bool, to: u8, a: u8, x: i32) {
        self.op(NONE, wide, NONE, 0x69, to, R(a), false);
        self.d(x);
    }

    /// `rdx:rax = rax * a`, signed.
    pub fn imul_high(&mut self, wide: bool, a: u8) {
        self.op(NONE, wide, NONE, 0xf7, 5, R(a), false);
    }

    /// `high:low = rdx * a`, unsigned. No flags.
    pub fn mulx(&mut self, wide: bool, high: u8, low: u8, a: u8) {
        self.vex(0xf2, M0F38, wide, 0xf6, high, low, R(a));
    }

    /// Divides `rdx:rax`: the quotient goes to rax, the remainder to rdx.
    pub fn div(&mut self, wide: bool, signed: bool, by: u8) {
        self.op(NONE, wide, NONE, 0xf7, if signed { 7 } else { 6 }, R(by), false);
    }

    /// Fills rdx with rax's sign.
    pub fn cqo(&mut self, wide: bool) {
        if wide {
            self.b(0x48);
        }
        self.b(0x99);
    }

    pub fn shift_imm(&mut self, op: Shift, wide: bool, a: u8, n: u8) {
        self.op(NONE, wide, NONE, 0xc1, op as u8, R(a), false);
        self.b(n);
    }

    /// Rotates right by cl.
    pub fn ror_cl(&mut self, wide: bool, a: u8) {
        self.op(NONE, wide, NONE, 0xd3, Shift::Ror as u8, R(a), false);
    }

    /// Shifts by the low bits of a register. No flags.
    pub fn shift(&mut self, op: Shift, wide: bool, to: u8, a: u8, n: u8) {
        let prefix = match op {
            Shift::Shl => 0x66,
            Shift::Sar => 0xf3,
            Shift::Shr => 0xf2,
            Shift::Ror => unreachable!("rotates have no such form"),
        };
        self.vex(prefix, M0F38, wide, 0xf7, to, n, R(a));
    }

    /// Rotates right by a constant. No flags.
    pub fn rorx(&mut self, wide: bool, to: u8, a: Rm, n: u8) {
        self.vex(0xf2, M0F3A, wide, 0xf0, to, 0, a);
        self.b(n);
    }

    /// Reverses the bytes.
    pub fn bswap(&mut self, wide: bool, a: u8) {
        let rex = u8::from(wide) << 3 | a >> 3;
        if rex != 0 {
            self.b(0x40 | rex);
        }
        self.code.extend([0x0f, 0xc8 | (a & 7)]);
    }

    /// Exchanges the lowest two bytes and keeps the rest.
    pub fn swap_low(&mut self, a: u8) {
        self.op(0x66, false, NONE, 0xc1, Shift::Ror as u8, R(a), false);
        self.b(8);
    }

    /// Clears one bit of 64.
    pub fn clear_bit(&mut self, a: u8, bit: u8) {
        self.op(NONE, true, M0F, 0xba, 6, R(a), false);
        self.b(bit);
    }

    /// Copies one bit of 32 to the carry flag.
    pub fn test_bit(&mut self, a: u8, bit: u8) {
        self.op(NONE, false, M0F, 0xba, 4, R(a), false);
        self.b(bit);
    }

    /// Changes one bit of 64 to the other value.
    pub fn flip_bit(&mut self, a: u8, bit: u8) {
        self.op(NONE, true, M0F, 0xba, 7, R(a), false);
        self.b(bit);
    }

    /// Writes `new` if memory has what is in rax, which gets what was there. All at once for other threads.
    pub fn exchange(&mut self, bytes: u8, to: Mem, new: u8) {
        self.b(0xf0);
        let prefix = if bytes == 2 { 0x66 } else { NONE };
        self.op(prefix, bytes == 8, M0F, 0xb0 | u8::from(bytes > 1), new, M(to), bytes == 1);
    }

    pub fn lzcnt(&mut self, wide: bool, to: u8, a: u8) {
        self.op(0xf3, wide, M0F, 0xbd, to, R(a), false);
    }

    pub fn setcc(&mut self, cc: Cc, to: u8) {
        self.op(NONE, false, M0F, 0x90 | cc as u8, 0, R(to), to > 3);
    }

    pub fn cmov(&mut self, cc: Cc, wide: bool, to: u8, from: u8) {
        self.op(NONE, wide, M0F, 0x40 | cc as u8, to, R(from), false);
    }

    // Floating point. `double` chooses the format.

    fn scalar(double: bool) -> u8 {
        if double { 0xf2 } else { 0xf3 }
    }

    pub fn fp(&mut self, op: Fp, double: bool, to: u8, a: u8, b: u8) {
        self.vex(Self::scalar(double), M0F, false, op as u8, to, a, R(b));
    }

    /// `to = a * to + c`, or minus `c`, or with the opposite of the product. For one number or for whole vectors.
    pub fn fma(&mut self, [neg, sub, packed]: [bool; 3], double: bool, to: u8, a: u8, c: Rm) {
        let opcode = 0xa8 | u8::from(neg) << 2 | u8::from(sub) << 1 | u8::from(!packed);
        self.vex(0x66, M0F38, double, opcode, to, a, c);
    }

    /// Reads or writes the register that says how to round, and what has happened since it was written.
    pub fn mxcsr(&mut self, store: bool, m: Mem) {
        self.op(NONE, false, M0F, 0xae, if store { 3 } else { 2 }, M(m), false);
    }

    /// Rounds to a whole number: 0 to nearest, 1 down, 2 up, 3 towards zero.
    pub fn round(&mut self, mode: u8, double: bool, to: u8, a: u8) {
        self.vex(0x66, M0F3A, false, 0x0a | u8::from(double), to, a, R(a));
        self.b(8 | mode);
    }

    pub fn ucomis(&mut self, double: bool, a: u8, b: u8) {
        self.vex(if double { 0x66 } else { NONE }, M0F, false, 0x2e, a, 0, R(b));
    }

    /// From the other format to the one `double` says.
    pub fn convert(&mut self, double: bool, to: u8, a: u8) {
        self.vex(Self::scalar(!double), M0F, false, 0x5a, to, a, R(a));
    }

    /// `upper` gives the bits above the result.
    pub fn cvt_from_int(&mut self, wide: bool, double: bool, to: u8, upper: u8, a: u8) {
        self.vex(Self::scalar(double), M0F, wide, 0x2a, to, upper, R(a));
    }

    /// Towards zero. The most negative number if it does not fit.
    pub fn cvt_to_int(&mut self, wide: bool, double: bool, to: u8, a: u8) {
        self.vex(Self::scalar(double), M0F, wide, 0x2c, to, 0, R(a));
    }

    pub fn fzero(&mut self, to: u8) {
        self.vex(NONE, M0F, false, 0x57, to, to, R(to));
    }

    /// The whole register.
    pub fn fmov(&mut self, to: u8, from: u8) {
        self.vex(NONE, M0F, false, 0x28, to, 0, R(from));
    }

    pub fn fload(&mut self, double: bool, to: u8, from: Mem) {
        self.vex(Self::scalar(double), M0F, false, 0x10, to, 0, M(from));
    }

    pub fn fstore(&mut self, double: bool, to: Mem, from: u8) {
        self.vex(Self::scalar(double), M0F, false, 0x11, from, 0, M(to));
    }

    /// The bits of a general-purpose register to a vector register.
    pub fn mov_to_vector(&mut self, wide: bool, to: u8, from: u8) {
        self.vex(0x66, M0F, wide, 0x6e, to, 0, R(from));
    }

    pub fn mov_from_vector(&mut self, wide: bool, to: u8, from: u8) {
        self.vex(0x66, M0F, wide, 0x7e, from, 0, R(to));
    }

    /// Swaps the lowest two 32-bit words.
    pub fn fswap(&mut self, to: u8, from: Rm) {
        self.vex(0x66, M0F, false, 0x70, to, 0, from);
        self.b(0xe1);
    }

    // Vectors.

    /// `to = a op b`, or `op b` with 0 for `a`.
    pub fn v(&mut self, op: V, to: u8, a: u8, b: Rm) {
        self.vex(op.prefix, op.map, op.wide, op.opcode, to, a, b);
    }

    /// The same with another byte.
    pub fn v_imm(&mut self, op: V, to: u8, a: u8, b: Rm, x: u8) {
        self.v(op, to, a, b);
        self.b(x);
    }

    /// Shifts lanes of this many bits.
    pub fn v_shift(&mut self, op: VShiftOp, bits: u32, to: u8, a: u8, n: u8) {
        let opcode = match bits {
            16 => 0x71,
            32 => 0x72,
            _ => 0x73,
        };
        self.vex(0x66, M0F, false, opcode, op as u8, to, R(a));
        self.b(n);
    }

    pub fn v_load(&mut self, to: u8, from: Rm) {
        self.vex(NONE, M0F, false, 0x10, to, 0, from);
    }

    pub fn v_store(&mut self, to: Mem, from: u8) {
        self.vex(NONE, M0F, false, 0x11, from, 0, M(to));
    }

    /// Clears the zero flag if any lane of 32 bits has a sign.
    pub fn v_signs(&mut self, a: u8) {
        self.vex(0x66, M0F38, false, 0x0e, a, 0, R(a));
    }

    /// Puts everything before this in order with everything after it, for other threads.
    pub fn fence(&mut self) {
        // Nothing changes, but this is how processors do it fastest.
        self.b(0xf0);
        self.alu_imm(Alu::Or, false, M(Mem { base: RSP, index: None, disp: 0 }), 0);
    }

    /// Fills in the distance of a [`Pool`] operand. `end` is where its instruction ends, with this many bytes after it.
    pub fn patch_pool(&mut self, end: usize, after: usize, to: usize) {
        let at = end - after - 4;
        self.code[at..at + 4].copy_from_slice(&((to as i64 - end as i64) as i32).to_le_bytes());
    }

    // Control flow. Targets are filled in with `patch`.

    pub fn push(&mut self, r: u8) {
        if r > 7 {
            self.b(0x41);
        }
        self.b(0x50 | (r & 7));
    }

    pub fn push_imm(&mut self, x: i32) {
        if x == i32::from(x as i8) {
            self.b(0x6a);
            self.b(x as u8);
        } else {
            self.b(0x68);
            self.d(x);
        }
    }

    pub fn pop(&mut self, r: u8) {
        if r > 7 {
            self.b(0x41);
        }
        self.b(0x58 | (r & 7));
    }

    pub fn ret(&mut self) {
        self.b(0xc3);
    }

    /// Also takes the 8 bytes that were pushed before the call.
    pub fn ret_pop(&mut self) {
        self.b(0xc2);
        self.code.extend(8u16.to_le_bytes());
    }

    pub fn jmp_rm(&mut self, to: Rm) {
        self.op(NONE, false, NONE, 0xff, 4, to, false);
    }

    pub fn call_rm(&mut self, to: Rm) {
        self.op(NONE, false, NONE, 0xff, 2, to, false);
    }

    pub fn call(&mut self) -> usize {
        self.b(0xe8);
        self.d(0);
        self.here() - 4
    }

    /// Jumps to a place further on. Gives where its 32-bit distance is.
    pub fn jcc(&mut self, cc: Cc) -> usize {
        self.b(0x0f);
        self.b(0x80 | cc as u8);
        self.d(0);
        self.here() - 4
    }

    pub fn jmp(&mut self) -> usize {
        self.b(0xe9);
        self.d(0);
        self.here() - 4
    }

    /// A jump whose distance can be changed at any time: it does not cross into another group of eight bytes.
    pub fn jmp_later(&mut self) -> usize {
        self.later();
        self.jmp()
    }

    /// The same for a call.
    pub fn call_later(&mut self) -> usize {
        self.later();
        self.call()
    }

    fn later(&mut self) {
        while (4..7).contains(&(self.here() % 8)) {
            // Prefixes that mean nothing here.
            self.b(0x2e);
        }
    }

    /// Fills in a 32-bit distance.
    pub fn patch(&mut self, at: usize, to: usize) {
        let distance = (to as i64 - (at as i64 + 4)) as i32;
        self.code[at..at + 4].copy_from_slice(&distance.to_le_bytes());
    }

    /// Jumps back to `to`, with a short jump if it is near.
    pub fn back(&mut self, cc: Option<Cc>, to: usize) {
        let near = to as i64 - (self.here() as i64 + 2);
        if near >= -128 {
            self.b(cc.map_or(0xeb, |cc| 0x70 | cc as u8));
            self.b(near as u8);
        } else {
            let at = match cc {
                Some(cc) => self.jcc(cc),
                None => self.jmp(),
            };
            self.patch(at, to);
        }
    }

    /// Jumps a little ahead, to where `land` gets the result.
    pub fn skip(&mut self, cc: Option<Cc>) -> usize {
        self.b(cc.map_or(0xeb, |cc| 0x70 | cc as u8));
        self.b(0);
        self.here()
    }

    pub fn land(&mut self, from: usize) {
        let distance = self.here() - from;
        assert!(distance < 128, "too far for a short jump");
        self.code[from - 1] = distance as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions, Formatter, IntelFormatter};

    const Q: [&str; 16] =
        ["rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15"];
    const D: [&str; 16] = [
        "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d", "r12d", "r13d", "r14d",
        "r15d",
    ];
    const W: [&str; 16] =
        ["ax", "cx", "dx", "bx", "sp", "bp", "si", "di", "r8w", "r9w", "r10w", "r11w", "r12w", "r13w", "r14w", "r15w"];
    const B: [&str; 16] = [
        "al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil", "r8b", "r9b", "r10b", "r11b", "r12b", "r13b", "r14b",
        "r15b",
    ];

    /// The one instruction `f` assembles, as another project's disassembler sees it.
    fn text(f: impl FnOnce(&mut Asm)) -> String {
        let mut a = Asm::default();
        f(&mut a);
        let mut d = Decoder::with_ip(64, &a.code, 0, DecoderOptions::NONE);
        let i = d.decode();
        assert!(!i.is_invalid() && i.len() == a.code.len(), "{:x?}", a.code);
        let mut out = String::new();
        let mut f = IntelFormatter::new();
        let o = f.options_mut();
        o.set_space_after_operand_separator(false);
        o.set_hex_prefix("0x");
        o.set_hex_suffix("");
        o.set_uppercase_hex(false);
        o.set_branch_leading_zeros(false);
        o.set_small_hex_numbers_in_decimal(false);
        o.set_memory_size_options(iced_x86::MemorySizeOptions::Never);
        o.set_rip_relative_addresses(true);
        o.set_show_branch_size(false);
        f.format(&i, &mut out);
        out
    }

    fn mem(m: Mem) -> String {
        let index =
            m.index.map_or(String::new(), |(i, n)| format!("+{}{}", Q[i as usize], ["", "*2", "*4", "*8"][n as usize]));
        let disp = match m.disp {
            0 => String::new(),
            d if d < 0 => format!("-{:#x}", -i64::from(d)),
            d => format!("+{d:#x}"),
        };
        format!("[{}{index}{disp}]", Q[m.base as usize])
    }

    fn g(wide: bool, r: u8) -> &'static str {
        if wide { Q[r as usize] } else { D[r as usize] }
    }

    /// Every pair of registers.
    fn pairs(mut f: impl FnMut(u8, u8)) {
        (0..16).for_each(|a| (0..16).for_each(|b| f(a, b)));
    }

    /// Every shape of memory operand, with a register.
    fn mems(mut f: impl FnMut(u8, Mem)) {
        for base in 0..16 {
            for index in (0..16).map(Some).chain([None]).filter(|i| *i != Some(RSP)) {
                for disp in [0, 1, -128, 127, 128, -129, i32::MIN, i32::MAX] {
                    let reg = (base * 7 + index.unwrap_or(0) * 3 + disp as u8 % 5) % 16;
                    f(reg, Mem { base, index: index.map(|i| (i, (base ^ i ^ disp as u8) % 4)), disp });
                }
            }
        }
    }

    #[test]
    fn integers() {
        for wide in [false, true] {
            pairs(|a, b| {
                let (x, y) = (g(wide, a), g(wide, b));
                assert_eq!(text(|s| s.mov(wide, a, b)), format!("mov {x},{y}"));
                for (op, name) in [Alu::Add, Alu::Or, Alu::And, Alu::Sub, Alu::Xor, Alu::Cmp]
                    .into_iter()
                    .zip(["add", "or", "and", "sub", "xor", "cmp"])
                {
                    assert_eq!(text(|s| s.alu(op, wide, a, b)), format!("{name} {x},{y}"));
                    assert_eq!(text(|s| s.alu_imm(op, wide, R(a), 5)), format!("{name} {x},0x5"));
                    assert_eq!(text(|s| s.alu_imm(op, wide, R(a), 0x1234)), format!("{name} {x},0x1234"));
                }
                assert_eq!(text(|s| s.test(wide, a, b)), format!("test {x},{y}"));
                assert_eq!(text(|s| s.imul(wide, a, b)), format!("imul {x},{y}"));
                let both = if a == b { x.to_owned() } else { format!("{x},{y}") };
                assert_eq!(text(|s| s.imul_imm(wide, a, b, 0x55)), format!("imul {both},0x55"));
                assert_eq!(text(|s| s.lzcnt(wide, a, b)), format!("lzcnt {x},{y}"));
                assert_eq!(text(|s| s.rorx(wide, a, R(b), 7)), format!("rorx {x},{y},0x7"));
                assert_eq!(text(|s| s.cmov(Cc::L, wide, a, b)), format!("cmovl {x},{y}"));
                assert_eq!(text(|s| s.shift(Shift::Shl, wide, a, b, 9)), format!("shlx {x},{y},{}", g(wide, 9)));
                assert_eq!(text(|s| s.shift(Shift::Shr, wide, a, b, 9)), format!("shrx {x},{y},{}", g(wide, 9)));
                assert_eq!(text(|s| s.shift(Shift::Sar, wide, 9, b, a)), format!("sarx {},{y},{x}", g(wide, 9)));
                assert_eq!(text(|s| s.mulx(wide, a, 11, b)), format!("mulx {x},{},{y}", g(wide, 11)));
                let (b8, w16) = (B[b as usize], W[b as usize]);
                assert_eq!(text(|s| s.load_extend(1, true, wide, a, R(b))), format!("movsx {x},{b8}"));
                assert_eq!(text(|s| s.load_extend(2, true, wide, a, R(b))), format!("movsx {x},{w16}"));
                assert_eq!(text(|s| s.load_extend(1, false, wide, a, R(b))), format!("movzx {},{b8}", g(false, a)));
                assert_eq!(
                    text(|s| s.load_extend(4, true, wide, a, R(b))),
                    format!("movsxd {},{}", g(true, a), g(false, b))
                );
            });
            for a in 0..16 {
                let x = g(wide, a);
                assert_eq!(text(|s| s.neg(wide, a)), format!("neg {x}"));
                assert_eq!(text(|s| s.bswap(wide, a)), format!("bswap {x}"));
                assert_eq!(text(|s| s.swap_low(a)), format!("ror {},0x8", W[a as usize]));
                assert_eq!(text(|s| s.clear_bit(a, 51)), format!("btr {},0x33", Q[a as usize]));
                assert_eq!(text(|s| s.flip_bit(a, 63)), format!("btc {},0x3f", Q[a as usize]));
                assert_eq!(text(|s| s.imul_high(wide, a)), format!("imul {x}"));
                assert_eq!(text(|s| s.div(wide, false, a)), format!("div {x}"));
                assert_eq!(text(|s| s.div(wide, true, a)), format!("idiv {x}"));
                assert_eq!(text(|s| s.ror_cl(wide, a)), format!("ror {x},cl"));
                assert_eq!(text(|s| s.shift_imm(Shift::Shl, wide, a, 3)), format!("shl {x},0x3"));
                assert_eq!(text(|s| s.shift_imm(Shift::Shr, wide, a, 3)), format!("shr {x},0x3"));
                assert_eq!(text(|s| s.shift_imm(Shift::Sar, wide, a, 3)), format!("sar {x},0x3"));
                assert_eq!(text(|s| s.test_imm(wide, a, 1)), format!("test {},0x1", B[a as usize]));
                assert_eq!(text(|s| s.test_imm(wide, a, 0x80)), format!("test {x},0x80"));
                assert_eq!(text(|s| s.setcc(Cc::BE, a)), format!("setbe {}", B[a as usize]));
                assert_eq!(text(|s| s.push(a)), format!("push {}", Q[a as usize]));
                assert_eq!(text(|s| s.pop(a)), format!("pop {}", Q[a as usize]));
                assert_eq!(text(|s| s.imm(a, 0x8000_0000)), format!("mov {},0x80000000", D[a as usize]));
                assert_eq!(text(|s| s.imm(a, 1 << 40)), format!("mov {},0x10000000000", Q[a as usize]));
                assert_eq!(text(|s| s.imm(a, u64::MAX)), format!("mov {},0xffffffffffffffff", Q[a as usize]));
                assert_eq!(text(|s| s.imm(a, 0)), format!("xor {0},{0}", D[a as usize]));
            }
        }
        assert_eq!(text(|s| s.cqo(false)), "cdq");
        assert_eq!(text(|s| s.cqo(true)), "cqo");
        assert_eq!(text(|s| s.ret()), "ret");
    }

    #[test]
    fn memory() {
        mems(|r, m| {
            let at = mem(m);
            let [q, d, w, b] = [Q, D, W, B].map(|n| n[r as usize]);
            assert_eq!(text(|s| s.load(true, r, m)), format!("mov {q},{at}"));
            assert_eq!(text(|s| s.load(false, r, m)), format!("mov {d},{at}"));
            for (bytes, name) in [(8, q), (4, d), (2, w), (1, b)] {
                assert_eq!(text(|s| s.store(bytes, m, r)), format!("mov {at},{name}"));
                assert_eq!(text(|s| s.store_imm(bytes, m, 0x12)), format!("mov {at},0x12"));
                assert_eq!(text(|s| s.exchange(bytes, m, r)), format!("lock cmpxchg {at},{name}"));
                if bytes > 1 {
                    assert_eq!(text(|s| s.movbe(bytes, false, r, m)), format!("movbe {name},{at}"));
                    assert_eq!(text(|s| s.movbe(bytes, true, r, m)), format!("movbe {at},{name}"));
                }
            }
            assert_eq!(text(|s| s.load_extend(1, false, true, r, M(m))), format!("movzx {d},{at}"));
            assert_eq!(text(|s| s.load_extend(2, false, true, r, M(m))), format!("movzx {d},{at}"));
            assert_eq!(text(|s| s.load_extend(1, true, true, r, M(m))), format!("movsx {q},{at}"));
            assert_eq!(text(|s| s.load_extend(2, true, false, r, M(m))), format!("movsx {d},{at}"));
            assert_eq!(text(|s| s.load_extend(4, true, true, r, M(m))), format!("movsxd {q},{at}"));
            assert_eq!(text(|s| s.alu_rm(Alu::Add, true, r, M(m))), format!("add {q},{at}"));
            assert_eq!(text(|s| s.alu_imm(Alu::Cmp, true, M(m), 3)), format!("cmp {at},0x3"));
            assert_eq!(text(|s| s.cmp_byte(m, 0)), format!("cmp {at},0x0"));
            assert_eq!(text(|s| s.lea(true, r, m)), format!("lea {q},{at}"));
            assert_eq!(text(|s| s.lea(false, r, m)), format!("lea {d},{at}"));
            assert_eq!(text(|s| s.rorx(true, r, M(m), 32)), format!("rorx {q},{at},0x20"));
            assert_eq!(text(|s| s.jmp_rm(M(m))), format!("jmp {at}"));
            assert_eq!(text(|s| s.call_rm(M(m))), format!("call {at}"));
            assert_eq!(text(|s| s.fload(false, r, m)), format!("vmovss xmm{r},{at}"));
            assert_eq!(text(|s| s.fload(true, r, m)), format!("vmovsd xmm{r},{at}"));
            assert_eq!(text(|s| s.fstore(false, m, r)), format!("vmovss {at},xmm{r}"));
            assert_eq!(text(|s| s.fstore(true, m, r)), format!("vmovsd {at},xmm{r}"));
            assert_eq!(text(|s| s.fma([false; 3], true, r, 3, M(m))), format!("vfmadd213sd xmm{r},xmm3,{at}"));
            assert_eq!(text(|s| s.v_load(r, M(m))), format!("vmovups xmm{r},{at}"));
            assert_eq!(text(|s| s.v_store(m, r)), format!("vmovups {at},xmm{r}"));
            assert_eq!(text(|s| s.mxcsr(true, m)), format!("stmxcsr {at}"));
            assert_eq!(text(|s| s.mxcsr(false, m)), format!("ldmxcsr {at}"));
        });
        // Absolute [disp32] and scaled [ABS + index*scale + disp32] encodings.
        assert_eq!(
            text(|s| s.load(false, RAX, Mem { base: ABS, index: None, disp: 0x1000_0040 })),
            "mov eax,[0x10000040]"
        );
        assert_eq!(
            text(|s| s.store(4, Mem { base: ABS, index: None, disp: 0x1000_0040 }, R10)),
            "mov [0x10000040],r10d"
        );
        assert_eq!(
            text(|s| s.load(false, RAX, Mem { base: ABS, index: Some((R12, 0)), disp: -0x7000_0000 })),
            "mov eax,[r12-0x70000000]"
        );
        assert_eq!(text(|s| s.load(false, RAX, Mem { base: ABS, index: Some((R13, 0)), disp: 0 })), "mov eax,[r13]");
        assert_eq!(
            text(|s| s.load(false, RAX, Mem { base: ABS, index: Some((R9, 2)), disp: 0x1000_0000 })),
            "mov eax,[r9*4+0x10000000]"
        );
    }

    #[test]
    fn floats() {
        pairs(|a, b| {
            for (op, name) in [Fp::Add, Fp::Mul, Fp::Sub, Fp::Div, Fp::Sqrt]
                .into_iter()
                .zip(["vadds", "vmuls", "vsubs", "vdivs", "vsqrts"])
            {
                assert_eq!(text(|s| s.fp(op, false, a, 9, b)), format!("{name}s xmm{a},xmm9,xmm{b}"));
                assert_eq!(text(|s| s.fp(op, true, 9, a, b)), format!("{name}d xmm9,xmm{a},xmm{b}"));
            }
            for (i, name) in ["madd", "msub", "nmadd", "nmsub"].into_iter().enumerate() {
                let (neg, sub) = (i & 2 != 0, i & 1 != 0);
                let one = text(|s| s.fma([neg, sub, false], false, a, 9, R(b)));
                assert_eq!(one, format!("vf{name}213ss xmm{a},xmm9,xmm{b}"));
                let all = text(|s| s.fma([neg, sub, true], true, a, b, R(9)));
                assert_eq!(all, format!("vf{name}213pd xmm{a},xmm{b},xmm9"));
            }
            assert_eq!(text(|s| s.round(3, false, a, b)), format!("vroundss xmm{a},xmm{b},xmm{b},0xb"));
            assert_eq!(text(|s| s.round(0, true, a, b)), format!("vroundsd xmm{a},xmm{b},xmm{b},0x8"));
            assert_eq!(text(|s| s.ucomis(false, a, b)), format!("vucomiss xmm{a},xmm{b}"));
            assert_eq!(text(|s| s.ucomis(true, a, b)), format!("vucomisd xmm{a},xmm{b}"));
            assert_eq!(text(|s| s.convert(true, a, b)), format!("vcvtss2sd xmm{a},xmm{b},xmm{b}"));
            assert_eq!(text(|s| s.convert(false, a, b)), format!("vcvtsd2ss xmm{a},xmm{b},xmm{b}"));
            assert_eq!(text(|s| s.fmov(a, b)), format!("vmovaps xmm{a},xmm{b}"));
            assert_eq!(text(|s| s.fswap(a, R(b))), format!("vpshufd xmm{a},xmm{b},0xe1"));
            for wide in [false, true] {
                let (x, y) = (g(wide, a), g(wide, b));
                assert_eq!(text(|s| s.cvt_from_int(wide, false, a, 15, b)), format!("vcvtsi2ss xmm{a},xmm15,{y}"));
                assert_eq!(text(|s| s.cvt_from_int(wide, true, a, 15, b)), format!("vcvtsi2sd xmm{a},xmm15,{y}"));
                assert_eq!(text(|s| s.cvt_to_int(wide, false, a, b)), format!("vcvttss2si {x},xmm{b}"));
                assert_eq!(text(|s| s.cvt_to_int(wide, true, a, b)), format!("vcvttsd2si {x},xmm{b}"));
                let name = if wide { "vmovq" } else { "vmovd" };
                assert_eq!(text(|s| s.mov_to_vector(wide, a, b)), format!("{name} xmm{a},{y}"));
                assert_eq!(text(|s| s.mov_from_vector(wide, a, b)), format!("{name} {x},xmm{b}"));
            }
        });
        assert_eq!(text(|s| s.fzero(15)), "vxorps xmm15,xmm15,xmm15");
    }

    #[test]
    fn vectors() {
        let lanes = |all: &[V], names: &str| {
            let names: Vec<_> = names.split(' ').map(str::to_owned).collect();
            assert_eq!(all.len(), names.len());
            all.iter().copied().zip(names).collect::<Vec<_>>()
        };
        let mut two = [
            lanes(&v::ADD, "vpaddb vpaddw vpaddd vpaddq"),
            lanes(&v::SUB, "vpsubb vpsubw vpsubd vpsubq"),
            lanes(&[v::MUL16, v::MUL32, v::MUL_LOW_S, v::MUL_LOW_U], "vpmullw vpmulld vpmuldq vpmuludq"),
            lanes(&v::MIN_S, "vpminsb vpminsw vpminsd"),
            lanes(&v::MIN_U, "vpminub vpminuw vpminud"),
            lanes(&v::MAX_S, "vpmaxsb vpmaxsw vpmaxsd"),
            lanes(&v::MAX_U, "vpmaxub vpmaxuw vpmaxud"),
            lanes(&v::EQ, "vpcmpeqb vpcmpeqw vpcmpeqd vpcmpeqq"),
            lanes(&v::GT, "vpcmpgtb vpcmpgtw vpcmpgtd vpcmpgtq"),
            lanes(&[v::AND, v::AND_NOT, v::OR, v::XOR], "vandps vandnps vorps vxorps"),
            lanes(&v::ZIP_LOW, "vpunpcklbw vpunpcklwd vpunpckldq vpunpcklqdq"),
            lanes(&v::ZIP_HIGH, "vpunpckhbw vpunpckhwd vpunpckhdq vpunpckhqdq"),
            lanes(&[v::PICK_BYTES, v::ADD_SAT_U8], "vpshufb vpaddusb"),
        ]
        .concat();
        for (opcode, name) in [(Fp::Add as u8, "vadd"), (Fp::Mul as u8, "vmul"), (Fp::Sub as u8, "vsub")]
            .into_iter()
            .chain([(Fp::Div as u8, "vdiv"), (v::FMIN, "vmin"), (v::FMAX, "vmax")])
        {
            two.push((v::float(opcode, false), format!("{name}ps")));
            two.push((v::float(opcode, true), format!("{name}pd")));
        }
        let mut one = [
            lanes(&v::ABS, "vpabsb vpabsw vpabsd"),
            lanes(&v::WIDEN_S, "vpmovsxbw vpmovsxwd vpmovsxdq"),
            lanes(&v::WIDEN_U, "vpmovzxbw vpmovzxwd vpmovzxdq"),
            lanes(&v::SPLAT, "vpbroadcastb vpbroadcastw vpbroadcastd vpbroadcastq"),
            lanes(&[v::LOW_HALF, v::FROM_INT, v::TO_INT], "vmovq vcvtdq2ps vcvttps2dq"),
        ]
        .concat();
        one.push((v::float(Fp::Sqrt as u8, false), "vsqrtps".into()));
        one.push((v::float(Fp::Sqrt as u8, true), "vsqrtpd".into()));
        // The disassembler writes comparisons as names of their own.
        let compare = |name: &str| ["eq", "unord", "lt_oq", "ge_oq"].map(|c| name.replace('$', c));
        pairs(|a, b| {
            for (op, name) in &two {
                assert_eq!(text(|s| s.v(*op, a, 9, R(b))), format!("{name} xmm{a},xmm9,xmm{b}"));
                assert_eq!(text(|s| s.v(*op, 9, a, R(b))), format!("{name} xmm9,xmm{a},xmm{b}"));
            }
            for (op, name) in &one {
                assert_eq!(text(|s| s.v(*op, a, 0, R(b))), format!("{name} xmm{a},xmm{b}"));
            }
            for (op, name) in lanes(
                &[v::PICK_BOTH, v::BYTES_FROM, v::BLEND16, v::BLEND32, v::INSERT_FLOAT],
                "vshufps vpalignr vpblendw vblendps vinsertps",
            ) {
                assert_eq!(text(|s| s.v_imm(op, a, 9, R(b), 0x1b)), format!("{name} xmm{a},xmm9,xmm{b},0x1b"));
            }
            for (op, name) in lanes(&[v::PICK_WORDS, v::ROUND[0], v::ROUND[1]], "vpshufd vroundps vroundpd") {
                assert_eq!(text(|s| s.v_imm(op, a, 0, R(b), 0xb)), format!("{name} xmm{a},xmm{b},0xb"));
            }
            assert_eq!(
                text(|s| s.v_imm(v::BLEND_BY, a, 9, R(b), b << 4)),
                format!("vblendvps xmm{a},xmm9,xmm{b},xmm{b}")
            );
            for (op, name) in [
                (v::float(v::FCMP, false), "vcmp$ps"),
                (v::float(v::FCMP, true), "vcmp$pd"),
                (v::compare_one(false), "vcmp$ss"),
                (v::compare_one(true), "vcmp$sd"),
            ] {
                for (x, name) in [0, 3, 0x11, 0x1d].into_iter().zip(compare(name)) {
                    assert_eq!(text(|s| s.v_imm(op, a, 9, R(b), x)), format!("{name} xmm{a},xmm9,xmm{b}"));
                }
            }
            for (i, (to, from)) in v::INSERT.into_iter().zip(v::EXTRACT).enumerate() {
                let (r, n) = (if i == 3 { Q } else { D }[b as usize], ["b", "w", "d", "q"][i]);
                assert_eq!(text(|s| s.v_imm(to, a, 9, R(b), 1)), format!("vpinsr{n} xmm{a},xmm9,{r},0x1"));
                assert_eq!(text(|s| s.v_imm(from, a, 0, R(b), 1)), format!("vpextr{n} {r},xmm{a},0x1"));
            }
            for (op, bits, name) in [
                (VShiftOp::Shr, 16, "vpsrlw"),
                (VShiftOp::Shr, 32, "vpsrld"),
                (VShiftOp::Shr, 64, "vpsrlq"),
                (VShiftOp::Sar, 16, "vpsraw"),
                (VShiftOp::Sar, 32, "vpsrad"),
                (VShiftOp::Shl, 16, "vpsllw"),
                (VShiftOp::Shl, 32, "vpslld"),
                (VShiftOp::Shl, 64, "vpsllq"),
                (VShiftOp::BytesDown, 128, "vpsrldq"),
                (VShiftOp::BytesUp, 128, "vpslldq"),
            ] {
                assert_eq!(text(|s| s.v_shift(op, bits, a, b, 7)), format!("{name} xmm{a},xmm{b},0x7"));
            }
        });
        for a in 0..16 {
            assert_eq!(text(|s| s.v_signs(a)), format!("vtestps xmm{a},xmm{a}"));
            let near = text(|s| {
                s.v(v::XOR, a, 3, Pool);
                let end = s.here();
                s.patch_pool(end, 0, 0x100);
            });
            assert_eq!(near, format!("vxorps xmm{a},xmm3,[rip+0xf8]"));
            let near = text(|s| {
                s.v_imm(v::BLEND32, a, 3, Pool, 5);
                let end = s.here();
                s.patch_pool(end, 1, 0x100);
            });
            assert_eq!(near, format!("vblendps xmm{a},xmm3,[rip+0xf6],0x5"));
        }
        for (a, r) in Q.iter().enumerate() {
            let near = |by: u64| {
                text(|s| {
                    s.base = Some(0x71_0000_0001);
                    s.imm(a as u8, (0x71_0000_0008_u64).wrapping_add(by));
                })
            };
            assert_eq!(near(0x7fff_ffff), format!("lea {r},[rip+0x7fffffff]"));
            assert_eq!(near(0x8000_0000), format!("mov {r},0x7180000008"));
            assert_eq!(near(0x8000_0000_u64.wrapping_neg()), format!("lea {r},[rip-0x80000000]"));
            assert_eq!(near(0x8000_0001_u64.wrapping_neg()), format!("mov {r},0x7080000007"));
        }
        assert_eq!(text(|s| s.fence()), "lock or [rsp],0x0");
        assert_eq!(text(|s| s.ret_pop()), "ret 0x8");
    }

    #[test]
    fn jumps() {
        use Cc::*;
        let names = ["o", "no", "b", "ae", "e", "ne", "be", "a", "p", "np", "l", "ge", "le", "g"];
        for (cc, name) in [O, NO, B, AE, E, NE, BE, A, P, NP, L, GE, LE, G].into_iter().zip(names) {
            let far = text(|s| {
                let at = s.jcc(cc);
                s.patch(at, 0x1000);
            });
            assert_eq!(far, format!("j{name} 0x1000"));
            assert_eq!(cc as u8 ^ 1, cc.not() as u8);
        }
        assert_eq!(text(|s| s.back(None, 0)), "jmp 0x0");
        assert_eq!(text(|s| s.push_imm(127)), "push 0x7f");
        assert_eq!(text(|s| s.push_imm(128)), "push 0x80");
        assert_eq!(text(|s| s.back(Some(NE), 0)), "jne 0x0");
        let mut a = Asm::default();
        a.code.resize(200, 0x90);
        a.back(Some(G), 0);
        assert_eq!(a.code[200..], [0x0f, 0x8f, 0x32, 0xff, 0xff, 0xff]);
    }
}
