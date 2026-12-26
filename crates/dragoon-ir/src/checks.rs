//! Merges the checks of memory accesses that share a base register.
//!
//! Every access checks that its address is aligned and in plain memory, and every store looks up and marks its page in the
//! space's tables. Guests reach most of their memory through few registers, with small offsets, so one [`Op::Check`] can
//! do this for a whole group. The accesses it covers need no check and no exit. They stay where they are: nothing is
//! moved or dropped.
//!
//! A check goes before the first access of its group and covers those it dominates. It relies on two promises of the
//! emulator (`docs/ir.md`, "Memory"): plain memory stays plain, and no handler that resumes protects memory or takes back
//! a dirty mark.
//!
//! In a guarded space (`Space::guarded`), most of an address needs no check, because a wrong one faults. What remains is
//! whether it is aligned and near enough to plain memory, which is certain for the results of 32-bit instructions. The
//! accesses keep their exits.
//!
//! A check that fails leaves the region with nothing done. The emulator must then go on with a region that has not been
//! through this pass, which has the ordinary slow paths.

use crate::cfg::Cfg;
use crate::guest::{ByteMap, Guest, Space, SpaceId};
use crate::ir::*;
use crate::sem;
use crate::signed::signed;

/// The most bytes one check covers. Larger ones fail more often near the ends of memory.
const SPAN: i64 = 1 << 14;
/// How far a value may be from the one it is computed from and still count as the same base.
const MOVED: i64 = 1 << 24;
/// Accesses with a larger offset than this keep their own checks. Sums with others could not be told from small ones.
const FAR: i64 = 1 << 30;
/// How many groups with the same base to look at for one access, so that compile time stays in step with code size.
const TRIES: usize = 8;
/// Stands for the address 0, the base of all constant addresses. Their offsets are from the start of plain memory.
const FIXED: Value = Value(u32::MAX);

/// Merges what can be merged. Gives false if that was nothing. Non-constant accesses keep a check of their own if `own` says
/// so for their pc, along with later accesses in the same region sharing that base root. The emulator asks for that once an
/// access has faulted or a merged check has failed repeatedly, so slow paths and devices stay in compiled code.
pub fn merge(g: &Guest, f: &mut Function, own: &dyn Fn(u64) -> bool) -> bool {
    let cfg = Cfg::new(f).expect("the region is broken");
    let same = same_values(g, f, &cfg);
    let signed = if g.spaces.iter().any(|s| s.guarded && s.addr == Type::I64) { signed(g, f, &cfg) } else { vec![] };
    let unmerged = vec![false; f.insts.len()];
    let mut pass =
        Pass { g, own, cfg, signed, origins: vec![], unmerged, groups: vec![], last: vec![], accesses: vec![] };
    pass.group(f, &same);
    pass.place(f)
}

/// For each value, an earlier one that is certainly equal, or itself. Finds registers that were written back and read
/// again. Also computes what has become constant that way.
fn same_values(g: &Guest, f: &mut Function, cfg: &Cfg) -> Vec<Value> {
    let mut same: Vec<Value> = (0..f.insts.len() as u32).map(Value).collect();
    if !f.blocks.iter().flat_map(|b| &b.insts).any(|&v| matches!(f.inst(v).op, Op::Sync { .. } | Op::Call { .. })) {
        return same;
    }
    // Blocks that may run between two visits to the same loop header, as ranges of the order. Every cycle lies in one.
    let mut loops: Vec<(usize, usize)> = vec![];
    for (h, &b) in cfg.order.iter().enumerate() {
        loops.extend(cfg.preds[b].iter().map(|&p| (h, cfg.rank[p])).filter(|e| e.1 >= h));
    }
    loops.sort_unstable();
    loops.dedup_by(|b, a| {
        let overlap = b.0 <= a.1;
        if overlap {
            a.1 = a.1.max(b.1);
        }
        overlap
    });
    let mut written: Vec<Vec<bool>> = vec![vec![false; g.regs.len()]; loops.len()];
    for (&(from, to), w) in loops.iter().zip(&mut written) {
        for &v in cfg.order[from..=to].iter().flat_map(|&b| &f.blocks[b].insts) {
            match f.inst(v).op {
                Op::Sync { exit } => f.snap(exit).1.iter().for_each(|(r, _)| w[r.0 as usize] = true),
                Op::Call { helper, exit, .. } => {
                    f.snap(exit).1.iter().for_each(|(r, _)| w[r.0 as usize] = true);
                    g.helpers[helper.0 as usize].writes.iter().for_each(|r| w[r.0 as usize] = true);
                }
                _ => {}
            }
        }
    }

    // What the guest state holds in each register at the end of each block, if some value is known to be the same.
    let mut out: Vec<Vec<Option<Value>>> = vec![vec![]; f.blocks.len()];
    for (rank, &b) in cfg.order.iter().enumerate() {
        let mut forward = cfg.preds[b].iter().filter(|&&p| cfg.rank[p] < rank);
        let mut now = forward.next().map_or_else(|| vec![None; g.regs.len()], |&p| out[p].clone());
        for &p in forward {
            now.iter_mut().zip(&out[p]).for_each(|(a, b)| *a = a.filter(|_| a == b));
        }
        let mut back = cfg.preds[b].iter().filter(|&&p| cfg.rank[p] >= rank).peekable();
        if back.peek().is_some() {
            if back.all(|&p| cfg.dominates(b, p)) {
                let l = loops.iter().position(|l| (l.0..=l.1).contains(&rank)).unwrap();
                now.iter_mut().zip(&written[l]).filter(|x| *x.1).for_each(|(a, _)| *a = None);
            } else {
                now.fill(None);
            }
        }
        for i in 0..f.blocks[b].insts.len() {
            let v = f.blocks[b].insts[i];
            let Inst { op, ty } = *f.inst(v);
            match op {
                Op::Get(r) => {
                    let known = *now[r.0 as usize].get_or_insert(v);
                    same[v.0 as usize] = known;
                    if let Op::Const(x) = f.inst(known).op {
                        f.insts[v.0 as usize].op = Op::Const(x);
                    }
                }
                Op::Sync { exit } | Op::Call { exit, .. } => {
                    f.snap(exit).1.iter().for_each(|&(r, x)| now[r.0 as usize] = Some(same[x.0 as usize]));
                    if let Op::Call { helper, .. } = op {
                        g.helpers[helper.0 as usize].writes.iter().for_each(|r| now[r.0 as usize] = None);
                    }
                }
                _ => {
                    if let Some(x) = sem::fold(f, op, ty) {
                        f.insts[v.0 as usize].op = Op::Const(x);
                    }
                }
            }
        }
        out[b] = now;
    }
    same
}

/// A value as another one plus a constant.
#[derive(Clone, Copy)]
struct Origin {
    root: Value,
    offset: i64,
    /// Whether the sum was cut to 32 bits and sign-extended again on the way, so that the root's upper half does not
    /// matter. If so, the value is only certain if the root plus everything from `lo` to `hi` is plain memory. In a guarded
    /// space, where only the lower half has to be certain, this says that the value is known to be sign-extended.
    cut: bool,
    lo: i64,
    hi: i64,
}

impl Origin {
    /// The value itself.
    fn new(root: Value) -> Self {
        Self { root, offset: 0, cut: false, lo: i64::MAX, hi: i64::MIN }
    }
}

/// Accesses that one check covers.
#[derive(Clone, Copy)]
struct Group {
    /// Whether it is for the space's tables. The addresses are then in other groups, whose checks come first.
    tables: bool,
    space: usize,
    root: Value,
    cut: bool,
    /// Where the check goes: before this instruction of this block.
    block: usize,
    at: usize,
    /// The first access's base, as an offset from the root, and its exit.
    base: (Value, i64),
    exit: Snap,
    /// The bytes covered, as offsets from the root.
    lo: i64,
    hi: i64,
    /// The root plus `phase` is a multiple of `align`.
    align: i64,
    phase: i64,
    /// Accesses in the same block as the check, which certainly follow it, and in others.
    near: usize,
    far: usize,
    /// How many entries of each table the former would look at by themselves.
    looks: usize,
    /// The previous group with this root.
    before: Option<usize>,
}

struct Pass<'g> {
    g: &'g Guest,
    own: &'g dyn Fn(u64) -> bool,
    cfg: Cfg,
    /// Which values are sign-extended 32-bit numbers, if there is a guarded space.
    signed: Vec<bool>,
    origins: Vec<Origin>,
    /// Base roots whose accesses have an `own` pc and must not be merged into hoisted checks.
    unmerged: Vec<bool>,
    groups: Vec<Group>,
    /// The latest group of each root. The last entry is for [`FIXED`].
    last: Vec<Option<usize>>,
    accesses: Vec<Covered>,
}

/// An access with an address that is or can be known.
struct Covered {
    inst: Value,
    /// The group for its address, unless it is constant.
    address: Option<usize>,
    /// The group for its tables, if it needs any.
    tables: Option<usize>,
}

impl Pass<'_> {
    fn origin(&self, f: &Function, v: Value, same: &[Value]) -> Origin {
        let of = |v: Value| self.origins[v.0 as usize];
        let constant = |v: Value| match *f.inst(v) {
            Inst { op: Op::Const(x), ty: Some(t) } => Some(t.signed(x)),
            _ => None,
        };
        let moved = |v: Value, by: i64| {
            let o = of(v);
            let offset = o.offset.checked_add(by).filter(|x| (-MOVED..MOVED).contains(x))?;
            Some(Origin { offset, ..o })
        };
        let found = match f.inst(v).op {
            Op::Get(_) if same[v.0 as usize] != v => Some(of(same[v.0 as usize])),
            Op::Bin(Bin::Add, a, b) => match (constant(a), constant(b)) {
                (_, Some(c)) => moved(a, c),
                (Some(c), _) => moved(b, c),
                _ => None,
            },
            Op::Bin(Bin::Sub, a, b) => constant(b).and_then(|c| moved(a, c.checked_neg()?)),
            // The lower half of a sum is certain.
            Op::Cast(Cast::Trunc, a) if f.inst(v).ty == Some(Type::I32) => {
                Some(Origin { root: of(a).root, offset: of(a).offset, ..Origin::new(a) })
            }
            Op::Cast(Cast::SExt, a) if f.inst(a).ty == Some(Type::I32) => {
                let o = of(a);
                Some(Origin { cut: true, lo: o.offset, hi: o.offset + 1, ..o })
            }
            _ => None,
        };
        found.unwrap_or(Origin::new(v))
    }

    /// Finds the groups.
    fn group(&mut self, f: &Function, same: &[Value]) {
        self.origins = vec![Origin::new(FIXED); f.insts.len()];
        self.last = vec![None; f.insts.len() + 1];
        for rank in 0..self.cfg.order.len() {
            let block = self.cfg.order[rank];
            for &p in &f.blocks[block].params {
                self.origins[p.0 as usize] = Origin::new(p);
            }
            for (at, &v) in f.blocks[block].insts.iter().enumerate() {
                if let Op::Load { acc, base, offset, exit, .. } | Op::Store { acc, base, offset, exit, .. } =
                    f.inst(v).op
                {
                    self.access(f, (block, at, v), acc, (base, offset), exit);
                }
                self.origins[v.0 as usize] = self.origin(f, v, same);
            }
        }
    }

    fn access(
        &mut self,
        f: &Function,
        (block, at, inst): (usize, usize, Value),
        acc: Access,
        (base, offset): (Value, i32),
        exit: Snap,
    ) {
        let space = acc.space.0 as usize;
        let s = &self.g.spaces[space];
        // If all addresses are good, the check of a whole range needs an entry that stops it from going past the end. With the
        // emulator's own addresses there is no end.
        let open = s.open() && (s.protect.is_some() || s.flat() && s.dirty.is_some());
        let store = matches!(f.inst(inst).op, Op::Store { .. });
        if s.piece().is_none() && !open || s.flat() && !store {
            return;
        }
        let (bytes, align, offset) = (i64::from(acc.bytes), s.align(acc.bytes), i64::from(offset));
        let fixed = if let Op::Const(x) = f.inst(base).op {
            let start = s.addr.cut(x.wrapping_add(offset as u64));
            let Some(at) = s.plain(start).filter(|_| start.is_multiple_of(align.into())) else { return };
            Some(at as i64)
        } else {
            None
        };
        let faulted = matches!(f.snaps[exit.0 as usize].pc, Pc::Const(pc) if (self.own)(pc));
        let mut o = self.origins[base.0 as usize];
        if offset.abs() >= FAR {
            return;
        }
        if fixed.is_none() && (faulted || (o.root != FIXED && self.unmerged[o.root.0 as usize])) {
            if faulted && o.root != FIXED {
                self.unmerged[o.root.0 as usize] = true;
            }
            return;
        }
        let signed = |x: u64| i32::try_from(x as i64).is_ok();
        if let Some(start) = fixed {
            o = Origin { offset: start - offset, ..Origin::new(FIXED) };
        } else if open {
            // The upper half does not matter anyway.
            o = Origin { offset: o.offset, ..Origin::new(o.root) };
        } else if s.guarded {
            let near = s.addr == Type::I32 || self.signed[base.0 as usize];
            o = Origin { offset: o.offset, cut: near, ..Origin::new(o.root) };
        } else if o.cut && !(signed(s.check_value) && signed(s.check_value | (s.piece().unwrap() - 1))) {
            // Not every address here is a sign-extended 32-bit number.
            o = Origin::new(base);
        }
        let start = o.offset + offset;
        let mut new = Group {
            tables: false,
            space,
            root: o.root,
            cut: o.cut,
            block,
            at,
            base: (base, o.offset),
            exit,
            lo: o.lo.min(start),
            hi: o.hi.max(start + bytes),
            align: align.into(),
            phase: start,
            near: 0,
            far: 0,
            looks: tables(s).map(|t| if fixed.is_some() { 1 } else { t.points(0, bytes as i32, align).count() }).sum(),
            before: None,
        };
        let address = (fixed.is_none() && !open).then(|| {
            let span = if s.guarded { i64::MAX } else { SPAN };
            self.join(new, span.min(s.piece().unwrap() as i64), |_, g| {
                // Whether the smaller alignment follows from the larger one. A stricter one may only be asked for if this
                // access certainly runs as well. Otherwise it may be the very thing that a branch in between tests.
                (start - g.phase) % new.align.min(g.align) == 0 && (new.align <= g.align || g.block == block)
            })
        });
        let tables = (store && tables(s).next().is_some()).then(|| {
            (new.tables, new.lo, new.hi) = (true, start, start + bytes);
            // A longer range would need more entries, and may not pay any more.
            let span = s.protect.or(s.dirty.filter(|_| open)).map_or(SPAN, |t| 1 << t.shift);
            // There are entries for plain memory only, so the addresses must have been checked by then.
            self.join(new, span, |p, g| {
                address.is_none_or(|a| {
                    let a = &p.groups[a];
                    if a.block == g.block { a.at <= g.at } else { p.cfg.dominates(a.block, g.block) }
                })
            })
        });
        self.accesses.push(Covered { inst, address, tables });
    }

    /// Adds an access to a group that covers it, or can be made to, or to the new one it comes with.
    fn join(&mut self, new: Group, span: i64, fits: impl Fn(&Self, &Group) -> bool) -> usize {
        let last = (new.root.0 as usize).min(self.last.len() - 1);
        let mut next = self.last[last];
        for _ in 0..TRIES {
            let Some(i) = next else { break };
            let g = &self.groups[i];
            next = g.before;
            let (lo, hi) = (g.lo.min(new.lo), g.hi.max(new.hi));
            if (g.space, g.tables) == (new.space, new.tables)
                && (new.cut || !g.cut)
                && hi - lo <= span
                && self.cfg.dominates(g.block, new.block)
                && fits(self, g)
            {
                let g = &mut self.groups[i];
                (g.lo, g.hi) = (lo, hi);
                if new.align > g.align && !g.tables {
                    (g.align, g.phase) = (new.align, new.phase);
                }
                if g.block == new.block {
                    (g.near, g.looks) = (g.near + 1, g.looks + new.looks);
                } else {
                    g.far += 1;
                }
                return i;
            }
        }
        self.groups.push(Group { near: 1, before: self.last[last], ..new });
        self.last[last] = Some(self.groups.len() - 1);
        self.groups.len() - 1
    }

    /// Whether one look at the tables for the whole group costs less than one for every access.
    fn pays(&self, g: &Group) -> bool {
        let s = &self.g.spaces[g.space];
        let entries = |t: ByteMap| match g.root {
            FIXED if !s.flat() => (((g.hi - 1) >> t.shift) - (g.lo >> t.shift) + 1) as usize,
            _ => t.points(0, (g.hi - g.lo) as i32, g.known_align()).count(),
        };
        let all = tables(s).map(entries).sum::<usize>();
        // Marks alone have no exit, so the group's own cost nothing more than those of its first access.
        all < g.looks || all == g.looks && g.far > 0 && s.protect.is_none()
    }

    /// Puts the checks in, and notes at each access what they establish.
    fn place(&self, f: &mut Function) -> bool {
        let mut keep: Vec<bool> = self
            .groups
            .iter()
            .map(|g| if g.tables { self.pays(g) } else { self.guarded(g) || g.near + g.far > 1 })
            .collect();
        for a in &self.accesses {
            if let (Some(t), Some(a)) = (a.tables, a.address) {
                keep[a] |= keep[t];
            }
        }
        let mut changed = false;
        for a in &self.accesses {
            let address = a.address.is_none_or(|g| keep[g]);
            let faults = a.address.is_some_and(|g| self.guarded(&self.groups[g]));
            let tables = a.tables.is_none_or(|g| keep[g]);
            let op = &mut f.insts[a.inst.0 as usize].op;
            let load = matches!(op, Op::Load { .. });
            if let Op::Load { known, .. } | Op::Store { known, .. } = op {
                *known = match (address, tables) {
                    (true, true) if faults && !load => Known::Marked,
                    (true, true) if !faults => Known::Fast,
                    (true, _) => Known::Address,
                    _ => Known::Nothing,
                };
                changed |= *known != Known::Nothing;
            }
        }
        // From the last to the first, so that places stay valid. At the same place, addresses come before tables.
        let mut checks: Vec<&Group> = self.groups.iter().zip(&keep).filter(|x| *x.1).map(|x| x.0).collect();
        checks.sort_by_key(|g| std::cmp::Reverse((g.block, g.at, g.tables)));
        for g in &checks {
            let ask = match (g.tables, self.guarded(g)) {
                (true, _) => Ask::Tables,
                (_, false) => Ask::Address,
                (_, true) if !g.cut => Ask::Near,
                (_, true) if g.align == 1 => continue,
                _ => Ask::Align,
            };
            // The start is rounded down to where the alignment applies. Without a range, any such place will do.
            let (align, lo, hi) = match ask {
                Ask::Tables => (g.known_align().into(), g.lo, g.hi),
                Ask::Address => (g.align, g.phase + (g.lo - g.phase).div_euclid(g.align) * g.align, g.hi),
                Ask::Align | Ask::Near => (g.align, g.phase, g.phase + g.align),
            };
            let (base, at) = g.base;
            // An exit of its own, because the access may still take the other one.
            f.snaps.push(f.snaps[g.exit.0 as usize]);
            let exit = Snap(f.snaps.len() as u32 - 1);
            f.insts.push(Inst {
                op: Op::Check {
                    space: SpaceId(g.space as u8),
                    base,
                    lo: (lo - at) as i32,
                    hi: (hi - at) as i32,
                    align: align as u8,
                    ask,
                    exit,
                },
                ty: None,
            });
            f.blocks[g.block].insts.insert(g.at, Value(f.insts.len() as u32 - 1));
        }
        changed
    }

    /// Whether the check of the group's addresses can leave most of the work to faults.
    fn guarded(&self, g: &Group) -> bool {
        self.g.spaces[g.space].guarded
    }
}

/// The tables a store has to look at.
fn tables(s: &Space) -> impl Iterator<Item = ByteMap> {
    [s.protect, s.dirty].into_iter().flatten()
}

impl Group {
    /// What the root plus `lo` is certainly a multiple of.
    fn known_align(&self) -> u8 {
        let off = self.lo - self.phase;
        if off == 0 { self.align as u8 } else { 1 << off.trailing_zeros().min(self.align.trailing_zeros()) }
    }
}
