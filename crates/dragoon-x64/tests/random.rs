//! Machine code from this backend against the toy guest's interpreter.

#![allow(unsafe_code)]

#[path = "../../dragoon-runtime/tests/jit/mod.rs"]
mod jit;

use dragoon_x64::*;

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
    jit::links(|setup| Box::new(Compiler::new(setup, Tuning { thorough_registers: false })));
}

#[test]
fn operations() {
    for thorough_registers in [false, true] {
        jit::operations(|setup| Box::new(Compiler::new(setup, Tuning { thorough_registers })));
    }
}
