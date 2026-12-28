//! Dragoon IR to Cranelift IR, one instruction at a time.

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{self as clif, AbiParam, InstBuilder, MemFlagsData, SigRef, types};
use cranelift_codegen::isa::{CallConv, TargetIsa};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use dragoon_ir::Guest;
use dragoon_ir::guest::{Base, ByteMap, Reg, Space, Storage};
use dragoon_ir::ir::{
    Access, Ask, Bin, Block, Cast, Cmp, Edge, Function, Known, Leave, Op, Pc, Snap, Term, Type, Un, Value,
};
use dragoon_runtime::{Direct, Exit, Handlers, Hashed, Layout, Links, Loaded, Setup};

struct Lower<'a, 'b> {
    fb: FunctionBuilder<'b>,
    g: &'a Guest,
    f: &'a Function,
    layout: &'a Layout,
    handlers: &'a Handlers,
    exits: &'a [Exit],
    state: clif::Value,
    /// Pointers to the memory spaces the region uses.
    bases: Vec<Option<clif::Value>>,
    /// In integer or floating-point form, whichever defined them.
    values: Vec<Option<clif::Value>>,
    blocks: Vec<clif::Block>,
    sigs: [SigRef; 3],
    region: SigRef,
    /// The cycle counter. In memory it would cost 9 to 16% (`docs/registers.md`).
    count: Variable,
}

const TRUSTED: MemFlagsData = MemFlagsData::trusted();

fn signature(cc: CallConv, params: usize, returns: usize) -> clif::Signature {
    let mut s = clif::Signature::new(cc);
    s.params = vec![AbiParam::new(types::I64); params];
    s.returns = vec![AbiParam::new(types::I64); returns];
    s
}

/// What regions look like to each other. The convention saves no registers, so entering one costs nothing.
fn region() -> clif::Signature {
    signature(CallConv::Tail, 1, 1)
}

/// `fn(state, code)`: calls the region at `code`.
pub(crate) fn entry(func: &mut clif::Function, ctx: &mut FunctionBuilderContext, isa: &dyn TargetIsa) {
    // As `Enter` has it.
    let cc = if cfg!(target_arch = "x86_64") { CallConv::SystemV } else { isa.default_call_conv() };
    func.signature = signature(cc, 2, 1);
    let mut fb = FunctionBuilder::new(func, ctx);
    let sig = fb.import_signature(region());
    let b = fb.create_block();
    fb.append_block_params_for_function_params(b);
    fb.switch_to_block(b);
    let (state, code) = (fb.block_params(b)[0], fb.block_params(b)[1]);
    let call = fb.ins().call_indirect(sig, code, &[state]);
    let exit = fb.inst_results(call)[0];
    fb.ins().return_(&[exit]);
    fb.seal_all_blocks();
    fb.finalize(isa.frontend_config());
}

pub(crate) fn lower(
    func: &mut clif::Function,
    ctx: &mut FunctionBuilderContext,
    isa: &dyn TargetIsa,
    f: &Function,
    setup: &Setup,
    exits: &[Exit],
) {
    let Setup { guest: g, layout, handlers } = setup;
    let cc = isa.default_call_conv();
    func.signature = region();
    let mut fb = FunctionBuilder::new(func, ctx);
    // Windows gives a `Loaded` back through a pointer in front of the arguments.
    let load = if cfg!(windows) { (4, 0) } else { (3, 2) };
    let sigs = [load, (4, 1), (6, 1)].map(|(p, r)| fb.import_signature(signature(cc, p, r)));
    let region = fb.import_signature(region());
    let blocks: Vec<_> = f.blocks.iter().map(|_| fb.create_block()).collect();
    fb.append_block_params_for_function_params(blocks[0]);
    fb.switch_to_block(blocks[0]);
    let state = fb.block_params(blocks[0])[0];

    let mut used = vec![false; g.spaces.len()];
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        if let Op::Load { acc: Access { space, .. }, .. }
        | Op::Store { acc: Access { space, .. }, .. }
        | Op::Cas { acc: Access { space, .. }, .. }
        | Op::Check { space, .. } = f.inst(*i).op
        {
            used[space.0 as usize] = true;
        }
    }
    let bases =
        used.iter().zip(&layout.bases).map(|(&used, &at)| used.then(|| fb.ins().load(types::I64, TRUSTED, state, at)));
    let bases = bases.collect();

    let count = fb.declare_var(types::I64);
    let c = fb.ins().load(types::I64, TRUSTED, state, layout.cycles);
    fb.def_var(count, c);
    let values = vec![None; f.insts.len()];
    let mut l = Lower { fb, g, f, layout, handlers, exits, state, bases, values, blocks, sigs, region, count };
    for (b, data) in f.blocks.iter().enumerate() {
        for &p in &data.params {
            let v = l.fb.append_block_param(l.blocks[b], ty(f.inst(p).ty.unwrap()));
            l.values[p.0 as usize] = Some(v);
        }
    }
    // Definitions must be lowered before their uses. The builder makes blocks in any order, so go by dominance.
    for b in order(f) {
        if b != 0 {
            l.fb.switch_to_block(l.blocks[b]);
        }
        l.block(b);
    }
    l.fb.seal_all_blocks();
    l.fb.finalize(isa.frontend_config());
}

/// Reverse postorder.
fn order(f: &Function) -> Vec<usize> {
    let (mut out, mut seen, mut stack) = (vec![], vec![false; f.blocks.len()], vec![(0, 0)]);
    seen[0] = true;
    while let Some((b, i)) = stack.pop() {
        match f.blocks[b].term.edge(i) {
            Some(e) => {
                stack.push((b, i + 1));
                let to = e.to.0 as usize;
                if !std::mem::replace(&mut seen[to], true) {
                    stack.push((to, 0));
                }
            }
            None => out.push(b),
        }
    }
    out.reverse();
    out
}

fn ty(t: Type) -> clif::Type {
    match t {
        Type::I1 => types::I8,
        Type::I32 => types::I32,
        Type::I64 => types::I64,
        Type::V128 => unimplemented!("vectors"),
    }
}

fn float(t: Type) -> clif::Type {
    if t == Type::I32 { types::F32 } else { types::F64 }
}

fn sized(bytes: u8) -> clif::Type {
    clif::Type::int(u16::from(bytes) * 8).unwrap()
}

impl Lower<'_, '_> {
    /// The value in either form, for uses that do not care.
    fn any(&self, v: Value) -> clif::Value {
        self.values[v.0 as usize].expect("used before it is defined")
    }

    /// The value as an integer.
    fn v(&mut self, v: Value) -> clif::Value {
        let x = self.any(v);
        let t = self.fb.func.dfg.value_type(x);
        if t.is_float() { self.fb.ins().bitcast(t.as_int(), MemFlagsData::new(), x) } else { x }
    }

    /// The value as floating point.
    fn f(&mut self, v: Value) -> clif::Value {
        let (x, t) = (self.any(v), float(self.ty(v)));
        if self.fb.func.dfg.value_type(x) == t { x } else { self.fb.ins().bitcast(t, MemFlagsData::new(), x) }
    }

    fn ty(&self, v: Value) -> Type {
        self.f.inst(v).ty.unwrap()
    }

    fn iconst(&mut self, t: Type, x: u64) -> clif::Value {
        self.fb.ins().iconst(ty(t), t.cut(x) as i64)
    }

    fn imm64(&mut self, x: u64) -> clif::Value {
        self.fb.ins().iconst(types::I64, x as i64)
    }

    fn put(&mut self, v: clif::Value, at: i32) {
        self.fb.ins().store(TRUSTED, v, self.state, at);
    }

    fn block(&mut self, b: usize) {
        let f = self.f;
        for &v in &f.blocks[b].insts {
            self.values[v.0 as usize] = self.inst(f.inst(v).op, f.inst(v).ty);
        }
        match &f.blocks[b].term {
            Term::Jump(e) => {
                let (to, args) = self.edge(e);
                self.fb.ins().jump(to, &args);
            }
            Term::Branch(c, t, e) => {
                let c = self.v(*c);
                let ((t, ta), (e, ea)) = (self.edge(t), self.edge(e));
                self.fb.ins().brif(c, t, &ta, e, &ea);
            }
            Term::Leave(how, s) => {
                if !matches!(how, Leave::Stop(_)) {
                    self.link(*s);
                }
                self.leave(*s);
            }
            Term::Enter(_) => panic!("a function of Cranelift has one entry"),
        }
    }

    fn edge(&mut self, e: &Edge) -> (clif::Block, Vec<clif::BlockArg>) {
        let Block(to) = e.to;
        (self.blocks[to as usize], e.args.iter().map(|&a| self.v(a).into()).collect())
    }

    /// Writes the dirty registers back.
    fn registers(&mut self, s: Snap) {
        for &(Reg(r), v) in self.f.snap(s).1 {
            let v = self.any(v);
            self.put(v, self.g.regs[r as usize].offset as i32);
        }
    }

    /// Writes what the exit table cannot know.
    fn sync(&mut self, s: Snap) {
        self.registers(s);
        self.save_cycles();
        let (snap, _) = self.f.snap(s);
        for (pc, at) in [(Some(snap.pc), self.layout.pc), (snap.next, self.layout.next)] {
            if let Some(Pc::Value(v)) = pc {
                let wide = self.wide(v);
                self.put(wide, at);
            }
        }
    }

    fn save_cycles(&mut self) {
        let c = self.fb.use_var(self.count);
        self.put(c, self.layout.cycles);
    }

    fn tick(&mut self, n: u32) {
        if n != 0 {
            let c = self.fb.use_var(self.count);
            let c = self.fb.ins().iadd_imm_s(c, i64::from(n));
            self.fb.def_var(self.count, c);
        }
    }

    /// Jumps to the region for the exit's pc if there is one. The code after this is for when there is not.
    fn link(&mut self, s: Snap) {
        let (snap, _) = self.f.snap(s);
        let (Some(links), None) = (self.layout.links, snap.next) else { return };
        let (hit, code) = match links {
            Links::Hashed(links) => self.hashed(links, snap.pc),
            Links::Direct(links) => match self.direct(links, snap.pc) {
                Some(found) => found,
                None => return,
            },
        };
        let (go, cold) = self.unless(hit);
        self.fb.switch_to_block(go);
        self.registers(s);
        self.tick(snap.cycles);
        self.save_cycles();
        self.fb.ins().return_call_indirect(self.region, code, &[self.state]);
        self.fb.switch_to_block(cold);
    }

    /// Whether the table has a region for the pc, and where it is.
    fn hashed(&mut self, links: Hashed, pc: Pc) -> (clif::Value, clif::Value) {
        // Without a computed pc the place in the table is known now.
        let (pc, at) = match pc {
            Pc::Const(pc) => (self.imm64(pc), Err(links.index(pc) as i32 * 16)),
            Pc::Value(v) => {
                let pc = self.wide(v);
                let i = self.fb.ins().ushr_imm_u(pc, i64::from(links.shift));
                let i = self.fb.ins().band_imm_u(i, (1 << links.bits) - 1);
                (pc, Ok(self.fb.ins().ishl_imm_u(i, 4)))
            }
        };
        let table = self.fb.ins().load(types::I64, TRUSTED, self.state, links.table);
        let (entry, offset) = match at {
            Ok(at) => (self.fb.ins().iadd(table, at), 0),
            Err(offset) => (table, offset),
        };
        let found = self.fb.ins().load(types::I64, TRUSTED, entry, offset);
        let code = self.fb.ins().load(types::I64, TRUSTED, entry, offset + 8);
        (self.fb.ins().icmp(IntCC::Equal, found, pc), code)
    }

    /// The same for a table with one entry for each pc. None if this one has no entry.
    fn direct(&mut self, links: Direct, pc: Pc) -> Option<(clif::Value, clif::Value)> {
        let (at, inside) = match pc {
            Pc::Const(pc) => (self.imm64(links.index(pc)? as u64 * 8), None),
            Pc::Value(v) => {
                let pc = self.wide(v);
                let start = self.imm64(links.start);
                let i = self.fb.ins().isub(pc, start);
                let i = self.fb.ins().rotr_imm_u(i, i64::from(links.shift));
                let inside = self.fb.ins().icmp_imm_u(IntCC::UnsignedLessThan, i, i64::from(links.count));
                // Without a jump, a pc outside the table has to look somewhere else.
                let none = self.imm64(0);
                let i = self.fb.ins().select(inside, i, none);
                (self.fb.ins().ishl_imm_u(i, 3), Some(inside))
            }
        };
        let table = self.fb.ins().load(types::I64, TRUSTED, self.state, links.table);
        let entry = self.fb.ins().iadd(table, at);
        // It is read only once: another thread may change it.
        let code = self.fb.ins().load(types::I64, TRUSTED, entry, 0);
        let some = self.fb.ins().icmp_imm_u(IntCC::NotEqual, code, 0);
        let hit = inside.map_or(some, |inside| self.fb.ins().band(inside, some));
        Some((hit, code))
    }

    fn exit(&mut self, s: Snap) -> clif::Value {
        self.imm64(&raw const self.exits[s.0 as usize] as u64)
    }

    fn leave(&mut self, s: Snap) {
        self.sync(s);
        let e = self.exit(s);
        self.fb.ins().return_(&[e]);
    }

    /// Continues in a new block if `ok`. Gives the cold block for the other case, which is current afterwards.
    fn unless(&mut self, ok: clif::Value) -> (clif::Block, clif::Block) {
        let (go, cold) = (self.fb.create_block(), self.fb.create_block());
        self.fb.set_cold_block(cold);
        self.fb.ins().brif(ok, go, &[], cold, &[]);
        self.fb.switch_to_block(cold);
        (go, cold)
    }

    fn wide(&mut self, v: Value) -> clif::Value {
        match self.ty(v) {
            Type::I64 => self.v(v),
            _ => {
                let v = self.v(v);
                self.fb.ins().uextend(types::I64, v)
            }
        }
    }

    fn call(&mut self, sig: usize, target: usize, args: &[clif::Value]) -> Vec<clif::Value> {
        let target = self.imm64(target as u64);
        let call = self.fb.ins().call_indirect(self.sigs[sig], target, args);
        let r = self.fb.inst_results(call).to_vec();
        // A handler may have moved the counter.
        let c = self.fb.ins().load(types::I64, TRUSTED, self.state, self.layout.cycles);
        self.fb.def_var(self.count, c);
        r
    }

    /// Leaves if a slow path said so. It has applied the exit itself, which the low bit reports.
    fn leave_if(&mut self, leave: clif::Value, s: Snap, go: clif::Block, args: &[clif::BlockArg]) {
        let out = self.fb.create_block();
        self.fb.set_cold_block(out);
        self.fb.ins().brif(leave, out, &[], go, args);
        self.fb.switch_to_block(out);
        let e = self.imm64(&raw const self.exits[s.0 as usize] as u64 | 1);
        self.fb.ins().return_(&[e]);
        self.fb.switch_to_block(go);
    }

    /// The address, whether it is a multiple of `align` in plain memory, and its offset in the space.
    fn address(
        &mut self,
        acc: Access,
        align: u8,
        (base, offset, known): (Value, i32, Known),
    ) -> (clif::Value, Option<clif::Value>, clif::Value) {
        let s: &Space = &self.g.spaces[acc.space.0 as usize];
        let t = s.addr;
        let base = self.v(base);
        let addr = if offset == 0 { base } else { self.fb.ins().iadd_imm_s(base, i64::from(offset)) };
        // The alignment and range checks are one comparison.
        let low = u64::from(align) - 1;
        let (mask, value) = (t.cut(s.check_mask | low), s.check_value & !low);
        let plain = (mask != 0 && known == Known::Nothing).then(|| {
            let mask = self.iconst(t, mask);
            let value = self.iconst(t, value);
            let bits = self.fb.ins().band(addr, mask);
            self.fb.ins().icmp(IntCC::Equal, bits, value)
        });
        let mask = self.iconst(t, s.offset_mask);
        let at = self.fb.ins().band(addr, mask);
        let widen = |l: &mut Self, v| if t == Type::I64 { v } else { l.fb.ins().uextend(types::I64, v) };
        let (addr, at) = (widen(self, addr), widen(self, at));
        (addr, plain, at)
    }

    /// The host address of guest byte `at`, and whether host order differs from the access's.
    fn host(&mut self, acc: Access, at: clif::Value) -> (clif::Value, bool) {
        let space = acc.space.0 as usize;
        let (at, swap) = match self.g.spaces[space].storage {
            Storage::Bytes => (at, acc.big && acc.bytes > 1),
            Storage::HostWords if acc.bytes < 4 => {
                (self.fb.ins().bxor_imm_s(at, i64::from(4 - acc.bytes)), !acc.big && acc.bytes > 1)
            }
            Storage::HostWords => (at, !acc.big),
        };
        (self.fb.ins().iadd(self.bases[space].unwrap(), at), swap)
    }

    fn flags(&self, acc: Access) -> MemFlagsData {
        if self.g.spaces[acc.space.0 as usize].unaligned { MemFlagsData::new().with_notrap() } else { TRUSTED }
    }

    /// What the table's offset counts from.
    fn root(&self, t: ByteMap, space: usize) -> clif::Value {
        match t.base {
            Base::State => self.state,
            Base::Memory => self.bases[space].unwrap(),
            Base::Zero => unreachable!("this backend has no flat memory"),
        }
    }

    /// Words of a doubleword in [`Storage::HostWords`] are in guest order.
    fn halves(&self, acc: Access) -> bool {
        acc.bytes == 8 && self.g.spaces[acc.space.0 as usize].storage == Storage::HostWords
    }

    fn inst(&mut self, op: Op, result: Option<Type>) -> Option<clif::Value> {
        Some(match op {
            Op::Param => unreachable!(),
            Op::Const(x) => self.iconst(result.unwrap(), x),
            Op::Assumed(i) => self.iconst(result.unwrap(), self.f.assumptions[i as usize].value),
            Op::Bin(op @ (Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv), a, b) => {
                let (a, b) = (self.f(a), self.f(b));
                let r = match op {
                    Bin::FAdd => self.fb.ins().fadd(a, b),
                    Bin::FSub => self.fb.ins().fsub(a, b),
                    Bin::FMul => self.fb.ins().fmul(a, b),
                    _ => self.fb.ins().fdiv(a, b),
                };
                self.nan_first(result.unwrap(), r, &[b, a])
            }
            Op::Fma { sub, a, b, c } => self.fma(sub, [a, b, c], result.unwrap()),
            Op::Bin(op, a, b) => {
                let (t, a, b) = (self.ty(a), self.v(a), self.v(b));
                self.bin(op, t, a, b)
            }
            Op::Un(op @ (Un::FSqrt | Un::FNearest | Un::FTrunc | Un::FCeil | Un::FFloor), a) => {
                let a = self.f(a);
                let r = match op {
                    Un::FSqrt => self.fb.ins().sqrt(a),
                    Un::FNearest => self.fb.ins().nearest(a),
                    Un::FTrunc => self.fb.ins().trunc(a),
                    Un::FCeil => self.fb.ins().ceil(a),
                    _ => self.fb.ins().floor(a),
                };
                if op == Un::FSqrt { self.nan_first(result.unwrap(), r, &[a]) } else { r }
            }
            Op::Un(op, a) => {
                let (t, a) = (ty(self.ty(a)), self.v(a));
                let mut low = |t2| {
                    let x = self.fb.ins().ireduce(t2, a);
                    self.fb.ins().sextend(t, x)
                };
                match op {
                    Un::Clz => self.fb.ins().clz(a),
                    Un::SExt8 => low(types::I8),
                    Un::SExt16 => low(types::I16),
                    _ => unreachable!(),
                }
            }
            Op::Cast(op @ (Cast::FToF | Cast::FToS), a) => {
                let (to, a) = (result.unwrap(), self.f(a));
                match op {
                    Cast::FToS => self.fb.ins().fcvt_to_sint_sat(ty(to), a),
                    _ if to == Type::I32 => self.fb.ins().fdemote(types::F32, a),
                    _ => self.fb.ins().fpromote(types::F64, a),
                }
            }
            Op::Cast(op, a) => {
                let (from, to, a) = (self.ty(a), ty(result.unwrap()), self.v(a));
                match op {
                    Cast::ZExt => self.fb.ins().uextend(to, a),
                    Cast::SExt if from == Type::I1 => {
                        let x = self.fb.ins().uextend(to, a);
                        self.fb.ins().ineg(x)
                    }
                    Cast::SExt => self.fb.ins().sextend(to, a),
                    Cast::SToF => self.fb.ins().fcvt_from_sint(float(result.unwrap()), a),
                    Cast::FToF | Cast::FToS => unreachable!(),
                    Cast::FWiden => self.widen(a),
                    Cast::FCut => self.cut(a),
                    Cast::Trunc => {
                        let x = self.fb.ins().ireduce(to, a);
                        if to == types::I8 { self.fb.ins().band_imm_s(x, 1) } else { x }
                    }
                }
            }
            Op::Cmp(op @ (Cmp::FEq | Cmp::FLt | Cmp::FLe | Cmp::FUn), a, b) => {
                let cc = match op {
                    Cmp::FEq => FloatCC::Equal,
                    Cmp::FLt => FloatCC::LessThan,
                    Cmp::FLe => FloatCC::LessThanOrEqual,
                    _ => FloatCC::Unordered,
                };
                let (a, b) = (self.f(a), self.f(b));
                self.fb.ins().fcmp(cc, a, b)
            }
            Op::Cmp(op, a, b) => {
                let cc = match op {
                    Cmp::Eq => IntCC::Equal,
                    Cmp::Ne => IntCC::NotEqual,
                    Cmp::SLt => IntCC::SignedLessThan,
                    Cmp::SLe => IntCC::SignedLessThanOrEqual,
                    Cmp::ULt => IntCC::UnsignedLessThan,
                    Cmp::ULe => IntCC::UnsignedLessThanOrEqual,
                    _ => unreachable!(),
                };
                let (a, b) = (self.v(a), self.v(b));
                self.fb.ins().icmp(cc, a, b)
            }
            Op::Select(c, a, b) => {
                let (c, a, b) = (self.v(c), self.v(a), self.v(b));
                self.fb.ins().select(c, a, b)
            }
            Op::Get(r) => {
                let d = &self.g.regs[r.0 as usize];
                self.fb.ins().load(ty(d.ty), TRUSTED, self.state, d.offset as i32)
            }
            Op::Load { acc, base, offset, known, exit } => self.load(acc, (base, offset, known), exit, result.unwrap()),
            Op::Store { acc, base, offset, value, known, exit } => {
                self.store(acc, (base, offset, known), value, exit);
                return None;
            }
            Op::Cas { acc, base, old, new, exit } => self.cas(acc, base, [old, new], exit, result.unwrap()),
            Op::Check { .. } => {
                self.check(op);
                return None;
            }
            Op::Guard { cond, exit } => {
                let c = self.v(cond);
                let (go, _) = self.unless(c);
                self.leave(exit);
                self.fb.switch_to_block(go);
                return None;
            }
            Op::Tick(n) => {
                self.tick(n);
                return None;
            }
            Op::Fence => {
                self.fb.ins().fence();
                return None;
            }
            Op::VBin(..)
            | Op::VUn(..)
            | Op::VShift(..)
            | Op::VFma { .. }
            | Op::Vector(_)
            | Op::Splat(..)
            | Op::Extract(..)
            | Op::Insert(..)
            | Op::Shuffle(..)
            | Op::Lookup(..) => unimplemented!("vectors"),
            Op::Poll { exit } | Op::CheckCycles { exit, .. } => {
                let c = self.fb.use_var(self.count);
                let ahead = if let Op::CheckCycles { cycles, .. } = op { cycles } else { 0 };
                let c = match ahead {
                    0 => c,
                    n => self.fb.ins().iadd_imm_s(c, i64::from(n)),
                };
                let deadline = self.fb.ins().load(types::I64, TRUSTED, self.state, self.layout.deadline);
                let mut ok = self.fb.ins().icmp(IntCC::UnsignedLessThanOrEqual, c, deadline);
                if let Some(stop) = self.layout.stop {
                    // Another thread writes it.
                    let stop = self.fb.ins().load(types::I8, MemFlagsData::new(), self.state, stop);
                    let on = self.fb.ins().icmp_imm_u(IntCC::Equal, stop, 0);
                    ok = self.fb.ins().band(ok, on);
                }
                let (go, _) = self.unless(ok);
                self.leave(exit);
                self.fb.switch_to_block(go);
                return None;
            }
            Op::Sync { exit } => {
                self.registers(exit);
                return None;
            }
            Op::Call { helper, args, n, .. } | Op::Compute { helper, args, n } => {
                let mut list = if let Some(exit) = op.exit() {
                    self.sync(exit);
                    vec![self.state, self.exit(exit)]
                } else {
                    vec![self.imm64(0); 2]
                };
                for &a in &self.f.args[args as usize..][..n as usize] {
                    list.push(self.wide(a));
                }
                assert!(list.len() <= 6, "a helper takes at most four arguments");
                while list.len() < 6 {
                    list.push(self.imm64(0));
                }
                let helper = self.handlers.helpers[helper.0 as usize] as usize;
                let r = if op.exit().is_some() {
                    self.call(2, helper, &list)[0]
                } else {
                    let target = self.imm64(helper as u64);
                    let call = self.fb.ins().call_indirect(self.sigs[2], target, &list);
                    self.fb.inst_results(call)[0]
                };
                match result? {
                    Type::I64 => r,
                    t => self.fb.ins().ireduce(ty(t), r),
                }
            }
        })
    }

    fn load(&mut self, acc: Access, target: (Value, i32, Known), exit: Snap, to: Type) -> clif::Value {
        let align = self.g.spaces[acc.space.0 as usize].align(acc.bytes);
        let (addr, plain, at) = self.address(acc, align, target);
        let done = self.fb.create_block();
        let result = self.fb.append_block_param(done, ty(to));
        if let Some(plain) = plain {
            let (go, _) = self.unless(plain);
            self.sync(exit);
            let r = self.slow_load(exit, addr);
            let raw = if acc.bytes == 8 { r[0] } else { self.fb.ins().ireduce(sized(acc.bytes), r[0]) };
            let v = self.extend(acc, raw, to);
            self.leave_if(r[1], exit, done, &[v.into()]);
            self.fb.switch_to_block(go);
        }
        let (host, swap) = self.host(acc, at);
        let flags = self.flags(acc);
        let raw = self.fb.ins().load(sized(acc.bytes), flags, host, 0);
        let raw = if self.halves(acc) { self.fb.ins().rotl_imm_u(raw, 32) } else { raw };
        let raw = if swap { self.fb.ins().bswap(raw) } else { raw };
        let v = self.extend(acc, raw, to);
        self.fb.ins().jump(done, &[v.into()]);
        self.fb.switch_to_block(done);
        result
    }

    /// Calls the handler for loads: its value, and whether to leave.
    fn slow_load(&mut self, exit: Snap, addr: clif::Value) -> [clif::Value; 2] {
        let mut args = vec![self.state, self.exit(exit), addr];
        let handler = self.handlers.load as usize;
        if cfg!(windows) {
            let slot = clif::StackSlotData::new(clif::StackSlotKind::ExplicitSlot, size_of::<Loaded>() as u32, 3);
            let slot = self.fb.create_sized_stack_slot(slot);
            let place = self.fb.ins().stack_addr(types::I64, slot, 0);
            args.insert(0, place);
            self.call(0, handler, &args);
            [0, 8].map(|at| self.fb.ins().load(types::I64, TRUSTED, place, at))
        } else {
            let r = self.call(0, handler, &args);
            [r[0], r[1]]
        }
    }

    fn extend(&mut self, acc: Access, raw: clif::Value, to: Type) -> clif::Value {
        match (u32::from(acc.bytes) * 8 == to.bits(), acc.signed) {
            (true, _) => raw,
            (_, true) => self.fb.ins().sextend(ty(to), raw),
            (_, false) => self.fb.ins().uextend(ty(to), raw),
        }
    }

    fn store(&mut self, acc: Access, target: (Value, i32, Known), value: Value, exit: Snap) {
        let space = &self.g.spaces[acc.space.0 as usize];
        let (addr, plain, at) = self.address(acc, space.align(acc.bytes), target);
        let tables = target.2 != Known::Fast;
        let last = if space.unaligned { acc.bytes - 1 } else { 0 };
        let ok = if tables { self.writable(acc, plain, at, last) } else { plain };
        let raw = self.v(value);
        let raw = if self.ty(value).bits() == u32::from(acc.bytes) * 8 {
            raw
        } else {
            self.fb.ins().ireduce(sized(acc.bytes), raw)
        };
        let done = self.fb.create_block();
        if let Some(ok) = ok {
            let (go, _) = self.unless(ok);
            self.sync(exit);
            let wide = if acc.bytes == 8 { raw } else { self.fb.ins().uextend(types::I64, raw) };
            let args = [self.state, self.exit(exit), addr, wide];
            let leave = self.call(1, self.handlers.store as usize, &args)[0];
            self.leave_if(leave, exit, done, &[]);
            self.fb.switch_to_block(go);
        }
        let (host, swap) = self.host(acc, at);
        let raw = if swap { self.fb.ins().bswap(raw) } else { raw };
        let raw = if self.halves(acc) { self.fb.ins().rotl_imm_u(raw, 32) } else { raw };
        let flags = self.flags(acc);
        self.fb.ins().store(flags, raw, host, 0);
        if tables {
            self.mark(acc, at, last);
        }
        self.fb.ins().jump(done, &[]);
        self.fb.switch_to_block(done);
    }

    /// The entries in a table for the first byte of an access and, if that is another one, the last.
    fn entries(&mut self, acc: Access, t: ByteMap, at: clif::Value, last: u8) -> Vec<clif::Value> {
        let root = self.root(t, acc.space.0 as usize);
        let mut entry = |byte: u8| {
            let i = self.fb.ins().iadd_imm_s(at, i64::from(byte));
            let i = self.fb.ins().ushr_imm_u(i, i64::from(t.shift));
            self.fb.ins().iadd(root, i)
        };
        [Some(0), Some(last).filter(|&l| l != 0)].into_iter().flatten().map(&mut entry).collect()
    }

    /// Whether the access is in plain memory and may write there.
    fn writable(&mut self, acc: Access, plain: Option<clif::Value>, at: clif::Value, last: u8) -> Option<clif::Value> {
        let protect = self.g.spaces[acc.space.0 as usize].protect.map(|p| {
            let entries = self.entries(acc, p, at, last);
            let found: Vec<_> =
                entries.into_iter().map(|e| self.fb.ins().load(types::I8, TRUSTED, e, p.offset)).collect();
            let any = found.into_iter().reduce(|a, b| self.fb.ins().bor(a, b)).unwrap();
            self.fb.ins().icmp_imm_u(IntCC::Equal, any, 0)
        });
        match (plain, protect) {
            (Some(a), Some(b)) => Some(self.fb.ins().band(a, b)),
            (a, b) => a.or(b),
        }
    }

    /// Marks what it writes dirty.
    fn mark(&mut self, acc: Access, at: clif::Value, last: u8) {
        if let Some(d) = self.g.spaces[acc.space.0 as usize].dirty {
            let one = self.fb.ins().iconst(types::I8, 1);
            let last = if u16::from(last) <= d.beyond { 0 } else { last };
            for e in self.entries(acc, d, at, last) {
                self.fb.ins().store(TRUSTED, one, e, d.offset);
            }
        }
    }

    fn cas(&mut self, acc: Access, base: Value, values: [Value; 2], exit: Snap, to: Type) -> clif::Value {
        let (_, plain, at) = self.address(acc, acc.bytes, (base, 0, Known::Nothing));
        if let Some(ok) = self.writable(acc, plain, at, 0) {
            let (go, _) = self.unless(ok);
            self.leave(exit);
            self.fb.switch_to_block(go);
        }
        let (host, swap) = self.host(acc, at);
        let halves = self.halves(acc);
        // The same there and back.
        let order = |l: &mut Self, x| {
            let x = if swap { l.fb.ins().bswap(x) } else { x };
            if halves { l.fb.ins().rotl_imm_u(x, 32) } else { x }
        };
        let [old, new] = values.map(|v| {
            let x = self.v(v);
            let narrow = to.bits() > u32::from(acc.bytes) * 8;
            let x = if narrow { self.fb.ins().ireduce(sized(acc.bytes), x) } else { x };
            order(self, x)
        });
        let found = self.fb.ins().atomic_cas(MemFlagsData::trusted(), host, old, new);
        self.mark(acc, at, 0);
        let found = order(self, found);
        self.extend(Access { signed: false, ..acc }, found, to)
    }

    /// Single to double precision with every bit.
    fn widen(&mut self, x: clif::Value) -> clif::Value {
        let f = self.fb.ins().bitcast(types::F32, MemFlagsData::new(), x);
        let wide = self.fb.ins().fpromote(types::F64, f);
        let wide = self.fb.ins().bitcast(types::I64, MemFlagsData::new(), wide);
        // A NaN's bits only move.
        let nan = self.fb.ins().fcmp(FloatCC::Unordered, f, f);
        let signed = self.fb.ins().sextend(types::I64, x);
        let high = self.fb.ins().band_imm_s(signed, i64::MIN);
        let low = self.fb.ins().ishl_imm_u(signed, 29);
        let low = self.fb.ins().band_imm_u(low, 0x000f_ffff_e000_0000);
        let exact = self.fb.ins().bor(high, low);
        let exponent = self.imm64(0x7ff << 52);
        let exact = self.fb.ins().bor(exact, exponent);
        self.fb.ins().select(nan, exact, wide)
    }

    /// The way back.
    fn cut(&mut self, x: clif::Value) -> clif::Value {
        let exponent = self.fb.ins().ushr_imm_u(x, 52);
        let exponent = self.fb.ins().band_imm_u(exponent, 0x7ff);
        let least = self.fb.ins().iadd_imm_s(exponent, -874);
        let small = self.fb.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, least, 22);
        let (up, down) = (self.fb.ins().ushr_imm_u(x, 32), self.fb.ins().ushr_imm_u(x, 29));
        let top = self.fb.ins().band_imm_u(up, 0xc000_0000);
        let rest = self.fb.ins().band_imm_u(down, 0x3fff_ffff);
        let plain = self.fb.ins().bor(top, rest);
        let sign = self.fb.ins().band_imm_u(up, 0x8000_0000);
        let whole = self.fb.ins().band_imm_u(down, 0x7f_ffff);
        let whole = self.fb.ins().bor_imm_u(whole, 0x80_0000);
        let n = self.imm64(897);
        let n = self.fb.ins().isub(n, exponent);
        let whole = self.fb.ins().ushr(whole, n);
        let tiny = self.fb.ins().bor(sign, whole);
        let r = self.fb.ins().select(small, tiny, plain);
        self.fb.ins().ireduce(types::I32, r)
    }

    /// One check for several accesses.
    fn check(&mut self, op: Op) {
        let Op::Check { space, base, lo, hi, align, ask, exit } = op else { unreachable!() };
        let s = &self.g.spaces[space.0 as usize];
        let base = self.v(base);
        // How far something is into plain memory.
        let at = |l: &mut Self, offset: i32| {
            let start = l.iconst(s.addr, s.check_value.wrapping_sub(offset as u64));
            l.fb.ins().isub(base, start)
        };
        let fail_unless = |l: &mut Self, ok| {
            let (go, _) = l.unless(ok);
            l.leave(exit);
            l.fb.switch_to_block(go);
        };
        if ask != Ask::Tables {
            let start = at(self, lo);
            let last = self.iconst(s.addr, s.piece().unwrap() - (i64::from(hi) - i64::from(lo)) as u64);
            let inside = self.fb.ins().icmp(IntCC::UnsignedLessThanOrEqual, start, last);
            let low = self.iconst(s.addr, u64::from(align) - 1);
            let low = self.fb.ins().band(start, low);
            let aligned = self.fb.ins().icmp_imm_u(IntCC::Equal, low, 0);
            let ok = self.fb.ins().band(inside, aligned);
            return fail_unless(self, ok);
        }
        let entries = |l: &mut Self, t: ByteMap| {
            let root = l.root(t, space.0 as usize);
            let points = t.points(lo, hi, align).map(|offset| {
                let mut start = at(l, offset);
                if s.open() {
                    let mask = l.iconst(s.addr, s.offset_mask);
                    start = l.fb.ins().band(start, mask);
                }
                let start = if s.addr == Type::I64 { start } else { l.fb.ins().uextend(types::I64, start) };
                let i = l.fb.ins().ushr_imm_u(start, i64::from(t.shift));
                let i = l.fb.ins().iadd_imm_s(i, ((s.check_value & s.offset_mask) >> t.shift) as i64);
                l.fb.ins().iadd(root, i)
            });
            points.collect::<Vec<_>>()
        };
        if let Some(t) = s.protect {
            for e in entries(self, t) {
                let p = self.fb.ins().load(types::I8, TRUSTED, e, t.offset);
                let ok = self.fb.ins().icmp_imm_u(IntCC::Equal, p, 0);
                fail_unless(self, ok);
            }
        }
        if let Some(t) = s.dirty {
            for e in entries(self, t) {
                let one = self.fb.ins().iconst(types::I8, 1);
                self.fb.ins().store(TRUSTED, one, e, t.offset);
            }
        }
    }

    /// Cranelift leaves open which NaN comes out, so this chooses it.
    fn fma(&mut self, sub: bool, from: [Value; 3], t: Type) -> clif::Value {
        if self.ty(from[0]) != t {
            // Rare enough in tests to leave it to the evaluator.
            extern "C" fn single(sub: u64, a: u64, b: u64, c: u64, _: u64, _: u64) -> u64 {
                dragoon_ir::sem::fma(dragoon_ir::guest::NanRule::First, sub != 0, (Type::I64, Type::I32), a, b, c)
            }
            let [a, b, c] = from.map(|x| self.v(x));
            let zero = self.imm64(0);
            let list = [self.imm64(sub.into()), a, b, c, zero, zero];
            let target = self.imm64(single as *const () as u64);
            let call = self.fb.ins().call_indirect(self.sigs[2], target, &list);
            let r = self.fb.inst_results(call)[0];
            return self.fb.ins().ireduce(types::I32, r);
        }
        let [a, b, c] = from.map(|x| self.f(x));
        let term = if sub { self.fb.ins().fneg(c) } else { c };
        let r = self.fb.ins().fma(a, b, term);
        let bits = |l: &mut Self, x| l.fb.ins().bitcast(ty(t), MemFlagsData::new(), x);
        let (default, quiet) = if t == Type::I32 { (0xffc0_0000, 1 << 22) } else { (0xfff8 << 48, 1u64 << 51) };
        let mut nan = self.iconst(t, default);
        for x in [c, b, a] {
            let is = self.fb.ins().fcmp(FloatCC::Unordered, x, x);
            let x = bits(self, x);
            let quiet = self.iconst(t, quiet);
            let x = self.fb.ins().bor(x, quiet);
            nan = self.fb.ins().select(is, x, nan);
        }
        let is = self.fb.ins().fcmp(FloatCC::Unordered, r, r);
        let r = bits(self, r);
        self.fb.ins().select(is, nan, r)
    }

    /// On AArch64, hardware FP ops follow `NanRule::Signaling` and generate `+qNaN`; match `NanRule::First` (`-qNaN`
    /// default and first NaN operand, passed in `rev_from` from last to first).
    fn nan_first(&mut self, t: Type, r: clif::Value, rev_from: &[clif::Value]) -> clif::Value {
        if !cfg!(target_arch = "aarch64") || self.g.nan != dragoon_ir::guest::NanRule::First {
            return r;
        }
        let bits = |l: &mut Self, x| l.fb.ins().bitcast(ty(t), MemFlagsData::new(), x);
        let (default, quiet) = if t == Type::I32 { (0xffc0_0000, 1 << 22) } else { (0xfff8 << 48, 1u64 << 51) };
        let mut nan = self.iconst(t, default);
        for &x in rev_from {
            let is = self.fb.ins().fcmp(FloatCC::Unordered, x, x);
            let x = bits(self, x);
            let quiet = self.iconst(t, quiet);
            let x = self.fb.ins().bor(x, quiet);
            nan = self.fb.ins().select(is, x, nan);
        }
        let is = self.fb.ins().fcmp(FloatCC::Unordered, r, r);
        let r = bits(self, r);
        self.fb.ins().select(is, nan, r)
    }

    fn bin(&mut self, op: Bin, t: Type, a: clif::Value, b: clif::Value) -> clif::Value {
        // A divisor that cannot trap, and whether the real one was zero.
        let divisor = |l: &mut Self, signed: bool| {
            let zero = l.fb.ins().icmp_imm_u(IntCC::Equal, b, 0);
            let mut bad = zero;
            if signed {
                let min = l.iconst(t, 1 << (t.bits() - 1));
                let min = l.fb.ins().icmp(IntCC::Equal, a, min);
                let minus = l.fb.ins().icmp_imm_s(IntCC::Equal, b, -1);
                let over = l.fb.ins().band(min, minus);
                bad = l.fb.ins().bor(zero, over);
            }
            let one = l.iconst(t, 1);
            (l.fb.ins().select(bad, one, b), zero)
        };
        match op {
            Bin::Add => self.fb.ins().iadd(a, b),
            Bin::Sub => self.fb.ins().isub(a, b),
            Bin::Mul => self.fb.ins().imul(a, b),
            Bin::MulHiS => self.fb.ins().smulhi(a, b),
            Bin::MulHiU => self.fb.ins().umulhi(a, b),
            Bin::And => self.fb.ins().band(a, b),
            Bin::Or => self.fb.ins().bor(a, b),
            Bin::Xor => self.fb.ins().bxor(a, b),
            Bin::Shl => self.fb.ins().ishl(a, b),
            Bin::ShrS => self.fb.ins().sshr(a, b),
            Bin::ShrU => self.fb.ins().ushr(a, b),
            Bin::Rotr => self.fb.ins().rotr(a, b),
            Bin::FAdd | Bin::FSub | Bin::FMul | Bin::FDiv => unreachable!(),
            Bin::DivS | Bin::DivU | Bin::RemS | Bin::RemU => {
                let (d, zero) = divisor(self, matches!(op, Bin::DivS | Bin::RemS));
                let x = match op {
                    Bin::DivS => self.fb.ins().sdiv(a, d),
                    Bin::DivU => self.fb.ins().udiv(a, d),
                    Bin::RemS => self.fb.ins().srem(a, d),
                    _ => self.fb.ins().urem(a, d),
                };
                let otherwise = if matches!(op, Bin::DivS | Bin::DivU) { self.iconst(t, 0) } else { a };
                self.fb.ins().select(zero, otherwise, x)
            }
        }
    }
}
