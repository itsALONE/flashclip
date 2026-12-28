# Changelog

## Unreleased

- Added HDR-to-SDR conversion for active HDR monitors using FP16 scRGB, Direct2D and the Windows SDR white level. A change in the display color profile restarts capture.
- Applied limited-range BT.709 tags to encoder, muxer and transcode media types. The smoke test checks the saved outputs.
- Added a redacted tray report and a standalone `--diagnostics` probe. Runtime reports cover frame delivery, memory, GPU usage, audio state and capture failures.
- Added `--soak` for live preset changes, RAM-only capture and pause/resume verification. Added accelerated replay, slot lease, redaction and resource-limit tests.
- Added Windows CI, x64 size and import checks, a bug report form and a reproducible performance protocol.
