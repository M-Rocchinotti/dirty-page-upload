//! Portable backend: remember a hash (or a full copy) of every tracked page and
//! compare on each `collect`.
//!
//! It needs no OS support and no control over the allocation, so it also works
//! on memory you do not own (a mapped file, a buffer another library hands
//! you). It is the slowest backend: every tracked page is read on every
//! collect. Untracked (hot) pages are skipped, which is where the hot/cold
//! policy saves the most here.

use crate::backend::{Backend, Collected};
use crate::bitmap::Bitmap;
use crate::{Error, Result};

/// How [`HashTracker`] decides that a page changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompareMode {
    /// Keep a 64-bit hash per page (8 bytes per page of extra memory). Any
    /// change to a single 8-byte word is always detected; changes spread over
    /// several words are missed with probability about 2^-64.
    #[default]
    Hash,
    /// Keep a full shadow copy and compare bytes. Exact, but doubles memory.
    Exact,
}

enum Storage {
    Owned(#[allow(dead_code)] Vec<u64>),
    Borrowed,
}

/// Dirty tracking by hashing or comparing page contents.
///
/// Unlike the write-watch and guard backends, this one reads every tracked
/// page during [`Backend::collect`], so writers must be quiescent while
/// [`Tracker::take`](crate::Tracker::take) runs (see [`HashTracker::from_raw`]).
pub struct HashTracker {
    _storage: Storage,
    ptr: *mut u8,
    len: usize,
    page_size: usize,
    mode: CompareMode,
    hashes: Vec<u64>,
    shadow: Vec<u8>,
    untracked: Bitmap,
}

// SAFETY: the tracker owns its storage, or the caller of `from_raw` promised
// the memory stays valid; the tracker itself does not share the pointer.
unsafe impl Send for HashTracker {}

impl HashTracker {
    /// Allocates `len` bytes (rounded up to whole pages), zeroed. `page_size`
    /// must be a power of two and at least 8.
    pub fn new(len: usize, page_size: usize, mode: CompareMode) -> Result<Self> {
        check_page_size(page_size)?;
        if len == 0 {
            return Err(Error::InvalidArgument("len must be > 0"));
        }
        let len = len.div_ceil(page_size) * page_size;
        let mut words = vec![0u64; len / 8];
        let ptr = words.as_mut_ptr().cast::<u8>();
        let mut t = HashTracker::build(Storage::Owned(words), ptr, len, page_size, mode);
        t.rebaseline_all();
        Ok(t)
    }

    /// Tracks memory the tracker does not own.
    ///
    /// # Safety
    ///
    /// * `ptr` must be valid for reads and writes of `len` bytes, 8-byte
    ///   aligned, for the whole lifetime of the tracker.
    /// * `len` must be a non-zero multiple of `page_size`.
    /// * No other code (thread, process, device or the OS) may write to the
    ///   memory while this function, [`Backend::collect`] or
    ///   [`Tracker::take`](crate::Tracker::take) runs. Those calls read the
    ///   pages through shared slices, and a concurrent write would be a data
    ///   race (undefined behaviour), not just a torn value. Writes between
    ///   those calls are fine; synchronize writers with `take` at a frame
    ///   boundary.
    pub unsafe fn from_raw(
        ptr: *mut u8,
        len: usize,
        page_size: usize,
        mode: CompareMode,
    ) -> Result<Self> {
        check_page_size(page_size)?;
        if ptr.is_null() || (ptr as usize) % 8 != 0 {
            return Err(Error::InvalidArgument(
                "ptr must be non-null and 8-byte aligned",
            ));
        }
        if len == 0 || len % page_size != 0 {
            return Err(Error::InvalidArgument(
                "len must be a non-zero multiple of page_size",
            ));
        }
        let mut t = HashTracker::build(Storage::Borrowed, ptr, len, page_size, mode);
        t.rebaseline_all();
        Ok(t)
    }

    fn build(
        storage: Storage,
        ptr: *mut u8,
        len: usize,
        page_size: usize,
        mode: CompareMode,
    ) -> Self {
        let pages = len / page_size;
        HashTracker {
            _storage: storage,
            ptr,
            len,
            page_size,
            mode,
            hashes: match mode {
                CompareMode::Hash => vec![0; pages],
                CompareMode::Exact => Vec::new(),
            },
            shadow: match mode {
                CompareMode::Hash => Vec::new(),
                CompareMode::Exact => vec![0; len],
            },
            untracked: Bitmap::new(pages),
        }
    }

    /// The current contents of `page` as 8-byte words.
    fn page_words(&self, page: usize) -> &[u64] {
        // SAFETY: the region is valid, 8-byte aligned and page_size is a
        // multiple of 8 (checked at construction).
        unsafe {
            std::slice::from_raw_parts(
                self.ptr.add(page * self.page_size).cast::<u64>(),
                self.page_size / 8,
            )
        }
    }

    /// Records the current contents of `page` as its baseline. Returns
    /// whether they differ from the previous baseline.
    fn rebaseline(&mut self, page: usize) -> bool {
        match self.mode {
            CompareMode::Hash => {
                let h = hash_words(self.page_words(page));
                let changed = self.hashes[page] != h;
                self.hashes[page] = h;
                changed
            }
            CompareMode::Exact => {
                let off = page * self.page_size;
                // SAFETY: as in `page_words`.
                let cur = unsafe { std::slice::from_raw_parts(self.ptr.add(off), self.page_size) };
                let old = &mut self.shadow[off..off + self.page_size];
                if old == cur {
                    false
                } else {
                    old.copy_from_slice(cur);
                    true
                }
            }
        }
    }

    fn rebaseline_all(&mut self) {
        for p in 0..self.page_count() {
            self.rebaseline(p);
        }
    }
}

fn check_page_size(page_size: usize) -> Result<()> {
    if !page_size.is_power_of_two() || page_size < 8 {
        return Err(Error::InvalidArgument(
            "page_size must be a power of two >= 8",
        ));
    }
    Ok(())
}

/// A 64-bit hash of a page, four independent lanes for instruction-level
/// parallelism. Each step `h = rotl((h ^ w) * K, 29)` is a bijection in both
/// `h` and `w`, so changing any single word always changes the result.
fn hash_words(words: &[u64]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    #[inline(always)]
    fn step(h: u64, w: u64) -> u64 {
        (h ^ w).wrapping_mul(K).rotate_left(29)
    }
    let mut lanes = [
        0x243F_6A88_85A3_08D3u64,
        0x1319_8A2E_0370_7344,
        0xA409_3822_299F_31D0,
        0x082E_FA98_EC4E_6C89,
    ];
    let mut chunks = words.chunks_exact(4);
    for c in &mut chunks {
        lanes[0] = step(lanes[0], c[0]);
        lanes[1] = step(lanes[1], c[1]);
        lanes[2] = step(lanes[2], c[2]);
        lanes[3] = step(lanes[3], c[3]);
    }
    for (i, &w) in chunks.remainder().iter().enumerate() {
        lanes[i] = step(lanes[i], w);
    }
    // Combining with `step` keeps it a bijection in every lane.
    let h = step(step(step(lanes[0], lanes[1]), lanes[2]), lanes[3]);
    step(h, words.len() as u64)
}

impl Backend for HashTracker {
    fn name(&self) -> &'static str {
        match self.mode {
            CompareMode::Hash => "hash",
            CompareMode::Exact => "compare",
        }
    }

    fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    fn len_bytes(&self) -> usize {
        self.len
    }

    fn page_size(&self) -> usize {
        self.page_size
    }

    fn collect(&mut self, out: &mut Vec<usize>) -> Result<Collected> {
        let pages = self.page_count();
        let mut p = 0;
        while p < pages {
            p = self.untracked.next(p, false, pages);
            if p == pages {
                break;
            }
            if self.rebaseline(p) {
                out.push(p);
            }
            p += 1;
        }
        Ok(Collected::default())
    }

    fn set_untracked(&mut self, page: usize, untracked: bool) -> Result<()> {
        if page >= self.page_count() {
            return Err(Error::InvalidArgument("page out of range"));
        }
        if self.untracked.set(page, untracked) != untracked && !untracked {
            // The new interval starts now.
            self.rebaseline(page);
        }
        Ok(())
    }

    fn untracked_count(&self) -> usize {
        self.untracked.count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_word_change_always_changes_hash() {
        let base = vec![0u64; 512];
        let h0 = hash_words(&base);
        for i in [0, 1, 2, 3, 255, 508, 511] {
            for v in [1u64, 1 << 63, u64::MAX] {
                let mut w = base.clone();
                w[i] = v;
                assert_ne!(hash_words(&w), h0, "word {i} value {v:#x}");
            }
        }
    }

    #[test]
    fn swapping_words_between_lanes_changes_hash() {
        let mut a = vec![0u64; 8];
        a[0] = 1;
        let mut b = vec![0u64; 8];
        b[1] = 1;
        assert_ne!(hash_words(&a), hash_words(&b));
    }

    #[test]
    fn rejects_bad_arguments() {
        assert!(HashTracker::new(4096, 3, CompareMode::Hash).is_err());
        assert!(HashTracker::new(0, 4096, CompareMode::Hash).is_err());
        let mut buf = vec![0u64; 1024];
        // SAFETY: deliberately misaligned / wrong length; rejected before use.
        unsafe {
            let p = buf.as_mut_ptr().cast::<u8>();
            assert!(HashTracker::from_raw(p.add(1), 4096, 4096, CompareMode::Hash).is_err());
            assert!(HashTracker::from_raw(p, 4000, 4096, CompareMode::Hash).is_err());
        }
    }
}
