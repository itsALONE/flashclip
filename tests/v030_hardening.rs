use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use windows::Win32::Foundation::{HWND, LPARAM, LUID, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetGuiResources,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    CB_SETCURSEL, CBN_SELCHANGE, DestroyIcon, DestroyWindow, DispatchMessageW, EnumChildWindows,
    GetDlgCtrlID, MSG, PM_REMOVE, PeekMessageW, SendMessageW, SetWindowTextW, TranslateMessage,
    WM_COMMAND, WM_DPICHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_PAINT,
};
use windows_core::{BOOL, HSTRING};

use flashclip::budget::suggest_fit_video_bitrate_bps;
use flashclip::capture::CapturedNv12Frame;
use flashclip::config::{
    AudioMode, FlashClipConfig, MAX_VIDEO_BITRATE_BPS, MonitorMode, OutputPreset, QualityPreset,
    infer_quality_preset, parse_hotkey, recommended_video_mbps,
};
use flashclip::control_window::{ControlWindow, ControlWindowEvent, HotkeyBindings};
use flashclip::display::{DisplayCandidate, compute_output_dimensions};
use flashclip::encoder::{AudioAacEncoder, HardwareH264Encoder};
use flashclip::preview::{
    QualityPreviewOutcome, QualityPreviewRequest, QualityPreviewWorker,
    write_video_only_preview_mp4_atomic,
};
use flashclip::recorder::{MEDIA_PACKET_QUEUE_CAP, ManualRecorderWorker, RecorderWorkerCmd};
use flashclip::ring_buffer::{
    AudioCodecConfig, EncodedPacket, HNS_PER_SEC, ReplayRingBuffer, VideoCodecConfig,
};
use flashclip::runtime::{AppMfGuard, ComThreadGuard, SaveKind, UiEvent, active_mf_guard_count};
use flashclip::save::{SaveJob, SaveWorker};
use flashclip::settings::{SettingsUiEvent, SettingsWindow, live_settings_userdata_count};
use flashclip::timeline::{EpochTimeline, VideoTickDecision};
use flashclip::transcoder::{is_valid_discord_file_size, probe_mp4_file};
use flashclip::trim::{TrimUiEvent, TrimWindow, live_trim_userdata_count};
use flashclip::ui_theme::{
    create_flashclip_app_hicon, live_ui_subclass_state_count, render_flashclip_tray_badge_rgba,
};

static MF_TEST_LOCK: Mutex<()> = Mutex::new(());
static UI_TEST_LOCK: Mutex<()> = Mutex::new(());

fn pump_thread_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Forces synchronous `WM_PAINT` on an invisible dialog and EVERY child control (plus `WM_CAPTURECHANGED`)
/// so every double-buffered GDI paint path (`CreateCompatibleDC`/`Bitmap`, brushes, pens, fonts, owner-draw
/// buttons, dark checkboxes, comboboxes, trackbars) actually executes on every leak-stress iteration
/// without flashing visible windows on the desktop.
unsafe fn force_paint_dialog_and_all_children(parent: HWND) -> usize {
    unsafe extern "system" fn enum_paint_child(child: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let count = &mut *(lparam.0 as *mut usize);
            *count += 1;
            let _ = InvalidateRect(Some(child), None, true);
            let _ = SendMessageW(child, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
            // Exercise `WM_CAPTURECHANGED` (0x0215) safety on custom dark checkbox & subclassed controls:
            let _ = SendMessageW(child, 0x0215, Some(WPARAM(0)), Some(LPARAM(0)));
            BOOL(1)
        }
    }

    unsafe {
        let _ = InvalidateRect(Some(parent), None, true);
        let _ = UpdateWindow(parent);
        let _ = SendMessageW(parent, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
        let mut painted_children: usize = 0;
        let _ = EnumChildWindows(
            Some(parent),
            Some(enum_paint_child),
            LPARAM((&mut painted_children as *mut usize) as isize),
        );
        painted_children
    }
}

fn current_gui_handles() -> (u32, u32) {
    unsafe {
        let proc = GetCurrentProcess();
        let gdi = GetGuiResources(proc, GR_GDIOBJECTS);
        let user = GetGuiResources(proc, GR_USEROBJECTS);
        (gdi, user)
    }
}

fn mock_qhd_display() -> DisplayCandidate {
    DisplayCandidate {
        hmonitor_raw: 0x2001,
        gdi_name: r"\\.\DISPLAY1".to_string(),
        friendly_name: "AW2725DF".to_string(),
        device_path: r"\\?\DISPLAY#DEL42A0#5&12345&0&UID256".to_string(),
        rect: RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        },
        width: 2560,
        height: 1440,
        refresh_num: 60,
        refresh_den: 1,
        is_primary: true,
        adapter_luid: LUID::default(),
        target_id: 1,
        hdr_capable: false,
        hdr_active: false,
        hdr_profile: None,
    }
}

fn encode_synthetic_av_fixture(
    width: u32,
    height: u32,
    fps: u32,
    frame_count: i64,
    start_pts_hns: i64,
) -> (
    VideoCodecConfig,
    AudioCodecConfig,
    Vec<EncodedPacket>,
    Vec<EncodedPacket>,
) {
    let frame_dur = HNS_PER_SEC / (fps as i64);
    let mut v_enc = HardwareH264Encoder::new_for_adapter(
        None,
        LUID::default(),
        true,
        width,
        height,
        fps,
        4_000_000,
    )
    .expect("Software H.264 MFT must initialize");

    let mut video_packets = Vec::new();
    let nv12_size = (width as usize * height as usize * 3) / 2;
    for idx in 0..frame_count {
        if idx > 0 && idx % (fps as i64) == 0 {
            v_enc.request_keyframe();
        }
        let mut nv12 = vec![0x80u8; nv12_size];
        let y_plane_len = width as usize * height as usize;
        for (p, byte) in nv12.iter_mut().take(y_plane_len).enumerate() {
            *byte = (24 + (((idx as usize) * 11 + (p / 16)) % 190)) as u8;
        }
        let pkts = v_enc
            .encode_frame(
                CapturedNv12Frame::CpuBuffer(nv12),
                start_pts_hns + idx * frame_dur,
            )
            .expect("H.264 encode_frame must succeed");
        video_packets.extend(pkts);
    }
    video_packets.extend(v_enc.drain().expect("H.264 drain must succeed"));
    let v_cfg = v_enc.video_codec_config();
    v_enc.flush_and_shutdown();

    let mut a_enc = AudioAacEncoder::new(160_000).expect("AAC MFT must initialize");
    let a_cfg = a_enc.audio_codec_config();
    let mut audio_packets = Vec::new();
    let total_audio_hns = frame_count * frame_dur;
    let chunk_hns = 200_000i64; // 20 ms = 960 stereo frames @ 48 kHz
    let audio_chunks = (total_audio_hns / chunk_hns).max(4);
    let mut sample_idx = 0usize;
    for c in 0..audio_chunks {
        let mut pcm = Vec::with_capacity(960 * 2);
        for _ in 0..960 {
            let t = (sample_idx as f32) / 48_000.0;
            let val = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
            pcm.push(val);
            pcm.push(val);
            sample_idx += 1;
        }
        let pkts = a_enc
            .encode_grid_pcm(&pcm, start_pts_hns + c * chunk_hns, chunk_hns)
            .expect("AAC encode must succeed");
        audio_packets.extend(pkts);
    }
    drop(a_enc);

    assert!(
        video_packets.iter().any(|p| p.is_keyframe),
        "Synthetic video fixture must contain at least one IDR keyframe"
    );
    assert!(
        !audio_packets.is_empty(),
        "Synthetic audio fixture must produce AAC packets"
    );

    (v_cfg, a_cfg, video_packets, audio_packets)
}

fn assert_zero_partial_or_tmp_leftovers(dir: &Path) {
    fn walk(p: &Path, bad: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(p) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, bad);
            } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".partial.mp4") || lower.ends_with(".tmp") {
                    bad.push(path);
                }
            }
        }
    }
    let mut bad = Vec::new();
    walk(dir, &mut bad);
    assert!(
        bad.is_empty(),
        "Expected zero leftover .partial.mp4 / .tmp files under {}, found: {bad:?}",
        dir.display()
    );
}

#[test]
fn test_gdi_and_user_handle_leak_stress_40_cycles() {
    let _ui_serial = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // Build a real tiny MP4 fixture so TrimWindow loads real clip metadata and renders all controls.
    let temp_dir = std::env::temp_dir().join(format!("fc_v030_gdi_stress_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    let sample_clip = temp_dir.join("sample_master.mp4");
    {
        let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();
        let (v_cfg, _a_cfg, v_pkts, _a_pkts) =
            encode_synthetic_av_fixture(640, 360, 30, 35, 10 * HNS_PER_SEC);
        let (written, _, _) =
            write_video_only_preview_mp4_atomic(&v_pkts, &v_cfg, &sample_clip).unwrap();
        assert_eq!(written, sample_clip);
    }

    let (cw_tx, _cw_rx) = bounded::<ControlWindowEvent>(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let disp = mock_qhd_display();
    let cfg = FlashClipConfig::default();

    let run_one_cycle = |cycle_idx: usize| {
        let (sev_tx, _sev_rx) = bounded::<SettingsUiEvent>(16);
        let sw = SettingsWindow::open(
            &cfg,
            std::slice::from_ref(&disp),
            &[],
            16 * 1024 * 1024,
            sev_tx,
            cw.wake_handle(),
            false,
        )
        .expect("SettingsWindow::open must succeed");

        unsafe {
            // Trigger full double-buffered dark paint of parent + all custom-subclassed children:
            let sw_children = force_paint_dialog_and_all_children(sw.hwnd());
            assert!(
                sw_children >= 25,
                "SettingsWindow must expose all dark child controls for GDI paint stress (got {sw_children})"
            );

            // Exercise live QualityPreset combo switch + manual bitrate update:
            let cmb_qual = sw.quality_combo_hwnd().unwrap();
            let target_q = cycle_idx % 4;
            let _ = SendMessageW(
                cmb_qual,
                CB_SETCURSEL,
                Some(WPARAM(target_q)),
                Some(LPARAM(0)),
            );
            let cid = (GetDlgCtrlID(cmb_qual) & 0xFFFF) as usize;
            let _ = SendMessageW(
                sw.hwnd(),
                WM_COMMAND,
                Some(WPARAM(((CBN_SELCHANGE as usize) << 16) | cid)),
                Some(LPARAM(cmb_qual.0 as isize)),
            );

            // Exercise edit box + parent focus routing:
            let edt_vbps = sw.video_bitrate_edit_hwnd().unwrap();
            let s_val = HSTRING::from("32");
            let _ = SetWindowTextW(edt_vbps, &s_val);
            let _ = SendMessageW(sw.hwnd(), WM_LBUTTONDOWN, Some(WPARAM(0)), Some(LPARAM(0)));
            let _ = SendMessageW(sw.hwnd(), WM_LBUTTONUP, Some(WPARAM(0)), Some(LPARAM(0)));

            // Exercise Per-Monitor DPI switch (96 -> 144 -> 96 DPI) forcing full font rebuild & delete:
            let mut rc_144 = RECT {
                left: 80,
                top: 80,
                right: 1180,
                bottom: 920,
            };
            let _ = SendMessageW(
                sw.hwnd(),
                WM_DPICHANGED,
                Some(WPARAM((144usize << 16) | 144usize)),
                Some(LPARAM((&mut rc_144 as *mut RECT) as isize)),
            );
            let _ = force_paint_dialog_and_all_children(sw.hwnd());

            let mut rc_96 = RECT {
                left: 80,
                top: 80,
                right: 840,
                bottom: 660,
            };
            let _ = SendMessageW(
                sw.hwnd(),
                WM_DPICHANGED,
                Some(WPARAM((96usize << 16) | 96usize)),
                Some(LPARAM((&mut rc_96 as *mut RECT) as isize)),
            );
            let _ = force_paint_dialog_and_all_children(sw.hwnd());

            let _ = DestroyWindow(sw.hwnd());
        }
        drop(sw);

        // Open, paint, DPI-switch, and destroy dark TrimWindow:
        let (tev_tx, _tev_rx) = bounded::<TrimUiEvent>(16);
        let tw = TrimWindow::open(
            temp_dir.clone(),
            Some(&sample_clip),
            tev_tx,
            cw.wake_handle(),
            false,
        )
        .expect("TrimWindow::open must succeed");

        unsafe {
            let tw_children = force_paint_dialog_and_all_children(tw.hwnd());
            assert!(
                tw_children >= 12,
                "TrimWindow must expose all dark child controls for GDI paint stress (got {tw_children})"
            );

            let mut rc_144 = RECT {
                left: 100,
                top: 100,
                right: 1120,
                bottom: 860,
            };
            let _ = SendMessageW(
                tw.hwnd(),
                WM_DPICHANGED,
                Some(WPARAM((144usize << 16) | 144usize)),
                Some(LPARAM((&mut rc_144 as *mut RECT) as isize)),
            );
            let _ = force_paint_dialog_and_all_children(tw.hwnd());

            let _ = DestroyWindow(tw.hwnd());
        }
        drop(tw);

        // Exercise custom native Win32 app icon (`HICON`) + all 4 tray icon RGBA/HICON badges:
        unsafe {
            let h16 = create_flashclip_app_hicon(16);
            assert!(!h16.is_invalid() && !h16.0.is_null());
            let _ = DestroyIcon(h16);

            let h32 = create_flashclip_app_hicon(32);
            assert!(!h32.is_invalid() && !h32.0.is_null());
            let _ = DestroyIcon(h32);
        }
        for (rgb, rec_dot) in [
            ([0x22, 0xC5, 0x5E], false),
            ([0x94, 0xA3, 0xB8], false),
            ([0x3B, 0x82, 0xF6], false),
            ([0xDC, 0x26, 0x26], true),
        ] {
            let rgba = render_flashclip_tray_badge_rgba(32, rgb, rec_dot);
            let icon = tray_icon::Icon::from_rgba(rgba, 32, 32)
                .expect("tray_icon::Icon::from_rgba must succeed");
            drop(icon);
        }

        pump_thread_messages();
    };

    // Warm up 2 full cycles so one-time OS/DWM/uxtheme/comctl32 lazy caches settle cleanly:
    for i in 0..2 {
        run_one_cycle(i);
    }

    let ud_settings_0 = live_settings_userdata_count();
    let ud_trim_0 = live_trim_userdata_count();
    let sub_0 = live_ui_subclass_state_count();
    let (gdi_0, user_0) = current_gui_handles();

    let mut gdi_mid = gdi_0;
    let mut user_mid = user_0;
    for cycle in 1..=40 {
        run_one_cycle(cycle);
        if cycle == 20 {
            (gdi_mid, user_mid) = current_gui_handles();
        }
    }

    let (gdi_40, user_40) = current_gui_handles();
    let ud_settings_40 = live_settings_userdata_count();
    let ud_trim_40 = live_trim_userdata_count();
    let sub_40 = live_ui_subclass_state_count();

    println!(
        "[v030_hardening::gdi_user_stress] 40 cycles | GDI: before={gdi_0}, mid20={gdi_mid}, after40={gdi_40} (delta={}) | USER: before={user_0}, mid20={user_mid}, after40={user_40} (delta={}) | live_userdata(settings={ud_settings_40}, trim={ud_trim_40}, subclass={sub_40})",
        gdi_40 as i64 - gdi_0 as i64,
        user_40 as i64 - user_0 as i64,
    );

    assert_eq!(
        ud_settings_40, ud_settings_0,
        "SettingsWindow GWLP_USERDATA leak detected"
    );
    assert_eq!(
        ud_trim_40, ud_trim_0,
        "TrimWindow GWLP_USERDATA leak detected"
    );
    assert_eq!(
        sub_40, sub_0,
        "ui_theme SubclassCtrlState leak detected across 40 open/close/DPI cycles"
    );
    assert!(
        gdi_40 <= gdi_0 + 2 && gdi_40 <= gdi_mid + 2,
        "GDI handle leak detected over 40 cycles: before={gdi_0}, mid20={gdi_mid}, after40={gdi_40}"
    );
    assert!(
        user_40 <= user_0 + 2 && user_40 <= user_mid + 2,
        "USER handle leak detected over 40 cycles: before={user_0}, mid20={user_mid}, after40={user_40}"
    );

    drop(cw);
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_manual_recording_stress_privacy_matrix_concurrent_replay_and_disk_backpressure() {
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mf_before = active_mf_guard_count();

    let temp_dir = std::env::temp_dir().join(format!("fc_v030_rec_stress_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();

    let (v_cfg, a_cfg, video_packets, audio_packets) = {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();
        encode_synthetic_av_fixture(640, 360, 30, 60, 100 * HNS_PER_SEC)
    };
    let delta_only: Vec<EncodedPacket> = video_packets
        .iter()
        .filter(|p| !p.is_keyframe)
        .take(6)
        .cloned()
        .collect();
    assert!(!delta_only.is_empty());

    let (ui_tx, ui_rx) = bounded::<UiEvent>(256);
    let mut recorder = ManualRecorderWorker::spawn(ui_tx.clone(), None);

    // -------------------------------------------------------------------------
    // Part A: 12 Rapid Start/Stop Cycles (alternating Stop-Before-IDR and
    //         full IDR+Audio segments, with zero-delay Stop -> Start transitions
    //         directly guarding Critical Bug #1 `was_current_session_auto_stopped`)
    // -------------------------------------------------------------------------
    let rapid_dir = temp_dir.join("rapid_cycles");
    let mut rapid_saved_paths = Vec::new();
    let mut rapid_empty_stops = 0usize;

    for cycle in 0..12u64 {
        let ep = 10 + cycle;
        let is_pre_idr_stop = cycle % 2 == 1;
        assert!(recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
            epoch: ep,
            game_name: format!("RapidGame_{cycle}"),
            output_root: rapid_dir.clone(),
            video_cfg: v_cfg.clone(),
            initial_audio_cfg: Some(a_cfg.clone()),
            expect_audio: true,
            announce_start: true,
            play_chime: false,
        }));
        // Immediately after async `BeginOrRollSegment` (before worker even processes it!),
        // `was_current_session_auto_stopped()` MUST be `false` (fixes Critical Bug #1!).
        assert!(
            !recorder.was_current_session_auto_stopped(),
            "Async startup / rapid Stop->Start must NEVER look like an involuntary auto-stop (cycle {cycle})"
        );

        if is_pre_idr_stop {
            for p in &delta_only {
                let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
                    epoch: ep,
                    packet: p.clone(),
                });
            }
        } else {
            for p in &video_packets {
                let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
                    epoch: ep,
                    packet: p.clone(),
                });
            }
            for p in &audio_packets {
                let _ = recorder.send(RecorderWorkerCmd::AudioPacket {
                    epoch: ep,
                    packet: p.clone(),
                });
            }
        }
        assert!(recorder.send(RecorderWorkerCmd::FinalizeStop {
            play_chime: false,
            reason: None,
        }));
    }

    // Drain all 12 RecordingStopped events (each cycle also emitted RecordingStarted):
    let deadline = Instant::now() + Duration::from_secs(20);
    while (rapid_saved_paths.len() + rapid_empty_stops) < 12 {
        assert!(
            Instant::now() < deadline,
            "Timed out waiting for 12 rapid start/stop completions (saved={}, empty={})",
            rapid_saved_paths.len(),
            rapid_empty_stops
        );
        if let Ok(ev) = ui_rx.recv_timeout(Duration::from_millis(200)) {
            match ev {
                UiEvent::RecordingStopped { path: Some(p), .. } => rapid_saved_paths.push(p),
                UiEvent::RecordingStopped { path: None, .. } => rapid_empty_stops += 1,
                UiEvent::RecordingFailed { error } => {
                    panic!("Rapid start/stop cycle unexpectedly failed: {error}");
                }
                _ => {}
            }
        }
    }
    assert_eq!(rapid_empty_stops, 6, "Expected 6 stop-before-IDR cycles");
    assert_eq!(rapid_saved_paths.len(), 6, "Expected 6 saved MP4 cycles");
    assert!(!recorder.was_current_session_auto_stopped());
    assert_zero_partial_or_tmp_leftovers(&rapid_dir);
    {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();
        for p in &rapid_saved_paths {
            let probe = probe_mp4_file(p).expect("Rapid-cycle MP4 must be playable");
            assert!(probe.has_audio);
            assert!(probe.duration_secs >= 1.5);
        }
    }

    // -------------------------------------------------------------------------
    // Part B: Concurrent `F8` Quick Discord (< 9.5 MB) + `Alt+F10` Full Replay
    //         exports running WHILE direct-to-disk recording is active
    // -------------------------------------------------------------------------
    let concurrent_dir = temp_dir.join("concurrent");
    let mut ring = ReplayRingBuffer::new(30, 64 * 1024 * 1024);
    ring.start_new_epoch_with_privacy(50, 1, Some(v_cfg.clone()), Some(a_cfg.clone()), "CoopGame");

    assert!(recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
        epoch: 50,
        game_name: "CoopGame".to_string(),
        output_root: concurrent_dir.clone(),
        video_cfg: v_cfg.clone(),
        initial_audio_cfg: Some(a_cfg.clone()),
        expect_audio: true,
        announce_start: true,
        play_chime: false,
    }));

    // Feed first pass of GOPs into BOTH ring buffer & manual recorder:
    for p in &video_packets {
        ring.push_video_packet(p.clone());
        let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
            epoch: 50,
            packet: p.clone(),
        });
    }
    for p in &audio_packets {
        ring.push_audio_packet(p.clone());
        let _ = recorder.send(RecorderWorkerCmd::AudioPacket {
            epoch: 50,
            packet: p.clone(),
        });
    }

    // Snapshot ring buffer mid-recording and launch F8 + Alt+F10 saves concurrently:
    let (save_ui_tx, save_ui_rx) = bounded::<UiEvent>(32);
    let mut save_worker = SaveWorker::spawn(save_ui_tx, None);

    let quick_snap = ring
        .snapshot_tail(None, 2)
        .expect("Ring snapshot_tail for F8 must succeed");
    let full_snap = ring
        .snapshot()
        .expect("Ring full snapshot for Alt+F10 must succeed");

    assert!(
        save_worker.try_submit(SaveJob {
            kind: SaveKind::QuickDiscord,
            privacy_revision: 1,
            snapshot: quick_snap,
            output_root: concurrent_dir.clone(),
            clipboard_seq: 1,
            play_chime_on_success: false,
        }),
        "QuickDiscord save submission must succeed"
    );

    // Continue pumping a second batch of live shifted packets into the active manual recorder
    // while the F8 QuickDiscord transcode is running in parallel!
    let shift_hns = 2 * HNS_PER_SEC;
    for p in &video_packets {
        let mut shifted = p.clone();
        shifted.pts_hns += shift_hns;
        let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
            epoch: 50,
            packet: shifted,
        });
    }
    for p in &audio_packets {
        let mut shifted = p.clone();
        shifted.pts_hns += shift_hns;
        let _ = recorder.send(RecorderWorkerCmd::AudioPacket {
            epoch: 50,
            packet: shifted,
        });
    }

    let quick_outcome = match save_ui_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("QuickDiscord save must complete")
    {
        UiEvent::SaveCompleted(Ok(out)) => *out,
        other => panic!("Expected QuickDiscord SaveCompleted(Ok), got {other:?}"),
    };
    assert!(
        save_worker.try_submit(SaveJob {
            kind: SaveKind::FullReplay,
            privacy_revision: 1,
            snapshot: full_snap,
            output_root: concurrent_dir.clone(),
            clipboard_seq: 2,
            play_chime_on_success: false,
        }),
        "FullReplay save submission must succeed"
    );
    let full_outcome = match save_ui_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("FullReplay save must complete")
    {
        UiEvent::SaveCompleted(Ok(out)) => *out,
        other => panic!("Expected FullReplay SaveCompleted(Ok), got {other:?}"),
    };

    // Stop manual recording now and verify all 3 outputs coexist and are valid playable MP4s!
    assert!(recorder.send(RecorderWorkerCmd::FinalizeStop {
        play_chime: false,
        reason: None,
    }));
    let rec_concurrent_path = loop {
        match ui_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("Expected concurrent manual RecordingStopped")
        {
            UiEvent::RecordingStopped { path: Some(p), .. } => break p,
            UiEvent::RecordingFailed { error } => {
                panic!("Concurrent manual recording failed: {error}");
            }
            _ => {}
        }
    };
    save_worker.shutdown_and_join(true);

    let quick_path = quick_outcome
        .share_path
        .expect("QuickDiscord must emit share_path");
    let full_path = full_outcome
        .master_path
        .expect("FullReplay must emit master_path");
    {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();
        let p_q = probe_mp4_file(&quick_path).unwrap();
        assert!(is_valid_discord_file_size(p_q.file_bytes));
        assert!(p_q.has_audio);

        let p_f = probe_mp4_file(&full_path).unwrap();
        assert!(p_f.has_audio);

        let p_r = probe_mp4_file(&rec_concurrent_path).unwrap();
        assert!(p_r.has_audio);
        assert!(
            p_r.duration_secs >= 3.2,
            "Active recording must contain both live batches (got {:.2}s)",
            p_r.duration_secs
        );
    }
    assert_zero_partial_or_tmp_leftovers(&concurrent_dir);

    // -------------------------------------------------------------------------
    // Part C: Mid-Recording Privacy Transitions (`IncludeAll` -> `VideoOnly` roll
    //         + `FlushRetiredEpoch` pause boundary — ZERO leaked audio!)
    // -------------------------------------------------------------------------
    let privacy_dir = temp_dir.join("privacy_matrix");
    assert!(recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
        epoch: 100,
        game_name: "PrivacyTest".to_string(),
        output_root: privacy_dir.clone(),
        video_cfg: v_cfg.clone(),
        initial_audio_cfg: Some(a_cfg.clone()),
        expect_audio: true,
        announce_start: true,
        play_chime: false,
    }));
    for p in &video_packets {
        let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
            epoch: 100,
            packet: p.clone(),
        });
    }
    for p in &audio_packets {
        let _ = recorder.send(RecorderWorkerCmd::AudioPacket {
            epoch: 100,
            packet: p.clone(),
        });
    }
    // Privacy tightening to `VideoOnly` rolls cleanly onto epoch 101 with `expect_audio: false`:
    assert!(recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
        epoch: 101,
        game_name: "PrivacyTest".to_string(),
        output_root: privacy_dir.clone(),
        video_cfg: v_cfg.clone(),
        initial_audio_cfg: None,
        expect_audio: false,
        announce_start: false,
        play_chime: false,
    }));
    // Stale audio packet tagged with retired epoch 100 MUST be ignored by epoch 101!
    for p in &audio_packets {
        let _ = recorder.send(RecorderWorkerCmd::AudioPacket {
            epoch: 100,
            packet: p.clone(),
        });
    }
    for p in &video_packets {
        let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
            epoch: 101,
            packet: p.clone(),
        });
    }
    // Pause / SessionLock flushes epoch 101 without stopping user intent:
    assert!(recorder.send(RecorderWorkerCmd::FlushRetiredEpoch { retired_epoch: 101 }));
    assert!(recorder.send(RecorderWorkerCmd::FinalizeStop {
        play_chime: false,
        reason: Some("Done".to_string()),
    }));

    let mut seg_paths = Vec::new();
    let p_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < p_deadline);
        if let Ok(ev) = ui_rx.recv_timeout(Duration::from_millis(200)) {
            match ev {
                UiEvent::RecordingSegmentSaved { path, .. } => seg_paths.push(path),
                UiEvent::RecordingStopped { path, .. } => {
                    if let Some(p) = path {
                        seg_paths.push(p);
                    }
                    break;
                }
                UiEvent::RecordingFailed { error } => {
                    panic!("Privacy matrix roll failed: {error}");
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        seg_paths.len(),
        2,
        "Expected Segment 1 (IncludeAll) and Segment 2 (VideoOnly)"
    );
    {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();
        let seg1 = probe_mp4_file(&seg_paths[0]).unwrap();
        let seg2 = probe_mp4_file(&seg_paths[1]).unwrap();
        assert!(seg1.has_audio, "Pre-privacy segment must preserve audio");
        assert!(
            !seg2.has_audio,
            "Post-privacy VideoOnly segment must contain ZERO leaked audio"
        );
    }
    assert_zero_partial_or_tmp_leftovers(&privacy_dir);

    // -------------------------------------------------------------------------
    // Part D: Disk-Stall Backpressure & Lossless Control Channel Regression
    //         (Fixes High Bug #2: flooding > MEDIA_PACKET_QUEUE_CAP media packets
    //         must NEVER evict UpdateSequenceHeader / FinalizeStop / Shutdown!)
    // -------------------------------------------------------------------------
    let backpressure_dir = temp_dir.join("backpressure");
    assert!(recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
        epoch: 200,
        game_name: "BackpressureTest".to_string(),
        output_root: backpressure_dir.clone(),
        video_cfg: v_cfg.clone(),
        initial_audio_cfg: None,
        expect_audio: false,
        announce_start: true,
        play_chime: false,
    }));
    // Flood MEDIA_PACKET_QUEUE_CAP + 512 media packets non-blockingly (exceeding channel cap!)
    // while simultaneously sending control boundaries — ZERO control commands may return false!
    let flood_total = MEDIA_PACKET_QUEUE_CAP + 512;
    let first_idr = video_packets
        .iter()
        .find(|p| p.is_keyframe)
        .unwrap()
        .clone();
    let sample_delta = delta_only[0].clone();
    let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
        epoch: 200,
        packet: first_idr.clone(),
    });
    for i in 1..flood_total {
        let mut pkt = if i % 30 == 0 {
            first_idr.clone()
        } else {
            sample_delta.clone()
        };
        pkt.pts_hns = 200 * HNS_PER_SEC + (i as i64) * (HNS_PER_SEC / 30);
        let _ = recorder.send(RecorderWorkerCmd::VideoPacket {
            epoch: 200,
            packet: pkt,
        });
        if i == MEDIA_PACKET_QUEUE_CAP {
            assert!(
                recorder.send(RecorderWorkerCmd::UpdateSequenceHeader {
                    epoch: 200,
                    sequence_header: v_cfg.sequence_header.clone(),
                }),
                "Control command UpdateSequenceHeader must NEVER be dropped under full media backpressure"
            );
        }
    }
    assert!(
        recorder.send(RecorderWorkerCmd::FinalizeStop {
            play_chime: false,
            reason: None,
        }),
        "Control command FinalizeStop must NEVER be dropped under full media backpressure"
    );

    let bp_stopped_path = loop {
        match ui_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("FinalizeStop must deliver RecordingStopped even after media flood")
        {
            UiEvent::RecordingStopped { path, .. } => break path,
            UiEvent::RecordingFailed { error } => {
                panic!("Backpressure segment failed: {error}");
            }
            _ => {}
        }
    };
    let bp_path = bp_stopped_path.expect("Backpressure segment must produce a playable MP4");
    {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();
        let probed = probe_mp4_file(&bp_path).expect("Backpressure MP4 must be valid");
        assert!(probed.file_bytes > 0);
    }

    recorder.shutdown_and_join();
    assert_zero_partial_or_tmp_leftovers(&backpressure_dir);
    assert_eq!(
        active_mf_guard_count(),
        mf_before,
        "AppMfGuard reference count must remain strictly balanced after manual recorder stress"
    );
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_quality_preview_cancel_reopen_discontinuity_and_locked_file_resilience() {
    // -------------------------------------------------------------------------
    // Part A: `EpochTimeline::absorb_discontinuity` recovers cleanly instead of
    //         livelocking on >500ms GPU/encoder hiccups (High Bug #4 regression)
    // -------------------------------------------------------------------------
    let mut tl = EpochTimeline::new(1, 60);
    assert_eq!(
        tl.schedule_video_tick(1_000_000),
        VideoTickDecision::Emit {
            slot: 0,
            pts_hns: 0
        }
    );
    // Simulate a 750 ms stall (> 500 ms VIDEO_DISCONTINUITY_HNS):
    let stalled_qpc = 1_000_000 + 7_500_000;
    let gap = match tl.schedule_video_tick(stalled_qpc) {
        VideoTickDecision::Discontinuity { gap_hns } => gap_hns,
        other => panic!("Expected Discontinuity on 750ms jump, got {other:?}"),
    };
    tl.absorb_discontinuity(gap);
    // Immediate next tick at the same or slightly later QPC MUST resume `Emit` smoothly!
    match tl.schedule_video_tick(stalled_qpc) {
        VideoTickDecision::Emit { slot, pts_hns } => {
            assert_eq!(slot, 1);
            assert!(pts_hns > 0);
        }
        other => panic!("Expected Emit immediately after absorb_discontinuity, got {other:?}"),
    }
    // Subsequent regular 60fps ticks continue advancing monotonically:
    match tl.schedule_video_tick(stalled_qpc + 170_000) {
        VideoTickDecision::Emit { slot, pts_hns } => {
            assert_eq!(slot, 2);
            assert!(pts_hns > 166_666);
        }
        other => panic!("Expected monotonic slot 2 Emit, got {other:?}"),
    }

    // -------------------------------------------------------------------------
    // Part B: Closing Settings mid-preview cancels job #1, prevents stale
    //         delivery to reopened Settings, and lets job #2 start cleanly
    //         (High Bug #3 regression)
    // -------------------------------------------------------------------------
    {
        let _ui_serial = UI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (cw_tx, _cw_rx) = bounded::<ControlWindowEvent>(16);
        let cw = ControlWindow::create(cw_tx).unwrap();
        let disp = mock_qhd_display();
        let cfg = FlashClipConfig::default();

        let (sev_tx_1, _sev_rx_1) = bounded::<SettingsUiEvent>(8);
        let sw1 = SettingsWindow::open(
            &cfg,
            std::slice::from_ref(&disp),
            &[],
            0,
            sev_tx_1,
            cw.wake_handle(),
            false,
        )
        .unwrap();

        let mut worker = QualityPreviewWorker::new(cw.wake_handle());
        let dummy_req = QualityPreviewRequest {
            monitor_mode: MonitorMode::Primary,
            monitor_device_path: disp.device_path.clone(),
            game_exes: Vec::new(),
            output_preset: OutputPreset::Fhd1080p,
            fps: 60,
            video_bitrate_bps: 24_000_000,
            capture_cursor: true,
            duration: Duration::from_secs(3),
            output_path: std::env::temp_dir().join("fc_dummy_preview.mp4"),
        };

        let entered_job1 = Arc::new(Barrier::new(2));
        let entered_job1_cl = Arc::clone(&entered_job1);
        let job1_saw_cancel = Arc::new(AtomicBool::new(false));
        let job1_saw_cancel_cl = Arc::clone(&job1_saw_cancel);

        let job1_id = worker
            .try_start_with_runner(dummy_req.clone(), move |req, cancel| {
                entered_job1_cl.wait();
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if cancel.load(Ordering::Acquire) {
                        job1_saw_cancel_cl.store(true, Ordering::Release);
                        anyhow::bail!("Quality preview cancelled");
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(QualityPreviewOutcome {
                    path: req.output_path,
                    output_width: 1920,
                    output_height: 1080,
                    effective_fps: 60,
                    duration_secs: 3.0,
                    bytes: 1_000_000,
                    avg_mbps: 24.0,
                    frames_encoded: 180,
                })
            })
            .expect("Job #1 must start");
        entered_job1.wait();

        // Double-trigger while uncancelled Job #1 is active MUST be rejected:
        assert!(
            worker
                .try_start_with_runner(dummy_req.clone(), |_, _| unreachable!())
                .is_none(),
            "Double-trigger while uncancelled preview is active must return None"
        );

        // User closes SettingsWindow mid-preview: destroy HWND & cancel Job #1 asynchronously!
        let mut active_preview_job_id: Option<u64> = Some(job1_id);
        assert_eq!(active_preview_job_id, worker.active_job_id());
        unsafe {
            let _ = DestroyWindow(sw1.hwnd());
        }
        assert!(!sw1.is_alive());
        worker.request_cancel();
        active_preview_job_id = None;
        assert_eq!(active_preview_job_id, worker.active_job_id());
        drop(sw1);

        // User immediately reopens SettingsWindow and clicks `Test (3s)` again:
        let (sev_tx_2, _sev_rx_2) = bounded::<SettingsUiEvent>(8);
        let sw2 = SettingsWindow::open(
            &cfg,
            std::slice::from_ref(&disp),
            &[],
            0,
            sev_tx_2,
            cw.wake_handle(),
            false,
        )
        .unwrap();

        let job2_id = worker
            .try_start_with_runner(dummy_req.clone(), move |req, _cancel| {
                Ok(QualityPreviewOutcome {
                    path: req.output_path,
                    output_width: 1920,
                    output_height: 1080,
                    effective_fps: 60,
                    duration_secs: 3.0,
                    bytes: 2_000_000,
                    avg_mbps: 24.0,
                    frames_encoded: 180,
                })
            })
            .expect("Reopened SettingsWindow must reap cancelled Job #1 and start Job #2");
        assert!(job2_id > job1_id);
        assert!(
            job1_saw_cancel.load(Ordering::Acquire),
            "Cancelled Job #1 must have observed cancel_flag before Job #2 started"
        );
        // Any stale outcome carrying `job1_id` would NEVER match `active_preview_job_id == Some(job2_id)`:
        active_preview_job_id = Some(job2_id);
        assert_ne!(active_preview_job_id, Some(job1_id));

        let deadline = Instant::now() + Duration::from_secs(3);
        let (finished_id, res) = loop {
            if let Some(out) = worker.try_recv_outcome() {
                break out;
            }
            assert!(Instant::now() < deadline, "Timed out waiting for Job #2");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(active_preview_job_id, Some(finished_id));
        assert_eq!(finished_id, job2_id);
        let outcome = res.expect("Job #2 must succeed");
        assert_eq!(outcome.bytes, 2_000_000);
        sw2.notify_preview_finished(Ok("Preview ready"));

        unsafe {
            let _ = DestroyWindow(sw2.hwnd());
        }
        drop(sw2);
        drop(cw);
    }

    // -------------------------------------------------------------------------
    // Part C: Locked `quality_preview.mp4` (open in media player without
    //         FILE_SHARE_DELETE) gracefully falls back to `_2.._4`, and fails
    //         with an actionable error + zero orphan `.partial.mp4` when all 4
    //         slots are locked!
    // -------------------------------------------------------------------------
    {
        let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mf_before = active_mf_guard_count();
        let preview_dir =
            std::env::temp_dir().join(format!("fc_v030_locked_preview_{}", std::process::id()));
        let _ = fs::remove_dir_all(&preview_dir);
        fs::create_dir_all(&preview_dir).unwrap();
        let primary_path = preview_dir.join("quality_preview.mp4");

        {
            let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
            let _mf = AppMfGuard::acquire().unwrap();
            let (v_cfg, _a_cfg, v_pkts, _a_pkts) =
                encode_synthetic_av_fixture(640, 360, 30, 35, 10 * HNS_PER_SEC);

            // 1. Initial write creates `quality_preview.mp4`:
            let (p1, b1, _) =
                write_video_only_preview_mp4_atomic(&v_pkts, &v_cfg, &primary_path).unwrap();
            assert_eq!(p1, primary_path);
            assert!(b1 > 0);

            // 2. Lock `quality_preview.mp4` like an open media player (FILE_SHARE_READ only, NO DELETE/WRITE):
            let lock_1 = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&primary_path)
                .expect("Must lock slot 1");

            // 3. Second `Test (3s)` falls back cleanly to `quality_preview_2.mp4`:
            let (p2, b2, _) =
                write_video_only_preview_mp4_atomic(&v_pkts, &v_cfg, &primary_path).unwrap();
            assert_eq!(p2, preview_dir.join("quality_preview_2.mp4"));
            assert_eq!(b2, b1);
            let probe2 = probe_mp4_file(&p2).expect("Fallback preview_2.mp4 must be playable");
            assert!(!probe2.has_audio);
            assert_zero_partial_or_tmp_leftovers(&preview_dir);

            // 4. Lock slots 2, 3, and 4 as well — next preview must return clear actionable error & zero orphans:
            let lock_2 = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&p2)
                .unwrap();
            let (p3, _, _) =
                write_video_only_preview_mp4_atomic(&v_pkts, &v_cfg, &primary_path).unwrap();
            assert_eq!(p3, preview_dir.join("quality_preview_3.mp4"));
            let lock_3 = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&p3)
                .unwrap();
            let (p4, _, _) =
                write_video_only_preview_mp4_atomic(&v_pkts, &v_cfg, &primary_path).unwrap();
            assert_eq!(p4, preview_dir.join("quality_preview_4.mp4"));
            let lock_4 = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&p4)
                .unwrap();

            let err_all_locked =
                write_video_only_preview_mp4_atomic(&v_pkts, &v_cfg, &primary_path)
                    .expect_err("All 4 locked preview slots must return an actionable error");
            let msg = format!("{err_all_locked:#}");
            assert!(
                msg.contains("close open video player and retry"),
                "Expected actionable player-lock hint, got: {msg}"
            );
            assert_zero_partial_or_tmp_leftovers(&preview_dir);

            drop((lock_1, lock_2, lock_3, lock_4));
        }

        assert_eq!(active_mf_guard_count(), mf_before);
        let _ = fs::remove_dir_all(&preview_dir);
    }
}

#[test]
fn test_v02_config_migration_hotkey_diff_reload_rollback_and_quality_boundaries() {
    // -------------------------------------------------------------------------
    // Part A: Exact v0.2.0 / v0.2.1 `config.toml` migration (no v0.3.0 fields)
    // -------------------------------------------------------------------------
    let v021_toml = r#"
schema_version = 2
monitor_mode = "primary"
output_preset = "fit_1080p"
fps = 60
video_bitrate_bps = 18000000
audio_bitrate_bps = 160000
replay_duration_secs = 90
quick_clip_duration_secs = 20
quick_hotkey = "F8"
full_hotkey = "Alt+F10"
audio_mode = "exclude_discord"
mic_enabled = false
"#;
    let (migrated, _rep) =
        FlashClipConfig::parse_and_migrate_str(v021_toml).expect("v0.2.1 config must migrate");
    assert_eq!(migrated.output_preset, OutputPreset::Fit1080p);
    assert_eq!(migrated.video_bitrate_bps, 18_000_000);
    assert_eq!(migrated.record_hotkey, "Alt+F9");
    assert!(!migrated.mic_muted);
    assert!(migrated.mic_mute_hotkey.is_empty());
    assert_eq!(
        infer_quality_preset(1920, 1080, 60, migrated.video_bitrate_bps),
        QualityPreset::Custom
    );
    // Roundtrip re-serialization is idempotent:
    let roundtrip_str = toml::to_string_pretty(&migrated).unwrap();
    let (roundtrip, _) = FlashClipConfig::parse_and_migrate_str(&roundtrip_str).unwrap();
    assert_eq!(roundtrip.record_hotkey, "Alt+F9");
    assert_eq!(roundtrip.video_bitrate_bps, 18_000_000);
    assert_eq!(roundtrip.output_preset, OutputPreset::Fit1080p);

    // Legacy v0.2.0 config using `full_alias_hotkey = "Alt+F9"` auto-clears default `record_hotkey`:
    let v020_alias_conflict = r#"
schema_version = 2
quick_hotkey = "F8"
full_hotkey = "Alt+F10"
full_alias_hotkey = "Alt+F9"
"#;
    let (alias_migrated, _) = FlashClipConfig::parse_and_migrate_str(v020_alias_conflict)
        .expect("Legacy full_alias_hotkey=Alt+F9 must auto-clear default record_hotkey");
    assert_eq!(alias_migrated.full_alias_hotkey, "Alt+F9");
    assert!(alias_migrated.record_hotkey.is_empty());

    // -------------------------------------------------------------------------
    // Part B: Hotkey Diff Edge Cases (repeated saves with occupied hotkeys,
    //         swapping bindings, clearing to blank, and ReloadConfig rollback sync)
    // -------------------------------------------------------------------------
    let (occ_tx, _occ_rx) = bounded::<ControlWindowEvent>(8);
    let (app_tx, _app_rx) = bounded::<ControlWindowEvent>(8);
    let occ_win = ControlWindow::create(occ_tx).unwrap();
    let app_win = ControlWindow::create(app_tx).unwrap();

    let occupied_full = parse_hotkey("Ctrl+Alt+Shift+F10").unwrap();
    let occupied_extra = parse_hotkey("Ctrl+Alt+Shift+F11").unwrap();
    unsafe {
        RegisterHotKey(
            Some(occ_win.hwnd()),
            0x5100,
            occupied_full.modifiers,
            occupied_full.vk.0 as u32,
        )
        .unwrap();
        RegisterHotKey(
            Some(occ_win.hwnd()),
            0x5101,
            occupied_extra.modifiers,
            occupied_extra.vk.0 as u32,
        )
        .unwrap();
    }

    let mut cfg = FlashClipConfig {
        quick_hotkey: "Ctrl+Alt+Shift+F5".to_string(),
        full_hotkey: "Ctrl+Alt+Shift+F10".to_string(), // externally occupied!
        full_alias_hotkey: String::new(),
        record_hotkey: "Ctrl+Alt+Shift+F7".to_string(),
        mic_mute_hotkey: String::new(),
        ..Default::default()
    };
    let (mut bindings, init_warns) = HotkeyBindings::register_initial(app_win.hwnd(), &cfg);
    assert_eq!(init_warns.len(), 1);
    assert!(bindings.conflict_summary_warning().is_some());

    // 5 repeated unrelated saves (audio/bitrate/FPS/preset) execute ZERO OS hotkey calls and never rollback:
    let calls_after_init = bindings.os_mutation_call_count();
    for step in 0..5u32 {
        let mut next = cfg.clone();
        next.audio_mode = if step % 2 == 0 {
            AudioMode::IncludeAll
        } else {
            AudioMode::VideoOnly
        };
        next.video_bitrate_bps = (20 + step * 10) * 1_000_000;
        let diff = bindings
            .apply_config_diff(&cfg, &next)
            .expect("Unrelated saves must never fail due to unchanged occupied hotkey");
        assert_eq!(bindings.os_mutation_call_count(), calls_after_init);
        assert!(diff.conflict_warning.is_some());
        cfg = next;
    }

    // Swapping `quick_hotkey` <-> `record_hotkey` works cleanly with zero self-collision:
    let calls_before_swap = bindings.os_mutation_call_count();
    let mut swapped = cfg.clone();
    swapped.quick_hotkey = "Ctrl+Alt+Shift+F7".to_string();
    swapped.record_hotkey = "Ctrl+Alt+Shift+F5".to_string();
    let _swap_diff = bindings
        .apply_config_diff(&cfg, &swapped)
        .expect("Swapping two owned hotkeys must succeed atomically");
    assert_eq!(bindings.os_mutation_call_count() - calls_before_swap, 4);
    assert_eq!(bindings.quick_label, "Ctrl+Alt+Shift+F7");
    assert_eq!(bindings.record_label, "Ctrl+Alt+Shift+F5");
    cfg = swapped;

    // Simulate `ReloadConfig` loading a file whose `record_hotkey` conflicts with `occupied_extra`:
    // `apply_config_diff` rolls back, and restoring `cfg`'s hotkey fields onto `reloaded` keeps them 1-to-1!
    let mut reloaded = cfg.clone();
    reloaded.video_bitrate_bps = 48_000_000;
    reloaded.record_hotkey = "Ctrl+Alt+Shift+F11".to_string(); // externally occupied!
    assert!(bindings.apply_config_diff(&cfg, &reloaded).is_err());
    reloaded.quick_hotkey = cfg.quick_hotkey.clone();
    reloaded.full_hotkey = cfg.full_hotkey.clone();
    reloaded.full_alias_hotkey = cfg.full_alias_hotkey.clone();
    reloaded.record_hotkey = cfg.record_hotkey.clone();
    reloaded.mic_mute_hotkey = cfg.mic_mute_hotkey.clone();
    assert_eq!(reloaded.record_hotkey, bindings.record_label);
    assert_eq!(reloaded.quick_hotkey, bindings.quick_label);
    assert_eq!(reloaded.video_bitrate_bps, 48_000_000);
    cfg = reloaded;

    // Clearing the conflicted `full_hotkey` to blank removes the warning cleanly with 0 OS calls:
    let calls_before_clear = bindings.os_mutation_call_count();
    let mut cleared = cfg.clone();
    cleared.full_hotkey.clear();
    let clr_diff = bindings.apply_config_diff(&cfg, &cleared).unwrap();
    assert_eq!(bindings.os_mutation_call_count(), calls_before_clear);
    assert!(clr_diff.conflict_warning.is_none());
    assert!(bindings.conflict_summary_warning().is_none());

    drop(bindings);
    unsafe {
        let _ = UnregisterHotKey(Some(occ_win.hwnd()), 0x5100);
        let _ = UnregisterHotKey(Some(occ_win.hwnd()), 0x5101);
    }
    drop(app_win);
    drop(occ_win);

    // -------------------------------------------------------------------------
    // Part C: QualityPreset + Fit Bitrate Boundaries (4..=100 Mbps) & Odd/Ultrawide
    //         Scaling Dimension Alignment
    // -------------------------------------------------------------------------
    assert_eq!(MAX_VIDEO_BITRATE_BPS, 100_000_000);
    assert_eq!(
        recommended_video_mbps(320, 240, 30, QualityPreset::Compact),
        4,
        "Tiny resolutions must clamp cleanly at 4 Mbps floor"
    );
    assert_eq!(
        recommended_video_mbps(7680, 4320, 120, QualityPreset::Ultra),
        100,
        "8K120 Ultra must clamp cleanly at 100 Mbps ceiling"
    );
    assert_eq!(
        suggest_fit_video_bitrate_bps(8 * 1024 * 1024 * 1024, 30, 60, 160_000),
        Some(MAX_VIDEO_BITRATE_BPS)
    );
    assert_eq!(
        suggest_fit_video_bitrate_bps(12 * 1024 * 1024, 300, 60, 160_000),
        None,
        "Impossible 12 MiB budget for 5-minute replay must return None instead of going below 4 Mbps"
    );

    for (src_w, src_h) in [
        (1365u32, 767u32),
        (1919, 1079),
        (2561, 1439),
        (3440, 1440),
        (5120, 1440),
    ] {
        for preset in [
            OutputPreset::Native,
            OutputPreset::Uhd2160p,
            OutputPreset::Qhd1440p,
            OutputPreset::Fhd1080p,
            OutputPreset::Hd720p,
        ] {
            let (out_w, out_h) = compute_output_dimensions(src_w, src_h, preset)
                .unwrap_or_else(|e| panic!("Scaling {src_w}x{src_h} -> {preset:?} failed: {e:#}"));
            assert!(out_w >= 64 && out_h >= 64);
            assert_eq!(out_w % 2, 0, "Output width {out_w} must be even for NV12");
            assert_eq!(out_h % 2, 0, "Output height {out_h} must be even for NV12");
        }
    }
}
