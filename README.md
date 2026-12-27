# FlashClip

**100% Pure-Rust Standalone Windows 11 Instant Replay & `< 9.5 MB` Discord Auto-Clip**

- **Single self-contained `.exe`** — ZERO external binaries (`ffmpeg.exe`, `ffprobe.exe`, etc.), ZERO kernel drivers, 100% user-mode native Windows APIs (`windows` crate).
- **Zero continuous disk writes** — Captures the active display at 60 FPS via `Windows.Graphics.Capture` + `Direct3D 11`, converts `BGRA -> NV12` on the GPU (`ID3D11VideoProcessor`), encodes in real time via Windows Media Foundation Hardware H.264 MFT (NVIDIA RTX NVENC / AMD AMF / Intel QSV) + AAC MFT, and retains GOP-aligned IDR keyframe segments strictly in RAM (`VecDeque`, default `45s`, configurable `30s / 45s / 60s`, ~90 MB RAM cap).
- **WASAPI Audio + Windows 11 Process Loopback** — Captures stereo 48 kHz game/system audio and automatically uses Windows 11 `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`) to exclude `Discord.exe` voice chat when Discord is active, with clean fallback to system WASAPI loopback.
- **Instant Hotkey (`F8` / `Alt+F10`) -> `< 9.5 MB` Discord MP4 -> `CF_HDROP` Clipboard** — Snapshots RAM in microseconds without dropping live capture, muxes the full-quality master clip to `%USERPROFILE%\Videos\FlashClip\<GameName>\clip_YYYYMMDD_HHMMSS.mp4` via `IMFSinkWriter`, runs a hardware-accelerated Media Foundation transcode pass (`IMFSourceReader` -> `IMFSinkWriter`) sized to `((8.8 MB * 8 / duration_sec) - audio_bitrate)` with smart 1080p/720p scaling strictly `< 9.5 MB`, and places the compressed MP4 straight onto the Windows clipboard as `CF_HDROP` for instant `Ctrl+V` paste in Discord.

## Phase 3 release readiness

HDR displays use an FP16 scRGB capture pool and a Direct2D tone-map graph when the adapter exposes verified luminance metadata. Unsupported HDR transitions fail closed and show an explicit tray status. Exported H.264 media is tagged as limited-range BT.709.

Use `flashclip.exe --diagnostics` for a redacted local receipt. Use `flashclip.exe --soak 30 2` for a live RAM-only check with resolution swaps and pause/resume. The release checks are documented in `docs/PERFORMANCE.md`. The diagnostics path never includes paths, titles, process IDs or endpoint IDs.

## Crate Architecture

| Module | Responsibility |
| --- | --- |
| `src/capture.rs` | `Windows.Graphics.Capture` + `Direct3D 11` 60 FPS capture & GPU `ID3D11VideoProcessor` `BGRA -> NV12` pool |
| `src/audio.rs` | Windows 11 Process Loopback (excluding Discord tree) + system WASAPI loopback fallback + silence pacing |
| `src/encoder.rs` | Hardware H.264 MFT (async NVENC HMFT + sync fallback, 1s IDR GOPs, low-latency mode) & AAC MFT |
| `src/ring_buffer.rs` | Pure-Rust GOP-aligned `VecDeque` circular RAM buffer with duration & RAM-cap eviction |
| `src/muxer.rs` | Zero-re-encode MP4 stream-copy muxer via `IMFSinkWriter` |
| `src/transcoder.rs` | Target-bitrate math & hardware-accelerated `< 9.5 MB` Discord MP4 transcoder (`IMFSourceReader` -> `IMFSinkWriter`) |
| `src/clipboard.rs` | Win32 `CF_HDROP` (`DROPFILES`) clipboard placement & synthesized confirmation chime (`PlaySoundW`) |
| `src/tray.rs` | Minimal native Windows system tray (`tray-icon` + `muda`) with Green / Gray / Blue live status icons |
| `src/config.rs` | `config.toml` loader/saver, Win32 global hotkey parser, and foreground `<GameName>` sanitizer |
