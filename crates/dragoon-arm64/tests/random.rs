//! Random programs: the evaluator and compiled code against the interpreter, which shares nothing with the decoder.
//!
//! `cargo test -p dragoon-arm64 --test random`. `SEED=n` runs one program and shows it, `COUNT=n` runs so many.

#![allow(unsafe_code)]

mod machine;
mod modules;
mod words;

use dragoon_arm64::{FlagsAt, INTERPRET, NOTHING, Step};
use dragoon_ir::eval;
use dragoon_ir::hash::Map;
use dragoon_ir::ir::Leave;
use dragoon_ir::{Around, Live, Shape};
use dragoon_runtime::Why;
use dragoon_testing::Rng;
use machine::*;
use modules::Modules;
use std::collections::BTreeMap;
use std::rc::Rc;
use words::*;

const CODE: u64 = 0x71_0000_1000;

fn state(rng: &mut Rng, ram: &Ram) -> State {
    let middle = ram.start() + SIZE as u64 / 2;
    let x = std::array::from_fn(|_| match rng.below(8) {
        // Addresses, distances, and any number.
        0..4 => middle + (rng.below(0x1000) & if rng.below(2) == 0 { !15 } else { !0 }),
        4 => rng.below(0x800).wrapping_sub(0x400),
        _ => integer(rng),
    });
    State {
        v: std::array::from_fn(|_| vector(rng)),
        x,
        sp: middle + (rng.below(0x100) << 4),
        flags: std::array::from_fn(|_| rng.below(2) as u8),
        control: 0,
        status: rng.any() as u32,
        thread: rng.any(),
        thread_read_only: rng.any(),
        exclusive: NOTHING,
        value: [rng.any(), 0],
        pc: CODE,
        next: 0,
        cycles: 0,
        deadline: rng.below(60),
    }
}

/// Any instruction, but not everything that an access or a branch may do.
fn any(rng: &mut Rng, s: &State) -> u32 {
    // A register with such a number.
    let one = |rng: &mut Rng, good: &dyn Fn(u64) -> bool| {
        let first = rng.below32(31);
        (0..31).map(|i| (first + i) % 31).find(|&r| good(s.x[r as usize]))
    };
    if near(s.x[30]) && rng.below(8) == 0 {
        // Back from a function, through any register, or another address to go back to.
        let n = if rng.below(2) == 0 { 30 } else { one(rng, &near).unwrap() };
        return if rng.below(4) != 0 { 0xd65f_0000 | n << 5 } else { 0x9100_03de | rng.below32(4) << 12 };
    }
    match rng.below(20) {
        0 => {
            // To an instruction nearby.
            let w = word(rng, BRANCHES);
            let by = rng.below32(24).wrapping_sub(8);
            match w >> 24 & 0x7f {
                0x14..0x18 => w & 0xfc00_0000 | by & 0x3ff_ffff,
                0x34 | 0x35 | 0x54 => w & 0xff00_001f | (by & 0x7_ffff) << 5,
                0x36 | 0x37 => w & 0xfff8_001f | (by & 0x3fff) << 5,
                _ => w,
            }
        }
        1..6 => word(rng, ACCESSES),
        6 => {
            // Exclusives of one register.
            let w = rng.any() as u32 & 0xc040_83ff | 0x0800_7c00;
            if w >> 22 & 1 != 0 { w | 31 << 16 } else { w | rng.below32(31) << 16 }
        }
        7 => {
            // Special registers, barriers and hints.
            let r = rng.below32(32);
            rng.pick(&[
                0xd53b_d040 | r,
                0xd53b_d060 | r,
                0xd51b_d040 | r,
                0xd53b_4400 | r,
                0xd53b_4420 | r,
                0xd51b_4420 | r,
                0xd53b_4200 | r,
                0xd51b_4200 | r,
                0xd503_3bbf,
                0xd503_3a9f,
                0xd503_3fdf,
                0xd503_3f5f,
                0xd503_201f,
            ])
        }
        8 => {
            // Something with a number that random instructions seldom use.
            let lowest = |x: u64| x << 32 == 1 << 63;
            let r = rng.below32(31);
            match rng.below(5) {
                // The address of an instruction nearby, and a jump or a call there.
                0 | 1 => 0x1000_0000 | (rng.below32(24).wrapping_sub(8) & 0x7_ffff) << 5 | r,
                2 => one(rng, &near).map_or(0xd503_201f, |n| 0xd61f_0000 | (rng.below32(3) / 2) << 21 | n << 5),
                // The lowest number of 32 or 64 bits, and a sum with it.
                3 => 0x52b0_0000 | rng.pick(&[0, 0x8040_0000]) | r,
                _ => one(rng, &|x| x << 1 == 0 && x != 0 || lowest(x)).map_or(0xd503_201f, |m| {
                    let wide = u32::from(!lowest(s.x[m as usize]));
                    0x2b00_001f | wide << 31 | rng.below32(2) << 30 | m << 16 | r << 5
                }),
            }
        }
        _ => word(rng, KINDS),
    }
}

/// The interpreter's side of a run.
struct Reference {
    s: State,
    memory: Rc<Copy>,
}

/// `cmp` of two registers.
const CMP: u32 = 0xeb00_001f;

impl Reference {
    /// Runs an instruction. False if the guest polls after it and the deadline has passed.
    fn step(&mut self, w: u32) -> bool {
        let from = self.s.pc;
        assert_eq!(self.s.step(&*self.memory, w), Step::Done);
        let computed = w & 0xff9f_fc1f == 0xd61f_0000;
        // Taken branches go somewhere else, or to themselves.
        let branch = w >> 26 & 31 == 5 || w >> 25 & 63 == 0x1a || w >> 25 & 63 == 0x1b || w >> 24 == 0x54;
        !(computed || branch && self.s.pc <= from) || self.s.cycles <= self.s.deadline
    }
}

/// Whether nobody has flags after this instruction: a call or a return.
fn drops_flags(w: u32) -> bool {
    w >> 26 == 0x25 || w & 0xffbf_fc1f == 0xd61f_0000 && w >> 21 & 3 != 0 || w & 0xffff_fc1f == 0xd63f_0000
}

fn near(pc: u64) -> bool {
    pc.wrapping_sub(CODE - 0x100) < 0x400 && pc.is_multiple_of(4)
}

/// A program that runs from this state without surprises, or nothing if there was one. Unless they may, no function gets flags
/// from its caller or the other way round.
fn program(rng: &mut Rng, ram: &Ram, start: &State, flags: FlagsAt) -> Option<Map<u64, u32>> {
    let mut code = Map::default();
    let mut r = Reference { s: *start, memory: Copy::new(ram).into() };
    let length = 1 + rng.below(24) as usize;
    let mut compare = false;
    loop {
        let pc = r.s.pc;
        let known = code.get(&pc).copied();
        if known.is_none() && code.len() >= length {
            return Some(code);
        }
        let w = match known {
            Some(w) => {
                if compare && w & 0xffe0_fc1f != CMP {
                    return None;
                }
                w
            }
            None if compare => CMP | rng.below32(32) << 16 | rng.below32(32) << 5,
            None => loop {
                let w = any(rng, &r.s);
                // Two loads into one register, and a base that is loaded or stored as well, are not defined.
                let [t, n, t2] = [0, 5, 10].map(|i| w >> i & 31);
                let pair = w & 0x3a00_0000 == 0x2800_0000;
                let moves = w & 0x3a80_0000 == 0x2880_0000 || w & 0x3b20_0400 == 0x3800_0400;
                let defined = !(pair && w >> 22 & 1 != 0 && t == t2)
                    && !(moves && w >> 26 & 1 == 0 && (t == n || pair && t2 == n) && n != 31)
                    && !(w & 0x3f40_0000 == 0x0800_0000 && [t, n].contains(&(w >> 16 & 31)));
                r.memory.keep();
                let mut next = r.s;
                let known = defined && next.step(&*r.memory, w) == Step::Done && !r.memory.outside.get();
                r.memory.undo();
                if known && near(next.pc) {
                    break w;
                }
            },
        };
        code.insert(pc, w);
        compare = flags == FlagsAt::Functions && drops_flags(w);
        let more = r.step(w);
        if r.memory.outside.get() || !near(r.s.pc) {
            // A loop has changed its address or its target.
            return None;
        }
        if !more {
            return Some(code);
        }
    }
}

fn sorted<'a>(pcs: impl Iterator<Item = &'a u64>) -> Vec<u64> {
    let mut all: Vec<_> = pcs.copied().collect();
    all.sort_unstable();
    all
}

struct Seen {
    /// Instructions left to the interpreter, by their upper bits.
    left: BTreeMap<u32, (u32, u64)>,
    instructions: u64,
    regions: u64,
}

fn shape(rng: &mut Rng) -> Shape {
    let mut shape = Shape::BEST;
    if rng.below(4) == 0 {
        shape.follow = false;
    }
    if rng.below(4) == 0 {
        shape.entries = false;
        shape.live = [Live::Nowhere, Live::Loops, Live::Everywhere][rng.below(3) as usize];
    }
    if rng.below(4) == 0 {
        shape.size = 1 + rng.below(12) as usize;
    }
    if rng.below(4) == 0 {
        shape.inline = 0;
    }
    shape
}

/// Runs a random program in all ways. `show` prints it.
fn check(seed: u64, runner: &mut Runner, pristine: &[u8], seen: &mut Seen, show: bool) {
    let mut rng = Rng(seed);
    let flags = [FlagsAt::Functions, FlagsAt::Calls, FlagsAt::Ends][rng.below(3) as usize];
    let linked = rng.below(4) == 0;
    let (start, Modules { code, data, switches }) = loop {
        runner.ram.0.copy_from_slice(pristine);
        let mut start = state(&mut rng, &runner.ram);
        // Not by the seed's lowest bits: each thread has some of those, and its own kind of marks.
        if linked {
            let modules = Modules::new(&mut rng, &mut runner.ram, &mut start);
            break (start, modules);
        }
        if let Some(code) = program(&mut rng, &runner.ram, &start, flags) {
            break (start, Modules { code, ..Modules::default() });
        }
    };
    // Some code has a region already, and some is wanted.
    let (all, few, some) = (sorted(code.keys()), rng.below(3) == 0, rng.below(4));
    let part = rng.any();
    let taken = |pc: u64| few && (pc ^ part).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 61 == 0;
    let wanted: Vec<u64> = (0..some).map(|_| all[rng.below(all.len() as u64) as usize]).collect();
    let around = Around { taken: &taken, wanted: &wanted };
    let listing = || {
        let mut all: Vec<_> = code.iter().collect();
        all.sort();
        all.iter().map(|(pc, w)| format!("{pc:x}: {w:08x}\n")).collect::<String>()
    };
    if show {
        println!("{flags:?}, {start:x?}\n{}", listing());
    }
    let shape = shape(&mut rng);
    let mut reference = Reference { s: start, memory: Copy::new(&runner.ram).into() };
    let mut s = start;
    loop {
        let f = runner.lift_in(&code, &around, &data, s.pc, shape, flags);
        for (_, cases) in switches.iter().filter(|(at, _)| f.code.contains(at)) {
            let known = |to| f.entries().contains(to) || f.onward.contains(to);
            assert!(cases.iter().all(known), "SEED={seed}: a case is missing");
        }
        if show {
            println!("{}", f.display(&runner.guest));
        }
        let from = s;
        let (how, evaluated, eval::Memory { bytes, dirty, .. }) = runner.evaluate(&f, &s);
        let region = runner.compile(&f);
        let why = runner.run(&region, &mut s);
        seen.regions += 1;
        let memory = reference.memory.clone();
        let fail = |what: &str, want: &State, got: &State| -> ! {
            let there = memory.bytes.borrow();
            let differ = (0..SIZE).find(|&i| there[i] != bytes[i] || bytes[i] != runner.ram.0[i]).map(|i| {
                let at = memory.start + i as u64;
                format!("[{at:#x}]: {:#x}, evaluated {:#x}, compiled {:#x}", there[i], bytes[i], runner.ram.0[i])
            });
            panic!(
                "SEED={seed} {what}, {how:?} and {why:?}, {flags:?}, {shape:?}\n{}\n{}\nfrom {:x?}\n{}\n{}",
                differences(want, got),
                differ.unwrap_or_default(),
                from,
                listing(),
                f.display(&runner.guest)
            )
        };
        // The reference comes along.
        let mut more = true;
        memory.keep();
        while more && reference.s.cycles < evaluated.cycles {
            let Some(&w) = code.get(&reference.s.pc) else { fail("ran too far", &reference.s, &evaluated) };
            more = reference.step(w);
            seen.instructions += 1;
        }
        let mut want = reference.s;
        if flags != FlagsAt::Ends {
            want.flags = evaluated.flags;
        }
        if want != evaluated || bytes != *reference.memory.bytes.borrow() {
            fail("wrong IR", &want, &evaluated);
        }
        if evaluated != s || bytes != runner.ram.0 {
            fail("wrong machine code", &evaluated, &s);
        }
        if let Some(m) = &runner.marks {
            let missing = memory.written().into_iter().flatten().find(|&at| !m.cover(at));
            if let Some(at) = missing {
                fail(&format!("no mark for {:#x}", memory.start + at as u64), &want, &s);
            }
            if dirty != m.table[1..] {
                fail(&format!("marked {:?}, but evaluated {dirty:?}", &m.table[1..]), &evaluated, &s);
            }
        }
        match (how, why) {
            (eval::Exit::Deadline, Why::Deadline) if !more => return,
            _ if !more => fail("missed the deadline", &want, &s),
            (eval::Exit::Left(a), Why::Left(b)) if a == b => match a {
                Leave::Stop(reason) => {
                    assert_eq!(reason, INTERPRET);
                    let w = code[&s.pc];
                    let left = seen.left.entry(w & 0xffe0_fc00).or_insert((w, 0));
                    left.1 += 1;
                    // The interpreter works on the real memory here.
                    let memory = Copy::new(&runner.ram);
                    assert_eq!(s.step(&memory, w), Step::Done);
                    runner.ram.0.copy_from_slice(&memory.bytes.borrow());
                    if !reference.step(w) {
                        return;
                    }
                }
                _ if !code.contains_key(&s.pc) => return,
                _ => {}
            },
            _ => fail("left for another reason", &want, &s),
        }
    }
}

fn programs(count: u64, first: u64) -> Seen {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get() as u64 / 2).clamp(1, 12);
    let all = std::sync::Mutex::new(Seen { left: BTreeMap::new(), instructions: 0, regions: 0 });
    std::thread::scope(|scope| {
        for t in 0..threads {
            let all = &all;
            scope.spawn(move || {
                let mut runner = Runner::new(first % 1000 * 16 + t, t & 2 != 0);
                let mut rng = Rng(7);
                let pristine: Vec<u8> = (0..SIZE / 16).flat_map(|_| vector(&mut rng).to_le_bytes()).collect();
                let mut seen = Seen { left: BTreeMap::new(), instructions: 0, regions: 0 };
                for seed in (first..first + count).filter(|s| s % threads == t) {
                    check(seed, &mut runner, &pristine, &mut seen, false);
                }
                let mut all = all.lock().unwrap();
                all.instructions += seen.instructions;
                all.regions += seen.regions;
                for (k, (w, n)) in seen.left {
                    all.left.entry(k).or_insert((w, 0)).1 += n;
                }
            });
        }
    });
    all.into_inner().unwrap()
}

fn from_environment(name: &str) -> Option<u64> {
    std::env::var(name).ok().map(|x| x.parse().unwrap())
}

#[test]
fn random_programs() {
    if let Some(seed) = from_environment("SEED") {
        let mut rng = Rng(7);
        let pristine: Vec<u8> = (0..SIZE / 16).flat_map(|_| vector(&mut rng).to_le_bytes()).collect();
        let mut seen = Seen { left: BTreeMap::new(), instructions: 0, regions: 0 };
        // With all kinds of marks and none.
        return (0..10).for_each(|n| {
            check(seed, &mut Runner::new(20_010 + n, n & 4 != 0), &pristine, &mut seen, n == 0);
        });
    }
    let count = from_environment("COUNT").unwrap_or(27_000);
    let seen = programs(count, from_environment("FIRST").unwrap_or(0));
    println!("{} instructions in {} regions", seen.instructions, seen.regions);
    let mut left: Vec<_> = seen.left.values().collect();
    left.sort_by_key(|x| std::cmp::Reverse(x.1));
    left.iter().for_each(|(w, n)| println!("{w:08x} {n}"));
}
