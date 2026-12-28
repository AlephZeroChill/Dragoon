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

#[cfg(target_arch = "x86_64")]
#[test]
fn x64_quick() {
    programs(How::X64(dragoon_x64::Tuning { thorough_registers: false }), 200..400);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn x64_thorough() {
    programs(How::X64(dragoon_x64::Tuning { thorough_registers: true }), 400..600);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn a64_quick() {
    programs(How::A64(dragoon_a64::Tuning { thorough_registers: false }), 200..400);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn a64_thorough() {
    programs(How::A64(dragoon_a64::Tuning { thorough_registers: true }), 400..600);
}

#[test]
fn interp_plain() {
    programs(How::Interp(dragoon_interp::Tuning::default()), 600..750);
}

#[test]
fn interp_pinned() {
    use dragoon_ir::guest::Reg;
    programs(How::Interp(dragoon_interp::Tuning { pinned: [Some(Reg(1)), Some(Reg(3))] }), 750..900);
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
        how: How::native(false),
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
    // 2. Multi-entry region: `sc` at START+0x50 makes START+0x54 a region entry, while the `r3 != 0` path
    //    reaches START+0x54 with single-precision `f1` (`fadds`). Entering directly at START+0x54 with double `f1`
    //    must still treat `f1` as a general double (not single from the in-region predecessor).
    let loop_entry = [
        0x2c03_0000, // 0x40: cmpwi r3, 0
        0x4182_000c, // 0x44: beq +12 (-> 0x50 sc)
        0xec22_182a, // 0x48: fadds f1, f2, f3
        0x4800_0008, // 0x4c: b +8 (-> 0x54)
        0x4400_0002, // 0x50: sc (Unknown -> makes 0x54 a region entry)
        0xec82_0072, // 0x54: fmuls f4, f2, f1   <-- region entry
        0x4e80_0020, // 0x58: blr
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

    // Compile multi-entry region at START+0x40 (r3 = 1 takes the fadds path), then enter directly at START+0x54 with double f1.
    for s in [&mut want, &mut got] {
        (s.pc, s.lr, s.gpr[3], s.deadline) = ((START + 0x40).into(), HALT as u32, 1, 1000);
        (s.fpr[1], s.fpr[2], s.fpr[3]) = ([dbl; 2], [one; 2], [one; 2]);
    }
    want.interpret();
    jit.run(&mut got);
    got.compare(&want, &"multi-entry region entry 0");

    let stepped = jit.totals.stepped;
    for s in [&mut want, &mut got] {
        (s.pc, s.lr, s.deadline) = ((START + 0x54).into(), HALT as u32, 1000);
        (s.fpr[1], s.fpr[2], s.fpr[3]) = ([dbl; 2], [one; 2], [one; 2]);
    }
    want.interpret();
    jit.run(&mut got);
    assert_eq!(jit.totals.stepped, stepped);
    assert_eq!(got.fpr[4][0], want_f4);
    got.compare(&want, &"multi-entry region entry 1 with double");
}

/// Barriers. Neither the interpreter nor a processor in QEMU shows if one is missing.
#[test]
fn barriers() {
    use dragoon_ir::ir::Op;
    // sync, eieio, isync, and dcbf 0,r3, which is none.
    for (w, weak) in [(0x7c00_04ac, 1), (0x7c00_06ac, 1), (0x4c00_012c, 1), (0x7c00_18ac, 0)] {
        let fetch = |pc| (pc == 0x1000).then_some(w);
        let f = dragoon_ppc::lift(&PLAN.guest(), &fetch, &dragoon_ir::Around::NONE, None, 0x1000, Shape::BEST);
        let fences = f.insts.iter().filter(|i| matches!(i.op, Op::Fence)).count();
        // x86-64 only lets a load pass an earlier store.
        assert_eq!(fences, if cfg!(target_arch = "aarch64") { weak } else { 0 }, "{w:08x}");
    }
}

#[test]
fn liveness_contracts_and_edge_cases() {
    use dragoon_ir::guest::Reg;
    use dragoon_ir::ir::{Leave, Term};
    use dragoon_ir::verify::verify;
    use dragoon_ppc::{CA, CR, CTR, DEAD_AT_CALL, DEAD_AT_RETURN, LR, Liveness, PS0, lift, lift_with};

    let addi = |d: u32, a: u32, simm: i16| (14 << 26) | (d << 21) | (a << 16) | (simm as u16 as u32);
    let addic = |d: u32, a: u32, simm: i16| (12 << 26) | (d << 21) | (a << 16) | (simm as u16 as u32);
    let cmpwi = |field: u32, a: u32, simm: i16| (11 << 26) | (field << 23) | (a << 16) | (simm as u16 as u32);
    let lwz = |d: u32, a: u32, simm: i16| (32 << 26) | (d << 21) | (a << 16) | (simm as u16 as u32);
    let stw = |s: u32, a: u32, simm: i16| (36 << 26) | (s << 21) | (a << 16) | (simm as u16 as u32);
    let lfs = |d: u32, a: u32, simm: i16| (48 << 26) | (d << 21) | (a << 16) | (simm as u16 as u32);
    let rlwimi = |a: u32, s: u32, sh: u32, mb: u32, me: u32| {
        (20 << 26) | (s << 21) | (a << 16) | (sh << 11) | (mb << 6) | (me << 1)
    };
    let mtctr = |s: u32| (31 << 26) | (s << 21) | (9 << 16) | (467 << 1);
    let mtmsr = |s: u32| (31 << 26) | (s << 21) | (146 << 1);
    let b = |rel: i32| (18 << 26) | ((rel as u32) & 0x03ff_fffc);
    let bl = |rel: i32| b(rel) | 1;
    let beq = |rel: i32| (16 << 26) | (12 << 21) | (2 << 16) | ((rel as u32) & 0xfffc);
    let blr = 0x4e80_0020u32;
    let sc = 0x4400_0002u32;

    let g = PLAN.guest();
    let regs_in_leave = |f: &dragoon_ir::Function, want_leave: fn(Leave) -> bool| -> u128 {
        let mut mask = 0u128;
        let mut found = false;
        for blk in &f.blocks {
            if let Term::Leave(how, snap) = blk.term
                && want_leave(how)
            {
                found = true;
                for &(Reg(r), _) in f.snap(snap).1 {
                    mask |= 1u128 << r;
                }
            }
        }
        assert!(found, "expected matching Leave terminator");
        mask
    };
    fn fetch_slice<'a>(base: u32, code: &'a [u32]) -> impl Fn(u32) -> Option<u32> + 'a {
        move |pc: u32| pc.checked_sub(base).filter(|d| d % 4 == 0).and_then(|d| code.get((d / 4) as usize).copied())
    }
    let shape = Shape { inline: 0, entries: false, ..Shape::BEST };

    // 1. Default `lift` is Exact (`partial_exits == false`) and writes back every dirty register on return.
    let ret_code = [
        addi(0, 0, 1),    // r0  (dead at return)
        addi(3, 0, 3),    // r3  (live: return value)
        addi(4, 0, 4),    // r4  (live: return value)
        addi(5, 0, 5),    // r5  (dead at return)
        addi(14, 0, 14),  // r14 (live: callee-saved)
        addic(15, 14, 1), // r15 (live) + CA (dead)
        mtctr(3),         // CTR (dead)
        cmpwi(0, 3, 0),   // CR0 (dead)
        cmpwi(1, 3, 0),   // CR1 (dead at return)
        cmpwi(2, 3, 0),   // CR2 (live: callee-saved)
        lfs(0, 1, 0),     // f0  (dead)
        lfs(1, 1, 0),     // f1  (live: float return)
        lfs(2, 1, 0),     // f2  (dead)
        lfs(14, 1, 0),    // f14 (live: callee-saved)
        blr,
    ];
    let exact = lift(&g, &fetch_slice(0x1000, &ret_code), &dragoon_ir::Around::NONE, None, 0x1000, shape);
    assert!(!exact.partial_exits);
    verify(&g, &exact).unwrap();
    let exact_ret = regs_in_leave(&exact, |h| h == Leave::Return);
    assert_ne!(exact_ret & (1 << 0), 0);
    assert_ne!(exact_ret & (1 << 5), 0);

    // 2. `Liveness::Calling` at Return omits DEAD_AT_RETURN and retains every return/callee-saved register.
    let calling_ret_fn = lift_with(
        &g,
        &fetch_slice(0x1000, &ret_code),
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        shape,
        Liveness::Calling,
    );
    assert!(calling_ret_fn.partial_exits);
    verify(&g, &calling_ret_fn).unwrap();
    let live_ret = regs_in_leave(&calling_ret_fn, |h| h == Leave::Return);
    assert_eq!(live_ret & DEAD_AT_RETURN, 0, "dead-at-return registers must be omitted");
    for keep in [3u16, 4, 14, 15, CR + 2, PS0 + 1, PS0 + 33, PS0 + 14, PS0 + 46] {
        assert_ne!(live_ret & (1u128 << keep), 0, "register {keep} must remain live at return");
    }

    // 3. `Liveness::Calling` at Call omits DEAD_AT_CALL and retains all arguments, varargs CR1, LR, and callee-saved regs.
    let call_code = [
        addi(0, 0, 1),    // r0  (dead at call)
        addi(3, 0, 3),    // r3  (live: arg)
        addi(10, 0, 10),  // r10 (live: arg)
        addi(14, 0, 14),  // r14 (live: callee-saved)
        addic(11, 0, 11), // r11 (live) + CA (dead)
        mtctr(3),         // CTR (dead)
        cmpwi(0, 3, 0),   // CR0 (dead)
        cmpwi(1, 3, 0),   // CR1 (live: varargs float indicator)
        cmpwi(2, 3, 0),   // CR2 (live: callee-saved)
        lfs(0, 1, 0),     // f0  (dead)
        lfs(8, 1, 0),     // f8  (live: float arg)
        lfs(9, 1, 0),     // f9  (dead)
        bl(0x100),        // call normal function at 0x1130
        blr,
    ];
    let fetch_with_target = |target_insn: Option<u32>| {
        move |pc: u32| {
            if pc == 0x1130 {
                return target_insn;
            }
            pc.checked_sub(0x1000).filter(|d| d % 4 == 0).and_then(|d| call_code.get((d / 4) as usize).copied())
        }
    };
    let normal_call = lift_with(
        &g,
        &fetch_with_target(Some(addi(3, 3, 1))),
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &normal_call).unwrap();
    let live_call = regs_in_leave(&normal_call, |h| matches!(h, Leave::Call(_)));
    assert_eq!(live_call & DEAD_AT_CALL, 0, "dead-at-call registers must be omitted for normal calls");
    for keep in [3u16, 10, 11, 14, CR + 1, CR + 2, LR, PS0 + 8, PS0 + 40] {
        assert_ne!(live_call & (1u128 << keep), 0, "register {keep} must remain live at call");
    }

    // 4. Exotic call targets (hooked/unfetched, unknown instruction, or r11-based register-save helper) keep all regs live.
    for (label, target) in
        [("hooked/unfetched", None), ("unknown instruction", Some(sc)), ("r11 save helper", Some(stw(14, 11, -72)))]
    {
        let f = lift_with(
            &g,
            &fetch_with_target(target),
            &dragoon_ir::Around::NONE,
            None,
            0x1000,
            Shape { entries: true, ..shape },
            Liveness::Calling,
        );
        verify(&g, &f).unwrap();
        let live_exotic = regs_in_leave(&f, |h| matches!(h, Leave::Call(_)));
        for reg in [0u16, CA, CTR, CR, PS0, PS0 + 9] {
            assert_ne!(live_exotic & (1u128 << reg), 0, "{label}: register {reg} must stay live");
        }
    }

    // 5. Conditional write is NOT treated as certain; `rlwimi` keeps its destination live; `mtmsr` keeps all live.
    let cond_code = [
        addi(5, 0, 10), // r5 = 10
        lwz(6, 1, 0),   // exit s0: r5 MUST be listed (not killed by conditional write below)
        cmpwi(0, 3, 0), // if r3 == 0 skip r5 = 99
        beq(8),         // -> blr
        addi(5, 0, 99), // conditional write to r5
        blr,
    ];
    let cond_fn = lift_with(
        &g,
        &fetch_slice(0x1000, &cond_code),
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { live: Live::Nowhere, entries: false, ..Shape::BEST },
        Liveness::Region,
    );
    verify(&g, &cond_fn).unwrap();
    let s0 = cond_fn.blocks[0].insts.iter().find_map(|&v| cond_fn.inst(v).op.exit()).expect("load has exit");
    assert!(cond_fn.snap(s0).1.iter().any(|&(r, _)| r == Reg(5)), "conditional write must not kill r5 at earlier exit");

    // Conditional branch where only one path overwrites r5, and join exits with Return (Liveness::Region keeps r5 live).
    let cond_call_out = [
        addi(5, 0, 10),
        cmpwi(0, 3, 0),
        beq(8), // not-taken overwrites r5; taken jumps out of region at 0x1010 where r5 is read!
        addi(5, 0, 99),
        blr,
    ];
    let cond_join_fn = lift_with(
        &g,
        &|pc| {
            pc.checked_sub(0x1000)
                .filter(|d| d % 4 == 0 && *d < 16)
                .and_then(|d| cond_call_out.get((d / 4) as usize).copied())
        },
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { live: Live::Nowhere, entries: false, ..Shape::BEST },
        Liveness::Region,
    );
    verify(&g, &cond_join_fn).unwrap();
    // Execute conditional write on real x64 compiled code for both arms!
    let mode = Mode {
        shape: Shape { live: Live::Nowhere, entries: false, ..Shape::BEST },
        merge: true,
        guard: false,
        polls: None,
        link: Linking::Patch,
        how: How::native(false),
    };
    let (mut left, mut right) = (Window::new(PLAN), Window::new(PLAN));
    let (mut want, mut got) = (left.core(), right.core());
    let rlwimi_prog = [
        addi(5, 0, 0x1234),
        cmpwi(0, 3, 0),
        beq(8),
        addi(5, 5, 0x0100),
        rlwimi(5, 4, 0, 24, 31), // keeps upper 24 bits of r5, replaces low 8 bits with r4
        blr,
    ];
    for s in [&mut want, &mut got] {
        for (i, &w) in rlwimi_prog.iter().enumerate() {
            s.store(START + i as u32 * 4, 4, w.into());
        }
        for (i, &w) in cond_code.iter().enumerate() {
            s.store(START + 0x40 + i as u32 * 4, 4, w.into());
        }
    }
    let mut jit = Jit::new(mode, PLAN, START..START + 0x80);
    jit.liveness = Liveness::Region;
    for (pc, r3, r4) in [(START, 0, 0xab), (START, 1, 0xcd), (START + 0x40, 0, 0), (START + 0x40, 1, 0)] {
        for s in [&mut want, &mut got] {
            (s.pc, s.lr, s.gpr[1], s.gpr[3], s.gpr[4], s.deadline) = (pc.into(), HALT as u32, 0x4000, r3, r4, 1000);
        }
        want.interpret();
        jit.run(&mut got);
        got.compare(&want, &format_args!("liveness pc={pc:#x} r3={r3}"));
    }

    // 6. `mtmsr` keeps all registers live (cannot omit r5 before `mtmsr` even if overwritten after).
    let g_msr = dragoon_ppc::guest_with_msr(
        dragoon_ppc::Offsets {
            gpr: 0,
            fpr: 128,
            cr: 640,
            lr: 704,
            ctr: 708,
            ca: 712,
            gqr: 716,
            reserve: 748,
            reserved: 752,
        },
        g.spaces[0].clone(),
        756,
        Some(760),
    );
    let msr_code = [addi(5, 0, 77), mtmsr(3), addi(5, 0, 88), blr];
    let msr_fn = lift_with(
        &g_msr,
        &fetch_slice(0x1000, &msr_code),
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        shape,
        Liveness::Region,
    );
    verify(&g_msr, &msr_fn).unwrap();
    let msr_stop = regs_in_leave(&msr_fn, |h| h == Leave::Stop(dragoon_ppc::INTERPRET));
    assert_ne!(msr_stop & (1 << 5), 0, "mtmsr must keep dirty r5 live before stopping");

    // 7. Interprocedural caller-live register across `bl` (e.g. GHS keeping r0 live past a leaf call):
    //    when the return site (`after`) is in the region, registers live at `after` stay live at Leave::Call,
    //    while dead-at-call registers not read by `after` are still omitted.
    let or_r = |a: u32, s: u32, b: u32| (31 << 26) | (s << 21) | (a << 16) | (b << 11) | (444 << 1);
    let caller_live_code = [
        addi(0, 0, 7),  // r0 = 7 (normally DEAD_AT_CALL, but read after `bl` below)
        cmpwi(0, 3, 0), // cr0 (dead at call, not read after `bl`)
        bl(0x100),      // call normal function at 0x1108
        or_r(3, 0, 0),  // mr r3, r0 (reads r0 after `bl`!)
        blr,
    ];
    let fetch_caller = |pc: u32| {
        if pc == 0x1108 {
            return Some(addi(3, 3, 1));
        }
        pc.checked_sub(0x1000).filter(|d| d % 4 == 0).and_then(|d| caller_live_code.get((d / 4) as usize).copied())
    };
    let f_caller = lift_with(
        &g,
        &fetch_caller,
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { entries: true, join_entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_caller).unwrap();
    let live_at_bl = regs_in_leave(&f_caller, |h| matches!(h, Leave::Call(_)));
    assert_ne!(live_at_bl & (1u128 << 0), 0, "r0 read after bl must stay live at Leave::Call");
    assert_eq!(live_at_bl & (1u128 << CR), 0, "cr0 not read after bl must still be omitted at Leave::Call");

    // 7a. Inlined small callee sets r0, calls a larger non-inlined function, then reads r0:
    //     the return site in the inlined copy is outside the region, so r0 must stay live at both an earlier exit
    //     and Leave::Call.
    let outer_code = [bl(0x100), blr]; // 0x1000: bl 0x1100; blr
    let small_callee = [
        addi(0, 0, 7), // 0x1100: r0 = 7
        lwz(6, 1, 0),  // 0x1104: earlier exit — r0 must remain live here too
        bl(0x100),     // 0x1108: bl 0x1208 (non-small)
        or_r(3, 0, 0), // 0x110c: mr r3, r0
        blr,           // 0x1110
    ];
    let fetch_inlined = |pc: u32| {
        if let Some(d) = pc.checked_sub(0x1000).filter(|d| d % 4 == 0 && (*d / 4) < outer_code.len() as u32) {
            return Some(outer_code[(d / 4) as usize]);
        }
        if let Some(d) = pc.checked_sub(0x1100).filter(|d| d % 4 == 0 && (*d / 4) < small_callee.len() as u32) {
            return Some(small_callee[(d / 4) as usize]);
        }
        if let Some(d) = pc.checked_sub(0x1208).filter(|d| d % 4 == 0) {
            let i = d / 4;
            if i < 20 {
                return Some(addi(3, 3, 1));
            }
            if i == 20 {
                return Some(blr);
            }
        }
        None
    };
    let f_inlined = lift_with(
        &g,
        &fetch_inlined,
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { inline: 8, entries: true, join_entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_inlined).unwrap();
    let load_snap = f_inlined
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|&v| {
            matches!(f_inlined.inst(v).op, dragoon_ir::ir::Op::Load { .. })
                .then(|| f_inlined.inst(v).op.exit())
                .flatten()
        })
        .expect("inlined load has exit");
    assert!(
        f_inlined.snap(load_snap).1.iter().any(|&(r, _)| r == Reg(0)),
        "r0 must stay live at earlier exit before bl when return site in inlined callee is outside the region"
    );
    let live_inlined_bl = regs_in_leave(&f_inlined, |h| matches!(h, Leave::Call(_)));
    assert_ne!(
        live_inlined_bl & (1u128 << 0),
        0,
        "r0 must stay live at Leave::Call when return site in inlined callee is outside the region"
    );

    // 7b. Case 7 when the return site (0x100c) is already taken by another region:
    //     r0 must stay live at Leave::Call because the code after the call is outside the region.
    let f_taken = lift_with(
        &g,
        &fetch_caller,
        &dragoon_ir::Around { taken: &|pc| pc == 0x100c, wanted: &[] },
        None,
        0x1000,
        Shape { entries: true, join_entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_taken).unwrap();
    let live_taken_bl = regs_in_leave(&f_taken, |h| matches!(h, Leave::Call(_)));
    assert_ne!(
        live_taken_bl & (1u128 << 0),
        0,
        "r0 must stay live at Leave::Call when return site is taken by another region"
    );

    // 7c. Proved dead/live registers by scanning direct call targets (up to 16 insns) and outside return sites:
    //     - Callee writing r5 before reading it proves r5 dead even under Liveness::Region and even if `after` reads r5.
    //     - Callee reading r0 (a DEAD_AT_CALL reg) before writing it proves r0 LIVE even under Liveness::Calling.
    //     - Branch inside callee stops the scan (so r6 written after `beq` is NOT proved dead, while cr0 read by `beq` IS live).
    //     - Outside return site overwriting r0 before reading it allows undecided DEAD_AT_CALL r0 to be omitted,
    //       whereas an outside return site leaving r0 undecided (`blr`) keeps r0 live.
    let provable_caller = [
        addi(0, 0, 1),  // 0x1000: r0 (DEAD_AT_CALL)
        addi(5, 0, 5),  // 0x1004: r5 (arg)
        addi(6, 0, 6),  // 0x1008: r6 (arg)
        cmpwi(0, 3, 0), // 0x100c: cr0 (DEAD_AT_CALL)
        bl(0x100),      // 0x1010 -> 0x1110
        or_r(3, 5, 5),  // 0x1014: reads r5 (but callee overwrote r5 first!)
        blr,            // 0x1018
    ];
    let provable_callee = [
        or_r(4, 0, 0),  // 0x1110: reads r0 before writing -> proves r0 LIVE even under Calling!
        addi(5, 0, 99), // 0x1114: writes r5 before reading -> proves r5 DEAD even under Region!
        beq(8),         // 0x1118: branch reads cr0 (proves cr0 LIVE!) and stops scan
        addi(6, 0, 77), // 0x111c: behind branch -> must NOT prove r6 dead
        blr,
    ];
    let fetch_provable = |pc: u32| {
        if let Some(d) = pc.checked_sub(0x1000).filter(|d| d % 4 == 0 && (*d / 4) < provable_caller.len() as u32) {
            return Some(provable_caller[(d / 4) as usize]);
        }
        pc.checked_sub(0x1110).filter(|d| d % 4 == 0).and_then(|d| provable_callee.get((d / 4) as usize).copied())
    };
    let f_prov_region = lift_with(
        &g,
        &fetch_provable,
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { entries: true, ..shape },
        Liveness::Region,
    );
    verify(&g, &f_prov_region).unwrap();
    let live_prov_reg = regs_in_leave(&f_prov_region, |h| matches!(h, Leave::Call(_)));
    assert_eq!(live_prov_reg & (1u128 << 5), 0, "r5 written before read at callee must be omitted under Region");
    assert_ne!(live_prov_reg & (1u128 << 6), 0, "r6 written only after a branch in callee must stay live");
    assert_ne!(live_prov_reg & (1u128 << 0), 0, "r0 read before written at callee must stay live under Region");

    let f_prov_calling = lift_with(
        &g,
        &fetch_provable,
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_prov_calling).unwrap();
    let live_prov_call = regs_in_leave(&f_prov_calling, |h| matches!(h, Leave::Call(_)));
    assert_eq!(live_prov_call & (1u128 << 5), 0, "r5 written before read at callee must be omitted under Calling");
    assert_ne!(live_prov_call & (1u128 << 0), 0, "r0 read before written at callee must stay live under Calling");
    assert_ne!(live_prov_call & (1u128 << CR), 0, "cr0 read by branch stopping callee scan must stay live");
    assert_ne!(live_prov_call & (1u128 << 6), 0, "r6 written after callee branch must stay live");

    // Outside return site scanned: `after` at 0x100c writes r0 before reading -> r0 omitted; `after` at 0x100c is `blr` -> r0 kept.
    let outside_after_caller = [addi(0, 0, 7), bl(0x100), addi(0, 0, 9), blr];
    let fetch_after_writes = |pc: u32| {
        if pc == 0x1104 {
            return Some(addi(3, 3, 1));
        }
        pc.checked_sub(0x1000).filter(|d| d % 4 == 0).and_then(|d| outside_after_caller.get((d / 4) as usize).copied())
    };
    let f_after_writes = lift_with(
        &g,
        &fetch_after_writes,
        &dragoon_ir::Around { taken: &|pc| pc == 0x1008, wanted: &[] },
        None,
        0x1000,
        Shape { entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_after_writes).unwrap();
    let live_after_writes = regs_in_leave(&f_after_writes, |h| matches!(h, Leave::Call(_)));
    assert_eq!(live_after_writes & (1u128 << 0), 0, "outside return site writing r0 first must allow r0 omission");

    let outside_after_undecided = [addi(0, 0, 7), bl(0x100), blr];
    let fetch_after_undecided = |pc: u32| {
        if pc == 0x1104 {
            return Some(addi(3, 3, 1));
        }
        pc.checked_sub(0x1000)
            .filter(|d| d % 4 == 0)
            .and_then(|d| outside_after_undecided.get((d / 4) as usize).copied())
    };
    let f_after_undecided = lift_with(
        &g,
        &fetch_after_undecided,
        &dragoon_ir::Around { taken: &|pc| pc == 0x1008, wanted: &[] },
        None,
        0x1000,
        Shape { entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_after_undecided).unwrap();
    let live_after_undecided = regs_in_leave(&f_after_undecided, |h| matches!(h, Leave::Call(_)));
    assert_ne!(live_after_undecided & (1u128 << 0), 0, "undecided outside return site must keep r0 live");

    // 7d. Plain leaving jump (`Leave::Jump`) omits registers proven written-before-read at the jump target
    //     under Region/Calling, keeps read-before-written registers, and keeps everything under Exact.
    let jump_src = [addi(5, 0, 5), addi(6, 0, 6), b(0x100)];
    let jump_dst = [addi(5, 0, 99), addi(6, 6, 1), blr];
    let fetch_jump = |pc: u32| {
        if let Some(d) = pc.checked_sub(0x1000).filter(|d| d % 4 == 0 && (*d / 4) < jump_src.len() as u32) {
            return Some(jump_src[(d / 4) as usize]);
        }
        pc.checked_sub(0x1108).filter(|d| d % 4 == 0).and_then(|d| jump_dst.get((d / 4) as usize).copied())
    };
    let around_jump = dragoon_ir::Around { taken: &|pc| pc == 0x1108, wanted: &[] };
    let f_jump_exact = lift_with(&g, &fetch_jump, &around_jump, None, 0x1000, shape, Liveness::Exact);
    let live_jump_exact = regs_in_leave(&f_jump_exact, |h| h == Leave::Jump);
    assert_ne!(live_jump_exact & (1u128 << 5), 0, "Exact must keep r5 at leaving jump");
    let f_jump_region = lift_with(&g, &fetch_jump, &around_jump, None, 0x1000, shape, Liveness::Region);
    verify(&g, &f_jump_region).unwrap();
    let live_jump_region = regs_in_leave(&f_jump_region, |h| h == Leave::Jump);
    assert_eq!(live_jump_region & (1u128 << 5), 0, "r5 written before read at jump target must be omitted");
    assert_ne!(live_jump_region & (1u128 << 6), 0, "r6 read before written at jump target must stay live");

    // 7e. Inlined callee (`at.copy != 0`) returning out of the region (`out.back(at)` is None because the caller's
    //     return site is taken) must NOT apply DEAD_AT_RETURN — doing so would drop the caller's own dirty registers
    //     (such as r12) that the inlined callee never touched!
    let inline_ret_outer = [
        addi(12, 0, 7),  // 0x1000: caller sets r12 (in DEAD_AT_RETURN!)
        bl(0x100),       // 0x1004: calls small inlined leaf at 0x1104
        or_r(3, 12, 12), // 0x1008: caller reads r12 after return (taken by another region!)
        blr,
    ];
    let inline_ret_leaf = [
        lwz(6, 1, 0), // 0x1104: earlier exit inside inlined copy — caller's r12 must stay live here too
        blr,          // 0x1108: returns to 0x1008 (outside region)
    ];
    let fetch_inline_ret = |pc: u32| {
        if let Some(d) = pc.checked_sub(0x1000).filter(|d| d % 4 == 0 && (*d / 4) < inline_ret_outer.len() as u32) {
            return Some(inline_ret_outer[(d / 4) as usize]);
        }
        pc.checked_sub(0x1104).filter(|d| d % 4 == 0).and_then(|d| inline_ret_leaf.get((d / 4) as usize).copied())
    };
    let f_inline_ret = lift_with(
        &g,
        &fetch_inline_ret,
        &dragoon_ir::Around { taken: &|pc| pc == 0x1008, wanted: &[] },
        None,
        0x1000,
        Shape { inline: 8, entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_inline_ret).unwrap();
    let inlined_load_snap = f_inline_ret
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|&v| {
            matches!(f_inline_ret.inst(v).op, dragoon_ir::ir::Op::Load { .. })
                .then(|| f_inline_ret.inst(v).op.exit())
                .flatten()
        })
        .expect("inlined leaf load has exit");
    assert!(
        f_inline_ret.snap(inlined_load_snap).1.iter().any(|&(r, _)| r == Reg(12)),
        "caller r12 must stay live at earlier exit inside inlined leaf whose return leaves the region"
    );
    let live_inline_ret = regs_in_leave(&f_inline_ret, |h| h == Leave::Return);
    assert_ne!(
        live_inline_ret & (1u128 << 12),
        0,
        "caller r12 must stay live at Leave::Return of inlined leaf (copy != 0)"
    );
    // Also when `out.back(at)` is unsure (`mtlr` in inlined callee) and `0x1008` is in the region (`blr`):
    let mtlr = |s: u32| (31 << 26) | (s << 21) | (8 << 16) | (467 << 1);
    let inline_unsure_outer = [addi(12, 0, 7), bl(0x100), blr];
    let inline_unsure_leaf = [lwz(6, 1, 0), mtlr(3), blr];
    let fetch_inline_unsure = |pc: u32| {
        if let Some(d) = pc.checked_sub(0x1000).filter(|d| d % 4 == 0 && (*d / 4) < inline_unsure_outer.len() as u32) {
            return Some(inline_unsure_outer[(d / 4) as usize]);
        }
        pc.checked_sub(0x1104).filter(|d| d % 4 == 0).and_then(|d| inline_unsure_leaf.get((d / 4) as usize).copied())
    };
    let f_inline_unsure = lift_with(
        &g,
        &fetch_inline_unsure,
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape { inline: 8, entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_inline_unsure).unwrap();
    let unsure_load_snap = f_inline_unsure
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|&v| {
            matches!(f_inline_unsure.inst(v).op, dragoon_ir::ir::Op::Load { .. })
                .then(|| f_inline_unsure.inst(v).op.exit())
                .flatten()
        })
        .expect("inlined unsure leaf load has exit");
    assert!(
        f_inline_unsure.snap(unsure_load_snap).1.iter().any(|&(r, _)| r == Reg(12)),
        "caller r12 must stay live at earlier exit inside inlined callee with unsure return"
    );

    // 7f. Non-inlined call into the same multi-entry region (`to.copy == at.copy`, e.g. callee in `wanted`
    //     and larger than `shape.inline`): `blr` in callee has no `out.back` edge to the caller's return site,
    //     so liveness and `sync` before the call must still keep registers live at `after`.
    //     Caller at 0x1000: addi r6, 0, 7; lwz r5, 0(r1); bl 0x1100; addi r3, r6, 1; blr.
    //     Callee at 0x1100: 10 nops + blr (> inline = 4, never touches r6).
    let nop = 0x6000_0000u32;
    let same_reg_caller = [addi(6, 0, 7), lwz(5, 1, 0), bl(0x100 - 8), addi(3, 6, 1), blr];
    let same_reg_callee = [nop, nop, nop, nop, nop, nop, nop, nop, nop, nop, blr];
    let fetch_same_reg = |pc: u32| {
        if let Some(d) = pc.checked_sub(0x1000).filter(|d| d % 4 == 0 && (*d / 4) < same_reg_caller.len() as u32) {
            return Some(same_reg_caller[(d / 4) as usize]);
        }
        pc.checked_sub(0x1100).filter(|d| d % 4 == 0).and_then(|d| same_reg_callee.get((d / 4) as usize).copied())
    };
    let f_same_reg = lift_with(
        &g,
        &fetch_same_reg,
        &dragoon_ir::Around { taken: &|_| false, wanted: &[0x1100] },
        None,
        0x1000,
        Shape { inline: 4, entries: true, ..shape },
        Liveness::Calling,
    );
    verify(&g, &f_same_reg).unwrap();
    let same_reg_load_snap = f_same_reg
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|&v| {
            matches!(f_same_reg.inst(v).op, dragoon_ir::ir::Op::Load { .. })
                .then(|| f_same_reg.inst(v).op.exit())
                .flatten()
        })
        .expect("caller load before intra-region call has exit");
    assert!(
        f_same_reg.snap(same_reg_load_snap).1.iter().any(|&(r, _)| r == Reg(6)),
        "caller r6 must stay live at earlier exit before non-inlined intra-region call"
    );
    let has_sync_r6 = f_same_reg.blocks.iter().flat_map(|b| &b.insts).any(|&v| {
        matches!(
            f_same_reg.inst(v).op,
            dragoon_ir::ir::Op::Sync { exit } if f_same_reg.snap(exit).1.iter().any(|&(r, _)| r == Reg(6))
        )
    });
    assert!(has_sync_r6, "caller r6 must be synced before non-inlined intra-region call");

    // 8. Single-precision FP loop under Shape::BEST (`join_entries: true`) preserves single_flow into the loop
    //    (avoiding double-rounding `Fma { i64 -> i32 }` slow paths when operands were loaded by `lfs`).
    let fmadds = |d: u32, a: u32, b: u32, c: u32| (59 << 26) | (d << 21) | (a << 16) | (b << 11) | (c << 6) | (29 << 1);
    let bne = |off: i32| (16 << 26) | (4 << 21) | (2 << 16) | ((off as u32) & 0xfffc);
    let fp_loop = [
        lfs(3, 1, 0),       // 0x1000: loop-invariant f3 = single
        lfs(4, 1, 4),       // 0x1004: loop-invariant f4 = single
        lfs(5, 1, 8),       // 0x1008: loop-invariant f5 = single
        fmadds(6, 3, 5, 4), // 0x100c: loop header
        addi(3, 3, -1),     // 0x1010
        cmpwi(0, 3, 0),     // 0x1014
        bne(-12),           // 0x1018 -> 0x100c
        blr,                // 0x101c
    ];
    let f_fp = lift_with(
        &g,
        &fetch_slice(0x1000, &fp_loop),
        &dragoon_ir::Around::NONE,
        None,
        0x1000,
        Shape::BEST,
        Liveness::Calling,
    );
    verify(&g, &f_fp).unwrap();
    let has_mixed_fma = f_fp.insts.iter().any(|inst| {
        matches!(
            inst.op,
            dragoon_ir::ir::Op::Fma { a, .. }
                if inst.ty == Some(dragoon_ir::Type::I32) && f_fp.inst(a).ty == Some(dragoon_ir::Type::I64)
        )
    });
    assert!(!has_mixed_fma, "single-precision FP loop must keep single_flow without mixed-width FMA");
}

#[test]
fn liveness_random_programs() {
    let [mut first, mut left, mut right] = std::array::from_fn(|_| Window::new(PLAN));
    let (mut start, mut want, mut got) = (first.core(), left.core(), right.core());
    let mut entered = 0u64;
    for seed in 0..40u64 {
        let mut rng = Rng(seed + 9000);
        let end = begin(&mut rng, &mut first, &mut start);
        // Point PLACE away from the code page so stores do not rewrite upcoming instructions of the running region.
        start.gpr[PLACE as usize] = 0x5000;
        for (i, live) in [Live::Nowhere, Live::Loops, Live::Everywhere].into_iter().enumerate() {
            let shape = Shape {
                size: 120,
                follow: true,
                live,
                inline: 16,
                entries: (seed + i as u64).is_multiple_of(2),
                join_entries: false,
            };
            left.copy(&mut first);
            right.copy(&mut first);
            want.copy(&start);
            got.copy(&start);
            let mode =
                Mode { shape, merge: true, guard: false, polls: None, link: Linking::Patch, how: How::native(false) };
            let mut jit = Jit::new(mode, PLAN, START..end);
            jit.liveness = dragoon_ppc::Liveness::Region;
            let mut rng = Rng(seed ^ 0x55aa);
            // Run with generous deadline so programs exit cleanly at HALT (never mid-region on a dead write).
            for stop in 0..5 {
                let deadline = want.cycles + 20_000;
                (want.deadline, got.deadline) = (deadline, deadline);
                go_on(&mut rng, [&mut want, &mut got], end);
                want.interpret();
                jit.run(&mut got);
                if jit.changed > 0 {
                    // Any remaining random pointer happened to hit a code page; stop this seed.
                    break;
                }
                let what = format_args!("liveness random seed {seed}, stop {stop}, {live:?}");
                right.compare(&mut left, &what);
                if want.pc == HALT {
                    got.compare(&want, &what);
                }
            }
            entered += jit.totals.entered;
        }
    }
    assert!(entered > 100);
}
