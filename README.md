# FlashClip

FlashClip keeps an instant replay of a Windows 11 x64 monitor in RAM. Run `flashclip.exe` as a standard user and open its notification-area menu to check the source, available replay time and audio route. Wait for **Ready** before saving.

| Action | Default | Result |
| --- | --- | --- |
| Quick Discord | F8 | Saves the last 20 seconds as an MP4 under 9,500,000 bytes. Copies the file to the clipboard when the privacy revision and clipboard sequence still match. |
| Full Replay | Alt+F10 | Saves the retained replay at original encoded quality. Leaves the clipboard unchanged. |
| Record to Disk | Alt+F9 | Starts or stops direct-to-disk MP4 recording (`FlashClip_Rec_YYYYMMDD_HHMMSS.mp4`) from the live hardware encoder while keeping Instant Replay active in parallel. |
| Trim for Discord | Tray menu | Selects a range in a saved clip inside the dark Windows 11 trimmer and exports a separate shareable MP4 under 9,500,000 bytes. |
| Pause | Tray menu | Finalizes any active manual recording, stops capture, and clears unsaved replay history. |

**Settings** (native Windows 11 Dark Mode UI) controls the monitor, output preset (`Native`, `4K / 2160p`, `2K / 1440p`, `1080p`, `720p`), frame rate (`30`, `60`, or `120` FPS), smart `Quality` presets (`Compact`, `Balanced (Recommended)`, `High`, `Ultra`, `Custom`) with live bitrate & disk-rate (`MB/min`) guidance, manual bitrate (`1` to `100` Mbps), a non-blocking **`Test (3s)`** video-only quality preview button, memory budget, audio and shortcuts. Hotkey updates are diff-aware so saving unrelated audio or capture settings never rolls back when another app (such as NVIDIA Overlay) occupies an unchanged shortcut—use the tray action, clear the shortcut blank, or pick another key. The default output folder is `Videos\FlashClip` under the current user's profile. A saved clip remains on disk after a paste. FlashClip never uploads it. Check the size limit for your destination.

## Capture and privacy

- Primary records the Windows primary display. Specific waits for the chosen display to reconnect. Active Game follows an eligible game's monitor. Visible chat, overlays and notifications can appear in a monitor recording. Switching the source or capture format starts a new replay.
- The default audio policy excludes the Discord desktop process tree. Ambiguous or unavailable exclusion mutes system audio. Browser calls, other clients and audio already saved can still be present. For stricter isolation, use Game Only with a verified game, or Video Only. Include All can record private conversations.
- The mic, startup and idle pause are off by default. A privacy change clears replay and blocks stale automatic copies. Lock and suspend clear private history. In Active Game mode, switching away can freeze the last gameplay for saving.
- The default is native resolution at 60 fps with a 45-second automatic RAM budget. Replay length is configurable from 5 to 1,800 seconds. Five minutes at the default bitrates plans about 617 MiB plus up to 16 MiB for pinned packets. Actual retention depends on available memory, bitrate and GOP boundaries. GPU surfaces and Windows media components use additional memory.
- Only saves write replay files. Settings and migration can write configuration files. The tray's **Copy Redacted Diagnostics** command replaces the clipboard with a local health report. Review it before sharing. Raw smoke, display and mic listings can contain device identifiers or paths.

## Requirements and limitations

The single Rust executable uses the static MSVC CRT and Windows Graphics Capture, D3D11, Direct2D, Media Foundation and WASAPI. It needs working Windows media components and a compatible hardware H.264 encoder. No separate runtime, capture driver, FFmpeg package or administrator setup is required. Windows capture permission, protected content, remote sessions and individual games can restrict capture. Close other recorders if the hardware encoder is busy.

On active HDR outputs FlashClip requests FP16 scRGB and uses the display peak and Windows SDR white level to map highlights into SDR before NV12 conversion. The target is limited-range BT.709. There is no HDR10 passthrough. If HDR metadata, adapter support or GPU mapping fails, FlashClip retries the same monitor through its SDR capture path and reports that HDR mapping was unavailable. Physical HDR comparisons and additional GPU combinations are tracked in [the verification report](docs/PERFORMANCE.md).

## Portable use and upgrades

An existing `config.toml` beside the executable takes precedence over `%APPDATA%\FlashClip\config.toml`. For portable use, put `schema_version = 2` in a new file beside the executable before first launch. Choose a writable directory. Quit before replacing the executable and back up settings. Migration attempts a `config.toml.v1.bak` backup and preserves legacy shortcut intent. Check both shortcuts and the effective audio route after upgrading. Disable **Start with Windows** before moving or removing the app. To uninstall, quit and remove the executable. Keep or delete your settings and saved clips separately.

## Build and verify

Install stable Rust for `x86_64-pc-windows-msvc`, MSVC build tools and a Windows SDK. From the repository root in PowerShell, run

```powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
./scripts/verify-release.ps1
.\target\release\flashclip.exe --diagnostics | Out-String
```

The standalone probe reports its own process and connected display modes. Use the tray report for a running capture. See [PERFORMANCE.md](docs/PERFORMANCE.md) for interactive verification, release criteria and measured results. [MIT license](LICENSE).
