# Changelog

## [0.3.1] — 2026-12-29

- **Manual Recording Reliability & Lossless Control Channel (`src/recorder.rs`, `src/lib.rs`):**
  - Fixed a startup and rapid `Stop -> Start` (`Alt+F9`) race where `!manual_recorder.is_active()` could silently disarm `recording_wanted` before `BeginOrRollSegment` completed; added monotonic `session_id` tracking and `was_current_session_auto_stopped()` so only involuntary worker errors disarm active recording intent.
  - Decoupled lossless FIFO control boundaries (`BeginOrRollSegment`, `UpdateSequenceHeader`, `UpdateAudioFormat`, `FlushRetiredEpoch`, `FinalizeStop`, `Shutdown`) onto a dedicated sequence-ordered control channel separate from the bounded (`1024`) non-blocking media packet queue, stopped sending redundant per-frame `UpdateSequenceHeader` commands, and added unconditional segment finalization on channel disconnect.
  - Fixed `GameOnly` and post-muted epoch rebuild audio arming (`src/lib.rs`) by resetting stale non-active `effective_audio_route` to `Initializing` before arming manual recording, ensuring `IMFSinkWriter` waits cleanly for `AudioFormat` instead of opening video-only.
- **`Test (3s)` Quality Preview Resilience (`src/preview.rs`, `src/timeline.rs`, `src/main.rs`):**
  - Added monotonic `job_id` tracking and non-blocking `request_cancel()` when `Settings` is closed mid-preview (with 300 ms reaping on immediate reopen), preventing stale previews from launching the media player or overwriting a reopened `Settings` window's status.
  - Added `EpochTimeline::absorb_discontinuity` so transient >500 ms GPU/encoder hiccups recover smoothly instead of spinning until the 7-second preview deadline, and throttled warmup keyframe retries to 500 ms.
- **Win32 UI & Hotkey Safety Hardening (`src/ui_theme.rs`, `src/main.rs`):**
  - Fixed `ReloadConfig` hotkey rollback desynchronization (`src/main.rs`) so rolled-back hotkey bindings remain strictly matched in live `cfg` and `Settings`.
  - Upgraded `SubclassCtrlState` (`src/ui_theme.rs`) to stack-pinned `Rc` across `dark_ctrl_subclass_proc` for re-entrant `WM_COMMAND` / `DefSubclassProc` safety, handled `WM_CAPTURECHANGED` on custom dark checkboxes, and added defensive `hbm_color` cleanup in `create_flashclip_app_hicon`.
- **Adversarial Hardening & Leak Stress Test Suite (`tests/v030_hardening.rs`):**
  - Added 4 deterministic stress suites covering 40-cycle dark `Settings`/`Trim`/DPI/icon `GetGuiResources` handle verification (`delta = 0` GDI and USER handles), rapid manual start/stop + concurrent `F8`/`Alt+F10` replay + privacy matrix + disk-stall backpressure, `Test (3s)` cancellation/discontinuity/locked-file fallback (`_2.._4`), and `v0.2.x` config migration + hotkey diff edge cases (`118` automated tests passing).

## [0.3.0] — 2026-12-29

- **Modern Windows 11 Dark Mode UI Overhaul (`src/ui_theme.rs`, `src/settings.rs`, `src/trim.rs`, `src/tray.rs`):**
  - Redesigned `FlashClip Settings`, `Clip Trimmer`, and native system tray popup menus with a cohesive high-contrast Windows 11 dark palette (`#111318` canvas, `#1A1D24` rounded section cards, `#14171D` inputs/dropdowns with `#3B82F6` focus rings, dark `uxtheme` scrollbars/popups, and `DWMWA_USE_IMMERSIVE_DARK_MODE` + `DWMWCP_ROUND` window chrome).
  - Embedded procedural 4x4-supersampled dark app icons and status-colored tray squircle badges, fixed `&` accelerator escaping across card headers and Win32 tray labels (`Audio && Privacy`), removed duplicate monitor dimensions in tray status text, displayed consistent `[F8]` / `[Alt+F10]` / `[Alt+F9]` shortcut badges, and expanded Per-Monitor DPI v2 layouts so long monitor/policy strings never truncate.
- **Direct-to-Disk Manual Recording (`src/recorder.rs`, `src/lib.rs`, `src/control_window.rs`, `src/main.rs`):**
  - Added start/stop manual MP4 recording (`Record Toggle`, default `Alt+F9` + Tray `Start Recording` / `● Stop Recording (MM:SS)`) tapping already-encoded H.264/AAC packets from the single live GPU pipeline with zero extra encoder load and flat RAM usage.
  - Gated recording start on the next IDR keyframe with 0-rebased monotonic timestamps, atomic `.partial.mp4` -> `FlashClip_Rec_YYYYMMDD_HHMMSS.mp4` publishing, reserved non-blocking control-command headroom, crimson recording tray badge, parallel `F8` / `Alt+F10` Instant Replay saves, and strict privacy/epoch segment rolling (`ExcludeDiscord`, `GameOnly`, `VideoOnly`, `mic_muted`, `SessionLocked`, `Manual Pause`).
- **Explicit 4K / 2K / 1080p / 720p Presets, 120 FPS & 100 Mbps Ceiling (`src/config.rs`, `src/display.rs`, `src/encoder.rs`, `src/budget.rs`):**
  - Added explicit `4K (2160p — 3840×2160)`, `2K (1440p — 2560×1440)`, `1080p (1920×1080)`, `720p (1280×720)`, and `Native Display Resolution` presets with aspect-ratio-preserving even-dimension GPU upscaling and downscaling (retaining backwards compatibility with legacy `fit_1080p` / `fit_720p`).
  - Added `30 / 60 / 120 FPS` selection with graceful hardware encoder FPS fallback (`120 -> 60 -> 30`), automatic H.264 Level `4.2..=5.2` + vendor auto-level MFT negotiation (`4 MiB` output buffer sizing for 4K), and raised the `Video Mbps` ceiling to `100 Mbps`.
- **Smart `Quality` Presets & Non-Blocking `Test (3s)` Live Motion Preview (`src/config.rs`, `src/preview.rs`, `src/settings.rs`, `src/main.rs`):**
  - Added smart `Quality` presets (`Compact`, `Balanced (Recommended)`, `High`, `Ultra`, `Custom`) inside the `Capture` card with automatic `(Monitor / Output Size, FPS)` bitrate recommendations, live `MB/min` disk-rate guidance, bidirectional manual-bitrate sync, and full backwards compatibility with legacy `config.toml` files.
  - Added a non-blocking **`Test (3s)`** button that captures and hardware-encodes a 3-second video-only motion sample using the currently drafted capture settings into a reusable temp file (`%TEMP%\FlashClip\quality_preview.mp4`), opens it automatically in Windows' default video player, and reports measured resolution, FPS, average Mbps, and size (or an actionable GPU encoder error) without affecting the live replay pipeline or audio privacy.
- **Diff-Aware, Non-Blocking Hotkey Registration (`src/control_window.rs`, `src/settings.rs`, `src/main.rs`):**
  - Reworked `Settings -> Apply / Save` and `ReloadConfig` hotkey updates to diff against the active configuration: unchanged shortcuts are never torn down or re-registered, and externally occupied unchanged shortcuts (e.g., `Alt+F10` / `Alt+F9` held by NVIDIA Overlay) surface a concise 2-line amber warning without rolling back unrelated audio or capture edits.
  - Added comprehensive integration and regression test coverage in `tests/recording_and_4k.rs` and `tests/phase2_regressions.rs` (`114` automated tests passing).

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
