//! Measures the backends and the hot/cold policy on this machine.
//!
//! Run with: `cargo run --release --example bench`
//! Optional: `cargo run --release --example bench -- <region MiB> <frames>`
//!
//! Output is Markdown tables. All numbers are wall-clock medians over the
//! measured frames (a warm-up frame is skipped).

use std::time::Instant;

use dirty_page_upload::{
    Backend, CompareMode, HashTracker, HotColdConfig, Policy, StagingSink, Tracker, TrackerConfig,
};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// Per-frame medians of one run.
#[derive(Default)]
struct Run {
    write_ms: f64,
    take_ms: f64,
    upload_ms: f64,
    faults: f64,
    ranges: f64,
    mib: f64,
    hot: f64,
}

impl Run {
    fn total(&self) -> f64 {
        self.write_ms + self.take_ms + self.upload_ms
    }
}

/// Writes one byte into `pages` (a fresh value each frame), then takes and
/// uploads. `hot` pages are written every frame, `cold_per_frame` random
/// other pages once.
fn run<B: Backend>(
    backend: B,
    policy: Policy,
    hot: usize,
    cold_per_frame: usize,
    frames: usize,
) -> Run {
    let page = backend.page_size();
    let pages = backend.page_count();
    let mut t = Tracker::new(
        backend,
        TrackerConfig {
            policy,
            max_gap: 0,
            initial_full: false,
        },
    );
    let mut sink = StagingSink::new();
    let mut rng = Rng(0x5EED_1234_ABCD_0001);
    let ptr = t.as_mut_ptr();
    let (mut w, mut tk, mut up, mut f, mut r, mut b, mut h) =
        (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
    for frame in 0..frames + 1 {
        let t0 = Instant::now();
        let v = frame as u8 ^ 0x5A;
        for i in 0..hot {
            // SAFETY: i * page < region size; single-threaded writer.
            unsafe { ptr.add(i * page).write_volatile(v) };
        }
        for _ in 0..cold_per_frame {
            let p = hot + rng.below(pages - hot);
            // SAFETY: p < pages.
            unsafe { ptr.add(p * page + 8).write_volatile(v.wrapping_add(1)) };
        }
        let t1 = Instant::now();
        let fr = t.take().unwrap();
        let s = fr.stats;
        let t2 = Instant::now();
        dirty_page_upload::UploadSink::upload(&mut sink, &fr.region, fr.ranges).unwrap();
        let t3 = Instant::now();
        if frame == 0 {
            continue; // warm-up
        }
        w.push((t1 - t0).as_secs_f64() * 1e3);
        tk.push((t2 - t1).as_secs_f64() * 1e3);
        up.push((t3 - t2).as_secs_f64() * 1e3);
        f.push(s.faults as f64);
        r.push(s.ranges as f64);
        b.push(s.bytes as f64 / (1 << 20) as f64);
        h.push(s.hot_pages as f64);
    }
    Run {
        write_ms: median(w),
        take_ms: median(tk),
        upload_ms: median(up),
        faults: median(f),
        ranges: median(r),
        mib: median(b),
        hot: median(h),
    }
}

type MakeBackend = Box<dyn Fn() -> Box<dyn Backend>>;

// The pushes are platform-dependent, so a `vec![]` literal does not fit.
#[allow(clippy::vec_init_then_push)]
fn backends(len: usize) -> Vec<(&'static str, MakeBackend)> {
    let mut v: Vec<(&'static str, MakeBackend)> = Vec::new();
    #[cfg(windows)]
    v.push((
        "write-watch",
        Box::new(move || Box::new(dirty_page_upload::WriteWatchTracker::new(len).unwrap())),
    ));
    #[cfg(any(windows, target_os = "linux", target_os = "android"))]
    v.push((
        "guard",
        Box::new(move || Box::new(dirty_page_upload::GuardTracker::new(len).unwrap())),
    ));
    v.push((
        "hash",
        Box::new(move || Box::new(HashTracker::new(len, 4096, CompareMode::Hash).unwrap())),
    ));
    v.push((
        "compare",
        Box::new(move || Box::new(HashTracker::new(len, 4096, CompareMode::Exact).unwrap())),
    ));
    v
}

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

fn main() {
    let args: Vec<usize> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let mib = args.first().copied().unwrap_or(256);
    let frames = args.get(1).copied().unwrap_or(15);
    let len = mib << 20;
    let page = dirty_page_upload::os_page_size();
    let pages = len / page;
    println!("region {mib} MiB = {pages} pages of {page} B, {frames} frames per run (median)\n");

    // 1. Baseline: copy the whole region every frame.
    let src = vec![1u8; len];
    let mut dst = vec![0u8; len];
    let mut times = Vec::new();
    for _ in 0..frames + 1 {
        let t0 = Instant::now();
        dst.copy_from_slice(&src);
        times.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    std::hint::black_box(&dst);
    times.remove(0);
    let full = median(times);
    println!("## Whole-region copy every frame\n");
    println!("| copy | ms/frame | ns/page | GB/s |\n|---|---|---|---|");
    println!(
        "| {mib} MiB memcpy | {full:.2} | {:.1} | {:.1} |\n",
        full * 1e6 / pages as f64,
        len as f64 / full / 1e6
    );
    drop((src, dst));

    // 2. Cost of asking, per region page, with 1 % of pages written.
    let dirty = pages / 100;
    println!("## Backends, {dirty} random pages written per frame (1 %), track all\n");
    println!("| backend | take ms | take ns/region page | write ms (incl. faults) | ns per written page | faults | MiB copied |");
    println!("|---|---|---|---|---|---|---|");
    for (name, make) in backends(len) {
        let r = run(Dyn(make()), Policy::TrackAll, 0, dirty, frames);
        println!(
            "| {name} | {:.3} | {:.2} | {:.3} | {:.0} | {:.0} | {:.1} |",
            r.take_ms,
            r.take_ms * 1e6 / pages as f64,
            r.write_ms,
            r.write_ms * 1e6 / dirty as f64,
            r.faults,
            r.mib
        );
    }

    // 3. Hot/cold: a hot set written every frame plus a few cold writes.
    let hot = 2048.min(pages / 4);
    let cold = (pages / 1000).max(1);
    let hc = Policy::HotCold(HotColdConfig {
        max_hot_bytes: 64 << 20,
        ..Default::default()
    });
    println!("\n## Hot/cold policy: {hot} pages ({} MiB) written every frame + {cold} random cold pages\n", (hot * page) >> 20);
    println!("| backend | policy | write ms | take ms | upload ms | total ms | faults | hot pages | ranges | MiB copied |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for (name, make) in backends(len) {
        for (pname, policy) in [("track all", Policy::TrackAll), ("hot/cold", hc)] {
            let r = run(Dyn(make()), policy, hot, cold, frames);
            println!(
                "| {name} | {pname} | {:.3} | {:.3} | {:.3} | {:.3} | {:.0} | {:.0} | {:.0} | {:.1} |",
                r.write_ms,
                r.take_ms,
                r.upload_ms,
                r.total(),
                r.faults,
                r.hot,
                r.ranges,
                r.mib
            );
        }
    }

    // 4. Coalescing: calls against bytes for one scattered pattern.
    let clusters = pages / 800;
    println!("\n## Coalescing {cold} scattered dirty pages plus {clusters} clusters of 4 pages (every other page)\n");
    println!("| max_gap | ranges | MiB copied | gap MiB |\n|---|---|---|---|");
    let mut rng = Rng(42);
    let mut list: Vec<usize> = (0..cold).map(|_| rng.below(pages)).collect();
    for c in 0..clusters {
        let start = rng.below(pages - 8);
        list.extend((0..4).map(|i| start + i * 2 + (c % 2)));
    }
    list.sort_unstable();
    list.dedup();
    for gap in [0usize, 4096, 16 << 10, 64 << 10, 512 << 10] {
        let mut out = Vec::new();
        let s = dirty_page_upload::pages_to_ranges(&list, page, gap, &mut out);
        println!(
            "| {} KiB | {} | {:.2} | {:.2} |",
            gap >> 10,
            s.ranges,
            s.bytes as f64 / (1 << 20) as f64,
            s.gap_bytes as f64 / (1 << 20) as f64
        );
    }

    // 5. Write-combined memory: CPU reads are slow.
    #[cfg(windows)]
    {
        let wc_len = 64 << 20;
        let normal = dirty_page_upload::WriteWatchTracker::new(wc_len).unwrap();
        let wc = dirty_page_upload::WriteWatchTracker::new_write_combined(wc_len).unwrap();
        println!("\n## Reading 64 MiB back on the CPU\n");
        println!("| memory | ms | GB/s |\n|---|---|---|");
        for (name, b) in [("normal (write-back)", normal), ("write-combined", wc)] {
            let t = Tracker::new(b, TrackerConfig::default());
            let mut buf = vec![0u8; wc_len];
            let mut times = Vec::new();
            for _ in 0..4 {
                let t0 = Instant::now();
                t.read(0, &mut buf).unwrap();
                std::hint::black_box(&mut buf);
                times.push(t0.elapsed().as_secs_f64() * 1e3);
            }
            times.remove(0);
            let ms = median(times);
            println!("| {name} | {ms:.2} | {:.2} |", wc_len as f64 / ms / 1e6);
        }
    }
}
