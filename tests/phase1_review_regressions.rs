use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use parking_lot::Mutex;
use windows::Win32::Foundation::{LUID, RECT, WAIT_OBJECT_0};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

use flashclip::audio::{
    AudioCaptureController, AudioControlEvent, AudioPacketMsg, AudioWorkerCmd, GameAudioTarget,
    is_process_still_alive_with_creation_time, query_process_creation_time_100ns,
    verify_game_audio_target_with, verify_live_process_times,
};
use flashclip::budget::MIB;
use flashclip::capture::{
    CapturedNv12Frame, NV12_SLOT_COUNT, SlotLeaseTable, acquire_writable_slot_releasing_cache,
};
use flashclip::config::{
    AudioMode, FlashClipConfig, MonitorMode, is_non_game_process_stem, normalize_process_exe_stem,
    parse_hotkey,
};
use flashclip::control_window::{
    ControlWindow, ControlWindowEvent, HotkeyBindings, attach_userdata_on_nccreate,
};
use flashclip::display::{
    ActiveGameTracker, DisplayCandidate, EligibleGameWindow, GameIdentity,
    display_topology_matches, is_exe_eligible_for_policy,
};
use flashclip::encoder::{AudioAacEncoder, HardwareH264Encoder};
use flashclip::ring_buffer::{
    AudioCodecConfig, EncodedPacket, HNS_PER_SEC, ReplayRingBuffer, VideoCodecConfig,
};
use flashclip::runtime::{
    AppMfGuard, ComThreadGuard, EPOCH_HEALTH_STABILITY_WINDOW, EffectiveAudioRoute,
    EpochHealthGate, OwnedHandle, PauseReason, PrivacyClipboardGate, RuntimePhase, SaveKind,
    active_mf_guard_count,
};
use flashclip::save::{SaveJob, execute_save_job};
use flashclip::timeline::{
    EpochTimeline, VIDEO_DISCONTINUITY_HNS, VideoTickDecision, qpc_now_hns, slot_to_pts_hns,
};
use flashclip::{
    ForegroundFocusSample, apply_clear_pinned_game, idle_audio_route_for_mode,
    reconcile_display_refresh, reconcile_foreground_game_poll, reconcile_monitor_mode_transition,
    reset_phase_for_retry, resolve_epoch_game_audio_target,
    resolve_epoch_game_audio_target_for_policy, schedule_pipeline_recovery,
};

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
    let (ev_tx, ev_rx) = bounded::<AudioPacketMsg>(2);
    let mut ctrl = AudioCaptureController::spawn(ev_tx);

    // `GameOnly` with `game_target: None` opens `WaitingForGameAudio` (`stream: None`) which deterministically
    // synthesizes 48 kHz AAC silence packets once `SetVideoOrigin` is anchored, saturating the 2-slot queue immediately!
    ctrl.send(AudioWorkerCmd::StartEpoch {
        epoch: 1,
        mode: AudioMode::GameOnly,
        bitrate_bps: 128_000,
        game_target: None,
        pinned_exe_stem: None,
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
        pinned_exe_stem: None,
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

    let elapsed = done_rx.recv_timeout(Duration::from_secs(2)).expect(
        "P0-1 DEADLOCK: AudioCaptureController::shutdown_and_join hung with full event_tx!",
    );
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
    assert!(
        rb.lock()
            .push_video_packet_epoch(1, pkt(45_000, 1.0, 0.5, true))
    );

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
    assert!(
        rb.lock()
            .push_video_packet_epoch(1, pkt(45_000, 1.5, 0.5, true))
    );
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
    let gate = PrivacyClipboardGate::new();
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
    assert_eq!(
        rb.snapshot_tail(None, 5).unwrap().game_name,
        "cyberpunk2077"
    );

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
        record_hotkey: String::new(),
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
        record_hotkey: String::new(),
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

fn a_cfg_48k() -> AudioCodecConfig {
    AudioCodecConfig {
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 16,
        avg_bytes_per_sec: 16_000,
        block_align: 1,
        user_data: vec![0x11, 0x90],
    }
}

// ============================================================================
// Review-2 Fix #1 (P0): Stale/older-policy buffered audio cannot get newer privacy_revision
// ============================================================================
#[test]
fn regression_r2_1_stale_buffered_audio_cannot_be_stamped_with_newer_privacy_revision() {
    let gate = PrivacyClipboardGate::new();
    assert_eq!(gate.current_revision(), 1);

    let mut rb = ReplayRingBuffer::new(60, 64 * MIB);
    rb.start_new_epoch_with_privacy(1, 1, Some(v_cfg()), Some(a_cfg_48k()), "eldenring");

    // Record 3 seconds of video + >60 AAC packets (spanning BOTH a `SealedAudioBlock` AND `OpenAudioTail`)
    // under `privacy_revision = 1` (`IncludeAll`):
    for sec in 0..3 {
        let t = sec as f64;
        assert!(rb.push_video_packet_epoch(1, pkt(35_000, t, 0.5, true)));
        assert!(rb.push_video_packet_epoch(1, pkt(18_000, t + 0.5, 0.5, false)));
    }
    for i in 0..120 {
        let t = (i as f64) * 0.020; // 0.0s .. 2.4s (seals 2 `SealedAudioBlock`s + leaves `OpenAudioTail`)
        assert!(rb.push_audio_packet_epoch(1, pkt(384, t, 0.020, true)));
    }

    // Suppose UI switches to stricter `ExcludeDiscord` (`gate` bumps 1 -> 2):
    assert!(PrivacyClipboardGate::is_stricter_audio_transition(
        AudioMode::IncludeAll,
        AudioMode::ExcludeDiscord
    ));
    assert!(gate.on_audio_mode_change(AudioMode::IncludeAll, AudioMode::ExcludeDiscord));
    assert_eq!(gate.current_revision(), 2);

    // Case A: Even if a caller attempts to stamp a Save request with `requested_revision = 2` BEFORE
    // the ring flushes (or while `pending_privacy_tightening == true`), the snapshot's own recorded blocks
    // carry `privacy_revision == 1`!
    let snap_with_old_audio = rb.snapshot().expect("snapshot with rev-1 audio");
    assert_eq!(snap_with_old_audio.effective_privacy_revision, 1);
    assert_eq!(
        snap_with_old_audio.effective_privacy_stamp(2, false),
        1,
        "Snapshot containing rev-1 audio must NEVER be stamped with rev 2"
    );
    assert!(
        !gate.admits_clipboard_copy(snap_with_old_audio.effective_privacy_stamp(2, false)),
        "Auto-clipboard copy must be strictly suppressed for rev-1 content!"
    );
    assert_eq!(
        snap_with_old_audio.effective_privacy_stamp(2, true),
        0,
        "Pending privacy tightening must force stamp to 0 (suppressed)"
    );
    assert!(!gate.admits_clipboard_copy(0));

    // Case B: Even if new rev-2 video/audio packets were hypothetically appended without flushing old rev-1 audio,
    // ANY rev-1 audio packet/block inside the selected cut keeps `effective_privacy_revision == 1`:
    rb.set_privacy_revision(2);
    assert!(rb.push_video_packet_epoch(1, pkt(35_000, 3.0, 1.0, true)));
    for i in 120..195 {
        let t = (i as f64) * 0.020; // 2.4s .. 3.9s stamped at rev 2
        assert!(rb.push_audio_packet_epoch(1, pkt(384, t, 0.020, true)));
    }
    let mixed_tail = rb.snapshot_tail(None, 3).expect("mixed tail snapshot");
    assert_eq!(
        mixed_tail.effective_privacy_revision, 1,
        "Any rev-1 audio/video block inside snapshot_tail must cap effective_privacy_revision at 1"
    );
    assert!(!gate.admits_clipboard_copy(mixed_tail.effective_privacy_stamp(2, false)));

    // Case C: Synchronous epoch bump + flush on privacy transition (`start_new_epoch_with_privacy(2, 2, ...)`):
    // Pre-change audio is completely purged (`snapshot() == None`), and newly buffered post-transition
    // segments carry `effective_privacy_revision == 2` cleanly!
    rb.start_new_epoch_with_privacy(2, 2, Some(v_cfg()), Some(a_cfg_48k()), "eldenring");
    assert!(
        rb.snapshot().is_none(),
        "Flushed ring must not retain pre-change audio"
    );
    assert!(rb.push_video_packet_epoch(2, pkt(35_000, 0.0, 1.0, true)));
    for i in 0..50 {
        assert!(rb.push_audio_packet_epoch(2, pkt(384, (i as f64) * 0.020, 0.020, true)));
    }
    let clean_rev2_snap = rb.snapshot().expect("post-transition rev-2 snapshot");
    assert_eq!(clean_rev2_snap.effective_privacy_revision, 2);
    assert!(gate.admits_clipboard_copy(clean_rev2_snap.effective_privacy_stamp(2, false)));
}

// ============================================================================
// Review-2 Fix #2 (P1): Audio control/status events never drop under 100% packet saturation
// ============================================================================
#[test]
fn regression_r2_2_audio_control_events_delivered_under_100_percent_packet_saturation() {
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // Capacity-2 AAC packet channel that we intentionally keep 100% FULL for the entire test!
    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(2);
    let mut ctrl = AudioCaptureController::spawn(pkt_tx);

    ctrl.send(AudioWorkerCmd::StartEpoch {
        epoch: 10,
        mode: AudioMode::GameOnly,
        bitrate_bps: 128_000,
        game_target: None,
        pinned_exe_stem: None,
    });
    ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 10,
        origin_qpc_hns: qpc_now_hns() - 7_000_000, // Synthesizes >30 AAC packets immediately, filling cap=2 queue!
    });

    let fill_deadline = Instant::now() + Duration::from_secs(2);
    while !pkt_rx.is_full() && Instant::now() < fill_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(pkt_rx.is_full(), "Packet channel must be 100% saturated");

    // Drain initial `EpochFormat(epoch=10)` from the decoupled control mailbox while `pkt_rx` stays 100% full:
    let mut saw_epoch10_format = false;
    let fmt_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < fmt_deadline {
        for ev in ctrl.drain_control_events() {
            if matches!(
                ev,
                AudioControlEvent::EpochFormat {
                    epoch: 10,
                    route: EffectiveAudioRoute::WaitingForGameAudio,
                    ..
                }
            ) {
                saw_epoch10_format = true;
            }
        }
        if saw_epoch10_format {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_epoch10_format,
        "Decoupled mailbox must deliver EpochFormat(WaitingForGameAudio) while packet channel is full"
    );
    assert!(pkt_rx.is_full());

    // Now emit `RouteInvalidated` FROM INSIDE the audio worker thread while `pkt_rx` is STILL 100% full
    // (previously dropped after 40 x 2ms retries = 80ms, causing silent unrecovered mute!):
    thread::sleep(Duration::from_millis(100));
    assert!(pkt_rx.is_full());
    ctrl.send(AudioWorkerCmd::SimulateRouteInvalidated {
        epoch: 10,
        reason: "WASAPI device lost under packet saturation".to_string(),
    });

    let mut saw_invalidated = false;
    let inv_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < inv_deadline {
        for ev in ctrl.drain_control_events() {
            if let AudioControlEvent::RouteInvalidated { epoch: 10, reason } = ev {
                assert!(reason.contains("saturation"));
                saw_invalidated = true;
            }
        }
        if saw_invalidated {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_invalidated,
        "RouteInvalidated MUST be delivered losslessly even when AAC packet queue is 100% saturated!"
    );
    assert!(pkt_rx.is_full());

    ctrl.shutdown_and_join();
    drop(pkt_rx);
}

// ============================================================================
// Review-2 Fix #3 (P1): Same-monitor Game A -> Game B switch updates attribution & GameOnly audio
// ============================================================================
#[test]
fn regression_r2_3_same_monitor_game_switch_updates_attribution_and_game_only_audio_target() {
    let game_a = EligibleGameWindow {
        hwnd_raw: 0x1001,
        pid: 4100,
        create_time_100ns: 133_000_000_111,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 77,
    };
    let game_b_same_mon = EligibleGameWindow {
        hwnd_raw: 0x2002,
        pid: 5200,
        create_time_100ns: 133_000_000_222,
        exe_stem: "cyberpunk2077".to_string(),
        game_name: "cyberpunk2077".to_string(),
        hmonitor_raw: 77, // Exact same monitor!
    };
    let game_b_restarted_same_pid = EligibleGameWindow {
        hwnd_raw: 0x2003,
        pid: 5200,                          // Recycled PID!
        create_time_100ns: 133_000_999_999, // New process creation timestamp!
        exe_stem: "baldursgate3".to_string(),
        game_name: "baldursgate3".to_string(),
        hmonitor_raw: 77,
    };

    // 1. Primary Monitor + `AudioMode::GameOnly`:
    let rb = Mutex::new(ReplayRingBuffer::new(60, 32 * MIB));
    rb.lock().start_new_epoch(1, Some(v_cfg()), None, "Desktop");
    let mut tracker = ActiveGameTracker::new();
    let mut active_id: Option<GameIdentity> = None;
    let mut frozen: Option<String> = None;
    let t0 = Instant::now();

    // Focus Game A on monitor 77:
    let d1 = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        t0,
        ForegroundFocusSample::EligibleGame(game_a.clone()),
        Some(77),
        false,
        &mut active_id,
        &mut frozen,
        &mut tracker,
        &rb,
    );
    assert_eq!(rb.lock().current_game_name(), "eldenring");
    assert_eq!(active_id, Some(game_a.identity()));
    assert!(
        d1.rebuild_epoch,
        "GameOnly must start epoch targeting Game A"
    );

    // Transient tray click (`TransientShellOrSelf`): must NOT relabel or rebuild audio!
    let d_tray = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        t0 + Duration::from_millis(250),
        ForegroundFocusSample::TransientShellOrSelf,
        Some(77),
        false,
        &mut active_id,
        &mut frozen,
        &mut tracker,
        &rb,
    );
    assert_eq!(rb.lock().current_game_name(), "eldenring");
    assert_eq!(active_id, Some(game_a.identity()));
    assert!(!d_tray.rebuild_epoch);
    assert!(!d_tray.request_keyframe);

    // Switch to Game B on the SAME monitor (77): must update attribution AND rebuild `GameOnly` epoch!
    let d2 = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        t0 + Duration::from_millis(500),
        ForegroundFocusSample::EligibleGame(game_b_same_mon.clone()),
        Some(77),
        false,
        &mut active_id,
        &mut frozen,
        &mut tracker,
        &rb,
    );
    assert_eq!(rb.lock().current_game_name(), "cyberpunk2077");
    assert_eq!(active_id, Some(game_b_same_mon.identity()));
    assert_eq!(
        active_id
            .as_ref()
            .unwrap()
            .try_to_audio_target()
            .unwrap()
            .pid,
        5200
    );
    assert_eq!(
        active_id
            .as_ref()
            .unwrap()
            .try_to_audio_target()
            .unwrap()
            .create_time_100ns,
        133_000_000_222
    );
    assert!(
        d2.rebuild_epoch,
        "Switching Game A -> Game B on same monitor under GameOnly MUST start a new epoch!"
    );

    // Recycled PID with new `create_time_100ns` on same monitor MUST also retarget `GameOnly` audio:
    let d3 = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        t0 + Duration::from_millis(750),
        ForegroundFocusSample::EligibleGame(game_b_restarted_same_pid.clone()),
        Some(77),
        false,
        &mut active_id,
        &mut frozen,
        &mut tracker,
        &rb,
    );
    assert_eq!(rb.lock().current_game_name(), "baldursgate3");
    assert!(d3.rebuild_epoch);
    assert_eq!(
        active_id.as_ref().unwrap().create_time_100ns,
        133_000_999_999
    );

    // 2. ActiveGame Mode on SAME monitor (77): Game A -> Game B after 750ms stability
    let rb_ag = Mutex::new(ReplayRingBuffer::new(60, 32 * MIB));
    rb_ag
        .lock()
        .start_new_epoch(1, Some(v_cfg()), None, "eldenring");
    let mut tracker_ag = ActiveGameTracker::new();
    let mut active_id_ag = Some(game_a.identity());
    let mut frozen_ag = None;

    // Seed Game A accepted on monitor 77:
    let _ = tracker_ag.observe_candidate_for_active_game(Some(game_a.clone()), &[], t0);
    let _ = tracker_ag.observe_candidate_for_active_game(
        Some(game_a.clone()),
        &[],
        t0 + Duration::from_millis(800),
    );
    assert_eq!(tracker_ag.accepted_game(), Some(&game_a));

    // Switch to Game B on same monitor 77: first sample starts 750ms stability timer, second sample at +800ms accepts Game B:
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::ExcludeDiscord,
        &[],
        t0 + Duration::from_millis(1000),
        ForegroundFocusSample::EligibleGame(game_b_same_mon.clone()),
        Some(77),
        false,
        &mut active_id_ag,
        &mut frozen_ag,
        &mut tracker_ag,
        &rb_ag,
    );
    let d_ag_exclude = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::ExcludeDiscord,
        &[],
        t0 + Duration::from_millis(1800),
        ForegroundFocusSample::EligibleGame(game_b_same_mon.clone()),
        Some(77),
        false,
        &mut active_id_ag,
        &mut frozen_ag,
        &mut tracker_ag,
        &rb_ag,
    );
    assert_eq!(rb_ag.lock().current_game_name(), "cyberpunk2077");
    assert_eq!(active_id_ag, Some(game_b_same_mon.identity()));
    assert!(d_ag_exclude.unfreeze_same_monitor_active_game);
    assert!(d_ag_exclude.request_keyframe);
    assert!(!d_ag_exclude.rebuild_epoch);

    // Same ActiveGame same-monitor switch under `AudioMode::GameOnly` MUST rebuild epoch to retarget audio:
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &[],
        t0 + Duration::from_millis(2000),
        ForegroundFocusSample::EligibleGame(game_a.clone()),
        Some(77),
        false,
        &mut active_id_ag,
        &mut frozen_ag,
        &mut tracker_ag,
        &rb_ag,
    );
    let d_ag_game_only = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &[],
        t0 + Duration::from_millis(2800),
        ForegroundFocusSample::EligibleGame(game_a.clone()),
        Some(77),
        false,
        &mut active_id_ag,
        &mut frozen_ag,
        &mut tracker_ag,
        &rb_ag,
    );
    assert!(d_ag_game_only.rebuild_epoch);
    assert_eq!(active_id_ag, Some(game_a.identity()));
}

// ============================================================================
// Review-2 Fix #4 (P1): Benign Primary/Specific config reload preserves delta frames (no unrequested IDR wait)
// ============================================================================
#[test]
fn regression_r2_4_benign_config_reload_keeps_delta_frames_and_forced_idr_fires_when_needed() {
    let rb = Mutex::new(ReplayRingBuffer::new(60, 32 * MIB));
    {
        let mut guard = rb.lock();
        guard.start_new_epoch(1, Some(v_cfg()), None, "eldenring");
        assert!(guard.push_video_packet_epoch(1, pkt(40_000, 0.0, 0.016, true)));
        assert!(guard.push_video_packet_epoch(1, pkt(12_000, 0.016, 0.016, false)));
        assert!(!guard.is_awaiting_clean_idr());
    }

    let mut frozen_unfocused_game: Option<String> = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut tracker = ActiveGameTracker::new();

    // Benign config reload in `MonitorMode::Primary` (e.g. `quick_seconds` or `buffer_seconds` changed, `restart_needed = false`):
    let unfroze_primary = reconcile_monitor_mode_transition(
        MonitorMode::Primary,
        MonitorMode::Primary,
        false,
        &mut frozen_unfocused_game,
        &mut current_phase,
        &mut tracker,
        &rb,
    );
    assert!(!unfroze_primary);
    assert!(
        !rb.lock().is_awaiting_clean_idr(),
        "Benign Primary config reload MUST NOT set awaiting_clean_idr!"
    );
    // Intermediate delta P-frames immediately after reload MUST be accepted with ZERO frame drops:
    assert!(
        rb.lock()
            .push_video_packet_epoch(1, pkt(12_000, 0.033, 0.016, false))
    );
    assert!(
        rb.lock()
            .push_video_packet_epoch(1, pkt(12_000, 0.050, 0.016, false))
    );

    // Benign config reload in `MonitorMode::Specific` (`restart_needed = false`) also preserves delta stream:
    let unfroze_specific = reconcile_monitor_mode_transition(
        MonitorMode::Specific,
        MonitorMode::Specific,
        false,
        &mut frozen_unfocused_game,
        &mut current_phase,
        &mut tracker,
        &rb,
    );
    assert!(!unfroze_specific);
    assert!(!rb.lock().is_awaiting_clean_idr());
    assert!(
        rb.lock()
            .push_video_packet_epoch(1, pkt(12_000, 0.066, 0.016, false))
    );

    // Conversely, when genuinely unfreezing from `ActiveGame`, `reconcile_monitor_mode_transition` returns `true`
    // AND `HardwareH264Encoder::request_keyframe()` triggers `CODECAPI_AVEncVideoForceKeyFrame`:
    rb.lock().freeze_at_current_boundary();
    frozen_unfocused_game = Some("eldenring".to_string());
    current_phase = RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable {
        game_name: "eldenring".to_string(),
    });
    let unfroze_from_active = reconcile_monitor_mode_transition(
        MonitorMode::ActiveGame,
        MonitorMode::Primary,
        true,
        &mut frozen_unfocused_game,
        &mut current_phase,
        &mut tracker,
        &rb,
    );
    assert!(unfroze_from_active);
    assert!(rb.lock().is_awaiting_clean_idr());

    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _com = ComThreadGuard::init(COINIT_MULTITHREADED).unwrap();
    let _mf = AppMfGuard::acquire().unwrap();
    let mut enc = HardwareH264Encoder::new(None, 640, 360, 30, 1_500_000).unwrap();
    assert_eq!(enc.forced_keyframe_request_count(), 0);
    enc.request_keyframe();
    assert_eq!(enc.forced_keyframe_request_count(), 1);

    let nv12 = vec![128u8; 640 * 360 * 3 / 2];
    let mut got_idr = false;
    for f in 0..4u64 {
        let out = enc
            .encode_frame(
                CapturedNv12Frame::CpuBuffer(nv12.clone()),
                (f as i64) * (HNS_PER_SEC / 30),
            )
            .unwrap();
        if out.iter().any(|p| p.is_keyframe) {
            got_idr = true;
            break;
        }
    }
    if !got_idr {
        got_idr = enc.drain().unwrap().iter().any(|p| p.is_keyframe);
    }
    assert!(
        got_idr,
        "Forced keyframe request must produce an IDR keyframe"
    );
}

// ============================================================================
// Review-2 Fix #5: WM_NCCREATE SetWindowLongPtrW failure frees userdata with zero leak / zero double-free
// ============================================================================
#[test]
fn regression_r2_5_wm_nccreate_setwindowlongptr_failure_frees_userdata_with_zero_leak_or_double_free()
 {
    struct DropCounter(Arc<AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    // 1. Simulated `SetWindowLongPtrW` failure (`prev == 0` AND `GetLastError() == 5` ERROR_ACCESS_DENIED):
    let drops_fail = Arc::new(AtomicUsize::new(0));
    {
        let mut init_slot = Some(Box::new(DropCounter(Arc::clone(&drops_fail))));
        let attached = attach_userdata_on_nccreate(&mut init_slot, |_raw_ptr| (0, 5));
        assert!(
            !attached,
            "attach_userdata_on_nccreate must return false (LRESULT(0)) when SetWindowLongPtrW fails"
        );
        assert!(
            init_slot.is_none(),
            "init_slot must be consumed so caller does not double-free"
        );
        assert_eq!(
            drops_fail.load(Ordering::Acquire),
            1,
            "Allocation must be freed immediately on SetWindowLongPtrW failure (zero leak)"
        );
    }
    // Scope exit dropping `init_slot` (`None`) must NOT double-free:
    assert_eq!(drops_fail.load(Ordering::Acquire), 1);

    // 2. Simulated `SetWindowLongPtrW` success (`prev == 0` AND `GetLastError() == 0`) + single `WM_NCDESTROY` free:
    let drops_ok = Arc::new(AtomicUsize::new(0));
    let mut stored_gwlp_userdata: isize = 0;
    {
        let mut init_slot = Some(Box::new(DropCounter(Arc::clone(&drops_ok))));
        let attached = attach_userdata_on_nccreate(&mut init_slot, |raw_ptr| {
            stored_gwlp_userdata = raw_ptr;
            (0, 0) // Legitimate Win32 first-time success: previous value was 0, last error is 0!
        });
        assert!(attached);
        assert!(init_slot.is_none());
        assert_ne!(stored_gwlp_userdata, 0);
        assert_eq!(
            drops_ok.load(Ordering::Acquire),
            0,
            "Allocation must stay alive in GWLP_USERDATA until WM_NCDESTROY"
        );
    }
    // Simulate `WM_NCDESTROY` freeing `GWLP_USERDATA` strictly once:
    unsafe {
        drop(Box::from_raw(stored_gwlp_userdata as *mut DropCounter));
    }
    assert_eq!(drops_ok.load(Ordering::Acquire), 1);

    // 3. Real Win32 `ControlWindow` create + wake + destroy lifecycle exercises live `SetLastError(0)` + `WM_NCDESTROY`:
    let (tx, rx) = bounded::<ControlWindowEvent>(8);
    let win = ControlWindow::create(tx).expect("Live ControlWindow creation");
    win.wake_handle().wake();
    pump_thread_messages();
    assert_eq!(rx.try_recv(), Ok(ControlWindowEvent::Wake));
    drop(win);
    pump_thread_messages();
}

// ============================================================================
// Review-3 Fix #1 (P0): Pinned game exit under GameOnly NEVER falls back to another foreground app
// ============================================================================
#[test]
fn regression_r3_1_pinned_game_exit_never_falls_back_to_other_foreground_app_in_game_only() {
    let pinned_elden = EligibleGameWindow {
        hwnd_raw: 0x3100,
        pid: 6100,
        create_time_100ns: 133_111_000_111,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 88,
    };
    let other_fg_app = EligibleGameWindow {
        hwnd_raw: 0x3200,
        pid: 7200,
        create_time_100ns: 133_222_000_222,
        exe_stem: "cyberpunk2077".to_string(),
        game_name: "cyberpunk2077".to_string(),
        hmonitor_raw: 88,
    };

    let rb = Mutex::new(ReplayRingBuffer::new(60, 32 * MIB));
    rb.lock()
        .start_new_epoch(1, Some(v_cfg()), None, "eldenring");

    let mut tracker = ActiveGameTracker::new();
    tracker.record_eligible_foreground(pinned_elden.clone());
    tracker.set_pinned_exe_stem(Some("eldenring.exe".to_string()));
    assert_eq!(tracker.pinned_exe_stem(), Some("eldenring"));

    let mut active_id = Some(pinned_elden.identity());
    let mut frozen = None;

    // 1. While pinned `eldenring` (PID 6100) is alive, `GameOnly` resolves strictly to `eldenring`:
    let alive_before_exit = resolve_epoch_game_audio_target(
        tracker.pinned_exe_stem(),
        &mut active_id,
        Some(&pinned_elden.identity()),
        tracker.last_seen_eligible(),
        |pid, ct| (pid, ct) == (6100, 133_111_000_111),
    );
    assert_eq!(
        alive_before_exit.game_target.as_ref().map(|t| t.pid),
        Some(6100)
    );
    assert_eq!(
        alive_before_exit.pinned_exe_stem.as_deref(),
        Some("eldenring")
    );

    // 2. Pinned `eldenring` EXITS (`is_alive(6100, ..) == false`) while `other_fg_app` (`cyberpunk2077`, PID 7200)
    // is alive AND holds foreground focus!
    let poll_dec = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        Instant::now(),
        ForegroundFocusSample::EligibleGame(other_fg_app.clone()),
        Some(88),
        false,
        &mut active_id,
        &mut frozen,
        &mut tracker,
        &rb,
    );
    assert!(
        !poll_dec.rebuild_epoch,
        "Blocked-by-pin foreground app must not hijack GameOnly epoch"
    );
    assert_ne!(
        active_id,
        Some(other_fg_app.identity()),
        "active_game_identity must NEVER switch to unpinned foreground app"
    );

    // Epoch rebuild (triggered by `RouteInvalidated` when watched PID 6100 exited):
    // Both `bound_identity` AND `tracker.last_seen_eligible()` point to live `other_fg_app` (PID 7200),
    // yet `resolve_epoch_game_audio_target` MUST fail closed (`game_target: None`)!
    let after_pinned_exit = resolve_epoch_game_audio_target(
        tracker.pinned_exe_stem(),
        &mut active_id,
        Some(&other_fg_app.identity()),
        tracker.last_seen_eligible(),
        |pid, ct| (pid, ct) == (7200, 133_222_000_222), // 6100 is dead; 7200 is alive!
    );
    assert!(
        after_pinned_exit.game_target.is_none(),
        "P0 FAIL-CLOSED VIOLATION: Pinned game exit must NEVER fall back to foreground app's audio!"
    );
    assert!(
        active_id.is_none(),
        "Dead pinned active_game_identity must be cleared without adopting unpinned app"
    );
    assert_eq!(
        after_pinned_exit.pinned_exe_stem.as_deref(),
        Some("eldenring")
    );

    // Defense-in-depth in `audio.rs`: even if `other_fg_app`'s `GameAudioTarget` were passed directly
    // alongside `pinned_exe_stem = Some("eldenring")`, `verify_game_audio_target_with` rejects it!
    let wrong_target = other_fg_app.identity().try_to_audio_target().unwrap();
    assert!(
        verify_game_audio_target_with(Some(&wrong_target), Some("eldenring"), |_| {
            Some(133_222_000_222)
        })
        .is_none()
    );

    // Live `AudioCaptureController` surfaces explicit `WaitingForPinnedGame { pinned_stem: "eldenring" }` muted status:
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (pkt_tx, _pkt_rx) = bounded::<AudioPacketMsg>(8);
    let mut ctrl = AudioCaptureController::spawn(pkt_tx);
    ctrl.send(AudioWorkerCmd::StartEpoch {
        epoch: 31,
        mode: AudioMode::GameOnly,
        bitrate_bps: 128_000,
        game_target: after_pinned_exit.game_target,
        pinned_exe_stem: after_pinned_exit.pinned_exe_stem,
    });
    let mut saw_waiting_pinned = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        for ev in ctrl.drain_control_events() {
            if let AudioControlEvent::EpochFormat {
                epoch: 31,
                route: EffectiveAudioRoute::WaitingForPinnedGame { ref pinned_stem },
                ..
            } = ev
            {
                assert_eq!(pinned_stem, "eldenring");
                saw_waiting_pinned = true;
            }
        }
        if saw_waiting_pinned {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_waiting_pinned,
        "Expected explicit WaitingForPinnedGame('eldenring') muted status when pinned game is gone"
    );
    ctrl.shutdown_and_join();

    // 3. Once the user explicitly unpins (`tracker.clear_pin()`), `GameOnly` is permitted to target `other_fg_app`:
    assert!(tracker.clear_pin());
    assert!(tracker.pinned_exe_stem().is_none());
    let after_unpin = resolve_epoch_game_audio_target(
        tracker.pinned_exe_stem(),
        &mut active_id,
        Some(&other_fg_app.identity()),
        tracker.last_seen_eligible(),
        |pid, ct| (pid, ct) == (7200, 133_222_000_222),
    );
    assert_eq!(after_unpin.game_target.as_ref().map(|t| t.pid), Some(7200));
    assert!(after_unpin.pinned_exe_stem.is_none());
}

// ============================================================================
// Review-3 Fix #2 (P1): Zero create_time_100ns is strictly rejected across display & audio
// ============================================================================
#[test]
fn regression_r3_2_zero_create_time_100ns_rejected_across_display_and_audio_verification() {
    let self_pid = std::process::id();
    let real_ct = query_process_creation_time_100ns(self_pid)
        .expect("Current test process must have a valid non-zero GetProcessTimes creation time");
    assert_ne!(real_ct, 0);

    // 1. `display.rs`: `GameIdentity` and `EligibleGameWindow` with `create_time_100ns == 0` fail closed
    // EVEN when `pid` matches `self_pid`!
    let unverified_win = EligibleGameWindow {
        hwnd_raw: 0x4400,
        pid: self_pid,
        create_time_100ns: 0,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 99,
    };
    let unverified_id = unverified_win.identity();
    assert!(!unverified_win.is_verified());
    assert!(!unverified_id.is_verified());
    assert!(
        !unverified_id.same_process(&unverified_id),
        "create_time_100ns == 0 must NEVER match as same_process even with identical PID"
    );
    assert!(
        !unverified_win.same_process(&unverified_win),
        "EligibleGameWindow with create_time_100ns == 0 must NEVER match same_process"
    );
    assert!(
        unverified_id.try_to_audio_target().is_none(),
        "try_to_audio_target must return None when create_time_100ns == 0"
    );

    let mut tracker = ActiveGameTracker::new();
    tracker.record_eligible_foreground(unverified_win.clone());
    assert!(
        tracker.last_seen_eligible().is_none(),
        "record_eligible_foreground must reject create_time_100ns == 0"
    );
    let t0 = Instant::now();
    assert!(
        tracker
            .observe_candidate_for_active_game(Some(unverified_win.clone()), &[], t0)
            .is_none()
    );
    assert!(
        tracker
            .observe_candidate_for_active_game(
                Some(unverified_win.clone()),
                &[],
                t0 + Duration::from_secs(2)
            )
            .is_none(),
        "observe_candidate_for_active_game must never accept create_time_100ns == 0"
    );

    let rb = Mutex::new(ReplayRingBuffer::new(60, 16 * MIB));
    rb.lock().start_new_epoch(1, Some(v_cfg()), None, "Desktop");
    let mut active_id: Option<GameIdentity> = None;
    let mut frozen = None;
    let dec = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        t0,
        ForegroundFocusSample::EligibleGame(unverified_win.clone()),
        Some(99),
        false,
        &mut active_id,
        &mut frozen,
        &mut tracker,
        &rb,
    );
    assert!(!dec.rebuild_epoch);
    assert!(active_id.is_none());

    let mut seeded_bad_active = Some(unverified_id.clone());
    let resolved = resolve_epoch_game_audio_target(
        None,
        &mut seeded_bad_active,
        Some(&unverified_id),
        Some(&unverified_win),
        |_pid, _ct| true,
    );
    assert!(resolved.game_target.is_none());
    assert!(seeded_bad_active.is_none());

    // 2. `audio.rs`: `verify_live_process_times`, `is_process_still_alive_with_creation_time`,
    // and `verify_game_audio_target_with` all reject `create_time_100ns == 0` even when PID is live `self_pid`!
    assert!(!verify_live_process_times(self_pid, 0, real_ct, 0));
    assert!(!verify_live_process_times(self_pid, real_ct, 0, 0));
    assert!(!verify_live_process_times(self_pid, 0, 0, 0));
    assert!(
        !is_process_still_alive_with_creation_time(self_pid, 0),
        "is_process_still_alive_with_creation_time MUST reject expected_creation_100ns == 0 on live PID!"
    );
    assert!(is_process_still_alive_with_creation_time(self_pid, real_ct));

    let zero_ct_target = GameAudioTarget {
        pid: self_pid,
        create_time_100ns: 0,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
    };
    assert!(!zero_ct_target.is_verified());
    assert!(
        verify_game_audio_target_with(Some(&zero_ct_target), None, |_| Some(real_ct)).is_none(),
        "GameAudioTarget with create_time_100ns == 0 must be rejected even if live process exists"
    );
    assert!(
        verify_game_audio_target_with(Some(&zero_ct_target), None, |_| Some(0)).is_none(),
        "GameAudioTarget with create_time_100ns == 0 must be rejected even if query returns 0"
    );

    let verified_target = GameAudioTarget {
        pid: self_pid,
        create_time_100ns: real_ct,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
    };
    assert!(
        verify_game_audio_target_with(Some(&verified_target), None, |_| None).is_none(),
        "GetProcessTimes failure (None) must fail closed"
    );
    assert!(
        verify_game_audio_target_with(Some(&verified_target), None, |_| Some(0)).is_none(),
        "GetProcessTimes returning 0 must fail closed"
    );
    assert_eq!(
        verify_game_audio_target_with(Some(&verified_target), None, |_| Some(real_ct)),
        Some((self_pid, real_ct, "eldenring".to_string()))
    );
}

// ============================================================================
// Review-3 Fix #3 (P1): Runtime AAC encoding failure delivers EncoderFailed under packet saturation
// ============================================================================
#[test]
fn regression_r3_3_runtime_aac_encoding_error_delivers_encoder_failed_under_packet_saturation() {
    let _mf_serial = MF_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let wake_ev = unsafe {
        CreateEventW(None, true, false, None)
            .ok()
            .and_then(OwnedHandle::new)
            .map(Arc::new)
            .expect("CreateEventW for supervisor wake")
    };

    // Tiny capacity-2 AAC packet channel intentionally kept 100% FULL (`pkt_rx` never drained!):
    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(2);
    let mut ctrl = AudioCaptureController::spawn_with_wake(pkt_tx, Some(Arc::clone(&wake_ev)));

    ctrl.send(AudioWorkerCmd::StartEpoch {
        epoch: 42,
        mode: AudioMode::GameOnly,
        bitrate_bps: 128_000,
        game_target: None,
        pinned_exe_stem: None,
    });
    ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 42,
        origin_qpc_hns: qpc_now_hns() - 7_000_000, // Synthesizes >30 AAC packets immediately, saturating `pkt_rx`!
    });

    let fill_deadline = Instant::now() + Duration::from_secs(2);
    while !pkt_rx.is_full() && Instant::now() < fill_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(pkt_rx.is_full(), "AAC packet queue must be 100% saturated");
    let _ = ctrl.drain_control_events();
    unsafe {
        let _ = ResetEvent(wake_ev.raw());
    }

    // Inject a runtime AAC encoding error on the next `encode_grid_pcm` call inside `encode_and_send_grid_chunk`
    // while `pkt_rx` remains 100% saturated:
    ctrl.send(AudioWorkerCmd::SimulateRuntimeEncodeFailure {
        epoch: 42,
        error: "Simulated MFT ProcessOutput runtime failure".to_string(),
    });

    // Supervisor wake event MUST be signaled immediately when `EncoderFailed` is published to `AudioControlMailbox`:
    let wait_rc = unsafe { WaitForSingleObject(wake_ev.raw(), 1500) };
    assert_eq!(
        wait_rc, WAIT_OBJECT_0,
        "Runtime AAC failure must wake supervisor event immediately!"
    );

    let events = ctrl.drain_control_events();
    let saw_encoder_failed = events.iter().any(|ev| {
        matches!(
            ev,
            AudioControlEvent::EncoderFailed { epoch: 42, error }
                if error.contains("Simulated MFT ProcessOutput runtime failure")
        )
    });
    assert!(
        saw_encoder_failed,
        "Expected AudioControlEvent::EncoderFailed(epoch=42) via lossless mailbox under saturation; got {events:?}"
    );
    assert!(
        pkt_rx.is_full(),
        "Packet queue remained 100% saturated throughout lossless EncoderFailed delivery"
    );

    ctrl.shutdown_and_join();
    drop(pkt_rx);
}

// ============================================================================
// Review-4 Fix #1 (P1): Zero 250ms rebuild / buffer-wipe thrashing in ActiveGame + GameOnly while pinned
// ============================================================================
#[test]
fn regression_r4_1_pinned_active_game_and_game_only_never_thrashes_on_other_game_in_game_exes() {
    let configured_game_exes = vec!["game_a".to_string(), "game_b".to_string()];
    let game_a = EligibleGameWindow {
        hwnd_raw: 0x5100,
        pid: 8100,
        create_time_100ns: 133_510_000_111,
        exe_stem: "game_a".to_string(),
        game_name: "game_a".to_string(),
        hmonitor_raw: 101,
    };
    let game_b = EligibleGameWindow {
        hwnd_raw: 0x5200,
        pid: 8200,
        create_time_100ns: 133_520_000_222,
        exe_stem: "game_b".to_string(),
        game_name: "game_b".to_string(),
        hmonitor_raw: 101,
    };

    // Seed a buffered replay of `game_a` (3 GOPs, frozen after `game_a` exited/unfocused) so any spurious
    // rebuild/reset would immediately show up as `rebuild_epoch == true` and wipe the retained replay!
    let rb = Mutex::new(ReplayRingBuffer::new(60, 32 * MIB));
    {
        let mut guard = rb.lock();
        guard.start_new_epoch(1, Some(v_cfg()), None, "game_a");
        for sec in 0..3 {
            let t = sec as f64;
            assert!(guard.push_video_packet_epoch(1, pkt(30_000, t, 0.5, true)));
            assert!(guard.push_video_packet_epoch(1, pkt(15_000, t + 0.5, 0.5, false)));
        }
        guard.freeze_at_current_boundary();
    }
    assert_eq!(rb.lock().gop_count(), 3);

    let mut tracker = ActiveGameTracker::new();
    tracker.set_pinned_exe_stem(Some("game_a".to_string()));
    assert_eq!(tracker.pinned_exe_stem(), Some("game_a"));

    let mut active_id: Option<GameIdentity> = None;
    let mut frozen_unfocused = Some("game_a".to_string());
    let t0 = Instant::now();

    // 1. `ActiveGame` + `GameOnly` across 16 consecutive 250 ms polls (4.0s) while `game_b`
    // (which IS in `configured_game_exes`!) stays in the foreground and `game_a` is NOT running:
    for step in 0..16u64 {
        let now = t0 + Duration::from_millis(step * 250);
        let dec = reconcile_foreground_game_poll(
            MonitorMode::ActiveGame,
            AudioMode::GameOnly,
            &configured_game_exes,
            now,
            ForegroundFocusSample::EligibleGame(game_b.clone()),
            None,
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(
            !dec.rebuild_epoch && !dec.request_keyframe && !dec.unfreeze_same_monitor_active_game,
            "Poll #{step}: non-matching game_b in game_exes MUST NOT trigger rebuild thrashing while game_a is pinned! Got {dec:?}"
        );
        assert!(tracker.accepted_game().is_none());
        assert!(active_id.is_none());

        // Even if an epoch check ran, audio stays strictly fail-closed `WaitingForPinnedGame("game_a")`:
        let resolved = resolve_epoch_game_audio_target(
            tracker.pinned_exe_stem(),
            &mut active_id,
            None,
            tracker.last_seen_eligible(),
            |pid, ct| (pid, ct) == (game_b.pid, game_b.create_time_100ns), // game_b is alive; game_a is dead!
        );
        assert!(resolved.game_target.is_none());
        assert_eq!(resolved.pinned_exe_stem.as_deref(), Some("game_a"));
        assert_eq!(
            idle_audio_route_for_mode(AudioMode::GameOnly, tracker.pinned_exe_stem()),
            EffectiveAudioRoute::WaitingForPinnedGame {
                pinned_stem: "game_a".to_string()
            }
        );
    }

    // Ring buffer was NEVER wiped across all 16 polls — frozen `game_a` replay remains 100% intact!
    assert_eq!(rb.lock().gop_count(), 3);
    assert_eq!(rb.lock().snapshot().unwrap().game_name, "game_a");
    assert_eq!(frozen_unfocused.as_deref(), Some("game_a"));

    // Also verify `Primary` + `GameOnly` with active monitor pipeline (`Some(101)`) across 12 consecutive 250 ms polls:
    for step in 0..12u64 {
        let now = t0 + Duration::from_millis(5_000 + step * 250);
        let dec = reconcile_foreground_game_poll(
            MonitorMode::Primary,
            AudioMode::GameOnly,
            &configured_game_exes,
            now,
            ForegroundFocusSample::EligibleGame(game_b.clone()),
            Some(101),
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(!dec.rebuild_epoch && !dec.request_keyframe);
        assert_eq!(rb.lock().current_game_name(), "game_a");
    }

    // 2. Clean recovery A: pinned `game_a` launches (`create_time_100ns != 0`) and stays foreground:
    // Rebuilds ONCE after 750 ms stability, then stays completely steady (0 extra rebuilds) across subsequent polls!
    let mut rebuild_count_a = 0usize;
    let mut simulated_active_mon: Option<isize> = None;
    for step in 0..10u64 {
        let now = t0 + Duration::from_millis(10_000 + step * 250);
        let dec = reconcile_foreground_game_poll(
            MonitorMode::ActiveGame,
            AudioMode::GameOnly,
            &configured_game_exes,
            now,
            ForegroundFocusSample::EligibleGame(game_a.clone()),
            simulated_active_mon,
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        if dec.rebuild_epoch {
            rebuild_count_a += 1;
            simulated_active_mon = Some(game_a.hmonitor_raw);
            let resolved = resolve_epoch_game_audio_target(
                tracker.pinned_exe_stem(),
                &mut active_id,
                tracker.accepted_game().map(|g| g.identity()).as_ref(),
                tracker.last_seen_eligible(),
                |pid, ct| (pid, ct) == (game_a.pid, game_a.create_time_100ns),
            );
            assert_eq!(
                resolved
                    .game_target
                    .as_ref()
                    .map(|t| (t.pid, t.exe_stem.as_str())),
                Some((game_a.pid, "game_a"))
            );
        }
    }
    assert_eq!(
        rebuild_count_a, 1,
        "Pinned game_a launch must trigger exactly 1 clean epoch build across 10 polls"
    );

    // 3. Clean recovery B: user clicks `Clear Pinned Game` while `game_b` (in `game_exes`) is foreground:
    assert!(tracker.clear_pin());
    active_id = None;
    simulated_active_mon = None;
    let mut rebuild_count_b = 0usize;
    for step in 0..10u64 {
        let now = t0 + Duration::from_millis(15_000 + step * 250);
        let dec = reconcile_foreground_game_poll(
            MonitorMode::ActiveGame,
            AudioMode::GameOnly,
            &configured_game_exes,
            now,
            ForegroundFocusSample::EligibleGame(game_b.clone()),
            simulated_active_mon,
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        if dec.rebuild_epoch {
            rebuild_count_b += 1;
            simulated_active_mon = Some(game_b.hmonitor_raw);
            let resolved = resolve_epoch_game_audio_target(
                tracker.pinned_exe_stem(),
                &mut active_id,
                tracker.accepted_game().map(|g| g.identity()).as_ref(),
                tracker.last_seen_eligible(),
                |pid, ct| (pid, ct) == (game_b.pid, game_b.create_time_100ns),
            );
            assert_eq!(
                resolved
                    .game_target
                    .as_ref()
                    .map(|t| (t.pid, t.exe_stem.as_str())),
                Some((game_b.pid, "game_b"))
            );
        }
    }
    assert_eq!(
        rebuild_count_b, 1,
        "Clearing pin must accept game_b cleanly once without thrashing"
    );
}

// ============================================================================
// Review-4 Fix #2 (P1): Do NOT reset recovery_attempt before end-to-end audio/AAC health is confirmed
// ============================================================================
#[test]
fn regression_r4_2_persistent_encoder_failed_escalates_to_faulted_and_healthy_or_muted_runs_reset_recovery()
 {
    let t0 = Instant::now();
    let mut recovery_attempt: u32 = 0;
    let mut retry_after: Option<Instant> = None;
    let mut current_phase = RuntimePhase::Starting;
    let mut last_error: Option<String> = None;

    // 1. Persistent `AudioControlEvent::EncoderFailed` firing 400 ms into each rebuilt epoch
    // (AFTER video IDR and AFTER first AAC packet, but BEFORE `EPOCH_HEALTH_STABILITY_WINDOW` = 2.5s!):
    for expected_attempt in 1..=8u32 {
        let ep = expected_attempt as u64;
        let ep_start = t0 + Duration::from_secs(ep * 10);
        let mut health = EpochHealthGate::new(ep, AudioMode::IncludeAll, ep_start);

        // Video pipeline built & received IDR at +20 ms; audio opened at +25 ms; 1st AAC frame at +40 ms:
        health.on_video_idr(ep, ep_start + Duration::from_millis(20));
        health.on_audio_epoch_format(
            ep,
            EffectiveAudioRoute::IncludingAllExcludingSelf,
            ep_start + Duration::from_millis(25),
        );
        health.on_audio_packet(ep, ep_start + Duration::from_millis(40));

        // At +350 ms (< 2.5s stability window), health gate MUST NOT reset `recovery_attempt`!
        assert!(
            !health.check_ready_to_reset_recovery(ep_start + Duration::from_millis(350)),
            "EpochHealthGate must not reset recovery_attempt before stability window completes"
        );

        // At +400 ms, runtime AAC `EncoderFailed` fires:
        health.on_error(ep);
        assert!(
            !health.check_ready_to_reset_recovery(ep_start + Duration::from_secs(5)),
            "Failed epoch must never reset recovery_attempt even if queried later"
        );
        schedule_pipeline_recovery(
            "Audio encoder failure: AAC runtime encoding failed".to_string(),
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
        );

        assert_eq!(
            recovery_attempt, expected_attempt,
            "recovery_attempt must increment monotonically without premature reset"
        );
        if expected_attempt < 8 {
            assert!(matches!(
                current_phase,
                RuntimePhase::Recovering { attempt, .. } if attempt == expected_attempt
            ));
        } else {
            assert!(
                matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("AAC runtime encoding failed")),
                "8th persistent EncoderFailed must transition cleanly to RuntimePhase::Faulted; got {current_phase:?}"
            );
        }
    }

    // 2. Explicit user action (`ApplyConfig` / `RefreshDisplays` / `Resume` / `ClearPinnedGame`) resets out of `Faulted`:
    reset_phase_for_retry(
        &mut current_phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
    );
    assert_eq!(recovery_attempt, 0);
    assert_eq!(current_phase, RuntimePhase::Starting);
    assert!(last_error.is_none());

    // 3. Active audio route (`IncludingAllExcludingSelf`) with transient prior failures (`recovery_attempt = 3`):
    //    - Does NOT reset if zero AAC packets arrived (even after >3s of healthy video IDR).
    //    - DOES reset to `0` once AAC packets arrive AND survive `EPOCH_HEALTH_STABILITY_WINDOW`!
    recovery_attempt = 3;
    let ep_active = 20u64;
    let t_active = t0 + Duration::from_secs(200);
    let mut gate_active = EpochHealthGate::new(ep_active, AudioMode::IncludeAll, t_active);
    gate_active.on_video_idr(ep_active, t_active + Duration::from_millis(30));
    gate_active.on_audio_epoch_format(
        ep_active,
        EffectiveAudioRoute::IncludingAllExcludingSelf,
        t_active + Duration::from_millis(35),
    );
    assert!(
        !gate_active.check_ready_to_reset_recovery(t_active + Duration::from_secs(4)),
        "Active audio route without any encoded AAC packet must not reset recovery_attempt"
    );
    assert_eq!(recovery_attempt, 3);

    let first_aac_t = t_active + Duration::from_millis(100);
    gate_active.on_audio_packet(ep_active, first_aac_t);
    assert!(
        !gate_active.check_ready_to_reset_recovery(first_aac_t + Duration::from_millis(1000)),
        "Must wait full EPOCH_HEALTH_STABILITY_WINDOW after first AAC packet"
    );
    assert!(
        gate_active.check_ready_to_reset_recovery(
            first_aac_t + EPOCH_HEALTH_STABILITY_WINDOW + Duration::from_millis(10)
        ),
        "Sustained healthy video + AAC run must authorize recovery_attempt = 0 reset"
    );
    recovery_attempt = 0;
    assert_eq!(recovery_attempt, 0);
    // Fires strictly once per epoch:
    assert!(!gate_active.check_ready_to_reset_recovery(first_aac_t + Duration::from_secs(10)));

    // 4. Intentionally disabled / fail-closed muted states (`VideoOnly`, `WaitingForPinnedGame`, `MutedExclusionUnavailable`)
    //    do NOT block healthy video-only recovery reset even with zero live WASAPI packets:
    let t_vo = t0 + Duration::from_secs(300);
    let mut gate_video_only = EpochHealthGate::new(21, AudioMode::VideoOnly, t_vo);
    gate_video_only.on_video_idr(21, t_vo + Duration::from_millis(20));
    assert!(!gate_video_only.check_ready_to_reset_recovery(t_vo + Duration::from_millis(500)));
    assert!(gate_video_only.check_ready_to_reset_recovery(
        t_vo + Duration::from_millis(20) + EPOCH_HEALTH_STABILITY_WINDOW
    ));

    let t_pin = t0 + Duration::from_secs(320);
    let mut gate_pinned_muted = EpochHealthGate::new(22, AudioMode::GameOnly, t_pin);
    gate_pinned_muted.on_video_idr(22, t_pin + Duration::from_millis(20));
    gate_pinned_muted.on_audio_epoch_format(
        22,
        EffectiveAudioRoute::WaitingForPinnedGame {
            pinned_stem: "game_a".to_string(),
        },
        t_pin + Duration::from_millis(30),
    );
    assert!(gate_pinned_muted.check_ready_to_reset_recovery(
        t_pin + Duration::from_millis(30) + EPOCH_HEALTH_STABILITY_WINDOW
    ));

    let t_disc_muted = t0 + Duration::from_secs(340);
    let mut gate_excl_muted = EpochHealthGate::new(23, AudioMode::ExcludeDiscord, t_disc_muted);
    gate_excl_muted.on_video_idr(23, t_disc_muted + Duration::from_millis(20));
    gate_excl_muted.on_audio_epoch_format(
        23,
        EffectiveAudioRoute::MutedExclusionUnavailable {
            reason: "Discord not running".to_string(),
        },
        t_disc_muted + Duration::from_millis(30),
    );
    assert!(gate_excl_muted.check_ready_to_reset_recovery(
        t_disc_muted + Duration::from_millis(30) + EPOCH_HEALTH_STABILITY_WINDOW
    ));
}

// ============================================================================
// Review-5 Fix #1 (P1): Unpinning clears accepted_game & blocks non-game_exes apps
// ============================================================================
#[test]
fn regression_r5_1_unpinning_clears_accepted_game_and_blocks_non_game_exes_while_allowing_listed_game()
 {
    let configured_game_exes = vec!["eldenring".to_string()];
    let unlisted_pinned = EligibleGameWindow {
        hwnd_raw: 0x6100,
        pid: 9100,
        create_time_100ns: 133_610_000_111,
        exe_stem: "indiegame".to_string(), // NOT in `configured_game_exes`!
        game_name: "indiegame".to_string(),
        hmonitor_raw: 201,
    };
    let listed_game = EligibleGameWindow {
        hwnd_raw: 0x6200,
        pid: 9200,
        create_time_100ns: 133_620_000_222,
        exe_stem: "eldenring".to_string(), // Listed in `configured_game_exes`!
        game_name: "eldenring".to_string(),
        hmonitor_raw: 201,
    };

    let rb = Mutex::new(ReplayRingBuffer::new(60, 32 * MIB));
    rb.lock().start_new_epoch(1, Some(v_cfg()), None, "Desktop");

    let mut tracker = ActiveGameTracker::new();
    let mut active_id: Option<GameIdentity> = None;
    let mut frozen_unfocused: Option<String> = None;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut last_error = None;
    let t0 = Instant::now();

    // 1. User pins `unlisted_pinned` ("indiegame", outside `game_exes`):
    tracker.set_pinned_exe_stem(Some("indiegame".to_string()));
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0,
        ForegroundFocusSample::EligibleGame(unlisted_pinned.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    let d_pinned = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(800),
        ForegroundFocusSample::EligibleGame(unlisted_pinned.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(d_pinned.rebuild_epoch);
    assert_eq!(tracker.accepted_game(), Some(&unlisted_pinned));
    assert_eq!(active_id, Some(unlisted_pinned.identity()));
    rb.lock().set_current_game_name("indiegame");
    frozen_unfocused = Some("indiegame".to_string());
    let mut current_phase = RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable {
        game_name: "indiegame".to_string(),
    });

    // 2. Unpin via `apply_clear_pinned_game` (`ClearPinnedGame` / `set_pinned_exe_stem(None)`):
    let should_rebuild = apply_clear_pinned_game(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &mut tracker,
        &mut active_id,
        &mut frozen_unfocused,
        &mut current_phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
        &rb,
    );
    assert!(should_rebuild);
    assert!(tracker.pinned_exe_stem().is_none());
    assert!(
        tracker.accepted_game().is_none(),
        "accepted_game MUST be cleared when unpinning!"
    );
    assert!(active_id.is_none());
    assert!(frozen_unfocused.is_none());
    assert_eq!(rb.lock().current_game_name(), "Desktop");
    assert_eq!(current_phase, RuntimePhase::Starting);

    // 3. Keep `unlisted_pinned` ("indiegame", NOT in `game_exes`) in foreground across 10 consecutive 250ms polls:
    //    Must NOT be resumed or captured under either `ActiveGame` OR `Primary` + `GameOnly`!
    for step in 0..10u64 {
        let now = t0 + Duration::from_millis(2_000 + step * 250);
        let dec_ag = reconcile_foreground_game_poll(
            MonitorMode::ActiveGame,
            AudioMode::GameOnly,
            &configured_game_exes,
            now,
            ForegroundFocusSample::EligibleGame(unlisted_pinned.clone()),
            None,
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(
            !dec_ag.rebuild_epoch,
            "Unpinned game outside game_exes must NEVER be accepted in ActiveGame"
        );
        assert!(tracker.accepted_game().is_none());
        assert!(active_id.is_none());

        let dec_pri = reconcile_foreground_game_poll(
            MonitorMode::Primary,
            AudioMode::GameOnly,
            &configured_game_exes,
            now,
            ForegroundFocusSample::EligibleGame(unlisted_pinned.clone()),
            Some(201),
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(!dec_pri.rebuild_epoch);
        assert!(active_id.is_none());
        assert_eq!(rb.lock().current_game_name(), "Desktop");

        let resolved_audio = resolve_epoch_game_audio_target_for_policy(
            tracker.pinned_exe_stem(),
            &configured_game_exes,
            &mut active_id,
            Some(&unlisted_pinned.identity()),
            tracker.last_seen_eligible(),
            |_pid, _ct| true, // `indiegame` is alive, yet excluded by `configured_game_exes`!
        );
        assert!(
            resolved_audio.game_target.is_none(),
            "GameOnly audio must NOT target unpinned app outside game_exes!"
        );
    }

    // 4. Focus `listed_game` ("eldenring", present in `game_exes`): cleanly accepted after 750ms stability!
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_secs(10),
        ForegroundFocusSample::EligibleGame(listed_game.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    let d_listed = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(10_800),
        ForegroundFocusSample::EligibleGame(listed_game.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(d_listed.rebuild_epoch);
    assert_eq!(tracker.accepted_game(), Some(&listed_game));
    let resolved_listed = resolve_epoch_game_audio_target_for_policy(
        tracker.pinned_exe_stem(),
        &configured_game_exes,
        &mut active_id,
        tracker.accepted_game().map(|g| g.identity()).as_ref(),
        tracker.last_seen_eligible(),
        |pid, ct| (pid, ct) == (listed_game.pid, listed_game.create_time_100ns),
    );
    assert_eq!(
        resolved_listed
            .game_target
            .as_ref()
            .map(|t| (t.pid, t.exe_stem.as_str())),
        Some((listed_game.pid, "eldenring"))
    );

    // Direct `set_pinned_exe_stem(None)` also clears `accepted_game` immediately:
    tracker.set_pinned_exe_stem(None);
    assert!(tracker.accepted_game().is_none());
}

fn make_test_display(
    hmon: isize,
    gdi: &str,
    path: &str,
    rect: (i32, i32, i32, i32),
    hz_num: u32,
    primary: bool,
    hdr_active: bool,
) -> DisplayCandidate {
    DisplayCandidate {
        hmonitor_raw: hmon,
        gdi_name: gdi.to_string(),
        friendly_name: "TestPanel".to_string(),
        device_path: path.to_string(),
        rect: RECT {
            left: rect.0,
            top: rect.1,
            right: rect.2,
            bottom: rect.3,
        },
        width: (rect.2 - rect.0) as u32,
        height: (rect.3 - rect.1) as u32,
        refresh_num: hz_num,
        refresh_den: 1,
        is_primary: primary,
        adapter_luid: LUID {
            LowPart: 81714,
            HighPart: 0,
        },
        target_id: hmon as u32,
        hdr_capable: true,
        hdr_active,
        hdr_profile: None,
    }
}

// ============================================================================
// Review-5 Fix #2 (P1): Separate automatic WM_DISPLAYCHANGE from manual RefreshDisplays
// ============================================================================
#[test]
fn regression_r5_2_automatic_wm_displaychange_vs_manual_refresh_displays() {
    let mon_primary = make_test_display(
        1,
        r"\\.\DISPLAY1",
        r"\\?\DISPLAY#MSI6CD7#UID4355",
        (0, 0, 2560, 1440),
        500,
        true,
        false,
    );
    let mon_secondary = make_test_display(
        2,
        r"\\.\DISPLAY2",
        r"\\?\DISPLAY#SAM71DA#UID4357",
        (-1920, 113, 0, 1193),
        165,
        false,
        false,
    );

    let mut displays = vec![mon_primary.clone(), mon_secondary.clone()];
    let swapped_identical = vec![mon_secondary.clone(), mon_primary.clone()];
    assert!(display_topology_matches(&displays, &swapped_identical));

    // Seed buffered GOPs in ring buffer so we verify zero wipe when `force_rebuild == false`:
    let mut rb = ReplayRingBuffer::new(60, 32 * MIB);
    rb.start_new_epoch(1, Some(v_cfg()), None, "eldenring");
    assert!(rb.push_video_packet_epoch(1, pkt(30_000, 0.0, 0.5, true)));
    assert!(rb.push_video_packet_epoch(1, pkt(15_000, 0.5, 0.5, false)));
    assert_eq!(rb.gop_count(), 1);

    // 1. Automatic `WM_DISPLAYCHANGE` (`manual = false`) with IDENTICAL topology:
    //    Complete no-op (zero rebuild, zero ring wipe, `recovery_attempt` & `Faulted` untouched)!
    let mut phase = RuntimePhase::Ready;
    let mut recovery_attempt = 5u32;
    let mut retry_after = Some(Instant::now() + Duration::from_secs(4));
    let mut last_error = Some("prior transient warning".to_string());

    let out_noop = reconcile_display_refresh(
        false,
        &mut displays,
        swapped_identical.clone(),
        Some(&mon_primary),
        &mut phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
    );
    assert!(!out_noop.topology_changed);
    assert!(!out_noop.force_rebuild);
    assert_eq!(recovery_attempt, 5);
    assert!(retry_after.is_some());
    assert!(last_error.is_some());
    assert_eq!(phase, RuntimePhase::Ready);
    assert_eq!(rb.gop_count(), 1);

    // Automatic `WM_DISPLAYCHANGE` with identical topology while `Faulted`: keeps `Faulted` untouched!
    let mut faulted_phase = RuntimePhase::Faulted("Audio encoder failure: AAC".to_string());
    let mut faulted_attempts = 8u32;
    let out_faulted_noop = reconcile_display_refresh(
        false,
        &mut displays,
        swapped_identical,
        None,
        &mut faulted_phase,
        &mut faulted_attempts,
        &mut retry_after,
        &mut last_error,
    );
    assert!(!out_faulted_noop.topology_changed);
    assert!(!out_faulted_noop.force_rebuild);
    assert_eq!(faulted_attempts, 8);
    assert!(matches!(faulted_phase, RuntimePhase::Faulted(_)));

    // 2. Automatic `WM_DISPLAYCHANGE` (`manual = false`) with ACTUAL topology change (e.g. primary switched to 1920x1080 @ 240 Hz):
    let mon_primary_resized = make_test_display(
        1,
        r"\\.\DISPLAY1",
        r"\\?\DISPLAY#MSI6CD7#UID4355",
        (0, 0, 1920, 1080),
        240,
        true,
        true,
    );
    let changed_topology = vec![mon_primary_resized.clone(), mon_secondary.clone()];

    // 2a. When healthy (`Ready`), automatic topology change rebuilds for new geometry WITHOUT resetting `recovery_attempt`:
    let out_auto_changed = reconcile_display_refresh(
        false,
        &mut displays,
        changed_topology.clone(),
        Some(&mon_primary),
        &mut phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
    );
    assert!(out_auto_changed.topology_changed);
    assert!(out_auto_changed.force_rebuild);
    assert_eq!(
        recovery_attempt, 5,
        "Automatic WM_DISPLAYCHANGE must NOT reset recovery_attempt!"
    );

    // 2b. When `RuntimePhase::Faulted` (e.g. persistent AAC failure), even a real automatic `WM_DISPLAYCHANGE`
    //     MUST NOT clear `Faulted` or reset `recovery_attempt`!
    let mut displays_before_fault_change = vec![mon_primary.clone(), mon_secondary.clone()];
    let out_faulted_changed = reconcile_display_refresh(
        false,
        &mut displays_before_fault_change,
        changed_topology.clone(),
        None,
        &mut faulted_phase,
        &mut faulted_attempts,
        &mut retry_after,
        &mut last_error,
    );
    assert!(out_faulted_changed.topology_changed);
    assert!(
        !out_faulted_changed.force_rebuild,
        "Automatic WM_DISPLAYCHANGE must not bypass RuntimePhase::Faulted"
    );
    assert_eq!(faulted_attempts, 8);
    assert!(matches!(faulted_phase, RuntimePhase::Faulted(_)));

    // 3. Manual user `RefreshDisplays` (`manual = true`):
    //    Rebuilds, resets `recovery_attempt = 0`, and cleanly exits `RuntimePhase::Faulted`!
    let out_manual = reconcile_display_refresh(
        true,
        &mut displays_before_fault_change,
        changed_topology,
        None,
        &mut faulted_phase,
        &mut faulted_attempts,
        &mut retry_after,
        &mut last_error,
    );
    assert!(out_manual.force_rebuild);
    assert_eq!(faulted_attempts, 0);
    assert!(retry_after.is_none());
    assert!(last_error.is_none());
    assert_eq!(faulted_phase, RuntimePhase::Starting);
}

// ============================================================================
// Review-6 Fix (P1): Single-pass .exe normalization prevents `game.exe.exe` spoofing `game.exe`
// ============================================================================
#[test]
fn regression_r6_single_pass_exe_normalization_rejects_double_exe_spoofing_and_distinguishes_entries()
 {
    let stem_real_lower = normalize_process_exe_stem(r"C:\Games\game.exe");
    let stem_real_upper = normalize_process_exe_stem(r"C:\Games\GAME.EXE");
    let stem_double_lower = normalize_process_exe_stem(r"C:\Spoof\game.exe.exe");
    let stem_double_upper = normalize_process_exe_stem(r"C:\Spoof\GAME.EXE.EXE");
    let stem_triple = normalize_process_exe_stem(r"C:\Spoof\game.exe.exe.exe");

    assert_eq!(stem_real_lower, "game");
    assert_eq!(stem_real_upper, "GAME");
    assert_eq!(stem_double_lower, "game.exe");
    assert_eq!(stem_double_upper, "GAME.EXE");
    assert_eq!(stem_triple, "game.exe.exe");

    // Verify `explorer.exe.exe` (`exe_stem == "explorer.exe"`) does NOT spoof `explorer.exe` (`"explorer"`):
    assert!(is_non_game_process_stem(&normalize_process_exe_stem(
        r"C:\Windows\explorer.exe"
    )));
    assert!(!is_non_game_process_stem(&normalize_process_exe_stem(
        r"C:\Temp\explorer.exe.exe"
    )));

    // ------------------------------------------------------------------------
    // 1. `game_exes = ["game.exe"]`: accepts `game.exe` & `GAME.EXE`, strictly REJECTS `game.exe.exe`
    //    both directly AND after `FlashClipConfig::validate_and_normalize()` / TOML round-trip,
    //    AND after `ClearPinnedGame` / unpinning in `ActiveGame` and `GameOnly`!
    // ------------------------------------------------------------------------
    let raw_allow_single = vec!["game.exe".to_string()];
    assert!(is_exe_eligible_for_policy(
        &stem_real_lower,
        None,
        &raw_allow_single
    ));
    assert!(is_exe_eligible_for_policy(
        &stem_real_upper,
        None,
        &raw_allow_single
    ));
    assert!(
        !is_exe_eligible_for_policy(&stem_double_lower, None, &raw_allow_single),
        "game.exe.exe MUST NOT match allowlist ['game.exe']!"
    );
    assert!(!is_exe_eligible_for_policy(
        &stem_double_upper,
        None,
        &raw_allow_single
    ));

    let mut cfg_single = FlashClipConfig {
        game_exes: vec!["game.exe".to_string()],
        ..Default::default()
    };
    cfg_single.validate_and_normalize().unwrap();
    cfg_single.validate_and_normalize().unwrap(); // Idempotence check across repeated validations!
    let serialized_single = toml::to_string_pretty(&cfg_single).unwrap();
    let (cfg_single_reloaded, _) =
        FlashClipConfig::parse_and_migrate_str(&serialized_single).unwrap();

    assert!(is_exe_eligible_for_policy(
        &stem_real_lower,
        None,
        &cfg_single_reloaded.game_exes
    ));
    assert!(is_exe_eligible_for_policy(
        &stem_real_upper,
        None,
        &cfg_single_reloaded.game_exes
    ));
    assert!(
        !is_exe_eligible_for_policy(&stem_double_lower, None, &cfg_single_reloaded.game_exes),
        "Validated config ['game.exe'] MUST reject process game.exe.exe!"
    );

    // Full Pin -> Unpin (`ClearPinnedGame`) lifecycle in `ActiveGame` + `GameOnly`:
    let win_double_exe = EligibleGameWindow {
        hwnd_raw: 0x7100,
        pid: 10100,
        create_time_100ns: 133_710_000_111,
        exe_stem: stem_double_lower.clone(), // "game.exe" (from `game.exe.exe`)
        game_name: "game.exe".to_string(),
        hmonitor_raw: 301,
    };
    let win_real_exe = EligibleGameWindow {
        hwnd_raw: 0x7200,
        pid: 10200,
        create_time_100ns: 133_720_000_222,
        exe_stem: stem_real_lower.clone(), // "game" (from `game.exe`)
        game_name: "game".to_string(),
        hmonitor_raw: 301,
    };

    let rb = Mutex::new(ReplayRingBuffer::new(60, 32 * MIB));
    rb.lock().start_new_epoch(1, Some(v_cfg()), None, "Desktop");
    let mut tracker = ActiveGameTracker::new();
    let mut active_id: Option<GameIdentity> = None;
    let mut frozen_unfocused: Option<String> = None;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut last_error = None;
    let t0 = Instant::now();

    // User pins `game.exe.exe` (`set_pinned_normalized_stem` as used by `pin_last_seen_or_foreground`):
    tracker.set_pinned_normalized_stem(Some(win_double_exe.exe_stem.clone()));
    assert_eq!(tracker.pinned_exe_stem(), Some("game.exe"));
    // While `game.exe.exe` is pinned, `game.exe` (`exe_stem == "game"`) does NOT match the pin!
    assert!(!is_exe_eligible_for_policy(
        &win_real_exe.exe_stem,
        tracker.pinned_exe_stem(),
        &cfg_single_reloaded.game_exes
    ));

    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &cfg_single_reloaded.game_exes,
        t0,
        ForegroundFocusSample::EligibleGame(win_double_exe.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    let d_pin_acc = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &cfg_single_reloaded.game_exes,
        t0 + Duration::from_millis(800),
        ForegroundFocusSample::EligibleGame(win_double_exe.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(d_pin_acc.rebuild_epoch);
    assert_eq!(tracker.accepted_game(), Some(&win_double_exe));

    // Now unpin (`ClearPinnedGame` / `apply_clear_pinned_game`):
    let mut current_phase = RuntimePhase::Ready;
    assert!(apply_clear_pinned_game(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &mut tracker,
        &mut active_id,
        &mut frozen_unfocused,
        &mut current_phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
        &rb,
    ));
    assert!(tracker.pinned_exe_stem().is_none());
    assert!(tracker.accepted_game().is_none());

    // Keep `game.exe.exe` in foreground across 10 consecutive 250ms polls after unpinning:
    // MUST be strictly rejected in both `ActiveGame` AND `Primary` + `GameOnly`!
    for step in 0..10u64 {
        let now = t0 + Duration::from_millis(2_000 + step * 250);
        let dec_ag = reconcile_foreground_game_poll(
            MonitorMode::ActiveGame,
            AudioMode::GameOnly,
            &cfg_single_reloaded.game_exes,
            now,
            ForegroundFocusSample::EligibleGame(win_double_exe.clone()),
            None,
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(
            !dec_ag.rebuild_epoch,
            "After unpinning, game.exe.exe MUST NOT match game_exes=['game.exe'] in ActiveGame!"
        );
        assert!(tracker.accepted_game().is_none());

        let dec_pri = reconcile_foreground_game_poll(
            MonitorMode::Primary,
            AudioMode::GameOnly,
            &cfg_single_reloaded.game_exes,
            now,
            ForegroundFocusSample::EligibleGame(win_double_exe.clone()),
            Some(301),
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(
            !dec_pri.rebuild_epoch,
            "After unpinning, game.exe.exe MUST NOT retarget GameOnly audio when game_exes=['game.exe']!"
        );
        assert!(active_id.is_none());

        let resolved_audio = resolve_epoch_game_audio_target_for_policy(
            tracker.pinned_exe_stem(),
            &cfg_single_reloaded.game_exes,
            &mut active_id,
            Some(&win_double_exe.identity()),
            tracker.last_seen_eligible(),
            |_pid, _ct| true,
        );
        assert!(
            resolved_audio.game_target.is_none(),
            "GameOnly audio target MUST reject game.exe.exe when only game.exe is in game_exes!"
        );
    }

    // Meanwhile real `game.exe` IS cleanly accepted after unpinning:
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &cfg_single_reloaded.game_exes,
        t0 + Duration::from_secs(10),
        ForegroundFocusSample::EligibleGame(win_real_exe.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    let d_real_acc = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &cfg_single_reloaded.game_exes,
        t0 + Duration::from_millis(10_800),
        ForegroundFocusSample::EligibleGame(win_real_exe.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(d_real_acc.rebuild_epoch);
    assert_eq!(tracker.accepted_game(), Some(&win_real_exe));

    // ------------------------------------------------------------------------
    // 2. `game_exes = ["game.exe.exe"]`: accepts `game.exe.exe` & `GAME.EXE.EXE`,
    //    strictly REJECTS `game.exe` and `game.exe.exe.exe` (including across repeated validations & TOML round-trip)!
    // ------------------------------------------------------------------------
    let mut cfg_double = FlashClipConfig {
        game_exes: vec!["game.exe.exe".to_string()],
        ..Default::default()
    };
    cfg_double.validate_and_normalize().unwrap();
    cfg_double.validate_and_normalize().unwrap(); // Must NOT collapse `game.exe.exe` -> `game.exe`!
    assert_eq!(cfg_double.game_exes, vec!["game.exe.exe".to_string()]);

    let serialized_double = toml::to_string_pretty(&cfg_double).unwrap();
    let (cfg_double_reloaded, _) =
        FlashClipConfig::parse_and_migrate_str(&serialized_double).unwrap();
    assert_eq!(
        cfg_double_reloaded.game_exes,
        vec!["game.exe.exe".to_string()]
    );

    assert!(is_exe_eligible_for_policy(
        &stem_double_lower,
        None,
        &cfg_double_reloaded.game_exes
    ));
    assert!(is_exe_eligible_for_policy(
        &stem_double_upper,
        None,
        &cfg_double_reloaded.game_exes
    ));
    assert!(
        !is_exe_eligible_for_policy(&stem_real_lower, None, &cfg_double_reloaded.game_exes),
        "game_exes=['game.exe.exe'] MUST reject single-extension game.exe!"
    );
    assert!(
        !is_exe_eligible_for_policy(&stem_triple, None, &cfg_double_reloaded.game_exes),
        "game_exes=['game.exe.exe'] MUST reject triple-extension game.exe.exe.exe!"
    );

    // ------------------------------------------------------------------------
    // 3. Bare `"game"` entry in `game_exes`: matches `"game.exe"` / `"GAME.EXE"` and rejects `"game.exe.exe"`
    // ------------------------------------------------------------------------
    let raw_bare = vec!["game".to_string()];
    assert!(is_exe_eligible_for_policy(
        &stem_real_lower,
        None,
        &raw_bare
    ));
    assert!(is_exe_eligible_for_policy(
        &stem_real_upper,
        None,
        &raw_bare
    ));
    assert!(
        !is_exe_eligible_for_policy(&stem_double_lower, None, &raw_bare),
        "Bare 'game' in game_exes MUST reject 'game.exe.exe'!"
    );

    let mut cfg_bare = FlashClipConfig {
        game_exes: vec!["game".to_string()],
        ..Default::default()
    };
    cfg_bare.validate_and_normalize().unwrap();
    assert_eq!(cfg_bare.game_exes, vec!["game.exe".to_string()]);
    assert!(is_exe_eligible_for_policy(
        &stem_real_lower,
        None,
        &cfg_bare.game_exes
    ));
    assert!(is_exe_eligible_for_policy(
        &stem_real_upper,
        None,
        &cfg_bare.game_exes
    ));
    assert!(!is_exe_eligible_for_policy(
        &stem_double_lower,
        None,
        &cfg_bare.game_exes
    ));
}

#[test]
fn hdr_white_slider_changes_active_display_fingerprint() {
    use flashclip::color::HdrProfile;
    let mut panel = make_test_display(1, "GDI", "PANEL", (0, 0, 2560, 1440), 500, true, true);
    panel.hdr_profile = HdrProfile::new(1000., 2000);
    let mut changed = panel.clone();
    changed.hdr_profile = HdrProfile::new(1000., 2500);
    assert!(!panel.same_topology_fingerprint(&changed));
    changed.hdr_profile = None;
    assert!(!panel.same_topology_fingerprint(&changed));
}
