//! Floating point and vectors as IR.

use crate::decode::{Address, R, Unary, ZR};
use crate::lift::{Compared, Flags, Lift, access};
use crate::simd::*;
use crate::{CONVERT, ESTIMATE, V0};
use dragoon_ir::guest::Reg;
use dragoon_ir::ir::*;

/// Bytes for a shuffle that become zero.
const NONE: usize = 255;

/// The bits of a lane.
fn ones(l: Lane) -> u64 {
    u64::MAX >> (64 - l.bits())
}

fn top(l: Lane) -> u64 {
    1 << (l.bits() - 1)
}

/// The lanes twice as wide.
fn wider(l: Lane) -> Lane {
    Lane::ALL[l as usize + 1]
}

/// A number in single or double precision.
fn number(l: Lane, x: f64) -> u64 {
    if l == Lane::L64 { x.to_bits() } else { (x as f32).to_bits().into() }
}

/// The number of bytes in a lane.
fn size(l: Lane) -> usize {
    l.bits() as usize / 8
}

impl Lift<'_> {
    fn vector(&mut self, r: u8) -> Value {
        self.b.read(Reg(V0 + u16::from(r)))
    }

    /// Sets a register. If the value is no vector, the rest becomes zero.
    pub fn set_vector(&mut self, r: u8, v: Value) {
        let v = if self.b.ty(v) == Type::V128 { v } else { self.b.cast(Cast::ZExt, Type::V128, v) };
        self.b.write(Reg(V0 + u16::from(r)), v);
    }

    /// Sets a register to a vector of this size, with zeros behind it.
    fn result(&mut self, r: u8, v: Value, l: Lane, size: Size) {
        let v = match size {
            Size::Full => v,
            Size::Half => self.b.extract(Lane::L64, 0, v),
            Size::One => self.b.extract(l, 0, v),
        };
        self.set_vector(r, v);
    }

    /// The number in the lowest lane.
    fn scalar(&mut self, l: Lane, r: u8) -> Value {
        let v = self.vector(r);
        self.b.extract(l, 0, v)
    }

    /// A constant in all lanes.
    fn all(&mut self, l: Lane, x: u64) -> Value {
        self.b.vector(every(l, x))
    }

    fn and(&mut self, a: Value, b: Value) -> Value {
        self.b.bin(Bin::And, a, b)
    }

    fn or(&mut self, a: Value, b: Value) -> Value {
        self.b.bin(Bin::Or, a, b)
    }

    fn xor(&mut self, a: Value, b: Value) -> Value {
        self.b.bin(Bin::Xor, a, b)
    }

    fn not(&mut self, a: Value) -> Value {
        let all = self.b.vector(!0);
        self.xor(a, all)
    }

    /// `a` where the mask is set, and `b` elsewhere.
    fn choose(&mut self, mask: Value, a: Value, b: Value) -> Value {
        let v = self.xor(a, b);
        let v = self.and(v, mask);
        self.xor(v, b)
    }

    fn lanes(&mut self, op: VBin, l: Lane, a: Value, b: Value) -> Value {
        self.b.vbin(op, l, a, b)
    }

    /// Lanes that are negative, as a mask.
    fn negative(&mut self, l: Lane, v: Value) -> Value {
        self.b.vshift(VShift::ShrS, l, v, l.bits() as u8 - 1)
    }

    /// Lanes where `a > b`.
    fn greater(&mut self, l: Lane, signed: bool, mut a: Value, mut b: Value) -> Value {
        if !signed {
            let top = self.all(l, top(l));
            (a, b) = (self.xor(a, top), self.xor(b, top));
        }
        self.lanes(VBin::GtS, l, a, b)
    }

    /// Bytes from two vectors, by a function that gives for each one the number of its source, or [`NONE`].
    fn pick(&mut self, a: Value, b: Value, from: impl Fn(usize) -> usize) -> Value {
        self.b.shuffle(std::array::from_fn(|i| from(i) as u8), a, b)
    }

    /// Lanes from two vectors, likewise.
    fn pick_lanes(&mut self, l: Lane, a: Value, b: Value, from: impl Fn(usize) -> usize) -> Value {
        let size = size(l);
        self.pick(a, b, |i| match from(i / size) {
            NONE => NONE,
            lane => lane * size + i % size,
        })
    }

    /// One lane in all of them.
    fn spread(&mut self, l: Lane, v: Value, i: u8) -> Value {
        self.pick_lanes(l, v, v, |_| i.into())
    }

    pub fn simd(&mut self, simd: Simd) {
        match simd {
            Simd::Same { op, l, size, d, n, m } => {
                let a = self.vector(n);
                let b = match m {
                    With::Reg(m) => self.vector(m),
                    With::Lane(m, i) => {
                        let v = self.vector(m);
                        self.spread(l, v, i)
                    }
                };
                let v = self.same(op, l, a, b, d);
                self.result(d, v, l, size);
            }
            Simd::Misc { op, l, size, d, n } => {
                let v = self.misc(op, l, size, d, n);
                self.result(d, v, l, size);
            }
            Simd::Narrow { fit, shift, round, l, high, one, d, n } => {
                let v = self.vector(n);
                let from = wider(l);
                let v = self.right(from, v, fit.is_some_and(|f| f.0), round, shift.into());
                let v = match fit {
                    Some((source, signed)) => self.fit(l, v, source, signed),
                    None => v,
                };
                if one {
                    return self.result(d, v, l, Size::One);
                }
                self.lower_halves(l, v, high.then_some(d), d);
            }
            Simd::Widen { signed, shift, l, high, d, n } => {
                let v = self.vector(n);
                let v = self.widen(l, v, signed, high);
                let v = self.b.vshift(VShift::Shl, wider(l), v, shift);
                self.set_vector(d, v);
            }
            Simd::Long { op, signed, wide, l, high, d, n, m } => {
                let a = self.vector(n);
                let a = if wide { a } else { self.widen(l, a, signed, high) };
                let b = match m {
                    With::Reg(m) => {
                        let v = self.vector(m);
                        self.widen(l, v, signed, high)
                    }
                    With::Lane(m, i) => {
                        let v = self.vector(m);
                        let v = self.spread(l, v, i);
                        self.widen(l, v, signed, false)
                    }
                };
                let w = wider(l);
                let v = match op {
                    Long::Add => self.lanes(VBin::Add, w, a, b),
                    Long::Sub => self.lanes(VBin::Sub, w, a, b),
                    Long::Apart | Long::AddApart => {
                        // There is room for the sign.
                        let v = self.lanes(VBin::Sub, w, a, b);
                        let sign = self.negative(w, v);
                        let v = self.xor(v, sign);
                        self.lanes(VBin::Sub, w, v, sign)
                    }
                    _ if w == Lane::L64 => self.lanes(if signed { VBin::MulLowS } else { VBin::MulLowU }, w, a, b),
                    _ => self.lanes(VBin::Mul, w, a, b),
                };
                let v = match op {
                    Long::AddApart | Long::MulAdd | Long::MulSub => {
                        let old = self.vector(d);
                        self.lanes(if op == Long::MulSub { VBin::Sub } else { VBin::Add }, w, old, v)
                    }
                    _ => v,
                };
                self.set_vector(d, v);
            }
            Simd::Upper { sub, round, l, high, d, n, m } => {
                let (a, b, w) = (self.vector(n), self.vector(m), wider(l));
                let mut v = self.lanes(if sub { VBin::Sub } else { VBin::Add }, w, a, b);
                if round {
                    let half = self.all(w, top(l));
                    v = self.lanes(VBin::Add, w, v, half);
                }
                let v = self.b.vshift(VShift::ShrU, w, v, l.bits() as u8);
                self.lower_halves(l, v, high.then_some(d), d);
            }
            Simd::Left { l, size, by, d, n } => {
                let v = self.vector(n);
                let v = self.b.vshift(VShift::Shl, l, v, by);
                self.result(d, v, l, size);
            }
            Simd::Right { signed, round, add, l, size, by, d, n } => {
                let v = self.vector(n);
                let mut v = self.right(l, v, signed, round, by.into());
                if add {
                    let old = self.vector(d);
                    v = self.lanes(VBin::Add, l, old, v);
                }
                self.result(d, v, l, size);
            }
            Simd::InsertLeft { l, size, by, d, n } => {
                let (v, old) = (self.vector(n), self.vector(d));
                let (v, rest) = (self.b.vshift(VShift::Shl, l, v, by), self.all(l, !(ones(l) << by) & ones(l)));
                let old = self.and(old, rest);
                let v = self.or(v, old);
                self.result(d, v, l, size);
            }
            Simd::InsertRight { l, size, by, d, n } => {
                let (v, old) = (self.vector(n), self.vector(d));
                let mask = ones(l).checked_shr(by.into()).unwrap_or(0) & ones(l) >> (u32::from(by) % l.bits());
                let mask = if u32::from(by) == l.bits() { 0 } else { mask };
                let (v, rest) = (self.right(l, v, false, false, by.into()), self.all(l, !mask & ones(l)));
                let old = self.and(old, rest);
                let v = self.or(v, old);
                self.result(d, v, l, size);
            }
            Simd::Across { op, l, size, d, n } => self.across(op, l, size, d, n),
            Simd::Pairs { op, l, size, d, n, m } => {
                let (a, b) = (self.vector(n), self.vector(m));
                let [even, odd] = [0, 1].map(|i| self.every_second(l, size, a, b, i));
                let v = self.join(op, l, even, odd);
                self.result(d, v, l, size);
            }
            Simd::Pair { op, l, d, n } => {
                let a = self.vector(n);
                let b = self.spread(l, a, 1);
                let v = self.join(op, l, a, b);
                self.result(d, v, l, Size::One);
            }
            Simd::Spread { l, size, d, n, i } => {
                let v = self.vector(n);
                let v = if size == Size::One { self.b.extract(l, i, v) } else { self.spread(l, v, i) };
                if size == Size::Half { self.result(d, v, l, size) } else { self.set_vector(d, v) }
            }
            Simd::SpreadFrom { l, size, d, r } => {
                let v = self.get(r, l == Lane::L64);
                if size == Size::One {
                    return self.set_vector(d, v);
                }
                let v = self.b.splat(l, v);
                self.result(d, v, l, size);
            }
            Simd::Insert { l, d, to, n, i } => {
                let (old, v) = (self.vector(d), self.vector(n));
                let count = l.count() as usize;
                let v = self.pick_lanes(l, old, v, |at| if at == to.into() { count + usize::from(i) } else { at });
                self.set_vector(d, v);
            }
            Simd::InsertFrom { l, d, to, r } => {
                let (old, v) = (self.vector(d), self.get(r, l == Lane::L64));
                let v = self.b.insert(l, to, old, v);
                self.set_vector(d, v);
            }
            Simd::Take { l, i, signed, r, n } => {
                let v = self.vector(n);
                let mut v = self.b.extract(l, i, v);
                if let Some(wide) = signed {
                    v = match l {
                        Lane::L8 => self.b.un(Un::SExt8, v),
                        Lane::L16 => self.b.un(Un::SExt16, v),
                        _ => v,
                    };
                    if wide {
                        v = self.b.cast(Cast::SExt, Type::I64, v);
                    }
                }
                self.set(r, v);
            }
            Simd::Extract { size, at, d, n, m } => {
                let (a, b, at) = (self.vector(n), self.vector(m), usize::from(at));
                let v = if size == Size::Full {
                    self.pick(a, b, |i| i + at)
                } else {
                    self.pick(a, b, |i| match i + at {
                        _ if i >= 8 => NONE,
                        from @ 0..8 => from,
                        from => from + 8,
                    })
                };
                self.set_vector(d, v);
            }
            Simd::Table { size, count, keep, d, n, m } => self.table(size, count, keep, (d, n, m)),
            Simd::Permute { op, l, size, d, n, m } => {
                let (a, b) = (self.vector(n), self.vector(m));
                let (all, n) = (l.count() as usize, l.count() as usize >> usize::from(size == Size::Half));
                // Lanes of the second one come after all of the first.
                let turns = |i: usize, from: usize| from + if i.is_multiple_of(2) { 0 } else { all };
                let v = match op {
                    Permute::Even => self.every_second(l, size, a, b, 0),
                    Permute::Odd => self.every_second(l, size, a, b, 1),
                    _ => self.pick_lanes(l, a, b, |i| match op {
                        _ if i >= n => NONE,
                        Permute::ZipLow => turns(i, i / 2),
                        Permute::ZipHigh => turns(i, n / 2 + i / 2),
                        Permute::TurnEven => turns(i, i / 2 * 2),
                        _ => turns(i, i / 2 * 2 + 1),
                    }),
                };
                self.set_vector(d, v);
            }
            Simd::Set { d, value } => {
                let v = self.b.vector(value);
                self.set_vector(d, v);
            }
            Simd::SetBits { size, d, value } | Simd::ClearBits { size, d, value } => {
                let old = self.vector(d);
                let v = if matches!(simd, Simd::SetBits { .. }) {
                    let bits = self.b.vector(value);
                    self.or(old, bits)
                } else {
                    let bits = self.b.vector(!value);
                    self.and(old, bits)
                };
                self.result(d, v, Lane::L64, size);
            }
            Simd::One { op, l, d, n } => {
                let v = self.scalar(l, n);
                let v = match op {
                    One::Move => v,
                    One::Abs => self.b.bin_imm(Bin::And, v, top(l) - 1),
                    One::Neg => self.b.bin_imm(Bin::Xor, v, top(l)),
                    One::Sqrt => self.b.un(Un::FSqrt, v),
                    One::Round(how) => self.round(l, how, v),
                };
                self.set_vector(d, v);
            }
            Simd::Two { op, l, d, n, m } => {
                let join = match op {
                    Two::Max => Some((true, false)),
                    Two::Min => Some((false, false)),
                    Two::MaxNumber => Some((true, true)),
                    Two::MinNumber => Some((false, true)),
                    _ => None,
                };
                if let Some((max, number)) = join {
                    let (a, b) = (self.vector(n), self.vector(m));
                    let v = self.larger(l, max, number, a, b);
                    return self.result(d, v, l, Size::One);
                }
                let (a, b) = (self.scalar(l, n), self.scalar(l, m));
                let v = match op {
                    Two::Div => self.b.bin(Bin::FDiv, a, b),
                    Two::Add => self.b.bin(Bin::FAdd, a, b),
                    Two::Sub => self.b.bin(Bin::FSub, a, b),
                    _ => self.b.bin(Bin::FMul, a, b),
                };
                let v = if op == Two::NegMul { self.b.bin_imm(Bin::Xor, v, top(l)) } else { v };
                self.set_vector(d, v);
            }
            Simd::Three { l, factor, sum, d, n, m, a } => {
                let [mut x, y, mut z] = [n, m, a].map(|r| self.scalar(l, r));
                if factor {
                    x = self.b.bin_imm(Bin::Xor, x, top(l));
                }
                if sum {
                    z = self.b.bin_imm(Bin::Xor, z, top(l));
                }
                let v = self.b.fma(false, x, y, z);
                self.set_vector(d, v);
            }
            Simd::Convert { from, to, d, n } => {
                let v = self.scalar(from, n);
                let v = self.convert(from, to, v);
                self.set_vector(d, v);
            }
            Simd::WidenFloat { to, high, d, n } => {
                let from = Lane::ALL[to as usize - 1];
                let (v, count) = (self.vector(n), to.count() as u8);
                let mut all = self.b.vector(0);
                for i in 0..count {
                    let x = self.b.extract(from, i + if high { count } else { 0 }, v);
                    let x = self.convert(from, to, x);
                    all = self.b.insert(to, i, all, x);
                }
                self.set_vector(d, all);
            }
            Simd::NarrowFloat { from, high, d, n } => {
                let to = Lane::ALL[from as usize - 1];
                let (v, count) = (self.vector(n), from.count() as u8);
                let mut all = if high { self.vector(d) } else { self.b.vector(0) };
                for i in 0..count {
                    let x = self.b.extract(from, i, v);
                    let x = self.convert(from, to, x);
                    all = self.b.insert(to, i + if high { count } else { 0 }, all, x);
                }
                self.set_vector(d, all);
            }
            Simd::Compare { l, n, m } => {
                let by = self.compared_numbers(l, n, m);
                self.flags = Flags::By(by);
            }
            Simd::CompareIf { l, cond, n, m, flags } => {
                let held = self.cond(cond);
                let by = self.compared_numbers(l, n, Against::Reg(m));
                self.flags = if cond < 14 { Flags::If(held, by, flags) } else { Flags::By(by) };
            }
            Simd::Select { l, cond, d, n, m } => {
                let c = self.cond(cond);
                let (a, b) = (self.scalar(l, n), self.scalar(l, m));
                let v = self.b.select(c, a, b);
                self.set_vector(d, v);
            }
            Simd::ToInt { l, wide, signed, round, bits, r, n } => {
                let v = self.scalar(l, n);
                let v = self.float_to_int(l, wide, signed, (round, bits), v);
                self.set(r, v);
            }
            Simd::FromInt { l, wide, signed, bits, d, r } => {
                let v = self.get(r, wide);
                let v = self.int_to_float(l, signed, bits, v);
                self.set_vector(d, v);
            }
            Simd::Lanes { load, l, size, count, repeat, t, at } => {
                self.structures(load, l, size, (count, repeat), t, at);
            }
            Simd::Lane { load, l, i, count, t, at } => {
                let (base, after) = self.structure_address(at);
                let bytes = l.bits() as u8 / 8;
                let place = |i: u8| ((t + i) % 32, i32::from(i) * i32::from(bytes));
                if load {
                    let all: Vec<_> = (0..count)
                        .map(|n| (place(n).0, self.b.load(access(bytes), l.ty(), base, place(n).1)))
                        .collect();
                    for (r, x) in all {
                        let old = self.vector(r);
                        let v = self.b.insert(l, i, old, x);
                        self.set_vector(r, v);
                    }
                } else {
                    for (r, offset) in (0..count).map(place) {
                        let v = self.vector(r);
                        let v = self.b.extract(l, i, v);
                        self.b.store(access(bytes), base, offset, v);
                    }
                }
                self.move_base(after);
            }
            Simd::Repeat { l, size, count, t, at } => {
                let (base, after) = self.structure_address(at);
                let bytes = l.bits() as u8 / 8;
                let all: Vec<_> = (0..count)
                    .map(|i| self.b.load(access(bytes), l.ty(), base, i32::from(i) * i32::from(bytes)))
                    .collect();
                for (i, x) in all.into_iter().enumerate() {
                    let v = self.b.splat(l, x);
                    self.result((t + i as u8) % 32, v, l, size);
                }
                self.move_base(after);
            }
        }
    }

    // Memory.

    /// The base of a structure, and what becomes of its register.
    fn structure_address(&mut self, at: Address) -> (Value, Option<(R, Value)>) {
        // An index is what to add afterwards.
        if let Address::Index(n, x) = at {
            let (sum, _, _) = self.address(at);
            debug_assert_eq!(x.shift, 0);
            return (self.get(n, true), Some((n, sum)));
        }
        let (base, _, after) = self.address(at);
        (base, after)
    }

    fn move_base(&mut self, after: Option<(R, Value)>) {
        if let Some((n, v)) = after {
            self.set(n, v);
        }
    }

    fn structures(&mut self, load: bool, l: Lane, size: Size, (count, repeat): (u8, u8), t: u8, at: Address) {
        let (base, after) = self.structure_address(at);
        let (bytes, kind) = if size == Size::Full { (16, Type::V128) } else { (8, Type::I64) };
        // The lanes of a register, and those of a vector here.
        let (n, all) = (usize::from(bytes) / self::size(l), l.count() as usize);
        let r = |i: usize| (t + i as u8) % 32;
        let offset = |i: usize| i as i32 * i32::from(bytes);
        let (count, total) = (usize::from(count), usize::from(count * repeat));
        if load {
            let memory: Vec<_> = (0..total)
                .map(|i| {
                    let v = self.b.load(access(bytes), kind, base, offset(i));
                    if size == Size::Full { v } else { self.b.cast(Cast::ZExt, Type::V128, v) }
                })
                .collect();
            for i in 0..total {
                // Each `count`-th lane of what memory has.
                let v = if count == 1 {
                    memory[i]
                } else {
                    self.gather(l, &memory, |lane| (lane < n).then(|| ((lane * count + i) / n, (lane * count + i) % n)))
                };
                self.set_vector(r(i), v);
            }
        } else {
            let regs: Vec<_> = (0..total).map(|i| self.vector(r(i))).collect();
            for i in 0..total {
                let v = if count == 1 {
                    regs[i]
                } else {
                    let from = |lane: usize| ((i * n + lane) % count, (i * n + lane) / count);
                    self.gather(l, &regs, |lane| (lane < n).then(|| from(lane)))
                };
                let v = if size == Size::Full { v } else { self.b.cast(Cast::Trunc, Type::I64, v) };
                self.b.store(access(bytes), base, offset(i), v);
            }
        }
        debug_assert!(n <= all);
        self.move_base(after);
    }

    /// A vector whose lanes come from any of these: each from a vector and its lane.
    fn gather(&mut self, l: Lane, from: &[Value], of: impl Fn(usize) -> Option<(usize, usize)>) -> Value {
        let all = l.count() as usize;
        let mut sum: Option<Value> = None;
        for (i, two) in from.chunks(2).enumerate() {
            let lane = |lane| match of(lane) {
                Some((v, at)) if v / 2 == i => v % 2 * all + at,
                _ => NONE,
            };
            if (0..all).all(|i| lane(i) == NONE) {
                continue;
            }
            let v = self.pick_lanes(l, two[0], *two.last().unwrap(), lane);
            sum = Some(sum.map_or(v, |sum| self.or(sum, v)));
        }
        sum.unwrap()
    }

    // Integers in lanes.

    /// Sets a register to the lower half of each wide lane, in its own upper half or alone in the lower one.
    fn lower_halves(&mut self, l: Lane, v: Value, over: Option<u8>, d: u8) {
        let n = l.count() as usize / 2;
        let v = match over {
            None => self.pick_lanes(l, v, v, |i| if i < n { i * 2 } else { NONE }),
            Some(old) => {
                let old = self.vector(old);
                self.pick_lanes(l, old, v, |i| if i < n { i } else { 2 * n + (i - n) * 2 })
            }
        };
        self.set_vector(d, v);
    }

    /// Lanes of one half, each twice as wide.
    fn widen(&mut self, l: Lane, v: Value, signed: bool, high: bool) -> Value {
        let v = if high { self.pick_lanes(Lane::L64, v, v, |i| if i == 0 { 1 } else { NONE }) } else { v };
        self.b.vun(if signed { VUn::WidenS } else { VUn::WidenU }, l, v)
    }

    /// The lanes with even or odd numbers of two vectors of this size.
    fn every_second(&mut self, l: Lane, size: Size, a: Value, b: Value, odd: usize) -> Value {
        let all = l.count() as usize;
        let n = if size == Size::Half { all / 2 } else { all };
        self.pick_lanes(l, a, b, |i| match i * 2 + odd {
            _ if i >= n => NONE,
            from if from < n => from,
            from => from - n + all,
        })
    }

    /// Lanes shifted right by up to their whole width.
    fn right(&mut self, l: Lane, v: Value, signed: bool, round: bool, by: u32) -> Value {
        let (how, bits) = (if signed { VShift::ShrS } else { VShift::ShrU }, l.bits());
        if by == 0 {
            return v;
        }
        let shifted = match (by == bits, signed) {
            (false, _) => self.b.vshift(how, l, v, by as u8),
            (_, true) => self.negative(l, v),
            _ => self.b.vector(0),
        };
        if !round {
            return shifted;
        }
        // The highest bit that is dropped. Adding half before the shift would need one more bit.
        let v = self.b.vshift(VShift::Shl, l, v, (bits - by) as u8);
        let half = self.b.vshift(VShift::ShrU, l, v, bits as u8 - 1);
        self.lanes(VBin::Add, l, shifted, half)
    }

    /// Wide lanes with the closest number that fits into lanes `l`.
    fn fit(&mut self, l: Lane, v: Value, source: bool, signed: bool) -> Value {
        let w = wider(l);
        let most = self.all(w, if signed { top(l) - 1 } else { ones(l) });
        let least = self.all(w, if signed { top(l).wrapping_neg() & ones(w) } else { 0 });
        if w == Lane::L64 {
            let over = self.greater(w, source, v, most);
            let v = self.choose(over, most, v);
            if !source {
                return v;
            }
            let under = self.greater(w, true, least, v);
            return self.choose(under, least, v);
        }
        if !source {
            return self.lanes(VBin::MinU, w, v, most);
        }
        let v = self.lanes(VBin::MinS, w, v, most);
        self.lanes(VBin::MaxS, w, v, least)
    }

    fn product(&mut self, l: Lane, a: Value, b: Value) -> Value {
        if l != Lane::L8 {
            return self.lanes(VBin::Mul, l, a, b);
        }
        // Bytes with even and odd numbers on their own.
        let w = Lane::L16;
        let even = self.lanes(VBin::Mul, w, a, b);
        let [a, b] = [a, b].map(|v| self.b.vshift(VShift::ShrU, w, v, 8));
        let odd = self.lanes(VBin::Mul, w, a, b);
        let odd = self.b.vshift(VShift::Shl, w, odd, 8);
        let low = self.all(w, 0xff);
        let even = self.and(even, low);
        self.or(even, odd)
    }

    /// Sums or differences, or the closest number that fits.
    fn full(&mut self, l: Lane, signed: bool, sub: bool, a: Value, b: Value) -> Value {
        let v = self.lanes(if sub { VBin::Sub } else { VBin::Add }, l, a, b);
        if !signed {
            // All bits are set where there was a carry, and none where there was a borrow.
            return if sub {
                let fits = self.greater(l, false, b, a);
                let fits = self.not(fits);
                self.and(v, fits)
            } else {
                let carry = self.greater(l, false, a, v);
                self.or(v, carry)
            };
        }
        // It does not fit if the sign is not the expected one.
        let (signs, changed) = (self.xor(a, b), self.xor(a, v));
        let signs = if sub { signs } else { self.not(signs) };
        let wrong = self.and(signs, changed);
        let wrong = self.negative(l, wrong);
        let (sign, most) = (self.negative(l, a), self.all(l, top(l) - 1));
        let end = self.xor(sign, most);
        self.choose(wrong, end, v)
    }

    fn apart(&mut self, l: Lane, signed: bool, a: Value, b: Value) -> Value {
        let [max, min] = if signed { [VBin::MaxS, VBin::MinS] } else { [VBin::MaxU, VBin::MinU] };
        let (max, min) = (self.lanes(max, l, a, b), self.lanes(min, l, a, b));
        self.lanes(VBin::Sub, l, max, min)
    }

    /// Each lane shifted to the left by the lowest byte of the lane in `by`, or to the right if that is negative.
    fn shifted(&mut self, l: Lane, signed: bool, v: Value, by: Value) -> Value {
        if !signed {
            return self.shifted_unsigned(l, v, by);
        }
        // Negative numbers that go to the right turn all their bits before and after, so that zeros come in as ones.
        let zero = self.b.vector(0);
        let right = self.rightward(l, by);
        let turn = self.lanes(VBin::GtS, l, zero, v);
        let turn = self.and(turn, right);
        let v = self.xor(v, turn);
        let v = self.shifted_unsigned(l, v, by);
        self.xor(v, turn)
    }

    /// Lanes whose lowest byte is negative, as a mask.
    fn rightward(&mut self, l: Lane, by: Value) -> Value {
        let by = if l == Lane::L8 { by } else { self.b.vshift(VShift::Shl, l, by, l.bits() as u8 - 8) };
        let zero = self.b.vector(0);
        self.lanes(VBin::GtS, l, zero, by)
    }

    fn shifted_unsigned(&mut self, l: Lane, v: Value, by: Value) -> Value {
        match l {
            Lane::L8 => {
                // Products with powers of two have the byte shifted to the left in their lower half, and shifted to the right in
                // their upper one. From -8 to 7 there is a power for each, and the others give zero as they should.
                let eight = self.all(l, 8);
                let index = self.lanes(VBin::Add, l, by, eight);
                let powers = self.b.vector(u128::from_le_bytes(std::array::from_fn(|i| 1 << (i % 8))));
                let factor = self.b.lookup(powers, index);
                let low = self.all(Lane::L16, 0xff);
                let [even, odd] = [false, true].map(|odd| {
                    let [a, b] = [v, factor].map(|x| match odd {
                        false => self.and(x, low),
                        true => self.b.vshift(VShift::ShrU, Lane::L16, x, 8),
                    });
                    self.lanes(VBin::Mul, Lane::L16, a, b)
                });
                let [lower, upper] = [0, 1].map(|half| self.pick(even, odd, |i| i / 2 * 2 + i % 2 * 16 + half));
                let right = self.rightward(l, by);
                self.choose(right, upper, lower)
            }
            Lane::L16 => {
                // Every other lane as below, in lanes twice as wide. The other half is cleared before, so that nothing of it comes
                // in, and after, because the lane spills into it.
                let twice = Lane::L32;
                let (zero, byte) = (self.b.vector(0), self.all(twice, 0xff));
                let back = self.lanes(VBin::Sub, l, zero, by);
                let [even, odd] = [false, true].map(|odd| {
                    let part = self.all(twice, if odd { 0xffff_0000 } else { 0xffff });
                    let [left, right] = [by, back].map(|x| {
                        let x = if odd { self.b.vshift(VShift::ShrU, twice, x, 16) } else { x };
                        self.and(x, byte)
                    });
                    let alone = self.and(v, part);
                    let left = self.lanes(VBin::Shl, twice, alone, left);
                    let right = self.lanes(VBin::ShrU, twice, alone, right);
                    let both = self.or(left, right);
                    self.and(both, part)
                });
                self.or(even, odd)
            }
            _ => {
                // Of a number and its opposite, one is the shift, and the other is too large for a lane or also zero.
                let (zero, byte) = (self.b.vector(0), self.all(l, 0xff));
                let back = self.lanes(VBin::Sub, l, zero, by);
                let [left, right] = [by, back].map(|x| self.and(x, byte));
                let left = self.lanes(VBin::Shl, l, v, left);
                let right = self.lanes(VBin::ShrU, l, v, right);
                self.or(left, right)
            }
        }
    }

    fn same(&mut self, op: Same, l: Lane, a: Value, b: Value, d: u8) -> Value {
        let half = |signed: bool| if signed { VShift::ShrS } else { VShift::ShrU };
        match op {
            Same::HalfAdd(signed) => {
                let (both, one) = (self.and(a, b), self.xor(a, b));
                let one = self.b.vshift(half(signed), l, one, 1);
                self.lanes(VBin::Add, l, both, one)
            }
            Same::HalfRound(signed) => {
                let (any, one) = (self.or(a, b), self.xor(a, b));
                let one = self.b.vshift(half(signed), l, one, 1);
                self.lanes(VBin::Sub, l, any, one)
            }
            Same::HalfSub(signed) => {
                let (one, not) = (self.xor(a, b), self.not(a));
                let one = self.b.vshift(half(signed), l, one, 1);
                let borrow = self.and(not, b);
                self.lanes(VBin::Sub, l, one, borrow)
            }
            Same::AddFull(signed) => self.full(l, signed, false, a, b),
            Same::SubFull(signed) => self.full(l, signed, true, a, b),
            Same::Greater(signed) => self.greater(l, signed, a, b),
            Same::NotLess(signed) => {
                let less = self.greater(l, signed, b, a);
                self.not(less)
            }
            Same::Shift(signed) => self.shifted(l, signed, a, b),
            Same::Max(true) => self.lanes(VBin::MaxS, l, a, b),
            Same::Max(false) => self.lanes(VBin::MaxU, l, a, b),
            Same::Min(true) => self.lanes(VBin::MinS, l, a, b),
            Same::Min(false) => self.lanes(VBin::MinU, l, a, b),
            Same::Apart(signed) => self.apart(l, signed, a, b),
            Same::AddApart(signed) => {
                let (v, old) = (self.apart(l, signed, a, b), self.vector(d));
                self.lanes(VBin::Add, l, old, v)
            }
            Same::Add => self.lanes(VBin::Add, l, a, b),
            Same::Sub => self.lanes(VBin::Sub, l, a, b),
            Same::Common => {
                let (v, zero) = (self.and(a, b), self.b.vector(0));
                let none = self.lanes(VBin::Eq, l, v, zero);
                self.not(none)
            }
            Same::Equal => self.lanes(VBin::Eq, l, a, b),
            Same::Mul => self.product(l, a, b),
            Same::MulAdd | Same::MulSub => {
                let (v, old) = (self.product(l, a, b), self.vector(d));
                self.lanes(if op == Same::MulSub { VBin::Sub } else { VBin::Add }, l, old, v)
            }
            Same::And => self.and(a, b),
            Same::AndNot => {
                let b = self.not(b);
                self.and(a, b)
            }
            Same::Or => {
                if a == b {
                    return a;
                }
                self.or(a, b)
            }
            Same::OrNot => {
                let b = self.not(b);
                self.or(a, b)
            }
            Same::Xor => self.xor(a, b),
            Same::Choose => {
                let mask = self.vector(d);
                self.choose(mask, a, b)
            }
            Same::InsertTrue => {
                let old = self.vector(d);
                self.choose(b, a, old)
            }
            Same::InsertFalse => {
                let old = self.vector(d);
                self.choose(b, old, a)
            }
            Same::FAdd => self.lanes(VBin::FAdd, l, a, b),
            Same::FSub => self.lanes(VBin::FSub, l, a, b),
            Same::FMul => self.lanes(VBin::FMul, l, a, b),
            Same::FDiv => self.lanes(VBin::FDiv, l, a, b),
            Same::FMulX => {
                let v = self.lanes(VBin::FMul, l, a, b);
                let (sign, two) = (self.all(l, top(l)), self.all(l, number(l, 2.0)));
                let signs = self.xor(a, b);
                let sign = self.and(signs, sign);
                let two = self.or(two, sign);
                self.unless_invalid(l, v, two, a, b)
            }
            Same::FMax => self.larger(l, true, false, a, b),
            Same::FMin => self.larger(l, false, false, a, b),
            Same::FMaxNumber => self.larger(l, true, true, a, b),
            Same::FMinNumber => self.larger(l, false, true, a, b),
            Same::FApart => {
                let v = self.lanes(VBin::FSub, l, a, b);
                self.absolute(l, v)
            }
            Same::FEqual => self.lanes(VBin::FEq, l, a, b),
            Same::FNotLess => self.lanes(VBin::FLe, l, b, a),
            Same::FGreater => self.lanes(VBin::FLt, l, b, a),
            Same::FNotLessAbs | Same::FGreaterAbs => {
                let [a, b] = [a, b].map(|v| self.absolute(l, v));
                self.lanes(if op == Same::FGreaterAbs { VBin::FLt } else { VBin::FLe }, l, b, a)
            }
            Same::FMulAdd | Same::FMulSub => {
                let old = self.vector(d);
                let a = if op == Same::FMulSub { self.opposite(l, a) } else { a };
                self.b.vfma(l, false, a, b, old)
            }
            Same::ReciprocalStep => {
                let (a, two) = (self.opposite(l, a), self.all(l, number(l, 2.0)));
                let v = self.b.vfma(l, false, a, b, two);
                self.unless_invalid(l, v, two, a, b)
            }
            Same::RootStep => {
                let a = self.opposite(l, a);
                let [three, half, middle] = [3.0, 0.5, 1.5].map(|x| self.all(l, number(l, x)));
                let v = self.b.vfma(l, false, a, b, three);
                let v = self.lanes(VBin::FMul, l, v, half);
                // The sum may be too large where half of it is not. The first factor can be halved then, because it is not tiny.
                // Not so if the other one is infinite.
                let end = self.all(l, number(l, f64::INFINITY));
                let [size, factor] = [v, b].map(|v| self.absolute(l, v));
                let infinite = self.lanes(VBin::FEq, l, size, end);
                let finite = self.lanes(VBin::FLt, l, factor, end);
                let infinite = self.and(infinite, finite);
                let other = self.lanes(VBin::FMul, l, a, half);
                let other = self.b.vfma(l, false, other, b, middle);
                let v = self.choose(infinite, other, v);
                self.unless_invalid(l, v, middle, a, b)
            }
        }
    }

    // Floating point in lanes.

    fn absolute(&mut self, l: Lane, v: Value) -> Value {
        let mask = self.all(l, top(l) - 1);
        self.and(v, mask)
    }

    fn opposite(&mut self, l: Lane, v: Value) -> Value {
        let mask = self.all(l, top(l));
        self.xor(v, mask)
    }

    /// `v`, but `other` where that is NaN although the operands are not.
    fn unless_invalid(&mut self, l: Lane, v: Value, other: Value, a: Value, b: Value) -> Value {
        let (new, old) = (self.lanes(VBin::FUn, l, v, v), self.lanes(VBin::FUn, l, a, b));
        let old = self.not(old);
        let invalid = self.and(new, old);
        self.choose(invalid, other, v)
    }

    /// The larger or the smaller number. If one is NaN, that is the result, or the other one if `number` and it is quiet.
    fn larger(&mut self, l: Lane, max: bool, number: bool, a: Value, b: Value) -> Value {
        let op = if max { VBin::FMax } else { VBin::FMin };
        // The two only differ for zeros with different signs, and for NaNs.
        let (one, two) = (self.lanes(op, l, a, b), self.lanes(op, l, b, a));
        let v = if max { self.and(one, two) } else { self.or(one, two) };
        let unordered = self.lanes(VBin::FUn, l, a, b);
        let mut nan = self.lanes(VBin::FAdd, l, a, b);
        if number {
            for (a, b) in [(a, b), (b, a)] {
                // `a` is quiet and `b` is no NaN.
                let number = self.lanes(VBin::FEq, l, b, b);
                let quiet = self.b.vshift(VShift::Shl, l, a, if l == Lane::L64 { 12 } else { 9 });
                let quiet = self.negative(l, quiet);
                let missing = self.and(number, quiet);
                nan = self.choose(missing, b, nan);
            }
        }
        self.choose(unordered, nan, v)
    }

    fn join(&mut self, op: Join, l: Lane, a: Value, b: Value) -> Value {
        match op {
            Join::Add | Join::AddLong(_) => self.lanes(VBin::Add, l, a, b),
            Join::Max(true) => self.lanes(VBin::MaxS, l, a, b),
            Join::Max(false) => self.lanes(VBin::MaxU, l, a, b),
            Join::Min(true) => self.lanes(VBin::MinS, l, a, b),
            Join::Min(false) => self.lanes(VBin::MinU, l, a, b),
            Join::FAdd => self.lanes(VBin::FAdd, l, a, b),
            Join::FMax => self.larger(l, true, false, a, b),
            Join::FMin => self.larger(l, false, false, a, b),
            Join::FMaxNumber => self.larger(l, true, true, a, b),
            Join::FMinNumber => self.larger(l, false, true, a, b),
        }
    }

    /// Joins neighbors until one lane is left.
    fn across(&mut self, op: Join, l: Lane, size: Size, d: u8, n: u8) {
        let (mut v, mut l) = (self.vector(n), l);
        let mut left = l.count() as usize >> usize::from(size == Size::Half);
        if let Join::AddLong(signed) = op {
            v = self.pair_sums(l, signed, v);
            (l, left) = (wider(l), left / 2);
        }
        while left > 1 {
            left /= 2;
            let [even, odd] = [0, 1].map(|odd| self.pick_lanes(l, v, v, |i| if i < left { i * 2 + odd } else { NONE }));
            v = self.join(op, l, even, odd);
        }
        self.result(d, v, l, Size::One);
    }

    /// Sums of neighbors in lanes twice as wide.
    fn pair_sums(&mut self, l: Lane, signed: bool, v: Value) -> Value {
        let (w, bits) = (wider(l), l.bits() as u8);
        let how = if signed { VShift::ShrS } else { VShift::ShrU };
        let even = self.b.vshift(VShift::Shl, w, v, bits);
        let (even, odd) = (self.b.vshift(how, w, even, bits), self.b.vshift(how, w, v, bits));
        self.lanes(VBin::Add, w, even, odd)
    }

    /// A table with a result for each half of a byte, looked up for the lower halves and for the upper ones.
    fn halves(&mut self, tables: [[u8; 16]; 2], v: Value) -> [Value; 2] {
        let low = self.all(Lane::L8, 15);
        let upper = self.b.vshift(VShift::ShrU, Lane::L8, v, 4);
        let halves = [self.and(v, low), upper];
        std::array::from_fn(|i| {
            let table = self.b.vector(u128::from_le_bytes(tables[i]));
            self.b.lookup(table, halves[i])
        })
    }

    fn reversed_bits(&mut self, v: Value) -> Value {
        let table = |up: u32| std::array::from_fn(|i| ((i as u8).reverse_bits() >> 4) << up);
        let [low, high] = self.halves([table(4), table(0)], v);
        self.or(low, high)
    }

    /// The bits or the bytes of a general-purpose register in the opposite order.
    pub fn reversed(&mut self, op: Unary, x: Value) -> Value {
        let kind = self.b.ty(x);
        let bytes = kind.bits() as usize / 8;
        let v = self.b.cast(Cast::ZExt, Type::V128, x);
        let v = if op == Unary::Bits { self.reversed_bits(v) } else { v };
        let group = if let Unary::Bytes(n) = op { n.into() } else { bytes };
        let v = self.pick(v, v, |i| if i < bytes { i ^ (group - 1) } else { NONE });
        self.b.cast(Cast::Trunc, kind, v)
    }

    fn leading_zeros(&mut self, l: Lane, v: Value) -> Value {
        let table = std::array::from_fn(|i| (i as u8).leading_zeros() as u8 - 4);
        let [low, high] = self.halves([table, table], v);
        // In each half of a lane, twice as large every time.
        let upper = self.b.vshift(VShift::ShrU, Lane::L8, v, 4);
        let zero = self.b.vector(0);
        let none = self.lanes(VBin::Eq, Lane::L8, upper, zero);
        let low = self.and(low, none);
        let mut count = self.lanes(VBin::Add, Lane::L8, high, low);
        let mut at = Lane::L8;
        while at < l {
            let (w, bits) = (wider(at), at.bits() as u8);
            let mask = self.all(w, ones(at));
            let (low, high) = (self.and(count, mask), self.b.vshift(VShift::ShrU, w, count, bits));
            let upper = self.b.vshift(VShift::ShrU, w, v, bits);
            let none = self.lanes(VBin::Eq, w, upper, zero);
            let low = self.and(low, none);
            count = self.lanes(VBin::Add, w, high, low);
            at = w;
        }
        count
    }

    fn misc(&mut self, op: Misc, l: Lane, size: Size, d: u8, n: u8) -> Value {
        let v = self.vector(n);
        let zero = self.b.vector(0);
        match op {
            Misc::Reverse(group) => {
                let lanes = (group.bits() / l.bits()) as usize;
                self.pick_lanes(l, v, v, |i| i ^ (lanes - 1))
            }
            Misc::PairSum(signed) => self.pair_sums(l, signed, v),
            Misc::AddPairSum(signed) => {
                let (v, old) = (self.pair_sums(l, signed, v), self.vector(d));
                self.lanes(VBin::Add, wider(l), old, v)
            }
            Misc::LeadingZeros => self.leading_zeros(l, v),
            Misc::LeadingSigns => {
                let above = self.b.vshift(VShift::ShrS, l, v, 1);
                let v = self.xor(v, above);
                let (v, one) = (self.leading_zeros(l, v), self.all(l, 1));
                self.lanes(VBin::Sub, l, v, one)
            }
            Misc::CountBits => {
                let table = std::array::from_fn(|i| i.count_ones() as u8);
                let [low, high] = self.halves([table, table], v);
                self.lanes(VBin::Add, l, low, high)
            }
            Misc::Not => self.not(v),
            Misc::ReverseBits => self.reversed_bits(v),
            Misc::Greater => self.lanes(VBin::GtS, l, v, zero),
            Misc::NotLess => {
                let less = self.lanes(VBin::GtS, l, zero, v);
                self.not(less)
            }
            Misc::Equal => self.lanes(VBin::Eq, l, v, zero),
            Misc::NotGreater => {
                let greater = self.lanes(VBin::GtS, l, v, zero);
                self.not(greater)
            }
            Misc::Less => self.lanes(VBin::GtS, l, zero, v),
            Misc::Abs if l != Lane::L64 => self.b.vun(VUn::Abs, l, v),
            Misc::Abs => {
                let sign = self.negative(l, v);
                let v = self.xor(v, sign);
                self.lanes(VBin::Sub, l, v, sign)
            }
            Misc::Neg => self.lanes(VBin::Sub, l, zero, v),
            Misc::FGreater => self.lanes(VBin::FLt, l, zero, v),
            Misc::FNotLess => self.lanes(VBin::FLe, l, zero, v),
            Misc::FEqual => self.lanes(VBin::FEq, l, v, zero),
            Misc::FNotGreater => self.lanes(VBin::FLe, l, v, zero),
            Misc::FLess => self.lanes(VBin::FLt, l, v, zero),
            Misc::FAbs => self.absolute(l, v),
            Misc::FNeg => self.opposite(l, v),
            Misc::FSqrt => self.b.vun(VUn::FSqrt, l, v),
            Misc::FRound(how) => self.round_lanes(l, how, v),
            Misc::ToInt(how, signed, bits) => {
                if l == Lane::L64 || size == Size::One {
                    return self.each(l, size, v, |s, x| s.float_to_int(l, l == Lane::L64, signed, (how, bits), x));
                }
                let mut v = v;
                if bits > 0 {
                    let by = self.all(l, number(l, 2f64.powi(bits.into())));
                    v = self.lanes(VBin::FMul, l, v, by);
                }
                if how != Round::Zero {
                    v = self.round_lanes(l, how, v);
                }
                if signed {
                    return self.b.vun(VUn::FToS, l, v);
                }
                // From 2^31 on, without that. The conversion ends at the largest number with a sign, here and there.
                let half = self.all(l, number(l, 2f64.powi(31)));
                let large = self.lanes(VBin::FLe, l, half, v);
                let rest = self.lanes(VBin::FSub, l, v, half);
                let (small, rest) = (self.b.vun(VUn::FToS, l, v), self.b.vun(VUn::FToS, l, rest));
                let small = self.lanes(VBin::MaxS, l, small, zero);
                let top = self.all(l, top(l));
                let rest = self.xor(rest, top);
                self.choose(large, rest, small)
            }
            Misc::FromInt(signed, bits) => {
                if l == Lane::L64 || size == Size::One {
                    return self.each(l, size, v, |s, x| s.int_to_float(l, signed, bits, x));
                }
                let mut v = if signed {
                    self.b.vun(VUn::SToF, l, v)
                } else {
                    // Both halves are exact, so that only their sum is rounded.
                    let low = self.all(l, 0xffff);
                    let (low, high) = (self.and(v, low), self.b.vshift(VShift::ShrU, l, v, 16));
                    let [low, high] = [low, high].map(|v| self.b.vun(VUn::SToF, l, v));
                    let by = self.all(l, number(l, 65536.0));
                    let high = self.lanes(VBin::FMul, l, high, by);
                    self.lanes(VBin::FAdd, l, high, low)
                };
                if bits > 0 {
                    let by = self.all(l, number(l, 2f64.powi(-i32::from(bits))));
                    v = self.lanes(VBin::FMul, l, v, by);
                }
                v
            }
            Misc::Reciprocal | Misc::Root => self.each(l, size, v, |s, x| {
                let how = u64::from(l == Lane::L64) | u64::from(op == Misc::Root) << 1;
                let (how, x) = (s.b.iconst(Type::I64, how), s.long(x));
                let v = s.b.compute(ESTIMATE, &[how, x]);
                s.short(l, v)
            }),
        }
    }

    /// One number after the other, for what has no operation on lanes.
    fn each(&mut self, l: Lane, size: Size, v: Value, f: impl Fn(&mut Self, Value) -> Value) -> Value {
        let count = match size {
            Size::Full => l.count(),
            Size::Half => l.count() / 2,
            Size::One => 1,
        };
        let first = self.b.extract(l, 0, v);
        let first = f(self, first);
        let mut all = self.b.cast(Cast::ZExt, Type::V128, first);
        for i in 1..count as u8 {
            let x = self.b.extract(l, i, v);
            let x = f(self, x);
            all = self.b.insert(l, i, all, x);
        }
        all
    }

    /// What a helper has returned, as the value of a lane.
    fn short(&mut self, l: Lane, v: Value) -> Value {
        if l == Lane::L64 { v } else { self.b.cast(Cast::Trunc, Type::I32, v) }
    }

    fn round_lanes(&mut self, l: Lane, how: Round, v: Value) -> Value {
        let op = match how {
            Round::Nearest => VUn::FNearest,
            Round::Up => VUn::FCeil,
            Round::Down => VUn::FFloor,
            Round::Zero | Round::Away => VUn::FTrunc,
        };
        let r = self.b.vun(op, l, v);
        if how != Round::Away {
            return r;
        }
        // One more if at least half is missing.
        let rest = self.lanes(VBin::FSub, l, v, r);
        let (rest, half) = (self.absolute(l, rest), self.all(l, number(l, 0.5)));
        let more = self.lanes(VBin::FLe, l, half, rest);
        let (one, sign) = (self.all(l, number(l, 1.0)), self.all(l, top(l)));
        let sign = self.and(v, sign);
        let one = self.or(one, sign);
        let next = self.lanes(VBin::FAdd, l, r, one);
        self.choose(more, next, r)
    }

    fn table(&mut self, size: Size, count: u8, keep: bool, (d, n, m): (u8, u8, u8)) {
        let index = self.vector(m);
        let mut all: Option<Value> = None;
        for i in 0..count {
            let table = self.vector((n + i) % 32);
            let index = if i == 0 {
                index
            } else {
                let before = self.all(Lane::L8, u64::from(i) * 16);
                self.lanes(VBin::Sub, Lane::L8, index, before)
            };
            let v = self.b.lookup(table, index);
            all = Some(all.map_or(v, |all| self.or(all, v)));
        }
        let mut v = all.unwrap();
        if keep {
            let last = self.all(Lane::L8, u64::from(count) * 16 - 1);
            let (outside, old) = (self.greater(Lane::L8, false, index, last), self.vector(d));
            let old = self.and(old, outside);
            v = self.or(v, old);
        }
        self.result(d, v, Lane::L8, size);
    }

    // Single numbers.

    fn compared_numbers(&mut self, l: Lane, n: u8, m: Against) -> Compared {
        let a = self.scalar(l, n);
        let b = match m {
            Against::Zero => self.b.iconst(l.ty(), 0),
            Against::Reg(m) => self.scalar(l, m),
        };
        Compared::Float(a, b)
    }

    fn round(&mut self, l: Lane, how: Round, v: Value) -> Value {
        let op = match how {
            Round::Nearest => Un::FNearest,
            Round::Up => Un::FCeil,
            Round::Down => Un::FFloor,
            Round::Zero => Un::FTrunc,
            Round::Away => {
                let v = self.b.cast(Cast::ZExt, Type::V128, v);
                let v = self.round_lanes(l, how, v);
                return self.b.extract(l, 0, v);
            }
        };
        self.b.un(op, v)
    }

    fn convert(&mut self, from: Lane, to: Lane, v: Value) -> Value {
        if from != Lane::L16 && to != Lane::L16 {
            return self.b.cast(Cast::FToF, to.ty(), v);
        }
        let how = self.b.iconst(Type::I64, (from as u64 - 1) << 2 | (to as u64 - 1));
        let v = self.long(v);
        let v = self.b.compute(CONVERT, &[how, v]);
        self.short(to, v)
    }

    /// The closest integer to a number times `2^bits`, or 0 for NaN.
    fn float_to_int(&mut self, l: Lane, wide: bool, signed: bool, (how, bits): (Round, u8), mut v: Value) -> Value {
        let b = &mut self.b;
        if bits > 0 {
            v = b.bin_imm(Bin::FMul, v, number(l, 2f64.powi(bits.into())));
        }
        if how != Round::Zero {
            v = self.round(l, how, v);
        }
        let b = &mut self.b;
        if signed {
            return b.cast(Cast::FToS, if wide { Type::I64 } else { Type::I32 }, v);
        }
        let small = b.cast(Cast::FToS, Type::I64, v);
        let zero = b.iconst(Type::I64, 0);
        let below = b.cmp(Cmp::SLt, small, zero);
        let small = b.select(below, zero, small);
        if !wide {
            let most = b.iconst(Type::I64, u32::MAX.into());
            let above = b.cmp(Cmp::SLt, most, small);
            let v = b.select(above, most, small);
            return b.cast(Cast::Trunc, Type::I32, v);
        }
        // From 2^63 on, without that.
        let half = b.iconst(l.ty(), number(l, 2f64.powi(63)));
        let large = b.cmp(Cmp::FLe, half, v);
        let rest = b.bin(Bin::FSub, v, half);
        let rest = b.cast(Cast::FToS, Type::I64, rest);
        let rest = b.bin_imm(Bin::Xor, rest, 1 << 63);
        b.select(large, rest, small)
    }

    /// An integer divided by `2^bits`.
    fn int_to_float(&mut self, l: Lane, signed: bool, bits: u8, x: Value) -> Value {
        let b = &mut self.b;
        let v = match (signed, b.ty(x)) {
            (true, _) => b.cast(Cast::SToF, l.ty(), x),
            (_, Type::I32) => {
                let x = b.cast(Cast::ZExt, Type::I64, x);
                b.cast(Cast::SToF, l.ty(), x)
            }
            _ => {
                // Half of a large one. The lowest bit still counts for rounding.
                let (half, odd) = (b.bin_imm(Bin::ShrU, x, 1), b.bin_imm(Bin::And, x, 1));
                let half = b.bin(Bin::Or, half, odd);
                let half = b.cast(Cast::SToF, l.ty(), half);
                let large = b.bin(Bin::FAdd, half, half);
                let small = b.cast(Cast::SToF, l.ty(), x);
                let zero = b.iconst(Type::I64, 0);
                let c = b.cmp(Cmp::SLt, x, zero);
                b.select(c, large, small)
            }
        };
        if bits == 0 { v } else { b.bin_imm(Bin::FMul, v, number(l, 2f64.powi(-i32::from(bits)))) }
    }
}

const _: () = assert!(ZR == 32);
