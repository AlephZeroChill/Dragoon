//! Runs small C programs, compiled for PowerPC with Clang, in different ways. See `docs/ppc.md`.
//!
//! `cargo run --release --example kernels ...`
//! - `run [NAME...]` measures them.
//! - `list` prints for each its address, how many instructions it runs, and its result, for the same in Cemu-Poyo.

#![allow(unsafe_code)]

#[path = "../../tests/espresso/mod.rs"]
mod espresso;

use dragoon_testing::bench::{KERNELS, Program, Run, build, compare};
use dragoon_testing::{Mode, Totals};
use espresso::*;
use std::cell::RefCell;

const BASE: u32 = 0x8001_0000;
const PLAN: Plan = Plan { bits: 22, start: 0x8000_0000 };

/// A kernel: memory and state before it runs, and what the interpreter makes of it.
struct Kernel {
    /// Where the code ends.
    end: u32,
    start: RefCell<Window>,
    core: Box<State>,
    want: RefCell<Window>,
    result: Box<State>,
}

struct Running<'a> {
    kernel: &'a Kernel,
    window: RefCell<Window>,
    core: Box<State>,
    jit: Jit,
}

impl Kernel {
    fn new(k: usize, image: &[u8], end: u32) -> Self {
        let (mut start, mut want) = (Window::new(PLAN), Window::new(PLAN));
        start.bytes()[0x10000..][..image.len()].copy_from_slice(image);
        let mut core = start.core();
        core.gpr[1] = 0x8030_0000;
        core.pc = core.load(BASE + k as u32 * 4, 4);
        want.copy(&mut start);
        let mut result = want.core();
        result.copy(&core);
        result.interpret();
        assert_eq!(result.odd, 0, "{} needs more than the interpreter has", KERNELS[k]);
        Self { end, start: start.into(), core, want: want.into(), result }
    }
}

impl Program for Kernel {
    fn count(&self) -> u64 {
        self.result.cycles
    }

    fn prepare(&self, mode: &Mode, shift: usize) -> Box<dyn Run + '_> {
        let mut window = Window::new(PLAN);
        window.copy(&mut self.start.borrow_mut());
        let (mut core, mut jit) = (window.core(), Jit::new(*mode, PLAN, BASE..self.end));
        core.copy(&self.core);
        jit.shift(shift);
        Box::new(Running { kernel: self, window: window.into(), core, jit })
    }
}

impl Run for Running<'_> {
    fn reset(&mut self) {
        // The kernels set up all other memory themselves.
        self.core.copy(&self.kernel.core);
    }

    fn run(&mut self) {
        self.jit.run(&mut self.core);
    }

    fn check(&self, what: &dyn std::fmt::Display) {
        self.core.compare(&self.kernel.result, what);
        self.window.borrow_mut().compare(&mut self.kernel.want.borrow_mut(), what);
    }

    fn totals(&self) -> Totals {
        self.jit.totals
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (image, end) = build("ppc", "--target=ppc32-none-eabi -mcpu=750 -DFLOATS");
    let only = |name: &str| args.len() < 2 || args[1..].iter().any(|a| a == name);
    let names = KERNELS.iter().enumerate().filter(|(_, n)| only(n));
    let kernels = names.map(|(k, n)| (n.to_string(), Kernel::new(k, &image, end)));
    match args.first().map(String::as_str) {
        Some("run") => compare(&kernels.map(|(n, k)| (n, Box::new(k) as Box<dyn Program>)).collect::<Vec<_>>()),
        Some("list") => {
            kernels.for_each(|(n, k)| println!("{n} {:x} {} {:x}", k.core.pc, k.count(), k.result.gpr[3]));
        }
        _ => eprintln!("usage: kernels run [NAME...] | list"),
    }
}
