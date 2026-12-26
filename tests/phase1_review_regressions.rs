use std::fs;
use std::sync::{Arc, Mutex as StdMutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use parking_lot::Mutex;
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

use flashclip::audio::{AudioCaptureController, AudioWorkerCmd, AudioWorkerEvent};
use flashclip::budget::MIB;
use flashclip::capture::{
    CapturedNv12Frame, NV12_SLOT_COUNT, SlotLeaseTable, acquire_writable_slot_releasing_cache,
};
use flashclip::config::{AudioMode, FlashClipConfig, MonitorMode, parse_hotkey};
use flashclip::control_window::{ControlWindow, ControlWindowEvent, HotkeyBindings};
use flashclip::display::ActiveGameTracker;
use flashclip::encoder::{AudioAacEncoder, HardwareH264Encoder};
use flashclip::ring_buffer::{EncodedPacket, HNS_PER_SEC, ReplayRingBuffer, VideoCodecConfig};
use flashclip::runtime::{
    AppMfGuard, ComThreadGuard, PauseReason, PrivacyClipboardGate, RuntimePhase, SaveKind,
    active_mf_guard_count,
};
use flashclip::save::{SaveJob, execute_save_job};
use flashclip::timeline::{
    EpochTimeline, VIDEO_DISCONTINUITY_HNS, VideoTickDecision, qpc_now_hns, slot_to_pts_hns,
};
use flashclip::{reconcile_monitor_mode_transition, reset_phase_for_retry};

static MF_TEST_LOCK: StdMutex<()> = StdMutex::new(());

fn v_cfg() -> VideoCodecConfig {
    VideoCodecConfig {
        width: 1920,
        height: 1080,
        fps_num: 60,
        fps_den: 1,
        bitrate_bps: 10_000_000,
        sequence_header: vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A],
    }
}

fn pkt(bytes: usize, pts_s: f64, dur_s: f64, key: bool) -> EncodedPacket {
    EncodedPacket {
        data: Arc::from(vec![0x42u8; bytes]),
        pts_hns: (pts_s * HNS_PER_SEC as f64).round() as i64,
        duration_hns: (dur_s * HNS_PER_SEC as f64).round() as i64,
        is_keyframe: key,
    }
}

fn pump_thread_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// ============================================================================
// P0-1 Regression: Full-channel audio shutdown & reconfig without deadlock
// ============================================================================
#[test]
fn regression_p0_1_full_channel_audio_shutdown_without_deadlock() {
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Tiny capacity-2 channel whose receiver (`ev_rx`) is intentionally NEVER drained until AFTER join!
    let (ev_tx, ev_rx) = bounded::<AudioWorkerEvent>(2);
    let mut ctrl = AudioCaptureController::spawn(ev_tx);

    // `GameOnly` with `game_target: None` opens `WaitingForGameAudio` (`stream: None`) which deterministically
    // synthesizes 48 kHz AAC silence packets once `SetVideoOrigin` is anchored, saturating the 2-slot queue immediately!
    ctrl.send(AudioWorkerCmd::StartEpoch {
        epoch: 1,
        mode: AudioMode::GameOnly,
        bitrate_bps: 128_000,
        game_target: None,
    });
    ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 1,
        origin_qpc_hns: qpc_now_hns() - 6_000_000, // 600 ms elapsed -> ~28 AAC packets synthesized immediately
    });

    // Wait until `ev_rx` is completely saturated while the audio worker continues generating packets:
    let fill_deadline = Instant::now() + Duration::from_secs(2);
    while !ev_rx.is_full() && Instant::now() < fill_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        ev_rx.is_full(),
        "Expected audio event queue (cap=2) to become full before shutdown"
    );
    thread::sleep(Duration::from_millis(80));

    // Also verify epoch reconfiguration (`StartEpoch(2)`) while `ev_rx` is STILL full cannot deadlock:
    ctrl.send(AudioWorkerCmd::StartEpoch {
        epoch: 2,
        mode: AudioMode::GameOnly,
        bitrate_bps: 128_000,
        game_target: None,
    });
    ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 2,
        origin_qpc_hns: qpc_now_hns() - 4_000_000,
    });
    thread::sleep(Duration::from_millis(80));
    assert!(ev_rx.is_full());

    // Execute `shutdown_and_join()` BEFORE `ev_rx` is dropped — previously this deadlocked indefinitely!
    let (done_tx, done_rx) = mpsc::channel();
    let joiner = thread::spawn(move || {
        let t0 = Instant::now();
        ctrl.shutdown_and_join();
        let _ = done_tx.send(t0.elapsed());
    });

    let elapsed = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("P0-1 DEADLOCK: AudioCaptureController::shutdown_and_join hung with full event_tx!");
    joiner.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(1500),
        "Shutdown took unexpectedly long: {elapsed:?}"
    );

    // Keep `ev_rx` alive past `joiner.join()` to prove shutdown completed while receiver was still full & open:
    assert!(ev_rx.is_full());
    drop(ev_rx);
}

// ============================================================================
// P0-2 Regression: Switching ActiveGame -> Primary / Specific clears freeze
// ============================================================================
#[test]
fn regression_p0_2_active_game_to_primary_unfreezes_capture_immediately() {
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    {
        let mut guard = rb.lock();
        guard.start_new_epoch(1, Some(v_cfg()), None, "eldenring");
        assert!(guard.push_video_packet_epoch(1, pkt(40_000, 0.0, 0.5, true)));
        assert!(guard.push_video_packet_epoch(1, pkt(20_000, 0.5, 0.5, false)));
        // Simulate ActiveGame losing focus (e.g. opening tray menu / Alt-Tab > 2s grace):
        guard.freeze_at_current_boundary();
        // While frozen, incoming packets are rejected:
        assert!(!guard.push_video_packet_epoch(1, pkt(40_000, 1.0, 0.5, true)));
    }

    let mut frozen_unfocused_game = Some("eldenring".to_string());
    let mut current_phase = RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable {
        game_name: "eldenring".to_string(),
    });
    let mut tracker = ActiveGameTracker::new();

    // User switches Monitor Mode from ActiveGame -> Primary while frozen:
    reconcile_monitor_mode_transition(
        MonitorMode::ActiveGame,
        MonitorMode::Primary,
        true,
        &mut frozen_unfocused_game,
        &mut current_phase,
        &mut tracker,
        &rb,
    );

    assert!(
        frozen_unfocused_game.is_none(),
        "frozen_unfocused_game must be cleared when leaving ActiveGame"
    );
    assert_eq!(
        current_phase,
        RuntimePhase::Starting,
        "GameUnfocusedLastAvailable pause must transition back to Starting"
    );
    // Ring buffer is unfrozen (requiring a clean IDR) and immediately accepts the new epoch's IDR!
    assert!(rb.lock().push_video_packet_epoch(1, pkt(45_000, 1.0, 0.5, true)));

    // Also verify ActiveGame -> Specific transition:
    rb.lock().freeze_at_current_boundary();
    frozen_unfocused_game = Some("cyberpunk2077".to_string());
    current_phase = RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable {
        game_name: "cyberpunk2077".to_string(),
    });
    reconcile_monitor_mode_transition(
        MonitorMode::ActiveGame,
        MonitorMode::Specific,
        true,
        &mut frozen_unfocused_game,
        &mut current_phase,
        &mut tracker,
        &rb,
    );
    assert!(frozen_unfocused_game.is_none());
    assert_eq!(current_phase, RuntimePhase::Starting);
    assert!(rb.lock().push_video_packet_epoch(1, pkt(45_000, 1.5, 0.5, true)));
}

// ============================================================================
// P0-3 Regression: 1-to-1 balanced RAII AppMfGuard across threads
// ============================================================================
#[test]
fn regression_p0_3_balanced_app_mf_guard_across_threads() {
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
    let baseline = active_mf_guard_count();
    assert_eq!(baseline, 0);

    {
        let g1 = AppMfGuard::acquire().unwrap();
        assert_eq!(active_mf_guard_count(), baseline + 1);

        let h1 = thread::spawn(|| {
            let _tcom = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
            let _tmf = AppMfGuard::acquire().unwrap();
            assert!(active_mf_guard_count() >= 2);
        });
        let h2 = thread::spawn(|| {
            let _tcom = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
            let _tmf = AppMfGuard::acquire().unwrap();
            let _aac = AudioAacEncoder::new(128_000).unwrap();
        });
        h1.join().unwrap();
        h2.join().unwrap();

        assert_eq!(active_mf_guard_count(), baseline + 1);
        drop(g1);
    }

    assert_eq!(
        active_mf_guard_count(),
        baseline,
        "Every AppMfGuard::acquire() must balance 1-to-1 with MFShutdown on drop"
    );

    // Re-acquiring after full shutdown must cleanly re-initialize Media Foundation:
    let reacquired = AppMfGuard::acquire().unwrap();
    let _aac = AudioAacEncoder::new(128_000).unwrap();
    drop(reacquired);
    assert_eq!(active_mf_guard_count(), baseline);
}

// ============================================================================
// P0-4 Regression: Stale privacy_revision suppresses clipboard auto-copy
// ============================================================================
#[test]
fn regression_p0_4_stale_privacy_revision_suppresses_clipboard_and_propagates_in_save() {
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut gate = PrivacyClipboardGate::new();
    let rev_initial = gate.current_revision();
    assert_eq!(rev_initial, 1);
    assert!(gate.admits_clipboard_copy(rev_initial));
    assert!(!gate.admits_clipboard_copy(0));

    // 1. SessionLocked bumps privacy revision -> queued SaveOutcome from `rev_initial` is suppressed!
    let rev_after_lock = gate.bump();
    assert_eq!(rev_after_lock, 2);
    assert!(
        !gate.admits_clipboard_copy(rev_initial),
        "Save queued before SessionLocked must NEVER auto-copy to clipboard after lock"
    );
    assert!(gate.admits_clipboard_copy(rev_after_lock));

    // 2. Switching audio mode IncludeAll -> ExcludeDiscord bumps privacy revision -> older revision suppressed!
    assert!(gate.on_audio_mode_change(AudioMode::IncludeAll, AudioMode::ExcludeDiscord));
    let rev_after_exclude = gate.current_revision();
    assert_eq!(rev_after_exclude, 3);
    assert!(!gate.admits_clipboard_copy(rev_after_lock));
    assert!(gate.admits_clipboard_copy(rev_after_exclude));

    // Same-mode reload does not invalidate current revision:
    assert!(!gate.on_audio_mode_change(AudioMode::ExcludeDiscord, AudioMode::ExcludeDiscord));
    assert!(gate.admits_clipboard_copy(rev_after_exclude));

    // 3. End-to-end `execute_save_job` preserves `privacy_revision` on `SaveOutcome`:
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
    let _mf = AppMfGuard::acquire().unwrap();
    let dir = std::env::temp_dir()
        .join("flashclip_p0_4_privacy_test")
        .join(format!("pid_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let mut v_enc = HardwareH264Encoder::new(None, 640, 360, 30, 1_500_000).unwrap();
    let mut rb = ReplayRingBuffer::new(30, 16 * MIB);
    rb.start_new_epoch(1, Some(v_enc.video_codec_config()), None, "PrivacyTestGame");
    let nv12 = vec![128u8; 640 * 360 * 3 / 2];
    let frame_dur = HNS_PER_SEC / 30;
    for f in 0..35u64 {
        let pkts = v_enc
            .encode_frame(
                CapturedNv12Frame::CpuBuffer(nv12.clone()),
                (f as i64) * frame_dur,
            )
            .unwrap();
        if !v_enc.sequence_header().is_empty() {
            rb.try_bind_sequence_header(v_enc.sequence_header().to_vec());
        }
        for p in pkts {
            rb.push_video_packet_epoch(1, p);
        }
    }
    for p in v_enc.drain().unwrap() {
        rb.push_video_packet_epoch(1, p);
    }

    let snap = rb.snapshot().expect("synthetic snapshot");
    let stamped_revision = 77;
    let outcome = execute_save_job(
        SaveJob {
            kind: SaveKind::QuickDiscord,
            privacy_revision: stamped_revision,
            snapshot: snap,
            output_root: dir.clone(),
            clipboard_seq: 123,
            play_chime_on_success: false,
        },
        None,
    )
    .unwrap();
    assert_eq!(outcome.privacy_revision, stamped_revision);
    assert!(!gate.admits_clipboard_copy(outcome.privacy_revision));

    let _ = fs::remove_dir_all(&dir);
}

// ============================================================================
// P1-5 Regression: Tray click / trailing Desktop GOP never relabels gameplay
// ============================================================================
#[test]
fn regression_p1_5_tray_click_desktop_tail_preserves_gameplay_attribution() {
    let mut rb = ReplayRingBuffer::new(60, 64 * MIB);
    rb.start_new_epoch(1, Some(v_cfg()), None, "eldenring");

    // 15 seconds of gameplay under "eldenring" (15 x 1s GOPs):
    for sec in 0..15 {
        let t = sec as f64;
        rb.push_video_packet_epoch(1, pkt(30_000, t, 0.5, true));
        rb.push_video_packet_epoch(1, pkt(15_000, t + 0.5, 0.5, false));
    }

    // Simulate 2 seconds labeled "Desktop" right at the tail (e.g. tray/desktop focus before click):
    rb.set_current_game_name("Desktop");
    for sec in 15..17 {
        let t = sec as f64;
        rb.push_video_packet_epoch(1, pkt(30_000, t, 0.5, true));
        rb.push_video_packet_epoch(1, pkt(15_000, t + 0.5, 0.5, false));
    }

    let full_snap = rb.snapshot().expect("full snapshot");
    assert_eq!(
        full_snap.game_name, "eldenring",
        "Trailing Desktop GOP must NEVER overwrite gameplay attribution in full replay"
    );

    let quick_snap = rb.snapshot_tail(None, 10).expect("10s tail snapshot");
    assert_eq!(
        quick_snap.game_name, "eldenring",
        "Trailing Desktop GOP must NEVER overwrite gameplay attribution in Quick Discord tail"
    );

    // If user genuinely launches a newer game ("cyberpunk2077") followed by a tray click ("Desktop"),
    // the most recent non-Desktop game ("cyberpunk2077") wins:
    rb.set_current_game_name("cyberpunk2077");
    rb.push_video_packet_epoch(1, pkt(30_000, 17.0, 0.5, true));
    rb.push_video_packet_epoch(1, pkt(15_000, 17.5, 0.5, false));
    rb.set_current_game_name("Desktop");
    rb.push_video_packet_epoch(1, pkt(30_000, 18.0, 0.5, true));
    rb.push_video_packet_epoch(1, pkt(15_000, 18.5, 0.5, false));

    assert_eq!(rb.snapshot().unwrap().game_name, "cyberpunk2077");
    assert_eq!(rb.snapshot_tail(None, 5).unwrap().game_name, "cyberpunk2077");

    // Pure desktop session (no game GOPs at all) still attributes to "Desktop":
    let mut desktop_rb = ReplayRingBuffer::new(30, 16 * MIB);
    desktop_rb.start_new_epoch(1, Some(v_cfg()), None, "Desktop");
    desktop_rb.push_video_packet_epoch(1, pkt(30_000, 0.0, 0.5, true));
    desktop_rb.push_video_packet_epoch(1, pkt(15_000, 0.5, 0.5, false));
    assert_eq!(desktop_rb.snapshot().unwrap().game_name, "Desktop");
}

// ============================================================================
// P1-6 Regression: Drop cached static NV12 read lease BEFORE writable slot scan
// ============================================================================
#[test]
fn regression_p1_6_cached_static_nv12_lease_released_before_writable_slot_scan() {
    let table = SlotLeaseTable::new(1);
    let mut all_leases = Vec::new();
    for _ in 0..NV12_SLOT_COUNT {
        all_leases.push(table.try_acquire_writable_slot(1).unwrap());
    }

    // Keep 5 slots in flight inside async NVENC, and hold the 6th slot ONLY as `cached_static_slot`:
    let sixth_lease = all_leases.pop().unwrap();
    let sixth_idx = sixth_lease.slot_idx();
    let _nvenc_in_flight = all_leases; // 5 slots with lease_count == 1
    let mut cached_static_slot = Some((sixth_lease, 999_999_i64));

    // While `cached_static_slot` is still alive, raw `try_acquire_writable_slot` returns `None`:
    assert!(table.try_acquire_writable_slot(1).is_none());
    assert_eq!(table.slot_lease_count(sixth_idx), 1);

    // `acquire_writable_slot_releasing_cache` drops `cached_static_slot` FIRST, allowing immediate reuse of `sixth_idx`!
    let recycled = acquire_writable_slot_releasing_cache(&table, &mut cached_static_slot, 1)
        .expect("6th slot held only by static cache must be recycled immediately under 5-slot NVENC load");
    assert!(cached_static_slot.is_none());
    assert_eq!(recycled.slot_idx(), sixth_idx);
    assert_eq!(table.slot_lease_count(sixth_idx), 1);
}

// ============================================================================
// P1-7 Regression: Slow >500ms WarmingEmpty anchors on first real WGC frame
// ============================================================================
#[test]
fn regression_p1_7_warming_empty_over_500ms_anchors_on_first_wgc_frame_without_discontinuity() {
    let mut tl = EpochTimeline::new(1, 60);
    let epoch_created_qpc = 5_000_000_000_i64;

    // Simulate 850 ms (> 500 ms `VIDEO_DISCONTINUITY_HNS`) of `WarmingEmpty` during slow display/HDR switch:
    assert!(!tl.has_origin());
    assert_eq!(tl.origin_qpc_hns(), None);

    let first_wgc_frame_qpc = epoch_created_qpc + VIDEO_DISCONTINUITY_HNS + 3_500_000; // +850 ms
    let (slot0, pts0) = tl.anchor_first_video_frame(first_wgc_frame_qpc);
    assert_eq!((slot0, pts0), (0, 0));
    assert!(tl.has_origin());
    assert_eq!(tl.origin_qpc_hns(), Some(first_wgc_frame_qpc));
    assert_eq!(tl.dropped_slots(), 0);

    // Subsequent 60 FPS ticks pace smoothly from `first_wgc_frame_qpc` with ZERO false Discontinuity reset!
    let second_tick_qpc = first_wgc_frame_qpc + slot_to_pts_hns(1, 60) + 2_000;
    assert_eq!(
        tl.schedule_video_tick(second_tick_qpc),
        VideoTickDecision::Emit {
            slot: 1,
            pts_hns: slot_to_pts_hns(1, 60),
        }
    );
    assert_eq!(tl.dropped_slots(), 0);
}

// ============================================================================
// P1-8 Regression: Faulted recovery reset + repeatable ControlWindow + hotkey rollback
// ============================================================================
#[test]
fn regression_p1_8_faulted_recovery_hotkey_rollback_and_repeatable_control_window() {
    // Part A: `RuntimePhase::Faulted` resets back to `RuntimePhase::Starting` on recovery commands
    let mut phase = RuntimePhase::Faulted("GPU device lost".to_string());
    let mut recovery_attempt = 8;
    let mut retry_after = Some(Instant::now() + Duration::from_secs(10));
    let mut last_error = Some("GPU device lost".to_string());

    reset_phase_for_retry(
        &mut phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
    );
    assert_eq!(phase, RuntimePhase::Starting);
    assert_eq!(recovery_attempt, 0);
    assert!(retry_after.is_none());
    assert!(last_error.is_none());

    // Part B: Repeatable `ControlWindow` creation/destruction routes events via per-HWND `GWLP_USERDATA`
    {
        let (tx1, rx1) = bounded::<ControlWindowEvent>(16);
        let win1 = ControlWindow::create(tx1).expect("ControlWindow #1");
        win1.wake_handle().wake();
        pump_thread_messages();
        assert_eq!(rx1.try_recv(), Ok(ControlWindowEvent::Wake));
        drop(win1);
        pump_thread_messages();

        let (tx2, rx2) = bounded::<ControlWindowEvent>(16);
        let win2 = ControlWindow::create(tx2).expect("ControlWindow #2");
        win2.wake_handle().wake();
        pump_thread_messages();
        assert_eq!(
            rx2.try_recv(),
            Ok(ControlWindowEvent::Wake),
            "Second ControlWindow instance must receive events on its own channel (no stale OnceLock)"
        );
        assert!(rx1.try_recv().is_err());
        drop(win2);
        pump_thread_messages();
    }

    // Part C: `HotkeyBindings::try_rebind` rolls back to previous working shortcuts on conflict
    let (tx_a, _rx_a) = bounded::<ControlWindowEvent>(16);
    let (tx_b, _rx_b) = bounded::<ControlWindowEvent>(16);
    let win_a = ControlWindow::create(tx_a).unwrap();
    let win_b = ControlWindow::create(tx_b).unwrap();

    let cfg_initial = FlashClipConfig {
        quick_hotkey: "Ctrl+Alt+Shift+F9".to_string(),
        full_hotkey: "Ctrl+Alt+Shift+F10".to_string(),
        full_alias_hotkey: String::new(),
        ..Default::default()
    };
    let (mut hk_a, init_warnings) = HotkeyBindings::register_initial(win_a.hwnd(), &cfg_initial);
    assert!(
        init_warnings.is_empty(),
        "Unexpected hotkey warnings on test chords: {init_warnings:?}"
    );
    assert_eq!(hk_a.quick_label, "Ctrl+Alt+Shift+F9");
    assert_eq!(hk_a.full_label, "Ctrl+Alt+Shift+F10");

    // Simulate another application owning `Ctrl+Alt+Shift+F11`:
    let conflict_hk = parse_hotkey("Ctrl+Alt+Shift+F11").unwrap();
    unsafe {
        RegisterHotKey(
            Some(win_b.hwnd()),
            0x2222,
            conflict_hk.modifiers,
            conflict_hk.vk.0 as u32,
        )
        .expect("win_b RegisterHotKey Ctrl+Alt+Shift+F11");
    }

    // Attempt rebinding `hk_a` to a free quick key (`Ctrl+Alt+Shift+F7`) + conflicting full key (`Ctrl+Alt+Shift+F11`):
    let cfg_conflict = FlashClipConfig {
        quick_hotkey: "Ctrl+Alt+Shift+F7".to_string(),
        full_hotkey: "Ctrl+Alt+Shift+F11".to_string(),
        full_alias_hotkey: String::new(),
        ..Default::default()
    };
    let rebind_res = hk_a.try_rebind(&cfg_conflict);
    assert!(
        rebind_res.is_err(),
        "try_rebind must fail when full_hotkey conflicts with another window"
    );

    // Verify atomic rollback:
    // 1. Labels & slots restored to `Ctrl+Alt+Shift+F9` and `Ctrl+Alt+Shift+F10`:
    assert_eq!(hk_a.quick_label, "Ctrl+Alt+Shift+F9");
    assert_eq!(hk_a.full_label, "Ctrl+Alt+Shift+F10");

    // 2. Partial registration `Ctrl+Alt+Shift+F7` was cleanly rolled back (so `win_b` can bind it):
    let f7_hk = parse_hotkey("Ctrl+Alt+Shift+F7").unwrap();
    unsafe {
        RegisterHotKey(
            Some(win_b.hwnd()),
            0x2223,
            f7_hk.modifiers,
            f7_hk.vk.0 as u32,
        )
        .expect("Ctrl+Alt+Shift+F7 should have been unregistered during rollback");
        let _ = UnregisterHotKey(Some(win_b.hwnd()), 0x2223);
    }

    // 3. Original `Ctrl+Alt+Shift+F9` is genuinely registered on `win_a` again (so `win_b` CANNOT steal it):
    let f9_hk = parse_hotkey("Ctrl+Alt+Shift+F9").unwrap();
    let steal_res = unsafe {
        RegisterHotKey(
            Some(win_b.hwnd()),
            0x2224,
            f9_hk.modifiers,
            f9_hk.vk.0 as u32,
        )
    };
    assert!(
        steal_res.is_err(),
        "Original quick_hotkey Ctrl+Alt+Shift+F9 must remain registered on win_a after rollback!"
    );

    unsafe {
        let _ = UnregisterHotKey(Some(win_b.hwnd()), 0x2222);
    }
    drop(hk_a);
    drop(win_a);
    drop(win_b);
    pump_thread_messages();
}
