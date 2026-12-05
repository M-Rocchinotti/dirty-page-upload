# dirty-page-upload

Rust crate that tracks which pages of a CPU buffer changed and uploads only those ranges to the GPU, with a hot/cold page policy.

## Why this exists

These are lessons from optimizing a large D3D12 renderer / translation layer that mirrored a CPU-written memory area of about 2 GB into GPU buffers every frame. Numbers marked **MEASURED** come from paired A/B runs in that project. Numbers marked **DERIVED** are computed from measured numbers. Numbers marked **MEASURED here** come from `examples/bench.rs` on the test PC (see [Benchmarks](#benchmarks)).

- **Copying the whole mirrored area every frame is far too slow.** A plain `memcpy` moves about 18 GB/s on the test PC (MEASURED here: 220 ns per 4 KiB page). A 2 GB area would take about 110 ms per frame (DERIVED), several frames' worth of budget. Only the written pages may move.
- **Per-frame dirty tracking, with only the cold pages guarded, cut the submission thread's busy time by about 2 ms per frame.** The gain was 1.9 to 2.1 ms, lower in 8 of 8 paired runs (MEASURED). The frame time gain was smaller, 0.35 to 0.75 ms, and not significant (MEASURED), because something else also bounded the frame. Measure busy time *and* frame time.
- **Asking which pages were written costs time per byte walked, not per page found.** The kernel write-watch query cost about 1.18 µs per MB walked, plus 3.6 µs per query, plus 0.24 µs per page found (MEASURED, linear fit). Guarding the cold pages cut the memory walked per frame from about 1.9 GB to about 0.36 GB (MEASURED).
- **Page faults have a real cost, so hot pages must not be guarded.** An earlier attempt guarded everything and paid about 3.7 ms per frame in faults on the writing threads (MEASURED). In that workload only 5.5 % of the walked memory was hot, and about 1.3 blocks per frame turned from cold to hot (MEASURED). So guarding the cold part is cheap and guarding the hot part is not. On the test PC, a guard fault costs about 1.7 µs per written page (MEASURED here).
- **Bytes per frame matter more than copy calls.** Copy time fit 2.79 ms + 0.155 ms per MB per frame (MEASURED). Merging nearby ranges helps only while the extra gap bytes stay small. That is why this crate reports bytes and calls side by side.
- **Write-combined memory is fast to write but very slow to read back on the CPU.** On the test PC, reading 64 MiB took 175 ms from write-combined memory and 4 ms from normal memory, 44 times slower (MEASURED here). Never hash, compare or read back write-combined memory. The `new_write_combined` constructors exist for the benchmark and for regions the GPU reads directly; do not pass such a region through `take_into` or `StagingSink`, which read the dirty bytes on the CPU.

## Features

- **`Tracker`**: one `take()` per frame returns the byte ranges written since the last `take()`, already merged.
- **Four backends behind one `Backend` trait:**
  - **`WriteWatchTracker`** (Windows): a region allocated with `MEM_WRITE_WATCH`, queried with `GetWriteWatch` and reset in the same call. Writers pay little. A query only walks runs of tracked pages.
  - **`GuardTracker`** (Windows, Linux, Android): tracked pages are read-only. The first write faults, and a process-wide vectored exception handler (`SIGSEGV` handler on Linux) records the page and makes it writable. The handler only touches regions it owns. Only user-mode CPU stores may write a guarded region (see [Troubleshooting](#troubleshooting)).
  - **`HashTracker`**, `CompareMode::Hash` (portable): a 64-bit hash per page. It works on memory you do not own (`HashTracker::from_raw`). Any single-word change is always detected. Writers must be quiescent while `take()` runs.
  - **`HashTracker`**, `CompareMode::Exact` (portable): a full shadow copy, exact.
- **`Policy::HotCold`**: pages written in recent frames turn hot. A hot page is untracked (no fault, no hashing, no reset) and copied whole every frame. Cold pages stay tracked. Promotion and demotion use hysteresis:
  - a cold page turns hot after N consecutive written frames;
  - a hot page stays hot for a lifetime, which doubles when the page bounces straight back;
  - the hot set is capped in bytes.
- **Range coalescing**: dirty runs closer than `max_gap` bytes merge into one copy. Stats report the ranges (calls), the bytes and the gap bytes.
- **Per-frame counters (`FrameStats`)**: faults, dirty pages, hot pages, promoted and demoted pages, ranges, bytes, gap bytes. Running `Totals` too.
- **`StagingSink`**: an API-agnostic upload sink. It packs the dirty bytes into a staging `Vec` and lists `(src_offset, dst_offset, len)` copies. `examples/d3d12_upload.rs` turns them into `CopyBufferRegion` calls.
- **Few dependencies**: `windows-sys` on Windows, `libc` on Linux and Android, and `windows` only for the D3D12 example.

## Requirements

- Rust 1.74 or newer (declared `rust-version`; built and tested with Rust 1.94).
- Platform support for the backends:
  - Windows 10 or 11 (x86-64): all four backends.
  - Linux and Android: `GuardTracker` and `HashTracker`. The code compiles and passes clippy for `x86_64-linux-android`, but it has not been run on Linux yet.
  - Other platforms: `HashTracker` only.
- For the D3D12 example: a GPU with a D3D12 driver. Without one, the example prints a message and exits cleanly.

## Installation

```toml
[dependencies]
dirty-page-upload = { git = "https://github.com/M-Rocchinotti/dirty-page-upload", tag = "v0.1.0" }
```

To work on the crate itself:

```sh
git clone https://github.com/M-Rocchinotti/dirty-page-upload
cd dirty-page-upload
cargo test
```

## Configuration

`TrackerConfig`:

| field | default | meaning |
|---|---|---|
| `policy` | `Policy::TrackAll` | `TrackAll`, or `HotCold(HotColdConfig)` |
| `max_gap` | `0` | dirty runs at most this many clean bytes apart merge into one copy |
| `initial_full` | `true` | the first `take()` reports the whole region (the GPU copy starts empty) |

`HotColdConfig` (default values in brackets):

| field | default | meaning |
|---|---|---|
| `promote_after` | 2 | consecutive written frames before a cold page turns hot |
| `hot_frames_min` | 8 | first lifetime of a hot page, in frames |
| `hot_frames_max` | 256 | cap for the lifetime after repeated bounces |
| `max_hot_bytes` | 64 MiB | cap for the hot set; every hot page is copied every frame |

Cargo features: `d3d12` (off by default) enables `examples/d3d12_upload.rs` and pulls in the `windows` crate.

No environment variables, files or network access are used.

## Usage

```rust,no_run
use dirty_page_upload::{
    HotColdConfig, Policy, StagingSink, Tracker, TrackerConfig, WriteWatchTracker,
};

fn main() -> dirty_page_upload::Result<()> {
    let backend = WriteWatchTracker::new(256 << 20)?; // 256 MiB, zeroed
    let mut tracker = Tracker::new(backend, TrackerConfig {
        policy: Policy::HotCold(HotColdConfig::default()),
        max_gap: 64 << 10,
        initial_full: true,
    });
    let mut sink = StagingSink::with_alignment(16)?;

    loop {
        // Writers fill the region through tracker.as_mut_ptr() (any thread,
        // user-mode CPU stores), or tracker.write(offset, bytes) /
        // tracker.fill(offset, len, byte).
        let stats = tracker.take_into(&mut sink)?;
        // Copy sink.staging() into a mapped upload buffer, then for each entry of
        // sink.copies(): CopyBufferRegion(dst, c.dst_offset, upload, c.src_offset, c.len).
        println!("{} copies, {} bytes, {} hot pages, {} faults",
                 stats.ranges, stats.bytes, stats.hot_pages, stats.faults);
    }
}
```

The portable backend works on memory you already have. Writers must not write while `take()` runs (see [Troubleshooting](#troubleshooting)):

```rust
use dirty_page_upload::{CompareMode, HashTracker, StagingSink, Tracker, TrackerConfig};

fn main() -> dirty_page_upload::Result<()> {
    // A Vec<u64> guarantees the 8-byte alignment that from_raw checks.
    let mut words = vec![0u64; 1 << 18]; // 2 MiB
    let len = words.len() * 8;
    let buf = words.as_mut_ptr().cast::<u8>();

    // SAFETY: `words` outlives the tracker, `buf` is 8-byte aligned, `len` is a
    // multiple of 4096, and nothing writes to it while take() runs.
    let backend = unsafe { HashTracker::from_raw(buf, len, 4096, CompareMode::Hash)? };
    let mut tracker = Tracker::new(backend, TrackerConfig::default());
    let mut sink = StagingSink::new();

    tracker.take_into(&mut sink)?; // first frame: everything
    tracker.write(5000, b"hello")?;
    let stats = tracker.take_into(&mut sink)?;
    assert_eq!((stats.ranges, stats.bytes), (1, 4096)); // only page 1
    Ok(())
}
```

### D3D12 example (real output on the test PC)

```text
$ cargo run --release --example d3d12_upload --features d3d12
frame 0: 1 copies, 16384 KiB, 0 hot pages, 0 promoted, 0 demoted
frame 1: 3 copies, 16 KiB, 0 hot pages, 2 promoted, 0 demoted
frame 2: 1 copies, 8 KiB, 2 hot pages, 0 promoted, 0 demoted
frame 3: 3 copies, 16 KiB, 2 hot pages, 0 promoted, 0 demoted
frame 4: 1 copies, 8 KiB, 2 hot pages, 0 promoted, 0 demoted
frame 5: 3 copies, 16 KiB, 2 hot pages, 0 promoted, 0 demoted
GPU buffer matches the CPU region (16 MiB)
```

Frame 0 uploads everything. From frame 1 on, only the 8 KiB hot area and two scattered writes move. The example then reads the GPU buffer back and checks it byte for byte.

### Tests

```text
$ cargo test
test result: ok. 19 passed; 0 failed   (unit tests: coalescing, policy, hash, sink, bitmap)
test result: ok. 7 passed; 0 failed    (tests/backends.rs: every backend)
test result: ok. 4 passed; 0 failed    (tests/threads.rs: writer threads, write-watch and guard)
test result: ok. 4 passed; 0 failed    (doc tests, including the README examples)
```

`cargo test` builds with `opt-level = 3` (`[profile.test]` in `Cargo.toml`; debug assertions stay on), because the stress tests need millions of `take()` calls per second to hit the race windows they check. `tests/threads.rs` takes about 3 s.

What the tests check:

- `tests/backends.rs` runs every backend through the same cases:
  - exactly the written pages are found (first and last byte of a page, adjacent pages, the last page);
  - a full first upload is not reported as a write;
  - gap merging is counted correctly;
  - hot/cold transitions happen on the expected frames;
  - a CPU mirror fed only by the uploaded ranges stays byte-identical to the region over 60 random frames, under both policies.
- `tests/threads.rs` runs threads that write while the main thread takes frames. After the writers stop, one last frame must make the mirror identical to the region, so no write is lost between takes:
  - 4 writers on a 4 MiB region, 300 frames;
  - a stress variant: 8 writers on random pages of a 1 MiB region and a tight take loop for 1.5 s per case, under both policies. This one keeps the window between a guard fault and the next `take` open millions of times. It caught a real bug before release (see [CHANGELOG.md](CHANGELOG.md)).
- The README examples are compiled as doctests (on Windows).

### Benchmarks

`cargo run --release --example bench` (optional arguments: region MiB, frames). Measured on the test PC (Intel Core i9-12900K, 32 GB RAM, Windows 10 22H2, Rust 1.94, release build). All values are MEASURED medians of 15 frames on a 256 MiB region (65536 pages of 4 KiB).

Whole-region copy every frame:

| copy | ms/frame | ns/page | GB/s |
|---|---|---|---|
| 256 MiB memcpy | 14.42 | 220.0 | 18.6 |

The backends with 655 random pages (1 %) written per frame, tracking all pages:

| backend | take ms | take ns/region page | write ms (incl. faults) | ns per written page | faults | MiB copied |
|---|---|---|---|---|---|---|
| write-watch | 0.267 | 4.07 | 0.237 | 361 | 0 | 2.5 |
| guard | 0.216 | 3.30 | 1.090 | 1665 | 651 | 2.5 |
| hash | 15.063 | 229.85 | 0.011 | 17 | 0 | 2.5 |
| compare | 17.967 | 274.15 | 0.011 | 17 | 0 | 2.5 |

The write-watch writers also pay something: the first write to a page after a reset costs about 0.36 µs. A guard fault costs about 1.7 µs. Hashing reads every tracked page, so it costs about as much as copying everything.

The hot/cold policy with 2048 pages (8 MiB) written every frame plus 65 random cold pages. Total = write + take + upload into the staging sink:

| backend | policy | write ms | take ms | upload ms | total ms | faults | hot pages | ranges | MiB copied |
|---|---|---|---|---|---|---|---|---|---|
| write-watch | track all | 0.774 | 0.289 | 0.988 | 2.051 | 0 | 0 | 66 | 8.3 |
| write-watch | hot/cold | 0.031 | 0.224 | 0.690 | 0.945 | 0 | 2048 | 66 | 8.3 |
| guard | track all | 3.069 | 0.093 | 0.786 | 3.948 | 2113 | 0 | 66 | 8.3 |
| guard | hot/cold | 0.124 | 0.045 | 0.680 | 0.849 | 65 | 2048 | 66 | 8.3 |
| hash | track all | 0.022 | 15.395 | 0.888 | 16.305 | 0 | 0 | 66 | 8.3 |
| hash | hot/cold | 0.023 | 15.347 | 0.905 | 16.274 | 0 | 2048 | 66 | 8.3 |
| compare | track all | 0.022 | 18.241 | 0.889 | 19.152 | 0 | 0 | 66 | 8.3 |
| compare | hot/cold | 0.022 | 19.148 | 0.947 | 20.117 | 0 | 2048 | 66 | 8.3 |

What the table shows:

- With guard pages, hot/cold removes 2048 of the 2113 faults per frame and cuts the total from 3.9 ms to 0.85 ms.
- With write-watch, untracked hot pages are not reset, so their writes stop paying the first-write cost: 2.05 ms drops to 0.95 ms. One exception: an untracked gap of up to 16 pages between two tracked runs is queried (and reset) with them, because one wider query is cheaper than two. Hot pages in such short gaps still pay the first-write cost. In this bench the hot area is 2048 contiguous pages, so that does not happen.
- The hash backends gain almost nothing here, because hashing the 248 MiB of cold pages dominates.

Coalescing 65 scattered dirty pages plus 81 clusters of 4 pages (every other page dirty):

| max_gap | ranges | MiB copied | gap MiB |
|---|---|---|---|
| 0 KiB | 389 | 1.52 | 0.00 |
| 4 KiB | 146 | 2.47 | 0.95 |
| 16 KiB | 145 | 2.48 | 0.96 |
| 64 KiB | 141 | 2.62 | 1.10 |
| 512 KiB | 112 | 9.57 | 8.05 |

A small gap removes most of the calls for little extra data. A large gap multiplies the bytes, and bytes are what cost the most.

Reading 64 MiB back on the CPU:

| memory | ms | GB/s |
|---|---|---|
| normal (write-back) | 3.97 | 16.90 |
| write-combined | 175.01 | 0.38 |

## Project structure

| path | what |
|---|---|
| `src/lib.rs` | crate docs, safety and threading rules, re-exports |
| `src/tracker.rs` | `Tracker`, `TrackerConfig`, `Policy`, `FrameStats`, `Totals` |
| `src/policy.rs` | hot/cold state machine (`HotColdConfig`) |
| `src/range.rs` | `DirtyRange`, `pages_to_ranges`, `coalesce` |
| `src/sink.rs` | `UploadSink`, `StagingSink`, `BufferCopy`, `RegionView` |
| `src/backend/mod.rs` | the `Backend` trait and its contract |
| `src/backend/write_watch.rs` | Windows `GetWriteWatch` backend |
| `src/backend/guard.rs` | guard-page backend (Windows and Linux) |
| `src/backend/hash.rs` | portable hash / exact-compare backend |
| `src/guard_registry.rs` | lock-free registry the fault handler reads |
| `src/os/` | `VirtualAlloc`/`VirtualProtect`/vectored handler (Windows), `mmap`/`mprotect`/`SIGSEGV` (Linux, Android) |
| `tests/` | backend and multi-thread tests |
| `examples/bench.rs` | measurements behind the tables above |
| `examples/d3d12_upload.rs` | `CopyBufferRegion` upload into a default-heap buffer, with readback check |

## Troubleshooting

- **The first frames after creating a write-watch region report every page.** The Windows kernel marks a `MEM_WRITE_WATCH` page as written the first time it is touched, even by a read, because it zero-fills the page then. `WriteWatchTracker::new` touches every page once and resets, so the region is fully backed by RAM from the start. If you allocate your own write-watch memory, do the same.
- **A debugger stops on access violations with the guard backend.** Those are the guard faults. The handler resolves them and execution continues. If your debugger breaks on first-chance access violations, turn that off or continue past them.
- **`Error::TooManyRegions`.** At most 64 `GuardTracker`s can live at once in a process. Drop the old ones, or use one larger region.
- **Hot/cold does not help with `HashTracker`.** Hashing cost is proportional to the cold pages, which are most of the region. Use the write-watch or guard backend for large regions, and the hash backend for memory you do not control.
- **`ReadFile`, `recv` or a driver fails with `ERROR_NOACCESS` / `EFAULT` (or writes only part of the data) into a `GuardTracker` region.** Kernel-mode writes to a protected page do not raise a user-mode fault, so the guard handler never runs and the call fails instead of being tracked. With `GuardTracker`, only user-mode CPU stores may write the region. Use `WriteWatchTracker` for OS or driver writes, or read into a bounce buffer and copy from there.
- **Writing from other threads with `HashTracker`.** `take()` reads every tracked page, so a concurrent write is a data race. Stop or synchronize writers around `take()`. The write-watch and guard backends allow writes at any time.
- **Very slow `take_into` on a `new_write_combined` region.** CPU reads from write-combined memory are about 44 times slower. Use normal memory for anything the CPU reads back.
- **Uploaded data is occasionally torn.** A writer changed the bytes while they were being copied. The page is reported again on the next `take()`, so the GPU catches up one frame later. If you need a consistent snapshot, synchronize writers with the `take()` at a frame boundary.
- **Large `bytes` with few `ranges`.** `max_gap` is too large. Compare `gap_bytes` with `bytes` in `FrameStats` and lower it.

## Version

v0.1.0. See [CHANGELOG.md](CHANGELOG.md).

## License

MIT. Copyright (c) 2026 M-Rocchinotti. See [LICENSE](LICENSE).
