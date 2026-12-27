//! Custom superinstruction hooks, built-in IR pair fusions, and accumulator-only forwarding checks.

use super::*;

impl Lowerer<'_> {
    pub(super) fn try_custom_ops(&mut self, _b: usize, slice: &[Value]) -> Option<usize> {
        if self.setup.custom_ops.is_empty() {
            return None;
        }
        for (idx, custom) in self.setup.custom_ops.iter().enumerate() {
            let enc_id = self.setup.op_enc[BASE_OP_COUNT as usize + idx];
            let matcher = &custom.matcher;
            let mut vreg_of = |v: Value| match self.scratch.locs[v.0 as usize] {
                VLoc::VReg(s) => Some(s),
                _ => None,
            };
            let mut const_of = |v: Value| self.const_val(v);
            if let Some((consumed, words)) = matcher(self.f, slice, enc_id, &mut vreg_of, &mut const_of) {
                self.code.extend_from_slice(&words);
                self.inst_count += 1;
                self.live_acc_i = None;
                self.live_acc_f = None;
                return Some(consumed);
            }
        }
        None
    }

    /// Returns the trailing tick amount of `b` that can be safely hoisted into `b`'s unique predecessor
    /// (only when `b` is not an entry, has 1 predecessor, no note, and no instruction that can leave/observe `cyc`).
    pub(super) fn hoistable_branch_tick(&self, b: usize) -> u32 {
        if self.pred_count[b] != 1
            || self.is_entry_block[b]
            || self.f.notes.get(b).copied().flatten().is_some()
            || !matches!(self.f.blocks[b].term, Term::Jump(_))
        {
            return 0;
        }
        let (rs, re) = self.scratch.sched_ranges[b];
        let insts = &self.scratch.sched_insts[rs..re];
        let Some(&last) = insts.last() else { return 0 };
        let IrOp::Tick(n) = self.f.inst(last).op else { return 0 };
        if n == 0 || n > 255 {
            return 0;
        }
        for &v in &insts[..insts.len() - 1] {
            if !self.scratch.needed[v.0 as usize] || self.scratch.cold_only[v.0 as usize] {
                continue;
            }
            let op = &self.f.inst(v).op;
            if !op.is_pure() && !matches!(op, IrOp::Sync { .. }) {
                return 0;
            }
        }
        n
    }

    /// Checks whether `b` is a pure poll-jump loop latch block (`[Tick(t), Poll { exit }]` + `Jump(back)` with 0 moves).
    pub(super) fn as_pure_poll_latch(&self, b: usize) -> Option<(u8, Snap, usize)> {
        if !self.setup.setup.layout.counts || self.is_entry_block[b] || self.f.notes.get(b).copied().flatten().is_some()
        {
            return None;
        }
        let data = &self.f.blocks[b];
        let Term::Jump(ref edge) = data.term else { return None };
        let (s, so, v, vo) = self.plan_edge_moves(edge);
        if !s.is_empty() || !so.is_empty() || !v.is_empty() || !vo.is_empty() {
            return None;
        }
        let mut tick = 0u32;
        let mut poll_snap = None;
        for &inst_v in &data.insts {
            if !self.scratch.needed[inst_v.0 as usize] || self.scratch.cold_only[inst_v.0 as usize] {
                continue;
            }
            match self.f.inst(inst_v).op {
                IrOp::Tick(n) if poll_snap.is_none() => tick += n,
                IrOp::Poll { exit } if poll_snap.is_none() => poll_snap = Some(exit),
                _ => return None,
            }
        }
        let snap = poll_snap?;
        if tick > 255 {
            return None;
        }
        Some((tick as u8, snap, edge.to.0 as usize))
    }

    /// Checks whether `pre_v` (an `Add32`/`Sub32`, `And32`, `SExt(32->64)`, or `Get32`) can fuse into `cmp_v + Branch`.
    pub(super) fn can_fuse_pre_cmp(&self, pre_v: Value, cmp_v: Value, pending_tick: u32) -> bool {
        let IrOp::Cmp(cmp_op, ca, cb) = self.f.inst(cmp_v).op else { return false };
        if self.f.inst(ca).ty != Some(Type::I32) {
            return false;
        }
        // SExt(I32 -> I64, x) + Cmp32(Eq/Ne, x, imm16) + Branch
        if pending_tick == 0
            && self.f.inst(pre_v).ty == Some(Type::I64)
            && matches!(cmp_op, Cmp::Eq | Cmp::Ne)
            && let IrOp::Cast(Cast::SExt, x) = self.f.inst(pre_v).op
            && self.f.inst(x).ty == Some(Type::I32)
            && matches!(self.scratch.locs[pre_v.0 as usize], VLoc::VReg(_))
            && matches!(self.scratch.locs[x.0 as usize], VLoc::VReg(_))
        {
            let imm = if ca == x {
                self.const_val(cb)
            } else if cb == x {
                self.const_val(ca)
            } else {
                None
            };
            return imm.is_some_and(|k| i16::try_from(k as u32 as i32).is_ok());
        }
        if self.f.inst(pre_v).ty != Some(Type::I32) {
            return false;
        }
        match self.f.inst(pre_v).op {
            IrOp::Get(r) => {
                if pending_tick != 0 || !matches!(cmp_op, Cmp::Eq | Cmp::Ne) {
                    return false;
                }
                if self.setup.reg_shadow[r.0 as usize].is_some()
                    || self.setup.tuning.pinned[0] == Some(r)
                    || self.setup.tuning.pinned[1] == Some(r)
                {
                    return false;
                }
                let reg = &self.setup.setup.guest.regs[r.0 as usize];
                if reg.ty != Type::I32 || reg.offset > u16::MAX as u32 {
                    return false;
                }
                if !self.is_single_use(pre_v) && !matches!(self.scratch.locs[pre_v.0 as usize], VLoc::VReg(_)) {
                    return false;
                }
                (ca == pre_v && self.const_val(cb).is_some()) || (cb == pre_v && self.const_val(ca).is_some())
            }
            IrOp::Bin(Bin::And, x, m) => {
                if !self.is_single_use(pre_v) || !matches!(cmp_op, Cmp::Eq | Cmp::Ne) {
                    return false;
                }
                let cmp_zero =
                    (ca == pre_v && self.const_val(cb) == Some(0)) || (cb == pre_v && self.const_val(ca) == Some(0));
                if !cmp_zero {
                    return false;
                }
                let mask = self.const_val(m).or_else(|| self.const_val(x));
                let val_v = if self.const_val(m).is_some() { x } else { m };
                if pending_tick == 0 {
                    if mask.is_some_and(|k| u16::try_from(k as u32).is_ok())
                        && matches!(self.scratch.locs[val_v.0 as usize], VLoc::VReg(_))
                    {
                        return true;
                    }
                    // Also allow arbitrary 32-bit mask when fused with preceding single-use non-pinned non-shadowed Get32!
                    mask.is_some()
                        && self.is_single_use(val_v)
                        && matches!(self.f.inst(val_v).op, IrOp::Get(r)
                            if self.setup.reg_shadow[r.0 as usize].is_none()
                            && self.setup.tuning.pinned[0] != Some(r)
                            && self.setup.tuning.pinned[1] != Some(r)
                            && self.setup.setup.guest.regs[r.0 as usize].ty == Type::I32
                            && self.setup.setup.guest.regs[r.0 as usize].offset <= u16::MAX as u32)
                } else {
                    // Non-zero pending_tick is supported when fused with preceding Or32 (u8 mask + tick8)!
                    pending_tick <= 255
                        && mask.is_some_and(|k| u8::try_from(k as u32).is_ok())
                        && self.is_single_use(val_v)
                        && matches!(self.f.inst(val_v).op, IrOp::Bin(Bin::Or, ..))
                }
            }
            IrOp::Bin(op @ (Bin::Add | Bin::Sub), x, k) => {
                let Some(kc) = self.const_val(k) else { return false };
                let delta = if op == Bin::Add { kc as i32 } else { (kc as i32).wrapping_neg() };
                if i8::try_from(delta).is_err() {
                    return false;
                }
                // Must update the slot in-place so `vregs[a] += delta` is exact.
                let VLoc::VReg(dst) = self.scratch.locs[pre_v.0 as usize] else { return false };
                if self.scratch.locs[x.0 as usize] != VLoc::VReg(dst) {
                    return false;
                }
                if ca != pre_v {
                    return false;
                }
                if let Some(imm) = self.const_val(cb) {
                    if pending_tick != 0 {
                        return false;
                    }
                    match cmp_op {
                        Cmp::Eq | Cmp::Ne | Cmp::SLt | Cmp::SLe => i16::try_from(imm as u32 as i32).is_ok(),
                        Cmp::ULt => u16::try_from(imm as u32).is_ok(),
                        _ => false,
                    }
                } else {
                    pending_tick <= 255
                        && matches!(cmp_op, Cmp::Ne | Cmp::ULt | Cmp::SLt)
                        && matches!(self.scratch.locs[cb.0 as usize], VLoc::VReg(_))
                }
            }
            _ => false,
        }
    }

    /// Guest-agnostic 2-instruction IR fusions:
    /// - `get32` + `get32` -> `Get32_2`, `get64` + `get64` -> `Get64_2`
    /// - `load32be` + `fwiden` -> `FusedLd32be(Mask)FwidenV`
    /// - `fcut` + `store32be` -> `FusedFcutSt32be(Mask)V`
    /// - `load32be` + `add32` (in-place accumulate) -> `FusedLd32be(Mask)Add32V`
    /// - `shl.32 x, imm` + `add.32 shl, y` -> `FusedShl32Add32V`
    /// - `rotr.32 x, imm` + `and.32 rotr, imm` -> `FusedRotr32And32Vi`
    /// - `tick(n)` + `poll` -> `PollTick` / `PollTickNostop`
    ///
    /// Finds the next actually-emitted instruction index in `slice[from..]`.
    pub(super) fn next_emitted(&self, slice: &[Value], from: usize) -> Option<usize> {
        for (i, &v) in slice.iter().enumerate().skip(from) {
            if !self.scratch.needed[v.0 as usize]
                || self.scratch.cold_only[v.0 as usize]
                || self.scratch.elided_cast[v.0 as usize]
                || self.is_elided_get(v)
                || matches!(self.f.inst(v).op, IrOp::Const(_) | IrOp::Assumed(_) | IrOp::Vector(_))
            {
                continue;
            }
            return Some(i);
        }
        None
    }

    pub(super) fn try_builtin_fusion(&mut self, slice: &[Value]) -> Option<usize> {
        if slice.len() < 2 {
            return None;
        }
        let v0 = slice[0];

        // Batch up to 4 consecutive non-pinned, non-shadowed Get32 or Get64, skipping non-emitting ops!
        if let IrOp::Get(r0) = self.f.inst(v0).op {
            let pin = self.setup.tuning.pinned;
            let not_pin_or_shadow =
                |r: Reg| pin[0] != Some(r) && pin[1] != Some(r) && self.setup.reg_shadow[r.0 as usize].is_none();
            let g0 = &self.setup.setup.guest.regs[r0.0 as usize];
            if not_pin_or_shadow(r0)
                && matches!(g0.ty, Type::I32 | Type::I64)
                && g0.offset <= u16::MAX as u32
                && let VLoc::VReg(d0) = self.scratch.locs[v0.0 as usize]
            {
                let mut gets: [(u8, u16, Value); 4] = [(d0, g0.offset as u16, v0); 4];
                let mut count = 1usize;
                let mut consumed = 1usize;
                let mut k = 1usize;
                while k < slice.len() && count < 4 {
                    let vk = slice[k];
                    if !self.scratch.needed[vk.0 as usize]
                        || self.scratch.cold_only[vk.0 as usize]
                        || self.scratch.elided_cast[vk.0 as usize]
                        || self.is_elided_get(vk)
                        || matches!(self.f.inst(vk).op, IrOp::Const(_) | IrOp::Assumed(_))
                        || matches!(self.scratch.locs[vk.0 as usize], VLoc::Pin0 | VLoc::Pin1)
                    {
                        k += 1;
                        continue;
                    }
                    if let IrOp::Get(rk) = self.f.inst(vk).op
                        && not_pin_or_shadow(rk)
                        && let VLoc::VReg(dk) = self.scratch.locs[vk.0 as usize]
                    {
                        let gk = &self.setup.setup.guest.regs[rk.0 as usize];
                        if gk.ty == g0.ty && gk.offset <= u16::MAX as u32 {
                            gets[count] = (dk, gk.offset as u16, vk);
                            count += 1;
                            consumed = k + 1;
                            k += 1;
                            continue;
                        }
                    }
                    break;
                }
                if count == 4 {
                    let op = if g0.ty == Type::I32 { Op::Get32_4 } else { Op::Get64_4 };
                    self.push_op(enc_abcd(op, gets[0].0, gets[1].0, gets[2].0, gets[3].0, 0));
                    let offs = u64::from(gets[0].1)
                        | (u64::from(gets[1].1) << 16)
                        | (u64::from(gets[2].1) << 32)
                        | (u64::from(gets[3].1) << 48);
                    self.code.push(offs);
                    self.live_acc_i = Some(gets[3].2);
                    return Some(consumed);
                }
                if count >= 2 {
                    let op = if g0.ty == Type::I32 { Op::Get32_2 } else { Op::Get64_2 };
                    for (idx, &vk) in slice.iter().enumerate().skip(1) {
                        if vk == gets[1].2 {
                            self.push_op(enc_lohi(op, gets[0].0, gets[1].0, gets[0].1, gets[1].1));
                            self.live_acc_i = Some(gets[1].2);
                            return Some(idx + 1);
                        }
                    }
                }
            }
        }

        // Batch 2 or 3 consecutive in-place Add32/Sub32(v, i8) into FusedAdd32Inplace2 / FusedAdd32Inplace3!
        let as_inplace_add32 = |v: Value| -> Option<(u8, i8)> {
            let inst = self.f.inst(v);
            if inst.ty != Some(Type::I32) {
                return None;
            }
            let VLoc::VReg(dst) = self.scratch.locs[v.0 as usize] else { return None };
            match inst.op {
                IrOp::Bin(Bin::Add, a, b) => {
                    let (src, k) = if let Some(kc) = self.const_val(b) { (a, kc) } else { (b, self.const_val(a)?) };
                    if self.scratch.locs[src.0 as usize] == VLoc::VReg(dst) {
                        i8::try_from(k as i32).ok().map(|d| (dst, d))
                    } else {
                        None
                    }
                }
                IrOp::Bin(Bin::Sub, a, b) => {
                    let kc = self.const_val(b)?;
                    if self.scratch.locs[a.0 as usize] == VLoc::VReg(dst) {
                        i8::try_from((kc as i32).wrapping_neg()).ok().map(|d| (dst, d))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some((s0, d0)) = as_inplace_add32(v0)
            && let Some(i1) = self.next_emitted(slice, 1)
            && let Some((s1, d1)) = as_inplace_add32(slice[i1])
            && s1 != s0
        {
            if let Some(i2) = self.next_emitted(slice, i1 + 1)
                && let Some((s2, d2)) = as_inplace_add32(slice[i2])
                && s2 != s0
                && s2 != s1
            {
                let hi = u16::from(d1 as u8) | (u16::from(d2 as u8) << 8);
                self.push_op(enc_abcd(Op::FusedAdd32Inplace3, s0, s1, s2, d0 as u8, hi));
                self.live_acc_i = Some(slice[i2]);
                return Some(i2 + 1);
            }
            self.push_op(enc_abcd(Op::FusedAdd32Inplace2, s0, s1, d0 as u8, d1 as u8, 0));
            self.live_acc_i = Some(slice[i1]);
            return Some(i1 + 1);
        }

        let i1 = self.next_emitted(slice, 1)?;
        let v1 = slice[i1];

        // Tick(n) + Poll -> PollTick
        if let (IrOp::Tick(n), IrOp::Poll { exit }) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && n <= 255
            && self.setup.setup.layout.counts
        {
            let cold_idx = self.add_cold_exit(Why::Deadline, exit);
            let stub = self.add_cold_stub(cold_idx);
            let op = if self.setup.setup.layout.stop.is_some() { Op::PollTick } else { Op::PollTickNostop };
            let at = self.code.len();
            self.push_op(enc(op, n as u8, 0, 0));
            self.fixups.push(Fixup::Imm32(at, Target::ColdStub(stub)));
            return Some(i1 + 1);
        }

        // Check(Ask::Address) + Fast Unmasked Load(32be or 8u) on Space 0 (1-compare check, 0 frame loads)!
        if self.i16_jumps_safe
            && self.setup.space0_unmasked_32
            && let (
                IrOp::Check { space: sp0, base: b0, lo: lo0, hi: hi0, align: a0, ask: Ask::Address, exit: e0 },
                IrOp::Load { acc, base: b1, offset: off1, known: k1, .. },
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && sp0.0 == 0
            && acc.space.0 == 0
            && b0 == b1
            && a0 == 1
            && i16::try_from(off1).is_ok()
            && hi0 > lo0
            && ((acc.bytes == 4 && acc.big && (self.f.inst(v1).ty == Some(Type::I32) || !acc.signed))
                || (acc.bytes == 1 && !acc.signed))
            && let (VLoc::VReg(ba), VLoc::VReg(dst_val)) =
                (self.scratch.locs[b0.0 as usize], self.scratch.locs[v1.0 as usize])
        {
            let sp = &self.setup.setup.guest.spaces[0];
            let fast1 = k1 == Known::Fast || (k1 == Known::Address && !sp.guarded) || sp.open();
            let len = (i64::from(hi0) - i64::from(lo0)) as u64;
            if fast1
                && sp.addr == Type::I32
                && let Some(piece_size) = sp.piece()
                && len <= piece_size
            {
                let cold_idx = self.add_cold_exit(Why::Check, e0);
                let stub = self.add_cold_stub(cold_idx);
                let lo_sub = (lo0 as u32).wrapping_sub(sp.check_value as u32);
                let limit = (piece_size - len) as u32;
                let op = if acc.bytes == 4 { Op::FusedCheckAddr32Ld32be } else { Op::FusedCheckAddr32Ld8u };
                self.push_op(enc(op, dst_val, ba, lo_sub));
                let w2 = self.code.len();
                self.code.push(u64::from(limit) | (u64::from(off1 as i16 as u16) << 32));
                self.fixups.push(Fixup::Hi16(w2, Target::ColdStub(stub)));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // Get32(r) + Check(Ask::Address) [+ optional Fast Unmasked Load(32be or 8u)] on Space 0!
        if self.setup.space0_unmasked_32
            && let (
                IrOp::Get(r),
                IrOp::Check { space: sp0, base: b0, lo: lo0, hi: hi0, align: a0, ask: Ask::Address, exit: e0 },
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && b0 == v0
            && sp0.0 == 0
            && self.setup.reg_shadow[r.0 as usize].is_none()
            && self.setup.tuning.pinned[0] != Some(r)
            && self.setup.tuning.pinned[1] != Some(r)
            && self.setup.setup.guest.regs[r.0 as usize].ty == Type::I32
            && self.setup.setup.guest.regs[r.0 as usize].offset <= u16::MAX as u32
            && i16::try_from(lo0).is_ok()
            && hi0 > lo0
            && let VLoc::VReg(dst_base) = self.scratch.locs[v0.0 as usize]
        {
            let sp = &self.setup.setup.guest.spaces[0];
            let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset as u16;
            let len = (i64::from(hi0) - i64::from(lo0)) as u32;
            if sp.addr == Type::I32 {
                // Try 3-op fusion: Get32 + CheckAddr32Fast + Ld32be/Ld8u!
                if a0 <= 16
                    && len < 4096
                    && let Some(i2) = self.next_emitted(slice, i1 + 1)
                    && let IrOp::Load { acc, base: b2, offset: off2, known: k2, .. } = self.f.inst(slice[i2]).op
                    && b2 == v0
                    && acc.space.0 == 0
                    && i16::try_from(off2).is_ok()
                    && ((acc.bytes == 4 && acc.big && (self.f.inst(slice[i2]).ty == Some(Type::I32) || !acc.signed))
                        || (acc.bytes == 1 && !acc.signed))
                    && let VLoc::VReg(dst_val) = self.scratch.locs[slice[i2].0 as usize]
                {
                    let fast2 = k2 == Known::Fast || (k2 == Known::Address && !sp.guarded) || sp.open();
                    if fast2 {
                        let cold_idx = self.add_cold_exit(Why::Check, e0);
                        let stub = self.add_cold_stub(cold_idx);
                        let op = if acc.bytes == 4 {
                            Op::FusedGet32CheckAddr32Ld32be
                        } else {
                            Op::FusedGet32CheckAddr32Ld8u
                        };
                        self.push_op(enc_lohi(op, dst_base, dst_val, reg_off, off2 as u16));
                        let w2 = self.code.len();
                        let meta = u64::from(lo0 as u16)
                            | (u64::from(len & 0xfff) << 16)
                            | (u64::from(a0.saturating_sub(1) & 0xf) << 28);
                        self.code.push(meta);
                        self.fixups.push(Fixup::Upper32(w2, Target::ColdStub(stub)));
                        self.live_acc_i = Some(slice[i2]);
                        return Some(i2 + 1);
                    }
                }
                let cold_idx = self.add_cold_exit(Why::Check, e0);
                let stub = self.add_cold_stub(cold_idx);
                self.push_op(enc_lohi(
                    Op::FusedGet32CheckAddr32Fast,
                    dst_base,
                    a0.saturating_sub(1),
                    reg_off,
                    lo0 as u16,
                ));
                let w2 = self.code.len();
                self.code.push(u64::from(len));
                self.fixups.push(Fixup::Upper32(w2, Target::ColdStub(stub)));
                self.live_acc_i = Some(v0);
                return Some(i1 + 1);
            }
        }

        // Get32(r) + Checked Unmasked Load(32be or 8u) on Space 0!
        if self.setup.space0_unmasked_32
            && let (IrOp::Get(r), IrOp::Load { acc, base: b1, offset: off1, known: k1, exit: e1 }) =
                (self.f.inst(v0).op, self.f.inst(v1).op)
            && b1 == v0
            && acc.space.0 == 0
            && k1 == Known::Nothing
            && self.setup.reg_shadow[r.0 as usize].is_none()
            && self.setup.tuning.pinned[0] != Some(r)
            && self.setup.tuning.pinned[1] != Some(r)
            && self.setup.setup.guest.regs[r.0 as usize].ty == Type::I32
            && self.setup.setup.guest.regs[r.0 as usize].offset <= u16::MAX as u32
            && i16::try_from(off1).is_ok()
            && ((acc.bytes == 4 && acc.big && (self.f.inst(v1).ty == Some(Type::I32) || !acc.signed))
                || (acc.bytes == 1 && !acc.signed))
            && let (VLoc::VReg(dst_base), VLoc::VReg(dst_val)) =
                (self.scratch.locs[v0.0 as usize], self.scratch.locs[v1.0 as usize])
        {
            let sp = &self.setup.setup.guest.spaces[0];
            if !sp.guarded && !sp.open() && sp.unaligned {
                let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset as u16;
                let cold_idx = self.add_load_cold_exit(v1, acc, v0, off1, k1, e1);
                let op = if acc.bytes == 4 { Op::FusedGet32Ld32beChk } else { Op::FusedGet32Ld8uChk };
                self.push_op(enc_lohi(op, dst_base, dst_val, reg_off, off1 as u16));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // Checked Unmasked Ld8uChk(base, off) + Add32(base, i8) -> FusedLd8uChkAdd32Vi (#1 bigram in P+!)
        if self.setup.space0_unmasked_32
            && let (
                IrOp::Load { acc, base: b0, offset: off0, known: k0, exit: e0 },
                IrOp::Bin(op @ (Bin::Add | Bin::Sub), a1, b1),
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && acc.space.0 == 0
            && acc.bytes == 1
            && !acc.signed
            && k0 == Known::Nothing
            && i16::try_from(off0).is_ok()
            && self.f.inst(v1).ty == Some(Type::I32)
            && let (VLoc::VReg(dst_ld), VLoc::VReg(base_slot), VLoc::VReg(dst_add)) =
                (self.scratch.locs[v0.0 as usize], self.scratch.locs[b0.0 as usize], self.scratch.locs[v1.0 as usize])
            && dst_ld != dst_add
        {
            let sp = &self.setup.setup.guest.spaces[0];
            let delta = if op == Bin::Add {
                if a1 == b0 {
                    self.const_val(b1).map(|k| k as i32)
                } else if b1 == b0 {
                    self.const_val(a1).map(|k| k as i32)
                } else {
                    None
                }
            } else if a1 == b0 {
                self.const_val(b1).map(|k| (k as i32).wrapping_neg())
            } else {
                None
            };
            if !sp.guarded
                && !sp.open()
                && sp.unaligned
                && let Some(d) = delta
                && i8::try_from(d).is_ok()
            {
                let cold_idx = self.add_load_cold_exit(v0, acc, b0, off0, k0, e0);
                self.push_op(enc_abcd(Op::FusedLd8uChkAdd32Vi, dst_ld, base_slot, dst_add, d as i8 as u8, off0 as u16));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // Checked Unmasked St8Chk(base, off, val) + Add32(base, i8) -> FusedSt8ChkAdd32Vi
        if self.setup.space0_unmasked_32
            && let (
                IrOp::Store { acc, base: b0, offset: off0, value: val0, known: k0, exit: e0 },
                IrOp::Bin(op @ (Bin::Add | Bin::Sub), a1, b1),
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && acc.space.0 == 0
            && acc.bytes == 1
            && k0 == Known::Nothing
            && i16::try_from(off0).is_ok()
            && self.f.inst(v1).ty == Some(Type::I32)
            && let (VLoc::VReg(val_slot), VLoc::VReg(base_slot), VLoc::VReg(dst_add)) =
                (self.scratch.locs[val0.0 as usize], self.scratch.locs[b0.0 as usize], self.scratch.locs[v1.0 as usize])
        {
            let sp = &self.setup.setup.guest.spaces[0];
            let delta = if op == Bin::Add {
                if a1 == b0 {
                    self.const_val(b1).map(|k| k as i32)
                } else if b1 == b0 {
                    self.const_val(a1).map(|k| k as i32)
                } else {
                    None
                }
            } else if a1 == b0 {
                self.const_val(b1).map(|k| (k as i32).wrapping_neg())
            } else {
                None
            };
            if !sp.guarded
                && !sp.open()
                && sp.unaligned
                && sp.protect.is_none_or(|p| p.shift >= 3)
                && sp.dirty.is_none_or(|d| d.shift >= 3)
                && let Some(d) = delta
                && i8::try_from(d).is_ok()
            {
                let cold_idx = self.add_cold_exit(Why::Slow(acc), e0);
                let (bk, bs) = self.cold_loc(b0);
                let (vk, vs) = self.cold_loc(val0);
                let c = &mut self.cold[cold_idx];
                c.space_id = 0;
                c.bytes = 1;
                c.big = 0;
                c.base_loc_kind = bk;
                c.base_slot = bs;
                c.val_loc_kind = vk;
                c.val_slot = vs;
                c.offset = off0;
                c.known = k0 as u8;
                self.push_op(enc_abcd(
                    Op::FusedSt8ChkAdd32Vi,
                    val_slot,
                    base_slot,
                    dst_add,
                    d as i8 as u8,
                    off0 as u16,
                ));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // Check(Ask::Address) + Check(Ask::Tables) on same Space 0 base (no protect, i16 spans)
        if let (
            IrOp::Check { space: sp0, base: b0, lo: lo0, hi: hi0, align: a0, ask: Ask::Address, exit: e0 },
            IrOp::Check { space: sp1, base: b1, lo: lo1, hi: hi1, align: a1, ask: Ask::Tables, .. },
        ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && sp0.0 == 0
            && sp1.0 == 0
            && b0 == b1
            && a0 <= 16
            && a1 <= 15
            && hi0 > lo0
            && hi1 > lo1
        {
            let sp = &self.setup.setup.guest.spaces[0];
            if !sp.guarded
                && sp.addr == Type::I32
                && let Some(piece_size) = sp.piece()
                && sp.protect.is_none()
                && let Some(dirty) = sp.dirty
            {
                let len0 = (i64::from(hi0) - i64::from(lo0)) as u64;
                let end = if i64::from(hi1) - i64::from(lo1) <= i64::from(a1) {
                    i64::from(lo1)
                } else {
                    (i64::from(hi1) - 1 - i64::from(dirty.beyond)).max(i64::from(lo1))
                };
                // Fast 1-compare + 2-mark variant (no loop, no protect check, 0 address-mask frame loads)!
                if a0 == 1
                    && len0 <= piece_size
                    && (sp.check_value & sp.offset_mask) == 0
                    && i64::from(lo1) >= i64::from(lo0)
                    && end < i64::from(hi0)
                    && (end - i64::from(lo1)) <= (1i64 << dirty.shift)
                    && let Ok(d0) = u8::try_from(i64::from(lo1) - i64::from(lo0))
                    && let Ok(d1_full) = u16::try_from(end - i64::from(lo0))
                {
                    let bl = self.scratch.locs[b0.0 as usize];
                    let lo_sub = (lo0 as u32).wrapping_sub(sp.check_value as u32);
                    let limit = (piece_size - len0) as u32;
                    if bl == VLoc::Pin0
                        && let Ok(d1) = u8::try_from(d1_full)
                    {
                        let cold_idx = self.add_cold_exit(Why::Check, e0);
                        let stub = self.add_cold_stub(cold_idx);
                        self.push_op(enc(Op::FusedCheckAddr32Tables2P0, d0, d1, lo_sub));
                        let w2 = self.code.len();
                        self.code.push(u64::from(limit));
                        self.fixups.push(Fixup::Upper32(w2, Target::ColdStub(stub)));
                        return Some(i1 + 1);
                    }
                    if let VLoc::VReg(sb) = bl {
                        if d0 == 0
                            && let Ok(d1_u8) = u8::try_from(end - i64::from(lo0))
                        {
                            let cold_idx = self.add_cold_exit(Why::Check, e0);
                            let stub = self.add_cold_stub(cold_idx);
                            self.push_op(enc(Op::FusedCheckAddr32Tables2V, sb, d1_u8, lo_sub));
                            let w2 = self.code.len();
                            self.code.push(u64::from(limit));
                            self.fixups.push(Fixup::Upper32(w2, Target::ColdStub(stub)));
                            return Some(i1 + 1);
                        }
                        if self.i16_jumps_safe
                            && let Ok(d1_u16) = u16::try_from(end - i64::from(lo0))
                        {
                            let cold_idx = self.add_cold_exit(Why::Check, e0);
                            let stub = self.add_cold_stub(cold_idx);
                            self.push_op(enc(Op::FusedCheckAddr32Tables2VOff, sb, d0, lo_sub));
                            let w2 = self.code.len();
                            self.code.push(u64::from(limit) | (u64::from(d1_u16) << 32));
                            self.fixups.push(Fixup::Hi16(w2, Target::ColdStub(stub)));
                            return Some(i1 + 1);
                        }
                    }
                }
                if i16::try_from(lo0).is_ok()
                    && i16::try_from(hi0).is_ok()
                    && i16::try_from(lo1).is_ok()
                    && i16::try_from(hi1).is_ok()
                {
                    let base_a = match self.scratch.locs[b0.0 as usize] {
                        VLoc::Pin0 => 255u8,
                        VLoc::Pin1 => 254u8,
                        _ => self.ensure_vreg(b0, SCRATCH_S0),
                    };
                    let cold_idx = self.add_cold_exit(Why::Check, e0);
                    let stub = self.add_cold_stub(cold_idx);
                    let flags = (a0.saturating_sub(1) & 0x0f) | ((a1 & 0x0f) << 4);
                    self.push_op(enc_lohi(Op::FusedCheckAddr32TablesFast, base_a, flags, lo0 as u16, hi0 as u16));
                    let w2 = self.code.len();
                    self.code.push(u64::from(lo1 as u16) | (u64::from(hi1 as u16) << 16));
                    self.fixups.push(Fixup::Upper32(w2, Target::ColdStub(stub)));
                    return Some(i1 + 1);
                }
            }
        }

        // Four or two consecutive fast unmasked 32-bit big-endian loads from the same base!
        if self.setup.space0_unmasked_32
            && let (
                IrOp::Load { acc: acc0, base: b0, offset: off0, known: k0, .. },
                IrOp::Load { acc: acc1, base: b1, offset: off1, known: k1, .. },
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && b0 == b1
            && b1 != v0
            && acc0.space.0 == 0
            && acc1.space.0 == 0
            && acc0.bytes == 4
            && acc1.bytes == 4
            && acc0.big
            && acc1.big
            && self.f.inst(v0).ty == Some(Type::I32)
            && self.f.inst(v1).ty == Some(Type::I32)
            && let (VLoc::VReg(d0), VLoc::VReg(d1)) =
                (self.scratch.locs[v0.0 as usize], self.scratch.locs[v1.0 as usize])
        {
            let s0 = &self.setup.setup.guest.spaces[0];
            let is_fast_ld = |k: Known| k == Known::Fast || (k == Known::Address && !s0.guarded) || s0.open();
            if is_fast_ld(k0) && is_fast_ld(k1) {
                let bl = self.scratch.locs[b0.0 as usize];
                if let VLoc::VReg(sb) = bl
                    && i16::try_from(off0).is_ok()
                    && i16::try_from(off1).is_ok()
                    && let Some(i2) = self.next_emitted(slice, i1 + 1)
                    && let Some(i3) = self.next_emitted(slice, i2 + 1)
                    && let (
                        IrOp::Load { acc: acc2, base: b2, offset: off2, known: k2, .. },
                        IrOp::Load { acc: acc3, base: b3, offset: off3, known: k3, .. },
                    ) = (self.f.inst(slice[i2]).op, self.f.inst(slice[i3]).op)
                    && b2 == b0
                    && b3 == b0
                    && b0 != v1
                    && b0 != slice[i2]
                    && acc2.space.0 == 0
                    && acc3.space.0 == 0
                    && acc2.bytes == 4
                    && acc3.bytes == 4
                    && acc2.big
                    && acc3.big
                    && is_fast_ld(k2)
                    && is_fast_ld(k3)
                    && self.f.inst(slice[i2]).ty == Some(Type::I32)
                    && self.f.inst(slice[i3]).ty == Some(Type::I32)
                    && i16::try_from(off2).is_ok()
                    && i16::try_from(off3).is_ok()
                    && let (VLoc::VReg(d2), VLoc::VReg(d3)) =
                        (self.scratch.locs[slice[i2].0 as usize], self.scratch.locs[slice[i3].0 as usize])
                {
                    self.push_op(enc_abcd(Op::FusedLd32be4V, d0, d1, d2, d3, u16::from(sb)));
                    let offs = u64::from(off0 as i16 as u16)
                        | (u64::from(off1 as i16 as u16) << 16)
                        | (u64::from(off2 as i16 as u16) << 32)
                        | (u64::from(off3 as i16 as u16) << 48);
                    self.code.push(offs);
                    self.live_acc_i = Some(slice[i3]);
                    return Some(i3 + 1);
                }
                if bl == VLoc::Pin0 && i16::try_from(off0).is_ok() && i16::try_from(off1).is_ok() {
                    self.push_op(enc_lohi(Op::FusedLd32be2P0, d0, d1, off0 as u16, off1 as u16));
                    self.live_acc_i = Some(v1);
                    return Some(i1 + 1);
                }
                if let VLoc::VReg(sb) = bl {
                    self.push_op(enc_abcd(Op::FusedLd32be2V, d0, d1, sb, 0, 0));
                    self.code.push(u64::from(off0 as u32) | (u64::from(off1 as u32) << 32));
                    self.live_acc_i = Some(v1);
                    return Some(i1 + 1);
                }
            }
        }

        // Four or two consecutive fast unmasked 32-bit big-endian stores to the same base!
        if self.setup.space0_unmasked_32
            && let (
                IrOp::Store { acc: acc0, base: b0, offset: off0, value: val0, known: k0, .. },
                IrOp::Store { acc: acc1, base: b1, offset: off1, value: val1, known: k1, .. },
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && b0 == b1
            && acc0.space.0 == 0
            && acc1.space.0 == 0
            && acc0.bytes == 4
            && acc1.bytes == 4
            && acc0.big
            && acc1.big
            && let (VLoc::VReg(sb), VLoc::VReg(sv0), VLoc::VReg(sv1)) = (
                self.scratch.locs[b0.0 as usize],
                self.scratch.locs[val0.0 as usize],
                self.scratch.locs[val1.0 as usize],
            )
        {
            let s0 = &self.setup.setup.guest.spaces[0];
            let is_fast_st = |k: Known| k == Known::Fast || (s0.open() && s0.protect.is_none() && s0.dirty.is_none());
            if is_fast_st(k0) && is_fast_st(k1) {
                if i16::try_from(off0).is_ok()
                    && i16::try_from(off1).is_ok()
                    && let Some(i2) = self.next_emitted(slice, i1 + 1)
                    && let Some(i3) = self.next_emitted(slice, i2 + 1)
                    && let (
                        IrOp::Store { acc: acc2, base: b2, offset: off2, value: val2, known: k2, .. },
                        IrOp::Store { acc: acc3, base: b3, offset: off3, value: val3, known: k3, .. },
                    ) = (self.f.inst(slice[i2]).op, self.f.inst(slice[i3]).op)
                    && b2 == b0
                    && b3 == b0
                    && acc2.space.0 == 0
                    && acc3.space.0 == 0
                    && acc2.bytes == 4
                    && acc3.bytes == 4
                    && acc2.big
                    && acc3.big
                    && is_fast_st(k2)
                    && is_fast_st(k3)
                    && i16::try_from(off2).is_ok()
                    && i16::try_from(off3).is_ok()
                    && let (VLoc::VReg(sv2), VLoc::VReg(sv3)) =
                        (self.scratch.locs[val2.0 as usize], self.scratch.locs[val3.0 as usize])
                {
                    self.push_op(enc_abcd(Op::FusedSt32be4V, sv0, sv1, sv2, sv3, u16::from(sb)));
                    let offs = u64::from(off0 as i16 as u16)
                        | (u64::from(off1 as i16 as u16) << 16)
                        | (u64::from(off2 as i16 as u16) << 32)
                        | (u64::from(off3 as i16 as u16) << 48);
                    self.code.push(offs);
                    return Some(i3 + 1);
                }
                self.push_op(enc_abcd(Op::FusedSt32be2V, sv0, sv1, sb, 0, 0));
                self.code.push(u64::from(off0 as u32) | (u64::from(off1 as u32) << 32));
                return Some(i1 + 1);
            }
        }

        // And32(v/acc_i, imm32) + Poll (uncounted with stop byte) -> FusedAnd32{Ai,Vi}PollUncounted
        if !self.setup.setup.layout.counts
            && self.setup.setup.layout.stop.is_some()
            && self.f.inst(v0).ty == Some(Type::I32)
            && let (IrOp::Bin(Bin::And, a, b), IrOp::Poll { exit }) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && let VLoc::VReg(dst) = self.scratch.locs[v0.0 as usize]
            && let Some((src, mask)) = self.const_val(b).map(|k| (a, k)).or_else(|| self.const_val(a).map(|k| (b, k)))
        {
            let cold_idx = self.add_cold_exit(Why::Deadline, exit);
            let stub = self.add_cold_stub(cold_idx);
            if self.live_acc_i == Some(src) {
                self.push_op(enc(Op::FusedAnd32AiPollUncounted, dst, 0, mask as u32));
            } else {
                let ss = self.ensure_vreg(src, SCRATCH_S0);
                self.push_op(enc(Op::FusedAnd32ViPollUncounted, dst, ss, mask as u32));
            }
            let w2 = self.code.len();
            self.code.push(0);
            self.fixups.push(Fixup::Lower32(w2, Target::ColdStub(stub)));
            self.live_acc_i = Some(v0);
            return Some(i1 + 1);
        }

        if !self.is_single_use(v0) {
            return None;
        }
        let ty0 = self.f.inst(v0).ty;
        let ty1 = self.f.inst(v1).ty;

        // Get32(r) + Fast Unmasked St32be(base, off, v0) -> FusedGet32St32beV (#1 bigram in P+!)
        if self.setup.space0_unmasked_32
            && ty0 == Some(Type::I32)
            && let (IrOp::Get(r), IrOp::Store { acc, base, offset, value, known, .. }) =
                (self.f.inst(v0).op, self.f.inst(v1).op)
            && value == v0
            && self.setup.reg_shadow[r.0 as usize].is_none()
            && self.setup.tuning.pinned[0] != Some(r)
            && self.setup.tuning.pinned[1] != Some(r)
            && acc.space.0 == 0
            && acc.bytes == 4
            && acc.big
            && i16::try_from(offset).is_ok()
            && let VLoc::VReg(sb) = self.scratch.locs[base.0 as usize]
        {
            let s0 = &self.setup.setup.guest.spaces[0];
            let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset;
            if reg_off <= u16::MAX as u32
                && (known == Known::Fast || (s0.open() && s0.protect.is_none() && s0.dirty.is_none()))
            {
                self.push_op(enc_lohi(Op::FusedGet32St32beV, 0, sb, reg_off as u16, offset as u16));
                return Some(i1 + 1);
            }
        }

        // Get32(r) + SExt(I32 -> I64, v0) -> FusedGet32Sext64
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I64)
            && let (IrOp::Get(r), IrOp::Cast(Cast::SExt, s)) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && s == v0
            && self.setup.reg_shadow[r.0 as usize].is_none()
            && self.setup.tuning.pinned[0] != Some(r)
            && self.setup.tuning.pinned[1] != Some(r)
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
        {
            let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset;
            self.push_op(enc(Op::FusedGet32Sext64, dst, 0, reg_off));
            self.live_acc_i = Some(v1);
            return Some(i1 + 1);
        }

        // Pointer chase: Ld32beChk(base, off0) -> Ld32beChk(v0, off1) -> FusedLd32beChkChase
        if self.setup.space0_unmasked_32
            && let (
                IrOp::Load { acc: acc0, base: b0, offset: off0, known: k0, exit: e0 },
                IrOp::Load { acc: acc1, base: b1, offset: off1, known: k1, exit: e1 },
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && b1 == v0
            && acc0.space.0 == 0
            && acc1.space.0 == 0
            && acc0.bytes == 4
            && acc1.bytes == 4
            && acc0.big
            && acc1.big
            && k0 == Known::Nothing
            && k1 == Known::Nothing
            && (ty0 == Some(Type::I32) || !acc0.signed)
            && (ty1 == Some(Type::I32) || !acc1.signed)
            && i16::try_from(off0).is_ok()
            && i16::try_from(off1).is_ok()
            && let (VLoc::VReg(sb), VLoc::VReg(dst1)) =
                (self.scratch.locs[b0.0 as usize], self.scratch.locs[v1.0 as usize])
        {
            let sp = &self.setup.setup.guest.spaces[0];
            if !sp.guarded && !sp.open() && sp.unaligned {
                let c0 = self.add_load_cold_exit(v0, acc0, b0, off0, k0, e0);
                let c1 = self.add_load_cold_exit(v1, acc1, v0, off1, k1, e1);
                self.push_op(enc_lohi(Op::FusedLd32beChkChase, dst1, sb, off0 as u16, off1 as u16));
                let p0 = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p0, c0));
                let p1 = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p1, c1));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // Get64(r) + FCut(v0) + Fast Unmasked St32be(base, off, v1) -> FusedGet64FcutSt32beV
        if self.setup.space0_unmasked_32
            && ty0 == Some(Type::I64)
            && let (IrOp::Get(r), IrOp::Cast(Cast::FCut, s)) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && s == v0
            && self.is_single_use(v1)
            && self.setup.reg_shadow[r.0 as usize].is_none()
            && self.setup.tuning.pinned[0] != Some(r)
            && self.setup.tuning.pinned[1] != Some(r)
            && let Some(i2) = self.next_emitted(slice, i1 + 1)
            && let IrOp::Store { acc, base, offset, value, known, .. } = self.f.inst(slice[i2]).op
            && value == v1
            && acc.space.0 == 0
            && acc.bytes == 4
            && acc.big
            && i16::try_from(offset).is_ok()
            && let VLoc::VReg(sb) = self.scratch.locs[base.0 as usize]
        {
            let s0 = &self.setup.setup.guest.spaces[0];
            let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset;
            if reg_off <= u16::MAX as u32
                && (known == Known::Fast || (s0.open() && s0.protect.is_none() && s0.dirty.is_none()))
            {
                self.push_op(enc_lohi(Op::FusedGet64FcutSt32beV, 0, sb, reg_off as u16, offset as u16));
                return Some(i2 + 1);
            }
        }

        // Get32(r) + And32/Add32(v0, imm16) -> FusedGet32And32Imm / FusedGet32Add32Imm
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I32)
            && let (IrOp::Get(r), IrOp::Bin(op @ (Bin::And | Bin::Add), a, b)) =
                (self.f.inst(v0).op, self.f.inst(v1).op)
            && self.setup.reg_shadow[r.0 as usize].is_none()
            && self.setup.tuning.pinned[0] != Some(r)
            && self.setup.tuning.pinned[1] != Some(r)
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
        {
            let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset;
            let other = if a == v0 {
                self.const_val(b)
            } else if b == v0 {
                self.const_val(a)
            } else {
                None
            };
            if reg_off <= u16::MAX as u32
                && let Some(imm) = other
            {
                if op == Bin::And && u16::try_from(imm as u32).is_ok() {
                    self.push_op(enc_lohi(Op::FusedGet32And32Imm, dst, 0, reg_off as u16, imm as u16));
                    self.live_acc_i = Some(v1);
                    return Some(i1 + 1);
                }
                if op == Bin::Add
                    && i16::try_from(imm as u32 as i32).is_ok()
                    && (self.setup.custom_ops.is_empty()
                        || !self.next_emitted(slice, i1 + 1).is_some_and(
                            |i2| matches!(self.f.inst(slice[i2]).op, IrOp::Bin(Bin::Add, x, y) if x == v1 || y == v1),
                        ))
                {
                    self.push_op(enc_lohi(Op::FusedGet32Add32Imm, dst, 0, reg_off as u16, imm as u16));
                    self.live_acc_i = Some(v1);
                    return Some(i1 + 1);
                }
            }
        }

        // Shl32(x, imm) + Or32(v0, y) -> FusedShl32Or32V
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I32)
            && let (IrOp::Bin(Bin::Shl, x, sh), IrOp::Bin(Bin::Or, a, b)) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && let Some(sh_k) = self.const_val(sh)
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
            && let Some(y) = if a == v0 {
                Some(b)
            } else if b == v0 {
                Some(a)
            } else {
                None
            }
            && self.const_val(y).is_none()
        {
            let sx = self.ensure_vreg(x, SCRATCH_S0);
            let sy = self.ensure_vreg(y, SCRATCH_S1);
            self.push_op(enc_abcd(Op::FusedShl32Or32V, dst, sx, sy, (sh_k & 31) as u8, 0));
            self.live_acc_i = Some(v1);
            return Some(i1 + 1);
        }

        // ShrU32(x, imm) + And32(v0, imm32) -> FusedShru32And32V
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I32)
            && let (IrOp::Bin(Bin::ShrU, x, sh), IrOp::Bin(Bin::And, a, b)) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && let Some(sh_k) = self.const_val(sh)
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
            && let Some(mask) = if a == v0 {
                self.const_val(b)
            } else if b == v0 {
                self.const_val(a)
            } else {
                None
            }
        {
            let sx = self.ensure_vreg(x, SCRATCH_S0);
            self.push_op(enc_abcd(Op::FusedShru32And32V, dst, sx, (sh_k & 31) as u8, 0, 0));
            self.code.push(mask as u32 as u64);
            self.live_acc_i = Some(v1);
            return Some(i1 + 1);
        }

        // Shl32(x, imm) + And32(v0, imm32) -> FusedShl32And32V
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I32)
            && let (IrOp::Bin(Bin::Shl, x, sh), IrOp::Bin(Bin::And, a, b)) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && let Some(sh_k) = self.const_val(sh)
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
            && let Some(mask) = if a == v0 {
                self.const_val(b)
            } else if b == v0 {
                self.const_val(a)
            } else {
                None
            }
        {
            let sx = self.ensure_vreg(x, SCRATCH_S0);
            self.push_op(enc_abcd(Op::FusedShl32And32V, dst, sx, (sh_k & 31) as u8, 0, 0));
            self.code.push(mask as u32 as u64);
            self.live_acc_i = Some(v1);
            return Some(i1 + 1);
        }

        // FMul32/FAdd32/FSub32 + FToF(F64, v0) -> FusedF{mul,add,sub}32ToF64 (NanRule::First)
        if self.setup.setup.guest.nan == NanRule::First
            && ty0 == Some(Type::I32)
            && ty1 == Some(Type::I64)
            && let (IrOp::Bin(op @ (Bin::FMul | Bin::FAdd | Bin::FSub), a, b), IrOp::Cast(Cast::FToF, s)) =
                (self.f.inst(v0).op, self.f.inst(v1).op)
            && s == v0
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
        {
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let sb = self.ensure_vreg(b, SCRATCH_S1);
            let iop = match op {
                Bin::FMul => Op::FusedFmul32ToF64,
                Bin::FAdd => Op::FusedFadd32ToF64,
                Bin::FSub => Op::FusedFsub32ToF64,
                _ => unreachable!(),
            };
            self.push_op(enc_abcd(iop, dst, sa, sb, 0, 0));
            self.live_acc_f = Some(v1);
            self.live_acc_i = None;
            return Some(i1 + 1);
        }

        // Cmp32(Eq/Ne, a, imm16) + Guard(v0) -> FusedGuardCmp32{Eq,Ne}Vi
        if self.i16_jumps_safe
            && let (IrOp::Cmp(op @ (Cmp::Eq | Cmp::Ne), a, b), IrOp::Guard { cond, exit }) =
                (self.f.inst(v0).op, self.f.inst(v1).op)
            && cond == v0
            && self.f.inst(a).ty == Some(Type::I32)
            && let Some((x, imm)) = self.const_val(b).map(|k| (a, k)).or_else(|| self.const_val(a).map(|k| (b, k)))
            && i16::try_from(imm as u32 as i32).is_ok()
        {
            let sx = self.ensure_vreg(x, SCRATCH_S0);
            let cold_idx = self.add_cold_exit(Why::Guard, exit);
            let stub = self.add_cold_stub(cold_idx);
            let iop = if op == Cmp::Eq { Op::FusedGuardCmp32EqVi } else { Op::FusedGuardCmp32NeVi };
            let at = self.code.len();
            self.push_op(enc_lohi(iop, sx, 0, imm as u16, 0));
            self.fixups.push(Fixup::Hi16(at, Target::ColdStub(stub)));
            return Some(i1 + 1);
        }

        // SExt(I32 -> I64, x) + Sub64(v0, imm32) -> FusedSext32Sub64Vi
        if ty0 == Some(Type::I64)
            && ty1 == Some(Type::I64)
            && let IrOp::Cast(Cast::SExt, x) = self.f.inst(v0).op
            && self.f.inst(x).ty == Some(Type::I32)
            && let IrOp::Bin(Bin::Sub, a, b) = self.f.inst(v1).op
            && a == v0
            && let Some(imm) = self.const_val(b)
            && i32::try_from(imm as i64).is_ok()
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
        {
            let sx = self.ensure_vreg(x, SCRATCH_S0);
            self.push_op(enc(Op::FusedSext32Sub64Vi, dst, sx, imm as i32 as u32));
            self.live_acc_i = Some(v1);
            return Some(i1 + 1);
        }

        // Add32(x, imm32 / y) + SExt(I32 -> I64, v0) -> FusedAdd32ViSext64 / FusedAdd32VvSext64
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I64)
            && let IrOp::Bin(Bin::Add, a, b) = self.f.inst(v0).op
            && let IrOp::Cast(Cast::SExt, s) = self.f.inst(v1).op
            && s == v0
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
        {
            if let Some(imm) = self.const_val(b) {
                let sa = self.ensure_vreg(a, SCRATCH_S0);
                self.push_op(enc(Op::FusedAdd32ViSext64, dst, sa, imm as u32));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
            if let Some(imm) = self.const_val(a) {
                let sb = self.ensure_vreg(b, SCRATCH_S0);
                self.push_op(enc(Op::FusedAdd32ViSext64, dst, sb, imm as u32));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let sb = self.ensure_vreg(b, SCRATCH_S1);
            self.push_op(enc_abcd(Op::FusedAdd32VvSext64, dst, sa, sb, 0, 0));
            self.live_acc_i = Some(v1);
            return Some(i1 + 1);
        }

        // Add32(x, y) + Fast Masked Load(32be or 8u, base=v0, off=0) -> FusedLd32beMaskReg / FusedLd8uMaskReg
        if ty0 == Some(Type::I32)
            && let IrOp::Bin(Bin::Add, a, b) = self.f.inst(v0).op
            && self.const_val(a).is_none()
            && self.const_val(b).is_none()
            && let IrOp::Load { acc, base, offset: 0, known, .. } = self.f.inst(v1).op
            && base == v0
            && acc.space.0 == 0
            && self.setup.space0_masked_32
            && (known == Known::Fast || self.setup.setup.guest.spaces[0].open())
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
        {
            let iop = match (acc.bytes, acc.big, acc.signed, ty1) {
                (4, true, _, Some(Type::I32)) | (4, true, false, _) => Some(Op::FusedLd32beMaskReg),
                (1, _, false, _) => Some(Op::FusedLd8uMaskReg),
                _ => None,
            };
            if let Some(iop) = iop {
                let sa = self.ensure_vreg(a, SCRATCH_S0);
                let sb = self.ensure_vreg(b, SCRATCH_S1);
                self.push_op(enc_abcd(iop, dst, sa, sb, 0, 0));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // Fast Space 0 Load32Be + FWiden -> FusedLd32be(Mask)FwidenV
        if let IrOp::Load { acc, base, offset, known, .. } = self.f.inst(v0).op
            && acc.space.0 == 0
            && acc.bytes == 4
            && acc.big
            && (self.setup.space0_unmasked_32 || self.setup.space0_masked_32)
            && (known == Known::Fast
                || (known == Known::Address && !self.setup.setup.guest.spaces[0].guarded)
                || self.setup.setup.guest.spaces[0].open())
            && let IrOp::Cast(Cast::FWiden, a) = self.f.inst(v1).op
            && a == v0
            && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
        {
            let sb = self.ensure_vreg(base, SCRATCH_S0);
            let op = if self.setup.space0_masked_32 { Op::FusedLd32beMaskFwidenV } else { Op::FusedLd32beFwidenV };
            self.push_op(enc(op, dst, sb, offset as u32));
            self.live_acc_f = Some(v1);
            self.live_acc_i = None;
            return Some(i1 + 1);
        }

        // Checked Unmasked Ld8uChk(b0, off0) + St8Chk(b1, off1, v0) -> FusedLd8uChkSt8Chk
        if self.setup.space0_unmasked_32
            && let (
                IrOp::Load { acc: acc0, base: b0, offset: off0, known: k0, exit: e0 },
                IrOp::Store { acc: acc1, base: b1, offset: off1, value: val1, known: k1, exit: e1 },
            ) = (self.f.inst(v0).op, self.f.inst(v1).op)
            && val1 == v0
            && acc0.space.0 == 0
            && acc1.space.0 == 0
            && acc0.bytes == 1
            && !acc0.signed
            && acc1.bytes == 1
            && k0 == Known::Nothing
            && k1 == Known::Nothing
            && i8::try_from(off0).is_ok()
            && i8::try_from(off1).is_ok()
            && let (VLoc::VReg(sb0), VLoc::VReg(sb1)) =
                (self.scratch.locs[b0.0 as usize], self.scratch.locs[b1.0 as usize])
        {
            let sp = &self.setup.setup.guest.spaces[0];
            if !sp.guarded
                && !sp.open()
                && sp.unaligned
                && sp.protect.is_none_or(|p| p.shift >= 3)
                && sp.dirty.is_none_or(|d| d.shift >= 3)
            {
                let c0 = self.add_load_cold_exit(v0, acc0, b0, off0, k0, e0);
                self.cold[c0].dst_loc_kind = LOC_ACC_I;
                self.cold[c0].dst_slot = 0;
                let c1 = self.add_cold_exit(Why::Slow(acc1), e1);
                let (bk, bs) = self.cold_loc(b1);
                let c = &mut self.cold[c1];
                c.space_id = 0;
                c.bytes = 1;
                c.big = 0;
                c.base_loc_kind = bk;
                c.base_slot = bs;
                c.val_loc_kind = LOC_ACC_I;
                c.val_slot = 0;
                c.offset = off1;
                c.known = k1 as u8;
                self.push_op(enc_abcd(Op::FusedLd8uChkSt8Chk, sb0, sb1, off0 as i8 as u8, off1 as i8 as u8, 0));
                let p0 = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p0, c0));
                let p1 = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p1, c1));
                self.live_acc_i = None;
                return Some(i1 + 1);
            }
        }

        // FCut + Fast Space 0 Store32Be (or 2 consecutive FCut + Store32Be to same VReg base!)
        if let IrOp::Cast(Cast::FCut, src) = self.f.inst(v0).op
            && let IrOp::Store { acc, base, offset, value, known, .. } = self.f.inst(v1).op
            && value == v0
            && acc.space.0 == 0
            && acc.bytes == 4
            && acc.big
            && (self.setup.space0_unmasked_32 || self.setup.space0_masked_32)
            && {
                let s0 = &self.setup.setup.guest.spaces[0];
                known == Known::Fast || (s0.open() && s0.protect.is_none() && s0.dirty.is_none())
            }
        {
            if self.setup.space0_unmasked_32
                && let (VLoc::VReg(sa0), VLoc::VReg(sb)) =
                    (self.scratch.locs[src.0 as usize], self.scratch.locs[base.0 as usize])
                && let Some(i2) = self.next_emitted(slice, i1 + 1)
                && let Some(i3) = self.next_emitted(slice, i2 + 1)
                && self.is_single_use(slice[i2])
                && let IrOp::Cast(Cast::FCut, src1) = self.f.inst(slice[i2]).op
                && let IrOp::Store { acc: acc1, base: base1, offset: off1, value: val1, known: k1, .. } =
                    self.f.inst(slice[i3]).op
                && val1 == slice[i2]
                && base1 == base
                && acc1.space.0 == 0
                && acc1.bytes == 4
                && acc1.big
                && {
                    let s0 = &self.setup.setup.guest.spaces[0];
                    k1 == Known::Fast || (s0.open() && s0.protect.is_none() && s0.dirty.is_none())
                }
                && let VLoc::VReg(sa1) = self.scratch.locs[src1.0 as usize]
            {
                self.push_op(enc_abcd(Op::FusedFcutSt32be2V, sa0, sa1, sb, 0, 0));
                self.code.push(u64::from(offset as u32) | (u64::from(off1 as u32) << 32));
                return Some(i3 + 1);
            }
            let sa = self.ensure_vreg(src, SCRATCH_S0);
            let sb = self.ensure_vreg(base, SCRATCH_S1);
            let op = if self.setup.space0_masked_32 { Op::FusedFcutSt32beMaskV } else { Op::FusedFcutSt32beV };
            self.push_op(enc(op, sa, sb, offset as u32));
            return Some(i1 + 1);
        }

        // Fast Space 0 Load32Be + Add32 (in-place accumulate) -> FusedLd32be(Mask)Add32V
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I32)
            && let IrOp::Load { acc, base, offset, known, .. } = self.f.inst(v0).op
            && acc.space.0 == 0
            && acc.bytes == 4
            && acc.big
            && (self.setup.space0_unmasked_32 || self.setup.space0_masked_32)
            && (known == Known::Fast
                || (known == Known::Address && !self.setup.setup.guest.spaces[0].guarded)
                || self.setup.setup.guest.spaces[0].open())
            && let IrOp::Bin(Bin::Add, a, b) = self.f.inst(v1).op
        {
            let other = if a == v0 {
                Some(b)
            } else if b == v0 {
                Some(a)
            } else {
                None
            };
            if let Some(acc_v) = other
                && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
                && self.scratch.locs[acc_v.0 as usize] == VLoc::VReg(dst)
            {
                let sb = self.ensure_vreg(base, SCRATCH_S0);
                let op = if self.setup.space0_masked_32 { Op::FusedLd32beMaskAdd32V } else { Op::FusedLd32beAdd32V };
                self.push_op(enc(op, dst, sb, offset as u32));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // shl.32(x, imm) + add.32(v0, y) -> FusedShl32Add32V
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I32)
            && let IrOp::Bin(Bin::Shl, x, sh) = self.f.inst(v0).op
            && let Some(sh_c) = self.const_val(sh)
            && let IrOp::Bin(Bin::Add, a, b) = self.f.inst(v1).op
        {
            let other = if a == v0 {
                Some(b)
            } else if b == v0 {
                Some(a)
            } else {
                None
            };
            if let Some(y) = other
                && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
            {
                let sx = self.ensure_vreg(x, SCRATCH_S0);
                let sy = self.ensure_vreg(y, SCRATCH_S1);
                self.push_op(enc_abcd(Op::FusedShl32Add32V, dst, sx, sy, (sh_c & 31) as u8, 0));
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        // rotr.32(x, imm) + and.32(v0, mask) -> FusedRotr32And32Vi
        if ty0 == Some(Type::I32)
            && ty1 == Some(Type::I32)
            && let IrOp::Bin(Bin::Rotr, x, sh) = self.f.inst(v0).op
            && let Some(sh_c) = self.const_val(sh)
            && let IrOp::Bin(Bin::And, a, b) = self.f.inst(v1).op
        {
            let mask_val = if a == v0 {
                self.const_val(b)
            } else if b == v0 {
                self.const_val(a)
            } else {
                None
            };
            if let Some(mask) = mask_val
                && let VLoc::VReg(dst) = self.scratch.locs[v1.0 as usize]
            {
                let sx = self.ensure_vreg(x, SCRATCH_S0);
                self.push_op(enc(Op::FusedRotr32And32Vi, dst, sx, (sh_c & 31) as u32));
                self.code.push(mask as u32 as u64);
                self.live_acc_i = Some(v1);
                return Some(i1 + 1);
            }
        }

        None
    }

    /// Fast check whether `(v0, v1)` could be fused by `try_builtin_fusion`.
    pub(super) fn would_fuse_pair(&self, v0: Value, v1: Value) -> bool {
        matches!(
            (self.f.inst(v0).op, self.f.inst(v1).op),
            (
                IrOp::Get(_),
                IrOp::Get(_)
                    | IrOp::Store { .. }
                    | IrOp::Load { .. }
                    | IrOp::Check { ask: Ask::Address, .. }
                    | IrOp::Cast(Cast::FCut | Cast::SExt, _)
                    | IrOp::Bin(Bin::And | Bin::Add, ..)
            ) | (IrOp::Bin(Bin::Add | Bin::Sub, ..), IrOp::Bin(Bin::Add | Bin::Sub, ..))
                | (IrOp::Bin(Bin::Add, ..), IrOp::Cast(Cast::SExt, _))
                | (IrOp::Bin(Bin::Add, ..), IrOp::Load { .. })
                | (IrOp::Bin(Bin::And, ..), IrOp::Poll { .. })
                | (IrOp::Bin(Bin::Shl, ..), IrOp::Bin(Bin::Add | Bin::Or | Bin::And, ..))
                | (IrOp::Bin(Bin::ShrU | Bin::Rotr, ..), IrOp::Bin(Bin::And, ..))
                | (IrOp::Bin(Bin::FMul | Bin::FAdd | Bin::FSub, ..), IrOp::Cast(Cast::FToF, _))
                | (IrOp::Cast(Cast::SExt, _), IrOp::Bin(Bin::Sub, ..))
                | (
                    IrOp::Load { .. },
                    IrOp::Cast(Cast::FWiden, _) | IrOp::Bin(Bin::Add | Bin::Sub, ..) | IrOp::Load { .. }
                )
                | (IrOp::Cast(Cast::FCut, _), IrOp::Store { .. })
                | (IrOp::Store { .. }, IrOp::Store { .. })
                | (IrOp::Check { ask: Ask::Address, .. }, IrOp::Check { ask: Ask::Tables, .. } | IrOp::Load { .. })
                | (IrOp::Cmp(Cmp::Eq | Cmp::Ne, ..), IrOp::Guard { .. })
                | (IrOp::Tick(_), IrOp::Poll { .. })
        )
    }

    /// True when `v` is single-use and its sole consumer is guaranteed to read `live_acc_i` directly
    /// without needing `vregs[v]` (eliminates dead `vregs` stores & Apple Silicon store-to-load stalls!).
    pub(super) fn can_output_acc_i_only(
        &self,
        v: Value,
        next_v: Option<Value>,
        fused_cmp_val: Option<Value>,
        fused_pre_cmp: Option<Value>,
        pending_tick: u32,
        term: &Term,
    ) -> bool {
        if !self.is_single_use(v) {
            return false;
        }
        if matches!(self.scratch.locs[v.0 as usize], VLoc::VReg(s) if s < self.setup.shadow_count) {
            return false;
        }
        if let IrOp::Get(r) = self.f.inst(v).op
            && self.setup.reg_shadow[r.0 as usize].is_some()
        {
            return false;
        }
        match next_v {
            Some(nv) => {
                let ninst = self.f.inst(nv);
                match ninst.op {
                    IrOp::Guard { cond, .. } => cond == v,
                    IrOp::Bin(op, a, b) if ninst.ty == Some(Type::I32) => {
                        let other = if a == v {
                            b
                        } else if b == v {
                            a
                        } else {
                            return false;
                        };
                        if matches!(self.scratch.locs[other.0 as usize], VLoc::Const(_)) {
                            matches!(op, Bin::Add | Bin::And | Bin::Or)
                        } else if matches!(self.scratch.locs[other.0 as usize], VLoc::VReg(_)) {
                            op == Bin::Add
                        } else {
                            false
                        }
                    }
                    IrOp::Store { acc, base, value, known, .. }
                        if value == v
                            && acc.space.0 == 0
                            && acc.bytes == 4
                            && acc.big
                            && (self.setup.space0_unmasked_32 || self.setup.space0_masked_32) =>
                    {
                        let s0 = &self.setup.setup.guest.spaces[0];
                        let is_fast = known == Known::Fast || (s0.open() && s0.protect.is_none() && s0.dirty.is_none());
                        let is_dirty_unm = known == Known::Address
                            && self.setup.space0_unmasked_32
                            && !s0.guarded
                            && s0.protect.is_none()
                            && s0.dirty.is_some_and(|d| d.shift >= 3);
                        let is_unm_chk = self.setup.space0_unmasked_32
                            && !s0.guarded
                            && s0.unaligned
                            && s0.protect.is_none_or(|p| p.shift >= 3)
                            && s0.dirty.is_none_or(|d| d.shift >= 3);
                        let is_mask_chk = self.setup.space0_masked_32 && s0.open() && !s0.guarded;
                        let bl = self.scratch.locs[base.0 as usize];
                        if is_fast || is_dirty_unm {
                            matches!(bl, VLoc::VReg(_) | VLoc::Pin0 | VLoc::Pin1)
                        } else if is_unm_chk {
                            matches!(bl, VLoc::VReg(_) | VLoc::Pin0)
                        } else {
                            is_mask_chk && matches!(bl, VLoc::VReg(_))
                        }
                    }
                    _ => false,
                }
            }
            None => {
                if fused_pre_cmp.is_some() {
                    return false;
                }
                if let Some(cv) = fused_cmp_val {
                    if let IrOp::Cmp(cmp_op, ca, cb) = self.f.inst(cv).op
                        && ca == v
                        && self.f.inst(ca).ty == Some(Type::I32)
                        && pending_tick <= 255
                        && matches!(cmp_op, Cmp::Eq | Cmp::Ne | Cmp::SLt | Cmp::SLe)
                        && let Some(imm) = self.const_val(cb)
                    {
                        return i16::try_from(imm as u32 as i32).is_ok();
                    }
                    return false;
                }
                matches!(term, Term::Branch(cond, ..) if *cond == v)
            }
        }
    }

    /// True when `v` is single-use and its sole consumer is a fast Space 0 FP store reading `live_acc_f` directly.
    pub(super) fn can_output_acc_f_only(&self, v: Value, next_v: Option<Value>) -> bool {
        if !self.is_single_use(v) {
            return false;
        }
        if matches!(self.scratch.locs[v.0 as usize], VLoc::VReg(s) if s < self.setup.shadow_count) {
            return false;
        }
        if let IrOp::Get(r) = self.f.inst(v).op
            && self.setup.reg_shadow[r.0 as usize].is_some()
        {
            return false;
        }
        let Some(nv) = next_v else { return false };
        if let IrOp::Store { acc, base, value, known, .. } = self.f.inst(nv).op
            && value == v
            && acc.space.0 == 0
            && acc.big
            && matches!(acc.bytes, 4 | 8)
            && (self.setup.space0_unmasked_32 || self.setup.space0_masked_32)
        {
            let s0 = &self.setup.setup.guest.spaces[0];
            let is_fast = known == Known::Fast || (s0.open() && s0.protect.is_none() && s0.dirty.is_none());
            let is_dirty_unm = known == Known::Address
                && self.setup.space0_unmasked_32
                && !s0.guarded
                && s0.protect.is_none()
                && s0.dirty.is_some_and(|d| d.shift >= 3);
            let is_unm_chk = self.setup.space0_unmasked_32
                && !s0.guarded
                && s0.unaligned
                && s0.protect.is_none_or(|p| p.shift >= 3)
                && s0.dirty.is_none_or(|d| d.shift >= 3);
            let bl = self.scratch.locs[base.0 as usize];
            if is_fast {
                return matches!(
                    (self.setup.space0_masked_32, acc.bytes, bl),
                    (false, 4 | 8, VLoc::VReg(_) | VLoc::Pin0)
                        | (true, 4, VLoc::VReg(_))
                        | (true, 8, VLoc::VReg(_) | VLoc::Pin0)
                );
            }
            if is_dirty_unm || is_unm_chk {
                return matches!(bl, VLoc::VReg(_));
            }
            return false;
        }
        false
    }
}
