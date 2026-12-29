use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static MF_TEST_LOCK: Mutex<()> = Mutex::new(());
static UI_COUNTER_TEST_LOCK: Mutex<()> = Mutex::new(());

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
    AudioMode, FlashClipConfig, MAX_VIDEO_BITRATE_BPS, MonitorMode, OutputPreset, QualityPreset,
    format_capture_quality_guidance, infer_quality_preset, parse_hotkey, recommended_video_mbps,
};
use flashclip::control_window::{ControlWindow, ControlWindowEvent, HotkeyBindings};
use flashclip::display::{DisplayCandidate, compute_output_dimensions};
use flashclip::encoder::{
    AudioAacEncoder, HardwareH264Encoder, recommended_h264_output_buffer_bytes,
    select_h264_level_for_stream,
};
use flashclip::preview::{
    QualityPreviewOutcome, default_quality_preview_path, format_preview_ready_summary,
    write_video_only_preview_mp4_atomic,
};
use flashclip::recorder::{
    MEDIA_PACKET_QUEUE_CAP, ManualRecordRebaser, ManualRecorderWorker, RecorderWorkerCmd,
};
use flashclip::ring_buffer::{EncodedPacket, HNS_PER_SEC};
use flashclip::runtime::{
    AppMfGuard, ComThreadGuard, PauseReason, RuntimePhase, RuntimeStatusSnapshot, SupervisorCmd,
    UiEvent, active_mf_guard_count,
};
use flashclip::settings::{
    SettingsUiEvent, SettingsWindow, live_settings_userdata_count, merge_dirty_settings_onto_live,
};
use flashclip::transcoder::probe_mp4_file;
use flashclip::tray::{
    escape_win32_menu_text, format_tray_phase_status_text, resolve_menu_hotkey_label,
};
use flashclip::ui_theme::{live_ui_subclass_state_count, render_flashclip_tray_badge_rgba};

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

#[test]
fn test_settings_apply_with_unrelated_conflicted_hotkey_never_rebinds_or_blocks_audio_and_capture_saves()
 {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
    use windows::Win32::UI::WindowsAndMessaging::{
        CB_SETCURSEL, CBN_SELCHANGE, GetDlgCtrlID, SendMessageW, WM_COMMAND,
    };

    let temp_dir = std::env::temp_dir().join(format!("fc_hk_diff_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    let cfg_path = temp_dir.join("config.toml");

    let (app_tx, _app_rx) = bounded::<ControlWindowEvent>(16);
    let (ovl_tx, _ovl_rx) = bounded::<ControlWindowEvent>(16);
    let app_win = ControlWindow::create(app_tx).unwrap();
    let overlay_win = ControlWindow::create(ovl_tx).unwrap();

    // Simulate NVIDIA Overlay occupying `Ctrl+Alt+Shift+F2`, `Ctrl+Alt+Shift+F3`, and `Ctrl+Alt+Shift+F4`
    // (distinct from `F5..=F8` used in `test_4k_2k_1080p_presets...` so parallel tests never collide):
    let hk_f2 = parse_hotkey("Ctrl+Alt+Shift+F2").unwrap();
    let hk_f3 = parse_hotkey("Ctrl+Alt+Shift+F3").unwrap();
    let hk_f4 = parse_hotkey("Ctrl+Alt+Shift+F4").unwrap();
    unsafe {
        RegisterHotKey(
            Some(overlay_win.hwnd()),
            0x4100,
            hk_f2.modifiers,
            hk_f2.vk.0 as u32,
        )
        .unwrap();
        RegisterHotKey(
            Some(overlay_win.hwnd()),
            0x4101,
            hk_f3.modifiers,
            hk_f3.vk.0 as u32,
        )
        .unwrap();
        RegisterHotKey(
            Some(overlay_win.hwnd()),
            0x4102,
            hk_f4.modifiers,
            hk_f4.vk.0 as u32,
        )
        .unwrap();
    }

    let mut cfg = FlashClipConfig {
        quick_hotkey: "Ctrl+Alt+Shift+F1".to_string(),
        full_hotkey: "Ctrl+Alt+Shift+F2".to_string(),
        full_alias_hotkey: String::new(),
        record_hotkey: "Ctrl+Alt+Shift+F3".to_string(),
        audio_mode: AudioMode::ExcludeDiscord,
        ..Default::default()
    };

    // 1. Startup binds free `Ctrl+Alt+Shift+F1` and records conflicted `F2`/`F3` non-blockingly:
    let (mut hotkeys, init_warns) = HotkeyBindings::register_initial(app_win.hwnd(), &cfg);
    assert_eq!(hotkeys.quick_label, "Ctrl+Alt+Shift+F1");
    assert!(hotkeys.full_label.is_empty());
    assert!(hotkeys.record_label.is_empty());
    assert_eq!(
        hotkeys.unregistered_configured_keys(),
        vec![
            "Ctrl+Alt+Shift+F2".to_string(),
            "Ctrl+Alt+Shift+F3".to_string()
        ]
    );
    assert_eq!(
        init_warns,
        vec![
            "Conflict: Ctrl+Alt+Shift+F2, Ctrl+Alt+Shift+F3 in use by another app (e.g. NVIDIA Overlay)"
                .to_string()
        ]
    );
    let calls_after_startup = hotkeys.os_mutation_call_count();

    // 2. Open real Win32 `SettingsWindow`, change ONLY `System Audio` -> `Include All Audio`, and click `Apply`:
    let ui_serial = UI_COUNTER_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let ud_before = live_settings_userdata_count();
    let sub_before = live_ui_subclass_state_count();
    let (sev_tx, sev_rx) = bounded::<SettingsUiEvent>(16);
    let sw = SettingsWindow::open(
        &cfg,
        &[],
        &[],
        0,
        sev_tx,
        app_win.wake_handle(),
        false, // hidden window in headless/automated test
    )
    .unwrap();
    if let Some(w) = hotkeys.conflict_summary_warning() {
        sw.set_validation_warning(&w);
    }

    let cmb_audio = sw.audio_mode_combo_hwnd().unwrap();
    unsafe {
        // Index 1 == "Include All Audio (Party / Friends)"
        let _ = SendMessageW(cmb_audio, CB_SETCURSEL, Some(WPARAM(1)), Some(LPARAM(0)));
        let cid = (GetDlgCtrlID(cmb_audio) & 0xFFFF) as usize;
        let wp = WPARAM(((CBN_SELCHANGE as usize) << 16) | cid);
        let _ = SendMessageW(
            sw.hwnd(),
            WM_COMMAND,
            Some(wp),
            Some(LPARAM(cmb_audio.0 as isize)),
        );
    }

    sw.trigger_apply_for_test(false);
    let ev = sev_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Expected ApplyRequested event");
    match ev {
        SettingsUiEvent::ApplyRequested {
            draft,
            dirty,
            close_on_success,
        } => {
            assert!(!close_on_success);
            assert!(dirty.audio_mode);
            assert!(!dirty.quick_hotkey && !dirty.full_hotkey && !dirty.record_hotkey);

            let mut merged = merge_dirty_settings_onto_live(&cfg, &draft, &dirty);
            merged.validate_and_normalize().unwrap();
            assert_eq!(merged.audio_mode, AudioMode::IncludeAll);

            // CRITICAL ASSERTIONS:
            // (a) `apply_config_diff` succeeds WITHOUT failing or rolling back on unchanged conflicted `F10`/`F9`!
            // (b) ZERO Win32 `RegisterHotKey`/`UnregisterHotKey` calls executed (`os_mutation_call_count` unchanged)!
            let diff_out = hotkeys
                .apply_config_diff(&cfg, &merged)
                .expect("Unchanged conflicted hotkeys must NEVER block saving audio settings");
            assert_eq!(
                hotkeys.os_mutation_call_count(),
                calls_after_startup,
                "Saving unrelated settings must execute ZERO Win32 hotkey unregister/re-register calls"
            );
            let warn_txt = diff_out
                .conflict_warning
                .expect("Expected non-blocking conflict warning");

            cfg = merged;
            cfg.save_to_atomic_with_fallback(&cfg_path, None).unwrap();
            let status_note = format!("Settings saved · {warn_txt}");
            sw.notify_apply_outcome_with_warning(Some(&cfg), &status_note, true, false);

            // Verify footer displays the full unclipped message:
            assert_eq!(sw.validation_text_for_test().unwrap(), status_note);
        }
        other => panic!("Unexpected SettingsUiEvent: {other:?}"),
    }

    // Confirm persisted `config.toml` has `audio_mode = "include_all"`:
    let (reloaded_disk, _) = FlashClipConfig::load_or_create_at(&cfg_path).unwrap();
    assert_eq!(reloaded_disk.audio_mode, AudioMode::IncludeAll);

    // Confirm `Ctrl+Alt+Shift+F1` stayed continuously registered on `app_win` (overlay_win cannot steal it):
    let hk_f1 = parse_hotkey("Ctrl+Alt+Shift+F1").unwrap();
    assert!(
        unsafe {
            RegisterHotKey(
                Some(overlay_win.hwnd()),
                0x4109,
                hk_f1.modifiers,
                hk_f1.vk.0 as u32,
            )
        }
        .is_err(),
        "Working quick_hotkey must remain continuously bound without teardown gap"
    );

    // 3. Changing capture preset/FPS/bitrate (`4K @ 120 FPS @ 80 Mbps`) ALSO executes ZERO hotkey OS calls:
    let mut cap_cfg = cfg.clone();
    cap_cfg.output_preset = OutputPreset::Uhd2160p;
    cap_cfg.fps = 120;
    cap_cfg.video_bitrate_bps = 80_000_000;
    assert!(hotkeys.apply_config_diff(&cfg, &cap_cfg).is_ok());
    assert_eq!(hotkeys.os_mutation_call_count(), calls_after_startup);
    cfg = cap_cfg;

    // 4. Explicitly editing `quick_hotkey` (`Ctrl+Alt+Shift+F1` -> occupied `Ctrl+Alt+Shift+F4`) MUST reject & roll back `F1`:
    let mut bad_edit_cfg = cfg.clone();
    bad_edit_cfg.quick_hotkey = "Ctrl+Alt+Shift+F4".to_string();
    let err = hotkeys
        .apply_config_diff(&cfg, &bad_edit_cfg)
        .expect_err("Explicitly editing a hotkey to an occupied key must fail");
    assert_eq!(
        format!("{err}"),
        "Conflict: Ctrl+Alt+Shift+F4 is in use by another app (e.g. NVIDIA Overlay)"
    );
    assert_eq!(hotkeys.quick_label, "Ctrl+Alt+Shift+F1");
    assert!(
        unsafe {
            RegisterHotKey(
                Some(overlay_win.hwnd()),
                0x4109,
                hk_f1.modifiers,
                hk_f1.vk.0 as u32,
            )
        }
        .is_err(),
        "Atomic diff rollback must restore working Ctrl+Alt+Shift+F1"
    );

    // 5. Explicitly clearing conflicted hotkeys (`""`) disables them cleanly with zero warnings & zero touch to `F5`:
    let calls_before_clear = hotkeys.os_mutation_call_count();
    let mut cleared_cfg = cfg.clone();
    cleared_cfg.full_hotkey.clear();
    cleared_cfg.record_hotkey.clear();
    let clear_out = hotkeys
        .apply_config_diff(&cfg, &cleared_cfg)
        .expect("Clearing conflicted hotkeys to blank must succeed");
    assert_eq!(clear_out.conflict_warning, None);
    assert_eq!(
        hotkeys.os_mutation_call_count(),
        calls_before_clear,
        "Clearing an already-unregistered hotkey needs zero Win32 calls and leaves F5 untouched"
    );
    cfg = cleared_cfg;

    // 6. Clicking `Save` (`close_on_success = true`) closes `SettingsWindow` cleanly with zero leaks:
    sw.notify_apply_outcome_with_warning(Some(&cfg), "Settings applied and saved.", false, true);
    assert!(!sw.is_alive());
    drop(sw);
    assert_eq!(live_settings_userdata_count(), ud_before);
    assert_eq!(live_ui_subclass_state_count(), sub_before);
    drop(ui_serial);

    unsafe {
        let _ = UnregisterHotKey(Some(overlay_win.hwnd()), 0x4100);
        let _ = UnregisterHotKey(Some(overlay_win.hwnd()), 0x4101);
        let _ = UnregisterHotKey(Some(overlay_win.hwnd()), 0x4102);
    }
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_smart_quality_presets_live_ui_sync_and_3s_video_preview_atomic_path() {
    use windows::Win32::Foundation::{LPARAM, RECT, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{
        CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, GetDlgCtrlID, GetWindowTextLengthW,
        GetWindowTextW, SendMessageW, SetWindowTextW, WM_COMMAND,
    };
    use windows_core::HSTRING;

    // 1. Exact bitrate recommendation table across 1080p / 2K / 4K x 30 / 60 / 120 FPS x all 4 auto presets:
    let expected_table: &[((u32, u32), u32, [u32; 4])] = &[
        // 1080p:
        ((1920, 1080), 30, [6, 10, 16, 24]),
        ((1920, 1080), 60, [10, 16, 24, 35]),
        ((1920, 1080), 120, [16, 24, 38, 55]),
        // 2K (1440p):
        ((2560, 1440), 30, [10, 16, 24, 36]),
        ((2560, 1440), 60, [16, 28, 42, 60]),
        ((2560, 1440), 120, [26, 44, 65, 90]),
        // 4K (2160p):
        ((3840, 2160), 30, [20, 32, 48, 70]),
        ((3840, 2160), 60, [35, 55, 75, 100]),
        ((3840, 2160), 120, [50, 75, 95, 100]),
    ];

    for &((w, h), fps, [c, b, hi, u]) in expected_table {
        assert_eq!(recommended_video_mbps(w, h, fps, QualityPreset::Compact), c);
        assert_eq!(
            recommended_video_mbps(w, h, fps, QualityPreset::Balanced),
            b
        );
        assert_eq!(recommended_video_mbps(w, h, fps, QualityPreset::High), hi);
        assert_eq!(recommended_video_mbps(w, h, fps, QualityPreset::Ultra), u);

        // Inference round-trips every distinct preset cleanly:
        assert_eq!(
            infer_quality_preset(w, h, fps, c * 1_000_000),
            QualityPreset::Compact
        );
        assert_eq!(
            infer_quality_preset(w, h, fps, b * 1_000_000),
            QualityPreset::Balanced
        );
        assert_eq!(
            infer_quality_preset(w, h, fps, hi * 1_000_000),
            QualityPreset::High
        );
        assert_eq!(
            infer_quality_preset(w, h, fps, u * 1_000_000),
            QualityPreset::Ultra
        );
    }

    // 2. Smooth pixel-rate scaling for non-standard native resolutions (ultrawide 3440x1440, 720p, 8K clamp):
    let uw_high = recommended_video_mbps(3440, 1440, 60, QualityPreset::High);
    assert!(
        (43..75).contains(&uw_high),
        "Ultrawide 3440x1440 @ 60fps High ({uw_high} Mbps) must scale smoothly between 2K (42) and 4K (75)"
    );
    let hd_compact = recommended_video_mbps(1280, 720, 30, QualityPreset::Compact);
    assert!(
        (4..=6).contains(&hd_compact),
        "720p30 Compact ({hd_compact} Mbps) must clamp within 4..=6 Mbps"
    );
    assert_eq!(
        recommended_video_mbps(7680, 4320, 120, QualityPreset::Ultra),
        100,
        "Extreme resolutions must clamp cleanly at 100 Mbps"
    );

    // 3. Legacy `config.toml` without a preset field preserves exact `video_bitrate_bps` and infers preset / Custom:
    let (legacy_custom, _) = FlashClipConfig::parse_and_migrate_str(
        "schema_version = 2\nvideo_bitrate_bps = 14000000\nfps = 60\n",
    )
    .unwrap();
    assert_eq!(legacy_custom.video_bitrate_bps, 14_000_000);
    assert_eq!(
        infer_quality_preset(2560, 1440, 60, legacy_custom.video_bitrate_bps),
        QualityPreset::Custom
    );
    let (legacy_high, _) = FlashClipConfig::parse_and_migrate_str(
        "schema_version = 2\nvideo_bitrate_bps = 42000000\nfps = 60\n",
    )
    .unwrap();
    assert_eq!(
        infer_quality_preset(2560, 1440, 60, legacy_high.video_bitrate_bps),
        QualityPreset::High
    );
    assert_eq!(
        format_capture_quality_guidance(2560, 1440, 60, 42_000_000, QualityPreset::High),
        "2560×1440 @ 60 FPS · High (42 Mbps · ~315 MB/min · Great for fast gameplay)"
    );

    // 4. Interactive Win32 `SettingsWindow` sync + `Test (3s)` preview state machine:
    let ui_serial = UI_COUNTER_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (cw_tx, _cw_rx) = bounded::<ControlWindowEvent>(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let (sev_tx, sev_rx) = bounded::<SettingsUiEvent>(16);

    let mock_qhd_primary = DisplayCandidate {
        hmonitor_raw: 0x1001,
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
    };

    let ud_before = live_settings_userdata_count();
    let sub_before = live_ui_subclass_state_count();
    let sw = SettingsWindow::open(
        &legacy_custom,
        std::slice::from_ref(&mock_qhd_primary),
        &[],
        0,
        sev_tx,
        cw.wake_handle(),
        false,
    )
    .unwrap();

    let cmb_qual = sw.quality_combo_hwnd().unwrap();
    let cmb_preset = sw.preset_combo_hwnd().unwrap();
    let cmb_fps = sw.fps_combo_hwnd().unwrap();
    let edt_vbps = sw.video_bitrate_edit_hwnd().unwrap();
    let btn_preview = sw.test_preview_button_hwnd().unwrap();

    let read_hwnd_str = |h| -> String {
        unsafe {
            let len = GetWindowTextLengthW(h);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 2];
            let n = GetWindowTextW(h, &mut buf);
            String::from_utf16_lossy(&buf[..n.max(0) as usize])
        }
    };
    let select_combo = |combo_hwnd, idx: usize| unsafe {
        let _ = SendMessageW(combo_hwnd, CB_SETCURSEL, Some(WPARAM(idx)), Some(LPARAM(0)));
        let cid = (GetDlgCtrlID(combo_hwnd) & 0xFFFF) as usize;
        let wp = WPARAM(((CBN_SELCHANGE as usize) << 16) | cid);
        let _ = SendMessageW(
            sw.hwnd(),
            WM_COMMAND,
            Some(wp),
            Some(LPARAM(combo_hwnd.0 as isize)),
        );
    };

    // Legacy 14 Mbps on 2560x1440 @ 60fps opens as `Custom` (index 4) keeping `"14"` untouched:
    assert_eq!(
        unsafe { SendMessageW(cmb_qual, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 },
        QualityPreset::Custom.dropdown_index() as isize
    );
    assert_eq!(read_hwnd_str(edt_vbps), "14");

    // Selecting `High` (index 2) auto-fills `42` Mbps and updates the live guidance line:
    select_combo(cmb_qual, QualityPreset::High.dropdown_index());
    assert_eq!(read_hwnd_str(edt_vbps), "42");
    assert_eq!(
        sw.quality_hint_text_for_test().unwrap(),
        "2560×1440 @ 60 FPS · High (42 Mbps · ~315 MB/min · Great for fast gameplay)"
    );

    // Changing Output Size -> `4K` (index 1) while `High` is active auto-recalculates `75` Mbps:
    select_combo(cmb_preset, 1);
    assert_eq!(read_hwnd_str(edt_vbps), "75");

    // Changing FPS -> `120 FPS` (index 2) while `High` @ `4K` is active auto-recalculates `95` Mbps:
    select_combo(cmb_fps, 2);
    assert_eq!(read_hwnd_str(edt_vbps), "95");

    // Manually typing `"33"` into `Video Mbps` switches `Quality` dropdown to `Custom` (index 4):
    unsafe {
        let h33 = HSTRING::from("33");
        let _ = SetWindowTextW(edt_vbps, &h33);
    }
    assert_eq!(
        unsafe { SendMessageW(cmb_qual, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 },
        QualityPreset::Custom.dropdown_index() as isize
    );

    // Manually typing `"95"` back at `4K @ 120 FPS` switches `Quality` back to `High` (index 2):
    unsafe {
        let h95 = HSTRING::from("95");
        let _ = SetWindowTextW(edt_vbps, &h95);
    }
    assert_eq!(
        unsafe { SendMessageW(cmb_qual, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 },
        QualityPreset::High.dropdown_index() as isize
    );

    // 5. `Test (3s)` preview validation & non-blocking state reset:
    // Invalid bitrate (`999`) rejects immediately without disabling `Test (3s)`:
    unsafe {
        let h_bad = HSTRING::from("999");
        let _ = SetWindowTextW(edt_vbps, &h_bad);
    }
    sw.trigger_test_preview_for_test();
    assert!(unsafe { IsWindowEnabled(btn_preview).as_bool() });
    assert!(
        sw.validation_text_for_test()
            .unwrap()
            .starts_with("Cannot run preview:")
    );
    assert!(sev_rx.try_recv().is_err());

    // Valid bitrate (`42`) disables `Test (3s)`, sets live status, emits `PreviewRequested`, and resets cleanly on finish:
    unsafe {
        let h_ok = HSTRING::from("42");
        let _ = SetWindowTextW(edt_vbps, &h_ok);
    }
    sw.trigger_test_preview_for_test();
    assert!(
        !unsafe { IsWindowEnabled(btn_preview).as_bool() },
        "Test (3s) button must be disabled while 3s preview is running"
    );
    assert!(
        sw.validation_text_for_test()
            .unwrap()
            .contains("Recording 3s quality preview")
    );
    match sev_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Expected PreviewRequested event")
    {
        SettingsUiEvent::PreviewRequested(req) => {
            assert_eq!(req.output_preset, OutputPreset::Uhd2160p);
            assert_eq!(req.fps, 120);
            assert_eq!(req.video_bitrate_bps, 42_000_000);
            assert_eq!(req.duration, Duration::from_secs(3));
            assert_eq!(req.output_path, default_quality_preview_path());
        }
        other => panic!("Unexpected SettingsUiEvent: {other:?}"),
    }

    let sample_outcome = QualityPreviewOutcome {
        path: default_quality_preview_path(),
        output_width: 2560,
        output_height: 1440,
        effective_fps: 60,
        duration_secs: 3.0,
        bytes: 15_700_000,
        avg_mbps: 41.8,
        frames_encoded: 180,
    };
    let summary = format_preview_ready_summary(&sample_outcome, true);
    assert_eq!(
        summary,
        "Preview ready: 2560×1440 @ 60 FPS · 41.8 Mbps avg · 15.7 MB (opened in player)"
    );
    sw.notify_preview_finished(Ok(&summary));
    assert!(
        unsafe { IsWindowEnabled(btn_preview).as_bool() },
        "Test (3s) button must re-enable after preview completion"
    );
    assert_eq!(sw.validation_text_for_test().unwrap(), summary);

    // Error completion path ALSO re-enables `Test (3s)` cleanly:
    sw.trigger_test_preview_for_test();
    let _ = sev_rx.try_recv();
    sw.notify_preview_finished(Err(
        "Unsupported on GPU: 3840×2160 @ 120 FPS rejected by hardware H.264 encoder",
    ));
    assert!(unsafe { IsWindowEnabled(btn_preview).as_bool() });

    drop(sw);
    assert_eq!(live_settings_userdata_count(), ud_before);
    assert_eq!(live_ui_subclass_state_count(), sub_before);
    drop(ui_serial);

    // 6. Atomic video-only temp MP4 preview writer (`write_video_only_preview_mp4_atomic`) —
    //    verifies reusable temp file overwrite, zero audio track, playable MP4, and zero leftover `.partial.mp4`:
    {
        let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mf_before = active_mf_guard_count();
        let preview_dir =
            std::env::temp_dir().join(format!("fc_preview_atomic_{}", std::process::id()));
        let _ = fs::remove_dir_all(&preview_dir);
        fs::create_dir_all(&preview_dir).unwrap();
        let preview_target = preview_dir.join("quality_preview.mp4");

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
                4_000_000,
            )
            .unwrap();

            let mut encoded_video = Vec::new();
            let nv12_size = (width as usize * height as usize * 3) / 2;
            for idx in 0..45i64 {
                let mut nv12 = vec![0x80u8; nv12_size];
                for (y, px) in nv12
                    .iter_mut()
                    .take(width as usize * height as usize)
                    .enumerate()
                {
                    *px = (24 + ((idx as usize * 7 + y) % 190)) as u8;
                }
                let pkts = v_enc
                    .encode_frame(
                        CapturedNv12Frame::CpuBuffer(nv12),
                        10 * HNS_PER_SEC + idx * frame_dur,
                    )
                    .unwrap();
                encoded_video.extend(pkts);
            }
            encoded_video.extend(v_enc.drain().unwrap());
            let v_cfg = v_enc.video_codec_config();
            v_enc.flush_and_shutdown();

            // Write twice to the SAME `quality_preview.mp4` path to verify atomic in-place reuse:
            let (out_path_1, bytes_1, dur_1) =
                write_video_only_preview_mp4_atomic(&encoded_video, &v_cfg, &preview_target)
                    .unwrap();
            assert_eq!(out_path_1, preview_target);
            assert!(bytes_1 > 0 && dur_1 >= 0.8);

            let (out_path_2, bytes_2, _dur_2) =
                write_video_only_preview_mp4_atomic(&encoded_video, &v_cfg, &preview_target)
                    .unwrap();
            assert_eq!(out_path_2, preview_target);
            assert_eq!(bytes_2, bytes_1);

            let probed = probe_mp4_file(&preview_target).expect("Preview MP4 must be playable");
            assert_eq!((probed.width, probed.height), (width, height));
            assert!(
                !probed.has_audio,
                "Video-only quality preview MP4 must contain zero audio tracks"
            );

            let entries: Vec<_> = fs::read_dir(&preview_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .collect();
            assert_eq!(
                entries.len(),
                1,
                "Reusable preview directory must contain ONLY quality_preview.mp4 (found {entries:?})"
            );
        }
        assert_eq!(active_mf_guard_count(), mf_before);
        let _ = fs::remove_dir_all(&preview_dir);
    }
}
