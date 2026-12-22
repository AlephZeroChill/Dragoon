use crate::faults::{self, Sites};

/// Executable memory. Code is only ever added; dropping this frees all of it.
///
/// It is writable and executable at once, which is fine for a prototype but not for macOS or a careful emulator.
#[derive(Debug)]
pub struct Memory {
    start: *mut u8,
    size: usize,
    used: usize,
    /// What the operating system gave, from which `start` is the first huge page.
    given: *mut libc::c_void,
    /// Where the code may fault.
    sites: Sites,
}

/// Bytes in a huge page. Game code is spread over several megabytes, more than the processor knows small pages for.
const HUGE: usize = 2 << 20;

impl Memory {
    /// Reserves `size` bytes.
    pub fn new(size: usize) -> Self {
        let access = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        let given = unsafe { libc::mmap(std::ptr::null_mut(), size + HUGE, access, kind, -1, 0) };
        assert_ne!(given, libc::MAP_FAILED, "no executable memory: {}", std::io::Error::last_os_error());
        let start = unsafe { given.byte_add(given.cast::<u8>().align_offset(HUGE)) };
        // Only a hint: small pages work as well.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::madvise(start, size, libc::MADV_HUGEPAGE)
        };
        let sites = Sites::default();
        faults::add(start as usize, &sites);
        Self { start: start.cast(), size, used: 0, given, sites }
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
        unsafe { libc::munmap(self.given, self.size + HUGE) };
    }
}
