//! Windows write-watch backend: the region is allocated with
//! `MEM_WRITE_WATCH`, the kernel notes every written page, and `collect` asks
//! with `GetWriteWatch(WRITE_WATCH_FLAG_RESET)`.
//!
//! Writers pay nothing. The asker pays per byte *walked*, not per page found,
//! so `collect` only queries runs of tracked pages: untracked (hot) pages are
//! skipped unless they sit in a short gap between tracked runs, where one
//! wider query is cheaper than two calls.

use std::ffi::c_void;

use crate::backend::{Backend, Collected};
use crate::bitmap::Bitmap;
use crate::os::{self, AllocOptions, Mapping};
use crate::{Error, Result};

/// Untracked gaps up to this many pages are queried anyway (and their results
/// dropped) instead of splitting the query.
const JOIN_GAP_PAGES: usize = 16;

/// Dirty tracking through the Windows kernel's write watch.
pub struct WriteWatchTracker {
    mapping: Mapping,
    page_size: usize,
    untracked: Bitmap,
    buf: Vec<*mut c_void>,
    queries: u64,
}

// SAFETY: `buf` only holds addresses as scratch data; nothing is shared.
unsafe impl Send for WriteWatchTracker {}

impl WriteWatchTracker {
    /// Allocates `len` bytes (rounded up to whole pages), zeroed, with every
    /// page tracked. Every page is touched once, so the whole region is
    /// backed by physical memory from the start.
    pub fn new(len: usize) -> Result<Self> {
        Self::with_options(len, false)
    }

    /// Like [`new`](Self::new) but write-combined (`PAGE_WRITECOMBINE`).
    /// Writes stream fast, CPU reads are very slow (about 44 times slower
    /// than normal memory in the README benchmark).
    ///
    /// Do not feed such a region to [`Tracker::take_into`](crate::Tracker::take_into),
    /// [`StagingSink`](crate::StagingSink) or [`RegionView::copy_to`](crate::RegionView::copy_to):
    /// they read the dirty bytes on the CPU every frame, which is exactly the
    /// slow path. It is only useful when the memory itself is what the GPU
    /// reads and you use [`Tracker::take`](crate::Tracker::take) only for the
    /// list of dirty ranges, never for the bytes.
    pub fn new_write_combined(len: usize) -> Result<Self> {
        Self::with_options(len, true)
    }

    fn with_options(len: usize, write_combined: bool) -> Result<Self> {
        if len == 0 {
            return Err(Error::InvalidArgument("len must be > 0"));
        }
        let page_size = os::page_size();
        let len = os::round_to_pages(len, page_size);
        let mapping = Mapping::new(
            len,
            AllocOptions {
                write_watch: true,
                write_combined,
            },
        )?;
        let pages = len / page_size;
        // The kernel reports a page as written the first time it is touched,
        // even by a read, because it zero-fills it then. Touch every page now
        // and reset, so the first frames report only real writes.
        for p in 0..pages {
            // SAFETY: inside our committed, readable allocation.
            unsafe { std::ptr::read_volatile(mapping.ptr().add(p * page_size)) };
        }
        mapping.reset_write_watch(0, len)?;
        Ok(WriteWatchTracker {
            mapping,
            page_size,
            untracked: Bitmap::new(pages),
            buf: vec![std::ptr::null_mut(); pages],
            queries: 0,
        })
    }

    /// Total `GetWriteWatch` calls made so far.
    pub fn queries(&self) -> u64 {
        self.queries
    }

    /// Runs of pages to query: tracked pages, joined over short untracked gaps.
    fn query_runs(&self) -> Vec<(usize, usize)> {
        let pages = self.page_count();
        if self.untracked.count() == 0 {
            return vec![(0, pages)];
        }
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut p = 0;
        while p < pages {
            let start = self.untracked.next(p, false, pages);
            if start == pages {
                break;
            }
            p = self.untracked.next(start, true, pages);
            match runs.last_mut() {
                Some((_, end)) if start - *end <= JOIN_GAP_PAGES => *end = p,
                _ => runs.push((start, p)),
            }
        }
        runs
    }
}

impl Backend for WriteWatchTracker {
    fn name(&self) -> &'static str {
        "write-watch"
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
        let base = self.mapping.ptr() as usize;
        for (first, end) in self.query_runs() {
            let n = self.mapping.take_write_watch(
                first * self.page_size,
                (end - first) * self.page_size,
                &mut self.buf,
            )?;
            self.queries += 1;
            let start = out.len();
            for &addr in &self.buf[..n] {
                let page = (addr as usize - base) / self.page_size;
                if !self.untracked.get(page) {
                    out.push(page);
                }
            }
            // The kernel returns addresses in ascending order; keep the
            // contract even if that ever changes.
            if !out[start..].windows(2).all(|w| w[0] < w[1]) {
                out[start..].sort_unstable();
            }
        }
        Ok(Collected::default())
    }

    fn set_untracked(&mut self, page: usize, untracked: bool) -> Result<()> {
        if page >= self.page_count() {
            return Err(Error::InvalidArgument("page out of range"));
        }
        if self.untracked.set(page, untracked) == untracked {
            return Ok(());
        }
        if !untracked {
            // The new interval starts now.
            self.mapping
                .reset_write_watch(page * self.page_size, self.page_size)?;
        }
        Ok(())
    }

    fn untracked_count(&self) -> usize {
        self.untracked.count()
    }
}
