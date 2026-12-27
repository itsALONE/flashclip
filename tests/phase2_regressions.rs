use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use parking_lot::Mutex;
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, RECT, WPARAM};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_BINARY, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CBN_SELCHANGE, CB_SETCURSEL, IDCANCEL, IsWindow, SendMessageW, SetWindowTextW, WM_CLOSE,
    WM_COMMAND, WM_DPICHANGED,
};
use windows_core::HSTRING;

use flashclip::audio::{
    AudioCaptureController, AudioControlEvent, AudioPacketMsg, AudioWorkerCmd, MicSessionSpec,
    should_admit_mic_open_for_token,
};
use flashclip::budget::{MIB, SystemMemorySnapshot};
use flashclip::config::{
    AudioMode, FlashClipConfig, HOTKEY_ID_MIC_MUTE, MonitorMode,
    is_persistent_monitor_device_path,
};
use flashclip::control_window::{ControlWindow, HotkeyBindings};
use flashclip::display::{ActiveGameTracker, DisplayCandidate, EligibleGameWindow, GameIdentity};
use flashclip::ring_buffer::{
    AudioCodecConfig, EncodedPacket, HNS_PER_SEC, ReplayRingBuffer, VideoCodecConfig,
};
use flashclip::runtime::{
    EffectiveMicStatus, PauseReason, PrivacyClipboardGate, RuntimePhase, SaveKind, SupervisorCmd,
    UiEvent, active_mf_guard_count, next_export_job_id,
};
use flashclip::save::SaveWorker;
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
    CaptureEngine, ForegroundFocusSample, apply_privacy_boundary_epoch_reset,
    is_eligible_game_vetoing_idle, reconcile_foreground_game_poll, reset_phase_for_retry,
    schedule_pipeline_recovery,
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

    assert!(saw_privacy_reset, "SetMicMuted(true) must emit PrivacyBoundaryReset");
    assert!(
        saw_save_rejected_empty,
        "Pre-mute buffered audio/video must be flushed synchronously before subsequent Save!"
    );
    assert!(engine.privacy_gate().current_revision() > pre_mute_rev);
    assert!(
        !engine.privacy_gate().admits_clipboard_copy(pre_mute_rev),
        "Stale pre-mute save outcome must NEVER pass PrivacyClipboardGate!"
    );
    assert!(engine.ring_buffer().lock().latest_audio_end_pts_hns().is_none());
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

    let merged_race =
        merge_dirty_settings_onto_live(&live_after_tray_disable, &stale_ui_draft, &dirty_only_quick);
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
            if let AudioControlEvent::PrivacyRouteChanged { epoch: 1, reason } = ev {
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
    assert!(matches!(ui_rx.try_recv(), Ok(UiEvent::PrivacyBoundaryReset)));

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
    assert!(saw_lock_reject, "SubmitTrim was not rejected during SessionLocked");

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
        let st_set = RegSetValueExW(
            hkey,
            &val_w,
            None,
            REG_DWORD,
            Some(&dword_bytes),
        );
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
        assert_eq!(rb.gop_count(), 0, "Manual Pause failed to clear buffered GOPs");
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
