use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use windows::Win32::Foundation::{LPARAM, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{IDCANCEL, SendMessageW, WM_COMMAND, WM_DPICHANGED};

use flashclip::CaptureEngine;
use flashclip::audio::{
    AudioCaptureController, AudioControlEvent, AudioPacketMsg, AudioWorkerCmd, MicSessionSpec,
};
use flashclip::budget::{MIB, SystemMemorySnapshot};
use flashclip::config::{AudioMode, FlashClipConfig, HOTKEY_ID_MIC_MUTE};
use flashclip::control_window::{ControlWindow, HotkeyBindings};
use flashclip::ring_buffer::{EncodedPacket, HNS_PER_SEC, ReplayRingBuffer, VideoCodecConfig};
use flashclip::runtime::{
    EffectiveMicStatus, PauseReason, PrivacyClipboardGate, RuntimePhase, SupervisorCmd,
    active_mf_guard_count,
};
use flashclip::settings::{
    SettingsChangeImpact, SettingsUiEvent, SettingsWindow, classify_settings_change_impact,
    evaluate_settings_draft, scale_dpi_px,
};
use flashclip::startup::{
    IdleTransition, SingleInstanceGuard, StartupSyncOutcome, compute_wrap_safe_idle_ms,
    delete_hkcu_test_subkey, evaluate_idle_auto_pause, format_startup_run_command,
    is_owned_startup_command, read_hkcu_sz_value, sync_startup_registration_in_subkey,
};

struct TestSubkeyCleanup(String);

impl Drop for TestSubkeyCleanup {
    fn drop(&mut self) {
        let _ = delete_hkcu_test_subkey(&self.0);
    }
}

#[test]
fn test_startup_registry_spaces_moved_portable_exe_and_foreign_value_protection() {
    let subkey = format!(
        r"Software\FlashClip_Test_{}_Startup",
        std::process::id()
    );
    let _cleanup = TestSubkeyCleanup(subkey.clone());
    let _ = delete_hkcu_test_subkey(&subkey);

    let exe_v1 = Path::new(r"C:\Program Files\My Portable Games\FlashClip Dir\flashclip.exe");
    let exe_v2_moved = Path::new(r"D:\Games\Tools With Spaces\flashclip.exe");

    let cmd_v1 = format_startup_run_command(exe_v1).unwrap();
    assert_eq!(
        cmd_v1,
        r#""C:\Program Files\My Portable Games\FlashClip Dir\flashclip.exe" --tray"#
    );
    assert!(is_owned_startup_command(&cmd_v1, "flashclip"));
    assert!(!is_owned_startup_command(
        r#""C:\Program Files\OtherApp\flashclip.exe.exe" --tray"#,
        "flashclip"
    ));

    // 1. Off when absent -> DisabledNotPresent:
    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", false, exe_v1, "flashclip")
            .unwrap(),
        StartupSyncOutcome::DisabledNotPresent
    );

    // 2. Enable -> writes & verifies via read-back:
    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, exe_v1, "flashclip")
            .unwrap(),
        StartupSyncOutcome::EnabledVerified {
            command: cmd_v1.clone(),
            updated_moved_exe: false,
        }
    );
    assert_eq!(
        read_hkcu_sz_value(&subkey, "FlashClip").unwrap().as_deref(),
        Some(cmd_v1.as_str())
    );

    // 3. Enable again at same path -> AlreadyUpToDate:
    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, exe_v1, "flashclip")
            .unwrap(),
        StartupSyncOutcome::AlreadyUpToDate { command: cmd_v1 }
    );

    // 4. Portable EXE moved to a new directory -> automatically updates path & verifies read-back!
    let cmd_v2 = format_startup_run_command(exe_v2_moved).unwrap();
    assert_eq!(
        sync_startup_registration_in_subkey(
            &subkey,
            "FlashClip",
            true,
            exe_v2_moved,
            "flashclip"
        )
        .unwrap(),
        StartupSyncOutcome::EnabledVerified {
            command: cmd_v2.clone(),
            updated_moved_exe: true,
        }
    );
    assert_eq!(
        read_hkcu_sz_value(&subkey, "FlashClip").unwrap().as_deref(),
        Some(cmd_v2.as_str())
    );

    // 5. Disable -> removes owned value cleanly:
    assert_eq!(
        sync_startup_registration_in_subkey(
            &subkey,
            "FlashClip",
            false,
            exe_v2_moved,
            "flashclip"
        )
        .unwrap(),
        StartupSyncOutcome::RemovedOwnedValue
    );
    assert_eq!(read_hkcu_sz_value(&subkey, "FlashClip").unwrap(), None);

    // 6. Foreign value protection: write a third-party executable path and verify FlashClip refuses to overwrite or delete it!
    let foreign_exe = Path::new(r"C:\OtherVendor\other_tool.exe");
    let foreign_cmd = format_startup_run_command(foreign_exe).unwrap();
    let _ = sync_startup_registration_in_subkey(
        &subkey,
        "FlashClip",
        true,
        foreign_exe,
        "other_tool",
    )
    .unwrap();

    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", false, exe_v1, "flashclip")
            .unwrap(),
        StartupSyncOutcome::SkippedForeignValue {
            existing: foreign_cmd.clone()
        }
    );
    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, exe_v1, "flashclip")
            .unwrap(),
        StartupSyncOutcome::SkippedForeignValue {
            existing: foreign_cmd.clone()
        }
    );
    assert_eq!(
        read_hkcu_sz_value(&subkey, "FlashClip").unwrap().as_deref(),
        Some(foreign_cmd.as_str())
    );
}

#[test]
fn test_single_instance_mutex_and_wrap_safe_idle_gamepad_veto() {
    let mutex_name = format!(r"Local\FlashClip_TestMutex_{}", std::process::id());
    let g1 = SingleInstanceGuard::try_acquire_named(&mutex_name)
        .unwrap()
        .expect("First session instance should acquire mutex");

    // Second concurrent attempt in the same session must return `Ok(None)`:
    let g2 = SingleInstanceGuard::try_acquire_named(&mutex_name).unwrap();
    assert!(g2.is_none(), "Second instance must detect existing session instance");

    // Dropping the first guard immediately allows a new instance to start:
    drop(g1);
    let g3 = SingleInstanceGuard::try_acquire_named(&mutex_name)
        .unwrap()
        .expect("Re-acquiring after drop should succeed");
    drop(g3);

    // 49.7-day 32-bit `GetTickCount` wraparound safety (`0xFFFF_EA00` -> `0x0004_7E40` = 300,096 ms = >5 min):
    let elapsed_wrapped = compute_wrap_safe_idle_ms(0x0004_7E40, 0xFFFF_EA00);
    assert_eq!(elapsed_wrapped, 300_096);

    // Normal desktop idle >= 5 min enters IdlePause:
    assert_eq!(
        evaluate_idle_auto_pause(5, elapsed_wrapped, false, false, false),
        IdleTransition::EnterIdlePause
    );

    // Gamepad / controller play veto: even after 60 minutes of zero keyboard/mouse `GetLastInputInfo`,
    // an active eligible game strictly vetoes idle auto-pause!
    assert_eq!(
        evaluate_idle_auto_pause(5, 60 * 60_000, false, false, true),
        IdleTransition::NoChange
    );
    // And if already idle-paused, launching/focusing an eligible game immediately exits idle pause:
    assert_eq!(
        evaluate_idle_auto_pause(5, 60 * 60_000, true, false, true),
        IdleTransition::ExitIdlePause
    );
    // User input (< 5 min) wakes from idle pause ONLY when not manually hard-paused:
    assert_eq!(
        evaluate_idle_auto_pause(5, 250, true, false, false),
        IdleTransition::ExitIdlePause
    );
    assert_eq!(
        evaluate_idle_auto_pause(5, 250, true, true, false),
        IdleTransition::NoChange
    );
}

#[test]
fn test_manual_pause_survives_session_lock_and_unlock() {
    let cfg = FlashClipConfig {
        audio_mode: AudioMode::VideoOnly,
        ..Default::default()
    };
    let mut engine = CaptureEngine::start(&cfg);

    // 1. User manually pauses buffering:
    engine.send_cmd(SupervisorCmd::Pause(PauseReason::Manual));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if engine.status().phase == RuntimePhase::Paused(PauseReason::Manual) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        engine.status().phase,
        RuntimePhase::Paused(PauseReason::Manual)
    );

    // 2. Windows workstation locks (`SessionLocked`) and later unlocks (`SessionUnlocked`):
    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SessionLocked));
    std::thread::sleep(Duration::from_millis(80));
    engine.send_cmd(SupervisorCmd::Resume(PauseReason::SessionLocked));

    // Wait for supervisor status push and verify capture stays manually paused!
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline2 {
        if engine.status().phase == RuntimePhase::Paused(PauseReason::Manual) {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        engine.status().phase,
        RuntimePhase::Paused(PauseReason::Manual),
        "Manual pause must survive SessionUnlocked without resuming capture!"
    );

    engine.stop_and_join();
}

#[test]
fn test_settings_dpi_window_lifecycle_benign_apply_no_idr_drop_and_mic_privacy_route_reset() {
    // 1. Verify mixed-DPI logical pixel scaling (100% = 96, 150% = 144, 200% = 192):
    assert_eq!(scale_dpi_px(100, 96), 100);
    assert_eq!(scale_dpi_px(100, 144), 150);
    assert_eq!(scale_dpi_px(100, 192), 200);

    let host_mem = SystemMemorySnapshot {
        total_phys_bytes: 16 * 1024 * (MIB as u64),
        avail_phys_bytes: 8 * 1024 * (MIB as u64),
        remaining_commit_bytes: 8 * 1024 * (MIB as u64),
    };

    let active = FlashClipConfig::default();

    // 2. Benign live settings change (`buffer_seconds`, `quick_seconds`, `mic_muted`, `system_gain`, `start_with_windows`)
    // MUST classify as `LiveWithoutRestart` and MUST NOT force an unnecessary IDR wait on `ReplayRingBuffer`:
    let mut benign_draft = active.clone();
    benign_draft.buffer_seconds = 300;
    benign_draft.quick_seconds = 30;
    benign_draft.mic_muted = true;
    benign_draft.system_gain = 1.25;
    benign_draft.start_with_windows = true;

    let eval_benign = evaluate_settings_draft(&active, &benign_draft, host_mem, 0).unwrap();
    assert_eq!(eval_benign.impact, SettingsChangeImpact::LiveWithoutRestart);
    assert_eq!(eval_benign.budget.planned_mib, 617);

    let mut rb = ReplayRingBuffer::new(45, 96 * MIB);
    rb.start_new_epoch(
        1,
        Some(VideoCodecConfig {
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            bitrate_bps: 14_000_000,
            sequence_header: vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28],
        }),
        None,
        "Apex",
    );
    assert!(rb.push_video_packet_epoch(
        1,
        EncodedPacket {
            data: Arc::from(&[0, 0, 0, 1, 0x65, 1, 2, 3][..]),
            pts_hns: 0,
            duration_hns: 166_666,
            is_keyframe: true,
        }
    ));
    assert!(!rb.is_awaiting_clean_idr());

    // Apply live limit resize (45s -> 300s): intermediate delta P-frames MUST continue being admitted with zero IDR drop!
    rb.set_limits_with_hard_cap(
        eval_benign.normalized.buffer_seconds,
        eval_benign.budget.live_target_bytes,
        eval_benign.budget.hard_cap_bytes,
    );
    assert!(!rb.is_awaiting_clean_idr());
    assert!(
        rb.push_video_packet_epoch(
            1,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x41, 9, 9][..]),
                pts_hns: 166_666,
                duration_hns: 166_666,
                is_keyframe: false,
            }
        ),
        "Benign settings apply dropped intermediate P-frame waiting on an unrequested IDR!"
    );

    // 3. Toggling `mic_enabled` (false -> true -> false) MUST be treated as a privacy route change:
    // bumps `PrivacyClipboardGate`, suppresses stale clipboard copies, and classifies as `RestartsCapture { resets_privacy_epoch: true }`!
    let mut mic_on_draft = active.clone();
    mic_on_draft.mic_enabled = true;
    assert!(!active.audio_privacy_route_matches(&mic_on_draft));
    assert_eq!(
        classify_settings_change_impact(&active, &mic_on_draft),
        SettingsChangeImpact::RestartsCapture {
            reasons: vec!["microphone input"],
            resets_privacy_epoch: true,
        }
    );

    let gate = PrivacyClipboardGate::new();
    let rev_before = gate.current_revision();
    assert!(gate.on_audio_config_change(&active, &mic_on_draft));
    assert!(!gate.admits_clipboard_copy(rev_before));
    let rev_mic_on = gate.current_revision();
    assert!(gate.admits_clipboard_copy(rev_mic_on));

    // Turning mic OFF (`true -> false`) bumps privacy revision again so pre-disable mic audio can never auto-copy!
    assert!(gate.on_audio_config_change(&mic_on_draft, &active));
    assert!(!gate.admits_clipboard_copy(rev_mic_on));

    // 4. Native Win32 SettingsWindow lifecycle: repeated creation, 100%/150%/200% `WM_DPICHANGED`, and draft cancellation (`IDCANCEL`):
    let mf_before = active_mf_guard_count();
    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();
    let (set_tx, set_rx) = bounded::<SettingsUiEvent>(16);

    for cycle in 0..3 {
        let win = SettingsWindow::open(
            &active,
            &[],
            &[],
            0,
            set_tx.clone(),
            wake,
            false,
        )
        .unwrap();
        assert!(win.is_alive());

        // Exercise 100% (96), 150% (144), and 200% (192) live DPI relayout:
        for &dpi in &[96u32, 144, 192] {
            let rect = RECT {
                left: 100,
                top: 100,
                right: 100 + scale_dpi_px(630, dpi),
                bottom: 100 + scale_dpi_px(674, dpi),
            };
            let wp = WPARAM(((dpi as usize) << 16) | (dpi as usize));
            let lp = LPARAM((&rect as *const RECT) as isize);
            unsafe {
                let _ = SendMessageW(win.hwnd(), WM_DPICHANGED, Some(wp), Some(lp));
            }
        }

        if cycle == 1 {
            // Simulate user pressing Esc / Cancel (`IDCANCEL`): window destroys itself and emits `WindowClosed` with NO `ApplyRequested`!
            unsafe {
                let _ = SendMessageW(
                    win.hwnd(),
                    WM_COMMAND,
                    Some(WPARAM(IDCANCEL.0 as usize)),
                    Some(LPARAM(0)),
                );
            }
            assert!(!win.is_alive());
        } else {
            drop(win);
        }
    }

    let mut saw_apply = false;
    let mut close_count = 0usize;
    while let Ok(ev) = set_rx.try_recv() {
        match ev {
            SettingsUiEvent::ApplyRequested { .. } => saw_apply = true,
            SettingsUiEvent::WindowClosed => close_count += 1,
        }
    }
    assert!(!saw_apply, "Cancelled SettingsWindow must never emit ApplyRequested");
    assert_eq!(close_count, 3);
    assert_eq!(active_mf_guard_count(), mf_before);
    drop(cw);

    // 5. Rejected `mic_mute_hotkey` rollback in `HotkeyBindings::try_rebind`:
    let (cw_a_tx, _) = bounded(8);
    let (cw_b_tx, _) = bounded(8);
    let win_a = ControlWindow::create(cw_a_tx).unwrap();
    let win_b = ControlWindow::create(cw_b_tx).unwrap();

    // Another app (`win_b`) grabs `Ctrl+Shift+F9` (VK_F9 = 0x78):
    let conflict_mods = MOD_CONTROL | windows::Win32::UI::Input::KeyboardAndMouse::MOD_SHIFT | MOD_NOREPEAT;
    let grabbed = unsafe {
        RegisterHotKey(Some(win_b.hwnd()), HOTKEY_ID_MIC_MUTE, conflict_mods, 0x78).is_ok()
    };
    if grabbed {
        let base_cfg = FlashClipConfig {
            quick_hotkey: "Ctrl+Alt+F7".to_string(),
            full_hotkey: "Ctrl+Alt+F8".to_string(),
            ..Default::default()
        };
        let (mut bindings, warns) = HotkeyBindings::register_initial(win_a.hwnd(), &base_cfg);
        if warns.is_empty() {
            let mut conflict_cfg = base_cfg.clone();
            conflict_cfg.mic_mute_hotkey = "Ctrl+Shift+F9".to_string();
            assert!(
                bindings.try_rebind(&conflict_cfg).is_err(),
                "Conflicting mic_mute_hotkey must be rejected"
            );
            // Verify previous working bindings rolled back intact:
            assert_eq!(bindings.quick_label, "Ctrl+Alt+F7");
            assert_eq!(bindings.full_label, "Ctrl+Alt+F8");
            assert!(bindings.mic_mute_label.is_empty());
        }
        unsafe {
            let _ = UnregisterHotKey(Some(win_b.hwnd()), HOTKEY_ID_MIC_MUTE);
        }
    }

    // 6. Live `AudioCaptureController` microphone closed-by-default & non-stalling disconnect recovery:
    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(128);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    // Start with `mic.enabled = false` (default): must immediately publish `EffectiveMicStatus::Off`:
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 1,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec::default(),
    });
    audio_ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 1,
        origin_qpc_hns: flashclip::timeline::qpc_now_hns(),
    });

    let mut saw_mic_off = false;
    let t_wait = Instant::now() + Duration::from_secs(2);
    while Instant::now() < t_wait && !saw_mic_off {
        for ev in audio_ctrl.drain_control_events() {
            if ev
                == (AudioControlEvent::MicStatusChanged {
                    epoch: 1,
                    status: EffectiveMicStatus::Off,
                })
            {
                saw_mic_off = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_mic_off, "Microphone must report EffectiveMicStatus::Off by default");

    // Simulate a live microphone disconnect on epoch 1 and verify `MicStatusChanged(Unavailable)` arrives
    // WITHOUT terminating AAC packet flow on epoch 1!
    audio_ctrl.send(AudioWorkerCmd::SimulateMicDisconnected {
        epoch: 1,
        reason: "Mic disconnected".to_string(),
    });
    let mut saw_unavail = false;
    let t_wait2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < t_wait2 && !saw_unavail {
        for ev in audio_ctrl.drain_control_events() {
            if let AudioControlEvent::MicStatusChanged {
                epoch: 1,
                status: EffectiveMicStatus::Unavailable { reason },
            } = ev
            {
                assert!(reason.contains("disconnected"));
                saw_unavail = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_unavail);

    // Drain any earlier packets and verify new AAC packets continue arriving on epoch 1 after mic disconnect:
    while pkt_rx.try_recv().is_ok() {}
    let pkt_after_disconnect = pkt_rx.recv_timeout(Duration::from_secs(2));
    assert!(
        pkt_after_disconnect.is_ok_and(|m| m.epoch == 1 && m.packet.pts_hns >= 0),
        "System AAC stream stalled after microphone disconnect!"
    );
    let _ = HNS_PER_SEC;

    audio_ctrl.shutdown_and_join();
}
