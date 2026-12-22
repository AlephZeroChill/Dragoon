use dragoon_runtime::Direct;
use std::sync::atomic::{AtomicU64, Ordering::*};

/// The code of every pc that has a region, or 0. It takes address space for all pcs, but memory only where there is code.
#[derive(Debug)]
pub(crate) struct Table {
    links: Direct,
    entries: *mut AtomicU64,
}

// Every entry is atomic.
unsafe impl Send for Table {}
unsafe impl Sync for Table {}

impl Table {
    pub(crate) fn new(links: Direct) -> Self {
        let access = libc::PROT_READ | libc::PROT_WRITE;
        let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let bytes = links.count as usize * 8;
        let given = unsafe { libc::mmap(std::ptr::null_mut(), bytes, access, kind, -1, 0) };
        assert_ne!(given, libc::MAP_FAILED, "no address space: {}", std::io::Error::last_os_error());
        Self { links, entries: given.cast() }
    }

    /// The first entry.
    pub(crate) fn start(&self) -> *mut u64 {
        self.entries.cast()
    }

    /// The code for `pc`. None if it cannot have any, 0 if it has none now.
    pub(crate) fn get(&self, pc: u64) -> Option<usize> {
        let i = self.links.index(pc)?;
        Some(unsafe { &*self.entries.add(i) }.load(Acquire) as usize)
    }

    pub(crate) fn set(&self, pc: u64, code: usize) {
        if let Some(i) = self.links.index(pc) {
            unsafe { &*self.entries.add(i) }.store(code as u64, Release);
        }
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.entries.cast(), self.links.count as usize * 8) };
    }
}
