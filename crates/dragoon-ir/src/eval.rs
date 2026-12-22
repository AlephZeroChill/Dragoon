//! The reference evaluator: the meaning of a region, written to be read rather than to be fast. Compiled code, the C
//! interpreter and every pass are tested against it.

use crate::guest::{ByteMap, Guest, HelperId, SpaceId, near};
use crate::ir::*;
use crate::sem;

/// A memory space's contents, in guest byte order.
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct Memory {
    /// The bytes.
    pub bytes: Vec<u8>,
    /// One entry per dirty granule, if the space tracks them.
    pub dirty: Vec<u8>,
    /// One entry per protected granule, if the space has them.
    pub protect: Vec<u8>,
}

/// The guest state.
#[derive(Clone, PartialEq, Eq, Default, Debug)]
pub struct Machine {
    /// The registers, zero-extended.
    pub regs: Vec<u64>,
    /// The pc.
    pub pc: u64,
    /// Where the guest goes after the instruction at `pc`, if that is not simply the next one.
    pub next: Option<u64>,
    /// The cycle counter.
    pub cycles: u64,
    /// A poll leaves the region once the counter is past this.
    pub deadline: u64,
    /// Memory, by space.
    pub spaces: Vec<Memory>,
}

/// What a slow path decided.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slow<T> {
    /// The access is done; carry on. The handler may have moved the deadline, added cycles or changed memory, but not
    /// the registers or the pc.
    Resume(T),
    /// Leave the region. The handler has the exact state before the instruction and may change it as it likes.
    Leave,
}

/// The emulator's side.
pub trait Host {
    /// A load that missed the fast path. Gives the raw value, zero-extended.
    fn load(&mut self, m: &mut Machine, acc: Access, addr: u64) -> Slow<u64>;
    /// A store that missed the fast path.
    fn store(&mut self, m: &mut Machine, acc: Access, addr: u64, value: u64) -> Slow<()>;
    /// A helper call.
    fn call(&mut self, m: &mut Machine, helper: HelperId, args: &[u64]) -> u64;
    /// One that only computes.
    fn compute(&mut self, _helper: HelperId, _args: &[u64]) -> u64 {
        unimplemented!("this guest has no such helpers")
    }
    /// The current value of an assumption's key.
    fn assumed(&mut self, key: u64) -> u64;
    /// Told of every store on the fast path, so that tests can compare them.
    fn stored(&mut self, _acc: Access, _addr: u64, _value: u64) {}
}

/// Why a region was left.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Exit {
    /// It ended.
    Left(Leave),
    /// A poll found the deadline passed.
    Deadline,
    /// A guard failed.
    Guard,
    /// A slow path asked to leave.
    Slow,
    /// A merged check failed. The same pc has to run without merged checks.
    Check,
}

/// Runs `f` from the entry for the pc. The guest state is exact when it returns.
pub fn run(g: &Guest, f: &Function, m: &mut Machine, host: &mut impl Host) -> Exit {
    assert!(f.entries().contains(&m.pc) && m.next.is_none(), "entered at the wrong pc");
    for a in &f.assumptions {
        assert_eq!(host.assumed(a.key), a.value, "ran a region whose assumption {:#x} no longer holds", a.key);
    }
    let mut v = vec![0u64; f.insts.len()];
    let mut b = 0;
    loop {
        for &id in &f.blocks[b].insts {
            let inst = f.inst(id);
            let x = |a: Value| v[a.0 as usize];
            let of = |a: Value| f.inst(a).ty.unwrap();
            let r = match inst.op {
                Op::Param => unreachable!(),
                Op::Const(c) => c,
                Op::Assumed(i) => f.assumptions[i as usize].value,
                Op::Bin(op, a, b) => sem::bin(op, of(a), x(a), x(b)),
                Op::Un(op, a) => sem::un(op, of(a), x(a)),
                Op::Cast(op, a) => sem::cast(op, of(a), inst.ty.unwrap(), x(a)),
                Op::Cmp(op, a, b) => sem::cmp(op, of(a), x(a), x(b)).into(),
                Op::Fma { sub, a, b, c } => sem::fma(sub, (of(a), inst.ty.unwrap()), x(a), x(b), x(c)),
                Op::Select(c, a, b) => x(if x(c) == 1 { a } else { b }),
                Op::Get(r) => m.regs[r.0 as usize],
                Op::Load { acc, base, offset, known, exit } => {
                    let addr = of(base).cut(x(base).wrapping_add(offset as u64));
                    assert!(
                        known == Known::Nothing || fair(g, acc, (x(base), offset), known),
                        "v{} may be anywhere",
                        id.0
                    );
                    let raw = match fast(g, m, acc, addr, false) {
                        Some(at) => read(&m.spaces[acc.space.0 as usize].bytes, acc, at),
                        None => match slow(f, &v, m, exit, |m| host.load(m, acc, addr)) {
                            Some(raw) => raw,
                            None => return Exit::Slow,
                        },
                    };
                    let unused = 64 - u32::from(acc.bytes) * 8;
                    let wide = if acc.signed { (((raw << unused) as i64) >> unused) as u64 } else { raw };
                    inst.ty.unwrap().cut(wide)
                }
                Op::Store { acc, base, offset, value, known, exit } => {
                    let addr = of(base).cut(x(base).wrapping_add(offset as u64));
                    let value = x(value) & (u64::MAX >> (64 - u32::from(acc.bytes) * 8));
                    assert!(
                        known == Known::Nothing || fair(g, acc, (x(base), offset), known),
                        "v{} may be anywhere",
                        id.0
                    );
                    let at = fast(g, m, acc, addr, true);
                    if known == Known::Fast || known == Known::Marked && plain(g, acc, addr).is_some() {
                        let marks = g.spaces[acc.space.0 as usize].dirty;
                        let at = at.unwrap_or_else(|| panic!("v{} stores to protected memory", id.0));
                        let dirty = &m.spaces[acc.space.0 as usize].dirty;
                        let marked = |d: ByteMap| dirty[entries(d, at, acc)].iter().all(|&x| x == 1);
                        assert!(marks.is_none_or(marked), "v{} stores to memory that is not marked", id.0);
                    }
                    if let Some(at) = at {
                        put(g, m, acc, at, value);
                        host.stored(acc, addr, value);
                    } else if slow(f, &v, m, exit, |m| host.store(m, acc, addr, value)).is_none() {
                        return Exit::Slow;
                    }
                    0
                }
                Op::Cas { acc, base, old, new, exit } => {
                    let addr = x(base);
                    let cut = |v| x(v) & (u64::MAX >> (64 - u32::from(acc.bytes) * 8));
                    // It has to be aligned everywhere.
                    let at = fast(g, m, acc, addr, true).filter(|_| addr.is_multiple_of(acc.bytes.into()));
                    let Some(at) = at else {
                        sync(f, &v, m, exit);
                        return Exit::Guard;
                    };
                    let found = read(&m.spaces[acc.space.0 as usize].bytes, acc, at);
                    if found == cut(old) {
                        host.stored(acc, addr, cut(new));
                    }
                    // Its entry is marked in any case.
                    put(g, m, acc, at, if found == cut(old) { cut(new) } else { found });
                    found
                }
                Op::Check { space, base, lo, hi, align, ask, exit } => {
                    if !check(g, m, space, x(base), (lo, hi), align, ask) {
                        sync(f, &v, m, exit);
                        return Exit::Check;
                    }
                    0
                }
                Op::CheckCycles { cycles, exit } => {
                    if m.cycles + u64::from(cycles) > m.deadline {
                        sync(f, &v, m, exit);
                        return Exit::Check;
                    }
                    0
                }
                Op::Guard { cond, exit } => {
                    if x(cond) == 0 {
                        sync(f, &v, m, exit);
                        return Exit::Guard;
                    }
                    0
                }
                Op::Tick(n) => {
                    m.cycles += u64::from(n);
                    0
                }
                Op::Poll { exit } => {
                    if m.cycles > m.deadline {
                        sync(f, &v, m, exit);
                        return Exit::Deadline;
                    }
                    0
                }
                Op::Sync { exit } => {
                    for &(r, x) in f.snap(exit).1 {
                        m.regs[r.0 as usize] = v[x.0 as usize];
                    }
                    0
                }
                Op::Call { helper, args, n, exit } => {
                    let args: Vec<u64> = f.args[args as usize..][..n as usize].iter().map(|&a| x(a)).collect();
                    let pc = (m.pc, m.next);
                    sync(f, &v, m, exit);
                    let synced = m.regs.clone();
                    let r = host.call(m, helper, &args);
                    m.cycles -= u64::from(f.snap(exit).0.cycles);
                    (m.pc, m.next) = pc;
                    for (i, (new, old)) in m.regs.iter().zip(&synced).enumerate() {
                        let may = g.helpers[helper.0 as usize].writes.iter().any(|w| w.0 as usize == i);
                        assert!(may || new == old, "helper changed register {i}, which it does not declare");
                    }
                    r
                }
                Op::Compute { helper, args, n } => {
                    let args: Vec<u64> = f.args[args as usize..][..n as usize].iter().map(|&a| x(a)).collect();
                    inst.ty.unwrap().cut(host.compute(helper, &args))
                }
            };
            v[id.0 as usize] = r;
        }
        let edge = match &f.blocks[b].term {
            Term::Jump(e) => e,
            Term::Enter(all) => &all.iter().find(|e| e.0 == m.pc).unwrap().1,
            Term::Branch(c, t, e) => {
                if v[c.0 as usize] == 1 {
                    t
                } else {
                    e
                }
            }
            Term::Leave(how, s) => {
                sync(f, &v, m, *s);
                return Exit::Left(*how);
            }
        };
        b = edge.to.0 as usize;
        // All at once: an argument may be another parameter of the same block.
        let args: Vec<u64> = edge.args.iter().map(|a| v[a.0 as usize]).collect();
        for (p, a) in f.blocks[b].params.iter().zip(args) {
            v[p.0 as usize] = a;
        }
    }
}

/// Makes the guest state exact at `exit`.
fn sync(f: &Function, v: &[u64], m: &mut Machine, exit: Snap) {
    let (s, map) = f.snap(exit);
    for &(r, x) in map {
        m.regs[r.0 as usize] = v[x.0 as usize];
    }
    m.cycles += u64::from(s.cycles);
    let pc = |pc| match pc {
        Pc::Const(pc) => pc,
        Pc::Value(x) => v[x.0 as usize],
    };
    (m.pc, m.next) = (pc(s.pc), s.next.map(pc));
}

/// Runs a slow path with the exact state. If it resumes, dirty registers go back to being stale in the state, so that
/// an exit that forgets one is caught.
fn slow<T>(f: &Function, v: &[u64], m: &mut Machine, exit: Snap, h: impl FnOnce(&mut Machine) -> Slow<T>) -> Option<T> {
    let (regs, pc) = (m.regs.clone(), (m.pc, m.next));
    sync(f, v, m, exit);
    let (exact, at) = (m.regs.clone(), (m.pc, m.next));
    match h(m) {
        Slow::Leave => None,
        Slow::Resume(x) => {
            assert!(m.regs == exact && (m.pc, m.next) == at, "a slow path changed registers and resumed");
            (m.regs, (m.pc, m.next)) = (regs, pc);
            m.cycles -= u64::from(f.snap(exit).0.cycles);
            Some(x)
        }
    }
}

/// Where in the space's bytes an access starts, if its address is good and in plain memory.
fn plain(g: &Guest, acc: Access, addr: u64) -> Option<usize> {
    let s = &g.spaces[acc.space.0 as usize];
    let ok = addr.is_multiple_of(s.align(acc.bytes).into()) && addr & s.check_mask == s.check_value;
    ok.then_some((addr & s.offset_mask) as usize)
}

/// Whether an access is as good as `known` says: aligned and in plain memory. In a guarded space it may also be near that,
/// unless it has no exit.
fn fair(g: &Guest, acc: Access, (base, offset): (u64, i32), known: Known) -> bool {
    let s = &g.spaces[acc.space.0 as usize];
    let addr = s.addr.cut(base.wrapping_add(offset as u64));
    if s.guarded && known != Known::Fast {
        return addr.is_multiple_of(s.align(acc.bytes).into()) && near(base, offset);
    }
    plain(g, acc, addr).is_some()
}

/// The entries of a table for the bytes of an access. An aligned one has a single entry.
fn entries(t: ByteMap, at: usize, acc: Access) -> std::ops::RangeInclusive<usize> {
    at >> t.shift..=(at + acc.bytes as usize - 1) >> t.shift
}

/// The same, if it takes the fast path.
fn fast(g: &Guest, m: &Machine, acc: Access, addr: u64, store: bool) -> Option<usize> {
    let SpaceId(i) = acc.space;
    let at = plain(g, acc, addr)?;
    let protected = |t| entries(t, at, acc).any(|e| m.spaces[i as usize].protect[e] != 0);
    let blocked = store && g.spaces[i as usize].protect.is_some_and(protected);
    (!blocked).then_some(at)
}

/// Stores to plain memory and marks it dirty.
fn put(g: &Guest, m: &mut Machine, acc: Access, at: usize, value: u64) {
    let space = &mut m.spaces[acc.space.0 as usize];
    write(&mut space.bytes, acc, at, value);
    if let Some(d) = g.spaces[acc.space.0 as usize].dirty {
        space.dirty[entries(d, at, acc)].fill(1);
    }
}

/// Does what [`Op::Check`] says. False if something is wrong.
fn check(g: &Guest, m: &mut Machine, id: SpaceId, base: u64, (lo, hi): (i32, i32), align: u8, ask: Ask) -> bool {
    let (s, memory) = (&g.spaces[id.0 as usize], &mut m.spaces[id.0 as usize]);
    let at = |o: i32| s.addr.cut(base.wrapping_add(o as u64));
    let aligned = at(lo).is_multiple_of(align.into());
    let plain = || (lo..hi).all(|o| at(o) & s.check_mask == s.check_value);
    match ask {
        Ask::Address => return aligned && plain(),
        Ask::Align => return aligned,
        Ask::Near => return aligned && i32::try_from(base as i64).is_ok(),
        Ask::Tables => {
            assert!(aligned && (s.guarded || plain()), "a check takes addresses for plain memory that are not")
        }
    }
    // In a guarded space, the table goes on for 4 GiB. Here it ends with plain memory, and all other entries stay zero.
    let entry = |t: ByteMap, o| {
        let at = if s.guarded {
            at(o).wrapping_sub(s.check_value) as u32 as usize
        } else {
            (at(o) & s.offset_mask) as usize
        };
        at >> t.shift
    };
    let zero = |x: Option<&u8>| if s.guarded { x.is_none_or(|&x| x == 0) } else { *x.unwrap() == 0 };
    let ok = s.protect.is_none_or(|t| (lo..hi).all(|o| zero(memory.protect.get(entry(t, o)))));
    if let (true, Some(t)) = (ok, s.dirty) {
        for o in lo..hi {
            match memory.dirty.get_mut(entry(t, o)) {
                Some(x) => *x = 1,
                None => assert!(s.guarded, "a check marks memory that is not there"),
            }
        }
    }
    ok
}

/// The value at `at`, zero-extended.
pub fn read(bytes: &[u8], acc: Access, at: usize) -> u64 {
    let b = bytes[at..at + acc.bytes as usize].iter();
    let join = |x, &b| x << 8 | u64::from(b);
    if acc.big { b.fold(0, join) } else { b.rev().fold(0, join) }
}

/// Puts `value` at `at`.
pub fn write(bytes: &mut [u8], acc: Access, at: usize, value: u64) {
    let n = acc.bytes as usize;
    for i in 0..n {
        let byte = if acc.big { n - 1 - i } else { i };
        bytes[at + i] = (value >> (8 * byte)) as u8;
    }
}
