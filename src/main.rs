#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, Sender, unbounded};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    SW_SHOWNORMAL, TranslateMessage, WM_HOTKEY, WM_QUIT,
};
use windows_core::{HSTRING, w};

use flashclip::clipboard::read_clipboard_hdrop_files;
use flashclip::config::{FlashClipConfig, parse_hotkey};
use flashclip::transcoder::{DISCORD_MAX_BYTES, probe_mp4_file};
use flashclip::tray::{FlashClipTray, TrayCommand, TrayStatus};
use flashclip::{CaptureEngine, save_and_process_snapshot};

const HOTKEY_ID_PRIMARY: i32 = 0xFC01;
const HOTKEY_ID_SECONDARY: i32 = 0xFC02;

enum UiNotice {
    SaveFinished,
}

fn attach_parent_console_if_cli() {
    unsafe {
        // Only attach to parent console screen buffer if stdout wasn't already redirected to a pipe/file!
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
        let _ = ShellExecuteW(
            None,
            w!("open"),
            &target,
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

struct RegisteredHotkeys {
    primary_ok: bool,
    secondary_ok: bool,
    label: String,
}

fn register_global_hotkeys(cfg: &FlashClipConfig) -> RegisteredHotkeys {
    let mut primary_ok = false;
    let mut secondary_ok = false;
    let mut labels = Vec::new();

    if let Ok(hk) = parse_hotkey(&cfg.hotkey)
        && unsafe { RegisterHotKey(None, HOTKEY_ID_PRIMARY, hk.modifiers, hk.vk.0 as u32) }.is_ok()
    {
        primary_ok = true;
        labels.push(cfg.hotkey.trim().to_string());
    }

    if !cfg.secondary_hotkey.trim().is_empty()
        && !cfg.secondary_hotkey.trim().eq_ignore_ascii_case(cfg.hotkey.trim())
        && let Ok(hk2) = parse_hotkey(&cfg.secondary_hotkey)
        && unsafe { RegisterHotKey(None, HOTKEY_ID_SECONDARY, hk2.modifiers, hk2.vk.0 as u32) }
            .is_ok()
    {
        secondary_ok = true;
        labels.push(cfg.secondary_hotkey.trim().to_string());
    }

    let label = if labels.is_empty() {
        cfg.hotkey.clone()
    } else {
        labels.join(" / ")
    };

    RegisteredHotkeys {
        primary_ok,
        secondary_ok,
        label,
    }
}

fn unregister_global_hotkeys(reg: &RegisteredHotkeys) {
    unsafe {
        if reg.primary_ok {
            let _ = UnregisterHotKey(None, HOTKEY_ID_PRIMARY);
        }
        if reg.secondary_ok {
            let _ = UnregisterHotKey(None, HOTKEY_ID_SECONDARY);
        }
    }
}

/// Runs a real end-to-end live hardware capture -> RAM ring buffer -> MP4 mux -> <9.5 MB Discord transcode -> CF_HDROP smoke test.
fn run_live_smoke_test(capture_secs: u64) -> Result<()> {
    println!("=== FlashClip Pure-Rust Windows 11 Live Smoke Test ===");

    let (mut cfg, cfg_path) = FlashClipConfig::load_or_create()?;
    cfg.discord_auto_compress = true;
    cfg.play_sound = true;
    println!("Config path       : {}", cfg_path.display());
    println!("Clips output root : {}", cfg.output_dir.display());

    let engine = CaptureEngine::start(&cfg);

    // Wait for GPU capture & hardware H.264 encoder startup + requested buffer duration:
    let deadline = Instant::now() + Duration::from_secs(capture_secs.max(3) + 3);
    let mut target_reached = false;
    while Instant::now() < deadline {
        let tel = engine.telemetry();
        if let Some(err) = tel.startup_error {
            bail!("CaptureEngine startup error: {err}");
        }
        let buffered = engine.ring_buffer().lock().buffered_duration_secs();
        if buffered >= (capture_secs as f64) {
            target_reached = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let tel = engine.telemetry();
    println!(
        "Active Video MFT  : {} (hardware={})",
        tel.encoder_name, tel.is_hardware_encoder
    );
    println!(
        "Capture Resolution: {}x{} @ {} FPS",
        tel.capture_width, tel.capture_height, cfg.fps
    );

    let (gop_count, ram_bytes, buffered_secs) = {
        let rb = engine.ring_buffer().lock();
        (rb.gop_count(), rb.total_bytes(), rb.buffered_duration_secs())
    };
    println!(
        "RAM Ring Buffer   : {:.2}s buffered across {} IDR GOPs ({:.2} MB in RAM, 0 disk writes)",
        buffered_secs,
        gop_count,
        (ram_bytes as f64) / (1024.0 * 1024.0)
    );

    if !target_reached && gop_count == 0 {
        bail!("Ring buffer captured 0 GOP keyframes within timeout");
    }

    let snap = engine
        .snapshot()
        .context("Ring buffer snapshot returned None")?;
    assert!(
        snap.video_packets[0].is_keyframe,
        "First snapshot packet must be an IDR keyframe"
    );

    let t0 = Instant::now();
    let report = save_and_process_snapshot(
        &snap,
        &cfg.output_dir,
        Some("SmokeTest"),
        true,
        cfg.play_sound,
    )?;
    let elapsed_ms = t0.elapsed().as_millis();

    let discord_path = report
        .discord_path
        .as_ref()
        .context("Expected Discord compressed MP4 path")?;
    let discord_bytes = report
        .discord_bytes
        .context("Expected Discord compressed MP4 size")?;

    // Validate both MP4 containers and decode video frames via IMFSourceReader:
    let master_probe = probe_mp4_file(&report.master_path)
        .context("Master MP4 failed Media Foundation playback probe")?;
    let discord_probe = probe_mp4_file(discord_path)
        .context("Discord MP4 failed Media Foundation playback probe")?;

    println!(
        "Master MP4        : {} ({} bytes, {}x{}, {:.2}s, decoded_frames={}, audio={})",
        report.master_path.display(),
        master_probe.file_bytes,
        master_probe.width,
        master_probe.height,
        master_probe.duration_secs,
        master_probe.decoded_video_frames,
        master_probe.has_audio
    );
    println!(
        "Discord <9.5MB MP4: {} ({} bytes = {:.3} MB, {}x{}, {:.2}s, decoded_frames={}, audio={})",
        discord_path.display(),
        discord_probe.file_bytes,
        (discord_bytes as f64) / 1_000_000.0,
        discord_probe.width,
        discord_probe.height,
        discord_probe.duration_secs,
        discord_probe.decoded_video_frames,
        discord_probe.has_audio
    );
    println!("Mux + Transcode   : completed in {} ms", elapsed_ms);

    if discord_bytes >= DISCORD_MAX_BYTES {
        bail!(
            "Discord MP4 exceeded 9.5 MB budget: {} >= {}",
            discord_bytes,
            DISCORD_MAX_BYTES
        );
    }

    // Verify Win32 CF_HDROP clipboard placement:
    let clip_files = read_clipboard_hdrop_files()
        .context("Failed reading back CF_HDROP from Windows clipboard")?;
    println!("Clipboard CF_HDROP: {:?}", clip_files);
    if clip_files.is_empty() {
        bail!("CF_HDROP clipboard file list was empty");
    }

    let expected_norm = fs::canonicalize(discord_path).unwrap_or_else(|_| discord_path.clone());
    let actual_norm = fs::canonicalize(&clip_files[0]).unwrap_or_else(|_| clip_files[0].clone());
    if expected_norm != actual_norm {
        bail!(
            "CF_HDROP path mismatch: expected {}, got {}",
            expected_norm.display(),
            actual_norm.display()
        );
    }

    println!("SMOKE TEST PASSED: Master MP4 + <9.5 MB Discord MP4 + CF_HDROP verified!");
    Ok(())
}

fn trigger_async_save(
    engine: &CaptureEngine,
    cfg: &FlashClipConfig,
    saving_flag: &Arc<AtomicBool>,
    tray: &mut FlashClipTray,
    hotkey_label: &str,
    ui_tx: &Sender<UiNotice>,
) {
    if saving_flag
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let Some(snapshot) = engine.snapshot() else {
        saving_flag.store(false, Ordering::SeqCst);
        return;
    };

    tray.set_status(TrayStatus::Saving, cfg.buffer_seconds, hotkey_label);

    let output_dir = cfg.output_dir.clone();
    let discord_auto = cfg.discord_auto_compress;
    let play_sound = cfg.play_sound;
    let saving_clone = Arc::clone(saving_flag);
    let tx_clone = ui_tx.clone();

    thread::Builder::new()
        .name("flashclip-saver".into())
        .spawn(move || unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            if let Err(e) = save_and_process_snapshot(
                &snapshot,
                &output_dir,
                None,
                discord_auto,
                play_sound,
            ) {
                log::error!("Failed saving clip: {e:#}");
            }

            saving_clone.store(false, Ordering::SeqCst);
            let _ = tx_clone.send(UiNotice::SaveFinished);
            CoUninitialize();
        })
        .ok();
}

fn run_desktop_tray_app() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let (mut cfg, cfg_path) = FlashClipConfig::load_or_create()?;
    let hotkeys = register_global_hotkeys(&cfg);

    let mut tray = FlashClipTray::new(
        cfg.buffer_seconds,
        cfg.discord_auto_compress,
        &hotkeys.label,
    )?;

    let engine = CaptureEngine::start(&cfg);
    let saving_flag = Arc::new(AtomicBool::new(false));
    let (ui_tx, ui_rx): (Sender<UiNotice>, Receiver<UiNotice>) = unbounded();

    let mut msg = MSG::default();
    let mut running = true;

    while running {
        // Wait cleanly up to 30 ms for Win32 messages (0% idle CPU footprint).
        unsafe {
            let _ = MsgWaitForMultipleObjects(None, false, 30, QS_ALLINPUT);

            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    running = false;
                    break;
                }
                if msg.message == WM_HOTKEY {
                    let hk_id = msg.wParam.0 as i32;
                    if hk_id == HOTKEY_ID_PRIMARY || hk_id == HOTKEY_ID_SECONDARY {
                        trigger_async_save(
                            &engine,
                            &cfg,
                            &saving_flag,
                            &mut tray,
                            &hotkeys.label,
                            &ui_tx,
                        );
                    }
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if !running {
            break;
        }

        // Handle background save completion notifications:
        while let Ok(UiNotice::SaveFinished) = ui_rx.try_recv() {
            let next_status = if engine.is_paused() {
                TrayStatus::Paused
            } else {
                TrayStatus::Buffering
            };
            tray.set_status(next_status, cfg.buffer_seconds, &hotkeys.label);
        }

        // Handle system tray menu commands:
        while let Some(cmd) = tray.poll_menu_command() {
            match cmd {
                TrayCommand::SaveClipNow => {
                    trigger_async_save(
                        &engine,
                        &cfg,
                        &saving_flag,
                        &mut tray,
                        &hotkeys.label,
                        &ui_tx,
                    );
                }
                TrayCommand::TogglePause => {
                    let new_paused = !engine.is_paused();
                    engine.set_paused(new_paused);
                    if !saving_flag.load(Ordering::Relaxed) {
                        let status = if new_paused {
                            TrayStatus::Paused
                        } else {
                            TrayStatus::Buffering
                        };
                        tray.set_status(status, cfg.buffer_seconds, &hotkeys.label);
                    }
                }
                TrayCommand::SetBufferSeconds(secs) => {
                    cfg.buffer_seconds = secs;
                    engine.set_buffer_seconds(secs);
                    tray.update_buffer_checks(secs);
                    if !saving_flag.load(Ordering::Relaxed) && !engine.is_paused() {
                        tray.set_status(TrayStatus::Buffering, cfg.buffer_seconds, &hotkeys.label);
                    }
                    let _ = cfg.save_to(&cfg_path);
                }
                TrayCommand::ToggleDiscordAutoCopy => {
                    cfg.discord_auto_compress = !cfg.discord_auto_compress;
                    tray.update_discord_check(cfg.discord_auto_compress);
                    let _ = cfg.save_to(&cfg_path);
                }
                TrayCommand::OpenClipsFolder => {
                    open_in_explorer_or_default(&cfg.output_dir);
                }
                TrayCommand::OpenConfigFile => {
                    let _ = cfg.save_to(&cfg_path);
                    open_in_explorer_or_default(&cfg_path);
                }
                TrayCommand::Quit => {
                    running = false;
                    break;
                }
            }
        }
    }

    unregister_global_hotkeys(&hotkeys);
    drop(engine);
    unsafe {
        CoUninitialize();
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first() {
        attach_parent_console_if_cli();
        if first == "--smoke-test" {
            let secs = args
                .get(1)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(4);
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
            if let Err(e) = run_live_smoke_test(secs) {
                println!("FLASHCLIP SMOKE TEST FAILED: {e:#}");
                eprintln!("FLASHCLIP SMOKE TEST FAILED: {e:#}");
                std::process::exit(1);
            }
            return;
        } else if first == "--version" || first == "-V" {
            println!("FlashClip {}", env!("CARGO_PKG_VERSION"));
            return;
        } else if first == "--help" || first == "-h" {
            println!(
                "FlashClip {} — Pure-Rust Windows 11 Instant Replay & <9.5MB Discord Auto-Clip\n\
                 Usage:\n  \
                 flashclip.exe                 Launch background system tray Instant Replay\n  \
                 flashclip.exe --smoke-test [s] Capture s seconds live, mux MP4, compress <9.5MB & test CF_HDROP",
                env!("CARGO_PKG_VERSION")
            );
            return;
        }
    }

    if let Err(e) = run_desktop_tray_app() {
        attach_parent_console_if_cli();
        eprintln!("FlashClip fatal error: {e:#}");
        std::process::exit(1);
    }
}
