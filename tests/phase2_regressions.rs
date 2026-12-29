use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use parking_lot::Mutex;
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, RECT, WPARAM};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_BINARY, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CB_SETCURSEL, CBN_SELCHANGE, IDCANCEL, IsWindow, SendMessageW, SetWindowTextW, WM_CLOSE,
    WM_COMMAND, WM_DPICHANGED,
};
use windows_core::HSTRING;

use flashclip::audio::{
    AudioCaptureController, AudioCommandMailbox, AudioControlEvent, AudioControlMailbox,
    AudioPacketMsg, AudioWorkerCmd, MicSessionSpec, StopFenceWaitResult,
    apply_focus_grace_pause_transition, next_privacy_event_seq, should_admit_mic_open_for_token,
};
use flashclip::budget::{MIB, SystemMemorySnapshot};
use flashclip::clipboard::{
    ClipboardCopyOutcome, capture_clipboard_sequence, copy_file_to_clipboard_guarded,
    copy_file_to_clipboard_guarded_with_hooks, live_clipboard_hglobal_count,
    normalize_win32_hdrop_path, read_clipboard_hdrop_files,
};
use flashclip::config::{
    AudioMode, FlashClipConfig, HOTKEY_ID_MIC_MUTE, MonitorMode, is_persistent_monitor_device_path,
};
use flashclip::control_window::{ControlWindow, HotkeyBindings, WM_APP_TEST_REENTRANT_DESTROY};
use flashclip::display::{ActiveGameTracker, DisplayCandidate, EligibleGameWindow, GameIdentity};
use flashclip::ring_buffer::{
    AudioCodecConfig, EncodedPacket, HNS_PER_SEC, ReplayRingBuffer, VideoCodecConfig,
};
use flashclip::runtime::{
    CancelledJobTracker, ClipboardStatus, EffectiveAudioRoute, EffectiveMicStatus, EpochHealthGate,
    PauseReason, PrivacyClipboardGate, RuntimePhase, SaveKind, SaveOutcome, SupervisorCmd, UiEvent,
    active_mf_guard_count, next_export_job_id,
};
use flashclip::save::{
    SaveWorker, TempCleanupOutcome, TempFileGuard, cleanup_temp_export_file,
    publish_guarded_partial_with_hook, publish_guarded_partial_with_limit,
    remove_temp_file_with_retry_using,
};
use flashclip::settings::{
    SettingsChangeImpact, SettingsDirtyFields, SettingsUiEvent, SettingsWindow,
    classify_settings_change_impact, evaluate_settings_draft, live_settings_userdata_count,
    merge_dirty_settings_onto_live, scale_dpi_px,
};
use flashclip::startup::{
    IdleTransition, RegistryRunEntry, SingleInstanceGuard, StartupSyncOutcome,
    compute_wrap_safe_idle_ms, delete_hkcu_test_subkey, evaluate_idle_auto_pause,
    evaluate_idle_auto_pause_for_phase, format_startup_run_command, inspect_hkcu_run_entry,
    is_owned_startup_command, read_hkcu_sz_value, sync_startup_registration_in_subkey,
};
use flashclip::trim::{TrimUiEvent, TrimWindow, live_trim_userdata_count};
use flashclip::{
    ActiveCapturePipeline, ApplyConfigRecoveryDecision, CaptureEngine, DeferredDisplayRefresh,
    EPOCH_EXHAUSTED_FAULT_MSG, ForegroundFocusSample, MAX_RECOVERY_ATTEMPTS,
    RetiringAudioEpochTracker, RetiringEpochSpan, admits_outcome_auto_clipboard_copy,
    advance_epoch, apply_privacy_boundary_epoch_reset,
    drain_and_process_audio_control_with_stop_fence,
    drain_and_process_audio_control_with_stop_fence_timeout, drain_trim_ui_events,
    handle_supervisor_apply_config_audio_and_recovery, handle_supervisor_clear_pinned_game_command,
    handle_supervisor_pause_command, handle_supervisor_pin_current_game_command,
    handle_supervisor_refresh_displays_command, handle_supervisor_resume_command,
    is_eligible_game_vetoing_idle, prepare_pipeline_rebuild_epoch,
    prepare_pipeline_rebuild_epoch_with_pipeline, process_drained_audio_control_batch,
    process_drained_audio_control_batch_with_tracker, reconcile_foreground_game_poll,
    reset_phase_for_retry, resolve_epoch_game_audio_target_for_policy,
    retire_departing_audio_epoch_for_rebuild, schedule_pipeline_recovery,
};

struct TestSubkeyCleanup(String);

static P2_SERIAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Drop for TestSubkeyCleanup {
    fn drop(&mut self) {
        let _ = delete_hkcu_test_subkey(&self.0);
    }
}

fn sample_video_cfg() -> VideoCodecConfig {
    VideoCodecConfig {
        width: 1920,
        height: 1080,
        fps_num: 60,
        fps_den: 1,
        bitrate_bps: 14_000_000,
        sequence_header: vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28],
    }
}

fn sample_audio_cfg() -> AudioCodecConfig {
    AudioCodecConfig {
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 16,
        avg_bytes_per_sec: 20_000,
        block_align: 1,
        user_data: vec![0x11, 0x90],
    }
}

#[test]
fn test_startup_registry_spaces_moved_portable_exe_and_foreign_value_protection() {
    let subkey = format!(r"Software\FlashClip_Test_{}_Startup", std::process::id());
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

    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", false, exe_v1, "flashclip")
            .unwrap(),
        StartupSyncOutcome::DisabledNotPresent
    );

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

    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, exe_v1, "flashclip")
            .unwrap(),
        StartupSyncOutcome::AlreadyUpToDate { command: cmd_v1 }
    );

    let cmd_v2 = format_startup_run_command(exe_v2_moved).unwrap();
    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, exe_v2_moved, "flashclip")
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

    assert_eq!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", false, exe_v2_moved, "flashclip")
            .unwrap(),
        StartupSyncOutcome::RemovedOwnedValue
    );
    assert_eq!(read_hkcu_sz_value(&subkey, "FlashClip").unwrap(), None);

    let foreign_exe = Path::new(r"C:\OtherVendor\other_tool.exe");
    let foreign_cmd = format_startup_run_command(foreign_exe).unwrap();
    let _ =
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, foreign_exe, "other_tool")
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

    let g2 = SingleInstanceGuard::try_acquire_named(&mutex_name).unwrap();
    assert!(
        g2.is_none(),
        "Second instance must detect existing session instance"
    );

    drop(g1);
    let g3 = SingleInstanceGuard::try_acquire_named(&mutex_name)
        .unwrap()
        .expect("Re-acquiring after drop should succeed");
    drop(g3);

    let elapsed_wrapped = compute_wrap_safe_idle_ms(0x0004_7E40, 0xFFFF_EA00);
    assert_eq!(elapsed_wrapped, 300_096);

    assert_eq!(
        evaluate_idle_auto_pause(5, elapsed_wrapped, false, false, false),
        IdleTransition::EnterIdlePause
    );
    assert_eq!(
        evaluate_idle_auto_pause(5, 60 * 60_000, false, false, true),
        IdleTransition::NoChange
    );
    assert_eq!(
        evaluate_idle_auto_pause(5, 60 * 60_000, true, false, true),
        IdleTransition::ExitIdlePause
    );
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
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let cfg = FlashClipConfig {
        monitor_mode: MonitorMode::Specific,
        monitor_device_path: r"\\?\DISPLAY#TEST_NO_DISPLAY#1".to_string(),
        audio_mode: AudioMode::VideoOnly,
        ..Default::default()
    };
    let mut engine = CaptureEngine::start(&cfg);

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

    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SessionLocked));
    std::thread::sleep(Duration::from_millis(80));
    engine.send_cmd(SupervisorCmd::Resume(PauseReason::SessionLocked));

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
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(scale_dpi_px(100, 96), 100);
    assert_eq!(scale_dpi_px(100, 144), 150);
    assert_eq!(scale_dpi_px(100, 192), 200);

    let host_mem = SystemMemorySnapshot {
        total_phys_bytes: 16 * 1024 * (MIB as u64),
        avail_phys_bytes: 8 * 1024 * (MIB as u64),
        remaining_commit_bytes: 8 * 1024 * (MIB as u64),
    };

    let active = FlashClipConfig::default();

    // Benign live settings change (`buffer_seconds`, `quick_seconds`, `system_gain`, `start_with_windows`)
    // classifies as `LiveWithoutRestart` and keeps intermediate delta frames flowing without IDR wait:
    let mut benign_draft = active.clone();
    benign_draft.buffer_seconds = 300;
    benign_draft.quick_seconds = 30;
    benign_draft.system_gain = 1.25;
    benign_draft.start_with_windows = true;

    let eval_benign = evaluate_settings_draft(&active, &benign_draft, host_mem, 0).unwrap();
    assert_eq!(eval_benign.impact, SettingsChangeImpact::LiveWithoutRestart);
    assert_eq!(eval_benign.budget.planned_mib, 617);

    let mut rb = ReplayRingBuffer::new(45, 96 * MIB);
    rb.start_new_epoch(1, Some(sample_video_cfg()), None, "Apex");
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

    assert!(gate.on_audio_config_change(&mic_on_draft, &active));
    assert!(!gate.admits_clipboard_copy(rev_mic_on));

    let mf_before = active_mf_guard_count();
    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();
    let (set_tx, set_rx) = bounded::<SettingsUiEvent>(16);

    for cycle in 0..3 {
        let win = SettingsWindow::open(&active, &[], &[], 0, set_tx.clone(), wake, false).unwrap();
        assert!(win.is_alive());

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
            SettingsUiEvent::PreviewRequested(_) => {}
            SettingsUiEvent::WindowClosed => close_count += 1,
        }
    }
    assert!(
        !saw_apply,
        "Cancelled SettingsWindow must never emit ApplyRequested"
    );
    assert_eq!(close_count, 3);
    assert_eq!(active_mf_guard_count(), mf_before);
    drop(cw);

    let (cw_a_tx, _) = bounded(8);
    let (cw_b_tx, _) = bounded(8);
    let win_a = ControlWindow::create(cw_a_tx).unwrap();
    let win_b = ControlWindow::create(cw_b_tx).unwrap();

    let conflict_mods =
        MOD_CONTROL | windows::Win32::UI::Input::KeyboardAndMouse::MOD_SHIFT | MOD_NOREPEAT;
    let grabbed = unsafe {
        RegisterHotKey(Some(win_b.hwnd()), HOTKEY_ID_MIC_MUTE, conflict_mods, 0x78).is_ok()
    };
    if grabbed {
        let base_cfg = FlashClipConfig {
            quick_hotkey: "Ctrl+Alt+F7".to_string(),
            full_hotkey: "Ctrl+Alt+F8".to_string(),
            full_alias_hotkey: String::new(),
            record_hotkey: String::new(),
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
            assert_eq!(bindings.quick_label, "Ctrl+Alt+F7");
            assert_eq!(bindings.full_label, "Ctrl+Alt+F8");
            assert!(bindings.mic_mute_label.is_empty());
        }
        unsafe {
            let _ = UnregisterHotKey(Some(win_b.hwnd()), HOTKEY_ID_MIC_MUTE);
        }
    }

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(128);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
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
    assert!(
        saw_mic_off,
        "Microphone must report EffectiveMicStatus::Off by default"
    );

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

    while pkt_rx.try_recv().is_ok() {}
    let pkt_after_disconnect = pkt_rx.recv_timeout(Duration::from_secs(2));
    assert!(
        pkt_after_disconnect.is_ok_and(|m| m.epoch == 1 && m.packet.pts_hns >= 0),
        "System AAC stream stalled after microphone disconnect!"
    );
    let _ = HNS_PER_SEC;

    audio_ctrl.shutdown_and_join();
}

// ============================================================================
// Mandatory Phase 2 Review Regressions (Fixes 1 ..= 12)
// ============================================================================

/// Fix #1 Regression: Child creation failure destroys parent `HWND` and frees `GWLP_USERDATA` with zero leak.
#[test]
fn regression_p2_01_child_creation_failure_destroys_parent_hwnd_and_frees_userdata() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();

    let settings_ud_before = live_settings_userdata_count();
    let (set_tx, set_rx) = bounded::<SettingsUiEvent>(8);
    let cfg = FlashClipConfig::default();

    let (set_res, set_parent_hwnd) =
        SettingsWindow::open_with_fail_at_child_for_test(&cfg, &[], &[], 0, set_tx, wake, 4);
    assert!(set_res.is_err(), "Expected injected Settings child failure");
    assert!(
        !set_parent_hwnd.0.is_null(),
        "Parent HWND must have been created before child #4 failed"
    );
    assert!(
        !unsafe { IsWindow(Some(set_parent_hwnd)).as_bool() },
        "Parent Settings HWND leaked after child control failure!"
    );
    assert_eq!(
        live_settings_userdata_count(),
        settings_ud_before,
        "SettingsWindow GWLP_USERDATA leaked after child control failure!"
    );
    assert!(
        set_rx.try_recv().is_err(),
        "Half-initialized failed SettingsWindow must not emit WindowClosed"
    );

    let trim_ud_before = live_trim_userdata_count();
    let (trim_tx, trim_rx) = bounded::<TrimUiEvent>(8);
    let empty_dir = std::env::temp_dir().join(format!("fc_p2_fix1_{}", std::process::id()));
    let _ = fs::create_dir_all(&empty_dir);

    let (trim_res, trim_parent_hwnd) =
        TrimWindow::open_with_fail_at_child_for_test(empty_dir.clone(), None, trim_tx, wake, 5);
    assert!(trim_res.is_err(), "Expected injected Trim child failure");
    assert!(
        !trim_parent_hwnd.0.is_null(),
        "Parent Trim HWND must have been created before child #5 failed"
    );
    assert!(
        !unsafe { IsWindow(Some(trim_parent_hwnd)).as_bool() },
        "Parent Trim HWND leaked after child control failure!"
    );
    assert_eq!(
        live_trim_userdata_count(),
        trim_ud_before,
        "TrimWindow GWLP_USERDATA leaked after child control failure!"
    );
    assert!(
        trim_rx.try_recv().is_err(),
        "Half-initialized failed TrimWindow must not emit WindowClosed"
    );

    let _ = fs::remove_dir_all(&empty_dir);
    drop(cw);
}

/// Fix #2 Regression: Programmatic text & combo updates triggering synchronous `EN_CHANGE` / `CBN_SELCHANGE`
/// re-entry complete with zero `RefCell` borrow conflict and zero `&mut` aliasing UB.
#[test]
fn regression_p2_02_synchronous_en_change_reentry_completes_without_borrow_conflict() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();

    let cfg = FlashClipConfig::default();
    let (set_tx, set_rx) = bounded::<SettingsUiEvent>(16);
    let sw = SettingsWindow::open(&cfg, &[], &[], 0, set_tx, wake, false).unwrap();
    let edt_buf = sw
        .buffer_seconds_edit_hwnd()
        .expect("Settings buffer edit HWND");

    // 1. Direct `SetWindowTextW` on EDIT synchronously enters `settings_wnd_proc(WM_COMMAND/EN_CHANGE)`,
    // which updates `cmb_buf_preset` (`CB_SETCURSEL`) and calls `SetWindowTextW` on summary labels:
    unsafe {
        let txt = HSTRING::from("180");
        SetWindowTextW(edt_buf, &txt).unwrap();
    }

    // 2. Also simulate `CBN_SELCHANGE` on `IDC_CMB_BUF_PRESET` (`310`), which calls `SetWindowTextW`
    // on `edt_buf` from INSIDE `settings_wnd_proc`, synchronously re-entering `settings_wnd_proc(EN_CHANGE)`!
    unsafe {
        let wp = WPARAM(((CBN_SELCHANGE as usize) << 16) | 310usize);
        let _ = SendMessageW(sw.hwnd(), WM_COMMAND, Some(wp), Some(LPARAM(0)));
        // Set back to 180s via EDIT and trigger Apply:
        let txt = HSTRING::from("180");
        SetWindowTextW(edt_buf, &txt).unwrap();
    }
    sw.trigger_apply_for_test(false);

    let applied = set_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Expected ApplyRequested after synchronous EN_CHANGE");
    match applied {
        SettingsUiEvent::ApplyRequested { draft, dirty, .. } => {
            assert_eq!(draft.buffer_seconds, 180);
            assert!(dirty.buffer_seconds);
        }
        other => panic!("Unexpected SettingsUiEvent: {other:?}"),
    }

    // 3. Same synchronous `EN_CHANGE` re-entry check on `TrimWindow`:
    let empty_dir = std::env::temp_dir().join(format!("fc_p2_fix2_{}", std::process::id()));
    let _ = fs::create_dir_all(&empty_dir);
    let (trim_tx, _trim_rx) = bounded::<TrimUiEvent>(16);
    let tw = TrimWindow::open(empty_dir.clone(), None, trim_tx, wake, false).unwrap();
    let edt_in = tw.edit_in_hwnd().expect("Trim In edit HWND");
    unsafe {
        for sample in ["0:05.0", "12.5", "invalid", "0:10.0"] {
            let h = HSTRING::from(sample);
            SetWindowTextW(edt_in, &h).unwrap();
        }
    }

    drop(tw);
    drop(sw);
    let _ = fs::remove_dir_all(&empty_dir);
    drop(cw);
}

/// Fix #3 Regression: Muting mic (`mic_muted: false -> true`) bumps `privacy_revision`,
/// flushes pre-mute buffered audio in FIFO order before any subsequent save, and suppresses stale auto-copy.
#[test]
fn regression_p2_03_mic_mute_bumps_privacy_revision_flushes_buffer_and_suppresses_stale_copy() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut unmuted_cfg = FlashClipConfig {
        monitor_mode: MonitorMode::Specific,
        monitor_device_path: r"\\?\DISPLAY#TEST_NO_DISPLAY_FIX3#1".to_string(),
        audio_mode: AudioMode::IncludeAll,
        mic_enabled: true,
        mic_muted: false,
        ..Default::default()
    };
    let mut muted_cfg = unmuted_cfg.clone();
    muted_cfg.mic_muted = true;

    // 1. Config & PrivacyClipboardGate contract:
    assert!(unmuted_cfg.requires_audio_privacy_flush(&muted_cfg));
    assert!(!muted_cfg.requires_audio_privacy_flush(&unmuted_cfg)); // Unmuting does not purge history
    assert_eq!(
        classify_settings_change_impact(&unmuted_cfg, &muted_cfg),
        SettingsChangeImpact::RestartsCapture {
            reasons: vec!["microphone mute privacy flush"],
            resets_privacy_epoch: true,
        }
    );

    // 2. Live FIFO supervisor verification: seed pre-mute audio + video, then send `SetMicMuted(true)`
    // immediately followed by `Save(QuickDiscord)` stamped with `pre_mute_rev`:
    unmuted_cfg.output_dir =
        std::env::temp_dir().join(format!("fc_p2_fix3_{}", std::process::id()));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);
    let mut engine = CaptureEngine::start_with_ui(&unmuted_cfg, ui_tx, None);

    // Wait for supervisor to settle in WaitingForDisplay on epoch 1:
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_deadline {
        if matches!(engine.status().phase, RuntimePhase::WaitingForDisplay(_)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let pre_mute_rev = engine.privacy_gate().current_revision();
    let cur_epoch = engine.status().epoch;
    {
        let mut rb = engine.ring_buffer().lock();
        rb.start_new_epoch_with_privacy(
            cur_epoch,
            pre_mute_rev,
            Some(sample_video_cfg()),
            Some(sample_audio_cfg()),
            "PreMuteGame",
        );
        assert!(rb.push_video_packet_epoch(
            cur_epoch,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 1, 2, 3, 4][..]),
                pts_hns: 0,
                duration_hns: 1_000_000,
                is_keyframe: true,
            }
        ));
        assert!(rb.push_audio_packet_epoch(
            cur_epoch,
            EncodedPacket {
                data: Arc::from(&[0xDE, 0xAD, 0xBE, 0xEF][..]),
                pts_hns: 0,
                duration_hns: 213_333,
                is_keyframe: true,
            }
        ));
        assert_eq!(rb.gop_count(), 1);
        assert!(rb.latest_audio_end_pts_hns().is_some());
    }

    // Queue `SetMicMuted(true)` and `Save` back-to-back in FIFO order:
    engine.send_cmd(SupervisorCmd::SetMicMuted(true));
    engine.send_cmd(SupervisorCmd::Save {
        job_id: 301,
        kind: SaveKind::QuickDiscord,
        pressed_qpc_hns: 0,
        clipboard_seq: 1,
        privacy_revision: pre_mute_rev,
    });

    let mut saw_privacy_reset = false;
    let mut saw_save_rejected_empty = false;
    let ev_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < ev_deadline && (!saw_privacy_reset || !saw_save_rejected_empty) {
        if let Ok(ev) = ui_rx.recv_timeout(Duration::from_millis(50)) {
            match ev {
                UiEvent::PrivacyBoundaryReset => saw_privacy_reset = true,
                UiEvent::SaveRejectedEmpty { job_id: 301, .. } => saw_save_rejected_empty = true,
                UiEvent::SaveCompleted(res) => {
                    panic!("Pre-mute buffer leaked into post-mute Save: {res:?}");
                }
                _ => {}
            }
        }
    }

    assert!(
        saw_privacy_reset,
        "SetMicMuted(true) must emit PrivacyBoundaryReset"
    );
    assert!(
        saw_save_rejected_empty,
        "Pre-mute buffered audio/video must be flushed synchronously before subsequent Save!"
    );
    assert!(engine.privacy_gate().current_revision() > pre_mute_rev);
    assert!(
        !engine.privacy_gate().admits_clipboard_copy(pre_mute_rev),
        "Stale pre-mute save outcome must NEVER pass PrivacyClipboardGate!"
    );
    assert!(
        engine
            .ring_buffer()
            .lock()
            .latest_audio_end_pts_hns()
            .is_none()
    );
    assert_eq!(engine.ring_buffer().lock().total_bytes(), 0);
    assert_eq!(engine.ring_buffer().lock().gop_count(), 0);

    engine.stop_and_join();
    let _ = fs::remove_dir_all(&unmuted_cfg.output_dir);
}

/// Fix #4 Regression: Hotkey/Tray mic mute (or disable) while Settings is open is NOT reverted
/// when applying an unrelated Settings change.
#[test]
fn regression_p2_04_external_mic_mute_while_settings_open_not_reverted_by_unrelated_apply() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();

    let mut live_cfg = FlashClipConfig {
        mic_enabled: true,
        mic_muted: false,
        buffer_seconds: 45,
        ..Default::default()
    };

    let (set_tx, set_rx) = bounded::<SettingsUiEvent>(16);
    let sw = SettingsWindow::open(&live_cfg, &[], &[], 0, set_tx, wake, false).unwrap();

    // 1. User opens Settings and edits ONLY `buffer_seconds` (`45 -> 120`):
    let edt_buf = sw.buffer_seconds_edit_hwnd().unwrap();
    unsafe {
        let h = HSTRING::from("120");
        SetWindowTextW(edt_buf, &h).unwrap();
    }

    // 2. Before clicking Apply, user mutes mic via global hotkey / Tray (`live_cfg.mic_muted = true`):
    live_cfg.mic_muted = true;
    sw.sync_external_live_config(&live_cfg);

    // 3. User clicks Apply in Settings:
    sw.trigger_apply_for_test(false);
    let ev = set_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("Expected ApplyRequested");
    match ev {
        SettingsUiEvent::ApplyRequested { draft, dirty, .. } => {
            assert!(dirty.buffer_seconds);
            assert!(
                !dirty.mic_muted && !dirty.mic_enabled,
                "Untouched mic checkboxes must NOT be marked dirty"
            );
            let merged = merge_dirty_settings_onto_live(&live_cfg, &draft, &dirty);
            assert_eq!(merged.buffer_seconds, 120);
            assert!(
                merged.mic_muted,
                "Applying unrelated setting reverted external Hotkey/Tray mic mute!"
            );
        }
        other => panic!("Unexpected event: {other:?}"),
    }

    // 4. Also verify pure dirty-merge race protection even if hotkey arrived AFTER ApplyRequested was queued:
    let mut stale_ui_draft = live_cfg.clone();
    stale_ui_draft.mic_enabled = true;
    stale_ui_draft.mic_muted = false; // Stale UI snapshot before hotkey/tray
    stale_ui_draft.quick_seconds = 30;
    let dirty_only_quick = SettingsDirtyFields {
        quick_seconds: true,
        ..Default::default()
    };

    let mut live_after_tray_disable = live_cfg.clone();
    live_after_tray_disable.mic_enabled = false;
    live_after_tray_disable.mic_muted = false;

    let merged_race = merge_dirty_settings_onto_live(
        &live_after_tray_disable,
        &stale_ui_draft,
        &dirty_only_quick,
    );
    assert_eq!(merged_race.quick_seconds, 30);
    assert!(
        !merged_race.mic_enabled,
        "Stale Settings draft resurrected a disabled microphone!"
    );

    drop(sw);
    drop(cw);
}

/// Fix #5 Regression: Lossless mic mute/stop under 100% saturated packet channel + stale-generation
/// mic open rejection + default microphone device switch `privacy_revision` bump & flush.
#[test]
fn regression_p2_05_lossless_mic_controls_stale_gen_rejection_and_default_mic_switch_privacy_flush()
{
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Part A: 100% saturated AAC packet channel (`cap = 2`, never drained) + 250 rapid mute/unmute toggles:
    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(2);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);

    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 1,
        mode: AudioMode::GameOnly, // Synthesizes 48 kHz silence immediately without needing speakers
        bitrate_bps: 128_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: true,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    audio_ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 1,
        origin_qpc_hns: flashclip::timeline::qpc_now_hns() - 6_000_000,
    });

    let sat_deadline = Instant::now() + Duration::from_secs(2);
    while !pkt_rx.is_full() && Instant::now() < sat_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(pkt_rx.is_full(), "Packet channel should be 100% saturated");

    // Flood 251 `UpdateMixParams` ending with `mic_muted = true` while packet channel remains full:
    for i in 0..251 {
        audio_ctrl.send(AudioWorkerCmd::UpdateMixParams {
            system_gain: 1.0,
            mic_gain: 1.0,
            mic_muted: (i % 2) == 0, // i=250 -> true!
        });
    }
    assert!(
        audio_ctrl.command_mailbox().is_mic_muted(),
        "Atomic lossless mic_muted flag dropped mute command under saturation!"
    );

    // Part B: Stale-generation / stale-epoch mic open token guard:
    assert!(should_admit_mic_open_for_token(
        false, true, 4, 4, 9, 9, true
    ));
    assert!(
        !should_admit_mic_open_for_token(false, true, 5, 4, 9, 9, true),
        "Must reject mic open when epoch rotated"
    );
    assert!(
        !should_admit_mic_open_for_token(false, true, 4, 4, 10, 9, true),
        "Must reject mic open when generation rotated"
    );
    assert!(
        !should_admit_mic_open_for_token(false, true, 4, 4, 9, 9, false),
        "Must reject mic open when mic_enabled became false"
    );
    assert!(
        !should_admit_mic_open_for_token(false, false, 4, 4, 9, 9, true),
        "Must reject mic open when StopStream disabled stream"
    );
    assert!(
        !should_admit_mic_open_for_token(true, true, 4, 4, 9, 9, true),
        "Must reject mic open during shutdown"
    );

    // Part C: Default microphone switch while packet channel is saturated delivers lossless
    // `AudioControlEvent::PrivacyRouteChanged`, bumping `privacy_revision` and flushing pre-switch audio:
    audio_ctrl.send(AudioWorkerCmd::SimulateDefaultMicChanged {
        epoch: 1,
        reason: "Default microphone switched to Headset Mic".to_string(),
    });

    let mut saw_privacy_route_ev = false;
    let ev_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ev_deadline && !saw_privacy_route_ev {
        for ev in audio_ctrl.drain_control_events() {
            if let AudioControlEvent::PrivacyRouteChanged {
                epoch: 1, reason, ..
            } = ev
            {
                assert!(reason.contains("Headset Mic"));
                saw_privacy_route_ev = true;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_privacy_route_ev,
        "Default mic switch PrivacyRouteChanged lost under packet saturation!"
    );

    // Verify supervisor `apply_privacy_boundary_epoch_reset` bumps `privacy_gate`, rotates `epoch`,
    // drains pre-switch `pkt_rx`, purges `ring_buffer`, and emits `UiEvent::PrivacyBoundaryReset`:
    let gate = PrivacyClipboardGate::new();
    let mut sup_epoch = 1u64;
    let mut sup_priv = gate.current_revision();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(
            1,
            sup_priv,
            Some(sample_video_cfg()),
            Some(sample_audio_cfg()),
            "Desk",
        );
        assert!(g.push_video_packet_epoch(
            1,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 9, 9][..]),
                pts_hns: 0,
                duration_hns: 500_000,
                is_keyframe: true,
            }
        ));
        assert!(g.push_audio_packet_epoch(
            1,
            EncodedPacket {
                data: Arc::from(&[0x11, 0x22, 0x33][..]),
                pts_hns: 0,
                duration_hns: 213_333,
                is_keyframe: true,
            }
        ));
    }
    let old_priv = sup_priv;
    let (ui_tx, ui_rx) = bounded::<UiEvent>(8);

    // Stop stream first so no more epoch 1 packets arrive after drain, then run reset:
    audio_ctrl.send(AudioWorkerCmd::StopStream);
    assert_eq!(audio_ctrl.command_mailbox().active_epoch(), 0);
    apply_privacy_boundary_epoch_reset(
        &mut sup_epoch,
        &mut sup_priv,
        &gate,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );

    assert_eq!(sup_epoch, 2);
    assert!(sup_priv > old_priv);
    assert!(!gate.admits_clipboard_copy(old_priv));
    assert_eq!(rb.lock().gop_count(), 0);
    assert!(rb.lock().latest_audio_end_pts_hns().is_none());
    assert_eq!(rb.lock().total_bytes(), 0);
    assert!(matches!(
        ui_rx.try_recv(),
        Ok(UiEvent::PrivacyBoundaryReset)
    ));

    audio_ctrl.shutdown_and_join();
}

/// Fix #6 Regression: `SaveRejectedBusy` from `F8` during active trim does NOT clear trim `export_busy`;
/// closing `TrimWindow` cancels the exact `trim_job_id` and blocks auto-copy.
#[test]
fn regression_p2_06_f8_busy_rejection_preserves_active_trim_and_close_cancels_exact_trim_job_id() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();

    let empty_dir = std::env::temp_dir().join(format!("fc_p2_fix6_{}", std::process::id()));
    let _ = fs::create_dir_all(&empty_dir);
    let (trim_tx, trim_rx) = bounded::<TrimUiEvent>(16);
    let tw = TrimWindow::open(empty_dir.clone(), None, trim_tx, wake, false).unwrap();

    // 1. Start an active trim job in `TrimWindow`:
    let trim_job_id = tw
        .begin_trim_job_for_test(empty_dir.join("master.mp4"), 0, 20 * HNS_PER_SEC)
        .expect("begin_trim_job_for_test");
    assert!(tw.is_export_busy());
    assert_eq!(tw.active_trim_job_id(), Some(trim_job_id));

    match trim_rx.try_recv().expect("RequestTrim event") {
        TrimUiEvent::RequestTrim { job_id, .. } => assert_eq!(job_id, trim_job_id),
        other => panic!("Expected RequestTrim, got {other:?}"),
    }

    // 2. User presses `F8` while trim is running -> produces `f8_job_id != trim_job_id` and `SaveRejectedBusy`:
    let f8_job_id = next_export_job_id();
    assert_ne!(f8_job_id, trim_job_id);
    assert!(
        !tw.notify_job_finished(f8_job_id, "Another save/trim is already running."),
        "Unrelated F8 SaveRejectedBusy must NOT match TrimWindow's active trim_job_id!"
    );
    assert!(
        tw.is_export_busy(),
        "F8 SaveRejectedBusy mistakenly cleared TrimWindow.export_busy!"
    );
    assert_eq!(tw.active_trim_job_id(), Some(trim_job_id));

    // 3. Closing `TrimWindow` (`WM_CLOSE`) while `trim_job_id` is still in flight MUST emit
    // `WindowClosed { cancelled_job_id: Some(trim_job_id) }`:
    unsafe {
        let _ = SendMessageW(tw.hwnd(), WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
    }
    assert!(!tw.is_alive());
    match trim_rx.try_recv().expect("WindowClosed event") {
        TrimUiEvent::WindowClosed { cancelled_job_id } => {
            assert_eq!(
                cancelled_job_id,
                Some(trim_job_id),
                "Closing TrimWindow failed to report the exact in-flight trim_job_id for cancellation!"
            );
        }
        other => panic!("Expected WindowClosed, got {other:?}"),
    }

    // 4. Verify `SaveWorker::request_cancel_job` ignores unrelated job IDs and cancels ONLY matching `trim_job_id`:
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(16);
    let mut save_worker = SaveWorker::spawn(ui_tx, None);
    assert!(!save_worker.request_cancel_job(f8_job_id));
    save_worker.shutdown_and_join(true);

    let _ = fs::remove_dir_all(&empty_dir);
    drop(cw);
}

/// Fix #7 Regression: `SubmitTrim` is immediately rejected when `session_locked || system_suspended`,
/// and any mid-flight / pre-lock `privacy_revision` fails clipboard admission after `SessionLocked`.
#[test]
fn regression_p2_07_submit_trim_rejected_while_locked_or_suspended_and_lock_suppresses_copy() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out_dir = std::env::temp_dir().join(format!("fc_p2_fix7_{}", std::process::id()));
    let cfg = FlashClipConfig {
        monitor_mode: MonitorMode::Specific,
        monitor_device_path: r"\\?\DISPLAY#TEST_NO_DISPLAY_FIX7#1".to_string(),
        audio_mode: AudioMode::VideoOnly,
        output_dir: out_dir.clone(),
        ..Default::default()
    };
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);
    let mut engine = CaptureEngine::start_with_ui(&cfg, ui_tx, None);

    let pre_lock_rev = engine.privacy_gate().current_revision();

    // 1. Lock workstation (`SessionLocked`) -> bumps privacy revision and enters `Paused(SessionLocked)`:
    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SessionLocked));
    let lock_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < lock_deadline {
        if engine.status().phase == RuntimePhase::Paused(PauseReason::SessionLocked) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        engine.status().phase,
        RuntimePhase::Paused(PauseReason::SessionLocked)
    );
    assert!(
        !engine.privacy_gate().admits_clipboard_copy(pre_lock_rev),
        "Pre-lock privacy_revision must be rejected after SessionLocked!"
    );

    // 2. Submit a Trim while `session_locked == true` -> MUST be rejected immediately without running SaveWorker:
    engine.send_cmd(SupervisorCmd::SubmitTrim {
        job_id: 701,
        source_path: PathBuf::from(r"C:\nonexistent_should_never_open.mp4"),
        trim_start_hns: 0,
        trim_end_hns: 5 * HNS_PER_SEC,
        clipboard_seq: 1,
        privacy_revision: engine.privacy_gate().current_revision(),
    });

    let mut saw_lock_reject = false;
    let r_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < r_deadline && !saw_lock_reject {
        if let Ok(ev) = ui_rx.recv_timeout(Duration::from_millis(50)) {
            match ev {
                UiEvent::SaveRejectedEmpty {
                    job_id: 701,
                    kind: SaveKind::TrimDiscord,
                    reason,
                } => {
                    assert!(reason.contains("locked or suspended"));
                    saw_lock_reject = true;
                }
                UiEvent::SaveCompleted(res) => {
                    panic!("SubmitTrim executed while session_locked! {res:?}");
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_lock_reject,
        "SubmitTrim was not rejected during SessionLocked"
    );

    // 3. Unlock, enter `SystemSuspended`, and verify `SubmitTrim` is also rejected while suspended:
    engine.send_cmd(SupervisorCmd::Resume(PauseReason::SessionLocked));
    engine.send_cmd(SupervisorCmd::Pause(PauseReason::SystemSuspended));
    engine.send_cmd(SupervisorCmd::SubmitTrim {
        job_id: 702,
        source_path: PathBuf::from(r"C:\nonexistent_should_never_open_suspend.mp4"),
        trim_start_hns: 0,
        trim_end_hns: 5 * HNS_PER_SEC,
        clipboard_seq: 1,
        privacy_revision: engine.privacy_gate().current_revision(),
    });

    let mut saw_suspend_reject = false;
    let r_deadline2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < r_deadline2 && !saw_suspend_reject {
        if let Ok(ev) = ui_rx.recv_timeout(Duration::from_millis(50))
            && let UiEvent::SaveRejectedEmpty {
                job_id: 702,
                kind: SaveKind::TrimDiscord,
                reason,
            } = ev
        {
            assert!(reason.contains("locked or suspended"));
            saw_suspend_reject = true;
        }
    }
    assert!(
        saw_suspend_reject,
        "SubmitTrim was not rejected during SystemSuspended"
    );

    engine.stop_and_join();
    let _ = fs::remove_dir_all(&out_dir);
}

/// Fix #8 Regression: Existing non-`REG_SZ` registry values (`REG_DWORD`, `REG_BINARY`) under an isolated
/// HKCU test key are strictly classified as `ForeignNonString` and NEVER coerced to `""`, overwritten, or deleted.
#[test]
fn regression_p2_08_non_reg_sz_registry_values_treated_as_foreign_and_never_modified_or_deleted() {
    let subkey = format!(r"Software\FlashClip_Test_{}_NonRegSz", std::process::id());
    let _cleanup = TestSubkeyCleanup(subkey.clone());
    let _ = delete_hkcu_test_subkey(&subkey);

    let sub_w = HSTRING::from(&subkey);
    let val_w = HSTRING::from("FlashClip");
    let exe_path = Path::new(r"C:\Portable\FlashClip\flashclip.exe");

    // 1. Seed a foreign `REG_DWORD` (`0xCAFE_BABE`) under `FlashClip`:
    let dword_bytes = 0xCAFE_BABEu32.to_le_bytes();
    unsafe {
        let mut hkey = HKEY::default();
        let st = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &sub_w,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_READ,
            None,
            &mut hkey,
            None,
        );
        assert_eq!(st, ERROR_SUCCESS);
        let st_set = RegSetValueExW(hkey, &val_w, None, REG_DWORD, Some(&dword_bytes));
        let _ = RegCloseKey(hkey);
        assert_eq!(st_set, ERROR_SUCCESS);
    }

    assert_eq!(
        inspect_hkcu_run_entry(&subkey, "FlashClip", "flashclip").unwrap(),
        RegistryRunEntry::ForeignNonString(REG_DWORD)
    );
    assert!(
        read_hkcu_sz_value(&subkey, "FlashClip").is_err(),
        "read_hkcu_sz_value must NOT coerce REG_DWORD to empty string"
    );

    // Attempt BOTH enabling (`true` -> overwrite risk) and disabling (`false` -> delete risk):
    assert!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, exe_path, "flashclip")
            .is_err(),
        "Must refuse to overwrite foreign REG_DWORD"
    );
    assert!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", false, exe_path, "flashclip")
            .is_err(),
        "Must refuse to delete foreign REG_DWORD"
    );

    // Read raw registry type & bytes back to prove `0xCAFE_BABE` `REG_DWORD` is 100% untouched:
    unsafe {
        let mut hkey = HKEY::default();
        assert_eq!(
            RegOpenKeyExW(HKEY_CURRENT_USER, &sub_w, None, KEY_READ, &mut hkey),
            ERROR_SUCCESS
        );
        let mut rtype = REG_VALUE_TYPE::default();
        let mut buf = [0u8; 16];
        let mut cb = buf.len() as u32;
        let st_q = RegQueryValueExW(
            hkey,
            &val_w,
            None,
            Some(&mut rtype),
            Some(buf.as_mut_ptr()),
            Some(&mut cb),
        );
        let _ = RegCloseKey(hkey);
        assert_eq!(st_q, ERROR_SUCCESS);
        assert_eq!(rtype, REG_DWORD);
        assert_eq!(cb, 4);
        assert_eq!(&buf[..4], &dword_bytes);
    }

    // 2. Also verify `REG_BINARY` (`[0xDE, 0xAD, 0xC0, 0xDE, 0x55]`):
    let bin_payload = [0xDEu8, 0xAD, 0xC0, 0xDE, 0x55];
    unsafe {
        let mut hkey = HKEY::default();
        assert_eq!(
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &sub_w,
                None,
                KEY_SET_VALUE | KEY_READ,
                &mut hkey
            ),
            ERROR_SUCCESS
        );
        let st_set = RegSetValueExW(hkey, &val_w, None, REG_BINARY, Some(&bin_payload));
        let _ = RegCloseKey(hkey);
        assert_eq!(st_set, ERROR_SUCCESS);
    }

    assert_eq!(
        inspect_hkcu_run_entry(&subkey, "FlashClip", "flashclip").unwrap(),
        RegistryRunEntry::ForeignNonString(REG_BINARY)
    );
    assert!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", true, exe_path, "flashclip")
            .is_err()
    );
    assert!(
        sync_startup_registration_in_subkey(&subkey, "FlashClip", false, exe_path, "flashclip")
            .is_err()
    );

    unsafe {
        let mut hkey = HKEY::default();
        assert_eq!(
            RegOpenKeyExW(HKEY_CURRENT_USER, &sub_w, None, KEY_READ, &mut hkey),
            ERROR_SUCCESS
        );
        let mut rtype = REG_VALUE_TYPE::default();
        let mut buf = [0u8; 16];
        let mut cb = buf.len() as u32;
        let st_q = RegQueryValueExW(
            hkey,
            &val_w,
            None,
            Some(&mut rtype),
            Some(buf.as_mut_ptr()),
            Some(&mut cb),
        );
        let _ = RegCloseKey(hkey);
        assert_eq!(st_q, ERROR_SUCCESS);
        assert_eq!(rtype, REG_BINARY);
        assert_eq!(&buf[..cb as usize], &bin_payload);
    }
}

/// Fix #9 Regression: Leaving or closing a game clears `active_game_identity` so Gamepad Veto
/// only suppresses idle auto-pause while a live eligible game is actually active.
#[test]
fn regression_p2_09_leaving_or_closing_game_clears_active_game_identity_unblocking_idle_pause() {
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let mut tracker = ActiveGameTracker::new();
    let mut frozen_unfocused_game: Option<String> = None;
    let mut active_game_identity: Option<GameIdentity> = None;

    let game_win = EligibleGameWindow {
        hwnd_raw: 0x1234_5678,
        pid: 4242,
        create_time_100ns: 133_500_000_000_000_000,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 0x1001,
    };

    // 1. Game enters foreground on Primary monitor:
    reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::IncludeAll,
        &[],
        Instant::now(),
        ForegroundFocusSample::EligibleGame(game_win.clone()),
        Some(0x1001),
        false,
        &mut active_game_identity,
        &mut frozen_unfocused_game,
        &mut tracker,
        &rb,
    );
    assert!(active_game_identity.is_some());

    // While the game is alive and focused, Gamepad Veto blocks desktop idle auto-pause:
    assert!(is_eligible_game_vetoing_idle(
        &mut active_game_identity,
        None,
        &None,
        false,
        |pid, ct| pid == 4242 && ct == 133_500_000_000_000_000
    ));
    assert_eq!(
        evaluate_idle_auto_pause_for_phase(5, 10 * 60_000, false, false, false, true),
        IdleTransition::NoChange
    );

    // 2. User Alt-Tabs to desktop (`NonGameDesktopApp`) -> MUST clear `active_game_identity`!
    reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::IncludeAll,
        &[],
        Instant::now(),
        ForegroundFocusSample::NonGameDesktopApp,
        Some(0x1001),
        false,
        &mut active_game_identity,
        &mut frozen_unfocused_game,
        &mut tracker,
        &rb,
    );
    assert!(
        active_game_identity.is_none(),
        "Leaving game to desktop failed to clear stale active_game_identity!"
    );
    let veto_after_leave =
        is_eligible_game_vetoing_idle(&mut active_game_identity, None, &None, false, |_, _| true);
    assert!(!veto_after_leave);
    assert_eq!(
        evaluate_idle_auto_pause_for_phase(5, 10 * 60_000, false, false, false, veto_after_leave),
        IdleTransition::EnterIdlePause
    );

    // 3. Game exits abruptly before next focus poll (`is_alive == false`) OR is in `frozen_unfocused_game`:
    active_game_identity = Some(game_win.identity());
    let veto_when_frozen = is_eligible_game_vetoing_idle(
        &mut active_game_identity,
        None,
        &Some("eldenring".to_string()),
        false,
        |_, _| true,
    );
    assert!(
        !veto_when_frozen,
        "Unfocused frozen game must NOT veto desktop idle auto-pause"
    );

    let veto_after_exit =
        is_eligible_game_vetoing_idle(&mut active_game_identity, None, &None, false, |_, _| false);
    assert!(!veto_after_exit);
    assert!(
        active_game_identity.is_none(),
        "Dead game process must be cleared from active_game_identity"
    );
}

/// Fix #10 Regression: Entering or leaving idle while in `RuntimePhase::Faulted` preserves `Faulted`
/// and `recovery_attempt` without auto-restarting until an explicit user retry action.
#[test]
fn regression_p2_10_idle_transitions_never_overwrite_faulted_or_reset_recovery_attempt() {
    let mut phase = RuntimePhase::Starting;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut last_error = None;

    for _ in 0..8 {
        schedule_pipeline_recovery(
            "Persistent NVENC / AAC failure".to_string(),
            &mut recovery_attempt,
            &mut retry_after,
            &mut phase,
            &mut last_error,
        );
    }
    assert!(matches!(phase, RuntimePhase::Faulted(_)));
    assert_eq!(recovery_attempt, 8);

    // 1. Desktop exceeds `idle_minutes` (e.g. 15 min idle while `idle_minutes = 5`) while `is_faulted == true`:
    let enter_res = evaluate_idle_auto_pause_for_phase(
        5,
        15 * 60_000,
        false,
        false,
        matches!(phase, RuntimePhase::Faulted(_)),
        false,
    );
    assert_eq!(
        enter_res,
        IdleTransition::NoChange,
        "Idle check must NEVER overwrite RuntimePhase::Faulted with Paused(IdleTimeout)!"
    );
    assert!(matches!(phase, RuntimePhase::Faulted(_)));
    assert_eq!(recovery_attempt, 8);

    // 2. Even if `idle_paused` was true when entering `Faulted`, waking from idle (`idle_ms = 50`)
    // MUST NOT auto-restart or reset `recovery_attempt`:
    let exit_res = evaluate_idle_auto_pause_for_phase(
        5,
        50,
        true,
        false,
        matches!(phase, RuntimePhase::Faulted(_)),
        false,
    );
    assert_eq!(exit_res, IdleTransition::NoChange);
    assert!(matches!(phase, RuntimePhase::Faulted(_)));
    assert_eq!(recovery_attempt, 8);

    // 3. Explicit user Retry (`reset_phase_for_retry`) cleanly exits `Faulted` and resets `recovery_attempt = 0`:
    reset_phase_for_retry(
        &mut phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
    );
    assert_eq!(phase, RuntimePhase::Starting);
    assert_eq!(recovery_attempt, 0);
}

/// Fix #11 Regression: `Specific` monitor persistence writes stable hardware `monitorDevicePath`
/// and NEVER serializes session-transient `gdi://DISPLAY...` into `config.toml`.
#[test]
fn regression_p2_11_specific_monitor_persists_hardware_path_and_never_writes_gdi_to_toml() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let hw_path =
        r"\\?\DISPLAY#AUS27A1#5&1234abcd&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
    assert!(is_persistent_monitor_device_path(hw_path));
    assert!(!is_persistent_monitor_device_path(""));
    assert!(!is_persistent_monitor_device_path(r"gdi://\\.\DISPLAY1"));
    assert!(!is_persistent_monitor_device_path("gdi://DISPLAY2"));
    assert!(!is_persistent_monitor_device_path(r"\\.\DISPLAY1"));
    assert!(!is_persistent_monitor_device_path("DISPLAY1"));

    let tmp_dir = std::env::temp_dir().join(format!("fc_p2_fix11_{}", std::process::id()));
    let _ = fs::create_dir_all(&tmp_dir);
    let toml_with_fallback = tmp_dir.join("config_with_fallback.toml");
    let toml_no_fallback = tmp_dir.join("config_no_fallback.toml");

    // 1. Persist valid hardware `monitorDevicePath`:
    let hw_cfg = FlashClipConfig {
        monitor_mode: MonitorMode::Specific,
        monitor_device_path: hw_path.to_string(),
        ..Default::default()
    };
    assert!(!hw_cfg.has_non_persistent_specific_monitor());
    hw_cfg.save_to_atomic(&toml_with_fallback).unwrap();
    let raw_hw_toml = fs::read_to_string(&toml_with_fallback).unwrap();
    assert!(raw_hw_toml.contains(r#"mode = "specific""#));
    assert!(raw_hw_toml.contains("DISPLAY#AUS27A1"));

    // 2. Select a session-only GDI fallback display (`device_path == ""` -> `"gdi://\\.\DISPLAY2"`) in Settings:
    let gdi_only_display = DisplayCandidate {
        hmonitor_raw: 0x2002,
        gdi_name: r"\\.\DISPLAY2".to_string(),
        friendly_name: "Fallback Panel".to_string(),
        device_path: String::new(), // Lacks hardware monitorDevicePath!
        rect: RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        width: 1920,
        height: 1080,
        refresh_num: 60,
        refresh_den: 1,
        is_primary: false,
        adapter_luid: Default::default(),
        target_id: 0,
        hdr_capable: false,
        hdr_active: false,
        hdr_profile: None,
    };

    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();
    let (set_tx, set_rx) = bounded::<SettingsUiEvent>(8);
    let sw = SettingsWindow::open(
        &hw_cfg,
        std::slice::from_ref(&gdi_only_display),
        &[],
        0,
        set_tx,
        wake,
        false,
    )
    .unwrap();

    // Select index 2 (`Specific (Session Only — no hardware ID): Fallback Panel`) in monitor combo:
    let cmb_mon = sw.monitor_combo_hwnd().unwrap();
    unsafe {
        let _ = SendMessageW(cmb_mon, CB_SETCURSEL, Some(WPARAM(2)), Some(LPARAM(0)));
        let wp = WPARAM(((CBN_SELCHANGE as usize) << 16) | 301usize);
        let _ = SendMessageW(sw.hwnd(), WM_COMMAND, Some(wp), Some(LPARAM(0)));
    }
    sw.trigger_apply_for_test(false);

    let session_cfg = match set_rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        SettingsUiEvent::ApplyRequested { draft, .. } => *draft,
        other => panic!("Expected ApplyRequested, got {other:?}"),
    };
    assert_eq!(session_cfg.monitor_mode, MonitorMode::Specific);
    assert_eq!(session_cfg.monitor_device_path, r"gdi://\\.\DISPLAY2");
    assert!(session_cfg.has_non_persistent_specific_monitor());

    // Verify UI preview warns that session-only display will not be written to `config.toml`:
    let host_mem = SystemMemorySnapshot {
        total_phys_bytes: 16 * 1024 * (MIB as u64),
        avail_phys_bytes: 8 * 1024 * (MIB as u64),
        remaining_commit_bytes: 8 * 1024 * (MIB as u64),
    };
    let eval = evaluate_settings_draft(&hw_cfg, &session_cfg, host_mem, 0).unwrap();
    assert!(
        eval.impact_summary_line.contains("Session-only display"),
        "Expected clear UI session-only warning, got: {}",
        eval.impact_summary_line
    );

    // 3. Persist `session_cfg` BOTH with `hw_cfg` fallback and without fallback -> `gdi://` must NEVER appear in TOML!
    let mut session_with_other_edit = session_cfg.clone();
    session_with_other_edit.buffer_seconds = 180;

    let notice_fb = session_with_other_edit
        .save_to_atomic_with_fallback(&toml_with_fallback, Some(&hw_cfg))
        .unwrap();
    assert!(notice_fb.is_some());
    let raw_fb_toml = fs::read_to_string(&toml_with_fallback).unwrap();
    assert!(
        !raw_fb_toml.to_ascii_lowercase().contains("gdi://"),
        "Transient gdi:// identifier leaked into config.toml!\n{raw_fb_toml}"
    );
    assert!(raw_fb_toml.contains("DISPLAY#AUS27A1"));
    assert!(raw_fb_toml.contains("seconds = 180"));

    session_with_other_edit
        .save_to_atomic(&toml_no_fallback)
        .unwrap();
    let raw_nofb_toml = fs::read_to_string(&toml_no_fallback).unwrap();
    assert!(
        !raw_nofb_toml.to_ascii_lowercase().contains("gdi://"),
        "Transient gdi:// identifier leaked into config.toml!\n{raw_nofb_toml}"
    );
    assert!(raw_nofb_toml.contains(r#"mode = "primary""#));

    drop(sw);
    drop(cw);
    let _ = fs::remove_dir_all(&tmp_dir);
}

/// Fix #12 Regression: Manual Pause clears private buffered history, bumps `privacy_revision`,
/// and rejects `F8` / `Alt+F10` replay saves while manually paused (`UPGRADE_PLAN.md:97`).
#[test]
fn regression_p2_12_manual_pause_clears_private_history_bumps_privacy_and_rejects_saves() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out_dir = std::env::temp_dir().join(format!("fc_p2_fix12_{}", std::process::id()));
    let cfg = FlashClipConfig {
        monitor_mode: MonitorMode::Specific,
        monitor_device_path: r"\\?\DISPLAY#TEST_NO_DISPLAY_FIX12#1".to_string(),
        audio_mode: AudioMode::IncludeAll,
        output_dir: out_dir.clone(),
        ..Default::default()
    };
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);
    let mut engine = CaptureEngine::start_with_ui(&cfg, ui_tx, None);

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < wait_deadline {
        if matches!(engine.status().phase, RuntimePhase::WaitingForDisplay(_)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // 1. Seed buffered private gameplay video + audio history before Manual Pause:
    let rev_before_pause = engine.privacy_gate().current_revision();
    let cur_epoch = engine.status().epoch;
    {
        let mut rb = engine.ring_buffer().lock();
        rb.start_new_epoch_with_privacy(
            cur_epoch,
            rev_before_pause,
            Some(sample_video_cfg()),
            Some(sample_audio_cfg()),
            "PrivateSession",
        );
        assert!(rb.push_video_packet_epoch(
            cur_epoch,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 7, 7, 7][..]),
                pts_hns: 0,
                duration_hns: 1_000_000,
                is_keyframe: true,
            }
        ));
        assert!(rb.push_audio_packet_epoch(
            cur_epoch,
            EncodedPacket {
                data: Arc::from(&[0xAA, 0xBB, 0xCC][..]),
                pts_hns: 0,
                duration_hns: 213_333,
                is_keyframe: true,
            }
        ));
        assert!(rb.snapshot().is_some());
    }

    // 2. Trigger Manual Pause -> MUST bump `privacy_revision`, purge RAM ring buffer, and emit `PrivacyBoundaryReset`:
    engine.send_cmd(SupervisorCmd::Pause(PauseReason::Manual));
    let pause_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < pause_deadline {
        if engine.status().phase == RuntimePhase::Paused(PauseReason::Manual) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        engine.status().phase,
        RuntimePhase::Paused(PauseReason::Manual)
    );
    assert!(
        engine.privacy_gate().current_revision() > rev_before_pause,
        "Manual Pause must bump privacy_revision"
    );
    assert!(
        !engine
            .privacy_gate()
            .admits_clipboard_copy(rev_before_pause),
        "Pre-pause save outcomes must be blocked from clipboard auto-copy"
    );
    {
        let rb = engine.ring_buffer().lock();
        assert_eq!(
            rb.gop_count(),
            0,
            "Manual Pause failed to clear buffered GOPs"
        );
        assert!(
            rb.latest_audio_end_pts_hns().is_none() && rb.total_bytes() == 0,
            "Manual Pause failed to clear buffered audio packets"
        );
        assert!(rb.snapshot().is_none());
    }

    // 3. Pressing `F8` (`QuickDiscord`) or `Alt+F10` (`FullReplay`) while manually paused MUST be rejected:
    engine.send_cmd(SupervisorCmd::Save {
        job_id: 1201,
        kind: SaveKind::QuickDiscord,
        pressed_qpc_hns: 0,
        clipboard_seq: 1,
        privacy_revision: engine.privacy_gate().current_revision(),
    });
    engine.send_cmd(SupervisorCmd::Save {
        job_id: 1202,
        kind: SaveKind::FullReplay,
        pressed_qpc_hns: 0,
        clipboard_seq: 1,
        privacy_revision: engine.privacy_gate().current_revision(),
    });

    let mut rejected_quick = false;
    let mut rejected_full = false;
    let rej_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < rej_deadline && (!rejected_quick || !rejected_full) {
        if let Ok(ev) = ui_rx.recv_timeout(Duration::from_millis(50)) {
            match ev {
                UiEvent::SaveRejectedEmpty {
                    job_id: 1201,
                    kind: SaveKind::QuickDiscord,
                    reason,
                } => {
                    assert!(reason.to_ascii_lowercase().contains("paused"));
                    rejected_quick = true;
                }
                UiEvent::SaveRejectedEmpty {
                    job_id: 1202,
                    kind: SaveKind::FullReplay,
                    reason,
                } => {
                    assert!(reason.to_ascii_lowercase().contains("paused"));
                    rejected_full = true;
                }
                UiEvent::SaveCompleted(res) => {
                    panic!("Replay save must NOT execute while manually paused! {res:?}");
                }
                _ => {}
            }
        }
    }
    assert!(rejected_quick && rejected_full);

    engine.stop_and_join();
    let _ = fs::remove_dir_all(&out_dir);
}

// ============================================================================
// Phase 2 Static Sign-Off Review Regressions (cd1c84b..a4af0c6 Fixes 1 ..= 8)
// ============================================================================

/// Sign-Off Fix #1 (P0): Re-entrant `DestroyWindow` / `WM_NCDESTROY` inside an active `wndproc` frame
/// keeps the `Rc<UserData>` alive until the outer handler exits with zero UAF, zero leak, and zero double-free.
#[test]
fn regression_p2_signoff_01_reentrant_destroy_window_inside_wndproc_preserves_rc_userdata_without_uaf()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 1. ControlWindow re-entrant `DestroyWindow` inside `control_wnd_proc`:
    let (cw_re_tx, cw_re_rx) = bounded(16);
    let cw_re = ControlWindow::create(cw_re_tx).unwrap();
    let cw_re_hwnd = cw_re.hwnd();
    let rc_after_cw = unsafe {
        SendMessageW(
            cw_re_hwnd,
            WM_APP_TEST_REENTRANT_DESTROY,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
        .0
    };
    assert_eq!(
        rc_after_cw, 1,
        "Outer control_wnd_proc must retain strong_count == 1 after WM_NCDESTROY dropped window Rc"
    );
    assert!(!unsafe { IsWindow(Some(cw_re_hwnd)).as_bool() });
    assert!(cw_re_rx.try_recv().is_ok());
    drop(cw_re);

    // 2. SettingsWindow & TrimWindow re-entrant `DestroyWindow` inside `wndproc` while holding `SuppressNotificationsGuard`:
    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();

    let set_base = live_settings_userdata_count();
    let cfg = FlashClipConfig {
        fps: 60,
        ..Default::default()
    };
    let (set_tx, set_rx) = bounded::<SettingsUiEvent>(8);
    let sw = SettingsWindow::open(&cfg, &[], &[], 0, set_tx, wake, false).unwrap();
    assert_eq!(live_settings_userdata_count(), set_base + 1);
    let sw_hwnd = sw.hwnd();

    let sw_res = unsafe {
        SendMessageW(
            sw_hwnd,
            WM_APP_TEST_REENTRANT_DESTROY,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
        .0
    };
    let sw_strong_during_outer = (sw_res >> 16) & 0xFFFF;
    let sw_fps_after_ncdestroy = sw_res & 0xFFFF;
    assert_eq!(
        sw_strong_during_outer, 1,
        "SettingsWindow outer wndproc must hold strong_count == 1 after re-entrant WM_NCDESTROY"
    );
    assert_eq!(
        sw_fps_after_ncdestroy, 60,
        "SettingsWindow state must remain readable in outer wndproc after WM_NCDESTROY"
    );
    assert!(!sw.is_alive());
    assert_eq!(
        live_settings_userdata_count(),
        set_base,
        "SettingsWindow Rc userdata must drop cleanly once outer wndproc exits"
    );
    assert!(matches!(
        set_rx.try_recv(),
        Ok(SettingsUiEvent::WindowClosed)
    ));
    drop(sw);

    let trim_base = live_trim_userdata_count();
    let empty_dir = std::env::temp_dir().join(format!("fc_signoff_fix1_{}", std::process::id()));
    let _ = fs::create_dir_all(&empty_dir);
    let (trim_tx, trim_rx) = bounded::<TrimUiEvent>(8);
    let tw = TrimWindow::open(empty_dir.clone(), None, trim_tx, wake, false).unwrap();
    assert_eq!(live_trim_userdata_count(), trim_base + 1);
    let tw_hwnd = tw.hwnd();

    let tw_res = unsafe {
        SendMessageW(
            tw_hwnd,
            WM_APP_TEST_REENTRANT_DESTROY,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
        .0
    };
    let tw_strong_during_outer = (tw_res >> 16) & 0xFFFF;
    let tw_root_ok_after_ncdestroy = tw_res & 0xFFFF;
    assert_eq!(
        tw_strong_during_outer, 1,
        "TrimWindow outer wndproc must hold strong_count == 1 after re-entrant WM_NCDESTROY"
    );
    assert_eq!(tw_root_ok_after_ncdestroy, 1);
    assert!(!tw.is_alive());
    assert_eq!(
        live_trim_userdata_count(),
        trim_base,
        "TrimWindow Rc userdata must drop cleanly once outer wndproc exits"
    );
    assert!(matches!(
        trim_rx.try_recv(),
        Ok(TrimUiEvent::WindowClosed {
            cancelled_job_id: None
        })
    ));
    drop(tw);

    let _ = fs::remove_dir_all(&empty_dir);
    drop(cw);
}

/// Sign-Off Fix #2 (P1): Multiple sequential `SetFocusGracePaused` transitions queued before drain
/// are all preserved in strict FIFO order with zero lost pause duration.
#[test]
fn regression_p2_signoff_02_sequential_focus_grace_paused_transitions_preserved_in_order() {
    let mailbox = AudioCommandMailbox::new();
    mailbox.push(AudioWorkerCmd::StartEpoch {
        epoch: 7,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
    });

    // Queue 5 sequential focus-grace pause/unpause transitions BEFORE draining:
    let seq = [
        (true, 0_i64),
        (false, 4_200_000_i64), // +420 ms pause interval #1
        (true, 0_i64),
        (false, 2_800_000_i64), // +280 ms pause interval #2
        (true, 0_i64),
    ];
    for &(paused, delta) in &seq {
        mailbox.push(AudioWorkerCmd::SetFocusGracePaused {
            epoch: 7,
            paused,
            added_paused_delta_hns: delta,
        });
    }

    let drained = mailbox.drain_commands_for_test();
    assert_eq!(
        drained.len(),
        1 + seq.len(),
        "AudioCommandMailbox lossily coalesced SetFocusGracePaused commands!"
    );

    let mut focus_paused = false;
    let mut paused_accum_hns = 0_i64;
    let mut observed_seq = Vec::new();
    for (_gen, cmd) in drained.into_iter().skip(1) {
        match cmd {
            AudioWorkerCmd::SetFocusGracePaused {
                epoch,
                paused,
                added_paused_delta_hns,
            } => {
                assert_eq!(epoch, 7);
                observed_seq.push((paused, added_paused_delta_hns));
                apply_focus_grace_pause_transition(
                    &mut focus_paused,
                    &mut paused_accum_hns,
                    paused,
                    added_paused_delta_hns,
                )
                .expect("valid non-overflowing focus-grace pause delta");
            }
            other => panic!("Expected SetFocusGracePaused, got {other:?}"),
        }
    }

    assert_eq!(observed_seq.as_slice(), &seq);
    assert!(focus_paused);
    assert_eq!(
        paused_accum_hns, 7_000_000,
        "Expected exact sum 420ms + 280ms = 700ms (7,000,000 hns), got {paused_accum_hns}"
    );
}

/// Sign-Off Fix #3 (P1): Simultaneous output device change + default microphone change
/// still delivers `AudioControlEvent::PrivacyRouteChanged` and bumps `privacy_revision`.
#[test]
fn regression_p2_signoff_03_simultaneous_output_and_mic_change_delivers_privacy_route_changed() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 1,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: true,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    audio_ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 1,
        origin_qpc_hns: flashclip::timeline::qpc_now_hns(),
    });

    // Wait for initial EpochFormat on epoch 1:
    let init_deadline = Instant::now() + Duration::from_secs(2);
    let mut started = false;
    while Instant::now() < init_deadline && !started {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 1, .. }) {
                started = true;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(started);

    // Fire BOTH `render_endpoint_changed = true` AND `capture_endpoint_changed = true` in the same cycle!
    audio_ctrl.send(AudioWorkerCmd::SimulateSimultaneousRenderAndMicChange {
        epoch: 1,
        new_default_mic_id: "new_usb_headset_capture_endpoint".to_string(),
    });

    let mut saw_privacy_route_changed = false;
    let ev_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ev_deadline && !saw_privacy_route_changed {
        for ev in audio_ctrl.drain_control_events() {
            if let AudioControlEvent::PrivacyRouteChanged { epoch: 1, .. } = ev {
                saw_privacy_route_changed = true;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_privacy_route_changed,
        "Simultaneous render + capture device change masked PrivacyRouteChanged!"
    );

    // Verify supervisor privacy reset bumps `privacy_revision` and purges old-mic history:
    let gate = PrivacyClipboardGate::new();
    let mut sup_epoch = 1u64;
    let mut sup_priv = gate.current_revision();
    let old_priv = sup_priv;
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(8);
    apply_privacy_boundary_epoch_reset(
        &mut sup_epoch,
        &mut sup_priv,
        &gate,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert_eq!(sup_epoch, 2);
    assert!(sup_priv > old_priv);
    assert!(!gate.admits_clipboard_copy(old_priv));
    assert!(matches!(
        ui_rx.try_recv(),
        Ok(UiEvent::PrivacyBoundaryReset)
    ));

    audio_ctrl.shutdown_and_join();
}

/// Sign-Off Fix #4 (P1): Default microphone present in Windows but repeatedly failing to open
/// across periodic retry ticks causes ZERO `PrivacyRouteChanged` storms, ZERO pipeline rebuilds, and ZERO ring-buffer wipes.
#[test]
fn regression_p2_signoff_04_default_mic_open_failures_never_storm_privacy_or_wipe_ring_buffer() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(128);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 1,
        mode: AudioMode::GameOnly, // Synthesizes 48 kHz silence packets continuously without speakers
        bitrate_bps: 128_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: true,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    audio_ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 1,
        origin_qpc_hns: flashclip::timeline::qpc_now_hns() - 2_000_000,
    });

    // Configure default mic `"present_but_denied_mic"` to fail every open attempt across accelerated 35ms retry ticks:
    audio_ctrl.send(AudioWorkerCmd::SimulatePersistentMicOpenFailure {
        epoch: 1,
        default_mic_id: "present_but_denied_mic".to_string(),
        retry_interval_ms: 35,
    });

    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(
            1,
            1,
            Some(sample_video_cfg()),
            Some(sample_audio_cfg()),
            "Apex",
        );
        assert!(g.push_video_packet_epoch(
            1,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 1, 2, 3, 4][..]),
                pts_hns: 0,
                duration_hns: 1_000_000,
                is_keyframe: true,
            }
        ));
    }

    // Drain events across ~320 ms (~9 consecutive retry ticks!):
    let run_until = Instant::now() + Duration::from_millis(320);
    let mut privacy_events = 0usize;
    let mut invalidated_events = 0usize;
    let mut ingested_aac = 0usize;

    while Instant::now() < run_until {
        for ev in audio_ctrl.drain_control_events() {
            match ev {
                AudioControlEvent::PrivacyRouteChanged { .. } => privacy_events += 1,
                AudioControlEvent::RouteInvalidated { .. } => invalidated_events += 1,
                _ => {}
            }
        }
        while let Ok(msg) = pkt_rx.try_recv() {
            if rb.lock().push_audio_packet_epoch(msg.epoch, msg.packet) {
                ingested_aac += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    assert_eq!(
        privacy_events, 0,
        "Repeated failed mic open emitted PrivacyRouteChanged storm!"
    );
    assert_eq!(
        invalidated_events, 0,
        "Repeated failed mic open emitted RouteInvalidated rebuild storm!"
    );
    assert!(
        ingested_aac > 0,
        "System/game AAC stream should continue running uninterrupted during failed mic opens"
    );
    assert_eq!(
        rb.lock().gop_count(),
        1,
        "Ring buffer GOP history must remain untouched across repeated mic open failures"
    );

    audio_ctrl.shutdown_and_join();
}

/// Sign-Off Fix #5 (P1): Pre-queued `UiEvent::SaveCompleted` for a `trim_job_id` cancelled/closed
/// in the same STA loop turn is strictly suppressed and NEVER copied to the clipboard.
#[test]
fn regression_p2_signoff_05_same_turn_trim_close_suppresses_already_queued_save_completed() {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();

    let empty_dir = std::env::temp_dir().join(format!("fc_signoff_fix5_{}", std::process::id()));
    let _ = fs::create_dir_all(&empty_dir);

    let cancelled_jobs = CancelledJobTracker::new();
    let privacy_gate = PrivacyClipboardGate::new();
    let live_rev = privacy_gate.current_revision();

    let (trim_tx, trim_rx) = bounded::<TrimUiEvent>(16);
    let (ui_tx, ui_rx) = bounded::<UiEvent>(16);

    let mut trim_win = Some(
        TrimWindow::open_with_cancel_tracker(
            empty_dir.clone(),
            None,
            trim_tx,
            wake,
            cancelled_jobs.clone(),
            false,
        )
        .unwrap(),
    );

    let trim_job_id = trim_win
        .as_ref()
        .unwrap()
        .begin_trim_job_for_test(empty_dir.join("src.mp4"), 0, 10 * HNS_PER_SEC)
        .unwrap();
    // Drain initial RequestTrim submission event:
    assert!(matches!(
        trim_rx.try_recv(),
        Ok(TrimUiEvent::RequestTrim { job_id, .. }) if job_id == trim_job_id
    ));

    // Simulate race: background SaveWorker finishes `trim_job_id` and queues `SaveCompleted(Ok)` into `ui_rx`
    // BEFORE the user closes `TrimWindow` in the same STA turn!
    let fake_share = empty_dir.join("clip_trim_discord.mp4");
    ui_tx
        .send(UiEvent::SaveCompleted(Ok(Box::new(SaveOutcome {
            job_id: trim_job_id,
            kind: SaveKind::TrimDiscord,
            privacy_revision: live_rev,
            game_name: "Apex".to_string(),
            master_path: None,
            master_bytes: None,
            share_path: Some(fake_share.clone()),
            share_bytes: Some(500_000),
            share_plan: None,
            duration_secs: 10.0,
            elapsed_ms: 120,
            clipboard: ClipboardStatus::ReadyToCopy {
                path: fake_share,
                press_seq: 1,
            },
            play_chime: false,
            warning: None,
        }))))
        .unwrap();

    // User closes TrimWindow (`WM_CLOSE`):
    unsafe {
        let _ = SendMessageW(
            trim_win.as_ref().unwrap().hwnd(),
            WM_CLOSE,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        );
    }

    // 1. Synchronous wndproc check: `cancelled_jobs` ALREADY recorded `trim_job_id` during `WM_NCDESTROY`!
    assert!(
        cancelled_jobs.is_cancelled(trim_job_id),
        "TrimWindow close must synchronously mark trim_job_id cancelled in wndproc!"
    );

    // 2. Run STA turn in production order (`drain_trim_ui_events` BEFORE `ui_rx`):
    let mut cancel_cmds = Vec::new();
    drain_trim_ui_events(
        &trim_rx,
        &mut trim_win,
        &cancelled_jobs,
        false,
        |jid| cancel_cmds.push(jid),
        |_, _, _, _| panic!("Unexpected RequestTrim"),
    );
    assert!(trim_win.is_none());
    assert_eq!(cancel_cmds, vec![trim_job_id]);

    let mut clipboard_copies_performed = 0usize;
    while let Ok(uev) = ui_rx.try_recv() {
        if let UiEvent::SaveCompleted(Ok(outcome)) = uev
            && admits_outcome_auto_clipboard_copy(
                &outcome,
                &cancelled_jobs,
                &privacy_gate,
                false,
                false,
            )
        {
            clipboard_copies_performed += 1;
        }
    }
    assert_eq!(
        clipboard_copies_performed, 0,
        "Pre-queued SaveCompleted for cancelled trim_job_id leaked to clipboard!"
    );

    let _ = fs::remove_dir_all(&empty_dir);
    drop(cw);
}

/// Sign-Off Fix #6 (P1): Final cancellation check immediately before atomic publish AND `TempFileGuard`
/// temp-file cleanup on both late cancellation and publish failure (zero orphaned `.partial.mp4` files).
#[test]
fn regression_p2_signoff_06_late_cancel_and_publish_failure_remove_temp_file_with_zero_orphans() {
    use std::sync::atomic::AtomicBool;

    let work_dir = std::env::temp_dir().join(format!("fc_signoff_fix6_{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).unwrap();

    // Case A: Late cancellation flag becomes `true` right before atomic publish:
    let partial_a = work_dir.join(".clip_late_cancel.partial.mp4");
    fs::write(&partial_a, b"synthetic mp4 bytes A").unwrap();
    assert!(partial_a.exists());

    let cancel_flag = AtomicBool::new(true);
    let res_a = publish_guarded_partial_with_limit(
        TempFileGuard::new(partial_a.clone()),
        &work_dir,
        "clip_20261227_130000_001",
        "_trim_discord",
        Some(&cancel_flag),
        1000,
    );
    assert!(
        res_a.is_err(),
        "Late cancellation right before publish must abort publish"
    );
    assert!(
        !partial_a.exists(),
        "TempFileGuard failed to delete .partial.mp4 on late cancellation!"
    );
    assert!(
        !work_dir
            .join("clip_20261227_130000_001_trim_discord.mp4")
            .exists(),
        "Cancelled export must not publish final .mp4"
    );

    // Case B1: Publish failure due to missing target directory (`MoveFileExW` error):
    let partial_b1 = work_dir.join(".clip_pub_fail_dir.partial.mp4");
    fs::write(&partial_b1, b"synthetic mp4 bytes B1").unwrap();
    let missing_target_dir = work_dir.join("nonexistent_subdir_for_movefile");
    let not_cancelled = AtomicBool::new(false);
    let res_b1 = publish_guarded_partial_with_limit(
        TempFileGuard::new(partial_b1.clone()),
        &missing_target_dir,
        "clip_20261227_130000_002",
        "_trim_discord",
        Some(&not_cancelled),
        10,
    );
    assert!(
        res_b1.is_err(),
        "Publish into nonexistent directory must fail"
    );
    assert!(
        !partial_b1.exists(),
        "Orphaned .partial.mp4 left on disk after MoveFileExW publish failure!"
    );

    // Case B2: Publish failure due to disambiguator exhaustion (`max_attempts = 1` when target exists):
    let existing_final = work_dir.join("clip_20261227_130000_003_trim_discord.mp4");
    fs::write(&existing_final, b"pre-existing clip").unwrap();
    let partial_b2 = work_dir.join(".clip_pub_fail_exhaust.partial.mp4");
    fs::write(&partial_b2, b"synthetic mp4 bytes B2").unwrap();
    let res_b2 = publish_guarded_partial_with_limit(
        TempFileGuard::new(partial_b2.clone()),
        &work_dir,
        "clip_20261227_130000_003",
        "_trim_discord",
        Some(&not_cancelled),
        1,
    );
    assert!(res_b2.is_err());
    assert!(
        !partial_b2.exists(),
        "Orphaned .partial.mp4 left on disk after disambiguator exhaustion!"
    );
    assert_eq!(
        fs::read(&existing_final).unwrap(),
        b"pre-existing clip",
        "Pre-existing MP4 must remain untouched"
    );

    // Case C: Successful publish disarms `TempFileGuard` cleanly:
    let partial_c = work_dir.join(".clip_pub_ok.partial.mp4");
    fs::write(&partial_c, b"valid final payload").unwrap();
    let final_c = publish_guarded_partial_with_limit(
        TempFileGuard::new(partial_c.clone()),
        &work_dir,
        "clip_20261227_130000_004",
        "_trim_discord",
        Some(&not_cancelled),
        10,
    )
    .unwrap();
    assert!(!partial_c.exists());
    assert_eq!(fs::read(&final_c).unwrap(), b"valid final payload");

    let _ = fs::remove_dir_all(&work_dir);
}

/// Sign-Off Fix #7 (P1): Leaving a game in `AudioMode::GameOnly` (while the game stays alive in the background)
/// transitions cleanly ONCE and does NOT resurrect `active_game_identity` or thrash/wipe the ring buffer across 15+ 250ms polls.
#[test]
fn regression_p2_signoff_07_leaving_game_in_game_only_never_resurrects_identity_or_thrashes() {
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let mut tracker = ActiveGameTracker::new();
    let mut frozen_unfocused: Option<String> = None;
    let mut active_id: Option<GameIdentity> = None;
    let t0 = Instant::now();

    let bg_alive_game = EligibleGameWindow {
        hwnd_raw: 0x7777_0001,
        pid: 9100,
        create_time_100ns: 133_999_000_000_000_000,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 0x1001,
    };

    // 1. User is playing `eldenring` on Primary monitor in `AudioMode::GameOnly`:
    let d_enter = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        t0,
        ForegroundFocusSample::EligibleGame(bg_alive_game.clone()),
        Some(0x1001),
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(d_enter.rebuild_epoch);
    assert_eq!(active_id, Some(bg_alive_game.identity()));

    // 2. User Alt-Tabs to Chrome/Desktop (`NonGameDesktopApp`) while `eldenring` stays ALIVE in background:
    let d_leave = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &[],
        t0 + Duration::from_millis(250),
        ForegroundFocusSample::NonGameDesktopApp,
        Some(0x1001),
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(
        d_leave.rebuild_epoch,
        "First poll leaving game in GameOnly must rotate epoch once to stop capturing departed game audio"
    );
    assert!(active_id.is_none());
    assert!(
        tracker.last_seen_eligible().is_none(),
        "Leaving game to NonGameDesktopApp must clear stale last_seen_eligible"
    );

    // Simulate supervisor epoch rebuild (`bound_identity_opt == None`, `eldenring` process STILL alive!):
    let resolved = resolve_epoch_game_audio_target_for_policy(
        tracker.pinned_exe_stem(),
        &[],
        &mut active_id,
        None,
        tracker.last_seen_eligible(),
        |_pid, _ct| true, // Background game is still alive!
    );
    assert!(
        resolved.game_target.is_none(),
        "GameOnly must stay fail-closed (no audio target) after leaving game!"
    );
    assert!(
        active_id.is_none(),
        "resolve_epoch_game_audio_target_for_policy must NEVER resurrect departed game identity!"
    );

    // Seed 3 GOPs into the new desktop epoch:
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(2, 1, Some(sample_video_cfg()), None, "Desktop");
        for idx in 0..3 {
            assert!(g.push_video_packet_epoch(
                2,
                EncodedPacket {
                    data: Arc::from(&[0, 0, 0, 1, 0x65, idx as u8][..]),
                    pts_hns: (idx as i64) * HNS_PER_SEC,
                    duration_hns: HNS_PER_SEC,
                    is_keyframe: true,
                }
            ));
        }
        assert_eq!(g.gop_count(), 3);
    }

    // 3. Run 16 consecutive 250 ms polls on Desktop (`NonGameDesktopApp`) while `eldenring` remains alive:
    for step in 0..16u64 {
        let dec = reconcile_foreground_game_poll(
            MonitorMode::Primary,
            AudioMode::GameOnly,
            &[],
            t0 + Duration::from_millis(500 + step * 250),
            ForegroundFocusSample::NonGameDesktopApp,
            Some(0x1001),
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(
            !dec.rebuild_epoch && !dec.request_keyframe,
            "Poll #{step} thrashed after leaving game in GameOnly: {dec:?}"
        );
        assert!(active_id.is_none());
        assert!(!is_eligible_game_vetoing_idle(
            &mut active_id,
            tracker.accepted_game(),
            &frozen_unfocused,
            false,
            |_, _| true
        ));
    }
    assert_eq!(
        rb.lock().gop_count(),
        3,
        "Ring buffer was wiped during post-game desktop polls!"
    );
}

/// Sign-Off Fix #8 (P1): Switching `Specific` (holding `gdi://DISPLAY1`) -> `Primary` or `ActiveGame`
/// and saving `config.toml` writes ZERO `gdi://` strings to disk under every mode transition.
#[test]
fn regression_p2_signoff_08_switching_specific_gdi_to_primary_or_active_game_writes_zero_gdi_strings()
 {
    let tmp_dir = std::env::temp_dir().join(format!("fc_signoff_fix8_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();

    let mut cfg = FlashClipConfig {
        monitor_mode: MonitorMode::Specific,
        monitor_device_path: r"gdi://\\.\DISPLAY1".to_string(),
        ..Default::default()
    };

    // 1. Transition `Specific(gdi://...) -> Primary` WITHOUT manually clearing `monitor_device_path` first:
    cfg.monitor_mode = MonitorMode::Primary;
    let p_primary_direct = tmp_dir.join("primary_direct.toml");
    cfg.save_to_atomic(&p_primary_direct).unwrap();
    let raw_pri_direct = fs::read_to_string(&p_primary_direct).unwrap();
    assert!(
        !raw_pri_direct.to_ascii_lowercase().contains("gdi://"),
        "gdi:// leaked into TOML after Specific -> Primary!\n{raw_pri_direct}"
    );
    assert!(raw_pri_direct.contains(r#"mode = "primary""#));
    assert!(raw_pri_direct.contains(r#"device_path = """#));

    // 2. Transition `Specific(gdi://...) -> ActiveGame` WITHOUT manually clearing `monitor_device_path` first,
    // saving via `save_to_atomic_with_fallback`:
    let mut cfg_ag = FlashClipConfig {
        monitor_mode: MonitorMode::ActiveGame,
        monitor_device_path: "gdi://DISPLAY1".to_string(),
        ..Default::default()
    };
    let prev_disk = FlashClipConfig::default();
    let p_ag_fb = tmp_dir.join("active_game_fb.toml");
    let notice = cfg_ag
        .save_to_atomic_with_fallback(&p_ag_fb, Some(&prev_disk))
        .unwrap();
    assert!(notice.is_none());
    let raw_ag = fs::read_to_string(&p_ag_fb).unwrap();
    assert!(
        !raw_ag.to_ascii_lowercase().contains("gdi://"),
        "gdi:// leaked into TOML after Specific -> ActiveGame!\n{raw_ag}"
    );
    assert!(raw_ag.contains(r#"mode = "active_game""#));
    assert!(raw_ag.contains(r#"device_path = """#));

    // 3. `validate_and_normalize` also scrubs stale `gdi://` under `Primary` / `ActiveGame` in memory:
    cfg_ag.validate_and_normalize().unwrap();
    assert!(
        cfg_ag.monitor_device_path.is_empty(),
        "validate_and_normalize must scrub stale gdi:// path when monitor_mode != Specific"
    );

    let _ = fs::remove_dir_all(&tmp_dir);
}

// ============================================================================
// Final Static Sign-Off Regressions (`a4af0c6..6ff3ea5` Fixes 1 ..= 4)
// ============================================================================

/// Final Sign-Off Fix #1 (P1): Concurrent `PrivacyRouteChanged` + `EncoderFailed` in the same epoch
/// BOTH bump `privacy_revision` / flush buffered history AND monotonically escalate `recovery_attempt`
/// all the way to `RuntimePhase::Faulted` (regardless of arrival order).
#[test]
fn regression_p2_final_01_concurrent_privacy_route_changed_and_encoder_failed_both_flush_and_escalate_to_faulted()
 {
    let mailbox = AudioControlMailbox::new(None);

    // 1. Verify `AudioControlMailbox::publish` preserves BOTH events in either publish order:
    mailbox.publish(AudioControlEvent::EncoderFailed {
        epoch: 1,
        error: "MFT ProcessOutput E_FAIL".to_string(),
    });
    mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
        epoch: 1,
        privacy_event_seq: next_privacy_event_seq(),
        reason: "Default mic switched".to_string(),
    });
    let batch1 = mailbox.drain();
    assert!(
        batch1
            .iter()
            .any(|e| matches!(e, AudioControlEvent::PrivacyRouteChanged { epoch: 1, .. }))
            && batch1
                .iter()
                .any(|e| matches!(e, AudioControlEvent::EncoderFailed { epoch: 1, .. })),
        "AudioControlMailbox dropped either PrivacyRouteChanged or EncoderFailed: {batch1:?}"
    );

    // 2. Drive 8 consecutive concurrent (PrivacyRouteChanged + EncoderFailed) batches (alternating publish order)
    // through `process_drained_audio_control_batch` and verify BOTH privacy flush AND escalation to `Faulted`:
    let privacy_gate = PrivacyClipboardGate::new();
    let mut epoch = 10u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Active {
        device_label: "Default Mic".to_string(),
        muted: false,
    };
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(16);
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);

    for step in 1..=8u32 {
        let cur_ep = epoch;
        let pre_batch_rev = active_privacy_rev;
        let mut epoch_health = Some(EpochHealthGate::new(
            cur_ep,
            AudioMode::IncludeAll,
            Instant::now(),
        ));

        // Seed buffered video + audio in the ring AND a pending packet in `pkt_rx` for `cur_ep`:
        {
            let mut g = rb.lock();
            g.start_new_epoch_with_privacy(
                cur_ep,
                pre_batch_rev,
                Some(sample_video_cfg()),
                Some(sample_audio_cfg()),
                "Apex",
            );
            assert!(g.push_video_packet_epoch(
                cur_ep,
                EncodedPacket {
                    data: Arc::from(&[0, 0, 0, 1, 0x65, step as u8][..]),
                    pts_hns: 0,
                    duration_hns: HNS_PER_SEC,
                    is_keyframe: true,
                }
            ));
            assert!(g.push_audio_packet_epoch(
                cur_ep,
                EncodedPacket {
                    data: Arc::from(&[0x11, 0x22, 0x33][..]),
                    pts_hns: 0,
                    duration_hns: 213_333,
                    is_keyframe: true,
                }
            ));
        }
        pkt_tx
            .send(AudioPacketMsg {
                epoch: cur_ep,
                packet: EncodedPacket {
                    data: Arc::from(&[0xAA, 0xBB][..]),
                    pts_hns: 213_333,
                    duration_hns: 213_333,
                    is_keyframe: true,
                },
            })
            .unwrap();

        if step % 2 == 1 {
            mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
                epoch: cur_ep,
                privacy_event_seq: next_privacy_event_seq(),
                reason: "Default mic switched".to_string(),
            });
            mailbox.publish(AudioControlEvent::EncoderFailed {
                epoch: cur_ep,
                error: format!("AAC MFT error #{step}"),
            });
        } else {
            mailbox.publish(AudioControlEvent::EncoderFailed {
                epoch: cur_ep,
                error: format!("AAC MFT error #{step}"),
            });
            mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
                epoch: cur_ep,
                privacy_event_seq: next_privacy_event_seq(),
                reason: "Default mic switched".to_string(),
            });
        }

        let out = process_drained_audio_control_batch(
            mailbox.drain(),
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );

        // A) Privacy flush invariant MUST have executed:
        assert_eq!(epoch, cur_ep + 1, "Epoch must advance on privacy change");
        assert!(active_privacy_rev > pre_batch_rev);
        assert!(
            !privacy_gate.admits_clipboard_copy(pre_batch_rev),
            "Pre-change privacy_revision must be invalidated"
        );
        assert_eq!(rb.lock().gop_count(), 0, "Ring buffer must be flushed");
        assert_eq!(rb.lock().total_bytes(), 0);
        assert!(
            pkt_rx.is_empty(),
            "Queued pre-change audio packets must be drained"
        );
        assert!(matches!(
            ui_rx.try_recv(),
            Ok(UiEvent::PrivacyBoundaryReset)
        ));

        // B) EncoderFailed escalation MUST ALSO have executed (never swallowed as stale-epoch!):
        assert_eq!(
            recovery_attempt, step,
            "PrivacyRouteChanged swallowed concurrent EncoderFailed at step #{step}!"
        );
        assert!(epoch_health.is_none());
        assert!(out.retire_pipeline && out.stop_audio_stream && out.cancel_active_save);
        assert!(
            !out.force_rebuild,
            "EncoderFailed backoff / Faulted must not be bypassed by immediate force_rebuild"
        );

        if step < 8 {
            assert!(matches!(
                current_phase,
                RuntimePhase::Recovering { attempt, .. } if attempt == step
            ));
        } else {
            assert!(
                matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("Audio encoder failure")),
                "Expected escalation to RuntimePhase::Faulted on 8th concurrent failure, got {current_phase:?}"
            );
        }
    }
}

/// Final Sign-Off Fix #2 (P1): Default-mic change notification arriving in the race window AFTER the
/// initial mic poll (`1a`) and RIGHT BEFORE the render-output invalidation check (`1b`) still emits
/// `AudioControlEvent::PrivacyRouteChanged` and bumps `privacy_revision` (never masked by `RouteInvalidated`).
#[test]
fn regression_p2_final_02_mic_change_arriving_right_before_render_rebuild_emits_privacy_route_changed()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 1,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: true,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    audio_ctrl.send(AudioWorkerCmd::SetVideoOrigin {
        epoch: 1,
        origin_qpc_hns: flashclip::timeline::qpc_now_hns(),
    });

    let init_deadline = Instant::now() + Duration::from_secs(2);
    let mut started = false;
    while Instant::now() < init_deadline && !started {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 1, .. }) {
                started = true;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(started);

    // Trigger exact race: step `1a` sees `capture_endpoint_changed == false` and old mic ID,
    // then mic switches to `"late_race_mic_before_render"` right before `1b` processes `render_endpoint_changed == true`!
    audio_ctrl.send(AudioWorkerCmd::SimulateMicChangeRightBeforeRenderRebuild {
        epoch: 1,
        new_default_mic_id: "late_race_mic_before_render".to_string(),
    });

    let mut saw_privacy_route_changed = false;
    let mut saw_plain_route_invalidated = false;
    let ev_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ev_deadline && !saw_privacy_route_changed {
        for ev in audio_ctrl.drain_control_events() {
            match ev {
                AudioControlEvent::PrivacyRouteChanged { epoch: 1, .. } => {
                    saw_privacy_route_changed = true;
                }
                AudioControlEvent::RouteInvalidated { epoch: 1, .. } => {
                    saw_plain_route_invalidated = true;
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    assert!(
        saw_privacy_route_changed,
        "Late mic notification right before render rebuild failed to emit PrivacyRouteChanged! (saw_plain_route_invalidated={saw_plain_route_invalidated})"
    );
    assert!(
        !saw_plain_route_invalidated,
        "Render rebuild raced ahead and emitted plain RouteInvalidated instead of PrivacyRouteChanged!"
    );

    // Verify supervisor batch handler bumps `privacy_revision`:
    let gate = PrivacyClipboardGate::new();
    let mut sup_epoch = 1u64;
    let mut sup_priv = gate.current_revision();
    let old_priv = sup_priv;
    let mut health = None;
    let mut route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut mic_st = EffectiveMicStatus::Off;
    let mut rec = 0;
    let mut retry = None;
    let mut phase = RuntimePhase::Ready;
    let mut last_err = None;
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(8);

    let out = process_drained_audio_control_batch(
        vec![AudioControlEvent::PrivacyRouteChanged {
            epoch: 1,
            privacy_event_seq: next_privacy_event_seq(),
            reason: "Default microphone and render output changed".to_string(),
        }],
        &mut sup_epoch,
        &mut sup_priv,
        &gate,
        &mut health,
        &mut route,
        &mut mic_st,
        &mut rec,
        &mut retry,
        &mut phase,
        &mut last_err,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(out.force_rebuild);
    assert_eq!(sup_epoch, 2);
    assert!(sup_priv > old_priv);
    assert!(!gate.admits_clipboard_copy(old_priv));
    assert!(matches!(
        ui_rx.try_recv(),
        Ok(UiEvent::PrivacyBoundaryReset)
    ));

    audio_ctrl.shutdown_and_join();
}

/// Final Sign-Off Fix #3 (P1): Cancellation triggered BETWEEN publish retry attempts aborts publish
/// before the next attempt and deletes the temp file; also verifies `TempFileGuard` / cleanup handling
/// for `ErrorKind::NotFound`, transient sharing failure recovery, and persistent non-`NotFound` errors.
#[test]
fn regression_p2_final_03_between_retry_cancellation_and_temp_cleanup_error_handling() {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    let work_dir = std::env::temp_dir().join(format!("fc_final_fix3_{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir).unwrap();

    // 1. Pre-create `disambig == 0` target (`clip_retry_test_trim_discord.mp4`) so publish must iterate to `disambig == 1`:
    let pre_existing_0 = work_dir.join("clip_retry_test_trim_discord.mp4");
    fs::write(&pre_existing_0, b"existing_0").unwrap();

    let partial = work_dir.join(".clip_between_retries.partial.mp4");
    fs::write(&partial, b"candidate_payload").unwrap();
    assert!(partial.exists());

    // `cancel_flag` starts `false` before publish, and flips to `true` BETWEEN attempt 0 and attempt 1!
    let cancel_flag = AtomicBool::new(false);
    let mut attempts_seen = Vec::new();
    let pub_res = publish_guarded_partial_with_hook(
        TempFileGuard::new(partial.clone()),
        &work_dir,
        "clip_retry_test",
        "_trim_discord",
        Some(&cancel_flag),
        10,
        |disambig| {
            attempts_seen.push(disambig);
            if disambig == 1 {
                cancel_flag.store(true, Ordering::Release);
            }
        },
    );

    assert!(
        pub_res.is_err(),
        "Cancellation triggered between publish retries must abort before publishing _1.mp4!"
    );
    assert_eq!(attempts_seen, vec![0, 1]);
    assert!(
        !partial.exists(),
        "TempFileGuard must delete .partial.mp4 when cancelled between retries!"
    );
    assert!(
        !work_dir.join("clip_retry_test_trim_discord_1.mp4").exists(),
        "Disambiguated _1.mp4 must NOT be created after between-retry cancellation!"
    );
    assert_eq!(fs::read(&pre_existing_0).unwrap(), b"existing_0");

    // 2. Cleanup error handling: `ErrorKind::NotFound` vs transient sharing failure vs persistent non-`NotFound`:
    let dummy_path = work_dir.join("dummy.partial.mp4");

    // 2a. `ErrorKind::NotFound` -> `AlreadyAbsent` immediately (1 call, no retries):
    let mut calls_nf = 0u32;
    let out_nf = remove_temp_file_with_retry_using(&dummy_path, 3, Duration::ZERO, |_p| {
        calls_nf += 1;
        Err(io::Error::new(io::ErrorKind::NotFound, "already gone"))
    });
    assert_eq!(out_nf, TempCleanupOutcome::AlreadyAbsent);
    assert_eq!(calls_nf, 1);

    // 2b. Transient sharing lock failing twice (`PermissionDenied`), succeeding on 3rd retry:
    let mut calls_transient = 0u32;
    let out_transient =
        remove_temp_file_with_retry_using(&dummy_path, 3, Duration::from_millis(1), |_p| {
            calls_transient += 1;
            if calls_transient < 3 {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "transient sharing violation",
                ))
            } else {
                Ok(())
            }
        });
    assert_eq!(
        out_transient,
        TempCleanupOutcome::RemovedAfterRetry { attempts: 3 }
    );
    assert_eq!(calls_transient, 3);

    // 2c. Persistent non-`NotFound` failure (real directory passed to `cleanup_temp_export_file` where `fs::remove_file` fails on Windows):
    let dir_as_file = work_dir.join("locked_or_dir.partial.mp4");
    fs::create_dir_all(&dir_as_file).unwrap();
    let out_failed = cleanup_temp_export_file(&dir_as_file);
    match out_failed {
        TempCleanupOutcome::Failed { last_error } => {
            assert!(
                !last_error.is_empty(),
                "Persistent non-NotFound cleanup failure must report diagnostic error details"
            );
        }
        other => {
            panic!("Expected TempCleanupOutcome::Failed for non-NotFound error, got {other:?}")
        }
    }

    let _ = fs::remove_dir_all(&work_dir);
}

/// Final Sign-Off Fix #4 (P1): Switching focus from an active game listed in `game_exes` to a non-transient
/// foreground app outside `game_exes` (and not pinned) clears `active_game_identity`, stops `GameOnly` targeting
/// cleanly without 250ms thrashing, and unblocks desktop Idle Auto-Pause (no stale Gamepad Veto).
#[test]
fn regression_p2_final_04_switching_to_non_game_exes_app_clears_identity_stops_game_only_and_unblocks_idle()
 {
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let mut tracker = ActiveGameTracker::new();
    let mut frozen_unfocused: Option<String> = None;
    let mut active_id: Option<GameIdentity> = None;
    let configured_game_exes = vec!["eldenring.exe".to_string()];
    let t0 = Instant::now();

    let listed_game = EligibleGameWindow {
        hwnd_raw: 0x9001,
        pid: 5150,
        create_time_100ns: 133_777_000_000_000_000,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 0x1001,
    };
    // `blender` is a real non-transient app (NOT in `NON_GAME_PROCESS_STEMS` and NOT in `configured_game_exes`):
    let non_listed_app = EligibleGameWindow {
        hwnd_raw: 0x9002,
        pid: 6260,
        create_time_100ns: 133_888_000_000_000_000,
        exe_stem: "blender".to_string(),
        game_name: "blender".to_string(),
        hmonitor_raw: 0x1001,
    };

    // 1. User focuses `eldenring` (listed in `game_exes`) in `Primary` + `GameOnly`:
    let d1 = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0,
        ForegroundFocusSample::EligibleGame(listed_game.clone()),
        Some(0x1001),
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(d1.rebuild_epoch);
    assert_eq!(active_id, Some(listed_game.identity()));
    assert_eq!(rb.lock().current_game_name(), "eldenring");
    assert!(is_eligible_game_vetoing_idle(
        &mut active_id,
        tracker.accepted_game(),
        &frozen_unfocused,
        false,
        |_, _| true
    ));

    // 2. Transient tray/taskbar click (`TransientShellOrSelf`) MUST still preserve `eldenring` attribution & identity:
    let d_tray = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(250),
        ForegroundFocusSample::TransientShellOrSelf,
        Some(0x1001),
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(!d_tray.rebuild_epoch && !d_tray.request_keyframe);
    assert_eq!(active_id, Some(listed_game.identity()));
    assert_eq!(rb.lock().current_game_name(), "eldenring");

    // 3. User switches focus to `blender` (non-transient app outside `game_exes`, while `eldenring` stays alive in background):
    let d_switch = reconcile_foreground_game_poll(
        MonitorMode::Primary,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(500),
        ForegroundFocusSample::EligibleGame(non_listed_app.clone()),
        Some(0x1001),
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(
        active_id.is_none(),
        "Switching to non-game_exes app left previous game's active_game_identity active!"
    );
    assert_eq!(rb.lock().current_game_name(), "Desktop");
    assert!(
        d_switch.rebuild_epoch,
        "Switching away from active game in GameOnly must rotate epoch once to stop recording game audio"
    );

    // Epoch rebuild resolves `game_target = None` (neither `eldenring` nor `blender` is targeted!):
    let resolved = resolve_epoch_game_audio_target_for_policy(
        tracker.pinned_exe_stem(),
        &configured_game_exes,
        &mut active_id,
        None,
        tracker.last_seen_eligible(),
        |_pid, _ct| true,
    );
    assert!(resolved.game_target.is_none());
    assert!(active_id.is_none());

    // Verify Gamepad Veto is cleared so desktop `idle_minutes` Auto-Pause engages cleanly:
    let veto_on_blender = is_eligible_game_vetoing_idle(
        &mut active_id,
        tracker.accepted_game(),
        &frozen_unfocused,
        false,
        |_pid, _ct| true,
    );
    assert!(
        !veto_on_blender,
        "Stale Gamepad Veto remained active after switching to non-game_exes app!"
    );
    assert_eq!(
        evaluate_idle_auto_pause_for_phase(5, 6 * 60_000, false, false, false, veto_on_blender),
        IdleTransition::EnterIdlePause
    );

    // Seed 2 GOPs into the new desktop epoch and verify ZERO 250ms thrashing across 14 consecutive polls on `blender`:
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(2, 1, Some(sample_video_cfg()), None, "Desktop");
        for idx in 0..2 {
            assert!(g.push_video_packet_epoch(
                2,
                EncodedPacket {
                    data: Arc::from(&[0, 0, 0, 1, 0x65, idx as u8][..]),
                    pts_hns: (idx as i64) * HNS_PER_SEC,
                    duration_hns: HNS_PER_SEC,
                    is_keyframe: true,
                }
            ));
        }
    }

    for step in 0..14u64 {
        let dec = reconcile_foreground_game_poll(
            MonitorMode::Primary,
            AudioMode::GameOnly,
            &configured_game_exes,
            t0 + Duration::from_millis(750 + step * 250),
            ForegroundFocusSample::EligibleGame(non_listed_app.clone()),
            Some(0x1001),
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(
            !dec.rebuild_epoch && !dec.request_keyframe,
            "Poll #{step} on non-game_exes app thrashed: {dec:?}"
        );
        assert!(active_id.is_none());
    }
    assert_eq!(rb.lock().gop_count(), 2);
}

// ============================================================================
// Phase 2 Sign-Off Round 3 Regressions (6ff3ea5..8c2616a Fixes 1 ..= 3)
// ============================================================================

/// Round-3 Sign-Off Fix #1 (P1): `EncoderFailed` published for `prev_epoch` AFTER draining `PrivacyRouteChanged`
/// and BEFORE the outgoing audio worker finishes stopping is still honored: increments `recovery_attempt`,
/// respects backoff (`!force_rebuild`), and escalates to `RuntimePhase::Faulted` under persistent failures
/// with ZERO double-counting.
#[test]
fn regression_p2_r4_01_post_privacy_drain_retiring_epoch_encoder_failed_escalates_to_faulted_without_double_count()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);

    let mut retiring_tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 1u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after: Option<Instant> = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error: Option<String> = None;

    // 1. Live multi-threaded audio worker race across 8 consecutive epochs:
    // In every step, `PrivacyRouteChanged` is published and ready in `AudioControlMailbox` FIRST,
    // while `EncoderFailed` for `prev_epoch` is emitted ONLY during outgoing session teardown
    // (AFTER `PrivacyRouteChanged` has been drained and bumped `epoch` to `prev_epoch + 1`, and
    // BEFORE the outgoing audio session finishes stopping!).
    for step in 1..=8u32 {
        let prev_epoch = epoch;
        let pre_rev = active_privacy_rev;

        audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
            epoch: prev_epoch,
            mode: AudioMode::IncludeAll,
            bitrate_bps: 160_000,
            game_target: None,
            pinned_exe_stem: None,
            mic: MicSessionSpec {
                enabled: true,
                muted: false,
                endpoint_id: String::new(),
                system_gain: 1.0,
                mic_gain: 1.0,
            },
        });

        let start_deadline = Instant::now() + Duration::from_secs(2);
        let mut epoch_ready = false;
        while Instant::now() < start_deadline && !epoch_ready {
            for ev in audio_ctrl.drain_control_events() {
                if matches!(ev, AudioControlEvent::EpochFormat { epoch: ep, .. } if ep == prev_epoch)
                {
                    epoch_ready = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(epoch_ready, "Audio epoch #{prev_epoch} failed to start");

        // Seed buffered GOP in `rb` for `prev_epoch` to prove privacy flush still clears RAM:
        {
            let mut g = rb.lock();
            g.start_new_epoch_with_privacy(
                prev_epoch,
                pre_rev,
                Some(sample_video_cfg()),
                Some(sample_audio_cfg()),
                "Apex",
            );
            assert!(g.push_video_packet_epoch(
                prev_epoch,
                EncodedPacket {
                    data: Arc::from(&[0, 0, 0, 1, 0x65, step as u8][..]),
                    pts_hns: 0,
                    duration_hns: HNS_PER_SEC,
                    is_keyframe: true,
                }
            ));
        }

        // Arm `PrivacyRouteChanged` immediately + late `EncoderFailed` firing ONLY on outgoing `StopStream` teardown!
        audio_ctrl.send(
            AudioWorkerCmd::SimulatePrivacyChangeWithLateStopEncodeFailure {
                epoch: prev_epoch,
                reason: "Default mic switched".to_string(),
                encode_error: format!("Late outgoing AAC teardown failure #{step}"),
            },
        );

        // Wait until `PrivacyRouteChanged` is published into `AudioControlMailbox` (without draining it yet!):
        // Give the worker 15ms to process `SimulatePrivacyChangeWithLateStopEncodeFailure`.
        std::thread::sleep(Duration::from_millis(20));

        let out = drain_and_process_audio_control_with_stop_fence(
            &audio_ctrl,
            &mut retiring_tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );

        // Privacy boundary invariants MUST hold:
        assert_eq!(epoch, prev_epoch + 1);
        assert!(active_privacy_rev > pre_rev);
        assert!(!privacy_gate.admits_clipboard_copy(pre_rev));
        assert_eq!(rb.lock().gop_count(), 0);
        assert!(matches!(
            ui_rx.try_recv(),
            Ok(UiEvent::PrivacyBoundaryReset)
        ));

        // Late outgoing `EncoderFailed` for `prev_epoch` MUST ALSO be honored:
        assert_eq!(
            recovery_attempt, step,
            "Late EncoderFailed for retiring epoch #{prev_epoch} was dropped at step #{step}!"
        );
        assert!(out.encoder_failed_handled);
        assert!(
            !out.force_rebuild,
            "Backoff / Faulted must be respected (force_rebuild must be false) on late EncoderFailed!"
        );

        if step < 8 {
            assert!(
                retry_after.is_some(),
                "Expected backoff timer armed at recovery attempt #{step}"
            );
            assert!(matches!(
                current_phase,
                RuntimePhase::Recovering { attempt, .. } if attempt == step
            ));
        } else {
            assert!(
                retry_after.is_none(),
                "Faulted terminal state must clear retry_after"
            );
            assert!(
                matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("Late outgoing AAC teardown failure #8")),
                "Expected RuntimePhase::Faulted after 8th retiring-epoch failure, got {current_phase:?}"
            );
        }
    }

    // 2. Verify ZERO double-counting if `EncoderFailed` for `prev_epoch` was ALREADY counted in the first batch
    // AND another `EncoderFailed` for that same `prev_epoch` arrives before stop completes:
    reset_phase_for_retry(
        &mut current_phase,
        &mut recovery_attempt,
        &mut retry_after,
        &mut last_error,
    );
    let dup_epoch = 100u64;
    epoch = dup_epoch;
    let first_dup_out = process_drained_audio_control_batch_with_tracker(
        vec![
            AudioControlEvent::PrivacyRouteChanged {
                epoch: dup_epoch,
                privacy_event_seq: next_privacy_event_seq(),
                reason: "Mic switch".to_string(),
            },
            AudioControlEvent::EncoderFailed {
                epoch: dup_epoch,
                error: "First failure in initial batch".to_string(),
            },
        ],
        &mut retiring_tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert_eq!(epoch, dup_epoch + 1);
    assert_eq!(recovery_attempt, 1);
    assert!(first_dup_out.encoder_failed_handled);

    // Second post-stop batch carrying a duplicate `EncoderFailed` for the exact same `dup_epoch`:
    let second_dup_out = process_drained_audio_control_batch_with_tracker(
        vec![AudioControlEvent::EncoderFailed {
            epoch: dup_epoch,
            error: "Duplicate failure during teardown".to_string(),
        }],
        &mut retiring_tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert_eq!(
        recovery_attempt, 1,
        "Post-stop drain double-counted an EncoderFailed already handled in the first batch!"
    );
    assert!(!second_dup_out.encoder_failed_handled);

    audio_ctrl.shutdown_and_join();
}

/// Round-3 Sign-Off Fix #2 (P1): A mic-change notification (`mic_change_seq` bump + new default mic ID)
/// arriving AFTER the pre-rebuild mic check and BEFORE the render-output rebuild completes is NOT lost
/// and still emits `PrivacyRouteChanged` (while staying silent with zero false positives if no mic was previously active).
#[test]
fn regression_p2_r4_02_mic_change_seq_between_pre_rebuild_check_and_render_rebuild_emits_privacy_route_changed()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let mic_spec = MicSessionSpec {
        enabled: true,
        muted: false,
        endpoint_id: String::new(),
        system_gain: 1.0,
        mic_gain: 1.0,
    };

    // =========================================================================
    // Part A: NO mic was previously active (`previous_active_mic_id: None`) ->
    // `mic_change_seq` bump during render-output rebuild MUST stay silent (zero false positives!).
    // =========================================================================
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 1,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: mic_spec.clone(),
    });
    let init_a_deadline = Instant::now() + Duration::from_secs(2);
    let mut started_a = false;
    while Instant::now() < init_a_deadline && !started_a {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 1, .. }) {
                started_a = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(started_a);

    audio_ctrl.send(
        AudioWorkerCmd::SimulateMicChangeBetweenPreCheckAndRenderRebuild {
            epoch: 1,
            previous_active_mic_id: None,
            new_default_mic_id: "unopened_mic_after_precheck".to_string(),
        },
    );

    let mut saw_route_inv_a = false;
    let mut saw_privacy_a = false;
    let inv_a_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < inv_a_deadline && !saw_route_inv_a {
        for ev in audio_ctrl.drain_control_events() {
            match ev {
                AudioControlEvent::RouteInvalidated { epoch: 1, .. } => saw_route_inv_a = true,
                AudioControlEvent::PrivacyRouteChanged { .. } => saw_privacy_a = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_route_inv_a);
    assert!(!saw_privacy_a);

    // Perform the supervisor's non-privacy render-output rebuild (`StopStream` + `StartEpochWithMix(2)`):
    audio_ctrl.send(AudioWorkerCmd::StopStream);
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 2,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: mic_spec.clone(),
    });

    let mut started_ep2 = false;
    let ep2_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < ep2_deadline && !started_ep2 {
        for ev in audio_ctrl.drain_control_events() {
            match ev {
                AudioControlEvent::EpochFormat { epoch: 2, .. } => started_ep2 = true,
                AudioControlEvent::PrivacyRouteChanged { .. } => saw_privacy_a = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Settle briefly across a few worker polls to confirm zero false-positive `PrivacyRouteChanged`:
    std::thread::sleep(Duration::from_millis(50));
    for ev in audio_ctrl.drain_control_events() {
        if matches!(ev, AudioControlEvent::PrivacyRouteChanged { .. }) {
            saw_privacy_a = true;
        }
    }
    assert!(started_ep2);
    assert!(
        !saw_privacy_a,
        "False-positive PrivacyRouteChanged emitted when no microphone was previously active!"
    );

    // Reset privacy baseline cleanly before Part B:
    let _ = audio_ctrl.stop_stream_and_wait(true, Duration::from_millis(250));
    let _ = audio_ctrl.drain_control_events();

    // =========================================================================
    // Part B1: Active default mic WAS open (`previous_active_mic_id: Some("active_mic_a")`) ->
    // `mic_change_seq` bump + `"switched_mic_b"` arriving right AFTER the pre-rebuild check in epoch 10
    // is caught by monotonic `mic_change_seq` (upgrading to `PrivacyRouteChanged` on epoch 10 or 11).
    // =========================================================================
    audio_ctrl.send(AudioWorkerCmd::SimulateInjectMicNotification {
        new_default_mic_id: Some("active_mic_a".to_string()),
        force_mic_open_failure: false,
        bump_mic_change_seq: false,
    });
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 10,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: mic_spec.clone(),
    });
    let init_b_deadline = Instant::now() + Duration::from_secs(2);
    let mut started_b = false;
    while Instant::now() < init_b_deadline && !started_b {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 10, .. }) {
                started_b = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(started_b);

    audio_ctrl.send(
        AudioWorkerCmd::SimulateMicChangeBetweenPreCheckAndRenderRebuild {
            epoch: 10,
            previous_active_mic_id: Some("active_mic_a".to_string()),
            new_default_mic_id: "switched_mic_b".to_string(),
        },
    );

    let mut saw_privacy_b1 = false;
    let mut rebuilt_to_11 = false;
    let b1_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < b1_deadline && !saw_privacy_b1 {
        for ev in audio_ctrl.drain_control_events() {
            match ev {
                AudioControlEvent::PrivacyRouteChanged { epoch: 10 | 11, .. } => {
                    saw_privacy_b1 = true;
                }
                AudioControlEvent::RouteInvalidated { epoch: 10, .. } if !rebuilt_to_11 => {
                    rebuilt_to_11 = true;
                    audio_ctrl.send(AudioWorkerCmd::StopStream);
                    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
                        epoch: 11,
                        mode: AudioMode::IncludeAll,
                        bitrate_bps: 160_000,
                        game_target: None,
                        pinned_exe_stem: None,
                        mic: mic_spec.clone(),
                    });
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_privacy_b1,
        "Mic change right after pre-rebuild check in epoch 10 failed to emit PrivacyRouteChanged!"
    );

    let _ = audio_ctrl.stop_stream_and_wait(true, Duration::from_millis(250));
    let _ = audio_ctrl.drain_control_events();

    // =========================================================================
    // Part B2 (Exact Rebuild Flag-Clear Window):
    // Epoch 20 runs with active default mic `"active_mic_a"`, emits `RouteInvalidated(20)` for a render
    // output switch while mic is still `"active_mic_a"`, stops for the render rebuild (`StopStream`),
    // and THEN `mic_change_seq` bumps + default mic changes to `"switched_mic_c"` RIGHT BEFORE
    // `StartEpochWithMix(21)` runs `start_new_audio_epoch_session`!
    // Must emit `PrivacyRouteChanged { epoch: 21 }` instead of losing the notification on rebuild!
    // =========================================================================
    audio_ctrl.send(AudioWorkerCmd::SimulateInjectMicNotification {
        new_default_mic_id: Some("active_mic_a".to_string()),
        force_mic_open_failure: false,
        bump_mic_change_seq: false,
    });
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 20,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: mic_spec.clone(),
    });
    let init_b2_deadline = Instant::now() + Duration::from_secs(2);
    let mut started_b2 = false;
    while Instant::now() < init_b2_deadline && !started_b2 {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 20, .. }) {
                started_b2 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(started_b2);

    // Render output invalidates while default mic is STILL `"active_mic_a"`:
    audio_ctrl.send(AudioWorkerCmd::SimulateRouteInvalidated {
        epoch: 20,
        reason: "Default render audio endpoint changed".to_string(),
    });
    let mut saw_route_inv_20 = false;
    let inv20_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < inv20_deadline && !saw_route_inv_20 {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::RouteInvalidated { epoch: 20, .. }) {
                saw_route_inv_20 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_route_inv_20);

    // Supervisor stops stream for non-privacy render rebuild, and right before `StartEpochWithMix(21)` completes,
    // `IMMNotificationClient` increments `mic_change_seq` and default mic switches to `"switched_mic_c"`:
    let _ = audio_ctrl.stop_stream_and_wait(false, Duration::from_millis(250));
    audio_ctrl.send(AudioWorkerCmd::SimulateInjectMicNotification {
        new_default_mic_id: Some("switched_mic_c".to_string()),
        force_mic_open_failure: false,
        bump_mic_change_seq: true,
    });
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 21,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: mic_spec,
    });

    let mut saw_privacy_21 = false;
    let priv21_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < priv21_deadline && !saw_privacy_21 {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::PrivacyRouteChanged { epoch: 21, .. }) {
                saw_privacy_21 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_privacy_21,
        "Mic change arriving during render-output rebuild (before StartEpochWithMix(21)) was lost!"
    );

    // Confirm supervisor privacy reset bumps `privacy_revision` and purges buffered history:
    let gate = PrivacyClipboardGate::new();
    let mut sup_epoch = 21u64;
    let mut sup_priv = gate.current_revision();
    let pre_priv = sup_priv;
    let mut retiring_tracker = RetiringAudioEpochTracker::new();
    let mut health = None;
    let mut route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut mic_st = EffectiveMicStatus::Off;
    let mut rec = 0;
    let mut retry = None;
    let mut phase = RuntimePhase::Ready;
    let mut last_err = None;
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(8);

    let out = process_drained_audio_control_batch_with_tracker(
        vec![AudioControlEvent::PrivacyRouteChanged {
            epoch: 21,
            privacy_event_seq: next_privacy_event_seq(),
            reason: "Default microphone changed during audio route rebuild".to_string(),
        }],
        &mut retiring_tracker,
        &mut sup_epoch,
        &mut sup_priv,
        &gate,
        &mut health,
        &mut route,
        &mut mic_st,
        &mut rec,
        &mut retry,
        &mut phase,
        &mut last_err,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(out.force_rebuild && out.stop_reset_privacy);
    assert_eq!(sup_epoch, 22);
    assert!(sup_priv > pre_priv);
    assert!(!gate.admits_clipboard_copy(pre_priv));
    assert!(matches!(
        ui_rx.try_recv(),
        Ok(UiEvent::PrivacyBoundaryReset)
    ));

    audio_ctrl.shutdown_and_join();
}

/// Round-3 Sign-Off Fix #3 (P1): In `MonitorMode::ActiveGame` with NO active pipeline (`active_pipeline_monitor == None`),
/// leaving a game to a non-transient desktop app clears `accepted_game` and disables Idle `Gamepad Veto` so desktop
/// `idle_minutes` auto-pause engages reliably (while transient tray clicks still preserve `accepted_game` & veto).
#[test]
fn regression_p2_r4_03_active_game_without_pipeline_leaving_to_desktop_clears_accepted_game_and_unblocks_idle()
 {
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let mut tracker = ActiveGameTracker::new();
    let mut frozen_unfocused: Option<String> = None;
    let mut active_id: Option<GameIdentity> = None;
    let configured_game_exes = vec!["eldenring.exe".to_string()];
    let t0 = Instant::now();

    let eldenring = EligibleGameWindow {
        hwnd_raw: 0xA101,
        pid: 7788,
        create_time_100ns: 133_900_000_000_000_000,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 0x2001,
    };
    let blender = EligibleGameWindow {
        hwnd_raw: 0xA102,
        pid: 8899,
        create_time_100ns: 133_950_000_000_000_000,
        exe_stem: "blender".to_string(),
        game_name: "blender".to_string(),
        hmonitor_raw: 0x2001,
    };

    // 1. Accept `eldenring` in `ActiveGame` while NO pipeline is running (`active_pipeline_monitor = None`):
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0,
        ForegroundFocusSample::EligibleGame(eldenring.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    let d_accept = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(800),
        ForegroundFocusSample::EligibleGame(eldenring.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(d_accept.rebuild_epoch);
    assert_eq!(tracker.accepted_game(), Some(&eldenring));
    assert_eq!(active_id, Some(eldenring.identity()));
    assert!(is_eligible_game_vetoing_idle(
        &mut active_id,
        tracker.accepted_game(),
        &frozen_unfocused,
        false,
        |_, _| true,
    ));

    // 2. Transient tray/taskbar click (`TransientShellOrSelf`) while `pipeline == None` MUST NOT clear `accepted_game`:
    let d_tray = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(1050),
        ForegroundFocusSample::TransientShellOrSelf,
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(!d_tray.rebuild_epoch);
    assert_eq!(tracker.accepted_game(), Some(&eldenring));
    assert_eq!(active_id, Some(eldenring.identity()));
    assert!(is_eligible_game_vetoing_idle(
        &mut active_id,
        tracker.accepted_game(),
        &frozen_unfocused,
        false,
        |_, _| true,
    ));

    // 3. User switches focus to a non-transient desktop app (`NonGameDesktopApp`) while `pipeline == None`
    // and `eldenring` stays alive in the background (`is_alive == true`):
    let d_desktop = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(1300),
        ForegroundFocusSample::NonGameDesktopApp,
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert!(!d_desktop.rebuild_epoch);
    assert!(
        active_id.is_none(),
        "active_game_identity must be cleared when leaving game to desktop"
    );
    assert!(
        tracker.accepted_game().is_none(),
        "Stale accepted_game remained populated in ActiveGame without pipeline after leaving to desktop!"
    );

    let veto_on_desktop = is_eligible_game_vetoing_idle(
        &mut active_id,
        tracker.accepted_game(),
        &frozen_unfocused,
        false,
        |_, _| true,
    );
    assert!(
        !veto_on_desktop,
        "Background game kept Idle Gamepad Veto active after leaving to desktop!"
    );
    assert_eq!(
        evaluate_idle_auto_pause_for_phase(5, 6 * 60_000, false, false, false, veto_on_desktop),
        IdleTransition::EnterIdlePause
    );

    // 4. Re-accept `eldenring` (`pipeline == None`), then switch to a non-transient app outside `game_exes` (`blender`):
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(2000),
        ForegroundFocusSample::EligibleGame(eldenring.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    let _ = reconcile_foreground_game_poll(
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &configured_game_exes,
        t0 + Duration::from_millis(2800),
        ForegroundFocusSample::EligibleGame(eldenring.clone()),
        None,
        false,
        &mut active_id,
        &mut frozen_unfocused,
        &mut tracker,
        &rb,
    );
    assert_eq!(tracker.accepted_game(), Some(&eldenring));

    for step in 0..10u64 {
        let dec = reconcile_foreground_game_poll(
            MonitorMode::ActiveGame,
            AudioMode::GameOnly,
            &configured_game_exes,
            t0 + Duration::from_millis(3100 + step * 250),
            ForegroundFocusSample::EligibleGame(blender.clone()),
            None,
            false,
            &mut active_id,
            &mut frozen_unfocused,
            &mut tracker,
            &rb,
        );
        assert!(!dec.rebuild_epoch && !dec.request_keyframe);
        assert!(active_id.is_none());
        assert!(tracker.accepted_game().is_none());
    }

    // Also verify `is_eligible_game_vetoing_idle` NEVER falls back to a background `accepted_game` when `active_id` is `None`:
    assert!(!is_eligible_game_vetoing_idle(
        &mut active_id,
        Some(&eldenring),
        &frozen_unfocused,
        false,
        |_, _| true,
    ));
}

// ============================================================================
// Phase 2 Sign-Off Round 4 Regressions (8c2616a..21a98f6 Fixes 1 ..= 2)
// ============================================================================

/// Round-4 Sign-Off Fix #1 (P1): When `stop_stream_and_wait` times out before the outgoing audio thread exits,
/// `retiring_epoch` is NOT cleared on timeout; a late `EncoderFailed` emitted by `prev_epoch` on a subsequent
/// tick before stop completes IS honored (incrementing `recovery_attempt`, arming backoff, and escalating to
/// `RuntimePhase::Faulted` with zero double-counting), and `retiring_epoch` is cleared ONLY after stop-fence
/// confirmation + one post-confirmation mailbox drain.
#[test]
fn regression_p2_r5_01_stop_fence_timeout_keeps_retiring_epoch_active_until_confirmed_and_escalates_late_encoder_failed()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);

    let mut retiring_tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 1u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after: Option<Instant> = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error: Option<String> = None;

    // First verify `stop_stream_and_wait` returns explicit `TimedOut { fence_seq }` when teardown is held
    // and `is_stop_fence_completed(fence_seq)` stays `false` until teardown completes:
    audio_ctrl.set_teardown_hold_for_test(true);
    let direct_wait = audio_ctrl.stop_stream_and_wait(false, Duration::from_millis(12));
    let direct_fseq = match direct_wait {
        StopFenceWaitResult::TimedOut { fence_seq } => fence_seq,
        other => panic!("Expected StopFenceWaitResult::TimedOut while held, got {other:?}"),
    };
    assert!(!audio_ctrl.is_stop_fence_completed(direct_fseq));
    audio_ctrl.set_teardown_hold_for_test(false);
    let confirm_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < confirm_deadline && !audio_ctrl.is_stop_fence_completed(direct_fseq) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(audio_ctrl.is_stop_fence_completed(direct_fseq));

    // Now drive 8 persistent timeout + late post-timeout `EncoderFailed` cycles all the way to `RuntimePhase::Faulted`:
    for step in 1..=8u32 {
        let prev_epoch = epoch;
        let pre_rev = active_privacy_rev;

        audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
            epoch: prev_epoch,
            mode: AudioMode::IncludeAll,
            bitrate_bps: 160_000,
            game_target: None,
            pinned_exe_stem: None,
            mic: MicSessionSpec {
                enabled: true,
                muted: false,
                endpoint_id: String::new(),
                system_gain: 1.0,
                mic_gain: 1.0,
            },
        });

        let start_deadline = Instant::now() + Duration::from_secs(2);
        let mut started = false;
        while Instant::now() < start_deadline && !started {
            for ev in audio_ctrl.drain_control_events() {
                if matches!(ev, AudioControlEvent::EpochFormat { epoch: ep, .. } if ep == prev_epoch)
                {
                    started = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started, "Audio epoch #{prev_epoch} failed to start");

        // Hold outgoing teardown so `stop_stream_and_wait` genuinely times out BEFORE `EncoderFailed` is emitted!
        audio_ctrl.set_teardown_hold_for_test(true);
        audio_ctrl.send(
            AudioWorkerCmd::SimulatePrivacyChangeWithLateStopEncodeFailure {
                epoch: prev_epoch,
                reason: "Default mic switched".to_string(),
                encode_error: format!("Post-timeout retiring AAC failure #{step}"),
            },
        );
        // Wait for actual worker delivery. The 12 ms stop fence must still time out while held.
        let delivery_deadline = Instant::now() + Duration::from_secs(2);
        let tick1_out = loop {
            let outcome = drain_and_process_audio_control_with_stop_fence_timeout(
                &audio_ctrl,
                &mut retiring_tracker,
                &mut epoch,
                &mut active_privacy_rev,
                &privacy_gate,
                &mut epoch_health,
                &mut effective_route,
                &mut effective_mic,
                &mut recovery_attempt,
                &mut retry_after,
                &mut current_phase,
                &mut last_error,
                &rb,
                &pkt_rx,
                &ui_tx,
                None,
                Duration::from_millis(12),
            );
            if epoch != prev_epoch || Instant::now() >= delivery_deadline {
                break outcome;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(epoch, prev_epoch + 1);
        assert!(active_privacy_rev > pre_rev);
        assert!(matches!(
            ui_rx.try_recv(),
            Ok(UiEvent::PrivacyBoundaryReset)
        ));
        assert!(!tick1_out.encoder_failed_handled);
        assert_eq!(
            recovery_attempt,
            step - 1,
            "EncoderFailed has not been emitted yet during timeout"
        );
        assert!(
            retiring_tracker.is_tracking_retiring_epoch(prev_epoch),
            "retiring_epoch #{prev_epoch} MUST NOT be cleared when stop_stream_and_wait times out!"
        );

        // Tick 2: Empty supervisor poll while outgoing thread is STILL blocked -> `retiring_epoch` MUST remain tracked!
        let _ = drain_and_process_audio_control_with_stop_fence_timeout(
            &audio_ctrl,
            &mut retiring_tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(12),
        );
        assert!(
            retiring_tracker.is_tracking_retiring_epoch(prev_epoch),
            "retiring_epoch #{prev_epoch} was prematurely cleared on intermediate tick before fence confirmation!"
        );

        // Tick 3: Outgoing audio thread emits `EncoderFailed { epoch: prev_epoch }` BEFORE finishing stop!
        audio_ctrl.allow_held_teardown_failure_emit_for_test();
        // Poll until the held worker emits the failure, without releasing its stop fence.
        let delivery_deadline = Instant::now() + Duration::from_secs(2);
        let tick3_out = loop {
            let outcome = drain_and_process_audio_control_with_stop_fence_timeout(
                &audio_ctrl,
                &mut retiring_tracker,
                &mut epoch,
                &mut active_privacy_rev,
                &privacy_gate,
                &mut epoch_health,
                &mut effective_route,
                &mut effective_mic,
                &mut recovery_attempt,
                &mut retry_after,
                &mut current_phase,
                &mut last_error,
                &rb,
                &pkt_rx,
                &ui_tx,
                None,
                Duration::from_millis(12),
            );
            if outcome.encoder_failed_handled || Instant::now() >= delivery_deadline {
                break outcome;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert!(
            tick3_out.encoder_failed_handled,
            "Late post-timeout EncoderFailed for retiring epoch #{prev_epoch} was discarded!"
        );
        assert_eq!(recovery_attempt, step);
        assert!(
            !tick3_out.force_rebuild,
            "Late EncoderFailed must enforce backoff / Faulted (force_rebuild == false)"
        );
        // Stop fence is STILL held unconfirmed, so `retiring_epoch` MUST still remain tracked until confirmation + drain:
        assert!(
            retiring_tracker.is_tracking_retiring_epoch(prev_epoch),
            "retiring_epoch #{prev_epoch} must not clear before stop fence confirms!"
        );

        // Verify ZERO double-counting if a duplicate `EncoderFailed { epoch: prev_epoch }` arrives:
        let dup_out = process_drained_audio_control_batch_with_tracker(
            vec![AudioControlEvent::EncoderFailed {
                epoch: prev_epoch,
                error: "Duplicate retiring failure".to_string(),
            }],
            &mut retiring_tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );
        assert!(!dup_out.encoder_failed_handled);
        assert_eq!(
            recovery_attempt, step,
            "Duplicate retiring EncoderFailed double-counted!"
        );

        if step < 8 {
            assert!(retry_after.is_some());
            assert!(matches!(
                current_phase,
                RuntimePhase::Recovering { attempt, .. } if attempt == step
            ));
        } else {
            assert!(retry_after.is_none());
            assert!(
                matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("Post-timeout retiring AAC failure #8")),
                "Expected escalation to RuntimePhase::Faulted on 8th post-timeout failure, got {current_phase:?}"
            );
        }

        // Tick 4: Release teardown hold so outgoing thread finishes stop and confirms its stop fence:
        audio_ctrl.set_teardown_hold_for_test(false);
        std::thread::sleep(Duration::from_millis(15));

        // Before the post-confirmation drain runs, `retiring_epoch` is STILL in `retiring_tracker`:
        assert!(retiring_tracker.is_tracking_retiring_epoch(prev_epoch));

        // Now run the post-confirmation drain -> `retiring_epoch` is cleanly cleared!
        let _ = drain_and_process_audio_control_with_stop_fence_timeout(
            &audio_ctrl,
            &mut retiring_tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(25),
        );
        assert!(
            !retiring_tracker.is_tracking_retiring_epoch(prev_epoch),
            "retiring_epoch #{prev_epoch} should be cleared after fence confirmation + post-confirmation drain"
        );
        assert_eq!(retiring_tracker.pending_retiring_count(), 0);
    }

    audio_ctrl.shutdown_and_join();
}

/// Round-4 Sign-Off Fix #2 (P1): Supervisor drains `RouteInvalidated` and bumps `*epoch` for a non-privacy
/// rebuild (`1 -> 2`); right before rebuild completes on the audio worker, the worker emits `PrivacyRouteChanged`
/// tagged with the old `prev_epoch = 1` and clears its previous active mic identity. Verifies the supervisor
/// STILL honors `PrivacyRouteChanged` via monotonic `privacy_event_seq`, bumps `privacy_revision`, flushes
/// the ring buffer, and suppresses stale auto-clipboard copy (while ignoring duplicate `privacy_event_seq`s).
#[test]
fn regression_p2_r5_02_privacy_route_changed_from_prior_epoch_after_route_invalidated_rebuild_still_flushes_privacy()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let cancelled_jobs = CancelledJobTracker::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);

    let mut retiring_tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 1u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let pre_switch_privacy_rev = active_privacy_rev;
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after: Option<Instant> = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error: Option<String> = None;

    let mic_spec = MicSessionSpec {
        enabled: true,
        muted: false,
        endpoint_id: String::new(),
        system_gain: 1.0,
        mic_gain: 1.0,
    };

    // 1. Start `epoch = 1` with active default microphone `"mic_headset_old"`:
    audio_ctrl.send(AudioWorkerCmd::SimulateInjectMicNotification {
        new_default_mic_id: Some("mic_headset_old".to_string()),
        force_mic_open_failure: false,
        bump_mic_change_seq: false,
    });
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 1,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: mic_spec.clone(),
    });
    let start_deadline = Instant::now() + Duration::from_secs(2);
    let mut started = false;
    while Instant::now() < start_deadline && !started {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 1, .. }) {
                started = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(started);

    // 2. Audio worker emits non-privacy `RouteInvalidated { epoch: 1 }` (e.g. render speakers changed):
    audio_ctrl.send(AudioWorkerCmd::SimulateRouteInvalidated {
        epoch: 1,
        reason: "Default render audio endpoint changed".to_string(),
    });
    let inv_deadline = Instant::now() + Duration::from_secs(2);
    let mut route_inv_processed = false;
    while Instant::now() < inv_deadline && !route_inv_processed {
        let out = drain_and_process_audio_control_with_stop_fence(
            &audio_ctrl,
            &mut retiring_tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );
        if out.force_rebuild {
            route_inv_processed = true;
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(route_inv_processed);
    assert_eq!(
        active_privacy_rev, pre_switch_privacy_rev,
        "Non-privacy RouteInvalidated does not bump privacy_revision on its own"
    );

    // 3. Supervisor bumps `epoch` from `1 -> 2` for the non-privacy rebuild (mirroring `src/lib.rs:2155`)
    // and starts `epoch = 2` in `ring_buffer` under `pre_switch_privacy_rev`:
    epoch = epoch.wrapping_add(1);
    assert_eq!(epoch, 2);
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(
            epoch,
            active_privacy_rev,
            Some(sample_video_cfg()),
            Some(sample_audio_cfg()),
            "Apex",
        );
        assert!(g.push_video_packet_epoch(
            epoch,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 1, 2, 3][..]),
                pts_hns: 0,
                duration_hns: HNS_PER_SEC,
                is_keyframe: true,
            }
        ));
    }
    assert_eq!(rb.lock().gop_count(), 1);

    // 4. RIGHT BEFORE `StartEpochWithMix(2)` replaces `epoch = 1` on the audio worker, the worker detects
    // a default-mic change on `prev_epoch = 1`, clears `last_active_mic_endpoint_id = None`, and emits
    // `PrivacyRouteChanged { epoch: 1, privacy_event_seq, .. }` tagged with the OLD `epoch = 1`!
    audio_ctrl.send(AudioWorkerCmd::SimulateInjectMicNotification {
        new_default_mic_id: Some("mic_desk_new".to_string()),
        force_mic_open_failure: false,
        bump_mic_change_seq: true,
    });
    // Give the worker one poll (~15ms) while still on `epoch = 1` so it emits `PrivacyRouteChanged { epoch: 1 }`
    // and clears `last_active_mic_endpoint_id = None` before `StartEpochWithMix(2)` arrives!
    std::thread::sleep(Duration::from_millis(25));

    // Now the supervisor's non-privacy rebuild sends `StartEpochWithMix { epoch: 2 }` (which publishes
    // `EpochFormat { epoch: 2 }` + `MicStatusChanged { epoch: 2 }` WITHOUT emitting a second `PrivacyRouteChanged`):
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: 2,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: mic_spec,
    });

    // Wait briefly so `EpochFormat { epoch: 2 }` is also published into `AudioControlMailbox`
    // (proving `AudioControlMailbox` preserved `PrivacyRouteChanged { epoch: 1 }` across `StartEpochWithMix(2)`!):
    std::thread::sleep(Duration::from_millis(35));

    // 5. Supervisor (at `epoch == 2`) drains `AudioControlMailbox`:
    // MUST still honor `PrivacyRouteChanged { epoch: 1, privacy_event_seq }` via `privacy_event_seq`!
    let post_rebuild_out = drain_and_process_audio_control_with_stop_fence(
        &audio_ctrl,
        &mut retiring_tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );

    let handled_seq = retiring_tracker.last_handled_privacy_event_seq();
    assert!(
        handled_seq > 0,
        "Supervisor discarded PrivacyRouteChanged from prev_epoch=1 after RouteInvalidated bumped epoch to 2!"
    );
    assert!(post_rebuild_out.force_rebuild);
    assert!(post_rebuild_out.retire_pipeline && post_rebuild_out.cancel_active_save);
    assert_eq!(epoch, 3, "Privacy boundary reset must rotate epoch 2 -> 3");
    assert!(
        active_privacy_rev > pre_switch_privacy_rev,
        "privacy_revision must bump on prior-epoch PrivacyRouteChanged"
    );
    assert!(
        !privacy_gate.admits_clipboard_copy(pre_switch_privacy_rev),
        "Pre-switch privacy_revision must be rejected for auto-clipboard copy"
    );
    assert_eq!(
        rb.lock().gop_count(),
        0,
        "Ring buffer must be flushed even when PrivacyRouteChanged carried prev_epoch=1"
    );
    assert_eq!(rb.lock().total_bytes(), 0);
    assert!(matches!(
        ui_rx.try_recv(),
        Ok(UiEvent::PrivacyBoundaryReset)
    ));

    // Confirm a stale `SaveOutcome` stamped with `pre_switch_privacy_rev` is suppressed from auto-clipboard copy:
    let stale_outcome = SaveOutcome {
        job_id: 9502,
        kind: SaveKind::QuickDiscord,
        privacy_revision: pre_switch_privacy_rev,
        game_name: "Apex".to_string(),
        master_path: None,
        master_bytes: None,
        share_path: Some(PathBuf::from("stale_clip_discord.mp4")),
        share_bytes: Some(400_000),
        share_plan: None,
        duration_secs: 5.0,
        elapsed_ms: 90,
        clipboard: ClipboardStatus::ReadyToCopy {
            path: PathBuf::from("stale_clip_discord.mp4"),
            press_seq: 1,
        },
        play_chime: false,
        warning: None,
    };
    assert!(!admits_outcome_auto_clipboard_copy(
        &stale_outcome,
        &cancelled_jobs,
        &privacy_gate,
        false,
        false,
    ));

    // 6. Verify duplicate delivery of the already-handled `privacy_event_seq` (or any older seq) is a clean no-op:
    let rev_after_flush = active_privacy_rev;
    let ep_after_flush = epoch;
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(
            ep_after_flush,
            rev_after_flush,
            Some(sample_video_cfg()),
            None,
            "Apex",
        );
        assert!(g.push_video_packet_epoch(
            ep_after_flush,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 9, 9][..]),
                pts_hns: 0,
                duration_hns: HNS_PER_SEC,
                is_keyframe: true,
            }
        ));
    }
    let dup_priv_out = process_drained_audio_control_batch_with_tracker(
        vec![AudioControlEvent::PrivacyRouteChanged {
            epoch: 1,
            privacy_event_seq: handled_seq,
            reason: "Duplicate delivery of already-handled privacy event".to_string(),
        }],
        &mut retiring_tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(!dup_priv_out.force_rebuild && !dup_priv_out.retire_pipeline);
    assert_eq!(
        epoch, ep_after_flush,
        "Duplicate privacy_event_seq must not rotate epoch"
    );
    assert_eq!(
        active_privacy_rev, rev_after_flush,
        "Duplicate privacy_event_seq must not double-bump privacy_revision"
    );
    assert_eq!(
        rb.lock().gop_count(),
        1,
        "Duplicate privacy_event_seq must not double-flush post-switch ring buffer"
    );
    assert!(ui_rx.try_recv().is_err());

    audio_ctrl.shutdown_and_join();
}

// ============================================================================
// Phase 2 Sign-Off Round 5 Regressions (21a98f6..bbcece0 Fixes 1 ..= 3)
// ============================================================================

/// Round-5 Sign-Off Fix #1 (P1): Registering 17+ retiring epochs with unconfirmed stop fences coalesces
/// the oldest `RetiringEpochSpan`s instead of evicting them via `pop_front()`; late `EncoderFailed` for
/// epoch #1 (the oldest) is NOT dropped, increments `recovery_attempt`, escalates to `RuntimePhase::Faulted`
/// with zero double-counting, and clears ONLY after fence confirmation + post-confirmation drain.
#[test]
fn regression_p2_r6_01_over_16_unconfirmed_retiring_epochs_coalesce_spans_without_evicting_oldest_and_escalate_to_faulted()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Register 20 retiring epochs (`1..=20`) whose stop fences (`101..=120`) are all still unconfirmed:
    let mut tracker = RetiringAudioEpochTracker::new();
    for ep in 1..=20u64 {
        tracker.record_retiring_epoch_with_fence(ep, 100 + ep);
    }

    assert_eq!(
        tracker.pending_retiring_count(),
        16,
        "Tracker must stay strictly O(1) bounded at 16 spans via span coalescing"
    );
    assert_eq!(tracker.oldest_unconfirmed_min_epoch(), Some(1));
    for ep in 1..=20u64 {
        assert!(
            tracker.is_tracking_retiring_epoch(ep),
            "Unconfirmed retiring epoch #{ep} was evicted at cap 16 instead of coalescing spans!"
        );
    }

    // Verify first coalesced span covers oldest epochs with monotonic max fence:
    let front_span: RetiringEpochSpan = *tracker.retiring_spans().front().unwrap();
    assert_eq!(front_span.min_epoch, 1);
    assert!(front_span.max_epoch > 1);
    assert_eq!(front_span.fence_seq, 100 + front_span.max_epoch);

    // 2. Also verify `record_retiring_epoch_pruning` prunes confirmed spans FIRST before coalescing:
    let mut prune_first_tracker = RetiringAudioEpochTracker::new();
    for ep in 1..=16u64 {
        prune_first_tracker.record_retiring_epoch_with_fence(ep, 200 + ep);
    }
    prune_first_tracker.record_retiring_epoch_pruning(17, 217, &[201, 202], 18);
    assert!(!prune_first_tracker.is_tracking_retiring_epoch(1));
    assert!(!prune_first_tracker.is_tracking_retiring_epoch(2));
    assert_eq!(prune_first_tracker.pending_retiring_count(), 15);
    assert_eq!(
        prune_first_tracker.retiring_spans().front().unwrap(),
        &RetiringEpochSpan {
            min_epoch: 3,
            max_epoch: 3,
            fence_seq: 203,
        },
        "Confirmed spans must be pruned before coalescing unconfirmed spans"
    );

    // 3. Emit late `EncoderFailed` for epoch #1 (the VERY OLDEST unconfirmed retiring epoch!) after 20
    // unconfirmed epochs are active, and verify it is honored, increments `recovery_attempt`, never
    // double-counts (even when >32 other failures are recorded, because `counted_failed_epochs` never
    // trims epochs `>= oldest_unconfirmed_min_epoch`), and escalates to `RuntimePhase::Faulted`:
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (_pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(16);
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(32);

    let mut current_epoch = 21u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;

    let out_ep1 = process_drained_audio_control_batch_with_tracker(
        vec![AudioControlEvent::EncoderFailed {
            epoch: 1,
            error: "Late failure from oldest coalesced retiring epoch #1".to_string(),
        }],
        &mut tracker,
        &mut current_epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(
        out_ep1.encoder_failed_handled,
        "Late EncoderFailed for oldest unconfirmed epoch #1 was lost!"
    );
    assert_eq!(recovery_attempt, 1);
    assert!(!out_ep1.force_rebuild);
    assert!(retry_after.is_some());

    // Push 40 more unconfirmed epochs (`21..=60`) and mark epochs `41..=50` failed to verify `BTreeSet`
    // NEVER evicts epoch #1 from `counted_failed_epochs` while `oldest_unconfirmed_min_epoch == Some(1)`:
    for ep in 21..=60u64 {
        tracker.record_retiring_epoch_with_fence(ep, 100 + ep);
    }
    current_epoch = 61;
    for ep in 41..=46u64 {
        tracker.mark_failure_counted(ep, current_epoch);
    }
    assert!(
        tracker.has_counted_failure(1),
        "counted_failed_epochs evicted epoch #1 while oldest_unconfirmed_min_epoch was still 1!"
    );

    // Duplicate `EncoderFailed { epoch: 1 }` MUST NOT double-count:
    let dup_ep1 = process_drained_audio_control_batch_with_tracker(
        vec![AudioControlEvent::EncoderFailed {
            epoch: 1,
            error: "Duplicate late failure for epoch #1".to_string(),
        }],
        &mut tracker,
        &mut current_epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(!dup_ep1.encoder_failed_handled);
    assert_eq!(
        recovery_attempt, 1,
        "Epoch #1 double-counted after >32 epochs!"
    );

    // Drive 7 more distinct coalesced retiring epochs (`2..=8`) to confirm escalation all the way to `Faulted`:
    for ep in 2..=8u64 {
        let out = process_drained_audio_control_batch_with_tracker(
            vec![AudioControlEvent::EncoderFailed {
                epoch: ep,
                error: format!("Late failure from coalesced retiring epoch #{ep}"),
            }],
            &mut tracker,
            &mut current_epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );
        assert!(out.encoder_failed_handled);
    }
    assert_eq!(recovery_attempt, 8);
    assert!(retry_after.is_none());
    assert!(matches!(
        current_phase,
        RuntimePhase::Faulted(ref msg) if msg.contains("coalesced retiring epoch #8")
    ));

    // Confirm coalesced spans clear ONLY after their merged `fence_seq` confirms:
    let all_fences = tracker.collect_confirmed_fences(|_fseq| true);
    tracker.prune_fences_for_epoch(&all_fences, current_epoch);
    assert_eq!(tracker.pending_retiring_count(), 0);
    assert!(!tracker.is_tracking_retiring_epoch(1));
}

/// Round-5 Sign-Off Fix #2 (P1): Draining a single batch containing `EncoderFailed` for multiple distinct
/// eligible epochs (e.g. retiring epoch `N` and current epoch `N + 1`) preserves both in `AudioControlMailbox`
/// and counts BOTH distinct epochs in that single batch, escalating `recovery_attempt` by 2 per batch and
/// reaching sticky `RuntimePhase::Faulted` on schedule without delay or double-counting.
#[test]
fn regression_p2_r6_02_single_batch_counts_all_distinct_eligible_encoder_failed_epochs_and_reaches_faulted_on_schedule()
 {
    let mailbox = AudioControlMailbox::new(None);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (_pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(16);
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(32);

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut epoch;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;

    // 4 dual-failure batches (`(1, 2)`, `(3, 4)`, `(5, 6)`, `(7, 8)`) must reach `recovery_attempt == 8` -> `Faulted`:
    for batch_idx in 0..4u64 {
        let retiring_ep = batch_idx * 2 + 1;
        let current_ep = retiring_ep + 1;
        epoch = current_ep;
        tracker.record_retiring_epoch_with_fence(retiring_ep, 500 + retiring_ep);

        // Publish `EncoderFailed(retiring_ep)`, `EpochFormat(current_ep)`, `EncoderFailed(current_ep)`,
        // and a duplicate `EncoderFailed(retiring_ep)` into `AudioControlMailbox`:
        mailbox.publish(AudioControlEvent::EncoderFailed {
            epoch: retiring_ep,
            error: format!("Retiring epoch #{retiring_ep} AAC failure"),
        });
        mailbox.publish(AudioControlEvent::EpochFormat {
            epoch: current_ep,
            config: Some(sample_audio_cfg()),
            route: EffectiveAudioRoute::IncludingAllExcludingSelf,
        });
        mailbox.publish(AudioControlEvent::EncoderFailed {
            epoch: current_ep,
            error: format!("Current epoch #{current_ep} AAC failure"),
        });
        mailbox.publish(AudioControlEvent::EncoderFailed {
            epoch: retiring_ep,
            error: "Same-epoch duplicate must coalesce".to_string(),
        });

        let drained = mailbox.drain();
        assert!(
            drained
                .iter()
                .any(|e| matches!(e, AudioControlEvent::EncoderFailed { epoch: ep, .. } if *ep == retiring_ep))
                && drained
                    .iter()
                    .any(|e| matches!(e, AudioControlEvent::EncoderFailed { epoch: ep, .. } if *ep == current_ep)),
            "AudioControlMailbox lost one of the distinct-epoch EncoderFailed events: {drained:?}"
        );

        let out = process_drained_audio_control_batch_with_tracker(
            drained,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );

        let expected_attempts = ((batch_idx + 1) * 2) as u32;
        assert!(out.encoder_failed_handled);
        assert!(!out.force_rebuild);
        assert_eq!(
            recovery_attempt, expected_attempts,
            "Batch #{batch_idx} failed to count both distinct eligible EncoderFailed epochs ({retiring_ep} and {current_ep})!"
        );

        if expected_attempts < 8 {
            assert!(retry_after.is_some());
            assert!(matches!(
                current_phase,
                RuntimePhase::Recovering { attempt, .. } if attempt == expected_attempts
            ));
        } else {
            assert!(retry_after.is_none());
            assert!(matches!(
                current_phase,
                RuntimePhase::Faulted(ref msg) if msg.contains("epoch #8 AAC failure")
            ));
        }
    }

    // Verify once `RuntimePhase::Faulted` is reached, an additional distinct failed epoch in a batch
    // keeps `Faulted` sticky and `retry_after == None` without overshooting:
    tracker.record_retiring_epoch_with_fence(9, 509);
    epoch = 10;
    let post_fault_out = process_drained_audio_control_batch_with_tracker(
        vec![
            AudioControlEvent::EncoderFailed {
                epoch: 9,
                error: "Post-fault epoch 9".to_string(),
            },
            AudioControlEvent::EncoderFailed {
                epoch: 10,
                error: "Post-fault epoch 10".to_string(),
            },
        ],
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(post_fault_out.encoder_failed_handled);
    assert_eq!(
        recovery_attempt, 8,
        "Faulted state must remain capped and sticky"
    );
    assert!(retry_after.is_none());
    assert!(matches!(current_phase, RuntimePhase::Faulted(_)));
}

struct ClipboardSnapshotRestoreGuard {
    saved_formats: Vec<(u32, Vec<u8>)>,
    captured: bool,
}

impl ClipboardSnapshotRestoreGuard {
    fn capture() -> Self {
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EnumClipboardFormats, GetClipboardData, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

        let mut saved_formats = Vec::new();
        let mut captured = false;
        unsafe {
            for _ in 0..10 {
                if OpenClipboard(None).is_ok() {
                    captured = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            if captured {
                let mut fmt = EnumClipboardFormats(0);
                while fmt != 0 {
                    // Snapshot movable HGLOBAL clipboard formats (`CF_TEXT`, `CF_OEMTEXT`, `CF_DIB`,
                    // `CF_UNICODETEXT`, `CF_HDROP`, `CF_LOCALE`, `CF_DIBV5`, and registered formats `>= 0xC000`):
                    let is_hglobal_fmt =
                        matches!(fmt, 1 | 7 | 8 | 13 | 15 | 16 | 17) || fmt >= 0xC000;
                    if is_hglobal_fmt
                        && let Ok(h) = GetClipboardData(fmt)
                        && !h.0.is_null()
                    {
                        let hglob = windows::Win32::Foundation::HGLOBAL(h.0);
                        let sz = GlobalSize(hglob);
                        if sz > 0 && sz <= 16 * 1024 * 1024 {
                            let ptr = GlobalLock(hglob);
                            if !ptr.is_null() {
                                let slice = std::slice::from_raw_parts(ptr as *const u8, sz);
                                saved_formats.push((fmt, slice.to_vec()));
                                let _ = GlobalUnlock(hglob);
                            }
                        }
                    }
                    fmt = EnumClipboardFormats(fmt);
                }
                let _ = CloseClipboard();
            }
        }
        Self {
            saved_formats,
            captured,
        }
    }
}

impl Drop for ClipboardSnapshotRestoreGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{GlobalFree, HANDLE};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
        };

        if !self.captured {
            return;
        }
        unsafe {
            let mut opened = false;
            for _ in 0..10 {
                if OpenClipboard(None).is_ok() {
                    opened = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            if !opened {
                return;
            }
            let _ = EmptyClipboard();
            for (fmt, bytes) in &self.saved_formats {
                if let Ok(hglob) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len()) {
                    let ptr = GlobalLock(hglob);
                    if !ptr.is_null() {
                        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
                        let _ = GlobalUnlock(hglob);
                        if SetClipboardData(*fmt, Some(HANDLE(hglob.0))).is_err() {
                            let _ = GlobalFree(Some(hglob));
                        }
                    } else {
                        let _ = GlobalFree(Some(hglob));
                    }
                }
            }
            let _ = CloseClipboard();
        }
    }
}

/// Round-5 Sign-Off Fix #3 (P1): `copy_file_to_clipboard_guarded` eliminates the `privacy_revision` TOCTOU
/// race at all 3 boundaries:
///   (a) before `OpenClipboard`,
///   (b) after `OpenClipboard` and before `EmptyClipboard` / `SetClipboardData`, and
///   (c) after `SetClipboardData` and before `CloseClipboard` (revoking via `EmptyClipboard()` while still
///       holding the OS clipboard lock, returning `SuppressedByPrivacy`, and leaking zero `HGLOBAL`s or locks).
#[test]
fn regression_p2_r6_03_clipboard_guarded_eliminates_privacy_revision_toctou_at_all_three_race_points()
 {
    use std::sync::atomic::Ordering;
    use windows::Win32::System::DataExchange::{CloseClipboard, OpenClipboard};

    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _clip_restore = ClipboardSnapshotRestoreGuard::capture();

    let tmp_dir = std::env::temp_dir().join(format!("fc_p2_r6_clip_{}", std::process::id()));
    let _ = fs::create_dir_all(&tmp_dir);
    let clip_file = tmp_dir.join("clip_toctou_test_discord.mp4");
    fs::write(&clip_file, b"synthetic_mp4_header_bytes").unwrap();

    let hglob_baseline = live_clipboard_hglobal_count();
    let gate = PrivacyClipboardGate::new();
    let shared_rev = gate.shared_revision_counter();

    // =========================================================================
    // Race Point (a): `privacy_revision` advances BEFORE `OpenClipboard` runs!
    // Must abort without opening or modifying clipboard, returning `SuppressedByPrivacy` & zero HGLOBAL leak.
    // =========================================================================
    let expected_a = gate.current_revision();
    let seq_before_a = capture_clipboard_sequence();
    let bump_gate_a = gate.clone();
    let res_a = copy_file_to_clipboard_guarded_with_hooks(
        None,
        &clip_file,
        None,
        Some((expected_a, Arc::clone(&shared_rev))),
        |attempt| {
            if attempt == 0 {
                bump_gate_a.bump();
            }
        },
        || panic!("OpenClipboard should NOT be entered when Race Point (a) aborts before open!"),
        || panic!("SetClipboardData should NOT run when Race Point (a) aborts!"),
    )
    .unwrap();
    assert_eq!(
        res_a,
        ClipboardCopyOutcome::SuppressedByPrivacy {
            expected_privacy_revision: expected_a,
            actual_privacy_revision: expected_a + 1,
        }
    );
    assert_eq!(
        capture_clipboard_sequence(),
        seq_before_a,
        "Race Point (a) modified the Windows clipboard despite aborting before OpenClipboard!"
    );
    assert_eq!(
        live_clipboard_hglobal_count(),
        hglob_baseline,
        "Race Point (a) leaked an HGLOBAL buffer!"
    );

    // =========================================================================
    // Race Point (b): `privacy_revision` advances AFTER `OpenClipboard` succeeds
    // and BEFORE `EmptyClipboard` / `SetClipboardData`!
    // Must free `HGLOBAL`, close clipboard lock cleanly without writing, and return `SuppressedByPrivacy`.
    // =========================================================================
    let expected_b = gate.current_revision();
    let seq_before_b = capture_clipboard_sequence();
    let bump_gate_b = gate.clone();
    let mut entered_after_open = false;
    let res_b = copy_file_to_clipboard_guarded_with_hooks(
        None,
        &clip_file,
        None,
        Some((expected_b, Arc::clone(&shared_rev))),
        |_| {},
        || {
            entered_after_open = true;
            bump_gate_b.bump();
        },
        || {
            panic!(
                "SetClipboardData should NOT run when Race Point (b) aborts after OpenClipboard!"
            )
        },
    )
    .unwrap();
    assert!(entered_after_open);
    assert_eq!(
        res_b,
        ClipboardCopyOutcome::SuppressedByPrivacy {
            expected_privacy_revision: expected_b,
            actual_privacy_revision: expected_b + 1,
        }
    );
    assert_eq!(
        capture_clipboard_sequence(),
        seq_before_b,
        "Race Point (b) altered clipboard contents instead of aborting before EmptyClipboard/SetClipboardData!"
    );
    assert_eq!(
        live_clipboard_hglobal_count(),
        hglob_baseline,
        "Race Point (b) leaked an HGLOBAL buffer!"
    );
    // Verify OS clipboard lock was properly closed:
    unsafe {
        OpenClipboard(None).expect("Clipboard lock leaked open after Race Point (b)!");
        let _ = CloseClipboard();
    }

    // =========================================================================
    // Race Point (c): `privacy_revision` advances AFTER `SetClipboardData` and BEFORE `CloseClipboard`!
    // While still holding the OS clipboard lock, must immediately revoke via `EmptyClipboard()` before
    // `CloseClipboard()`, return `SuppressedByPrivacy`, and leave zero `CF_HDROP` on the clipboard!
    // =========================================================================
    let expected_c = gate.current_revision();
    let bump_gate_c = gate.clone();
    let mut entered_after_set = false;
    let res_c = copy_file_to_clipboard_guarded_with_hooks(
        None,
        &clip_file,
        None,
        Some((expected_c, Arc::clone(&shared_rev))),
        |_| {},
        || {},
        || {
            entered_after_set = true;
            bump_gate_c.bump();
        },
    )
    .unwrap();
    assert!(entered_after_set);
    assert_eq!(
        res_c,
        ClipboardCopyOutcome::SuppressedByPrivacy {
            expected_privacy_revision: expected_c,
            actual_privacy_revision: expected_c + 1,
        }
    );
    assert_eq!(
        live_clipboard_hglobal_count(),
        hglob_baseline,
        "Race Point (c) had unbalanced HGLOBAL ownership tracking!"
    );
    // Verify OS clipboard lock was closed AND `CF_HDROP` was revoked by `EmptyClipboard()` before `CloseClipboard()`:
    unsafe {
        OpenClipboard(None).expect("Clipboard lock leaked open after Race Point (c)!");
        let _ = CloseClipboard();
    }
    assert!(
        read_clipboard_hdrop_files().is_err(),
        "Stale CF_HDROP survived on clipboard instead of being revoked by EmptyClipboard() before CloseClipboard()!"
    );

    // =========================================================================
    // Positive Control: When `live_privacy_revision` remains equal to `expected_ok`,
    // `copy_file_to_clipboard_guarded` succeeds (`Copied`) and places the exact `CF_HDROP` file!
    // =========================================================================
    let expected_ok = shared_rev.load(Ordering::SeqCst);
    let res_ok = copy_file_to_clipboard_guarded(
        None,
        &clip_file,
        None,
        Some((expected_ok, Arc::clone(&shared_rev))),
    )
    .unwrap();
    assert_eq!(res_ok, ClipboardCopyOutcome::Copied);
    assert_eq!(live_clipboard_hglobal_count(), hglob_baseline);
    let files_on_clip = read_clipboard_hdrop_files().unwrap();
    assert_eq!(files_on_clip, vec![normalize_win32_hdrop_path(&clip_file)]);

    let _ = fs::remove_dir_all(&tmp_dir);
}

// ============================================================================
// Phase 2 Sign-Off Round 6 Regressions (bbcece0..b978bb2 Fix #1)
// ============================================================================

/// Round-6 Sign-Off Test #1 (P1): Publishing 1 `EncoderFailed` followed by 120+ `RouteInvalidated`
/// and other routine/privacy control events before `drain()` NEVER evicts the unconsumed `EncoderFailed`
/// (or `PrivacyRouteChanged`) and still counts it toward `recovery_attempt` / `RuntimePhase::Faulted`.
#[test]
fn regression_p2_r7_01_burst_of_100_plus_non_failure_control_events_never_evicts_encoder_failed() {
    let mailbox = AudioControlMailbox::new(None);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (_pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(16);
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(64);

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 1u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;

    for step in 1..=8u32 {
        let failed_ep = (step as u64) * 1000;
        tracker.record_retiring_epoch_with_fence(failed_ep, 800 + step as u64);

        // Publish 1 `EncoderFailed` for `failed_ep`, followed by 130 `RouteInvalidated` / `EpochFormat` /
        // `MicStatusChanged` / `PrivacyRouteChanged` events BEFORE draining:
        mailbox.publish(AudioControlEvent::EncoderFailed {
            epoch: failed_ep,
            error: format!("AAC runtime failure under control storm #{step}"),
        });
        for noise_idx in 1..=130u64 {
            let noise_ep = failed_ep + noise_idx;
            epoch = noise_ep;
            mailbox.publish(AudioControlEvent::RouteInvalidated {
                epoch: noise_ep,
                reason: format!("Render device flap #{noise_idx}"),
            });
            mailbox.publish(AudioControlEvent::EpochFormat {
                epoch: noise_ep,
                config: Some(sample_audio_cfg()),
                route: EffectiveAudioRoute::IncludingAllExcludingSelf,
            });
            mailbox.publish(AudioControlEvent::MicStatusChanged {
                epoch: noise_ep,
                status: EffectiveMicStatus::Unavailable {
                    reason: "Mic flap".to_string(),
                },
            });
            if noise_idx % 10 == 0 {
                mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
                    epoch: noise_ep,
                    privacy_event_seq: next_privacy_event_seq(),
                    reason: "Default mic switched during storm".to_string(),
                });
            }
        }

        let drained = mailbox.drain();
        assert!(
            drained.iter().any(|ev| matches!(
                ev,
                AudioControlEvent::EncoderFailed { epoch: ep, .. } if *ep == failed_ep
            )),
            "Burst of 130+ non-failure control events evicted EncoderFailed(epoch={failed_ep})! Drained: {drained:?}"
        );

        let out = process_drained_audio_control_batch_with_tracker(
            drained,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );
        assert!(out.encoder_failed_handled);
        assert!(!out.force_rebuild);
        assert_eq!(recovery_attempt, step);
    }

    assert_eq!(recovery_attempt, 8);
    assert!(retry_after.is_none());
    assert!(matches!(
        current_phase,
        RuntimePhase::Faulted(ref msg) if msg.contains("control storm #8")
    ));
}

/// Round-6/7 Sign-Off Test: Publishing 75+ distinct undrained `EncoderFailed` epochs (exceeding old
/// cap 64) with sparse gaps containing unfailed eligible epochs preserves EVERY exact failed epoch ID
/// in `failed_epochs: BTreeSet<u64>` (zero loss, zero `saturating_add` range approximation, zero false
/// counts on unfailed gap epochs), honors `prune_stale_failures_below`, and deterministically escalates
/// `recovery_attempt` to `RuntimePhase::Faulted`.
#[test]
fn regression_p2_r7_02_over_64_distinct_undrained_encoder_failed_epochs_preserve_exact_epochs_and_escalate_to_faulted()
 {
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (_pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(16);
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(32);

    // =========================================================================
    // Part A: 75 distinct undrained failed epochs with sparse gaps containing unfailed eligible epochs!
    // Eligible retiring epochs: `10..=20` (where ONLY `10`, `14`, `18`, `20` actually fail, while
    // `11, 12, 13, 15, 16, 17, 19` are UNFAILED eligible epochs, and `10` was ALREADY counted!).
    // Plus 71 stale failed epochs (`1..=5` and `101..=166`, total = 4 + 5 + 66 = 75 distinct failed epochs!).
    // Expected newly counted failures = exact `3` (`14`, `18`, `20`) -> `attempt_a: 1 -> 4`!
    // =========================================================================
    let mailbox_a = AudioControlMailbox::new(None);
    let mut tracker_a = RetiringAudioEpochTracker::new();
    for ep in 10..=20u64 {
        tracker_a.record_retiring_epoch_with_fence(ep, 300 + ep);
    }
    let mut epoch_a = 200u64;
    tracker_a.mark_failure_counted(10, epoch_a);

    let mut active_privacy_a = privacy_gate.current_revision();
    let mut health_a = None;
    let mut route_a = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut mic_a = EffectiveMicStatus::Off;
    let mut attempt_a = 1u32;
    let mut retry_a = None;
    let mut phase_a = RuntimePhase::Recovering {
        error: "prior epoch 10".to_string(),
        attempt: 1,
    };
    let mut last_err_a = None;

    let failed_list_a: Vec<u64> = (1..=5u64)
        .chain([10, 14, 18, 20])
        .chain(101..=166u64)
        .collect();
    assert_eq!(failed_list_a.len(), 75);

    for &ep in &failed_list_a {
        mailbox_a.publish(AudioControlEvent::EncoderFailed {
            epoch: ep,
            error: format!("Exact undrained failure #{ep}"),
        });
        // Duplicate same-epoch publish must be deduplicated in BTreeSet:
        mailbox_a.publish(AudioControlEvent::EncoderFailed {
            epoch: ep,
            error: format!("Duplicate failure #{ep}"),
        });
    }

    // Verify `prune_stale_failures_below(min_relevant_epoch)` discards ONLY provably retired epochs `< 10` (`1..=5`),
    // preserving all 70 epochs `>= 10` (including `10, 14, 18, 20` and `101..=166`):
    assert_eq!(tracker_a.min_relevant_epoch(epoch_a), 10);
    mailbox_a.prune_stale_failures_below(tracker_a.min_relevant_epoch(epoch_a));

    let drained_a = mailbox_a.drain();
    let drained_failed_epochs_a: Vec<u64> = drained_a
        .iter()
        .filter_map(|ev| match ev {
            AudioControlEvent::EncoderFailed { epoch, .. } => Some(*epoch),
            _ => None,
        })
        .collect();
    assert_eq!(
        drained_failed_epochs_a.len(),
        70,
        "Expected 70 exact failed epochs >= 10 preserved without cap-64 loss!"
    );
    assert!(!drained_failed_epochs_a.iter().any(|&ep| ep < 10));
    assert!(
        ![11u64, 12, 13, 15, 16, 17, 19]
            .iter()
            .any(|unfailed| drained_failed_epochs_a.contains(unfailed)),
        "Unfailed gap epochs must NEVER appear in drained failures!"
    );

    let out_a = process_drained_audio_control_batch_with_tracker(
        drained_a.clone(),
        &mut tracker_a,
        &mut epoch_a,
        &mut active_privacy_a,
        &privacy_gate,
        &mut health_a,
        &mut route_a,
        &mut mic_a,
        &mut attempt_a,
        &mut retry_a,
        &mut phase_a,
        &mut last_err_a,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(out_a.encoder_failed_handled);
    assert_eq!(
        attempt_a, 4,
        "Expected exact +3 eligible failed epochs (14, 18, 20) with zero unfailed gap epochs counted, got {attempt_a}"
    );

    // Re-delivering the exact same batch is a strict no-op (zero double-counting):
    let dup_out_a = process_drained_audio_control_batch_with_tracker(
        drained_a,
        &mut tracker_a,
        &mut epoch_a,
        &mut active_privacy_a,
        &privacy_gate,
        &mut health_a,
        &mut route_a,
        &mut mic_a,
        &mut attempt_a,
        &mut retry_a,
        &mut phase_a,
        &mut last_err_a,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(!dup_out_a.encoder_failed_handled);
    assert_eq!(attempt_a, 4);

    // =========================================================================
    // Part B: 75 distinct undrained failed epochs where ONLY the oldest 8 sparse eligible epochs
    // (`2, 4, 6, 8, 10, 12, 14, 16`) are eligible (interleaved with unfailed eligible `1, 3, 5, 7, 9, 11, 13, 15`)
    // and 67 newer failed epochs (`100..=166`) are stale (`current_epoch = 300`):
    // Must preserve all 8 oldest exact failures past 64 and deterministically escalate `0 -> 8` (`Faulted`)!
    // =========================================================================
    let mailbox_b = AudioControlMailbox::new(None);
    let mut tracker_b = RetiringAudioEpochTracker::new();
    for ep in 1..=16u64 {
        tracker_b.record_retiring_epoch_with_fence(ep, 400 + ep);
    }
    let mut epoch_b = 300u64;
    let mut active_privacy_b = privacy_gate.current_revision();
    let mut health_b = None;
    let mut route_b = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut mic_b = EffectiveMicStatus::Off;
    let mut attempt_b = 0u32;
    let mut retry_b = None;
    let mut phase_b = RuntimePhase::Ready;
    let mut last_err_b = None;

    let sparse_eligible_failed = [2u64, 4, 6, 8, 10, 12, 14, 16];
    for &ep in &sparse_eligible_failed {
        mailbox_b.publish(AudioControlEvent::EncoderFailed {
            epoch: ep,
            error: format!("Sparse oldest failure #{ep}"),
        });
    }
    for ep in 100..=166u64 {
        mailbox_b.publish(AudioControlEvent::EncoderFailed {
            epoch: ep,
            error: format!("Newer stale failure #{ep}"),
        });
    }

    let drained_b = mailbox_b.drain();
    assert_eq!(
        drained_b
            .iter()
            .filter(|e| matches!(e, AudioControlEvent::EncoderFailed { .. }))
            .count(),
        75
    );

    let out_b = process_drained_audio_control_batch_with_tracker(
        drained_b,
        &mut tracker_b,
        &mut epoch_b,
        &mut active_privacy_b,
        &privacy_gate,
        &mut health_b,
        &mut route_b,
        &mut mic_b,
        &mut attempt_b,
        &mut retry_b,
        &mut phase_b,
        &mut last_err_b,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(out_b.encoder_failed_handled);
    assert!(!out_b.force_rebuild);
    assert_eq!(attempt_b, 8);
    assert!(retry_b.is_none());
    assert!(
        matches!(phase_b, RuntimePhase::Faulted(_)),
        "Expected deterministic escalation to RuntimePhase::Faulted across >64 undrained failures, got {phase_b:?}"
    );
}

// ============================================================================
// Phase 2 Sign-Off Round 7 Regressions (b978bb2..870af60 Fixes 1 ..= 2)
// ============================================================================

/// Round-7 Sign-Off Fix #1 (P0): Publishing 25+ consecutive `PrivacyRouteChanged` events (`seq = 1..=25`,
/// exceeding the old cap 16) before `drain()` — plus an out-of-order lower `seq` after `25` — loses ZERO
/// privacy boundaries in the O(1) `pending_privacy_change` slot: `drain()` delivers `seq = 25`, the
/// supervisor bumps `privacy_revision` and flushes the ring buffer, duplicate `<= 25` is a no-op,
/// and a new `seq = 26` triggers a fresh privacy flush.
#[test]
fn regression_p2_r8_01_over_25_consecutive_privacy_route_changed_events_retain_highest_seq_with_zero_loss()
 {
    let mailbox = AudioControlMailbox::new(None);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (_pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(16);
    let (ui_tx, ui_rx) = bounded::<UiEvent>(32);

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 25u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let initial_privacy_rev = active_privacy_rev;
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;

    // Seed buffered GOP in `rb` under `initial_privacy_rev`:
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(
            epoch,
            active_privacy_rev,
            Some(sample_video_cfg()),
            Some(sample_audio_cfg()),
            "Apex",
        );
        assert!(g.push_video_packet_epoch(
            epoch,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 1, 2, 3][..]),
                pts_hns: 0,
                duration_hns: HNS_PER_SEC,
                is_keyframe: true,
            }
        ));
    }
    assert_eq!(rb.lock().gop_count(), 1);

    // 1. Publish 25 consecutive `PrivacyRouteChanged` events (`seq = 1..=25`) BEFORE draining,
    // followed by an out-of-order lower `seq = 12` and duplicate `seq = 25`:
    for seq in 1..=25u64 {
        mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
            epoch: seq,
            privacy_event_seq: seq,
            reason: format!("Default mic switch #{seq}"),
        });
    }
    mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
        epoch: 12,
        privacy_event_seq: 12,
        reason: "Stale out-of-order lower seq 12 must NEVER overwrite seq 25".to_string(),
    });
    mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
        epoch: 25,
        privacy_event_seq: 25,
        reason: "Duplicate seq 25 must not overwrite".to_string(),
    });

    let drained = mailbox.drain();
    assert_eq!(
        drained,
        vec![AudioControlEvent::PrivacyRouteChanged {
            epoch: 25,
            privacy_event_seq: 25,
            reason: "Default mic switch #25".to_string(),
        }],
        "Lossless O(1) pending_privacy_change slot must retain exact highest seq=25!"
    );

    // 2. Supervisor processes `seq = 25` -> MUST bump `privacy_revision`, rotate `epoch`, and flush `rb`:
    let out_25 = process_drained_audio_control_batch_with_tracker(
        drained,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(out_25.force_rebuild && out_25.stop_reset_privacy);
    assert_eq!(tracker.last_handled_privacy_event_seq(), 25);
    assert_eq!(epoch, 26);
    assert!(active_privacy_rev > initial_privacy_rev);
    assert!(!privacy_gate.admits_clipboard_copy(initial_privacy_rev));
    assert_eq!(rb.lock().gop_count(), 0);
    assert!(matches!(
        ui_rx.try_recv(),
        Ok(UiEvent::PrivacyBoundaryReset)
    ));

    // 3. Re-publishing/draining duplicate `seq <= 25` (`seq = 20` and `seq = 25`) MUST be a clean no-op:
    let rev_after_25 = active_privacy_rev;
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(epoch, rev_after_25, Some(sample_video_cfg()), None, "Apex");
        assert!(g.push_video_packet_epoch(
            epoch,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 4, 5, 6][..]),
                pts_hns: 0,
                duration_hns: HNS_PER_SEC,
                is_keyframe: true,
            }
        ));
    }
    mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
        epoch: 20,
        privacy_event_seq: 20,
        reason: "Older seq 20".to_string(),
    });
    mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
        epoch: 25,
        privacy_event_seq: 25,
        reason: "Duplicate seq 25".to_string(),
    });
    let out_dup = process_drained_audio_control_batch_with_tracker(
        mailbox.drain(),
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(!out_dup.force_rebuild && !out_dup.retire_pipeline);
    assert_eq!(epoch, 26);
    assert_eq!(active_privacy_rev, rev_after_25);
    assert_eq!(rb.lock().gop_count(), 1);
    assert!(ui_rx.try_recv().is_err());

    // 4. Publishing a new `seq = 26` MUST trigger a fresh privacy flush and `privacy_revision` bump:
    mailbox.publish(AudioControlEvent::PrivacyRouteChanged {
        epoch: 26,
        privacy_event_seq: 26,
        reason: "Fresh default mic switch #26".to_string(),
    });
    let out_26 = process_drained_audio_control_batch_with_tracker(
        mailbox.drain(),
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(out_26.force_rebuild && out_26.stop_reset_privacy);
    assert_eq!(tracker.last_handled_privacy_event_seq(), 26);
    assert_eq!(epoch, 27);
    assert!(active_privacy_rev > rev_after_25);
    assert!(!privacy_gate.admits_clipboard_copy(rev_after_25));
    assert_eq!(rb.lock().gop_count(), 0);
    assert!(matches!(
        ui_rx.try_recv(),
        Ok(UiEvent::PrivacyBoundaryReset)
    ));
}

/// Round-7 Sign-Off Fix #2 (P1 — Exact Anti-False-Count Test): Sparse failed epochs straddling an
/// unfailed eligible epoch inside a merged `RetiringEpochSpan` NEVER falsely increment `recovery_attempt`
/// for the unfailed epoch (even when >64 distinct undrained failures occur!).
#[test]
fn regression_p2_r8_02_sparse_failed_epochs_across_merged_retiring_spans_never_falsely_count_unfailed_epochs()
 {
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (_pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(16);
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(32);

    // =========================================================================
    // Case A: Merged `RetiringEpochSpan` covering `[40..=60]` (including unfailed eligible epoch `50`),
    // while sparse epochs `10` and `1000` (plus 70 other ineligible epochs `2000..=2069` so >64 undrained
    // failures accumulate!) fail — NEITHER matching `40..=60` nor `current_epoch (70)`:
    // `recovery_attempt` MUST stay `0` (ZERO false counts on unfailed epoch `50`!).
    // =========================================================================
    let mailbox_a = AudioControlMailbox::new(None);
    let mut tracker_a = RetiringAudioEpochTracker::new();
    for ep in 40..=60u64 {
        tracker_a.record_retiring_epoch_with_fence(ep, 500 + ep);
    }
    // Confirm span coalescing actually created a merged `RetiringEpochSpan` covering epoch `50`:
    assert_eq!(tracker_a.pending_retiring_count(), 16);
    assert!(
        tracker_a
            .retiring_spans()
            .iter()
            .any(|s| s.min_epoch < s.max_epoch),
        "Expected coalesced RetiringEpochSpan when 21 spans were registered into cap 16"
    );
    assert!(tracker_a.is_tracking_retiring_epoch(50));

    mailbox_a.publish(AudioControlEvent::EncoderFailed {
        epoch: 10,
        error: "Sparse failure below eligible span".to_string(),
    });
    mailbox_a.publish(AudioControlEvent::EncoderFailed {
        epoch: 1000,
        error: "Sparse failure above eligible span".to_string(),
    });
    for ep in 2000..=2069u64 {
        mailbox_a.publish(AudioControlEvent::EncoderFailed {
            epoch: ep,
            error: format!("Ineligible failure #{ep}"),
        });
    }

    let mut epoch_a = 70u64;
    let mut priv_a = privacy_gate.current_revision();
    let mut health_a = None;
    let mut route_a = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut mic_a = EffectiveMicStatus::Off;
    let mut attempt_a = 0u32;
    let mut retry_a = None;
    let mut phase_a = RuntimePhase::Ready;
    let mut err_a = None;

    let out_a = process_drained_audio_control_batch_with_tracker(
        mailbox_a.drain(),
        &mut tracker_a,
        &mut epoch_a,
        &mut priv_a,
        &privacy_gate,
        &mut health_a,
        &mut route_a,
        &mut mic_a,
        &mut attempt_a,
        &mut retry_a,
        &mut phase_a,
        &mut err_a,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(!out_a.encoder_failed_handled);
    assert_eq!(
        attempt_a, 0,
        "Sparse failures (10, 1000, 2000..=2069) falsely incremented recovery_attempt for unfailed epoch 50!"
    );
    assert_eq!(phase_a, RuntimePhase::Ready);

    // =========================================================================
    // Case B: Merged `RetiringEpochSpan` covering `[10..=60]` (including `10` AND unfailed `50`),
    // where `10` was ALREADY counted (`attempt_b == 1`), `50` is eligible and UNFAILED, and sparse
    // `10` (re-delivered) + `1000` + `2000..=2069` (ineligible/outside) are drained together:
    // `recovery_attempt` MUST remain `1` (ZERO false counts on unfailed epoch `50`!).
    // =========================================================================
    let mailbox_b = AudioControlMailbox::new(None);
    let mut tracker_b = RetiringAudioEpochTracker::new();
    for ep in (10..=50).step_by(2) {
        tracker_b.record_retiring_epoch_with_fence(ep, 600 + ep);
    }
    assert!(
        tracker_b.retiring_spans().front().unwrap().min_epoch == 10
            && tracker_b.retiring_spans().front().unwrap().max_epoch > 10
    );
    assert!(tracker_b.is_tracking_retiring_epoch(50));

    let mut epoch_b = 70u64;
    tracker_b.mark_failure_counted(10, epoch_b);

    mailbox_b.publish(AudioControlEvent::EncoderFailed {
        epoch: 10,
        error: "Already-counted epoch 10".to_string(),
    });
    mailbox_b.publish(AudioControlEvent::EncoderFailed {
        epoch: 1000,
        error: "Ineligible outside epoch 1000".to_string(),
    });
    for ep in 2000..=2069u64 {
        mailbox_b.publish(AudioControlEvent::EncoderFailed {
            epoch: ep,
            error: format!("Ineligible outside epoch #{ep}"),
        });
    }

    let mut priv_b = privacy_gate.current_revision();
    let mut health_b = None;
    let mut route_b = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut mic_b = EffectiveMicStatus::Off;
    let mut attempt_b = 1u32;
    let mut retry_b = None;
    let mut phase_b = RuntimePhase::Recovering {
        error: "epoch 10".to_string(),
        attempt: 1,
    };
    let mut err_b = None;

    let out_b = process_drained_audio_control_batch_with_tracker(
        mailbox_b.drain(),
        &mut tracker_b,
        &mut epoch_b,
        &mut priv_b,
        &privacy_gate,
        &mut health_b,
        &mut route_b,
        &mut mic_b,
        &mut attempt_b,
        &mut retry_b,
        &mut phase_b,
        &mut err_b,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(!out_b.encoder_failed_handled);
    assert_eq!(
        attempt_b, 1,
        "Already-counted epoch 10 + outside epoch 1000 falsely incremented recovery_attempt for unfailed epoch 50!"
    );
}

// ============================================================================
// Phase 2 Sign-Off Round 8 Regressions (870af60..db39ca4 Fixes 1 ..= 2)
// ============================================================================

/// Round-8 Sign-Off Fix #1a (P1): `Pause` (and `Pause` -> `Resume`) with an undrained eligible `EncoderFailed`
/// in `AudioControlMailbox` (including both pre-stop mailbox failures AND late post-stop/timed-out retiring-epoch
/// teardown failures) NEVER discards the failure: it increments `recovery_attempt`, preserves `recovery_attempt`
/// across `Pause` -> `Resume`, escalates to `RuntimePhase::Faulted` upon reaching `MAX_RECOVERY_ATTEMPTS` (8),
/// and strictly enforces the `UPGRADE_PLAN.md:97` privacy-clear invariant (`privacy_revision` bump + RAM history purge).
#[test]
fn regression_p2_r9_01_pause_and_resume_never_discard_undrained_encoder_failed_and_escalate_to_faulted_while_clearing_private_history()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(64);

    let cfg = FlashClipConfig {
        audio_mode: AudioMode::IncludeAll,
        mic_enabled: true,
        mic_muted: false,
        ..Default::default()
    };

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 10u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Active {
        device_label: "Default Mic".to_string(),
        muted: false,
    };
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;
    let mut manual_paused = false;
    let mut session_locked = false;
    let mut system_suspended = false;
    let mut idle_paused = false;
    let mut frozen_unfocused = None;

    // 1. Steps 1..=6: Undrained eligible `EncoderFailed` sitting in `AudioControlMailbox` when `Pause` runs,
    //    followed by `Resume(Manual)` — `recovery_attempt` MUST increment and persist across `Pause` -> `Resume`!
    for expected_attempt in 1..=6u32 {
        let rev_before_pause = active_privacy_rev;
        let epoch_before_pause = epoch;
        {
            let mut g = rb.lock();
            g.start_new_epoch_with_privacy(
                epoch,
                active_privacy_rev,
                Some(sample_video_cfg()),
                Some(sample_audio_cfg()),
                "Valorant",
            );
            assert!(g.push_video_packet_epoch(
                epoch,
                EncodedPacket {
                    data: Arc::from(&[0, 0, 0, 1, 0x65, 1, 2, 3, 4][..]),
                    pts_hns: 0,
                    duration_hns: HNS_PER_SEC,
                    is_keyframe: true,
                }
            ));
            assert!(g.push_audio_packet_epoch(
                epoch,
                EncodedPacket {
                    data: Arc::from(&[0xAA, 0xBB, 0xCC][..]),
                    pts_hns: 0,
                    duration_hns: 213_333,
                    is_keyframe: true,
                }
            ));
            assert!(g.snapshot().is_some());
        }

        // Queue an undrained eligible `EncoderFailed` for `epoch_before_pause` right before `Pause`:
        audio_ctrl
            .control_mailbox()
            .publish(AudioControlEvent::EncoderFailed {
                epoch: epoch_before_pause,
                error: format!("Undrained AAC failure #{expected_attempt} before Pause"),
            });

        handle_supervisor_pause_command(
            PauseReason::Manual,
            &cfg,
            None,
            &mut manual_paused,
            &mut session_locked,
            &mut system_suspended,
            &mut frozen_unfocused,
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut DeferredDisplayRefresh::default(),
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(250),
        );

        assert!(manual_paused);
        assert_eq!(
            recovery_attempt, expected_attempt,
            "Pause discarded undrained EncoderFailed instead of incrementing recovery_attempt!"
        );
        assert_eq!(
            current_phase,
            RuntimePhase::Paused(PauseReason::Manual),
            "Below threshold ({expected_attempt} < 8), Pause must stay in RuntimePhase::Paused(Manual)"
        );
        // Verify UPGRADE_PLAN.md:97 privacy-clear invariant on Manual Pause:
        assert!(active_privacy_rev > rev_before_pause);
        assert!(!privacy_gate.admits_clipboard_copy(rev_before_pause));
        assert!(epoch > epoch_before_pause);
        {
            let g = rb.lock();
            assert_eq!(g.gop_count(), 0, "Manual Pause must clear buffered GOPs");
            assert_eq!(
                g.total_bytes(),
                0,
                "Manual Pause must clear buffered audio/video bytes"
            );
            assert!(g.snapshot().is_none());
        }
        let mut saw_privacy_reset_ev = false;
        while let Ok(ev) = ui_rx.try_recv() {
            if matches!(ev, UiEvent::PrivacyBoundaryReset) {
                saw_privacy_reset_ev = true;
            }
        }
        assert!(
            saw_privacy_reset_ev,
            "Manual Pause must emit UiEvent::PrivacyBoundaryReset"
        );

        // Now `Resume(Manual)` -> MUST NOT lose `recovery_attempt`!
        let should_rebuild = handle_supervisor_resume_command(
            PauseReason::Manual,
            &mut manual_paused,
            &mut session_locked,
            &mut system_suspended,
            &mut idle_paused,
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut DeferredDisplayRefresh::default(),
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(250),
        );
        assert!(should_rebuild);
        assert!(!manual_paused);
        assert_eq!(current_phase, RuntimePhase::Starting);
        assert_eq!(
            recovery_attempt, expected_attempt,
            "Resume wiped accumulated recovery_attempt across Pause -> Resume!"
        );
        epoch += 1;
        current_phase = RuntimePhase::Ready;
    }

    // 2. Step 7: Late retiring-epoch `EncoderFailed` emitted AFTER `stop_stream_and_wait` times out during `Pause`!
    let ep_step7 = epoch;
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: ep_step7,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: false,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    let start7_deadline = Instant::now() + Duration::from_secs(2);
    let mut started7 = false;
    while Instant::now() < start7_deadline && !started7 {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: e, .. } if e == ep_step7) {
                started7 = true;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(started7);

    // Hold outgoing session teardown so `stop_stream_and_wait` times out inside `Pause`,
    // then emit late `EncoderFailed(ep_step7)` from the retiring audio worker before releasing the stop fence:
    audio_ctrl.set_teardown_hold_for_test(true);
    audio_ctrl.send(
        AudioWorkerCmd::SimulatePrivacyChangeWithLateStopEncodeFailure {
            epoch: ep_step7,
            reason: "Mic route change right before Pause".to_string(),
            encode_error: "Late outgoing teardown AAC failure #7 during Pause".to_string(),
        },
    );
    // Wait briefly until `PrivacyRouteChanged` is published so the teardown failure is armed on `sess`:
    let arm_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < arm_deadline {
        let snap_ev = audio_ctrl.drain_control_events();
        if snap_ev
            .iter()
            .any(|e| matches!(e, AudioControlEvent::PrivacyRouteChanged { .. }))
        {
            for ev in snap_ev {
                audio_ctrl.control_mailbox().publish(ev);
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    handle_supervisor_pause_command(
        PauseReason::Manual,
        &cfg,
        None,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut frozen_unfocused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(
        tracker.is_tracking_retiring_epoch(ep_step7),
        "Timed-out stop fence during Pause must keep retiring epoch ep_step7 tracked!"
    );

    // Release the outgoing worker's late `EncoderFailed(ep_step7)` and complete the stop fence:
    audio_ctrl.allow_held_teardown_failure_emit_for_test();
    std::thread::sleep(Duration::from_millis(30));
    audio_ctrl.set_teardown_hold_for_test(false);
    std::thread::sleep(Duration::from_millis(30));

    let _ = handle_supervisor_resume_command(
        PauseReason::Manual,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut idle_paused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert_eq!(
        recovery_attempt, 7,
        "Late post-stop retiring EncoderFailed from Pause was lost instead of reaching attempt 7!"
    );
    assert!(!tracker.is_tracking_retiring_epoch(ep_step7));

    // 3. Step 8: Undrained `EncoderFailed` during `Pause` hits `MAX_RECOVERY_ATTEMPTS` (8) ->
    //    MUST escalate immediately to `RuntimePhase::Faulted` while STILL clearing private history!
    epoch += 1;
    current_phase = RuntimePhase::Ready;
    let rev_before_fault_pause = active_privacy_rev;
    {
        let mut g = rb.lock();
        g.start_new_epoch_with_privacy(
            epoch,
            active_privacy_rev,
            Some(sample_video_cfg()),
            Some(sample_audio_cfg()),
            "Valorant",
        );
        assert!(g.push_video_packet_epoch(
            epoch,
            EncodedPacket {
                data: Arc::from(&[0, 0, 0, 1, 0x65, 9, 8, 7][..]),
                pts_hns: 0,
                duration_hns: HNS_PER_SEC,
                is_keyframe: true,
            }
        ));
        assert_eq!(g.gop_count(), 1);
    }
    audio_ctrl
        .control_mailbox()
        .publish(AudioControlEvent::EncoderFailed {
            epoch,
            error: "8th AAC failure hitting threshold on Pause".to_string(),
        });

    handle_supervisor_pause_command(
        PauseReason::Manual,
        &cfg,
        None,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut frozen_unfocused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert_eq!(recovery_attempt, MAX_RECOVERY_ATTEMPTS);
    assert!(retry_after.is_none());
    assert!(
        matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("8th AAC failure")),
        "8th failure drained during Pause must escalate to RuntimePhase::Faulted, got {current_phase:?}"
    );
    assert!(active_privacy_rev > rev_before_fault_pause);
    assert!(!privacy_gate.admits_clipboard_copy(rev_before_fault_pause));
    assert_eq!(
        rb.lock().gop_count(),
        0,
        "Private history must still be purged even when Pause escalates to Faulted"
    );

    // Automatic `SessionUnlocked` wake must NOT clear `RuntimePhase::Faulted`:
    manual_paused = false;
    session_locked = true;
    assert!(!handle_supervisor_resume_command(
        PauseReason::SessionLocked,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut idle_paused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    ));
    assert!(matches!(current_phase, RuntimePhase::Faulted(_)));
    assert_eq!(recovery_attempt, MAX_RECOVERY_ATTEMPTS);

    // Explicit user `Resume(Manual)` retry cleanly exits `Faulted` back to `Starting` (`recovery_attempt = 0`):
    manual_paused = true;
    assert!(handle_supervisor_resume_command(
        PauseReason::Manual,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut idle_paused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    ));
    assert_eq!(current_phase, RuntimePhase::Starting);
    assert_eq!(recovery_attempt, 0);

    audio_ctrl.shutdown_and_join();
}

/// Round-8 Sign-Off Fix #1b & #2 (P1): `ApplyConfig` (across privacy-tightening updates like `mic_muted: false -> true`
/// and `IncludeAll -> ExcludeDiscord`, benign live tweaks like `quick_seconds` / `mic_gain`, and contract restarts)
/// NEVER drains-and-discards `EncoderFailed` and NEVER prematurely resets `recovery_attempt`, deterministically
/// escalating to `RuntimePhase::Faulted` (with exact bounded arithmetic and zero `saturating_add`).
#[test]
fn regression_p2_r9_02_apply_config_live_and_privacy_updates_never_discard_undrained_encoder_failed_and_escalate_to_faulted()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(64);

    let mut cfg = FlashClipConfig {
        audio_mode: AudioMode::IncludeAll,
        mic_enabled: true,
        mic_muted: false,
        quick_seconds: 15,
        ..Default::default()
    };

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 50u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Active {
        device_label: "Default Mic".to_string(),
        muted: false,
    };
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;
    let mut idle_paused = false;
    let mut frozen_unfocused = None;

    // Exercise 8 consecutive `ApplyConfig` updates with undrained `EncoderFailed` events:
    // - Odd steps (1, 3, 5, 7) and final step 8: privacy-tightening `ApplyConfig` (`mic_muted: false -> true`
    //   or `IncludeAll -> ExcludeDiscord` -> `GameOnly` -> `VideoOnly`) — the exact `lib.rs:1837` path!
    // - Even steps (2, 4, 6): live non-privacy tweaks (`quick_seconds`, `mic_gain`) and contract restarts (`fps`).
    for expected_attempt in 1..=MAX_RECOVERY_ATTEMPTS {
        let is_privacy_tightening = matches!(expected_attempt, 1 | 3 | 5 | 7 | 8);
        let is_contract_restart = expected_attempt == 6;
        let mix_params_changed = matches!(expected_attempt, 1 | 2 | 5 | 8);

        if is_privacy_tightening {
            cfg.mic_muted = true;
            if expected_attempt == 3 {
                cfg.audio_mode = AudioMode::ExcludeDiscord;
            } else if expected_attempt == 5 {
                cfg.audio_mode = AudioMode::GameOnly;
            }
        } else if is_contract_restart {
            cfg.fps = if cfg.fps == 60 { 30 } else { 60 };
        } else {
            cfg.quick_seconds = 20 + expected_attempt;
            cfg.mic_gain = 1.15;
            cfg.mic_muted = false;
        }

        let pre_rev = active_privacy_rev;
        {
            let mut g = rb.lock();
            g.start_new_epoch_with_privacy(
                epoch,
                active_privacy_rev,
                Some(sample_video_cfg()),
                Some(sample_audio_cfg()),
                "CS2",
            );
            assert!(g.push_video_packet_epoch(
                epoch,
                EncodedPacket {
                    data: Arc::from(&[0, 0, 0, 1, 0x65, 1, 3, 5, 7][..]),
                    pts_hns: 0,
                    duration_hns: HNS_PER_SEC,
                    is_keyframe: true,
                }
            ));
            assert_eq!(g.gop_count(), 1);
        }

        audio_ctrl
            .control_mailbox()
            .publish(AudioControlEvent::EncoderFailed {
                epoch,
                error: format!("Undrained AAC failure #{expected_attempt} before ApplyConfig"),
            });

        let entered_already_faulted = matches!(current_phase, RuntimePhase::Faulted(_));
        assert!(!entered_already_faulted);

        let dec: ApplyConfigRecoveryDecision = handle_supervisor_apply_config_audio_and_recovery(
            entered_already_faulted,
            is_privacy_tightening || is_contract_restart,
            is_privacy_tightening,
            mix_params_changed,
            false,
            &cfg,
            None,
            false,
            false,
            false,
            &mut idle_paused,
            &mut frozen_unfocused,
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut DeferredDisplayRefresh::default(),
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(250),
        );

        assert_eq!(
            recovery_attempt, expected_attempt,
            "ApplyConfig (step #{expected_attempt}, privacy={is_privacy_tightening}) discarded EncoderFailed or wiped recovery_attempt!"
        );
        assert!(
            !dec.force_rebuild,
            "ApplyConfig handling an EncoderFailed must respect backoff / Faulted instead of forcing immediate unthrottled rebuild"
        );
        if is_privacy_tightening {
            assert!(
                active_privacy_rev > pre_rev,
                "Privacy-tightening ApplyConfig must bump privacy_revision"
            );
            assert!(!privacy_gate.admits_clipboard_copy(pre_rev));
            assert_eq!(
                rb.lock().gop_count(),
                0,
                "Privacy-tightening ApplyConfig must clear buffered replay history"
            );
            let mut saw_reset = false;
            while let Ok(ev) = ui_rx.try_recv() {
                if matches!(ev, UiEvent::PrivacyBoundaryReset) {
                    saw_reset = true;
                }
            }
            assert!(saw_reset);
        }

        if expected_attempt < MAX_RECOVERY_ATTEMPTS {
            assert!(matches!(
                current_phase,
                RuntimePhase::Recovering { attempt, .. } if attempt == expected_attempt
            ));
            assert!(retry_after.is_some());

            // Also confirm a subsequent benign live `ApplyConfig` with NO new failure while in `Recovering`
            // does NOT wipe `recovery_attempt` back to 0!
            cfg.quick_seconds += 1;
            let benign_dec = handle_supervisor_apply_config_audio_and_recovery(
                false,
                false,
                false,
                false,
                false,
                &cfg,
                None,
                false,
                false,
                false,
                &mut idle_paused,
                &mut frozen_unfocused,
                &audio_ctrl,
                &mut tracker,
                &mut epoch,
                &mut active_privacy_rev,
                &privacy_gate,
                &mut epoch_health,
                &mut effective_route,
                &mut effective_mic,
                &mut recovery_attempt,
                &mut DeferredDisplayRefresh::default(),
                &mut retry_after,
                &mut current_phase,
                &mut last_error,
                &rb,
                &pkt_rx,
                &ui_tx,
                None,
                Duration::from_millis(250),
            );
            assert!(!benign_dec.force_rebuild);
            assert_eq!(
                recovery_attempt, expected_attempt,
                "Benign live ApplyConfig during Recovering wiped recovery_attempt!"
            );

            epoch += 1;
        } else {
            assert!(retry_after.is_none());
            assert!(
                matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("Undrained AAC failure #8")),
                "8th failure during privacy-tightening ApplyConfig must escalate to RuntimePhase::Faulted, got {current_phase:?}"
            );
        }
    }

    // Confirm exact bounded arithmetic in `schedule_pipeline_recovery` (never wraps or exceeds `MAX_RECOVERY_ATTEMPTS`):
    schedule_pipeline_recovery(
        "Extra post-fault call".to_string(),
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
    );
    assert_eq!(recovery_attempt, MAX_RECOVERY_ATTEMPTS);
    assert!(retry_after.is_none());
    assert!(matches!(current_phase, RuntimePhase::Faulted(_)));

    // Finally, verify explicit user `ApplyConfig` WHEN ALREADY in `RuntimePhase::Faulted` (`entered_already_faulted == true`)
    // honors any pending `PrivacyRouteChanged` in `AudioControlMailbox` AND cleanly resets `Faulted` -> `Starting` (`recovery_attempt = 0`):
    let pre_recovery_priv = active_privacy_rev;
    audio_ctrl
        .control_mailbox()
        .publish(AudioControlEvent::PrivacyRouteChanged {
            epoch,
            privacy_event_seq: next_privacy_event_seq(),
            reason: "Default mic changed while Faulted before user ApplyConfig".to_string(),
        });
    let recover_dec = handle_supervisor_apply_config_audio_and_recovery(
        true,
        true,
        false,
        false,
        false,
        &cfg,
        None,
        false,
        false,
        false,
        &mut idle_paused,
        &mut frozen_unfocused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert!(
        active_privacy_rev > pre_recovery_priv,
        "Pending PrivacyRouteChanged must still be honored when recovering from Faulted via ApplyConfig"
    );
    assert!(recover_dec.force_rebuild);
    assert_eq!(recovery_attempt, 0);
    assert_eq!(current_phase, RuntimePhase::Starting);
    assert!(retry_after.is_none());

    audio_ctrl.shutdown_and_join();
}

// ============================================================================
// Phase 2 Sign-Off Round 9 Regressions (db39ca4..a44b06e Fixes 1 ..= 3)
// ============================================================================

/// Round-9 Sign-Off Fix #1 (P1): Non-privacy pipeline rebuilds (`lib.rs:3166, 3220` path via
/// `retire_departing_audio_epoch_for_rebuild` + `prepare_pipeline_rebuild_epoch`) stop the departing
/// audio stream via `stop_stream_and_wait` and register `(prev_epoch, fence_seq)` in `RetiringAudioEpochTracker`.
/// A late `EncoderFailed` emitted by `prev_epoch` AFTER the rebuild to `prev_epoch + 1` has already started
/// is STILL honored, increments `recovery_attempt`, and escalates deterministically to `RuntimePhase::Faulted`
/// with ZERO double-counting.
#[test]
fn regression_p2_r10_01_non_privacy_pipeline_rebuild_registers_departing_epoch_and_honors_late_encoder_failed_without_double_counting()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(64);

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut epoch = 200u64;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let initial_privacy_rev = active_privacy_rev;
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;

    let mic_off = MicSessionSpec {
        enabled: false,
        muted: false,
        endpoint_id: String::new(),
        system_gain: 1.0,
        mic_gain: 1.0,
    };

    for expected_attempt in 1..=MAX_RECOVERY_ATTEMPTS {
        let prev_epoch = epoch;
        audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
            epoch: prev_epoch,
            mode: AudioMode::IncludeAll,
            bitrate_bps: 160_000,
            game_target: None,
            pinned_exe_stem: None,
            mic: mic_off.clone(),
        });
        let start_deadline = Instant::now() + Duration::from_secs(2);
        let mut started = false;
        while Instant::now() < start_deadline && !started {
            for ev in audio_ctrl.drain_control_events() {
                if matches!(ev, AudioControlEvent::EpochFormat { epoch: e, .. } if e == prev_epoch)
                {
                    started = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(started, "Expected EpochFormat for prev_epoch={prev_epoch}");

        // Hold outgoing teardown so `stop_stream_and_wait` times out on rebuild, and trigger a PURE
        // NON-PRIVACY `RouteInvalidated` with an `EncoderFailed(prev_epoch)` armed on teardown:
        audio_ctrl.set_teardown_hold_for_test(true);
        audio_ctrl.send(
            AudioWorkerCmd::SimulateRouteInvalidatedWithLateStopEncodeFailure {
                epoch: prev_epoch,
                reason: format!("Default render endpoint switched #{expected_attempt}"),
                encode_error: format!(
                    "Late departing-epoch AAC failure #{expected_attempt} after non-privacy rebuild"
                ),
            },
        );

        let inv_deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_route_inv = false;
        while Instant::now() < inv_deadline && !saw_route_inv {
            let out = drain_and_process_audio_control_with_stop_fence_timeout(
                &audio_ctrl,
                &mut tracker,
                &mut epoch,
                &mut active_privacy_rev,
                &privacy_gate,
                &mut epoch_health,
                &mut effective_route,
                &mut effective_mic,
                &mut recovery_attempt,
                &mut retry_after,
                &mut current_phase,
                &mut last_error,
                &rb,
                &pkt_rx,
                &ui_tx,
                None,
                Duration::from_millis(20),
            );
            if out.force_rebuild {
                saw_route_inv = true;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(
            saw_route_inv,
            "Expected non-privacy RouteInvalidated force_rebuild"
        );
        assert_eq!(
            active_privacy_rev, initial_privacy_rev,
            "Non-privacy rebuild must NOT bump privacy_revision"
        );

        // Execute the exact non-privacy pipeline rebuild sequence (`force_rebuild` stop + `prepare_pipeline_rebuild_epoch`):
        let rebuild_stop_out = retire_departing_audio_epoch_for_rebuild(
            prev_epoch,
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(20),
        );
        assert!(!rebuild_stop_out.encoder_failed_handled);
        assert!(
            tracker.is_tracking_retiring_epoch(prev_epoch),
            "Non-privacy pipeline rebuild failed to register departing prev_epoch={prev_epoch} in RetiringAudioEpochTracker!"
        );
        assert!(
            tracker
                .retiring_spans()
                .iter()
                .any(|s| s.contains(prev_epoch) && s.fence_seq != 0),
            "Departing prev_epoch={prev_epoch} must be bound to a non-zero stop fence_seq"
        );

        let mut cancel_save = false;
        let rebuilt_epoch = prepare_pipeline_rebuild_epoch(
            false,
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut DeferredDisplayRefresh::default(),
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(20),
            &mut cancel_save,
        )
        .expect("Expected rebuilt epoch prev_epoch + 1");
        assert_eq!(rebuilt_epoch, prev_epoch + 1);
        assert_eq!(epoch, prev_epoch + 1);
        assert!(
            tracker.is_tracking_retiring_epoch(prev_epoch),
            "Departing prev_epoch must stay tracked after advancing to rebuilt_epoch!"
        );

        // Queue `StartEpochWithMix(rebuilt_epoch)` just like `DisplayResolution::Resolved` does:
        audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
            epoch: rebuilt_epoch,
            mode: AudioMode::IncludeAll,
            bitrate_bps: 160_000,
            game_target: None,
            pinned_exe_stem: None,
            mic: mic_off.clone(),
        });

        // Now — AFTER the rebuild to `rebuilt_epoch` has already started — release ONLY the departing
        // `prev_epoch` worker's late `EncoderFailed(prev_epoch)` while keeping its stop fence unconfirmed:
        audio_ctrl.allow_held_teardown_failure_emit_for_test();
        std::thread::sleep(Duration::from_millis(25));

        let late_out = drain_and_process_audio_control_with_stop_fence_timeout(
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(20),
        );
        assert!(
            late_out.encoder_failed_handled,
            "Late EncoderFailed from departing prev_epoch={prev_epoch} after non-privacy rebuild was dropped as stale!"
        );
        assert_eq!(recovery_attempt, expected_attempt);

        // Re-deliver duplicate `EncoderFailed(prev_epoch)` while fence is still unconfirmed -> ZERO double-counting:
        audio_ctrl
            .control_mailbox()
            .publish(AudioControlEvent::EncoderFailed {
                epoch: prev_epoch,
                error: "Duplicate late teardown failure".to_string(),
            });
        let dup_out = drain_and_process_audio_control_with_stop_fence_timeout(
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(20),
        );
        assert!(!dup_out.encoder_failed_handled);
        assert_eq!(
            recovery_attempt, expected_attempt,
            "Duplicate EncoderFailed for departing prev_epoch double-counted!"
        );

        // Release the held teardown fence and perform one post-confirmation drain so `prev_epoch` (and `rebuilt_epoch`) prune cleanly:
        audio_ctrl.set_teardown_hold_for_test(false);
        std::thread::sleep(Duration::from_millis(30));
        let _ = drain_and_process_audio_control_with_stop_fence_timeout(
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
            Duration::from_millis(100),
        );
        assert!(
            !tracker.is_tracking_retiring_epoch(prev_epoch),
            "Confirmed retiring prev_epoch must be pruned after post-confirmation drain"
        );

        if expected_attempt < MAX_RECOVERY_ATTEMPTS {
            assert!(matches!(
                current_phase,
                RuntimePhase::Recovering { attempt, .. } if attempt == expected_attempt
            ));
            assert!(retry_after.is_some());
            retry_after = None;
            current_phase = RuntimePhase::Ready;
            epoch += 1;
        } else {
            assert!(retry_after.is_none());
            assert!(
                matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("Late departing-epoch AAC failure #8")),
                "8th late departing-epoch failure after non-privacy rebuild must escalate to RuntimePhase::Faulted, got {current_phase:?}"
            );
        }
    }

    audio_ctrl.shutdown_and_join();
}

/// Round-9 Sign-Off Fix #2 (P1): `apply_focus_grace_pause_transition` returns an explicit `Err` when
/// `paused_accum_hns + added_paused_delta_hns` overflows `i64` (never panicking and never silently
/// clamping to `i64::MAX`), and the audio worker maps that `Err` cleanly to `AudioControlEvent::EncoderFailed`
/// and faults/terminates the audio epoch.
#[test]
fn regression_p2_r10_02_focus_grace_pause_accumulation_overflow_returns_err_and_faults_audio_epoch_without_clamping_or_panic()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Direct unit checks on `apply_focus_grace_pause_transition`:
    let mut focus_paused = true;
    let mut paused_accum_hns = i64::MAX - 100;
    assert_eq!(
        apply_focus_grace_pause_transition(&mut focus_paused, &mut paused_accum_hns, false, 60),
        Ok(i64::MAX - 40)
    );
    assert!(!focus_paused);
    assert_eq!(paused_accum_hns, i64::MAX - 40);

    // Overflow by 1 tick above `i64::MAX`: MUST return `Err(...)` without panicking and MUST NOT clamp to `i64::MAX`:
    let overflow_res =
        apply_focus_grace_pause_transition(&mut focus_paused, &mut paused_accum_hns, true, 41);
    assert!(
        overflow_res.is_err(),
        "Overflowing i64 focus-grace pause duration must return Err(...)"
    );
    assert_ne!(
        paused_accum_hns,
        i64::MAX,
        "paused_accum_hns must NEVER be silently clamped to i64::MAX on overflow!"
    );
    assert_eq!(paused_accum_hns, i64::MAX - 40);

    // 2. End-to-end audio worker + supervisor escalation check:
    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(16);

    let test_epoch = 42u64;
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: test_epoch,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: false,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    let start_deadline = Instant::now() + Duration::from_secs(2);
    let mut started = false;
    while Instant::now() < start_deadline && !started {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 42, .. }) {
                started = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(started);

    // Send a large valid delta (`i64::MAX - 10`), followed by `+25` which overflows `i64`:
    audio_ctrl.send(AudioWorkerCmd::SetFocusGracePaused {
        epoch: test_epoch,
        paused: false,
        added_paused_delta_hns: i64::MAX - 10,
    });
    audio_ctrl.send(AudioWorkerCmd::SetFocusGracePaused {
        epoch: test_epoch,
        paused: false,
        added_paused_delta_hns: 25,
    });

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut epoch = test_epoch;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = MAX_RECOVERY_ATTEMPTS - 1; // 7 -> 8th failure escalates to `Faulted`
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;

    let err_deadline = Instant::now() + Duration::from_secs(2);
    let mut faulted_from_overflow = false;
    while Instant::now() < err_deadline && !faulted_from_overflow {
        let out = drain_and_process_audio_control_with_stop_fence(
            &audio_ctrl,
            &mut tracker,
            &mut epoch,
            &mut active_privacy_rev,
            &privacy_gate,
            &mut epoch_health,
            &mut effective_route,
            &mut effective_mic,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &rb,
            &pkt_rx,
            &ui_tx,
            None,
        );
        if out.encoder_failed_handled {
            faulted_from_overflow = true;
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(
        faulted_from_overflow,
        "Worker must emit AudioControlEvent::EncoderFailed when focus-grace pause accumulator overflows i64"
    );
    assert_eq!(recovery_attempt, MAX_RECOVERY_ATTEMPTS);
    assert!(retry_after.is_none());
    assert!(
        matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("overflowed i64")),
        "Expected RuntimePhase::Faulted reporting i64 overflow, got {current_phase:?}"
    );

    audio_ctrl.shutdown_and_join();
}

/// Round-9 Sign-Off Fix #3 (P1): `advance_epoch` at `*epoch == u64::MAX` returns `Err(EPOCH_EXHAUSTED_FAULT_MSG)`
/// with ZERO panic, stops active audio capture cleanly, and transitions the supervisor immediately into sticky
/// `RuntimePhase::Faulted("Capture epoch counter exhausted; restart FlashClip")` (`retry_after = None`).
#[test]
fn regression_p2_r10_03_advance_epoch_at_u64_max_returns_err_without_panic_and_transitions_to_sticky_faulted()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 1. Direct checked boundary test on `advance_epoch`:
    let mut ep = u64::MAX - 1;
    assert_eq!(advance_epoch(&mut ep), Ok(u64::MAX));
    assert_eq!(ep, u64::MAX);
    assert_eq!(advance_epoch(&mut ep), Err(EPOCH_EXHAUSTED_FAULT_MSG));
    assert_eq!(ep, u64::MAX);

    // 2. Pipeline rebuild / startup at `*epoch == u64::MAX` stops capture cleanly and enters sticky `Faulted`:
    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(32);

    let mut epoch = u64::MAX;
    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: false,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    assert_eq!(audio_ctrl.command_mailbox().active_epoch(), u64::MAX);

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 2u32;
    let mut retry_after = Some(Instant::now() + Duration::from_secs(5));
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;
    let mut cancel_save = false;

    let next_opt = prepare_pipeline_rebuild_epoch(
        false,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
        &mut cancel_save,
    );
    assert_eq!(next_opt, None);
    assert_eq!(epoch, u64::MAX);
    assert_eq!(
        audio_ctrl.command_mailbox().active_epoch(),
        0,
        "Active audio capture must be stopped cleanly on epoch counter exhaustion"
    );
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );
    assert_eq!(last_error.as_deref(), Some(EPOCH_EXHAUSTED_FAULT_MSG));

    // Confirm `Faulted` at `u64::MAX` stays sticky across explicit `Resume(Manual)` and `ApplyConfig`:
    let mut manual_paused = true;
    let mut session_locked = false;
    let mut system_suspended = false;
    let mut idle_paused = false;
    let mut frozen_unfocused = None;
    let cfg = FlashClipConfig::default();

    assert!(!handle_supervisor_resume_command(
        PauseReason::Manual,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut idle_paused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    ));
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );

    let apply_dec = handle_supervisor_apply_config_audio_and_recovery(
        true,
        true,
        true,
        false,
        false,
        &cfg,
        None,
        false,
        false,
        false,
        &mut idle_paused,
        &mut frozen_unfocused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert!(!apply_dec.force_rebuild);
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );

    // 3. Also confirm `Pause` and `PrivacyRouteChanged` at `*epoch == u64::MAX` do not panic, still bump
    //    `privacy_revision` & clear history, and enter sticky `Faulted`:
    let pre_pause_priv = active_privacy_rev;
    current_phase = RuntimePhase::Ready;
    handle_supervisor_pause_command(
        PauseReason::Manual,
        &cfg,
        None,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut frozen_unfocused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut DeferredDisplayRefresh::default(),
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert!(active_privacy_rev > pre_pause_priv);
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );

    let pre_route_priv = active_privacy_rev;
    current_phase = RuntimePhase::Ready;
    let route_out = process_drained_audio_control_batch_with_tracker(
        vec![AudioControlEvent::PrivacyRouteChanged {
            epoch: u64::MAX,
            privacy_event_seq: next_privacy_event_seq(),
            reason: "Mic switch at u64::MAX".to_string(),
        }],
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
    );
    assert!(active_privacy_rev > pre_route_priv);
    assert!(!route_out.force_rebuild);
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );

    audio_ctrl.shutdown_and_join();
}

// ============================================================================
// Phase 2 Sign-Off Round 10 Regressions (a44b06e..a7534ed Fixes 1 ..= 2)
// ============================================================================

struct MockActivePipeline {
    epoch: u64,
    retired: Arc<AtomicBool>,
}

impl ActiveCapturePipeline for MockActivePipeline {
    fn pipeline_epoch(&self) -> u64 {
        self.epoch
    }

    fn retire_pipeline(self) {
        self.retired.store(true, Ordering::SeqCst);
    }
}

/// Round-10 Sign-Off Fix #1 (P1): Explicit user retry / `RefreshDisplays` / manual recovery from `Faulted`
/// (`ApplyConfig`, `Resume(Manual)`, `PinCurrentGame`, `ClearPinnedGame`) NEVER clears unconfirmed
/// `RetiringEpochSpan`s before `is_stop_fence_completed(fence_seq)` returns `true` + one post-confirmation
/// drain completes:
/// - Already-counted failed retiring epochs (`>= oldest_unconfirmed_min_epoch`) stay deduplicated (zero double-counting).
/// - Late uncounted `EncoderFailed` events emitted by an unconfirmed retiring epoch AFTER user retry / `RefreshDisplays`
///   are STILL honored, increment `recovery_attempt`, and escalate deterministically to `RuntimePhase::Faulted`,
///   being pruned ONLY after fence confirmation + subsequent drain.
#[test]
fn regression_p2_r11_01_user_retry_and_refresh_displays_preserve_unconfirmed_retiring_epochs_until_fence_confirmed_and_drained()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, _ui_rx) = bounded::<UiEvent>(64);

    let mut tracker = RetiringAudioEpochTracker::new();
    let retiring_ep = 300u64;
    let already_counted_ep = 299u64;
    let mut epoch = retiring_ep;
    let mut active_privacy_rev = privacy_gate.current_revision();
    let mut epoch_health = None;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut recovery_attempt = 0u32;
    let mut retry_after = None;
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;

    audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
        epoch: retiring_ep,
        mode: AudioMode::IncludeAll,
        bitrate_bps: 160_000,
        game_target: None,
        pinned_exe_stem: None,
        mic: MicSessionSpec {
            enabled: false,
            muted: false,
            endpoint_id: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
        },
    });
    let start_deadline = Instant::now() + Duration::from_secs(2);
    let mut started = false;
    while Instant::now() < start_deadline && !started {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::EpochFormat { epoch: 300, .. }) {
                started = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(started);

    // Hold outgoing teardown so the stop fence stays UNCONFIRMED, and arm a late `EncoderFailed(300)`:
    audio_ctrl.set_teardown_hold_for_test(true);
    audio_ctrl.send(
        AudioWorkerCmd::SimulateRouteInvalidatedWithLateStopEncodeFailure {
            epoch: retiring_ep,
            reason: "Display refresh while retiring epoch teardown is in flight".to_string(),
            encode_error: "Late uncounted retiring-epoch AAC failure after RefreshDisplays"
                .to_string(),
        },
    );
    let inv_deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_inv = false;
    while Instant::now() < inv_deadline && !saw_inv {
        for ev in audio_ctrl.drain_control_events() {
            if matches!(ev, AudioControlEvent::RouteInvalidated { epoch: 300, .. }) {
                saw_inv = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(saw_inv);

    // Also record `already_counted_ep = 299` as an unconfirmed retiring epoch whose failure WAS already counted:
    tracker.record_retiring_epoch(already_counted_ep);
    tracker.mark_failure_counted(already_counted_ep, epoch);

    // Stop `retiring_ep = 300` with a short 20ms timeout so its stop fence remains UNCONFIRMED:
    let _ = retire_departing_audio_epoch_for_rebuild(
        retiring_ep,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    epoch = retiring_ep + 1;
    assert!(tracker.is_tracking_retiring_epoch(retiring_ep));
    assert!(tracker.is_tracking_retiring_epoch(already_counted_ep));
    assert!(tracker.has_counted_failure(already_counted_ep));

    let unconfirmed_fence = tracker
        .retiring_spans()
        .iter()
        .find(|s| s.contains(retiring_ep))
        .map(|s| s.fence_seq)
        .expect("retiring_ep span");
    assert_ne!(unconfirmed_fence, 0);
    assert!(!audio_ctrl.is_stop_fence_completed(unconfirmed_fence));

    // 1. Trigger manual `RefreshDisplays` while `unconfirmed_fence` is NOT yet confirmed:
    let mut no_pipe: Option<MockActivePipeline> = None;
    let mut frozen_unfocused = None;
    let mut force_rebuild = false;
    current_phase = RuntimePhase::Faulted("Prior transient GPU fault".to_string());
    recovery_attempt = MAX_RECOVERY_ATTEMPTS;

    let mut deferred_refresh = DeferredDisplayRefresh::None;
    handle_supervisor_refresh_displays_command(
        epoch,
        &mut no_pipe,
        &audio_ctrl,
        &mut tracker,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut frozen_unfocused,
        &mut force_rebuild,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(matches!(
        deferred_refresh,
        DeferredDisplayRefresh::Manual(_)
    ));
    assert_eq!(current_phase, RuntimePhase::Starting);
    assert_eq!(recovery_attempt, 0);
    assert!(
        tracker.is_tracking_retiring_epoch(retiring_ep),
        "RefreshDisplays wiped unconfirmed retiring epoch before stop fence confirmation!"
    );
    assert!(
        tracker.is_tracking_retiring_epoch(already_counted_ep)
            && tracker.has_counted_failure(already_counted_ep),
        "RefreshDisplays lost already-counted watermark for unconfirmed retiring epoch!"
    );

    // 2. Also execute explicit user retry from `Faulted` via `ApplyConfig`, `Resume(Manual)`,
    //    `PinCurrentGame`, and `ClearPinnedGame` while `unconfirmed_fence` is STILL unconfirmed:
    let cfg = FlashClipConfig::default();
    let mut idle_paused = false;
    current_phase = RuntimePhase::Faulted("Prior fault #2".to_string());
    let _ = handle_supervisor_apply_config_audio_and_recovery(
        true,
        false,
        false,
        false,
        false,
        &cfg,
        None,
        false,
        false,
        false,
        &mut idle_paused,
        &mut frozen_unfocused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(tracker.is_tracking_retiring_epoch(retiring_ep));

    let mut manual_paused = true;
    let mut session_locked = false;
    let mut system_suspended = false;
    current_phase = RuntimePhase::Faulted("Prior fault #3".to_string());
    let _ = handle_supervisor_resume_command(
        PauseReason::Manual,
        &mut manual_paused,
        &mut session_locked,
        &mut system_suspended,
        &mut idle_paused,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(tracker.is_tracking_retiring_epoch(retiring_ep));

    let mut game_tracker = ActiveGameTracker::new();
    let mut active_game_id = None;
    game_tracker.record_eligible_foreground(EligibleGameWindow {
        hwnd_raw: 0x3301,
        pid: std::process::id(),
        create_time_100ns: 133_900_000_000_000_000,
        exe_stem: "eldenring".to_string(),
        game_name: "eldenring".to_string(),
        hmonitor_raw: 0x1001,
    });
    handle_supervisor_pin_current_game_command(
        epoch,
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &mut game_tracker,
        &mut active_game_id,
        &mut no_pipe,
        &audio_ctrl,
        &mut tracker,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut frozen_unfocused,
        &mut force_rebuild,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    handle_supervisor_clear_pinned_game_command(
        epoch,
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &mut game_tracker,
        &mut active_game_id,
        &mut no_pipe,
        &audio_ctrl,
        &mut tracker,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut frozen_unfocused,
        &mut force_rebuild,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(
        tracker.is_tracking_retiring_epoch(retiring_ep),
        "Pin/ClearPinnedGame cleared unconfirmed retiring epoch before fence confirmation!"
    );
    assert!(tracker.has_counted_failure(already_counted_ep));

    // 3. Verify already-counted `already_counted_ep` (299) is NEVER double-counted after user retry:
    audio_ctrl
        .control_mailbox()
        .publish(AudioControlEvent::EncoderFailed {
            epoch: already_counted_ep,
            error: "Duplicate delivery for already-counted epoch 299".to_string(),
        });
    let dup299_out = drain_and_process_audio_control_with_stop_fence_timeout(
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(!dup299_out.encoder_failed_handled);
    assert_eq!(
        recovery_attempt, 0,
        "Already-counted retiring epoch 299 was double-counted!"
    );

    // 4. Now release the late uncounted `EncoderFailed(300)` BEFORE `unconfirmed_fence` confirms
    //    (with `recovery_attempt = MAX_RECOVERY_ATTEMPTS - 1` so this late failure hits threshold 8):
    recovery_attempt = MAX_RECOVERY_ATTEMPTS - 1;
    current_phase = RuntimePhase::Ready;
    audio_ctrl.allow_held_teardown_failure_emit_for_test();
    std::thread::sleep(Duration::from_millis(25));

    let late300_out = drain_and_process_audio_control_with_stop_fence_timeout(
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(
        late300_out.encoder_failed_handled,
        "Late EncoderFailed from unconfirmed retiring epoch 300 was lost after RefreshDisplays / user retry!"
    );
    assert_eq!(recovery_attempt, MAX_RECOVERY_ATTEMPTS);
    assert!(retry_after.is_none());
    assert!(
        matches!(current_phase, RuntimePhase::Faulted(ref msg) if msg.contains("after RefreshDisplays")),
        "Expected escalation to RuntimePhase::Faulted from preserved retiring epoch 300, got {current_phase:?}"
    );
    // Still unconfirmed -> must STILL be tracked until fence confirms + subsequent drain:
    assert!(!audio_ctrl.is_stop_fence_completed(unconfirmed_fence));
    assert!(tracker.is_tracking_retiring_epoch(retiring_ep));

    // Re-deliver duplicate `EncoderFailed(300)` -> zero double-counting:
    audio_ctrl
        .control_mailbox()
        .publish(AudioControlEvent::EncoderFailed {
            epoch: retiring_ep,
            error: "Duplicate epoch 300 failure".to_string(),
        });
    let dup300_out = drain_and_process_audio_control_with_stop_fence_timeout(
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(20),
    );
    assert!(!dup300_out.encoder_failed_handled);

    // 5. Release teardown fence -> confirm fence -> run post-confirmation drain -> NOW pruned cleanly!
    audio_ctrl.set_teardown_hold_for_test(false);
    std::thread::sleep(Duration::from_millis(30));
    assert!(audio_ctrl.is_stop_fence_completed(unconfirmed_fence));
    let _ = drain_and_process_audio_control_with_stop_fence_timeout(
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(100),
    );
    assert!(!tracker.is_tracking_retiring_epoch(retiring_ep));
    assert!(!tracker.is_tracking_retiring_epoch(already_counted_ep));

    audio_ctrl.shutdown_and_join();
}

/// Round-10 Sign-Off Fix #2 (P1): `u64::MAX` epoch exhaustion in `RefreshDisplays`, `PinCurrentGame`,
/// `ClearPinnedGame` (and `prepare_pipeline_rebuild_epoch_with_pipeline`) while capture is actively running
/// unconditionally tears down BOTH the active video capture pipeline (`*pipeline == None` + `retire_pipeline()`)
/// AND the active audio stream (`stop_stream_and_wait`, `active_epoch() == 0`), resets `force_rebuild == false`
/// and `retry_after == None`, and transitions immediately into sticky `RuntimePhase::Faulted` without panicking.
#[test]
fn regression_p2_r11_02_u64_max_exhaustion_in_refresh_displays_pin_and_clear_pinned_game_stops_active_video_and_audio_capture()
 {
    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let (pkt_tx, pkt_rx) = bounded::<AudioPacketMsg>(32);
    let mut audio_ctrl = AudioCaptureController::spawn(pkt_tx);
    let privacy_gate = PrivacyClipboardGate::new();
    let rb = Mutex::new(ReplayRingBuffer::new(45, 32 * MIB));
    let (ui_tx, ui_rx) = bounded::<UiEvent>(64);

    let mic_off = MicSessionSpec {
        enabled: false,
        muted: false,
        endpoint_id: String::new(),
        system_gain: 1.0,
        mic_gain: 1.0,
    };

    let start_active_audio_at_max = |ctrl: &AudioCaptureController| {
        ctrl.send(AudioWorkerCmd::StartEpochWithMix {
            epoch: u64::MAX,
            mode: AudioMode::IncludeAll,
            bitrate_bps: 160_000,
            game_target: None,
            pinned_exe_stem: None,
            mic: mic_off.clone(),
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut ready = false;
        while Instant::now() < deadline && !ready {
            for ev in ctrl.drain_control_events() {
                if matches!(
                    ev,
                    AudioControlEvent::EpochFormat {
                        epoch: u64::MAX,
                        ..
                    }
                ) {
                    ready = true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ready, "Expected active audio stream on epoch u64::MAX");
        assert_eq!(ctrl.command_mailbox().active_epoch(), u64::MAX);
    };

    let mut tracker = RetiringAudioEpochTracker::new();
    let mut active_privacy_rev = privacy_gate.current_revision();

    // =========================================================================
    // 1. `RefreshDisplays` at `epoch == u64::MAX` while video + audio capture are active:
    // =========================================================================
    start_active_audio_at_max(&audio_ctrl);
    let retired_refresh = Arc::new(AtomicBool::new(false));
    let mut pipeline: Option<MockActivePipeline> = Some(MockActivePipeline {
        epoch: u64::MAX,
        retired: Arc::clone(&retired_refresh),
    });
    let mut epoch_health = Some(flashclip::runtime::EpochHealthGate::new(
        u64::MAX,
        AudioMode::IncludeAll,
        Instant::now(),
    ));
    let mut frozen_unfocused = Some("eldenring".to_string());
    let mut force_rebuild = true;
    let mut recovery_attempt = 1u32;
    let mut retry_after = Some(Instant::now() + Duration::from_secs(5));
    let mut current_phase = RuntimePhase::Ready;
    let mut last_error = None;
    rb.lock().set_paused(false);

    let mut deferred_refresh = DeferredDisplayRefresh::Manual(Instant::now());
    handle_supervisor_refresh_displays_command(
        u64::MAX,
        &mut pipeline,
        &audio_ctrl,
        &mut tracker,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut frozen_unfocused,
        &mut force_rebuild,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert!(
        pipeline.is_none() && retired_refresh.load(Ordering::SeqCst),
        "RefreshDisplays at u64::MAX left active video pipeline running!"
    );
    assert_eq!(
        audio_ctrl.command_mailbox().active_epoch(),
        0,
        "RefreshDisplays at u64::MAX left active audio capture running!"
    );
    assert!(epoch_health.is_none());
    assert!(frozen_unfocused.is_none());
    assert_eq!(deferred_refresh, DeferredDisplayRefresh::None);
    assert!(!force_rebuild);
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );
    assert!(
        ui_rx
            .try_iter()
            .any(|ev| matches!(ev, UiEvent::StateUpdated)),
        "Expected UiEvent::StateUpdated on transition to Faulted"
    );

    // =========================================================================
    // 2. `PinCurrentGame` at `epoch == u64::MAX` while video + audio capture are active:
    // =========================================================================
    start_active_audio_at_max(&audio_ctrl);
    let retired_pin = Arc::new(AtomicBool::new(false));
    let mut pipeline_pin: Option<MockActivePipeline> = Some(MockActivePipeline {
        epoch: u64::MAX,
        retired: Arc::clone(&retired_pin),
    });
    let mut game_tracker = ActiveGameTracker::new();
    game_tracker.record_eligible_foreground(EligibleGameWindow {
        hwnd_raw: 0x4401,
        pid: std::process::id(),
        create_time_100ns: 133_910_000_000_000_000,
        exe_stem: "cyberpunk2077".to_string(),
        game_name: "cyberpunk2077".to_string(),
        hmonitor_raw: 0x1001,
    });
    let mut active_game_id = None;
    epoch_health = Some(flashclip::runtime::EpochHealthGate::new(
        u64::MAX,
        AudioMode::GameOnly,
        Instant::now(),
    ));
    force_rebuild = true;
    retry_after = Some(Instant::now() + Duration::from_secs(5));
    current_phase = RuntimePhase::Ready;
    last_error = None;

    handle_supervisor_pin_current_game_command(
        u64::MAX,
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &mut game_tracker,
        &mut active_game_id,
        &mut pipeline_pin,
        &audio_ctrl,
        &mut tracker,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut frozen_unfocused,
        &mut force_rebuild,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert!(
        pipeline_pin.is_none() && retired_pin.load(Ordering::SeqCst),
        "PinCurrentGame at u64::MAX left active video pipeline running!"
    );
    assert_eq!(
        audio_ctrl.command_mailbox().active_epoch(),
        0,
        "PinCurrentGame at u64::MAX left active audio capture running!"
    );
    assert!(!force_rebuild);
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );

    // =========================================================================
    // 3. `ClearPinnedGame` at `epoch == u64::MAX` while video + audio capture are active:
    // =========================================================================
    assert!(game_tracker.pinned_exe_stem().is_some());
    start_active_audio_at_max(&audio_ctrl);
    let retired_clear = Arc::new(AtomicBool::new(false));
    let mut pipeline_clear: Option<MockActivePipeline> = Some(MockActivePipeline {
        epoch: u64::MAX,
        retired: Arc::clone(&retired_clear),
    });
    force_rebuild = true;
    retry_after = Some(Instant::now() + Duration::from_secs(5));
    current_phase = RuntimePhase::Ready;
    last_error = None;

    handle_supervisor_clear_pinned_game_command(
        u64::MAX,
        MonitorMode::ActiveGame,
        AudioMode::GameOnly,
        &mut game_tracker,
        &mut active_game_id,
        &mut pipeline_clear,
        &audio_ctrl,
        &mut tracker,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut frozen_unfocused,
        &mut force_rebuild,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
    );
    assert!(game_tracker.pinned_exe_stem().is_none());
    assert!(active_game_id.is_none());
    assert!(
        pipeline_clear.is_none() && retired_clear.load(Ordering::SeqCst),
        "ClearPinnedGame at u64::MAX left active video pipeline running!"
    );
    assert_eq!(
        audio_ctrl.command_mailbox().active_epoch(),
        0,
        "ClearPinnedGame at u64::MAX left active audio capture running!"
    );
    assert!(!force_rebuild);
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );

    // =========================================================================
    // 4. `prepare_pipeline_rebuild_epoch_with_pipeline` (`advance_epoch` error branch) with active capture:
    // =========================================================================
    start_active_audio_at_max(&audio_ctrl);
    let retired_rebuild = Arc::new(AtomicBool::new(false));
    let mut pipeline_rebuild: Option<MockActivePipeline> = Some(MockActivePipeline {
        epoch: u64::MAX,
        retired: Arc::clone(&retired_rebuild),
    });
    let mut epoch = u64::MAX;
    let mut effective_route = EffectiveAudioRoute::IncludingAllExcludingSelf;
    let mut effective_mic = EffectiveMicStatus::Off;
    let mut cancel_save = false;
    force_rebuild = true;
    retry_after = Some(Instant::now() + Duration::from_secs(5));
    current_phase = RuntimePhase::Ready;

    // A manual refresh queued before the final epoch must not undo this fault.
    deferred_refresh = DeferredDisplayRefresh::Manual(Instant::now() + Duration::from_secs(1));
    let next_ep = prepare_pipeline_rebuild_epoch_with_pipeline(
        false,
        &mut pipeline_rebuild,
        &mut frozen_unfocused,
        &mut force_rebuild,
        &audio_ctrl,
        &mut tracker,
        &mut epoch,
        &mut active_privacy_rev,
        &privacy_gate,
        &mut epoch_health,
        &mut effective_route,
        &mut effective_mic,
        &mut recovery_attempt,
        &mut deferred_refresh,
        &mut retry_after,
        &mut current_phase,
        &mut last_error,
        &rb,
        &pkt_rx,
        &ui_tx,
        None,
        Duration::from_millis(250),
        &mut cancel_save,
    );
    assert_eq!(next_ep, None);
    assert_eq!(deferred_refresh, DeferredDisplayRefresh::None);
    assert!(pipeline_rebuild.is_none() && retired_rebuild.load(Ordering::SeqCst));
    assert_eq!(audio_ctrl.command_mailbox().active_epoch(), 0);
    assert!(!force_rebuild);
    assert!(retry_after.is_none());
    assert_eq!(
        current_phase,
        RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())
    );

    audio_ctrl.shutdown_and_join();
}

#[test]
fn deferred_manual_refresh_cannot_retry_an_exhausted_epoch() {
    let now = Instant::now();
    let exhausted = RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string());
    let mut refresh = DeferredDisplayRefresh::Manual(now);
    assert_eq!(refresh.take_due(now, &exhausted), None);
    assert_eq!(refresh, DeferredDisplayRefresh::None);

    // Automatic topology updates and manual recovery from ordinary faults still work.
    refresh = DeferredDisplayRefresh::Automatic(now);
    assert_eq!(refresh.take_due(now, &exhausted), Some(false));
    refresh = DeferredDisplayRefresh::Manual(now);
    let recoverable = RuntimePhase::Faulted("Encoder error".into());
    assert_eq!(refresh.take_due(now, &recoverable), Some(true));
}

#[test]
fn test_win11_dark_ui_theme_painting_icon_generation_and_zero_subclass_leak() {
    use flashclip::ui_theme::{
        create_flashclip_app_hicon, enable_win11_dark_app_and_menus, live_ui_subclass_state_count,
        render_flashclip_squircle_rgba,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, HGDIOBJ,
        RDW_ALLCHILDREN, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetClientRect, WM_PRINTCLIENT};

    let _serial = P2_SERIAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    enable_win11_dark_app_and_menus();

    // 1. Verify 4x-supersampled app & tray squircle RGBA generation + native HICON lifecycle:
    let app_rgba = render_flashclip_squircle_rgba(32, [0x3B, 0x82, 0xF6], true);
    assert_eq!(app_rgba.len(), 32 * 32 * 4);
    assert_eq!(app_rgba[3], 0, "Outer corner pixel must be transparent");
    let center_idx = (16 * 32 + 16) * 4;
    assert_eq!(app_rgba[center_idx + 3], 255, "Center glyph must be opaque");

    unsafe {
        let hicon = create_flashclip_app_hicon(32);
        assert!(!hicon.is_invalid() && !hicon.0.is_null());
        DestroyIcon(hicon).unwrap();
    }

    // 2. Verify SettingsWindow & TrimWindow dark subclass allocations, painting, and zero leaks:
    let subclass_before = live_ui_subclass_state_count();
    let settings_ud_before = live_settings_userdata_count();
    let trim_ud_before = live_trim_userdata_count();

    let (cw_tx, _cw_rx) = bounded(16);
    let cw = ControlWindow::create(cw_tx).unwrap();
    let wake = cw.wake_handle();

    let cfg = FlashClipConfig::default();
    let (set_tx, _set_rx) = bounded::<SettingsUiEvent>(16);
    let sw = SettingsWindow::open(&cfg, &[], &[], 0, set_tx, wake, false).unwrap();
    assert!(
        live_ui_subclass_state_count() >= subclass_before + 25,
        "Expected all interactive Settings controls to be dark-subclassed"
    );

    let empty_dir = std::env::temp_dir().join(format!("fc_dark_ui_{}", std::process::id()));
    let _ = fs::create_dir_all(&empty_dir);
    let (trim_tx, _trim_rx) = bounded::<TrimUiEvent>(16);
    let tw = TrimWindow::open(empty_dir.clone(), None, trim_tx, wake, false).unwrap();
    assert!(
        live_ui_subclass_state_count() >= subclass_before + 39,
        "Expected all interactive Settings + Trimmer controls to be dark-subclassed"
    );

    // Exercise off-screen rendering & client geometry checks on both windows:
    unsafe {
        let mut s_rc = RECT::default();
        GetClientRect(sw.hwnd(), &mut s_rc).unwrap();
        assert!(
            (s_rc.right - s_rc.left) >= 740 && (s_rc.bottom - s_rc.top) >= 720,
            "SettingsWindow client area too cramped: {:?}",
            s_rc
        );

        let mut t_rc = RECT::default();
        GetClientRect(tw.hwnd(), &mut t_rc).unwrap();
        assert!(
            (t_rc.right - t_rc.left) >= 640 && (t_rc.bottom - t_rc.top) >= 480,
            "TrimWindow client area too cramped: {:?}",
            t_rc
        );

        let mem_dc = CreateCompatibleDC(None);
        let mem_bmp = CreateCompatibleBitmap(mem_dc, 1200, 1200);
        let old = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));
        for w in [sw.hwnd(), tw.hwnd()] {
            let _ = RedrawWindow(
                Some(w),
                None,
                None,
                RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
            let _ = SendMessageW(
                w,
                WM_PRINTCLIENT,
                Some(WPARAM(mem_dc.0 as usize)),
                Some(LPARAM(0x0000_0014 /* PRF_CLIENT | PRF_CHILDREN */)),
            );
        }
        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
        let _ = DeleteDC(mem_dc);
    }

    drop(tw);
    drop(sw);
    assert_eq!(live_ui_subclass_state_count(), subclass_before);
    assert_eq!(live_settings_userdata_count(), settings_ud_before);
    assert_eq!(live_trim_userdata_count(), trim_ud_before);

    let _ = fs::remove_dir_all(&empty_dir);
    drop(cw);
}
