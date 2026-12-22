//! Compares ways of compiling the same guest code. See `docs/registers.md`.
//!
//! `cargo run --release --example bench ...`
//! - `kernels [NAME...]` runs small C programs. It needs Clang and LLD.
//! - `game PREFIX [STATE...]` runs game code from captured states.
//! - `check PREFIX` compares the interpreter with Greedent64's log of the same code.
//! - `trace PREFIX STATE FROM TO` prints the pcs the interpreter runs from one cycle to another.

#![allow(unsafe_code)]

mod game;
#[path = "../../tests/r4300/mod.rs"]
mod r4300;

use dragoon_mips::Shape;
use r4300::*;
use std::path::Path;
use std::process::Command;

const NAMES: [&str; 8] = ["crc", "copy", "lz", "sort", "matrix", "list", "display", "script"];
const BASE: u64 = 0x10000;
/// Where code and data land changes the speed of the same code by up to 80%, so every mode is compiled again this many
/// times, each time somewhere else.
fn layouts() -> usize {
    std::env::var("LAYOUTS").map_or(32, |n| n.parse().unwrap())
}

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
    name: String,
    shape: Shape,
    how: How,
    linked: bool,
}

/// Reads modes like `cl/live/64/opt`: the backend, how registers pass between blocks, the most instructions in a region, and
/// changes to the backend's settings.
fn modes() -> Vec<Mode> {
    let text = std::env::var("MODES").unwrap_or("live,sync,block,cl/live,cl/sync,cl/block,sync/quick".into());
    let mode = |name: &str| {
        let (mut cranelift, mut optimize, mut thorough_registers) = (false, false, true);
        let mut shape = Shape { size: 64, follow: true, sync: false };
        let mut linked = true;
        for word in name.split('/') {
            match word {
                "cl" => cranelift = true,
                "live" => {}
                "sync" => shape.sync = true,
                "block" => shape.follow = false,
                "unlinked" => linked = false,
                "opt" => optimize = true,
                "quick" => thorough_registers = false,
                size => shape.size = size.parse().unwrap_or_else(|_| panic!("unknown mode {name}")),
            }
        }
        let how = if cranelift {
            How::Cranelift(dragoon_cranelift::Tuning { optimize, thorough_registers })
        } else {
            assert!(!optimize, "only Cranelift has an optimizer");
            How::X64(dragoon_x64::Tuning { thorough_registers })
        };
        Mode { name: name.to_owned(), shape, how, linked }
    };
    text.split(',').map(mode).collect()
}

/// The kernels as programs: a state to start from, which ends by itself.
fn kernels(only: &[String]) -> Vec<(String, Emu)> {
    let (image, end) = build();
    let program = |(k, name): (usize, &&str)| {
        let mut e = Emu::new();
        e.put(BASE, &image);
        e.code = KSEG0 + BASE..KSEG0 + end;
        e.s.regs[29] = KSEG0 + 0x30_0000;
        e.s.regs[31] = HALT;
        e.s.pc = e.s.load(KSEG0 + BASE + k as u64 * 4, 4).unwrap() as i32 as u64;
        (name.to_string(), e)
    };
    NAMES.iter().enumerate().filter(|(_, n)| only.is_empty() || only.iter().any(|o| o == *n)).map(program).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["kernels", ..] => compare(kernels(&args[1..])),
        ["game", prefix, ..] => compare(game::programs(prefix, &args[2..])),
        ["check", prefix] => game::check(prefix),
        ["trace", prefix, state, from, to] => game::trace(prefix, state, from.parse().unwrap(), to.parse().unwrap()),
        _ => eprintln!(
            "usage: bench kernels [NAME...] | game PREFIX [STATE...] | check PREFIX | trace PREFIX STATE FROM TO"
        ),
    }
}

fn compare(programs: Vec<(String, Emu)>) {
    let (modes, cycles, layouts) = (modes(), Cycles::new(), layouts());
    // For each mode and layout: the logarithm of each program's cycles, and the compile times.
    let mut logs = vec![vec![vec![]; layouts]; modes.len()];
    let mut totals = vec![vec![Totals::default(); layouts]; modes.len()];
    println!(
        "One line per program: thousands of guest instructions, instructions between regions, how many of 1000 are"
    );
    println!(
        "interpreted; then for each mode CPU cycles per guest instruction, mean over {layouts} code and data layouts"
    );
    println!("(lowest to highest).\n");
    print!("{:9} {:>5} {:>7} {:>5}", "", "k", "/entry", "int.");
    modes.iter().for_each(|m| print!(" {:>18}", m.name));
    println!();
    let mut seed = 1u32;
    for (name, start) in &programs {
        let mut want = Emu::new();
        want.copy(start);
        want.interpret();
        assert_eq!(want.s.odd, 0, "{name} needs more than the interpreter has");
        let count = (want.s.cycles - start.s.cycles) as f64;
        let (mut entries, mut stepped) = (1, 0);
        let mut runs = vec![vec![]; modes.len()];
        for layout in 0..layouts {
            for i in 0..modes.len() {
                // A different order each time, forwards and backwards, so that no mode always follows the same one.
                let i = (layout + if layout % 2 == 0 { i } else { modes.len() - i }) % modes.len();
                let m = &modes[i];
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let gap = vec![1u8; (seed >> 12) as usize];
                let mut e = Emu::new();
                let mut jit = Jit::new(m.shape, m.how, m.linked, start.code.clone());
                jit.shift(seed as usize >> 8 & 0xfff0);
                drop(gap);
                e.copy(start);
                jit.run(&mut e.s);
                if layout == 0 {
                    e.compare(&want, &format_args!("{name}, {}", m.name));
                }
                (entries, stepped) = (jit.entered, jit.stepped);
                let once = |_| {
                    e.restore(start, 0..0);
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
        print!("{name:9} {:5.0} {:7.0} {:5.1}", count / 1e3, count / entries as f64, stepped as f64 * 1e3 / count);
        for r in &mut runs {
            r.sort_by(f64::total_cmp);
            print!(" {:6.3} ({:4.2}-{:4.2})", r.iter().sum::<f64>() / layouts as f64, r[0], r[layouts - 1]);
        }
        println!();
    }
    print!("{:29}", "geometric mean");
    for l in &logs {
        // Each layout gives one mean over the kernels, so their spread says how sure this is.
        let means: Vec<f64> = l.iter().map(|x| x.iter().sum::<f64>() / x.len() as f64).collect();
        let mean = means.iter().sum::<f64>() / layouts as f64;
        let variance = means.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (layouts - 1) as f64;
        print!(" {:6.3} (+-{:4.1}%)  ", mean.exp(), 200.0 * (variance / layouts as f64).sqrt());
    }
    println!("\n\nCompiling everything that ran, median of the same {layouts}");
    println!(
        "{:14} {:>7} {:>8} {:>8} {:>8} {:>8} {:>9} {:>7} {:>8} {:>9} {:>9}",
        "", "regions", "lift us", "lower us", "regs us", "rest us", "all us", "IR", "machine", "code", "tables"
    );
    for (m, t) in modes.iter().zip(&mut totals) {
        let us = |d: std::time::Duration| d.as_secs_f64() * 1e6;
        t.sort_by_key(Totals::time);
        let t = &t[layouts / 2];
        println!(
            "{:14} {:7} {:8.0} {:8.0} {:8.0} {:8.0} {:9.0} {:7} {:8} {:9} {:9}",
            m.name,
            t.regions,
            us(t.lift),
            us(t.cost.lower),
            us(t.cost.registers),
            us(t.cost.codegen - t.cost.registers),
            us(t.time()),
            t.ir,
            t.cost.insts,
            t.cost.bytes,
            t.cost.tables
        );
    }
}
