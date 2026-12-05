//! Guard-page backend: tracked pages are read-only; the first write to a page
//! faults, the process-wide handler marks the page dirty and makes it
//! writable, and the write is retried. `collect` re-protects the written pages.
//!
//! Windows uses `VirtualProtect` and a vectored exception handler, Linux and
//! Android use `mprotect` and a `SIGSEGV` handler. Each fault costs a kernel
//! round trip (several microseconds), so pages written every frame should be
//! untracked, which is what the hot/cold policy does.

use std::sync::atomic::Ordering::SeqCst;

use crate::backend::{Backend, Collected};
use crate::bitmap::Bitmap;
use crate::guard_registry::{self, GuardState, Registration};
use crate::os::{self, AllocOptions, Mapping};
use crate::{Error, Result};

/// Dirty tracking by write-protecting pages and catching the faults.
pub struct GuardTracker {
    // Field order matters for drop: the registration is removed in `Drop`
    // before `mapping` is unmapped.
    reg: Option<Registration>,
    mapping: Mapping,
    page_size: usize,
    untracked: Bitmap,
}

impl GuardTracker {
    /// Allocates `len` bytes (rounded up to whole pages), zeroed, with every
    /// page tracked.
    pub fn new(len: usize) -> Result<Self> {
        Self::with_options(len, AllocOptions::default())
    }

    /// Like [`new`](Self::new) but the memory is write-combined
    /// (`PAGE_WRITECOMBINE`). Writes stream fast, CPU reads are very slow.
    #[cfg(windows)]
    pub fn new_write_combined(len: usize) -> Result<Self> {
        Self::with_options(len, AllocOptions { write_combined: true, ..Default::default() })
    }

    fn with_options(len: usize, opts: AllocOptions) -> Result<Self> {
        if len == 0 {
            return Err(Error::InvalidArgument("len must be > 0"));
        }
        os::install_fault_handler()?;
        let page_size = os::page_size();
        let len = os::round_to_pages(len, page_size);
        let mapping = Mapping::new(len, opts)?;
        let state = GuardState::new(mapping.ptr() as usize, len, page_size, mapping.modifiers());
        let reg = guard_registry::register(state)?;
        // Register first, then protect: a fault can only happen after the
        // protect, and by then the handler can find the region.
        mapping.protect(0, len, true)?;
        Ok(GuardTracker { reg: Some(reg), mapping, page_size, untracked: Bitmap::new(len / page_size) })
    }

    fn state(&self) -> &GuardState {
        self.reg.as_ref().expect("registered until drop").state()
    }

    /// Re-protects a run of pages.
    fn protect_run(&self, first: usize, count: usize) -> Result<()> {
        self.mapping.protect(first * self.page_size, count * self.page_size, true)
    }
}

impl Backend for GuardTracker {
    fn name(&self) -> &'static str {
        "guard"
    }

    fn as_ptr(&self) -> *mut u8 {
        self.mapping.ptr()
    }

    fn len_bytes(&self) -> usize {
        self.mapping.len()
    }

    fn page_size(&self) -> usize {
        self.page_size
    }

    fn collect(&mut self, out: &mut Vec<usize>) -> Result<Collected> {
        let st = self.state();
        let faults = st.faults.swap(0, SeqCst);
        let start = out.len();
        // Order per page: clear the bit, then re-protect. A write between the
        // two does not fault, but it is older than the caller's copy, which
        // runs after we return. A write after the protect faults and sets the
        // bit again for the next collect.
        for (w, word) in st.dirty.iter().enumerate() {
            let mut bits = word.swap(0, SeqCst);
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let page = w * 64 + b;
                // A fault that raced with a promotion can mark an untracked
                // page; it is copied whole anyway and must stay writable.
                if !self.untracked.get(page) {
                    out.push(page);
                }
            }
        }
        // Re-protect in runs to keep the number of syscalls low.
        let mut i = start;
        while i < out.len() {
            let first = out[i];
            let mut n = 1;
            while i + n < out.len() && out[i + n] == first + n {
                n += 1;
            }
            self.protect_run(first, n)?;
            i += n;
        }
        Ok(Collected { faults })
    }

    fn set_untracked(&mut self, page: usize, untracked: bool) -> Result<()> {
        if page >= self.page_count() {
            return Err(Error::InvalidArgument("page out of range"));
        }
        if self.untracked.set(page, untracked) == untracked {
            return Ok(());
        }
        if untracked {
            self.mapping.protect(page * self.page_size, self.page_size, false)
        } else {
            // Clear a stale bit first, then protect (same order as collect).
            let st = self.state();
            st.dirty[page / 64].fetch_and(!(1u64 << (page % 64)), SeqCst);
            self.protect_run(page, 1)
        }
    }

    fn untracked_count(&self) -> usize {
        self.untracked.count()
    }
}

impl Drop for GuardTracker {
    fn drop(&mut self) {
        if let Some(reg) = self.reg.take() {
            guard_registry::unregister(reg);
        }
        // `mapping` is unmapped after this, when no handler can reach it.
    }
}
