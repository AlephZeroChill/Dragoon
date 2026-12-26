//! Forwards fast stores to later fast loads within the same basic block.
//!
//! Only valid when the emulator promises that no other thread or device changes plain memory while a region runs (a single
//! guest core, taking turns, or rounds between polls: `docs/memory-ordering.md`).
//!
//! All stores stay untouched so guest memory contents, rollback snapshots and dirty marks do not change. Only `Known::Fast`
//! loads in a non-mirrored single-piece memory space are forwarded, eliminating store-to-load forwarding (STLF) stalls such
//! as two 32-bit stores followed by a 64-bit load (or a single 32-bit store overlapping one half of a 64-bit load) as well
//! as exact and narrow-from-wide reloads.

use crate::cfg::Cfg;
use crate::guest::{Guest, Reg, Space, SpaceId};
use crate::hash::Set;
use crate::ir::*;

/// Stands for address 0, the root of constant plain-memory addresses.
const FIXED: Value = Value(u32::MAX);
/// Keeps canonical offsets well inside `±2^30` so differences never alias modulo `2^32`.
const NEAR: i64 = 1 << 29;
/// Bounded store window per basic block so compile time stays linear in code size.
const WINDOW: usize = 8;

/// A canonicalized address `(root, offset)` within a block.
#[derive(Clone, Copy)]
struct Origin {
    root: Value,
    offset: i64,
}

impl Origin {
    fn new(root: Value) -> Self {
        Self { root, offset: 0 }
    }
}

/// A recent `Known::Fast` store in the current basic block.
#[derive(Clone, Copy)]
struct Tracked {
    space: SpaceId,
    root: Value,
    offset: i64,
    bytes: u8,
    big: bool,
    value: Value,
    ty: Type,
}

/// How a forwarded load was rewritten.
enum Rewrite {
    /// Replace every use of the load with an existing value and drop the load instruction.
    Existing(Value),
    /// The load's own instruction was overwritten in place (with optional helper instructions already emitted before it).
    InPlace,
}

/// Key used to recognize cross-block 32-bit stores that may stall a later 64-bit load in the store buffer.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RootKey {
    Reg(Reg),
    Value(Value),
    Fixed,
}

fn root_key(f: &Function, root: Value) -> RootKey {
    if root == FIXED {
        RootKey::Fixed
    } else if let Op::Get(r) = f.inst(root).op {
        RootKey::Reg(r)
    } else {
        RootKey::Value(root)
    }
}

/// Whether a store is guaranteed to have reached plain memory by the time the next instruction runs.
///
/// When `faults_leave` is true (a faulting guarded access leaves the region without resuming), any unprotected
/// `Known::Address`/`Known::Marked` store in a guarded space that did not fault touched plain memory.
fn store_fast(s: &Space, known: Known, faults_leave: bool) -> bool {
    known == Known::Fast
        || (known == Known::Address && !s.guarded && s.protect.is_none())
        || (faults_leave && s.guarded && s.protect.is_none() && known != Known::Nothing)
}

/// Whether a load may be forwarded from a tracked store or split on a cross-block STLF hazard.
fn load_fast(s: &Space, known: Known, faults_leave: bool) -> bool {
    known == Known::Fast || (faults_leave && s.guarded && known != Known::Nothing)
}

/// Forwards `Known::Fast` stores to later `Known::Fast` loads in each basic block, and splits `Known::Fast` 64-bit loads
/// that overlap a 32-bit store in the same region into two 32-bit loads to avoid cross-block STLF stalls. Returns true if
/// any load was rewritten.
pub fn forward(g: &Guest, f: &mut Function) -> bool {
    forward_inner(g, f, false)
}

/// Like [`forward`], and also forwards/splits unprotected guarded accesses when faulting accesses always leave the region
/// without resuming (so reaching the next instruction proves a store hit plain memory, and any fault on a split load leaves
/// before modifying state).
pub fn forward_guarded(g: &Guest, f: &mut Function) -> bool {
    forward_inner(g, f, true)
}

fn forward_inner(g: &Guest, f: &mut Function, faults_leave: bool) -> bool {
    if !g.spaces.iter().any(|s| s.piece().is_some()) {
        return false;
    }
    let cfg = Cfg::new(f).expect("the region is broken");
    let mut origins: Vec<Origin> = (0..f.insts.len() as u32).map(|i| Origin::new(Value(i))).collect();
    let mut replace: Vec<Option<Value>> = vec![None; f.insts.len()];

    // Pre-scan fast 32-bit stores so 64-bit loads in other blocks (after intervening branches or unrelated stores)
    // can be split into two 32-bit loads that hit exact-width hardware STLF.
    let mut narrow32: Set<(SpaceId, RootKey, i64, bool)> = Set::default();
    for &b in &cfg.order {
        for &v in &f.blocks[b].insts {
            if let Op::Store { acc, base, offset, known, .. } = f.inst(v).op
                && acc.bytes == 4
            {
                let s = &g.spaces[acc.space.0 as usize];
                if store_fast(s, known, faults_leave)
                    && let Some((root, off)) = canonical(f, s, &origins, base, offset, 4)
                {
                    narrow32.insert((acc.space, root_key(f, root), off, acc.big));
                }
            }
            origins[v.0 as usize] = compute_origin(f, &origins, &replace, v);
        }
    }

    let mut changed = false;
    let mut any_replaced = false;

    for &b in &cfg.order {
        let old = std::mem::take(&mut f.blocks[b].insts);
        let mut out = Vec::with_capacity(old.len());
        let mut stores: Vec<Tracked> = Vec::with_capacity(WINDOW);

        for v in old {
            let inst = *f.inst(v);
            match inst.op {
                Op::Store { acc, base, offset, value, known, .. } => {
                    let base = resolve(&replace, base);
                    let value = resolve(&replace, value);
                    let s = &g.spaces[acc.space.0 as usize];
                    if store_fast(s, known, faults_leave)
                        && acc.bytes <= 8
                        && let Some((root, off)) = canonical(f, s, &origins, base, offset, acc.bytes)
                    {
                        let end = off + i64::from(acc.bytes);
                        stores.retain(|e| {
                            if e.space != acc.space {
                                return true;
                            }
                            if e.root != root {
                                return false;
                            }
                            let e_end = e.offset + i64::from(e.bytes);
                            e_end <= off || end <= e.offset
                        });
                        if stores.len() == WINDOW {
                            stores.remove(0);
                        }
                        let ty = f.inst(value).ty.unwrap();
                        stores.push(Tracked {
                            space: acc.space,
                            root,
                            offset: off,
                            bytes: acc.bytes,
                            big: acc.big,
                            value,
                            ty,
                        });
                    } else {
                        stores.clear();
                    }
                    out.push(v);
                }
                Op::Load { acc, base, offset, known, exit } => {
                    let base = resolve(&replace, base);
                    let s = &g.spaces[acc.space.0 as usize];
                    let load_ty = inst.ty.unwrap();
                    if !load_fast(s, known, faults_leave) {
                        // A slow-path load handler may have device side effects.
                        stores.clear();
                        out.push(v);
                    } else if acc.bytes <= 8
                        && let Some((root, off)) = canonical(f, s, &origins, base, offset, acc.bytes)
                        && let Some(rw) = try_forward(
                            f, &mut out, &stores, &narrow32, v, load_ty, acc, base, offset, known, exit, root, off,
                        )
                    {
                        changed = true;
                        match rw {
                            Rewrite::Existing(rep) => {
                                replace[v.0 as usize] = Some(rep);
                                any_replaced = true;
                            }
                            Rewrite::InPlace => {
                                out.push(v);
                            }
                        }
                    } else {
                        out.push(v);
                    }
                }
                Op::Call { .. } | Op::Cas { .. } | Op::Fence | Op::Poll { .. } => {
                    stores.clear();
                    out.push(v);
                }
                _ => {
                    out.push(v);
                }
            }
            if (v.0 as usize) < origins.len() && replace[v.0 as usize].is_none() {
                origins[v.0 as usize] = compute_origin(f, &origins, &replace, v);
            }
        }
        f.blocks[b].insts = out;
    }

    if any_replaced {
        rewrite_uses(f, &replace);
    }
    changed
}

fn resolve(replace: &[Option<Value>], mut v: Value) -> Value {
    while let Some(&Some(to)) = replace.get(v.0 as usize) {
        v = to;
    }
    v
}

fn compute_origin(f: &Function, origins: &[Origin], replace: &[Option<Value>], v: Value) -> Origin {
    let of = |x: Value| {
        let x = resolve(replace, x);
        origins.get(x.0 as usize).copied().unwrap_or_else(|| Origin::new(x))
    };
    let constant = |x: Value| {
        let x = resolve(replace, x);
        match *f.inst(x) {
            Inst { op: Op::Const(c), ty: Some(t) } => Some(t.signed(c)),
            _ => None,
        }
    };
    let moved = |x: Value, by: i64| {
        let o = of(x);
        if o.root == FIXED {
            return None;
        }
        let offset = o.offset.checked_add(by).filter(|&d| (-NEAR..NEAR).contains(&d))?;
        Some(Origin { root: o.root, offset })
    };
    let found = match f.inst(v).op {
        Op::Bin(Bin::Add, a, b) => match (constant(a), constant(b)) {
            (_, Some(c)) => moved(a, c),
            (Some(c), _) => moved(b, c),
            _ => None,
        },
        Op::Bin(Bin::Sub, a, b) => constant(b).and_then(|c| moved(a, c.checked_neg()?)),
        _ => None,
    };
    found.unwrap_or_else(|| Origin::new(v))
}

/// Canonical `(root, offset)` for an access in a single-piece non-mirrored space.
fn canonical(f: &Function, s: &Space, origins: &[Origin], base: Value, offset: i32, bytes: u8) -> Option<(Value, i64)> {
    let piece = s.piece()?;
    if let Op::Const(x) = f.inst(base).op {
        let start = s.addr.cut(x.wrapping_add(offset as u64));
        let at = s.plain(start)?;
        return (at + u64::from(bytes) <= piece).then_some((FIXED, at as i64));
    }
    let o = origins.get(base.0 as usize).copied().unwrap_or_else(|| Origin::new(base));
    if o.root == FIXED {
        return None;
    }
    let off = o.offset.checked_add(i64::from(offset))?;
    (-NEAR..NEAR).contains(&off).then_some((o.root, off))
}

fn push_inst(f: &mut Function, out: &mut Vec<Value>, op: Op, ty: Type) -> Value {
    f.insts.push(Inst { op, ty: Some(ty) });
    let v = Value(f.insts.len() as u32 - 1);
    out.push(v);
    v
}

#[allow(clippy::too_many_arguments)]
fn try_forward(
    f: &mut Function,
    out: &mut Vec<Value>,
    stores: &[Tracked],
    narrow32: &Set<(SpaceId, RootKey, i64, bool)>,
    load_v: Value,
    load_ty: Type,
    acc: Access,
    base: Value,
    offset: i32,
    known: Known,
    exit: Snap,
    root: Value,
    off: i64,
) -> Option<Rewrite> {
    // 1. Contained inside a single tracked store (covers exact-width and wide-to-narrow reloads).
    let end = off + i64::from(acc.bytes);
    if let Some(e) = stores.iter().rev().find(|e| {
        e.space == acc.space
            && e.root == root
            && e.offset <= off
            && end <= e.offset + i64::from(e.bytes)
            && (acc.bytes == 1 || e.big == acc.big)
    }) {
        let delta = (off - e.offset) as u32;
        let shift = if e.big { (u32::from(e.bytes) - delta - u32::from(acc.bytes)) * 8 } else { delta * 8 };
        return Some(emit_slice(f, out, load_v, e.value, e.ty, shift, acc.bytes, acc.signed, load_ty));
    }

    // 2. 64-bit load overlapping one or both halves of 32-bit stores at `off` and `off + 4`.
    if acc.bytes == 8 {
        let find4 = |at: i64| {
            stores
                .iter()
                .rev()
                .find(|e| e.space == acc.space && e.root == root && e.offset == at && e.bytes == 4 && e.big == acc.big)
                .copied()
        };
        let lo_addr = find4(off);
        let hi_addr = find4(off + 4);
        match (lo_addr, hi_addr) {
            (Some(e0), Some(e1)) => {
                let (hi, lo) = if acc.big { (e0, e1) } else { (e1, e0) };
                return Some(emit_join32(f, out, load_v, (hi.value, hi.ty), (lo.value, lo.ty)));
            }
            (Some(e0), None) => {
                // Only [off..off+4) is in the store buffer; load [off+4..off+8) with a non-overlapping 4-byte load.
                let hi_offset = offset.checked_add(4)?;
                let half_acc = Access { bytes: 4, signed: false, ..acc };
                let other =
                    push_inst(f, out, Op::Load { acc: half_acc, base, offset: hi_offset, known, exit }, Type::I32);
                let (hi, lo) = if acc.big {
                    ((e0.value, e0.ty), (other, Type::I32))
                } else {
                    ((other, Type::I32), (e0.value, e0.ty))
                };
                return Some(emit_join32(f, out, load_v, hi, lo));
            }
            (None, Some(e1)) => {
                // Only [off+4..off+8) is in the store buffer (e.g. hoisted high word + in-loop low word);
                // load [off..off+4) with a non-overlapping 4-byte load.
                let half_acc = Access { bytes: 4, signed: false, ..acc };
                let other = push_inst(f, out, Op::Load { acc: half_acc, base, offset, known, exit }, Type::I32);
                let (hi, lo) = if acc.big {
                    ((other, Type::I32), (e1.value, e1.ty))
                } else {
                    ((e1.value, e1.ty), (other, Type::I32))
                };
                return Some(emit_join32(f, out, load_v, hi, lo));
            }
            (None, None) => {
                // Cross-block STLF hazard: if any 32-bit store in this region wrote to `[off..off+4)` or `[off+4..off+8)`
                // through the same root/register, split the 64-bit load into two 32-bit loads so hardware STLF hits cleanly
                // even across intervening branches or unrelated stores.
                let key = root_key(f, root);
                if narrow32.contains(&(acc.space, key, off, acc.big))
                    || narrow32.contains(&(acc.space, key, off + 4, acc.big))
                {
                    let hi_offset = offset.checked_add(4)?;
                    let half_acc = Access { bytes: 4, signed: false, ..acc };
                    let a0 = push_inst(f, out, Op::Load { acc: half_acc, base, offset, known, exit }, Type::I32);
                    let a1 =
                        push_inst(f, out, Op::Load { acc: half_acc, base, offset: hi_offset, known, exit }, Type::I32);
                    let (hi, lo) =
                        if acc.big { ((a0, Type::I32), (a1, Type::I32)) } else { ((a1, Type::I32), (a0, Type::I32)) };
                    return Some(emit_join32(f, out, load_v, hi, lo));
                }
            }
        }
    }

    None
}

/// Emits extraction of `bytes * 8` bits starting at `shift` from `val`, extended to `load_ty`.
#[allow(clippy::too_many_arguments)]
fn emit_slice(
    f: &mut Function,
    out: &mut Vec<Value>,
    load_v: Value,
    val: Value,
    val_ty: Type,
    shift: u32,
    bytes: u8,
    signed: bool,
    load_ty: Type,
) -> Rewrite {
    if let Op::Const(c) = f.inst(val).op {
        let mask = u64::MAX >> (64 - u32::from(bytes) * 8);
        let raw = (c >> shift) & mask;
        let unused = 64 - u32::from(bytes) * 8;
        let ext = if signed { (((raw << unused) as i64) >> unused) as u64 } else { raw };
        f.insts[load_v.0 as usize].op = Op::Const(load_ty.cut(ext));
        return Rewrite::InPlace;
    }

    let mut cur = val;
    let mut cur_ty = val_ty;

    if bytes == 8 {
        debug_assert!(shift == 0 && cur_ty == Type::I64 && load_ty == Type::I64);
        return Rewrite::Existing(cur);
    }

    if bytes == 4 {
        if shift > 0 {
            let s = push_inst(f, out, Op::Const(u64::from(shift)), cur_ty);
            if cur_ty == load_ty && !signed && shift == 32 {
                // `cur_ty == I64`, `shift == 32`: logical right shift by 32 already zero-extends the 32-bit result.
                f.insts[load_v.0 as usize].op = Op::Bin(Bin::ShrU, cur, s);
                return Rewrite::InPlace;
            }
            cur = push_inst(f, out, Op::Bin(Bin::ShrU, cur, s), cur_ty);
        }
        if cur_ty == Type::I64 && load_ty == Type::I32 {
            f.insts[load_v.0 as usize].op = Op::Cast(Cast::Trunc, cur);
            return Rewrite::InPlace;
        }
        if cur_ty == Type::I32 && load_ty == Type::I32 {
            return Rewrite::Existing(cur);
        }
        // `load_ty == Type::I64`: narrow to I32 first if needed so upper 32 bits are discarded.
        if cur_ty == Type::I64 {
            cur = push_inst(f, out, Op::Cast(Cast::Trunc, cur), Type::I32);
        }
        let cast = if signed { Cast::SExt } else { Cast::ZExt };
        f.insts[load_v.0 as usize].op = Op::Cast(cast, cur);
        return Rewrite::InPlace;
    }

    // `bytes` is 1 or 2.
    if shift > 0 {
        let s = push_inst(f, out, Op::Const(u64::from(shift)), cur_ty);
        cur = push_inst(f, out, Op::Bin(Bin::ShrU, cur, s), cur_ty);
    }
    if cur_ty != load_ty {
        let cast = if load_ty == Type::I32 { Cast::Trunc } else { Cast::ZExt };
        cur = push_inst(f, out, Op::Cast(cast, cur), load_ty);
        cur_ty = load_ty;
    }
    debug_assert_eq!(cur_ty, load_ty);
    if signed {
        let ext = if bytes == 1 { Un::SExt8 } else { Un::SExt16 };
        f.insts[load_v.0 as usize].op = Op::Un(ext, cur);
    } else {
        let mask = push_inst(f, out, Op::Const((1u64 << (u32::from(bytes) * 8)) - 1), load_ty);
        f.insts[load_v.0 as usize].op = Op::Bin(Bin::And, cur, mask);
    }
    Rewrite::InPlace
}

/// Combines two 32-bit values `(hi << 32) | (lo & 0xffff_ffff)` into `load_v` (`Type::I64`).
fn emit_join32(
    f: &mut Function,
    out: &mut Vec<Value>,
    load_v: Value,
    (hi, hi_ty): (Value, Type),
    (lo, lo_ty): (Value, Type),
) -> Rewrite {
    let hi_c = match f.inst(hi).op {
        Op::Const(c) => Some((c & 0xffff_ffff) << 32),
        _ => None,
    };
    let lo_c = match f.inst(lo).op {
        Op::Const(c) => Some(c & 0xffff_ffff),
        _ => None,
    };
    if let (Some(h), Some(l)) = (hi_c, lo_c) {
        f.insts[load_v.0 as usize].op = Op::Const(h | l);
        return Rewrite::InPlace;
    }

    let hi64 = match hi_c {
        Some(h) => push_inst(f, out, Op::Const(h), Type::I64),
        None => {
            let h = if hi_ty == Type::I32 { push_inst(f, out, Op::Cast(Cast::ZExt, hi), Type::I64) } else { hi };
            let c32 = push_inst(f, out, Op::Const(32), Type::I64);
            push_inst(f, out, Op::Bin(Bin::Shl, h, c32), Type::I64)
        }
    };
    let lo64 = match lo_c {
        Some(l) => push_inst(f, out, Op::Const(l), Type::I64),
        None if lo_ty == Type::I32 => push_inst(f, out, Op::Cast(Cast::ZExt, lo), Type::I64),
        None => {
            let mask = push_inst(f, out, Op::Const(0xffff_ffff), Type::I64);
            push_inst(f, out, Op::Bin(Bin::And, lo, mask), Type::I64)
        }
    };
    f.insts[load_v.0 as usize].op = Op::Bin(Bin::Or, hi64, lo64);
    Rewrite::InPlace
}

fn rewrite_uses(f: &mut Function, replace: &[Option<Value>]) {
    let fix = |v: &mut Value| *v = resolve(replace, *v);
    f.insts.iter_mut().for_each(|i| i.op.operands_mut(fix));
    f.args.iter_mut().for_each(fix);
    f.maps.iter_mut().flatten().for_each(|(_, v)| fix(v));
    for s in &mut f.snaps {
        for pc in [Some(&mut s.pc), s.next.as_mut()].into_iter().flatten() {
            if let Pc::Value(v) = pc {
                fix(v);
            }
        }
    }
    for b in &mut f.blocks {
        if let Term::Branch(c, ..) = &mut b.term {
            fix(c);
        }
        for e in b.term.edges_mut() {
            e.args.iter_mut().for_each(fix);
        }
    }
}
