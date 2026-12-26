//! Compiles every function of a 64-bit Arm library ahead of time, to see how long a whole game would take.
//!
//! usage: cargo run --release -p dragoon-capi --example whole -- LIBRARY [THREADS [MEGABYTES]]
//!
//! LIBRARY is an ELF file with an unwind table that can be searched, as nearly all shared libraries for Linux have. None of
//! its code runs.

#![allow(unsafe_code)]

use dragoon_capi::*;
use std::ffi::c_void;
use std::time::Instant;

/// Where the library's address 0 is. Its code must be in the 4 GiB from here on.
const BASE: u64 = 0x71_0000_0000;

struct Library {
    file: Vec<u8>,
    /// Address, place in the file, size.
    code: Vec<(u64, usize, u64)>,
}

impl Library {
    fn number<const N: usize>(&self, at: usize) -> u64 {
        let mut b = [0; 8];
        b[..N].copy_from_slice(&self.file[at..at + N]);
        u64::from_le_bytes(b)
    }

    /// The parts of the file that this kind of program header describes, with their flags.
    fn parts(&self, kind: u64) -> Vec<(u64, usize, u64, u64)> {
        let (at, size, n) =
            (self.number::<8>(32) as usize, self.number::<2>(54) as usize, self.number::<2>(56) as usize);
        let headers = (0..n).map(|i| at + i * size).filter(|h| self.number::<4>(*h) == kind);
        let field = |h: usize, i: usize| self.number::<8>(h + i);
        headers.map(|h| (field(h, 16), field(h, 8) as usize, field(h, 32), self.number::<4>(h + 4))).collect()
    }

    fn word(&self, pc: u64) -> Option<u32> {
        let (start, at, _) = *self.code.iter().find(|(start, _, size)| pc.wrapping_sub(BASE + start) < *size)?;
        Some(self.number::<4>(at + (pc - BASE - start) as usize) as u32)
    }

    /// Where functions begin, from the unwind table's list.
    fn functions(&self) -> Vec<u64> {
        let (address, at, ..) = self.parts(0x6474_e550)[0];
        assert_eq!(self.file[at..at + 4], [1, 0x1b, 3, 0x3b], "a table of another form");
        let n = self.number::<4>(at + 8) as usize;
        (0..n).map(|i| BASE + address.wrapping_add_signed((self.number::<4>(at + 12 + i * 8) as i32).into())).collect()
    }
}

unsafe extern "C" fn fetch(library: *mut c_void, pc: u64, word: *mut u32) -> bool {
    let found = unsafe { &*library.cast::<Library>() }.word(pc);
    if let Some(w) = found {
        unsafe { word.write(w) };
    }
    found.is_some()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let file = std::fs::read(args.next().expect("give a library")).unwrap();
    let mut number = |or: u64| args.next().map_or(or, |a| a.parse().expect("a number"));
    let (threads, megabytes) = (number(12), number(1900));
    let mut library = Library { file, code: vec![] };
    assert_eq!(library.number::<2>(18), 183, "not for 64-bit Arm");
    library.code =
        library.parts(1).into_iter().filter(|p| p.3 & 1 != 0).map(|(a, at, size, _)| (a, at, size)).collect();
    let functions = library.functions();
    let bytes: u64 = library.code.iter().map(|c| c.2).sum();
    println!("{} functions, {:.1} million instructions", functions.len(), bytes as f64 / 4e6);

    // No guest runs, so any places will do.
    let layout = Offsets { cycles: 0, deadline: 8, pc: 16, next: 24, stop: 32, table: 40, memory: 0, calls: 48 };
    let registers = Arm64Registers {
        x: 64,
        sp: 312,
        v: 320,
        flags: 832,
        fpcr: 836,
        fpsr: 840,
        tpidr: 848,
        tpidrro: 856,
        exclusive: 864,
        value: 872,
    };
    let user = (&raw mut library).cast();
    let options = Options {
        layout,
        user,
        fetch,
        memory: megabytes << 20,
        threads: threads as u32,
        margin: false,
        uncounted: false,
        begin: None,
        isolated: false,
        liveness: 0,
    };
    let begin = Instant::now();
    let engine = unsafe { &*dragoon_arm64_new(&options, &registers, std::ptr::null(), BASE, None, None) };
    unsafe { dragoon_precompile(engine, functions.as_ptr(), functions.len(), None) };
    dragoon_wait(engine);
    let took = begin.elapsed();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let s = dragoon_get_stats(engine);
    println!("{:.1} s with {threads} threads, {:.1} s of work", took.as_secs_f64(), s.nanoseconds as f64 / 1e9);
    println!(
        "{} regions of {:.1} million instructions, longest {:.1} ms",
        s.regions,
        s.instructions as f64 / 1e6,
        s.longest as f64 / 1e6
    );
    println!("{} MB of code, {} MB of tables, {} flushes", s.code >> 20, s.tables >> 20, s.flushes);
    status.lines().filter(|l| l.starts_with("VmRSS") || l.starts_with("VmHWM")).for_each(|l| println!("{l}"));
    std::process::exit(0);
}
