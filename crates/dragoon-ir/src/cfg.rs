//! The order of a region's blocks, and which of them always run before which.

use crate::ir::Function;

/// Blocks in reverse postorder, and their dominators. Every block must be reachable.
pub(crate) struct Cfg {
    /// Reverse postorder: every block comes after its predecessors, except around loops.
    pub order: Vec<usize>,
    /// Position of each block in `order`.
    pub rank: Vec<usize>,
    /// Immediate dominators, by block. The entry is its own.
    pub idom: Vec<usize>,
    /// Predecessors, by block.
    pub preds: Vec<Vec<usize>>,
}

impl Cfg {
    /// Fails for an edge to nowhere or to the entry, and for a block that nothing reaches.
    pub fn new(f: &Function) -> Result<Self, String> {
        let n = f.blocks.len();
        let mut preds = vec![vec![]; n];
        for (i, b) in f.blocks.iter().enumerate() {
            for e in b.term.edges() {
                if !(1..n).contains(&(e.to.0 as usize)) {
                    return Err(format!("b{i}: edge to b{}", e.to.0));
                }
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
        if let Some(b) = seen.iter().position(|s| !s) {
            return Err(format!("b{b} is unreachable"));
        }
        let mut rank = vec![0; n];
        order.iter().enumerate().for_each(|(i, &b)| rank[b] = i);

        // Dominators (Cooper, Harvey and Kennedy). Two rounds are enough unless a loop has several entries.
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
        Ok(Self { order, rank, idom, preds })
    }

    /// Whether every way to `b` goes through `a`.
    pub fn dominates(&self, a: usize, mut b: usize) -> bool {
        while self.rank[b] > self.rank[a] {
            b = self.idom[b];
        }
        a == b
    }
}
