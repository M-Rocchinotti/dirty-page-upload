//! Behaviour tests run against every backend available on the platform.

use dirty_page_upload::{
    Backend, CompareMode, HashTracker, HotColdConfig, Policy, StagingSink, Tracker, TrackerConfig,
};

const LEN: usize = 1 << 20;

/// Small deterministic PRNG (xorshift64*), so tests need no dependency.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

type MakeBackend = Box<dyn Fn() -> Box<dyn Backend>>;

/// Every backend the platform offers, as boxed constructors.
fn backends() -> Vec<(&'static str, MakeBackend)> {
    let mut v: Vec<(&'static str, MakeBackend)> = vec![
        (
            "hash",
            Box::new(|| Box::new(HashTracker::new(LEN, 4096, CompareMode::Hash).unwrap())),
        ),
        (
            "compare",
            Box::new(|| Box::new(HashTracker::new(LEN, 4096, CompareMode::Exact).unwrap())),
        ),
    ];
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    v.push((
        "guard",
        Box::new(|| Box::new(dirty_page_upload::GuardTracker::new(LEN).unwrap())),
    ));
    #[cfg(windows)]
    v.push((
        "write-watch",
        Box::new(|| Box::new(dirty_page_upload::WriteWatchTracker::new(LEN).unwrap())),
    ));
    v
}

/// Lets a boxed backend be used where `B: Backend` is required.
struct Dyn(Box<dyn Backend>);
impl Backend for Dyn {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn as_ptr(&self) -> *mut u8 {
        self.0.as_ptr()
    }
    fn len_bytes(&self) -> usize {
        self.0.len_bytes()
    }
    fn page_size(&self) -> usize {
        self.0.page_size()
    }
    fn collect(
        &mut self,
        out: &mut Vec<usize>,
    ) -> dirty_page_upload::Result<dirty_page_upload::Collected> {
        self.0.collect(out)
    }
    fn set_untracked(&mut self, page: usize, untracked: bool) -> dirty_page_upload::Result<()> {
        self.0.set_untracked(page, untracked)
    }
    fn untracked_count(&self) -> usize {
        self.0.untracked_count()
    }
}

fn quiet() -> TrackerConfig {
    TrackerConfig {
        initial_full: false,
        ..Default::default()
    }
}

fn region(t: &Tracker<Dyn>) -> Vec<u8> {
    let mut v = vec![0u8; t.len_bytes()];
    t.read(0, &mut v).unwrap();
    v
}

#[test]
fn every_backend_finds_exactly_the_written_pages() {
    for (name, make) in backends() {
        let mut t = Tracker::new(Dyn(make()), quiet());
        let p = t.page_size();
        assert!(
            t.take().unwrap().ranges.is_empty(),
            "{name}: nothing written yet"
        );

        t.write(0, &[1]).unwrap(); // first byte of page 0
        t.write(3 * p + p - 1, &[2]).unwrap(); // last byte of page 3
        t.write(4 * p, &[3, 3]).unwrap(); // page 4 (adjacent to 3)
        t.write(4 * p + 10, &[4]).unwrap(); // page 4 again
        t.write(LEN - 1, &[5]).unwrap(); // last page
        let f = t.take().unwrap();
        let got: Vec<(usize, usize)> = f.ranges.iter().map(|r| (r.offset, r.len)).collect();
        assert_eq!(got, vec![(0, p), (3 * p, 2 * p), (LEN - p, p)], "{name}");
        assert_eq!(f.stats.dirty_pages, 4, "{name}");

        assert!(
            t.take().unwrap().ranges.is_empty(),
            "{name}: tracking restarts after a take"
        );
        t.write(7 * p + 5, &[9]).unwrap();
        let f = t.take().unwrap();
        assert_eq!(f.ranges.len(), 1, "{name}");
        assert_eq!(f.ranges[0].offset, 7 * p, "{name}");
    }
}

#[test]
fn first_take_and_request_full_report_everything() {
    for (name, make) in backends() {
        let mut t = Tracker::new(Dyn(make()), TrackerConfig::default());
        let f = t.take().unwrap();
        assert_eq!((f.stats.ranges, f.stats.bytes), (1, LEN), "{name}");
        assert!(t.take().unwrap().ranges.is_empty(), "{name}");
        t.request_full();
        assert_eq!(t.take().unwrap().stats.bytes, LEN, "{name}");
    }
}

/// Regression: the Windows kernel reports a write-watch page as written the
/// first time it is touched, even by a read. Reading the whole region for
/// the first upload must not make the next frame re-upload everything.
#[test]
fn reading_the_region_is_not_a_write() {
    for (name, make) in backends() {
        let mut t = Tracker::new(Dyn(make()), TrackerConfig::default());
        let mut sink = StagingSink::new();
        assert_eq!(
            t.take_into(&mut sink).unwrap().bytes,
            LEN,
            "{name}: full first frame"
        );
        let s = t.take_into(&mut sink).unwrap();
        assert_eq!(
            s.bytes, 0,
            "{name}: the full read was reported as {} dirty bytes",
            s.bytes
        );
    }
}

#[test]
fn gap_merging_is_reported_in_stats() {
    for (name, make) in backends() {
        let mut t = Tracker::new(
            Dyn(make()),
            TrackerConfig {
                max_gap: 8192,
                ..quiet()
            },
        );
        let p = t.page_size();
        t.write(0, &[1]).unwrap();
        t.write(3 * p, &[1]).unwrap(); // gap of 2 pages = 8192 bytes: merged
        t.write(10 * p, &[1]).unwrap(); // gap of 6 pages: separate
        let s = t.take().unwrap().stats;
        assert_eq!(
            (s.ranges, s.bytes, s.gap_bytes),
            (2, 5 * p, 2 * p),
            "{name}"
        );
    }
}

/// Random writes over many frames under both policies; a CPU mirror updated
/// only from the uploaded ranges must always equal the region.
#[test]
fn mirror_stays_identical_under_both_policies() {
    let policies = [
        Policy::TrackAll,
        Policy::HotCold(HotColdConfig {
            promote_after: 2,
            hot_frames_min: 2,
            hot_frames_max: 8,
            max_hot_bytes: 64 << 10,
        }),
    ];
    for policy in policies {
        for (name, make) in backends() {
            let mut t = Tracker::new(
                Dyn(make()),
                TrackerConfig {
                    policy,
                    max_gap: 4096,
                    initial_full: true,
                },
            );
            let mut sink = StagingSink::new();
            let mut mirror = vec![0xEEu8; LEN];
            let mut rng = Rng(0x1234_5678_9ABC_DEF1);
            for frame in 0..60u32 {
                // A hot area written every frame, plus scattered writes.
                t.fill(16 * 4096, 3 * 4096, frame as u8).unwrap();
                for _ in 0..rng.below(20) {
                    let off = rng.below(LEN - 8);
                    t.write(off, &rng.next().to_le_bytes()).unwrap();
                }
                t.take_into(&mut sink).unwrap();
                sink.apply_to(&mut mirror).unwrap();
                assert!(
                    mirror == region(&t),
                    "{name} {policy:?}: mirror differs at frame {frame}"
                );
            }
        }
    }
}

#[test]
fn hot_cold_transitions_and_counters() {
    for (name, make) in backends() {
        let cfg = HotColdConfig {
            promote_after: 2,
            hot_frames_min: 3,
            hot_frames_max: 8,
            max_hot_bytes: usize::MAX,
        };
        let mut t = Tracker::new(
            Dyn(make()),
            TrackerConfig {
                policy: Policy::HotCold(cfg),
                ..quiet()
            },
        );
        let p = t.page_size();
        let is_guard = name == "guard";

        // Frames 0-1: page 5 written, still cold (tracked).
        t.write(5 * p, &[1]).unwrap();
        let s = t.take().unwrap().stats;
        assert_eq!(
            (s.dirty_pages, s.hot_pages, s.promoted),
            (1, 0, 0),
            "{name} f0"
        );
        if is_guard {
            assert_eq!(s.faults, 1, "guard: one fault for the first write");
        }
        t.write(5 * p, &[2]).unwrap();
        let s = t.take().unwrap().stats;
        assert_eq!(
            (s.dirty_pages, s.promoted),
            (1, 1),
            "{name} f1: promoted after 2 frames"
        );
        assert_eq!(t.hot_pages(), 1);
        assert_eq!(
            t.backend().untracked_count(),
            1,
            "{name}: hot page untracked"
        );

        // Hot: written, never reported by the backend, copied whole, no fault.
        t.write(5 * p, &[3]).unwrap();
        let f = t.take().unwrap();
        assert_eq!(
            (f.stats.dirty_pages, f.stats.hot_pages, f.stats.faults),
            (0, 1, 0),
            "{name} f2"
        );
        assert_eq!(f.ranges.len(), 1);
        assert_eq!(f.ranges[0].offset, 5 * p);

        // Not written any more: copied whole until the lifetime (3) ends.
        let s = t.take().unwrap().stats; // f3
        assert_eq!((s.hot_pages, s.demoted), (1, 0), "{name} f3");
        let f = t.take().unwrap(); // f4: expires, still copied this frame
        assert_eq!(
            (f.stats.hot_pages, f.stats.demoted, f.ranges.len()),
            (1, 1, 1),
            "{name} f4"
        );
        assert_eq!(t.backend().untracked_count(), 0, "{name}: tracked again");

        // Cold and quiet: nothing to copy.
        let f = t.take().unwrap();
        assert!(f.ranges.is_empty(), "{name} f5");

        // Written right after demotion: bounced, promoted immediately.
        t.write(5 * p, &[4]).unwrap();
        let s = t.take().unwrap().stats;
        assert_eq!((s.dirty_pages, s.promoted), (1, 1), "{name} f6: bounce");
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "android"))]
#[test]
fn guard_regions_are_released_and_reused() {
    // More trackers than registry slots, one after the other.
    for i in 0..200 {
        let mut t = Tracker::new(
            dirty_page_upload::GuardTracker::new(64 << 10).unwrap(),
            quiet(),
        );
        t.write(4096 * (i % 16), &[1]).unwrap();
        assert_eq!(t.take().unwrap().stats.faults, 1);
    }
}
