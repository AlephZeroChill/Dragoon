use crate::{Options, x64};
use dragoon_engine::{Context, Decoder, Engine};
use dragoon_ir::guest::{Space, Storage};
use dragoon_ir::{Function, Guest, Shape, Type};
use dragoon_ppc::Offsets;
use dragoon_runtime::{Exit, Loaded};

/// 32-bit PowerPC code with paired singles, for the engine.
struct Decode {
    at: Offsets,
    margin: bool,
}

impl Decoder for Decode {
    fn guest(&self) -> Guest {
        let memory = Space {
            name: "memory".into(),
            addr: Type::I32,
            check_mask: 0,
            check_value: 0,
            offset_mask: u32::MAX.into(),
            storage: Storage::Bytes,
            unaligned: true,
            margin: self.margin,
            guarded: false,
            dirty: None,
            protect: None,
        };
        dragoon_ppc::guest(self.at, memory)
    }

    unsafe fn context(&self, state: *const u8) -> Context {
        unsafe { state.add(self.at.gqr as usize).cast::<Context>().read() }
    }

    fn lift(
        &self,
        guest: &Guest,
        fetch: &dyn Fn(u64) -> Option<u32>,
        context: Option<&Context>,
        pc: u64,
        shape: Shape,
    ) -> Function {
        dragoon_ppc::lift(guest, &|pc| fetch(pc.into()), context.copied(), pc as u32, shape)
    }
}

/// `dragoon_ppc_registers`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[expect(missing_docs, reason = "the header has them")]
pub struct Registers {
    pub gpr: u32,
    pub fpr: u32,
    pub cr: u32,
    pub lr: u32,
    pub ctr: u32,
    pub ca: u32,
    pub gqr: u32,
    pub reserve: u32,
    pub reserved: u32,
}

/// `dragoon_compute`.
pub type Compute = unsafe extern "C" fn(*mut u8, *const Exit, u64, u64, u64, u64) -> u64;

unsafe extern "C" fn no_load(_: *mut u8, _: *const Exit, _: u64) -> Loaded {
    unreachable!("every address is plain memory")
}

unsafe extern "C" fn no_store(_: *mut u8, _: *const Exit, _: u64, _: u64) -> u64 {
    unreachable!("every address is plain memory")
}

/// An engine for PowerPC code.
///
/// # Safety
/// See `dragoon.h`. That goes for all functions here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dragoon_ppc_new(
    options: *const Options,
    registers: *const Registers,
    estimates: *const [Compute; 2],
) -> *mut Engine {
    let (options, r, estimates) = unsafe { (&*options, &*registers, &*estimates) };
    let Registers { gpr, fpr, cr, lr, ctr, ca, gqr, reserve, reserved } = *r;
    let at = Offsets { gpr, fpr, cr, lr, ctr, ca, gqr, reserve, reserved };
    let decode = Decode { at, margin: options.margin };
    x64(Box::new(decode), options, (no_load, no_store), estimates.to_vec())
}

/// A field of the condition register as four bits.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_ppc_field(field: u64) -> u32 {
    dragoon_ppc::field(field)
}

/// The opposite.
#[unsafe(no_mangle)]
pub extern "C" fn dragoon_ppc_from_field(bits: u32) -> u64 {
    dragoon_ppc::from_field(bits)
}
