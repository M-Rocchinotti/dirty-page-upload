//! [`Tracker`]: backend + policy + coalescing, one `take` per frame.

use crate::backend::Backend;
use crate::policy::{HotCold, HotColdConfig};
use crate::range::{pages_to_ranges, DirtyRange};
use crate::sink::{RegionView, UploadSink};
use crate::{Error, Result};

/// Which pages the backend tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Policy {
    /// Track every page all the time.
    #[default]
    TrackAll,
    /// Untrack pages written in recent frames and copy them whole
    /// (see [`HotColdConfig`]).
    HotCold(HotColdConfig),
}

/// Tracker settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackerConfig {
    /// Page policy.
    pub policy: Policy,
    /// Dirty runs separated by at most this many clean bytes are merged into
    /// one copy. 0 merges only touching pages.
    pub max_gap: usize,
    /// Report every page on the first `take` (the destination starts empty).
    pub initial_full: bool,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        TrackerConfig {
            policy: Policy::TrackAll,
            max_gap: 0,
            initial_full: true,
        }
    }
}

/// Counters for one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameStats {
    /// Frame number, starting at 0.
    pub frame: u64,
    /// Page faults writers took during the frame (guard backends).
    pub faults: u64,
    /// Tracked pages the backend reported written.
    pub dirty_pages: usize,
    /// Pages copied whole because they were hot.
    pub hot_pages: usize,
    /// Pages that turned hot this frame.
    pub promoted: usize,
    /// Pages that turned cold this frame.
    pub demoted: usize,
    /// Copy calls after coalescing.
    pub ranges: usize,
    /// Bytes to copy, merged gaps included.
    pub bytes: usize,
    /// Clean bytes copied only because a gap was merged.
    pub gap_bytes: usize,
}

/// Sums over all frames since the tracker was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Totals {
    /// Frames taken.
    pub frames: u64,
    /// Page faults (guard backends).
    pub faults: u64,
    /// Copy calls.
    pub ranges: u64,
    /// Bytes copied, gaps included.
    pub bytes: u64,
    /// Clean gap bytes copied.
    pub gap_bytes: u64,
}

/// The result of one [`Tracker::take`].
pub struct Frame<'a> {
    /// Sorted, non-overlapping byte ranges to upload.
    pub ranges: &'a [DirtyRange],
    /// Counters for this frame.
    pub stats: FrameStats,
    /// The region, to read the ranges from.
    pub region: RegionView<'a>,
}

/// Reports which byte ranges of a page-aligned region changed since the last
/// [`take`](Tracker::take).
///
/// ```
/// use dirty_page_upload::{CompareMode, HashTracker, Tracker, TrackerConfig};
///
/// let backend = HashTracker::new(64 * 1024, 4096, CompareMode::Hash)?;
/// let mut t = Tracker::new(backend, TrackerConfig { initial_full: false, ..Default::default() });
/// t.write(5000, b"hello")?;
/// let frame = t.take()?;
/// assert_eq!(frame.ranges.len(), 1);
/// assert_eq!((frame.ranges[0].offset, frame.ranges[0].len), (4096, 4096));
/// # Ok::<(), dirty_page_upload::Error>(())
/// ```
pub struct Tracker<B: Backend> {
    backend: B,
    config: TrackerConfig,
    hot_cold: Option<HotCold>,
    frame: u64,
    full_pending: bool,
    dirty: Vec<usize>,
    pages: Vec<usize>,
    ranges: Vec<DirtyRange>,
    totals: Totals,
}

impl<B: Backend> Tracker<B> {
    /// Wraps a backend.
    pub fn new(backend: B, config: TrackerConfig) -> Self {
        let hot_cold = match config.policy {
            Policy::TrackAll => None,
            Policy::HotCold(cfg) => {
                Some(HotCold::new(cfg, backend.page_count(), backend.page_size()))
            }
        };
        Tracker {
            backend,
            config,
            hot_cold,
            frame: 0,
            full_pending: config.initial_full,
            dirty: Vec::new(),
            pages: Vec::new(),
            ranges: Vec::new(),
            totals: Totals::default(),
        }
    }

    /// The backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Start of the region. Writers on other threads write through this
    /// pointer; see the crate docs for the rules.
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.backend.as_ptr()
    }

    /// Size of the region in bytes.
    pub fn len_bytes(&self) -> usize {
        self.backend.len_bytes()
    }

    /// Tracking granularity in bytes.
    pub fn page_size(&self) -> usize {
        self.backend.page_size()
    }

    /// Pages currently hot (copied whole each frame).
    pub fn hot_pages(&self) -> usize {
        self.hot_cold.as_ref().map_or(0, HotCold::hot_count)
    }

    /// Sums since creation.
    pub fn totals(&self) -> Totals {
        self.totals
    }

    /// Makes the next `take` report the whole region (e.g. after the GPU
    /// buffer was recreated).
    pub fn request_full(&mut self) {
        self.full_pending = true;
    }

    /// Copies `data` into the region at `offset`.
    pub fn write(&mut self, offset: usize, data: &[u8]) -> Result<()> {
        self.check(offset, data.len())?;
        // SAFETY: in bounds (checked); `data` cannot alias the region because
        // the region is never handed out as a Rust slice.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.as_mut_ptr().add(offset), data.len())
        };
        Ok(())
    }

    /// Fills `[offset, offset + len)` with `byte`.
    pub fn fill(&mut self, offset: usize, len: usize, byte: u8) -> Result<()> {
        self.check(offset, len)?;
        // SAFETY: in bounds (checked).
        unsafe { std::ptr::write_bytes(self.as_mut_ptr().add(offset), byte, len) };
        Ok(())
    }

    /// Copies region bytes at `offset` into `out`.
    pub fn read(&self, offset: usize, out: &mut [u8]) -> Result<()> {
        self.view().copy_to(DirtyRange::new(offset, out.len()), out)
    }

    /// A read view of the whole region.
    pub fn view(&self) -> RegionView<'_> {
        // SAFETY: the backend keeps the region valid while it is borrowed.
        unsafe { RegionView::new(self.backend.as_ptr(), self.backend.len_bytes()) }
    }

    fn check(&self, offset: usize, len: usize) -> Result<()> {
        match offset.checked_add(len) {
            Some(end) if end <= self.len_bytes() => Ok(()),
            _ => Err(Error::InvalidArgument("range outside the region")),
        }
    }

    /// Ends the frame: returns the ranges changed since the previous `take`
    /// and starts tracking the next frame. Read the ranges' bytes *after* this
    /// returns (the frame's `region` view does that).
    pub fn take(&mut self) -> Result<Frame<'_>> {
        let frame = self.frame;
        self.frame += 1;
        let mut stats = FrameStats {
            frame,
            ..Default::default()
        };

        self.dirty.clear();
        stats.faults = self.backend.collect(&mut self.dirty)?.faults;
        stats.dirty_pages = self.dirty.len();

        self.pages.clear();
        if let Some(hc) = self.hot_cold.as_mut() {
            // Pages hot at the start of the frame are copied whole, including
            // the ones demoted below: they are re-armed first, then copied by
            // the caller, so no write falls between the two.
            stats.hot_pages = hc.hot_count();
            merge_sorted(&self.dirty, hc.hot_pages(), &mut self.pages);
            let step = hc.step(frame, &self.dirty);
            for &p in &step.demote {
                self.backend.set_untracked(p, false)?;
            }
            for &p in &step.promote {
                self.backend.set_untracked(p, true)?;
            }
            stats.promoted = step.promote.len();
            stats.demoted = step.demote.len();
        } else {
            self.pages.extend_from_slice(&self.dirty);
        }

        if std::mem::take(&mut self.full_pending) {
            self.pages.clear();
            self.pages.extend(0..self.backend.page_count());
        }

        let c = pages_to_ranges(
            &self.pages,
            self.backend.page_size(),
            self.config.max_gap,
            &mut self.ranges,
        );
        stats.ranges = c.ranges;
        stats.bytes = c.bytes;
        stats.gap_bytes = c.gap_bytes;

        self.totals.frames += 1;
        self.totals.faults += stats.faults;
        self.totals.ranges += c.ranges as u64;
        self.totals.bytes += c.bytes as u64;
        self.totals.gap_bytes += c.gap_bytes as u64;

        // SAFETY: the backend keeps the region valid while `self` is borrowed.
        let region = unsafe { RegionView::new(self.backend.as_ptr(), self.backend.len_bytes()) };
        Ok(Frame {
            ranges: &self.ranges,
            stats,
            region,
        })
    }

    /// `take` followed by `sink.upload` of the frame's ranges.
    pub fn take_into<S: UploadSink>(&mut self, sink: &mut S) -> Result<FrameStats> {
        let frame = self.take()?;
        sink.upload(&frame.region, frame.ranges)?;
        Ok(frame.stats)
    }
}

/// Merges two sorted page lists into `out` without duplicates.
fn merge_sorted(a: &[usize], b: impl Iterator<Item = usize>, out: &mut Vec<usize>) {
    let mut a = a.iter().copied().peekable();
    let mut b = b.peekable();
    loop {
        let next = match (a.peek(), b.peek()) {
            (Some(&x), Some(&y)) if x < y => a.next(),
            (Some(&x), Some(&y)) if x > y => b.next(),
            (Some(_), Some(_)) => {
                b.next();
                a.next()
            }
            (Some(_), None) => a.next(),
            (None, Some(_)) => b.next(),
            (None, None) => break,
        };
        out.extend(next);
    }
}

#[cfg(test)]
mod tests {
    use super::merge_sorted;

    #[test]
    fn merge_sorted_dedups() {
        let mut out = Vec::new();
        merge_sorted(&[1, 3, 5, 9], [2, 3, 9, 10].into_iter(), &mut out);
        assert_eq!(out, vec![1, 2, 3, 5, 9, 10]);
    }
}
