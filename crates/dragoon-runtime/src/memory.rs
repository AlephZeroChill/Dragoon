/// Executable memory. Code is only ever added; dropping this frees all of it.
///
/// It is writable and executable at once, which is fine for a prototype but not for macOS or a careful emulator.
#[derive(Debug)]
pub struct Memory {
    start: *mut u8,
    size: usize,
    used: usize,
}

impl Memory {
    /// Reserves `size` bytes.
    pub fn new(size: usize) -> Self {
        let access = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        let start = unsafe { libc::mmap(std::ptr::null_mut(), size, access, kind, -1, 0) };
        assert_ne!(start, libc::MAP_FAILED, "no executable memory: {}", std::io::Error::last_os_error());
        Self { start: start.cast(), size, used: 0 }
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
        unsafe { libc::munmap(self.start.cast(), self.size) };
    }
}
