//! Random toy programs: regions of every shape against the toy's own interpreter, stopped at random deadlines.

mod toy;

use std::collections::HashMap;
use toy::*;

#[test]
fn regions_match_the_interpreter() {
    let g = guest();
    let mut seen = Seen::default();
    for seed in 0..3000 {
        let mut rng = Rng(seed);
        let code = program(&mut rng);
        let mut want = Emu::new(&code, &mut rng);
        // Region size must not matter, down to one instruction per region.
        let sizes = [1, 1 + rng.below(12) as usize, 64];
        let mut got = sizes.map(|s| (s, want.clone(), HashMap::new()));
        for stop in 0..12 {
            let deadline = want.m.cycles + rng.below(400);
            want.m.deadline = deadline;
            want.interpret();
            for (size, emu, cache) in &mut got {
                emu.m.deadline = deadline;
                emu.regions(&g, *size, cache, &mut seen);
                let same = emu.m == want.m && emu.world == want.world;
                assert!(same, "seed {seed}, stop {stop}, region size {size}: {}", differences(emu, &want));
            }
        }
    }
    println!("{seen:?}");
    // The programs must keep reaching everything this test is for.
    for n in [seen.deadline, seen.guard, seen.slow, seen.left, seen.loops, seen.params] {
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
