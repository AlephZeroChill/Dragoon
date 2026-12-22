//! Merged checks on small regions full of accesses that nearly fit together. A region with merged checks must do what the
//! same one without them does. If a check fails, it must have done exactly what comes before that point.

use dragoon_ir::checks::merge;
use dragoon_ir::eval::{Exit, Host, Machine, Memory, Slow, run};
use dragoon_ir::guest::*;
use dragoon_ir::ir::*;
use dragoon_ir::verify::verify;
use dragoon_ir::{Builder, Function, Guest};

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ z >> 31) % n
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

/// Pointers: r0 to r2 into the first space, r3 to r5 into the second, r6 to r8 into the third, which repeats everywhere
/// and takes any address. The rest hold data and the loop's counter.
const DATA: [Reg; 2] = [Reg(9), Reg(10)];
const COUNT: Reg = Reg(11);
const SIZE: [u64; 3] = [0x400, 0x200, 0x200];
const START: [u64; 3] = [0x8000_0000, 0xffff_ffff_8000_0000, 0];
const TABLES: [(u8, u8); 3] = [(4, 6), (5, 5), (4, 5)];
const OPEN: usize = 2;

fn guest() -> Guest {
    let ty = |i| if matches!(i, 3..6 | 10) { Type::I64 } else { Type::I32 };
    let reg = |i: u32| RegDesc { name: format!("r{i}"), ty: ty(i), offset: i * 8 };
    let table = |shift| Some(ByteMap { base: Base::State, offset: 0, shift });
    let space = |i: usize, addr: Type| Space {
        name: format!("m{i}"),
        addr,
        check_mask: if i == OPEN { 0 } else { addr.cut(!(SIZE[i] - 1)) },
        check_value: START[i],
        offset_mask: SIZE[i] - 1,
        storage: Storage::Bytes,
        unaligned: i == OPEN,
        dirty: table(TABLES[i].0),
        protect: table(TABLES[i].1),
    };
    Guest {
        regs: (0..12).map(reg).collect(),
        spaces: vec![space(0, Type::I32), space(1, Type::I64), space(2, Type::I32)],
        helpers: vec![Helper { name: "h".into(), params: vec![], ret: None, writes: vec![Reg(1), Reg(4)] }],
    }
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Load(Access, Reg, i32),
    Store(Access, Reg, i32),
    /// The first becomes the second plus or minus a constant. The sum may be cut to 32 bits.
    Move(Reg, Reg, Bin, u64, bool),
    Set(Reg, u64),
    Call,
}

/// A program has few different `offsets`, so that its accesses come close to each other.
fn step(rng: &mut Rng, offsets: [i32; 3]) -> Step {
    let space = rng.below(3) as u8;
    let reg = |rng: &mut Rng| Reg(u16::from(space) * 3 + rng.pick(&[0, 0, 0, 1, 2]));
    let near = |rng: &mut Rng| rng.pick(&offsets);
    match rng.below(24) {
        0 | 1 => Step::Move(
            reg(rng),
            reg(rng),
            rng.pick(&[Bin::Add, Bin::Sub]),
            near(rng) as u64,
            space == 1 && !rng.one_in(3),
        ),
        2 | 3 => Step::Set(reg(rng), START[space as usize] + rng.pick(&[0, 8, 32, SIZE[space as usize] - 4])),
        4 => Step::Call,
        k => {
            let bytes = rng.pick(&[1, 2, 4, 4, 8]);
            let acc = Access { space: SpaceId(space), bytes, big: true, signed: false };
            if k < 12 { Step::Load(acc, reg(rng), near(rng)) } else { Step::Store(acc, reg(rng), near(rng)) }
        }
    }
}

/// Six blocks: one, a choice of two, one, perhaps back to the first, and perhaps one that both lead to.
struct Program {
    blocks: [Vec<Step>; 5],
    again: bool,
    sync: bool,
}

impl Program {
    /// With `polls`, the region can stop before every instruction, and says so by the deadline.
    fn region(&self, g: &Guest, polls: bool) -> Function {
        let mut b = Builder::new(g, 0);
        let blocks: [Block; 5] = std::array::from_fn(|_| b.block());
        if self.sync {
            blocks.iter().for_each(|&x| b.reload(x));
        }
        let mut pc = 0;
        b.jump(blocks[0]);
        for (i, steps) in self.blocks.iter().enumerate() {
            b.switch(blocks[i]);
            if i == 0 && !polls {
                b.poll();
            }
            for s in steps {
                pc += 4;
                b.at(pc);
                if polls {
                    b.poll();
                }
                self.step(&mut b, *s);
                b.cycles(1);
            }
            pc += 4;
            b.at(pc);
            if polls {
                b.poll();
            }
            // Which way to go depends on the counter, which is different every time round.
            let n = b.read(COUNT);
            let zero = b.iconst(Type::I32, 0);
            // Every instruction counts a cycle, so that the counter says where a region stopped.
            let end = |b: &mut Builder| {
                b.cycles(1);
                if self.sync {
                    b.sync();
                }
            };
            match i {
                0 => {
                    let odd = b.bin_imm(Bin::And, n, 1);
                    let odd = b.cmp(Cmp::Ne, odd, zero);
                    end(&mut b);
                    b.branch(odd, blocks[1], blocks[2]);
                }
                1 | 2 => {
                    end(&mut b);
                    b.jump(blocks[3]);
                }
                3 if self.again => {
                    let n = b.bin_imm(Bin::Sub, n, 1);
                    b.write(COUNT, n);
                    let more = b.cmp(Cmp::Ne, n, zero);
                    end(&mut b);
                    let (back, on) = (b.block(), b.block());
                    b.branch(more, back, on);
                    b.switch(back);
                    b.jump(blocks[0]);
                    b.switch(on);
                    b.jump(blocks[4]);
                }
                3 => {
                    end(&mut b);
                    b.jump(blocks[4]);
                }
                _ => b.leave(Leave::Jump),
            }
        }
        b.finish()
    }

    fn step(&self, b: &mut Builder, s: Step) {
        let data = |bytes: u8| if bytes == 8 { DATA[1] } else { DATA[0] };
        match s {
            Step::Load(acc, r, offset) => {
                let (base, to) = (b.read(r), data(acc.bytes));
                let v = b.load(acc, if acc.bytes == 8 { Type::I64 } else { Type::I32 }, base, offset);
                b.write(to, v);
            }
            Step::Store(acc, r, offset) => {
                let (base, v) = (b.read(r), b.read(data(acc.bytes)));
                b.store(acc, base, offset, v);
            }
            Step::Move(to, from, op, by, cut) => {
                let v = b.read(from);
                let v = if cut {
                    let v = b.cast(Cast::Trunc, Type::I32, v);
                    let v = b.bin_imm(op, v, Type::I32.cut(by));
                    b.cast(Cast::SExt, Type::I64, v)
                } else {
                    let by = b.ty(v).cut(by);
                    b.bin_imm(op, v, by)
                };
                b.write(to, v);
            }
            Step::Set(r, x) => {
                let v = b.iconst(if r.0 / 3 == 1 { Type::I64 } else { Type::I32 }, x);
                b.write(r, v);
            }
            Step::Call => _ = b.call(HelperId(0), &[]),
        }
    }
}

/// Handlers that only write down what they see.
#[derive(Default, PartialEq, Debug)]
struct Log(Vec<(u64, u64)>);

impl Host for Log {
    fn load(&mut self, m: &mut Machine, _: Access, addr: u64) -> Slow<u64> {
        self.0.push((addr, m.pc));
        Slow::Resume(addr & 0xff)
    }
    fn store(&mut self, _: &mut Machine, _: Access, addr: u64, value: u64) -> Slow<()> {
        self.0.push((addr, value));
        Slow::Resume(())
    }
    fn call(&mut self, m: &mut Machine, _: HelperId, _: &[u64]) -> u64 {
        self.0.push((m.regs[1], m.regs[4]));
        m.regs[1] = START[0] + (m.regs[1].wrapping_add(20) & (SIZE[0] - 4));
        m.regs[4] = START[1] + (m.regs[4].wrapping_add(20) & (SIZE[1] - 4));
        0
    }
    fn assumed(&mut self, _: u64) -> u64 {
        unreachable!()
    }
}

/// Pointers mostly to plain memory, often near its ends, and memory of which some is protected.
fn machine(rng: &mut Rng) -> Machine {
    let pointer = |rng: &mut Rng, i: usize| {
        let at = match rng.below(4) {
            0 => rng.below(32),
            1 => SIZE[i] - rng.below(24),
            _ => rng.below(SIZE[i]),
        };
        let at = if rng.one_in(4) { at } else { at & !7 };
        let junk = match i {
            1 if rng.one_in(6) => 1 << (32 + rng.below(32)),
            OPEN => rng.below(1 << 23) * SIZE[2],
            _ => 0,
        };
        (START[i] + at) ^ junk
    };
    let mut regs: Vec<u64> = (0..9).map(|r| pointer(rng, r / 3)).collect();
    regs.extend([rng.below(1 << 32), rng.below(u64::MAX), 1 + rng.below(4)]);
    let spaces = (0..3).map(|i| {
        let (spare, (dirty, protect)) = (u64::from(i == OPEN), TABLES[i]);
        let mut m = Memory {
            bytes: (0..SIZE[i] + spare * 8).map(|_| rng.below(256) as u8).collect(),
            dirty: vec![0; ((SIZE[i] >> dirty) + spare) as usize],
            protect: (0..(SIZE[i] >> protect) + spare).map(|_| rng.one_in(12).into()).collect(),
        };
        if i == OPEN {
            m.protect[15] = 1;
        }
        m
    });
    let spaces = spaces.collect();
    Machine { regs, pc: 0, next: None, cycles: 0, deadline: 1 << 40, spaces }
}

#[test]
fn merged_checks_change_nothing() {
    let g = guest();
    let checked = |f: Function| {
        verify(&g, &f).unwrap_or_else(|e| panic!("{e}\n{}", f.display(&g)));
        f
    };
    let (mut known, mut passed, mut failed) = (0, 0, 0);
    for seed in 0..20_000 {
        let mut rng = Rng(seed);
        let offsets = std::array::from_fn(|_| rng.pick(&[0, 4, 8, 12, 16, 2, 6, 1, 40, 72, -4, -8, -20]));
        let blocks = std::array::from_fn(|_| (0..rng.below(7)).map(|_| step(&mut rng, offsets)).collect());
        let p = Program { blocks, again: rng.one_in(2), sync: rng.one_in(2) };
        let (plain, slow) = (checked(p.region(&g, false)), checked(p.region(&g, true)));
        let mut merged = p.region(&g, false);
        if !merge(&g, &mut merged) {
            continue;
        }
        let merged = checked(merged);
        let sure =
            |i: &&Inst| matches!(i.op, Op::Load { known: Known::Fast, .. } | Op::Store { known: Known::Fast, .. });
        known += merged.insts.iter().filter(sure).count();
        for _ in 0..12 {
            let start = machine(&mut rng);
            let (mut got, mut log) = (start.clone(), Log::default());
            let how = run(&g, &merged, &mut got, &mut log);
            let (mut want, mut wanted) = (start.clone(), Log::default());
            if how == Exit::Check {
                failed += 1;
                // The other one stops after as many instructions, unless that is none at all.
                if got.cycles > 0 {
                    want.deadline = got.cycles - 1;
                    assert_eq!(run(&g, &slow, &mut want, &mut wanted), Exit::Deadline);
                    want.deadline = got.deadline;
                }
            } else {
                passed += 1;
                assert_eq!(how, run(&g, &plain, &mut want, &mut wanted));
            }
            for (a, b) in got.spaces.iter_mut().zip(&want.spaces) {
                assert!(a.dirty.iter().zip(&b.dirty).all(|(a, b)| a >= b), "seed {seed}: a mark is missing");
                a.dirty.clone_from(&b.dirty);
            }
            let same = (&got.regs, got.cycles, &got.spaces) == (&want.regs, want.cycles, &want.spaces);
            assert!(same && log == wanted, "seed {seed}: {how:?} at {:x}\n{}", got.pc, merged.display(&g));
            assert!(got.pc == want.pc || got.cycles == 0, "seed {seed}: at {:x}, not {:x}", got.pc, want.pc);
        }
    }
    println!("{known} accesses need no check; {passed} runs passed, {failed} left at a check");
    assert!(known > 20_000 && passed > 50_000 && failed > 50_000);
}
