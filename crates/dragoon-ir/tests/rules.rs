//! The printed form, and the verifier against regions broken one rule at a time.

use dragoon_ir::eval::{Exit, Host, Machine, Slow, run};
use dragoon_ir::guest::*;
use dragoon_ir::ir::*;
use dragoon_ir::verify::verify;
use dragoon_ir::{Builder, Function, Guest};

const BE32: Access = Access { space: SpaceId(0), bytes: 4, big: true, signed: false };

fn guest() -> Guest {
    let reg = |i: u32| RegDesc { name: format!("r{i}"), ty: Type::I32, offset: i * 4 };
    let ram = Space {
        name: "ram".into(),
        addr: Type::I32,
        check_mask: 0xff80_0000,
        check_value: 0x8000_0000,
        offset_mask: 0x7f_ffff,
        storage: Storage::Bytes,
        unaligned: false,
        guarded: false,
        dirty: None,
        protect: None,
    };
    Guest { regs: (0..8).map(reg).collect(), spaces: vec![ram], helpers: vec![] }
}

/// `do { r4 += r5; r5 = r3[4]; r3 += 1 } while (r3 != r6)`, three instructions and a branch.
fn sum(g: &Guest) -> Function {
    let (r3, r4, r5, r6) = (Reg(3), Reg(4), Reg(5), Reg(6));
    let mut b = Builder::new(g, 0x8000_1000);
    let (top, again, done) = (b.block(), b.block(), b.block());
    b.jump(top);
    b.switch(top);
    let (x, y) = (b.read(r4), b.read(r5));
    let v = b.bin(Bin::Add, x, y);
    b.write(r4, v);
    b.cycles(1);
    b.at(0x8000_1004);
    let p = b.read(r3);
    let v = b.load(BE32, Type::I32, p, 16);
    b.write(r5, v);
    b.cycles(1);
    b.at(0x8000_1008);
    let p = b.bin_imm(Bin::Add, p, 4);
    b.write(r3, p);
    b.cycles(1);
    b.at(0x8000_100c);
    let end = b.read(r6);
    let more = b.cmp(Cmp::Ne, p, end);
    b.cycles(1);
    b.branch(more, again, done);
    b.switch(again);
    b.at(0x8000_1000);
    b.poll();
    b.jump(top);
    b.switch(done);
    b.at(0x8000_1010);
    b.leave(Leave::Jump);
    b.finish()
}

/// Two instructions, `r4 += r5` and `r4 += 1`. The guest may come to either.
fn two(g: &Guest) -> Function {
    let r4 = Reg(4);
    let mut b = Builder::new(g, 0x8000_1000);
    let (first, second) = (b.block(), b.block());
    b.enter(&[(0x8000_1000, first), (0x8000_1004, second)]);
    b.switch(first);
    b.at(0x8000_1000);
    let (x, y) = (b.read(r4), b.read(Reg(5)));
    let v = b.bin(Bin::Add, x, y);
    b.write(r4, v);
    b.cycles(1);
    b.sync();
    b.jump(second);
    b.switch(second);
    b.at(0x8000_1004);
    let x = b.read(r4);
    let v = b.bin_imm(Bin::Add, x, 1);
    b.write(r4, v);
    b.cycles(1);
    b.at(0x8000_1008);
    b.leave(Leave::Jump);
    b.finish()
}

/// For regions that never ask the emulator for anything.
struct Nobody;

impl Host for Nobody {
    fn load(&mut self, _: &mut Machine, _: Access, _: u64) -> Slow<u64> {
        unreachable!()
    }
    fn store(&mut self, _: &mut Machine, _: Access, _: u64, _: u64) -> Slow<()> {
        unreachable!()
    }
    fn call(&mut self, _: &mut Machine, _: HelperId, _: &[u64]) -> u64 {
        unreachable!()
    }
    fn assumed(&mut self, _: u64) -> u64 {
        unreachable!()
    }
}

#[test]
fn a_region_runs_from_the_entry_for_the_pc() {
    let g = guest();
    let f = two(&g);
    for (pc, r4, cycles) in [(0x8000_1000, 16, 2), (0x8000_1004, 11, 1)] {
        let regs = vec![0, 0, 0, 0, 10, 5, 0, 0];
        let mut m = Machine { regs, pc, next: None, cycles: 0, deadline: 100, spaces: vec![] };
        assert_eq!(run(&g, &f, &mut m, &mut Nobody), Exit::Left(Leave::Jump));
        assert_eq!((m.pc, m.regs[4], m.cycles), (0x8000_1008, r4, cycles));
    }
}

#[test]
fn the_specification_shows_what_is_printed() {
    let g = guest();
    for f in [sum(&g), two(&g)] {
        verify(&g, &f).unwrap();
        let text = f.display(&g).to_string();
        let spec = include_str!("../../../docs/ir.md");
        assert!(spec.contains(&text), "docs/ir.md should contain:\n{text}");
    }
}

/// The processor may take tiny numbers for zero when the region runs, but not when it is compiled.
#[test]
fn tiny_numbers_are_not_folded() {
    let g = guest();
    let mut b = Builder::new(&g, 0x8000_1000);
    // Normal numbers, then a large subnormal, the smallest normal one and both signs.
    for (ty, normal, tiny) in [
        (Type::I32, [0x3f80_0000, 0x0080_0001], [0x007f_ffff, 0x0080_0000, 0x8000_0001]),
        (Type::I64, [0x3ff0 << 48, (0x10 << 48) + 1], [(0x10 << 48) - 1, 0x10 << 48, 1 << 63 | 1]),
    ] {
        let one = b.iconst(ty, normal[0]);
        for (x, known) in normal.map(|x| (x, true)).into_iter().chain(tiny.map(|x| (x, false))) {
            let a = b.iconst(ty, x);
            let other = if ty == Type::I32 { Type::I64 } else { Type::I32 };
            let mut all = [Bin::FAdd, Bin::FSub, Bin::FMul, Bin::FDiv].map(|op| b.bin(op, a, one)).to_vec();
            all.extend([Cmp::FEq, Cmp::FLt, Cmp::FLe].map(|op| b.cmp(op, one, a)));
            all.extend([Un::FSqrt, Un::FNearest, Un::FTrunc, Un::FCeil, Un::FFloor].map(|op| b.un(op, a)));
            all.push(b.fma(true, one, one, a));
            for (i, v) in all.into_iter().enumerate() {
                assert_eq!(b.constant(v).is_some(), known, "operation {i} on {x:#x}");
            }
            let v = b.cast(Cast::FToF, other, a);
            assert_eq!(b.constant(v).is_some(), known, "converting {x:#x}");
        }
        // Results that are tiny, though the operands are not.
        let (least, half) = (b.iconst(ty, normal[1]), if ty == Type::I32 { 0x3f00_0000 } else { 0x3fe0 << 48 });
        let half = b.iconst(ty, half);
        let v = b.bin(Bin::FMul, least, half);
        assert_eq!(b.constant(v), None);
        let next = b.iconst(ty, normal[1] + 1);
        let v = b.fma(true, one, least, next);
        assert_eq!(b.constant(v), None);
    }
}

#[test]
fn the_verifier_rejects_broken_regions() {
    let g = guest();
    let find = |f: &Function, want: fn(&Op) -> bool| f.insts.iter().position(|i| want(&i.op)).unwrap();
    let load = |f: &Function| find(f, |o| matches!(o, Op::Load { .. }));
    let map = |f: &Function, s: Snap| f.snaps[s.0 as usize].map as usize;
    type Break<'a> = &'a dyn Fn(&mut Function);
    let cases: &[(&str, Break)] = &[
        ("used where it may not be defined", &|f| f.blocks[1].insts.reverse()),
        ("is not defined", &|f| _ = f.blocks[1].insts.remove(0)),
        ("placed twice", &|f| {
            let v = f.blocks[1].insts[0];
            f.blocks[2].insts.push(v);
        }),
        ("wrong argument count", &|f| f.blocks[0].term.edges_mut().for_each(|e| _ = e.args.pop())),
        ("wrong type for v", &|f| {
            let v = f.insts.iter().position(|i| i.ty == Some(Type::I1)).unwrap();
            f.blocks[2].term.edges_mut().for_each(|e| e.args[0] = Value(v as u32));
        }),
        ("result type", &|f| {
            let i = find(f, |o| matches!(o, Op::Bin(..)));
            f.insts[i].ty = Some(Type::I64);
        }),
        ("constant does not fit", &|f| {
            let i = find(f, |o| matches!(o, Op::Const(_)));
            f.insts[i].op = Op::Const(1 << 32);
        }),
        ("bad access size", &|f| {
            let i = load(f);
            if let Op::Load { acc, .. } = &mut f.insts[i].op {
                acc.bytes = 3;
            }
        }),
        ("value too narrow", &|f| {
            let i = load(f);
            if let Op::Load { acc, .. } = &mut f.insts[i].op {
                acc.bytes = 8;
            }
        }),
        ("registers out of order", &|f| {
            let m = map(f, Snap(f.snaps.len() as u32 - 1));
            f.maps[m].reverse();
        }),
        ("does not list r3, which is dirty", &|f| {
            let m = map(f, Snap(f.snaps.len() as u32 - 1));
            f.maps[m].remove(0);
        }),
        ("reads a dirty register", &|f| {
            f.insts.push(Inst { op: Op::Get(Reg(4)), ty: Some(Type::I32) });
            let v = Value(f.insts.len() as u32 - 1);
            f.blocks[2].insts.push(v);
        }),
        ("never polls", &|f| f.blocks[2].insts.clear()),
        ("edge to b0", &|f| f.blocks[2].term.edges_mut().for_each(|e| e.to = Block(0))),
        ("unreachable", &|f| {
            let t = f.blocks[3].term.clone();
            f.blocks.push(BlockData { params: vec![], insts: vec![], term: t });
        }),
    ];
    let entries: &[(&str, Break)] = &[
        ("is not the first", &|f| f.blocks[2].term = f.blocks[0].term.clone()),
        ("an exit before the entries", &|f| {
            let m = map(f, Snap(0));
            f.maps[m].clear();
            f.snaps[0].cycles = 0;
            f.insts.push(Inst { op: Op::Poll { exit: Snap(0) }, ty: None });
            let v = Value(f.insts.len() as u32 - 1);
            f.blocks[0].insts.push(v);
        }),
        ("the first entry has another pc", &|f| f.entry += 4),
        ("two entries with the same pc", &|f| {
            if let Term::Enter(all) = &mut f.blocks[0].term {
                all[1].0 = all[0].0;
            }
        }),
        ("reads a dirty register", &|f| {
            // One way into the second block no longer brings the state up to date.
            let i = find(f, |o| matches!(o, Op::Sync { .. }));
            (f.insts[i].op, f.snaps[0].cycles) = (Op::Poll { exit: Snap(0) }, 0);
        }),
    ];
    let cases = cases.iter().map(|c| (c, sum as fn(&Guest) -> Function));
    for ((want, break_it), whole) in cases.chain(entries.iter().map(|c| (c, two as _))) {
        let mut f = whole(&g);
        verify(&g, &f).unwrap();
        break_it(&mut f);
        let got = verify(&g, &f).expect_err(want);
        assert!(got.contains(want), "wanted {want:?}, got {got:?}");
    }
}
