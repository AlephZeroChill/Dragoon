//! `dragoon.h` says the same as the Rust code, and a small program runs through it.

#![allow(unsafe_code)]

use dragoon_capi::*;
use dragoon_runtime::Exit;
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::process::Command;

/// Lists sizes and offsets twice: for Rust, and as a C program that prints them.
macro_rules! layout {
    ($($c:ident = $rust:ty { $($field:ident)* })*) => {{
        let rust: Vec<usize> = vec![$(size_of::<$rust>(), $(offset_of!($rust, $field),)*)*];
        let mut c = String::from("#include \"dragoon.h\"\n#include <stdio.h>\nint main(void) {\n");
        $(
            c += &format!("printf(\"%zu \", sizeof({0}));\n", stringify!($c));
            $(c += &format!("printf(\"%zu \", offsetof({}, {}));\n", stringify!($c), stringify!($field));)*
        )*
        (rust, c + "return 0;\n}\n")
    }};
}

#[test]
fn the_header_matches() {
    let (rust, c) = layout! {
        dragoon_layout = Offsets { cycles deadline pc next stop table memory }
        dragoon_options = Options { layout user fetch memory threads }
        dragoon_event = Happened { kind reason }
        dragoon_stats = Stats {
            regions instructions code tables wasted changed context flushes nanoseconds longest entered waiting
        }
        dragoon_ppc_registers = Registers { gpr fpr cr lr ctr ca gqr reserve reserved }
    };
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let (source, program) = (dir.join("layout.c"), dir.join("layout"));
    std::fs::write(&source, c).unwrap();
    let include = concat!(env!("CARGO_MANIFEST_DIR"), "/include");
    for language in ["c", "c++"] {
        let mut cc = Command::new("cc");
        cc.args(["-x", language, "-Wall", "-Wextra", "-Werror", "-I", include, "-o"]).arg(&program).arg(&source);
        assert!(cc.status().unwrap().success());
        let out = String::from_utf8(Command::new(&program).output().unwrap().stdout).unwrap();
        let c: Vec<usize> = out.split_whitespace().map(|n| n.parse().unwrap()).collect();
        assert_eq!(c, rust, "{language}");
    }
}

/// Every function in the header exists here.
#[test]
fn nothing_is_missing() {
    let header = include_str!("../include/dragoon.h");
    let code = concat!(include_str!("../src/lib.rs"), include_str!("../src/ppc.rs"));
    let mut functions = 0;
    for name in header.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '(')) {
        let Some((name, _)) = name.split_once('(').filter(|n| n.0.starts_with("dragoon_")) else { continue };
        assert!(code.contains(&format!("fn {name}(")), "{name}");
        functions += 1;
    }
    assert_eq!(functions, code.matches("extern \"C\" fn dragoon_").count());
}

#[repr(C)]
struct State {
    gpr: [u32; 32],
    fpr: [[f64; 2]; 32],
    cr: [u64; 8],
    lr: u32,
    ctr: u32,
    ca: u32,
    gqr: [u32; 8],
    reserve: u32,
    reserved: u32,
    cycles: u64,
    deadline: u64,
    pc: u64,
    next: u64,
    table: *mut u64,
    memory: *mut u8,
    stop: u8,
}

unsafe extern "C" fn fetch(memory: *mut c_void, pc: u64, word: *mut u32) -> bool {
    unsafe { *word = u32::from_be(memory.byte_add(pc as usize).cast::<u32>().read_unaligned()) };
    pc < 0x1_0000
}

unsafe extern "C" fn estimate(_: *mut u8, _: *const Exit, x: u64, _: u64, _: u64, _: u64) -> u64 {
    (1.0 / f64::from_bits(x)).to_bits()
}

unsafe extern "C" fn double(user: *mut c_void, s: *mut u8, pc: u64) -> u64 {
    let s = unsafe { &mut *s.cast::<State>() };
    assert_eq!((user as usize, pc), (77, 0x3000));
    s.gpr[3] *= 2;
    s.lr.into()
}

#[test]
fn a_program_runs() {
    let map = |bytes| unsafe {
        let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        libc::mmap(std::ptr::null_mut(), bytes, libc::PROT_READ | libc::PROT_WRITE, kind, -1, 0)
    };
    let memory = map((4 << 30) + 4096);
    assert_ne!(memory, libc::MAP_FAILED);
    let put = |at: usize, words: &[u32]| {
        for (i, w) in words.iter().enumerate() {
            unsafe { memory.byte_add(at + i * 4).cast::<u32>().write_unaligned(w.to_be()) };
        }
    };
    let bl = |from: u32, to: u32| 18 << 26 | to.wrapping_sub(from) & 0x3ff_fffc | 1;
    // li r3,5; bl 3000; bl 4000; fres f1,f2; stw r3,-4(0); sc
    put(0x1000, &[0x3860_0005, bl(0x1004, 0x3000), bl(0x1008, 0x4000), 0xec20_1030, 0x9060_fffc, 0x4400_0002]);
    // addi r3,r3,1; blr
    put(0x4000, &[0x3863_0001, 0x4e80_0020]);

    let at = |offset: usize| offset as i32;
    let layout = Offsets {
        cycles: at(offset_of!(State, cycles)),
        deadline: at(offset_of!(State, deadline)),
        pc: at(offset_of!(State, pc)),
        next: at(offset_of!(State, next)),
        stop: at(offset_of!(State, stop)),
        table: at(offset_of!(State, table)),
        memory: at(offset_of!(State, memory)),
    };
    let at = |offset: usize| offset as u32;
    let registers = Registers {
        gpr: at(offset_of!(State, gpr)),
        fpr: at(offset_of!(State, fpr)),
        cr: at(offset_of!(State, cr)),
        lr: at(offset_of!(State, lr)),
        ctr: at(offset_of!(State, ctr)),
        ca: at(offset_of!(State, ca)),
        gqr: at(offset_of!(State, gqr)),
        reserve: at(offset_of!(State, reserve)),
        reserved: at(offset_of!(State, reserved)),
    };
    let options = Options { layout, user: memory, fetch, memory: 32 << 20, threads: 1 };
    let mut s = unsafe { std::mem::zeroed::<State>() };
    (s.pc, s.next, s.deadline, s.reserve, s.memory) = (0x1000, u64::MAX, 1000, 1, memory.cast());
    s.fpr[2][0] = 4.0;
    let p = (&raw mut s).cast();
    unsafe {
        let made = dragoon_ppc_new(&options, &registers, &[estimate; 2]);
        let e = &*made;
        s.table = dragoon_table(e);
        dragoon_hook_call(e, 0x3000, double, 77 as *mut c_void);
        dragoon_hook_stop(e, 0x4000, 9);
        dragoon_precompile(e, [0x1000].as_ptr(), 1, &[0; 8]);
        dragoon_wait(e);
        assert_eq!(dragoon_run(e, p), Happened { kind: 3, reason: 9 });
        assert_eq!((s.pc, s.gpr[3], s.cycles), (0x4000, 10, 3));
        dragoon_unhook(e, 0x4000);
        assert_eq!(dragoon_run(e, p), Happened { kind: 2, reason: 0 });
        assert_eq!((s.pc, s.gpr[3], s.cycles, s.fpr[1]), (0x1014, 11, 7, [0.25; 2]));
        // The last word that has an address, even with a base of 0.
        assert_eq!(memory.byte_add(0xffff_fffc).cast::<u32>().read_unaligned(), 11u32.to_be());

        (s.pc, s.stop) = (0x1000, 1);
        assert_eq!(dragoon_run(e, p).kind, 1);
        (s.pc, s.deadline) = (0x1000, 0);
        assert_eq!(dragoon_run(e, p).kind, 0);
        // Outside of what may be fetched.
        (s.pc, s.deadline) = (0x2_0000, 1000);
        assert_eq!(dragoon_run(e, p).kind, 2);

        assert_eq!(dragoon_whose(e, *s.table.add(0x1000 / 4) as *const c_void), 0x1000);
        assert_eq!(dragoon_whose(e, p.cast()), u64::MAX);
        assert_eq!(dragoon_check(e, 0x1000, 4), 0);
        put(0x1000, &[0x3860_0006]);
        assert_eq!(dragoon_check(e, 0x1000, 4), 1);
        assert_eq!((dragoon_invalidate(e, 0x1000, 4), dragoon_invalidate(e, 0x4000, 1)), (0, 1));
        dragoon_flush(e);
        s.pc = 0x1000;
        assert_eq!(dragoon_run(e, p).kind, 2);
        assert_eq!((s.pc, s.gpr[3]), (0x1014, 13));
        let stats = dragoon_get_stats(e);
        assert_eq!((stats.flushes, stats.changed, stats.waiting), (1, 2, 0));
        assert!(stats.regions > 5 && stats.entered > 5 && stats.nanoseconds > 0);
        dragoon_free(made);
        libc::munmap(memory, (4 << 30) + 4096);
    }
    (0..16).for_each(|x| assert_eq!(dragoon_ppc_field(dragoon_ppc_from_field(x)), x));
}
