use std::sync::Arc;

use flashclip::budget::{BudgetTracker, MIB};
use flashclip::ring_buffer::{
    AudioCodecConfig, EncodedPacket, HNS_PER_SEC, ReplayRingBuffer, VideoCodecConfig,
};

fn v_cfg(seq: &[u8]) -> VideoCodecConfig {
    VideoCodecConfig {
        width: 2560,
        height: 1440,
        fps_num: 60,
        fps_den: 1,
        bitrate_bps: 14_000_000,
        sequence_header: seq.to_vec(),
    }
}

fn a_cfg() -> AudioCodecConfig {
    AudioCodecConfig {
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 16,
        avg_bytes_per_sec: 20_000,
        block_align: 1,
        user_data: vec![0x11, 0x90],
    }
}

fn pkt(bytes: usize, pts_s: f64, dur_s: f64, key: bool) -> EncodedPacket {
    EncodedPacket {
        data: Arc::from(vec![0x5Au8; bytes]),
        pts_hns: (pts_s * HNS_PER_SEC as f64).round() as i64,
        duration_hns: (dur_s * HNS_PER_SEC as f64).round() as i64,
        is_keyframe: key,
    }
}

#[test]
fn reported_retention_waits_for_the_same_boundary_as_full_replay() {
    let mut rb = ReplayRingBuffer::new(300, 4 * MIB);
    rb.set_video_config(v_cfg(&[0, 0, 0, 1, 0x67, 1]));
    rb.set_audio_config(Some(a_cfg()));
    for sec in 0..300 {
        rb.push_video_packet(pkt(1024, sec as f64, 1.0, true));
        let duration = if sec == 299 { 0.95 } else { 1.0 };
        rb.push_audio_packet(pkt(128, sec as f64, duration, true));
    }
    assert_eq!(rb.latest_video_end_pts_hns(), Some(300 * HNS_PER_SEC));
    assert_eq!(rb.buffered_duration_secs(), 299.95);
    assert_eq!(
        rb.snapshot().unwrap().target_cut_duration_hns,
        2_999_500_000
    );
    rb.push_audio_packet(pkt(128, 299.95, 0.05, true));
    assert_eq!(rb.buffered_duration_secs(), 300.0);
    assert_eq!(
        rb.snapshot().unwrap().target_cut_duration_hns,
        300 * HNS_PER_SEC
    );
}

#[test]
fn test_runaway_single_gop_dropped_and_orphan_deltas_rejected() {
    let mut rb = ReplayRingBuffer::new(45, 32 * MIB);
    rb.set_video_config(v_cfg(&[0, 0, 0, 1, 0x67, 1, 2, 3]));

    // Start an IDR at t = 0.0s, then feed 5.0 seconds of delta P-frames WITHOUT any IDR (> 4s runaway limit!):
    rb.push_video_packet(pkt(50_000, 0.0, 0.1, true));
    for step in 1..=55 {
        let t = (step as f64) * 0.1;
        rb.push_video_packet(pkt(20_000, t, 0.1, false));
    }

    // Runaway open GOP (> 4.0s) must have been dropped and orphan deltas rejected:
    assert_eq!(rb.gop_count(), 0);
    assert_eq!(rb.live_charged_bytes(), 0);

    // Next clean IDR at t = 6.0s recovers buffering immediately:
    rb.push_video_packet(pkt(60_000, 6.0, 0.5, true));
    rb.push_video_packet(pkt(20_000, 6.5, 0.5, false));
    assert_eq!(rb.gop_count(), 1);
    assert!((rb.buffered_duration_secs() - 1.0).abs() < 0.01);
}

#[test]
fn test_stalled_writer_pin_unique_charges_pressure_drop_and_release_recovery() {
    // Nearly-full 6 MiB cap (Fixed-mode style where pinned bytes share the 6 MiB hard cap):
    let live_target = 6 * MIB;
    let hard_cap = 6 * MIB;
    let tracker = BudgetTracker::new(hard_cap);
    let mut rb = ReplayRingBuffer::with_tracker(1, 30, live_target, Arc::clone(&tracker));
    rb.set_video_config(v_cfg(&[0, 0, 0, 1, 0x67, 9]));

    // Fill 6 GOPs of ~900 KiB each (~5.4 MiB):
    for sec in 0..6 {
        let t = sec as f64;
        rb.push_video_packet_epoch(1, pkt(500 * 1024, t, 0.5, true));
        rb.push_video_packet_epoch(1, pkt(400 * 1024, t + 0.5, 0.5, false));
    }
    let charged_before_snap = tracker.charged_bytes();

    // Take a snapshot (simulating a stalled writer holding all 6 GOPs for 20 seconds):
    let mut pinned_snap = rb.snapshot().expect("snapshot");
    // Shared lease invariant: taking a snapshot MUST NOT double-charge a single byte!
    assert_eq!(
        tracker.charged_bytes(),
        charged_before_snap,
        "Snapshot must share ChargeLeases without double-charging"
    );

    // Push 20 more seconds of 900 KiB GOPs while `pinned_snap` holds the original 5.4 MiB:
    for sec in 6..26 {
        let t = sec as f64;
        rb.push_video_packet_epoch(1, pkt(500 * 1024, t, 0.5, true));
        rb.push_video_packet_epoch(1, pkt(400 * 1024, t + 0.5, 0.5, false));
        assert!(
            tracker.charged_bytes() <= hard_cap,
            "Global charged bytes {} exceeded hard cap {}",
            tracker.charged_bytes(),
            hard_cap
        );
    }

    assert!(
        rb.dropped_due_to_pressure() > 0,
        "Expected incoming packets to drop cleanly once live + pinned hit hard cap"
    );

    // Release the stalled writer's blocks (simulating cooperative cancel / streaming completion):
    pinned_snap.video_blocks.clear();
    pinned_snap.video_tail.clear();
    drop(pinned_snap);

    // Capacity is immediately restored; next IDR resumes clean buffering!
    assert!(tracker.charged_bytes() <= live_target);
    assert!(rb.push_video_packet_epoch(1, pkt(400 * 1024, 27.0, 0.5, true)));
    assert!(rb.push_video_packet_epoch(1, pkt(200 * 1024, 27.5, 0.5, false)));
    let recovered = rb.snapshot().unwrap();
    assert!(recovered.collect_normalized_video_packets()[0].is_keyframe);
}

#[test]
fn test_active_game_focus_freeze_and_epoch_isolation() {
    let mut rb = ReplayRingBuffer::new(60, 128 * MIB);
    rb.start_new_epoch(
        10,
        Some(v_cfg(&[0, 0, 0, 1, 0x67, 0xAA])),
        Some(a_cfg()),
        "eldenring",
    );

    // Record 10 seconds of gameplay (0..10s):
    for sec in 0..10 {
        let t = sec as f64;
        rb.push_video_packet_epoch(10, pkt(40_000, t, 1.0, true));
        rb.push_audio_packet_epoch(10, pkt(2_000, t, 1.0, true));
    }

    // User Alt-Tabs / opens tray menu -> freeze at current boundary (10.0s):
    rb.freeze_at_current_boundary();

    // Even if stray desktop packets or old-epoch packets arrive while frozen, none are admitted:
    assert!(!rb.push_video_packet_epoch(10, pkt(40_000, 11.0, 1.0, true)));
    assert!(!rb.push_video_packet_epoch(9, pkt(40_000, 11.0, 1.0, true)));
    assert!(!rb.push_audio_packet_epoch(10, pkt(2_000, 11.0, 1.0, true)));

    // Saving from tray 5 seconds later yields pure gameplay ending at 10.0s with folder name "eldenring"!
    let snap = rb.snapshot().unwrap();
    assert_eq!(snap.game_name, "eldenring");
    assert!((snap.duration_secs - 10.0).abs() < 0.01);

    // Mid-stream SPS/PPS header change must advance epoch rather than replacing headers under epoch 10 packets:
    assert!(!rb.try_bind_sequence_header(vec![0, 0, 0, 1, 0x67, 0xBB]));
}
