//! Compares ways of compiling the same guest code. See `docs/registers.md`.
//!
//! `cargo run --release --example bench ...`
//! - `kernels [NAME...]` runs small C programs. It needs Clang and LLD.
//! - `game PREFIX [STATE...]` runs game code from captured states.
//! - `spans PREFIX` prints each of those states with the cycles it runs from and to, and where that leads.
//! - `check PREFIX` compares the interpreter with Greedent64's log of the same code.
//! - `trace PREFIX STATE FROM TO` prints the pcs the interpreter runs from one cycle to another.

#![allow(unsafe_code)]

mod game;
#[path = "../../tests/r4300/mod.rs"]
mod r4300;

use dragoon_testing::bench::{KERNELS, Program, Run, build, compare};
use dragoon_testing::{Mode, Totals};
use r4300::*;

const BASE: u64 = 0x10000;

/// Where a program starts, and what the interpreter makes of it.
struct Job {
    start: Emu,
    want: Emu,
}

struct Running<'a> {
    job: &'a Job,
    emu: Emu,
    jit: Jit,
}

impl Job {
    fn new(name: &str, start: Emu) -> Self {
        let mut want = Emu::new();
        want.copy(&start);
        want.interpret();
        assert_eq!(want.s.odd, 0, "{name} needs more than the interpreter has");
        Self { start, want }
    }
}

impl Program for Job {
    fn count(&self) -> u64 {
        self.want.s.cycles - self.start.s.cycles
    }

    fn prepare(&self, mode: &Mode, shift: usize) -> Box<dyn Run + '_> {
        let (mut emu, mut jit) = (Emu::new(), Jit::new(*mode, self.start.code.clone(), false));
        jit.shift(shift);
        emu.copy(&self.start);
        Box::new(Running { job: self, emu, jit })
    }
}

impl Run for Running<'_> {
    fn reset(&mut self) {
        self.emu.restore(&self.job.start, 0..0);
        self.jit.protect(&mut self.emu.s);
    }

    fn run(&mut self) {
        self.jit.go(&mut self.emu.s);
    }

    fn check(&self, what: &dyn std::fmt::Display) {
        self.emu.compare(&self.job.want, what);
    }

    fn totals(&self) -> Totals {
        self.jit.totals
    }
}

fn jobs(programs: Vec<(String, Emu)>) -> Vec<(String, Box<dyn Program>)> {
    let job = |(name, start): (String, Emu)| (name.clone(), Box::new(Job::new(&name, start)) as Box<dyn Program>);
    programs.into_iter().map(job).collect()
}

/// The kernels as programs: a state to start from, which ends by itself.
fn kernels(only: &[String]) -> Vec<(String, Emu)> {
    // The code a MIPS II compiler of the time would be asked for: no position independence, software floating point.
    let (image, end) = build("mips", "--target=mips-none-elf -march=mips2 -mabi=32 -mno-abicalls -msoft-float -G0");
    let program = |(k, name): (usize, &&str)| {
        let mut e = Emu::new();
        e.put(BASE, &image);
        e.code = KSEG0 + BASE..KSEG0 + u64::from(end & 0xfff_ffff);
        e.s.regs[29] = KSEG0 + 0x30_0000;
        e.s.regs[31] = HALT;
        e.s.pc = e.s.load(KSEG0 + BASE + k as u64 * 4, 4).unwrap() as i32 as u64;
        (name.to_string(), e)
    };
    KERNELS[..8]
        .iter()
        .enumerate()
        .filter(|(_, n)| only.is_empty() || only.iter().any(|o| o == *n))
        .map(program)
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["kernels", ..] => compare(&jobs(kernels(&args[1..]))),
        ["game", prefix, ..] => compare(&jobs(game::programs(prefix, &args[2..]))),
        ["spans", prefix] => {
            for (name, mut e) in game::programs(prefix, &[]) {
                let from = e.s.cycles;
                e.interpret();
                println!("{name} {from} {} {:x} {:x}", e.s.deadline, e.s.pc as u32, game::hash(&e.s));
            }
        }
        ["check", prefix] => game::check(prefix),
        ["trace", prefix, state, from, to] => game::trace(prefix, state, from.parse().unwrap(), to.parse().unwrap()),
        _ => eprintln!(
            "usage: bench kernels [NAME...] | game PREFIX [STATE...] | spans PREFIX | check PREFIX | \
             trace PREFIX STATE FROM TO"
        ),
    }
}
