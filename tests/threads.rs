//! Several writer threads store into the region while the main thread takes
//! frames and uploads into a CPU mirror. After the writers stop, one last
//! frame must bring the mirror to exactly the region's contents: no write may
//! be lost between two takes.

#![cfg(any(windows, target_os = "linux", target_os = "android"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use dirty_page_upload::{Backend, HotColdConfig, Policy, StagingSink, Tracker, TrackerConfig};

const LEN: usize = 4 << 20;
const WRITERS: usize = 4;

#[derive(Clone, Copy)]
struct SendPtr(usize);

fn writer(base: SendPtr, seed: u64, stop: Arc<AtomicBool>) -> u64 {
    let mut x = seed | 1;
    let mut seq = 0u64;
    while !stop.load(Ordering::Relaxed) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        // Writers mostly hit a small hot area, sometimes anywhere.
        let words = LEN / 8;
        let idx = if x % 4 == 0 { (x >> 8) as usize % words } else { (x >> 8) as usize % 8192 };
        seq += 1;
        let value = (seed << 48) | seq;
        // SAFETY: idx < LEN / 8 and the region outlives the writer (joined
        // before the tracker is dropped). Each u64 store is a single aligned
        // write, so the mirror never sees a half value at the end.
        unsafe { std::ptr::write_volatile((base.0 as *mut u64).add(idx), value) };
    }
    seq
}

fn run<B: Backend>(backend: B, policy: Policy) {
    let name = backend.name();
    let mut t = Tracker::new(backend, TrackerConfig { policy, max_gap: 16 << 10, initial_full: true });
    let mut sink = StagingSink::new();
    let mut mirror = vec![0u8; LEN];
    let base = SendPtr(t.as_mut_ptr() as usize);
    let stop = Arc::new(AtomicBool::new(false));

    let handles: Vec<_> = (0..WRITERS as u64)
        .map(|i| {
            let stop = stop.clone();
            thread::spawn(move || writer(base, 0x9E37 + i * 0x1F3D, stop))
        })
        .collect();

    let mut frames = 0;
    let mut hot_seen = 0;
    while frames < 300 {
        let s = t.take_into(&mut sink).unwrap();
        sink.apply_to(&mut mirror).unwrap();
        hot_seen = hot_seen.max(s.hot_pages);
        frames += 1;
    }
    stop.store(true, Ordering::Relaxed);
    let total_writes: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(total_writes > 1000, "{name}: writers made progress");

    t.take_into(&mut sink).unwrap();
    sink.apply_to(&mut mirror).unwrap();
    let mut region = vec![0u8; LEN];
    t.read(0, &mut region).unwrap();
    let first_diff = mirror.iter().zip(&region).position(|(a, b)| a != b);
    assert_eq!(first_diff, None, "{name} {policy:?}: a write was lost ({total_writes} writes, hot max {hot_seen})");
}

fn hot_cold() -> Policy {
    Policy::HotCold(HotColdConfig { promote_after: 2, hot_frames_min: 4, hot_frames_max: 32, max_hot_bytes: 1 << 20 })
}

#[cfg(windows)]
#[test]
fn write_watch_loses_no_write_under_concurrent_writers() {
    run(dirty_page_upload::WriteWatchTracker::new(LEN).unwrap(), Policy::TrackAll);
    run(dirty_page_upload::WriteWatchTracker::new(LEN).unwrap(), hot_cold());
}

#[test]
fn guard_loses_no_write_under_concurrent_writers() {
    run(dirty_page_upload::GuardTracker::new(LEN).unwrap(), Policy::TrackAll);
    run(dirty_page_upload::GuardTracker::new(LEN).unwrap(), hot_cold());
}
