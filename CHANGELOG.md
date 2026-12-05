# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [0.1.0] - 2026-12-05

### Added

- `Tracker` with one `take()` per frame, `take_into()` for upload sinks, `FrameStats` and `Totals` counters.
- Backends behind the `Backend` trait:
  - `WriteWatchTracker` (Windows `GetWriteWatch`), which touches pages up front so the kernel's zero-fill is not reported as a write;
  - `GuardTracker` (`VirtualProtect` plus a vectored exception handler on Windows, `mprotect` plus `SIGSEGV` on Linux and Android);
  - `HashTracker` with `CompareMode::Hash` and `CompareMode::Exact`, including `from_raw` for memory the tracker does not own.
- `Policy::HotCold`: hot pages are untracked and copied whole. Promotion and demotion use hysteresis (consecutive frames, a doubling lifetime on bounce, a byte budget).
- Range coalescing (`pages_to_ranges`, `coalesce`) that reports ranges, bytes and gap bytes.
- `StagingSink`: an API-agnostic staging buffer plus a buffer-copy list.
- `examples/d3d12_upload.rs` (feature `d3d12`): `CopyBufferRegion` into a default-heap buffer, with a readback check.
- `examples/bench.rs`: ns per page per backend, the hot/cold comparison, a coalescing table and write-combined reads.
- Tests:
  - exact page finding for every backend;
  - coalescing math;
  - hot/cold transitions;
  - a mirror that must stay byte-identical over random frames;
  - concurrent writer threads (write-watch and guard);
  - a time-bounded stress test: 8 writers on random pages and a tight `take` loop, under both policies.

### Fixed (before the first release)

- `GuardTracker` could lose writes for good when a fault raced with `take()`. The handler set the dirty bit before it made the page writable, so a `take()` in between cleared the bit and re-protected the page; the handler then made it writable, and the write landed after the copy on a writable page that was never reported again. The handler now unprotects first and sets the bit after. The new stress test lost 256 of 256 pages with the old order and loses none with the new one.
- `GuardTracker::new` no longer leaks its registry slot when the initial protect fails (`Registration` now unregisters on drop).
- `GuardTracker`: if re-protecting fails during `take()` or `set_untracked`, the affected pages are marked dirty again instead of being left writable and untracked.
- `cargo test` runs optimized (`[profile.test] opt-level = 3`) so the stress tests reach their race windows; writer threads start before the first `take()`.

### Documentation

- `HashTracker` needs writers to be quiescent while `take()` runs (a concurrent write is a data race); the `from_raw` safety text is reworded.
- `GuardTracker` only tracks user-mode CPU stores; kernel-mode writers (`ReadFile`, `recv`, drivers) fail on protected pages.
- `new_write_combined` constructors: do not pass such regions through `take_into` or `StagingSink`, which read the bytes on the CPU.
- Write-watch: hot pages in untracked gaps of up to 16 pages between tracked runs are still reset.
- The README examples now compile and run as doctests.
