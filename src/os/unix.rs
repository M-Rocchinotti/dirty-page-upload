//! Thin wrappers over `mmap`/`mprotect` and a `SIGSEGV` handler (Linux and
//! Android).

use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use crate::error::{Error, Result};

/// The OS page size.
pub fn page_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    // SAFETY: sysconf has no preconditions.
    *SIZE.get_or_init(|| unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize)
}

/// How a [`Mapping`] is allocated. Unix has no write-watch or write-combine
/// equivalent, so this is empty.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllocOptions {}

/// An owned anonymous mapping, unmapped on drop.
#[derive(Debug)]
pub struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is plain memory; ownership can move between threads.
unsafe impl Send for Mapping {}

impl Mapping {
    /// Maps `len` bytes (a multiple of the page size), zeroed and writable.
    pub fn new(len: usize, _opts: AllocOptions) -> Result<Self> {
        // SAFETY: a fresh private anonymous mapping at a kernel-chosen address.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::last_os("mmap"));
        }
        Ok(Mapping {
            ptr: ptr.cast(),
            len,
        })
    }

    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn modifiers(&self) -> u32 {
        0
    }

    /// Makes `[offset, offset + len)` read-only (`true`) or read-write.
    pub fn protect(&self, offset: usize, len: usize, read_only: bool) -> Result<()> {
        debug_assert!(offset + len <= self.len);
        let prot = if read_only {
            libc::PROT_READ
        } else {
            libc::PROT_READ | libc::PROT_WRITE
        };
        // SAFETY: the range lies inside our own mapping.
        let rc = unsafe { libc::mprotect(self.ptr.add(offset).cast(), len, prot) };
        if rc != 0 {
            return Err(Error::last_os("mprotect"));
        }
        Ok(())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: we own the mapping and nothing references it after drop.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

fn unprotect_page(page: usize, size: usize, _modifiers: u32) -> bool {
    // SAFETY: called only for pages of a registered region, which stays mapped
    // while the handler runs. mprotect is a plain syscall.
    unsafe {
        libc::mprotect(
            page as *mut libc::c_void,
            size,
            libc::PROT_READ | libc::PROT_WRITE,
        ) == 0
    }
}

static mut PREVIOUS: MaybeUninit<libc::sigaction> = MaybeUninit::uninit();
static PREVIOUS_SET: AtomicBool = AtomicBool::new(false);

/// The `SIGSEGV` handler. Faults outside registered regions are forwarded to
/// the handler that was installed before ours, or to the default action.
extern "C" fn guard_handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid siginfo for SA_SIGINFO handlers.
    let addr = unsafe { (*info).si_addr() } as usize;
    // Pages are mapped PROT_READ, so a fault on a registered page is a write.
    if crate::guard_registry::handle_write_fault(addr, unprotect_page) {
        return;
    }
    // Not ours: chain to the previous handler.
    // SAFETY: PREVIOUS is written once before the handler is installed and
    // only read afterwards.
    unsafe {
        if !PREVIOUS_SET.load(Ordering::Acquire) {
            reset_default(sig);
            return;
        }
        let prev = (*std::ptr::addr_of!(PREVIOUS)).assume_init_ref();
        let action = prev.sa_sigaction;
        if action == libc::SIG_DFL || action == libc::SIG_IGN {
            // Restore the default action; returning re-runs the faulting
            // instruction, which then terminates the process as usual.
            reset_default(sig);
        } else if prev.sa_flags & libc::SA_SIGINFO != 0 {
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                std::mem::transmute(action);
            f(sig, info, ctx);
        } else {
            let f: extern "C" fn(libc::c_int) = std::mem::transmute(action);
            f(sig);
        }
    }
}

unsafe fn reset_default(sig: libc::c_int) {
    let mut dfl: libc::sigaction = std::mem::zeroed();
    dfl.sa_sigaction = libc::SIG_DFL;
    libc::sigaction(sig, &dfl, std::ptr::null_mut());
}

/// Installs the `SIGSEGV` handler once per process. It is never removed.
pub fn install_fault_handler() -> Result<()> {
    static INSTALLED: OnceLock<std::result::Result<(), i32>> = OnceLock::new();
    let r = *INSTALLED.get_or_init(|| {
        // SAFETY: we build a valid sigaction and save the previous one before
        // our handler can run.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                guard_handler;
            act.sa_sigaction = handler as *const () as usize;
            act.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
            libc::sigemptyset(&mut act.sa_mask);
            let prev = (*std::ptr::addr_of_mut!(PREVIOUS)).as_mut_ptr();
            if libc::sigaction(libc::SIGSEGV, &act, prev) != 0 {
                return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
            }
            PREVIOUS_SET.store(true, Ordering::Release);
        }
        Ok(())
    });
    r.map_err(|code| Error::Os {
        op: "sigaction",
        code,
    })
}
