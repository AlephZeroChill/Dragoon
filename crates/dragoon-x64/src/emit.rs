//! Machine instructions with allocated registers to bytes, and exits to tables.

use crate::asm::*;
use crate::exits::{COUNT, Cold, FRAME, FTEMP, Kind, Place, RAM, STATE, STATE_BIAS, TEMP};
use crate::lower::{Code, Cond, M, Plan, Stored, Test, bias, host_order, plan, simm};
use dragoon_ir::guest::Reg;
use dragoon_ir::ir::{Access, Function, Leave, Op, Pc, Snap, Type, Value};
use dragoon_runtime::Setup;
use regalloc2::{Allocation, AllocationKind, Block, Edit, Inst, InstOrEdit, Output, ProgPoint, RegClass};

/// What becomes of a region.
#[derive(Default)]
pub(crate) struct Emitted {
    pub asm: Asm,
    pub cold: Vec<Cold>,
    pub map: Vec<(u16, Place)>,
    pub constants: Vec<u64>,
    /// Where the pointer to the tables goes.
    pub pointer: usize,
    /// The jump to the stub.
    pub stub: usize,
    pub extra: i32,
}

struct Emit<'a> {
    s: &'a Setup,
    f: &'a Function,
    out: Emitted,
    /// Jumps to exits and to blocks that still need their distance.
    exits: Vec<(usize, u32)>,
    jumps: Vec<(usize, usize)>,
    blocks: Vec<usize>,
    /// Added to a guest address to make up for the first space's moved pointer.
    unbias: i32,
}

const UNKNOWN: usize = usize::MAX;

pub(crate) fn emit(s: &Setup, f: &Function, c: &Code, o: &Output) -> Emitted {
    // Spill slots beyond what every region has. The stack stays aligned to 16 bytes.
    let extra = (o.num_spillslots * 8).saturating_sub(FRAME as usize).next_multiple_of(16) as i32;
    let unbias = bias(s).map_or(0, |b| -b as i32);
    let out = Emitted { extra, ..Emitted::default() };
    let mut e = Emit { s, f, out, exits: vec![], jumps: vec![], blocks: vec![UNKNOWN; c.blocks.len()], unbias };
    if extra > 0 {
        e.asm().alu_imm(Alu::Sub, true, Rm::R(RSP), extra);
    }

    // Blocks that only connect two others, and turned out to have no moves, are left out.
    let mut target: Vec<usize> = (0..c.blocks.len()).collect();
    for (b, block) in c.blocks.iter().enumerate().filter(|(_, b)| b.edge && b.insts.1 - b.insts.0 == 1) {
        let at = ProgPoint::before(Inst::new(block.insts.0 as usize));
        let from = o.edits.partition_point(|e| e.0 < at);
        let moves = o.edits[from..].iter().take_while(|e| e.0.inst() == at.inst());
        if moves.into_iter().all(|(_, Edit::Move { from, to })| from == to) {
            target[b] = c.succs(b)[0].index();
        }
    }
    let kept: Vec<usize> = (0..c.blocks.len()).filter(|&b| target[b] == b).collect();
    for (i, &b) in kept.iter().enumerate() {
        e.blocks[b] = e.out.asm.here();
        let after = kept.get(i + 1).copied();
        for x in o.block_insts_and_edits(c, Block::new(b)) {
            match x {
                InstOrEdit::Edit(Edit::Move { from, to }) => e.shuffle(*from, *to),
                InstOrEdit::Inst(i) => match c.insts[i.index()] {
                    M::Jump => {
                        let to = target[c.succs(b)[0].index()];
                        if Some(to) != after {
                            e.jump(None, to);
                        }
                    }
                    M::Branch(cond) => {
                        let [t, u] = [0, 1].map(|i| target[c.succs(b)[i].index()]);
                        e.test(&cond, o.inst_allocs(i));
                        if Some(t) == after {
                            e.jump_unless(&cond, u);
                        } else {
                            e.jump_if(&cond, t);
                            if Some(u) != after {
                                e.jump(None, u);
                            }
                        }
                    }
                    m => e.inst(m, o.inst_allocs(i)),
                },
            }
        }
    }
    e.finish()
}

fn int(a: Allocation) -> u8 {
    a.as_reg().filter(|r| r.class() == RegClass::Int).unwrap().hw_enc() as u8
}

fn float(a: Allocation) -> u8 {
    a.as_reg().filter(|r| r.class() == RegClass::Float).unwrap().hw_enc() as u8
}

fn slot(a: Allocation) -> Mem {
    Mem { base: RSP, index: None, disp: a.as_stack().unwrap().index() as i32 * 8 }
}

fn place(a: Allocation) -> Place {
    match a.kind() {
        AllocationKind::Stack => Place::slot(a.as_stack().unwrap().index()),
        _ => match a.as_reg().unwrap() {
            r if r.class() == RegClass::Int => Place::int(r.hw_enc() as u8),
            r => Place::float(r.hw_enc() as u8),
        },
    }
}

/// Something in the state structure.
fn state(offset: i32) -> Mem {
    Mem { base: STATE, index: None, disp: offset - STATE_BIAS }
}

impl Emit<'_> {
    fn asm(&mut self) -> &mut Asm {
        &mut self.out.asm
    }

    /// A move the register allocator asked for. It does not know how much of the register matters.
    fn shuffle(&mut self, from: Allocation, to: Allocation) {
        let a = &mut self.out.asm;
        match (from.as_reg(), to.as_reg()) {
            _ if from == to => {}
            (Some(x), Some(_)) if x.class() == RegClass::Int => a.mov(true, int(to), int(from)),
            (Some(_), Some(_)) => a.fmov(float(to), float(from)),
            (Some(x), None) if x.class() == RegClass::Int => a.store(8, slot(to), int(from)),
            (Some(_), None) => a.fstore(true, slot(to), float(from)),
            (None, Some(x)) if x.class() == RegClass::Int => a.load(true, int(to), slot(from)),
            (None, Some(_)) => a.fload(true, float(to), slot(from)),
            (None, None) => unreachable!("the allocator makes no such move"),
        }
    }

    // Control flow.

    fn jump(&mut self, cc: Option<Cc>, to: usize) {
        if self.blocks[to] != UNKNOWN {
            let at = self.blocks[to];
            return self.asm().back(cc, at);
        }
        let at = match cc {
            Some(cc) => self.asm().jcc(cc),
            None => self.asm().jmp(),
        };
        self.jumps.push((at, to));
    }

    fn jump_if(&mut self, c: &Cond, to: usize) {
        if c.ordered {
            let over = self.asm().skip(Some(Cc::P));
            // A jump back may be short, so both sizes must fit.
            self.jump(Some(c.cc), to);
            self.asm().land(over);
        } else {
            self.jump(Some(c.cc), to);
        }
    }

    fn jump_unless(&mut self, c: &Cond, to: usize) {
        self.jump(Some(c.cc.not()), to);
        if c.ordered {
            self.jump(Some(Cc::P), to);
        }
    }

    /// Jumps to the exit made next.
    fn cold(&mut self, cc: Option<Cc>) {
        let at = match cc {
            Some(cc) => self.asm().jcc(cc),
            None => self.asm().jmp(),
        };
        let exit = self.out.cold.len() as u32;
        self.exits.push((at, exit));
    }

    /// Sets the flags. The operands come first in `regs`.
    fn test(&mut self, c: &Cond, regs: &[Allocation]) {
        let a = &mut self.out.asm;
        match c.test {
            Test::Regs(wide) => a.alu(Alu::Cmp, wide, int(regs[0]), int(regs[1])),
            Test::Imm(wide, 0) => a.test(wide, int(regs[0]), int(regs[0])),
            Test::Imm(wide, x) => a.alu_imm(Alu::Cmp, wide, Rm::R(int(regs[0])), x),
            Test::Float(double) => a.ucomis(double, float(regs[0]), float(regs[1])),
        }
    }

    // Exits.

    fn constant(&self, v: Value) -> Option<u64> {
        match self.f.inst(v).op {
            Op::Const(x) => Some(x),
            Op::Assumed(i) => Some(self.f.assumptions[i as usize].value),
            _ => None,
        }
    }

    fn fixed(&mut self, x: u64) -> Place {
        // Neighbors often share theirs.
        let list = &mut self.out.constants;
        let recent = list.len().saturating_sub(8);
        let i = list[recent..].iter().position(|&y| y == x).map_or(list.len(), |i| recent + i);
        if i == list.len() {
            list.push(x);
        }
        Place::constant(i)
    }

    /// Adds an exit to the tables. `regs` starts with the exit's operands, in the order `lower` made them.
    fn exit(&mut self, s: Snap, kind: Kind, regs: &[Allocation]) {
        let (snap, map) = self.f.snap(s);
        let mut regs = regs.iter().copied();
        let mut pc = |e: &mut Self, pc| match pc {
            None => Place::NONE,
            Some(Pc::Value(_)) => place(regs.next().unwrap()),
            Some(Pc::Const(x)) => e.fixed(x),
        };
        let (pc, next) = (pc(self, Some(snap.pc)), pc(self, snap.next));
        let from = self.out.map.len();
        for &(Reg(r), v) in map {
            let p = match self.constant(v) {
                Some(x) => self.fixed(x),
                None => place(regs.next().unwrap()),
            };
            self.out.map.push((r, p));
        }
        let resume = self.out.asm.here() as u32;
        let (map, n) = (from as u32, map.len() as u16);
        self.out.cold.push(Cold { kind, map, n, pc, next, cycles: snap.cycles, resume });
    }

    /// Writes an exit's registers to the state. Changes only the vector temporary.
    fn write(&mut self, s: Snap, regs: &[Allocation]) {
        let (snap, map) = self.f.snap(s);
        let pcs = [Some(snap.pc), snap.next].iter().filter(|pc| matches!(pc, Some(Pc::Value(_)))).count();
        let mut regs = regs[pcs..].iter();
        for &(Reg(r), v) in map {
            let d = &self.s.guest.regs[r as usize];
            let (bytes, to) = (if d.ty == Type::I64 { 8 } else { 4 }, state(d.offset as i32));
            if let Some(x) = self.constant(v) {
                self.write_constant(bytes, to, x);
                continue;
            }
            let from = *regs.next().unwrap();
            let a = &mut self.out.asm;
            match from.as_reg() {
                Some(r) if r.class() == RegClass::Int => a.store(bytes, to, int(from)),
                Some(_) => a.fstore(bytes == 8, to, float(from)),
                None => {
                    a.fload(bytes == 8, FTEMP, slot(from));
                    a.fstore(bytes == 8, to, FTEMP);
                }
            }
        }
    }

    fn write_constant(&mut self, bytes: u8, to: Mem, x: u64) {
        let a = &mut self.out.asm;
        match (bytes, simm(x)) {
            (8, None) => {
                a.store_imm(4, to, x as i32);
                a.store_imm(4, Mem { disp: to.disp + 4, ..to }, (x >> 32) as i32);
            }
            _ => a.store_imm(bytes, to, x as i32),
        }
    }

    /// The end of a region: straight to the next one if the emulator's table has it.
    fn leave(&mut self, how: Leave, s: Snap, regs: &[Allocation]) {
        let (snap, _) = self.f.snap(s);
        let kind = match how {
            Leave::Jump => Kind::Jump,
            Leave::Call(to) => Kind::Call(self.fixed(to)),
            Leave::Return => Kind::Return,
            Leave::Stop(why) => Kind::Stop(why),
        };
        let (Some(links), None, false) = (self.s.layout.links, snap.next, matches!(how, Leave::Stop(_))) else {
            self.cold(None);
            return self.exit(s, kind, regs);
        };
        let table = state(links.table);
        let entry = match snap.pc {
            Pc::Const(pc) => {
                let at = Mem { base: TEMP, index: None, disp: links.index(pc) as i32 * 16 };
                self.asm().load(true, TEMP, table);
                if let Some(x) = simm(pc) {
                    self.asm().alu_imm(Alu::Cmp, true, Rm::M(at), x);
                } else {
                    self.asm().alu_imm(Alu::Cmp, false, Rm::M(at), pc as i32);
                    self.cold(Some(Cc::NE));
                    self.asm().alu_imm(Alu::Cmp, false, Rm::M(Mem { disp: at.disp + 4, ..at }), (pc >> 32) as i32);
                }
                at
            }
            Pc::Value(_) => {
                let pc = int(regs[0]);
                // An entry has 16 bytes.
                let a = self.asm();
                a.mov(true, TEMP, pc);
                match 4 - i32::from(links.shift) {
                    0 => {}
                    n @ 1.. => a.shift_imm(Shift::Shl, true, TEMP, n as u8),
                    n => a.shift_imm(Shift::Shr, true, TEMP, -n as u8),
                }
                a.alu_imm(Alu::And, false, Rm::R(TEMP), ((1 << links.bits) - 1) << 4);
                a.alu_rm(Alu::Add, true, TEMP, Rm::M(table));
                let at = Mem { base: TEMP, index: None, disp: 0 };
                a.alu_rm(Alu::Cmp, true, pc, Rm::M(at));
                at
            }
        };
        self.cold(Some(Cc::NE));
        self.exit(s, kind, regs);
        self.write(s, regs);
        let extra = self.out.extra;
        self.tick(snap.cycles);
        if extra > 0 {
            self.asm().alu_imm(Alu::Add, true, Rm::R(RSP), extra);
        }
        self.asm().jmp_rm(Rm::M(Mem { disp: entry.disp + 8, ..entry }));
    }

    fn tick(&mut self, n: u32) {
        if n != 0 {
            self.asm().alu_imm(Alu::Add, true, Rm::R(COUNT), n.try_into().unwrap());
        }
    }

    // Guest memory.

    /// Computes with a constant of any size. `temp` is only there if the plan asked for it.
    fn big(&mut self, op: Option<Alu>, wide: bool, x: u64, temp: Option<u8>) {
        let a = &mut self.out.asm;
        let short = if wide { simm(x) } else { Some(x as i32) };
        match (op, short) {
            (Some(op), Some(x)) => a.alu_imm(op, wide, Rm::R(TEMP), x),
            (None, Some(x)) => a.test_imm(wide, TEMP, x),
            (op, None) => {
                a.imm(temp.unwrap(), x);
                match op {
                    Some(op) => a.alu(op, true, TEMP, temp.unwrap()),
                    None => a.test(true, TEMP, temp.unwrap()),
                }
            }
        }
    }

    /// Checks the address and jumps to the exit if it is not plain memory. Leaves in the temporary the address minus the
    /// value its upper bits must have, which for plain memory is the byte's offset.
    fn check(&mut self, p: &Plan, base: u8, offset: i32, temp: Option<u8>) {
        // The bits that must be zero are the same after a subtraction as after an exclusive or, because `value` has no
        // others.
        let whole = i64::from(offset) - p.value as i64;
        let once = if p.wide { i32::try_from(whole).ok() } else { Some(whole as i32) };
        let a = &mut self.out.asm;
        let start = |disp| Mem { base, index: None, disp };
        match once {
            Some(0) => a.mov(p.wide, TEMP, base),
            Some(disp) => a.lea(p.wide, TEMP, start(disp)),
            None => {
                if offset == 0 {
                    a.mov(true, TEMP, base);
                } else {
                    a.lea(true, TEMP, start(offset));
                }
                self.big(Some(Alu::Sub), true, p.value, temp);
            }
        }
        if p.mask != 0 {
            self.big(None, p.wide, p.mask, temp);
            self.cold(Some(Cc::NE));
        }
    }

    /// Where the access goes in host memory. Changes the temporary.
    fn host(&mut self, acc: Access, p: &Plan, base: u8, offset: i32, pointer: u8) -> Mem {
        if p.direct {
            return Mem { base: RAM, index: Some(base), disp: offset };
        }
        if p.flip != 0 {
            self.asm().alu_imm(Alu::Xor, false, Rm::R(TEMP), p.flip.into());
        }
        let disp = p.plus + if acc.space.0 == 0 { self.unbias } else { 0 };
        Mem { base: pointer, index: Some(TEMP), disp }
    }

    fn cut(&mut self, p: &Plan, temp: Option<u8>) {
        if let Some(mask) = p.cut {
            if mask >> 32 == 0 {
                self.asm().alu_imm(Alu::And, false, Rm::R(TEMP), mask as i32);
            } else {
                self.big(Some(Alu::And), true, mask, temp);
            }
        }
    }

    fn load(&mut self, m: M, regs: &[Allocation]) {
        let M::Load { acc, offset, to, float: vector, exit } = m else { unreachable!() };
        let p = plan(self.s, acc, false, false, vector);
        let (d, base) = (regs[0], int(regs[1]));
        let mut rest = &regs[2..];
        let mut take = |n: usize| {
            let (now, later) = rest.split_at(n);
            rest = later;
            now.first().map(|&r| int(r))
        };
        let pointer = take(usize::from(acc.space.0 != 0)).unwrap_or(RAM);
        let temp = take(p.temps);
        self.check(&p, base, offset, temp);
        self.cut(&p, temp);
        let from = self.host(acc, &p, base, offset, pointer);
        let a = &mut self.out.asm;
        let wide = to == Type::I64;
        if vector {
            a.fload(acc.bytes == 8, float(d), from);
            if p.halves {
                a.fswap(float(d), Rm::R(float(d)));
            }
        } else {
            let d = int(d);
            match (acc.bytes, p.swap) {
                (1, _) | (2, false) => a.load_extend(acc.bytes, acc.signed, wide, d, Rm::M(from)),
                (2, true) => {
                    a.movbe(2, false, d, from);
                    a.load_extend(2, acc.signed, wide, d, Rm::R(d));
                }
                (4, false) if acc.signed && wide => a.load_extend(4, true, true, d, Rm::M(from)),
                (4, false) => a.load(false, d, from),
                (4, true) => {
                    a.movbe(4, false, d, from);
                    if acc.signed && wide {
                        a.load_extend(4, true, true, d, Rm::R(d));
                    }
                }
                (_, false) if p.halves => a.rorx(true, d, Rm::M(from), 32),
                (_, false) => a.load(true, d, from),
                (_, true) => {
                    a.movbe(8, false, d, from);
                    if p.halves {
                        a.rorx(true, d, Rm::R(d), 32);
                    }
                }
            }
        }
        if p.mask != 0 {
            self.exit(exit, Kind::Load { acc, to, base: Place::int(base), offset, result: place(d) }, rest);
        }
    }

    fn store(&mut self, m: M, regs: &[Allocation]) {
        let M::Store { acc, offset, value, exit } = m else { unreachable!() };
        let constant = matches!(value, Stored::Const(_));
        let p = plan(self.s, acc, true, constant, matches!(value, Stored::Float));
        let base = int(regs[0]);
        let mut rest = &regs[1..];
        let mut take = |n: usize| {
            let (now, later) = rest.split_at(n);
            rest = later;
            now
        };
        let from = take(usize::from(!constant)).first().copied();
        let pointer = take(usize::from(acc.space.0 != 0)).first().map_or(RAM, |&r| int(r));
        let temps = take(p.temps);
        let temp = temps.first().map(|&r| int(r));
        let space = &self.s.guest.spaces[acc.space.0 as usize];
        let (protect, dirty) = (space.protect, space.dirty);

        self.check(&p, base, offset, temp);
        self.cut(&p, temp);
        // An index in the tables stays good if both use the same. It takes the offset's register if nothing else needs that.
        let mut index: Option<(u8, u8)> = None;
        let mut entry = |e: &mut Self, t: dragoon_ir::guest::ByteMap| {
            if index.is_none_or(|i| i.1 != t.shift) {
                let r = temp.unwrap_or(TEMP);
                if r != TEMP {
                    e.asm().mov(true, r, TEMP);
                }
                e.asm().shift_imm(Shift::Shr, true, r, t.shift);
                index = Some((r, t.shift));
            }
            let disp = t.offset as i32 - STATE_BIAS + (p.plus as u32 >> t.shift) as i32;
            Mem { base: STATE, index: Some(index.unwrap().0), disp }
        };
        if let Some(t) = protect {
            let at = entry(self, t);
            self.asm().cmp_byte(at, 0);
            self.cold(Some(Cc::NE));
        }
        let to = self.host(acc, &p, base, offset, pointer);
        let a = &mut self.out.asm;
        match (value, from) {
            (Stored::Const(x), _) => a.store_imm(acc.bytes, to, x),
            (Stored::Float, Some(r)) if p.halves => {
                a.fswap(FTEMP, Rm::R(float(r)));
                a.fstore(true, to, FTEMP);
            }
            (Stored::Float, Some(r)) => a.fstore(acc.bytes == 8, to, float(r)),
            (_, r) => {
                let mut r = int(r.unwrap());
                if p.halves {
                    let t = int(temps[1]);
                    a.rorx(true, t, Rm::R(r), 32);
                    r = t;
                }
                if p.swap { a.movbe(acc.bytes, true, r, to) } else { a.store(acc.bytes, to, r) }
            }
        }
        if let Some(t) = dirty {
            let at = entry(self, t);
            self.asm().store_imm(1, at, 1);
        }
        if p.mask != 0 || protect.is_some() {
            let value = match value {
                // The slow path wants the guest's value again.
                Stored::Const(x) => self.fixed(host_order(x as i64 as u64, acc.bytes, &p)),
                _ => place(from.unwrap()),
            };
            self.exit(exit, Kind::Store { acc, base: Place::int(base), offset, value }, rest);
        }
    }

    // Everything else.

    fn inst(&mut self, m: M, regs: &[Allocation]) {
        let a = &mut self.out.asm;
        let r = |i: usize| int(regs[i]);
        let x = |i: usize| float(regs[i]);
        match m {
            M::Const(c) => a.imm(r(0), c),
            M::FZero => a.fzero(x(0)),
            M::ZExt32 => a.mov(false, r(0), r(1)),
            M::SExt { bytes, wide } => a.load_extend(bytes, true, wide, r(0), Rm::R(r(1))),
            M::Alu(op, wide) => a.alu(op, wide, r(0), r(2)),
            M::AluImm(op, wide, c) => a.alu_imm(op, wide, Rm::R(r(0)), c),
            M::Add(wide) => match (r(0), r(1), r(2)) {
                (d, s, t) if d == s => a.alu(Alu::Add, wide, d, t),
                (d, s, t) if d == t => a.alu(Alu::Add, wide, d, s),
                (d, s, t) => a.lea(wide, d, Mem { base: s, index: Some(t), disp: 0 }),
            },
            M::AddImm(wide, 0) => a.mov(wide, r(0), r(1)),
            M::AddImm(wide, c) if r(0) == r(1) => a.alu_imm(Alu::Add, wide, Rm::R(r(0)), c),
            M::AddImm(wide, c) => a.lea(wide, r(0), Mem { base: r(1), index: None, disp: c }),
            M::Neg(wide) => a.neg(wide, r(0)),
            M::Mul(wide) => a.imul(wide, r(0), r(2)),
            M::MulImm(wide, c) => a.imul_imm(wide, r(0), r(1), c),
            M::MulHiU(wide) => a.mulx(wide, r(0), TEMP, r(2)),
            M::MulHiS(wide) => a.imul_high(wide, r(2)),
            M::Div { signed, rem, wide } => self.div(signed, rem, wide, r(2)),
            M::ShiftImm(op, wide, n) => a.shift_imm(op, wide, r(0), n),
            M::Shift(op, wide) => a.shift(op, wide, r(0), r(1), r(2)),
            M::Rotr(wide) => a.ror_cl(wide, r(0)),
            M::Clz(wide) => a.lzcnt(wide, r(0), r(1)),
            M::F(op, double) => a.fp(op, double, x(0), x(1), x(2)),
            M::FSqrt(double) => a.fp(Fp::Sqrt, double, x(0), x(1), x(1)),
            M::FRound(mode, double) => a.round(mode, double, x(0), x(1)),
            M::FConvert(double) => a.convert(double, x(0), x(1)),
            M::FromInt { wide, double } => {
                // The rest of the register comes from somewhere. Zero does not make this wait for an unrelated value.
                a.fzero(FTEMP);
                a.cvt_from_int(wide, double, x(0), FTEMP, r(1));
            }
            M::ToInt { wide, double } => self.truncate(wide, double, r(0), x(1)),
            M::ToVector(wide) => a.mov_to_vector(wide, x(0), r(1)),
            M::FromVector(wide) => a.mov_from_vector(wide, r(0), x(1)),
            M::Set(c) => {
                self.test(&c, &regs[1..]);
                let a = &mut self.out.asm;
                a.setcc(c.cc, r(0));
                if c.ordered {
                    a.setcc(Cc::NP, TEMP);
                    a.alu(Alu::And, false, r(0), TEMP);
                }
                a.load_extend(1, false, false, r(0), Rm::R(r(0)));
            }
            M::Select(c, wide) => {
                self.test(&c, &regs[3..]);
                let a = &mut self.out.asm;
                a.cmov(c.cc.not(), wide, r(0), r(2));
                if c.ordered {
                    a.cmov(Cc::P, wide, r(0), r(2));
                }
            }
            M::Get { reg, float: vector } => {
                let d = &self.s.guest.regs[reg.0 as usize];
                let (wide, from) = (d.ty == Type::I64, state(d.offset as i32));
                if vector { a.fload(wide, x(0), from) } else { a.load(wide, r(0), from) }
            }
            M::Base(i) => {
                let from = state(self.s.layout.bases[i as usize]);
                a.load(true, r(0), from);
            }
            M::Load { .. } => self.load(m, regs),
            M::Store { .. } => self.store(m, regs),
            M::Guard(c, exit) => {
                self.test(&c, regs);
                self.cold(Some(c.cc.not()));
                if c.ordered {
                    self.cold(Some(Cc::P));
                }
                self.exit(exit, Kind::Guard, &regs[c.regs()..]);
            }
            M::Tick(n) => self.tick(n),
            M::Poll(exit) => {
                let pending: i32 = self.f.snap(exit).0.cycles.try_into().unwrap();
                self.asm().alu_imm(Alu::Cmp, true, Rm::R(COUNT), -pending);
                self.cold(Some(Cc::G));
                self.exit(exit, Kind::Deadline, regs);
            }
            M::Sync(exit) => self.write(exit, regs),
            M::Call { helper, n, ret, exit } => {
                self.cold(None);
                let (d, regs) = regs.split_at(usize::from(ret.is_some()));
                let (args, regs) = regs.split_at(n as usize);
                let ret = ret.map(|t| (t, place(d[0])));
                self.exit(exit, Kind::Helper { helper, n, ret }, regs);
                self.out.map.extend(args.iter().map(|&a| (0, place(a))));
            }
            M::Leave(how, exit) => self.leave(how, exit, regs),
            M::Jump | M::Branch(_) => unreachable!("handled with the blocks"),
        }
    }

    /// Division never traps: x / 0 is 0 with remainder x, and the one quotient that does not fit wraps around.
    fn div(&mut self, signed: bool, rem: bool, wide: bool, by: u8) {
        let a = &mut self.out.asm;
        a.test(wide, by, by);
        let zero = a.skip(Some(Cc::E));
        let minus = signed.then(|| {
            a.alu_imm(Alu::Cmp, wide, Rm::R(by), -1);
            a.skip(Some(Cc::E))
        });
        if signed {
            a.cqo(wide);
        } else {
            a.imm(RDX, 0);
        }
        a.div(wide, signed, by);
        let done = [
            Some(a.skip(None)),
            minus.map(|from| {
                a.land(from);
                if rem {
                    a.imm(RDX, 0);
                } else {
                    a.neg(wide, RAX);
                }
                a.skip(None)
            }),
        ];
        a.land(zero);
        if rem {
            a.mov(wide, RDX, RAX);
        } else {
            a.imm(RAX, 0);
        }
        done.into_iter().flatten().for_each(|from| a.land(from));
    }

    /// Conversion towards zero. The instruction gives the most negative number for everything that does not fit.
    fn truncate(&mut self, wide: bool, double: bool, d: u8, x: u8) {
        let a = &mut self.out.asm;
        a.cvt_to_int(wide, double, d, x);
        // Only that number overflows here.
        a.alu_imm(Alu::Cmp, wide, Rm::R(d), 1);
        let fits = a.skip(Some(Cc::NO));
        a.ucomis(double, x, x);
        let nan = a.skip(Some(Cc::P));
        a.fzero(FTEMP);
        a.ucomis(double, FTEMP, x);
        let low = a.skip(Some(Cc::AE));
        a.imm(d, if wide { i64::MAX as u64 } else { i32::MAX as u64 });
        let high = a.skip(None);
        a.land(nan);
        a.imm(d, 0);
        [fits, low, high].into_iter().for_each(|from| a.land(from));
    }

    fn finish(mut self) -> Emitted {
        let a = &mut self.out.asm;
        let n = self.out.cold.len();
        // Every exit says which it is and goes to the end, in groups so that short jumps are enough.
        let (mut starts, mut group, mut ends) = (vec![], vec![], vec![]);
        for i in 0..n {
            starts.push(a.here());
            a.push_imm(i as i32);
            if i % 16 < 15 && i + 1 < n {
                group.push(a.skip(None));
            } else {
                group.drain(..).for_each(|from| a.land(from));
                if i + 1 < n {
                    ends.push(a.jmp());
                }
            }
        }
        let end = a.here();
        ends.into_iter().for_each(|at| a.patch(at, end));
        // Any number that takes all eight bytes.
        a.imm(TEMP, u64::MAX / 3);
        self.out.pointer = a.here() - 8;
        self.out.stub = a.jmp();
        for (at, exit) in self.exits {
            a.patch(at, starts[exit as usize]);
        }
        for (at, block) in self.jumps {
            a.patch(at, self.blocks[block]);
        }
        self.out
    }
}
