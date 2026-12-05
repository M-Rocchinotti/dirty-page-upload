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
  - concurrent writer threads (write-watch and guard).
