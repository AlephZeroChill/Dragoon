use crate::{Compute, Options, x64};
use dragoon_arm64::{HELPERS, Host, Offsets, Step};
use dragoon_engine::{Context, Decoder, Engine};
use dragoon_ir::guest::{Space, Storage};
use dragoon_ir::{Function, Guest, Shape, Type};
use dragoon_runtime::Exit;

/// 64-bit Arm code whose addresses are those of this process, for the engine.
struct Decode(Offsets);

impl Decoder for Decode {
    fn guest(&self) -> Guest {
        let memory = Space {
            name: "memory".into(),
            addr: Type::I64,
            check_mask: 0,
            check_value: 0,
            offset_mask: u64::MAX,
            storage: Storage::Bytes,
            unaligned: true,
            margin: false,
            guarded: false,
            dirty: None,
            protect: None,
        };
        dragoon_arm64::guest(self.0, memory)
    }

    unsafe fn context(&self, _: *const u8) -> Context {
        Context::default()
    }

    fn lift(
        &self,
        guest: &Guest,
        fetch: &dyn Fn(u64) -> Option<u32>,
        _: Option<&Context>,
        pc: u64,
        shape: Shape,
    ) -> Function {
        dragoon_arm64::lift(guest, fetch, pc, shape, false)
    }
}

/// `dragoon_arm64_registers`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[expect(missing_docs, reason = "the header has them")]
pub struct Arm64Registers {
    pub x: u32,
    pub sp: u32,
    pub v: u32,
    pub flags: u32,
    pub fpcr: u32,
    pub fpsr: u32,
    pub tpidr: u32,
    pub tpidrro: u32,
    pub exclusive: u32,
    pub value: u32,
}

impl From<&Arm64Registers> for Offsets {
    fn from(r: &Arm64Registers) -> Self {
        Self {
            x: r.x,
            sp: r.sp,
            v: r.v,
            flags: r.flags,
            control: r.fpcr,
            status: r.fpsr,
            thread: r.tpidr,
            thread_read_only: r.tpidrro,
            exclusive: r.exclusive,
            value: r.value,
        }
    }
}

/// `dragoon_arm64_step`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[expect(missing_docs, reason = "the header has them")]
pub struct Arm64Step {
    pub kind: u32,
    pub number: u32,
    pub line: u64,
}

/// One of the guest's helpers.
unsafe extern "C" fn helper<const N: usize>(_: *mut u8, _: *const Exit, a: u64, b: u64, c: u64, _: u64) -> u64 {
    HELPERS[N](a, b, c)
}

/// An engine for 64-bit Arm code.
///
/// # Safety
/// See `dragoon.h`. That goes for all functions here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_arm64_new(
    options: *const Options,
    registers: *const Arm64Registers,
    code: u64,
) -> *mut Engine {
    let (options, at) = unsafe { (&*options, Offsets::from(&*registers)) };
    let helpers: [Compute; 3] = [helper::<0>, helper::<1>, helper::<2>];
    x64(Box::new(Decode(at)), options, code, helpers.into())
}

/// Runs one instruction without the engine.
///
/// # Safety
/// See `dragoon.h`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_arm64_interpret(
    registers: *const Arm64Registers,
    state: *mut u8,
    pc: *mut u64,
    word: u32,
) -> Arm64Step {
    let at = Offsets::from(unsafe { &*registers });
    let step = unsafe {
        let r = dragoon_arm64::Registers::new(state, &at);
        dragoon_arm64::step(&r, &Host::new(), &mut *pc, word)
    };
    let (kind, number, line) = match step {
        Step::Done => (0, 0, 0),
        Step::System(number) => (1, number.into(), 0),
        Step::Break(number) => (2, number.into(), 0),
        Step::Changed(line) => (3, 0, line),
        Step::Unknown => (4, 0, 0),
    };
    Arm64Step { kind, number, line }
}
