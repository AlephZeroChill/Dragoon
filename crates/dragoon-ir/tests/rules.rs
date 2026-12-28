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
        margin: false,
        guarded: false,
        dirty: None,
        protect: None,
    };
    let helper =
        |name: &str, writes| Helper { name: name.into(), params: vec![Type::I32], ret: Some(Type::I32), writes };
    let helpers = vec![helper("ask", vec![Reg(1)]), helper("half", vec![])];
    Guest { regs: (0..8).map(reg).collect(), spaces: vec![ram], helpers, ..Default::default() }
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

/// `r4 = half(r5); if r3[0] == r5 { r3[0] = r4 }`, where `r5` then gets what was there.
fn exchange(g: &Guest) -> Function {
    let mut b = Builder::new(g, 0x8000_1000);
    let old = b.read(Reg(5));
    let new = b.compute(HelperId(1), &[old]);
    b.write(Reg(4), new);
    b.cycles(1);
    b.at(0x8000_1004);
    let base = b.read(Reg(3));
    let there = b.cas(BE32, base, old, new);
    b.write(Reg(5), there);
    b.cycles(1);
    b.at(0x8000_1008);
    b.leave(Leave::Jump);
    b.finish()
}

/// `r4 = r3 * r3 + r3` in double precision, rounded once to single. All numbers in the registers are single.
fn fused(g: &Guest) -> Function {
    let mut b = Builder::new(g, 0x8000_1000);
    let x = b.read(Reg(3));
    let x = b.cast(Cast::FWiden, Type::I64, x);
    let r = b.fma_single(false, x, x, x);
    b.write(Reg(4), r);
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
        let mut m = Machine { regs, pc, next: None, cycles: 0, deadline: 100, ..Default::default() };
        assert_eq!(run(&g, &f, &mut m, &mut Nobody), Exit::Left(Leave::Jump));
        assert_eq!((m.pc, m.regs[4], m.cycles), (0x8000_1008, r4, cycles));
    }
}

#[test]
fn the_specification_shows_what_is_printed() {
    let g = guest();
    for f in [sum(&g), two(&g), exchange(&g)] {
        verify(&g, &f).unwrap();
        let text = f.display(&g).to_string();
        let spec = include_str!("../../../docs/ir.md");
        assert!(spec.contains(&text), "docs/ir.md should contain:\n{text}");
    }
}

/// Only the emulator knows how the processor rounds when the region runs, and what it does with tiny numbers.
#[test]
fn floating_point_is_not_folded() {
    let g = guest();
    let mut b = Builder::new(&g, 0x8000_1000);
    for (ty, one) in [(Type::I32, 0x3f80_0000), (Type::I64, 0x3ff0 << 48)] {
        let a = b.iconst(ty, one);
        let other = if ty == Type::I32 { Type::I64 } else { Type::I32 };
        let mut all = [Bin::FAdd, Bin::FSub, Bin::FMul, Bin::FDiv].map(|op| b.bin(op, a, a)).to_vec();
        all.extend([Cmp::FEq, Cmp::FLt, Cmp::FLe, Cmp::FUn].map(|op| b.cmp(op, a, a)));
        all.extend([Un::FSqrt, Un::FNearest, Un::FTrunc, Un::FCeil, Un::FFloor].map(|op| b.un(op, a)));
        all.extend([Cast::FToF, Cast::SToF, Cast::FToS].map(|op| b.cast(op, other, a)));
        all.push(b.fma(true, a, a, a));
        for (i, v) in all.into_iter().enumerate() {
            assert_eq!(b.constant(v), None, "operation {i}");
        }
        // Copies are always the same.
        let v = b.cast(if ty == Type::I32 { Cast::FWiden } else { Cast::FCut }, other, a);
        assert_eq!(b.constant(v), Some(if ty == Type::I32 { 0x3ff0 << 48 } else { 0x3f80_0000 }));
        let v = b.bin(Bin::Add, a, a);
        assert_eq!(b.constant(v), Some(one * 2));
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
    let cas = |f: &Function| find(f, |o| matches!(o, Op::Cas { .. }));
    let exchanges: &[(&str, Break)] = &[
        ("bad exchange", &|f| {
            let i = cas(f);
            if let Op::Cas { acc, .. } = &mut f.insts[i].op {
                acc.signed = true;
            }
        }),
        ("value too narrow", &|f| {
            let i = cas(f);
            if let Op::Cas { acc, .. } = &mut f.insts[i].op {
                acc.bytes = 8;
            }
        }),
        ("does not list r4, which is dirty", &|f| {
            let m = map(f, f.insts[cas(f)].op.exit().unwrap());
            let Term::Leave(_, last) = f.blocks[0].term else { unreachable!() };
            let last = map(f, last);
            assert_ne!(m, last);
            f.maps[last].remove(0);
        }),
        ("ask does more than compute", &|f| {
            let i = find(f, |o| matches!(o, Op::Compute { .. }));
            if let Op::Compute { helper, .. } = &mut f.insts[i].op {
                *helper = HelperId(0);
            }
        }),
        ("wrong arguments for half", &|f| {
            let i = find(f, |o| matches!(o, Op::Compute { .. }));
            if let Op::Compute { n, .. } = &mut f.insts[i].op {
                *n = 0;
            }
        }),
    ];
    let fusions: &[(&str, Break)] = &[("result type is Some(I64), not Some(I32)", &|f| {
        let narrow = Value(find(f, |o| matches!(o, Op::Get(_))) as u32);
        let i = find(f, |o| matches!(o, Op::Fma { .. }));
        f.insts[i] = Inst { op: Op::Fma { sub: false, a: narrow, b: narrow, c: narrow }, ty: Some(Type::I64) };
    })];
    let cases = cases.iter().map(|c| (c, sum as fn(&Guest) -> Function));
    let cases = cases.chain(entries.iter().map(|c| (c, two as _))).chain(fusions.iter().map(|c| (c, fused as _)));
    for ((want, break_it), whole) in cases.chain(exchanges.iter().map(|c| (c, exchange as _))) {
        let mut f = whole(&g);
        verify(&g, &f).unwrap();
        break_it(&mut f);
        let got = verify(&g, &f).expect_err(want);
        assert!(got.contains(want), "wanted {want:?}, got {got:?}");
    }
}

/// A store of a word, with one of these tables for marks and one for protection.
#[test]
fn the_verifier_rejects_tables_that_do_not_work() {
    let table = |base, beyond| Some(ByteMap { base, offset: 0, shift: 6, beyond });
    let (near, far) = (|beyond| table(Base::Memory, beyond), |beyond| table(Base::Zero, beyond));
    let whole =
        |s: Space| Space { addr: Type::I64, check_mask: 0, check_value: 0, offset_mask: !0, unaligned: true, ..s };
    let try_one = |flat: bool, dirty, protect| {
        let mut g = guest();
        g.spaces[0] = Space { dirty, protect, ..g.spaces[0].clone() };
        if flat {
            (g.spaces[0], g.regs[0].ty) = (whole(g.spaces[0].clone()), Type::I64);
        }
        let mut b = Builder::new(&g, 0);
        let (to, x) = (b.read(Reg(0)), b.read(Reg(1)));
        b.store(Access { space: SpaceId(0), bytes: 4, big: false, signed: false }, to, 0, x);
        b.leave(Leave::Jump);
        verify(&g, &b.finish()).err().unwrap_or_default()
    };
    for (flat, dirty, protect, want) in [
        (false, near(0), near(0), ""),
        (false, near(63), None, ""),
        (false, near(64), None, "ram has bad tables"),
        (false, None, near(1), "ram has bad tables"),
        (false, far(0), None, "ram is not flat"),
        (false, None, far(0), "ram is not flat"),
        (true, None, None, ""),
        (true, far(63), None, ""),
        (true, far(64), None, "ram has bad tables"),
        (true, near(0), None, "ram cannot be flat"),
        (true, far(0), far(0), "ram cannot be flat"),
    ] {
        let got = try_one(flat, dirty, protect);
        assert!(got.contains(want) && got.is_empty() == want.is_empty(), "wanted {want:?}, got {got:?}");
    }
}

#[test]
fn margins_end() {
    let mut space = guest().spaces[0].clone();
    assert!(!space.in_margin(0));
    space.margin = true;
    for (offset, inside) in [(0, true), (-32768, true), (65519, true), (-65519, true), (65520, false), (-65520, false)]
    {
        assert_eq!(space.in_margin(offset), inside, "{offset}");
    }
    assert!(!space.in_margin(i32::MIN) && !space.in_margin(i32::MAX));
}

#[test]
fn partial_exits_and_live_masks() {
    let g = guest();
    let acc = Access { space: SpaceId(0), bytes: 4, big: true, signed: false };

    // 1. Without `live()`, `partial_exits` stays false and dirty registers appear at every exit.
    let mut b = Builder::new(&g, 0x1000);
    let c1 = b.iconst(Type::I32, 11);
    let c2 = b.iconst(Type::I32, 22);
    b.write(Reg(3), c1);
    b.write(Reg(4), c2);
    b.leave(Leave::Return);
    let exact = b.finish();
    assert!(!exact.partial_exits);
    let Term::Leave(_, s) = exact.blocks[0].term else { unreachable!() };
    assert_eq!(exact.snap(s).1.iter().map(|&(r, _)| r).collect::<Vec<_>>(), vec![Reg(3), Reg(4)]);
    verify(&g, &exact).unwrap();

    // 2. With `live()`, changing the mask between two exits in the same block invalidates the cached map,
    //    omitted registers drop from later exits, and `call()` still writes back every dirty register.
    let mut b = Builder::new(&g, 0x1000);
    let addr = b.read(Reg(5));
    let v3 = b.iconst(Type::I32, 33);
    let v4 = b.iconst(Type::I32, 44);
    b.write(Reg(3), v3);
    b.write(Reg(4), v4);
    b.live((1 << 3) | (1 << 4));
    let _ = b.load(acc, Type::I32, addr, 0);
    b.live(1 << 4); // r3 is now dead; must not reuse the cached map from the load.
    let _ = b.load(acc, Type::I32, addr, 4);
    let _ = b.call(HelperId(0), &[addr]); // Helper call must still flush both r3 and r4.
    let v3b = b.iconst(Type::I32, 333);
    let v4b = b.iconst(Type::I32, 444);
    b.write(Reg(3), v3b);
    b.write(Reg(4), v4b);
    b.live(1 << 4);
    let next = b.block();
    b.jump(next);
    b.switch(next);
    // `dirty_at_entry` carries r3 and r4 into `next`, and `live(1 << 4)` filters out r3.
    b.leave(Leave::Return);
    let f = b.finish();
    assert!(f.partial_exits);
    verify(&g, &f).unwrap();
    let maps: Vec<Vec<Reg>> = f.blocks[0]
        .insts
        .iter()
        .filter_map(|&v| f.inst(v).op.exit())
        .map(|s| f.snap(s).1.iter().map(|&(r, _)| r).collect())
        .collect();
    assert_eq!(maps[0], vec![Reg(3), Reg(4)], "first load keeps r3 and r4");
    assert_eq!(maps[1], vec![Reg(4)], "second load drops dead r3 after live mask changes");
    assert_eq!(maps[2], vec![Reg(3), Reg(4)], "helper call flushes every dirty register");
    let Term::Leave(_, s_end) = f.blocks[1].term else { unreachable!() };
    assert_eq!(f.snap(s_end).1.iter().map(|&(r, _)| r).collect::<Vec<_>>(), vec![Reg(4)]);

    // 3. Omitting a dirty register from `sync` before a block that does `Get` of it must fail verification.
    let mut b = Builder::new(&g, 0x1000);
    let addr = b.read(Reg(5));
    let v3 = b.iconst(Type::I32, 55);
    b.write(Reg(3), v3);
    b.live(1 << 3);
    let _ = b.load(acc, Type::I32, addr, 0);
    b.live(0); // Bug: omits dirty r3 from `sync` even though `b1` will reload r3 with `Get`.
    b.sync();
    let b1 = b.block();
    b.reload(b1);
    b.jump(b1);
    b.switch(b1);
    let _ = b.read(Reg(3));
    b.live(u128::MAX);
    b.leave(Leave::Return);
    let broken = b.finish();
    let err = verify(&g, &broken).expect_err("omitted dirty register read via Get must fail verify");
    assert!(err.contains("reads a dirty register"), "got {err}");

    // 4. Omitting a dirty register from `sync` must clear its cached SSA value so that a later write of the
    //    exact same SSA value (e.g. `mr r4, r3; sync(r3 dead); mr r3, r4`) still marks `r3` dirty again.
    let mut b = Builder::new(&g, 0x1000);
    let v = b.read(Reg(3));
    let v = b.bin_imm(Bin::Add, v, 1);
    b.write(Reg(3), v);
    b.write(Reg(4), v);
    b.live(1 << 4); // r3 is dead at sync and omitted from Op::Sync.
    b.sync();
    let b1 = b.block();
    b.pass(&[b1]);
    b.jump(b1);
    b.switch(b1);
    let v4 = b.read(Reg(4));
    b.write(Reg(3), v4); // Same SSA value `v`, but State[r3] was NOT written at sync!
    b.live(u128::MAX);
    b.leave(Leave::Call(0x2000));
    let f = b.finish();
    verify(&g, &f).unwrap();
    let Term::Leave(_, s_call) = f.blocks[1].term else { unreachable!() };
    assert!(
        f.snap(s_call).1.iter().any(|&(r, val)| r == Reg(3) && val == v),
        "r3 must be written back after being omitted from an earlier sync and re-written with the same SSA value"
    );
}

/// Which blocks ever run: parts of an instruction go with what comes before them.
#[test]
fn notes_on_blocks() {
    let g = guest();
    let mut b = Builder::new(&g, 0x1000);
    b.at(0x1000);
    let [yes, no, part] = [0; 3].map(|_| b.block());
    let c = b.read(Reg(3));
    let zero = b.iconst(Type::I32, 0);
    let c = b.cmp(Cmp::Eq, c, zero);
    b.sides([yes, no]);
    b.branch(c, yes, no);
    b.switch(yes);
    b.jump(part);
    b.switch(no);
    b.at(0x1008);
    b.jump(part);
    b.switch(part);
    b.leave(Leave::Return);
    let mut f = b.finish();
    assert_eq!(f.notes, []);
    let note = |s: Spot| Note { byte: s.pc as usize, bit: s.side };
    let [first, yes, no] = [0, 1, 2].map(|bit| Some(Note { byte: 0x1000, bit }));
    // The last block comes after both sides.
    f.note(|s| (s.side == 1).then(|| note(s)));
    assert_eq!(f.notes, [None, yes, None, None]);
    f.note(|s| (s.side == 2).then(|| note(s)));
    assert_eq!(f.notes, [None, None, no, None]);
    f.note(|s| (s.side != 0).then(|| note(s)));
    assert_eq!(f.notes, [None, yes, no, yes]);
    f.note(|s| Some(note(s)));
    assert_eq!(f.notes, [first, yes, no, yes]);
}

/// Shared IR traversal and analysis helpers (`Op::can_leave`, `Function::rpo`, `Function::constant`, `analysis::needed`).
#[test]
fn shared_analysis_helpers() {
    let mut g = guest();
    // Space 0: checked, protected.
    g.spaces[0].protect = Some(ByteMap { base: Base::State, offset: 2048, shift: 12, beyond: 0 });
    // Space 1: open, unprotected.
    g.spaces.push(Space {
        name: "open".into(),
        addr: Type::I32,
        check_mask: 0,
        check_value: 0,
        offset_mask: u32::MAX.into(),
        storage: Storage::Bytes,
        unaligned: true,
        margin: false,
        guarded: false,
        dirty: None,
        protect: None,
    });
    // Space 2: guarded, unprotected.
    g.spaces.push(Space {
        name: "guarded".into(),
        addr: Type::I32,
        check_mask: 0xff00_0000,
        check_value: 0x8000_0000,
        offset_mask: 0x00ff_ffff,
        storage: Storage::Bytes,
        unaligned: false,
        margin: false,
        guarded: true,
        dirty: None,
        protect: None,
    });

    let acc = |space| Access { space: SpaceId(space), bytes: 4, big: false, signed: false };
    let v0 = Value(0);
    let s0 = Snap(0);
    // Checked protected space: Address load cannot leave, Address store can (protection), Fast cannot.
    assert!(Op::Load { acc: acc(0), base: v0, offset: 0, known: Known::Nothing, exit: s0 }.can_leave(&g));
    assert!(!Op::Load { acc: acc(0), base: v0, offset: 0, known: Known::Address, exit: s0 }.can_leave(&g));
    assert!(Op::Store { acc: acc(0), base: v0, offset: 0, value: v0, known: Known::Address, exit: s0 }.can_leave(&g));
    assert!(!Op::Store { acc: acc(0), base: v0, offset: 0, value: v0, known: Known::Fast, exit: s0 }.can_leave(&g));
    // Open unprotected space: neither load nor store can leave.
    assert!(!Op::Load { acc: acc(1), base: v0, offset: 0, known: Known::Nothing, exit: s0 }.can_leave(&g));
    assert!(!Op::Store { acc: acc(1), base: v0, offset: 0, value: v0, known: Known::Nothing, exit: s0 }.can_leave(&g));
    // Guarded space: Address load/store can still fault/leave; Fast cannot.
    assert!(Op::Load { acc: acc(2), base: v0, offset: 0, known: Known::Address, exit: s0 }.can_leave(&g));
    assert!(Op::Store { acc: acc(2), base: v0, offset: 0, value: v0, known: Known::Marked, exit: s0 }.can_leave(&g));
    assert!(!Op::Load { acc: acc(2), base: v0, offset: 0, known: Known::Fast, exit: s0 }.can_leave(&g));

    // Build a multi-entry region with an Assumed constant, a dead pure value, and a cold block note.
    let mut b = Builder::new(&g, 0x1000);
    let [e0, e1, cold, hot] = [0; 4].map(|_| b.block());
    b.enter(&[(0x1000, e0), (0x1004, e1)]);
    b.switch(e0);
    b.at(0x1000);
    let assumed = b.assume(Type::I32, 7, 42);
    let dead = b.bin(Bin::Add, assumed, assumed);
    let c = b.read(Reg(3));
    let zero = b.iconst(Type::I32, 0);
    let cond = b.cmp(Cmp::Eq, c, zero);
    b.sides([cold, hot]);
    b.branch(cond, cold, hot);
    b.switch(cold);
    b.write(Reg(4), assumed);
    b.leave(Leave::Return);
    b.switch(hot);
    b.leave(Leave::Return);
    b.switch(e1);
    b.at(0x1004);
    b.leave(Leave::Return);
    let mut f = b.finish();
    assert_eq!(f.constant(assumed), Some(42));
    assert_eq!(f.constant(dead), None);

    // Mark `cold` as unseen; `rpo` must keep block 0 first, primary entry `e0` before `e1`, and `cold` last.
    f.note(|s| (s.side == 1).then_some(Note { byte: 0x1000, bit: 1 }));
    let mut rpo = vec![];
    f.rpo(&mut rpo);
    assert_eq!(rpo[0], 0);
    assert_eq!(rpo[1], e0.0 as usize);
    assert_eq!(*rpo.last().unwrap(), cold.0 as usize);

    // `analysis::needed` drops `dead` and keeps `assumed` (used by `cold`'s exit).
    let mut order = vec![];
    f.postorder(&mut order);
    let mut needed = vec![false; f.insts.len()];
    let mut work = vec![];
    dragoon_ir::analysis::needed(&f, &order, |op| op.can_leave(&g), &mut needed, &mut work);
    assert!(needed[assumed.0 as usize]);
    assert!(!needed[dead.0 as usize]);
}
