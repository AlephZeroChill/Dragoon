//! The rules every region obeys (`docs/ir.md`, "Rules"). Run after building and after every pass.

use crate::cfg::Cfg;
use crate::guest::{Base, ByteMap, Guest, Reg, Storage};
use crate::ir::*;

/// Checks `f`, returning the first broken rule.
pub fn verify(g: &Guest, f: &Function) -> Result<(), String> {
    let v = Verifier::new(g, f)?;
    for &b in &v.cfg.order {
        v.block(b).map_err(|e| format!("b{b}: {e}"))?;
    }
    v.dirty()?;
    v.polls()
}

struct Verifier<'a> {
    g: &'a Guest,
    f: &'a Function,
    cfg: Cfg,
    /// Where each value is defined: block, and position in it (parameters are at 0).
    def: Vec<Option<(usize, usize)>>,
}

/// Whether it is neither a condition nor a vector.
fn number(t: Type) -> bool {
    matches!(t, Type::I32 | Type::I64)
}

/// Whether such lanes can be floating-point numbers.
fn float(l: Lane) -> bool {
    matches!(l, Lane::L32 | Lane::L64)
}

macro_rules! check {
    ($c:expr, $($m:tt)*) => { if !$c { return Err(format!($($m)*)); } };
}

impl<'a> Verifier<'a> {
    fn new(g: &'a Guest, f: &'a Function) -> Result<Self, String> {
        let n = f.blocks.len();
        check!(n > 0 && f.blocks[0].params.is_empty(), "the entry block is missing or has parameters");
        let cfg = Cfg::new(f)?;
        let mut def = vec![None; f.insts.len()];
        for (i, b) in f.blocks.iter().enumerate() {
            let params = b.params.iter().map(|v| (v, 0));
            for (v, at) in params.chain(b.insts.iter().enumerate().map(|(k, v)| (v, k + 1))) {
                check!((v.0 as usize) < f.insts.len(), "b{i}: v{} does not exist", v.0);
                check!(def[v.0 as usize].replace((i, at)).is_none(), "v{} is placed twice", v.0);
                check!((f.inst(*v).op == Op::Param) == (at == 0), "v{} is misplaced", v.0);
            }
        }
        Ok(Self { g, f, cfg, def })
    }

    /// The type of `v`, which must be defined before position `at` of block `b`.
    fn usable(&self, v: Value, b: usize, at: usize) -> Result<Type, String> {
        let Some(&Some((d, k))) = self.def.get(v.0 as usize) else { return Err(format!("v{} is not defined", v.0)) };
        check!(self.cfg.dominates(d, b) && (d != b || k < at), "v{} is used where it may not be defined", v.0);
        self.f.inst(v).ty.ok_or_else(|| format!("v{} has no result", v.0))
    }

    fn exit(&self, s: Snap, b: usize, at: usize) -> Result<(), String> {
        check!((s.0 as usize) < self.f.snaps.len(), "s{} does not exist", s.0);
        let (snap, map) = self.f.snap(s);
        for pc in [Some(snap.pc), snap.next].into_iter().flatten() {
            if let Pc::Value(v) = pc {
                check!(number(self.usable(v, b, at)?), "s{}: pc is no number", s.0);
            }
        }
        check!(map.is_sorted_by(|x, y| x.0 < y.0), "s{}: registers out of order", s.0);
        for &(r, v) in map {
            check!((r.0 as usize) < self.g.regs.len(), "s{}: no register {}", s.0, r.0);
            let t = self.usable(v, b, at)?;
            check!(t == self.g.reg_type(r), "s{}: v{} has the wrong type for its register", s.0, v.0);
        }
        Ok(())
    }

    fn block(&self, b: usize) -> Result<(), String> {
        let data = &self.f.blocks[b];
        for (k, &v) in data.insts.iter().enumerate() {
            self.inst(self.f.inst(v), b, k + 1).map_err(|e| format!("v{}: {e}", v.0))?;
        }
        let end = data.insts.len() + 1;
        match &data.term {
            Term::Branch(c, ..) => check!(self.usable(*c, b, end)? == Type::I1, "branch on a non-condition"),
            Term::Leave(_, s) => self.exit(*s, b, end)?,
            Term::Jump(_) => {}
            Term::Enter(all) => {
                check!(b == 0, "b{b} is not the first and cannot have the entries");
                check!(data.insts.iter().all(|&v| self.f.inst(v).op.exit().is_none()), "an exit before the entries");
                check!(all.first().is_some_and(|e| e.0 == self.f.entry), "the first entry has another pc");
                let mut pcs = self.f.entries();
                pcs.sort_unstable();
                check!(pcs.is_sorted_by(|x, y| x < y), "two entries with the same pc");
                check!(all.iter().all(|e| e.1.args.is_empty()), "an entry's block has parameters");
            }
        }
        for e in data.term.edges() {
            let params = &self.f.blocks[e.to.0 as usize].params;
            check!(e.args.len() == params.len(), "wrong argument count for b{}", e.to.0);
            for (&a, &p) in e.args.iter().zip(params) {
                check!(Some(self.usable(a, b, end)?) == self.f.inst(p).ty, "v{} has the wrong type for v{}", a.0, p.0);
            }
        }
        Ok(())
    }

    fn inst(&self, i: &Inst, b: usize, at: usize) -> Result<(), String> {
        let ty = |v| self.usable(v, b, at);
        if let Some(s) = i.op.exit() {
            self.exit(s, b, at)?;
        }
        let want = match i.op {
            Op::Param => unreachable!("placement was checked"),
            Op::Const(x) => {
                check!(i.ty.is_some_and(|t| t != Type::V128 && t.cut(x) == x), "constant does not fit");
                i.ty
            }
            Op::Assumed(a) => {
                let a = self.f.assumptions.get(a as usize).ok_or("no such assumption")?;
                check!(i.ty.is_some_and(|t| t != Type::V128 && t.cut(a.value) == a.value), "constant does not fit");
                i.ty
            }
            Op::Bin(op, x, y) => {
                check!(ty(x)? == ty(y)?, "operand types differ");
                let bits = matches!(op, Bin::And | Bin::Or | Bin::Xor);
                check!(number(ty(x)?) || bits, "arithmetic on conditions or vectors");
                Some(ty(x)?)
            }
            Op::Un(_, x) => {
                check!(number(ty(x)?), "operand is no number");
                Some(ty(x)?)
            }
            Op::Cast(op, x) => {
                let (from, to) = (ty(x)?.bits(), i.ty.map_or(0, Type::bits));
                let ok = match op {
                    Cast::ZExt if to == 128 => from == 32 || from == 64,
                    Cast::Trunc if from == 128 => to == 32 || to == 64,
                    _ if to.max(from) == 128 => false,
                    Cast::ZExt | Cast::SExt => to > from,
                    Cast::Trunc => to != 0 && to < from,
                    Cast::FToF => to != from && to > 1 && from > 1,
                    Cast::FWiden => (from, to) == (32, 64),
                    Cast::FCut => (from, to) == (64, 32),
                    Cast::SToF | Cast::FToS => to > 1 && from > 1,
                };
                check!(ok, "bad conversion");
                i.ty
            }
            Op::Cmp(op, x, y) => {
                check!(ty(x)? == ty(y)?, "operand types differ");
                let equal = ty(x)? == Type::I1 && matches!(op, Cmp::Eq | Cmp::Ne);
                check!(number(ty(x)?) || equal, "conditions and vectors have no order");
                Some(Type::I1)
            }
            Op::Fma { a, b, c, .. } => {
                check!(number(ty(a)?) && ty(a)? == ty(b)? && ty(a)? == ty(c)?, "operand types differ");
                if i.ty == Some(Type::I32) { i.ty } else { Some(ty(a)?) }
            }
            Op::VBin(op, l, x, y) => {
                let ok = match op {
                    VBin::Add | VBin::Sub | VBin::Eq | VBin::GtS => true,
                    VBin::Mul => matches!(l, Lane::L16 | Lane::L32),
                    VBin::MulLowS | VBin::MulLowU => l == Lane::L64,
                    VBin::MinS | VBin::MinU | VBin::MaxS | VBin::MaxU => l != Lane::L64,
                    _ => float(l),
                };
                check!(ok && ty(x)? == Type::V128 && ty(y)? == Type::V128, "bad vector operands");
                Some(Type::V128)
            }
            Op::VUn(op, l, x) => {
                let ok = match op {
                    VUn::Abs | VUn::WidenS | VUn::WidenU => l != Lane::L64,
                    VUn::SToF | VUn::FToS => l == Lane::L32,
                    _ => float(l),
                };
                check!(ok && ty(x)? == Type::V128, "bad vector operand");
                Some(Type::V128)
            }
            Op::VShift(_, l, x, n) => {
                check!(ty(x)? == Type::V128 && u32::from(n) < l.bits(), "bad vector shift");
                Some(Type::V128)
            }
            Op::VFma { lane, a, b, c, .. } => {
                let vectors = [ty(a)?, ty(b)?, ty(c)?] == [Type::V128; 3];
                check!(float(lane) && vectors, "bad vector operands");
                Some(Type::V128)
            }
            Op::Vector(i) => {
                check!((i as usize) < self.f.vectors.len(), "no such constant");
                Some(Type::V128)
            }
            Op::Splat(l, x) => {
                check!(ty(x)? == l.ty(), "a lane of another type");
                Some(Type::V128)
            }
            Op::Extract(l, n, x) => {
                check!(ty(x)? == Type::V128 && u32::from(n) < l.count(), "no such lane");
                Some(l.ty())
            }
            Op::Insert(l, n, x, y) => {
                check!(ty(x)? == Type::V128 && u32::from(n) < l.count(), "no such lane");
                check!(ty(y)? == l.ty(), "a lane of another type");
                Some(Type::V128)
            }
            Op::Shuffle(from, x, y) => {
                let from = self.f.vectors.get(from as usize).ok_or("no such constant")?;
                check!(from.to_le_bytes().into_iter().all(|i| i < 32 || i == 255), "no such byte");
                check!(ty(x)? == Type::V128 && ty(y)? == Type::V128, "bad vector operands");
                Some(Type::V128)
            }
            Op::Lookup(x, y) => {
                check!(ty(x)? == Type::V128 && ty(y)? == Type::V128, "bad vector operands");
                Some(Type::V128)
            }
            Op::Select(c, x, y) => {
                check!(ty(c)? == Type::I1 && ty(x)? == ty(y)?, "bad select operands");
                Some(ty(x)?)
            }
            Op::Get(r) => {
                check!((r.0 as usize) < self.g.regs.len(), "no register {}", r.0);
                Some(self.g.reg_type(r))
            }
            Op::Load { acc, base, known, .. } => {
                self.access(acc, ty(base)?, i.ty, known)?;
                i.ty
            }
            Op::Store { acc, base, value, known, .. } => {
                self.access(acc, ty(base)?, Some(ty(value)?), known)?;
                None
            }
            Op::Cas { acc, base, old, new, .. } => {
                check!(ty(old)? == ty(new)? && !acc.signed && acc.bytes < 16, "bad exchange");
                self.access(acc, ty(base)?, Some(ty(new)?), Known::Nothing)?;
                Some(ty(new)?)
            }
            Op::Check { space, base, lo, hi, align, ask, .. } => {
                let s = self.g.spaces.get(space.0 as usize).ok_or("no such memory space")?;
                check!(ty(base)? == s.addr, "wrong address type for {}", s.name);
                let size = match (s.piece(), s.protect) {
                    (Some(size), _) => size,
                    // The emulator only promises that its last entry is protected.
                    (None, Some(t)) if s.open() && ask == Ask::Tables => 1 << t.shift,
                    (None, None) if s.flat() && ask == Ask::Tables => s.dirty.map_or(0, |t| 1 << t.shift),
                    _ => return Err(format!("{} cannot have this check", s.name)),
                };
                let n = i64::from(hi) - i64::from(lo);
                check!((1..=size as i64).contains(&n) && matches!(align, 1 | 2 | 4 | 8 | 16), "bad range");
                let tables = s.protect.is_some() || s.dirty.is_some();
                check!(ask != Ask::Tables || tables, "{} has no tables", s.name);
                check!(!matches!(ask, Ask::Align | Ask::Near) || s.guarded, "{} is not guarded", s.name);
                None
            }
            Op::Guard { cond, .. } => {
                check!(ty(cond)? == Type::I1, "guard on a non-condition");
                None
            }
            Op::CheckCycles { exit, .. } | Op::Poll { exit } => {
                check!(self.f.snaps.get(exit.0 as usize).is_some_and(|s| s.cycles == 0), "cycles pending");
                None
            }
            Op::Tick(_) | Op::Sync { .. } | Op::Fence => None,
            Op::Call { helper, args, n, .. } | Op::Compute { helper, args, n } => {
                let h = self.g.helpers.get(helper.0 as usize).ok_or("no such helper")?;
                let args = self.f.args.get(args as usize..args as usize + n as usize).ok_or("bad arguments")?;
                let types = args.iter().map(|&a| ty(a)).collect::<Result<Vec<_>, _>>()?;
                check!(types == h.params, "wrong arguments for {}", h.name);
                check!(types.into_iter().chain(h.ret).all(number), "{} uses conditions or vectors", h.name);
                let computes = !matches!(i.op, Op::Compute { .. }) || h.writes.is_empty() && h.ret.is_some();
                check!(computes, "{} does more than compute", h.name);
                h.ret
            }
        };
        check!(i.ty == want, "result type is {:?}, not {want:?}", i.ty);
        Ok(())
    }

    fn access(&self, acc: Access, addr: Type, value: Option<Type>, known: Known) -> Result<(), String> {
        let s = self.g.spaces.get(acc.space.0 as usize).ok_or("no such memory space")?;
        check!(addr == s.addr, "wrong address type for {}", s.name);
        check!(!s.guarded || s.guardable(), "{} cannot be guarded", s.name);
        check!(known != Known::Marked || s.guarded, "{} is not guarded", s.name);
        let far = s.dirty.is_none_or(|t| t.base == Base::Zero);
        check!(
            !s.flat() || s.addr == Type::I64 && !s.margin && s.protect.is_none() && far,
            "{} cannot be flat",
            s.name
        );
        check!(
            s.flat() || [s.dirty, s.protect].iter().flatten().all(|t| t.base != Base::Zero),
            "{} is not flat",
            s.name
        );
        let beyond = |t: ByteMap| u32::from(t.beyond) < 1 << t.shift;
        check!(s.dirty.is_none_or(beyond) && s.protect.is_none_or(|t| t.beyond == 0), "{} has bad tables", s.name);
        check!(matches!(acc.bytes, 1 | 2 | 4 | 8 | 16), "bad access size");
        let vector = acc.bytes == 16;
        check!(vector == (value == Some(Type::V128)), "only vectors have 16 bytes, and always");
        check!(!vector || !acc.big && !acc.signed && s.storage == Storage::Bytes, "bad vector access");
        check!(value.is_some_and(|t| t != Type::I1 && t.bits() >= u32::from(acc.bytes) * 8), "value too narrow");
        Ok(())
    }

    /// A register that one exit lists as dirty stays dirty until a call or `sync` writes it back to the state, so every
    /// later exit must list it too (unless `partial_exits` permits omitting dead registers), and nothing may read a dirty
    /// register back from the state.
    fn dirty(&self) -> Result<(), String> {
        let partial = self.f.partial_exits;
        let mut entry: Vec<Vec<Reg>> = vec![vec![]; self.f.blocks.len()];
        let mut work = self.cfg.order.clone();
        work.reverse();
        while let Some(b) = work.pop() {
            let mut now = entry[b].clone();
            let data = &self.f.blocks[b];
            let exit = |s, now: &mut Vec<Reg>| {
                let map = self.f.snap(s).1;
                if partial {
                    for &(r, _) in map {
                        if let Err(i) = now.binary_search(&r) {
                            now.insert(i, r);
                        }
                    }
                } else {
                    if let Some(r) = now.iter().find(|r| map.binary_search_by_key(*r, |x| x.0).is_err()) {
                        return Err(format!(
                            "b{b}: s{} does not list {}, which is dirty",
                            s.0, self.g.regs[r.0 as usize].name
                        ));
                    }
                    *now = map.iter().map(|x| x.0).collect();
                }
                Ok(())
            };
            for &v in &data.insts {
                let op = self.f.inst(v).op;
                if let Some(s) = op.exit() {
                    exit(s, &mut now)?;
                }
                match op {
                    Op::Call { helper, exit, .. } if partial => {
                        let map = self.f.snap(exit).1;
                        let writes = &self.g.helpers[helper.0 as usize].writes;
                        now.retain(|r| map.binary_search_by_key(r, |x| x.0).is_err() && !writes.contains(r));
                    }
                    Op::Sync { exit } if partial => {
                        let map = self.f.snap(exit).1;
                        now.retain(|r| map.binary_search_by_key(r, |x| x.0).is_err());
                    }
                    Op::Call { .. } | Op::Sync { .. } => now.clear(),
                    Op::Get(r) => check!(!now.contains(&r), "b{b}: v{} reads a dirty register", v.0),
                    _ => {}
                }
            }
            if let Term::Leave(_, s) = data.term {
                exit(s, &mut now)?;
            }
            for e in data.term.edges() {
                let to = &mut entry[e.to.0 as usize];
                let before = to.len();
                now.iter().for_each(|r| {
                    if let Err(i) = to.binary_search(r) {
                        to.insert(i, *r);
                    }
                });
                if to.len() != before {
                    work.push(e.to.0 as usize);
                }
            }
        }
        Ok(())
    }

    /// Every loop must poll, or the emulator could never get control back.
    fn polls(&self) -> Result<(), String> {
        let polls = |b: usize| self.f.blocks[b].insts.iter().any(|&v| matches!(self.f.inst(v).op, Op::Poll { .. }));
        // Removing the polling blocks must leave no cycle.
        let mut state = vec![0u8; self.f.blocks.len()];
        for root in 0..state.len() {
            if state[root] != 0 || polls(root) {
                continue;
            }
            let mut stack = vec![(root, 0)];
            state[root] = 1;
            while let Some((b, i)) = stack.pop() {
                let Some(e) = self.f.blocks[b].term.edge(i) else {
                    state[b] = 2;
                    continue;
                };
                stack.push((b, i + 1));
                let to = e.to.0 as usize;
                check!(state[to] != 1, "the loop through b{to} never polls");
                if state[to] == 0 && !polls(to) {
                    state[to] = 1;
                    stack.push((to, 0));
                }
            }
        }
        Ok(())
    }
}
