//! Deterministic, accelerated coverage. The separate --soak CLI exercises real hardware.
use flashclip::{
    budget::MIB,
    capture::{NV12_SLOT_COUNT, SlotLeaseTable},
    diagnostics::{ProcessStats, check_growth, report},
    ring_buffer::{EncodedPacket, ReplayRingBuffer, VideoCodecConfig},
    runtime::{
        EffectiveAudioRoute, EffectiveMicStatus, PauseReason, RuntimePhase, RuntimeStatusSnapshot,
    },
    timeline::slot_to_pts_hns,
};
use std::sync::Arc;

#[test]
fn two_virtual_hours_of_rotations_and_stalled_saves() {
    let cap = 4 * MIB;
    let mut ring = ReplayRingBuffer::new(30, cap);
    let video = VideoCodecConfig {
        width: 1920,
        height: 1080,
        fps_num: 60,
        fps_den: 1,
        bitrate_bps: 14_000_000,
        sequence_header: vec![0, 0, 1, 0x67, 1],
    };
    let mut save = None;
    for epoch in 1..=120 {
        ring.start_new_epoch_with_privacy(epoch, epoch, Some(video.clone()), None, "private");
        let leases = SlotLeaseTable::new(epoch);
        assert!(leases.try_acquire_writable_slot(epoch - 1).is_none());
        let mut in_flight = Vec::new();
        for slot in 0..3600 {
            let lease = leases.try_acquire_writable_slot(epoch).unwrap();
            assert_eq!(leases.slot_lease_count(lease.slot_idx()), 1);
            in_flight.push(lease);
            if in_flight.len() == NV12_SLOT_COUNT {
                in_flight.remove(1);
            }
            let start = slot_to_pts_hns(slot, 60);
            assert!(ring.push_video_packet_epoch(
                epoch,
                EncodedPacket {
                    pts_hns: start,
                    duration_hns: slot_to_pts_hns(slot + 1, 60) - start,
                    is_keyframe: slot % 60 == 0,
                    data: Arc::from(vec![0u8; if slot % 60 == 0 { 1024 } else { 96 }])
                }
            ));
            if slot == 1799 {
                let snap = ring.snapshot().unwrap();
                assert_eq!(snap.effective_privacy_revision, epoch);
                assert_eq!(snap.epoch, epoch);
                save = Some(snap);
            }
            if slot == 3000 {
                assert!(ring.global_charged_bytes() > ring.live_charged_bytes());
                drop(save.take());
                assert_eq!(ring.global_charged_bytes(), ring.live_charged_bytes());
            }
            assert!(ring.global_charged_bytes() <= cap);
        }
        drop(in_flight);
        assert!((0..NV12_SLOT_COUNT).all(|i| leases.slot_lease_count(i) == 0));
        assert!((30.0..=31.0).contains(&ring.buffered_duration_secs()));
        assert_eq!(
            ring.snapshot_tail(None, 20)
                .unwrap()
                .target_cut_duration_hns,
            200_000_000
        );
        ring.clear_packets();
        assert_eq!(ring.global_charged_bytes(), 0);
    }
}

#[test]
fn redaction_handles_untrusted_labels_and_nested_errors() {
    let secret = r"PRIVATE_秘密\Users\me\game.exe";
    let mut s = RuntimeStatusSnapshot {
        phase: RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable {
            game_name: secret.into(),
        }),
        source_label: secret.into(),
        encoder_name: secret.into(),
        active_game_name: secret.into(),
        pinned_game_stem: Some(secret.into()),
        shortfall_notice: Some(secret.into()),
        last_error: Some(secret.into()),
        audio_route: EffectiveAudioRoute::GameOnly {
            pid: 987654321,
            game_name: secret.into(),
        },
        mic_status: EffectiveMicStatus::Active {
            device_label: secret.into(),
            muted: true,
        },
        ..Default::default()
    };
    let output = report(Some(&s));
    assert!(output.contains("phase=paused") && output.contains("effective=game_only mic=muted"));
    assert!(!output.contains("PRIVATE") && !output.contains("987654321"));
    s.phase = RuntimePhase::Faulted(secret.into());
    s.audio_route = EffectiveAudioRoute::MutedExclusionUnavailable {
        reason: secret.into(),
    };
    s.mic_status = EffectiveMicStatus::Unavailable {
        reason: secret.into(),
    };
    let output = report(Some(&s));
    assert!(output.contains("muted_exclusion_unavailable"));
    assert!(!output.contains("PRIVATE") && output.len() < 2048);
}

#[test]
fn settled_growth_thresholds_and_unavailable_counters() {
    let sample = |n| ProcessStats {
        handles: Some(n),
        ..Default::default()
    };
    let start = Some([0, 10]);
    let limit = Some([16 * MIB as u64, 10]);
    assert!(check_growth(sample(5), sample(10), start, limit).is_ok());
    assert!(check_growth(sample(5), sample(11), start, start).is_err());
    assert!(check_growth(sample(5), sample(4), start, Some([16 * MIB as u64, 11])).is_err());
    assert!(check_growth(sample(5), sample(4), None, limit).is_err());
    assert!(check_growth(ProcessStats::default(), sample(4), start, limit).is_err());
}

#[test]
fn standalone_probe_is_read_only_and_redacted() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_flashclip"))
        .arg("--diagnostics")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("scope=standalone_probe") && text.contains("private_bytes="));
    assert!(!text.contains('\\') && !text.contains("gdi://") && !text.contains("PID"));
}

#[test]
fn steady_drop_gate_excludes_startup_and_rejects_exactly_one_percent() {
    use flashclip::diagnostics::{FrameStats, check_steady_capture};
    let start = RuntimeStatusSnapshot {
        phase: RuntimePhase::Ready,
        epoch: 1,
        dropped_video_ticks: 8,
        frames: FrameStats {
            fresh: 1,
            submitted: 30,
            encoded: 28,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut end = start.clone();
    end.frames.submitted += 99;
    end.frames.encoded += 99;
    assert!(check_steady_capture(&start, &end).is_ok());
    end.dropped_video_ticks += 1;
    assert!(check_steady_capture(&start, &end).is_err());
    end.frames.submitted += 1;
    assert!(check_steady_capture(&start, &end).is_ok());
    end.epoch += 1;
    assert!(check_steady_capture(&start, &end).is_err());
}
