use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static MF_TEST_LOCK: Mutex<()> = Mutex::new(());

use crossbeam_channel::bounded;
use windows::Win32::Foundation::LUID;
use windows::Win32::Media::MediaFoundation::{
    eAVEncH264VLevel4_2, eAVEncH264VLevel5, eAVEncH264VLevel5_1, eAVEncH264VLevel5_2,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;

use flashclip::CaptureEngine;
use flashclip::budget::suggest_fit_video_bitrate_bps;
use flashclip::capture::{CapturedNv12Frame, create_d3d11_device};
use flashclip::config::{
    AudioMode, FlashClipConfig, MAX_VIDEO_BITRATE_BPS, MonitorMode, OutputPreset, parse_hotkey,
};
use flashclip::control_window::{ControlWindow, ControlWindowEvent, HotkeyBindings};
use flashclip::display::compute_output_dimensions;
use flashclip::encoder::{
    AudioAacEncoder, HardwareH264Encoder, recommended_h264_output_buffer_bytes,
    select_h264_level_for_stream,
};
use flashclip::recorder::{
    MEDIA_PACKET_QUEUE_CAP, ManualRecordRebaser, ManualRecorderWorker, RecorderWorkerCmd,
};
use flashclip::ring_buffer::{EncodedPacket, HNS_PER_SEC};
use flashclip::runtime::{
    AppMfGuard, ComThreadGuard, PauseReason, RuntimePhase, RuntimeStatusSnapshot, SupervisorCmd,
    UiEvent, active_mf_guard_count,
};
use flashclip::transcoder::probe_mp4_file;
use flashclip::tray::{
    escape_win32_menu_text, format_tray_phase_status_text, resolve_menu_hotkey_label,
};
use flashclip::ui_theme::render_flashclip_tray_badge_rgba;

#[test]
fn test_4k_2k_1080p_presets_toml_roundtrip_upscale_downscale_h264_levels_and_100mbps_budget() {
    // 1. Default config includes Alt+F9 record_hotkey and supports up to 100 Mbps video bitrate:
    let def = FlashClipConfig::default();
    assert_eq!(def.record_hotkey, "Alt+F9");
    assert_eq!(MAX_VIDEO_BITRATE_BPS, 100_000_000);

    // 2. Explicit 4K / 2K / 1080p / 720p / Native + legacy Fit1080p / Fit720p TOML aliases & roundtrip:
    for (raw_preset, expected) in [
        ("native", OutputPreset::Native),
        ("uhd_2160p", OutputPreset::Uhd2160p),
        ("4k", OutputPreset::Uhd2160p),
        ("2160p", OutputPreset::Uhd2160p),
        ("qhd_1440p", OutputPreset::Qhd1440p),
        ("2k", OutputPreset::Qhd1440p),
        ("1440p", OutputPreset::Qhd1440p),
        ("fhd_1080p", OutputPreset::Fhd1080p),
        ("1080p", OutputPreset::Fhd1080p),
        ("hd_720p", OutputPreset::Hd720p),
        ("720p", OutputPreset::Hd720p),
        ("fit_1080p", OutputPreset::Fit1080p),
        ("fit_720p", OutputPreset::Fit720p),
    ] {
        let toml_doc = format!(
            "schema_version = 2\noutput_preset = \"{raw_preset}\"\nfps = 120\nvideo_bitrate_bps = 85000000\n"
        );
        let (parsed, _) = FlashClipConfig::parse_and_migrate_str(&toml_doc).unwrap();
        assert_eq!(parsed.output_preset, expected);
        assert_eq!(parsed.fps, 120);
        assert_eq!(parsed.video_bitrate_bps, 85_000_000);
        assert_eq!(parsed.record_hotkey, "Alt+F9");
    }

    // Above 100 Mbps clamps cleanly to 100_000_000 bps, and Fit Bitrate caps at <= 100 Mbps:
    let (clamped_100, _) = FlashClipConfig::parse_and_migrate_str(
        "schema_version = 2\nvideo_bitrate_bps = 150000000\n",
    )
    .unwrap();
    assert_eq!(clamped_100.video_bitrate_bps, 100_000_000);
    let fit_huge_ram = suggest_fit_video_bitrate_bps(4 * 1024 * 1024 * 1024, 30, 60, 160_000);
    assert_eq!(fit_huge_ram, Some(100_000_000));

    // Legacy v2 config that bound full_hotkey = "Alt+F9" without specifying record_hotkey
    // must auto-clear default record_hotkey instead of failing startup, while explicit duplicate fails:
    let (legacy_alt_f9, _) = FlashClipConfig::parse_and_migrate_str(
        "schema_version = 2\nquick_hotkey = \"F8\"\nfull_hotkey = \"Alt+F9\"\n",
    )
    .unwrap();
    assert_eq!(legacy_alt_f9.full_hotkey, "Alt+F9");
    assert!(legacy_alt_f9.record_hotkey.is_empty());

    let explicit_dup = FlashClipConfig::parse_and_migrate_str(
        "schema_version = 2\nquick_hotkey = \"F8\"\nrecord_hotkey = \"F8\"\n",
    );
    assert!(explicit_dup.is_err());

    // 3. Aspect-ratio-preserving GPU upscaling & downscaling math (even dimensions, zero stretch):
    // Upscaling 1080p & 1440p -> 4K (3840x2160):
    assert_eq!(
        compute_output_dimensions(1920, 1080, OutputPreset::Uhd2160p).unwrap(),
        (3840, 2160)
    );
    assert_eq!(
        compute_output_dimensions(2560, 1440, OutputPreset::Uhd2160p).unwrap(),
        (3840, 2160)
    );
    // Upscaling 1080p -> 2K (2560x1440) without binary-float `.floor()` off-by-2 defect:
    assert_eq!(
        compute_output_dimensions(1920, 1080, OutputPreset::Qhd1440p).unwrap(),
        (2560, 1440)
    );
    // Downscaling 4K -> 2K / 1080p / 720p:
    assert_eq!(
        compute_output_dimensions(3840, 2160, OutputPreset::Qhd1440p).unwrap(),
        (2560, 1440)
    );
    assert_eq!(
        compute_output_dimensions(3840, 2160, OutputPreset::Fhd1080p).unwrap(),
        (1920, 1080)
    );
    assert_eq!(
        compute_output_dimensions(3840, 2160, OutputPreset::Hd720p).unwrap(),
        (1280, 720)
    );
    // 21:9 ultrawide (3440x1440, 43:18) -> 4K preserves aspect ratio inside 3840x2160 (1607.44 -> 1606 even):
    assert_eq!(
        compute_output_dimensions(3440, 1440, OutputPreset::Uhd2160p).unwrap(),
        (3840, 1606)
    );
    // Portrait 1440x2560 -> 4K (2160x3840):
    assert_eq!(
        compute_output_dimensions(1440, 2560, OutputPreset::Uhd2160p).unwrap(),
        (2160, 3840)
    );

    // 4. H.264 Annex A Level selection & buffer sizing for 1080p / 2K / 4K across 30/60/120 FPS:
    assert_eq!(
        select_h264_level_for_stream(1920, 1080, 60, 20_000_000),
        Some(eAVEncH264VLevel4_2.0 as u32)
    );
    assert_eq!(
        select_h264_level_for_stream(2560, 1440, 30, 30_000_000),
        Some(eAVEncH264VLevel5.0 as u32)
    );
    assert_eq!(
        select_h264_level_for_stream(2560, 1440, 60, 50_000_000),
        Some(eAVEncH264VLevel5_1.0 as u32)
    );
    assert_eq!(
        select_h264_level_for_stream(1920, 1080, 120, 45_000_000),
        Some(eAVEncH264VLevel5_1.0 as u32)
    );
    assert_eq!(
        select_h264_level_for_stream(3840, 2160, 30, 65_000_000),
        Some(eAVEncH264VLevel5_1.0 as u32)
    );
    assert_eq!(
        select_h264_level_for_stream(3840, 2160, 60, 100_000_000),
        Some(eAVEncH264VLevel5_2.0 as u32)
    );
    assert_eq!(
        select_h264_level_for_stream(2560, 1440, 120, 80_000_000),
        Some(eAVEncH264VLevel5_2.0 as u32)
    );
    assert_eq!(
        select_h264_level_for_stream(3840, 2160, 120, 100_000_000),
        None
    );
    assert_eq!(
        recommended_h264_output_buffer_bytes(3840, 2160),
        4 * 1024 * 1024
    );

    // 5. Red recording dot tray badge, tray label formatting (no duplicate 2560×1440, escaped `&&`,
    //    `[F8]`/`[Alt+F10]`/`[Alt+F9]` hotkey fallback), + transactional record_hotkey Win32 binding:
    let base_badge = render_flashclip_tray_badge_rgba(32, [0xDC, 0x26, 0x26], false);
    let rec_badge = render_flashclip_tray_badge_rgba(32, [0xDC, 0x26, 0x26], true);
    assert_ne!(
        base_badge, rec_badge,
        "Recording dot overlay must modify top-right badge pixels"
    );

    assert_eq!(
        escape_win32_menu_text("Audio & Privacy"),
        "Audio && Privacy"
    );
    assert_eq!(resolve_menu_hotkey_label("F8", "F8", ""), "F8");
    assert_eq!(resolve_menu_hotkey_label("", "Alt+F10", ""), "Alt+F10");
    assert_eq!(resolve_menu_hotkey_label("", "Alt+F9", ""), "Alt+F9");
    assert_eq!(resolve_menu_hotkey_label("", "", ""), "");

    let native_snap = RuntimeStatusSnapshot {
        phase: RuntimePhase::Ready,
        source_label: "Primary AW2725DF (2560×1440)".to_string(),
        source_width: 2560,
        source_height: 1440,
        output_width: 2560,
        output_height: 1440,
        target_fps: 60,
        ..Default::default()
    };
    assert_eq!(
        format_tray_phase_status_text(&native_snap),
        "Ready · Primary AW2725DF (2560×1440 @ 60fps)"
    );
    let scaled_snap = RuntimeStatusSnapshot {
        output_width: 3840,
        output_height: 2160,
        ..native_snap
    };
    assert_eq!(
        format_tray_phase_status_text(&scaled_snap),
        "Ready · Primary AW2725DF (2560×1440 → 3840×2160 @ 60fps)"
    );

    let (cw_tx_1, _cw_rx_1) = bounded::<ControlWindowEvent>(8);
    let (cw_tx_2, _cw_rx_2) = bounded::<ControlWindowEvent>(8);
    let cw_1 = ControlWindow::create(cw_tx_1).unwrap();
    let cw_2 = ControlWindow::create(cw_tx_2).unwrap();
    let rec_cfg = FlashClipConfig {
        quick_hotkey: "Ctrl+Alt+Shift+F5".to_string(),
        full_hotkey: "Ctrl+Alt+Shift+F6".to_string(),
        full_alias_hotkey: String::new(),
        record_hotkey: "Ctrl+Alt+Shift+F7".to_string(),
        ..Default::default()
    };
    let (mut rec_hk, rec_warns) = HotkeyBindings::register_initial(cw_1.hwnd(), &rec_cfg);
    assert!(rec_warns.is_empty(), "Unexpected warnings: {rec_warns:?}");
    assert_eq!(rec_hk.record_label, "Ctrl+Alt+Shift+F7");
    let conflict_rec = parse_hotkey("Ctrl+Alt+Shift+F8").unwrap();
    unsafe {
        windows::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey(
            Some(cw_2.hwnd()),
            0x3333,
            conflict_rec.modifiers,
            conflict_rec.vk.0 as u32,
        )
        .unwrap();
    }
    let mut bad_rec_cfg = rec_cfg.clone();
    bad_rec_cfg.record_hotkey = "Ctrl+Alt+Shift+F8".to_string();
    assert!(rec_hk.try_rebind(&bad_rec_cfg).is_err());
    assert_eq!(rec_hk.record_label, "Ctrl+Alt+Shift+F7");
    unsafe {
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey(
            Some(cw_2.hwnd()),
            0x3333,
        );
    }

    // 6. Live GPU hardware H.264 2K60 & 4K60 MFT negotiation verification (when hardware GPU is available):
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
    let _mf = AppMfGuard::acquire().unwrap();
    if let Ok((d3d_dev, _ctx)) = create_d3d11_device() {
        if let Ok(mut enc_2k) = HardwareH264Encoder::new_for_adapter(
            Some(&d3d_dev),
            LUID::default(),
            false,
            2560,
            1440,
            60,
            50_000_000,
        ) {
            assert!(enc_2k.is_hardware());
            enc_2k.flush_and_shutdown();
        }
        if let Ok(mut enc_4k) = HardwareH264Encoder::new_for_adapter(
            Some(&d3d_dev),
            LUID::default(),
            false,
            3840,
            2160,
            60,
            85_000_000,
        ) {
            assert!(enc_4k.is_hardware());
            enc_4k.flush_and_shutdown();
        }
    }
}

#[test]
fn test_manual_disk_recording_idr_gating_timestamp_rebasing_epoch_roll_pause_and_playable_mp4() {
    // Part A: Pure deterministic IDR start-gating & monotonic timestamp-rebasing math:
    let mut rebaser = ManualRecordRebaser::new();
    let dummy_payload: Arc<[u8]> = Arc::from(&[0, 0, 0, 1, 0x41, 1, 2][..]);

    // Pre-IDR P-frames & pre-IDR audio packets MUST be dropped:
    assert!(
        rebaser
            .accept_video(&EncodedPacket {
                data: Arc::clone(&dummy_payload),
                pts_hns: 50_000_000,
                duration_hns: 166_666,
                is_keyframe: false,
            })
            .is_none()
    );
    assert!(
        rebaser
            .accept_audio(&EncodedPacket {
                data: Arc::clone(&dummy_payload),
                pts_hns: 50_100_000,
                duration_hns: 213_333,
                is_keyframe: true,
            })
            .is_none()
    );
    assert!(!rebaser.has_started_on_idr());

    // First IDR keyframe at 50.50s anchors `base_pts_hns = 50_500_000` and rebases to exact `0`:
    let v0 = rebaser
        .accept_video(&EncodedPacket {
            data: Arc::clone(&dummy_payload),
            pts_hns: 50_500_000,
            duration_hns: 166_666,
            is_keyframe: true,
        })
        .expect("First IDR must be accepted");
    assert_eq!(v0.pts_hns, 0);
    assert!(v0.is_keyframe);

    // Audio packet slightly BEFORE `base_pts_hns` (50.40s < 50.50s) MUST still be dropped (never clamped to 0!):
    assert!(
        rebaser
            .accept_audio(&EncodedPacket {
                data: Arc::clone(&dummy_payload),
                pts_hns: 50_400_000,
                duration_hns: 213_333,
                is_keyframe: true,
            })
            .is_none()
    );

    // Audio packets >= `base_pts_hns` rebase cleanly with strict monotonicity:
    let a0 = rebaser
        .accept_audio(&EncodedPacket {
            data: Arc::clone(&dummy_payload),
            pts_hns: 50_500_000,
            duration_hns: 213_333,
            is_keyframe: true,
        })
        .unwrap();
    assert_eq!(a0.pts_hns, 0);
    assert!(
        rebaser
            .accept_audio(&EncodedPacket {
                data: Arc::clone(&dummy_payload),
                pts_hns: 50_500_000, // Duplicate PTS rejected
                duration_hns: 213_333,
                is_keyframe: true,
            })
            .is_none()
    );
    let a1 = rebaser
        .accept_audio(&EncodedPacket {
            data: Arc::clone(&dummy_payload),
            pts_hns: 50_713_333,
            duration_hns: 213_333,
            is_keyframe: true,
        })
        .unwrap();
    assert_eq!(a1.pts_hns, 213_333);

    // Video delta frame + duplicate-PTS safety clamp:
    let v1 = rebaser
        .accept_video(&EncodedPacket {
            data: Arc::clone(&dummy_payload),
            pts_hns: 50_666_666,
            duration_hns: 166_666,
            is_keyframe: false,
        })
        .unwrap();
    assert_eq!(v1.pts_hns, 166_666);
    let v1_dup = rebaser
        .accept_video(&EncodedPacket {
            data: Arc::clone(&dummy_payload),
            pts_hns: 50_666_666,
            duration_hns: 166_666,
            is_keyframe: false,
        })
        .unwrap();
    assert_eq!(v1_dup.pts_hns, 166_667);

    // Part B: Real Media Foundation end-to-end streaming disk recording + seamless privacy/epoch roll:
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mf_before = active_mf_guard_count();
    let temp_root = std::env::temp_dir().join(format!("fc_manual_rec_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_root);
    fs::create_dir_all(&temp_root).unwrap();

    {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();

        let width = 640u32;
        let height = 360u32;
        let fps = 30u32;
        let frame_dur = HNS_PER_SEC / (fps as i64);

        let mut v_enc = HardwareH264Encoder::new_for_adapter(
            None,
            LUID::default(),
            true,
            width,
            height,
            fps,
            3_000_000,
        )
        .unwrap();
        let mut a_enc = AudioAacEncoder::new(160_000).unwrap();
        let a_cfg = a_enc.audio_codec_config();

        // Encode 45 frames (1.5s) starting at non-zero epoch offset 25.0s:
        let base_offset = 25 * HNS_PER_SEC;
        let mut encoded_video = Vec::new();
        let nv12_size = (width as usize * height as usize * 3) / 2;
        for idx in 0..45i64 {
            if idx == 10 {
                v_enc.request_keyframe();
            }
            let mut nv12 = vec![0x80u8; nv12_size];
            for (y, px) in nv12
                .iter_mut()
                .take(width as usize * height as usize)
                .enumerate()
            {
                *px = (32 + ((idx as usize * 5 + y) % 180)) as u8;
            }
            let pkts = v_enc
                .encode_frame(
                    CapturedNv12Frame::CpuBuffer(nv12),
                    base_offset + idx * frame_dur,
                )
                .unwrap();
            encoded_video.extend(pkts);
        }
        encoded_video.extend(v_enc.drain().unwrap());
        let v_cfg = v_enc.video_codec_config();
        v_enc.flush_and_shutdown();
        assert!(
            encoded_video.iter().filter(|p| p.is_keyframe).count() >= 1,
            "Expected at least one encoded IDR keyframe"
        );

        let mut encoded_audio = Vec::new();
        let pcm_chunk = vec![0i16; 960 * 2]; // 20ms stereo @ 48 kHz
        for idx in 0..75i64 {
            let pkts = a_enc
                .encode_grid_pcm(&pcm_chunk, base_offset + idx * 200_000, 200_000)
                .unwrap();
            encoded_audio.extend(pkts);
        }

        let (ui_tx, ui_rx) = bounded::<UiEvent>(32);
        let mut recorder = ManualRecorderWorker::spawn(ui_tx, None);

        // Epoch 1: Start segment BEFORE audio format arrives (`initial_audio_cfg: None, expect_audio: true`)
        // and send a fake pre-IDR delta frame first to prove IDR gating:
        recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
            epoch: 1,
            game_name: "Cyberpunk 2077".to_string(),
            output_root: temp_root.clone(),
            video_cfg: v_cfg.clone(),
            initial_audio_cfg: None,
            expect_audio: true,
            announce_start: true,
            play_chime: false,
        });

        recorder.send(RecorderWorkerCmd::VideoPacket {
            epoch: 1,
            packet: EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x41, 9, 9][..]),
                pts_hns: base_offset - frame_dur,
                duration_hns: frame_dur,
                is_keyframe: false,
            },
        });

        // Feed first 3 video packets, THEN deliver `UpdateAudioFormat(Some(a_cfg))` to test startup coalescing!
        for (i, vp) in encoded_video.iter().enumerate() {
            recorder.send(RecorderWorkerCmd::VideoPacket {
                epoch: 1,
                packet: vp.clone(),
            });
            if i == 2 {
                recorder.send(RecorderWorkerCmd::UpdateAudioFormat {
                    epoch: 1,
                    audio_cfg: Some(a_cfg.clone()),
                });
            }
        }
        for ap in &encoded_audio {
            recorder.send(RecorderWorkerCmd::AudioPacket {
                epoch: 1,
                packet: ap.clone(),
            });
        }

        // Roll seamlessly to Epoch 2 (`VideoOnly` privacy tightening -> `expect_audio: false`):
        recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
            epoch: 2,
            game_name: "Cyberpunk 2077".to_string(),
            output_root: temp_root.clone(),
            video_cfg: v_cfg,
            initial_audio_cfg: None,
            expect_audio: false,
            announce_start: false,
            play_chime: false,
        });
        for vp in &encoded_video {
            recorder.send(RecorderWorkerCmd::VideoPacket {
                epoch: 2,
                packet: vp.clone(),
            });
        }
        recorder.send(RecorderWorkerCmd::FinalizeStop {
            play_chime: false,
            reason: None,
        });

        let mut saw_started = false;
        let mut seg1_path = None;
        let mut seg2_path = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && (seg1_path.is_none() || seg2_path.is_none()) {
            if let Ok(ev) = ui_rx.recv_timeout(Duration::from_millis(100)) {
                match ev {
                    UiEvent::RecordingStarted { game_name, .. } => {
                        assert_eq!(game_name, "Cyberpunk 2077");
                        saw_started = true;
                    }
                    UiEvent::RecordingSegmentSaved { path, bytes, .. } => {
                        assert!(bytes > 0);
                        seg1_path = Some(path);
                    }
                    UiEvent::RecordingStopped {
                        path: Some(p),
                        bytes,
                        ..
                    } => {
                        assert!(bytes > 0);
                        seg2_path = Some(p);
                    }
                    UiEvent::RecordingFailed { error } => {
                        panic!("Manual recorder unexpectedly failed: {error}");
                    }
                    _ => {}
                }
            }
        }

        // Verify reserved control headroom: flooding > MEDIA_PACKET_QUEUE_CAP media packets NEVER
        // consumes the 128 reserved control slots or blocks `FinalizeStop`:
        for extra in 0..(MEDIA_PACKET_QUEUE_CAP + 40) {
            let _ = recorder.send(RecorderWorkerCmd::AudioPacket {
                epoch: 999,
                packet: EncodedPacket {
                    data: Arc::clone(&dummy_payload),
                    pts_hns: (extra as i64) * 10_000,
                    duration_hns: 10_000,
                    is_keyframe: true,
                },
            });
        }
        assert!(
            recorder.send(RecorderWorkerCmd::FinalizeStop {
                play_chime: false,
                reason: None,
            }),
            "FinalizeStop must always succeed non-blockingly using reserved control headroom"
        );

        recorder.shutdown_and_join();
        assert!(!recorder.is_active());
        assert!(saw_started, "Expected RecordingStarted event");

        let p1 = seg1_path.expect("Epoch 1 rolled recording segment must be saved");
        let p2 = seg2_path.expect("Epoch 2 stopped recording segment must be saved");
        assert_ne!(p1, p2);
        assert!(
            p1.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("FlashClip_Rec_")
        );
        assert!(
            p2.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("FlashClip_Rec_")
        );

        let probe1 = probe_mp4_file(&p1).expect("Segment 1 MP4 must be playable");
        assert_eq!((probe1.width, probe1.height), (width, height));
        assert!(
            probe1.has_audio,
            "Segment 1 must include audio track despite post-IDR UpdateAudioFormat arrival"
        );
        assert!(probe1.duration_secs >= 0.8);

        let probe2 = probe_mp4_file(&p2).expect("Segment 2 MP4 must be playable");
        assert_eq!((probe2.width, probe2.height), (width, height));
        assert!(
            !probe2.has_audio,
            "Segment 2 after VideoOnly privacy roll must NOT contain audio"
        );
        assert!(probe2.duration_secs >= 0.8);

        // Verify ZERO orphan `.partial.mp4` files remain:
        let game_dir = p1.parent().unwrap();
        let partials: Vec<_> = fs::read_dir(game_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".partial.mp4")
            })
            .collect();
        assert!(
            partials.is_empty(),
            "Orphan partial files left: {partials:?}"
        );
    }
    assert_eq!(active_mf_guard_count(), mf_before);

    // Part C: Supervisor rejects starting manual recording while paused / locked:
    let cfg = FlashClipConfig {
        monitor_mode: MonitorMode::Specific,
        monitor_device_path: r"\\?\DISPLAY#TEST_NO_DISPLAY_REC#1".to_string(),
        audio_mode: AudioMode::VideoOnly,
        output_dir: temp_root.clone(),
        ..Default::default()
    };
    let (sup_ui_tx, sup_ui_rx) = bounded::<UiEvent>(32);
    let mut engine = CaptureEngine::start_with_ui(&cfg, sup_ui_tx, None);
    engine.send_cmd(SupervisorCmd::Pause(PauseReason::Manual));
    let pause_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < pause_deadline {
        if engine.status().phase == RuntimePhase::Paused(PauseReason::Manual) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    engine.send_cmd(SupervisorCmd::ToggleRecording);

    let mut saw_rejected = false;
    let rej_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < rej_deadline && !saw_rejected {
        if let Ok(UiEvent::RecordingRejected { reason }) =
            sup_ui_rx.recv_timeout(Duration::from_millis(50))
        {
            assert!(reason.contains("paused"));
            saw_rejected = true;
        }
    }
    assert!(
        saw_rejected,
        "ToggleRecording while paused must be rejected"
    );
    assert!(!engine.status().recording_active);
    engine.stop_and_join();

    let _ = fs::remove_dir_all(&temp_root);
}
