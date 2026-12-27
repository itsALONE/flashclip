# Performance and verification receipt

## Build

- Target: `x86_64-pc-windows-msvc`
- Rust: stable, static MSVC CRT via `.cargo/config.toml`
- Release binary: 2,300,416 bytes (2.19384765625 MiB)
- SHA-256: `E8526795DAA5F6D22AF4AA39F9C7DEF67D93375175DBC10EDE7FFEE976DEF731`
- PE image: AMD64 PE32+, 24 import descriptors, 23 distinct Windows DLLs, no delay imports

## Automated gates

- `cargo fmt --check` passed
- `cargo clippy --locked --all-targets -- -D warnings` passed with zero warnings
- `cargo test --locked` passed with 106 tests and one hardware-only HDR test ignored by default
- The test suite includes policy, capture, audio clock, export, trim, Phase 2 regression, redaction and soak simulations

## Live desktop receipt

Machine configuration used for the receipt was Windows 11 x64 with an NVIDIA adapter, a primary 2560x1440 500 Hz display and a secondary 1920x1080 165 Hz display. Both displays reported SDR during the run.

- Primary capture selected 2560x1440
- Fit1080p output produced 1920x1080 at 60 FPS
- Hardware H.264 encoder negotiated successfully
- Full replay, Quick Discord and non-IDR Trim passed decode and monotonic timestamp checks
- Quick output was 5.768 MiB in the 8 second acceptance run and 4.999 MiB in the 5 second video-only run
- Full and Quick outputs carried limited-range BT.709 tags
- Redacted diagnostics reported fresh frames, duplicates, submitted and encoded counts, IDR interval, replay bytes, process memory, handles and GPU local/non-local usage
- Live Soak passed at 5 seconds with one Fit720p swap and a pause/resume cycle. The deterministic soak test covers 120 epochs and 3,600 frame slots per epoch

A hardware HDR ramp test is available with `cargo test --locked --lib gpu_scrgb_ramp -- --ignored --nocapture`. It passed on the test adapter, with monotonic gray patches and a preserved warm-color patch.

## Reproducing the gates

```powershell
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release --locked
./scripts/verify-release.ps1
.\target\release\flashclip.exe --diagnostics
.\target\release\flashclip.exe --soak 30 2
.\target\release\flashclip.exe --smoke-test 300 --monitor primary --preset native --fps 60 --buffer-seconds 300 --quick-seconds 20 --verify-both --verify-trim --audio-mode include_all
```

The smoke command writes to a unique temporary folder. Remove that folder after inspection. `--test-clipboard` is deliberately opt-in because it replaces the current clipboard contents.

## Interpretation

The receipt records observed behavior on the listed adapter and displays. It does not claim zero frame-time impact, universal HDR support, or an absence of driver-specific issues. Unsupported HDR paths fail closed with an explicit status and require SDR or a validated adapter path.