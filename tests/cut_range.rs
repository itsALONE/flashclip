use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crossbeam_channel::bounded;
use flashclip::capture::CapturedNv12Frame;
use flashclip::control_window::ControlWindow;
use flashclip::encoder::{AudioAacEncoder, HardwareH264Encoder};
use flashclip::muxer::mux_snapshot_streaming_to_mp4;
use flashclip::ring_buffer::{EncodedPacket, HNS_PER_SEC, ReplayRingBuffer};
use flashclip::runtime::{AppMfGuard, ComThreadGuard, SaveKind, active_mf_guard_count};
use flashclip::save::{TrimExportJob, execute_trim_job};
use flashclip::transcoder::{
    DISCORD_MAX_BYTES, is_valid_discord_file_size, probe_mp4_file, transcode_for_discord_range,
};
use flashclip::trim::{
    MIN_TRIM_DURATION_HNS, SLIDER_MAX_PERMILLE, TrimClipInfo, TrimRangeStatus, TrimWindow,
    apply_tail_preset, discover_recent_local_clips, evaluate_trim_selection, format_hns_timecode,
    hns_to_slider_permille, parse_timecode_to_hns, probe_trim_source, slider_permille_to_hns_range,
};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11Multithread,
};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFSourceReader, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READERF_ENDOFSTREAM, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Audio,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows_core::{HSTRING, Interface};

#[test]
fn test_timecode_parsing_slider_clamping_and_trim_budget_evaluation() {
    assert_eq!(parse_timecode_to_hns("0").unwrap(), 0);
    assert_eq!(parse_timecode_to_hns("20").unwrap(), 20 * HNS_PER_SEC);
    assert_eq!(parse_timecode_to_hns("12.5").unwrap(), 125_000_000);
    assert_eq!(parse_timecode_to_hns("2:15.5").unwrap(), 1_355_000_000);
    assert_eq!(
        parse_timecode_to_hns("01:02:03.0").unwrap(),
        3723 * HNS_PER_SEC
    );

    assert!(parse_timecode_to_hns("").is_err());
    assert!(parse_timecode_to_hns("-5").is_err());
    assert!(parse_timecode_to_hns("1:75").is_err());

    assert_eq!(format_hns_timecode(20 * HNS_PER_SEC), "0:20.0");
    assert_eq!(format_hns_timecode(300 * HNS_PER_SEC), "5:00.0");

    // Tail presets on a 5-minute (300s) master and a short 12s clip:
    assert_eq!(
        apply_tail_preset(300 * HNS_PER_SEC, 20),
        (280 * HNS_PER_SEC, 300 * HNS_PER_SEC)
    );
    assert_eq!(
        apply_tail_preset(12 * HNS_PER_SEC, 20),
        (0, 12 * HNS_PER_SEC)
    );

    // Slider permille clamping enforces >= MIN_TRIM_DURATION_HNS (0.5s):
    let dur_100s = 100 * HNS_PER_SEC;
    let (s1, e1) = slider_permille_to_hns_range(dur_100s, 500, 500, true);
    assert_eq!(e1 - s1, MIN_TRIM_DURATION_HNS);
    assert_eq!(e1, 50 * HNS_PER_SEC);

    let (s2, e2) = slider_permille_to_hns_range(dur_100s, 500, 500, false);
    assert_eq!(e2 - s2, MIN_TRIM_DURATION_HNS);
    assert_eq!(s2, 50 * HNS_PER_SEC);
    assert_eq!(
        hns_to_slider_permille(dur_100s, 25 * HNS_PER_SEC),
        SLIDER_MAX_PERMILLE / 4
    );

    // Evaluate trim budget on a 5-minute 1440p60 master clip:
    let clip_5m = TrimClipInfo {
        path: "master_5m.mp4".into(),
        file_bytes: 531_000_000,
        duration_hns: 300 * HNS_PER_SEC,
        duration_secs: 300.0,
        width: 2560,
        height: 1440,
        fps_num: 60,
        fps_den: 1,
        has_audio: true,
    };

    // 1. Valid 20s middle cut -> Ready 1080p60 < 9.5 MB:
    match evaluate_trim_selection(&clip_5m, 120 * HNS_PER_SEC, 140 * HNS_PER_SEC) {
        TrimRangeStatus::Valid {
            cut_hns,
            plan,
            estimated_bytes,
            ..
        } => {
            assert_eq!(cut_hns, 20 * HNS_PER_SEC);
            assert_eq!((plan.width, plan.height, plan.fps), (1920, 1080, 60));
            assert!(estimated_bytes > 0 && estimated_bytes < DISCORD_MAX_BYTES);
        }
        other => panic!("Expected Valid 20s trim status, got {other:?}"),
    }

    // 2. Too-long 90s cut -> NeedsShorterCut(max_seconds: 60) without silently shortening:
    match evaluate_trim_selection(&clip_5m, 100 * HNS_PER_SEC, 190 * HNS_PER_SEC) {
        TrimRangeStatus::NeedsShorterCut {
            in_hns,
            out_hns,
            max_seconds,
            suggested_in_hns,
            suggested_out_hns,
            ..
        } => {
            assert_eq!(in_hns, 100 * HNS_PER_SEC);
            assert_eq!(out_hns, 190 * HNS_PER_SEC);
            assert_eq!(max_seconds, 60);
            assert_eq!(suggested_out_hns, 190 * HNS_PER_SEC);
            assert_eq!(suggested_in_hns, 130 * HNS_PER_SEC);
        }
        other => panic!("Expected NeedsShorterCut for 90s selection, got {other:?}"),
    }

    // 3. Invalid inverted / sub-0.5s / out-of-bounds ranges:
    assert!(matches!(
        evaluate_trim_selection(&clip_5m, 50 * HNS_PER_SEC, 40 * HNS_PER_SEC),
        TrimRangeStatus::InvalidRange { .. }
    ));
    assert!(matches!(
        evaluate_trim_selection(&clip_5m, 50 * HNS_PER_SEC, 50 * HNS_PER_SEC + 2_000_000),
        TrimRangeStatus::InvalidRange { .. }
    ));
    assert!(matches!(
        evaluate_trim_selection(&clip_5m, 290 * HNS_PER_SEC, 305 * HNS_PER_SEC),
        TrimRangeStatus::InvalidRange { .. }
    ));
}

/// Generates a synthetic NV12 frame (`width x height`) with luma proportional to `luma_val`.
fn make_nv12_buffer(width: u32, height: u32, luma_val: u8) -> Vec<u8> {
    let y_bytes = (width as usize) * (height as usize);
    let uv_bytes = y_bytes / 2;
    let mut buf = vec![128u8; y_bytes + uv_bytes];
    buf[..y_bytes].fill(luma_val);
    buf
}

/// Decodes all 16-bit stereo 48 kHz PCM samples from an MP4 file for preroll & A/V verification.
fn decode_all_mp4_pcm_i16(path: &std::path::Path) -> Vec<i16> {
    unsafe {
        let url = HSTRING::from(path.as_os_str());
        let reader: IMFSourceReader = MFCreateSourceReaderFromURL(&url, None).unwrap();
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)
            .unwrap();

        let pcm_mt: IMFMediaType = MFCreateMediaType().unwrap();
        pcm_mt
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .unwrap();
        pcm_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).unwrap();
        pcm_mt
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)
            .unwrap();
        pcm_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
        pcm_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
        reader
            .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &pcm_mt)
            .unwrap();

        let mut samples_out = Vec::new();
        loop {
            let mut flags = 0u32;
            let mut sample_opt: Option<IMFSample> = None;
            reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample_opt),
                )
                .unwrap();

            if let Some(sample) = sample_opt {
                let buf: IMFMediaBuffer = sample.ConvertToContiguousBuffer().unwrap();
                let mut ptr_data: *mut u8 = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut ptr_data, None, Some(&mut len)).unwrap();
                if !ptr_data.is_null() && len >= 2 {
                    let count = (len as usize) / 2;
                    for i in 0..count {
                        let b0 = *ptr_data.add(i * 2);
                        let b1 = *ptr_data.add(i * 2 + 1);
                        samples_out.push(i16::from_le_bytes([b0, b1]));
                    }
                }
                buf.Unlock().unwrap();
            }
            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
        }
        samples_out
    }
}

static CUT_RANGE_MF_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn test_cut_5min_master_middle_and_tail_non_idr_zero_preroll_cancel_and_handle_release() {
    let _serial = CUT_RANGE_MF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mf_before = active_mf_guard_count();
    {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();

        let temp_root = std::env::temp_dir()
            .join("FlashClip_Phase2_CutRangeTest")
            .join(format!("run_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_root);
        let game_dir = temp_root.join("TestArena");
        fs::create_dir_all(&game_dir).unwrap();

        // ------------------------------------------------------------------------
        // Part A: Encode an 8-second real H.264 + AAC clip with distinct audio zones
        // to prove non-IDR start trimming `[3.35s, 5.85s)` has ZERO audible preroll!
        // Zone 1 `[0.00s, 3.35s)`: loud 1,100 Hz tone (amp = 24,000)
        // Zone 2 `[3.35s, 3.80s)`: pure silence (amp = 0) right after non-IDR cut point!
        // Zone 3 `[3.80s, 5.85s)`: clean 440 Hz tone (amp = 16,000)
        // Zone 4 `[5.85s, 8.00s)`: loud 1,700 Hz post-roll tone (amp = 24,000)
        // ------------------------------------------------------------------------
        let width = 640u32;
        let height = 360u32;
        let fps = 30u32;
        let frame_dur_hns = HNS_PER_SEC / (fps as i64);

        let mut v_enc = HardwareH264Encoder::new_for_adapter(
            None,
            LUID::default(),
            true,
            width,
            height,
            fps,
            2_500_000,
        )
        .unwrap();
        let mut a_enc = AudioAacEncoder::new(160_000).unwrap();

        let mut rb_8s = ReplayRingBuffer::new(30, 64 * 1024 * 1024);
        rb_8s.start_new_epoch(
            1,
            Some(v_enc.video_codec_config()),
            Some(a_enc.audio_codec_config()),
            "TestArena",
        );

        let total_frames_8s = (fps * 8) as usize;
        for f in 0..total_frames_8s {
            if f % (fps as usize) == 0 {
                v_enc.request_keyframe();
            }
            // Wait up to 50 ms for async MFT input credit if an async hardware/system MFT was picked:
            for _ in 0..25 {
                if let Ok(ready) = v_enc.poll_ready_packets() {
                    if !v_enc.sequence_header().is_empty() {
                        let _ = rb_8s.try_bind_sequence_header(v_enc.sequence_header().to_vec());
                    }
                    for p in ready {
                        rb_8s.push_video_packet_epoch(1, p);
                    }
                }
                if v_enc.has_input_credit() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let pts_hns = ((f as i128 * HNS_PER_SEC as i128) / (fps as i128)) as i64;
            let luma = if (101..176).contains(&f) { 210 } else { 55 };
            let nv12 = make_nv12_buffer(width, height, luma);
            let pkts = v_enc
                .encode_frame(CapturedNv12Frame::CpuBuffer(nv12), pts_hns)
                .unwrap();
            if !v_enc.sequence_header().is_empty() {
                let _ = rb_8s.try_bind_sequence_header(v_enc.sequence_header().to_vec());
            }
            for p in pkts {
                rb_8s.push_video_packet_epoch(1, p);
            }
        }
        if let Ok(drained) = v_enc.drain() {
            if !v_enc.sequence_header().is_empty() {
                let _ = rb_8s.try_bind_sequence_header(v_enc.sequence_header().to_vec());
            }
            for p in drained {
                rb_8s.push_video_packet_epoch(1, p);
            }
        }

        // Feed 8.0s of 48 kHz stereo audio in 20 ms (960-frame) chunks:
        for chunk_idx in 0..400usize {
            let start_frame = chunk_idx * 960;
            let start_pts_hns = ((start_frame as i128 * HNS_PER_SEC as i128) / 48_000) as i64;
            let end_pts_hns = (((start_frame + 960) as i128 * HNS_PER_SEC as i128) / 48_000) as i64;
            let mut pcm = Vec::with_capacity(960 * 2);
            for s in 0..960usize {
                let global_f = start_frame + s;
                let t_sec = (global_f as f64) / 48_000.0;
                let val: i16 = if t_sec < 3.34 {
                    ((t_sec * 2.0 * std::f64::consts::PI * 1100.0).sin() * 24_000.0) as i16
                } else if t_sec < 3.80 {
                    0
                } else if t_sec < 5.85 {
                    ((t_sec * 2.0 * std::f64::consts::PI * 440.0).sin() * 16_000.0) as i16
                } else {
                    ((t_sec * 2.0 * std::f64::consts::PI * 1700.0).sin() * 24_000.0) as i16
                };
                pcm.push(val);
                pcm.push(val);
            }
            for apkt in a_enc
                .encode_grid_pcm(&pcm, start_pts_hns, end_pts_hns - start_pts_hns)
                .unwrap()
            {
                rb_8s.push_audio_packet_epoch(1, apkt);
            }
        }
        v_enc.flush_and_shutdown();

        let snap_8s = rb_8s.snapshot().expect("8s snapshot");
        let master_8s_path = game_dir.join("master_8s_zones.mp4");
        mux_snapshot_streaming_to_mp4(snap_8s.clone(), &master_8s_path, None).unwrap();

        // Trim non-IDR range `[3.35s, 5.85s)` (2.50s cut starting mid-GOP at 3.35s!):
        let non_idr_out = execute_trim_job(
            TrimExportJob {
                source_path: master_8s_path.clone(),
                trim_start_hns: 33_500_000,
                trim_end_hns: 58_500_000,
                output_root: temp_root.clone(),
                privacy_revision: 1,
                clipboard_seq: 0,
                play_chime_on_success: false,
            },
            None,
        )
        .expect("Non-IDR trim failed");
        assert_eq!(non_idr_out.kind, SaveKind::TrimDiscord);

        let trimmed_8s_path = non_idr_out.share_path.expect("trimmed share_path");
        let trimmed_8s_probe = probe_mp4_file(&trimmed_8s_path).unwrap();
        assert!(is_valid_discord_file_size(trimmed_8s_probe.file_bytes));
        assert!(
            (trimmed_8s_probe.duration_secs - 2.50).abs() <= 0.12,
            "Expected ~2.50s cut within ~1-2 frames, got {:.3}s",
            trimmed_8s_probe.duration_secs
        );

        // Verify ZERO audible preroll from `[0.0s, 3.34s)` leaked into `[0.05s, 0.35s]` of the trimmed file,
        // while the intended `440 Hz` signal in `[0.60s, 2.00s]` IS present!
        let decoded_pcm = decode_all_mp4_pcm_i16(&trimmed_8s_path);
        let total_stereo_frames = decoded_pcm.len() / 2;
        assert!(
            total_stereo_frames >= 48_000 * 2,
            "Expected >= 2s of decoded stereo frames, got {total_stereo_frames}"
        );
        let mut quiet_lead_peak: i32 = 0;
        for f in (48_000 / 20)..(48_000 * 30 / 100) {
            // [0.05s .. 0.30s] into the cut corresponds to [3.40s .. 3.65s] silence zone!
            let s = (decoded_pcm[f * 2] as i32).abs();
            quiet_lead_peak = quiet_lead_peak.max(s);
        }
        assert!(
            quiet_lead_peak < 1_500,
            "Audible preroll leaked into trimmed clip start! Peak in silence lead was {quiet_lead_peak} (expected < 1500 vs 24000 preroll)"
        );

        let mut active_body_peak: i32 = 0;
        for f in (48_000 * 70 / 100)..(48_000 * 180 / 100) {
            let s = (decoded_pcm[f * 2] as i32).abs();
            active_body_peak = active_body_peak.max(s);
        }
        assert!(
            active_body_peak > 10_000,
            "Expected strong 440 Hz signal in trimmed body, peak was {active_body_peak}"
        );

        // ------------------------------------------------------------------------
        // Part B: Build a full 5-minute (300.0s) H.264 + AAC Master MP4 and cut
        // 20.0s from the middle (`[142.35s, 162.35s)`, non-IDR!) and 20.0s from the end (`[280.0s, 300.0s)`).
        // ------------------------------------------------------------------------
        let base_v_pkts = snap_8s.collect_normalized_video_packets();
        let base_a_pkts = snap_8s.collect_normalized_audio_packets();

        // Extract a clean 1-second closed GOP `[0, 1.0s)` (30 frames starting with IDR) and 1s of AAC packets:
        let one_sec_v: Vec<EncodedPacket> = base_v_pkts
            .iter()
            .filter(|p| p.pts_hns >= 0 && p.pts_hns < HNS_PER_SEC)
            .cloned()
            .collect();
        assert!(one_sec_v.first().unwrap().is_keyframe);
        let one_sec_a: Vec<EncodedPacket> = base_a_pkts
            .iter()
            .filter(|p| p.pts_hns >= 0 && p.end_pts_hns() <= HNS_PER_SEC)
            .cloned()
            .collect();

        let mut rb_300s = ReplayRingBuffer::new(310, 256 * 1024 * 1024);
        rb_300s.start_new_epoch(
            2,
            Some(snap_8s.video_config.clone()),
            snap_8s.audio_config.clone(),
            "FiveMinMaster",
        );

        for sec in 0..300i64 {
            let offset_hns = sec * HNS_PER_SEC;
            for vp in &one_sec_v {
                rb_300s.push_video_packet_epoch(
                    2,
                    EncodedPacket {
                        data: Arc::clone(&vp.data),
                        pts_hns: vp.pts_hns + offset_hns,
                        duration_hns: frame_dur_hns,
                        is_keyframe: vp.is_keyframe,
                    },
                );
            }
            for ap in &one_sec_a {
                rb_300s.push_audio_packet_epoch(
                    2,
                    EncodedPacket {
                        data: Arc::clone(&ap.data),
                        pts_hns: ap.pts_hns + offset_hns,
                        duration_hns: ap.duration_hns,
                        is_keyframe: true,
                    },
                );
            }
        }

        let snap_300s = rb_300s.snapshot().expect("300s snapshot");
        let master_5min_path = game_dir.join("clip_20261227_5min_master.mp4");
        mux_snapshot_streaming_to_mp4(snap_300s, &master_5min_path, None).unwrap();
        let master_5m_info = probe_trim_source(&master_5min_path).unwrap();
        assert!(
            (master_5m_info.duration_secs - 300.0).abs() <= 1.0,
            "Expected ~300s 5-min master, got {:.2}s",
            master_5m_info.duration_secs
        );
        let master_5m_bytes_orig = fs::metadata(&master_5min_path).unwrap().len();

        // 1. Cut 20s from the MIDDLE (`142.35s .. 162.35s` — non-IDR start deep into 5-minute clip!):
        let mid_out = execute_trim_job(
            TrimExportJob {
                source_path: master_5min_path.clone(),
                trim_start_hns: 1_423_500_000,
                trim_end_hns: 1_623_500_000,
                output_root: temp_root.clone(),
                privacy_revision: 1,
                clipboard_seq: 0,
                play_chime_on_success: false,
            },
            None,
        )
        .expect("Middle 20s trim from 5-min master failed");
        let mid_path = mid_out.share_path.unwrap();
        let mid_probe = probe_mp4_file(&mid_path).unwrap();
        assert!(is_valid_discord_file_size(mid_probe.file_bytes));
        assert!(mid_probe.has_audio && mid_probe.decoded_audio_packets > 0);
        assert!(mid_probe.monotonic_timestamps);
        assert!(
            (mid_probe.duration_secs - 20.0).abs() <= 0.12,
            "Middle 20s cut duration drifted: {:.3}s",
            mid_probe.duration_secs
        );

        // 2. Cut 20s from the END (`280.0s .. 300.0s`):
        let end_dur_hns = master_5m_info.duration_hns;
        let end_out = execute_trim_job(
            TrimExportJob {
                source_path: master_5min_path.clone(),
                trim_start_hns: end_dur_hns - 20 * HNS_PER_SEC,
                trim_end_hns: end_dur_hns,
                output_root: temp_root.clone(),
                privacy_revision: 1,
                clipboard_seq: 0,
                play_chime_on_success: false,
            },
            None,
        )
        .expect("Tail 20s trim from 5-min master failed");
        let end_path = end_out.share_path.unwrap();
        let end_probe = probe_mp4_file(&end_path).unwrap();
        assert!(is_valid_discord_file_size(end_probe.file_bytes));
        assert!(end_probe.has_audio && end_probe.monotonic_timestamps);
        assert!(
            (end_probe.duration_secs - 20.0).abs() <= 0.15,
            "End 20s cut duration drifted: {:.3}s",
            end_probe.duration_secs
        );

        // 3. Cooperative cancellation preserves source untouched and leaves zero `.partial.mp4` orphans:
        let pre_cancelled = AtomicBool::new(true);
        let cancel_res = execute_trim_job(
            TrimExportJob {
                source_path: master_5min_path.clone(),
                trim_start_hns: 60 * HNS_PER_SEC,
                trim_end_hns: 80 * HNS_PER_SEC,
                output_root: temp_root.clone(),
                privacy_revision: 1,
                clipboard_seq: 0,
                play_chime_on_success: false,
            },
            Some(&pre_cancelled),
        );
        assert!(cancel_res.is_err());
        assert_eq!(
            fs::metadata(&master_5min_path).unwrap().len(),
            master_5m_bytes_orig
        );
        let partials: Vec<_> = fs::read_dir(&game_dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".partial.mp4")
            })
            .collect();
        assert!(
            partials.is_empty(),
            "Left partial orphan files: {partials:?}"
        );

        // 4. Missing input file fails cleanly:
        let missing_res = execute_trim_job(
            TrimExportJob {
                source_path: game_dir.join("does_not_exist.mp4"),
                trim_start_hns: 0,
                trim_end_hns: 10 * HNS_PER_SEC,
                output_root: temp_root.clone(),
                privacy_revision: 1,
                clipboard_seq: 0,
                play_chime_on_success: false,
            },
            None,
        );
        assert!(missing_res.is_err());

        // 5. Recent clip discovery + repeated TrimWindow / probe_trim_source open & close MUST release all file handles!
        let discovered = discover_recent_local_clips(&temp_root, 10);
        assert!(discovered.contains(&master_5min_path));

        let (cw_tx, _cw_rx) = bounded(16);
        let cw = ControlWindow::create(cw_tx).unwrap();
        let wake = cw.wake_handle();
        let (trim_tx, _trim_rx) = bounded(16);

        for _ in 0..5 {
            let _ = probe_trim_source(&master_5min_path).unwrap();
            let win = TrimWindow::open(
                temp_root.clone(),
                Some(&master_5min_path),
                trim_tx.clone(),
                wake,
                false,
            )
            .unwrap();
            assert!(win.is_alive());
            drop(win);
        }
        drop(cw);

        // Windows fails `fs::rename` / `fs::remove_file` with ERROR_SHARING_VIOLATION if ANY reader or preview handle leaked:
        let renamed_master = game_dir.join("renamed_after_5_opens.mp4");
        fs::rename(&master_5min_path, &renamed_master)
            .expect("File handle leaked after repeated TrimWindow open/close!");
        fs::remove_file(&renamed_master).expect("Failed removing renamed master MP4");

        let _ = fs::remove_dir_all(&temp_root);
    }
    assert_eq!(active_mf_guard_count(), mf_before);
}

#[test]
fn test_repeated_trim_when_video_ends_before_audio_and_unprotected_warp_d3d11_device() {
    let _serial = CUT_RANGE_MF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mf_before = active_mf_guard_count();
    {
        let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
        let _mf = AppMfGuard::acquire().unwrap();

        let temp_root = std::env::temp_dir()
            .join("FlashClip_CutRange_MfShutdownRegression")
            .join(format!("run_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_root);
        let game_dir = temp_root.join("ShutdownArena");
        fs::create_dir_all(&game_dir).unwrap();

        // Encode a clip where video is 3.0s (90 frames @ 30 FPS) and audio extends to 3.6s (180 x 20ms chunks),
        // guaranteeing video reaches both cut end AND physical EOS while audio is still actively being read!
        let width = 640u32;
        let height = 360u32;
        let fps = 30u32;

        let mut v_enc = HardwareH264Encoder::new_for_adapter(
            None,
            LUID::default(),
            true,
            width,
            height,
            fps,
            2_000_000,
        )
        .unwrap();
        let mut a_enc = AudioAacEncoder::new(160_000).unwrap();

        let mut rb = ReplayRingBuffer::new(30, 32 * 1024 * 1024);
        rb.start_new_epoch(
            1,
            Some(v_enc.video_codec_config()),
            Some(a_enc.audio_codec_config()),
            "ShutdownArena",
        );

        let total_v_frames = (fps * 3) as usize;
        for f in 0..total_v_frames {
            if f % (fps as usize) == 0 {
                v_enc.request_keyframe();
            }
            for _ in 0..25 {
                if let Ok(ready) = v_enc.poll_ready_packets() {
                    if !v_enc.sequence_header().is_empty() {
                        let _ = rb.try_bind_sequence_header(v_enc.sequence_header().to_vec());
                    }
                    for p in ready {
                        rb.push_video_packet_epoch(1, p);
                    }
                }
                if v_enc.has_input_credit() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let pts_hns = ((f as i128 * HNS_PER_SEC as i128) / (fps as i128)) as i64;
            let nv12 = make_nv12_buffer(width, height, 80 + ((f % 90) as u8));
            let pkts = v_enc
                .encode_frame(CapturedNv12Frame::CpuBuffer(nv12), pts_hns)
                .unwrap();
            if !v_enc.sequence_header().is_empty() {
                let _ = rb.try_bind_sequence_header(v_enc.sequence_header().to_vec());
            }
            for p in pkts {
                rb.push_video_packet_epoch(1, p);
            }
        }
        if let Ok(drained) = v_enc.drain() {
            if !v_enc.sequence_header().is_empty() {
                let _ = rb.try_bind_sequence_header(v_enc.sequence_header().to_vec());
            }
            for p in drained {
                rb.push_video_packet_epoch(1, p);
            }
        }
        v_enc.flush_and_shutdown();

        for chunk_idx in 0..180usize {
            let start_frame = chunk_idx * 960;
            let start_pts_hns = ((start_frame as i128 * HNS_PER_SEC as i128) / 48_000) as i64;
            let end_pts_hns = (((start_frame + 960) as i128 * HNS_PER_SEC as i128) / 48_000) as i64;
            let mut pcm = Vec::with_capacity(960 * 2);
            for s in 0..960usize {
                let t_sec = ((start_frame + s) as f64) / 48_000.0;
                let sample = ((t_sec * 2.0 * std::f64::consts::PI * 520.0).sin() * 14_000.0) as i16;
                pcm.push(sample);
                pcm.push(sample);
            }
            for apkt in a_enc
                .encode_grid_pcm(&pcm, start_pts_hns, end_pts_hns - start_pts_hns)
                .unwrap()
            {
                rb.push_audio_packet_epoch(1, apkt);
            }
        }

        let snap = rb.snapshot().expect("snapshot with longer audio tail");
        let src_mp4 = game_dir.join("master_video_shorter_than_audio.mp4");
        mux_snapshot_streaming_to_mp4(snap, &src_mp4, None).unwrap();

        // Intentionally create a raw WARP D3D11 device WITHOUT calling SetMultithreadProtected(true)
        // in the test so `create_dxgi_device_manager` must enforce multithread protection itself!
        let warp_dev: ID3D11Device = unsafe {
            let mut dev_opt: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                None,
                None,
            )
            .expect("WARP D3D11CreateDevice");
            dev_opt.expect("non-null WARP ID3D11Device")
        };

        for iter in 0..12usize {
            let out_mp4 = game_dir.join(format!("trimmed_iter_{iter}.mp4"));
            // Alternate non-IDR mid-clip cut `[0.45s, 2.35s)` and tail cut `[1.15s, 3.45s)` where video hits EOS at 3.0s while audio continues to 3.45s:
            let range = if iter % 2 == 0 {
                (4_500_000_i64, 23_500_000_i64)
            } else {
                (11_500_000_i64, 34_500_000_i64)
            };
            let cut_secs = ((range.1 - range.0) as f64) / (HNS_PER_SEC as f64);
            let dev_arg = if iter % 3 == 0 { Some(&warp_dev) } else { None };

            transcode_for_discord_range(&src_mp4, &out_mp4, Some(range), cut_secs, dev_arg, None)
                .unwrap_or_else(|e| {
                    panic!("Repeated A/V trim failed on iteration #{iter} (range={range:?}): {e:#}")
                });

            if iter == 0 {
                unsafe {
                    let mt: ID3D11Multithread = warp_dev.cast().unwrap();
                    assert!(
                        mt.GetMultithreadProtected().as_bool(),
                        "create_dxgi_device_manager must enable ID3D11Multithread protection on shared D3D11 devices"
                    );
                }
            }

            let probe = probe_mp4_file(&out_mp4).unwrap();
            assert!(is_valid_discord_file_size(probe.file_bytes));
            assert!(probe.has_audio && probe.decoded_audio_packets > 0);
            assert!(probe.decoded_video_frames > 0 && probe.monotonic_timestamps);
            fs::remove_file(&out_mp4).unwrap();
        }

        let _ = fs::remove_dir_all(&temp_root);
    }
    assert_eq!(active_mf_guard_count(), mf_before);
}
