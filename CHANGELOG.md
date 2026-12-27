# Changelog

## 0.2.0 Phase 3

- Added FP16 scRGB Windows Graphics Capture for active HDR outputs and Direct2D HDR-to-SDR tone mapping with SDR white-level metadata.
- Added explicit limited-range BT.709 media tags to H.264, MP4 mux and transcode outputs.
- Added redacted runtime diagnostics, tray diagnostics copy, `--diagnostics`, process and GPU counters, frame freshness, duplicate and IDR health counters.
- Added deterministic soak coverage for epoch rotation, slot leases, pinned snapshots, pressure limits, marker-safe redaction and unavailable counters.
- Added `--soak` live verification with resolution swaps, pause/resume, snapshot latency and growth checks.
- Added Windows CI, release PE/import/size verification, MIT license, issue template and performance receipt.
- Preserved the Phase 1 and Phase 2 privacy, epoch, clipboard, capture-lifecycle and save invariants.