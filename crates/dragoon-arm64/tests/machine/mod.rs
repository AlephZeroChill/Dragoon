//! An emulator that is only a state, memory at the guest's addresses, and code. It runs code with the interpreter, with the
//! evaluator, and compiled.

#![allow(dead_code)]

use dragoon_arm64::*;
use dragoon_ir::eval::{self, Host, Machine as Evaluated, Slow};
use dragoon_ir::guest::*;
use dragoon_ir::hash::Map;
use dragoon_ir::ir::*;
use dragoon_ir::verify::verify;
use dragoon_ir::{Around, Function, Guest, Shape};
use dragoon_runtime::os::{Reserved, Rights};
use dragoon_runtime::{Backend, Entry, Exit, Handlers, Layout, Loaded, Region, Setup, Why};
use dragoon_x64::{Compiler, Tuning};
use std::cell::{Cell, RefCell};
use std::mem::offset_of;

#[repr(C, align(64))]
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct State {
    pub v: [u128; 32],
    pub x: [u64; 31],
    pub sp: u64,
    pub flags: [u8; 4],
    pub control: u32,
    pub status: u32,
    pub thread: u64,
    pub thread_read_only: u64,
    pub exclusive: u64,
    pub value: [u64; 2],
    pub pc: u64,
    pub next: u64,
    pub cycles: u64,
    pub deadline: u64,
}

pub const AT: Offsets = Offsets {
    x: offset_of!(State, x) as u32,
    sp: offset_of!(State, sp) as u32,
    v: offset_of!(State, v) as u32,
    flags: offset_of!(State, flags) as u32,
    control: offset_of!(State, control) as u32,
    status: offset_of!(State, status) as u32,
    thread: offset_of!(State, thread) as u32,
    thread_read_only: offset_of!(State, thread_read_only) as u32,
    exclusive: offset_of!(State, exclusive) as u32,
    value: offset_of!(State, value) as u32,
};

pub fn layout() -> Layout {
    Layout {
        cycles: offset_of!(State, cycles) as i32,
        deadline: offset_of!(State, deadline) as i32,
        pc: offset_of!(State, pc) as i32,
        next: offset_of!(State, next) as i32,
        bases: vec![],
        stop: None,
        links: None,
        patch: false,
        counts: true,
        calls: None,
    }
}

/// Memory at the emulator's own addresses, with or without marks for what is written.
pub fn flat(dirty: Option<ByteMap>) -> Space {
    Space {
        name: "ram".into(),
        addr: Type::I64,
        check_mask: 0,
        check_value: 0,
        offset_mask: u64::MAX,
        storage: Storage::Bytes,
        unaligned: true,
        margin: false,
        guarded: false,
        dirty,
        protect: None,
    }
}

/// Memory that is always at the same address, so that failures repeat. Each has a number of its own.
pub struct Ram(pub &'static mut [u8], #[allow(dead_code)] Reserved);

/// Bytes of memory.
pub const SIZE: usize = 1 << 16;

impl Ram {
    pub fn new(number: u64) -> Self {
        let space = Reserved::at(0x50_0000_0000 + ((number as usize) << 20), SIZE).expect("something is there");
        space.allow(0..SIZE, Rights::Write);
        Self(unsafe { std::slice::from_raw_parts_mut(space.start(), SIZE) }, space)
    }

    pub fn start(&self) -> u64 {
        self.0.as_ptr() as u64
    }
}

/// Marks for what is written to a [`Ram`]. They also have their fixed place, in the lower 2 GiB.
pub struct Marks {
    pub map: ByteMap,
    /// Only for the memory, and [`Marks::MORE`] entries on both sides.
    pub table: &'static mut [u8],
    _space: Reserved,
}

impl Marks {
    /// A check that several stores share may mark a little more than they write.
    const MORE: usize = 1;

    /// Different ones for different numbers, and none at all for some.
    pub fn new(number: u64, ram: &Ram) -> Option<Self> {
        let (shift, beyond) = [(8, 128), (8, 0), (9, 15), (12, 255), (10, 1023)][(number / 2 % 5) as usize];
        if number.is_multiple_of(2) {
            return None;
        }
        let entries = (SIZE >> shift) + 2 * Self::MORE;
        let space =
            Reserved::at(0x1000_0000 + ((number as usize % 0x4000) << 16), 1 << 16).expect("something is there");
        space.allow(0..1 << 16, Rights::Write);
        let offset = (space.start() as i64 + Self::MORE as i64 - (ram.start() >> shift) as i64).try_into().unwrap();
        let table = unsafe { std::slice::from_raw_parts_mut(space.start(), entries) };
        Some(Self { map: ByteMap { base: Base::Zero, offset, shift, beyond }, table, _space: space })
    }

    /// Whether they stand for this byte of the memory.
    pub fn cover(&self, at: usize) -> bool {
        let entry = at >> self.map.shift;
        let after = at - (entry << self.map.shift);
        self.table[entry + Self::MORE] == 1 || after < self.map.beyond.into() && self.table[entry + Self::MORE - 1] == 1
    }
}

/// A copy of memory that notices accesses elsewhere, and can take changes back.
pub struct Copy {
    pub start: u64,
    pub bytes: RefCell<Vec<u8>>,
    pub outside: Cell<bool>,
    /// What stores have replaced.
    old: RefCell<Vec<(usize, u32, u128)>>,
}

impl Copy {
    pub fn new(ram: &Ram) -> Self {
        Self { start: ram.start(), bytes: ram.0.to_vec().into(), outside: false.into(), old: RefCell::default() }
    }

    fn place(&self, addr: u64, bytes: u32) -> Option<std::ops::Range<usize>> {
        let at = addr.wrapping_sub(self.start);
        if at > SIZE as u64 - 16 {
            self.outside.set(true);
            return None;
        }
        Some(at as usize..at as usize + bytes as usize)
    }

    /// Keeps all changes until now.
    pub fn keep(&self) {
        self.old.borrow_mut().clear();
    }

    /// Where something was written since then, even if it was the same. The rest is as with [`Self::keep`].
    pub fn written(&self) -> Vec<std::ops::Range<usize>> {
        self.old.borrow_mut().drain(..).map(|(at, n, _)| at..at + n as usize).collect()
    }

    /// Takes back all changes since then.
    pub fn undo(&self) {
        self.outside.set(false);
        for (at, n, x) in self.old.borrow_mut().drain(..).rev() {
            self.bytes.borrow_mut()[at..at + n as usize].copy_from_slice(&x.to_le_bytes()[..n as usize]);
        }
    }
}

impl Memory for Copy {
    fn load(&self, addr: u64, bytes: u32) -> u128 {
        let mut x = [0; 16];
        if let Some(at) = self.place(addr, bytes) {
            x[..bytes as usize].copy_from_slice(&self.bytes.borrow()[at]);
        }
        u128::from_le_bytes(x)
    }

    fn store(&self, addr: u64, bytes: u32, value: u128) {
        if let Some(at) = self.place(addr, bytes) {
            self.old.borrow_mut().push((at.start, bytes, self.load(addr, bytes)));
            self.bytes.borrow_mut()[at].copy_from_slice(&value.to_le_bytes()[..bytes as usize]);
        }
    }

    fn exchange(&self, addr: u64, bytes: u32, old: u128, new: u128) -> u128 {
        let was = self.load(addr, bytes);
        if !addr.is_multiple_of(bytes.into()) {
            // The processor would refuse this.
            self.outside.set(true);
        } else if was == old {
            self.store(addr, bytes, new);
        }
        was
    }
}

impl State {
    /// Runs an instruction.
    pub fn step(&mut self, memory: &impl Memory, w: u32) -> Step {
        let mut pc = self.pc;
        let regs = unsafe { Registers::new((&raw mut *self).cast(), &AT) };
        let r = step(&regs, memory, &mut pc, w);
        self.pc = pc;
        if r != Step::Unknown {
            self.cycles += 1;
        }
        r
    }
}

struct Helpers;

impl Host for Helpers {
    fn load(&mut self, _: &mut Evaluated, _: Access, _: u64) -> Slow<u64> {
        Slow::Leave
    }
    fn store(&mut self, _: &mut Evaluated, _: Access, _: u64, _: u64) -> Slow<()> {
        Slow::Leave
    }
    fn call(&mut self, _: &mut Evaluated, _: HelperId, _: &[u64]) -> u64 {
        unreachable!()
    }
    fn compute(&mut self, h: HelperId, a: &[u64]) -> u64 {
        HELPERS[h.0 as usize](a[0], a[1], a.get(2).copied().unwrap_or(0))
    }
    fn assumed(&mut self, _: u64) -> u64 {
        unreachable!()
    }
}

unsafe extern "C" fn load(state: *mut u8, exit: *const Exit, _: u64) -> Loaded {
    unsafe { (*exit).apply(state, &layout()) };
    Loaded { value: 0, leave: 1 }
}

unsafe extern "C" fn store(state: *mut u8, exit: *const Exit, _: u64, _: u64) -> u64 {
    unsafe { (*exit).apply(state, &layout()) };
    1
}

unsafe extern "C" fn helper<const N: usize>(_: *mut u8, _: *const Exit, a: u64, b: u64, c: u64, _: u64) -> u64 {
    HELPERS[N](a, b, c)
}

/// A compiler, its memory, and code.
pub struct Runner {
    pub guest: Guest,
    pub ram: Ram,
    pub marks: Option<Marks>,
    compiler: Compiler,
    memory: dragoon_runtime::Memory,
    entry: Entry,
}

impl Runner {
    pub fn new(number: u64, thorough_registers: bool) -> Self {
        let ram = Ram::new(number);
        let marks = Marks::new(number, &ram);
        let guest = guest(AT, flat(marks.as_ref().map(|m| m.map)));
        let handlers = Handlers {
            load,
            store,
            helpers: vec![helper::<0>, helper::<1>, helper::<2>],
            fast_user: 0,
            fast_store: None,
            pipe: None,
        };
        let setup = Setup { guest: guest.clone(), layout: layout(), handlers };
        let mut compiler = Compiler::new(setup, Tuning { thorough_registers });
        let mut memory = dragoon_runtime::Memory::new(1 << 24);
        let entry = compiler.entry(&mut memory);
        Self { guest, ram, marks, compiler, memory, entry }
    }

    pub fn lift(&self, code: &Map<u64, u32>, pc: u64, shape: Shape, flags: FlagsAt) -> Function {
        self.lift_in(code, &Around::NONE, &Map::default(), pc, shape, flags)
    }

    /// The same with other regions around, and with the tables of switches.
    pub fn lift_in(
        &self,
        code: &Map<u64, u32>,
        around: &Around,
        data: &Map<u64, u32>,
        pc: u64,
        shape: Shape,
        flags: FlagsAt,
    ) -> Function {
        let [code, data] = [code, data].map(|words| |at| words.get(&at).copied());
        let mut f = lift(&self.guest, &code, around, &data, pc, shape, flags);
        if self.marks.is_some() && shape.follow {
            dragoon_ir::checks::merge(&self.guest, &mut f, &|_| false);
        }
        verify(&self.guest, &f).unwrap_or_else(|e| panic!("{e}\n{}", f.display(&self.guest)));
        f
    }

    pub fn compile(&mut self, f: &Function) -> Region {
        if self.memory.left() < 1 << 20 {
            self.memory = dragoon_runtime::Memory::new(1 << 24);
            self.entry = self.compiler.entry(&mut self.memory);
        }
        self.compiler.compile(f, &mut self.memory)
    }

    /// Runs a region on memory. Marks are those of this run.
    pub fn run(&mut self, region: &Region, s: &mut State) -> Why {
        if let Some(m) = &mut self.marks {
            m.table.fill(0);
        }
        let why = unsafe { self.entry.run(region, (&raw mut *s).cast(), &layout()) };
        // Only guests with delay slots need this.
        s.next = 0;
        why
    }

    /// The same with the evaluator, on a copy of memory. It gives that and the marks.
    pub fn evaluate(&self, f: &Function, s: &State) -> (eval::Exit, State, eval::Memory) {
        let mut m = Evaluated {
            regs: vec![0; self.guest.regs.len()],
            high: vec![0; self.guest.regs.len()],
            pc: s.pc,
            next: None,
            cycles: s.cycles,
            deadline: s.deadline,
            spaces: vec![eval::Memory {
                bytes: self.ram.0.to_vec(),
                start: self.ram.start(),
                dirty: vec![0; self.marks.as_ref().map_or(0, |m| m.table.len() - Marks::MORE)],
                ..Default::default()
            }],
        };
        let mut s = *s;
        let state = (&raw mut s).cast::<u8>();
        for (r, reg) in self.guest.regs.iter().enumerate() {
            let x = unsafe {
                let place = state.add(reg.offset as usize);
                match reg.ty {
                    Type::I1 => u128::from(*place),
                    Type::I32 => u128::from(*place.cast::<u32>()),
                    Type::I64 => u128::from(*place.cast::<u64>()),
                    Type::V128 => *place.cast::<u128>(),
                }
            };
            m.set(Reg(r as u16), x);
        }
        let exit = eval::run(&self.guest, f, &mut m, &mut Helpers);
        for (r, reg) in self.guest.regs.iter().enumerate() {
            let x = m.get(Reg(r as u16));
            unsafe {
                let place = state.add(reg.offset as usize);
                match reg.ty {
                    Type::I1 => *place = x as u8,
                    Type::I32 => *place.cast::<u32>() = x as u32,
                    Type::I64 => *place.cast::<u64>() = x as u64,
                    Type::V128 => *place.cast::<u128>() = x,
                }
            }
        }
        (s.pc, s.cycles) = (m.pc, m.cycles);
        (exit, s, m.spaces.swap_remove(0))
    }
}

/// What differs between two states, for messages.
pub fn differences(want: &State, got: &State) -> String {
    let mut all = vec![];
    let mut one = |name: String, x: u128, y: u128| {
        if x != y {
            all.push(format!("{name}: {x:#x}, but got {y:#x}"));
        }
    };
    (0..32).for_each(|i| one(format!("v{i}"), want.v[i], got.v[i]));
    (0..31).for_each(|i| one(format!("x{i}"), want.x[i].into(), got.x[i].into()));
    (0..4).for_each(|i| one("nzcv"[i..=i].into(), want.flags[i].into(), got.flags[i].into()));
    let rest = |s: &State| [s.sp, s.pc, s.cycles, s.exclusive, s.value[0], s.thread, s.control.into(), s.status.into()];
    let names = ["sp", "pc", "cycles", "exclusive", "value", "thread", "fpcr", "fpsr"];
    names
        .iter()
        .zip(rest(want).into_iter().zip(rest(got)))
        .for_each(|(n, (x, y))| one((*n).into(), x.into(), y.into()));
    all.join("\n")
}
