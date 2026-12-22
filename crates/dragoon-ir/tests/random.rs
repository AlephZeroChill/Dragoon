//! Random toy programs: regions of every shape against the toy's own interpreter, stopped at random deadlines.

mod toy;

use dragoon_ir::eval::run;
use dragoon_ir::guest::Reg;
use dragoon_ir::ir::{Cast, Cmp, Leave, Type};
use dragoon_ir::{Builder, sem};
use std::collections::HashMap;
use toy::*;

#[test]
fn operations_on_awkward_values() {
    check_operations();
}

/// The builder turns "this condition, kept in a register, is 0" back into a condition.
#[test]
fn conditions_kept_in_registers() {
    let (g, (numbers, _)) = (guest(), AWKWARD);
    for (op, eq, ty) in CMPS
        .iter()
        .flat_map(|&op| [true, false].map(|eq| (op, eq)))
        .flat_map(|(op, eq)| [Type::I32, Type::I64].map(|ty| (op, eq, ty)))
    {
        let mut b = Builder::new(&g, 0);
        let (x, y) = (b.read(Reg(0)), b.read(Reg(1)));
        let c = b.cmp(op, x, y);
        let (kept, zero) = (b.cast(Cast::ZExt, ty, c), b.iconst(ty, 0));
        let c = b.cmp(if eq { Cmp::Eq } else { Cmp::Ne }, kept, zero);
        let v = b.cast(Cast::ZExt, Type::I32, c);
        b.write(Reg(2), v);
        b.leave(Leave::Jump);
        let f = b.finish();
        for (x, y) in numbers.iter().flat_map(|&x| numbers.map(|y| (u64::from(x), u64::from(y)))) {
            let mut m = Emu::new(&[Insn::Ret], &mut Rng(1)).m;
            (m.regs[0], m.regs[1]) = (x, y);
            run(&g, &f, &mut m, &mut World::default());
            assert_eq!(m.regs[2] != 0, sem::cmp(op, Type::I32, x, y) != eq, "{op:?} {x:#x} {y:#x} {eq}");
        }
    }
}

#[test]
fn regions_match_the_interpreter() {
    let g = guest();
    let mut seen = Seen::default();
    for seed in 0..3000 {
        let mut rng = Rng(seed);
        let code = program(&mut rng);
        let mut want = Emu::new(&code, &mut rng);
        // Neither the size of regions, down to one instruction, nor where registers live may matter.
        let few = 1 + rng.below(12) as usize;
        let shapes = [
            (1, false, true),
            (few, false, false),
            (64, false, false),
            (64, false, true),
            (64, true, false),
            (64, true, true),
        ];
        let mut got = shapes.map(|(size, sync, merge)| (Shape { size, sync, merge }, want.clone(), HashMap::new()));
        for stop in 0..12 {
            let deadline = want.m.cycles + rng.below(400);
            want.m.deadline = deadline;
            want.interpret();
            for (shape, emu, cache) in &mut got {
                emu.m.deadline = deadline;
                emu.regions(&g, *shape, cache, &mut |_, f, m, w| run(&g, f, m, w), &mut seen);
                settle(&mut emu.m, &want.m);
                let same = emu.m == want.m && emu.world == want.world;
                assert!(same, "seed {seed}, stop {stop}, {shape:?}: {}", differences(emu, &want));
            }
        }
    }
    println!("{seen:?}");
    // The programs must keep reaching everything this test is for.
    for n in
        [seen.deadline, seen.guard, seen.slow, seen.left, seen.loops, seen.params, seen.known, seen.ahead, seen.check]
    {
        assert!(n > 1000, "{seen:?}");
    }
}

fn differences(a: &Emu, b: &Emu) -> String {
    let regs: Vec<_> = (0..16).filter(|&r| a.m.regs[r] != b.m.regs[r]).collect();
    format!(
        "registers {regs:?}, pc {:#x} for {:#x}, cycles {} for {}, memory {}, surroundings {}\n{:#?}",
        a.m.pc,
        b.m.pc,
        a.m.cycles,
        b.m.cycles,
        if a.m.spaces == b.m.spaces { "same" } else { "differs" },
        if a.world == b.world { "same" } else { "differ" },
        a.code
    )
}
