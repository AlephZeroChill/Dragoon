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
            let shape = Shape {
                size,
                follow: i != 4,
                live,
                inline,
                entries: (seed + i as u64).is_multiple_of(2),
                join_entries: (seed / 2 + i as u64).is_multiple_of(2),
            };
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

#[test]
fn cross_block_single_flow_boundaries() {
    let mode = Mode {
        shape: Shape { join_entries: false, ..Shape::BEST },
        merge: true,
        guard: false,
        polls: None,
        link: Linking::Patch,
        how: How::X64(dragoon_x64::Tuning { thorough_registers: false }),
    };
    let (mut left, mut right) = (Window::new(PLAN), Window::new(PLAN));
    let (mut want, mut got) = (left.core(), right.core());
    // Double value with odd f32 LSB and bit 27 set (`1 + 2^-23 + 2^-25`): `factor()` rounds it up to `1 + 2^-23 + 2^-24`,
    // which rounds to `1 + 2^-22`, whereas skipping `factor()` rounds down to `1 + 2^-23`.
    let dbl: u64 = 0x3ff0_0000_2800_0000;
    let one: u64 = 1.0f64.to_bits();
    let put = |w: &mut espresso::State, at: u32, words: &[u32]| {
        for (i, &word) in words.iter().enumerate() {
            w.store(at + i as u32 * 4, 4, word.into());
        }
    };
    // 1. Diamond join: r3 == 0 loads double into f1 (`lfd`), r3 != 0 computes single (`fadds`), then join does `fmuls f4, f2, f1`.
    let diamond = [
        0x2c03_0000, // cmpwi r3, 0
        0x4182_000c, // beq +12 (lfd)
        0xec22_182a, // fadds f1, f2, f3
        0x4800_0008, // b +8 (join)
        0xc824_0000, // lfd f1, 0(r4)
        0xec82_0072, // fmuls f4, f2, f1
        0x4e80_0020, // blr
    ];
    // 2. Multi-entry region: `sc` at START+0x40 makes START+0x44 a region entry whose backedge writes single f1.
    let loop_entry = [
        0x4400_0002, // sc (Unknown -> makes +4 an entry)
        0xec82_0072, // fmuls f4, f2, f1   <-- region entry & loop header
        0xec22_182a, // fadds f1, f2, f3
        0x4200_fff8, // bdnz -8
        0x4e80_0020, // blr
    ];
    for s in [&mut want, &mut got] {
        put(s, START, &diamond);
        put(s, START + 0x40, &loop_entry);
        s.store(0x4000, 8, dbl);
    }
    let mut jit = Jit::new(mode, PLAN, START..START + 0x80);
    let want_f4 = f64::from(f32::from_bits(0x3f80_0002)).to_bits();
    // Run diamond with r3 = 0 (lfd double path).
    for s in [&mut want, &mut got] {
        (s.pc, s.lr, s.gpr[3], s.gpr[4], s.deadline) = (START.into(), HALT as u32, 0, 0x4000, 1000);
        (s.fpr[2], s.fpr[3]) = ([one; 2], [one; 2]);
    }
    want.interpret();
    jit.run(&mut got);
    assert_eq!(jit.totals.stepped, 0);
    assert_eq!(got.fpr[4][0], want_f4);
    got.compare(&want, &"diamond double path");

    // Compile multi-entry region at START+0x40, then enter directly at START+0x44 with double f1.
    for s in [&mut want, &mut got] {
        (s.pc, s.lr, s.ctr, s.deadline) = ((START + 0x40).into(), HALT as u32, 2, 1000);
        (s.fpr[1], s.fpr[2], s.fpr[3]) = ([dbl; 2], [one; 2], [one; 2]);
    }
    want.interpret();
    jit.run(&mut got);
    got.compare(&want, &"multi-entry region entry 0");

    let stepped = jit.totals.stepped;
    for s in [&mut want, &mut got] {
        (s.pc, s.lr, s.ctr, s.deadline) = ((START + 0x44).into(), HALT as u32, 1, 1000);
        (s.fpr[1], s.fpr[2], s.fpr[3]) = ([dbl; 2], [one; 2], [one; 2]);
    }
    want.interpret();
    jit.run(&mut got);
    assert_eq!(jit.totals.stepped, stepped);
    assert_eq!(got.fpr[4][0], want_f4);
    got.compare(&want, &"multi-entry region entry 1 with double");
}
