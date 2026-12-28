# Changelog

## [0.2.1] — 2026-12-28

- Fixed intermittent `0xC00D3E85` (`MF_E_SHUTDOWN`) failures during clip trimming and `F8` quick-clip export when the video stream finishes before the audio stream (`src/transcoder.rs`).
- Enforced `ID3D11Multithread::SetMultithreadProtected(true)` automatically in `create_dxgi_device_manager` for hardware, hybrid, and WARP Direct3D 11 devices (`src/encoder.rs`).
- Added regression test coverage in `tests/cut_range.rs` (verified with 20/20 consecutive stress runs passing).

## 0.2.0 — 2026-12-28

- Added HDR-to-SDR conversion for active HDR monitors using FP16 scRGB, Direct2D and the Windows SDR white level. Unsupported HDR mapping now retries the same monitor through SDR capture. A change in the display color profile restarts capture.
- Applied limited-range BT.709 tags to encoder, muxer and transcode media types. The smoke test checks the saved outputs.
- Added a redacted tray report and a standalone `--diagnostics` probe. Runtime reports cover frame delivery, memory, GPU usage, audio state and capture failures.
- Added `--soak` for live preset changes, RAM-only capture and pause/resume verification. Added accelerated replay, slot lease, redaction and resource-limit tests.
- Added Windows CI, x64 size and import checks, a bug report form and a reproducible performance protocol.
