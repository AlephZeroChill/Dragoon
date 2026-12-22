//! Memory at the guest's own addresses, for the interpreter.

// It is all about addresses that the guest makes up.
#![allow(unsafe_code)]

use crate::Memory;
use std::arch::{asm, x86_64::*};
use std::sync::atomic::{Ordering::SeqCst, *};

/// Memory at the guest's own addresses in this process.
///
/// Aligned accesses are atomic, as the guest expects of them, also those to 16 bytes if the processor knows AVX.
#[derive(Clone, Copy, Debug)]
pub struct Host(());

impl Host {
    /// # Safety
    /// All memory that the guest uses must be there. Accesses to anything else are this process's own.
    pub unsafe fn new() -> Self {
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

#[target_feature(enable = "cmpxchg16b")]
unsafe fn exchange(at: *mut u128, old: u128, new: u128) -> u128 {
    unsafe { cmpxchg16b(at, old, new, SeqCst, SeqCst) }
}

impl Memory for Host {
    fn load(&self, addr: u64, bytes: u32) -> u128 {
        if !addr.is_multiple_of(bytes.into()) {
            let mut x = [0; 16];
            unsafe { (addr as *const u8).copy_to_nonoverlapping(x.as_mut_ptr(), bytes as usize) };
            return u128::from_le_bytes(x);
        }
        if bytes == 16 {
            // The compiler would be free to make two loads of it.
            let x: __m128i;
            unsafe {
                asm!("movdqa {}, [{}]", out(xmm_reg) x, in(reg) addr, options(nostack, preserves_flags, readonly))
            };
            return unsafe { std::mem::transmute::<__m128i, u128>(x) };
        }
        sized!(bytes, T => unsafe { T::from_ptr(addr as *mut _) }.load(SeqCst).into())
    }

    fn store(&self, addr: u64, bytes: u32, value: u128) {
        if !addr.is_multiple_of(bytes.into()) {
            let x = value.to_le_bytes();
            return unsafe { x.as_ptr().copy_to_nonoverlapping(addr as *mut u8, bytes as usize) };
        }
        if bytes == 16 {
            let x = unsafe { std::mem::transmute::<u128, __m128i>(value) };
            return unsafe { asm!("movdqa [{}], {}", in(reg) addr, in(xmm_reg) x, options(nostack, preserves_flags)) };
        }
        sized!(bytes, T => unsafe { T::from_ptr(addr as *mut _) }.store(value as _, SeqCst));
    }

    fn exchange(&self, addr: u64, bytes: u32, old: u128, new: u128) -> u128 {
        assert!(addr.is_multiple_of(bytes.into()), "an exclusive store to {addr:#x}, which is not aligned");
        if bytes == 16 {
            return unsafe { exchange(addr as *mut u128, old, new) };
        }
        sized!(bytes, T => {
            let place = unsafe { T::from_ptr(addr as *mut _) };
            let (Ok(was) | Err(was)) = place.compare_exchange(old as _, new as _, SeqCst, SeqCst);
            was.into()
        })
    }
}
