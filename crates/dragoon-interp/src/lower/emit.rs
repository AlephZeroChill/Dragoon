//! Block driver, scalar/FP/vector instruction emission, and register-state synchronization.

use super::*;

impl Lowerer<'_> {
    pub(super) fn emit_block(&mut self, b: usize, next_b: Option<usize>) {
        // Entry blocks need the 8-byte `setup_ptr` header right before their first instruction!
        if self.is_entry_block[b] {
            self.code.push(self.setup.c_ptr() as u64);
        }
        self.block_pos[b] = self.code.len();
        self.live_acc_i = None;
        self.live_acc_f = None;
        self.acc_only_pending = false;

        // If b0 has non-constant instructions before Term::Enter, emit them at each entry block.
        if b != 0 && self.is_entry_block[b] && matches!(self.f.blocks[0].term, Term::Enter(_)) {
            let b0_insts = self.f.blocks[0].insts.clone();
            for v in b0_insts {
                if self.scratch.needed[v.0 as usize]
                    && !self.scratch.cold_only[v.0 as usize]
                    && !matches!(self.f.inst(v).op, IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Vector(_))
                {
                    self.emit_inst(v);
                }
            }
        }

        // Emit seen-block note if present.
        if let Some(note) = self.f.notes.get(b).copied().flatten() {
            self.push_op(enc(Op::Note, 1u8 << note.bit, 0, 0));
            self.code.push(note.byte as u64);
        }

        let (rs, re) = self.scratch.sched_ranges[b];
        let insts = self.scratch.sched_insts[rs..re].to_vec();
        let term = &self.f.blocks[b].term;

        // Check if we can fold trailing `Tick(n)` into the terminator or a trailing `Poll`.
        let mut pending_tick: u32 = 0;
        let mut end_idx = insts.len();

        // Detect fusible trailing patterns:
        // Pattern 1: `[..., Tick(n)]` followed by `Jump` / `Branch` / `Leave`
        // Pattern 2: `[..., Tick(n), Poll]` followed by `Jump`
        // Pattern 3: `[..., (optional Or+And / Add/Sub / And), Cmp, (optional Tick(n))]` followed by `Branch(cmp, ...)`
        let mut fused_poll_snap: Option<Snap> = None;
        let mut fused_cmp_val: Option<Value> = None;
        let mut fused_pre_cmp: Option<Value> = None;
        let mut fused_pre_or: Option<Value> = None;

        if end_idx > 0
            && let IrOp::Poll { exit } = self.f.inst(insts[end_idx - 1]).op
            && matches!(term, Term::Jump(_))
        {
            fused_poll_snap = Some(exit);
            end_idx -= 1;
            if end_idx > 0
                && let IrOp::Tick(n) = self.f.inst(insts[end_idx - 1]).op
            {
                pending_tick = n;
                end_idx -= 1;
            }
        } else {
            if end_idx > 0
                && let IrOp::Tick(n) = self.f.inst(insts[end_idx - 1]).op
            {
                pending_tick = n;
                end_idx -= 1;
            }
            // Subtract any tick that was hoisted into our unique predecessor!
            let hoisted = self.hoisted_tick[b];
            if hoisted > 0 {
                pending_tick = pending_tick.saturating_sub(hoisted);
            }
            // Hoist common tick from BOTH unique-predecessor branch targets when safe!
            if let Term::Branch(_, t_edge, f_edge) = term {
                let bt = t_edge.to.0 as usize;
                let bf = f_edge.to.0 as usize;
                if bt != bf {
                    let nt = self.hoistable_branch_tick(bt);
                    let nf = self.hoistable_branch_tick(bf);
                    let common = nt.min(nf);
                    if common > 0 && pending_tick + common <= 255 {
                        pending_tick += common;
                        self.hoisted_tick[bt] += common;
                        self.hoisted_tick[bf] += common;
                    }
                }
            }
            if self.i16_jumps_safe
                && end_idx > 0
                && let Term::Branch(cond, ..) = term
                && *cond == insts[end_idx - 1]
                && self.is_single_use(*cond)
                && matches!(
                    self.f.inst(*cond).op,
                    IrOp::Cmp(Cmp::Eq | Cmp::Ne | Cmp::SLt | Cmp::SLe | Cmp::ULt | Cmp::ULe, ..)
                )
            {
                fused_cmp_val = Some(*cond);
                end_idx -= 1;

                // Look past non-emitting Consts/dead/cold-only/elided insts for a fusible preceding Add32/Sub32 or (Or32+)And32!
                let mut scan = end_idx;
                while scan > 0 {
                    let pv = insts[scan - 1];
                    if !self.scratch.needed[pv.0 as usize]
                        || self.scratch.cold_only[pv.0 as usize]
                        || self.scratch.elided_cast[pv.0 as usize]
                        || self.is_elided_get(pv)
                        || matches!(self.f.inst(pv).op, IrOp::Const(_) | IrOp::Assumed(_))
                    {
                        scan -= 1;
                        continue;
                    }
                    if self.can_fuse_pre_cmp(pv, *cond, pending_tick) {
                        fused_pre_cmp = Some(pv);
                        end_idx = scan - 1;
                        // Also check if `pv` is And32(or_v, u8_mask) preceded by single-use `or_v = Or32(x, y)`
                        // OR And32(get_v, u32_mask) preceded by single-use `get_v = Get32(r)`!
                        if let IrOp::Bin(Bin::And, ax, am) = self.f.inst(pv).op {
                            let (and_lhs, mask_k) = if let Some(k) = self.const_val(am) {
                                (ax, k)
                            } else {
                                (am, self.const_val(ax).unwrap())
                            };
                            if self.is_single_use(and_lhs) {
                                let mut scan2 = end_idx;
                                while scan2 > 0 {
                                    let ov = insts[scan2 - 1];
                                    if !self.scratch.needed[ov.0 as usize]
                                        || self.scratch.cold_only[ov.0 as usize]
                                        || self.scratch.elided_cast[ov.0 as usize]
                                        || self.is_elided_get(ov)
                                        || matches!(self.f.inst(ov).op, IrOp::Const(_) | IrOp::Assumed(_))
                                    {
                                        scan2 -= 1;
                                        continue;
                                    }
                                    if ov == and_lhs {
                                        if u8::try_from(mask_k as u32).is_ok()
                                            && self.f.inst(ov).ty == Some(Type::I32)
                                            && let IrOp::Bin(Bin::Or, ox, oy) = self.f.inst(ov).op
                                            && matches!(self.scratch.locs[ox.0 as usize], VLoc::VReg(_))
                                            && matches!(self.scratch.locs[oy.0 as usize], VLoc::VReg(_))
                                        {
                                            fused_pre_or = Some(ov);
                                            end_idx = scan2 - 1;
                                        } else if pending_tick == 0
                                            && let IrOp::Get(r) = self.f.inst(ov).op
                                            && self.setup.reg_shadow[r.0 as usize].is_none()
                                            && self.setup.tuning.pinned[0] != Some(r)
                                            && self.setup.tuning.pinned[1] != Some(r)
                                            && self.setup.setup.guest.regs[r.0 as usize].ty == Type::I32
                                            && self.setup.setup.guest.regs[r.0 as usize].offset <= u16::MAX as u32
                                        {
                                            fused_pre_or = Some(ov);
                                            end_idx = scan2 - 1;
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                        if fused_pre_or.is_none() && pending_tick > 0 {
                            // FusedAnd32ViCmp{Eq,Ne}0Br does not carry a tick; undo pre_cmp match.
                            if matches!(self.f.inst(pv).op, IrOp::Bin(Bin::And, ..)) {
                                fused_pre_cmp = None;
                                end_idx = scan;
                            }
                        }
                        // If `pv` is And32 without fused_pre_or, verify mask fits u16 and operand is in a VReg!
                        if fused_pre_or.is_none()
                            && let IrOp::Bin(Bin::And, ax, am) = self.f.inst(pv).op
                        {
                            let (and_lhs, mask_k) = if let Some(k) = self.const_val(am) {
                                (ax, k)
                            } else {
                                (am, self.const_val(ax).unwrap())
                            };
                            if u16::try_from(mask_k as u32).is_err()
                                || !matches!(self.scratch.locs[and_lhs.0 as usize], VLoc::VReg(_))
                            {
                                fused_pre_cmp = None;
                                end_idx = scan;
                            }
                        }
                    }
                    break;
                }
            }
        }

        // Check if the last emitted op is Sync right before a non-fallthrough Jump with 0 edge moves & 0 tick.
        let mut fused_sync_jmp: Option<Snap> = None;
        if fused_poll_snap.is_none()
            && fused_cmp_val.is_none()
            && pending_tick == 0
            && let Term::Jump(edge) = term
            && self.needed_edge_moves(edge).is_empty()
        {
            let to = edge.to.0 as usize;
            let can_fall = next_b == Some(to) && !self.is_entry_block[to];
            if !can_fall {
                for scan in (0..end_idx).rev() {
                    let sv = insts[scan];
                    if !self.scratch.needed[sv.0 as usize]
                        || self.scratch.cold_only[sv.0 as usize]
                        || self.scratch.elided_cast[sv.0 as usize]
                        || self.is_elided_get(sv)
                        || matches!(self.f.inst(sv).op, IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Vector(_))
                    {
                        continue;
                    }
                    if let IrOp::Sync { exit } = self.f.inst(sv).op {
                        fused_sync_jmp = Some(exit);
                        end_idx = scan;
                    }
                    break;
                }
            }
        }

        // Emit body instructions with peephole/superinstruction fusion!
        let mut i = 0;
        while i < end_idx {
            let v = insts[i];
            if !self.scratch.needed[v.0 as usize]
                || self.scratch.cold_only[v.0 as usize]
                || self.scratch.elided_cast[v.0 as usize]
                || self.is_elided_get(v)
            {
                i += 1;
                continue;
            }
            let was_acc_only = std::mem::take(&mut self.acc_only_pending);
            if !was_acc_only {
                // Try custom emulator superinstruction hooks first!
                if let Some(consumed) = self.try_custom_ops(b, &insts[i..end_idx]) {
                    i += consumed;
                    continue;
                }
                // Try built-in 2-op/3-op/4-op guest-agnostic fusions!
                if let Some(consumed) = self.try_builtin_fusion(&insts[i..end_idx]) {
                    i += consumed;
                    continue;
                }
            }
            // Check if `v` is single-use and its sole consumer is the very next emitted op reading `acc_i` / `acc_f`,
            // while never blocking a 2-op/3-op builtin fusion on that next op!
            let next_idx = self.next_emitted(&insts, i + 1).filter(|&ni| ni < end_idx);
            let next_v = next_idx.map(|ni| insts[ni]);
            let next_can_fuse = next_idx.is_some_and(|ni| {
                self.next_emitted(&insts, ni + 1)
                    .is_some_and(|n2| n2 < end_idx && self.would_fuse_pair(insts[ni], insts[n2]))
            });
            let to_acc_i = self.setup.custom_ops.is_empty()
                && !next_can_fuse
                && self.can_output_acc_i_only(v, next_v, fused_cmp_val, fused_pre_cmp, pending_tick, term);
            let to_acc_f = self.setup.custom_ops.is_empty()
                && !next_can_fuse
                && !to_acc_i
                && self.can_output_acc_f_only(v, next_v);
            self.emit_inst_acc(v, to_acc_i, to_acc_f);
            self.acc_only_pending = to_acc_i || to_acc_f;
            i += 1;
        }

        // Emit fused sync + jump (folds trailing MovVToP{0,1}, Put32_2, Mov1, or Mov2 into Jmp!).
        if let Some(sync_snap) = fused_sync_jmp {
            let Term::Jump(edge) = term else { unreachable!() };
            let to = edge.to.0 as usize;
            match self.emit_sync_deferred(sync_snap, true, true, false, self.i16_jumps_safe) {
                DeferredSync::Pin(pidx, slot) => {
                    let op = if pidx == 0 { Op::MovVToP0Jmp } else { Op::MovVToP1Jmp };
                    let at = self.code.len();
                    self.push_op(enc(op, 0, slot, 0));
                    self.fixups.push(Fixup::Imm32(at, Target::Block(to)));
                }
                DeferredSync::Put32_2(s0, o0, s1, o1) => {
                    self.push_op(enc_lohi(Op::Put32_2Jmp, s0, s1, o0, o1));
                    let w2 = self.code.len();
                    self.code.push(0);
                    self.fixups.push(Fixup::Lower32(w2, Target::Block(to)));
                }
                DeferredSync::Mov1(d0, s0) => {
                    let at = self.code.len();
                    self.push_op(enc_abcd(Op::MovVToVJmp, d0, s0, 0, 0, 0));
                    self.fixups.push(Fixup::Hi16(at, Target::Block(to)));
                }
                DeferredSync::Mov2(d0, s0, d1, s1) => {
                    let at = self.code.len();
                    self.push_op(enc_abcd(Op::Mov2VvJmp, d0, s0, d1, s1, 0));
                    self.fixups.push(Fixup::Hi16(at, Target::Block(to)));
                }
                _ => {
                    let at = self.code.len();
                    self.push_op(enc(Op::Jmp, 0, 0, 0));
                    self.fixups.push(Fixup::Imm32(at, Target::Block(to)));
                }
            }
            return;
        }

        // Emit fused poll + jump, or fused (pre+)cmp + branch, or standard terminator.
        if let Some(poll_snap) = fused_poll_snap {
            let Term::Jump(edge) = term else { unreachable!() };
            self.emit_poll_and_jump(poll_snap, pending_tick, edge, next_b);
            return;
        }
        if let Some(cmp_v) = fused_cmp_val {
            let Term::Branch(_, t_edge, f_edge) = term else { unreachable!() };
            self.emit_fused_cmp_branch(fused_pre_or, fused_pre_cmp, cmp_v, pending_tick, t_edge, f_edge, next_b);
            return;
        }

        match term {
            Term::Jump(edge) => {
                let to = edge.to.0 as usize;
                let can_fall = next_b == Some(to) && !self.is_entry_block[to];
                if can_fall {
                    self.emit_edge_moves(edge);
                    if pending_tick > 0 {
                        self.push_op(enc(Op::Tick, 0, 0, pending_tick));
                    }
                } else {
                    self.emit_edge_moves_and_jmp(edge, pending_tick, to);
                }
            }
            Term::Branch(cond, t_edge, f_edge) => {
                self.emit_branch(*cond, pending_tick, t_edge, f_edge, next_b);
            }
            Term::Leave(how, snap) => {
                self.emit_leave(*how, *snap, pending_tick);
            }
            Term::Enter(_) => unreachable!("b0 with Enter is not emitted directly"),
        }
    }

    fn emit_inst(&mut self, v: Value) {
        self.emit_inst_acc(v, false, false);
    }

    fn emit_inst_acc(&mut self, v: Value, to_acc_i: bool, to_acc_f: bool) {
        let inst = *self.f.inst(v);
        match inst.op {
            IrOp::Param | IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Vector(_) => {}
            IrOp::Get(r) => self.emit_get(v, r, to_acc_i, to_acc_f),
            IrOp::Bin(op, a, b) => self.emit_bin(v, inst.ty.unwrap(), op, a, b, to_acc_i, to_acc_f),
            IrOp::Un(op, a) => self.emit_un(v, inst.ty.unwrap(), op, a),
            IrOp::Cast(op, a) => self.emit_cast(v, inst.ty.unwrap(), op, a, to_acc_i, to_acc_f),
            IrOp::Cmp(op, a, b) => self.emit_cmp(v, op, a, b),
            IrOp::Select(c, a, b) => self.emit_select(v, inst.ty.unwrap(), c, a, b),
            IrOp::Fma { sub, a, b, c } => self.emit_fma(v, inst.ty.unwrap(), sub, a, b, c),
            IrOp::Load { acc, base, offset, known, exit } => {
                self.emit_load(v, inst.ty.unwrap(), acc, base, offset, known, exit, to_acc_i, to_acc_f);
            }
            IrOp::Store { acc, base, offset, value, known, exit } => {
                self.emit_store(acc, base, offset, value, known, exit);
            }
            IrOp::Cas { acc, base, old, new, exit } => {
                let cold_idx = self.add_cold_exit(Why::Guard, exit);
                let (bk, bs) = self.cold_loc(base);
                let (ok, os) = self.cold_loc(old);
                let (vk, vs) = self.cold_loc(new);
                let dst = self.vreg_dst(v);
                let c = &mut self.cold[cold_idx];
                c.space_id = acc.space.0;
                c.bytes = acc.bytes;
                c.big = u8::from(acc.big);
                c.dst_ty = Self::ty_code(inst.ty.unwrap());
                c.dst_loc_kind = LOC_VREG;
                c.dst_slot = u16::from(dst);
                c.base_loc_kind = bk;
                c.base_slot = bs;
                c.old_loc_kind = ok;
                c.old_slot = os;
                c.val_loc_kind = vk;
                c.val_slot = vs;
                self.push_op(enc(Op::Cas, 0, 0, 0));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
                self.live_acc_i = Some(v);
            }
            IrOp::Check { space, base, lo, hi, align, ask, exit } => {
                self.emit_check(space.0, base, lo, hi, align, ask, exit);
            }
            IrOp::CheckCycles { cycles, exit } => {
                let cold_idx = self.add_cold_exit(Why::Check, exit);
                self.cold[cold_idx].check_cycles = cycles;
                self.push_op(enc(Op::CheckCycles, 0, 0, cycles));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
            }
            IrOp::Guard { cond, exit } => {
                let cold_idx = self.add_cold_exit(Why::Guard, exit);
                let stub = self.add_cold_stub(cold_idx);
                if self.live_acc_i == Some(cond) {
                    let at = self.code.len();
                    self.push_op(enc(Op::GuardA, 0, 0, 0));
                    self.fixups.push(Fixup::Imm32(at, Target::ColdStub(stub)));
                } else {
                    let s = self.ensure_vreg(cond, SCRATCH_S0);
                    let at = self.code.len();
                    self.push_op(enc(Op::GuardV, s, 0, 0));
                    self.fixups.push(Fixup::Imm32(at, Target::ColdStub(stub)));
                }
            }
            IrOp::Fence => {
                self.push_op(enc(Op::Fence, 0, 0, 0));
            }
            IrOp::Tick(n) => {
                if n > 0 {
                    self.push_op(enc(Op::Tick, 0, 0, n));
                }
            }
            IrOp::Poll { exit } => {
                let cold_idx = self.add_cold_exit(Why::Deadline, exit);
                let stub = self.add_cold_stub(cold_idx);
                let op = if !self.setup.setup.layout.counts {
                    Op::PollUncounted
                } else if self.setup.setup.layout.stop.is_some() {
                    Op::PollTick
                } else {
                    Op::PollTickNostop
                };
                let at = self.code.len();
                self.push_op(enc(op, 0, 0, 0));
                self.fixups.push(Fixup::Imm32(at, Target::ColdStub(stub)));
            }
            IrOp::Sync { exit } => {
                self.emit_sync(exit);
            }
            IrOp::Call { helper, args, n, exit } => {
                let cold_idx = self.add_cold_exit(Why::Call, exit);
                let mut arg_loc_kind = [LOC_NONE; 4];
                let mut arg_slot = [0u16; 4];
                for i in 0..n as usize {
                    let av = self.f.args[args as usize + i];
                    let (k, sl) = self.cold_loc(av);
                    arg_loc_kind[i] = k;
                    arg_slot[i] = sl;
                }
                let (dst_ty, dst_loc_kind, dst_slot) = match inst.ty {
                    Some(ty) if self.scratch.locs[v.0 as usize] != VLoc::Dead => {
                        (Self::ty_code(ty), LOC_VREG, u16::from(self.vreg_dst(v)))
                    }
                    _ => (4, LOC_NONE, 0),
                };
                let c = &mut self.cold[cold_idx];
                c.helper_id = helper.0;
                c.helper_n = n;
                c.arg_loc_kind = arg_loc_kind;
                c.arg_slot = arg_slot;
                c.dst_ty = dst_ty;
                c.dst_loc_kind = dst_loc_kind;
                c.dst_slot = dst_slot;
                self.push_op(enc(Op::Call, 0, 0, 0));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
                self.live_acc_i = if dst_loc_kind != LOC_NONE { Some(v) } else { None };
                self.live_acc_f = None;
            }
            IrOp::Compute { helper, args, n } => {
                let idx = self.cold.len();
                self.exits.push(Exit { why: Why::Call, pc: None, next: None, cycles: 0 });
                let mut arg_loc_kind = [LOC_NONE; 4];
                let mut arg_slot = [0u16; 4];
                for i in 0..n as usize {
                    let av = self.f.args[args as usize + i];
                    let (k, sl) = self.cold_loc(av);
                    arg_loc_kind[i] = k;
                    arg_slot[i] = sl;
                }
                let dst = self.vreg_dst(v);
                self.cold.push(CColdExit {
                    helper_id: helper.0,
                    helper_n: n,
                    arg_loc_kind,
                    arg_slot,
                    dst_ty: Self::ty_code(inst.ty.unwrap()),
                    dst_loc_kind: LOC_VREG,
                    dst_slot: u16::from(dst),
                    ..Default::default()
                });
                self.push_op(enc(Op::Compute, 0, 0, 0));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, idx));
                self.live_acc_i = Some(v);
            }
            IrOp::VBin(op, lane, a, b) => {
                let dst = self.vec_dst(v);
                let sa = self.ensure_vec(a, SCRATCH_V0);
                let sb = match self.scratch.locs[b.0 as usize] {
                    VLoc::Vec(s) => s,
                    VLoc::VecConst(_) => {
                        // Use dst as temp if sa != dst, otherwise copy sa first!
                        // Wait: we only have one SCRATCH_V0, so if `a` was ALSO a VecConst we'd collide.
                        // Handled cleanly: if sa == SCRATCH_V0, put sb in dst (if dst != sa).
                        let tmp = if sa == SCRATCH_V0 { dst } else { SCRATCH_V0 };
                        self.ensure_vec(b, tmp)
                    }
                    _ => unreachable!(),
                };
                self.push_op(enc_abcd(Op::VecVbin, dst, sa, sb, vbin_code(op), lane as u16));
            }
            IrOp::VUn(op, lane, a) => {
                let dst = self.vec_dst(v);
                let sa = self.ensure_vec(a, SCRATCH_V0);
                self.push_op(enc_abcd(Op::VecVun, dst, sa, vun_code(op), lane as u8, 0));
            }
            IrOp::VShift(op, lane, a, amount) => {
                let dst = self.vec_dst(v);
                let sa = self.ensure_vec(a, SCRATCH_V0);
                let cl = (vshift_code(op)) | ((lane as u8) << 2);
                self.push_op(enc_abcd(Op::VecShift, dst, sa, cl, amount, 0));
            }
            IrOp::VFma { lane, sub, a, b, c } => {
                let dst = self.vec_dst(v);
                // Vector operands in VFMA: if any are constants, materialize into non-colliding slots.
                let sa = self.ensure_vec(a, SCRATCH_V0);
                let sb = if matches!(self.scratch.locs[b.0 as usize], VLoc::VecConst(_)) {
                    let tmp = if sa == SCRATCH_V0 { dst } else { SCRATCH_V0 };
                    self.ensure_vec(b, tmp)
                } else {
                    self.ensure_vec(b, SCRATCH_V0)
                };
                let sc = self.ensure_vec(c, SCRATCH_V0);
                // Note: if more than 1 operand is VecConst, materialize safely (extremely rare):
                // In practice at most 1 operand is VecConst; if 2 collide on SCRATCH_V0, `ensure_vec` above handles 2.
                let hi = (lane as u16) | (u16::from(sub) << 2);
                self.push_op(enc_abcd(Op::VecVfma, dst, sa, sb, sc, hi));
            }
            IrOp::Splat(lane, a) => {
                let dst = self.vec_dst(v);
                let sa = self.ensure_vreg(a, SCRATCH_S0);
                self.push_op(enc_abcd(Op::VecSplat, dst, sa, lane as u8, 0, 0));
            }
            IrOp::Extract(lane, idx, a) => {
                let dst = self.vreg_dst(v);
                let sa = self.ensure_vec(a, SCRATCH_V0);
                self.push_op(enc_abcd(Op::VecExtract, dst, sa, lane as u8, idx, 0));
                self.live_acc_i = Some(v);
            }
            IrOp::Insert(lane, idx, a, val) => {
                let dst = self.vec_dst(v);
                let sa = self.ensure_vec(a, SCRATCH_V0);
                let sv = self.ensure_vreg(val, SCRATCH_S0);
                let ci = (lane as u8) | (idx << 2);
                self.push_op(enc_abcd(Op::VecInsert, dst, sa, ci, sv, 0));
            }
            IrOp::Shuffle(pat_idx, a, b) => {
                let dst = self.vec_dst(v);
                let sa = self.ensure_vec(a, SCRATCH_V0);
                let sb = if matches!(self.scratch.locs[b.0 as usize], VLoc::VecConst(_)) && sa == SCRATCH_V0 {
                    self.ensure_vec(b, dst)
                } else {
                    self.ensure_vec(b, SCRATCH_V0)
                };
                let off = self.intern_vec_const(pat_idx);
                self.push_op(enc_abcd(Op::VecShuffle, dst, sa, sb, 0, 0));
                let p = self.code.len();
                self.code.push(0);
                self.vec_const_patches.push((p, off));
            }
            IrOp::Lookup(a, b) => {
                let dst = self.vec_dst(v);
                let sa = self.ensure_vec(a, SCRATCH_V0);
                let sb = if matches!(self.scratch.locs[b.0 as usize], VLoc::VecConst(_)) && sa == SCRATCH_V0 {
                    self.ensure_vec(b, dst)
                } else {
                    self.ensure_vec(b, SCRATCH_V0)
                };
                self.push_op(enc_abcd(Op::VecLookup, dst, sa, sb, 0, 0));
            }
        }
    }

    fn emit_get(&mut self, v: Value, r: Reg, to_acc_i: bool, to_acc_f: bool) {
        match self.scratch.locs[v.0 as usize] {
            VLoc::Pin0 | VLoc::Pin1 => {
                // Zero instructions! Consumers read pin0/pin1 directly from CPU register!
            }
            VLoc::VReg(dst) => {
                if let Some(s) = self.setup.reg_shadow[r.0 as usize] {
                    if dst == s {
                        // Zero instructions! Consumers read shadowed guest register directly in vregs[s]!
                        return;
                    }
                    self.push_op(enc(Op::MovVToV, dst, s, 0));
                    return;
                }
                let pin = self.setup.tuning.pinned;
                if pin[0] == Some(r) {
                    if to_acc_i {
                        self.push_op(enc(Op::MovP0ToA, 0, 0, 0));
                        self.live_acc_i = Some(v);
                    } else {
                        self.push_op(enc(Op::MovP0ToV, dst, 0, 0));
                    }
                    return;
                }
                if pin[1] == Some(r) {
                    if to_acc_i {
                        self.push_op(enc(Op::MovP1ToA, 0, 0, 0));
                        self.live_acc_i = Some(v);
                    } else {
                        self.push_op(enc(Op::MovP1ToV, dst, 0, 0));
                    }
                    return;
                }
                let d = &self.setup.setup.guest.regs[r.0 as usize];
                if to_acc_f && matches!(d.ty, Type::I32 | Type::I64) {
                    let op = if d.ty == Type::I64 { Op::Get64ToF } else { Op::Get32ToF };
                    self.push_op(enc(op, 0, 0, d.offset));
                    self.live_acc_f = Some(v);
                    return;
                }
                if to_acc_i {
                    let op = match d.ty {
                        Type::I1 => Op::Get1ToA,
                        Type::I32 => Op::Get32ToA,
                        Type::I64 => Op::Get64ToA,
                        Type::V128 => unreachable!(),
                    };
                    self.push_op(enc(op, 0, 0, d.offset));
                    self.live_acc_i = Some(v);
                    return;
                }
                let op = match d.ty {
                    Type::I1 => Op::Get1ToV,
                    Type::I32 => Op::Get32ToV,
                    Type::I64 => Op::Get64ToV,
                    Type::V128 => unreachable!(),
                };
                self.push_op(enc(op, dst, 0, d.offset));
                self.live_acc_i = Some(v);
            }
            VLoc::Vec(dst) => {
                let d = &self.setup.setup.guest.regs[r.0 as usize];
                self.push_op(enc(Op::Get128, dst, 0, d.offset));
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn emit_sync(&mut self, exit: Snap) {
        self.emit_sync_deferred(exit, false, false, false, false);
    }

    /// Emits sync register writes. Can optionally defer one trailing `Pin` update, `Put32_2`, `Put32Imm`,
    /// `Mov1`/`Mov2`, or `Const32` so the caller can fuse it into `Jmp`, `LinkDirect`, or `LinkDirectTbl`.
    pub(super) fn emit_sync_deferred(
        &mut self,
        exit: Snap,
        defer_pin: bool,
        defer_put32_2: bool,
        defer_link_tail: bool,
        defer_jmp_mov: bool,
    ) -> DeferredSync {
        let map = self.f.snap(exit).1;
        if map.is_empty() {
            return DeferredSync::None;
        }
        let pin = self.setup.tuning.pinned;
        let guest = &self.setup.setup.guest;

        let mut shadow_reg_moves: Vec<(u8, u8)> = Vec::new();
        let mut shadow_pin_writes: Vec<(u8, u8)> = Vec::new(); // (dst_slot, pin_idx 0|1)
        let mut shadow_const32: Vec<(u8, u32)> = Vec::new();
        let mut shadow_const64: Vec<(u8, u64)> = Vec::new();
        let mut put32_buf: Vec<(u8, u16)> = Vec::new();
        let mut put32_imm_buf: Vec<(u16, u32)> = Vec::new();
        let mut put64_buf: Vec<(u8, u16)> = Vec::new();
        let mut pin_updates: [Option<(Type, VLoc)>; 2] = [None; 2];

        for &(r, v) in map {
            let d = &guest.regs[r.0 as usize];
            let loc = self.scratch.locs[v.0 as usize];
            if pin[0] == Some(r) {
                if loc != VLoc::Pin0 {
                    pin_updates[0] = Some((d.ty, loc));
                }
                continue;
            }
            if pin[1] == Some(r) {
                if loc != VLoc::Pin1 {
                    pin_updates[1] = Some((d.ty, loc));
                }
                continue;
            }
            if let Some(s) = self.setup.reg_shadow[r.0 as usize] {
                match loc {
                    VLoc::VReg(src) => {
                        if src != s {
                            shadow_reg_moves.push((s, src));
                        }
                    }
                    VLoc::Pin0 => shadow_pin_writes.push((s, 0)),
                    VLoc::Pin1 => shadow_pin_writes.push((s, 1)),
                    VLoc::Const(c) => {
                        let val = match d.ty {
                            Type::I1 => c & 1,
                            Type::I32 => u64::from(c as u32),
                            _ => c,
                        };
                        if val <= u32::MAX as u64 {
                            shadow_const32.push((s, val as u32));
                        } else {
                            shadow_const64.push((s, val));
                        }
                    }
                    _ => unreachable!("unexpected shadowed sync {d:?} <- {loc:?}"),
                }
                continue;
            }

            match (d.ty, loc) {
                (Type::I32, VLoc::VReg(s)) if d.offset <= u16::MAX as u32 => {
                    put32_buf.push((s, d.offset as u16));
                    if put32_buf.len() == 4 {
                        self.push_op(enc_abcd(
                            Op::Put32_4,
                            put32_buf[0].0,
                            put32_buf[1].0,
                            put32_buf[2].0,
                            put32_buf[3].0,
                            0,
                        ));
                        let offs = u64::from(put32_buf[0].1)
                            | (u64::from(put32_buf[1].1) << 16)
                            | (u64::from(put32_buf[2].1) << 32)
                            | (u64::from(put32_buf[3].1) << 48);
                        self.code.push(offs);
                        put32_buf.clear();
                    }
                }
                (Type::I64, VLoc::VReg(s)) if d.offset <= u16::MAX as u32 => {
                    put64_buf.push((s, d.offset as u16));
                    if put64_buf.len() == 8 {
                        self.push_op(enc_abcd(
                            Op::Put64_8,
                            put64_buf[0].0,
                            put64_buf[1].0,
                            put64_buf[2].0,
                            put64_buf[3].0,
                            0,
                        ));
                        let vs = u64::from(put64_buf[4].0)
                            | (u64::from(put64_buf[5].0) << 8)
                            | (u64::from(put64_buf[6].0) << 16)
                            | (u64::from(put64_buf[7].0) << 24);
                        let o0 = u64::from(put64_buf[0].1)
                            | (u64::from(put64_buf[1].1) << 16)
                            | (u64::from(put64_buf[2].1) << 32)
                            | (u64::from(put64_buf[3].1) << 48);
                        let o1 = u64::from(put64_buf[4].1)
                            | (u64::from(put64_buf[5].1) << 16)
                            | (u64::from(put64_buf[6].1) << 32)
                            | (u64::from(put64_buf[7].1) << 48);
                        self.code.push(vs);
                        self.code.push(o0);
                        self.code.push(o1);
                        put64_buf.clear();
                    }
                }
                (Type::I1, VLoc::VReg(s)) => {
                    self.push_op(enc(Op::Put1V, s, 0, d.offset));
                }
                (Type::I32, VLoc::VReg(s)) => {
                    self.push_op(enc(Op::Put32V, s, 0, d.offset));
                }
                (Type::I64, VLoc::VReg(s)) => {
                    self.push_op(enc(Op::Put64V, s, 0, d.offset));
                }
                (Type::I1, VLoc::Const(c)) => {
                    self.push_op(enc(Op::Const32ToA, 0, 0, (c & 1) as u32));
                    self.push_op(enc(Op::Put1A, 0, 0, d.offset));
                    self.live_acc_i = None;
                }
                (Type::I32, VLoc::Const(c)) if d.offset <= u16::MAX as u32 => {
                    put32_imm_buf.push((d.offset as u16, c as u32));
                    if put32_imm_buf.len() == 2 {
                        self.push_op(enc_lohi(Op::Put32Imm2, 0, 0, put32_imm_buf[0].0, put32_imm_buf[1].0));
                        self.code.push(u64::from(put32_imm_buf[0].1) | (u64::from(put32_imm_buf[1].1) << 32));
                        put32_imm_buf.clear();
                    }
                }
                (Type::I32, VLoc::Const(c)) => {
                    self.push_op(enc(Op::Put32Imm, 0, 0, d.offset));
                    self.code.push(c as u32 as u64);
                }
                (Type::I64, VLoc::Const(c)) => {
                    self.push_op(enc(Op::Put64Imm, 0, 0, d.offset));
                    self.code.push(c);
                }
                (Type::I32, VLoc::Pin0) => {
                    self.push_op(enc(Op::Put32P0, 0, 0, d.offset));
                }
                (Type::I32, VLoc::Pin1) => {
                    self.push_op(enc(Op::Put32P1, 0, 0, d.offset));
                }
                (ty, VLoc::Pin0) => {
                    self.push_op(enc(Op::MovP0ToA, 0, 0, 0));
                    let op = match ty {
                        Type::I1 => Op::Put1A,
                        _ => Op::Put64A,
                    };
                    self.push_op(enc(op, 0, 0, d.offset));
                    self.live_acc_i = None;
                }
                (ty, VLoc::Pin1) => {
                    self.push_op(enc(Op::MovP1ToA, 0, 0, 0));
                    let op = match ty {
                        Type::I1 => Op::Put1A,
                        _ => Op::Put64A,
                    };
                    self.push_op(enc(op, 0, 0, d.offset));
                    self.live_acc_i = None;
                }
                (Type::V128, VLoc::Vec(s)) => {
                    self.push_op(enc(Op::Put128, s, 0, d.offset));
                }
                (Type::V128, VLoc::VecConst(_)) => {
                    let sv = self.ensure_vec(v, SCRATCH_V0);
                    self.push_op(enc(Op::Put128, sv, 0, d.offset));
                }
                _ => unreachable!("unexpected sync entry {d:?} <- {loc:?}"),
            }
        }

        // If any pin update reads a shadowed vreg slot that is about to be overwritten, stash it in SCRATCH_S1/S2!
        let scratch_pins = [SCRATCH_S1, SCRATCH_S2];
        for i in 0..2 {
            if let Some((ty, VLoc::VReg(src))) = pin_updates[i] {
                let clobbered = shadow_reg_moves.iter().any(|&(d, _)| d == src)
                    || shadow_pin_writes.iter().any(|&(d, _)| d == src)
                    || shadow_const32.iter().any(|&(d, _)| d == src)
                    || shadow_const64.iter().any(|&(d, _)| d == src);
                if clobbered {
                    self.push_op(enc(Op::MovVToV, scratch_pins[i], src, 0));
                    pin_updates[i] = Some((ty, VLoc::VReg(scratch_pins[i])));
                }
            }
        }

        let no_pins = pin_updates[0].is_none() && pin_updates[1].is_none();
        let mut deferred = DeferredSync::None;

        // Flush leftover non-shadowed put64_buf / put32_buf / put32_imm_buf.
        let mut p6 = 0;
        if put64_buf.len() >= 4 {
            self.push_op(enc_abcd(Op::Put64_4, put64_buf[0].0, put64_buf[1].0, put64_buf[2].0, put64_buf[3].0, 0));
            let offs = u64::from(put64_buf[0].1)
                | (u64::from(put64_buf[1].1) << 16)
                | (u64::from(put64_buf[2].1) << 32)
                | (u64::from(put64_buf[3].1) << 48);
            self.code.push(offs);
            p6 = 4;
        }
        let rem64 = put64_buf.len() - p6;
        if rem64 == 3 {
            self.push_op(enc_abcd(
                Op::Put64_3,
                put64_buf[p6].0,
                put64_buf[p6 + 1].0,
                put64_buf[p6 + 2].0,
                0,
                put64_buf[p6].1,
            ));
            self.code.push(u64::from(put64_buf[p6 + 1].1) | (u64::from(put64_buf[p6 + 2].1) << 16));
            p6 += 3;
        } else if rem64 == 2 {
            self.push_op(enc_lohi(
                Op::Put64_2,
                put64_buf[p6].0,
                put64_buf[p6 + 1].0,
                put64_buf[p6].1,
                put64_buf[p6 + 1].1,
            ));
            p6 += 2;
        }
        let mut leftover64 = if p6 < put64_buf.len() { Some(put64_buf[p6]) } else { None };
        let mut leftover_imm = put32_imm_buf.pop();

        let no_shadow_writes = shadow_reg_moves.is_empty()
            && shadow_pin_writes.is_empty()
            && shadow_const32.is_empty()
            && shadow_const64.is_empty();

        if put32_buf.len() == 3 {
            self.push_op(enc_abcd(Op::Put32_3, put32_buf[0].0, put32_buf[1].0, put32_buf[2].0, 0, put32_buf[0].1));
            self.code.push(u64::from(put32_buf[1].1) | (u64::from(put32_buf[2].1) << 16));
        } else if put32_buf.len() == 2 {
            if defer_put32_2 && no_pins && no_shadow_writes && leftover64.is_none() && leftover_imm.is_none() {
                deferred = DeferredSync::Put32_2(put32_buf[0].0, put32_buf[0].1, put32_buf[1].0, put32_buf[1].1);
            } else {
                self.push_op(enc_lohi(Op::Put32_2, put32_buf[0].0, put32_buf[1].0, put32_buf[0].1, put32_buf[1].1));
            }
        } else if put32_buf.len() == 1 {
            let (s32, o32) = put32_buf[0];
            if let Some((o_imm, imm)) = leftover_imm.take() {
                self.push_op(enc_lohi(Op::Put32ImmAndV, s32, 0, o32, o_imm));
                self.code.push(u64::from(imm));
            } else if let Some((s64, o64)) = leftover64.take() {
                self.push_op(enc_lohi(Op::Put32And64V, s32, s64, o32, o64));
            } else {
                self.push_op(enc(Op::Put32V, s32, 0, u32::from(o32)));
            }
        }

        if let Some((s64, o64)) = leftover64 {
            self.push_op(enc(Op::Put64V, s64, 0, u32::from(o64)));
        }
        if let Some((o_imm, imm)) = leftover_imm {
            if defer_link_tail && no_pins && no_shadow_writes && matches!(deferred, DeferredSync::None) {
                deferred = DeferredSync::Put32Imm(u32::from(o_imm), imm);
            } else {
                self.push_op(enc(Op::Put32Imm, 0, 0, u32::from(o_imm)));
                self.code.push(u64::from(imm));
            }
        }

        // Sequentialize parallel shadowed-register moves safely (breaking cycles via SCRATCH_S0).
        let mut emitted_moves: Vec<(u8, u8)> = Vec::new();
        while !shadow_reg_moves.is_empty() {
            if let Some(pos) =
                shadow_reg_moves.iter().position(|&(d, _)| !shadow_reg_moves.iter().any(|&(_, s)| s == d))
            {
                emitted_moves.push(shadow_reg_moves.swap_remove(pos));
            } else {
                let (_, s) = shadow_reg_moves[0];
                emitted_moves.push((SCRATCH_S0, s));
                for m in &mut shadow_reg_moves {
                    if m.1 == s {
                        m.1 = SCRATCH_S0;
                    }
                }
            }
        }
        let no_after_moves = no_pins
            && shadow_pin_writes.is_empty()
            && shadow_const32.is_empty()
            && shadow_const64.is_empty()
            && matches!(deferred, DeferredSync::None);
        let mut mi = 0;
        let mov_end = if no_after_moves && !emitted_moves.is_empty() {
            if defer_jmp_mov {
                emitted_moves.len().saturating_sub(if emitted_moves.len() % 4 == 2 || emitted_moves.len() == 2 {
                    2
                } else {
                    1
                })
            } else if defer_link_tail {
                emitted_moves.len() - 1
            } else {
                emitted_moves.len()
            }
        } else {
            emitted_moves.len()
        };
        while mi + 4 <= mov_end {
            let (d0, s0) = emitted_moves[mi];
            let (d1, s1) = emitted_moves[mi + 1];
            let (d2, s2) = emitted_moves[mi + 2];
            let (d3, s3) = emitted_moves[mi + 3];
            let hi = u16::from(d2) | (u16::from(s2) << 8);
            self.push_op(enc_abcd(Op::Mov4Vv, d0, s0, d1, s1, hi));
            self.code.push(u64::from(d3) | (u64::from(s3) << 8));
            mi += 4;
        }
        if mov_end - mi == 3 {
            let (d0, s0) = emitted_moves[mi];
            let (d1, s1) = emitted_moves[mi + 1];
            let (d2, s2) = emitted_moves[mi + 2];
            let hi = u16::from(d2) | (u16::from(s2) << 8);
            self.push_op(enc_abcd(Op::Mov3Vv, d0, s0, d1, s1, hi));
            mi += 3;
        } else if mov_end - mi == 2 {
            let (d0, s0) = emitted_moves[mi];
            let (d1, s1) = emitted_moves[mi + 1];
            self.push_op(enc_abcd(Op::Mov2Vv, d0, s0, d1, s1, 0));
            mi += 2;
        } else if mov_end - mi == 1 {
            let (d0, s0) = emitted_moves[mi];
            self.push_op(enc(Op::MovVToV, d0, s0, 0));
            mi += 1;
        }
        if mi < emitted_moves.len() {
            if emitted_moves.len() - mi == 2 {
                let (d0, s0) = emitted_moves[mi];
                let (d1, s1) = emitted_moves[mi + 1];
                deferred = DeferredSync::Mov2(d0, s0, d1, s1);
            } else {
                let (d0, s0) = emitted_moves[mi];
                deferred = DeferredSync::Mov1(d0, s0);
            }
        }

        // Write pin0/pin1 into shadowed regs BEFORE updating pin0/pin1!
        for (dst, pidx) in shadow_pin_writes {
            self.push_op(enc(if pidx == 0 { Op::MovP0ToV } else { Op::MovP1ToV }, dst, 0, 0));
        }

        // Write 64-bit constants to shadowed regs.
        for (dst, val) in shadow_const64 {
            self.push_op(enc(Op::Const64ToV, dst, 0, 0));
            self.code.push(val);
        }

        // Batch 32-bit constants to shadowed regs (Const32ToV2, or defer trailing one into LinkDirect!).
        let can_defer_c32 = defer_link_tail && no_pins && matches!(deferred, DeferredSync::None);
        let c32_tail = if can_defer_c32 && shadow_const32.len() % 2 == 1 { shadow_const32.pop() } else { None };
        let mut ci = 0;
        while ci + 2 <= shadow_const32.len() {
            let (d0, v0) = shadow_const32[ci];
            let (d1, v1) = shadow_const32[ci + 1];
            self.push_op(enc(Op::Const32ToV2, d0, d1, 0));
            self.code.push(u64::from(v0) | (u64::from(v1) << 32));
            ci += 2;
        }
        if ci < shadow_const32.len() {
            let (d0, v0) = shadow_const32[ci];
            self.push_op(enc(Op::Const32ToV, d0, 0, v0));
        }
        if let Some((d0, v0)) = c32_tail {
            deferred = DeferredSync::Const32(d0, v0);
        }
        if !no_shadow_writes {
            self.live_acc_i = None;
        }

        // Apply pinned register updates (handling simultaneous pin0 <-> pin1 swap safely!).
        let swap = matches!(pin_updates, [Some((_, VLoc::Pin1)), Some((_, VLoc::Pin0))]);
        if swap {
            self.push_op(enc(Op::MovP0ToA, 0, 0, 0));
            self.push_op(enc(Op::MovP1ToV, SCRATCH_S0, 0, 0));
            self.push_op(enc(Op::MovVToP0, 0, SCRATCH_S0, 0));
            self.push_op(enc(Op::MovAToP1, 0, 0, 0));
            self.live_acc_i = None;
            return DeferredSync::None;
        }
        if let [Some((_, VLoc::VReg(s0))), Some((_, VLoc::VReg(s1)))] = pin_updates {
            self.push_op(enc(Op::MovVToP0P1, s0, s1, 0));
            return DeferredSync::None;
        }
        if defer_pin {
            match pin_updates {
                [Some((_, VLoc::VReg(s))), None] => return DeferredSync::Pin(0, s),
                [None, Some((_, VLoc::VReg(s)))] => return DeferredSync::Pin(1, s),
                _ => {}
            }
        }
        // Order so if pin1 reads pin0, pin1 is updated first (and vice versa).
        let order = if matches!(pin_updates[1], Some((_, VLoc::Pin0))) { [1usize, 0] } else { [0usize, 1] };
        for idx in order {
            let Some((ty, loc)) = pin_updates[idx] else { continue };
            match loc {
                VLoc::VReg(s) => {
                    self.push_op(enc(if idx == 0 { Op::MovVToP0 } else { Op::MovVToP1 }, 0, s, 0));
                }
                VLoc::Const(c) => {
                    let val = if ty == Type::I32 { u64::from(c as u32) } else { c };
                    if val <= u32::MAX as u64 {
                        self.push_op(enc(if idx == 0 { Op::Const32ToP0 } else { Op::Const32ToP1 }, 0, 0, val as u32));
                    } else {
                        self.push_op(enc(Op::Const64ToA, 0, 0, 0));
                        self.code.push(val);
                        self.push_op(enc(if idx == 0 { Op::MovAToP0 } else { Op::MovAToP1 }, 0, 0, 0));
                    }
                    self.live_acc_i = None;
                }
                VLoc::Pin0 => {
                    self.push_op(enc(Op::MovP0ToA, 0, 0, 0));
                    self.push_op(enc(if idx == 0 { Op::MovAToP0 } else { Op::MovAToP1 }, 0, 0, 0));
                    self.live_acc_i = None;
                }
                VLoc::Pin1 => {
                    self.push_op(enc(Op::MovP1ToA, 0, 0, 0));
                    self.push_op(enc(if idx == 0 { Op::MovAToP0 } else { Op::MovAToP1 }, 0, 0, 0));
                    self.live_acc_i = None;
                }
                _ => unreachable!(),
            }
        }
        deferred
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_bin(&mut self, v: Value, ty: Type, op: Bin, a: Value, b: Value, to_acc_i: bool, to_acc_f: bool) {
        if ty == Type::V128 {
            let dst = self.vec_dst(v);
            let sa = self.ensure_vec(a, SCRATCH_V0);
            let sb = if matches!(self.scratch.locs[b.0 as usize], VLoc::VecConst(_)) && sa == SCRATCH_V0 {
                self.ensure_vec(b, dst)
            } else {
                self.ensure_vec(b, SCRATCH_V0)
            };
            let code = match op {
                Bin::And => 0,
                Bin::Or => 1,
                Bin::Xor => 2,
                _ => unreachable!("unsupported vector binop {op:?}"),
            };
            self.push_op(enc_abcd(Op::VecBitwise, dst, sa, sb, code, 0));
            return;
        }

        // Floating-point scalar ops.
        if matches!(op, Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv) {
            let dst = self.vreg_dst(v);
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let sb = self.ensure_vreg(b, SCRATCH_S1);
            if self.setup.setup.guest.nan == NanRule::Signaling {
                let code = match op {
                    Bin::FAdd => 0,
                    Bin::FSub => 1,
                    Bin::FMul => 2,
                    Bin::FDiv => 3,
                    _ => unreachable!(),
                };
                let iop = if ty == Type::I64 { Op::FpSigBin64 } else { Op::FpSigBin32 };
                self.push_op(enc_abcd(iop, dst, sa, sb, code, 0));
            } else {
                let iop = match (ty, op, to_acc_f) {
                    (Type::I32, Bin::FAdd, true) => Op::Fadd32VvF,
                    (Type::I32, Bin::FSub, true) => Op::Fsub32VvF,
                    (Type::I32, Bin::FMul, true) => Op::Fmul32VvF,
                    (Type::I32, Bin::FDiv, true) => Op::Fdiv32VvF,
                    (Type::I64, Bin::FAdd, true) => Op::Fadd64VvF,
                    (Type::I64, Bin::FSub, true) => Op::Fsub64VvF,
                    (Type::I64, Bin::FMul, true) => Op::Fmul64VvF,
                    (Type::I64, Bin::FDiv, true) => Op::Fdiv64VvF,
                    (Type::I32, Bin::FAdd, false) => Op::Fadd32VvV,
                    (Type::I32, Bin::FSub, false) => Op::Fsub32VvV,
                    (Type::I32, Bin::FMul, false) => Op::Fmul32VvV,
                    (Type::I32, Bin::FDiv, false) => Op::Fdiv32VvV,
                    (Type::I64, Bin::FAdd, false) => Op::Fadd64VvV,
                    (Type::I64, Bin::FSub, false) => Op::Fsub64VvV,
                    (Type::I64, Bin::FMul, false) => Op::Fmul64VvV,
                    (Type::I64, Bin::FDiv, false) => Op::Fdiv64VvV,
                    _ => unreachable!(),
                };
                self.push_op(enc_abcd(iop, dst, sa, sb, 0, 0));
            }
            self.live_acc_f = Some(v);
            return;
        }

        let dst = self.vreg_dst(v);
        let wide = ty == Type::I64;

        // Fast immediate & pinned-register specializations for 32-bit ops!
        if !wide {
            let ca = self.const_val(a);
            let cb = self.const_val(b);
            let la = self.scratch.locs[a.0 as usize];
            let lb = self.scratch.locs[b.0 as usize];

            // Commutative ops: put constant on the right.
            let commutative = matches!(op, Bin::Add | Bin::Mul | Bin::And | Bin::Or | Bin::Xor);
            let (lhs, rhs_const) = if cb.is_some() {
                (a, cb)
            } else if commutative && ca.is_some() {
                (b, ca)
            } else {
                (a, None)
            };

            if let Some(imm) = rhs_const {
                let imm32 = imm as u32;
                let ll = self.scratch.locs[lhs.0 as usize];
                if op == Bin::Add {
                    if ll == VLoc::Pin0 {
                        let iop = if to_acc_i { Op::Add32P0iA } else { Op::Add32P0iV };
                        self.push_op(enc(iop, dst, 0, imm32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if ll == VLoc::Pin1 {
                        let iop = if to_acc_i { Op::Add32P1iA } else { Op::Add32P1iV };
                        self.push_op(enc(iop, dst, 0, imm32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if self.live_acc_i == Some(lhs) {
                        let iop = if to_acc_i { Op::Add32AiA } else { Op::Add32AiV };
                        self.push_op(enc(iop, dst, 0, imm32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                }
                if op == Bin::And && self.live_acc_i == Some(lhs) {
                    let iop = if to_acc_i { Op::And32AiA } else { Op::And32AiV };
                    self.push_op(enc(iop, dst, 0, imm32));
                    self.live_acc_i = Some(v);
                    return;
                }
                if op == Bin::Or && self.live_acc_i == Some(lhs) {
                    let iop = if to_acc_i { Op::Or32AiA } else { Op::Or32AiV };
                    self.push_op(enc(iop, dst, 0, imm32));
                    self.live_acc_i = Some(v);
                    return;
                }
                let imm_op = match (op, to_acc_i) {
                    (Bin::Add, true) => Some(Op::Add32ViA),
                    (Bin::Sub, true) => Some(Op::Sub32ViA),
                    (Bin::And, true) => Some(Op::And32ViA),
                    (Bin::Or, true) => Some(Op::Or32ViA),
                    (Bin::Xor, true) => Some(Op::Xor32ViA),
                    (Bin::Shl, true) => Some(Op::Shl32ViA),
                    (Bin::ShrS, true) => Some(Op::Shrs32ViA),
                    (Bin::ShrU, true) => Some(Op::Shru32ViA),
                    (Bin::Rotr, true) => Some(Op::Rotr32ViA),
                    (Bin::Add, false) => Some(Op::Add32ViV),
                    (Bin::Sub, false) => Some(Op::Sub32ViV),
                    (Bin::Mul, _) => Some(Op::Mul32ViV),
                    (Bin::And, false) => Some(Op::And32ViV),
                    (Bin::Or, false) => Some(Op::Or32ViV),
                    (Bin::Xor, false) => Some(Op::Xor32ViV),
                    (Bin::Shl, false) => Some(Op::Shl32ViV),
                    (Bin::ShrS, false) => Some(Op::Shrs32ViV),
                    (Bin::ShrU, false) => Some(Op::Shru32ViV),
                    (Bin::Rotr, false) => Some(Op::Rotr32ViV),
                    _ => None,
                };
                if let Some(iop) = imm_op {
                    let sl = self.ensure_vreg(lhs, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sl, imm32));
                    self.live_acc_i = Some(v);
                    return;
                }
            }

            // Use acc_i directly for Add32(acc, v)!
            if op == Bin::Add {
                let iop = if to_acc_i { Op::Add32AvA } else { Op::Add32AvV };
                if self.live_acc_i == Some(a) && matches!(lb, VLoc::VReg(_)) {
                    self.push_op(enc(iop, dst, self.vreg_dst(b), 0));
                    self.live_acc_i = Some(v);
                    return;
                }
                if self.live_acc_i == Some(b) && matches!(la, VLoc::VReg(_)) {
                    self.push_op(enc(iop, dst, self.vreg_dst(a), 0));
                    self.live_acc_i = Some(v);
                    return;
                }
            }
        } else {
            // 64-bit sign-extended imm32 specializations.
            let cb = self.const_val(b);
            let ca = self.const_val(a);
            let commutative = matches!(op, Bin::Add | Bin::And | Bin::Or | Bin::Xor);
            let (lhs, rhs_const) = if cb.is_some() {
                (a, cb)
            } else if commutative && ca.is_some() {
                (b, ca)
            } else {
                (a, None)
            };
            if let Some(imm) = rhs_const {
                if matches!(op, Bin::Shl | Bin::ShrS | Bin::ShrU | Bin::Rotr) {
                    let iop = match op {
                        Bin::Shl => Op::Shl64ViV,
                        Bin::ShrS => Op::Shrs64ViV,
                        Bin::ShrU => Op::Shru64ViV,
                        Bin::Rotr => Op::Rotr64ViV,
                        _ => unreachable!(),
                    };
                    let sl = self.ensure_vreg(lhs, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sl, (imm & 63) as u32));
                    self.live_acc_i = Some(v);
                    return;
                }
                if i32::try_from(imm as i64).is_ok() {
                    let iop = match op {
                        Bin::Add => Some(Op::Add64ViV),
                        Bin::Sub => Some(Op::Sub64ViV),
                        Bin::And => Some(Op::And64ViV),
                        Bin::Or => Some(Op::Or64ViV),
                        Bin::Xor => Some(Op::Xor64ViV),
                        _ => None,
                    };
                    if let Some(iop) = iop {
                        let sl = self.ensure_vreg(lhs, SCRATCH_S0);
                        self.push_op(enc(iop, dst, sl, imm as i32 as u32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                }
            }
        }

        let sa = self.ensure_vreg(a, SCRATCH_S0);
        let sb = self.ensure_vreg(b, SCRATCH_S1);
        let iop = match (wide, op, to_acc_i) {
            (false, Bin::Add, true) => Op::Add32VvA,
            (false, Bin::Sub, true) => Op::Sub32VvA,
            (false, Bin::Mul, true) => Op::Mul32VvA,
            (false, Bin::And, true) => Op::And32VvA,
            (false, Bin::Or, true) => Op::Or32VvA,
            (false, Bin::Xor, true) => Op::Xor32VvA,
            (false, Bin::Shl, true) => Op::Shl32VvA,
            (true, Bin::Add, true) => Op::Add64VvA,
            (true, Bin::Sub, true) => Op::Sub64VvA,
            (false, Bin::Add, false) => Op::Add32VvV,
            (false, Bin::Sub, false) => Op::Sub32VvV,
            (false, Bin::Mul, false) => Op::Mul32VvV,
            (false, Bin::MulHiS, _) => Op::Mulhis32VvV,
            (false, Bin::MulHiU, _) => Op::Mulhiu32VvV,
            (false, Bin::DivS, _) => Op::Divs32VvV,
            (false, Bin::DivU, _) => Op::Divu32VvV,
            (false, Bin::RemS, _) => Op::Rems32VvV,
            (false, Bin::RemU, _) => Op::Remu32VvV,
            (false, Bin::And, false) => Op::And32VvV,
            (false, Bin::Or, false) => Op::Or32VvV,
            (false, Bin::Xor, false) => Op::Xor32VvV,
            (false, Bin::Shl, false) => Op::Shl32VvV,
            (false, Bin::ShrS, _) => Op::Shrs32VvV,
            (false, Bin::ShrU, _) => Op::Shru32VvV,
            (false, Bin::Rotr, _) => Op::Rotr32VvV,
            (true, Bin::Add, false) => Op::Add64VvV,
            (true, Bin::Sub, false) => Op::Sub64VvV,
            (true, Bin::Mul, _) => Op::Mul64VvV,
            (true, Bin::MulHiS, _) => Op::Mulhis64VvV,
            (true, Bin::MulHiU, _) => Op::Mulhiu64VvV,
            (true, Bin::DivS, _) => Op::Divs64VvV,
            (true, Bin::DivU, _) => Op::Divu64VvV,
            (true, Bin::RemS, _) => Op::Rems64VvV,
            (true, Bin::RemU, _) => Op::Remu64VvV,
            (true, Bin::And, _) => Op::And64VvV,
            (true, Bin::Or, _) => Op::Or64VvV,
            (true, Bin::Xor, _) => Op::Xor64VvV,
            (true, Bin::Shl, _) => Op::Shl64VvV,
            (true, Bin::ShrS, _) => Op::Shrs64VvV,
            (true, Bin::ShrU, _) => Op::Shru64VvV,
            (true, Bin::Rotr, _) => Op::Rotr64VvV,
            _ => unreachable!(),
        };
        self.push_op(enc_abcd(iop, dst, sa, sb, 0, 0));
        self.live_acc_i = Some(v);
    }

    fn emit_un(&mut self, v: Value, ty: Type, op: Un, a: Value) {
        let dst = self.vreg_dst(v);
        let sa = self.ensure_vreg(a, SCRATCH_S0);
        let wide = ty == Type::I64;
        let sig = self.setup.setup.guest.nan == NanRule::Signaling;
        match op {
            Un::Clz => {
                self.push_op(enc(if wide { Op::Clz64V } else { Op::Clz32V }, dst, sa, 0));
                self.live_acc_i = Some(v);
            }
            Un::SExt8 => {
                self.push_op(enc(if wide { Op::Sext8_64V } else { Op::Sext8_32V }, dst, sa, 0));
                self.live_acc_i = Some(v);
            }
            Un::SExt16 => {
                self.push_op(enc(if wide { Op::Sext16_64V } else { Op::Sext16_32V }, dst, sa, 0));
                self.live_acc_i = Some(v);
            }
            Un::FSqrt => {
                if sig {
                    self.push_op(enc_abcd(if wide { Op::FpSigUn64 } else { Op::FpSigUn32 }, dst, sa, 0, 0, 0));
                } else {
                    self.push_op(enc(if wide { Op::Fsqrt64V } else { Op::Fsqrt32V }, dst, sa, 0));
                }
                self.live_acc_f = Some(v);
            }
            Un::FNearest | Un::FTrunc | Un::FCeil | Un::FFloor => {
                let mode = match op {
                    Un::FNearest => 0u8,
                    Un::FTrunc => 1,
                    Un::FCeil => 2,
                    Un::FFloor => 3,
                    _ => unreachable!(),
                };
                if sig {
                    self.push_op(enc_abcd(if wide { Op::FpSigUn64 } else { Op::FpSigUn32 }, dst, sa, mode + 1, 0, 0));
                } else {
                    self.push_op(enc_abcd(if wide { Op::Fround64V } else { Op::Fround32V }, dst, sa, mode, 0, 0));
                }
                self.live_acc_f = Some(v);
            }
        }
    }

    fn emit_cast(&mut self, v: Value, to: Type, op: Cast, a: Value, _to_acc_i: bool, _to_acc_f: bool) {
        let from = self.f.inst(a).ty.unwrap();
        if to == Type::V128 {
            let dst = self.vec_dst(v);
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            self.push_op(enc_abcd(Op::VecZext, dst, sa, u8::from(from == Type::I64), 0, 0));
            return;
        }
        if from == Type::V128 {
            let dst = self.vreg_dst(v);
            let sa = self.ensure_vec(a, SCRATCH_V0);
            self.push_op(enc_abcd(Op::VecTrunc, dst, sa, u8::from(to == Type::I64), 0, 0));
            self.live_acc_i = Some(v);
            return;
        }

        if self.scratch.elided_cast[v.0 as usize] {
            // Coalesced ZExt or safe Trunc(I64->I32): zero instructions emitted!
            return;
        }
        let dst = self.vreg_dst(v);
        let sa = self.ensure_vreg(a, SCRATCH_S0);
        match op {
            Cast::ZExt => {
                // I1 and I32 are already zero-extended in 64-bit vregs!
                if dst != sa {
                    self.push_op(enc(Op::MovVToV, dst, sa, 0));
                }
            }
            Cast::SExt => {
                let iop = match (from, to) {
                    (Type::I1, Type::I32) => Op::SextI1_32V,
                    (Type::I1, Type::I64) => Op::SextI1_64V,
                    (Type::I32, Type::I64) => Op::Sext32_64V,
                    _ => unreachable!("invalid sext {from:?} -> {to:?}"),
                };
                self.push_op(enc(iop, dst, sa, 0));
                self.live_acc_i = Some(v);
            }
            Cast::Trunc => {
                let iop = if to == Type::I1 { Op::TruncToI1V } else { Op::Trunc64_32V };
                self.push_op(enc(iop, dst, sa, 0));
                self.live_acc_i = Some(v);
            }
            Cast::FToF => {
                let iop = if to == Type::I64 { Op::Ftof32_64V } else { Op::Ftof64_32V };
                self.push_op(enc(iop, dst, sa, 0));
                self.live_acc_f = Some(v);
            }
            Cast::FWiden => {
                self.push_op(enc(Op::FwidenV, dst, sa, 0));
                self.live_acc_f = Some(v);
            }
            Cast::FCut => {
                self.push_op(enc(Op::FcutV, dst, sa, 0));
                self.live_acc_i = Some(v);
            }
            Cast::SToF => {
                let flags = u8::from(from == Type::I64) | (u8::from(to == Type::I64) << 1);
                self.push_op(enc_abcd(Op::StofV, dst, sa, flags, 0, 0));
                self.live_acc_f = Some(v);
            }
            Cast::FToS => {
                let flags = u8::from(from == Type::I64) | (u8::from(to == Type::I64) << 1);
                self.push_op(enc_abcd(Op::FtosV, dst, sa, flags, 0, 0));
                self.live_acc_i = Some(v);
            }
        }
    }

    fn emit_cmp(&mut self, v: Value, op: Cmp, a: Value, b: Value) {
        let dst = self.vreg_dst(v);
        let ty = self.f.inst(a).ty.unwrap();
        let wide = ty == Type::I64;

        if matches!(op, Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn) {
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let sb = self.ensure_vreg(b, SCRATCH_S1);
            let code = cmp_code(op);
            self.push_op(enc_abcd(if wide { Op::Fcmp64Vv } else { Op::Fcmp32Vv }, dst, sa, code, sb, 0));
            self.live_acc_i = Some(v);
            return;
        }

        if !wide && let Some(imm) = self.const_val(b) {
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let iop = match op {
                Cmp::Eq => Op::Cmp32EqVi,
                Cmp::Ne => Op::Cmp32NeVi,
                Cmp::SLt => Op::Cmp32SltVi,
                Cmp::SLe => Op::Cmp32SleVi,
                Cmp::ULt => Op::Cmp32UltVi,
                Cmp::ULe => Op::Cmp32UleVi,
                _ => unreachable!(),
            };
            self.push_op(enc(iop, dst, sa, imm as u32));
            self.live_acc_i = Some(v);
            return;
        }
        if wide
            && matches!(op, Cmp::Eq | Cmp::Ne)
            && let Some(imm) = self.const_val(b)
            && i32::try_from(imm as i64).is_ok()
        {
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let iop = if op == Cmp::Eq { Op::Cmp64EqVi } else { Op::Cmp64NeVi };
            self.push_op(enc(iop, dst, sa, imm as i32 as u32));
            self.live_acc_i = Some(v);
            return;
        }

        let sa = self.ensure_vreg(a, SCRATCH_S0);
        let sb = self.ensure_vreg(b, SCRATCH_S1);
        self.push_op(enc_abcd(if wide { Op::Cmp64Vv } else { Op::Cmp32Vv }, dst, sa, cmp_code(op), sb, 0));
        self.live_acc_i = Some(v);
    }

    fn emit_select(&mut self, v: Value, ty: Type, c: Value, a: Value, b: Value) {
        if ty == Type::V128 {
            let dst = self.vec_dst(v);
            let sc = self.ensure_vreg(c, SCRATCH_S0);
            let sa = self.ensure_vec(a, SCRATCH_V0);
            let sb = if matches!(self.scratch.locs[b.0 as usize], VLoc::VecConst(_)) && sa == SCRATCH_V0 {
                self.ensure_vec(b, dst)
            } else {
                self.ensure_vec(b, SCRATCH_V0)
            };
            self.push_op(enc_abcd(Op::VecSelect, dst, sc, sa, sb, 0));
            return;
        }
        let dst = self.vreg_dst(v);
        if self.live_acc_i == Some(c) {
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let sb = self.ensure_vreg(b, SCRATCH_S1);
            // Notice: if `ensure_vreg` materialized a constant, `live_acc_i` got clobbered!
            if self.live_acc_i == Some(c) {
                self.push_op(enc_abcd(Op::SelectA, dst, sa, sb, 0, 0));
                self.live_acc_i = Some(v);
                return;
            }
        }
        let sc = self.ensure_vreg(c, SCRATCH_S0);
        let sa = self.ensure_vreg(a, SCRATCH_S1);
        let sb = self.ensure_vreg(b, SCRATCH_S2);
        self.push_op(enc_abcd(Op::SelectV, dst, sc, sa, sb, 0));
        self.live_acc_i = Some(v);
    }

    fn emit_fma(&mut self, v: Value, to: Type, sub: bool, a: Value, b: Value, c: Value) {
        let from = self.f.inst(a).ty.unwrap();
        let dst = self.vreg_dst(v);
        let sa = self.ensure_vreg(a, SCRATCH_S0);
        let sb = self.ensure_vreg(b, SCRATCH_S1);
        let sc = self.ensure_vreg(c, SCRATCH_S2);
        let sig = self.setup.setup.guest.nan == NanRule::Signaling;
        if from == Type::I64 && to == Type::I32 {
            let flags = u16::from(sub) | (u16::from(sig) << 1);
            self.push_op(enc_abcd(Op::FmaSingleV, dst, sa, sb, sc, flags));
        } else if sig {
            let iop = if to == Type::I64 { Op::FpSigFma64 } else { Op::FpSigFma32 };
            self.push_op(enc_abcd(iop, dst, sa, sb, sc, u16::from(sub)));
        } else {
            let iop = if to == Type::I64 { Op::Fma64V } else { Op::Fma32V };
            self.push_op(enc_abcd(iop, dst, sa, sb, sc, u16::from(sub)));
        }
        self.live_acc_f = Some(v);
    }
}
