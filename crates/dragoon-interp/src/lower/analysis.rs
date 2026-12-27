//! Region ordering, dead-value / cold-only analysis, adjacency scheduling, and virtual-register allocation.

use super::*;
use dragoon_ir::analysis::{ParamEdges, mark};

impl Lowerer<'_> {
    /// Reverse postorder with cold (unseen) blocks placed at the end.
    pub(super) fn compute_order(&mut self) {
        let nb = self.f.blocks.len();
        self.f.rpo(&mut self.scratch.order);
        self.scratch.pos.clear();
        self.scratch.pos.resize(nb, 0);
        for (i, &b) in self.scratch.order.iter().enumerate() {
            self.scratch.pos[b] = i;
        }
    }

    fn op_can_leave(&self, op: &IrOp) -> bool {
        op.can_leave(&self.setup.setup.guest)
    }

    fn is_cold_remat_op(&self, v: Value) -> bool {
        let inst = self.f.inst(v);
        let Some(ty) = inst.ty else { return false };
        if ty == Type::V128 {
            return false;
        }
        match inst.op {
            IrOp::Cast(
                Cast::ZExt
                | Cast::SExt
                | Cast::Trunc
                | Cast::FToF
                | Cast::FWiden
                | Cast::FCut
                | Cast::SToF
                | Cast::FToS,
                a,
            ) => self.f.inst(a).ty != Some(Type::V128),
            IrOp::Un(Un::Clz | Un::SExt8 | Un::SExt16, a) => self.f.inst(a).ty != Some(Type::V128),
            IrOp::Bin(
                Bin::Add
                | Bin::Sub
                | Bin::Mul
                | Bin::And
                | Bin::Or
                | Bin::Xor
                | Bin::Shl
                | Bin::ShrS
                | Bin::ShrU
                | Bin::Rotr,
                _,
                _,
            ) => true,
            IrOp::Cmp(_, a, _) => self.f.inst(a).ty != Some(Type::V128),
            IrOp::Select(_, a, _) => self.f.inst(a).ty != Some(Type::V128),
            _ => false,
        }
    }

    fn op_snap_is_hot(op: &IrOp) -> bool {
        matches!(op, IrOp::Sync { .. } | IrOp::Call { .. })
    }

    fn walk_cold_leaves(f: &Function, cold_only: &[bool], v: Value, visit: &mut impl FnMut(Value)) {
        if cold_only[v.0 as usize] {
            f.visit_operands(f.inst(v).op, |a| Self::walk_cold_leaves(f, cold_only, a, visit));
        } else {
            visit(v);
        }
    }

    pub(super) fn compute_needed_and_uses(&mut self) {
        let ni = self.f.insts.len();
        self.scratch.hot_needed.clear();
        self.scratch.hot_needed.resize(ni, false);
        self.scratch.needed.clear();
        self.scratch.needed.resize(ni, false);
        self.scratch.cold_only.clear();
        self.scratch.cold_only.resize(ni, false);
        self.scratch.uses.clear();
        self.scratch.uses.resize(ni, 0);
        self.scratch.snap_or_edge_uses.clear();
        self.scratch.snap_or_edge_uses.resize(ni, 0);

        let edges = ParamEdges::new(self.f);

        // Pass 1: hot-needed values (everything reachable from hot code, Sync, Call, Term::Leave).
        let mut work = Vec::new();
        for data in &self.f.blocks {
            for &v in &data.insts {
                let op = self.f.inst(v).op;
                if !op.is_pure() {
                    self.scratch.hot_needed[v.0 as usize] = true;
                    self.f.visit_operands(op, |a| mark(&mut self.scratch.hot_needed, &mut work, a));
                    if let Some(s) = op.exit()
                        && Self::op_snap_is_hot(&op)
                    {
                        self.f.visit_snap(s, |a| mark(&mut self.scratch.hot_needed, &mut work, a));
                    }
                }
            }
            match &data.term {
                Term::Branch(c, ..) => mark(&mut self.scratch.hot_needed, &mut work, *c),
                Term::Leave(_, s) => self.f.visit_snap(*s, |a| mark(&mut self.scratch.hot_needed, &mut work, a)),
                Term::Jump(_) | Term::Enter(_) => {}
            }
        }
        edges.propagate(self.f, &mut self.scratch.hot_needed, &mut work);

        // Pass 2: total needed values (hot + rare cold exits).
        self.scratch.needed.copy_from_slice(&self.scratch.hot_needed);
        for data in &self.f.blocks {
            for &v in &data.insts {
                let op = self.f.inst(v).op;
                if !op.is_pure()
                    && let Some(s) = op.exit()
                    && !Self::op_snap_is_hot(&op)
                    && self.op_can_leave(&op)
                {
                    self.f.visit_snap(s, |a| mark(&mut self.scratch.needed, &mut work, a));
                }
            }
        }
        edges.propagate(self.f, &mut self.scratch.needed, &mut work);

        // Pass 3: every needed value that cannot be cold-rematerialized (e.g., Param, Get, Compute, Fma, V128)
        // must also be emitted hot along with its transitive inputs.
        for v_idx in 0..ni {
            if self.scratch.needed[v_idx] && !self.scratch.hot_needed[v_idx] {
                let v = Value(v_idx as u32);
                if !self.is_cold_remat_op(v)
                    && !matches!(self.f.inst(v).op, IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Vector(_))
                {
                    mark(&mut self.scratch.hot_needed, &mut work, v);
                }
            }
        }
        edges.propagate(self.f, &mut self.scratch.hot_needed, &mut work);

        // Everything remaining in `needed \ hot_needed` (except Const/Assumed/Vector) is a pure cold-only expression!
        let mut cold_count = 0usize;
        for &b in &self.scratch.order {
            for &v in &self.f.blocks[b].insts {
                let idx = v.0 as usize;
                if cold_count >= 250 || !self.scratch.needed[idx] || self.scratch.hot_needed[idx] {
                    continue;
                }
                if self.is_cold_remat_op(v) {
                    self.scratch.cold_only[idx] = true;
                    cold_count += 1;
                }
            }
        }
        // If we hit the 250 cap, ensure any operand of a capped (now-hot) op is not marked cold_only.
        if cold_count >= 250 {
            for v_idx in 0..ni {
                if self.scratch.needed[v_idx] && !self.scratch.cold_only[v_idx] {
                    let v = Value(v_idx as u32);
                    if !matches!(self.f.inst(v).op, IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Vector(_)) {
                        mark(&mut self.scratch.hot_needed, &mut work, v);
                    }
                }
            }
            while let Some(v) = work.pop() {
                self.scratch.cold_only[v.0 as usize] = false;
                let op = self.f.inst(v).op;
                if !matches!(op, IrOp::Param) {
                    self.f.visit_operands(op, |a| mark(&mut self.scratch.hot_needed, &mut work, a));
                }
            }
        }

        // Count total uses and snapshot/edge uses of every emitted value (walking through cold_only DAGs).
        for data in &self.f.blocks {
            for &v in &data.insts {
                if !self.scratch.needed[v.0 as usize] || self.scratch.cold_only[v.0 as usize] {
                    continue;
                }
                let op = self.f.inst(v).op;
                self.f.visit_operands(op, |a| self.scratch.uses[a.0 as usize] += 1);
                if let Some(s) = op.exit()
                    && self.op_can_leave(&op)
                {
                    self.f.visit_snap(s, |a| {
                        Self::walk_cold_leaves(self.f, &self.scratch.cold_only, a, &mut |leaf| {
                            self.scratch.uses[leaf.0 as usize] += 1;
                            self.scratch.snap_or_edge_uses[leaf.0 as usize] += 1;
                        });
                    });
                }
            }
            match &data.term {
                Term::Branch(c, ..) => self.scratch.uses[c.0 as usize] += 1,
                Term::Leave(_, s) => self.f.visit_snap(*s, |a| {
                    self.scratch.uses[a.0 as usize] += 1;
                    self.scratch.snap_or_edge_uses[a.0 as usize] += 1;
                }),
                Term::Jump(_) | Term::Enter(_) => {}
            }
            for e in data.term.edges() {
                let params = &self.f.blocks[e.to.0 as usize].params;
                for (&a, &p) in e.args.iter().zip(params) {
                    if self.scratch.needed[p.0 as usize] {
                        self.scratch.uses[a.0 as usize] += 1;
                        self.scratch.snap_or_edge_uses[a.0 as usize] += 1;
                    }
                }
            }
        }
    }

    fn is_pure_movable(op: &IrOp) -> bool {
        matches!(
            op,
            IrOp::Bin(..)
                | IrOp::Un(..)
                | IrOp::Cast(..)
                | IrOp::Cmp(..)
                | IrOp::Fma { .. }
                | IrOp::Select(..)
                | IrOp::Compute { .. }
                | IrOp::VBin(..)
                | IrOp::VUn(..)
                | IrOp::VShift(..)
                | IrOp::VFma { .. }
                | IrOp::Splat(..)
                | IrOp::Extract(..)
                | IrOp::Insert(..)
                | IrOp::Shuffle(..)
                | IrOp::Lookup(..)
        )
    }

    /// Linear-time intra-block adjacency scheduling: sinks single-use pure SSA ops immediately
    /// before their sole consumer within each segment bounded by `Sync`/`Call`/`Poll`/`Tick`.
    /// Never moves guest memory accesses (`Load`/`Store`/`Cas`), checks, guards, or barriers.
    pub(super) fn schedule_blocks(&mut self) {
        let ni = self.f.insts.len();
        let nb = self.f.blocks.len();
        self.scratch.sched_insts.clear();
        self.scratch.sched_insts.reserve(ni);
        self.scratch.sched_ranges.clear();
        self.scratch.sched_ranges.resize(nb, (0, 0));

        // Per-value tag: low 30 bits = segment id, bit 30 = pulled into consumer, bit 31 = emitted.
        const PULLED: u32 = 1 << 30;
        const EMITTED: u32 = 1 << 31;
        const SEG_MASK: u32 = (1 << 30) - 1;
        let mut val_tag = vec![0u32; ni];
        let mut cur_seg: u32 = 0;
        let mut stack: Vec<(Value, bool)> = Vec::new();
        let mut ops_buf: Vec<Value> = Vec::new();

        let has_enter = matches!(self.f.blocks[0].term, Term::Enter(_));
        for b in 0..nb {
            let start_out = self.scratch.sched_insts.len();
            let insts = &self.f.blocks[b].insts;
            if (has_enter && b == 0) || insts.len() <= 2 {
                self.scratch.sched_insts.extend_from_slice(insts);
                self.scratch.sched_ranges[b] = (start_out, self.scratch.sched_insts.len());
                continue;
            }

            // Determine whether a trailing `Branch(cond, ..)` pulls `cond` at the end of its segment
            // (either the final segment, or the segment right before a trailing `Tick(n)`).
            let (branch_cond, branch_seg_end) = match self.f.blocks[b].term {
                Term::Branch(c, ..) => {
                    let end = if matches!(self.f.inst(*insts.last().unwrap()).op, IrOp::Tick(_)) {
                        insts.len() - 1
                    } else {
                        insts.len()
                    };
                    (Some(c), end)
                }
                _ => (None, usize::MAX),
            };

            let mut seg_start = 0usize;
            while seg_start < insts.len() {
                // Find next barrier (`Sync`, `Call`, `Poll`, `Tick`).
                let mut seg_end = seg_start;
                while seg_end < insts.len() {
                    if matches!(
                        self.f.inst(insts[seg_end]).op,
                        IrOp::Sync { .. } | IrOp::Call { .. } | IrOp::Poll { .. } | IrOp::Tick(_)
                    ) {
                        break;
                    }
                    seg_end += 1;
                }

                let seg = &insts[seg_start..seg_end];
                if seg.len() <= 1 {
                    self.scratch.sched_insts.extend_from_slice(seg);
                } else {
                    cur_seg += 1;
                    // Pass 1: tag movable single-use pure ops in this segment.
                    for &v in seg {
                        let idx = v.0 as usize;
                        if self.scratch.needed[idx]
                            && !self.scratch.cold_only[idx]
                            && self.scratch.uses[idx] == 1
                            && self.scratch.snap_or_edge_uses[idx] == 0
                            && Self::is_pure_movable(&self.f.inst(v).op)
                        {
                            val_tag[idx] = cur_seg;
                        }
                    }
                    // Pass 2: mark any tagged op whose consumer is also in this segment (or the branch terminator).
                    for &u in seg {
                        let uidx = u.0 as usize;
                        if !self.scratch.needed[uidx] || self.scratch.cold_only[uidx] {
                            continue;
                        }
                        self.f.visit_operands(self.f.inst(u).op, |a| {
                            if (val_tag[a.0 as usize] & SEG_MASK) == cur_seg {
                                val_tag[a.0 as usize] |= PULLED;
                            }
                        });
                    }
                    if seg_end == branch_seg_end
                        && let Some(c) = branch_cond
                        && (val_tag[c.0 as usize] & SEG_MASK) == cur_seg
                    {
                        val_tag[c.0 as usize] |= PULLED;
                    }

                    // Helper to iteratively emit a pulled subtree in post-order (operands first, then root).
                    let emit_pulled = |root: Value,
                                       f: &Function,
                                       val_tag: &mut [u32],
                                       out: &mut Vec<Value>,
                                       stack: &mut Vec<(Value, bool)>,
                                       ops_buf: &mut Vec<Value>| {
                        let ridx = root.0 as usize;
                        if (val_tag[ridx] & (PULLED | EMITTED)) != PULLED || (val_tag[ridx] & SEG_MASK) != cur_seg {
                            return;
                        }
                        stack.push((root, false));
                        while let Some((cur, ready)) = stack.pop() {
                            let cidx = cur.0 as usize;
                            if (val_tag[cidx] & EMITTED) != 0 {
                                continue;
                            }
                            if ready {
                                val_tag[cidx] |= EMITTED;
                                out.push(cur);
                                continue;
                            }
                            stack.push((cur, true));
                            ops_buf.clear();
                            f.visit_operands(f.inst(cur).op, |a| {
                                let aidx = a.0 as usize;
                                if (val_tag[aidx] & SEG_MASK) == cur_seg
                                    && (val_tag[aidx] & (PULLED | EMITTED)) == PULLED
                                {
                                    ops_buf.push(a);
                                }
                            });
                            // Push in reverse so operands are emitted in original left-to-right order!
                            for &a in ops_buf.iter().rev() {
                                stack.push((a, false));
                            }
                        }
                    };

                    // Pass 3: emit anchors in original order, pulling single-use pure operands right before each anchor.
                    for &u in seg {
                        let uidx = u.0 as usize;
                        if (val_tag[uidx] & SEG_MASK) == cur_seg && (val_tag[uidx] & PULLED) != 0 {
                            continue;
                        }
                        if self.scratch.needed[uidx] && !self.scratch.cold_only[uidx] {
                            let mut pulled_ops: [Option<Value>; 4] = [None; 4];
                            let mut np = 0usize;
                            let mut extra_ops: Vec<Value> = Vec::new();
                            self.f.visit_operands(self.f.inst(u).op, |a| {
                                let aidx = a.0 as usize;
                                if (val_tag[aidx] & SEG_MASK) == cur_seg
                                    && (val_tag[aidx] & (PULLED | EMITTED)) == PULLED
                                {
                                    if np < 4 {
                                        pulled_ops[np] = Some(a);
                                        np += 1;
                                    } else {
                                        extra_ops.push(a);
                                    }
                                }
                            });
                            for a in pulled_ops.into_iter().take(np).flatten() {
                                emit_pulled(
                                    a,
                                    self.f,
                                    &mut val_tag,
                                    &mut self.scratch.sched_insts,
                                    &mut stack,
                                    &mut ops_buf,
                                );
                            }
                            for a in extra_ops {
                                emit_pulled(
                                    a,
                                    self.f,
                                    &mut val_tag,
                                    &mut self.scratch.sched_insts,
                                    &mut stack,
                                    &mut ops_buf,
                                );
                            }
                        }
                        val_tag[uidx] |= EMITTED;
                        self.scratch.sched_insts.push(u);
                    }
                    if seg_end == branch_seg_end
                        && let Some(c) = branch_cond
                    {
                        emit_pulled(c, self.f, &mut val_tag, &mut self.scratch.sched_insts, &mut stack, &mut ops_buf);
                    }
                    // Safety net: preserve any instruction not emitted (e.g. unreachable cycle in malformed IR).
                    for &v in seg {
                        let vidx = v.0 as usize;
                        if (val_tag[vidx] & EMITTED) == 0 {
                            val_tag[vidx] |= EMITTED;
                            self.scratch.sched_insts.push(v);
                        }
                    }
                }

                if seg_end < insts.len() {
                    // Emit barrier in place.
                    self.scratch.sched_insts.push(insts[seg_end]);
                    seg_start = seg_end + 1;
                } else {
                    break;
                }
            }
            self.scratch.sched_ranges[b] = (start_out, self.scratch.sched_insts.len());
        }
    }

    /// Calls `f` for every guest register modified by `op` (`Sync` or `Call`).
    fn visit_reg_mods(&self, op: IrOp, mut f: impl FnMut(Reg)) {
        match op {
            IrOp::Sync { exit } => {
                for &(r, _) in self.f.snap(exit).1 {
                    f(r);
                }
            }
            IrOp::Call { helper, exit, .. } => {
                for &r in &self.setup.setup.guest.helpers[helper.0 as usize].writes {
                    f(r);
                }
                for &(r, _) in self.f.snap(exit).1 {
                    f(r);
                }
            }
            _ => {}
        }
    }

    /// Loop-aware linear-scan virtual register slot allocation.
    pub(super) fn allocate_locs(&mut self) {
        let ni = self.f.insts.len();
        let nb = self.f.blocks.len();
        self.scratch.locs.clear();
        self.scratch.locs.resize(ni, VLoc::Dead);

        // Check whether pinned or shadowed registers are ever modified inside the function (by Sync or Call).
        let pin_regs = self.setup.tuning.pinned;
        let shadow_count = self.setup.shadow_count as usize;
        let mut pin_modified_in_fn = [false; 2];
        let mut shadow_mod_in_fn = vec![false; shadow_count];
        for data in &self.f.blocks {
            for &v in &data.insts {
                self.visit_reg_mods(self.f.inst(v).op, |r| {
                    for i in 0..2 {
                        if pin_regs[i] == Some(r) {
                            pin_modified_in_fn[i] = true;
                        }
                    }
                    if let Some(s) = self.setup.reg_shadow[r.0 as usize] {
                        shadow_mod_in_fn[s as usize] = true;
                    }
                });
            }
        }

        // Assign linear program points to every block and instruction in RPO order, plus per-block indices.
        let mut blk_start = vec![0usize; nb];
        let mut blk_end = vec![0usize; nb];
        let mut blk_len = vec![0u32; nb];
        let mut def_pt = vec![usize::MAX; ni];
        let mut def_k = vec![0u32; ni];
        let mut last_use = vec![0usize; ni];
        let mut val_blk = vec![usize::MAX; ni];
        let mut pt = 0usize;

        for &b in &self.scratch.order {
            blk_start[b] = pt;
            let data = &self.f.blocks[b];
            let (rs, re) = self.scratch.sched_ranges[b];
            let b_insts = &self.scratch.sched_insts[rs..re];
            for &p in &data.params {
                val_blk[p.0 as usize] = b;
                if self.scratch.needed[p.0 as usize] {
                    def_pt[p.0 as usize] = pt;
                    def_k[p.0 as usize] = 0;
                    last_use[p.0 as usize] = pt;
                }
            }
            pt += 1;
            for (k, &v) in b_insts.iter().enumerate() {
                val_blk[v.0 as usize] = b;
                if self.scratch.needed[v.0 as usize] && !self.scratch.cold_only[v.0 as usize] {
                    def_pt[v.0 as usize] = pt;
                    def_k[v.0 as usize] = (k + 1) as u32;
                    last_use[v.0 as usize] = pt;
                }
                pt += 1;
            }
            blk_end[b] = pt;
            blk_len[b] = (b_insts.len() + 1) as u32;
            pt += 1;
        }

        let mut pin_use_safe = vec![true; ni]; // whether a Get(pin) is only used before any pin modification
        let mut shadow_use_safe = vec![true; ni]; // whether a Get(shadow) is only used before any shadow modification

        // Track earliest point in each block (for non-exact fallback) AND exact `(block, k)` mod points.
        let mut first_pin_mod = vec![[usize::MAX; 2]; nb];
        let mut first_shadow_mod: Vec<Vec<(u8, usize)>> = vec![Vec::new(); nb];
        let mut pin_mod_pts: [Vec<(u32, u32)>; 2] = [Vec::new(), Vec::new()];
        let mut shadow_mod_pts: Vec<Vec<(u32, u32)>> = vec![Vec::new(); shadow_count];
        for &b in &self.scratch.order {
            let (rs, re) = self.scratch.sched_ranges[b];
            for (k, &v) in self.scratch.sched_insts[rs..re].iter().enumerate() {
                let inst_pt = blk_start[b] + 1 + k;
                let inst_k = (k + 1) as u32;
                self.visit_reg_mods(self.f.inst(v).op, |r| {
                    for i in 0..2 {
                        if pin_regs[i] == Some(r) {
                            if first_pin_mod[b][i] == usize::MAX {
                                first_pin_mod[b][i] = inst_pt;
                            }
                            pin_mod_pts[i].push((b as u32, inst_k));
                        }
                    }
                    if let Some(s) = self.setup.reg_shadow[r.0 as usize] {
                        if !first_shadow_mod[b].iter().any(|&(slot, _)| slot == s) {
                            first_shadow_mod[b].push((s, inst_pt));
                        }
                        shadow_mod_pts[s as usize].push((b as u32, inst_k));
                    }
                });
            }
        }

        // Exact CFG block-level liveness (upward-exposed uses + per-block local last-use).
        let words = ni.div_ceil(64).max(1);
        let mut live_in = vec![0u64; nb * words];
        let mut live_out = vec![0u64; nb * words];
        let mut blk_use_list: Vec<Vec<(u32, u32)>> = vec![Vec::new(); nb]; // (val_idx, max_k_in_b)
        let mut seen_blk = vec![usize::MAX; ni];
        let mut seen_pos = vec![0usize; ni];

        let mut record_use = |v: Value, use_b: usize, use_pt: usize, use_k: u32| {
            let idx = v.0 as usize;
            if use_pt > last_use[idx] {
                last_use[idx] = use_pt;
            }
            if val_blk[idx] != use_b {
                live_in[use_b * words + (idx >> 6)] |= 1u64 << (idx & 63);
            }
            if seen_blk[idx] != use_b {
                seen_blk[idx] = use_b;
                seen_pos[idx] = blk_use_list[use_b].len();
                blk_use_list[use_b].push((idx as u32, use_k));
            } else {
                let p = seen_pos[idx];
                if use_k > blk_use_list[use_b][p].1 {
                    blk_use_list[use_b][p].1 = use_k;
                }
            }
            if let IrOp::Get(r) = self.f.inst(v).op {
                for i in 0..2 {
                    if pin_regs[i] == Some(r)
                        && pin_modified_in_fn[i]
                        && (use_b != val_blk[idx] || use_pt > first_pin_mod[use_b][i])
                    {
                        pin_use_safe[idx] = false;
                    }
                }
                if let Some(s) = self.setup.reg_shadow[r.0 as usize]
                    && shadow_mod_in_fn[s as usize]
                {
                    let fmod = first_shadow_mod[use_b].iter().find(|&&(sl, _)| sl == s).map_or(usize::MAX, |&(_, p)| p);
                    if use_b != val_blk[idx] || use_pt > fmod {
                        shadow_use_safe[idx] = false;
                    }
                }
            }
        };

        for &b in &self.scratch.order {
            let data = &self.f.blocks[b];
            let (rs, re) = self.scratch.sched_ranges[b];
            for (k, &v) in self.scratch.sched_insts[rs..re].iter().enumerate() {
                if !self.scratch.needed[v.0 as usize] || self.scratch.cold_only[v.0 as usize] {
                    continue;
                }
                let inst_pt = blk_start[b] + 1 + k;
                let use_k = (k + 1) as u32;
                let op = &self.f.inst(v).op;
                self.f.visit_operands(*op, |a| record_use(a, b, inst_pt, use_k));
                if let Some(s) = op.exit()
                    && self.op_can_leave(op)
                {
                    self.f.visit_snap(s, |a| {
                        Self::walk_cold_leaves(self.f, &self.scratch.cold_only, a, &mut |leaf| {
                            record_use(leaf, b, inst_pt, use_k);
                        });
                    });
                }
            }
            let end_pt = blk_end[b];
            let end_k = blk_len[b];
            match &data.term {
                Term::Branch(c, ..) => record_use(*c, b, end_pt, end_k),
                Term::Leave(_, s) => self.f.visit_snap(*s, |a| record_use(a, b, end_pt, end_k)),
                Term::Jump(_) | Term::Enter(_) => {}
            }
            for e in data.term.edges() {
                let params = &self.f.blocks[e.to.0 as usize].params;
                for (&a, &p) in e.args.iter().zip(params) {
                    if self.scratch.needed[p.0 as usize] {
                        record_use(a, b, end_pt, end_k);
                    }
                }
            }
        }

        // Precompute per-block def masks (so backward dataflow subtracts defs cleanly in O(words)).
        let mut blk_defs = vec![0u64; nb * words];
        let mut blk_params = vec![0u64; nb * words];
        for &b in &self.scratch.order {
            let data = &self.f.blocks[b];
            for &p in &data.params {
                let idx = p.0 as usize;
                blk_defs[b * words + (idx >> 6)] |= 1u64 << (idx & 63);
                blk_params[b * words + (idx >> 6)] |= 1u64 << (idx & 63);
            }
            for &v in &data.insts {
                let idx = v.0 as usize;
                blk_defs[b * words + (idx >> 6)] |= 1u64 << (idx & 63);
            }
        }

        // Backward dataflow fixed-point over reversed RPO (bounded at 16 iterations, converges in 2-3).
        let use_exact_liveness = nb * words <= 16_384;
        if use_exact_liveness {
            for _ in 0..16 {
                let mut changed = false;
                for &b in self.scratch.order.iter().rev() {
                    for e in self.f.blocks[b].term.edges() {
                        let succ = e.to.0 as usize;
                        for w in 0..words {
                            let s_in = live_in[succ * words + w] & !blk_params[succ * words + w];
                            let prev_out = live_out[b * words + w];
                            let next_out = prev_out | s_in;
                            if next_out != prev_out {
                                live_out[b * words + w] = next_out;
                                changed = true;
                            }
                        }
                    }
                    for w in 0..words {
                        let add = live_out[b * words + w] & !blk_defs[b * words + w];
                        let prev_in = live_in[b * words + w];
                        let next_in = prev_in | add;
                        if next_in != prev_in {
                            live_in[b * words + w] = next_in;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
            // Update `last_use` to cover every block where `v` is live-in or live-out.
            for &b in &self.scratch.order {
                let end_pt = blk_end[b];
                for w in 0..words {
                    let mut bits = live_out[b * words + w];
                    while bits != 0 {
                        let bit = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let idx = (w << 6) + bit;
                        if idx < ni && end_pt > last_use[idx] {
                            last_use[idx] = end_pt;
                        }
                    }
                }
            }
        } else {
            // Fallback for gigantic functions: bounded backedge interval extension.
            let mut backedges = Vec::new();
            for &b in &self.scratch.order {
                let b_pos = self.scratch.pos[b];
                for e in self.f.blocks[b].term.edges() {
                    let to = e.to.0 as usize;
                    if self.scratch.pos[to] <= b_pos {
                        backedges.push((blk_start[to], blk_end[b]));
                    }
                }
            }
            for _ in 0..8 {
                let mut changed = false;
                for v in 0..ni {
                    if def_pt[v] == usize::MAX {
                        continue;
                    }
                    for &(hdr_start, back_end) in &backedges {
                        if def_pt[v] < hdr_start && last_use[v] >= hdr_start && last_use[v] < back_end {
                            last_use[v] = back_end;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }

        // Check which `Trunc(I64 -> I32)` values are only ever read by 32-bit-truncating ops (so they can alias their I64 input!).
        let mut trunc_alias_unsafe = vec![false; ni];
        for data in &self.f.blocks {
            for &v in &data.insts {
                if !self.scratch.needed[v.0 as usize] || self.scratch.cold_only[v.0 as usize] {
                    continue;
                }
                let inst = self.f.inst(v);
                match inst.op {
                    IrOp::Bin(_, a, b) if inst.ty == Some(Type::I32) => {
                        let _ = (a, b);
                    }
                    IrOp::Un(_, a) if inst.ty == Some(Type::I32) => {
                        let _ = a;
                    }
                    IrOp::Cmp(_, a, b) if self.f.inst(a).ty == Some(Type::I32) => {
                        let _ = (a, b);
                    }
                    IrOp::Cast(Cast::SExt, a) if self.f.inst(a).ty == Some(Type::I32) => {}
                    IrOp::Cast(Cast::FWiden, a) => {
                        let _ = a;
                    }
                    IrOp::Cast(Cast::SToF, a) if self.f.inst(a).ty == Some(Type::I32) => {}
                    IrOp::Cast(Cast::FToS, a) if self.f.inst(a).ty == Some(Type::I32) => {}
                    IrOp::Cast(Cast::FToF, a) if self.f.inst(a).ty == Some(Type::I32) => {}
                    IrOp::Fma { a, b, c, .. } if self.f.inst(a).ty == Some(Type::I32) => {
                        let _ = (a, b, c);
                    }
                    IrOp::Store { acc, base, value, .. } => {
                        if self.setup.setup.guest.spaces[acc.space.0 as usize].addr == Type::I64 {
                            trunc_alias_unsafe[base.0 as usize] = true;
                        }
                        if acc.bytes > 4 {
                            trunc_alias_unsafe[value.0 as usize] = true;
                        }
                    }
                    IrOp::Load { acc, base, .. } => {
                        if self.setup.setup.guest.spaces[acc.space.0 as usize].addr == Type::I64 {
                            trunc_alias_unsafe[base.0 as usize] = true;
                        }
                    }
                    other => {
                        self.f.visit_operands(other, |a| trunc_alias_unsafe[a.0 as usize] = true);
                    }
                }
                if let Some(s) = inst.op.exit()
                    && self.op_can_leave(&inst.op)
                {
                    self.f.visit_snap(s, |a| {
                        Self::walk_cold_leaves(self.f, &self.scratch.cold_only, a, &mut |leaf| {
                            trunc_alias_unsafe[leaf.0 as usize] = true;
                        });
                    });
                }
            }
            match &data.term {
                Term::Branch(c, ..) => trunc_alias_unsafe[c.0 as usize] = true,
                Term::Leave(_, s) => self.f.visit_snap(*s, |a| trunc_alias_unsafe[a.0 as usize] = true),
                Term::Jump(_) | Term::Enter(_) => {}
            }
            for e in data.term.edges() {
                for &a in &e.args {
                    trunc_alias_unsafe[a.0 as usize] = true;
                }
            }
        }

        // Identify ZExt and safe Trunc(I64->I32) aliases.
        let mut zext_root: Vec<usize> = (0..ni).collect();
        for &b in &self.scratch.order {
            let (rs, re) = self.scratch.sched_ranges[b];
            for &v in &self.scratch.sched_insts[rs..re] {
                let idx = v.0 as usize;
                if !self.scratch.needed[idx] || self.scratch.cold_only[idx] {
                    continue;
                }
                let inst = self.f.inst(v);
                let alias_src = match inst.op {
                    IrOp::Cast(Cast::ZExt, a)
                        if inst.ty != Some(Type::V128)
                            && self.f.inst(a).ty != Some(Type::V128)
                            && !self.scratch.cold_only[a.0 as usize] =>
                    {
                        Some(a)
                    }
                    IrOp::Cast(Cast::Trunc, a)
                        if inst.ty == Some(Type::I32)
                            && self.f.inst(a).ty == Some(Type::I64)
                            && !trunc_alias_unsafe[idx]
                            && !self.scratch.cold_only[a.0 as usize] =>
                    {
                        Some(a)
                    }
                    _ => None,
                };
                if let Some(a) = alias_src {
                    let root = zext_root[a.0 as usize];
                    let root_is_mod_reg = matches!(self.f.inst(Value(root as u32)).op, IrOp::Get(r)
                        if (pin_regs[0] == Some(r) && pin_modified_in_fn[0])
                        || (pin_regs[1] == Some(r) && pin_modified_in_fn[1])
                        || self.setup.reg_shadow[r.0 as usize].is_some_and(|s| shadow_mod_in_fn[s as usize]));
                    if !root_is_mod_reg {
                        zext_root[idx] = root;
                    }
                }
            }
        }
        // Build exact per-block live ranges `(block_id, lo_k, hi_k)` for interference-aware coalescing!
        let mut ranges: Vec<Vec<(u32, u32, u32)>> = if use_exact_liveness { vec![Vec::new(); ni] } else { Vec::new() };
        if use_exact_liveness {
            // Map each (b, v) -> local max_k quickly using blk_use_list.
            let mut local_end = vec![0u32; ni];
            let mut local_mark = vec![usize::MAX; ni];
            for &b in &self.scratch.order {
                for &(vi, mk) in &blk_use_list[b] {
                    local_mark[vi as usize] = b;
                    local_end[vi as usize] = mk;
                }
                let data = &self.f.blocks[b];
                let end_k = blk_len[b];
                // Live-in values (not defined in `b`).
                for w in 0..words {
                    let mut bits = live_in[b * words + w];
                    while bits != 0 {
                        let bit = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let idx = (w << 6) + bit;
                        if idx >= ni || !self.scratch.needed[idx] || self.scratch.cold_only[idx] {
                            continue;
                        }
                        let is_out = (live_out[b * words + w] & (1u64 << bit)) != 0;
                        let hi = if is_out {
                            end_k
                        } else if local_mark[idx] == b {
                            local_end[idx]
                        } else {
                            0
                        };
                        ranges[idx].push((b as u32, 0, hi));
                    }
                }
                // Defined in `b` (params and insts).
                for &p in &data.params {
                    let idx = p.0 as usize;
                    if !self.scratch.needed[idx] {
                        continue;
                    }
                    let is_out = (live_out[b * words + (idx >> 6)] & (1u64 << (idx & 63))) != 0;
                    let hi = if is_out {
                        end_k
                    } else if local_mark[idx] == b {
                        local_end[idx]
                    } else {
                        0
                    };
                    ranges[idx].push((b as u32, 0, hi));
                }
                let (rs, re) = self.scratch.sched_ranges[b];
                for &v in &self.scratch.sched_insts[rs..re] {
                    let idx = v.0 as usize;
                    if !self.scratch.needed[idx] || self.scratch.cold_only[idx] {
                        continue;
                    }
                    let lo = def_k[idx];
                    let is_out = (live_out[b * words + (idx >> 6)] & (1u64 << (idx & 63))) != 0;
                    let hi = if is_out {
                        end_k
                    } else if local_mark[idx] == b {
                        local_end[idx].max(lo)
                    } else {
                        lo
                    };
                    ranges[idx].push((b as u32, lo, hi));
                }
            }
            // Merge alias ranges into their root!
            for idx in 0..ni {
                let root = zext_root[idx];
                if root != idx && !ranges[idx].is_empty() {
                    let alias_r = std::mem::take(&mut ranges[idx]);
                    for (b, lo, hi) in alias_r {
                        if let Some(entry) = ranges[root].iter_mut().find(|e| e.0 == b) {
                            entry.1 = entry.1.min(lo);
                            entry.2 = entry.2.max(hi);
                        } else {
                            ranges[root].push((b, lo, hi));
                        }
                    }
                }
            }
            for r in &mut ranges {
                if r.len() > 1 {
                    r.sort_unstable_by_key(|e| e.0);
                }
            }
        }
        // Extend each ZExt/Trunc root's flat live range to cover all its aliases!
        let mut has_alias = vec![false; ni];
        for idx in 0..ni {
            let root = zext_root[idx];
            if root != idx && def_pt[idx] != usize::MAX {
                last_use[root] = last_use[root].max(last_use[idx]);
                pin_use_safe[root] &= pin_use_safe[idx];
                shadow_use_safe[root] &= shadow_use_safe[idx];
                has_alias[root] = true;
            }
        }

        // Build phi coalescing hints (backedge arg -> param, and param -> forward-edge arg).
        let mut phi_hint: Vec<Option<usize>> = vec![None; ni];
        let mut is_param = vec![false; ni];
        for &b in &self.scratch.order {
            let b_pos = self.scratch.pos[b];
            for &p in &self.f.blocks[b].params {
                is_param[p.0 as usize] = true;
            }
            for e in self.f.blocks[b].term.edges() {
                let to = e.to.0 as usize;
                let is_back = self.scratch.pos[to] <= b_pos;
                for (&p, &a) in self.f.blocks[to].params.iter().zip(&e.args) {
                    if !self.scratch.needed[p.0 as usize] {
                        continue;
                    }
                    let root_a = zext_root[a.0 as usize];
                    if is_back {
                        // Backedge arg wants the exact same slot as the loop header param!
                        phi_hint[root_a] = Some(p.0 as usize);
                    } else if phi_hint[p.0 as usize].is_none() {
                        // Param prefers its incoming forward-edge arg's slot if free.
                        phi_hint[p.0 as usize] = Some(root_a);
                    }
                }
            }
        }

        // Refine `pin_use_safe` and `shadow_use_safe` using exact live ranges so cross-block `Get(r)`
        // stays directly in `pin`/`vregs[s]` whenever no `Sync`/`Call` modifies `r` along its live range!
        if use_exact_liveness {
            let has_enter = matches!(self.f.blocks[0].term, Term::Enter(_));
            let range_clobbered = |r: &[(u32, u32, u32)], mods: &[(u32, u32)]| -> bool {
                mods.iter().any(|&(mb, mk)| r.iter().any(|&(rb, lo, hi)| rb == mb && lo < mk && hi > mk))
            };
            for &b in &self.scratch.order {
                if has_enter && b == 0 {
                    continue;
                }
                let (rs, re) = self.scratch.sched_ranges[b];
                for &v in &self.scratch.sched_insts[rs..re] {
                    let idx = v.0 as usize;
                    if !self.scratch.needed[idx] || self.scratch.cold_only[idx] || zext_root[idx] != idx {
                        continue;
                    }
                    if let IrOp::Get(r) = self.f.inst(v).op {
                        for i in 0..2 {
                            if pin_regs[i] == Some(r) && !pin_use_safe[idx] {
                                pin_use_safe[idx] = !range_clobbered(&ranges[idx], &pin_mod_pts[i]);
                            }
                        }
                        if let Some(s) = self.setup.reg_shadow[r.0 as usize]
                            && !shadow_use_safe[idx]
                        {
                            shadow_use_safe[idx] = !range_clobbered(&ranges[idx], &shadow_mod_pts[s as usize]);
                        }
                    }
                }
            }
        }

        // Pre-classify constants, pinned registers, and direct shadowed guest registers.
        let mut shadow_gets: Vec<Vec<usize>> = vec![Vec::new(); shadow_count];
        for &b in &self.scratch.order {
            let (rs, re) = self.scratch.sched_ranges[b];
            for &v in &self.scratch.sched_insts[rs..re] {
                let idx = v.0 as usize;
                if !self.scratch.needed[idx] || self.scratch.cold_only[idx] {
                    continue;
                }
                let root = zext_root[idx];
                if let IrOp::Get(r) = self.f.inst(Value(root as u32)).op
                    && let Some(s) = self.setup.reg_shadow[r.0 as usize]
                    && shadow_use_safe[root]
                {
                    if root == idx {
                        self.scratch.locs[idx] = VLoc::VReg(s);
                    }
                    shadow_gets[s as usize].push(idx);
                }
            }
        }

        // Direct write-back coalescing: if a value `v` in block `b` is written to a shadowed guest register
        // `r` (slot `s`) at `Leave` or any `Sync`, with no intervening `Sync`/`Call`, no intervening exit
        // snapshot that disagrees with `(r, v)`, and no overlapping read of old `r`, allocate `v` directly
        // into `VLoc::VReg(s)` so `Sync`/`Leave` emits ZERO copy ops!
        let mut coalesced_shadow = vec![false; ni];
        let mut coalesced_spans: Vec<Vec<Vec<(u32, u32, u32)>>> = vec![Vec::new(); shadow_count];
        let ranges_overlap = |ru: &[(u32, u32, u32)], rv: &[(u32, u32, u32)]| -> bool {
            let (mut i, mut j) = (0usize, 0usize);
            while i < ru.len() && j < rv.len() {
                let (bu, lou, hiu) = ru[i];
                let (bv, lov, hiv) = rv[j];
                if bu < bv {
                    i += 1;
                } else if bv < bu {
                    j += 1;
                } else {
                    if (lou == 0 && lov == 0) || (lou < hiv && lov < hiu) {
                        return true;
                    }
                    i += 1;
                    j += 1;
                }
            }
            false
        };
        if use_exact_liveness && shadow_count > 0 {
            let guest = &self.setup.setup.guest;
            let mut sync_points: Vec<(u32, usize, Snap, u32)> = Vec::new();
            let mut exit_points: Vec<(u32, Snap)> = Vec::new();
            let mut cross_cands: Vec<(Value, Reg, u8)> = Vec::new();
            for &b in &self.scratch.order {
                if b == 0 && matches!(self.f.blocks[0].term, Term::Enter(_)) {
                    continue;
                }
                let data = &self.f.blocks[b];
                let (rs, re) = self.scratch.sched_ranges[b];
                sync_points.clear();
                exit_points.clear();
                let mut last_hard_barrier_k = 0u32;
                for (k, &v) in self.scratch.sched_insts[rs..re].iter().enumerate() {
                    let inst_k = (k + 1) as u32;
                    if !self.scratch.needed[v.0 as usize] || self.scratch.cold_only[v.0 as usize] {
                        continue;
                    }
                    let op = &self.f.inst(v).op;
                    if let IrOp::Sync { exit } = *op {
                        sync_points.push((inst_k, blk_start[b] + 1 + k, exit, last_hard_barrier_k));
                        last_hard_barrier_k = inst_k;
                    } else if matches!(op, IrOp::Call { .. }) {
                        last_hard_barrier_k = inst_k;
                    } else if self.op_can_leave(op)
                        && let Some(es) = op.exit()
                    {
                        exit_points.push((inst_k, es));
                    }
                }
                if let Term::Leave(_, snap) = data.term {
                    sync_points.push((blk_len[b], blk_end[b], snap, last_hard_barrier_k));
                }
                for &(sync_k, sync_pt, snap, barrier_k) in &sync_points {
                    let mut claimed_slot = vec![false; shadow_count];
                    for &(r, v) in self.f.snap(snap).1 {
                        let Some(s) = self.setup.reg_shadow[r.0 as usize] else { continue };
                        let idx = v.0 as usize;
                        if coalesced_shadow[idx]
                            || !self.scratch.needed[idx]
                            || self.scratch.cold_only[idx]
                            || zext_root[idx] != idx
                            || has_alias[idx]
                        {
                            continue;
                        }
                        let inst = self.f.inst(v);
                        if inst.ty != Some(guest.regs[r.0 as usize].ty)
                            || matches!(
                                inst.op,
                                IrOp::Param | IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Vector(_) | IrOp::Get(_)
                            )
                            || (self.op_can_leave(&inst.op) && !matches!(inst.op, IrOp::Load { .. }))
                        {
                            continue;
                        }
                        if val_blk[idx] != b
                            || def_k[idx] <= barrier_k
                            || def_k[idx] >= sync_k
                            || last_use[idx] > sync_pt
                            || (live_out[b * words + (idx >> 6)] & (1u64 << (idx & 63))) != 0
                        {
                            // Candidate for cross-block / post-sync write-back coalescing below.
                            cross_cands.push((v, r, s));
                            continue;
                        }
                        if claimed_slot[s as usize] {
                            continue;
                        }
                        // An intervening exit (`Poll`/`Check`/`Guard`/`Load`/`Store`) is only a barrier for `(r, v)`
                        // if its snapshot does NOT already map `r` to `v`.
                        let blocked_by_exit = exit_points.iter().any(|&(ek, es)| {
                            ek > def_k[idx]
                                && ek < sync_k
                                && !self.f.snap(es).1.iter().any(|&(sr, sv)| sr == r && sv == v)
                        });
                        if blocked_by_exit {
                            continue;
                        }
                        // Verify no shadowed `Get(r)` before `sync_k` is live strictly after `def_k[idx]`.
                        let old_r_alive = shadow_gets[s as usize].iter().any(|&g| {
                            ranges[zext_root[g]]
                                .iter()
                                .any(|&(rb, lo, hi)| rb == b as u32 && lo < sync_k && hi > def_k[idx])
                        });
                        if old_r_alive {
                            continue;
                        }
                        self.scratch.locs[idx] = VLoc::VReg(s);
                        coalesced_shadow[idx] = true;
                        claimed_slot[s as usize] = true;
                        coalesced_spans[s as usize].push(ranges[idx].clone());
                    }
                }
            }

            // Cross-block & post-sync write-back coalescing (capped forward CFG walk per candidate -> O(N) total):
            // Allows a value `v` defined before a branch to live directly in `r`'s shadow slot `s` when every
            // path forward until `r` is synced/overwritten agrees with `(r, v)` on all exits and nothing reads
            // old `r` or clobbers slot `s` while `v` is live.
            const MAX_WALK_BLOCKS: usize = 24;
            cross_cands.sort_unstable_by_key(|&(v, r, _)| (v.0, r.0));
            cross_cands.dedup();
            let mut walk_queue: Vec<usize> = Vec::with_capacity(MAX_WALK_BLOCKS);
            let mut walk_spans: Vec<(u32, u32, u32)> = Vec::with_capacity(MAX_WALK_BLOCKS);
            for (v, r, s) in cross_cands {
                let idx = v.0 as usize;
                if coalesced_shadow[idx] || val_blk[idx] == usize::MAX || def_k[idx] == 0 {
                    continue;
                }
                let b0 = val_blk[idx];
                // 1. No interference with any shadowed `Get(r)` or previously coalesced value in slot `s`.
                if shadow_gets[s as usize].iter().any(|&g| ranges_overlap(&ranges[idx], &ranges[zext_root[g]])) {
                    continue;
                }
                if coalesced_spans[s as usize].iter().any(|sp| ranges_overlap(&ranges[idx], sp)) {
                    continue;
                }
                // 2. No `Sync`/`Call` inside or at the end of `ranges[idx]` may overwrite `r` with anything other than `v`.
                let clobbered_while_live = shadow_mod_pts[s as usize].iter().any(|&(mb, mk)| {
                    if !ranges[idx].iter().any(|&(rb, lo, hi)| rb == mb && lo < mk && hi >= mk) {
                        return false;
                    }
                    let (rs, _re) = self.scratch.sched_ranges[mb as usize];
                    let mv = self.scratch.sched_insts[rs + (mk as usize - 1)];
                    !matches!(self.f.inst(mv).op, IrOp::Sync { exit } if self.f.snap(exit).1.iter().any(|&(sr, sv)| sr == r && sv == v))
                });
                if clobbered_while_live {
                    continue;
                }
                // 3. Forward CFG walk from right after `(b0, def_k[idx])` until every path commits or overwrites `r`.
                walk_queue.clear();
                walk_spans.clear();
                walk_queue.push(b0);
                let mut qi = 0usize;
                let mut ok = true;
                while qi < walk_queue.len() && ok {
                    let u = walk_queue[qi];
                    qi += 1;
                    let (rs, re) = self.scratch.sched_ranges[u];
                    let b_insts = &self.scratch.sched_insts[rs..re];
                    let start_k_idx = if u == b0 { def_k[idx] as usize } else { 0 };
                    let span_lo = if u == b0 { def_k[idx] } else { 0 };
                    let mut stopped_k = blk_len[u];
                    let mut path_done = false;
                    for (k, &iv) in b_insts.iter().enumerate().skip(start_k_idx) {
                        let inst_k = (k + 1) as u32;
                        if !self.scratch.needed[iv.0 as usize] || self.scratch.cold_only[iv.0 as usize] {
                            continue;
                        }
                        let op = &self.f.inst(iv).op;
                        match *op {
                            IrOp::Get(gr) if gr == r => {
                                ok = false;
                                break;
                            }
                            IrOp::Sync { exit } => {
                                let map = self.f.snap(exit).1;
                                if map.iter().any(|&(sr, _)| sr == r) {
                                    stopped_k = inst_k;
                                    path_done = true;
                                    break;
                                }
                            }
                            IrOp::Call { exit, .. } => {
                                // `di_call_helper` flushes all shadowed regs to `state` before calling helper.
                                if !self.f.snap(exit).1.iter().any(|&(sr, sv)| sr == r && sv == v) {
                                    ok = false;
                                    break;
                                }
                                stopped_k = inst_k;
                                path_done = true;
                                break;
                            }
                            _ => {
                                if self.op_can_leave(op)
                                    && let Some(es) = op.exit()
                                    && !self.f.snap(es).1.iter().any(|&(sr, sv)| sr == r && sv == v)
                                {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                    }
                    walk_spans.push((u as u32, span_lo, stopped_k));
                    if !ok || path_done {
                        continue;
                    }
                    match &self.f.blocks[u].term {
                        Term::Leave(_, snap) => {
                            if !self.f.snap(*snap).1.iter().any(|&(sr, sv)| sr == r && sv == v) {
                                ok = false;
                            }
                        }
                        Term::Jump(e) => {
                            let t = e.to.0 as usize;
                            if t == b0 {
                                ok = false;
                            } else if !walk_queue.contains(&t) {
                                if walk_queue.len() >= MAX_WALK_BLOCKS {
                                    ok = false;
                                } else {
                                    walk_queue.push(t);
                                }
                            }
                        }
                        Term::Branch(_, t_edge, f_edge) => {
                            for t in [t_edge.to.0 as usize, f_edge.to.0 as usize] {
                                if t == b0 {
                                    ok = false;
                                    break;
                                }
                                if !walk_queue.contains(&t) {
                                    if walk_queue.len() >= MAX_WALK_BLOCKS {
                                        ok = false;
                                        break;
                                    }
                                    walk_queue.push(t);
                                }
                            }
                        }
                        Term::Enter(_) => {
                            ok = false;
                        }
                    }
                }
                if !ok {
                    continue;
                }
                // 4. Verify no shadowed `Get(r)` or previously coalesced value in slot `s` overlaps ANY block span
                // of the forward walk (protects diamond arms where `v` died before `r` was overwritten).
                walk_spans.sort_unstable_by_key(|&(ub, _, _)| ub);
                if shadow_gets[s as usize].iter().any(|&g| ranges_overlap(&walk_spans, &ranges[zext_root[g]])) {
                    continue;
                }
                if coalesced_spans[s as usize].iter().any(|sp| ranges_overlap(&walk_spans, sp)) {
                    continue;
                }
                self.scratch.locs[idx] = VLoc::VReg(s);
                coalesced_shadow[idx] = true;
                coalesced_spans[s as usize].push(ranges[idx].clone());
                coalesced_spans[s as usize].push(walk_spans.clone());
            }
        }

        let mut to_alloc_scalar = Vec::new();
        let mut to_alloc_vec = Vec::new();
        for &b in &self.scratch.order {
            let data = &self.f.blocks[b];
            for &p in &data.params {
                if !self.scratch.needed[p.0 as usize] {
                    continue;
                }
                if self.f.inst(p).ty == Some(Type::V128) {
                    to_alloc_vec.push(p.0 as usize);
                } else {
                    to_alloc_scalar.push(p.0 as usize);
                }
            }
            let (rs, re) = self.scratch.sched_ranges[b];
            for &v in &self.scratch.sched_insts[rs..re] {
                let idx = v.0 as usize;
                if !self.scratch.needed[idx] {
                    continue;
                }
                if self.scratch.cold_only[idx] {
                    self.scratch.locs[idx] = VLoc::ColdOnly;
                    continue;
                }
                if zext_root[idx] != idx || coalesced_shadow[idx] {
                    continue;
                }
                if matches!(self.scratch.locs[idx], VLoc::VReg(_)) {
                    continue;
                }
                let inst = self.f.inst(v);
                match inst.op {
                    IrOp::Const(c) => {
                        self.scratch.locs[idx] = VLoc::Const(c);
                        continue;
                    }
                    IrOp::Assumed(i) => {
                        self.scratch.locs[idx] = VLoc::Const(self.f.assumptions[i as usize].value);
                        continue;
                    }
                    IrOp::Vector(i) => {
                        self.scratch.locs[idx] = VLoc::VecConst(i);
                        continue;
                    }
                    IrOp::Get(r) => {
                        if pin_regs[0] == Some(r) && pin_use_safe[idx] {
                            self.scratch.locs[idx] = VLoc::Pin0;
                            continue;
                        }
                        if pin_regs[1] == Some(r) && pin_use_safe[idx] {
                            self.scratch.locs[idx] = VLoc::Pin1;
                            continue;
                        }
                    }
                    _ => {}
                }
                let Some(ty) = inst.ty else { continue };
                if ty == Type::V128 {
                    to_alloc_vec.push(idx);
                } else {
                    to_alloc_scalar.push(idx);
                }
            }
        }

        // Interference-aware linear-scan slot assignment with lifetime-hole phi coalescing!
        let interferes = |ru: &[(u32, u32, u32)], rv: &[(u32, u32, u32)]| -> bool {
            let (mut i, mut j) = (0usize, 0usize);
            while i < ru.len() && j < rv.len() {
                let (bu, lou, hiu) = ru[i];
                let (bv, lov, hiv) = rv[j];
                if bu < bv {
                    i += 1;
                } else if bv < bu {
                    j += 1;
                } else {
                    if (lou == 0 && lov == 0) || (lou < hiv && lov < hiu) {
                        return true;
                    }
                    i += 1;
                    j += 1;
                }
            }
            false
        };

        let temp_lo = self.setup.shadow_count;
        let mut active_in_slot: Vec<Vec<usize>> = vec![Vec::new(); MAX_SCALAR_SLOTS];
        let mut free_scalar: Vec<u8> = (temp_lo..MAX_SCALAR_SLOTS as u8).rev().collect();
        let mut active_scalar: Vec<(usize, u8, usize)> = Vec::new(); // (last_use, slot, val_idx)
        for v in to_alloc_scalar {
            let start = def_pt[v];
            let allow_eq = !is_param[v];
            let mut i = 0;
            while i < active_scalar.len() {
                let expired = if allow_eq { active_scalar[i].0 <= start } else { active_scalar[i].0 < start };
                if expired {
                    let (_, slot, u) = active_scalar.swap_remove(i);
                    let list = &mut active_in_slot[slot as usize];
                    if let Some(p) = list.iter().position(|&x| x == u) {
                        list.swap_remove(p);
                    }
                    if list.is_empty() {
                        free_scalar.push(slot);
                    }
                } else {
                    i += 1;
                }
            }
            // Prefer phi-coalesced temp slot: either completely free OR non-interfering in a lifetime hole!
            let hinted = phi_hint[v].and_then(|h| match self.scratch.locs[h] {
                VLoc::VReg(s) if s >= temp_lo => {
                    if let Some(pos) = free_scalar.iter().position(|&f| f == s) {
                        Some(free_scalar.swap_remove(pos))
                    } else if use_exact_liveness
                        && !active_in_slot[s as usize].iter().any(|&u| interferes(&ranges[u], &ranges[v]))
                    {
                        Some(s)
                    } else {
                        None
                    }
                }
                _ => None,
            });
            let slot = hinted.unwrap_or_else(|| {
                if let Some(s) = free_scalar.pop() {
                    s
                } else if use_exact_liveness {
                    // Fall back to any temp slot with a non-interfering lifetime hole.
                    (temp_lo as usize..MAX_SCALAR_SLOTS)
                        .find(|&s| !active_in_slot[s].iter().any(|&u| interferes(&ranges[u], &ranges[v])))
                        .expect("region exceeded available live scalar temp slots") as u8
                } else {
                    panic!("region exceeded available live scalar temp slots");
                }
            });
            self.scratch.locs[v] = VLoc::VReg(slot);
            active_in_slot[slot as usize].push(v);
            active_scalar.push((last_use[v], slot, v));
        }

        // Propagate allocated locations to ZExt/Trunc aliases.
        self.scratch.elided_cast.clear();
        self.scratch.elided_cast.resize(ni, false);
        for idx in 0..ni {
            let root = zext_root[idx];
            if root != idx && self.scratch.needed[idx] {
                self.scratch.locs[idx] = self.scratch.locs[root];
                self.scratch.elided_cast[idx] = true;
            }
        }

        // Greedy linear-scan slot assignment for vector values.
        let mut free_vec: Vec<u8> = (0..MAX_VEC_SLOTS as u8).rev().collect();
        let mut active_vec: Vec<(usize, u8)> = Vec::new();
        for v in to_alloc_vec {
            let start = def_pt[v];
            let mut i = 0;
            while i < active_vec.len() {
                if active_vec[i].0 < start {
                    let (_, slot) = active_vec.swap_remove(i);
                    free_vec.push(slot);
                } else {
                    i += 1;
                }
            }
            let slot = free_vec.pop().expect("region exceeded 63 simultaneously live vector values");
            self.scratch.locs[v] = VLoc::Vec(slot);
            active_vec.push((last_use[v], slot));
        }
    }
}
