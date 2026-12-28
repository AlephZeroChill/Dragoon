//! Memory at the guest's own addresses, for the interpreter.

// It is all about addresses that the guest makes up.
#![allow(unsafe_code)]

use crate::Memory;
use std::arch::asm;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::sync::atomic::{Ordering::SeqCst, *};

/// Memory at the guest's own addresses in this process.
///
/// Aligned accesses are atomic, as the guest expects of them, also those to 16 bytes on AVX (x86-64) or LSE2 (AArch64).
#[derive(Clone, Copy, Debug)]
pub struct Host(());

impl Host {
    /// # Safety
    /// All memory that the guest uses must be there. Accesses to anything else are this process's own.
    pub unsafe fn new() -> Self {
        #[cfg(target_arch = "x86_64")]
        assert!(is_x86_feature_detected!("cmpxchg16b"), "this processor is too old");
        Self(())
    }
}

/// Uses the atomic integer `$t` of the right size.
macro_rules! sized {
    ($bytes:expr, $t:ident => $what:expr) => {
        match $bytes {
            1 => {
                type $t = AtomicU8;
                $what
            }
            2 => {
                type $t = AtomicU16;
                $what
            }
            4 => {
                type $t = AtomicU32;
                $what
            }
            8 => {
                type $t = AtomicU64;
                $what
            }
            _ => unreachable!("no access has this size"),
        }
    };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "cmpxchg16b")]
unsafe fn exchange16(at: *mut u128, old: u128, new: u128) -> u128 {
    unsafe { cmpxchg16b(at, old, new, SeqCst, SeqCst) }
}

#[cfg(target_arch = "aarch64")]
unsafe fn exchange16(at: *mut u128, old: u128, new: u128) -> u128 {
    let (old_lo, old_hi) = (old as u64, (old >> 64) as u64);
    let (new_lo, new_hi) = (new as u64, (new >> 64) as u64);
    let (got_lo, got_hi): (u64, u64);
    unsafe {
        asm!(
            "2:",
            "ldaxp {got_lo}, {got_hi}, [{at}]",
            "cmp {got_lo}, {old_lo}",
            "ccmp {got_hi}, {old_hi}, #0, eq",
            "b.ne 3f",
            "stlxp {status:w}, {new_lo}, {new_hi}, [{at}]",
            "cbnz {status:w}, 2b",
            "3:",
            at = in(reg) at,
            old_lo = in(reg) old_lo,
            old_hi = in(reg) old_hi,
            new_lo = in(reg) new_lo,
            new_hi = in(reg) new_hi,
            got_lo = out(reg) got_lo,
            got_hi = out(reg) got_hi,
            status = out(reg) _,
            options(nostack),
        );
    }
    u128::from(got_lo) | (u128::from(got_hi) << 64)
}

#[cfg(target_arch = "x86_64")]
unsafe fn load16(addr: u64) -> u128 {
    // The compiler would be free to make two loads of it.
    let x: __m128i;
    unsafe { asm!("movdqa {}, [{}]", out(xmm_reg) x, in(reg) addr, options(nostack, preserves_flags, readonly)) };
    unsafe { std::mem::transmute::<__m128i, u128>(x) }
}

#[cfg(target_arch = "aarch64")]
unsafe fn load16(addr: u64) -> u128 {
    // Single `ldp` is 128-bit single-copy atomic when 16-byte aligned under FEAT_LSE2, and works on read-only memory.
    let (lo, hi): (u64, u64);
    unsafe {
        asm!(
            "dmb ish",
            "ldp {lo}, {hi}, [{addr}]",
            "dmb ishld",
            addr = in(reg) addr,
            lo = out(reg) lo,
            hi = out(reg) hi,
            options(nostack, preserves_flags, readonly),
        );
    }
    u128::from(lo) | (u128::from(hi) << 64)
}

#[cfg(target_arch = "x86_64")]
unsafe fn store16(addr: u64, value: u128) {
    let x = unsafe { std::mem::transmute::<u128, __m128i>(value) };
    unsafe { asm!("movdqa [{}], {}", in(reg) addr, in(xmm_reg) x, options(nostack, preserves_flags)) };
}

#[cfg(target_arch = "aarch64")]
unsafe fn store16(addr: u64, value: u128) {
    let (lo, hi) = (value as u64, (value >> 64) as u64);
    unsafe {
        asm!(
            "dmb ish",
            "stp {lo}, {hi}, [{addr}]",
            "dmb ish",
            addr = in(reg) addr,
            lo = in(reg) lo,
            hi = in(reg) hi,
            options(nostack, preserves_flags),
        );
    }
}

impl Memory for Host {
    fn load(&self, addr: u64, bytes: u32) -> u128 {
        if !addr.is_multiple_of(bytes.into()) {
            let mut x = [0; 16];
            unsafe { (addr as *const u8).copy_to_nonoverlapping(x.as_mut_ptr(), bytes as usize) };
            return u128::from_le_bytes(x);
        }
        if bytes == 16 {
            return unsafe { load16(addr) };
        }
        sized!(bytes, T => unsafe { T::from_ptr(addr as *mut _) }.load(SeqCst).into())
    }

    fn store(&self, addr: u64, bytes: u32, value: u128) {
        if !addr.is_multiple_of(bytes.into()) {
            let x = value.to_le_bytes();
            return unsafe { x.as_ptr().copy_to_nonoverlapping(addr as *mut u8, bytes as usize) };
        }
        if bytes == 16 {
            return unsafe { store16(addr, value) };
        }
        sized!(bytes, T => unsafe { T::from_ptr(addr as *mut _) }.store(value as _, SeqCst));
    }

    fn exchange(&self, addr: u64, bytes: u32, old: u128, new: u128) -> u128 {
        assert!(addr.is_multiple_of(bytes.into()), "an exclusive store to {addr:#x}, which is not aligned");
        if bytes == 16 {
            return unsafe { exchange16(addr as *mut u128, old, new) };
        }
        sized!(bytes, T => {
            let place = unsafe { T::from_ptr(addr as *mut _) };
            let (Ok(was) | Err(was)) = place.compare_exchange(old as _, new as _, SeqCst, SeqCst);
            was.into()
        })
    }
}
