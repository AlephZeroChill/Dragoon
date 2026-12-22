//! The rules every region obeys (`docs/ir.md`, "Rules"). Run after building and after every pass.

use crate::guest::{Guest, Reg};
use crate::ir::*;

/// Checks `f`, returning the first broken rule.
pub fn verify(g: &Guest, f: &Function) -> Result<(), String> {
    let v = Verifier::new(g, f)?;
    for &b in &v.order {
        v.block(b).map_err(|e| format!("b{b}: {e}"))?;
    }
    v.dirty()?;
    v.polls()
}

struct Verifier<'a> {
    g: &'a Guest,
    f: &'a Function,
    /// Reverse postorder.
    order: Vec<usize>,
    /// Immediate dominators, by block.
    idom: Vec<usize>,
    /// Position of each block in `order`.
    rank: Vec<usize>,
    /// Where each value is defined: block, and position in it (parameters are at 0).
    def: Vec<Option<(usize, usize)>>,
}

macro_rules! check {
    ($c:expr, $($m:tt)*) => { if !$c { return Err(format!($($m)*)); } };
}

impl<'a> Verifier<'a> {
    fn new(g: &'a Guest, f: &'a Function) -> Result<Self, String> {
        let n = f.blocks.len();
        check!(n > 0 && f.blocks[0].params.is_empty(), "the entry block is missing or has parameters");
        let mut preds = vec![vec![]; n];
        for (i, b) in f.blocks.iter().enumerate() {
            for e in b.term.edges() {
                check!((1..n).contains(&(e.to.0 as usize)), "b{i}: edge to b{}", e.to.0);
                preds[e.to.0 as usize].push(i);
            }
        }

        // Depth-first postorder, reversed.
        let (mut order, mut seen, mut stack) = (vec![], vec![false; n], vec![(0, 0)]);
        seen[0] = true;
        while let Some((b, i)) = stack.pop() {
            if let Some(e) = f.blocks[b].term.edges().nth(i) {
                stack.push((b, i + 1));
                let to = e.to.0 as usize;
                if !std::mem::replace(&mut seen[to], true) {
                    stack.push((to, 0));
                }
            } else {
                order.push(b);
            }
        }
        order.reverse();
        check!(order.len() == n, "b{} is unreachable", seen.iter().position(|s| !s).unwrap());
        let mut rank = vec![0; n];
        order.iter().enumerate().for_each(|(i, &b)| rank[b] = i);

        // Dominators (Cooper, Harvey and Kennedy).
        let mut idom = vec![usize::MAX; n];
        idom[0] = 0;
        let mut changed = true;
        while std::mem::take(&mut changed) {
            for &b in &order[1..] {
                let mut d = usize::MAX;
                for &p in preds[b].iter().filter(|&&p| idom[p] != usize::MAX) {
                    let mut p = p;
                    if d == usize::MAX {
                        d = p;
                    }
                    while p != d {
                        while rank[p] > rank[d] {
                            p = idom[p];
                        }
                        while rank[d] > rank[p] {
                            d = idom[d];
                        }
                    }
                }
                changed |= std::mem::replace(&mut idom[b], d) != d;
            }
        }

        let mut def = vec![None; f.insts.len()];
        for (i, b) in f.blocks.iter().enumerate() {
            let params = b.params.iter().map(|v| (v, 0));
            for (v, at) in params.chain(b.insts.iter().enumerate().map(|(k, v)| (v, k + 1))) {
                check!((v.0 as usize) < f.insts.len(), "b{i}: v{} does not exist", v.0);
                check!(def[v.0 as usize].replace((i, at)).is_none(), "v{} is placed twice", v.0);
                check!((f.inst(*v).op == Op::Param) == (at == 0), "v{} is misplaced", v.0);
            }
        }
        Ok(Self { g, f, order, idom, rank, def })
    }

    /// The type of `v`, which must be defined before position `at` of block `b`.
    fn usable(&self, v: Value, b: usize, at: usize) -> Result<Type, String> {
        let Some(&Some((d, k))) = self.def.get(v.0 as usize) else { return Err(format!("v{} is not defined", v.0)) };
        let mut x = b;
        while self.rank[x] > self.rank[d] {
            x = self.idom[x];
        }
        check!(x == d && (d != b || k < at), "v{} is used where it may not be defined", v.0);
        self.f.inst(v).ty.ok_or_else(|| format!("v{} has no result", v.0))
    }

    fn exit(&self, s: Snap, b: usize, at: usize) -> Result<(), String> {
        check!((s.0 as usize) < self.f.snaps.len(), "s{} does not exist", s.0);
        let (snap, map) = self.f.snap(s);
        for pc in [Some(snap.pc), snap.next].into_iter().flatten() {
            if let Pc::Value(v) = pc {
                check!(self.usable(v, b, at)? != Type::I1, "s{}: pc is a condition", s.0);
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
                check!(i.ty.is_some_and(|t| t.cut(x) == x), "constant does not fit");
                i.ty
            }
            Op::Assumed(a) => {
                let a = self.f.assumptions.get(a as usize).ok_or("no such assumption")?;
                check!(i.ty.is_some_and(|t| t.cut(a.value) == a.value), "constant does not fit");
                i.ty
            }
            Op::Bin(op, x, y) => {
                check!(ty(x)? == ty(y)?, "operand types differ");
                check!(ty(x)? != Type::I1 || matches!(op, Bin::And | Bin::Or | Bin::Xor), "arithmetic on conditions");
                Some(ty(x)?)
            }
            Op::Un(_, x) => {
                check!(ty(x)? != Type::I1, "operand is a condition");
                Some(ty(x)?)
            }
            Op::Cast(op, x) => {
                let (from, to) = (ty(x)?.bits(), i.ty.map_or(0, Type::bits));
                let ok = match op {
                    Cast::ZExt | Cast::SExt => to > from,
                    Cast::Trunc => to != 0 && to < from,
                    Cast::FToF => to != from && to > 1 && from > 1,
                    Cast::SToF | Cast::FToS => to > 1 && from > 1,
                };
                check!(ok, "bad conversion");
                i.ty
            }
            Op::Cmp(op, x, y) => {
                check!(ty(x)? == ty(y)?, "operand types differ");
                check!(ty(x)? != Type::I1 || matches!(op, Cmp::Eq | Cmp::Ne), "conditions have no order");
                Some(Type::I1)
            }
            Op::Select(c, x, y) => {
                check!(ty(c)? == Type::I1 && ty(x)? == ty(y)?, "bad select operands");
                Some(ty(x)?)
            }
            Op::Get(r) => {
                check!((r.0 as usize) < self.g.regs.len(), "no register {}", r.0);
                Some(self.g.reg_type(r))
            }
            Op::Load { acc, base, .. } => {
                self.access(acc, ty(base)?, i.ty)?;
                i.ty
            }
            Op::Store { acc, base, value, .. } => {
                self.access(acc, ty(base)?, Some(ty(value)?))?;
                None
            }
            Op::Guard { cond, .. } => {
                check!(ty(cond)? == Type::I1, "guard on a non-condition");
                None
            }
            Op::Tick(_) | Op::Poll { .. } | Op::Sync { .. } => None,
            Op::Call { helper, args, n, .. } => {
                let h = self.g.helpers.get(helper.0 as usize).ok_or("no such helper")?;
                let args = self.f.args.get(args as usize..args as usize + n as usize).ok_or("bad arguments")?;
                let types = args.iter().map(|&a| ty(a)).collect::<Result<Vec<_>, _>>()?;
                check!(types == h.params, "wrong arguments for {}", h.name);
                check!(!types.contains(&Type::I1) && h.ret != Some(Type::I1), "{} uses conditions", h.name);
                h.ret
            }
        };
        check!(i.ty == want, "result type is {:?}, not {want:?}", i.ty);
        Ok(())
    }

    fn access(&self, acc: Access, addr: Type, value: Option<Type>) -> Result<(), String> {
        let s = self.g.spaces.get(acc.space.0 as usize).ok_or("no such memory space")?;
        check!(addr == s.addr, "wrong address type for {}", s.name);
        check!(matches!(acc.bytes, 1 | 2 | 4 | 8), "bad access size");
        check!(value.is_some_and(|t| t != Type::I1 && t.bits() >= u32::from(acc.bytes) * 8), "value too narrow");
        Ok(())
    }

    /// A register that one exit lists as dirty stays dirty until a call syncs the state, so every later exit must list
    /// it too, and nothing may read it back from the state.
    fn dirty(&self) -> Result<(), String> {
        let mut entry: Vec<Vec<Reg>> = vec![vec![]; self.f.blocks.len()];
        let mut work = self.order.clone();
        work.reverse();
        while let Some(b) = work.pop() {
            let mut now = entry[b].clone();
            let data = &self.f.blocks[b];
            let exit = |s, now: &mut Vec<Reg>| {
                let map = self.f.snap(s).1;
                if let Some(r) = now.iter().find(|r| map.binary_search_by_key(*r, |x| x.0).is_err()) {
                    return Err(format!(
                        "b{b}: s{} does not list {}, which is dirty",
                        s.0, self.g.regs[r.0 as usize].name
                    ));
                }
                *now = map.iter().map(|x| x.0).collect();
                Ok(())
            };
            for &v in &data.insts {
                let op = self.f.inst(v).op;
                if let Some(s) = op.exit() {
                    exit(s, &mut now)?;
                }
                match op {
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
                let Some(e) = self.f.blocks[b].term.edges().nth(i) else {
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
