//! Guest memory accesses, merged checks, control-flow terminators, and parallel edge moves.

use super::*;

impl Lowerer<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn add_load_cold_exit(
        &mut self,
        v: Value,
        acc: Access,
        base: Value,
        offset: i32,
        known: Known,
        exit: Snap,
    ) -> usize {
        let s = &self.setup.setup.guest.spaces[acc.space.0 as usize];
        let ty = self.f.inst(v).ty.unwrap();
        let why = if acc.bytes == 16 {
            Why::Guard
        } else if s.guarded && known != Known::Nothing && self.setup.quick.leave_on_fault {
            Why::Fault
        } else {
            Why::Slow(acc)
        };
        let cold_idx = self.add_cold_exit(why, exit);
        let (bk, bs) = self.cold_loc(base);
        let (dst_loc_kind, dst_slot) = if ty == Type::V128 {
            (LOC_VEC, u16::from(self.vec_dst(v)))
        } else {
            (LOC_VREG, u16::from(self.vreg_dst(v)))
        };
        let c = &mut self.cold[cold_idx];
        c.space_id = acc.space.0;
        c.bytes = acc.bytes;
        c.big = u8::from(acc.big);
        c.signed_ext = u8::from(acc.signed);
        c.dst_ty = Self::ty_code(ty);
        c.dst_loc_kind = dst_loc_kind;
        c.dst_slot = dst_slot;
        c.base_loc_kind = bk;
        c.base_slot = bs;
        c.offset = offset;
        c.known = known as u8;
        c.is_fault_exit = u8::from(why == Why::Fault);
        cold_idx
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_load(
        &mut self,
        v: Value,
        ty: Type,
        acc: Access,
        base: Value,
        offset: i32,
        known: Known,
        exit: Snap,
        to_acc_i: bool,
        to_acc_f: bool,
    ) {
        let s = &self.setup.setup.guest.spaces[acc.space.0 as usize];
        let is_fast = known == Known::Fast || (known == Known::Address && !s.guarded) || (s.open() || s.flat());

        if is_fast && acc.space.0 == 0 && acc.bytes <= 8 {
            let dst = self.vreg_dst(v);
            let bl = self.scratch.locs[base.0 as usize];

            // 1. Flat 64-bit fast load
            if self.setup.space0_flat && !acc.big {
                let sb = self.ensure_vreg(base, SCRATCH_S0);
                let iop = match (acc.bytes, acc.signed, ty) {
                    (1, false, _) => Some(Op::Ld8uFlatVV),
                    (1, true, Type::I64) => Some(Op::Ld8sFlatVV),
                    (2, false, _) => Some(Op::Ld16leUFlatVV),
                    (2, true, Type::I64) => Some(Op::Ld16leSFlatVV),
                    (4, false, _) => Some(Op::Ld32leUFlatVV),
                    (4, true, Type::I64) => Some(Op::Ld32leSFlatVV),
                    (8, _, _) => Some(Op::Ld64leFlatVV),
                    _ => None,
                };
                if let Some(iop) = iop {
                    self.push_op(enc(iop, dst, sb, offset as u32));
                    self.live_acc_i = Some(v);
                    return;
                }
            }

            // 2. Unmasked / biased 32-bit Space 0 fast load
            if self.setup.space0_unmasked_32 && (ty == Type::I32 || !acc.signed || acc.bytes == 8) {
                if to_acc_f && acc.big && matches!(acc.bytes, 4 | 8) {
                    if bl == VLoc::Pin0 {
                        let iop = if acc.bytes == 8 { Op::Ld64beP0F } else { Op::Ld32beP0F };
                        self.push_op(enc(iop, 0, 0, offset as u32));
                        self.live_acc_f = Some(v);
                        return;
                    }
                    if matches!(bl, VLoc::VReg(_)) {
                        let iop = if acc.bytes == 8 { Op::Ld64beVF } else { Op::Ld32beVF };
                        self.push_op(enc(iop, 0, self.vreg_dst(base), offset as u32));
                        self.live_acc_f = Some(v);
                        return;
                    }
                }
                if acc.bytes == 8 && acc.big && bl == VLoc::Pin0 {
                    self.push_op(enc(Op::Ld64beP0V, dst, 0, offset as u32));
                    self.live_acc_i = Some(v);
                    return;
                }
                if acc.bytes == 4 && acc.big {
                    if bl == VLoc::Pin0 {
                        let iop = if to_acc_i { Op::Ld32beP0A } else { Op::Ld32beP0V };
                        self.push_op(enc(iop, dst, 0, offset as u32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if bl == VLoc::Pin1 {
                        let iop = if to_acc_i { Op::Ld32beP1A } else { Op::Ld32beP1V };
                        self.push_op(enc(iop, dst, 0, offset as u32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if self.live_acc_i == Some(base) {
                        let iop = if to_acc_i { Op::Ld32beAA } else { Op::Ld32beAV };
                        self.push_op(enc(iop, dst, 0, offset as u32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                }
                let iop = match (acc.bytes, acc.big, acc.signed, to_acc_i) {
                    (1, _, false, true) => Some(Op::Ld8uVA),
                    (1, _, false, false) => Some(Op::Ld8uVV),
                    (1, _, true, _) if ty == Type::I32 => Some(Op::Ld8sVV),
                    (2, false, false, _) => Some(Op::Ld16leUVV),
                    (2, false, true, _) if ty == Type::I32 => Some(Op::Ld16leSVV),
                    (2, true, false, _) => Some(Op::Ld16beUVV),
                    (2, true, true, _) if ty == Type::I32 => Some(Op::Ld16beSVV),
                    (4, false, _, true) if ty == Type::I32 || !acc.signed => Some(Op::Ld32leVA),
                    (4, false, _, false) if ty == Type::I32 || !acc.signed => Some(Op::Ld32leVV),
                    (4, true, _, true) if ty == Type::I32 || !acc.signed => Some(Op::Ld32beVA),
                    (4, true, _, false) if ty == Type::I32 || !acc.signed => Some(Op::Ld32beVV),
                    (8, false, _, _) => Some(Op::Ld64leVV),
                    (8, true, _, _) => Some(Op::Ld64beVV),
                    _ => None,
                };
                if let Some(iop) = iop {
                    let sb = self.ensure_vreg(base, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sb, offset as u32));
                    self.live_acc_i = Some(v);
                    return;
                }
            }

            // 3. Masked 32-bit Space 0 fast load
            if self.setup.space0_masked_32 && (ty == Type::I32 || !acc.signed || acc.bytes == 8) {
                if to_acc_f && acc.big && matches!(acc.bytes, 4 | 8) {
                    if acc.bytes == 8 && bl == VLoc::Pin0 {
                        self.push_op(enc(Op::Ld64beMaskP0F, 0, 0, offset as u32));
                        self.live_acc_f = Some(v);
                        return;
                    }
                    if matches!(bl, VLoc::VReg(_)) {
                        let iop = if acc.bytes == 8 { Op::Ld64beMaskVF } else { Op::Ld32beMaskVF };
                        self.push_op(enc(iop, 0, self.vreg_dst(base), offset as u32));
                        self.live_acc_f = Some(v);
                        return;
                    }
                }
                if acc.bytes == 4 && acc.big {
                    if bl == VLoc::Pin0 {
                        let iop = if to_acc_i { Op::Ld32beMaskP0A } else { Op::Ld32beMaskP0V };
                        self.push_op(enc(iop, dst, 0, offset as u32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if bl == VLoc::Pin1 {
                        let iop = if to_acc_i { Op::Ld32beMaskP1A } else { Op::Ld32beMaskP1V };
                        self.push_op(enc(iop, dst, 0, offset as u32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if to_acc_i && self.live_acc_i == Some(base) {
                        self.push_op(enc(Op::Ld32beMaskAA, 0, 0, offset as u32));
                        self.live_acc_i = Some(v);
                        return;
                    }
                }
                let iop = match (acc.bytes, acc.big, acc.signed, to_acc_i) {
                    (1, _, false, true) => Some(Op::Ld8uMaskVA),
                    (1, _, false, false) => Some(Op::Ld8uMaskVV),
                    (1, _, true, _) if ty == Type::I32 => Some(Op::Ld8sMaskVV),
                    (2, true, false, _) => Some(Op::Ld16beUMaskVV),
                    (2, true, true, _) if ty == Type::I32 => Some(Op::Ld16beSMaskVV),
                    (4, true, _, true) if ty == Type::I32 || !acc.signed => Some(Op::Ld32beMaskVA),
                    (4, true, _, false) if ty == Type::I32 || !acc.signed => Some(Op::Ld32beMaskVV),
                    (8, true, _, _) => Some(Op::Ld64beMaskVV),
                    _ => None,
                };
                if let Some(iop) = iop {
                    let sb = self.ensure_vreg(base, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sb, offset as u32));
                    self.live_acc_i = Some(v);
                    return;
                }
            }

            // 4. HostWords fast big-endian loads (1, 2, 4, 8 bytes)
            if self.setup.space0_hw_biased && s.addr == Type::I64 {
                if acc.bytes == 4 && acc.big && bl == VLoc::Pin0 {
                    let iop = if acc.signed && ty == Type::I64 { Op::Ld32beHwSP0V } else { Op::Ld32beHwP0V };
                    self.push_op(enc(iop, dst, 0, offset as u32));
                    self.live_acc_i = Some(v);
                    return;
                }
                let iop = match (acc.bytes, acc.big, acc.signed, ty) {
                    (1, _, false, _) => Some(Op::Ld8uHwVV),
                    (1, _, true, Type::I64) => Some(Op::Ld8sHwVV),
                    (2, true, false, _) => Some(Op::Ld16beUHwVV),
                    (2, true, true, Type::I64) => Some(Op::Ld16beSHwVV),
                    (4, true, false, _) => Some(Op::Ld32beHwVV),
                    (4, true, true, Type::I64) => Some(Op::Ld32beHwSVV),
                    (4, true, true, Type::I32) => Some(Op::Ld32beHwVV),
                    (8, true, _, Type::I64) => Some(Op::Ld64beHwVV),
                    _ => None,
                };
                if let Some(iop) = iop {
                    let sb = self.ensure_vreg(base, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sb, offset as u32));
                    self.live_acc_i = Some(v);
                    return;
                }
            }
        }

        // General / checked / slow / vector load.
        let cold_idx = self.add_load_cold_exit(v, acc, base, offset, known, exit);

        // Inline preserve_none checked loads for Space 0 (unmasked 32-bit, HostWords, or masked 32-bit): zero C call on fast path!
        if acc.space.0 == 0 && !s.guarded && acc.bytes <= 8 && ty != Type::V128 {
            if self.setup.space0_unmasked_32 && s.unaligned && (ty == Type::I32 || !acc.signed || acc.bytes == 8) {
                let bl = self.scratch.locs[base.0 as usize];
                if to_acc_f && acc.big && matches!(acc.bytes, 4 | 8) && matches!(bl, VLoc::VReg(_)) {
                    let sb = self.vreg_dst(base);
                    let iop = if acc.bytes == 8 { Op::Ld64beChkF } else { Op::Ld32beChkF };
                    self.cold[cold_idx].dst_loc_kind = LOC_ACC_F;
                    self.cold[cold_idx].dst_slot = 0;
                    self.push_op(enc(iop, 0, sb, offset as u32));
                    let p = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((p, cold_idx));
                    self.live_acc_f = Some(v);
                    return;
                }
                if acc.bytes == 4 && acc.big && (ty == Type::I32 || !acc.signed) {
                    if bl == VLoc::Pin0 {
                        let dst = self.vreg_dst(v);
                        let iop = if to_acc_i {
                            self.cold[cold_idx].dst_loc_kind = LOC_ACC_I;
                            self.cold[cold_idx].dst_slot = 0;
                            Op::Ld32beChkP0ToA
                        } else {
                            Op::Ld32beChkP0
                        };
                        self.push_op(enc(iop, dst, 0, offset as u32));
                        let p = self.code.len();
                        self.code.push(0);
                        self.cold_patches.push((p, cold_idx));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if bl == VLoc::Pin1 {
                        let dst = self.vreg_dst(v);
                        let iop = if to_acc_i {
                            self.cold[cold_idx].dst_loc_kind = LOC_ACC_I;
                            self.cold[cold_idx].dst_slot = 0;
                            Op::Ld32beChkP1ToA
                        } else {
                            Op::Ld32beChkP1
                        };
                        self.push_op(enc(iop, dst, 0, offset as u32));
                        let p = self.code.len();
                        self.code.push(0);
                        self.cold_patches.push((p, cold_idx));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if self.live_acc_i == Some(base) && !to_acc_i {
                        let dst = self.vreg_dst(v);
                        self.cold[cold_idx].base_loc_kind = LOC_ACC_I;
                        self.cold[cold_idx].base_slot = 0;
                        self.push_op(enc(Op::Ld32beChkA, dst, 0, offset as u32));
                        let p = self.code.len();
                        self.code.push(0);
                        self.cold_patches.push((p, cold_idx));
                        self.live_acc_i = Some(v);
                        return;
                    }
                    if to_acc_i && matches!(bl, VLoc::VReg(_)) {
                        let sb = self.vreg_dst(base);
                        self.cold[cold_idx].dst_loc_kind = LOC_ACC_I;
                        self.cold[cold_idx].dst_slot = 0;
                        self.push_op(enc(Op::Ld32beChkToA, 0, sb, offset as u32));
                        let p = self.code.len();
                        self.code.push(0);
                        self.cold_patches.push((p, cold_idx));
                        self.live_acc_i = Some(v);
                        return;
                    }
                }
                let iop = match (acc.bytes, acc.big, acc.signed) {
                    (1, _, false) => Some(Op::Ld8uChk),
                    (1, _, true) if ty == Type::I32 => Some(Op::Ld8sChk),
                    (2, true, false) => Some(Op::Ld16beUChk),
                    (2, true, true) if ty == Type::I32 => Some(Op::Ld16beSChk),
                    (4, true, _) if ty == Type::I32 || !acc.signed => Some(Op::Ld32beChk),
                    (8, true, _) => Some(Op::Ld64beChk),
                    _ => None,
                };
                if let Some(iop) = iop {
                    let dst = self.vreg_dst(v);
                    let sb = self.ensure_vreg(base, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sb, offset as u32));
                    let p = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((p, cold_idx));
                    self.live_acc_i = Some(v);
                    return;
                }
            }
            if self.setup.space0_hw_biased && s.addr == Type::I64 && !s.unaligned {
                let iop = match (acc.bytes, acc.big, acc.signed, ty) {
                    (1, _, false, _) => Some(Op::Ld8uHwChk),
                    (1, _, true, Type::I64) => Some(Op::Ld8sHwChk),
                    (2, true, false, _) => Some(Op::Ld16beUHwChk),
                    (2, true, true, Type::I64) => Some(Op::Ld16beSHwChk),
                    (4, true, false, _) => Some(Op::Ld32beHwChk),
                    (4, true, true, Type::I64) => Some(Op::Ld32beHwSChk),
                    (4, true, true, Type::I32) => Some(Op::Ld32beHwChk),
                    (8, true, _, Type::I64) => Some(Op::Ld64beHwChk),
                    _ => None,
                };
                if let Some(iop) = iop {
                    let dst = self.vreg_dst(v);
                    let sb = self.ensure_vreg(base, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sb, offset as u32));
                    let p = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((p, cold_idx));
                    self.live_acc_i = Some(v);
                    return;
                }
            }
            if self.setup.space0_masked_32 && s.unaligned {
                let iop = match (acc.bytes, acc.big, acc.signed, ty) {
                    (1, _, false, _) => Some(Op::Ld8uMaskChk),
                    (4, true, _, Type::I32) | (4, true, false, _) => Some(Op::Ld32beMaskChk),
                    (8, true, _, Type::I64) => Some(Op::Ld64beMaskChk),
                    _ => None,
                };
                if let Some(iop) = iop {
                    let dst = self.vreg_dst(v);
                    let sb = self.ensure_vreg(base, SCRATCH_S0);
                    self.push_op(enc(iop, dst, sb, offset as u32));
                    let p = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((p, cold_idx));
                    self.live_acc_i = Some(v);
                    return;
                }
            }
        }

        self.push_op(enc(Op::LoadGeneral, 0, 0, 0));
        let p = self.code.len();
        self.code.push(0);
        self.cold_patches.push((p, cold_idx));
        self.live_acc_i = if ty != Type::V128 { Some(v) } else { None };
        self.live_acc_f = None;
    }

    pub(super) fn emit_store(&mut self, acc: Access, base: Value, offset: i32, value: Value, known: Known, exit: Snap) {
        let s = &self.setup.setup.guest.spaces[acc.space.0 as usize];
        let is_fast = known == Known::Fast || ((s.open() || s.flat()) && s.protect.is_none() && s.dirty.is_none());

        if is_fast && acc.space.0 == 0 && acc.bytes <= 8 {
            let bl = self.scratch.locs[base.0 as usize];
            let vl = self.scratch.locs[value.0 as usize];

            // 1. Flat 64-bit fast store
            if self.setup.space0_flat && !acc.big {
                let sb = self.ensure_vreg(base, SCRATCH_S0);
                let sv = self.ensure_vreg(value, SCRATCH_S1);
                let iop = match acc.bytes {
                    1 => Op::St8FlatVV,
                    2 => Op::St16leFlatVV,
                    4 => Op::St32leFlatVV,
                    8 => Op::St64leFlatVV,
                    _ => unreachable!(),
                };
                self.push_op(enc(iop, sv, sb, offset as u32));
                return;
            }

            // 2. Unmasked / biased 32-bit Space 0 fast store
            if self.setup.space0_unmasked_32 {
                if self.live_acc_f == Some(value) && acc.big && matches!(acc.bytes, 4 | 8) {
                    if bl == VLoc::Pin0 {
                        let iop = if acc.bytes == 8 { Op::St64beP0F } else { Op::St32beP0F };
                        self.push_op(enc(iop, 0, 0, offset as u32));
                        return;
                    }
                    if matches!(bl, VLoc::VReg(_)) {
                        let iop = if acc.bytes == 8 { Op::St64beVF } else { Op::St32beVF };
                        self.push_op(enc(iop, 0, self.vreg_dst(base), offset as u32));
                        return;
                    }
                }
                if acc.bytes == 8 && acc.big && bl == VLoc::Pin0 {
                    let sv = self.ensure_vreg(value, SCRATCH_S1);
                    self.push_op(enc(Op::St64beP0V, sv, 0, offset as u32));
                    return;
                }
                if acc.bytes == 4 && acc.big {
                    if bl == VLoc::Pin0 {
                        if vl == VLoc::Pin0 {
                            self.push_op(enc(Op::FusedSt32beP0P0, 0, 0, offset as u32));
                            return;
                        }
                        if vl == VLoc::Pin1 {
                            self.push_op(enc(Op::St32beP0P1, 0, 0, offset as u32));
                            return;
                        }
                        if self.live_acc_i == Some(value) {
                            self.push_op(enc(Op::St32beP0A, 0, 0, offset as u32));
                            return;
                        }
                        let sv = self.ensure_vreg(value, SCRATCH_S1);
                        self.push_op(enc(Op::St32beP0V, sv, 0, offset as u32));
                        return;
                    }
                    if bl == VLoc::Pin1 {
                        if self.live_acc_i == Some(value) {
                            self.push_op(enc(Op::St32beP1A, 0, 0, offset as u32));
                            return;
                        }
                        let sv = self.ensure_vreg(value, SCRATCH_S1);
                        self.push_op(enc(Op::St32beP1V, sv, 0, offset as u32));
                        return;
                    }
                    if self.live_acc_i == Some(value) && matches!(bl, VLoc::VReg(_)) {
                        self.push_op(enc(Op::St32beVA, 0, self.vreg_dst(base), offset as u32));
                        return;
                    }
                }
                let sb = self.ensure_vreg(base, SCRATCH_S0);
                let sv = self.ensure_vreg(value, SCRATCH_S1);
                let iop = match (acc.bytes, acc.big) {
                    (1, _) => Op::St8VV,
                    (2, false) => Op::St16leVV,
                    (2, true) => Op::St16beVV,
                    (4, false) => Op::St32leVV,
                    (4, true) => Op::St32beVV,
                    (8, false) => Op::St64leVV,
                    (8, true) => Op::St64beVV,
                    _ => unreachable!(),
                };
                self.push_op(enc(iop, sv, sb, offset as u32));
                return;
            }

            // 3. Masked 32-bit Space 0 fast store
            if self.setup.space0_masked_32 && (acc.bytes == 1 || acc.big) {
                if self.live_acc_f == Some(value) && acc.big && matches!(acc.bytes, 4 | 8) {
                    if acc.bytes == 8 && bl == VLoc::Pin0 {
                        self.push_op(enc(Op::St64beMaskP0F, 0, 0, offset as u32));
                        return;
                    }
                    if matches!(bl, VLoc::VReg(_)) {
                        let iop = if acc.bytes == 8 { Op::St64beMaskVF } else { Op::St32beMaskVF };
                        self.push_op(enc(iop, 0, self.vreg_dst(base), offset as u32));
                        return;
                    }
                }
                if acc.bytes == 4 && acc.big {
                    if bl == VLoc::Pin0 {
                        if vl == VLoc::Pin1 {
                            self.push_op(enc(Op::St32beMaskP0P1, 0, 0, offset as u32));
                            return;
                        }
                        if self.live_acc_i == Some(value) {
                            self.push_op(enc(Op::St32beMaskP0A, 0, 0, offset as u32));
                            return;
                        }
                        let sv = self.ensure_vreg(value, SCRATCH_S1);
                        self.push_op(enc(Op::St32beMaskP0V, sv, 0, offset as u32));
                        return;
                    }
                    if bl == VLoc::Pin1 {
                        if self.live_acc_i == Some(value) {
                            self.push_op(enc(Op::St32beMaskP1A, 0, 0, offset as u32));
                            return;
                        }
                        let sv = self.ensure_vreg(value, SCRATCH_S1);
                        self.push_op(enc(Op::St32beMaskP1V, sv, 0, offset as u32));
                        return;
                    }
                    if self.live_acc_i == Some(value) && matches!(bl, VLoc::VReg(_)) {
                        self.push_op(enc(Op::St32beMaskVA, 0, self.vreg_dst(base), offset as u32));
                        return;
                    }
                }
                let sb = self.ensure_vreg(base, SCRATCH_S0);
                let sv = self.ensure_vreg(value, SCRATCH_S1);
                let iop = match acc.bytes {
                    1 => Op::St8MaskVV,
                    2 => Op::St16beMaskVV,
                    4 => Op::St32beMaskVV,
                    8 => Op::St64beMaskVV,
                    _ => unreachable!(),
                };
                self.push_op(enc(iop, sv, sb, offset as u32));
                return;
            }

            // 4. HostWords fast big-endian stores (1, 2, 4, 8 bytes)
            if self.setup.space0_hw_biased && s.addr == Type::I64 {
                if acc.bytes == 4 && acc.big && bl == VLoc::Pin0 {
                    let sv = self.ensure_vreg(value, SCRATCH_S1);
                    self.push_op(enc(Op::St32beHwP0V, sv, 0, offset as u32));
                    return;
                }
                let iop = match (acc.bytes, acc.big) {
                    (1, _) => Some(Op::St8HwVV),
                    (2, true) => Some(Op::St16beHwVV),
                    (4, true) => Some(Op::St32beHwVV),
                    (8, true) => Some(Op::St64beHwVV),
                    _ => None,
                };
                if let Some(iop) = iop {
                    let sb = self.ensure_vreg(base, SCRATCH_S0);
                    let sv = self.ensure_vreg(value, SCRATCH_S1);
                    self.push_op(enc(iop, sv, sb, offset as u32));
                    return;
                }
            }
        }

        // 1-word Known::Address dirty stores for unmasked non-mirrored 32-bit Space 0
        // (no protect, dirty.shift >= 3, beyond == 0, biased dirty pointer -> zero stack spills).
        let fast_dirty_unm = acc.space.0 == 0
            && self.setup.space0_unmasked_32
            && !s.guarded
            && s.protect.is_none()
            && (s.offset_mask as u32) == !(s.check_mask as u32)
            && s.dirty.is_some_and(|d| d.shift >= 3 && d.beyond == 0 && (s.check_value & ((1u64 << d.shift) - 1)) == 0)
            && acc.bytes <= 8
            && (acc.bytes == 1 || acc.big);
        if known == Known::Address && fast_dirty_unm {
            let bl = self.scratch.locs[base.0 as usize];
            if self.live_acc_f == Some(value) && matches!(acc.bytes, 4 | 8) && matches!(bl, VLoc::VReg(_)) {
                let iop = if acc.bytes == 8 { Op::St64beDirtyVF } else { Op::St32beDirtyVF };
                self.push_op(enc(iop, 0, self.vreg_dst(base), offset as u32));
                return;
            }
            if acc.bytes == 4 {
                if bl == VLoc::Pin0 {
                    if self.live_acc_i == Some(value) {
                        self.push_op(enc(Op::St32beDirtyP0A, 0, 0, offset as u32));
                        return;
                    }
                    let sv = self.ensure_vreg(value, SCRATCH_S1);
                    self.push_op(enc(Op::St32beDirtyP0V, sv, 0, offset as u32));
                    return;
                }
                if bl == VLoc::Pin1 {
                    if self.live_acc_i == Some(value) {
                        self.push_op(enc(Op::St32beDirtyP1A, 0, 0, offset as u32));
                        return;
                    }
                    let sv = self.ensure_vreg(value, SCRATCH_S1);
                    self.push_op(enc(Op::St32beDirtyP1V, sv, 0, offset as u32));
                    return;
                }
                if self.live_acc_i == Some(value) && matches!(bl, VLoc::VReg(_)) {
                    self.push_op(enc(Op::St32beDirtyVA, 0, self.vreg_dst(base), offset as u32));
                    return;
                }
            }
            let sb = self.ensure_vreg(base, SCRATCH_S0);
            let sv = self.ensure_vreg(value, SCRATCH_S1);
            let iop = match acc.bytes {
                1 => Op::St8DirtyVV,
                2 => Op::St16beDirtyVV,
                4 => Op::St32beDirtyVV,
                8 => Op::St64beDirtyVV,
                _ => unreachable!(),
            };
            self.push_op(enc(iop, sv, sb, offset as u32));
            return;
        }

        // Inline preserve_none checked fast stores for Space 0 (unmasked 32-bit, open masked, or HostWords):
        // handles 99.99% fast path (check + dirty + store, or check + store when dirty is None) with 0 stack spills!
        let use_unm_chk = fast_dirty_unm && s.unaligned;
        let use_unm_chk_clean = !use_unm_chk
            && acc.space.0 == 0
            && self.setup.space0_unmasked_32
            && !s.guarded
            && s.unaligned
            && s.protect.is_none()
            && s.dirty.is_none()
            && acc.bytes <= 8
            && (acc.bytes == 1 || acc.big);
        let use_mask_chk = acc.space.0 == 0
            && self.setup.space0_masked_32
            && s.open()
            && !s.guarded
            && acc.bytes <= 8
            && (acc.bytes == 1 || acc.big);
        let use_hw_chk = acc.space.0 == 0
            && self.setup.space0_hw_biased
            && !s.guarded
            && !s.unaligned
            && s.addr == Type::I64
            && acc.bytes <= 8
            && (acc.bytes == 1 || acc.big);

        // Build ColdExit for slow path.
        let why = if acc.bytes == 16 {
            Why::Guard
        } else if s.guarded && known != Known::Nothing && self.setup.quick.leave_on_fault {
            Why::Fault
        } else {
            Why::Slow(acc)
        };
        let cold_idx = self.add_cold_exit(why, exit);
        let (bk, bs) = self.cold_loc(base);
        let (vk, vs) = self.cold_loc(value);
        let c = &mut self.cold[cold_idx];
        c.space_id = acc.space.0;
        c.bytes = acc.bytes;
        c.big = u8::from(acc.big);
        c.base_loc_kind = bk;
        c.base_slot = bs;
        c.val_loc_kind = vk;
        c.val_slot = vs;
        c.offset = offset;
        c.known = known as u8;
        c.is_fault_exit = u8::from(why == Why::Fault);

        if use_unm_chk {
            let bl = self.scratch.locs[base.0 as usize];
            if self.live_acc_f == Some(value) && matches!(acc.bytes, 4 | 8) && matches!(bl, VLoc::VReg(_)) {
                let sb = self.vreg_dst(base);
                self.cold[cold_idx].val_loc_kind = LOC_ACC_F;
                self.cold[cold_idx].val_slot = 0;
                let iop = if acc.bytes == 8 { Op::St64beChkF } else { Op::St32beChkF };
                self.push_op(enc(iop, 0, sb, offset as u32));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
                return;
            }
            if acc.bytes == 4 {
                if bl == VLoc::Pin0 {
                    if self.live_acc_i == Some(value) {
                        self.cold[cold_idx].val_loc_kind = LOC_ACC_I;
                        self.cold[cold_idx].val_slot = 0;
                        self.push_op(enc(Op::St32beChkP0A, 0, 0, offset as u32));
                        let p = self.code.len();
                        self.code.push(0);
                        self.cold_patches.push((p, cold_idx));
                        return;
                    }
                    let sv = self.ensure_vreg(value, SCRATCH_S1);
                    self.push_op(enc(Op::St32beChkP0V, sv, 0, offset as u32));
                    let p = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((p, cold_idx));
                    return;
                }
                if bl == VLoc::Pin1 {
                    let sv = self.ensure_vreg(value, SCRATCH_S1);
                    self.push_op(enc(Op::St32beChkP1V, sv, 0, offset as u32));
                    let p = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((p, cold_idx));
                    return;
                }
                if self.live_acc_i == Some(value) && matches!(bl, VLoc::VReg(_)) {
                    let sb = self.vreg_dst(base);
                    self.cold[cold_idx].val_loc_kind = LOC_ACC_I;
                    self.cold[cold_idx].val_slot = 0;
                    self.push_op(enc(Op::St32beChkA, 0, sb, offset as u32));
                    let p = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((p, cold_idx));
                    return;
                }
            }
            let sb = self.ensure_vreg(base, SCRATCH_S0);
            let sv = self.ensure_vreg(value, SCRATCH_S1);
            let iop = match acc.bytes {
                1 => Op::St8Chk,
                2 => Op::St16beChk,
                4 => Op::St32beChk,
                8 => Op::St64beChk,
                _ => unreachable!(),
            };
            self.push_op(enc(iop, sv, sb, offset as u32));
            let p = self.code.len();
            self.code.push(0);
            self.cold_patches.push((p, cold_idx));
            return;
        }

        if use_unm_chk_clean {
            let sb = self.ensure_vreg(base, SCRATCH_S0);
            let sv = self.ensure_vreg(value, SCRATCH_S1);
            let iop = match acc.bytes {
                1 => Op::St8ChkClean,
                2 => Op::St16beChkClean,
                4 => Op::St32beChkClean,
                8 => Op::St64beChkClean,
                _ => unreachable!(),
            };
            self.push_op(enc(iop, sv, sb, offset as u32));
            let p = self.code.len();
            self.code.push(0);
            self.cold_patches.push((p, cold_idx));
            return;
        }

        if use_mask_chk {
            if acc.bytes == 4
                && self.live_acc_i == Some(value)
                && matches!(self.scratch.locs[base.0 as usize], VLoc::VReg(_))
            {
                let sb = self.vreg_dst(base);
                self.cold[cold_idx].val_loc_kind = LOC_ACC_I;
                self.cold[cold_idx].val_slot = 0;
                self.push_op(enc(Op::St32beMaskChkA, 0, sb, offset as u32));
                let p = self.code.len();
                self.code.push(0);
                self.cold_patches.push((p, cold_idx));
                return;
            }
            let sb = self.ensure_vreg(base, SCRATCH_S0);
            let sv = self.ensure_vreg(value, SCRATCH_S1);
            let iop = match acc.bytes {
                1 => Op::St8MaskChk,
                2 => Op::St16beMaskChk,
                4 => Op::St32beMaskChk,
                8 => Op::St64beMaskChk,
                _ => unreachable!(),
            };
            self.push_op(enc(iop, sv, sb, offset as u32));
            let p = self.code.len();
            self.code.push(0);
            self.cold_patches.push((p, cold_idx));
            return;
        }
        if use_hw_chk {
            let sb = self.ensure_vreg(base, SCRATCH_S0);
            let sv = self.ensure_vreg(value, SCRATCH_S1);
            let iop = match acc.bytes {
                1 => Op::St8HwChk,
                2 => Op::St16beHwChk,
                4 => Op::St32beHwChk,
                8 => Op::St64beHwChk,
                _ => unreachable!(),
            };
            self.push_op(enc(iop, sv, sb, offset as u32));
            let p = self.code.len();
            self.code.push(0);
            self.cold_patches.push((p, cold_idx));
            return;
        }

        self.push_op(enc(Op::StoreGeneral, 0, 0, 0));
        let p = self.code.len();
        self.code.push(0);
        self.cold_patches.push((p, cold_idx));
        self.live_acc_i = None;
        self.live_acc_f = None;
        self.acc_only_pending = false;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_check(&mut self, space_id: u8, base: Value, lo: i32, hi: i32, align: u8, ask: Ask, exit: Snap) {
        let cold_idx = self.add_cold_exit(Why::Check, exit);
        let sp = &self.setup.setup.guest.spaces[space_id as usize];
        // Fast inline Space 0 Address check (32-bit and 64-bit)!
        if space_id == 0 && ask == Ask::Address && matches!(sp.addr, Type::I32 | Type::I64) {
            let bl = self.scratch.locs[base.0 as usize];
            let len64 = (i64::from(hi) - i64::from(lo)) as u64;
            if sp.addr == Type::I32
                && align == 1
                && let Some(piece_size) = sp.piece()
                && len64 > 0
                && len64 <= piece_size
            {
                let lo_sub = (lo as u32).wrapping_sub(sp.check_value as u32);
                let limit = (piece_size - len64) as u32;
                if bl == VLoc::Pin0 {
                    let stub = self.add_cold_stub(cold_idx);
                    self.push_op(enc(Op::CheckAddr32FastP0, 0, 0, lo_sub));
                    let w2_at = self.code.len();
                    self.code.push(u64::from(limit));
                    self.fixups.push(Fixup::Upper32(w2_at, Target::ColdStub(stub)));
                    return;
                }
                if let VLoc::VReg(s) = bl {
                    let stub = self.add_cold_stub(cold_idx);
                    self.push_op(enc(Op::CheckAddr32FastV, s, 0, lo_sub));
                    let w2_at = self.code.len();
                    self.code.push(u64::from(limit));
                    self.fixups.push(Fixup::Upper32(w2_at, Target::ColdStub(stub)));
                    return;
                }
            }
            let a = match bl {
                VLoc::Pin0 => Some(255u8),
                VLoc::Pin1 => Some(254u8),
                VLoc::VReg(s) => Some(s),
                _ => None,
            };
            if let Some(a) = a {
                let stub = self.add_cold_stub(cold_idx);
                let len = len64 as u32;
                let op = if sp.addr == Type::I64 { Op::CheckAddr64Fast } else { Op::CheckAddr32Fast };
                self.push_op(enc(op, a, align - 1, lo as u32));
                let w2_at = self.code.len();
                self.code.push(u64::from(len));
                self.fixups.push(Fixup::Upper32(w2_at, Target::ColdStub(stub)));
                return;
            }
        }
        // Fast 2-mark standalone Space 0 Tables check (no protect table, non-guarded 32-bit, span <= 1 << shift)!
        if space_id == 0
            && ask == Ask::Tables
            && !sp.guarded
            && sp.addr == Type::I32
            && sp.protect.is_none()
            && hi > lo
            && let Some(dirty) = sp.dirty
        {
            let end = if i64::from(hi) - i64::from(lo) <= i64::from(align) {
                i64::from(lo)
            } else {
                (i64::from(hi) - 1 - i64::from(dirty.beyond)).max(i64::from(lo))
            };
            if (end - i64::from(lo)) <= (1i64 << dirty.shift)
                && let Ok(span) = u8::try_from(end - i64::from(lo))
            {
                match self.scratch.locs[base.0 as usize] {
                    VLoc::Pin0 => {
                        self.push_op(enc(Op::CheckTables2P0, 0, span, lo as u32));
                        return;
                    }
                    VLoc::VReg(s) => {
                        self.push_op(enc(Op::CheckTables2V, s, span, lo as u32));
                        return;
                    }
                    _ => {}
                }
            }
        }
        // Fast inline Space 0 Tables check (non-guarded, fits in i16 lo/hi and <= 1 protect page)!
        if space_id == 0
            && ask == Ask::Tables
            && !sp.guarded
            && i16::try_from(lo).is_ok()
            && i16::try_from(hi).is_ok()
            && align <= 8
            && sp.protect.is_none_or(|p| i64::from(hi) - i64::from(lo) <= (1i64 << p.shift))
        {
            let bl = self.scratch.locs[base.0 as usize];
            let a = match bl {
                VLoc::Pin0 => Some(255u8),
                VLoc::Pin1 => Some(254u8),
                VLoc::VReg(s) => Some(s),
                _ => None,
            };
            if let Some(a) = a {
                let stub = self.add_cold_stub(cold_idx);
                let flags = u8::from(sp.addr == Type::I64) | (align << 4);
                self.push_op(enc_lohi(Op::CheckTablesFast, a, flags, lo as i16 as u16, hi as i16 as u16));
                let w2_at = self.code.len();
                self.code.push(0);
                self.fixups.push(Fixup::Lower32(w2_at, Target::ColdStub(stub)));
                return;
            }
        }

        let (bk, bs) = self.cold_loc(base);
        let c = &mut self.cold[cold_idx];
        c.space_id = space_id;
        c.base_loc_kind = bk;
        c.base_slot = bs;
        c.offset = lo;
        c.check_hi = hi;
        c.align = align;
        c.ask = match ask {
            Ask::Address => 0,
            Ask::Align => 1,
            Ask::Near => 2,
            Ask::Tables => 3,
        };
        self.push_op(enc(Op::CheckGeneral, 0, 0, 0));
        let p = self.code.len();
        self.code.push(0);
        self.cold_patches.push((p, cold_idx));
    }

    pub(super) fn emit_poll_and_jump(
        &mut self,
        poll_snap: Snap,
        pending_tick: u32,
        edge: &Edge,
        _next_b: Option<usize>,
    ) {
        // Notice: `edge` runs AFTER `poll` succeeds! So `poll` must come BEFORE edge moves!
        let cold_idx = self.add_cold_exit(Why::Deadline, poll_snap);
        let stub = self.add_cold_stub(cold_idx);
        let to = edge.to.0 as usize;

        let (scalar_seq, scalar_other, vec_seq, vec_other) = self.plan_edge_moves(edge);
        let no_other = scalar_other.is_empty() && vec_seq.is_empty() && vec_other.is_empty();

        if self.i16_jumps_safe && no_other && scalar_seq.is_empty() && pending_tick <= 255 {
            // Single fused `POLL_TICK_JMP` instruction!
            let op = if !self.setup.setup.layout.counts {
                Op::PollUncountedJmp
            } else if self.setup.setup.layout.stop.is_some() {
                Op::PollTickJmp
            } else {
                Op::PollTickJmpNostop
            };
            let at = self.code.len();
            self.push_op(enc_lohi(op, pending_tick as u8, 0, 0, 0));
            self.fixups.push(Fixup::Lo16(at, Target::Block(to)));
            self.fixups.push(Fixup::Hi16(at, Target::ColdStub(stub)));
            return;
        }

        if self.i16_jumps_safe
            && no_other
            && scalar_seq.len() == 1
            && (!self.setup.setup.layout.counts || pending_tick <= 255)
        {
            let (d0, s0) = scalar_seq[0];
            let op = if !self.setup.setup.layout.counts {
                Op::PollUncountedMov1Jmp
            } else if self.setup.setup.layout.stop.is_some() {
                Op::PollTickMov1Jmp
            } else {
                Op::PollTickMov1JmpNostop
            };
            let at = self.code.len();
            self.push_op(enc_abcd(op, pending_tick as u8, d0, s0, 0, 0));
            let w2 = self.code.len();
            self.code.push(0);
            self.fixups.push(Fixup::Hi16W2(at, Target::Block(to)));
            self.fixups.push(Fixup::Lower32(w2, Target::ColdStub(stub)));
            return;
        }

        if self.i16_jumps_safe
            && no_other
            && scalar_seq.len() == 2
            && (!self.setup.setup.layout.counts || pending_tick <= 255)
        {
            let (d0, s0) = scalar_seq[0];
            let (d1, s1) = scalar_seq[1];
            let op = if !self.setup.setup.layout.counts {
                Op::PollUncountedMov2Jmp
            } else if self.setup.setup.layout.stop.is_some() {
                Op::PollTickMov2Jmp
            } else {
                Op::PollTickMov2JmpNostop
            };
            let at = self.code.len();
            self.push_op(enc_abcd(op, pending_tick as u8, d0, s0, d1, 0));
            let w2 = self.code.len();
            self.code.push(u64::from(s1));
            self.fixups.push(Fixup::Hi16W2(at, Target::Block(to)));
            self.fixups.push(Fixup::Upper32(w2, Target::ColdStub(stub)));
            return;
        }

        // Emit poll, then edge moves + fused jump.
        if !self.setup.setup.layout.counts {
            let at = self.code.len();
            self.push_op(enc(Op::PollUncounted, 0, 0, 0));
            self.fixups.push(Fixup::Imm32(at, Target::ColdStub(stub)));
        } else if pending_tick <= 255 {
            let op = if self.setup.setup.layout.stop.is_some() { Op::PollTick } else { Op::PollTickNostop };
            let at = self.code.len();
            self.push_op(enc(op, pending_tick as u8, 0, 0));
            self.fixups.push(Fixup::Imm32(at, Target::ColdStub(stub)));
        } else {
            self.push_op(enc(Op::Tick, 0, 0, pending_tick));
            let op = if self.setup.setup.layout.stop.is_some() { Op::PollTick } else { Op::PollTickNostop };
            let at = self.code.len();
            self.push_op(enc(op, 0, 0, 0));
            self.fixups.push(Fixup::Imm32(at, Target::ColdStub(stub)));
        }
        self.emit_edge_moves_and_jmp(edge, 0, to);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_fused_cmp_branch(
        &mut self,
        pre_or: Option<Value>,
        pre_cmp: Option<Value>,
        cmp_v: Value,
        pending_tick: u32,
        t_edge: &Edge,
        f_edge: &Edge,
        next_b: Option<usize>,
    ) {
        let IrOp::Cmp(mut cmp_op, a, b) = self.f.inst(cmp_v).op else { unreachable!() };
        let ty = self.f.inst(a).ty.unwrap();
        let wide = ty == Type::I64;

        let t_moves = !self.needed_edge_moves(t_edge).is_empty();
        let f_moves = !self.needed_edge_moves(f_edge).is_empty();

        // Check if taken edge is a pure poll-jump loop latch block (`[Tick, Poll] + Jump(back)`) with 0 moves!
        let latch_info = if !t_moves
            && pending_tick == 0
            && cmp_op == Cmp::Ne
            && self.const_val(b) == Some(0)
            && pre_cmp.is_some_and(|pv| matches!(self.f.inst(pv).op, IrOp::Bin(Bin::Add | Bin::Sub, ..)))
        {
            self.as_pure_poll_latch(t_edge.to.0 as usize)
        } else {
            None
        };

        // Decide whether to invert so the fallthrough matches `next_b` (saving a jump!).
        let t_to = t_edge.to.0 as usize;
        let wants_invert = latch_info.is_none() && !t_moves && next_b == Some(t_to) && !self.is_entry_block[t_to];
        let invert = match pre_cmp {
            Some(pv) if matches!(self.f.inst(pv).op, IrOp::Bin(Bin::Add | Bin::Sub, ..)) => {
                wants_invert && matches!(cmp_op, Cmp::Eq | Cmp::Ne | Cmp::SLt | Cmp::SLe) && self.const_val(b).is_some()
            }
            _ => wants_invert,
        };
        let (taken_edge, fall_edge, taken_has_moves) =
            if invert { (f_edge, t_edge, f_moves) } else { (t_edge, f_edge, t_moves) };
        let mut flipped_gt = false;
        if invert {
            // Invert integer comparison: Eq<->Ne, SLt<->SGe, SLe<->SGt, ULt<->UGe, ULe<->UGt.
            match cmp_op {
                Cmp::Eq => cmp_op = Cmp::Ne,
                Cmp::Ne => cmp_op = Cmp::Eq,
                _ => flipped_gt = true,
            }
        }

        let taken_label =
            if taken_has_moves { Target::Label(self.new_label()) } else { Target::Block(taken_edge.to.0 as usize) };

        let mut emitted = false;
        if let Some(pv) = pre_cmp {
            match self.f.inst(pv).op {
                IrOp::Cast(Cast::SExt, x) => {
                    let dst_sext = self.vreg_dst(pv);
                    let src_x = self.vreg_dst(x);
                    let imm = if a == x { self.const_val(b).unwrap() } else { self.const_val(a).unwrap() };
                    let op = if cmp_op == Cmp::Eq { Op::FusedSext32Cmp32EqViBr } else { Op::FusedSext32Cmp32NeViBr };
                    let at = self.code.len();
                    self.push_op(enc_lohi(op, dst_sext, src_x, imm as u16, 0));
                    self.fixups.push(Fixup::Hi16(at, taken_label));
                    emitted = true;
                }
                IrOp::Get(r) => {
                    let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset as u16;
                    let dst = if self.is_single_use(pv) { 255u8 } else { self.vreg_dst(pv) };
                    let imm = if a == pv { self.const_val(b).unwrap() } else { self.const_val(a).unwrap() };
                    let op = if cmp_op == Cmp::Eq { Op::FusedGet32Cmp32EqViBr } else { Op::FusedGet32Cmp32NeViBr };
                    let at = self.code.len();
                    self.push_op(enc_lohi(op, dst, 0, reg_off, 0));
                    self.code.push(imm as u32 as u64);
                    self.fixups.push(Fixup::Hi16W2(at, taken_label));
                    emitted = true;
                }
                IrOp::Bin(Bin::And, x, m) => {
                    let (val_v, mask32) = if let Some(k) = self.const_val(m) {
                        (x, k as u32)
                    } else {
                        (m, self.const_val(x).unwrap() as u32)
                    };
                    if let Some(ov) = pre_or {
                        match self.f.inst(ov).op {
                            IrOp::Bin(Bin::Or, ox, oy) => {
                                let sx = self.vreg_dst(ox);
                                let sy = self.vreg_dst(oy);
                                let op =
                                    if cmp_op == Cmp::Eq { Op::FusedOrAnd32CmpEq0Br } else { Op::FusedOrAnd32CmpNe0Br };
                                let at = self.code.len();
                                self.push_op(enc_abcd(op, sx, sy, mask32 as u8, pending_tick as u8, 0));
                                self.fixups.push(Fixup::Hi16(at, taken_label));
                                emitted = true;
                            }
                            IrOp::Get(r) => {
                                let reg_off = self.setup.setup.guest.regs[r.0 as usize].offset as u16;
                                let op = if cmp_op == Cmp::Eq {
                                    Op::FusedGet32And32ImmCmpEq0Br
                                } else {
                                    Op::FusedGet32And32ImmCmpNe0Br
                                };
                                let at = self.code.len();
                                self.push_op(enc_lohi(op, 0, 0, reg_off, 0));
                                self.code.push(u64::from(mask32));
                                self.fixups.push(Fixup::Hi16W2(at, taken_label));
                                emitted = true;
                            }
                            _ => unreachable!(),
                        }
                    } else {
                        let sx = self.vreg_dst(val_v);
                        let op = if cmp_op == Cmp::Eq { Op::FusedAnd32ViCmpEq0Br } else { Op::FusedAnd32ViCmpNe0Br };
                        let at = self.code.len();
                        self.push_op(enc_lohi(op, sx, 0, mask32 as u16, 0));
                        self.fixups.push(Fixup::Hi16(at, taken_label));
                        emitted = true;
                    }
                }
                IrOp::Bin(op @ (Bin::Add | Bin::Sub), _, k) => {
                    let kc = self.const_val(k).unwrap();
                    let delta = if op == Bin::Add { kc as i32 } else { (kc as i32).wrapping_neg() } as i8 as u8;
                    let slot = self.vreg_dst(pv);
                    if let Some((latch_tick, poll_snap, back_to)) = latch_info {
                        let cold_idx = self.add_cold_exit(Why::Deadline, poll_snap);
                        let stub = self.add_cold_stub(cold_idx);
                        let iop = if self.setup.setup.layout.stop.is_some() {
                            Op::FusedAdd32ViCmpNe0PollBr
                        } else {
                            Op::FusedAdd32ViCmpNe0PollBrNostop
                        };
                        let at = self.code.len();
                        self.push_op(enc_abcd(iop, slot, delta, latch_tick, 0, 0));
                        let w2 = self.code.len();
                        self.code.push(0);
                        self.fixups.push(Fixup::Hi16W2(at, Target::Block(back_to)));
                        self.fixups.push(Fixup::Lower32(w2, Target::ColdStub(stub)));
                        emitted = true;
                    } else if let Some(imm) = self.const_val(b) {
                        let iop = match (cmp_op, flipped_gt) {
                            (Cmp::Eq, false) => Op::FusedAdd32ViCmpEqBr,
                            (Cmp::Ne, false) => Op::FusedAdd32ViCmpNeBr,
                            (Cmp::SLt, false) => Op::FusedAdd32ViCmpSltBr,
                            (Cmp::SLe, false) => Op::FusedAdd32ViCmpSleBr,
                            (Cmp::SLe, true) => Op::FusedAdd32ViCmpSgtBr,
                            (Cmp::SLt, true) => Op::FusedAdd32ViCmpSgeBr,
                            (Cmp::ULt, false) => Op::FusedAdd32ViCmpUltBr,
                            _ => unreachable!(),
                        };
                        let at = self.code.len();
                        self.push_op(enc_lohi(iop, slot, delta, imm as u16, 0));
                        self.fixups.push(Fixup::Hi16(at, taken_label));
                        emitted = true;
                    } else {
                        let sc = self.vreg_dst(b);
                        let iop = match cmp_op {
                            Cmp::Ne => Op::FusedAdd32ViCmpNeVBr,
                            Cmp::ULt => Op::FusedAdd32ViCmpUltVBr,
                            Cmp::SLt => Op::FusedAdd32ViCmpSltVBr,
                            _ => unreachable!(),
                        };
                        let at = self.code.len();
                        self.push_op(enc_abcd(iop, slot, delta, sc, pending_tick as u8, 0));
                        self.fixups.push(Fixup::Hi16(at, taken_label));
                        emitted = true;
                    }
                }
                _ => unreachable!(),
            }
        }

        // Try immediate cmp+br (fits signed i16 / unsigned u16, with pending_tick <= 255!), handling both RHS and LHS constants!
        let (cmp_lhs, cmp_imm, eff_cmp_op, eff_flipped_gt) = if let Some(imm) = self.const_val(b) {
            (a, Some(imm), cmp_op, flipped_gt)
        } else if let Some(imm) = self.const_val(a) {
            let (sw_op, sw_gt) = match (cmp_op, flipped_gt) {
                (Cmp::Eq, f) => (Cmp::Eq, f),
                (Cmp::Ne, f) => (Cmp::Ne, f),
                (Cmp::SLt, f) => (Cmp::SLe, !f),
                (Cmp::SLe, f) => (Cmp::SLt, !f),
                (Cmp::ULt, f) => (Cmp::ULe, !f),
                (Cmp::ULe, f) => (Cmp::ULt, !f),
                other => other,
            };
            (b, Some(imm), sw_op, sw_gt)
        } else {
            (a, None, cmp_op, flipped_gt)
        };
        if !emitted
            && !wide
            && pending_tick <= 255
            && let Some(imm) = cmp_imm
        {
            let fits_signed = i16::try_from(imm as u32 as i32).is_ok();
            let fits_unsigned = u16::try_from(imm as u32).is_ok();
            let iop = match (eff_cmp_op, eff_flipped_gt) {
                (Cmp::Eq, false) if fits_signed => Some((Op::Cmp32EqViBr, Op::Cmp32EqAiBr)),
                (Cmp::Ne, false) if fits_signed => Some((Op::Cmp32NeViBr, Op::Cmp32NeAiBr)),
                (Cmp::SLt, false) if fits_signed => Some((Op::Cmp32SltViBr, Op::Cmp32SltAiBr)),
                (Cmp::SLe, false) if fits_signed => Some((Op::Cmp32SleViBr, Op::Cmp32SleAiBr)),
                (Cmp::SLe, true) if fits_signed => Some((Op::Cmp32SgtViBr, Op::Cmp32SgtAiBr)),
                (Cmp::SLt, true) if fits_signed => Some((Op::Cmp32SgeViBr, Op::Cmp32SgeAiBr)),
                (Cmp::ULt, false) if fits_unsigned => Some((Op::Cmp32UltViBr, Op::Cmp32UltAiBr)),
                (Cmp::ULe, false) if fits_unsigned => Some((Op::Cmp32UleViBr, Op::Cmp32UleAiBr)),
                (Cmp::ULe, true) if fits_unsigned => Some((Op::Cmp32UgtViBr, Op::Cmp32UgtViBr)),
                (Cmp::ULt, true) if fits_unsigned => Some((Op::Cmp32UgeViBr, Op::Cmp32UgeViBr)),
                _ => None,
            };
            if let Some((vi_op, ai_op)) = iop {
                let lo16 = imm as u16;
                if self.live_acc_i == Some(cmp_lhs) && vi_op != ai_op {
                    let at = self.code.len();
                    self.push_op(enc_lohi(ai_op, 0, pending_tick as u8, lo16, 0));
                    self.fixups.push(Fixup::Hi16(at, taken_label));
                } else {
                    let sa = self.ensure_vreg(cmp_lhs, SCRATCH_S0);
                    let at = self.code.len();
                    self.push_op(enc_lohi(vi_op, sa, pending_tick as u8, lo16, 0));
                    self.fixups.push(Fixup::Hi16(at, taken_label));
                }
                emitted = true;
            }
        } else if !emitted
            && wide
            && pending_tick <= 255
            && !flipped_gt
            && matches!(eff_cmp_op, Cmp::Eq | Cmp::Ne)
            && let Some(imm) = cmp_imm
            && i16::try_from(imm as i64).is_ok()
        {
            let sa = self.ensure_vreg(cmp_lhs, SCRATCH_S0);
            let iop = if eff_cmp_op == Cmp::Eq { Op::Cmp64EqViBr } else { Op::Cmp64NeViBr };
            let at = self.code.len();
            self.push_op(enc_lohi(iop, sa, pending_tick as u8, imm as i16 as u16, 0));
            self.fixups.push(Fixup::Hi16(at, taken_label));
            emitted = true;
        }

        if !emitted {
            let use_vv_tick = !wide && pending_tick > 0 && pending_tick <= 255;
            if pending_tick > 0 && !use_vv_tick {
                self.push_op(enc(Op::Tick, 0, 0, pending_tick));
            }
            let sa = self.ensure_vreg(a, SCRATCH_S0);
            let sb = self.ensure_vreg(b, SCRATCH_S1);
            if use_vv_tick {
                let op = match (cmp_op, flipped_gt) {
                    (Cmp::Eq, false) => Op::Cmp32EqVvTickBr,
                    (Cmp::Ne, false) => Op::Cmp32NeVvTickBr,
                    (Cmp::SLt, false) => Op::Cmp32SltVvTickBr,
                    (Cmp::SLe, false) => Op::Cmp32SleVvTickBr,
                    (Cmp::ULt, false) => Op::Cmp32UltVvTickBr,
                    (Cmp::ULe, false) => Op::Cmp32UleVvTickBr,
                    (Cmp::SLe, true) => Op::Cmp32SgtVvTickBr,
                    (Cmp::SLt, true) => Op::Cmp32SgeVvTickBr,
                    (Cmp::ULe, true) => Op::Cmp32UgtVvTickBr,
                    (Cmp::ULt, true) => Op::Cmp32UgeVvTickBr,
                    _ => unreachable!(),
                };
                let at = self.code.len();
                self.push_op(enc_abcd(op, sa, sb, pending_tick as u8, 0, 0));
                self.fixups.push(Fixup::Hi16(at, taken_label));
            } else {
                let (iop, x, y) = if !wide {
                    let op = match (cmp_op, flipped_gt) {
                        (Cmp::Eq, false) => Op::Cmp32EqVvBr,
                        (Cmp::Ne, false) => Op::Cmp32NeVvBr,
                        (Cmp::SLt, false) => Op::Cmp32SltVvBr,
                        (Cmp::SLe, false) => Op::Cmp32SleVvBr,
                        (Cmp::ULt, false) => Op::Cmp32UltVvBr,
                        (Cmp::ULe, false) => Op::Cmp32UleVvBr,
                        (Cmp::SLe, true) => Op::Cmp32SgtVvBr,
                        (Cmp::SLt, true) => Op::Cmp32SgeVvBr,
                        (Cmp::ULe, true) => Op::Cmp32UgtVvBr,
                        (Cmp::ULt, true) => Op::Cmp32UgeVvBr,
                        _ => unreachable!(),
                    };
                    (op, sa, sb)
                } else {
                    // For 64-bit inverted `<` -> `>=`, swap operands: `!(a < b)` is `b <= a`; `!(a <= b)` is `b < a`!
                    match (cmp_op, flipped_gt) {
                        (Cmp::Eq, false) => (Op::Cmp64EqVvBr, sa, sb),
                        (Cmp::Ne, false) => (Op::Cmp64NeVvBr, sa, sb),
                        (Cmp::SLt, false) => (Op::Cmp64SltVvBr, sa, sb),
                        (Cmp::SLe, false) => (Op::Cmp64SleVvBr, sa, sb),
                        (Cmp::ULt, false) => (Op::Cmp64UltVvBr, sa, sb),
                        (Cmp::ULe, false) => (Op::Cmp64UleVvBr, sa, sb),
                        (Cmp::SLt, true) => (Op::Cmp64SleVvBr, sb, sa),
                        (Cmp::SLe, true) => (Op::Cmp64SltVvBr, sb, sa),
                        (Cmp::ULt, true) => (Op::Cmp64UleVvBr, sb, sa),
                        (Cmp::ULe, true) => (Op::Cmp64UltVvBr, sb, sa),
                        _ => unreachable!(),
                    }
                };
                let at = self.code.len();
                self.push_op(enc(iop, x, y, 0));
                self.fixups.push(Fixup::Imm32(at, taken_label));
            }
        }

        // Fallthrough edge.
        let fall_to = fall_edge.to.0 as usize;
        if taken_has_moves || next_b != Some(fall_to) || self.is_entry_block[fall_to] {
            self.emit_edge_moves_and_jmp(fall_edge, 0, fall_to);
        } else {
            self.emit_edge_moves(fall_edge);
        }

        // Taken edge trampoline if needed.
        if let Target::Label(lbl) = taken_label {
            self.bind_label(lbl);
            self.emit_edge_moves_and_jmp(taken_edge, 0, taken_edge.to.0 as usize);
        }
    }

    pub(super) fn emit_branch(
        &mut self,
        cond: Value,
        pending_tick: u32,
        t_edge: &Edge,
        f_edge: &Edge,
        next_b: Option<usize>,
    ) {
        let t_moves = !self.needed_edge_moves(t_edge).is_empty();
        let taken_target = if t_moves { Target::Label(self.new_label()) } else { Target::Block(t_edge.to.0 as usize) };

        if pending_tick > 255 {
            self.push_op(enc(Op::Tick, 0, 0, pending_tick));
        }
        let tick8 = if pending_tick <= 255 { pending_tick as u8 } else { 0 };
        if self.live_acc_i == Some(cond) {
            let op = if tick8 > 0 { Op::BrATick } else { Op::BrA };
            let at = self.code.len();
            self.push_op(enc(op, 0, tick8, 0));
            self.fixups.push(Fixup::Imm32(at, taken_target));
        } else {
            let sc = self.ensure_vreg(cond, SCRATCH_S0);
            let op = if tick8 > 0 { Op::BrVTick } else { Op::BrV };
            let at = self.code.len();
            self.push_op(enc(op, sc, tick8, 0));
            self.fixups.push(Fixup::Imm32(at, taken_target));
        }

        let f_to = f_edge.to.0 as usize;
        if t_moves || next_b != Some(f_to) || self.is_entry_block[f_to] {
            self.emit_edge_moves_and_jmp(f_edge, 0, f_to);
        } else {
            self.emit_edge_moves(f_edge);
        }

        if let Target::Label(lbl) = taken_target {
            self.bind_label(lbl);
            self.emit_edge_moves_and_jmp(t_edge, 0, t_edge.to.0 as usize);
        }
    }

    pub(super) fn emit_leave(&mut self, how: Leave, snap: Snap, pending_tick: u32) {
        let (s, _) = self.f.snap(snap);
        let layout = &self.setup.setup.layout;
        let can_link = !matches!(how, Leave::Stop(_)) && s.next.is_none();
        let has_limit = layout.limit().is_some();
        let call_back = match how {
            Leave::Call(to) if has_limit && to != NO_NEXT => Some(to),
            _ => None,
        };

        if can_link
            && layout.patch
            && let Pc::Const(target_pc) = s.pc
        {
            // Direct patchable link!
            let total_cycles = pending_tick + s.cycles;
            let deferred = self.emit_sync_deferred(snap, true, false, true, false);
            let cold_idx = self.cold.len();
            self.exits.push(Exit { why: Why::Left(how), pc: Some(target_pc), next: Some(NO_NEXT), cycles: 0 });
            self.cold.push(CColdExit::default());

            if has_limit {
                let emit_non_fused = |this: &mut Self, d: DeferredSync| match d {
                    DeferredSync::Pin(1, slot) => {
                        this.push_op(enc(Op::MovVToP1, 0, slot, 0));
                    }
                    DeferredSync::Put32Imm(off, imm) => {
                        this.push_op(enc(Op::Put32Imm, 0, 0, off));
                        this.code.push(u64::from(imm));
                    }
                    _ => {}
                };
                if let Some(back_pc) = call_back {
                    match deferred {
                        DeferredSync::Pin(0, slot) => {
                            self.push_op(enc(Op::MovP0LinkCallDirectLimit, 0, slot, 0));
                        }
                        DeferredSync::Mov1(d0, s0) => {
                            self.push_op(enc(Op::MovVToVLinkCallDirectLimit, d0, s0, 0));
                        }
                        DeferredSync::Const32(d0, imm) => {
                            self.push_op(enc(Op::Const32ToVLinkCallDirectLimit, d0, 0, imm));
                        }
                        other => {
                            emit_non_fused(self, other);
                            self.push_op(enc(Op::LinkCallDirectLimit, 0, 0, 0));
                        }
                    }
                    let patch_word = self.code.len();
                    self.code.push(0); // target_code (initialized to exit_word)
                    self.code.push(back_pc);
                    let ret_word = self.code.len();
                    self.code.push(0); // ret_code (initialized to 0; patched by Linker for back_pc)
                    let exit_word = self.code.len();
                    self.push_op(enc(Op::LeaveCold, 0, 0, 0));
                    let cp = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((cp, cold_idx));
                    self.jumps.push((target_pc, patch_word, exit_word));
                    self.jumps.push((back_pc, ret_word, usize::MAX));
                    return;
                }
                match deferred {
                    DeferredSync::Pin(0, slot) => {
                        self.push_op(enc(Op::MovP0LinkDirectLimit, 0, slot, 0));
                    }
                    DeferredSync::Mov1(d0, s0) => {
                        self.push_op(enc(Op::MovVToVLinkDirectLimit, d0, s0, 0));
                    }
                    DeferredSync::Const32(d0, imm) => {
                        self.push_op(enc(Op::Const32ToVLinkDirectLimit, d0, 0, imm));
                    }
                    other => {
                        emit_non_fused(self, other);
                        self.push_op(enc(Op::LinkDirectLimit, 0, 0, 0));
                    }
                }
            } else {
                let tick = if layout.counts { total_cycles } else { 0 };
                match deferred {
                    DeferredSync::Pin(pidx, slot) => {
                        let op = if pidx == 0 { Op::MovP0LinkDirect } else { Op::MovP1LinkDirect };
                        self.push_op(enc(op, 0, slot, tick));
                    }
                    DeferredSync::Put32Imm(off, imm) => {
                        self.push_op(enc(Op::Put32ImmLinkDirect, 0, 0, off));
                        self.code.push(u64::from(imm) | (u64::from(tick) << 32));
                    }
                    DeferredSync::Mov1(d0, s0) => {
                        self.push_op(enc(Op::MovVToVLinkDirect, d0, s0, tick));
                    }
                    DeferredSync::Const32(d0, imm) if tick <= 255 => {
                        self.push_op(enc(Op::Const32ToVLinkDirect, d0, tick as u8, imm));
                    }
                    DeferredSync::Const32(d0, imm) => {
                        self.push_op(enc(Op::Const32ToV, d0, 0, imm));
                        self.push_op(enc(Op::LinkDirectTick, 0, 0, tick));
                    }
                    _ if tick > 0 => {
                        self.push_op(enc(Op::LinkDirectTick, 0, 0, tick));
                    }
                    _ => {
                        self.push_op(enc(Op::LinkDirect, 0, 0, 0));
                    }
                }
            }
            let patch_word = self.code.len();
            self.code.push(0); // patched by Linker (initialized to exit_word)
            let exit_word = self.code.len();
            self.push_op(enc(Op::LeaveCold, 0, 0, 0));
            let cp = self.code.len();
            self.code.push(0);
            self.cold_patches.push((cp, cold_idx));
            self.jumps.push((target_pc, patch_word, exit_word));
            return;
        }

        if can_link && layout.links.is_some() {
            // Table lookup link (direct or hashed)!
            if pending_tick > 0 && layout.counts {
                self.push_op(enc(Op::Tick, 0, 0, pending_tick));
            }
            // Capture target pc BEFORE sync (in case sync modifies pin0/pin1 or the shadowed reg holding pc!).
            let mut pc_slot = match s.pc {
                Pc::Const(p) => {
                    self.emit_const_to_v(SCRATCH_S3, p);
                    SCRATCH_S3
                }
                Pc::Value(v) => self.ensure_vreg(v, SCRATCH_S3),
            };
            if pc_slot < self.setup.shadow_count
                && self.f.snap(snap).1.iter().any(|&(r, _)| self.setup.reg_shadow[r.0 as usize] == Some(pc_slot))
            {
                self.push_op(enc(Op::MovVToV, SCRATCH_S3, pc_slot, 0));
                pc_slot = SCRATCH_S3;
            }
            let is_direct_tbl = matches!(layout.links, Some(dragoon_runtime::Links::Direct(ref d)) if !d.twice);
            let fast_direct = is_direct_tbl && !has_limit;
            let fast_direct_limit = is_direct_tbl && has_limit;
            let fast_hashed = matches!(layout.links, Some(dragoon_runtime::Links::Hashed(_))) && !has_limit;
            let defer_tbl = fast_direct || (fast_direct_limit && call_back.is_none());
            let deferred = self.emit_sync_deferred(snap, defer_tbl, false, defer_tbl, false);

            // Cold exit if table lookup misses: registers are already synced, cycles still need `s.cycles`!
            let (pc_const, pc_loc_kind, pc_cslot) = match s.pc {
                Pc::Const(p) => (Some(p), LOC_NONE, 0),
                Pc::Value(_) => (None, LOC_VREG, u16::from(pc_slot)),
            };
            let cold_idx = self.cold.len();
            self.exits.push(Exit { why: Why::Left(how), pc: pc_const, next: Some(NO_NEXT), cycles: s.cycles });
            self.cold.push(CColdExit { pc_loc_kind, pc_slot: pc_cslot, ..Default::default() });

            if fast_direct_limit {
                if let Some(back_pc) = call_back {
                    self.push_op(enc(Op::LinkCallDirectTblLimit, pc_slot, 0, 0));
                    let cp = self.code.len();
                    self.code.push(0);
                    self.cold_patches.push((cp, cold_idx));
                    self.code.push(back_pc);
                    let ret_word = self.code.len();
                    self.code.push(0);
                    self.jumps.push((back_pc, ret_word, usize::MAX));
                    return;
                }
                let is_ret = matches!(how, Leave::Return);
                match deferred {
                    DeferredSync::Pin(0, slot) => {
                        let op = if is_ret { Op::MovP0LinkReturnDirectTblLimit } else { Op::MovP0LinkDirectTblLimit };
                        self.push_op(enc(op, pc_slot, slot, 0));
                    }
                    DeferredSync::Mov1(d0, s0) => {
                        let op =
                            if is_ret { Op::MovVToVLinkReturnDirectTblLimit } else { Op::MovVToVLinkDirectTblLimit };
                        self.push_op(enc_abcd(op, pc_slot, d0, s0, 0, 0));
                    }
                    DeferredSync::Const32(d0, imm) => {
                        let op = if is_ret {
                            Op::Const32ToVLinkReturnDirectTblLimit
                        } else {
                            Op::Const32ToVLinkDirectTblLimit
                        };
                        self.push_op(enc(op, pc_slot, d0, imm));
                    }
                    other => {
                        match other {
                            DeferredSync::Pin(1, slot) => {
                                self.push_op(enc(Op::MovVToP1, 0, slot, 0));
                            }
                            DeferredSync::Put32Imm(off, imm) => {
                                self.push_op(enc(Op::Put32Imm, 0, 0, off));
                                self.code.push(u64::from(imm));
                            }
                            _ => {}
                        }
                        let op = if is_ret { Op::LinkReturnDirectTblLimit } else { Op::LinkDirectTblLimit };
                        self.push_op(enc(op, pc_slot, 0, 0));
                    }
                }
            } else if fast_direct {
                let tick = if layout.counts { s.cycles } else { 0 };
                match deferred {
                    DeferredSync::Pin(pidx, slot) => {
                        let op = if pidx == 0 { Op::MovP0LinkDirectTbl } else { Op::MovP1LinkDirectTbl };
                        self.push_op(enc(op, pc_slot, slot, tick));
                    }
                    DeferredSync::Put32Imm(off, imm) => {
                        self.push_op(enc(Op::Put32ImmLinkDirectTbl, pc_slot, 0, off));
                        self.code.push(u64::from(imm) | (u64::from(tick) << 32));
                    }
                    DeferredSync::Mov1(d0, s0) if tick <= u16::MAX as u32 => {
                        self.push_op(enc_abcd(Op::MovVToVLinkDirectTbl, pc_slot, d0, s0, 0, tick as u16));
                    }
                    DeferredSync::Mov1(d0, s0) => {
                        self.push_op(enc(Op::MovVToV, d0, s0, 0));
                        self.push_op(enc(Op::LinkDirectTbl, pc_slot, 0, tick));
                    }
                    DeferredSync::Const32(d0, imm) if tick == 0 => {
                        self.push_op(enc(Op::Const32ToVLinkDirectTbl, pc_slot, d0, imm));
                    }
                    DeferredSync::Const32(d0, imm) => {
                        self.push_op(enc(Op::Const32ToV, d0, 0, imm));
                        self.push_op(enc(Op::LinkDirectTbl, pc_slot, 0, tick));
                    }
                    _ => {
                        self.push_op(enc(Op::LinkDirectTbl, pc_slot, 0, tick));
                    }
                }
            } else if fast_hashed {
                let tick = if layout.counts { s.cycles } else { 0 };
                self.push_op(enc(Op::LinkHashedTbl, pc_slot, 0, tick));
            } else {
                self.push_op(enc(Op::LinkTable, pc_slot, 0, s.cycles));
            }
            let cp = self.code.len();
            self.code.push(0);
            self.cold_patches.push((cp, cold_idx));
            return;
        }

        // Plain leave (no linking, or Leave::Stop, or delay slot with next).
        if pending_tick > 0 && layout.counts {
            self.push_op(enc(Op::Tick, 0, 0, pending_tick));
        }
        let cold_idx = self.add_cold_exit(Why::Left(how), snap);
        self.push_op(enc(Op::LeaveCold, 0, 0, 0));
        let cp = self.code.len();
        self.code.push(0);
        self.cold_patches.push((cp, cold_idx));
    }

    pub(super) fn needed_edge_moves(&self, edge: &Edge) -> Vec<(Value, Value)> {
        let params = &self.f.blocks[edge.to.0 as usize].params;
        params
            .iter()
            .zip(&edge.args)
            .filter(|&(&p, _)| self.scratch.needed[p.0 as usize])
            .map(|(&p, &a)| (p, a))
            .collect()
    }

    /// Plans sequentialized edge copies (handling swaps/cycles safely).
    #[allow(clippy::type_complexity)]
    pub(super) fn plan_edge_moves(
        &self,
        edge: &Edge,
    ) -> (Vec<(u8, u8)>, Vec<(u8, VLoc)>, Vec<(u8, u8)>, Vec<(u8, u32)>) {
        let pairs = self.needed_edge_moves(edge);
        if pairs.is_empty() {
            return (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        }

        let mut scalar_reg_moves: Vec<(u8, u8)> = Vec::new();
        let mut scalar_other: Vec<(u8, VLoc)> = Vec::new();
        let mut vec_reg_moves: Vec<(u8, u8)> = Vec::new();
        let mut vec_other: Vec<(u8, u32)> = Vec::new();

        for (p, a) in pairs {
            let dst_loc = self.scratch.locs[p.0 as usize];
            let src_loc = self.scratch.locs[a.0 as usize];
            match (dst_loc, src_loc) {
                (VLoc::VReg(d), VLoc::VReg(s)) => {
                    if d != s {
                        scalar_reg_moves.push((d, s));
                    }
                }
                (VLoc::VReg(d), other) => {
                    scalar_other.push((d, other));
                }
                (VLoc::Vec(d), VLoc::Vec(s)) => {
                    if d != s {
                        vec_reg_moves.push((d, s));
                    }
                }
                (VLoc::Vec(d), VLoc::VecConst(vi)) => {
                    vec_other.push((d, vi));
                }
                _ => unreachable!("invalid edge move {src_loc:?} -> {dst_loc:?}"),
            }
        }

        let mut emitted_scalar: Vec<(u8, u8)> = Vec::new();
        while !scalar_reg_moves.is_empty() {
            if let Some(pos) =
                scalar_reg_moves.iter().position(|&(d, _)| !scalar_reg_moves.iter().any(|&(_, s)| s == d))
            {
                let (d, s) = scalar_reg_moves.swap_remove(pos);
                emitted_scalar.push((d, s));
            } else {
                let (_, s) = scalar_reg_moves[0];
                emitted_scalar.push((SCRATCH_S0, s));
                for m in &mut scalar_reg_moves {
                    if m.1 == s {
                        m.1 = SCRATCH_S0;
                    }
                }
            }
        }

        let mut emitted_vec: Vec<(u8, u8)> = Vec::new();
        while !vec_reg_moves.is_empty() {
            if let Some(pos) = vec_reg_moves.iter().position(|&(d, _)| !vec_reg_moves.iter().any(|&(_, s)| s == d)) {
                let (d, s) = vec_reg_moves.swap_remove(pos);
                emitted_vec.push((d, s));
            } else {
                let (_, s) = vec_reg_moves[0];
                emitted_vec.push((SCRATCH_V0, s));
                for m in &mut vec_reg_moves {
                    if m.1 == s {
                        m.1 = SCRATCH_V0;
                    }
                }
            }
        }

        (emitted_scalar, scalar_other, emitted_vec, vec_other)
    }

    /// Emits parallel edge argument copies (handling swaps/cycles safely!).
    pub(super) fn emit_edge_moves(&mut self, edge: &Edge) {
        let (emitted_scalar, scalar_other, emitted_vec, vec_other) = self.plan_edge_moves(edge);
        if emitted_scalar.is_empty() && scalar_other.is_empty() && emitted_vec.is_empty() && vec_other.is_empty() {
            return;
        }
        let mut i = 0;
        while i < emitted_scalar.len() {
            if i + 1 < emitted_scalar.len() {
                let (d0, s0) = emitted_scalar[i];
                let (d1, s1) = emitted_scalar[i + 1];
                self.push_op(enc_abcd(Op::Mov2Vv, d0, s0, d1, s1, 0));
                i += 2;
            } else {
                let (d0, s0) = emitted_scalar[i];
                self.push_op(enc(Op::MovVToV, d0, s0, 0));
                i += 1;
            }
        }
        for (d, src) in scalar_other {
            match src {
                VLoc::Const(c) => self.emit_const_to_v(d, c),
                VLoc::Pin0 => self.push_op(enc(Op::MovP0ToV, d, 0, 0)),
                VLoc::Pin1 => self.push_op(enc(Op::MovP1ToV, d, 0, 0)),
                _ => unreachable!(),
            }
        }
        for (d, s) in emitted_vec {
            self.push_op(enc(Op::VecMov, d, s, 0));
        }
        for (d, vi) in vec_other {
            let off = self.intern_vec_const(vi);
            self.push_op(enc(Op::VecConst, d, 0, 0));
            let p = self.code.len();
            self.code.push(0);
            self.vec_const_patches.push((p, off));
        }
        self.live_acc_i = None;
        self.live_acc_f = None;
        self.acc_only_pending = false;
    }

    /// Emits edge moves followed by a jump to `to`, fusing the final 1-2 scalar moves + jump into one op!
    pub(super) fn emit_edge_moves_and_jmp(&mut self, edge: &Edge, pending_tick: u32, to: usize) {
        let (emitted_scalar, scalar_other, emitted_vec, vec_other) = self.plan_edge_moves(edge);
        let no_tail = scalar_other.is_empty() && emitted_vec.is_empty() && vec_other.is_empty();

        if self.i16_jumps_safe && no_tail && !emitted_scalar.is_empty() {
            let mut i = 0;
            // Emit all moves except the final 1 or 2 (which fuse with Jmp!).
            while i + 2 < emitted_scalar.len() {
                let (d0, s0) = emitted_scalar[i];
                let (d1, s1) = emitted_scalar[i + 1];
                self.push_op(enc_abcd(Op::Mov2Vv, d0, s0, d1, s1, 0));
                i += 2;
            }
            let rem = emitted_scalar.len() - i;
            if rem == 2 && pending_tick == 0 {
                let (d0, s0) = emitted_scalar[i];
                let (d1, s1) = emitted_scalar[i + 1];
                let at = self.code.len();
                self.push_op(enc_abcd(Op::Mov2VvJmp, d0, s0, d1, s1, 0));
                self.fixups.push(Fixup::Hi16(at, Target::Block(to)));
                self.live_acc_i = None;
                self.live_acc_f = None;
                return;
            }
            if rem == 2 {
                let (d0, s0) = emitted_scalar[i];
                self.push_op(enc(Op::MovVToV, d0, s0, 0));
                i += 1;
            }
            let (d0, s0) = emitted_scalar[i];
            if pending_tick <= 255 {
                let at = self.code.len();
                self.push_op(enc_abcd(Op::MovVToVJmp, d0, s0, pending_tick as u8, 0, 0));
                self.fixups.push(Fixup::Hi16(at, Target::Block(to)));
                self.live_acc_i = None;
                self.live_acc_f = None;
                return;
            }
            self.push_op(enc(Op::MovVToV, d0, s0, 0));
            self.push_op(enc(Op::Tick, 0, 0, pending_tick));
            let at = self.code.len();
            self.push_op(enc(Op::Jmp, 0, 0, 0));
            self.fixups.push(Fixup::Imm32(at, Target::Block(to)));
            self.live_acc_i = None;
            self.live_acc_f = None;
            return;
        }

        // General case: emit moves, then tick + jump.
        self.emit_edge_moves(edge);
        if pending_tick > 0 && pending_tick <= 255 {
            let at = self.code.len();
            self.push_op(enc(Op::JmpTick, pending_tick as u8, 0, 0));
            self.fixups.push(Fixup::Imm32(at, Target::Block(to)));
        } else {
            if pending_tick > 0 {
                self.push_op(enc(Op::Tick, 0, 0, pending_tick));
            }
            let at = self.code.len();
            self.push_op(enc(Op::Jmp, 0, 0, 0));
            self.fixups.push(Fixup::Imm32(at, Target::Block(to)));
        }
    }
}
