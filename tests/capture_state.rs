use windows::Win32::Foundation::{LUID, RECT};

use flashclip::capture::{NV12_SLOT_COUNT, SlotLeaseTable};
use flashclip::config::OutputPreset;
use flashclip::display::{
    DisplayCandidate, DisplayResolution, MonitorSpec, compute_output_dimensions,
    resolve_display_from_candidates,
};
use flashclip::ring_buffer::HNS_PER_SEC;
use flashclip::timeline::{EpochTimeline, VIDEO_DISCONTINUITY_HNS, VideoTickDecision};

fn make_display(
    hmon: isize,
    gdi: &str,
    model: &str,
    path: &str,
    rect: (i32, i32, i32, i32),
    hz: u32,
    primary: bool,
) -> DisplayCandidate {
    DisplayCandidate {
        hmonitor_raw: hmon,
        gdi_name: gdi.to_string(),
        friendly_name: model.to_string(),
        device_path: path.to_string(),
        rect: RECT {
            left: rect.0,
            top: rect.1,
            right: rect.2,
            bottom: rect.3,
        },
        width: (rect.2 - rect.0) as u32,
        height: (rect.3 - rect.1) as u32,
        refresh_num: hz,
        refresh_den: 1,
        is_primary: primary,
        adapter_luid: LUID {
            LowPart: 0x1234,
            HighPart: 0,
        },
        target_id: hmon as u32,
        hdr_capable: true,
        hdr_active: false,
        hdr_profile: None,
    }
}

#[test]
fn test_monitor_selection_swapped_order_negative_coords_and_identical_models() {
    // Secondary 1080p at negative left coordinates listed FIRST; Primary 2560x1440 500Hz listed SECOND:
    let secondary_1080 = make_display(
        101,
        r"\\.\DISPLAY2",
        "DELL P2419H",
        r"\\?\DISPLAY#DELA0F9#5&1111#0",
        (-1920, 360, 0, 1440),
        60,
        false,
    );
    let primary_1440 = make_display(
        202,
        r"\\.\DISPLAY1",
        "ROG PG27AQN",
        r"\\?\DISPLAY#ASPB123#5&2222#0",
        (0, 0, 2560, 1440),
        500,
        true,
    );
    let list = vec![secondary_1080.clone(), primary_1440.clone()];

    // Primary MUST resolve to 2560x1440 regardless of list order or negative coordinates!
    assert_eq!(
        resolve_display_from_candidates(&list, &MonitorSpec::Primary),
        DisplayResolution::Resolved(primary_1440.clone())
    );

    // Specific MUST resolve to 1920x1080 secondary by exact device_path:
    assert_eq!(
        resolve_display_from_candidates(
            &list,
            &MonitorSpec::Specific {
                device_path: r"\\?\DISPLAY#DELA0F9#5&1111#0".to_string()
            }
        ),
        DisplayResolution::Resolved(secondary_1080)
    );

    // Missing display device_path MUST enter WaitingForDisplay rather than silently recording another monitor:
    assert!(matches!(
        resolve_display_from_candidates(
            &list,
            &MonitorSpec::Specific {
                device_path: r"\\?\DISPLAY#UNPLUGGED#999".to_string()
            }
        ),
        DisplayResolution::WaitingForDisplay { .. }
    ));

    // Two identical panel models with ambiguous duplicate device_path MUST wait for explicit rebind instead of guessing:
    let twin_a = make_display(
        301,
        r"\\.\DISPLAY3",
        "LG 27GP850",
        r"\\?\DISPLAY#GSM5B7F#DUP",
        (0, 0, 2560, 1440),
        165,
        true,
    );
    let mut twin_b = twin_a.clone();
    twin_b.hmonitor_raw = 302;
    twin_b.gdi_name = r"\\.\DISPLAY4".to_string();
    twin_b.is_primary = false;
    assert!(matches!(
        resolve_display_from_candidates(
            &[twin_a, twin_b],
            &MonitorSpec::Specific {
                device_path: r"\\?\DISPLAY#GSM5B7F#DUP".to_string()
            }
        ),
        DisplayResolution::WaitingForDisplay { .. }
    ));
}

#[test]
fn test_output_preset_scaling_math_and_portrait_orientation() {
    // 2560x1440 -> Native (2560x1440), Fit1080p (1920x1080 = 0.75x), Fit720p (1280x720 = 0.50x)
    assert_eq!(
        compute_output_dimensions(2560, 1440, OutputPreset::Native).unwrap(),
        (2560, 1440)
    );
    assert_eq!(
        compute_output_dimensions(2560, 1440, OutputPreset::Fit1080p).unwrap(),
        (1920, 1080)
    );
    assert_eq!(
        compute_output_dimensions(2560, 1440, OutputPreset::Fit720p).unwrap(),
        (1280, 720)
    );

    // No upscaling when source is 1280x720 and Fit1080p is selected:
    assert_eq!(
        compute_output_dimensions(1280, 720, OutputPreset::Fit1080p).unwrap(),
        (1280, 720)
    );

    // Portrait 1440x2560 monitor fits 1080x1920 cleanly:
    assert_eq!(
        compute_output_dimensions(1440, 2560, OutputPreset::Fit1080p).unwrap(),
        (1080, 1920)
    );
}

#[test]
fn test_nv12_slot_lease_no_overwrite_while_leased_and_out_of_order_release() {
    let table = SlotLeaseTable::new(7);
    let mut active = Vec::new();

    for _ in 0..NV12_SLOT_COUNT {
        let lease = table
            .try_acquire_writable_slot(7)
            .expect("slot should be free");
        active.push(lease);
    }

    // All slots busy in async MFT -> must return None instead of overwriting pixels!
    assert!(table.try_acquire_writable_slot(7).is_none());

    // Clone a static-cache read lease onto slot #2, then drop the MFT write lease for slot #2:
    let cache_read_lease = table.try_clone_read_lease(&active[2]).unwrap();
    let slot2_idx = active[2].slot_idx();
    drop(active.remove(2));

    // Because `cache_read_lease` still holds 1 lease on slot2, slot2 MUST NOT be acquired for writing!
    assert_eq!(table.slot_lease_count(slot2_idx), 1);
    assert!(table.try_acquire_writable_slot(7).is_none());

    // Release out-of-order: drop cache read lease -> now exactly `slot2_idx` becomes writable!
    drop(cache_read_lease);
    assert_eq!(table.slot_lease_count(slot2_idx), 0);
    let reacquired = table.try_acquire_writable_slot(7).unwrap();
    assert_eq!(reacquired.slot_idx(), slot2_idx);

    // Epoch invalidation rejects old-epoch acquisitions even when slots free up:
    drop(reacquired);
    drop(active);
    table.invalidate_epoch(8);
    assert!(table.try_acquire_writable_slot(7).is_none());
    assert!(table.try_acquire_writable_slot(8).is_some());
}

#[test]
fn test_epoch_timeline_pacing_missed_slots_and_discontinuity() {
    let mut tl = EpochTimeline::new(1, 60);
    let t0 = 1_000_000_000_i64;

    assert_eq!(
        tl.schedule_video_tick(t0),
        VideoTickDecision::Emit {
            slot: 0,
            pts_hns: 0
        }
    );

    // 5 ms later (< 16.666 ms): NotDueYet
    assert!(matches!(
        tl.schedule_video_tick(t0 + 50_000),
        VideoTickDecision::NotDueYet { .. }
    ));

    // Skip 3 full ticks (50 ms = 500,000 hns -> slot 3): advances without bursting intermediate slots 1 & 2!
    assert_eq!(
        tl.schedule_video_tick(t0 + 500_000),
        VideoTickDecision::Emit {
            slot: 3,
            pts_hns: 500_000
        }
    );
    assert_eq!(tl.dropped_slots(), 2);

    // Pause for 1.2s during focus grace -> subtracted from timeline without triggering discontinuity!
    let pause_at = t0 + 600_000;
    tl.begin_pause(pause_at);
    let resume_at = pause_at + 12_000_000;
    let delta = tl.end_pause(resume_at);
    assert_eq!(delta, 12_000_000);

    // Next tick 10 ms after resume is only 670,000 hns effective elapsed -> emits slot 4 cleanly!
    assert_eq!(
        tl.schedule_video_tick(resume_at + 70_000),
        VideoTickDecision::Emit {
            slot: 4,
            pts_hns: (4 * HNS_PER_SEC) / 60
        }
    );

    // Unpaused stall > 500 ms triggers Discontinuity rather than compressing a freeze:
    let stall_qpc = resume_at + 70_000 + VIDEO_DISCONTINUITY_HNS + 100_000;
    assert!(matches!(
        tl.schedule_video_tick(stall_qpc),
        VideoTickDecision::Discontinuity { .. }
    ));
}
