//! Compares ways of compiling the same guest code. See `docs/registers.md`.
//!
//! `cargo run --release --example bench [KERNEL...]`, with Clang and LLD installed.

#![allow(unsafe_code)]

#[path = "../tests/r4300/mod.rs"]
mod r4300;

use dragoon_cranelift::Tuning;
use dragoon_mips::Shape;
use r4300::*;
use std::path::Path;
use std::process::Command;

const NAMES: [&str; 8] = ["crc", "copy", "lz", "sort", "matrix", "list", "display", "script"];
const BASE: u64 = 0x10000;
/// Where code and data land changes the speed of the same code by up to 80%, so every mode is compiled again this many
/// times, each time somewhere else.
const LAYOUTS: usize = 48;

fn sh(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap_or_else(|e| panic!("{program}: {e}"));
    assert!(out.status.success(), "{program}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// The kernels' bytes, and where their code ends.
fn build() -> (Vec<u8>, u64) {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = here.join("../../build/kernels");
    std::fs::create_dir_all(&out).unwrap();
    let path = |dir: &Path, name: &str| dir.join(name).to_str().unwrap().to_owned();
    let (c, ld) = (path(&here.join("kernels"), "kernels.c"), path(&here.join("kernels"), "link.ld"));
    let (o, elf, bin) = (path(&out, "k.o"), path(&out, "k.elf"), path(&out, "k.bin"));
    // The code a MIPS II compiler of the time would be asked for: no position independence, software floating point.
    let flags =
        "--target=mips-none-elf -march=mips2 -mabi=32 -O2 -ffreestanding -fno-pic -mno-abicalls -msoft-float -G0";
    let mut args: Vec<&str> = flags.split(' ').collect();
    args.extend(["-fno-vectorize", "-c", &c, "-o", &o]);
    sh("clang", &args);
    sh("ld.lld", &["-e", "0x80010000", "-T", &ld, &o, "-o", &elf]);
    sh("llvm-objcopy", &["-O", "binary", &elf, &bin]);
    let symbols = sh("llvm-nm", &[&elf]);
    let end = symbols.lines().find(|l| l.ends_with(" code_end")).unwrap();
    (std::fs::read(bin).unwrap(), u64::from_str_radix(&end[..8], 16).unwrap() & 0xfff_ffff)
}

/// Counts the CPU cycles of this thread. Unlike time, they do not depend on the clock speed of the moment.
struct Cycles(i32);

impl Cycles {
    fn new() -> Self {
        // `perf_event_attr`: hardware event 0, counting only user code.
        let mut attr = [0u64; 16];
        attr[0] = 128 << 32;
        attr[5] = 1 << 5 | 1 << 6;
        let fd = unsafe { libc::syscall(libc::SYS_perf_event_open, attr.as_ptr(), 0, -1, -1, 0) };
        assert!(fd >= 0, "no cycle counter: {}", std::io::Error::last_os_error());
        Self(fd as i32)
    }

    fn now(&self) -> u64 {
        let mut n = 0u64;
        assert_eq!(unsafe { libc::read(self.0, (&raw mut n).cast(), 8) }, 8);
        n
    }
}

struct Mode {
    name: &'static str,
    shape: Shape,
    tuning: Tuning,
    linked: bool,
}

fn modes() -> Vec<Mode> {
    let live = Shape { size: 512, follow: true, sync: false };
    let sync = Shape { sync: true, ..live };
    let block = Shape { follow: false, ..live };
    let quick = Tuning { optimize: false, thorough_registers: false };
    let good = Tuning { optimize: false, thorough_registers: true };
    let best = Tuning { optimize: true, thorough_registers: true };
    let mode = |name, shape, tuning, linked| Mode { name, shape, tuning, linked };
    vec![
        mode("live", live, good, true),
        mode("sync", sync, good, true),
        mode("block", block, good, true),
        mode("live unlinked", live, good, false),
        mode("sync unlinked", sync, good, false),
        mode("live opt", live, best, true),
        mode("sync opt", sync, best, true),
        mode("live quick", live, quick, true),
        mode("sync quick", sync, quick, true),
    ]
}

fn main() {
    let only: Vec<String> = std::env::args().skip(1).collect();
    let (image, end) = build();
    let mut start = Emu::new();
    start.put(BASE, &image);
    start.s.regs[29] = KSEG0 + 0x30_0000;
    start.s.regs[31] = HALT;
    let (modes, cycles) = (modes(), Cycles::new());
    // For each mode and layout: the logarithm of each kernel's cycles, and the compile times.
    let mut logs = vec![vec![vec![]; LAYOUTS]; modes.len()];
    let mut totals = vec![vec![Totals::default(); LAYOUTS]; modes.len()];
    println!(
        "One line per kernel: millions of guest instructions, instructions between regions, then for each mode CPU"
    );
    println!("cycles per guest instruction, mean over {LAYOUTS} code and data layouts (lowest to highest).\n");
    print!("{:8} {:>5} {:>7}", "", "M", "/entry");
    modes.iter().for_each(|m| print!(" {:>18}", m.name));
    println!();
    let mut seed = 1u32;
    for (k, name) in NAMES.iter().enumerate() {
        if !only.is_empty() && !only.iter().any(|o| o == name) {
            continue;
        }
        start.s.pc = start.s.load(KSEG0 + BASE + k as u64 * 4, 4).unwrap() as i32 as u64;
        let mut want = Emu::new();
        want.restore(&start, 16..32);
        want.interpret();
        let count = want.s.cycles as f64;
        let mut entries = 1;
        let mut runs = vec![vec![]; modes.len()];
        for layout in 0..LAYOUTS {
            for i in 0..modes.len() {
                // A different order each time, so that no mode always follows the same one.
                let i = (i * 5 + layout) % modes.len();
                let m = &modes[i];
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let gap = vec![1u8; (seed >> 12) as usize];
                let mut e = Emu::new();
                let mut jit = Jit::new(m.shape, m.tuning, m.linked, KSEG0 + BASE..KSEG0 + end);
                jit.shift(seed as usize >> 8 & 0xfff0);
                drop(gap);
                e.restore(&start, 16..32);
                jit.run(&mut e.s);
                if layout == 0 {
                    e.compare(&want, &format_args!("{name}, {}", m.name));
                    assert_eq!(jit.stepped, 0, "the kernels need no interpreter");
                }
                if !m.linked && m.shape.follow {
                    entries = jit.entered;
                }
                let once = |_| {
                    e.restore(&start, 0..0);
                    let begin = cycles.now();
                    jit.run(&mut e.s);
                    (cycles.now() - begin) as f64 / count
                };
                let best = (0..3).map(once).fold(f64::MAX, f64::min);
                runs[i].push(best);
                logs[i][layout].push(best.ln());
                totals[i][layout].add(&jit.totals);
            }
        }
        print!("{name:8} {:5.1} {:7.0}", count / 1e6, count / entries as f64);
        for r in &mut runs {
            r.sort_by(f64::total_cmp);
            print!(" {:6.3} ({:4.2}-{:4.2})", r.iter().sum::<f64>() / LAYOUTS as f64, r[0], r[LAYOUTS - 1]);
        }
        println!();
    }
    print!("{:22}", "geometric mean");
    for l in &logs {
        // Each layout gives one mean over the kernels, so their spread says how sure this is.
        let means: Vec<f64> = l.iter().map(|x| x.iter().sum::<f64>() / x.len() as f64).collect();
        let mean = means.iter().sum::<f64>() / LAYOUTS as f64;
        let variance = means.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (LAYOUTS - 1) as f64;
        print!(" {:6.3} (+-{:4.1}%)  ", mean.exp(), 200.0 * (variance / LAYOUTS as f64).sqrt());
    }
    println!("\n\nCompiling all kernels, median of the same {LAYOUTS}");
    println!(
        "{:14} {:>7} {:>8} {:>8} {:>8} {:>9} {:>7} {:>8} {:>8}",
        "", "regions", "lift us", "lower us", "codegen", "all us", "IR", "CLIF", "bytes"
    );
    for (m, t) in modes.iter().zip(&mut totals) {
        let us = |d: std::time::Duration| d.as_secs_f64() * 1e6;
        t.sort_by_key(|t| t.lift + t.lower + t.codegen);
        let t = &t[LAYOUTS / 2];
        println!(
            "{:14} {:7} {:8.0} {:8.0} {:8.0} {:9.0} {:7} {:8} {:8}",
            m.name,
            t.regions,
            us(t.lift),
            us(t.lower),
            us(t.codegen),
            us(t.lift + t.lower + t.codegen),
            t.ir,
            t.clif,
            t.bytes
        );
    }
}
