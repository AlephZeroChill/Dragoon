//! Machine code from this backend against the toy guest's interpreter.

#![cfg(target_arch = "x86_64")]
#![allow(unsafe_code)]

#[path = "../../dragoon-runtime/tests/jit/mod.rs"]
mod jit;

use dragoon_x64::*;
use jit::Linking;

fn programs(tuning: Tuning, seeds: std::ops::Range<u64>) {
    jit::programs(|setup| Box::new(Compiler::new(setup, tuning)), seeds);
}

#[test]
fn quick() {
    programs(Tuning { thorough_registers: false }, 0..200);
}

#[test]
fn thorough() {
    programs(Tuning { thorough_registers: true }, 200..400);
}

#[test]
fn links() {
    for link in [Linking::Table, Linking::Patch, Linking::Calls] {
        jit::links(|setup| Box::new(Compiler::new(setup, Tuning { thorough_registers: false })), link);
    }
}

#[test]
fn calls() {
    for thorough_registers in [false, true] {
        jit::calls(|setup| Box::new(Compiler::new(setup, Tuning { thorough_registers })));
    }
}

#[test]
fn operations() {
    for thorough_registers in [false, true] {
        jit::operations(|setup| Box::new(Compiler::new(setup, Tuning { thorough_registers })));
    }
}

#[test]
fn fma_inexact_product_and_wrap_bias() {
    use dragoon_ir::guest::*;
    use dragoon_ir::ir::*;
    use dragoon_ir::{Builder, Guest};
    use dragoon_runtime::{Backend, Handlers, Layout, Memory, Setup};
    use std::mem::offset_of;

    #[repr(C)]
    struct S {
        pc: u64,
        next: u64,
        cycles: u64,
        deadline: u64,
        memory: *mut u8,
        a: u64,
        b: u64,
        c: u64,
        out: u32,
        base: u32,
    }

    let guest = Guest {
        regs: vec![
            RegDesc { name: "a".into(), ty: Type::I64, offset: offset_of!(S, a) as u32 },
            RegDesc { name: "b".into(), ty: Type::I64, offset: offset_of!(S, b) as u32 },
            RegDesc { name: "c".into(), ty: Type::I64, offset: offset_of!(S, c) as u32 },
            RegDesc { name: "out".into(), ty: Type::I32, offset: offset_of!(S, out) as u32 },
            RegDesc { name: "base".into(), ty: Type::I32, offset: offset_of!(S, base) as u32 },
        ],
        spaces: vec![Space {
            name: "ram".into(),
            addr: Type::I32,
            storage: Storage::Bytes,
            check_mask: 0xffff_0000,
            check_value: 0x0001_0000,
            offset_mask: 0x0000_ffff,
            unaligned: true,
            margin: false,
            guarded: false,
            dirty: None,
            protect: None,
        }],
        ..Default::default()
    };
    let layout = Layout {
        pc: offset_of!(S, pc) as i32,
        next: offset_of!(S, next) as i32,
        cycles: offset_of!(S, cycles) as i32,
        deadline: offset_of!(S, deadline) as i32,
        stop: None,
        bases: vec![offset_of!(S, memory) as i32],
        links: None,
        patch: false,
        calls: None,
        counts: true,
    };
    unsafe extern "C" fn load(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64) -> dragoon_runtime::Loaded {
        dragoon_runtime::Loaded { value: 0, leave: 1 }
    }
    unsafe extern "C" fn store(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64, _: u64) -> u64 {
        1
    }
    let handlers = Handlers { load, store, helpers: vec![] };
    let setup = Setup { guest: guest.clone(), layout: layout.clone(), handlers };
    let mut compiler = Compiler::new(setup, Tuning { thorough_registers: false });
    let mut mem = Memory::new(1 << 20);
    let entry = compiler.entry(&mut mem);

    // 1. Inexact f64 product (1 + 2^-52)^2 = 1 + 2^-51 + 2^-104 plus (2^-24 - 2^-51) lands above f32 midpoint.
    let mut b = Builder::new(&guest, 0);
    let (va, vb, vc) = (b.read(Reg(0)), b.read(Reg(1)), b.read(Reg(2)));
    let r = b.fma_single(false, va, vb, vc);
    b.write(Reg(3), r);
    b.leave(Leave::Jump);
    let region = compiler.compile(&b.finish(), &mut mem);

    // 2. 32-bit checked space with check_value = 0x10000 and positive offset > check_value (wraps 32-bit base).
    let mut b2 = Builder::new(&guest, 4);
    let vbase = b2.read(Reg(4));
    let vload = b2.load(Access { space: SpaceId(0), bytes: 4, signed: false, big: false }, Type::I32, vbase, 0x1_0004);
    b2.write(Reg(3), vload);
    b2.leave(Leave::Jump);
    let region2 = compiler.compile(&b2.finish(), &mut mem);

    let mut ram = vec![0u8; 0x1_0000];
    ram[0..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
    let mut s = S {
        pc: 0,
        next: u64::MAX,
        cycles: 0,
        deadline: 1000,
        memory: ram.as_mut_ptr(),
        a: 0x3ff0_0000_0000_0001,
        b: 0x3ff0_0000_0000_0001,
        c: 0x3e6f_ffff_fc00_0000,
        out: 0,
        base: 0xffff_fffc,
    };
    unsafe { entry.run(&region, (&raw mut s).cast(), &layout) };
    assert_eq!(s.out, 0x3f80_0001);

    unsafe { entry.run(&region2, (&raw mut s).cast(), &layout) };
    assert_eq!(s.out, 0xdead_beef);
}

/// The single-precision number next to `n * 2^-scale`, ties to even, from integers alone.
fn round_single(n: i128, scale: i32) -> u32 {
    let (sign, n) = (u32::from(n < 0) << 31, n.unsigned_abs());
    if n == 0 {
        return sign;
    }
    let top = 127 - n.leading_zeros() as i32 - scale;
    // The place of the result's last bit. Below 2^-126 it no longer moves.
    let last = (top - 23).max(-149);
    let cut = last + scale;
    assert!((1..127).contains(&cut));
    let (whole, rest, half) = (n >> cut, n & ((1 << cut) - 1), 1 << (cut - 1));
    let whole = (whole + u128::from(rest > half || rest == half && whole & 1 == 1)) as u32;
    // Rounding up may carry into the exponent, as it should.
    sign | (if last == -149 { whole } else { ((last + 149) as u32) * (1 << 23) + whole })
}

#[test]
fn fma_rounds_once() {
    use dragoon_ir::guest::*;
    use dragoon_ir::ir::*;
    use dragoon_ir::{Builder, Guest};
    use dragoon_runtime::{Backend, Handlers, Layout, Memory, Setup};
    use std::mem::offset_of;

    #[repr(C)]
    struct S {
        pc: u64,
        next: u64,
        cycles: u64,
        deadline: u64,
        from: [u64; 3],
        out: u32,
    }
    let reg = |i: usize| RegDesc { name: format!("f{i}"), ty: Type::I64, offset: (offset_of!(S, from) + i * 8) as u32 };
    let out = RegDesc { name: "out".into(), ty: Type::I32, offset: offset_of!(S, out) as u32 };
    let guest = Guest { regs: vec![reg(0), reg(1), reg(2), out], ..Default::default() };
    let layout = Layout {
        pc: offset_of!(S, pc) as i32,
        next: offset_of!(S, next) as i32,
        cycles: offset_of!(S, cycles) as i32,
        deadline: offset_of!(S, deadline) as i32,
        stop: None,
        bases: vec![],
        links: None,
        patch: false,
        calls: None,
        counts: true,
    };
    unsafe extern "C" fn load(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64) -> dragoon_runtime::Loaded {
        unreachable!()
    }
    unsafe extern "C" fn store(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64, _: u64) -> u64 {
        unreachable!()
    }
    let handlers = Handlers { load, store, helpers: vec![] };
    let setup = Setup { guest: guest.clone(), layout: layout.clone(), handlers };
    let mut compiler = Compiler::new(setup, Tuning { thorough_registers: false });
    let mut memory = Memory::new(1 << 20);
    let entry = compiler.entry(&mut memory);
    let mut b = Builder::new(&guest, 0);
    let [x, y, z] = [0, 1, 2].map(|r| b.read(Reg(r)));
    let r = b.fma_single(false, x, y, z);
    b.write(Reg(3), r);
    b.leave(Leave::Jump);
    let region = compiler.compile(&b.finish(), &mut memory);

    // Sums next to the middle between two single-precision numbers, plus a product too small for the sum to show.
    let mut wrong = vec![];
    for top in [-120, -125, -126, -127, -130, -140, -148] {
        let ulp = (top - 23).max(-149);
        for (odd, near) in (0..2).flat_map(|odd| (-3..=3).map(move |near| (odd, near))) {
            // In units of the sum's last bit, 2^(top - 52).
            let middle = (1i128 << 52) + ((2 * odd + 1) << (ulp - 1 - (top - 52)));
            for (sign, tiny) in [(1, 1), (1, -1), (-1, 1), (-1, -1), (1, 0)] {
                let sum = sign * (middle + near);
                let pow = |e: i32| f64::from_bits(((e + 1023) as u64) << 52);
                let z = sum as f64 * pow(top - 52);
                let [x, y] = [f64::from(tiny) * pow(-100), pow(top - 54 + 100)];
                let mut s = S { pc: 0, next: 0, cycles: 0, deadline: 1000, from: [x, y, z].map(f64::to_bits), out: 0 };
                unsafe { entry.run(&region, (&raw mut s).cast(), &layout) };
                let right = round_single(sum * 4 + i128::from(tiny), 54 - top);
                if s.out != right {
                    wrong.push(format!("2^{top}, {odd} {near} {sign} {tiny}: {:#x} instead of {right:#x}", s.out));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong: {:#?}", wrong.len(), &wrong[..wrong.len().min(6)]);
}

#[test]
fn unwidened_and_float_bit_ops() {
    use dragoon_ir::guest::*;
    use dragoon_ir::ir::*;
    use dragoon_ir::{Builder, Guest, sem};
    use dragoon_runtime::{Backend, Handlers, Layout, Memory, Setup};
    use std::mem::offset_of;

    #[repr(C)]
    struct S {
        pc: u64,
        next: u64,
        cycles: u64,
        deadline: u64,
        a: u32,
        b: u32,
        c: u32,
        out_add: u32,
        out_fma: u32,
        out_neg: u32,
        out_cut: u32,
    }
    let reg = |name: &str, offset: usize| RegDesc { name: name.into(), ty: Type::I32, offset: offset as u32 };
    for nan in [NanRule::First, NanRule::Signaling] {
        let guest = Guest {
            regs: vec![
                reg("a", offset_of!(S, a)),
                reg("b", offset_of!(S, b)),
                reg("c", offset_of!(S, c)),
                reg("out_add", offset_of!(S, out_add)),
                reg("out_fma", offset_of!(S, out_fma)),
                reg("out_neg", offset_of!(S, out_neg)),
                reg("out_cut", offset_of!(S, out_cut)),
            ],
            nan,
            ..Default::default()
        };
        let layout = Layout {
            pc: offset_of!(S, pc) as i32,
            next: offset_of!(S, next) as i32,
            cycles: offset_of!(S, cycles) as i32,
            deadline: offset_of!(S, deadline) as i32,
            stop: None,
            bases: vec![],
            links: None,
            patch: false,
            calls: None,
            counts: true,
        };
        unsafe extern "C" fn load(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64) -> dragoon_runtime::Loaded {
            unreachable!()
        }
        unsafe extern "C" fn store(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64, _: u64) -> u64 {
            unreachable!()
        }
        let handlers = Handlers { load, store, helpers: vec![] };
        let setup = Setup { guest: guest.clone(), layout: layout.clone(), handlers };
        let mut compiler = Compiler::new(setup, Tuning { thorough_registers: true });
        let mut memory = Memory::new(1 << 20);
        let entry = compiler.entry(&mut memory);

        let mut b = Builder::new(&guest, 0);
        let [va, vb, vc] = [0, 1, 2].map(|r| b.read(Reg(r)));
        let wa = b.cast(Cast::FWiden, Type::I64, va);
        let wb = b.cast(Cast::FWiden, Type::I64, vb);
        let na = b.cast(Cast::FToF, Type::I32, wa);
        let nb = b.cast(Cast::FToF, Type::I32, wb);
        let sum = b.bin(Bin::FAdd, na, nb);
        let fma = b.fma(true, na, nb, vc);
        let is_nan = b.cmp(Cmp::FUn, fma, fma);
        let flipped = b.bin_imm(Bin::Xor, fma, 1 << 31);
        let neg = b.select(is_nan, fma, flipped);
        let neg = b.bin(Bin::FAdd, neg, vc);
        let cut = b.cast(Cast::FCut, Type::I32, wa);
        b.write(Reg(3), sum);
        b.write(Reg(4), fma);
        b.write(Reg(5), neg);
        b.write(Reg(6), cut);
        b.leave(Leave::Jump);
        let region = compiler.compile(&b.finish(), &mut memory);

        let samples: &[u32] = &[
            0x0000_0000, // +0.0
            0x8000_0000, // -0.0
            0x0000_0001, // tiny subnormal
            0x3f80_0000, // 1.0
            0xbf80_0000, // -1.0
            0x4020_0000, // 2.5
            0x7f80_0000, // +inf
            0x7fc0_0012, // qNaN
            0x7f80_0034, // sNaN
            0xff80_0056, // -sNaN
        ];
        for &a in samples {
            for &b_val in samples {
                for c in [0x0000_0000u32, 0x3f80_0000, 0x7fc0_0099, 0x7f80_0077] {
                    let mut s = S {
                        pc: 0,
                        next: 0,
                        cycles: 0,
                        deadline: 1000,
                        a,
                        b: b_val,
                        c,
                        out_add: 0,
                        out_fma: 0,
                        out_neg: 0,
                        out_cut: 0,
                    };
                    unsafe { entry.run(&region, (&raw mut s).cast(), &layout) };
                    let wa = sem::cast(Cast::FWiden, Type::I32, Type::I64, a.into());
                    let wb = sem::cast(Cast::FWiden, Type::I32, Type::I64, b_val.into());
                    let na = sem::cast(Cast::FToF, Type::I64, Type::I32, wa);
                    let nb = sem::cast(Cast::FToF, Type::I64, Type::I32, wb);
                    let want_add = sem::bin(nan, Bin::FAdd, Type::I32, na, nb) as u32;
                    let want_fma = sem::fma(nan, true, (Type::I32, Type::I32), na, nb, c.into()) as u32;
                    let is_nan = sem::cmp(Cmp::FUn, Type::I32, want_fma.into(), want_fma.into());
                    let want_neg0 = if is_nan { want_fma } else { want_fma ^ (1 << 31) };
                    let want_neg = sem::bin(nan, Bin::FAdd, Type::I32, want_neg0.into(), c.into()) as u32;
                    assert_eq!(s.out_add, want_add, "{nan:?} add ({a:#x}, {b_val:#x})");
                    assert_eq!(s.out_fma, want_fma, "{nan:?} fma ({a:#x}, {b_val:#x}, {c:#x})");
                    assert_eq!(s.out_neg, want_neg, "{nan:?} neg ({a:#x}, {b_val:#x}, {c:#x})");
                    assert_eq!(s.out_cut, a, "{nan:?} cut ({a:#x})");
                }
            }
        }
    }
}

/// A computed jump through a `whole()` direct table (`start = 0, shift = 2, count = 1 << 30`) must still check alignment
/// when the pc value is not known to be aligned; otherwise an unaligned pc reads a misaligned straddling pointer.
#[test]
fn whole_table_unaligned_computed_pc() {
    use dragoon_ir::guest::*;
    use dragoon_ir::ir::*;
    use dragoon_ir::{Builder, Guest};
    use dragoon_runtime::{Backend, Direct, Handlers, Layout, Links, Memory, Setup, Why};
    use std::mem::offset_of;

    #[repr(C)]
    struct S {
        pc: u64,
        next: u64,
        cycles: u64,
        deadline: u64,
        table: *mut u64,
        target: u32,
        out: u32,
    }
    let guest = Guest {
        regs: vec![
            RegDesc { name: "target".into(), ty: Type::I32, offset: offset_of!(S, target) as u32 },
            RegDesc { name: "out".into(), ty: Type::I32, offset: offset_of!(S, out) as u32 },
        ],
        ..Default::default()
    };
    let layout = Layout {
        pc: offset_of!(S, pc) as i32,
        next: offset_of!(S, next) as i32,
        cycles: offset_of!(S, cycles) as i32,
        deadline: offset_of!(S, deadline) as i32,
        counts: true,
        stop: None,
        calls: None,
        bases: vec![],
        links: Some(Links::Direct(Direct {
            start: 0,
            count: 1 << 30,
            shift: 2,
            table: offset_of!(S, table) as i32,
            twice: false,
        })),
        patch: false,
    };
    unsafe extern "C" fn load(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64) -> dragoon_runtime::Loaded {
        unreachable!()
    }
    unsafe extern "C" fn store(_: *mut u8, _: *const dragoon_runtime::Exit, _: u64, _: u64) -> u64 {
        unreachable!()
    }
    let setup =
        Setup { guest: guest.clone(), layout: layout.clone(), handlers: Handlers { load, store, helpers: vec![] } };
    let mut memory = Memory::new(2 << 20);
    let mut compiler = Compiler::new(setup, Tuning { thorough_registers: false });
    let entry = compiler.entry(&mut memory);

    // Trap region: sets `out = 0xbad` and returns. If an unaligned lookup jumps here, the test fails.
    let mut tb = Builder::new(&guest, 0x2000);
    tb.at(0x2000);
    let bad_val = tb.iconst(Type::I32, 0xbad);
    tb.write(Reg(1), bad_val);
    tb.leave(Leave::Return);
    let trap = compiler.compile(&tb.finish(), &mut memory);
    let trap_addr = trap.entries[0].1 as u64;

    // Main region: reads `target` (unmasked, not proven aligned) and jumps to it.
    let mut b = Builder::new(&guest, 0x1000);
    b.at(0x1000);
    let pc = b.read(Reg(0));
    b.leave_to(Leave::Jump, pc);
    let main = compiler.compile(&b.finish(), &mut memory);

    // Table covering pc 0..0x8000 (entries 0..0x2000). Place `trap_addr` straddling byte offset 0x2004
    // (which `table[0x1002 * 2]` reads if the alignment check is omitted!):
    //   table[0x400] at +0x2000 has low 32 bits of `trap_addr` in its upper half;
    //   table[0x401] at +0x2008 has high 32 bits of `trap_addr` in its lower half.
    let mut table = vec![0u64; 0x2000];
    table[0x1000 / 4] = trap_addr << 32;
    table[0x1004 / 4] = trap_addr >> 32;

    let mut s = S { pc: 0x1000, next: 0, cycles: 0, deadline: 1000, table: table.as_mut_ptr(), target: 0x1002, out: 0 };
    let why = unsafe { entry.run(&main, (&raw mut s).cast(), &layout) };
    assert_eq!(why, Why::Left(Leave::Jump));
    assert_eq!(s.pc, 0x1002);
    assert_eq!(s.out, 0, "unaligned computed pc must not read a straddling table entry");
}
