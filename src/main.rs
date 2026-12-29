#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::bounded;
use muda::MenuId;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, IsDialogMessageW, MSG, SW_SHOWNORMAL, TranslateMessage,
};
use windows_core::{HSTRING, w};

use flashclip::audio::enumerate_mic_endpoints;
use flashclip::budget::MIB;
use flashclip::clipboard::{
    ClipboardCopyOutcome, capture_clipboard_sequence, copy_file_to_clipboard_guarded,
    copy_file_to_clipboard_hdrop, copy_file_to_clipboard_hdrop_guarded, play_confirmation_chime,
    read_clipboard_hdrop_files,
};
use flashclip::config::{
    AudioMode, FlashClipConfig, HOTKEY_ID_FULL, HOTKEY_ID_FULL_ALIAS, HOTKEY_ID_MIC_MUTE,
    HOTKEY_ID_QUICK, HOTKEY_ID_RECORD, MonitorMode, OutputPreset, RamMode,
    is_persistent_monitor_device_path,
};
use flashclip::control_window::{ControlWindow, ControlWindowEvent, HotkeyBindings};
use flashclip::display::{compute_output_dimensions, enumerate_displays};
use flashclip::preview::{QualityPreviewWorker, format_preview_ready_summary};
use flashclip::ring_buffer::HNS_PER_SEC;
use flashclip::runtime::{
    AppMfGuard, CancelledJobTracker, ClipboardStatus, ComThreadGuard, PauseReason, RuntimePhase,
    SaveKind, SupervisorCmd, UiEvent, next_export_job_id,
};
use flashclip::save::{SaveJob, TrimExportJob, execute_save_job, execute_trim_job};
use flashclip::settings::{SettingsUiEvent, SettingsWindow, merge_dirty_settings_onto_live};
use flashclip::startup::{SingleInstanceGuard, StartupSyncOutcome, sync_startup_registration};
use flashclip::timeline::qpc_now_hns;
use flashclip::transcoder::{DISCORD_MAX_BYTES, is_valid_discord_file_size, probe_mp4_file};
use flashclip::tray::{FlashClipTray, TrayCommand, install_menu_event_handler};
use flashclip::trim::{TrimUiEvent, TrimWindow, probe_trim_source};
use flashclip::{CaptureEngine, admits_outcome_auto_clipboard_copy, drain_trim_ui_events};

fn attach_parent_console_if_cli() {
    unsafe {
        let h_out = GetStdHandle(STD_OUTPUT_HANDLE).unwrap_or_default();
        if h_out.is_invalid() || h_out.0.is_null() {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn open_in_explorer_or_default(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if path.extension().is_none() {
        let _ = fs::create_dir_all(path);
    }
    unsafe {
        let target = HSTRING::from(path.as_os_str());
        let _ = ShellExecuteW(None, w!("open"), &target, None, None, SW_SHOWNORMAL);
    }
}

#[derive(Debug, Clone)]
struct SmokeOptions {
    capture_secs: u64,
    monitor_mode: MonitorMode,
    monitor_device_path: String,
    preset: OutputPreset,
    fps: u32,
    buffer_seconds: u32,
    quick_seconds: u32,
    fixed_ram_mib: Option<usize>,
    audio_mode: AudioMode,
    mic_enabled: bool,
    verify_both: bool,
    verify_trim: bool,
    test_clipboard: bool,
    emit_test_tone: bool,
}

impl Default for SmokeOptions {
    fn default() -> Self {
        Self {
            capture_secs: 5,
            monitor_mode: MonitorMode::Primary,
            monitor_device_path: String::new(),
            preset: OutputPreset::Native,
            fps: 60,
            buffer_seconds: 45,
            quick_seconds: 20,
            fixed_ram_mib: None,
            audio_mode: AudioMode::IncludeAll,
            mic_enabled: false,
            verify_both: true,
            verify_trim: false,
            test_clipboard: false,
            emit_test_tone: false,
        }
    }
}

fn parse_smoke_args(args: &[String]) -> Result<SmokeOptions> {
    let mut opts = SmokeOptions::default();
    let mut i = 1usize; // args[0] == "--smoke-test"

    // Optional positional capture_secs right after `--smoke-test`:
    if let Some(tok) = args.get(i)
        && !tok.starts_with("--")
    {
        opts.capture_secs = tok
            .parse::<u64>()
            .with_context(|| format!("Invalid smoke test duration '{tok}'"))?;
        if opts.capture_secs > opts.buffer_seconds as u64 {
            opts.buffer_seconds = (opts.capture_secs as u32).clamp(5, 1800);
        }
        i += 1;
    }

    while i < args.len() {
        match args[i].as_str() {
            "--monitor" => {
                i += 1;
                let val = args.get(i).context("--monitor requires a value")?;
                if val.eq_ignore_ascii_case("primary") {
                    opts.monitor_mode = MonitorMode::Primary;
                } else if val.eq_ignore_ascii_case("active_game") {
                    opts.monitor_mode = MonitorMode::ActiveGame;
                } else if let Some(rest) = val.strip_prefix("specific:") {
                    opts.monitor_mode = MonitorMode::Specific;
                    opts.monitor_device_path = rest.to_string();
                } else {
                    opts.monitor_mode = MonitorMode::Specific;
                    opts.monitor_device_path = val.clone();
                }
            }
            "--preset" => {
                i += 1;
                let val = args.get(i).context("--preset requires a value")?;
                opts.preset = match val.to_ascii_lowercase().as_str() {
                    "native" => OutputPreset::Native,
                    "4k" | "2160p" | "uhd_2160p" | "uhd_4k" => OutputPreset::Uhd2160p,
                    "2k" | "1440p" | "qhd_1440p" | "qhd_2k" => OutputPreset::Qhd1440p,
                    "fhd_1080p" | "1080p" => OutputPreset::Fhd1080p,
                    "hd_720p" | "720p" => OutputPreset::Hd720p,
                    "fit_1080p" => OutputPreset::Fit1080p,
                    "fit_720p" => OutputPreset::Fit720p,
                    other => bail!("Unknown --preset '{other}'"),
                };
            }
            "--fps" => {
                i += 1;
                opts.fps = args
                    .get(i)
                    .context("--fps requires a value")?
                    .parse::<u32>()?;
            }
            "--buffer-seconds" => {
                i += 1;
                opts.buffer_seconds = args
                    .get(i)
                    .context("--buffer-seconds requires a value")?
                    .parse::<u32>()?;
            }
            "--quick-seconds" => {
                i += 1;
                opts.quick_seconds = args
                    .get(i)
                    .context("--quick-seconds requires a value")?
                    .parse::<u32>()?;
            }
            "--ram-mib" => {
                i += 1;
                opts.fixed_ram_mib = Some(
                    args.get(i)
                        .context("--ram-mib requires a value")?
                        .parse::<usize>()?,
                );
            }
            "--audio-mode" => {
                i += 1;
                let val = args.get(i).context("--audio-mode requires a value")?;
                opts.audio_mode = match val.to_ascii_lowercase().as_str() {
                    "exclude_discord" => AudioMode::ExcludeDiscord,
                    "include_all" => AudioMode::IncludeAll,
                    "game_only" => AudioMode::GameOnly,
                    "video_only" => AudioMode::VideoOnly,
                    other => bail!("Unknown --audio-mode '{other}'"),
                };
            }
            "--verify-both" => {
                opts.verify_both = true;
            }
            "--quick-only" => {
                opts.verify_both = false;
            }
            "--mic-enabled" => {
                opts.mic_enabled = true;
            }
            "--verify-trim" => {
                opts.verify_both = true;
                opts.verify_trim = true;
            }
            "--test-clipboard" => {
                opts.test_clipboard = true;
            }
            "--emit-test-tone" => {
                opts.emit_test_tone = true;
            }
            other => bail!("Unrecognized smoke-test flag: '{other}'"),
        }
        i += 1;
    }

    if !(1..=1800).contains(&opts.capture_secs) {
        bail!("Smoke duration must be 1..1800 seconds");
    }
    Ok(opts)
}

fn print_connected_displays() {
    let displays = enumerate_displays();
    println!("Enumerated Active Displays ({}):", displays.len());
    for (idx, d) in displays.iter().enumerate() {
        let key = if d.device_path.is_empty() {
            format!("gdi://{}", d.gdi_name)
        } else {
            d.device_path.clone()
        };
        println!(
            "  [{}] {} | GDI={} | Rect=({},{}..{},{}) | LUID={}:{} | HDR_active={} | Key={}",
            idx,
            d.display_label(),
            d.gdi_name,
            d.rect.left,
            d.rect.top,
            d.rect.right,
            d.rect.bottom,
            d.adapter_luid.HighPart,
            d.adapter_luid.LowPart,
            d.hdr_active,
            key
        );
    }
}

fn print_connected_mics() {
    let mics = enumerate_mic_endpoints();
    println!("Enumerated Active Microphones ({}):", mics.len());
    for (idx, m) in mics.iter().enumerate() {
        println!(
            "  [{}] {} | Default={} | EndpointID={}",
            idx, m.friendly_name, m.is_default, m.endpoint_id
        );
    }
}

/// Live acceptance harness using an isolated output folder and explicit clipboard opt-in (`--test-clipboard`).
fn run_live_smoke_test(opts: SmokeOptions) -> Result<()> {
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED)?;
    let _mf = AppMfGuard::acquire()?;

    println!("=== FlashClip Phase 3 Live Acceptance Test ===");
    print_connected_displays();
    if opts.mic_enabled {
        print_connected_mics();
    }

    let isolated_root = std::env::temp_dir()
        .join("FlashClip_Phase3_Smoke")
        .join(format!("run_{}_{}", std::process::id(), qpc_now_hns()));
    fs::create_dir_all(isolated_root.parent().context("Missing smoke directory")?)?;
    fs::create_dir(&isolated_root)?;

    let mut cfg = FlashClipConfig {
        monitor_mode: opts.monitor_mode,
        monitor_device_path: opts.monitor_device_path.clone(),
        output_preset: opts.preset,
        fps: opts.fps,
        buffer_seconds: opts.buffer_seconds,
        quick_seconds: opts.quick_seconds,
        audio_mode: opts.audio_mode,
        mic_enabled: opts.mic_enabled,
        output_dir: isolated_root.clone(),
        ..Default::default()
    };
    if let Some(mib) = opts.fixed_ram_mib {
        cfg.ram_mode = RamMode::Fixed;
        cfg.max_ram_mib = mib;
    } else {
        cfg.ram_mode = RamMode::Auto;
    }
    cfg.validate_and_normalize()?;

    println!("Isolated Output   : {}", isolated_root.display());
    println!(
        "Target Policy     : mode={:?}, preset={}, fps={}, buffer={}s, quick={}s, ram={:?}, audio={:?}",
        cfg.monitor_mode,
        cfg.output_preset.label(),
        cfg.fps,
        cfg.buffer_seconds,
        cfg.effective_quick_seconds(),
        cfg.ram_mode,
        cfg.audio_mode
    );

    let mut engine = CaptureEngine::start(&cfg);

    let target_wait_secs = opts.capture_secs.max(3);
    let deadline = Instant::now() + Duration::from_secs(target_wait_secs + 10);
    let mut last_tone = Instant::now() - Duration::from_secs(5);
    let mut reached = false;

    while Instant::now() < deadline {
        let st = engine.status();
        if let RuntimePhase::Faulted(err) = st.phase {
            bail!("CaptureEngine faulted during smoke test: {err}");
        }
        if opts.emit_test_tone && last_tone.elapsed() >= Duration::from_secs(2) {
            last_tone = Instant::now();
            play_confirmation_chime();
        }
        let buffered = engine.ring_buffer().lock().buffered_duration_secs();
        // When testing an intentional low-RAM cap (`--ram-mib`), allow finishing once either `capture_secs`
        // OR the estimated RAM-constrained ceiling duration has stabilized!
        let required_buffered = if opts.fixed_ram_mib.is_some() {
            (opts.capture_secs as f64).min((st.estimated_secs.saturating_sub(1).max(2)) as f64)
        } else {
            opts.capture_secs as f64
        };

        if matches!(st.phase, RuntimePhase::Ready) && buffered >= required_buffered {
            // If testing low-cap eviction, keep feeding until wall-clock `capture_secs` has actually elapsed!
            if opts.fixed_ram_mib.is_none()
                || deadline.saturating_duration_since(Instant::now()) <= Duration::from_secs(10)
            {
                reached = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }

    let st = engine.status();
    println!(
        "Resolved Source   : {} ({}x{} -> {}x{} @ {} FPS)",
        st.source_label,
        st.source_width,
        st.source_height,
        st.output_width,
        st.output_height,
        st.target_fps
    );
    println!(
        "Hardware Encoder  : {} (hardware={})",
        st.encoder_name, st.is_hardware_encoder
    );
    println!(
        "Effective Audio   : {} | {}",
        st.audio_route.short_label(),
        st.mic_status.short_label()
    );
    println!(
        "RAM Budget & Ring : {:.2}s buffered across {} GOPs | charged={:.2} MiB | planned={} MiB | ceiling={} MiB | shortfall={:?}",
        st.buffered_secs,
        st.gop_count,
        (st.charged_bytes as f64) / (MIB as f64),
        st.planned_mib,
        st.ceiling_mib,
        st.shortfall_notice
    );

    print!("{}", flashclip::diagnostics::report(Some(&st)));
    if st.charged_bytes > st.cap_bytes {
        bail!("Replay exceeded the active memory cap");
    }
    if !reached {
        bail!(
            "Failed reaching target buffered duration ({:.2}s buffered vs {}s requested; phase={:?})",
            st.buffered_secs,
            opts.capture_secs,
            st.phase
        );
    }

    // Verify source & output resolution match requested monitor & preset!
    let displays = enumerate_displays();
    if cfg.monitor_mode != MonitorMode::ActiveGame {
        use flashclip::display::{DisplayResolution, MonitorSpec, resolve_display_from_candidates};
        let spec = MonitorSpec::from_config(cfg.monitor_mode, &cfg.monitor_device_path);
        let DisplayResolution::Resolved(expected) =
            resolve_display_from_candidates(&displays, &spec)
        else {
            bail!("Requested monitor disconnected during verification");
        };
        if (st.source_width, st.source_height) != (expected.width, expected.height)
            || st.source_label != expected.short_label()
            || st.hdr_warning != expected.hdr_active
        {
            bail!("Capture source or HDR mode differs from requested monitor");
        }
    }
    let (exp_out_w, exp_out_h) =
        compute_output_dimensions(st.source_width, st.source_height, cfg.output_preset)?;
    if st.output_width != exp_out_w || st.output_height != exp_out_h {
        bail!(
            "Output preset dimensions mismatch: expected {}x{}, got {}x{}",
            exp_out_w,
            exp_out_h,
            st.output_width,
            st.output_height
        );
    }

    if fs::read_dir(&isolated_root)?.next().is_some() {
        bail!("Unexpected disk output before save");
    }
    let clip_seq_before = capture_clipboard_sequence();

    // 1. Test Alt+F10 Full Replay first (while capture continues running!), then release snapshot:
    if opts.verify_both {
        let lock_start = Instant::now();
        let mut full_snap = engine
            .snapshot()
            .context("Full Replay snapshot returned None")?;
        println!("Full snapshot us={}", lock_start.elapsed().as_micros());
        full_snap.game_name = "Smoke".to_string();

        let full_out = execute_save_job(
            SaveJob {
                kind: SaveKind::FullReplay,
                privacy_revision: 1,
                snapshot: full_snap, // Consumed by value & streamed block-by-block!
                output_root: isolated_root.clone(),
                clipboard_seq: clip_seq_before,
                play_chime_on_success: false,
            },
            None,
        )
        .context("Full Replay save failed")?;

        let master_path = full_out
            .master_path
            .as_ref()
            .context("Missing Full Replay master_path")?;
        let master_probe = probe_mp4_file(master_path)?;
        println!(
            "Alt+F10 Full MP4  : {} ({} bytes = {:.2} MB, {}x{}, {:.2}s, frames_probed={}, audio_pkts={}, monotonic={}) in {} ms",
            master_path.display(),
            master_probe.file_bytes,
            (master_probe.file_bytes as f64) / 1_000_000.0,
            master_probe.width,
            master_probe.height,
            master_probe.duration_secs,
            master_probe.decoded_video_frames,
            master_probe.decoded_audio_packets,
            master_probe.monotonic_timestamps,
            full_out.elapsed_ms
        );

        println!("Full BT.709 limited: {}", master_probe.bt709_limited);
        if !master_probe.bt709_limited {
            bail!("Missing limited BT.709 media tags in Full");
        }
        if opts.fixed_ram_mib.is_none()
            && !(opts.capture_secs as f64..=opts.capture_secs as f64 + 2.)
                .contains(&master_probe.duration_secs)
        {
            bail!("Full duration outside requested window");
        }
        if master_probe.width != exp_out_w || master_probe.height != exp_out_h {
            bail!(
                "Full Replay MP4 dimensions {}x{} != expected {}x{}",
                master_probe.width,
                master_probe.height,
                exp_out_w,
                exp_out_h
            );
        }
        if cfg.audio_mode.has_audio()
            && (!master_probe.has_audio || master_probe.decoded_audio_packets == 0)
        {
            bail!("Full Replay MP4 missing expected decodable audio track");
        }
        if !opts.test_clipboard && capture_clipboard_sequence() != clip_seq_before {
            log::warn!("Clipboard sequence changed externally during Full Replay test");
        }

        // Optional Phase 2 Trimmer verification against the finalized Full Replay MP4:
        if opts.verify_trim {
            let trim_info = probe_trim_source(master_path)?;
            let dur_hns = trim_info.duration_hns;
            // Exercise a non-IDR start and limit the verification cut to 20 seconds.
            let in_hns = (12_500_000_i64).min(dur_hns / 4);
            let out_hns = (dur_hns - 3_000_000)
                .max(in_hns + 10_000_000)
                .min(dur_hns)
                .min(in_hns + 20 * HNS_PER_SEC);
            let trim_out = execute_trim_job(
                TrimExportJob {
                    source_path: master_path.clone(),
                    trim_start_hns: in_hns,
                    trim_end_hns: out_hns,
                    output_root: isolated_root.clone(),
                    privacy_revision: 1,
                    clipboard_seq: clip_seq_before,
                    play_chime_on_success: false,
                },
                None,
            )
            .context("Phase 2 TrimExportJob failed")?;

            let trim_share = trim_out
                .share_path
                .as_ref()
                .context("Missing TrimDiscord share_path")?;
            let trim_probe = probe_mp4_file(trim_share)?;
            println!(
                "Phase 2 Trim MP4  : {} ({} bytes = {:.3} MB, {}x{}, {:.2}s cut vs {:.2}s expected, audio_pkts={}, monotonic={}) in {} ms",
                trim_share.display(),
                trim_probe.file_bytes,
                (trim_probe.file_bytes as f64) / 1_000_000.0,
                trim_probe.width,
                trim_probe.height,
                trim_probe.duration_secs,
                ((out_hns - in_hns) as f64) / (HNS_PER_SEC as f64),
                trim_probe.decoded_audio_packets,
                trim_probe.monotonic_timestamps,
                trim_out.elapsed_ms
            );
            if !trim_probe.bt709_limited
                || (cfg.audio_mode.has_audio() && trim_probe.decoded_audio_packets == 0)
            {
                bail!("Trim missing limited BT.709 tags or expected audio");
            }
            if !is_valid_discord_file_size(trim_probe.file_bytes) {
                bail!(
                    "Trimmed Discord MP4 violated <9,500,000 byte limit: {}",
                    trim_probe.file_bytes
                );
            }
            if !master_path.exists() {
                bail!("Original Full Replay master MP4 was not preserved during trim!");
            }
            if opts.test_clipboard {
                copy_file_to_clipboard_hdrop(trim_share)?;
                let clip_files = read_clipboard_hdrop_files()?;
                let exp_c = fs::canonicalize(trim_share).unwrap_or_else(|_| trim_share.clone());
                let got_c = clip_files
                    .first()
                    .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
                    .context("CF_HDROP empty after trim copy")?;
                if exp_c != got_c {
                    bail!(
                        "Trim CF_HDROP mismatch: expected {}, got {}",
                        exp_c.display(),
                        got_c.display()
                    );
                }
            }
        }
    }

    // Let live capture continue for 400 ms after Full Replay to confirm uninterrupted live buffering:
    thread::sleep(Duration::from_millis(400));

    // 2. Test F8 Quick Discord `< 9.5 MB` tail save:
    let expected_quick_secs =
        (cfg.effective_quick_seconds() as f64).min(engine.status().buffered_secs);
    let lock_start = Instant::now();
    let mut quick_snap = engine
        .snapshot_tail(cfg.effective_quick_seconds())
        .context("Quick Discord snapshot_tail returned None")?;
    println!("Quick snapshot us={}", lock_start.elapsed().as_micros());
    quick_snap.game_name = "Smoke".to_string();

    let quick_out = execute_save_job(
        SaveJob {
            kind: SaveKind::QuickDiscord,
            privacy_revision: 1,
            snapshot: quick_snap,
            output_root: isolated_root.clone(),
            clipboard_seq: capture_clipboard_sequence(),
            play_chime_on_success: false,
        },
        None,
    )
    .context("Quick Discord save failed")?;

    let share_path = quick_out
        .share_path
        .as_ref()
        .context("Missing Quick Discord share_path")?;
    let share_probe = probe_mp4_file(share_path)?;
    println!(
        "F8 Discord <9.5MB : {} ({} bytes = {:.3} MB, {}x{}, {:.2}s, frames_probed={}, audio_pkts={}, monotonic={}) in {} ms",
        share_path.display(),
        share_probe.file_bytes,
        (share_probe.file_bytes as f64) / 1_000_000.0,
        share_probe.width,
        share_probe.height,
        share_probe.duration_secs,
        share_probe.decoded_video_frames,
        share_probe.decoded_audio_packets,
        share_probe.monotonic_timestamps,
        quick_out.elapsed_ms
    );

    println!("Quick BT.709 limited: {}", share_probe.bt709_limited);
    if !is_valid_discord_file_size(share_probe.file_bytes) {
        bail!(
            "Quick Discord MP4 violated strict <9,500,000 byte limit: {} >= {}",
            share_probe.file_bytes,
            DISCORD_MAX_BYTES
        );
    }
    if cfg.audio_mode.has_audio()
        && (!share_probe.has_audio || share_probe.decoded_audio_packets == 0)
    {
        bail!("Quick Discord MP4 missing expected decodable audio track");
    }
    if opts.capture_secs >= (cfg.effective_quick_seconds() as u64) + 2 {
        let diff = (share_probe.duration_secs - (cfg.effective_quick_seconds() as f64)).abs();
        if diff > share_probe.fps_den as f64 / share_probe.fps_num.max(1) as f64 + 0.000001 {
            bail!(
                "Quick Discord duration {:.2}s drifted from requested {}s (expected ~{:.2}s)",
                share_probe.duration_secs,
                cfg.effective_quick_seconds(),
                expected_quick_secs
            );
        }
    }

    if !share_probe.bt709_limited {
        bail!("Missing limited BT.709 media tags");
    }
    if opts.test_clipboard {
        copy_file_to_clipboard_hdrop(share_path)?;
        let clip_files = read_clipboard_hdrop_files()?;
        println!("Clipboard CF_HDROP: {:?}", clip_files);
        let exp_canon = fs::canonicalize(share_path).unwrap_or_else(|_| share_path.clone());
        let got_canon = clip_files
            .first()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .context("CF_HDROP clipboard returned empty file list")?;
        if exp_canon != got_canon {
            bail!(
                "CF_HDROP mismatch: expected {}, got {}",
                exp_canon.display(),
                got_canon.display()
            );
        }
    } else {
        println!("Clipboard Opt-In  : skipped (user clipboard preserved untouched)");
    }

    engine.stop_and_join();
    println!("ACCEPTANCE TEST PASSED!");
    Ok(())
}

/// Exercise the real worker and active adapter without saving, reading user
/// configuration, registering hotkeys, opening audio, or touching the clipboard.
fn run_soak(args: &[String]) -> Result<()> {
    use flashclip::diagnostics::{ProcessStats, report};
    use flashclip::runtime::RuntimeStatusSnapshot;
    let seconds = args
        .get(1)
        .context("Expected --soak <seconds> [cycles]")?
        .parse::<u64>()?;
    let cycles = args
        .get(2)
        .map(|v| v.parse::<u64>())
        .transpose()?
        .unwrap_or(0);
    if args.len() > 3 || !(3..=86400).contains(&seconds) || cycles > 1000 {
        bail!("Use 3..86400 steady seconds and 0..1000 preset changes");
    }
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED)?;
    let _mf = AppMfGuard::acquire()?;
    let mut cfg = FlashClipConfig {
        audio_mode: AudioMode::VideoOnly,
        buffer_seconds: 30,
        ..Default::default()
    };
    cfg.validate_and_normalize()?;
    let mut engine = CaptureEngine::start(&cfg);
    let wait = |paused: bool, previous: Option<u64>| -> Result<RuntimeStatusSnapshot> {
        let start = Instant::now();
        loop {
            let s = engine.status();
            if matches!(s.phase, RuntimePhase::Faulted(_))
                || start.elapsed() > Duration::from_secs(15)
            {
                bail!("Transition failed\n{}", report(Some(&s)));
            }
            let reached = if paused {
                matches!(s.phase, RuntimePhase::Paused(_))
            } else {
                matches!(s.phase, RuntimePhase::Ready)
                    && Some(s.epoch) != previous
                    && s.frames.encoded > 0
            };
            if reached {
                return Ok(s);
            }
            thread::sleep(Duration::from_millis(100));
        }
    };
    let mut ready = wait(false, None)?;
    for i in 0..cycles {
        let start = Instant::now();
        cfg.output_preset = if i % 2 == 0 {
            OutputPreset::Fit720p
        } else {
            OutputPreset::Native
        };
        engine.send_cmd(SupervisorCmd::ApplyConfig {
            revision: i + 2,
            config: Box::new(cfg.clone()),
        });
        ready = wait(false, Some(ready.epoch))?;
        let expected =
            compute_output_dimensions(ready.source_width, ready.source_height, cfg.output_preset)?;
        if expected != (ready.output_width, ready.output_height)
            || start.elapsed() > Duration::from_secs(2)
        {
            bail!("Preset change did not reach the requested dimensions within 2 seconds");
        }
        println!(
            "swap={} ready_ms={} first_idr_ms={:?}",
            i + 1,
            start.elapsed().as_millis(),
            ready.frames.first_idr_ms
        );
    }
    let start = Instant::now();
    let mut last = ready.clone();
    let mut last_progress = start;
    let mut next_sample = 0;
    let mut baseline = None;
    let mut peak_private = 0;
    let mut snapshot_max_us = 0;
    loop {
        let t = start.elapsed().as_secs();
        let s = engine.status();
        if s.epoch != last.epoch
            || s.phase != RuntimePhase::Ready
            || s.charged_bytes > s.cap_bytes
            || s.pressure_drops > last.pressure_drops
        {
            bail!("Unstable steady capture\n{}", report(Some(&s)));
        }
        if s.frames.encoded > last.frames.encoded {
            last_progress = Instant::now();
        }
        if last_progress.elapsed() > Duration::from_secs(3) {
            bail!("Encoder stalled");
        }
        if t >= next_sample || t >= seconds {
            let sample = ProcessStats::sample();
            peak_private = peak_private.max(sample.private_bytes.unwrap_or_default());
            let before = Instant::now();
            let snapshot = engine.snapshot().context("Missing replay")?;
            snapshot_max_us = snapshot_max_us.max(before.elapsed().as_micros());
            if snapshot.epoch != s.epoch || snapshot.audio_config.is_some() {
                bail!("Unexpected epoch or audio");
            }
            drop(snapshot);
            println!("steady_s={t}\n{}", report(Some(&s)));
            // Compare settled states only. Short smoke runs skip the trend gate.
            if t >= 600 && seconds >= 660 {
                let (base, gpu) = baseline.get_or_insert((sample, s.frames.gpu_bytes));
                if t >= seconds {
                    flashclip::diagnostics::check_growth(*base, sample, *gpu, s.frames.gpu_bytes)?;
                }
            }
            next_sample = t + 30;
        }
        last = s;
        if t >= seconds {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    flashclip::diagnostics::check_steady_capture(&ready, &last)?;
    engine.set_paused(true);
    let paused = wait(true, None)?;
    if paused.charged_bytes != 0 || engine.snapshot().is_some() {
        bail!("Replay retained after manual pause");
    }
    println!(
        "{}\npeak_sampled_private={peak_private} snapshot_max_us={snapshot_max_us}",
        report(Some(&paused))
    );
    engine.set_paused(false);
    wait(false, Some(last.epoch))?;
    engine.stop_and_join();
    println!("SOAK PASSED");
    Ok(())
}

fn run_desktop_tray_app() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    flashclip::ui_theme::enable_win11_dark_app_and_menus();

    // Enforce single tray instance per desktop session:
    let Some(_instance_guard) = SingleInstanceGuard::try_acquire_default()? else {
        return Ok(());
    };

    let _com = ComThreadGuard::init(COINIT_APARTMENTTHREADED)?;
    let _mf = AppMfGuard::acquire()?;

    let (mut cfg, load_report) = FlashClipConfig::load_or_create()?;
    let cfg_path = load_report.path.clone();

    // Heal moved portable `.exe` path in HKCU\...\Run when `start_with_windows` is enabled,
    // or ensure owned value is removed when disabled:
    if let Ok(exe_path) = std::env::current_exe() {
        let _ = sync_startup_registration(cfg.start_with_windows, &exe_path);
    }

    let (win_ev_tx, win_ev_rx) = bounded::<ControlWindowEvent>(128);
    let control_win = ControlWindow::create(win_ev_tx)?;
    let wake_handle = control_win.wake_handle();

    let (menu_tx, menu_rx) = bounded::<MenuId>(64);
    install_menu_event_handler(menu_tx, wake_handle);

    let (settings_ev_tx, settings_ev_rx) = bounded::<SettingsUiEvent>(32);
    let (trim_ev_tx, trim_ev_rx) = bounded::<TrimUiEvent>(32);
    let mut settings_win: Option<SettingsWindow> = None;
    let mut trim_win: Option<TrimWindow> = None;
    let mut preview_worker = QualityPreviewWorker::new(wake_handle);
    let mut active_preview_job_id: Option<u64> = None;

    let (mut hotkeys, hk_warnings) = HotkeyBindings::register_initial(control_win.hwnd(), &cfg);
    let mut known_displays = enumerate_displays();

    let mut tray = FlashClipTray::new(
        &cfg,
        &known_displays,
        &hotkeys.quick_label,
        &hotkeys.full_label,
        &hotkeys.record_label,
    )?;

    let (ui_ev_tx, ui_ev_rx) = bounded::<UiEvent>(128);
    let mut engine = CaptureEngine::start_with_ui(&cfg, ui_ev_tx, Some(wake_handle));

    let mut config_revision: u64 = 1;
    let privacy_gate = engine.privacy_gate().clone();
    let mut persisted_disk_cfg = cfg.sanitized_for_toml_persistence(None).0;
    let mut ui_session_locked = false;
    let mut ui_system_suspended = false;
    let cancelled_jobs = CancelledJobTracker::new();
    let mut last_discord_clip: Option<PathBuf> = None;
    let mut latest_master_clip: Option<PathBuf> = None;
    let mut transient_notice: Option<(String, Instant)> = load_report
        .notices
        .first()
        .cloned()
        .or_else(|| hk_warnings.first().cloned())
        .map(|n| (n, Instant::now() + Duration::from_secs(12)));

    tray.apply_runtime_status(
        &engine.status(),
        transient_notice.as_ref().map(|(s, _)| s.as_str()),
    );

    let mut msg = MSG::default();
    let mut running = true;

    // Event-driven STA message pump (`GetMessageW` sleeps at 0.00% CPU until input, timer, or worker `WM_APP_WAKE`!).
    while running {
        let gm = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if gm.0 <= 0 {
            break;
        }
        unsafe {
            let handled_by_settings = settings_win
                .as_ref()
                .filter(|w| w.is_alive())
                .is_some_and(|w| IsDialogMessageW(w.hwnd(), &msg).as_bool());
            let handled_by_trim = !handled_by_settings
                && trim_win
                    .as_ref()
                    .filter(|w| w.is_alive())
                    .is_some_and(|w| IsDialogMessageW(w.hwnd(), &msg).as_bool());
            if !handled_by_settings && !handled_by_trim {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // 1. Drain Win32 control window broadcasts & global hotkeys:
        while let Ok(wev) = win_ev_rx.try_recv() {
            match wev {
                ControlWindowEvent::HotkeyPressed(hk_id) => {
                    let pressed_qpc = qpc_now_hns();
                    let clip_seq = capture_clipboard_sequence();
                    let priv_rev = privacy_gate.current_revision();
                    if hk_id == HOTKEY_ID_QUICK {
                        engine.send_cmd(SupervisorCmd::Save {
                            job_id: next_export_job_id(),
                            kind: SaveKind::QuickDiscord,
                            pressed_qpc_hns: pressed_qpc,
                            clipboard_seq: clip_seq,
                            privacy_revision: priv_rev,
                        });
                    } else if hk_id == HOTKEY_ID_FULL || hk_id == HOTKEY_ID_FULL_ALIAS {
                        engine.send_cmd(SupervisorCmd::Save {
                            job_id: next_export_job_id(),
                            kind: SaveKind::FullReplay,
                            pressed_qpc_hns: pressed_qpc,
                            clipboard_seq: clip_seq,
                            privacy_revision: priv_rev,
                        });
                    } else if hk_id == HOTKEY_ID_RECORD {
                        engine.send_cmd(SupervisorCmd::ToggleRecording);
                    } else if hk_id == HOTKEY_ID_MIC_MUTE && cfg.mic_enabled {
                        let mut next_cfg = cfg.clone();
                        next_cfg.mic_muted = !cfg.mic_muted;
                        if privacy_gate.on_audio_config_change(&cfg, &next_cfg) {
                            last_discord_clip = None;
                            tray.set_last_clip_available(None);
                        }
                        cfg = next_cfg;
                        engine.send_cmd(SupervisorCmd::SetMicMuted(cfg.mic_muted));
                        tray.sync_config_checks(
                            &cfg,
                            &hotkeys.quick_label,
                            &hotkeys.full_label,
                            &hotkeys.record_label,
                        );
                        if let Some(ref sw) = settings_win {
                            sw.sync_external_live_config(&cfg);
                        }
                        if cfg
                            .save_to_atomic_with_fallback(&cfg_path, Some(&persisted_disk_cfg))
                            .is_ok()
                        {
                            persisted_disk_cfg = cfg
                                .sanitized_for_toml_persistence(Some(&persisted_disk_cfg))
                                .0;
                        }
                        let msg_txt = if cfg.mic_muted {
                            "Microphone muted"
                        } else {
                            "Microphone unmuted"
                        };
                        transient_notice =
                            Some((msg_txt.to_string(), Instant::now() + Duration::from_secs(4)));
                    }
                }
                ControlWindowEvent::DisplayChanged => {
                    engine.send_cmd(SupervisorCmd::DisplayTopologyChanged);
                }
                ControlWindowEvent::SessionLocked => {
                    ui_session_locked = true;
                    privacy_gate.bump();
                    last_discord_clip = None;
                    tray.set_last_clip_available(None);
                    engine.send_cmd(SupervisorCmd::CancelActiveSave);
                    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SessionLocked));
                }
                ControlWindowEvent::SessionUnlocked => {
                    ui_session_locked = false;
                    engine.send_cmd(SupervisorCmd::Resume(PauseReason::SessionLocked));
                }
                ControlWindowEvent::SystemSuspending => {
                    ui_system_suspended = true;
                    privacy_gate.bump();
                    last_discord_clip = None;
                    tray.set_last_clip_available(None);
                    engine.send_cmd(SupervisorCmd::CancelActiveSave);
                    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SystemSuspended));
                }
                ControlWindowEvent::SystemResumed => {
                    ui_system_suspended = false;
                    engine.send_cmd(SupervisorCmd::Resume(PauseReason::SystemSuspended));
                }
                ControlWindowEvent::TimerTick | ControlWindowEvent::Wake => {}
            }
        }

        // 1b. Drain native TrimWindow close/cancel/submit events BEFORE processing `ui_ev_rx` `SaveCompleted` outcomes
        // so closing/cancelling a trim window in the same loop turn ALWAYS suppresses any queued completion & clipboard copy!
        drain_trim_ui_events(
            &trim_ev_rx,
            &mut trim_win,
            &cancelled_jobs,
            ui_session_locked || ui_system_suspended,
            |job_id| {
                engine.send_cmd(SupervisorCmd::CancelJob { job_id });
            },
            |job_id, source_path, in_hns, out_hns| {
                engine.send_cmd(SupervisorCmd::SubmitTrim {
                    job_id,
                    source_path,
                    trim_start_hns: in_hns,
                    trim_end_hns: out_hns,
                    clipboard_seq: capture_clipboard_sequence(),
                    privacy_revision: privacy_gate.current_revision(),
                });
            },
        );

        // 1c. Drain native SettingsWindow events BEFORE `ui_ev_rx` so privacy-tightening settings apply immediately:
        while let Ok(sev) = settings_ev_rx.try_recv() {
            match sev {
                SettingsUiEvent::WindowClosed => {
                    preview_worker.request_cancel();
                    active_preview_job_id = None;
                    settings_win = None;
                }
                SettingsUiEvent::PreviewRequested(req) => match preview_worker.try_start(*req) {
                    Some(job_id) => {
                        active_preview_job_id = Some(job_id);
                    }
                    None => {
                        if let Some(ref sw) = settings_win {
                            sw.notify_preview_finished(Err(
                                "A 3-second quality preview is already running.",
                            ));
                        }
                    }
                },
                SettingsUiEvent::ApplyRequested {
                    draft,
                    dirty,
                    close_on_success,
                } => {
                    let mut merged = merge_dirty_settings_onto_live(&cfg, &draft, &dirty);
                    if let Err(e) = merged.validate_and_normalize() {
                        if let Some(ref sw) = settings_win {
                            sw.notify_apply_outcome(
                                None,
                                &format!("Validation failed: {e}"),
                                false,
                            );
                        }
                        continue;
                    }

                    // 1. Diff-aware OS hotkey update:
                    //    - Unchanged hotkeys are NEVER torn down or re-registered.
                    //    - Already-conflicted unchanged hotkeys (e.g. NVIDIA Overlay holding Alt+F10) emit a
                    //      non-blocking warning without rolling back audio/capture settings!
                    //    - Only newly edited conflicting hotkeys reject & roll back cleanly.
                    let hk_diff = match hotkeys.apply_config_diff(&cfg, &merged) {
                        Ok(outcome) => outcome,
                        Err(hk_err) => {
                            if let Some(ref sw) = settings_win {
                                sw.notify_apply_outcome(None, &format!("{hk_err}"), false);
                            }
                            continue;
                        }
                    };

                    // 2. Sync per-user Windows Startup registry entry if changed:
                    let mut extra_warnings: Vec<String> = Vec::new();
                    if let Some(hk_warn) = hk_diff.conflict_warning {
                        extra_warnings.push(hk_warn);
                    }
                    if merged.start_with_windows != cfg.start_with_windows
                        && let Ok(exe_path) = std::env::current_exe()
                    {
                        match sync_startup_registration(merged.start_with_windows, &exe_path) {
                            Ok(StartupSyncOutcome::SkippedForeignValue { existing }) => {
                                extra_warnings.push(format!(
                                    "Startup registry left untouched (foreign entry: {existing})"
                                ));
                            }
                            Ok(_) => {}
                            Err(e) => {
                                extra_warnings.push(format!("Startup registry warning: {e}"));
                            }
                        }
                    }

                    // 3. Enforce privacy gate on any audio/mic route or mic-mute tightening transition:
                    if privacy_gate.on_audio_config_change(&cfg, &merged) {
                        last_discord_clip = None;
                        tray.set_last_clip_available(None);
                    }

                    cfg = merged;
                    config_revision += 1;
                    engine.send_cmd(SupervisorCmd::ApplyConfig {
                        revision: config_revision,
                        config: Box::new(cfg.clone()),
                    });
                    tray.sync_config_checks(
                        &cfg,
                        &hotkeys.quick_label,
                        &hotkeys.full_label,
                        &hotkeys.record_label,
                    );

                    let has_warning = !extra_warnings.is_empty();
                    let status_note = match cfg
                        .save_to_atomic_with_fallback(&cfg_path, Some(&persisted_disk_cfg))
                    {
                        Err(e) => format!("Applied for session only (config write failed: {e})"),
                        Ok(persist_notice) => {
                            persisted_disk_cfg = cfg
                                .sanitized_for_toml_persistence(Some(&persisted_disk_cfg))
                                .0;
                            if let Some(pn) = persist_notice {
                                extra_warnings.push(pn);
                            }
                            if extra_warnings.is_empty() {
                                "Settings applied and saved.".to_string()
                            } else {
                                format!("Settings saved · {}", extra_warnings.join(" · "))
                            }
                        }
                    };
                    let has_warning = has_warning || !extra_warnings.is_empty();

                    if let Some(ref sw) = settings_win {
                        sw.notify_apply_outcome_with_warning(
                            Some(&cfg),
                            &status_note,
                            has_warning,
                            close_on_success,
                        );
                    }
                    if close_on_success {
                        preview_worker.request_cancel();
                        active_preview_job_id = None;
                        settings_win = None;
                    }
                    transient_notice = Some((status_note, Instant::now() + Duration::from_secs(6)));
                }
            }
        }

        // 1d. Drain finished 3-second video-only quality preview results — strictly matching `active_preview_job_id`
        // so closing & reopening Settings mid-preview NEVER launches a stale video player or overwrites the new window!
        if let Some((job_id, preview_res)) = preview_worker.try_recv_outcome()
            && active_preview_job_id == Some(job_id)
        {
            active_preview_job_id = None;
            if let Some(ref sw) = settings_win
                && sw.is_alive()
            {
                match preview_res {
                    Ok(outcome) => {
                        open_in_explorer_or_default(&outcome.path);
                        let summary = format_preview_ready_summary(&outcome, true);
                        sw.notify_preview_finished(Ok(&summary));
                    }
                    Err(err_msg) => {
                        sw.notify_preview_finished(Err(&err_msg));
                    }
                }
            }
        }

        // 2. Drain background supervisor & save worker notifications:
        while let Ok(uev) = ui_ev_rx.try_recv() {
            match uev {
                UiEvent::StateUpdated => {}
                UiEvent::PrivacyBoundaryReset => {
                    last_discord_clip = None;
                    tray.set_last_clip_available(None);
                }
                UiEvent::DisplaysUpdated(list) => {
                    known_displays = list;
                    tray.sync_display_list(&known_displays, &cfg);
                    tray.sync_config_checks(
                        &cfg,
                        &hotkeys.quick_label,
                        &hotkeys.full_label,
                        &hotkeys.record_label,
                    );
                }
                UiEvent::SaveRejectedBusy { job_id, kind } => {
                    if kind == SaveKind::TrimDiscord
                        && let Some(ref tw) = trim_win
                    {
                        let _ =
                            tw.notify_job_finished(job_id, "Another save/trim is already running.");
                    }
                    transient_notice = Some((
                        "Saving already in progress".to_string(),
                        Instant::now() + Duration::from_secs(4),
                    ));
                }
                UiEvent::SaveRejectedEmpty {
                    job_id,
                    kind: _,
                    reason,
                } => {
                    if let Some(ref tw) = trim_win {
                        let _ = tw.notify_job_finished(job_id, &reason);
                    }
                    transient_notice = Some((reason, Instant::now() + Duration::from_secs(5)));
                }
                UiEvent::SaveCompleted(Ok(outcome)) => {
                    if cancelled_jobs.is_cancelled(outcome.job_id) {
                        let label_kind = if outcome.kind == SaveKind::TrimDiscord {
                            "trimmed Discord clip"
                        } else {
                            "clip"
                        };
                        let msg_txt = format!("Cancelled {label_kind} · Auto-copy suppressed");
                        if outcome.kind == SaveKind::TrimDiscord
                            && let Some(ref tw) = trim_win
                        {
                            let _ = tw.notify_job_finished(outcome.job_id, &msg_txt);
                        }
                        transient_notice = Some((msg_txt, Instant::now() + Duration::from_secs(6)));
                        continue;
                    }

                    match outcome.kind {
                        SaveKind::FullReplay => {
                            if outcome.play_chime {
                                play_confirmation_chime();
                            }
                            if let Some(ref mp) = outcome.master_path {
                                latest_master_clip = Some(mp.clone());
                            }
                            let name = outcome
                                .master_path
                                .as_ref()
                                .and_then(|p| p.file_name())
                                .and_then(|n| n.to_str())
                                .unwrap_or("clip.mp4");
                            transient_notice = Some((
                                format!("Saved Full Replay ({name}) — Trim ready in menu"),
                                Instant::now() + Duration::from_secs(6),
                            ));
                        }
                        SaveKind::QuickDiscord | SaveKind::TrimDiscord => {
                            let is_trim = outcome.kind == SaveKind::TrimDiscord;
                            let label_kind = if is_trim {
                                "trimmed Discord clip"
                            } else {
                                "Discord clip"
                            };

                            if !admits_outcome_auto_clipboard_copy(
                                &outcome,
                                &cancelled_jobs,
                                &privacy_gate,
                                ui_session_locked,
                                ui_system_suspended,
                            ) {
                                let msg_txt = format!(
                                    "Saved {label_kind} · Auto-copy suppressed after privacy change"
                                );
                                if is_trim && let Some(ref tw) = trim_win {
                                    let _ = tw.notify_job_finished(outcome.job_id, &msg_txt);
                                }
                                transient_notice =
                                    Some((msg_txt, Instant::now() + Duration::from_secs(8)));
                            } else if let ClipboardStatus::ReadyToCopy {
                                ref path,
                                press_seq,
                            } = outcome.clipboard
                            {
                                let live_privacy_rev = privacy_gate.shared_revision_counter();
                                match copy_file_to_clipboard_guarded(
                                    Some(control_win.hwnd()),
                                    path,
                                    Some(press_seq),
                                    Some((outcome.privacy_revision, live_privacy_rev)),
                                ) {
                                    Ok(ClipboardCopyOutcome::Copied) => {
                                        if privacy_gate
                                            .admits_clipboard_copy(outcome.privacy_revision)
                                        {
                                            last_discord_clip = Some(path.clone());
                                            tray.set_last_clip_available(Some(path));
                                        }
                                        if outcome.play_chime {
                                            play_confirmation_chime();
                                        }
                                        let mb =
                                            (outcome.share_bytes.unwrap_or(0) as f64) / 1_000_000.0;
                                        let msg_txt = format!(
                                            "Copied {label_kind} ({mb:.2} MB, Ctrl+V ready)"
                                        );
                                        if is_trim && let Some(ref tw) = trim_win {
                                            let _ =
                                                tw.notify_job_finished(outcome.job_id, &msg_txt);
                                        }
                                        transient_notice = Some((
                                            msg_txt,
                                            Instant::now() + Duration::from_secs(6),
                                        ));
                                    }
                                    Ok(ClipboardCopyOutcome::SuppressedByPrivacy { .. }) => {
                                        let msg_txt = format!(
                                            "Saved {label_kind} · Auto-copy suppressed after privacy change"
                                        );
                                        if is_trim && let Some(ref tw) = trim_win {
                                            let _ =
                                                tw.notify_job_finished(outcome.job_id, &msg_txt);
                                        }
                                        transient_notice = Some((
                                            msg_txt,
                                            Instant::now() + Duration::from_secs(8),
                                        ));
                                    }
                                    Ok(ClipboardCopyOutcome::SkippedSequenceChanged { .. }) => {
                                        if privacy_gate
                                            .admits_clipboard_copy(outcome.privacy_revision)
                                        {
                                            last_discord_clip = Some(path.clone());
                                            tray.set_last_clip_available(Some(path));
                                        }
                                        let msg_txt = format!(
                                            "Saved {label_kind} · Clipboard changed (use Copy Last Clip)"
                                        );
                                        if is_trim && let Some(ref tw) = trim_win {
                                            let _ =
                                                tw.notify_job_finished(outcome.job_id, &msg_txt);
                                        }
                                        transient_notice = Some((
                                            msg_txt,
                                            Instant::now() + Duration::from_secs(8),
                                        ));
                                    }
                                    Err(e) => {
                                        if privacy_gate
                                            .admits_clipboard_copy(outcome.privacy_revision)
                                        {
                                            last_discord_clip = Some(path.clone());
                                            tray.set_last_clip_available(Some(path));
                                        }
                                        let msg_txt = format!("Saved · Copy failed ({e})");
                                        if is_trim && let Some(ref tw) = trim_win {
                                            let _ =
                                                tw.notify_job_finished(outcome.job_id, &msg_txt);
                                        }
                                        transient_notice = Some((
                                            msg_txt,
                                            Instant::now() + Duration::from_secs(8),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                UiEvent::SaveCompleted(Err(rep)) => {
                    if !cancelled_jobs.is_cancelled(rep.job_id) {
                        if let Some(ref tw) = trim_win {
                            let _ = tw.notify_job_finished(
                                rep.job_id,
                                &format!("Export failed: {}", rep.error),
                            );
                        }
                        transient_notice = Some((
                            format!("Save failed: {}", rep.error),
                            Instant::now() + Duration::from_secs(10),
                        ));
                    }
                }
                UiEvent::RecordingStarted {
                    game_name,
                    play_chime,
                } => {
                    if play_chime {
                        play_confirmation_chime();
                    }
                    let hk_hint = if hotkeys.record_label.is_empty() {
                        "Stop in tray".to_string()
                    } else {
                        format!("{} to stop", hotkeys.record_label)
                    };
                    transient_notice = Some((
                        format!("Recording {game_name} ({hk_hint})"),
                        Instant::now() + Duration::from_secs(5),
                    ));
                }
                UiEvent::RecordingSegmentSaved {
                    path,
                    bytes,
                    duration_secs,
                } => {
                    latest_master_clip = Some(path.clone());
                    let fname = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("FlashClip_Rec.mp4");
                    let mb = (bytes as f64) / 1_000_000.0;
                    transient_notice = Some((
                        format!("Saved segment {fname} ({duration_secs:.0}s · {mb:.1} MB)"),
                        Instant::now() + Duration::from_secs(6),
                    ));
                }
                UiEvent::RecordingStopped {
                    path,
                    bytes,
                    duration_secs,
                    play_chime,
                    reason,
                } => {
                    if play_chime {
                        play_confirmation_chime();
                    }
                    if let Some(p) = path {
                        latest_master_clip = Some(p.clone());
                        let fname = p
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("FlashClip_Rec.mp4");
                        let mb = (bytes as f64) / 1_000_000.0;
                        let note = match reason {
                            Some(why) => {
                                format!("{why} — {fname} ({duration_secs:.0}s · {mb:.1} MB)")
                            }
                            None => format!(
                                "Saved recording {fname} ({duration_secs:.0}s · {mb:.1} MB)"
                            ),
                        };
                        transient_notice = Some((note, Instant::now() + Duration::from_secs(7)));
                    } else if let Some(why) = reason {
                        transient_notice = Some((why, Instant::now() + Duration::from_secs(5)));
                    }
                }
                UiEvent::RecordingRejected { reason } => {
                    transient_notice = Some((reason, Instant::now() + Duration::from_secs(5)));
                }
                UiEvent::RecordingFailed { error } => {
                    transient_notice = Some((
                        format!("Recording failed: {error}"),
                        Instant::now() + Duration::from_secs(10),
                    ));
                }
            }
        }

        // 3. Drain event-driven `muda` tray menu commands:
        while let Ok(menu_id) = menu_rx.try_recv() {
            let Some(cmd) = tray.map_menu_id(&menu_id) else {
                continue;
            };
            let mut config_mutated = false;

            match cmd {
                TrayCommand::SaveQuickDiscord => {
                    engine.send_cmd(SupervisorCmd::Save {
                        job_id: next_export_job_id(),
                        kind: SaveKind::QuickDiscord,
                        pressed_qpc_hns: qpc_now_hns(),
                        clipboard_seq: capture_clipboard_sequence(),
                        privacy_revision: privacy_gate.current_revision(),
                    });
                }
                TrayCommand::SaveFullReplay => {
                    engine.send_cmd(SupervisorCmd::Save {
                        job_id: next_export_job_id(),
                        kind: SaveKind::FullReplay,
                        pressed_qpc_hns: qpc_now_hns(),
                        clipboard_seq: capture_clipboard_sequence(),
                        privacy_revision: privacy_gate.current_revision(),
                    });
                }
                TrayCommand::ToggleRecording => {
                    engine.send_cmd(SupervisorCmd::ToggleRecording);
                }
                TrayCommand::OpenTrimWindow => {
                    if let Some(ref tw) = trim_win
                        && tw.is_alive()
                    {
                        tw.focus();
                    } else {
                        match TrimWindow::open_with_cancel_tracker(
                            cfg.output_dir.clone(),
                            latest_master_clip.as_deref(),
                            trim_ev_tx.clone(),
                            wake_handle,
                            cancelled_jobs.clone(),
                            true,
                        ) {
                            Ok(win) => trim_win = Some(win),
                            Err(e) => {
                                transient_notice = Some((
                                    format!("Failed opening trimmer: {e}"),
                                    Instant::now() + Duration::from_secs(6),
                                ));
                            }
                        }
                    }
                }
                TrayCommand::CopyDiagnostics => {
                    let msg = match flashclip::clipboard::copy_diagnostics(
                        control_win.hwnd(),
                        &engine.status(),
                    ) {
                        Ok(()) => "Redacted diagnostics copied",
                        Err(_) => "Diagnostics copy failed or clipboard changed",
                    };
                    transient_notice = Some((msg.into(), Instant::now() + Duration::from_secs(5)));
                }
                TrayCommand::CopyLastDiscordClip => {
                    if let Some(ref last_path) = last_discord_clip {
                        match copy_file_to_clipboard_hdrop_guarded(
                            Some(control_win.hwnd()),
                            last_path,
                            None,
                        ) {
                            Ok(_) => {
                                if cfg.play_sound {
                                    play_confirmation_chime();
                                }
                                transient_notice = Some((
                                    "Copied last Discord clip to clipboard".to_string(),
                                    Instant::now() + Duration::from_secs(5),
                                ));
                            }
                            Err(e) => {
                                transient_notice = Some((
                                    format!("Copy failed: {e}"),
                                    Instant::now() + Duration::from_secs(6),
                                ));
                            }
                        }
                    }
                }
                TrayCommand::TogglePause => {
                    let is_manual = matches!(
                        engine.status().phase,
                        RuntimePhase::Paused(PauseReason::Manual)
                    );
                    if is_manual {
                        engine.send_cmd(SupervisorCmd::Resume(PauseReason::Manual));
                    } else {
                        privacy_gate.bump();
                        last_discord_clip = None;
                        tray.set_last_clip_available(None);
                        engine.send_cmd(SupervisorCmd::Pause(PauseReason::Manual));
                    }
                }
                TrayCommand::SelectMonitorPrimary => {
                    cfg.monitor_mode = MonitorMode::Primary;
                    if !is_persistent_monitor_device_path(&cfg.monitor_device_path) {
                        cfg.monitor_device_path.clear();
                    }
                    config_mutated = true;
                }
                TrayCommand::SelectMonitorActiveGame => {
                    cfg.monitor_mode = MonitorMode::ActiveGame;
                    if !is_persistent_monitor_device_path(&cfg.monitor_device_path) {
                        cfg.monitor_device_path.clear();
                    }
                    config_mutated = true;
                }
                TrayCommand::PinCurrentGame => {
                    engine.send_cmd(SupervisorCmd::PinCurrentGame);
                }
                TrayCommand::ClearPinnedGame => {
                    engine.send_cmd(SupervisorCmd::ClearPinnedGame);
                    transient_notice = Some((
                        "Cleared pinned game".to_string(),
                        Instant::now() + Duration::from_secs(5),
                    ));
                }
                TrayCommand::SelectSpecificDisplay(key) => {
                    cfg.monitor_mode = MonitorMode::Specific;
                    cfg.monitor_device_path = key;
                    config_mutated = true;
                }
                TrayCommand::RefreshDisplays => {
                    engine.send_cmd(SupervisorCmd::RefreshDisplays);
                }
                TrayCommand::SetOutputPreset(preset) => {
                    cfg.output_preset = preset;
                    config_mutated = true;
                }
                TrayCommand::SetFps(fps) => {
                    cfg.fps = fps;
                    config_mutated = true;
                }
                TrayCommand::SetBufferSeconds(secs) => {
                    cfg.buffer_seconds = secs;
                    if cfg.quick_seconds > secs {
                        transient_notice = Some((
                            format!(
                                "Quick Discord clip adjusted to {}s to fit {}s replay",
                                secs, secs
                            ),
                            Instant::now() + Duration::from_secs(6),
                        ));
                    }
                    config_mutated = true;
                }
                TrayCommand::SetQuickSeconds(secs) => {
                    cfg.quick_seconds = secs;
                    config_mutated = true;
                }
                TrayCommand::SetAudioMode(mode) => {
                    if privacy_gate.on_audio_mode_change(cfg.audio_mode, mode) {
                        last_discord_clip = None;
                        tray.set_last_clip_available(None);
                    }
                    cfg.audio_mode = mode;
                    config_mutated = true;
                }
                TrayCommand::ToggleMicEnabled => {
                    let mut next = cfg.clone();
                    next.mic_enabled = !cfg.mic_enabled;
                    if !next.mic_enabled {
                        next.mic_muted = false;
                    }
                    if privacy_gate.on_audio_config_change(&cfg, &next) {
                        last_discord_clip = None;
                        tray.set_last_clip_available(None);
                    }
                    cfg = next;
                    config_mutated = true;
                }
                TrayCommand::ToggleMicMuted => {
                    if cfg.mic_enabled {
                        let mut next_cfg = cfg.clone();
                        next_cfg.mic_muted = !cfg.mic_muted;
                        if privacy_gate.on_audio_config_change(&cfg, &next_cfg) {
                            last_discord_clip = None;
                            tray.set_last_clip_available(None);
                        }
                        cfg = next_cfg;
                        engine.send_cmd(SupervisorCmd::SetMicMuted(cfg.mic_muted));
                        tray.sync_config_checks(
                            &cfg,
                            &hotkeys.quick_label,
                            &hotkeys.full_label,
                            &hotkeys.record_label,
                        );
                        if let Some(ref sw) = settings_win {
                            sw.sync_external_live_config(&cfg);
                        }
                        match cfg.save_to_atomic_with_fallback(&cfg_path, Some(&persisted_disk_cfg))
                        {
                            Ok(_) => {
                                persisted_disk_cfg = cfg
                                    .sanitized_for_toml_persistence(Some(&persisted_disk_cfg))
                                    .0;
                            }
                            Err(e) => {
                                transient_notice = Some((
                                    format!("Applied mic mute for session only ({e})"),
                                    Instant::now() + Duration::from_secs(6),
                                ));
                            }
                        }
                    }
                }
                TrayCommand::OpenSettingsWindow => {
                    if let Some(ref sw) = settings_win
                        && sw.is_alive()
                    {
                        sw.focus();
                    } else {
                        let mics = enumerate_mic_endpoints();
                        let charged = engine.status().charged_bytes;
                        match SettingsWindow::open(
                            &cfg,
                            &known_displays,
                            &mics,
                            charged,
                            settings_ev_tx.clone(),
                            wake_handle,
                            true,
                        ) {
                            Ok(win) => {
                                if let Some(hk_warn) = hotkeys.conflict_summary_warning() {
                                    win.set_validation_warning(&hk_warn);
                                }
                                settings_win = Some(win);
                            }
                            Err(e) => {
                                transient_notice = Some((
                                    format!("Failed opening settings: {e}"),
                                    Instant::now() + Duration::from_secs(6),
                                ));
                            }
                        }
                    }
                }
                TrayCommand::OpenClipsFolder => {
                    open_in_explorer_or_default(&cfg.output_dir);
                }
                TrayCommand::OpenConfigFile => {
                    // Never rewrite config.toml on Open! Create only if user deleted it.
                    if !cfg_path.exists() {
                        let _ =
                            cfg.save_to_atomic_with_fallback(&cfg_path, Some(&persisted_disk_cfg));
                    }
                    open_in_explorer_or_default(&cfg_path);
                }
                TrayCommand::ReloadConfig => {
                    match FlashClipConfig::load_or_create_at(&cfg_path) {
                        Ok((reloaded, rep)) => {
                            if privacy_gate.on_audio_config_change(&cfg, &reloaded) {
                                last_discord_clip = None;
                                tray.set_last_clip_available(None);
                            }
                            if reloaded.start_with_windows != cfg.start_with_windows
                                && let Ok(exe_path) = std::env::current_exe()
                            {
                                let _ = sync_startup_registration(
                                    reloaded.start_with_windows,
                                    &exe_path,
                                );
                            }
                            let mut reloaded = reloaded;
                            let hk_diff_res = hotkeys.apply_config_diff(&cfg, &reloaded);
                            if hk_diff_res.is_err() {
                                // Keep `cfg`'s active hotkeys synchronized with rolled-back `HotkeyBindings`!
                                reloaded.quick_hotkey = cfg.quick_hotkey.clone();
                                reloaded.full_hotkey = cfg.full_hotkey.clone();
                                reloaded.full_alias_hotkey = cfg.full_alias_hotkey.clone();
                                reloaded.record_hotkey = cfg.record_hotkey.clone();
                                reloaded.mic_mute_hotkey = cfg.mic_mute_hotkey.clone();
                            }
                            cfg = reloaded;
                            persisted_disk_cfg = cfg.sanitized_for_toml_persistence(None).0;
                            config_revision += 1;
                            engine.send_cmd(SupervisorCmd::ApplyConfig {
                                revision: config_revision,
                                config: Box::new(cfg.clone()),
                            });
                            tray.sync_config_checks(
                                &cfg,
                                &hotkeys.quick_label,
                                &hotkeys.full_label,
                                &hotkeys.record_label,
                            );
                            if let Some(ref sw) = settings_win {
                                sw.sync_external_live_config(&cfg);
                            }
                            let note = match hk_diff_res {
                                Err(hk_err) => {
                                    format!("Reloaded config · Kept previous hotkeys ({hk_err})")
                                }
                                Ok(diff_out) => diff_out
                                    .conflict_warning
                                    .map(|w| format!("Reloaded config · {w}"))
                                    .or_else(|| rep.notices.first().cloned())
                                    .unwrap_or_else(|| "Reloaded config.toml".to_string()),
                            };
                            transient_notice =
                                Some((note, Instant::now() + Duration::from_secs(8)));
                        }
                        Err(e) => {
                            // Keep last good config active on parse/validation failure!
                            transient_notice = Some((
                                format!("Config reload rejected (kept active config): {e}"),
                                Instant::now() + Duration::from_secs(8),
                            ));
                        }
                    }
                }
                TrayCommand::Quit => {
                    running = false;
                    break;
                }
            }

            if config_mutated {
                let _ = cfg.validate_and_normalize();
                config_revision += 1;
                engine.send_cmd(SupervisorCmd::ApplyConfig {
                    revision: config_revision,
                    config: Box::new(cfg.clone()),
                });
                tray.sync_config_checks(
                    &cfg,
                    &hotkeys.quick_label,
                    &hotkeys.full_label,
                    &hotkeys.record_label,
                );
                if let Some(ref sw) = settings_win {
                    sw.sync_external_live_config(&cfg);
                }
                match cfg.save_to_atomic_with_fallback(&cfg_path, Some(&persisted_disk_cfg)) {
                    Ok(Some(persist_notice)) => {
                        persisted_disk_cfg = cfg
                            .sanitized_for_toml_persistence(Some(&persisted_disk_cfg))
                            .0;
                        transient_notice = Some((
                            format!("Applied ({persist_notice})"),
                            Instant::now() + Duration::from_secs(8),
                        ));
                    }
                    Ok(None) => {
                        persisted_disk_cfg = cfg.clone();
                    }
                    Err(e) => {
                        transient_notice = Some((
                            format!("Applied for session only (config write failed: {e})"),
                            Instant::now() + Duration::from_secs(8),
                        ));
                    }
                }
            }
        }

        // Expire transient banner notices:
        if transient_notice
            .as_ref()
            .is_some_and(|(_, exp)| Instant::now() >= *exp)
        {
            transient_notice = None;
        }

        tray.apply_runtime_status(
            &engine.status(),
            transient_notice.as_ref().map(|(s, _)| s.as_str()),
        );
    }

    preview_worker.cancel_and_join();
    drop(settings_win);
    drop(trim_win);
    hotkeys.unregister_all();
    engine.stop_and_join();
    drop(tray);
    drop(control_win);
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first() {
        if first == "--tray" {
            // Explicit startup `--tray` launch flag
        } else {
            attach_parent_console_if_cli();
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            if first == "--diagnostics" {
                print!("{}", flashclip::diagnostics::report(None));
                return;
            }
            if first == "--soak" {
                if let Err(e) = run_soak(&args) {
                    eprintln!("SOAK FAILED: {e:#}");
                    std::process::exit(1);
                }
                return;
            }
            if first == "--smoke-test" {
                let opts = match parse_smoke_args(&args) {
                    Ok(o) => o,
                    Err(e) => {
                        println!("Invalid --smoke-test arguments: {e:#}");
                        std::process::exit(2);
                    }
                };
                if let Err(e) = run_live_smoke_test(opts) {
                    println!("FLASHCLIP SMOKE TEST FAILED: {e:#}");
                    eprintln!("FLASHCLIP SMOKE TEST FAILED: {e:#}");
                    std::process::exit(1);
                }
                return;
            } else if first == "--list-displays" {
                print_connected_displays();
                return;
            } else if first == "--list-mics" {
                print_connected_mics();
                return;
            } else if first == "--version" || first == "-V" {
                println!("FlashClip {}", env!("CARGO_PKG_VERSION"));
                return;
            } else if first == "--help" || first == "-h" {
                println!(
                    "FlashClip {} — Pure-Rust Windows 11 Instant Replay & <9.5MB Discord Auto-Clip\n\
                     Usage:\n  \
                     flashclip.exe                              Launch background system tray Instant Replay\n  \
                     flashclip.exe --diagnostics                Redacted display/process probe, no capture\n  \
                     flashclip.exe --soak <seconds> [cycles]    Live RAM-only video soak with optional preset swaps\n  \
                     flashclip.exe --list-displays              List enumerated monitors, refresh rates & device paths\n  \
                     flashclip.exe --list-mics                  List enumerated active microphone endpoints\n  \
                     flashclip.exe --smoke-test [s] [options]   Run isolated live GPU/audio acceptance test\n    \
                       --monitor primary|active_game|specific:<key>\n    \
                       --preset native|fit_1080p|fit_720p\n    \
                       --fps <30|60|120>  --buffer-seconds <5..1800>  --quick-seconds <5..60>\n    \
                       --ram-mib <fixed_mib>  --audio-mode exclude_discord|include_all|game_only|video_only\n    \
                       --mic-enabled  --verify-trim  --verify-both  --test-clipboard  --emit-test-tone",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
        }
    }

    if let Err(e) = run_desktop_tray_app() {
        attach_parent_console_if_cli();
        eprintln!("FlashClip fatal error: {e:#}");
        std::process::exit(1);
    }
}
