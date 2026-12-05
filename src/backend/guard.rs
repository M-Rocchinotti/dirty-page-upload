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
    // Field order matters for drop: fields drop in declaration order, so the
    // registration is removed before `mapping` is unmapped.
    reg: Registration,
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
    /// (`PAGE_WRITECOMBINE`). Writes stream fast, CPU reads are very slow
    /// (about 44 times slower than normal memory in the README benchmark).
    ///
    /// Do not feed such a region to [`Tracker::take_into`](crate::Tracker::take_into),
    /// [`StagingSink`](crate::StagingSink) or [`RegionView::copy_to`](crate::RegionView::copy_to):
    /// they read the dirty bytes on the CPU every frame, which is exactly the
    /// slow path. It is only useful when the memory itself is what the GPU
    /// reads (for example a mapped upload heap you write once per frame) and
    /// you use [`Tracker::take`](crate::Tracker::take) only for the list of
    /// dirty ranges, never for the bytes.
    #[cfg(windows)]
    pub fn new_write_combined(len: usize) -> Result<Self> {
        Self::with_options(
            len,
            AllocOptions {
                write_combined: true,
                ..Default::default()
            },
        )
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
        // protect, and by then the handler can find the region. If the
        // protect fails, `reg` is dropped (unregistered) before `mapping` is
        // unmapped, because locals drop in reverse order of declaration.
        mapping.protect(0, len, true)?;
        Ok(GuardTracker {
            reg,
            mapping,
            page_size,
            untracked: Bitmap::new(len / page_size),
        })
    }

    fn state(&self) -> &GuardState {
        self.reg.state()
    }

    /// Sets the dirty bit of `page` again, so a later collect reports it.
    fn remark(&self, page: usize) {
        self.state().dirty[page / 64].fetch_or(1u64 << (page % 64), SeqCst);
    }

    /// Re-protects a run of pages.
    fn protect_run(&self, first: usize, count: usize) -> Result<()> {
        self.mapping
            .protect(first * self.page_size, count * self.page_size, true)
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
        // bit again for the next collect. This relies on the handler making
        // the page writable *before* it sets the bit: a page that is writable
        // with its bit at 0 would never be reported again.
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
            if let Err(e) = self.protect_run(first, n) {
                // The caller gets no page list, so none of these pages will
                // be copied. Mark them all dirty again so the next collect
                // reports them (and retries the protect).
                for &page in &out[start..] {
                    self.remark(page);
                }
                out.truncate(start);
                st.faults.fetch_add(faults, SeqCst);
                return Err(e);
            }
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
        let result = if untracked {
            self.mapping
                .protect(page * self.page_size, self.page_size, false)
        } else {
            // Clear a stale bit first, then protect (same order as collect).
            let st = self.state();
            st.dirty[page / 64].fetch_and(!(1u64 << (page % 64)), SeqCst);
            let r = self.protect_run(page, 1);
            if r.is_err() {
                // The page may still be writable; keep it reported.
                self.remark(page);
            }
            r
        };
        if result.is_err() {
            // Keep the bitmap in step with the page protection.
            self.untracked.set(page, !untracked);
        }
        result
    }

    fn untracked_count(&self) -> usize {
        self.untracked.count()
    }
}
