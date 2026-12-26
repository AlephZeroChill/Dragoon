//! Random PowerPC programs: compiled code against the interpreter.

#![allow(unsafe_code)]

mod espresso;

use dragoon_cranelift::Tuning;
use dragoon_ir::{Live, Shape};
use dragoon_testing::{How, Linking, Mode, Rng};
use espresso::programs::*;
use espresso::*;
use std::sync::atomic::Ordering::Relaxed;

const PLAN: Plan = Plan { bits: 16, start: 0 };

fn programs(how: How, seeds: std::ops::Range<u64>) {
    let [mut first, mut left, mut right] = std::array::from_fn(|_| Window::new(PLAN));
    let (mut start, mut want, mut got) = (first.core(), left.core(), right.core());
    let (mut entered, mut stepped, mut failed, mut changed, mut stopped, mut formats) = (0, 0, 0, 0, 0, 0);
    for seed in seeds {
        let mut rng = Rng(seed);
        let end = begin(&mut rng, &mut first, &mut start);
        let some = 1 + rng.below32(12) as usize;
        for (i, (size, inline, live, merge, link)) in [
            (1, 0, Live::Everywhere, false, Linking::Never),
            (some, 9, Live::Everywhere, true, Linking::Never),
            (some, 0, Live::Nowhere, false, Linking::Patch),
            (some, 20, Live::Loops, true, Linking::Patch),
            (99, 20, Live::Nowhere, true, Linking::Table),
            (99, 0, Live::Nowhere, true, Linking::Table),
            (99, 9, Live::Nowhere, true, Linking::Never),
            (200, 20, Live::Loops, false, Linking::Patch),
            (some, 0, Live::Loops, true, Linking::Calls),
            (200, 3, Live::Nowhere, true, Linking::Calls),
        ]
        .into_iter()
        .enumerate()
        {
            let shape = Shape { size, follow: i != 4, live, inline, entries: (seed + i as u64).is_multiple_of(2) };
            left.copy(&mut first);
            right.copy(&mut first);
            want.copy(&start);
            got.copy(&start);
            let polls = merge.then_some(1.0);
            let mut jit = Jit::new(Mode { shape, merge, guard: false, polls, link, how }, PLAN, START..end);
            let mut rng = Rng(seed ^ 77);
            for stop in 0..10 {
                let deadline = want.cycles + u64::from(rng.below32(200));
                (want.deadline, got.deadline) = (deadline, deadline);
                go_on(&mut rng, [&mut want, &mut got], end);
                got.stop.store(u8::from(rng.below32(3) == 0), Relaxed);
                want.interpret();
                jit.run(&mut got);
                let what = format_args!("seed {seed}, stop {stop}, {shape:?}, merge {merge}, link {link:?}");
                got.compare(&want, &what);
                right.compare(&mut left, &what);
                if jit.changed > 200 {
                    // It changes its code all the time. More of the same only takes long to compile.
                    break;
                }
            }
            entered += jit.totals.entered;
            stepped += jit.totals.stepped;
            failed += jit.totals.failed;
            changed += jit.changed;
            stopped += jit.stopped;
            formats += jit.formats.values().sum::<u32>();
        }
    }
    println!(
        "{entered} regions entered, {stepped} instructions interpreted, {failed} merged checks failed, \
         {changed} stores changed code, {stopped} stops, {formats} other formats"
    );
    assert!(failed > 100 && changed > 100 && stopped > 100 && formats > 100);
}

#[test]
fn cranelift_plain() {
    programs(How::Cranelift(Tuning { optimize: false, thorough_registers: false }), 0..100);
}

#[test]
fn cranelift_optimized() {
    programs(How::Cranelift(Tuning { optimize: true, thorough_registers: true }), 100..200);
}

#[test]
fn x64_quick() {
    programs(How::X64(dragoon_x64::Tuning { thorough_registers: false }), 200..400);
}

#[test]
fn x64_thorough() {
    programs(How::X64(dragoon_x64::Tuning { thorough_registers: true }), 400..600);
}

#[test]
fn icbi_stops() {
    let f = dragoon_ppc::lift(
        &PLAN.guest(),
        &|pc| Some(if pc == 0x1000 { 0x7c00_1fac } else { 0x4e80_0020 }),
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { entries: false, ..Shape::BEST },
    );
    assert!(matches!(
        f.blocks[0].term,
        dragoon_ir::ir::Term::Leave(dragoon_ir::ir::Leave::Stop(dragoon_ppc::INTERPRET), _)
    ));
}
