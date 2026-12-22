//! Faults in compiled code.
//!
//! In a guarded memory space (`Space::guarded`), compiled code does not check whether an address is right. If it is not, the
//! processor raises a fault, and the operating system turns that into a signal. Its handler lets the code go on at the
//! access's slow path, as if a check had failed. That takes about a microsecond, so an emulator should compile an access
//! that has done so once with a check of its own.

use dragoon_ir::guest::REACH;
use std::sync::{Arc, RwLock};

/// Where compiled code may fault, and where it goes on then. In order, as offsets from the start of its memory.
pub(crate) type Sites = Arc<RwLock<Vec<(u32, u32)>>>;

/// All memories with such places. A handler only gets to know the address that failed.
static ALL: RwLock<Vec<(usize, Sites)>> = RwLock::new(vec![]);

pub(crate) fn add(start: usize, sites: &Sites) {
    ALL.write().unwrap().push((start, sites.clone()));
}

pub(crate) fn remove(start: usize) {
    ALL.write().unwrap().retain(|m| m.0 != start);
}

/// Where compiled code goes on after a fault at this machine address. None if it is not an access that may fault, which
/// means that something else is wrong. For emulators with a signal handler of their own; all others can use [`catch`].
///
/// It takes locks, which is fine in a handler: compiled code holds none.
pub fn recover(pc: usize) -> Option<usize> {
    ALL.read().ok()?.iter().find_map(|(start, sites)| {
        let (at, sites) = (u32::try_from(pc.checked_sub(*start)?).ok()?, sites.read().ok()?);
        let i = sites.binary_search_by_key(&at, |s| s.0).ok()?;
        Some(start + sites[i].1 as usize)
    })
}

/// Handles faults in compiled code from now on, on all threads. Leaves all other faults to whoever handled them before.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn catch() {
    use libc::{c_int, c_void, siginfo_t};
    use std::mem::MaybeUninit;
    use std::sync::OnceLock;

    static BEFORE: OnceLock<libc::sigaction> = OnceLock::new();

    unsafe extern "C" fn handle(signal: c_int, info: *mut siginfo_t, context: *mut c_void) {
        let pc = unsafe { &mut (*context.cast::<libc::ucontext_t>()).uc_mcontext.gregs[libc::REG_RIP as usize] };
        if let Some(to) = recover(*pc as usize) {
            *pc = to as i64;
            return;
        }
        let before = BEFORE.get().unwrap();
        match before.sa_sigaction {
            // Without a handler, the same instruction faults again and ends the process.
            libc::SIG_DFL | libc::SIG_IGN => unsafe { _ = libc::signal(signal, libc::SIG_DFL) },
            f if before.sa_flags & libc::SA_SIGINFO != 0 => unsafe {
                std::mem::transmute::<usize, extern "C" fn(c_int, *mut siginfo_t, *mut c_void)>(f)(
                    signal, info, context,
                )
            },
            f => unsafe { std::mem::transmute::<usize, extern "C" fn(c_int)>(f)(signal) },
        }
    }

    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let mut before = MaybeUninit::<libc::sigaction>::zeroed();
        // Asks first, so that the old handler is known as soon as the new one can run.
        assert_eq!(libc::sigaction(libc::SIGSEGV, std::ptr::null(), before.as_mut_ptr()), 0);
        BEFORE.set(before.assume_init()).unwrap();
        let mut ours = MaybeUninit::<libc::sigaction>::zeroed().assume_init();
        ours.sa_sigaction = handle as *const () as usize;
        ours.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        assert_eq!(libc::sigaction(libc::SIGSEGV, &ours, std::ptr::null_mut()), 0);
    });
}

/// Zeroed memory for a guarded memory space: nothing around it can be touched.
#[derive(Debug)]
pub struct Guarded {
    /// What the operating system gave. Plain memory starts [`REACH`] bytes later.
    given: *mut libc::c_void,
    size: usize,
}

impl Guarded {
    /// Memory of `size` bytes, a multiple of the size of a page. What surrounds it takes address space, but no memory.
    pub fn new(size: usize) -> Self {
        let whole = 2 * REACH as usize + size;
        let kind = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let given = unsafe { libc::mmap(std::ptr::null_mut(), whole, libc::PROT_NONE, kind, -1, 0) };
        assert_ne!(given, libc::MAP_FAILED, "no address space: {}", std::io::Error::last_os_error());
        let memory = Self { given, size };
        let access = libc::PROT_READ | libc::PROT_WRITE;
        let done = unsafe { libc::mprotect(memory.start().cast(), size, access) };
        assert_eq!(done, 0, "no memory: {}", std::io::Error::last_os_error());
        memory
    }

    /// The first byte of plain memory.
    pub fn start(&self) -> *mut u8 {
        unsafe { self.given.cast::<u8>().add(REACH as usize) }
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.given, 2 * REACH as usize + self.size) };
    }
}
