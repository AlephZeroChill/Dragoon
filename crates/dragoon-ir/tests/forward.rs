//! Store-to-load forwarding (`dragoon_ir::forward`): targeted unit tests and randomized differential runs against `eval`.

use dragoon_ir::checks::merge;
use dragoon_ir::eval::{Host, Machine, Memory, Slow, run};
use dragoon_ir::forward::{forward, forward_guarded};
use dragoon_ir::guest::*;
use dragoon_ir::ir::*;
use dragoon_ir::verify::verify;
use dragoon_ir::{Builder, Function, Guest};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

const SIZE: u64 = 0x400;
const START: u64 = 0x8000_0000;

/// r0..r2: I32 pointers; r3..r5: I32 data; r6..r8: I64 data; r9: I32 loop counter.
/// Space 0: checked 1 KiB single-piece space (unaligned). Space 1: mirrored open 512 B space.
fn guest(unaligned: bool) -> Guest {
    let ty = |i| if matches!(i, 6..9) { Type::I64 } else { Type::I32 };
    let reg = |i: u32| RegDesc { name: format!("r{i}"), ty: ty(i), offset: i * 8 };
    let dirty = Some(ByteMap { base: Base::State, offset: 0, shift: 4, beyond: 0 });
    let s0 = Space {
        name: "ram".into(),
        addr: Type::I32,
        check_mask: Type::I32.cut(!(SIZE - 1)),
        check_value: START,
        offset_mask: SIZE - 1,
        storage: Storage::Bytes,
        unaligned,
        margin: false,
        guarded: false,
        dirty,
        protect: None,
    };
    let s1 = Space {
        name: "mirror".into(),
        addr: Type::I32,
        check_mask: 0,
        check_value: 0,
        offset_mask: 0x1ff,
        storage: Storage::Bytes,
        unaligned: true,
        margin: false,
        guarded: false,
        dirty,
        protect: Some(ByteMap { base: Base::State, offset: 0, shift: 5, beyond: 0 }),
    };
    Guest {
        regs: (0..10).map(reg).collect(),
        spaces: vec![s0, s1],
        helpers: vec![Helper { name: "clobber".into(), params: vec![], ret: None, writes: vec![] }],
        ..Default::default()
    }
}

struct TraceHost {
    stores: Vec<(u8, u64, u64)>,
    slow_loads: usize,
    clobber_at: Option<(usize, u8)>,
}

impl TraceHost {
    fn new() -> Self {
        Self { stores: vec![], slow_loads: 0, clobber_at: None }
    }
}

impl Host for TraceHost {
    fn load(&mut self, _: &mut Machine, acc: Access, addr: u64) -> Slow<u64> {
        self.slow_loads += 1;
        Slow::Resume(addr.wrapping_mul(0x0101_0101) & (u64::MAX >> (64 - u32::from(acc.bytes) * 8)))
    }
    fn store(&mut self, _: &mut Machine, acc: Access, addr: u64, val: u64) -> Slow<()> {
        self.stores.push((acc.bytes, addr, val));
        Slow::Resume(())
    }
    fn stored(&mut self, acc: Access, addr: u64, val: u64) {
        self.stores.push((acc.bytes, addr, val));
    }
    fn call(&mut self, m: &mut Machine, _: HelperId, _: &[u64]) -> u64 {
        if let Some((at, byte)) = self.clobber_at {
            m.spaces[0].bytes[at] = byte;
        }
        0
    }
    fn assumed(&mut self, _: u64) -> u64 {
        unreachable!()
    }
}

fn machine(g: &Guest, seed: u64) -> Machine {
    let mut rng = Rng(seed);
    let mut bytes0 = vec![0u8; SIZE as usize];
    for b in &mut bytes0 {
        *b = rng.next() as u8;
    }
    let mut bytes1 = vec![0u8; 0x200];
    for b in &mut bytes1 {
        *b = rng.next() as u8;
    }
    let mut regs = vec![0u64; g.regs.len()];
    regs[0] = START + 0x80;
    regs[1] = START + 0x100;
    regs[2] = START + 0x180;
    for r in 3..9 {
        regs[r] = g.regs[r].ty.cut(rng.next());
    }
    regs[9] = 3;
    Machine {
        regs,
        pc: 0,
        next: None,
        cycles: 0,
        deadline: 1000,
        spaces: vec![
            Memory { bytes: bytes0, dirty: vec![0; (SIZE >> 4) as usize], ..Default::default() },
            Memory { bytes: bytes1, dirty: vec![0; 0x200 >> 4], protect: vec![0; 0x200 >> 5], ..Default::default() },
        ],
        ..Default::default()
    }
}

fn count_loads(f: &Function) -> usize {
    f.blocks.iter().flat_map(|b| &b.insts).filter(|&&v| matches!(f.inst(v).op, Op::Load { .. })).count()
}

fn check_same(g: &Guest, f: &Function, start: &Machine, clobber_at: Option<(usize, u8)>) -> (bool, usize, usize) {
    verify(g, f).unwrap_or_else(|e| panic!("RAW: {e}\n{}", f.display(g)));
    let mut base = f.clone();
    merge(g, &mut base, &|_| false);
    verify(g, &base)
        .unwrap_or_else(|e| panic!("AFTER MERGE: {e}\nRAW:\n{}\nMERGED:\n{}", f.display(g), base.display(g)));
    let loads_before = count_loads(&base);

    let mut fwd = base.clone();
    let changed = forward(g, &mut fwd);
    verify(g, &fwd).unwrap_or_else(|e| panic!("{e}\nBEFORE:\n{}\nAFTER:\n{}", base.display(g), fwd.display(g)));
    let loads_after = count_loads(&fwd);

    let (mut m1, mut m2) = (start.clone(), start.clone());
    let (mut h1, mut h2) = (TraceHost::new(), TraceHost::new());
    h1.clobber_at = clobber_at;
    h2.clobber_at = clobber_at;
    let e1 = run(g, &base, &mut m1, &mut h1);
    let e2 = run(g, &fwd, &mut m2, &mut h2);
    assert_eq!(e1, e2, "exit mismatch");
    assert_eq!(m1.regs, m2.regs, "regs mismatch");
    assert_eq!(m1.cycles, m2.cycles, "cycles mismatch");
    assert_eq!(m1.pc, m2.pc, "pc mismatch");
    assert_eq!(m1.spaces[0].bytes, m2.spaces[0].bytes, "ram bytes mismatch");
    assert_eq!(m1.spaces[0].dirty, m2.spaces[0].dirty, "dirty mismatch");
    assert_eq!(m1.spaces[1].bytes, m2.spaces[1].bytes, "mirror bytes mismatch");
    assert_eq!(h1.stores, h2.stores, "stores mismatch");
    assert_eq!(h1.slow_loads, h2.slow_loads, "slow loads mismatch");
    (changed, loads_before, loads_after)
}

#[test]
fn split_32_to_64_big_and_little_endian() {
    let g = guest(true);
    for big in [true, false] {
        let mut b = Builder::new(&g, 0);
        b.at(0);
        let p = b.read(Reg(0));
        let hi = b.iconst(Type::I32, 0x4330_0000);
        let lo = b.read(Reg(3));
        let acc4 = Access { space: SpaceId(0), bytes: 4, big, signed: false };
        let acc8 = Access { space: SpaceId(0), bytes: 8, big, signed: false };
        b.store(acc4, p, 8, hi);
        b.store(acc4, p, 12, lo);
        let v = b.load(acc8, Type::I64, p, 8);
        b.write(Reg(6), v);
        // Also test both dynamic stores and both constant stores.
        let d0 = b.read(Reg(4));
        let d1 = b.read(Reg(5));
        b.store(acc4, p, 24, d0);
        b.store(acc4, p, 28, d1);
        let v2 = b.load(acc8, Type::I64, p, 24);
        b.write(Reg(7), v2);
        let c0 = b.iconst(Type::I32, 0x1122_3344);
        let c1 = b.iconst(Type::I32, 0x5566_7788);
        b.store(acc4, p, 40, c0);
        b.store(acc4, p, 44, c1);
        let v3 = b.load(acc8, Type::I64, p, 40);
        b.write(Reg(8), v3);
        b.leave(Leave::Stop(1));
        let f = b.finish();
        let m = machine(&g, 11 + u64::from(big));
        let (changed, before, after) = check_same(&g, &f, &m, None);
        assert!(changed);
        assert_eq!((before, after), (3, 0), "all three 64-bit loads should be forwarded without memory loads");
    }
}

#[test]
fn half_hit_and_wide_to_narrow_and_unaligned_slice() {
    let g = guest(true);
    for big in [true, false] {
        let mut b = Builder::new(&g, 0);
        b.at(0);
        let p = b.read(Reg(0));
        let acc4 = Access { space: SpaceId(0), bytes: 4, big, signed: false };
        let acc8 = Access { space: SpaceId(0), bytes: 8, big, signed: false };
        // Half-hit: only +4 stored (hoisted high word case), and only +0 stored.
        let x = b.read(Reg(3));
        b.store(acc4, p, 12, x);
        let h1 = b.load(acc8, Type::I64, p, 8);
        b.write(Reg(6), h1);

        let y = b.read(Reg(4));
        b.store(acc4, p, 24, y);
        let h2 = b.load(acc8, Type::I64, p, 24);
        b.write(Reg(7), h2);

        // Wide-to-narrow: 8-byte store -> aligned +0/+4 4-byte loads, unaligned +1 4-byte load into I64 (shift=24!),
        // and signed/unsigned 1-byte and 2-byte loads.
        let w = b.read(Reg(8));
        b.store(acc8, p, 40, w);
        let w_lo = b.load(acc4, Type::I32, p, 44);
        let w_hi_u64 = b.load(acc4, Type::I64, p, 40);
        let w_unaligned_u64 = b.load(acc4, Type::I64, p, 41);
        let w_unaligned_s64 = b.load(Access { signed: true, ..acc4 }, Type::I64, p, 41);
        let w_s16 = b.load(Access { bytes: 2, signed: true, ..acc4 }, Type::I32, p, 42);
        let w_u8 = b.load(Access { bytes: 1, signed: false, ..acc4 }, Type::I32, p, 43);
        let mix32 = b.bin(Bin::Xor, w_lo, w_s16);
        let mix32 = b.bin(Bin::Xor, mix32, w_u8);
        let mix64 = b.bin(Bin::Xor, w_hi_u64, w_unaligned_u64);
        let mix64 = b.bin(Bin::Xor, mix64, w_unaligned_s64);
        b.write(Reg(3), mix32);
        b.write(Reg(8), mix64);
        b.leave(Leave::Stop(1));
        let f = b.finish();
        let m = machine(&g, 23 + u64::from(big));
        let (changed, before, after) = check_same(&g, &f, &m, None);
        assert!(changed);
        // Only the 2 half-hit loads remain (replaced by non-overlapping 32-bit loads); all 6 wide-to-narrow loads vanish.
        assert_eq!((before, after), (8, 2));
    }
}

#[test]
fn cross_block_stlf_split_and_aliasing_boundaries() {
    let g = guest(true);
    let mut b = Builder::new(&g, 0);
    let (b1, b2) = (b.block(), b.block());
    b.reload(b1);
    b.reload(b2);
    b.at(0);
    let p = b.read(Reg(0));
    let q = b.read(Reg(1));
    let acc4 = Access { space: SpaceId(0), bytes: 4, big: true, signed: false };
    let acc8 = Access { space: SpaceId(0), bytes: 8, big: true, signed: false };
    // Store [r0 + 84] in b0, then jump across a sync/block boundary and store via potentially aliasing r1 in b1,
    // then load 64-bit [r0 + 80] in b2 -> must split into two 32-bit loads AND still see r1's store if r1 == r0 + 84!
    let v = b.read(Reg(3));
    b.store(acc4, p, 84, v);
    b.sync();
    b.jump(b1);

    b.switch(b1);
    b.at(4);
    let q1 = b.read(Reg(1));
    let v2 = b.read(Reg(4));
    b.store(acc4, q1, 0, v2);
    b.sync();
    b.jump(b2);

    b.switch(b2);
    b.at(8);
    let p2 = b.read(Reg(0));
    let loaded = b.load(acc8, Type::I64, p2, 80);
    b.write(Reg(6), loaded);
    // Test call invalidation: store [p2 + 16], call clobber helper that mutates [p2 + 16], then reload [p2 + 16].
    let c = b.iconst(Type::I32, 0xaaaa_bbbb);
    b.store(acc4, p2, 16, c);
    b.call(HelperId(0), &[]);
    let after_call = b.load(acc4, Type::I32, p2, 16);
    b.write(Reg(5), after_call);
    let _ = q;
    b.leave(Leave::Stop(1));
    let f = b.finish();

    // Run both when r1 does NOT alias r0+84 and when r1 DOES alias r0+84!
    for alias in [false, true] {
        let mut m = machine(&g, 41);
        if alias {
            m.regs[1] = m.regs[0] + 84;
        }
        let (changed, before, after) = check_same(&g, &f, &m, Some((0x80 + 16, 0x55)));
        assert!(changed);
        // load64 split into 2 load32s, plus after_call stayed a load32 (not forwarded across call).
        assert_eq!((before, after), (2, 3));
    }
}

#[test]
fn respects_alias_overlap_mirror_and_constant_end_of_piece() {
    let g = guest(true);
    let mut b = Builder::new(&g, 0);
    b.at(0);
    let p = b.read(Reg(0));
    let q = b.read(Reg(1));
    let acc4 = Access { space: SpaceId(0), bytes: 4, big: true, signed: false };
    let acc8 = Access { space: SpaceId(0), bytes: 8, big: true, signed: false };

    // 1. Overlapping store through different base invalidates tracked store.
    let v1 = b.read(Reg(3));
    let v2 = b.read(Reg(4));
    b.store(acc4, p, 0, v1);
    b.store(acc4, q, 0, v2);
    let r_alias = b.load(acc4, Type::I32, p, 0);
    b.write(Reg(5), r_alias);

    // 2. Partial byte overwrite invalidates enclosing 4-byte store.
    let acc1 = Access { space: SpaceId(0), bytes: 1, big: true, signed: false };
    b.store(acc4, p, 16, v1);
    b.store(acc1, p, 18, v2);
    let r_part = b.load(acc4, Type::I32, p, 16);
    b.write(Reg(3), r_part);

    // 3. Mirrored open space (space 1, wraps every 0x200) must NOT forward across aliasing +0x200 store.
    let macc4 = Access { space: SpaceId(1), bytes: 4, big: true, signed: false };
    let mp = b.read(Reg(2));
    b.store(macc4, mp, 0, v1);
    b.store(macc4, mp, 4, v1);
    b.store(macc4, mp, 0x200, v2);
    b.store(macc4, mp, 0x204, v2);
    let r_mir = b.load(macc4, Type::I32, mp, 0);
    b.write(Reg(4), r_mir);

    // 4. Constant address at end of piece (`START + SIZE - 4`, bytes = 8) must NOT be split/forwarded.
    let end_p = b.iconst(Type::I32, START + SIZE - 4);
    b.store(acc4, end_p, 0, v1);
    let _ = acc8;

    b.leave(Leave::Stop(1));
    let f = b.finish();
    let mut m = machine(&g, 77);
    m.regs[1] = m.regs[0]; // q aliases p!
    let (changed, _, _) = check_same(&g, &f, &m, None);
    assert!(!changed, "none of these aliased or mirrored loads should be forwarded");

    // 5. Protected space: a single store gets Known::Address (not Known::Fast) and may hit a protected page,
    // whose slow store handler leaves RAM unchanged; forwarding it would read the wrong value!
    let mut gp = guest(true);
    gp.spaces[0].protect = Some(ByteMap { base: Base::State, offset: 0, shift: 4, beyond: 0 });
    let mut bp = Builder::new(&gp, 0);
    bp.at(0);
    let pp = bp.read(Reg(0));
    let vp = bp.iconst(Type::I32, 0xdead_beef);
    bp.store(acc4, pp, 0, vp);
    let lp = bp.load(acc4, Type::I32, pp, 0);
    bp.write(Reg(5), lp);
    bp.leave(Leave::Stop(1));
    let fp = bp.finish();
    let mut mp = machine(&gp, 99);
    mp.spaces[0].protect = vec![1; (SIZE >> 4) as usize];
    let (changed_p, _, _) = check_same(&gp, &fp, &mp, None);
    assert!(!changed_p, "must not forward Known::Address store when space has protect table");
}

#[test]
fn random_programs_match_eval() {
    for unaligned in [true, false] {
        let g = guest(unaligned);
        let mut rng = Rng(if unaligned { 0x1234_5678 } else { 0x8765_4321 });
        let mut forwarded_any = 0usize;
        for seed in 0..500 {
            let mut b = Builder::new(&g, 0);
            let b1 = b.block();
            if seed % 3 == 0 {
                b.reload(b1);
            }
            let offsets: [i32; 4] = if unaligned { [0, 1, 4, 8] } else { [0, 8, 16, 24] };
            let emit_ops = |b: &mut Builder, rng: &mut Rng, pc: &mut u64| {
                let n = 6 + rng.below(10);
                for _ in 0..n {
                    b.at(*pc);
                    *pc += 4;
                    let ptr = Reg(rng.pick(&[0, 0, 0, 1, 2]));
                    let base = if rng.below(4) == 0 {
                        let p = b.read(ptr);
                        let delta = rng.pick(&[0i32, 4, 8, -4]);
                        b.bin_imm(Bin::Add, p, delta as u32 as u64)
                    } else {
                        b.read(ptr)
                    };
                    let bytes = rng.pick(&[1u8, 2, 4, 4, 4, 8, 8]);
                    let big = rng.below(2) == 0;
                    let signed = rng.below(2) == 0;
                    let mut off = rng.pick(&offsets);
                    if !unaligned {
                        off &= !(i32::from(bytes) - 1);
                    }
                    let acc = Access { space: SpaceId(0), bytes, big, signed };
                    match rng.below(10) {
                        0..5 => {
                            let val_reg = if bytes == 8 || rng.below(4) == 0 {
                                Reg(rng.pick(&[6, 7, 8]))
                            } else {
                                Reg(rng.pick(&[3, 4, 5]))
                            };
                            let val = b.read(val_reg);
                            b.store(acc, base, off, val);
                        }
                        5..9 => {
                            let dst = if bytes == 8 || rng.below(3) == 0 {
                                Reg(rng.pick(&[6, 7, 8]))
                            } else {
                                Reg(rng.pick(&[3, 4, 5]))
                            };
                            let ty = g.reg_type(dst);
                            let loaded = b.load(acc, ty, base, off);
                            b.write(dst, loaded);
                        }
                        _ => {
                            b.call(HelperId(0), &[]);
                        }
                    }
                }
            };
            let mut pc = 0;
            emit_ops(&mut b, &mut rng, &mut pc);
            if seed % 3 == 0 {
                b.sync();
            }
            b.jump(b1);
            b.switch(b1);
            emit_ops(&mut b, &mut rng, &mut pc);
            b.at(pc);
            b.leave(Leave::Stop(1));
            let f = b.finish();

            let mut m = machine(&g, seed * 17 + 1);
            if seed % 4 == 0 {
                // Force pointer aliasing on 25% of seeds!
                m.regs[1] = m.regs[0] + rng.pick(&[0, 4, 8]);
            }
            let (changed, _, _) = check_same(&g, &f, &m, Some((0x84, (seed & 0xff) as u8)));
            forwarded_any += usize::from(changed);
        }
        assert!(
            forwarded_any > 200,
            "expected forwarding to fire frequently (unaligned={unaligned}, got {forwarded_any})"
        );
    }
}

#[test]
fn forward_guarded_preserves_faulting_known_and_respects_protect() {
    let make_guest = |protect: bool| {
        let ty = |i| if matches!(i, 6..9) { Type::I64 } else { Type::I32 };
        let reg = |i: u32| RegDesc { name: format!("r{i}"), ty: ty(i), offset: i * 8 };
        let dirty = Some(ByteMap { base: Base::State, offset: 0, shift: 4, beyond: 0 });
        let prot = protect.then_some(ByteMap { base: Base::State, offset: 0, shift: 5, beyond: 0 });
        let s0 = Space {
            name: "ram".into(),
            addr: Type::I32,
            check_mask: Type::I32.cut(!(SIZE - 1)),
            check_value: START,
            offset_mask: SIZE - 1,
            storage: Storage::Bytes,
            unaligned: true,
            margin: false,
            guarded: true,
            dirty,
            protect: prot,
        };
        Guest { regs: (0..10).map(reg).collect(), spaces: vec![s0], ..Default::default() }
    };

    let build = |g: &Guest| {
        let mut b = Builder::new(g, 0);
        let b1 = b.block();
        let acc4 = Access { space: SpaceId(0), bytes: 4, big: true, signed: false };
        let acc8 = Access { space: SpaceId(0), bytes: 8, big: true, signed: false };
        b.at(0);
        let p = b.read(Reg(0));
        let x = b.read(Reg(3));
        let y = b.read(Reg(4));
        // Full 32+32 -> 64 and exact reload in block 0.
        b.store(acc4, p, 8, x);
        b.store(acc4, p, 12, y);
        let full = b.load(acc8, Type::I64, p, 8);
        b.write(Reg(6), full);
        // Half-hit: only offset 24 stored in block 0, offset 28 must synthesize a Known::Address load!
        b.store(acc4, p, 24, x);
        let half = b.load(acc8, Type::I64, p, 24);
        b.write(Reg(7), half);
        // Store at offset 40 in block 0; cross-block 64-bit load at offset 40 in block 1!
        b.store(acc4, p, 40, y);
        b.jump(b1);
        b.switch(b1);
        b.at(4);
        let cross = b.load(acc8, Type::I64, p, 40);
        b.write(Reg(8), cross);
        b.at(8);
        b.leave(Leave::Stop(1));
        b.finish()
    };

    // Unprotected guarded space: plain `forward()` must NOT touch it, `forward_guarded()` MUST forward
    // and keep `Known::Address` on every synthesized/split load!
    let g = make_guest(false);
    let mut base = build(&g);
    merge(&g, &mut base, &|_| false);
    verify(&g, &base).unwrap();

    let mut plain_fwd = base.clone();
    assert!(!forward(&g, &mut plain_fwd), "plain forward() must not forward guarded loads");

    let mut guarded_fwd = base.clone();
    assert!(forward_guarded(&g, &mut guarded_fwd), "forward_guarded() should forward unprotected guarded accesses");
    verify(&g, &guarded_fwd).unwrap();

    // Every remaining load must be Known::Address (never upgraded to Known::Fast, which would drop faulting!).
    let loads: Vec<(u8, Known)> = guarded_fwd
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter_map(|&v| match guarded_fwd.inst(v).op {
            Op::Load { acc, known, .. } => Some((acc.bytes, known)),
            _ => None,
        })
        .collect();
    assert_eq!(loads.len(), 3, "expected 1 half-hit load + 2 cross-block split loads, got {loads:?}");
    assert!(loads.iter().all(|&(b, k)| b == 4 && k == Known::Address), "expected 4-byte Known::Address: {loads:?}");

    // Differential check against eval on both valid RAM and faulting MMIO (Slow::Leave).
    struct LeaveHost {
        stores: Vec<(u8, u64, u64)>,
    }
    impl Host for LeaveHost {
        fn load(&mut self, _: &mut Machine, _: Access, _: u64) -> Slow<u64> {
            Slow::Leave
        }
        fn store(&mut self, _: &mut Machine, _: Access, _: u64, _: u64) -> Slow<()> {
            Slow::Leave
        }
        fn stored(&mut self, acc: Access, addr: u64, val: u64) {
            self.stores.push((acc.bytes, addr, val));
        }
        fn call(&mut self, _: &mut Machine, _: HelperId, _: &[u64]) -> u64 {
            0
        }
        fn assumed(&mut self, _: u64) -> u64 {
            0
        }
    }
    for base_addr in [START + 0x80, 0xcc00_4000] {
        let mut m1 = Machine {
            regs: vec![base_addr, 0, 0, 0x1122_3344, 0x5566_7788, 0, 0, 0, 0, 0],
            deadline: 100,
            spaces: vec![Memory {
                bytes: (0..SIZE as usize).map(|i| (i * 7) as u8).collect(),
                dirty: vec![0; (SIZE >> 4) as usize],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut m2 = m1.clone();
        let (mut h1, mut h2) = (LeaveHost { stores: vec![] }, LeaveHost { stores: vec![] });
        let e1 = run(&g, &base, &mut m1, &mut h1);
        let e2 = run(&g, &guarded_fwd, &mut m2, &mut h2);
        assert_eq!((e1, &m1.regs, &m1.spaces[0].bytes, &h1.stores), (e2, &m2.regs, &m2.spaces[0].bytes, &h2.stores));
    }

    // Protected guarded space: forward_guarded must refuse to forward protected stores.
    let g_prot = make_guest(true);
    let mut base_prot = build(&g_prot);
    merge(&g_prot, &mut base_prot, &|_| false);
    verify(&g_prot, &base_prot).unwrap();
    let mut fwd_prot = base_prot.clone();
    assert!(!forward_guarded(&g_prot, &mut fwd_prot), "protected guarded space must not forward");
}
