use dragoon_runtime::Direct;
use dragoon_runtime::os::{PAGE, Sparse};
use std::sync::atomic::{AtomicU64, Ordering::*};

/// The code of every pc that has a region, or 0. It takes address space for all pcs, but memory only where there is code.
#[derive(Debug)]
pub(crate) struct Table {
    links: Direct,
    entries: Sparse,
}

impl Table {
    pub(crate) fn new(links: Direct) -> Self {
        Self { links, entries: Sparse::new((links.count as usize * 8).next_multiple_of(PAGE)) }
    }

    /// The first entry.
    pub(crate) fn start(&self) -> *mut u64 {
        self.entries.start().cast()
    }

    fn entry(&self, pc: u64) -> Option<&AtomicU64> {
        self.links.index(pc).map(|i| unsafe { &*self.start().add(i).cast() })
    }

    /// The code for `pc`. None if it cannot have any, 0 if it has none now.
    pub(crate) fn get(&self, pc: u64) -> Option<usize> {
        Some(self.entry(pc)?.load(Acquire) as usize)
    }

    pub(crate) fn set(&self, pc: u64, code: usize) {
        if let Some(entry) = self.entry(pc) {
            entry.store(code as u64, Release);
        }
    }
}
