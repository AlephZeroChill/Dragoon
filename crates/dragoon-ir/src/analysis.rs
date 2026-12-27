//! Shared linear-time IR analyses used across backends.

use crate::ir::{Edge, Function, Op, Term, Value};

/// Precomputed block-parameter definitions and incoming edges for backward value propagation.
pub struct ParamEdges<'a> {
    place: Vec<(usize, usize)>,
    into: Vec<Vec<&'a Edge>>,
}

impl<'a> ParamEdges<'a> {
    /// Builds parameter-edge lookup tables in linear time.
    pub fn new(f: &'a Function) -> Self {
        let mut place = vec![(0, 0); f.insts.len()];
        let mut into = vec![vec![]; f.blocks.len()];
        for (b, data) in f.blocks.iter().enumerate() {
            for (i, &p) in data.params.iter().enumerate() {
                place[p.0 as usize] = (b, i);
            }
            for e in data.term.edges() {
                if !e.args.is_empty() {
                    into[e.to.0 as usize].push(e);
                }
            }
        }
        Self { place, into }
    }

    /// Propagates marked values backward through SSA operands and block parameters until `work` is empty.
    pub fn propagate(&self, f: &Function, marks: &mut [bool], work: &mut Vec<Value>) {
        while let Some(v) = work.pop() {
            match f.inst(v).op {
                Op::Param => {
                    let (b, i) = self.place[v.0 as usize];
                    for e in &self.into[b] {
                        mark(marks, work, e.args[i]);
                    }
                }
                op => f.visit_operands(op, |a| mark(marks, work, a)),
            }
        }
    }
}

/// Marks `v` in `marks`, pushing it onto `work` on its first visit.
#[inline]
pub fn mark(marks: &mut [bool], work: &mut Vec<Value>, v: Value) {
    if !std::mem::replace(&mut marks[v.0 as usize], true) {
        work.push(v);
    }
}

/// Marks every value needed by side-effecting instructions, reachable exits, and terminators in `order`.
///
/// `leaves` decides whether an instruction with an exit can actually leave the region.
pub fn needed(f: &Function, order: &[usize], leaves: impl Fn(&Op) -> bool, out: &mut [bool], work: &mut Vec<Value>) {
    work.clear();
    let edges = ParamEdges::new(f);
    for &b in order {
        let data = &f.blocks[b];
        for &v in data.insts.iter().filter(|&&v| !f.inst(v).op.is_pure()) {
            let op = f.inst(v).op;
            f.visit_operands(op, |a| mark(out, work, a));
            if let Some(s) = op.exit().filter(|_| leaves(&op)) {
                f.visit_snap(s, |a| mark(out, work, a));
            }
        }
        match &data.term {
            Term::Branch(c, ..) => mark(out, work, *c),
            Term::Leave(_, s) => f.visit_snap(*s, |a| mark(out, work, a)),
            Term::Jump(_) | Term::Enter(_) => {}
        }
    }
    edges.propagate(f, out, work);
}
