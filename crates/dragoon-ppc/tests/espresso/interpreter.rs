//! A PowerPC interpreter written from the manual without looking at the decoder. Bits are numbered as the manual does, from
//! the highest. It has the simplifications that `dragoon_ppc` lists.

use super::{State, paper};
use dragoon_ppc::{NONE, field, from_field};

/// The bits from `first` to `last`, maybe going round.
fn mask(first: u32, last: u32) -> u32 {
    let inside = |i: u32| if first <= last { (first..=last).contains(&i) } else { i >= first || i <= last };
    (0..32).filter(|&i| inside(i)).map(|i| 1 << (31 - i)).sum()
}

fn is_nan(x: u64) -> bool {
    f64::from_bits(x).is_nan()
}

/// `r`, computed from `from`, with the NaN that x86-64 would give.
fn result(r: f64, from: &[u64]) -> u64 {
    match from.iter().find(|&&x| is_nan(x)) {
        Some(x) => x | 1 << 51,
        None if r.is_nan() => 0xfff8 << 48,
        None => r.to_bits(),
    }
}

fn to_single(x: u64) -> u32 {
    if is_nan(x) {
        return (x >> 63 << 31) as u32 | 0x7fc0_0000 | (x >> 29) as u32 & 0x3f_ffff;
    }
    (f64::from_bits(x) as f32).to_bits()
}

/// What a single load makes of a number.
fn loaded(x: u32) -> u64 {
    if f32::from_bits(x).is_nan() {
        return u64::from(x >> 31) << 63 | 0x7ff << 52 | u64::from(x & 0x7f_ffff) << 29;
    }
    f64::from(f32::from_bits(x)).to_bits()
}

/// What a single store makes of a number.
fn stored(x: u64) -> u32 {
    let exponent = x >> 52 & 0x7ff;
    if exponent > 896 || !(874..=896).contains(&exponent) {
        return (x >> 62 << 30) as u32 | (x << 5 >> 34) as u32;
    }
    let mut fraction = 1 << 52 | x << 12 >> 12;
    (exponent..897).for_each(|_| fraction >>= 1);
    (x >> 63 << 31) as u32 | (fraction >> 29) as u32
}

/// The second factor of a single-precision multiplication: 24 bits of its fraction, rounded half up.
fn factor(x: u64) -> u64 {
    if is_nan(x) { x } else { ((x >> 27) + 1) >> 1 << 28 }
}

/// Stand-ins for the hardware's estimates, which are not exact either.
pub fn reciprocal(x: u64) -> u64 {
    result(1.0 / f64::from_bits(x), &[x]) & !0x1ff_ffff_ffff
}

pub fn root(x: u64) -> u64 {
    result(1.0 / f64::from_bits(x).sqrt(), &[x]) & !0xff_ffff_ffff
}

fn negated(x: u64) -> u64 {
    if is_nan(x) { x } else { x ^ 1 << 63 }
}

/// `a * c + b` or minus it, maybe with the other sign, rounded once.
fn fused(single: bool, sub: bool, negate: bool, [a, b, c]: [u64; 3]) -> u64 {
    let c = if single { factor(c) } else { c };
    let [x, y, z] = [a, c, b].map(f64::from_bits);
    let r = result(x.mul_add(y, if sub { -z } else { z }), &[a, c, b]);
    let r =
        if single { paper::fma_once(sub, [a, c, b]).unwrap_or_else(|| to_single(r)) } else { return neg(r, negate) };
    neg(loaded(r), negate)
}

fn neg(x: u64, negate: bool) -> u64 {
    if negate { negated(x) } else { x }
}

impl State {
    fn cr_bit(&self, i: u32) -> bool {
        field(self.cr[i as usize / 4]) >> (3 - i % 4) & 1 != 0
    }

    fn compared<T: PartialOrd>(&mut self, f: u32, a: T, b: T) {
        let bits = match a.partial_cmp(&b) {
            Some(o) if o.is_lt() => 8,
            Some(o) if o.is_gt() => 4,
            Some(_) => 2,
            None => 1,
        };
        self.cr[f as usize] = from_field(bits);
    }

    fn single(&mut self, d: usize, x: u64) {
        self.fpr[d] = [loaded(to_single(x)); 2];
    }

    /// Runs one instruction. True if it polled and the deadline has passed.
    pub fn step(&mut self) -> bool {
        let pc = self.pc as u32;
        let w = self.load(pc, 4) as u32;
        let f = |first: u32, last: u32| w >> (31 - last) & ((1 << (last - first + 1)) - 1);
        let (d, a, b, c) = (f(6, 10) as usize, f(11, 15) as usize, f(16, 20) as usize, f(21, 25) as usize);
        let (si, ui) = (w as i16 as i32 as u32, w & 0xffff);
        let (rs, ra, rb) = (self.gpr[d], self.gpr[a], self.gpr[b]);
        let base = if a == 0 { 0 } else { ra };
        let sum = |x: u32, y: u32, carry: u32| {
            let r = u64::from(x) + u64::from(y) + u64::from(carry);
            (r as u32, (r >> 32) as u32)
        };
        let ca = self.ca;
        let mut next = pc.wrapping_add(4);
        let mut poll = false;
        // What goes to a register, with the carry bit, and which. The last says whether field 0 records it.
        let mut to_a = None;
        let mut to_d = None;
        let mut record = w & 1 != 0;
        let rotated = |n: u32| rs.rotate_left(n) & mask(f(21, 25), f(26, 30));
        match f(0, 5) {
            4 if w & 1 == 0 && self.paired(w, [d, a, b, c]) => {}
            7 => (to_d, record) = (Some((ra.wrapping_mul(si), ca)), false),
            8 => (to_d, record) = (Some(sum(!ra, si, 1)), false),
            10 if w >> 21 & 1 == 0 => self.compared(f(6, 8), ra, ui),
            11 if w >> 21 & 1 == 0 => self.compared(f(6, 8), ra as i32, si as i32),
            12 => (to_d, record) = (Some(sum(ra, si, 0)), false),
            13 => (to_d, record) = (Some(sum(ra, si, 0)), true),
            14 => (to_d, record) = (Some((base.wrapping_add(si), ca)), false),
            15 => (to_d, record) = (Some((base.wrapping_add(si << 16), ca)), false),
            16 => {
                let to = (w & 0xfffc) as i16 as u32;
                let to = if w & 2 != 0 { to } else { pc.wrapping_add(to) };
                self.branch(f(6, 10), f(11, 15), to, w & 1 != 0, &mut next);
                poll = next <= pc;
            }
            18 => {
                let to = ((w & 0x3ff_fffc) << 6) as i32 >> 6;
                next = if w & 2 != 0 { to as u32 } else { pc.wrapping_add(to as u32) };
                if w & 1 != 0 {
                    self.lr = pc.wrapping_add(4);
                }
                poll = next <= pc;
            }
            19 => {
                let bits = (self.cr_bit(f(11, 15)), self.cr_bit(f(16, 20)));
                let value = match (f(21, 30), bits) {
                    (0, _) => {
                        self.cr[f(6, 8) as usize] = self.cr[f(11, 13) as usize];
                        None
                    }
                    (16 | 528, _) if f(21, 30) == 16 || f(6, 10) & 4 != 0 => {
                        let to = if f(21, 30) == 16 { self.lr } else { self.ctr } & !3;
                        poll = self.branch(f(6, 10), f(11, 15), to, w & 1 != 0, &mut next);
                        None
                    }
                    (33, (x, y)) => Some(!(x | y)),
                    (129, (x, y)) => Some(x & !y),
                    (193, (x, y)) => Some(x ^ y),
                    (225, (x, y)) => Some(!(x & y)),
                    (257, (x, y)) => Some(x & y),
                    (289, (x, y)) => Some(x == y),
                    (417, (x, y)) => Some(x | !y),
                    (449, (x, y)) => Some(x | y),
                    (150, _) => None,
                    _ => {
                        self.unknown(w);
                        None
                    }
                };
                if let Some(x) = value {
                    let (at, bit) = (d / 4, 8 >> (d % 4));
                    let old = field(self.cr[at]);
                    self.cr[at] = from_field(if x { old | bit } else { old & !bit });
                }
            }
            20 => {
                let m = mask(f(21, 25), f(26, 30));
                to_a = Some((rs.rotate_left(b as u32) & m | ra & !m, ca));
            }
            21 => to_a = Some((rotated(b as u32), ca)),
            23 => to_a = Some((rotated(rb & 31), ca)),
            op @ 24..=29 => {
                let y = if op & 1 != 0 { ui << 16 } else { ui };
                let x = match op {
                    24 | 25 => rs | y,
                    26 | 27 => rs ^ y,
                    _ => rs & y,
                };
                (to_a, record) = (Some((x, ca)), op >= 28);
            }
            31 => match f(21, 30) {
                0 if d & 1 == 0 => self.compared(f(6, 8), ra as i32, rb as i32),
                32 if d & 1 == 0 => self.compared(f(6, 8), ra, rb),
                266 => to_d = Some((ra.wrapping_add(rb), ca)),
                10 => to_d = Some(sum(ra, rb, 0)),
                138 => to_d = Some(sum(ra, rb, ca)),
                202 => to_d = Some(sum(ra, 0, ca)),
                234 => to_d = Some(sum(ra, u32::MAX, ca)),
                40 => to_d = Some((rb.wrapping_sub(ra), ca)),
                8 => to_d = Some(sum(!ra, rb, 1)),
                136 => to_d = Some(sum(!ra, rb, ca)),
                200 => to_d = Some(sum(!ra, 0, ca)),
                232 => to_d = Some(sum(!ra, u32::MAX, ca)),
                104 => to_d = Some((ra.wrapping_neg(), ca)),
                235 => to_d = Some((ra.wrapping_mul(rb), ca)),
                75 => to_d = Some((((i64::from(ra as i32) * i64::from(rb as i32)) >> 32) as u32, ca)),
                11 => to_d = Some((((u64::from(ra) * u64::from(rb)) >> 32) as u32, ca)),
                491 => {
                    let none = if (ra as i32) < 0 { u32::MAX } else { 0 };
                    to_d = Some(((ra as i32).checked_div(rb as i32).map_or(none, |x| x as u32), ca));
                }
                459 => to_d = Some((ra.checked_div(rb).unwrap_or(0), ca)),
                28 => to_a = Some((rs & rb, ca)),
                60 => to_a = Some((rs & !rb, ca)),
                476 => to_a = Some((!(rs & rb), ca)),
                444 => to_a = Some((rs | rb, ca)),
                412 => to_a = Some((rs | !rb, ca)),
                124 => to_a = Some((!(rs | rb), ca)),
                316 => to_a = Some((rs ^ rb, ca)),
                284 => to_a = Some((!(rs ^ rb), ca)),
                24 => to_a = Some((if rb & 32 != 0 { 0 } else { rs << (rb & 31) }, ca)),
                536 => to_a = Some((if rb & 32 != 0 { 0 } else { rs >> (rb & 31) }, ca)),
                x @ (792 | 824) => {
                    let n = if x == 792 { rb & 63 } else { b as u32 };
                    let s = rs as i32;
                    let lost = n > 31 || rs & ((1 << n) - 1) != 0;
                    to_a = Some(((s >> n.min(31)) as u32, u32::from(s < 0 && lost)));
                }
                26 => to_a = Some((rs.leading_zeros(), ca)),
                922 => to_a = Some((rs as i16 as u32, ca)),
                954 => to_a = Some((rs as i8 as u32, ca)),
                19 => self.gpr[d] = (0..8).fold(0, |x, i| x << 4 | field(self.cr[i])),
                144 => {
                    for i in (0..8).filter(|i| f(12, 19) >> (7 - i) & 1 != 0) {
                        self.cr[i as usize] = from_field(rs >> (28 - 4 * i) & 15);
                    }
                }
                339 | 467 if b == 28 && a & 8 == 0 => {
                    let special = &mut self.gqr[a & 7];
                    if f(21, 30) == 467 { *special = rs } else { self.gpr[d] = *special }
                }
                20 => {
                    let at = base.wrapping_add(rb);
                    self.gpr[d] = self.load(at, 4) as u32;
                    (self.reserve, self.reserved) = (at, self.gpr[d]);
                }
                150 if w & 1 != 0 => {
                    let at = base.wrapping_add(rb);
                    let ok = at & 1 == 0 && self.reserve == at && self.load(at, 4) == self.reserved.into();
                    if ok {
                        self.store(at, 4, rs.into());
                    }
                    self.reserve = NONE;
                    self.cr[0] = from_field(if ok { 2 } else { 0 });
                }
                x @ (597 | 725) => {
                    let n = if b == 0 { 32 } else { b };
                    // Bytes one after the other, but behind the window's end they are where they are for a whole word.
                    let place = |i: usize| {
                        let first = if i % 4 == 2 && i + 1 == n { i } else { i & !3 };
                        (base.wrapping_add(first as u32), i - first)
                    };
                    let used: Vec<usize> = (0..n).map(|i| (d + i / 4) % 32).collect();
                    if x == 725 {
                        for (i, &r) in used.iter().enumerate() {
                            let byte = self.gpr[r].to_be_bytes()[i % 4];
                            self.store_near(place(i), byte);
                        }
                    } else if a != 0 && used.contains(&a) {
                        self.unknown(w);
                    } else {
                        used.iter().for_each(|&r| self.gpr[r] = 0);
                        for (i, r) in used.into_iter().enumerate() {
                            self.gpr[r] |= u32::from(self.load_near(place(i))) << (24 - 8 * (i % 4));
                        }
                    }
                }
                339 | 467 if matches!((a, b), (8 | 9, 0)) => {
                    let special = if a == 8 { &mut self.lr } else { &mut self.ctr };
                    if f(21, 30) == 467 { *special = rs } else { self.gpr[d] = *special }
                }
                54 | 86 | 246 | 278 | 470 | 598 | 854 | 982 => {}
                1014 => {
                    let at = base.wrapping_add(rb) & !31;
                    (0..4).for_each(|i| self.store(at + i * 8, 8, 0));
                }
                983 => self.store(base.wrapping_add(rb), 4, self.fpr[d][0] & 0xffff_ffff),
                534 => self.gpr[d] = (self.load(base.wrapping_add(rb), 4) as u32).swap_bytes(),
                790 => self.gpr[d] = (self.load(base.wrapping_add(rb), 2) as u16).swap_bytes().into(),
                662 => self.store(base.wrapping_add(rb), 4, rs.swap_bytes().into()),
                918 => self.store(base.wrapping_add(rb), 2, (rs as u16).swap_bytes().into()),
                // Loads and stores by the sum of two registers have the other ones' numbers in the upper bits.
                x if x & 31 == 23 && x != 983 => {
                    if !self.access(x >> 5, d, a, base.wrapping_add(rb)) {
                        self.unknown(w);
                    }
                }
                _ => self.unknown(w),
            },
            46 if a == 0 || a < d => {
                let all: Vec<u32> = (d..32)
                    .map(|r| self.load(base.wrapping_add(si).wrapping_add((r - d) as u32 * 4), 4) as u32)
                    .collect();
                self.gpr[d..].copy_from_slice(&all);
            }
            47 => (d..32).for_each(|r| {
                self.store(base.wrapping_add(si).wrapping_add((r - d) as u32 * 4), 4, self.gpr[r].into())
            }),
            op @ (56 | 57 | 60 | 61) => {
                let offset = (f(20, 31) << 20) as i32 >> 20;
                let at = base.wrapping_add(offset as u32);
                if !self.quantized(op >= 60, op & 1 != 0, [d, a], at, f(16, 16) != 0, f(17, 19) as usize) {
                    self.unknown(w);
                }
            }
            op @ (32..=45 | 48..=55) => {
                if !self.access(op - 32, d, a, base.wrapping_add(si)) {
                    self.unknown(w);
                }
            }
            op @ (59 | 63) if w & 1 == 0 && self.arithmetic(op == 59, f(21, 30), [d, a, b, c]) => {}
            _ => self.unknown(w),
        }
        for (r, value) in [(a, to_a), (d, to_d)] {
            if let Some((x, carry)) = value {
                (self.gpr[r], self.ca) = (x, carry);
                if record {
                    self.compared(0, x as i32, 0);
                }
            }
        }
        self.cycles += 1;
        self.pc = next.into();
        poll && self.cycles > self.deadline
    }

    /// Whether the branch is taken.
    fn branch(&mut self, bo: u32, bi: u32, to: u32, link: bool, next: &mut u32) -> bool {
        let [ignore, wanted, still, zero] = [16, 8, 4, 2].map(|bit| bo & bit != 0);
        if !still {
            self.ctr = self.ctr.wrapping_sub(1);
        }
        let taken = (still || (self.ctr == 0) == zero) && (ignore || self.cr_bit(bi) == wanted);
        if link {
            self.lr = (self.pc as u32).wrapping_add(4);
        }
        if taken {
            *next = to;
        }
        taken
    }

    /// A load or store with this number, which is the opcode minus 32. False if it does not exist.
    fn access(&mut self, which: u32, d: usize, a: usize, at: u32) -> bool {
        let update = which & 1 != 0;
        let load = matches!(which >> 1, 0 | 1 | 4 | 5);
        if update && (a == 0 || load && a == d) || which > 23 {
            return false;
        }
        match which >> 1 {
            0 => self.gpr[d] = self.load(at, 4) as u32,
            1 => self.gpr[d] = self.load(at, 1) as u32,
            2 => self.store(at, 4, self.gpr[d].into()),
            3 => self.store(at, 1, self.gpr[d].into()),
            4 => self.gpr[d] = self.load(at, 2) as u32,
            5 => self.gpr[d] = self.load(at, 2) as i16 as u32,
            6 => self.store(at, 2, self.gpr[d].into()),
            8 => {
                let x = self.load(at, 4) as u32;
                self.fpr[d] = [loaded(x); 2];
            }
            9 => self.fpr[d][0] = self.load(at, 8),
            10 => self.store(at, 4, stored(self.fpr[d][0]).into()),
            11 => self.store(at, 8, self.fpr[d][0]),
            _ => return false,
        }
        if update {
            self.gpr[a] = at;
        }
        true
    }

    /// Floating point. False if this instruction is not known.
    fn arithmetic(&mut self, single: bool, number: u32, [d, a, b, c]: [usize; 4]) -> bool {
        let [xa, xb, xc] = [a, b, c].map(|r| self.fpr[r][0]);
        let [fa, fb] = [xa, xb].map(f64::from_bits);
        let product = |c: u64| result(fa * f64::from_bits(c), &[xa, c]);
        let r = match number & 31 {
            18 => result(fa / fb, &[xa, xb]),
            20 => result(fa - fb, &[xa, xb]),
            21 => result(fa + fb, &[xa, xb]),
            25 => product(if single { factor(xc) } else { xc }),
            x @ 28..=31 => fused(single, x & 1 == 0, x >= 30, [xa, xb, xc]),
            24 if single => reciprocal(xb),
            _ if single => return false,
            26 => root(xb),
            23 => {
                if fa >= 0.0 {
                    xc
                } else {
                    xb
                }
            }
            _ => match number {
                0 | 32 => {
                    self.compared(d as u32 / 4, fa, fb);
                    return true;
                }
                12 => {
                    self.single(d, xb);
                    return true;
                }
                14 | 15 => {
                    let x = if number == 14 { fb.round_ties_even() } else { fb };
                    let whole = if fb.is_nan() { i32::MIN } else { x as i32 };
                    0xfff8_0000 << 32 | u64::from(whole as u32)
                }
                40 => xb ^ 1 << 63,
                72 => xb,
                136 => xb | 1 << 63,
                264 => xb & !(1 << 63),
                _ => return false,
            },
        };
        if single {
            self.single(d, r)
        } else {
            self.fpr[d][0] = r
        }
        true
    }

    /// Two numbers at a time. False if this instruction is not known.
    fn paired(&mut self, w: u32, [d, a, b, c]: [usize; 4]) -> bool {
        let (ra, rb, rc) = (self.fpr[a], self.fpr[b], self.fpr[c]);
        let float = f64::from_bits;
        let round = |x: u64| loaded(to_single(x));
        let sum = |x: u64, y: u64| round(result(float(x) + float(y), &[x, y]));
        let product = |x: u64, y: u64| round(result(float(x) * float(factor(y)), &[x, factor(y)]));
        let both = |f: &dyn Fn(usize) -> u64| [f(0), f(1)];
        let number = w >> 1 & 0x3ff;
        self.fpr[d] = match number & 31 {
            6 | 7 => {
                let base = if a == 0 { 0 } else { self.gpr[a] };
                let at = base.wrapping_add(self.gpr[b]);
                let gqr = (number >> 6 & 7) as usize;
                return self.quantized(number & 1 != 0, number & 32 != 0, [d, a], at, number & 512 != 0, gqr);
            }
            10 => [sum(ra[0], rb[1]), round(rc[1])],
            11 => [round(rc[0]), sum(ra[0], rb[1])],
            x @ (12 | 13) => both(&|i| product(ra[i], rc[x as usize - 12])),
            x @ (14 | 15) => both(&|i| fused(true, false, false, [ra[i], rb[i], rc[x as usize - 14]])),
            18 => both(&|i| round(result(float(ra[i]) / float(rb[i]), &[ra[i], rb[i]]))),
            20 => both(&|i| round(result(float(ra[i]) - float(rb[i]), &[ra[i], rb[i]]))),
            21 => both(&|i| sum(ra[i], rb[i])),
            23 => both(&|i| if float(ra[i]) >= 0.0 { rc[i] } else { rb[i] }),
            24 => both(&|i| round(reciprocal(rb[i]))),
            25 => both(&|i| product(ra[i], rc[i])),
            26 => both(&|i| round(root(rb[i]))),
            x @ 28..=31 => both(&|i| fused(true, x & 1 == 0, x >= 30, [ra[i], rb[i], rc[i]])),
            _ => match number {
                0 | 32 | 64 | 96 => {
                    let i = (number >> 6) as usize;
                    self.compared(d as u32 / 4, float(ra[i]), float(rb[i]));
                    return true;
                }
                40 => rb.map(|x| x ^ 1 << 63),
                72 => rb,
                136 => rb.map(|x| x | 1 << 63),
                264 => rb.map(|x| x & !(1 << 63)),
                528 => [ra[0], rb[0]],
                560 => [ra[0], rb[1]],
                592 => [ra[1], rb[0]],
                624 => [ra[1], rb[1]],
                _ => return false,
            },
        };
        true
    }

    /// A load or store of two numbers, or `one`, in the format that a register says. False if there is no such thing.
    fn quantized(&mut self, store: bool, update: bool, [d, a]: [usize; 2], at: u32, one: bool, gqr: usize) -> bool {
        let format = self.gqr[gqr] >> if store { 0 } else { 16 };
        let (kind, scale) = (format & 7, (format >> 8 & 63) as i32);
        let scale = 2f64.powi(if scale >= 32 { scale - 64 } else { scale });
        // How many bytes, and the smallest and the largest number.
        let (bytes, least, most) = match kind {
            0 => (4, 0.0, 0.0),
            4 => (1, 0.0, 255.0),
            5 => (2, 0.0, 65535.0),
            6 => (1, -128.0, 127.0),
            7 => (2, -32768.0, 32767.0),
            _ => return false,
        };
        if update && a == 0 {
            return false;
        }
        for i in 0..if one { 1 } else { 2 } {
            let at = at.wrapping_add((i * bytes) as u32);
            if store {
                let x = self.fpr[d][i];
                let small = f64::from(f32::from_bits(to_single(x))) * scale;
                let whole = if small.is_nan() { 0 } else { small.clamp(least, most) as i32 };
                self.store(at, bytes, if kind == 0 { stored(x).into() } else { whole as u64 });
            } else {
                let x = self.load(at, bytes);
                let whole = match kind {
                    6 => (x as i8).into(),
                    7 => (x as i16).into(),
                    _ => x as i32,
                };
                self.fpr[d][i] = if kind == 0 { loaded(x as u32) } else { (f64::from(whole) / scale).to_bits() };
            }
        }
        if !store && one {
            self.fpr[d][1] = 1f64.to_bits();
        }
        if update {
            self.gpr[a] = at;
        }
        true
    }

    /// Stands in for everything the decoder leaves to the emulator.
    fn unknown(&mut self, w: u32) {
        self.odd = self.gpr.iter().fold(self.odd.wrapping_mul(31).wrapping_add(w), |x, r| x.wrapping_mul(7) ^ r);
        self.gpr[3] = self.odd;
    }
}
