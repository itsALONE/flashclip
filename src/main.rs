#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::bounded;
use muda::MenuId;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, SW_SHOWNORMAL, TranslateMessage,
};
use windows_core::{HSTRING, w};

use flashclip::CaptureEngine;
use flashclip::budget::MIB;
use flashclip::clipboard::{
    ClipboardCopyOutcome, capture_clipboard_sequence, copy_file_to_clipboard_hdrop,
    copy_file_to_clipboard_hdrop_guarded, play_confirmation_chime, read_clipboard_hdrop_files,
};
use flashclip::config::{
    AudioMode, FlashClipConfig, HOTKEY_ID_FULL, HOTKEY_ID_FULL_ALIAS, HOTKEY_ID_QUICK,
    MonitorMode, OutputPreset, RamMode, parse_hotkey,
};
use flashclip::control_window::{ControlWindow, ControlWindowEvent};
use flashclip::display::{compute_output_dimensions, enumerate_displays};
use flashclip::runtime::{
    AppMfGuard, ClipboardStatus, ComThreadGuard, PauseReason, RuntimePhase, SaveKind,
    SupervisorCmd, UiEvent,
};
use flashclip::save::{SaveJob, execute_save_job};
use flashclip::timeline::qpc_now_hns;
use flashclip::transcoder::{DISCORD_MAX_BYTES, is_valid_discord_file_size, probe_mp4_file};
use flashclip::tray::{FlashClipTray, TrayCommand, install_menu_event_handler};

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

#[derive(Default)]
struct HotkeyBindings {
    hwnd: Option<HWND>,
    quick_registered: bool,
    full_registered: bool,
    alias_registered: bool,
    quick_label: String,
    full_label: String,
}

impl HotkeyBindings {
    fn register_for(hwnd: HWND, cfg: &FlashClipConfig) -> Self {
        let mut s = Self::default();
        s.hwnd = Some(hwnd);
        s.rebind(cfg);
        s
    }

    /// Unregisters previous bindings and registers working combinations only (never displaying failed bindings as active!).
    fn rebind(&mut self, cfg: &FlashClipConfig) {
        self.unregister_all();
        let Some(hwnd) = self.hwnd else {
            return;
        };

        if !cfg.quick_hotkey.is_empty()
            && let Ok(hk) = parse_hotkey(&cfg.quick_hotkey)
            && unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID_QUICK, hk.modifiers, hk.vk.0 as u32) }
                .is_ok()
        {
            self.quick_registered = true;
            self.quick_label = cfg.quick_hotkey.clone();
        }

        let mut full_labels = Vec::new();
        if !cfg.full_hotkey.is_empty()
            && let Ok(hk) = parse_hotkey(&cfg.full_hotkey)
            && unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID_FULL, hk.modifiers, hk.vk.0 as u32) }
                .is_ok()
        {
            self.full_registered = true;
            full_labels.push(cfg.full_hotkey.clone());
        }

        if !cfg.full_alias_hotkey.is_empty()
            && let Ok(hk) = parse_hotkey(&cfg.full_alias_hotkey)
            && unsafe {
                RegisterHotKey(Some(hwnd), HOTKEY_ID_FULL_ALIAS, hk.modifiers, hk.vk.0 as u32)
            }
            .is_ok()
        {
            self.alias_registered = true;
            full_labels.push(cfg.full_alias_hotkey.clone());
        }

        self.full_label = full_labels.join(" / ");
    }

    fn unregister_all(&mut self) {
        if let Some(hwnd) = self.hwnd {
            unsafe {
                if self.quick_registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_QUICK);
                }
                if self.full_registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL);
                }
                if self.alias_registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL_ALIAS);
                }
            }
        }
        self.quick_registered = false;
        self.full_registered = false;
        self.alias_registered = false;
        self.quick_label.clear();
        self.full_label.clear();
    }
}

impl Drop for HotkeyBindings {
    fn drop(&mut self) {
        self.unregister_all();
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
    verify_both: bool,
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
            verify_both: true,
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
                    "fit_1080p" | "1080p" => OutputPreset::Fit1080p,
                    "fit_720p" | "720p" => OutputPreset::Fit720p,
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

/// Phase 1 live acceptance harness using an isolated output folder and explicit clipboard opt-in (`--test-clipboard`).
fn run_live_smoke_test(opts: SmokeOptions) -> Result<()> {
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED)?;
    let _mf = AppMfGuard::acquire()?;

    println!("=== FlashClip v0.2 (Phase 1) Pure-Rust Live Acceptance Test ===");
    print_connected_displays();

    let isolated_root = std::env::temp_dir()
        .join("FlashClip_Phase1_Smoke")
        .join(format!("run_{}", std::process::id()));
    fs::create_dir_all(&isolated_root)?;

    let mut cfg = FlashClipConfig {
        monitor_mode: opts.monitor_mode,
        monitor_device_path: opts.monitor_device_path.clone(),
        output_preset: opts.preset,
        fps: opts.fps,
        buffer_seconds: opts.buffer_seconds,
        quick_seconds: opts.quick_seconds,
        audio_mode: opts.audio_mode,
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
            (opts.capture_secs as f64) - 0.15
        };

        if matches!(st.phase, RuntimePhase::Ready) && buffered >= required_buffered {
            // If testing low-cap eviction, keep feeding until wall-clock `capture_secs` has actually elapsed!
            if opts.fixed_ram_mib.is_none() || deadline.saturating_duration_since(Instant::now()) <= Duration::from_secs(10) {
                reached = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }

    let st = engine.status();
    println!(
        "Resolved Source   : {} ({}x{} -> {}x{} @ {} FPS)",
        st.source_label, st.source_width, st.source_height, st.output_width, st.output_height, st.target_fps
    );
    println!(
        "Hardware Encoder  : {} (hardware={})",
        st.encoder_name, st.is_hardware_encoder
    );
    println!(
        "Effective Audio   : {}",
        st.audio_route.short_label()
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
    if cfg.monitor_mode == MonitorMode::Primary
        && let Some(pri) = displays.iter().find(|d| d.is_primary)
        && (st.source_width != pri.width || st.source_height != pri.height)
    {
        bail!(
            "Wrong monitor captured! Expected Primary {}x{}, got {}x{}",
            pri.width,
            pri.height,
            st.source_width,
            st.source_height
        );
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

    let clip_seq_before = capture_clipboard_sequence();

    // 1. Test Alt+F10 Full Replay first (while capture continues running!), then release snapshot:
    if opts.verify_both {
        let mut full_snap = engine
            .snapshot()
            .context("Full Replay snapshot returned None")?;
        full_snap.game_name = "Phase1Smoke".to_string();

        let full_out = execute_save_job(
            SaveJob {
                kind: SaveKind::FullReplay,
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

        if master_probe.width != exp_out_w || master_probe.height != exp_out_h {
            bail!(
                "Full Replay MP4 dimensions {}x{} != expected {}x{}",
                master_probe.width,
                master_probe.height,
                exp_out_w,
                exp_out_h
            );
        }
        if cfg.audio_mode.has_audio() && (!master_probe.has_audio || master_probe.decoded_audio_packets == 0) {
            bail!("Full Replay MP4 missing expected decodable audio track");
        }
        if !opts.test_clipboard && capture_clipboard_sequence() != clip_seq_before {
            log::warn!("Clipboard sequence changed externally during Full Replay test");
        }
    }

    // Let live capture continue for 400 ms after Full Replay to confirm uninterrupted live buffering:
    thread::sleep(Duration::from_millis(400));

    // 2. Test F8 Quick Discord `< 9.5 MB` tail save:
    let expected_quick_secs =
        (cfg.effective_quick_seconds() as f64).min(engine.status().buffered_secs);
    let mut quick_snap = engine
        .snapshot_tail(cfg.effective_quick_seconds())
        .context("Quick Discord snapshot_tail returned None")?;
    quick_snap.game_name = "Phase1Smoke".to_string();

    let quick_out = execute_save_job(
        SaveJob {
            kind: SaveKind::QuickDiscord,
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

    if !is_valid_discord_file_size(share_probe.file_bytes) {
        bail!(
            "Quick Discord MP4 violated strict <9,500,000 byte limit: {} >= {}",
            share_probe.file_bytes,
            DISCORD_MAX_BYTES
        );
    }
    if cfg.audio_mode.has_audio() && (!share_probe.has_audio || share_probe.decoded_audio_packets == 0) {
        bail!("Quick Discord MP4 missing expected decodable audio track");
    }
    if opts.capture_secs >= (cfg.effective_quick_seconds() as u64) + 2 {
        let diff = (share_probe.duration_secs - (cfg.effective_quick_seconds() as f64)).abs();
        // When stream-copied directly without preroll it's within 1 GOP (<= 1.2s); when decode-trimmed it's within ~0.15s:
        if diff > 1.25 {
            bail!(
                "Quick Discord duration {:.2}s drifted from requested {}s (expected ~{:.2}s)",
                share_probe.duration_secs,
                cfg.effective_quick_seconds(),
                expected_quick_secs
            );
        }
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
    println!("PHASE 1 ACCEPTANCE TEST PASSED!");
    Ok(())
}

fn run_desktop_tray_app() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let _com = ComThreadGuard::init(COINIT_APARTMENTTHREADED)?;
    let _mf = AppMfGuard::acquire()?;

    let (mut cfg, load_report) = FlashClipConfig::load_or_create()?;
    let cfg_path = load_report.path.clone();

    let (win_ev_tx, win_ev_rx) = bounded::<ControlWindowEvent>(128);
    let control_win = ControlWindow::create(win_ev_tx)?;
    let wake_handle = control_win.wake_handle();

    let (menu_tx, menu_rx) = bounded::<MenuId>(64);
    install_menu_event_handler(menu_tx, wake_handle);

    let mut hotkeys = HotkeyBindings::register_for(control_win.hwnd(), &cfg);
    let initial_displays = enumerate_displays();

    let mut tray = FlashClipTray::new(
        &cfg,
        &initial_displays,
        &hotkeys.quick_label,
        &hotkeys.full_label,
    )?;

    let (ui_ev_tx, ui_ev_rx) = bounded::<UiEvent>(128);
    let mut engine = CaptureEngine::start_with_ui(&cfg, ui_ev_tx, Some(wake_handle));

    let mut config_revision: u64 = 1;
    let mut last_discord_clip: Option<PathBuf> = None;
    let mut transient_notice: Option<(String, Instant)> = load_report
        .notices
        .first()
        .cloned()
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
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 1. Drain Win32 control window broadcasts & global hotkeys:
        while let Ok(wev) = win_ev_rx.try_recv() {
            match wev {
                ControlWindowEvent::HotkeyPressed(hk_id) => {
                    let pressed_qpc = qpc_now_hns();
                    let clip_seq = capture_clipboard_sequence();
                    if hk_id == HOTKEY_ID_QUICK {
                        engine.send_cmd(SupervisorCmd::Save {
                            kind: SaveKind::QuickDiscord,
                            pressed_qpc_hns: pressed_qpc,
                            clipboard_seq: clip_seq,
                        });
                    } else if hk_id == HOTKEY_ID_FULL || hk_id == HOTKEY_ID_FULL_ALIAS {
                        engine.send_cmd(SupervisorCmd::Save {
                            kind: SaveKind::FullReplay,
                            pressed_qpc_hns: pressed_qpc,
                            clipboard_seq: clip_seq,
                        });
                    }
                }
                ControlWindowEvent::DisplayChanged => {
                    engine.send_cmd(SupervisorCmd::RefreshDisplays);
                }
                ControlWindowEvent::SessionLocked => {
                    last_discord_clip = None;
                    tray.set_last_clip_available(None);
                    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SessionLocked));
                }
                ControlWindowEvent::SessionUnlocked => {
                    engine.send_cmd(SupervisorCmd::Resume(PauseReason::SessionLocked));
                }
                ControlWindowEvent::SystemSuspending => {
                    last_discord_clip = None;
                    tray.set_last_clip_available(None);
                    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SystemSuspended));
                }
                ControlWindowEvent::SystemResumed => {
                    engine.send_cmd(SupervisorCmd::Resume(PauseReason::SystemSuspended));
                }
                ControlWindowEvent::TimerTick | ControlWindowEvent::Wake => {}
            }
        }

        // 2. Drain background supervisor & save worker notifications:
        while let Ok(uev) = ui_ev_rx.try_recv() {
            match uev {
                UiEvent::StateUpdated => {}
                UiEvent::DisplaysUpdated(list) => {
                    tray.sync_display_list(&list, &cfg);
                    tray.sync_config_checks(&cfg, &hotkeys.quick_label, &hotkeys.full_label);
                }
                UiEvent::SaveRejectedBusy => {
                    transient_notice = Some((
                        "Saving already in progress".to_string(),
                        Instant::now() + Duration::from_secs(4),
                    ));
                }
                UiEvent::SaveRejectedEmpty(why) => {
                    transient_notice =
                        Some((why, Instant::now() + Duration::from_secs(5)));
                }
                UiEvent::SaveCompleted(Ok(outcome)) => {
                    match outcome.kind {
                        SaveKind::FullReplay => {
                            if outcome.play_chime {
                                play_confirmation_chime();
                            }
                            let name = outcome
                                .master_path
                                .as_ref()
                                .and_then(|p| p.file_name())
                                .and_then(|n| n.to_str())
                                .unwrap_or("clip.mp4");
                            transient_notice = Some((
                                format!("Saved Full Replay ({name})"),
                                Instant::now() + Duration::from_secs(6),
                            ));
                        }
                        SaveKind::QuickDiscord => {
                            if let ClipboardStatus::ReadyToCopy {
                                ref path,
                                press_seq,
                            } = outcome.clipboard
                            {
                                last_discord_clip = Some(path.clone());
                                tray.set_last_clip_available(Some(path));

                                match copy_file_to_clipboard_hdrop_guarded(
                                    Some(control_win.hwnd()),
                                    path,
                                    Some(press_seq),
                                ) {
                                    Ok(ClipboardCopyOutcome::Copied) => {
                                        if outcome.play_chime {
                                            play_confirmation_chime();
                                        }
                                        let mb = (outcome.share_bytes.unwrap_or(0) as f64)
                                            / 1_000_000.0;
                                        transient_notice = Some((
                                            format!("Copied Discord clip ({mb:.2} MB, Ctrl+V ready)"),
                                            Instant::now() + Duration::from_secs(6),
                                        ));
                                    }
                                    Ok(ClipboardCopyOutcome::SkippedSequenceChanged { .. }) => {
                                        transient_notice = Some((
                                            "Saved Discord clip · Clipboard changed (use Copy Last Clip)"
                                                .to_string(),
                                            Instant::now() + Duration::from_secs(8),
                                        ));
                                    }
                                    Err(e) => {
                                        transient_notice = Some((
                                            format!("Saved · Copy failed ({e})"),
                                            Instant::now() + Duration::from_secs(8),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                UiEvent::SaveCompleted(Err(err_msg)) => {
                    transient_notice = Some((
                        format!("Save failed: {err_msg}"),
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
                        kind: SaveKind::QuickDiscord,
                        pressed_qpc_hns: qpc_now_hns(),
                        clipboard_seq: capture_clipboard_sequence(),
                    });
                }
                TrayCommand::SaveFullReplay => {
                    engine.send_cmd(SupervisorCmd::Save {
                        kind: SaveKind::FullReplay,
                        pressed_qpc_hns: qpc_now_hns(),
                        clipboard_seq: capture_clipboard_sequence(),
                    });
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
                        engine.send_cmd(SupervisorCmd::Pause(PauseReason::Manual));
                    }
                }
                TrayCommand::SelectMonitorPrimary => {
                    cfg.monitor_mode = MonitorMode::Primary;
                    config_mutated = true;
                }
                TrayCommand::SelectMonitorActiveGame => {
                    cfg.monitor_mode = MonitorMode::ActiveGame;
                    config_mutated = true;
                }
                TrayCommand::PinCurrentGame => {
                    engine.send_cmd(SupervisorCmd::PinCurrentGame);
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
                    if cfg.audio_mode != mode {
                        last_discord_clip = None;
                        tray.set_last_clip_available(None);
                    }
                    cfg.audio_mode = mode;
                    config_mutated = true;
                }
                TrayCommand::OpenClipsFolder => {
                    open_in_explorer_or_default(&cfg.output_dir);
                }
                TrayCommand::OpenConfigFile => {
                    // Never rewrite config.toml on Open! Create only if user deleted it.
                    if !cfg_path.exists() {
                        let _ = cfg.save_to_atomic(&cfg_path);
                    }
                    open_in_explorer_or_default(&cfg_path);
                }
                TrayCommand::ReloadConfig => {
                    match FlashClipConfig::load_or_create_at(&cfg_path) {
                        Ok((reloaded, rep)) => {
                            cfg = reloaded;
                            hotkeys.rebind(&cfg);
                            config_revision += 1;
                            engine.send_cmd(SupervisorCmd::ApplyConfig {
                                revision: config_revision,
                                config: Box::new(cfg.clone()),
                            });
                            tray.sync_config_checks(
                                &cfg,
                                &hotkeys.quick_label,
                                &hotkeys.full_label,
                            );
                            let note = rep
                                .notices
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "Reloaded config.toml".to_string());
                            transient_notice =
                                Some((note, Instant::now() + Duration::from_secs(6)));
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
                tray.sync_config_checks(&cfg, &hotkeys.quick_label, &hotkeys.full_label);
                if let Err(e) = cfg.save_to_atomic(&cfg_path) {
                    transient_notice = Some((
                        format!("Applied for session only (config write failed: {e})"),
                        Instant::now() + Duration::from_secs(8),
                    ));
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
            } else if first == "--version" || first == "-V" {
                println!("FlashClip {}", env!("CARGO_PKG_VERSION"));
                return;
            } else if first == "--help" || first == "-h" {
                println!(
                    "FlashClip {} — Pure-Rust Windows 11 Instant Replay & <9.5MB Discord Auto-Clip\n\
                     Usage:\n  \
                     flashclip.exe                              Launch background system tray Instant Replay\n  \
                     flashclip.exe --list-displays              List enumerated monitors, refresh rates & device paths\n  \
                     flashclip.exe --smoke-test [s] [options]   Run isolated live GPU/audio acceptance test\n    \
                       --monitor primary|active_game|specific:<key>\n    \
                       --preset native|fit_1080p|fit_720p\n    \
                       --fps <30|60|120>  --buffer-seconds <5..1800>  --quick-seconds <5..60>\n    \
                       --ram-mib <fixed_mib>  --audio-mode exclude_discord|include_all|game_only|video_only\n    \
                       --verify-both  --test-clipboard  --emit-test-tone",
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
