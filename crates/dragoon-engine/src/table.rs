use dragoon_runtime::Direct;
use dragoon_runtime::os::{PAGE, Sparse};
use std::sync::atomic::{AtomicU64, Ordering::*};

/// The code of every pc that has a region, or 0. It takes address space for all pcs, but memory only where there is code.
#[derive(Debug)]
pub(crate) struct Table {
    links: Direct,
    entries: Sparse,
    /// Where the first one is in there, in bytes.
    first: usize,
}

/// How much code there is a table for if it is at twice the code's address: see [`Direct::twice`].
const WIDE: u64 = 16 << 30;

impl Table {
    pub(crate) fn new(links: Direct) -> Self {
        let size = (links.count as usize * 8).next_multiple_of(PAGE);
        let first = links.start % WIDE;
        let whole = links.start - first;
        let place = (links.shift == 2 && first + links.count as u64 * 4 <= WIDE).then_some(whole);
        // Beyond the first 128 TiB there is no memory.
        let place = place.filter(|&at| at > 0 && at <= (1 << 46) - WIDE).and_then(|at| usize::try_from(at * 2).ok());
        if let Some(entries) = place.and_then(|at| Sparse::at(at, WIDE as usize * 2)) {
            return Self { links: Direct { twice: true, ..links }, entries, first: first as usize * 2 };
        }
        Self { links: Direct { twice: false, ..links }, entries: Sparse::new(size), first: 0 }
    }

    /// Where compiled code finds it.
    pub(crate) fn links(&self) -> Direct {
        self.links
    }

    /// The first entry.
    pub(crate) fn start(&self) -> *mut u64 {
        self.entries.start().wrapping_add(self.first).cast()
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
