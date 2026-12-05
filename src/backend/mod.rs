//! Dirty-page backends.
//!
//! A backend owns (or borrows) a page-aligned region and can tell which pages
//! were written since it was last asked. It knows nothing about frames,
//! policies or GPUs; that is the job of [`crate::Tracker`].
//!
//! | backend | platform | cost model |
//! |---|---|---|
//! | [`WriteWatchTracker`] | Windows | the kernel tracks writes; asking walks the queried range |
//! | [`GuardTracker`] | Windows, Linux, Android | one page fault per first write to a page per interval |
//! | [`HashTracker`] | everywhere | hashes (or compares) every tracked page on each collect |

mod hash;
pub use hash::{CompareMode, HashTracker};

#[cfg(any(windows, target_os = "linux", target_os = "android"))]
mod guard;
#[cfg(any(windows, target_os = "linux", target_os = "android"))]
pub use guard::GuardTracker;

#[cfg(windows)]
mod write_watch;
#[cfg(windows)]
pub use write_watch::WriteWatchTracker;

use crate::Result;

/// What a [`Backend::collect`] call observed besides the page list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Collected {
    /// Page faults taken by writers since the previous collect (guard
    /// backends only; 0 for the others).
    pub faults: u64,
}

/// A source of "which pages were written" answers.
///
/// # Contract
///
/// * Page `i` covers bytes `[i * page_size, (i + 1) * page_size)` of the region.
/// * [`collect`](Backend::collect) reports every *tracked* page written since
///   the previous `collect` (or since the page became tracked) and starts a new
///   interval. A write that races with `collect` is reported either by this
///   call or by the next one, never lost, provided the caller reads the page
///   contents *after* `collect` returns.
/// * Untracked pages cost nothing to track and may be omitted from the result.
///   The caller is responsible for them (the hot/cold policy copies them whole).
pub trait Backend {
    /// Short name for reports, e.g. `"write-watch"`.
    fn name(&self) -> &'static str;

    /// Start of the region.
    fn as_ptr(&self) -> *mut u8;

    /// Size of the region in bytes (a multiple of [`page_size`](Backend::page_size)).
    fn len_bytes(&self) -> usize;

    /// Tracking granularity in bytes (a power of two).
    fn page_size(&self) -> usize;

    /// Number of pages in the region.
    fn page_count(&self) -> usize {
        self.len_bytes() / self.page_size()
    }

    /// Appends the indices of the tracked pages written since the previous
    /// call to `out` (sorted, unique) and starts a new interval for them.
    fn collect(&mut self, out: &mut Vec<usize>) -> Result<Collected>;

    /// Stops (`true`) or resumes (`false`) tracking `page`. When tracking
    /// resumes, the new interval starts now: writes made while the page was
    /// untracked are not reported.
    fn set_untracked(&mut self, page: usize, untracked: bool) -> Result<()>;

    /// Number of pages currently untracked.
    fn untracked_count(&self) -> usize;
}
