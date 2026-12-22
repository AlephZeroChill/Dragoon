//! The printed form, and the verifier against regions broken one rule at a time.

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

#[test]
fn the_specification_shows_what_is_printed() {
    let g = guest();
    let f = sum(&g);
    verify(&g, &f).unwrap();
    let text = f.display(&g).to_string();
    let spec = include_str!("../../../docs/ir.md");
    assert!(spec.contains(&text), "docs/ir.md should contain:\n{text}");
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
    for (want, break_it) in cases {
        let mut f = sum(&g);
        verify(&g, &f).unwrap();
        break_it(&mut f);
        let got = verify(&g, &f).expect_err(want);
        assert!(got.contains(want), "wanted {want:?}, got {got:?}");
    }
}
