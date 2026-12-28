# Windows x64 verification

## Measured on December 27–28, 2026

The test desktop ran Windows build 26300.10251 with a GeForce RTX 4070 Ti SUPER and driver 32.0.16.1692. The primary display ran at 2560×1440 and 500 Hz. The secondary ran at 1920×1080 and 165 Hz. Both used SDR. The measurements below describe this desktop workload. Game frame-time impact and long-term leak behavior remain unmeasured.

| Check | Observed result |
| --- | --- |
| MSVC x64 release | 2,310,144 bytes (2.203125 MiB), up 55,808 bytes from Phase 2 |
| Import table | AMD64 PE32+, 24 descriptors for 23 distinct Windows DLLs, no external CRT or delay imports |
| Formatting and Clippy | Passed with warnings denied on all targets |
| Tests | 107 passed, including the original 98. The separate GPU test also passed. |
| Direct2D FP16 test | With a 1,000-nit peak and 200-nit white, eight gray levels mapped to 0, 76, 142, 194, 230, 244, 250 and 252. The warm patch retained R > G > B. |
| Native 1440p60, 300 s | Prior runs ended when the desktop session was interrupted before export. The isolated folder contained zero files at 132 s. |
| Fit 1080p60, 32 MiB fixed | 31.36 MiB charged with no pressure drops. Full 18.75 s, Quick 5,117,080 bytes, Trim 8,989,324 bytes. Limited BT.709 and audio probes passed. |
| Preset changes and steady capture | 720p and native ready in 501 and 601 ms. In 30 s, 1,788 submissions with zero additional dropped slots, 59.99 encoded fps at the last sample and 589 handles. Maximum of two snapshot measurements was 6 µs. |
| Pause and resume | Replay charges returned to zero. Paused process working set 47.05 MiB, private memory 106.30 MiB and 431 handles. Resume reached Ready in a new epoch. |

The standalone probe detected both SDR displays. It reported 2,076,672 private bytes and 180 handles. The smoke and soak checks left the clipboard untouched. The release verification script also rejected a test file with a substituted DLL and a file at exactly 3,000,000 bytes.

The local candidate SHA-256 is `8C1D764F40BE2B3881425B8EDDC5DDF972B82367DC6DDAC6F73A5D0ED3A09559`. Recompute the digest for the exact executable selected for distribution. The Phase 2 reference was 2,254,336 bytes. The shipping target is below 3,000,000 bytes and the absolute ceiling is below 4,000,000.

A five-second trial initially counted startup losses against steady capture. The harness now measures submitted and dropped slot deltas starting at the first Ready sample and rejects loss of 1% or more. A regression test covers that exact boundary. The synthetic two-hour test exercises 432,000 slots and 120 epochs with snapshot pins and lease turnover. It does not exercise the driver for two hours.

## Reproduce locally

Run the build checks in the repository README first. Use an interactive Windows desktop with screen capture allowed. The hotkey rollback tests need access to global hotkeys. In a restricted sandbox, registration and WGC may fail even when they work on the desktop. Hosted CI leaves the hardware-only ramp test disabled.

```powershell
cargo test --locked --lib gpu_scrgb_ramp -- --ignored --nocapture
$exe = Resolve-Path .\target\release\flashclip.exe
& $exe --diagnostics | Out-String
& $exe --soak 30 2 | Out-String
& $exe --smoke-test 24 --monitor primary --preset fit_1080p --fps 60 --buffer-seconds 45 --ram-mib 32 --quick-seconds 5 --verify-both --verify-trim --audio-mode include_all | Out-String
& $exe --smoke-test 300 --monitor primary --preset native --fps 60 --buffer-seconds 300 --quick-seconds 20 --verify-both --verify-trim --audio-mode include_all | Out-String
```

Pipe the GUI executable to PowerShell so the shell waits for completion. Check `$LASTEXITCODE` after each invocation. Smoke captures the chosen monitor and these examples include system audio. Use a controlled desktop with no private content. The test checks the isolated output folder before saving, probes decoded samples and reads back media tags. Full must be 300–302 seconds and Quick must be within one output frame of 20 seconds and below 9,500,000 bytes. Delete only that run's directory under `%TEMP%\FlashClip_Phase3_Smoke` after inspection. The optional `--test-clipboard` flag replaces clipboard contents.

The tray report includes the live epoch and audio state. The standalone probe measures its own process. Neither includes free-form labels, error messages, paths or process identifiers. Raw smoke output can contain private identifiers. Process memory includes media components and allocator overhead. The replay cap applies to charged data including evicted packets pinned by saves. DXGI figures measure this process on the capture adapter. Collect DWM separately.

## Before publishing

1. On a physical HDR desktop, compare a reference ramp, black and white levels, skin tones and highlights against SDR. Toggle HDR and change SDR white while recording. Check the new epoch, mixed-monitor selection and both saved outputs. Test AMD, Intel and hybrid adapters separately. All these combinations remain unverified.
2. After ten minutes of warm-up, run 100 preset or display changes, 50 Alt-Tabs and 20 saves. Include lock and resume. For an additional automated run use `& $exe --soak 7800 100 | Out-String`. It switches presets first, then compares steady samples after 600 seconds and at the end. Check for more than five additional handles or more than 16 MiB of settled GPU growth. Review private bytes, pinned bytes, callbacks, DXGI and DWM trends after 60 seconds paused and after exit.
3. Use five matched 120-second game runs per condition with capture off, paused, native, scaled, Full and Quick. Record median FPS, 1% lows, p95/p99 times and spikes over 4 ms. Target at most 1% median FPS loss and 0.10 ms p99 increase. During motion check fresh frames, stalls and drop rate. Record save latency p50/p95 and snapshot p99 with a target below 1 ms.
4. Record synchronized flashes and clicks every 30 seconds for ten minutes. Decode start, middle and tail through both streams' ends. Require absolute skew at most 50 ms and drift at most 20 ms over five minutes. Sample probes alone cannot certify sync.
5. Check launch as a standard user on a clean Windows 11 machine with just the executable. Verify portable configuration, upgrade, pause, paste without sending, startup removal and uninstall. Confirm Windows CI and the release script on the final artifact. Attach only `flashclip.exe` and include its SHA-256 in the release notes.
