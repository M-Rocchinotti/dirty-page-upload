//! Track which pages of a CPU buffer changed and upload only those byte
//! ranges to the GPU.
//!
//! Copying a large CPU-written region to the GPU every frame is too slow once
//! the region is hundreds of megabytes. This crate finds the pages written
//! since the last frame, merges them into few copy ranges and hands them to an
//! upload sink.
//!
//! * [`Tracker`] runs one [`take`](Tracker::take) per frame over a
//!   [`Backend`].
//! * Backends: [`WriteWatchTracker`] (Windows `GetWriteWatch`),
//!   [`GuardTracker`] (write-protected pages + fault handler, Windows and
//!   Linux), [`HashTracker`] (portable per-page hash or exact compare, also for
//!   memory you do not own).
//! * [`Policy::HotCold`] stops tracking pages that are written every frame and
//!   copies them whole instead: no fault or hashing cost for them.
//! * [`StagingSink`] packs the dirty bytes into a staging buffer and lists the
//!   buffer copies to issue, independent of the graphics API.
//!
//! ```
//! use dirty_page_upload::{CompareMode, HashTracker, StagingSink, Tracker, TrackerConfig};
//!
//! let backend = HashTracker::new(1 << 20, 4096, CompareMode::Hash)?;
//! let mut tracker = Tracker::new(backend, TrackerConfig::default());
//! let mut sink = StagingSink::new();
//!
//! tracker.take_into(&mut sink)?; // first frame uploads everything
//! tracker.write(10_000, &[1, 2, 3])?;
//! let stats = tracker.take_into(&mut sink)?;
//! assert_eq!((stats.ranges, stats.bytes), (1, 4096));
//! assert_eq!(sink.copies()[0].dst_offset, 8192);
//! # Ok::<(), dirty_page_upload::Error>(())
//! ```
//!
//! # Safety and threading
//!
//! * With [`WriteWatchTracker`] and [`GuardTracker`], writers on other
//!   threads may write through [`Tracker::as_mut_ptr`] at any time. A write
//!   that races with [`Tracker::take`] is reported by that `take` or by the
//!   next one, provided the upload reads the bytes after `take` returns (which
//!   the frame's `region` view and [`Tracker::take_into`] do). Bytes being
//!   written *while* they are copied can be torn; they are copied again next
//!   frame. Synchronize at a frame boundary if you need a consistent snapshot.
//! * With [`HashTracker`], writers must be quiescent while `take` runs: it
//!   reads every tracked page, and a concurrent write is a data race. Write
//!   between takes.
//! * With [`GuardTracker`], only user-mode CPU stores may write the region.
//!   A kernel-mode write (`ReadFile`, `recv`, a driver, another process via
//!   `WriteProcessMemory`) to a protected page does not raise a catchable
//!   fault: the call fails (`ERROR_NOACCESS`, `EFAULT`) or writes partially.
//!   Use [`WriteWatchTracker`] or a bounce buffer for OS or driver writes.
//! * The guard backend installs one process-wide fault handler (a vectored
//!   exception handler on Windows, a `SIGSEGV` handler on Linux). It acts only
//!   on write faults inside regions owned by a live [`GuardTracker`] and passes
//!   every other fault on unchanged. It never locks or allocates.
//! * All `unsafe` blocks carry a `SAFETY:` comment stating why they hold.

#![warn(missing_docs)]

mod bitmap;
mod error;
#[cfg(any(windows, target_os = "linux", target_os = "android"))]
mod guard_registry;
#[cfg(any(windows, target_os = "linux", target_os = "android"))]
mod os;
mod policy;
mod range;
mod sink;
mod tracker;

pub mod backend;

#[cfg(any(windows, target_os = "linux", target_os = "android"))]
pub use backend::GuardTracker;
#[cfg(windows)]
pub use backend::WriteWatchTracker;
pub use backend::{Backend, Collected, CompareMode, HashTracker};
pub use error::{Error, Result};
pub use policy::HotColdConfig;
pub use range::{coalesce, pages_to_ranges, CoalesceStats, DirtyRange};
pub use sink::{BufferCopy, RegionView, StagingSink, UploadSink};
pub use tracker::{Frame, FrameStats, Policy, Totals, Tracker, TrackerConfig};

// Compiles (and runs, unless marked `no_run`) the Rust examples in README.md
// as doctests. Windows only, because the first example uses the write-watch
// backend.
#[cfg(all(doctest, windows))]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

/// The OS page size, or 4096 on platforms without a native backend.
pub fn os_page_size() -> usize {
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    {
        os::page_size()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        4096
    }
}
