use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use flashclip::capture::CapturedNv12Frame;
use flashclip::clipboard::normalize_verbatim_str;
use flashclip::encoder::{AudioAacEncoder, HardwareH264Encoder};
use flashclip::muxer::mux_snapshot_streaming_to_mp4;
use flashclip::ring_buffer::{HNS_PER_SEC, ReplayRingBuffer};
use flashclip::runtime::{AppMfGuard, ComThreadGuard};
use flashclip::save::publish_partial_without_overwrite;
use flashclip::transcoder::{
    DISCORD_MAX_BYTES, TranscodePlanDecision, compute_overshoot_retry_video_bps,
    is_valid_discord_file_size, plan_discord_transcode, probe_mp4_file,
    transcode_for_discord_range,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;

#[test]
fn test_discord_size_boundaries_retry_math_and_unc_paths() {
    assert!(!is_valid_discord_file_size(0));
    assert!(is_valid_discord_file_size(1));
    assert!(is_valid_discord_file_size(9_499_999));
    assert!(!is_valid_discord_file_size(DISCORD_MAX_BYTES)); // 9,500,000 must be rejected!
    assert!(!is_valid_discord_file_size(9_500_001));

    // Infeasible 180s & 300s selections must return NeedsTrim(60), never clamped upward:
    assert_eq!(
        plan_discord_transcode(2560, 1440, 60, 1, 180 * HNS_PER_SEC, true).unwrap(),
        TranscodePlanDecision::NeedsTrim { max_seconds: 60 }
    );
    assert_eq!(
        plan_discord_transcode(2560, 1440, 60, 1, 300 * HNS_PER_SEC, false).unwrap(),
        TranscodePlanDecision::NeedsTrim { max_seconds: 60 }
    );

    // Overshoot retry math: 10,000,000 bytes at 2,000,000 bps -> floor(2,000,000 * 0.84) = 1,680,000 bps
    assert_eq!(
        compute_overshoot_retry_video_bps(2_000_000, 10_000_000),
        Some(1_680_000)
    );
    // Extreme overshoot below 500 kbps retry floor returns None -> caller reports NeedsTrim
    assert_eq!(compute_overshoot_retry_video_bps(600_000, 20_000_000), None);

    // Verbatim UNC & drive path normalization:
    assert_eq!(
        normalize_verbatim_str(r"\\?\UNC\fileserver\clips\clip_01.mp4"),
        PathBuf::from(r"\\fileserver\clips\clip_01.mp4")
    );
    assert_eq!(
        normalize_verbatim_str(r"\\?\C:\Users\Gamer\Videos\clip_01.mp4"),
        PathBuf::from(r"C:\Users\Gamer\Videos\clip_01.mp4")
    );
    assert_eq!(
        normalize_verbatim_str(r"\\fileserver\clips\clip_01.mp4"),
        PathBuf::from(r"\\fileserver\clips\clip_01.mp4")
    );
}

#[test]
fn test_atomic_publish_never_overwrites_rapid_same_second_saves() {
    let dir = std::env::temp_dir()
        .join("flashclip_export_policy_test")
        .join(format!("unicode_原神_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let mut published = Vec::new();
    for i in 0..4 {
        let partial = dir.join(format!(".part_{i}.partial.mp4"));
        fs::write(&partial, format!("payload-{i}")).unwrap();
        let final_path =
            publish_partial_without_overwrite(&partial, &dir, "clip_20261226_120000_123", "")
                .unwrap();
        assert!(!partial.exists());
        assert!(final_path.exists());
        published.push(final_path);
    }

    // All 4 files must coexist with distinct names and intact original payloads:
    for (i, p) in published.iter().enumerate() {
        assert_eq!(fs::read_to_string(p).unwrap(), format!("payload-{i}"));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_synthetic_av_eos_variants_and_preroll_trim_transcode() {
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
    let _mf = AppMfGuard::acquire().unwrap();

    let dir = std::env::temp_dir()
        .join("flashclip_av_eos_test")
        .join(format!("pid_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // Synthesize 3.0s of 640x360 @ 30fps NV12 video + 2.4s of 48 kHz AAC audio (audio-first EOS!),
    // then trim [0.5s, 2.5s) -> 2.0s Discord MP4 and verify both video and audio survive cleanly!
    let w = 640u32;
    let h = 360u32;
    let fps = 30u32;
    let mut v_enc = HardwareH264Encoder::new(None, w, h, fps, 2_000_000).unwrap();
    let mut a_enc = AudioAacEncoder::new(128_000).unwrap();

    let mut rb = ReplayRingBuffer::new(30, 32 * 1024 * 1024);
    rb.set_video_config(v_enc.video_codec_config());
    rb.set_audio_config(Some(a_enc.audio_codec_config()));

    let y_size = (w * h) as usize;
    let mut nv12 = vec![128u8; y_size + y_size / 2];
    let frame_dur_hns = HNS_PER_SEC / (fps as i64);

    for f in 0..90u64 {
        let luma = (32 + ((f * 3) % 180)) as u8;
        nv12[..y_size].fill(luma);
        let pts = (f as i64) * frame_dur_hns;
        let pkts = v_enc
            .encode_frame(CapturedNv12Frame::CpuBuffer(nv12.clone()), pts)
            .unwrap();
        if !v_enc.sequence_header().is_empty() {
            rb.try_bind_sequence_header(v_enc.sequence_header().to_vec());
        }
        for p in pkts {
            rb.push_video_packet(p);
        }
    }
    for p in v_enc.drain().unwrap() {
        rb.push_video_packet(p);
    }

    // Feed 2.4s of 440 Hz stereo sine tone (240 chunks of 10 ms = 480 frames each -> audio ends 0.6s BEFORE video = audio-first EOS!):
    let mut tone_chunk = vec![0i16; 480 * 2];
    for i in 0..480 {
        let v =
            (((i as f32) * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin() * 8000.0) as i16;
        tone_chunk[i * 2] = v;
        tone_chunk[i * 2 + 1] = v;
    }
    for c in 0..240i64 {
        let start_pts = c * 100_000;
        for ap in a_enc
            .encode_grid_pcm(&tone_chunk, start_pts, 100_000)
            .unwrap()
        {
            rb.push_audio_packet(ap);
        }
    }

    let snap = rb.snapshot().expect("synthetic snapshot");
    let master_mp4 = dir.join("master_audio_first_eos.mp4");
    mux_snapshot_streaming_to_mp4(snap, &master_mp4, None).unwrap();

    let out_trimmed = dir.join("discord_trimmed_2s.mp4");
    let cancel = AtomicBool::new(false);
    let plan = transcode_for_discord_range(
        &master_mp4,
        &out_trimmed,
        Some((5_000_000, 25_000_000)), // [0.5s, 2.5s) exact 2.0s decode-trim!
        2.0,
        None,
        Some(&cancel),
    )
    .unwrap();
    assert_eq!((plan.width, plan.height), (640, 360));

    let probe = probe_mp4_file(&out_trimmed).unwrap();
    assert!(is_valid_discord_file_size(probe.file_bytes));
    assert!(probe.has_audio);
    assert!(probe.decoded_audio_packets > 0);
    assert!(probe.monotonic_timestamps);
    assert!(
        (probe.duration_secs - 2.0).abs() <= 0.15,
        "Expected ~2.0s trimmed duration, got {:.3}s",
        probe.duration_secs
    );

    // Also test cooperative cancellation returns Err cleanly and deletes partial file:
    let cancelled_out = dir.join("cancelled.partial.mp4");
    let cancel_now = AtomicBool::new(true);
    assert!(
        transcode_for_discord_range(
            &master_mp4,
            &cancelled_out,
            None,
            3.0,
            None,
            Some(&cancel_now)
        )
        .is_err()
    );
    assert!(!cancelled_out.exists());

    let _ = fs::remove_dir_all(&dir);
}
