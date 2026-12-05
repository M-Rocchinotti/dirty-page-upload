//! Thin wrappers over the Win32 memory API.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::Memory::{
    GetWriteWatch, ResetWriteWatch, VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT,
    MEM_RELEASE, MEM_RESERVE, PAGE_PROTECTION_FLAGS, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOMBINE, VIRTUAL_ALLOCATION_TYPE,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

use crate::error::{Error, Result};

// Documented Win32 values (winnt.h / memoryapi.h) that windows-sys 0.59 does
// not export.
const MEM_WRITE_WATCH: VIRTUAL_ALLOCATION_TYPE = 0x0020_0000;
const WRITE_WATCH_FLAG_RESET: u32 = 0x01;

const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

/// The OS page size (4 KiB on x86-64 Windows).
pub fn page_size() -> usize {
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        // SAFETY: GetSystemInfo only writes into the struct we pass.
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        unsafe { GetSystemInfo(&mut info) };
        info.dwPageSize as usize
    })
}

/// How a [`Mapping`] is allocated.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllocOptions {
    /// Allocate with `MEM_WRITE_WATCH` so the kernel tracks writes.
    pub write_watch: bool,
    /// Allocate write-combined (`PAGE_WRITECOMBINE`) memory.
    pub write_combined: bool,
}

/// An owned `VirtualAlloc` allocation, freed on drop.
#[derive(Debug)]
pub struct Mapping {
    ptr: *mut u8,
    len: usize,
    modifiers: PAGE_PROTECTION_FLAGS,
}

// SAFETY: the mapping is plain memory; ownership can move between threads.
unsafe impl Send for Mapping {}

impl Mapping {
    /// Reserves and commits `len` bytes (a multiple of the page size), zeroed.
    pub fn new(len: usize, opts: AllocOptions) -> Result<Self> {
        let mut kind = MEM_RESERVE | MEM_COMMIT;
        if opts.write_watch {
            kind |= MEM_WRITE_WATCH;
        }
        let modifiers = if opts.write_combined {
            PAGE_WRITECOMBINE
        } else {
            0
        };
        // SAFETY: a fresh allocation at a system-chosen address.
        let ptr = unsafe { VirtualAlloc(std::ptr::null(), len, kind, PAGE_READWRITE | modifiers) };
        if ptr.is_null() {
            return Err(Error::last_os("VirtualAlloc"));
        }
        Ok(Mapping {
            ptr: ptr.cast(),
            len,
            modifiers,
        })
    }

    pub fn ptr(&self) -> *mut u8 {
        self.ptr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Makes `[offset, offset + len)` read-only (`true`) or read-write.
    /// Keeps the write-combine modifier the mapping was created with.
    pub fn protect(&self, offset: usize, len: usize, read_only: bool) -> Result<()> {
        debug_assert!(offset + len <= self.len);
        let base = if read_only {
            PAGE_READONLY
        } else {
            PAGE_READWRITE
        };
        let mut old = 0;
        // SAFETY: the range lies inside our own committed allocation.
        let ok = unsafe {
            VirtualProtect(
                self.ptr.add(offset).cast(),
                len,
                base | self.modifiers,
                &mut old,
            )
        };
        if ok == 0 {
            return Err(Error::last_os("VirtualProtect"));
        }
        Ok(())
    }

    /// Asks the kernel which pages in `[offset, offset + len)` were written
    /// since the last reset, and resets them. Writes the page addresses into
    /// `buf` and returns how many there are. `buf` must hold at least
    /// `len / page_size` entries so a single call is always complete.
    pub fn take_write_watch(
        &self,
        offset: usize,
        len: usize,
        buf: &mut [*mut c_void],
    ) -> Result<usize> {
        debug_assert!(buf.len() >= len / page_size());
        let mut count = buf.len();
        let mut granularity = 0u32;
        // SAFETY: the range lies inside a MEM_WRITE_WATCH allocation we own and
        // `buf` has room for `count` addresses.
        let rc = unsafe {
            GetWriteWatch(
                WRITE_WATCH_FLAG_RESET,
                self.ptr.add(offset).cast(),
                len,
                buf.as_mut_ptr(),
                &mut count,
                &mut granularity,
            )
        };
        if rc != 0 {
            return Err(Error::last_os("GetWriteWatch"));
        }
        Ok(count)
    }

    /// Clears the kernel's written state for `[offset, offset + len)`.
    pub fn reset_write_watch(&self, offset: usize, len: usize) -> Result<()> {
        // SAFETY: the range lies inside a MEM_WRITE_WATCH allocation we own.
        let rc = unsafe { ResetWriteWatch(self.ptr.add(offset).cast(), len) };
        if rc != 0 {
            return Err(Error::last_os("ResetWriteWatch"));
        }
        Ok(())
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: we own the allocation and nothing references it after drop.
        unsafe { VirtualFree(self.ptr.cast(), 0, MEM_RELEASE) };
    }
}

/// Protection modifiers (e.g. `PAGE_WRITECOMBINE`) of a mapping, to register
/// with the guard registry so the handler keeps them.
impl Mapping {
    pub fn modifiers(&self) -> u32 {
        self.modifiers
    }
}

/// Makes one page of a guard region writable again from inside the handler.
/// `modifiers` are the mapping's protection modifiers.
fn unprotect_page(page: usize, size: usize, modifiers: u32) -> bool {
    let mut old = 0;
    // SAFETY: called only for pages of a region in the guard registry, which
    // stays mapped while the handler runs (see `guard_registry`).
    unsafe {
        VirtualProtect(
            page as *const c_void,
            size,
            PAGE_READWRITE | modifiers,
            &mut old,
        ) != 0
    }
}

/// The vectored exception handler. It only acts on write faults whose address
/// lies in a region registered in [`crate::guard_registry`]; everything else is
/// passed on unchanged.
unsafe extern "system" fn guard_handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the OS passes valid exception pointers to a vectored handler.
    let rec = unsafe { &*(*info).ExceptionRecord };
    if rec.ExceptionCode != EXCEPTION_ACCESS_VIOLATION || rec.NumberParameters < 2 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    // ExceptionInformation[0]: 0 = read, 1 = write, 8 = execute.
    if rec.ExceptionInformation[0] != 1 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let addr = rec.ExceptionInformation[1];
    if crate::guard_registry::handle_write_fault(addr, unprotect_page) {
        EXCEPTION_CONTINUE_EXECUTION
    } else {
        EXCEPTION_CONTINUE_SEARCH
    }
}

/// Installs the guard exception handler once per process. It is never
/// removed; with no registered regions it passes every exception on.
pub fn install_fault_handler() -> Result<()> {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    let ok = *INSTALLED.get_or_init(|| {
        // SAFETY: `guard_handler` has the required signature and is 'static.
        let h = unsafe { AddVectoredExceptionHandler(1, Some(guard_handler)) };
        !h.is_null()
    });
    if ok {
        Ok(())
    } else {
        Err(Error::Os {
            op: "AddVectoredExceptionHandler",
            code: 0,
        })
    }
}
