use crate::faults::{self, Sites};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Executable memory for all threads that compile. Each takes pieces of it, so that they do not wait for each other.
///
/// It is writable and executable at once, which is fine for a prototype but not for macOS or a careful emulator.
#[derive(Debug)]
pub struct Arena {
    start: *mut u8,
    size: usize,
    /// Bytes that belong to pieces.
    taken: AtomicUsize,
    /// What the operating system gave, from which `start` is the first huge page.
    given: *mut libc::c_void,
}

// All threads may use what is in there. Who may change it is up to the pieces.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

/// A piece of an [`Arena`]. Code is only ever added. The arena goes when all pieces have.
#[derive(Debug)]
pub struct Memory {
    arena: Arc<Arena>,
    start: *mut u8,
    size: usize,
    used: usize,
    /// Where the code may fault.
    sites: Sites,
}

unsafe impl Send for Memory {}

/// Bytes in a huge page. Game code is spread over several megabytes, more than the processor knows small pages for.
const HUGE: usize = 2 << 20;

impl Arena {
    /// Reserves `size` bytes, less than 2 GiB because regions jump to each other with 32-bit distances.
    pub fn new(size: usize) -> Arc<Self> {
        assert!(size < 2 << 30, "too much executable memory");
        let access = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let given = unsafe { libc::mmap(std::ptr::null_mut(), size + HUGE, access, kind, -1, 0) };
        assert_ne!(given, libc::MAP_FAILED, "no executable memory: {}", std::io::Error::last_os_error());
        let start = unsafe { given.byte_add(given.cast::<u8>().align_offset(HUGE)) };
        // Only a hint: small pages work as well.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::madvise(start, size, libc::MADV_HUGEPAGE)
        };
        Arc::new(Self { start: start.cast(), size, taken: AtomicUsize::new(0), given })
    }

    /// Takes a piece of `size` bytes, a multiple of 32, if there is as much left.
    pub fn take(self: &Arc<Self>, size: usize) -> Option<Memory> {
        assert_eq!(size % 32, 0);
        let more = |taken: usize| taken.checked_add(size).filter(|&t| t <= self.size);
        let at = self.taken.try_update(Relaxed, Relaxed, more).ok()?;
        let start = unsafe { self.start.add(at) };
        let sites = Sites::default();
        faults::add(start as usize, &sites);
        Some(Memory { arena: self.clone(), start, size, used: 0, sites })
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.given, self.size + HUGE) };
    }
}

impl Memory {
    /// Reserves `size` bytes for one thread.
    pub fn new(size: usize) -> Self {
        Arena::new(size).take(size).unwrap()
    }

    /// The arena this is from.
    pub fn arena(&self) -> &Arc<Arena> {
        &self.arena
    }

    /// Bytes left.
    pub fn left(&self) -> usize {
        self.size - self.used
    }

    /// Notes where the code just added may fault, and where it goes on then: pairs of addresses in that code, in order.
    pub fn faults(&mut self, pairs: impl Iterator<Item = (usize, usize)>) {
        let from_start = |at: usize| u32::try_from(at - self.start as usize).expect("too much code");
        self.sites.write().unwrap().extend(pairs.map(|(at, to)| (from_start(at), from_start(to))));
    }

    /// Where the next [`Self::add`] will put its code.
    pub fn next(&self) -> usize {
        self.start as usize + self.used
    }

    /// Copies `code` in and gives its address. For code from elsewhere, or to move what follows.
    pub fn add(&mut self, code: &[u8]) -> *const u8 {
        assert!(self.used + code.len() <= self.size, "out of code memory");
        let at = unsafe { self.start.add(self.used) };
        unsafe { at.copy_from_nonoverlapping(code.as_ptr(), code.len()) };
        self.used = (self.used + code.len()).next_multiple_of(32);
        at
    }

    /// Bytes in use.
    pub fn used(&self) -> usize {
        self.used
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        faults::remove(self.start as usize);
    }
}
