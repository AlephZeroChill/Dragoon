//! Machine code from this backend against the toy guest's interpreter.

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
    let handlers = Handlers { load, store, fast_store: None, fast_user: 0, pipe: None, helpers: vec![] };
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
