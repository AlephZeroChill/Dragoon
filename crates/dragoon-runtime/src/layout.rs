//! Linear-time `ext-tsp`-inspired intra-region basic block layout.
//!
//! Given the hot basic blocks of a compiled region (sizes, optional execution weights, and
//! weighted directed CFG edges), builds contiguous fall-through chains via greedy edge merging
//! plus bounded 3-way split-and-merge (following Newell & Pupyrev's `ext-tsp` model), then orders
//! chains by execution density (`weight / size`).
//!
//! Cold blocks are kept out of this pass by the caller and placed after all hot chains.

/// One hot basic block in the layout problem.
#[derive(Clone, Copy, Debug)]
pub struct Block {
    /// Estimated machine-code size in bytes (clamped to at least 1).
    pub size: u32,
    /// Profiled execution weight (`0` when unprofiled).
    pub weight: u32,
}

/// Directed hot-to-hot CFG edge.
#[derive(Clone, Copy, Debug)]
pub struct Edge {
    /// Source block index (`0..blocks.len()`).
    pub from: u32,
    /// Target block index (`0..blocks.len()`).
    pub to: u32,
    /// Edge execution weight (clamped to at least 1).
    pub weight: u32,
}

const FORWARD_DIST: u64 = 1024;
const BACKWARD_DIST: u64 = 640;
/// Exact fall-through score multiplier (`10.0 * 1024`).
const FALLTHROUGH_SCALE: u64 = 10 * FORWARD_DIST;
/// Maximum combined block count eligible for 3-way split-merge evaluation (keeps worst-case time linear).
const MAX_SPLIT_CHAIN: usize = 32;

/// Orders hot blocks `0..blocks.len()` to maximize fall-throughs and short-jump locality.
///
/// When `pin_first` is true, block `0` is guaranteed to remain at index `0` of the returned
/// permutation (required when block 0's prologue falls through into the primary entry).
pub fn order(blocks: &[Block], edges: &[Edge], pin_first: bool) -> Vec<usize> {
    let n = blocks.len();
    if n <= 2 {
        return (0..n).collect();
    }

    // Build sorted edge list (heaviest first) and outgoing adjacency lists for fast local scoring.
    let mut sorted: Vec<Edge> = edges
        .iter()
        .copied()
        .filter(|e| e.from != e.to && (e.from as usize) < n && (e.to as usize) < n)
        .map(|e| Edge { weight: e.weight.max(1), ..e })
        .collect();
    // Collapse parallel edges (same from, to) by summing their weights.
    sorted.sort_unstable_by_key(|e| (e.from, e.to));
    let mut merged: Vec<Edge> = Vec::with_capacity(sorted.len());
    for e in sorted {
        if let Some(last) = merged.last_mut()
            && last.from == e.from
            && last.to == e.to
        {
            last.weight = last.weight.saturating_add(e.weight);
        } else {
            merged.push(e);
        }
    }

    // Outgoing edges per block for fast ext-tsp scoring of small chains.
    let mut out_start = vec![0usize; n + 1];
    for e in &merged {
        out_start[e.from as usize + 1] += 1;
    }
    for i in 0..n {
        out_start[i + 1] += out_start[i];
    }
    let mut out_edges = vec![(0usize, 0u64); merged.len()];
    let mut cursor = out_start[..n].to_vec();
    for e in &merged {
        let idx = cursor[e.from as usize];
        out_edges[idx] = (e.to as usize, u64::from(e.weight));
        cursor[e.from as usize] += 1;
    }

    // Sort edges by weight descending, breaking ties deterministically by original block order.
    merged.sort_unstable_by(|a, b| {
        b.weight.cmp(&a.weight).then_with(|| a.from.cmp(&b.from)).then_with(|| a.to.cmp(&b.to))
    });

    let sizes: Vec<u64> = blocks.iter().map(|b| u64::from(b.size.max(1))).collect();
    let mut chains: Vec<Vec<usize>> = (0..n).map(|b| vec![b]).collect();
    let mut chain_of: Vec<usize> = (0..n).collect();

    // Scratch arrays reused across candidate evaluations (zero per-edge heap churn).
    let mut pos_in_cand = vec![usize::MAX; n];
    let mut byte_off = Vec::with_capacity(MAX_SPLIT_CHAIN);
    let mut cand = Vec::with_capacity(MAX_SPLIT_CHAIN);
    let mut best_cand = Vec::with_capacity(MAX_SPLIT_CHAIN);

    let score_seq = |seq: &[usize], pos: &mut [usize], offs: &mut Vec<u64>| -> u64 {
        offs.clear();
        let mut cur = 0u64;
        for (idx, &b) in seq.iter().enumerate() {
            pos[b] = idx;
            offs.push(cur);
            cur += sizes[b];
        }
        let mut total = 0u64;
        for (idx_u, &u) in seq.iter().enumerate() {
            let end_u = offs[idx_u] + sizes[u];
            for &(v, w) in &out_edges[out_start[u]..out_start[u + 1]] {
                let idx_v = pos[v];
                if idx_v == usize::MAX {
                    continue;
                }
                if idx_v == idx_u + 1 {
                    total = total.saturating_add(w.saturating_mul(FALLTHROUGH_SCALE));
                } else {
                    let start_v = offs[idx_v];
                    if start_v > end_u {
                        let dist = start_v - end_u;
                        if dist < FORWARD_DIST {
                            total = total.saturating_add(w.saturating_mul(FORWARD_DIST - dist));
                        }
                    } else {
                        let dist = end_u - start_v;
                        if dist < BACKWARD_DIST {
                            // Linearly scale [0..BACKWARD_DIST) to [FORWARD_DIST..0).
                            let prox = (BACKWARD_DIST - dist) * FORWARD_DIST / BACKWARD_DIST;
                            total = total.saturating_add(w.saturating_mul(prox));
                        }
                    }
                }
            }
        }
        for &b in seq {
            pos[b] = usize::MAX;
        }
        total
    };

    for e in &merged {
        let (u, v) = (e.from as usize, e.to as usize);
        let (cu, cv) = (chain_of[u], chain_of[v]);
        if cu == cv {
            continue;
        }
        let u_is_tail = *chains[cu].last().unwrap() == u;
        let v_is_head = chains[cv][0] == v;

        if u_is_tail && v_is_head {
            if pin_first && chains[cv][0] == 0 {
                continue;
            }
            let moved = std::mem::take(&mut chains[cv]);
            for &b in &moved {
                chain_of[b] = cu;
            }
            chains[cu].extend(moved);
            continue;
        }

        // Bounded ext-tsp 3-way split-and-merge when chains are small enough.
        if chains[cu].len() + chains[cv].len() > MAX_SPLIT_CHAIN {
            continue;
        }
        let pos_u = chains[cu].iter().position(|&b| b == u).unwrap();
        let pos_v = chains[cv].iter().position(|&b| b == v).unwrap();
        let has_pinned = pin_first && (chains[cu][0] == 0 || chains[cv][0] == 0);

        let base_score = score_seq(&chains[cu], &mut pos_in_cand, &mut byte_off).saturating_add(score_seq(
            &chains[cv],
            &mut pos_in_cand,
            &mut byte_off,
        ));

        let mut best_score = base_score;
        best_cand.clear();

        let (x, y) = chains[cu].split_at(pos_u + 1);
        let (p, q) = chains[cv].split_at(pos_v);

        // Try split-merge candidates that place `v` directly after `u` (or concatenate cleanly).
        let mut try_cand = |parts: &[&[usize]]| {
            cand.clear();
            for part in parts {
                cand.extend_from_slice(part);
            }
            if has_pinned && cand[0] != 0 {
                return;
            }
            let sc = score_seq(&cand, &mut pos_in_cand, &mut byte_off);
            if sc > best_score {
                best_score = sc;
                best_cand.clear();
                best_cand.extend_from_slice(&cand);
            }
        };

        if !y.is_empty() && p.is_empty() {
            // Split `cu` after `u`: [X, cv, Y]
            try_cand(&[x, q, y]);
        }
        if y.is_empty() && !p.is_empty() {
            // Split `cv` before `v`: [cu, Q, P] and [P, cu, Q]
            try_cand(&[x, q, p]);
            try_cand(&[p, x, q]);
        }
        if !y.is_empty() && !p.is_empty() {
            // General split: [X, Q, Y, P] or [P, X, Q, Y]
            try_cand(&[x, q, y, p]);
            try_cand(&[p, x, q, y]);
        }
        // Require at least a clear gain (equivalent to a fall-through improvement) before splitting.
        let min_gain = u64::from(e.weight).saturating_mul(FORWARD_DIST);
        if !best_cand.is_empty() && best_score >= base_score.saturating_add(min_gain) {
            chains[cv].clear();
            chains[cu].clear();
            chains[cu].extend_from_slice(&best_cand);
            for &b in &chains[cu] {
                chain_of[b] = cu;
            }
        }
    }

    // Order the resulting chains: primary entry chain first, remaining chains by density (when profiled) or RPO.
    let has_profile = blocks.iter().any(|b| b.weight > 0);
    let primary_chain = chain_of[0];
    let mut order_chains: Vec<(usize, u64, u64, usize)> = Vec::new();
    for (cid, ch) in chains.iter().enumerate() {
        if ch.is_empty() || cid == primary_chain {
            continue;
        }
        let w: u64 = ch.iter().map(|&b| u64::from(blocks[b].weight.max(1))).sum();
        let sz: u64 = ch.iter().map(|&b| sizes[b]).sum();
        let first_rpo = ch[0];
        order_chains.push((cid, w, sz, first_rpo));
    }

    if has_profile {
        order_chains.sort_unstable_by(|a, b| {
            // Descending density: a.w / a.sz > b.w / b.sz  <=>  a.w * b.sz > b.w * a.sz
            let lhs = u128::from(b.1) * u128::from(a.2);
            let rhs = u128::from(a.1) * u128::from(b.2);
            lhs.cmp(&rhs).then_with(|| a.3.cmp(&b.3))
        });
    } else {
        order_chains.sort_unstable_by_key(|a| a.3);
    }

    let mut result = Vec::with_capacity(n);
    result.extend_from_slice(&chains[primary_chain]);
    for (cid, _, _, _) in order_chains {
        result.extend_from_slice(&chains[cid]);
    }
    debug_assert_eq!(result.len(), n);
    debug_assert!(!pin_first || result[0] == 0);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_hot_taken_side_as_fallthrough() {
        // Diamond: 0 -> {1 (rare, 5%), 2 (hot, 95%)}, 1 -> 3, 2 -> 3.
        // Plain RPO puts [0, 1, 2, 3]; profile-weighted ext-tsp must place 2 right after 0, then 3.
        let blocks = [
            Block { size: 16, weight: 100 },
            Block { size: 16, weight: 5 },
            Block { size: 16, weight: 95 },
            Block { size: 16, weight: 100 },
        ];
        let edges = [
            Edge { from: 0, to: 1, weight: 5 },
            Edge { from: 0, to: 2, weight: 95 },
            Edge { from: 1, to: 3, weight: 5 },
            Edge { from: 2, to: 3, weight: 95 },
        ];
        let ord = order(&blocks, &edges, true);
        assert_eq!(ord, vec![0, 2, 3, 1]);
    }

    #[test]
    fn split_merge_fixes_suboptimal_diamond() {
        // Entry 0 -> 1 (50) and 0 -> 2 (50); 1 -> 3 (80) and 2 -> 3 (20), where 1 -> 3 is heavier
        // than 0 -> 2, and 3 -> 4 (100). Ensures split/merge chains [0, 1, 3, 4] contiguously.
        let blocks = [
            Block { size: 12, weight: 100 },
            Block { size: 12, weight: 80 },
            Block { size: 12, weight: 20 },
            Block { size: 12, weight: 100 },
            Block { size: 12, weight: 100 },
        ];
        let edges = [
            Edge { from: 0, to: 1, weight: 80 },
            Edge { from: 0, to: 2, weight: 20 },
            Edge { from: 1, to: 3, weight: 80 },
            Edge { from: 2, to: 3, weight: 20 },
            Edge { from: 3, to: 4, weight: 100 },
        ];
        let ord = order(&blocks, &edges, true);
        assert_eq!(ord, vec![0, 1, 3, 4, 2]);
    }

    #[test]
    fn orders_disconnected_hot_chains_by_density() {
        // Multi-entry region: primary entry 0, rare entry 1 (large, weight 2), hot tight loop 2->3 (small, weight 200).
        let blocks = [
            Block { size: 16, weight: 10 },
            Block { size: 200, weight: 2 },
            Block { size: 8, weight: 200 },
            Block { size: 8, weight: 200 },
        ];
        let edges = [Edge { from: 2, to: 3, weight: 200 }, Edge { from: 3, to: 2, weight: 190 }];
        let ord = order(&blocks, &edges, true);
        assert_eq!(ord, vec![0, 2, 3, 1]);
    }

    #[test]
    fn pin_first_never_moves_block_zero() {
        // Even if block 1 has a heavy edge into block 0, pin_first keeps 0 at index 0.
        let blocks = [Block { size: 16, weight: 100 }, Block { size: 16, weight: 500 }, Block { size: 16, weight: 50 }];
        let edges = [Edge { from: 1, to: 0, weight: 500 }, Edge { from: 0, to: 2, weight: 50 }];
        let ord = order(&blocks, &edges, true);
        assert_eq!(ord[0], 0);
        let mut sorted = ord.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2]);
    }

    #[test]
    fn large_region_stays_valid_permutation() {
        let n = 200usize;
        let blocks: Vec<Block> = (0..n).map(|i| Block { size: 16, weight: ((i * 37) % 100) as u32 + 1 }).collect();
        let mut edges = Vec::new();
        for i in 0..n - 1 {
            edges.push(Edge { from: i as u32, to: (i + 1) as u32, weight: ((i * 13) % 50) as u32 + 1 });
            if i + 3 < n {
                edges.push(Edge { from: i as u32, to: (i + 3) as u32, weight: ((i * 29) % 80) as u32 + 1 });
            }
        }
        let ord = order(&blocks, &edges, true);
        assert_eq!(ord.len(), n);
        assert_eq!(ord[0], 0);
        let mut sorted = ord.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..n).collect::<Vec<_>>());
    }
}
