//! Memory from several of Windows' heaps, for a thread always from the same one.
//!
//! The process has one heap, and much of what is allocated there takes its lock. A dozen threads that compile spent more
//! time waiting for each other than compiling (`docs/platforms.md`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use windows_sys::Win32::System::Memory::{HEAP_ZERO_MEMORY, HeapAlloc, HeapCreate, HeapDestroy, HeapFree, HeapReAlloc};

const COUNT: usize = 32;
static HEAPS: [AtomicPtr<c_void>; COUNT] = [const { AtomicPtr::new(null_mut()) }; COUNT];
static THREADS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    // It needs no destructor and no memory, so this works before and after everything else of the thread.
    static MINE: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Bytes in front of each block for its heap, as another thread may free it. They keep the alignment that Windows gives.
const HEAD: usize = 16;

/// The heap of this thread, or null if there is none to be had.
fn mine() -> *mut c_void {
    let i = MINE.get().unwrap_or_else(|| {
        let i = THREADS.fetch_add(1, Ordering::Relaxed) % COUNT;
        MINE.set(Some(i));
        i
    });
    let there = HEAPS[i].load(Ordering::Acquire);
    if !there.is_null() {
        return there;
    }
    // SAFETY: nobody else has the new heap yet, so it can go again if another thread was faster.
    unsafe {
        let new = HeapCreate(0, 0, 0);
        match HEAPS[i].compare_exchange(null_mut(), new, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => new,
            Err(there) => {
                HeapDestroy(new);
                there
            }
        }
    }
}

/// `size` bytes, or null.
fn take(size: usize, flags: u32) -> *mut u8 {
    let heap = mine();
    if heap.is_null() {
        return null_mut();
    }
    // SAFETY: the block has room for its heap in front, and is aligned to 16 bytes.
    unsafe {
        let block = HeapAlloc(heap, flags, HEAD + size).cast::<u8>();
        if block.is_null() {
            return null_mut();
        }
        block.cast::<*mut c_void>().write(heap);
        block.add(HEAD)
    }
}

pub struct Heaps;

// SAFETY: a block is as large and as aligned as asked for, and goes back to the heap that is noted in front of it. What needs
// more alignment than Windows gives is left to `System`, which the layout says again when it is freed.
unsafe impl GlobalAlloc for Heaps {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > HEAD { unsafe { System.alloc(layout) } } else { take(layout.size(), 0) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.align() > HEAD {
            unsafe { System.alloc_zeroed(layout) }
        } else {
            take(layout.size(), HEAP_ZERO_MEMORY)
        }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe {
            if layout.align() > HEAD {
                return System.dealloc(at, layout);
            }
            let block = at.sub(HEAD);
            let freed = HeapFree(block.cast::<*mut c_void>().read(), 0, block.cast());
            debug_assert_ne!(freed, 0, "a block of another heap");
        }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        unsafe {
            if layout.align() > HEAD {
                return System.realloc(at, layout, size);
            }
            let block = at.sub(HEAD);
            let new = HeapReAlloc(block.cast::<*mut c_void>().read(), 0, block.cast(), HEAD + size).cast::<u8>();
            if new.is_null() { new } else { new.add(HEAD) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    /// Blocks of all sizes that one thread makes, another one grows and a third one frees.
    #[test]
    fn blocks_go_from_thread_to_thread() {
        let layout = |i: usize| Layout::from_size_align(1 + i * i % 70_000, 1 << (i % 13)).unwrap();
        let fill = |i: usize| i as u8 ^ 0x5a;
        let mut blocks = Vec::new();
        for i in 0..2000 {
            let at = unsafe { if i % 2 == 0 { Heaps.alloc(layout(i)) } else { Heaps.alloc_zeroed(layout(i)) } };
            assert!(!at.is_null() && (at as usize).is_multiple_of(layout(i).align()));
            let bytes = unsafe { std::slice::from_raw_parts_mut(at, layout(i).size()) };
            assert!(i % 2 == 0 || bytes.iter().all(|&b| b == 0));
            bytes.fill(fill(i));
            blocks.push(at as usize);
        }
        let grown = move |i: usize| layout(i).size() * (i % 3 + 1);
        let blocks = thread::spawn(move || {
            let grow = |(i, at): (usize, usize)| unsafe { Heaps.realloc(at as *mut u8, layout(i), grown(i)) as usize };
            blocks.into_iter().enumerate().map(grow).collect::<Vec<_>>()
        });
        let blocks = blocks.join().unwrap();
        thread::spawn(move || {
            for (i, at) in blocks.into_iter().enumerate() {
                assert!(at != 0 && at.is_multiple_of(layout(i).align()));
                let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, layout(i).size()) };
                assert!(bytes.iter().all(|&b| b == fill(i)));
                let now = Layout::from_size_align(grown(i), layout(i).align()).unwrap();
                unsafe { Heaps.dealloc(at as *mut u8, now) };
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn threads_have_their_own() {
        let one = mine();
        assert!(!one.is_null() && one == mine());
        assert_ne!(one as usize, thread::spawn(|| mine() as usize).join().unwrap());
    }
}
