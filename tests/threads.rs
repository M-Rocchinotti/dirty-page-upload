//! Several writer threads store into the region while the main thread takes
//! frames and uploads into a CPU mirror. After the writers stop, one last
//! frame must bring the mirror to exactly the region's contents: no write may
//! be lost between two takes.

#![cfg(any(windows, target_os = "linux", target_os = "android"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use dirty_page_upload::{Backend, HotColdConfig, Policy, StagingSink, Tracker, TrackerConfig};

const LEN: usize = 4 << 20;
const WRITERS: usize = 4;

#[derive(Clone, Copy)]
struct SendPtr(usize);

fn writer(base: SendPtr, seed: u64, stop: Arc<AtomicBool>, go: Arc<Barrier>) -> u64 {
    go.wait();
    let mut x = seed | 1;
    let mut seq = 0u64;
    while !stop.load(Ordering::Relaxed) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        // Writers mostly hit a small hot area, sometimes anywhere.
        let words = LEN / 8;
        let idx = if x % 4 == 0 {
            (x >> 8) as usize % words
        } else {
            (x >> 8) as usize % 8192
        };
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
    let mut t = Tracker::new(
        backend,
        TrackerConfig {
            policy,
            max_gap: 16 << 10,
            initial_full: true,
        },
    );
    let mut sink = StagingSink::new();
    let mut mirror = vec![0u8; LEN];
    let base = SendPtr(t.as_mut_ptr() as usize);
    let stop = Arc::new(AtomicBool::new(false));
    let go = Arc::new(Barrier::new(WRITERS + 1));

    let handles: Vec<_> = (0..WRITERS as u64)
        .map(|i| {
            let (stop, go) = (stop.clone(), go.clone());
            thread::spawn(move || writer(base, 0x9E37 + i * 0x1F3D, stop, go))
        })
        .collect();

    // Start taking only once every writer runs, and keep going for a minimum
    // time: an optimized build finishes 300 frames in a few milliseconds.
    go.wait();
    let start = Instant::now();
    let mut frames = 0;
    let mut hot_seen = 0;
    while frames < 300 || start.elapsed() < Duration::from_millis(300) {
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
    assert_eq!(
        first_diff, None,
        "{name} {policy:?}: a write was lost ({total_writes} writes, hot max {hot_seen})"
    );
}

fn hot_cold() -> Policy {
    Policy::HotCold(HotColdConfig {
        promote_after: 2,
        hot_frames_min: 4,
        hot_frames_max: 32,
        max_hot_bytes: 1 << 20,
    })
}

#[cfg(windows)]
#[test]
fn write_watch_loses_no_write_under_concurrent_writers() {
    run(
        dirty_page_upload::WriteWatchTracker::new(LEN).unwrap(),
        Policy::TrackAll,
    );
    run(
        dirty_page_upload::WriteWatchTracker::new(LEN).unwrap(),
        hot_cold(),
    );
}

#[test]
fn guard_loses_no_write_under_concurrent_writers() {
    run(
        dirty_page_upload::GuardTracker::new(LEN).unwrap(),
        Policy::TrackAll,
    );
    run(
        dirty_page_upload::GuardTracker::new(LEN).unwrap(),
        hot_cold(),
    );
}

// Stress variant: a small region, writers on random pages all over it and a
// tight take loop with almost no work between takes. This keeps the window
// between a fault and the next `take` open as often as possible, which is
// where a write could slip past both the copy and the next report.

const STRESS_LEN: usize = 1 << 20;
const STRESS_WRITERS: usize = 8;
const STRESS_TIME: Duration = Duration::from_millis(1500);

fn stress_writer(base: SendPtr, seed: u64, stop: Arc<AtomicBool>, go: Arc<Barrier>) -> u64 {
    go.wait();
    let mut x = seed | 1;
    let mut seq = 0u64;
    let words = STRESS_LEN / 8;
    while !stop.load(Ordering::Relaxed) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        seq += 1;
        // SAFETY: index < STRESS_LEN / 8; the region outlives the writer.
        unsafe {
            std::ptr::write_volatile(
                (base.0 as *mut u64).add((x >> 8) as usize % words),
                (seed << 48) | seq,
            )
        };
    }
    seq
}

fn stress<B: Backend>(backend: B, policy: Policy) {
    let name = backend.name();
    let mut t = Tracker::new(
        backend,
        TrackerConfig {
            policy,
            max_gap: 0,
            initial_full: true,
        },
    );
    let mut sink = StagingSink::new();
    let mut mirror = vec![0u8; STRESS_LEN];
    let base = SendPtr(t.as_mut_ptr() as usize);
    let stop = Arc::new(AtomicBool::new(false));
    let go = Arc::new(Barrier::new(STRESS_WRITERS + 1));
    let handles: Vec<_> = (0..STRESS_WRITERS as u64)
        .map(|i| {
            let (stop, go) = (stop.clone(), go.clone());
            thread::spawn(move || stress_writer(base, 0x51ED + i * 0x2F7B, stop, go))
        })
        .collect();

    go.wait();
    let start = Instant::now();
    let mut frames = 0u64;
    while start.elapsed() < STRESS_TIME {
        t.take_into(&mut sink).unwrap();
        sink.apply_to(&mut mirror).unwrap();
        frames += 1;
    }
    stop.store(true, Ordering::Relaxed);
    let total_writes: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();

    t.take_into(&mut sink).unwrap();
    sink.apply_to(&mut mirror).unwrap();
    let mut region = vec![0u8; STRESS_LEN];
    t.read(0, &mut region).unwrap();
    let page = t.page_size();
    let lost = mirror
        .chunks(page)
        .zip(region.chunks(page))
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(
        lost, 0,
        "{name} {policy:?}: {lost} of {} pages lost a write ({frames} frames, {total_writes} writes)",
        STRESS_LEN / page
    );
}

fn stress_hot_cold() -> Policy {
    Policy::HotCold(HotColdConfig {
        promote_after: 2,
        hot_frames_min: 4,
        hot_frames_max: 32,
        max_hot_bytes: 128 << 10,
    })
}

#[test]
fn guard_loses_no_write_in_tight_take_loop() {
    stress(
        dirty_page_upload::GuardTracker::new(STRESS_LEN).unwrap(),
        Policy::TrackAll,
    );
    stress(
        dirty_page_upload::GuardTracker::new(STRESS_LEN).unwrap(),
        stress_hot_cold(),
    );
}

#[cfg(windows)]
#[test]
fn write_watch_loses_no_write_in_tight_take_loop() {
    stress(
        dirty_page_upload::WriteWatchTracker::new(STRESS_LEN).unwrap(),
        Policy::TrackAll,
    );
    stress(
        dirty_page_upload::WriteWatchTracker::new(STRESS_LEN).unwrap(),
        stress_hot_cold(),
    );
}
