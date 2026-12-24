//! `dragoon.h` says the same as the Rust code, and a small program runs through it.

#![allow(unsafe_code)]

use dragoon_capi::*;
use dragoon_runtime::Exit;
use dragoon_runtime::os::{Reserved, Rights};
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Lists sizes and offsets twice: for Rust, and as a C program that prints them.
#[cfg(unix)]
macro_rules! layout {
    ($($c:ident = $rust:ty { $($field:ident)* })*) => {{
        let rust: Vec<usize> = vec![$(std::mem::size_of::<$rust>(), $(offset_of!($rust, $field),)*)*];
        let mut c = String::from("#include \"dragoon.h\"\n#include <stdio.h>\nint main(void) {\n");
        $(
            c += &format!("printf(\"%zu \", sizeof({0}));\n", stringify!($c));
            $(c += &format!("printf(\"%zu \", offsetof({}, {}));\n", stringify!($c), stringify!($field));)*
        )*
        (rust, c + "return 0;\n}\n")
    }};
}

// (A program made for Windows may run where there is no C compiler for it. The types have the same sizes there.)
#[cfg(unix)]
#[test]
fn the_header_matches() {
    let (rust, c) = layout! {
        dragoon_layout = Offsets { cycles deadline pc next stop table memory calls }
        dragoon_options = Options { layout user fetch memory threads margin uncounted begin }
        dragoon_event = Happened { kind reason }
        dragoon_stats = Stats {
            regions instructions code tables wasted changed context flushes nanoseconds longest entered waiting
            late late_nanoseconds
        }
        dragoon_ppc_registers = Registers { gpr fpr cr lr ctr ca gqr reserve reserved }
        dragoon_arm64_registers = Arm64Registers { x sp v flags fpcr fpsr tpidr tpidrro exclusive value }
        dragoon_arm64_step = Arm64Step { kind number line }
    };
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let (source, program) = (dir.join("layout.c"), dir.join("layout"));
    std::fs::write(&source, c).unwrap();
    let include = concat!(env!("CARGO_MANIFEST_DIR"), "/include");
    for language in ["c", "c++"] {
        let mut cc = std::process::Command::new("cc");
        cc.args(["-x", language, "-Wall", "-Wextra", "-Werror", "-I", include, "-o"]).arg(&program).arg(&source);
        assert!(cc.status().unwrap().success());
        let out = String::from_utf8(std::process::Command::new(&program).output().unwrap().stdout).unwrap();
        let c: Vec<usize> = out.split_whitespace().map(|n| n.parse().unwrap()).collect();
        assert_eq!(c, rust, "{language}");
    }
}

/// Where there are regions, in order.
fn regions(e: &dragoon_engine::Engine) -> Vec<u64> {
    let mut pcs = vec![0; unsafe { dragoon_regions(e, std::ptr::null_mut(), 0) }];
    assert_eq!(unsafe { dragoon_regions(e, pcs.as_mut_ptr(), pcs.len()) }, pcs.len());
    pcs.sort_unstable();
    pcs
}

/// Every function in the header exists here.
#[test]
fn nothing_is_missing() {
    let header = include_str!("../include/dragoon.h");
    let code = concat!(include_str!("../src/lib.rs"), include_str!("../src/ppc.rs"), include_str!("../src/arm64.rs"));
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
    calls: u64,
    /// Compiled code's own.
    _limit: [u8; 7],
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

const LAYOUT: Offsets = Offsets {
    cycles: offset_of!(State, cycles) as i32,
    deadline: offset_of!(State, deadline) as i32,
    pc: offset_of!(State, pc) as i32,
    next: offset_of!(State, next) as i32,
    stop: offset_of!(State, stop) as i32,
    table: offset_of!(State, table) as i32,
    memory: offset_of!(State, memory) as i32,
    calls: offset_of!(State, calls) as i32,
};

const REGISTERS: Registers = Registers {
    gpr: offset_of!(State, gpr) as u32,
    fpr: offset_of!(State, fpr) as u32,
    cr: offset_of!(State, cr) as u32,
    lr: offset_of!(State, lr) as u32,
    ctr: offset_of!(State, ctr) as u32,
    ca: offset_of!(State, ca) as u32,
    gqr: offset_of!(State, gqr) as u32,
    reserve: offset_of!(State, reserve) as u32,
    reserved: offset_of!(State, reserved) as u32,
};

const MARGIN: usize = 64 << 10;
/// What is where in [`Memory`], what it shows of the 4 GiB, and how much.
const PARTS: [(usize, usize, usize); 3] =
    [(0, (4 << 30) - MARGIN, MARGIN), (MARGIN, 0, 4 << 30), ((4 << 30) + MARGIN, 0, MARGIN)];

/// All 4 GiB. The 64 KiB before and after them are the same as those at the other end.
struct Memory(*mut c_void);

#[cfg(unix)]
impl Memory {
    fn new() -> Self {
        let (size, flags) = (4 << 30, libc::PROT_READ | libc::PROT_WRITE);
        unsafe {
            let file = libc::memfd_create(c"guest".as_ptr(), 0);
            assert!(file >= 0 && libc::ftruncate(file, size as i64) == 0);
            let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
            let all = libc::mmap(std::ptr::null_mut(), size + 2 * MARGIN, libc::PROT_NONE, kind, -1, 0);
            assert_ne!(all, libc::MAP_FAILED);
            for (at, from, bytes) in PARTS {
                let kind = libc::MAP_SHARED | libc::MAP_FIXED | libc::MAP_NORESERVE;
                let there = libc::mmap(all.byte_add(at), bytes, flags, kind, file, from as i64);
                assert_ne!(there, libc::MAP_FAILED);
            }
            libc::close(file);
            Self(all.byte_add(MARGIN))
        }
    }
}

#[cfg(unix)]
impl Drop for Memory {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0.byte_sub(MARGIN), (4 << 30) + 2 * MARGIN) };
    }
}

#[cfg(windows)]
impl Memory {
    fn new() -> Self {
        use std::ptr::null;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::*;
        unsafe {
            let file = CreateFileMappingW(INVALID_HANDLE_VALUE, null(), PAGE_READWRITE, 1, 0, null());
            assert!(!file.is_null());
            // Another thread may take the place before all parts are there.
            let start = (0..100).find_map(|_| {
                let all = Reserved::new((4 << 30) + 2 * MARGIN);
                let start = all.start().cast::<c_void>();
                drop(all);
                let there = PARTS.map(|(at, from, bytes)| {
                    MapViewOfFileEx(file, FILE_MAP_WRITE, 0, from as u32, bytes, start.byte_add(at)).Value
                });
                let good = there.iter().all(|t| !t.is_null());
                if !good {
                    there.into_iter().for_each(|t| _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: t }));
                }
                good.then_some(start)
            });
            CloseHandle(file);
            Self(start.expect("no address space").byte_add(MARGIN))
        }
    }
}

#[cfg(windows)]
impl Drop for Memory {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile};
        for (at, _, _) in PARTS {
            let part = MEMORY_MAPPED_VIEW_ADDRESS { Value: unsafe { self.0.byte_sub(MARGIN).byte_add(at) } };
            assert_ne!(unsafe { UnmapViewOfFile(part) }, 0);
        }
    }
}

/// Addresses go round, with a margin and without one. In one of the cases nobody counts the cycles.
#[test]
fn addresses_go_round() {
    // Loads and stores of r5 or f5 with an offset from r4, and how many bytes they have.
    let kinds = [
        (32u32, 4usize),
        (40u32, 2usize),
        (34u32, 1usize),
        (50u32, 8usize),
        (36u32, 4usize),
        (44u32, 2usize),
        (38u32, 1usize),
        (54u32, 8usize),
        // With an update of r4.
        (33u32, 4usize),
    ];
    let bases = [0u32, 8, 0x7ff0, 0x8000, 0x1234_5678, 0xffff_7ff0, 0xffff_8000, 0xffff_fff8];
    for margin in [false, true] {
        let space = Memory::new();
        let memory = space.0.cast::<u8>();
        let options = Options {
            layout: LAYOUT,
            user: space.0,
            fetch,
            memory: 32 << 20,
            threads: 0,
            margin,
            uncounted: margin,
            begin: None,
        };
        let mut s = unsafe { std::mem::zeroed::<State>() };
        (s.next, s.deadline, s.reserve, s.memory) = (u64::MAX, 1 << 40, 1, memory);
        let made = unsafe { dragoon_ppc_new(&options, &REGISTERS, &[estimate; 2]) };
        s.table = dragoon_table(unsafe { &*made });
        // Nothing else is there.
        let mut pc = 0xa000u32;
        for (op, bytes) in kinds {
            for base in bases {
                for offset in [-32768i32, -16, -8, 0, 8, 16, 32760] {
                    let address = base.wrapping_add_signed(offset);
                    let at = |i: usize| unsafe { memory.add(address.wrapping_add(i as u32) as usize) };
                    let store = matches!(op, 36 | 38 | 44 | 54);
                    let value = 0x1122_3344_5566_7788u64.rotate_left(pc >> 2);
                    let raw = value.to_be_bytes();
                    // adde r4,r6,r7 has a carry, which must not become part of the address.
                    let code = [0x7c86_3914, op << 26 | 5 << 21 | 4 << 16 | offset as u32 & 0xffff, 0x4400_0002];
                    for (i, w) in code.iter().enumerate() {
                        unsafe { memory.add(pc as usize + i * 4).cast::<u32>().write_unaligned(w.to_be()) };
                    }
                    // The region before may have found something else here.
                    dragoon_check(unsafe { &*made }, pc.into(), 12);
                    (0..bytes).for_each(|i| unsafe { *at(i) = if store { 0 } else { raw[8 - bytes + i] } });
                    s.gpr = [0; 32];
                    (s.pc, s.ca, s.gpr[6], s.gpr[7]) = (pc.into(), 0, u32::MAX, base.wrapping_add(1));
                    s.gpr[5] = if store { value as u32 } else { 0 };
                    s.fpr[5] = [f64::from_bits(if store { value } else { 0 }); 2];
                    let event = unsafe { dragoon_run(&*made, (&raw mut s).cast()) };
                    assert_eq!((event.kind, s.pc), (2, u64::from(pc) + 8));
                    let cut = value & u64::MAX >> (64 - bytes * 8);
                    let what = format!("{op} {offset}({base:x}), margin {margin}");
                    if store {
                        let got = (0..bytes).fold(0, |x, i| x << 8 | u64::from(unsafe { *at(i) }));
                        assert_eq!(got, cut, "{what}");
                    } else {
                        let got = if op != 50 { s.gpr[5].into() } else { s.fpr[5][0].to_bits() };
                        assert_eq!(got, cut, "{what}");
                    }
                    assert_eq!(s.gpr[4], if op == 33 { address } else { base }, "{what}");
                    pc += 16;
                }
            }
        }
        assert_eq!((s.cycles > 0, s.deadline), (!margin, 1 << 40));
        unsafe { dragoon_free(made) };
    }
}

#[test]
fn a_program_runs() {
    let space = Memory::new();
    let memory = space.0;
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

    static BEGAN: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn begin(user: *mut c_void) {
        assert!(!user.is_null());
        BEGAN.fetch_add(1, Relaxed);
    }
    let begin = Some(begin as dragoon_engine::Begin);
    let options = Options {
        layout: LAYOUT,
        user: memory,
        fetch,
        memory: 32 << 20,
        threads: 1,
        margin: false,
        uncounted: false,
        begin,
    };
    let mut s = unsafe { std::mem::zeroed::<State>() };
    (s.pc, s.next, s.deadline, s.reserve, s.memory) = (0x1000, u64::MAX, 1000, 1, memory.cast());
    s.fpr[2][0] = 4.0;
    let p = (&raw mut s).cast();
    unsafe {
        let made = dragoon_ppc_new(&options, &REGISTERS, &[estimate; 2]);
        let e = &*made;
        s.table = dragoon_table(e);
        dragoon_hook_call(e, 0x3000, double, 77 as *mut c_void);
        dragoon_hook_stop(e, 0x4000, 9);
        dragoon_precompile(e, [0x1000, 0x3000].as_ptr(), 2, Some(&[0; 8]));
        dragoon_wait(e);
        assert_eq!((regions(e), BEGAN.load(Relaxed)), (vec![0x1000], 1));
        assert_eq!(dragoon_run(e, p), Happened { kind: 3, reason: 9 });
        assert_eq!((s.pc, s.gpr[3], s.cycles), (0x4000, 10, 3));
        // The two hooks have regions as well, but not of the guest's code.
        assert_eq!(regions(e)[0], 0x1000);
        assert!(!regions(e).iter().any(|pc| [0x3000, 0x4000].contains(pc)) && dragoon_get_stats(e).regions >= 3);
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

        // Each region's own code, also inside of it, but nothing around.
        dragoon_wait(e);
        for pc in [0x1000, 0x4000] {
            let code = *s.table.add(pc as usize / 4) as *const c_void;
            assert_eq!([0, 1].map(|n| dragoon_whose(e, code.byte_add(n))), [pc; 2]);
        }
        assert_eq!(dragoon_whose(e, std::ptr::null()), u64::MAX);
        assert_eq!(dragoon_whose(e, p.cast()), u64::MAX);
        assert_eq!(dragoon_check(e, 0x1000, 4), 0);
        put(0x1000, &[0x3860_0006]);
        assert_eq!(dragoon_check(e, 0x1000, 4), 1);
        assert_eq!((dragoon_invalidate(e, 0x1000, 4), dragoon_invalidate(e, 0x4000, 1)), (0, 1));
        dragoon_flush(e);
        s.pc = 0x1000;
        assert_eq!(dragoon_run(e, p).kind, 2);
        assert_eq!((s.pc, s.gpr[3]), (0x1014, 13));
        dragoon_wait(e);
        let stats = dragoon_get_stats(e);
        assert_eq!((stats.flushes, stats.changed, stats.waiting), (1, 2, 0));
        // Five runs got to code. They enter it once each if the engine's thread is always ahead.
        assert!(stats.regions > 5 && stats.entered >= 5 && stats.nanoseconds > 0);
        dragoon_free(made);
    }
    (0..16).for_each(|x| assert_eq!(dragoon_ppc_field(dragoon_ppc_from_field(x)), x));
}

unsafe extern "C" fn behind(_: *mut c_void, s: *mut u8, _: u64) -> u64 {
    u64::from(unsafe { &*s.cast::<State>() }.lr) + 2
}

/// A computed pc is looked up in the table, whatever it is.
#[test]
fn computed_jumps_find_their_region() {
    for layout in [LAYOUT, Offsets { calls: 0, ..LAYOUT }] {
        computed_jumps(layout);
    }
}

fn computed_jumps(layout: Offsets) {
    let space = Memory::new();
    let put = |at: usize, words: &[u32]| {
        for (i, w) in words.iter().enumerate() {
            unsafe { space.0.byte_add(at + i * 4).cast::<u32>().write_unaligned(w.to_be()) };
        }
    };
    let options = Options {
        layout,
        user: space.0,
        fetch,
        memory: 32 << 20,
        threads: 0,
        margin: false,
        uncounted: false,
        begin: None,
    };
    let mut s = unsafe { std::mem::zeroed::<State>() };
    (s.next, s.deadline, s.reserve, s.memory) = (u64::MAX, 100_000, 1, space.0.cast());
    let made = unsafe { &mut *dragoon_ppc_new(&options, &REGISTERS, &[estimate; 2]) };
    s.table = dragoon_table(made);
    // 1000: addi r3,r3,1; mtctr r4; bctr. 2000: addi r6,r6,1; mtctr r5; bctr. The lowest two bits do not count.
    put(0x1000, &[0x3863_0001, 0x7c89_03a6, 0x4e80_0420]);
    put(0x2000, &[0x38c6_0001, 0x7ca9_03a6, 0x4e80_0420]);
    (s.pc, s.gpr[4], s.gpr[5]) = (0x1000, 0x2003, 0x1001);
    let state = (&raw mut s).cast();
    assert_eq!(unsafe { dragoon_run(made, state) }.kind, 0);
    assert!(s.gpr[3] > 15_000 && s.gpr[3] - s.gpr[6] < 2);
    // Only until both regions are there.
    assert!(dragoon_get_stats(made).entered < 5);

    // 4000: bl 3000; addi r3,r3,1; b 4000. But what is at 3000 goes to the middle of an instruction.
    put(0x4000, &[0x4bff_f001, 0x3863_0001, 0x4bff_fff8]);
    for at in [0x4004, 0x4008] {
        (s.pc, s.cycles) = (at, s.deadline);
        assert_eq!(unsafe { dragoon_run(made, state) }.kind, 0);
    }
    dragoon_hook_call(made, 0x3000, behind, std::ptr::null_mut());
    (s.pc, s.cycles) = (0x4000, 0);
    assert_eq!((unsafe { dragoon_run(made, state) }.kind, s.pc), (2, 0x4006));
    unsafe { dragoon_free(made) };
}

/// What an emulator of a 64-bit Arm processor has.
#[repr(C)]
struct Arm {
    x: [u64; 31],
    sp: u64,
    v: [[u64; 2]; 32],
    flags: [u8; 4],
    fpcr: u32,
    fpsr: u32,
    tpidr: u64,
    tpidrro: u64,
    exclusive: u64,
    value: [u64; 2],
    cycles: u64,
    deadline: u64,
    pc: u64,
    next: u64,
    table: *mut u64,
    calls: u64,
    /// Compiled code's own.
    _limit: [u8; 7],
    stop: u8,
}

const ARM_LAYOUT: Offsets = Offsets {
    cycles: offset_of!(Arm, cycles) as i32,
    deadline: offset_of!(Arm, deadline) as i32,
    pc: offset_of!(Arm, pc) as i32,
    next: offset_of!(Arm, next) as i32,
    stop: offset_of!(Arm, stop) as i32,
    table: offset_of!(Arm, table) as i32,
    memory: i32::MIN,
    calls: offset_of!(Arm, calls) as i32,
};

const ARM_REGISTERS: Arm64Registers = Arm64Registers {
    x: offset_of!(Arm, x) as u32,
    sp: offset_of!(Arm, sp) as u32,
    v: offset_of!(Arm, v) as u32,
    flags: offset_of!(Arm, flags) as u32,
    fpcr: offset_of!(Arm, fpcr) as u32,
    fpsr: offset_of!(Arm, fpsr) as u32,
    tpidr: offset_of!(Arm, tpidr) as u32,
    tpidrro: offset_of!(Arm, tpidrro) as u32,
    exclusive: offset_of!(Arm, exclusive) as u32,
    value: offset_of!(Arm, value) as u32,
};

/// Where functions pass the flags to each other.
unsafe extern "C" fn second_page(_: *mut c_void, pc: u64) -> bool {
    pc & !0xfff == WINDOW + 0x2000
}

/// Where compiled code may be, and how much memory there is at both ends of that.
const WINDOW: u64 = 0x31_0000_0000;
const END: u64 = WINDOW + (4 << 30);
const PART: u64 = 0x1_0000;

unsafe extern "C" fn arm_fetch(_: *mut c_void, pc: u64, word: *mut u32) -> bool {
    let there = (WINDOW..WINDOW + PART).contains(&pc) || (END - PART..END + PART).contains(&pc);
    if there {
        unsafe { *word = (pc as *const u32).read() };
    }
    there
}

unsafe extern "C" fn twice(user: *mut c_void, s: *mut u8, pc: u64) -> u64 {
    let s = unsafe { &mut *s.cast::<Arm>() };
    assert_eq!((user as usize, pc), (78, WINDOW + 0x3000));
    s.x[0] *= 2;
    s.x[30]
}

#[test]
fn an_arm_program_runs() {
    let _parts = [(WINDOW, PART), (END - PART, 2 * PART)].map(|(at, bytes)| {
        let space = Reserved::at(at as usize, bytes as usize).expect("something is there");
        space.allow(0..bytes as usize, Rights::Write);
        space
    });
    let put = |at: u64, words: &[u32]| unsafe {
        (at as *mut u32).copy_from_nonoverlapping(words.as_ptr(), words.len());
    };
    let options = Options {
        layout: ARM_LAYOUT,
        user: std::ptr::null_mut(),
        fetch: arm_fetch,
        memory: 32 << 20,
        threads: 1,
        margin: false,
        uncounted: false,
        begin: None,
    };
    let mut s = unsafe { std::mem::zeroed::<Arm>() };
    (s.next, s.deadline, s.exclusive) = (u64::MAX, 1000, u64::MAX);
    let data = [0x1111_2222u64, 0x3333].map(u64::to_le);
    let memory = (WINDOW + 0x8000) as *mut [u64; 2];
    unsafe { memory.write(data) };
    s.x[1] = memory as u64;
    // A mark for every 256 bytes, in the lower 2 GiB.
    let table = Reserved::at(0x1000_0000, PART as usize).expect("something is there");
    table.allow(0..PART as usize, Rights::Write);
    let marks = Marks { table: (table.start() as i64 - (WINDOW >> 8) as i64) as i32, shift: 8, beyond: 128 };
    let marked = || {
        let all = unsafe { std::slice::from_raw_parts_mut(table.start(), 0x100) };
        let found: Vec<usize> = (0..0x100).filter(|&i| std::mem::take(&mut all[i]) != 0).collect();
        found
    };
    s.v[1] = [2.5f64.to_bits(); 2];
    let p = (&raw mut s).cast::<u8>();

    // mov x0,#5; bl 3000; bl 4000; fcvtzs x3,d1; ldxp x3,x4,[x1]; stxp w5,x3,x4,[x1]; str x0,[x1]; svc #7; brk #9; ic ivau,x1;
    // mrs x6,cntpct_el0
    let code = [
        0xd280_00a0,
        0x9400_07ff,
        0x9400_0bfe,
        0x9e78_0023,
        0xc87f_1023,
        0xc825_1023,
        0xf900_0020,
        0xd400_00e1,
        0xd420_0120,
        0xd50b_7521,
        0xd53b_e026,
    ];
    put(WINDOW + 0x1000, &code);
    // add x0,x0,#1; ret
    put(WINDOW + 0x4000, &[0x9100_0400, 0xd65f_03c0]);
    // br x9 where compiled code may first be, and add x0,x0,#1; br x9 where it may be last.
    put(WINDOW, &[0xd61f_0120]);
    put(END - 8, &[0x9100_0400, 0xd61f_0120]);
    s.pc = WINDOW + 0x1000;
    unsafe {
        let made = dragoon_arm64_new(&options, &ARM_REGISTERS, &marks, WINDOW, Some(second_page), None);
        let e = &*made;
        s.table = dragoon_table(e);
        let interpret = || {
            assert_eq!(dragoon_run(e, p), Happened { kind: 2, reason: 0 });
            // Only now, since the engine changes it too.
            let s = &mut *p.cast::<Arm>();
            let word = (s.pc as *const u32).read();
            let step = dragoon_arm64_interpret(&ARM_REGISTERS, &marks, p, &mut s.pc, word);
            (step.kind, step.number, step.line, s.pc - WINDOW)
        };
        dragoon_hook_call(e, WINDOW + 0x3000, twice, 78 as *mut c_void);
        dragoon_hook_stop(e, WINDOW + 0x4000, 9);
        dragoon_precompile(e, [WINDOW + 0x1000].as_ptr(), 1, None);
        dragoon_wait(e);
        assert_eq!(dragoon_get_stats(e).waiting, 0);
        assert_eq!(dragoon_run(e, p), Happened { kind: 3, reason: 9 });
        assert_eq!((s.pc, s.x[0], s.x[30]), (WINDOW + 0x4000, 10, WINDOW + 0x100c));
        dragoon_unhook(e, WINDOW + 0x4000);

        // Pairs are the interpreter's.
        assert_eq!(interpret(), (0, 0, 0, 0x1014));
        assert_eq!((s.x[3], s.x[4], s.exclusive), (data[0], data[1], s.x[1]));
        assert_eq!(marked(), []);
        (s.x[3], s.x[4]) = (7, 8);
        assert_eq!(interpret(), (0, 0, 0, 0x1018));
        assert_eq!((s.x[5], memory.read(), marked()), (0, [7, 8], vec![0x80]));
        // One store is compiled.
        assert_eq!(interpret(), (1, 7, 0, 0x1020));
        assert_eq!((s.x[0], memory.read(), marked()), (11, [11, 8], vec![0x80]));
        assert_eq!(interpret(), (2, 9, 0, 0x1020));
        s.pc += 4;
        assert_eq!(interpret(), (3, 0, s.x[1] & !63, 0x1028));
        assert_eq!(interpret(), (4, 0, 0, 0x1028));
        // That store again, interpreted.
        dragoon_arm64_interpret(&ARM_REGISTERS, &marks, p, &mut s.pc, 0xf900_0020);
        assert_eq!((memory.read(), marked()), ([s.x[0], 8], vec![0x80]));

        // From one end to the other, until nothing is compiled any more: beyond the end, before the start, and at 0.
        for to in [END, WINDOW - 4, 0, u64::MAX - 3, WINDOW + 2] {
            (s.pc, s.x[0], s.x[9]) = (WINDOW, 1, END - 8);
            dragoon_hook_stop(e, END - 8, 5);
            assert_eq!(dragoon_run(e, p), Happened { kind: 3, reason: 5 });
            dragoon_unhook(e, END - 8);
            s.x[9] = to;
            assert_eq!(dragoon_run(e, p), Happened { kind: 2, reason: 0 });
            assert_eq!((s.pc, s.x[0]), (to, 2), "{to:x}");
        }

        // cmp x0,#5; ret. Its caller goes on with b.eq +8; add x1,x1,#1; svc #0. These are two regions, since the first begins
        // in the function, so the flags have to be in the state.
        put(WINDOW + 0x2004, &[0x5400_0040, 0x9100_0421, 0xd400_0001]);
        put(WINDOW + 0x2020, &[0xf100_141f, 0xd65f_03c0]);
        for (x, adds) in [(5, 0), (6, 1), (5, 0)] {
            (s.pc, s.x[0], s.x[1]) = (WINDOW + 0x2020, x, 0);
            s.x[30] = WINDOW + 0x2004;
            assert_eq!(dragoon_run(e, p), Happened { kind: 2, reason: 0 });
            assert_eq!((s.pc, s.x[1]), (WINDOW + 0x200c, adds), "{x}");
        }
        dragoon_free(made);
    }
}

/// Calls to other modules and the cases of a `switch` need nothing at run time that was not compiled ahead, whichever way calls
/// and computed jumps are made.
#[test]
fn arm_modules_and_switches() {
    const PLACE: u64 = 0x10_0000_0000;
    let _memory = {
        let space = Reserved::at((WINDOW + PLACE) as usize, PART as usize).expect("something is there");
        space.allow(0..PART as usize, Rights::Write);
        space
    };
    unsafe extern "C" fn fetch(_: *mut c_void, at: u64, word: *mut u32) -> bool {
        let there = at.wrapping_sub(WINDOW + PLACE) < 0x8000;
        if there {
            unsafe { *word = (at as *const u32).read() };
        }
        there
    }
    unsafe extern "C" fn table(user: *mut c_void, at: u64, word: *mut u32) -> bool {
        assert!(!user.is_null() && (0x9040..0x904c).contains(&(at - WINDOW - PLACE)));
        unsafe { *word = (at as *const u32).read() };
        true
    }
    let put = |at: u64, words: &[u32]| unsafe {
        ((WINDOW + PLACE + at) as *mut u32).copy_from_nonoverlapping(words.as_ptr(), words.len());
    };
    let code = [
        // mov x0,#0; and x8,x1,#7; cmp w8,#2; b.hi 102c; adrp x9,9000; add x9,x9,#0x40; ldrsw x8,[x9,x8,lsl #2]; add x8,x8,x9; br x8
        0xd280_0000,
        0x9240_0828,
        0x7100_091f,
        0x5400_0108,
        0x9000_0049,
        0x9101_0129,
        0xb8a8_7928,
        0x8b09_0108,
        0xd61f_0100,
        // 1024: add x0,x0,#1; b 1038
        0x9100_0400,
        0x1400_0004,
        // 102c: add x0,x0,#16; b 1038
        0x9100_4000,
        0x1400_0002,
        // (nothing)
        0,
        // 1038: bl 1100; subs x1,x1,#1; b.ne 1004; svc #7
        0x9400_0032,
        0xf100_0421,
        0x54ff_fe21,
        0xd400_00e1,
    ];
    put(0x1000, &code);
    // adrp x16,9000; ldr x17,[x16,#8]; add x16,x16,#8; br x17
    put(0x1100, &[0x9000_0050, 0xf940_0611, 0x9100_2210, 0xd61f_0220]);
    // add x2,x2,#1; ret
    put(0x2100, &[0x9100_0442, 0xd65f_03c0]);
    let far = |to: u32| to.wrapping_sub(0x9040);
    put(0x9040, &[far(0x1024), far(0x4000), far(0x5200)]);
    // One case is longer than a region, and another one behind it: add x0,x0,#0; b 1038; and add x0,x0,#256; b 1038
    let b = |from: u32| 0x1400_0000 | (0x1038u32.wrapping_sub(from) >> 2) & 0x3ff_ffff;
    put(0x4000, &[[0x9100_0000; 1100].as_slice(), &[b(0x5130)]].concat());
    put(0x5200, &[0x9104_0000, b(0x5204)]);
    unsafe { ((WINDOW + PLACE + 0x9008) as *mut u64).write(WINDOW + PLACE + 0x2100) };

    let mut user = 0u8;
    let known = Some(table as dragoon_engine::Fetch);
    for (uncounted, data) in [(false, known), (true, known), (true, None)] {
        let options = Options {
            layout: ARM_LAYOUT,
            user: (&raw mut user).cast(),
            fetch,
            memory: 32 << 20,
            threads: 1,
            margin: false,
            uncounted,
            begin: None,
        };
        let mut s = unsafe { std::mem::zeroed::<Arm>() };
        (s.next, s.deadline, s.exclusive) = (u64::MAX, if uncounted { 0 } else { 1 << 40 }, u64::MAX);
        (s.pc, s.x[1]) = (WINDOW + PLACE + 0x1000, 20);
        unsafe {
            let made = dragoon_arm64_new(&options, &ARM_REGISTERS, std::ptr::null(), WINDOW + PLACE, None, data);
            let e = &*made;
            s.table = dragoon_table(e);
            let ahead = [0x1000, 0x2100].map(|at| WINDOW + PLACE + at);
            dragoon_precompile(e, ahead.as_ptr(), 2, None);
            dragoon_wait(e);
            assert_eq!(dragoon_run(e, (&raw mut s).cast()), Happened { kind: 2, reason: 0 });
            assert_eq!((s.pc, s.x[0], s.x[2]), (WINDOW + PLACE + 0x1044, 2 + 3 * 256 + 12 * 16, 20));
            let stats = dragoon_get_stats(e);
            // Without the table, the guest gets to the cases before anybody knows them.
            let ready = data.is_some();
            assert_eq!((stats.late == 0, stats.late_nanoseconds == 0), (ready, ready), "{uncounted}");
            assert!(!ready || regions(e) == ahead);
            // One for every instruction, unless nobody counts.
            let cycles = 1 + 12 * (3 + 2) + 2 * (8 + 2) + 3 * (8 + 1101) + 3 * (8 + 2) + 20 * (1 + 4 + 2 + 2);
            assert_eq!(s.cycles, if uncounted { 0 } else { cycles });
            dragoon_free(made);
        }
    }
}
