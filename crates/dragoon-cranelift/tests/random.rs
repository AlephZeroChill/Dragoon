//! Machine code from Cranelift against the toy guest's interpreter.

#![allow(unsafe_code)]

#[path = "../../dragoon-runtime/tests/jit/mod.rs"]
mod jit;

use dragoon_cranelift::*;

fn programs(tuning: Tuning, seeds: std::ops::Range<u64>) {
    jit::programs(|setup| Box::new(Compiler::new(setup, tuning)), seeds);
}

#[test]
fn plain() {
    programs(Tuning { optimize: false, thorough_registers: false }, 0..150);
}

#[test]
fn optimized() {
    programs(Tuning { optimize: true, thorough_registers: true }, 150..300);
}

#[test]
fn mixed() {
    programs(Tuning { optimize: false, thorough_registers: true }, 300..450);
}

#[test]
fn links() {
    jit::links(
        |setup| Box::new(Compiler::new(setup, Tuning { optimize: false, thorough_registers: true })),
        jit::Linking::Table,
    );
}

#[test]
fn operations() {
    jit::operations(|setup| Box::new(Compiler::new(setup, Tuning { optimize: false, thorough_registers: true })));
}
