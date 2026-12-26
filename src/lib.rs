pub mod audio;
pub mod budget;
pub mod capture;
pub mod clipboard;
pub mod config;
pub mod control_window;
pub mod display;
pub mod encoder;
pub mod muxer;
pub mod ring_buffer;
pub mod runtime;
pub mod save;
pub mod timeline;
pub mod transcoder;
pub mod tray;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::Mutex;
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, SetEvent,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
};
use windows::Win32::System::WinRT::RO_INIT_MULTITHREADED;

use crate::audio::{AudioCaptureController, AudioWorkerCmd, AudioWorkerEvent};
use crate::budget::{
    BudgetTracker, ReplayBudgetPlan, SystemMemorySnapshot, plan_replay_budget, probe_system_memory,
};
use crate::capture::{
    AcquireFrameOutcome, GpuScreenCapturer, create_d3d11_device_for_display,
};
use crate::clipboard::{copy_file_to_clipboard_hdrop, play_confirmation_chime};
use crate::config::{AudioMode, FlashClipConfig, MonitorMode};
use crate::control_window::UiWakeHandle;
use crate::display::{
    ActiveGameTracker, DisplayCandidate, DisplayResolution, MonitorSpec, enumerate_displays,
    resolve_display_from_candidates,
};
use crate::encoder::HardwareH264Encoder;
use crate::ring_buffer::{HNS_PER_SEC, ReplayRingBuffer, ReplaySnapshot};
use crate::runtime::{
    AppMfGuard, ComThreadGuard, EffectiveAudioRoute, OwnedHandle, PauseReason, RuntimePhase,
    RuntimeStatusSnapshot, SaveKind, SupervisorCmd, UiEvent, WinRtThreadGuard,
};
use crate::save::{SaveJob, SaveWorker, execute_save_job};
use crate::timeline::{EpochTimeline, VideoTickDecision, qpc_now_hns};
use crate::transcoder::DiscordTranscodePlan;

const ACTIVE_GAME_GRACE_DURATION: Duration = Duration::from_secs(2);
const DISPLAY_DEBOUNCE_DURATION: Duration = Duration::from_millis(250);
const MEMORY_PRESSURE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const RECOVERY_BACKOFF_MS: &[u64] = &[250, 1_000, 2_000, 4_000, 10_000];

#[derive(Debug, Clone)]
pub struct SavedClipReport {
    pub game_name: String,
    pub master_path: PathBuf,
    pub master_bytes: u64,
    pub discord_path: Option<PathBuf>,
    pub discord_bytes: Option<u64>,
    pub discord_plan: Option<DiscordTranscodePlan>,
    pub clipboard_path: PathBuf,
    pub duration_secs: f64,
}

#[derive(Debug, Clone, Default)]
pub struct EngineTelemetry {
    pub encoder_name: String,
    pub is_hardware_encoder: bool,
    pub capture_width: u32,
    pub capture_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub source_label: String,
    pub startup_error: Option<String>,
}

/// MTA Capture Supervisor managing explicit display resolution, GPU capture epochs, audio privacy routing,
/// multi-minute RAM budgeting, Active Game focus preservation, and the single-flight MTA `SaveWorker`.
pub struct CaptureEngine {
    cmd_tx: Sender<SupervisorCmd>,
    cmd_wake_event: Option<Arc<OwnedHandle>>,
    ring_buffer: Arc<Mutex<ReplayRingBuffer>>,
    status_snapshot: Arc<Mutex<RuntimeStatusSnapshot>>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl CaptureEngine {
    pub fn start(cfg: &FlashClipConfig) -> Self {
        let (ui_tx, _ui_rx) = bounded::<UiEvent>(32);
        Self::start_with_ui(cfg, ui_tx, None)
    }

    pub fn start_with_ui(
        cfg: &FlashClipConfig,
        ui_tx: Sender<UiEvent>,
        wake: Option<UiWakeHandle>,
    ) -> Self {
        let sys_mem = probe_system_memory().unwrap_or(SystemMemorySnapshot {
            total_phys_bytes: 16 * 1024 * 1024 * 1024,
            avail_phys_bytes: 8 * 1024 * 1024 * 1024,
            remaining_commit_bytes: 8 * 1024 * 1024 * 1024,
        });
        let initial_budget = plan_replay_budget(
            cfg.ram_mode,
            cfg.max_ram_mib,
            cfg.buffer_seconds,
            cfg.fps,
            cfg.video_bitrate_bps,
            cfg.enabled_audio_bitrate_bps(),
            sys_mem,
            0,
        )
        .unwrap_or(ReplayBudgetPlan {
            requested_seconds: cfg.buffer_seconds,
            payload_bytes: 80 * 1024 * 1024,
            planned_bytes: 96 * 1024 * 1024,
            planned_mib: 96,
            ceiling_bytes: 512 * 1024 * 1024,
            ceiling_mib: 512,
            live_target_bytes: 96 * 1024 * 1024,
            hard_cap_bytes: 112 * 1024 * 1024,
            fits_requested_duration: true,
            estimated_seconds: cfg.buffer_seconds,
            suggested_fit_video_bps: None,
            shortfall_notice: None,
        });

        let tracker = BudgetTracker::new(initial_budget.hard_cap_bytes);
        let ring_buffer = Arc::new(Mutex::new(ReplayRingBuffer::with_tracker(
            1,
            cfg.buffer_seconds,
            initial_budget.live_target_bytes,
            tracker,
        )));

        let init_status = RuntimeStatusSnapshot {
            requested_secs: cfg.buffer_seconds,
            estimated_secs: initial_budget.estimated_seconds,
            planned_mib: initial_budget.planned_mib,
            ceiling_mib: initial_budget.ceiling_mib,
            shortfall_notice: initial_budget.shortfall_notice.clone(),
            target_fps: cfg.fps,
            ..Default::default()
        };
        let status_snapshot = Arc::new(Mutex::new(init_status));

        let (cmd_tx, cmd_rx) = bounded::<SupervisorCmd>(64);
        let stop_flag = Arc::new(AtomicBool::new(false));

        let cmd_wake_event = unsafe {
            CreateEventW(None, false, false, None)
                .ok()
                .and_then(OwnedHandle::new)
                .map(Arc::new)
        };

        let rb_clone = Arc::clone(&ring_buffer);
        let status_clone = Arc::clone(&status_snapshot);
        let stop_clone = Arc::clone(&stop_flag);
        let wake_ev_clone = cmd_wake_event.clone();
        let cfg_clone = cfg.clone();

        let worker = thread::Builder::new()
            .name("flashclip-mta-supervisor".into())
            .spawn(move || {
                let _winrt = WinRtThreadGuard::init(RO_INIT_MULTITHREADED);
                let _com = ComThreadGuard::init(COINIT_MULTITHREADED);
                let _mf = match AppMfGuard::acquire() {
                    Ok(g) => g,
                    Err(e) => {
                        let msg = format!("Media Foundation startup failed: {e:#}");
                        {
                            let mut st = status_clone.lock();
                            st.phase = RuntimePhase::Faulted(msg.clone());
                            st.last_error = Some(msg);
                        }
                        let _ = ui_tx.try_send(UiEvent::StateUpdated);
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        return;
                    }
                };

                run_supervisor_loop(
                    cfg_clone,
                    initial_budget,
                    cmd_rx,
                    wake_ev_clone,
                    rb_clone,
                    status_clone,
                    stop_clone,
                    ui_tx,
                    wake,
                );
            })
            .expect("Failed spawning MTA capture supervisor thread");

        Self {
            cmd_tx,
            cmd_wake_event,
            ring_buffer,
            status_snapshot,
            stop_flag,
            worker: Some(worker),
        }
    }

    pub fn send_cmd(&self, cmd: SupervisorCmd) {
        let _ = self.cmd_tx.send(cmd);
        if let Some(ref ev) = self.cmd_wake_event {
            unsafe {
                let _ = SetEvent(ev.raw());
            }
        }
    }

    pub fn ring_buffer(&self) -> &Arc<Mutex<ReplayRingBuffer>> {
        &self.ring_buffer
    }

    pub fn status(&self) -> RuntimeStatusSnapshot {
        self.status_snapshot.lock().clone()
    }

    pub fn telemetry(&self) -> EngineTelemetry {
        let s = self.status_snapshot.lock();
        let startup_error = match &s.phase {
            RuntimePhase::Faulted(e) => Some(e.clone()),
            _ => None,
        };
        EngineTelemetry {
            encoder_name: s.encoder_name.clone(),
            is_hardware_encoder: s.is_hardware_encoder,
            capture_width: s.source_width,
            capture_height: s.source_height,
            output_width: s.output_width,
            output_height: s.output_height,
            source_label: s.source_label.clone(),
            startup_error,
        }
    }

    pub fn is_paused(&self) -> bool {
        matches!(self.status_snapshot.lock().phase, RuntimePhase::Paused(_))
    }

    pub fn set_paused(&self, paused: bool) {
        if paused {
            self.send_cmd(SupervisorCmd::Pause(PauseReason::Manual));
        } else {
            self.send_cmd(SupervisorCmd::Resume(PauseReason::Manual));
        }
    }

    pub fn set_buffer_seconds(&self, secs: u32) {
        let mut rb = self.ring_buffer.lock();
        rb.set_max_duration_secs(secs);
    }

    pub fn snapshot(&self) -> Option<ReplaySnapshot> {
        self.ring_buffer.lock().snapshot()
    }

    pub fn snapshot_tail(&self, tail_seconds: u32) -> Option<ReplaySnapshot> {
        self.ring_buffer.lock().snapshot_tail(None, tail_seconds)
    }

    pub fn stop_and_join(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(SupervisorCmd::Stop);
        if let Some(ref ev) = self.cmd_wake_event {
            unsafe {
                let _ = SetEvent(ev.raw());
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for CaptureEngine {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

struct LivePipeline {
    epoch: u64,
    display: DisplayCandidate,
    capturer: GpuScreenCapturer,
    video_encoder: HardwareH264Encoder,
    timeline: EpochTimeline,
    has_received_idr: bool,
    origin_sent_to_audio: bool,
    started_at: Instant,
    encoded_frames_window: u32,
    fps_window_start: Instant,
    measured_fps: f32,
    focus_grace_started: Option<(Instant, i64)>,
}

impl LivePipeline {
    /// Strict teardown order: flush & shut down encoder MFT BEFORE dropping WGC session/pool and D3D11 device!
    fn retire(mut self) {
        self.video_encoder.flush_and_shutdown();
        drop(self.video_encoder);
        drop(self.capturer);
    }
}

fn capture_contract_changed(old: &FlashClipConfig, new: &FlashClipConfig) -> bool {
    old.monitor_mode != new.monitor_mode
        || (new.monitor_mode == MonitorMode::Specific
            && !old
                .monitor_device_path
                .trim()
                .eq_ignore_ascii_case(new.monitor_device_path.trim()))
        || old.output_preset != new.output_preset
        || old.fps != new.fps
        || old.video_bitrate_bps != new.video_bitrate_bps
        || old.audio_bitrate_bps != new.audio_bitrate_bps
        || old.audio_mode != new.audio_mode
        || old.capture_cursor != new.capture_cursor
        || old.game_exes != new.game_exes
}

fn create_high_res_timer() -> Option<OwnedHandle> {
    unsafe {
        let h = CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
        .or_else(|_| CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS.0))
        .ok()?;
        OwnedHandle::new(h)
    }
}

/// Resets backoff counters and transitions `Faulted` / `Recovering` back to `Starting`
/// so explicit user recovery actions (`ApplyConfig`, `RefreshDisplays`, `Resume`, `PinCurrentGame`)
/// can immediately retry pipeline creation instead of remaining permanently wedged in `Faulted`.
pub fn reset_phase_for_retry(
    current_phase: &mut RuntimePhase,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    last_error: &mut Option<String>,
) {
    *recovery_attempt = 0;
    *retry_after = None;
    *last_error = None;
    if matches!(
        *current_phase,
        RuntimePhase::Faulted(_) | RuntimePhase::Recovering { .. }
    ) {
        *current_phase = RuntimePhase::Starting;
    }
}

/// Clears stale `ActiveGame` unfocused freeze state whenever transitioning out of `ActiveGame`
/// (e.g. `ActiveGame` -> `Primary` or `Specific`) or rebuilding the capture contract,
/// ensuring the new monitor pipeline starts immediately without being permanently blocked.
pub fn reconcile_monitor_mode_transition(
    old_mode: MonitorMode,
    new_mode: MonitorMode,
    restart_needed: bool,
    frozen_unfocused_game: &mut Option<String>,
    current_phase: &mut RuntimePhase,
    game_tracker: &mut ActiveGameTracker,
    ring_buffer: &Mutex<ReplayRingBuffer>,
) {
    if new_mode != MonitorMode::ActiveGame || old_mode != new_mode || restart_needed {
        if new_mode != MonitorMode::ActiveGame {
            game_tracker.clear_accepted();
        }
        let had_frozen = frozen_unfocused_game.take().is_some();
        if had_frozen || new_mode != MonitorMode::ActiveGame {
            ring_buffer.lock().unfreeze_requiring_idr();
            if matches!(
                *current_phase,
                RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable { .. })
            ) {
                *current_phase = RuntimePhase::Starting;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_supervisor_loop(
    mut cfg: FlashClipConfig,
    mut budget: ReplayBudgetPlan,
    cmd_rx: Receiver<SupervisorCmd>,
    cmd_wake_event: Option<Arc<OwnedHandle>>,
    ring_buffer: Arc<Mutex<ReplayRingBuffer>>,
    status_snapshot: Arc<Mutex<RuntimeStatusSnapshot>>,
    stop_flag: Arc<AtomicBool>,
    ui_tx: Sender<UiEvent>,
    wake: Option<UiWakeHandle>,
) {
    let mut epoch: u64 = 1;
    let mut manual_paused = false;
    let mut session_locked = false;
    let mut system_suspended = false;
    let mut frozen_unfocused_game: Option<String> = None;

    let mut displays = enumerate_displays();
    let _ = ui_tx.try_send(UiEvent::DisplaysUpdated(displays.clone()));

    let mut game_tracker = ActiveGameTracker::new();
    let (audio_ev_tx, audio_ev_rx) = bounded::<AudioWorkerEvent>(256);
    let mut audio_ctrl = AudioCaptureController::spawn(audio_ev_tx);
    let mut save_worker = SaveWorker::spawn(ui_tx.clone(), wake);

    let waitable_timer = create_high_res_timer();

    let mut pipeline_opt: Option<LivePipeline> = None;
    let mut current_phase = RuntimePhase::Starting;
    let mut effective_audio_route = if cfg.audio_mode == AudioMode::VideoOnly {
        EffectiveAudioRoute::VideoOnly
    } else {
        EffectiveAudioRoute::Initializing
    };
    let mut last_error: Option<String> = None;
    let mut recovery_attempt: u32 = 0;
    let mut retry_after: Option<Instant> = None;
    let mut topology_debounce_until: Option<Instant> = None;
    let mut last_game_poll = Instant::now() - Duration::from_secs(1);
    let mut last_mem_check = Instant::now();
    let mut last_ui_status_push = Instant::now() - Duration::from_secs(2);
    let mut latest_applied_revision: u64 = 0;

    while !stop_flag.load(Ordering::Acquire) {
        // 1. Drain supervisor commands (coalescing config revisions):
        let mut pending_config: Option<(u64, FlashClipConfig)> = None;
        let mut force_rebuild = false;

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                SupervisorCmd::Stop => {
                    stop_flag.store(true, Ordering::Release);
                    break;
                }
                SupervisorCmd::ApplyConfig { revision, config } => {
                    if revision >= latest_applied_revision {
                        latest_applied_revision = revision;
                        pending_config = Some((revision, *config));
                    }
                }
                SupervisorCmd::RefreshDisplays => {
                    reset_phase_for_retry(
                        &mut current_phase,
                        &mut recovery_attempt,
                        &mut retry_after,
                        &mut last_error,
                    );
                    topology_debounce_until = Some(Instant::now() + DISPLAY_DEBOUNCE_DURATION);
                }
                SupervisorCmd::Pause(reason) => {
                    match reason {
                        PauseReason::Manual => manual_paused = true,
                        PauseReason::SessionLocked => session_locked = true,
                        PauseReason::SystemSuspended => system_suspended = true,
                        _ => manual_paused = true,
                    }
                    // Privacy rule: lock, suspend, or manual pause closes capture resources;
                    // lock & suspend also purge private unsaved RAM history immediately!
                    if let Some(p) = pipeline_opt.take() {
                        p.retire();
                    }
                    audio_ctrl.send(AudioWorkerCmd::StopStream);
                    frozen_unfocused_game = None;
                    if session_locked || system_suspended {
                        save_worker.request_cancel_active();
                        ring_buffer.lock().clear_packets();
                    } else {
                        ring_buffer.lock().set_paused(true);
                    }
                    current_phase = RuntimePhase::Paused(if session_locked {
                        PauseReason::SessionLocked
                    } else if system_suspended {
                        PauseReason::SystemSuspended
                    } else {
                        PauseReason::Manual
                    });
                }
                SupervisorCmd::Resume(reason) => {
                    match reason {
                        PauseReason::Manual => manual_paused = false,
                        PauseReason::SessionLocked => session_locked = false,
                        PauseReason::SystemSuspended => system_suspended = false,
                        _ => manual_paused = false,
                    }
                    if !manual_paused && !session_locked && !system_suspended {
                        ring_buffer.lock().set_paused(false);
                        displays = enumerate_displays();
                        let _ = ui_tx.try_send(UiEvent::DisplaysUpdated(displays.clone()));
                        reset_phase_for_retry(
                            &mut current_phase,
                            &mut recovery_attempt,
                            &mut retry_after,
                            &mut last_error,
                        );
                        if matches!(current_phase, RuntimePhase::Paused(_)) {
                            current_phase = RuntimePhase::Starting;
                        }
                        force_rebuild = true;
                    }
                }
                SupervisorCmd::PinCurrentGame => {
                    if let Some(_name) = game_tracker.pin_last_seen_or_foreground()
                        && (cfg.monitor_mode == MonitorMode::ActiveGame
                            || cfg.audio_mode == AudioMode::GameOnly)
                    {
                        reset_phase_for_retry(
                            &mut current_phase,
                            &mut recovery_attempt,
                            &mut retry_after,
                            &mut last_error,
                        );
                        force_rebuild = true;
                    }
                }
                SupervisorCmd::CancelActiveSave => {
                    save_worker.request_cancel_active();
                }
                SupervisorCmd::Save {
                    kind,
                    pressed_qpc_hns,
                    clipboard_seq,
                    privacy_revision,
                } => {
                    if save_worker.is_busy() {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedBusy);
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        continue;
                    }

                    // Flush the 1-frame duration-resolver tail packet into the ring so the very latest frame is included:
                    if let Some(ref mut pipe) = pipeline_opt
                        && let Ok(ready) = pipe.video_encoder.poll_ready_packets()
                    {
                        let mut rb = ring_buffer.lock();
                        for pkt in ready {
                            rb.push_video_packet_epoch(pipe.epoch, pkt);
                        }
                        if let Some(tail_pkt) = pipe.video_encoder.flush_pending_tail() {
                            rb.push_video_packet_epoch(pipe.epoch, tail_pkt);
                        }
                    }

                    let pressed_rel_pts = pipeline_opt
                        .as_ref()
                        .and_then(|p| p.timeline.qpc_to_epoch_pts(pressed_qpc_hns));

                    let snap_opt = {
                        let rb = ring_buffer.lock();
                        match kind {
                            SaveKind::QuickDiscord => {
                                rb.snapshot_tail(pressed_rel_pts, cfg.effective_quick_seconds())
                            }
                            SaveKind::FullReplay => rb.snapshot(),
                        }
                    };

                    let Some(snapshot) = snap_opt else {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedEmpty(
                            "No IDR keyframe replay buffered yet".to_string(),
                        ));
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        continue;
                    };

                    // Suppress confirmation chime when default endpoint loopback would record it into the live ring!
                    let allow_chime =
                        cfg.play_sound && !effective_audio_route.would_capture_own_chime();

                    let job = SaveJob {
                        kind,
                        privacy_revision,
                        snapshot,
                        output_root: cfg.output_dir.clone(),
                        clipboard_seq,
                        play_chime_on_success: allow_chime,
                    };

                    if !save_worker.try_submit(job) {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedBusy);
                    }
                    if let Some(ref w) = wake {
                        w.wake();
                    }
                }
            }
        }

        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        // Apply coalesced config revision:
        if let Some((_rev, new_cfg)) = pending_config.take() {
            let old_mode = cfg.monitor_mode;
            let restart_needed = capture_contract_changed(&cfg, &new_cfg);
            let privacy_route_changed = cfg.audio_mode != new_cfg.audio_mode;
            let was_faulted = matches!(
                current_phase,
                RuntimePhase::Faulted(_) | RuntimePhase::Recovering { .. }
            );
            cfg = new_cfg;

            reconcile_monitor_mode_transition(
                old_mode,
                cfg.monitor_mode,
                restart_needed,
                &mut frozen_unfocused_game,
                &mut current_phase,
                &mut game_tracker,
                &ring_buffer,
            );

            // Replan RAM budget adding already-charged replay bytes back so in-place replan never self-shrinks!
            if let Ok(sys_mem) = probe_system_memory() {
                let already_charged = ring_buffer.lock().global_charged_bytes();
                if let Ok(new_plan) = plan_replay_budget(
                    cfg.ram_mode,
                    cfg.max_ram_mib,
                    cfg.buffer_seconds,
                    cfg.fps,
                    cfg.video_bitrate_bps,
                    cfg.enabled_audio_bitrate_bps(),
                    sys_mem,
                    already_charged,
                ) {
                    budget = new_plan;
                }
            }

            {
                let mut rb = ring_buffer.lock();
                rb.set_limits_with_hard_cap(
                    cfg.buffer_seconds,
                    budget.live_target_bytes,
                    budget.hard_cap_bytes,
                );
            }

            if privacy_route_changed {
                // Cancel pending automatic clipboard copies/exports from older privacy epochs:
                save_worker.request_cancel_active();
                frozen_unfocused_game = None;
                ring_buffer.lock().clear_packets();
            }

            if restart_needed || was_faulted {
                reset_phase_for_retry(
                    &mut current_phase,
                    &mut recovery_attempt,
                    &mut retry_after,
                    &mut last_error,
                );
                force_rebuild = true;
            }
        }

        // 2. Debounced display topology refresh (`WM_DISPLAYCHANGE`):
        if topology_debounce_until.is_some_and(|t| Instant::now() >= t) {
            topology_debounce_until = None;
            let fresh_displays = enumerate_displays();
            let _ = ui_tx.try_send(UiEvent::DisplaysUpdated(fresh_displays.clone()));
            if let Some(ref w) = wake {
                w.wake();
            }

            // Re-verify active pipeline's monitor identity & geometry; rebuild only if changed!
            let active_changed = pipeline_opt.as_ref().is_some_and(|pipe| {
                !fresh_displays.iter().any(|d| {
                    d.hmonitor_raw == pipe.display.hmonitor_raw
                        && d.width == pipe.display.width
                        && d.height == pipe.display.height
                        && d.is_primary == pipe.display.is_primary
                        && d.device_path == pipe.display.device_path
                })
            });
            let _ = displays.len();
            displays = fresh_displays;
            if active_changed
                || pipeline_opt.is_none()
                || matches!(current_phase, RuntimePhase::Faulted(_))
            {
                reset_phase_for_retry(
                    &mut current_phase,
                    &mut recovery_attempt,
                    &mut retry_after,
                    &mut last_error,
                );
                force_rebuild = true;
            }
        }

        // 3. Drain compressed AAC events from the audio worker (filtering strictly by active `epoch`):
        while let Ok(a_ev) = audio_ev_rx.try_recv() {
            match a_ev {
                AudioWorkerEvent::EpochFormat {
                    epoch: ev_ep,
                    config,
                    route,
                } => {
                    if ev_ep == epoch {
                        effective_audio_route = route;
                        ring_buffer.lock().set_audio_config(config);
                    }
                }
                AudioWorkerEvent::Packet {
                    epoch: ev_ep,
                    packet,
                } => {
                    if ev_ep == epoch {
                        ring_buffer.lock().push_audio_packet_epoch(ev_ep, packet);
                    }
                }
                AudioWorkerEvent::RouteInvalidated {
                    epoch: ev_ep,
                    reason,
                } => {
                    if ev_ep == epoch {
                        log::info!("Audio route invalidated ({reason}); resetting replay epoch");
                        force_rebuild = true;
                    }
                }
                AudioWorkerEvent::EncoderFailed {
                    epoch: ev_ep,
                    error,
                } => {
                    if ev_ep == epoch {
                        if let Some(p) = pipeline_opt.take() {
                            p.retire();
                        }
                        audio_ctrl.send(AudioWorkerCmd::StopStream);
                        last_error = Some(error.clone());
                        current_phase = RuntimePhase::Faulted(error);
                    }
                }
            }
        }

        // 4. Periodic 5-second memory pressure check:
        if last_mem_check.elapsed() >= MEMORY_PRESSURE_CHECK_INTERVAL {
            last_mem_check = Instant::now();
            if let Ok(sys_mem) = probe_system_memory() {
                let already_charged = ring_buffer.lock().global_charged_bytes();
                if let Ok(replan) = plan_replay_budget(
                    cfg.ram_mode,
                    cfg.max_ram_mib,
                    cfg.buffer_seconds,
                    cfg.fps,
                    cfg.video_bitrate_bps,
                    cfg.enabled_audio_bitrate_bps(),
                    sys_mem,
                    already_charged,
                ) {
                    budget = replan;
                    let mut rb = ring_buffer.lock();
                    rb.set_limits_with_hard_cap(
                        cfg.buffer_seconds,
                        budget.live_target_bytes,
                        budget.hard_cap_bytes,
                    );
                    // If memory pressure persists and a save job is pinning buffer past hard cap, request cooperative cancel:
                    if rb.global_charged_bytes() > budget.hard_cap_bytes && save_worker.is_busy() {
                        save_worker.request_cancel_active();
                    }
                }
            }
        }

        // 5. Periodic 4 Hz foreground game tracker poll (updates game attribution + ActiveGame candidate stability):
        if last_game_poll.elapsed() >= Duration::from_millis(250) {
            last_game_poll = Instant::now();

            if cfg.monitor_mode == MonitorMode::ActiveGame {
                if let Some(accepted) = game_tracker.poll_active_game(&cfg.game_exes, Instant::now())
                {
                    let need_switch = match &pipeline_opt {
                        Some(pipe) => pipe.display.hmonitor_raw != accepted.hmonitor_raw,
                        None => !manual_paused && !session_locked && !system_suspended,
                    };
                    if need_switch {
                        frozen_unfocused_game = None;
                        force_rebuild = true;
                    }
                }
            } else if let Some(fg_game) = game_tracker.refresh_last_seen_foreground() {
                ring_buffer.lock().set_current_game_name(&fg_game.game_name);
            } else if pipeline_opt.is_some()
                && !crate::config::is_transient_shell_or_self_foreground()
            {
                // Ignore FlashClip tray popup / taskbar clicks; only switch attribution to Desktop
                // when an actual non-game application window holds foreground focus:
                ring_buffer.lock().set_current_game_name("Desktop");
            }
        }

        // 6. Rebuild / start capture epoch when needed and not paused or in backoff:
        let is_any_hard_paused = manual_paused || session_locked || system_suspended;
        if force_rebuild && !is_any_hard_paused {
            if let Some(p) = pipeline_opt.take() {
                p.retire();
            }
            audio_ctrl.send(AudioWorkerCmd::StopStream);
        }

        if !is_any_hard_paused
            && pipeline_opt.is_none()
            && frozen_unfocused_game.is_none()
            && retry_after.is_none_or(|t| Instant::now() >= t)
            && !matches!(current_phase, RuntimePhase::Faulted(_))
        {
            retry_after = None;
            displays = enumerate_displays();

            let resolution = match cfg.monitor_mode {
                MonitorMode::Primary | MonitorMode::Specific => {
                    let spec = MonitorSpec::from_config(cfg.monitor_mode, &cfg.monitor_device_path);
                    resolve_display_from_candidates(&displays, &spec)
                }
                MonitorMode::ActiveGame => {
                    if let Some(accepted) = game_tracker.accepted_game()
                        && game_tracker.is_accepted_game_still_foreground()
                        && let Some(disp) = displays
                            .iter()
                            .find(|d| d.hmonitor_raw == accepted.hmonitor_raw)
                    {
                        DisplayResolution::Resolved(disp.clone())
                    } else {
                        DisplayResolution::WaitingForDisplay {
                            reason: "Waiting for eligible foreground game".to_string(),
                        }
                    }
                }
            };

            match resolution {
                DisplayResolution::WaitingForDisplay { reason } => {
                    current_phase = RuntimePhase::WaitingForDisplay(reason);
                }
                DisplayResolution::Resolved(target_disp) => {
                    epoch = epoch.wrapping_add(1);
                    let initial_game_name = if cfg.monitor_mode == MonitorMode::ActiveGame {
                        game_tracker
                            .accepted_game()
                            .map(|g| g.game_name.clone())
                            .unwrap_or_else(|| "Desktop".to_string())
                    } else if let Some(fg) = game_tracker.refresh_last_seen_foreground() {
                        fg.game_name
                    } else if crate::config::is_transient_shell_or_self_foreground() {
                        let prev = ring_buffer.lock().current_game_name().to_string();
                        if !prev.is_empty() && !prev.eq_ignore_ascii_case("Desktop") {
                            prev
                        } else {
                            game_tracker
                                .last_seen_eligible()
                                .map(|g| g.game_name.clone())
                                .unwrap_or_else(|| "Desktop".to_string())
                        }
                    } else {
                        "Desktop".to_string()
                    };
                    let game_audio_target = game_tracker
                        .accepted_game()
                        .or_else(|| game_tracker.last_seen_eligible())
                        .map(|g| (g.pid, g.game_name.clone()));

                    match build_epoch_pipeline(epoch, &target_disp, &cfg) {
                        Ok(pipe) => {
                            let vcfg = pipe.video_encoder.video_codec_config();
                            {
                                let mut rb = ring_buffer.lock();
                                rb.start_new_epoch(epoch, Some(vcfg), None, &initial_game_name);
                                rb.set_paused(false);
                            }
                            audio_ctrl.send(AudioWorkerCmd::StartEpoch {
                                epoch,
                                mode: cfg.audio_mode,
                                bitrate_bps: cfg.audio_bitrate_bps,
                                game_target: game_audio_target,
                            });
                            pipe.video_encoder.request_keyframe();
                            current_phase = RuntimePhase::Warming;
                            recovery_attempt = 0;
                            last_error = None;
                            pipeline_opt = Some(pipe);
                        }
                        Err(e) => {
                            let err_msg = format!("{e:#}");
                            last_error = Some(err_msg.clone());
                            let delay_ms = RECOVERY_BACKOFF_MS
                                .get(recovery_attempt as usize)
                                .copied()
                                .unwrap_or(10_000);
                            recovery_attempt = recovery_attempt.saturating_add(1);
                            if recovery_attempt >= 8 {
                                current_phase = RuntimePhase::Faulted(err_msg);
                            } else {
                                retry_after = Some(Instant::now() + Duration::from_millis(delay_ms));
                                current_phase = RuntimePhase::Recovering {
                                    error: err_msg,
                                    attempt: recovery_attempt,
                                };
                            }
                        }
                    }
                }
            }
        }

        // 7. Drive active 60 FPS GPU capture tick & Active Game focus rules:
        let mut next_wait_ms: u32 = 50;

        if let Some(mut pipe) = pipeline_opt.take() {
            let mut keep_pipe = true;
            let now_qpc = qpc_now_hns();

            // Active Game per-frame focus guard:
            if cfg.monitor_mode == MonitorMode::ActiveGame {
                if !game_tracker.is_accepted_game_still_foreground() {
                    if let Some((grace_start, _)) = pipe.focus_grace_started {
                        if grace_start.elapsed() >= ACTIVE_GAME_GRACE_DURATION {
                            // 2-second grace expired: close GPU & audio capture resources while PRESERVING frozen gameplay history in RAM!
                            let saved_game_label = ring_buffer.lock().current_game_name().to_string();
                            audio_ctrl.send(AudioWorkerCmd::StopStream);
                            keep_pipe = false;
                            game_tracker.clear_accepted();
                            frozen_unfocused_game = Some(saved_game_label.clone());
                            current_phase = RuntimePhase::Paused(
                                PauseReason::GameUnfocusedLastAvailable {
                                    game_name: saved_game_label,
                                },
                            );
                        } else {
                            next_wait_ms = 20;
                        }
                    } else {
                        // First unfocused tick: freeze replay at last accepted common A/V boundary and start 2s grace!
                        ring_buffer.lock().freeze_at_current_boundary();
                        pipe.timeline.begin_pause(now_qpc);
                        pipe.focus_grace_started = Some((Instant::now(), now_qpc));
                        audio_ctrl.send(AudioWorkerCmd::SetFocusGracePaused {
                            epoch: pipe.epoch,
                            paused: true,
                            added_paused_delta_hns: 0,
                        });
                        let gname = ring_buffer.lock().current_game_name().to_string();
                        current_phase =
                            RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable {
                                game_name: gname,
                            });
                        next_wait_ms = 20;
                    }
                } else if pipe.focus_grace_started.take().is_some() {
                    // Same game returned to foreground within the 2s grace window!
                    // Subtract identical paused interval from both timelines, unfreeze requiring a clean IDR, and resume!
                    let paused_delta = pipe.timeline.end_pause(now_qpc);
                    ring_buffer.lock().unfreeze_requiring_idr();
                    pipe.video_encoder.request_keyframe();
                    audio_ctrl.send(AudioWorkerCmd::SetFocusGracePaused {
                        epoch: pipe.epoch,
                        paused: false,
                        added_paused_delta_hns: paused_delta,
                    });
                    current_phase = if pipe.has_received_idr {
                        RuntimePhase::Ready
                    } else {
                        RuntimePhase::Warming
                    };
                }
            }

            if keep_pipe && pipe.focus_grace_started.is_none() {
                // First drain any ready async NVENC output packets & input credits:
                match pipe.video_encoder.poll_ready_packets() {
                    Ok(ready_pkts) => {
                        ingest_encoded_video_packets(
                            &mut pipe,
                            ready_pkts,
                            &ring_buffer,
                            &mut current_phase,
                            &mut keep_pipe,
                        );
                    }
                    Err(e) => {
                        schedule_pipeline_recovery(
                            format!("Encoder event error: {e:#}"),
                            &mut recovery_attempt,
                            &mut retry_after,
                            &mut current_phase,
                            &mut last_error,
                        );
                        audio_ctrl.send(AudioWorkerCmd::StopStream);
                        keep_pipe = false;
                    }
                }

                // Watchdog: if no IDR arrived within 2.5 seconds of epoch start, restart pipeline cleanly:
                if keep_pipe
                    && !pipe.has_received_idr
                    && pipe.started_at.elapsed() >= Duration::from_millis(2500)
                {
                    pipe.video_encoder.request_keyframe();
                    if pipe.started_at.elapsed() >= Duration::from_secs(4) {
                        schedule_pipeline_recovery(
                            "Timed out waiting for initial IDR keyframe".to_string(),
                            &mut recovery_attempt,
                            &mut retry_after,
                            &mut current_phase,
                            &mut last_error,
                        );
                        audio_ctrl.send(AudioWorkerCmd::StopStream);
                        keep_pipe = false;
                    }
                }

                if keep_pipe {
                    if !pipe.timeline.has_origin() {
                        // Pre-first-frame warm-up: anchor `origin_qpc_hns` strictly on the first actual WGC frame's
                        // `SystemRelativeTime` so slow display/HDR warm-up (> 500 ms) never triggers a Discontinuity loop!
                        if pipe.video_encoder.has_input_credit() {
                            match pipe.capturer.poll_frame(now_qpc) {
                                Ok(AcquireFrameOutcome::Frame {
                                    frame,
                                    qpc_hns,
                                    is_duplicate: _,
                                }) => {
                                    let (_slot0, pts0) =
                                        pipe.timeline.anchor_first_video_frame(qpc_hns);
                                    if !pipe.origin_sent_to_audio {
                                        audio_ctrl.send(AudioWorkerCmd::SetVideoOrigin {
                                            epoch: pipe.epoch,
                                            origin_qpc_hns: qpc_hns,
                                        });
                                        pipe.origin_sent_to_audio = true;
                                    }
                                    match pipe.video_encoder.encode_frame(frame, pts0) {
                                        Ok(out_pkts) => {
                                            ingest_encoded_video_packets(
                                                &mut pipe,
                                                out_pkts,
                                                &ring_buffer,
                                                &mut current_phase,
                                                &mut keep_pipe,
                                            );
                                        }
                                        Err(e) => {
                                            schedule_pipeline_recovery(
                                                format!("H.264 encode failed: {e:#}"),
                                                &mut recovery_attempt,
                                                &mut retry_after,
                                                &mut current_phase,
                                                &mut last_error,
                                            );
                                            audio_ctrl.send(AudioWorkerCmd::StopStream);
                                            keep_pipe = false;
                                        }
                                    }
                                    next_wait_ms = 0;
                                }
                                Ok(AcquireFrameOutcome::WarmingEmpty)
                                | Ok(AcquireFrameOutcome::DroppedNoFreeSlot) => {
                                    next_wait_ms = 4;
                                }
                                Ok(AcquireFrameOutcome::OutputDimensionsChanged { .. })
                                | Ok(AcquireFrameOutcome::ItemClosed) => {
                                    audio_ctrl.send(AudioWorkerCmd::StopStream);
                                    keep_pipe = false;
                                    topology_debounce_until =
                                        Some(Instant::now() + DISPLAY_DEBOUNCE_DURATION);
                                }
                                Ok(AcquireFrameOutcome::DeviceLost { hr, reason_hr }) => {
                                    schedule_pipeline_recovery(
                                        format!("GPU device lost ({hr:?}, reason={reason_hr:?})"),
                                        &mut recovery_attempt,
                                        &mut retry_after,
                                        &mut current_phase,
                                        &mut last_error,
                                    );
                                    audio_ctrl.send(AudioWorkerCmd::StopStream);
                                    keep_pipe = false;
                                }
                                Err(e) => {
                                    schedule_pipeline_recovery(
                                        format!("WGC frame poll error: {e:#}"),
                                        &mut recovery_attempt,
                                        &mut retry_after,
                                        &mut current_phase,
                                        &mut last_error,
                                    );
                                    audio_ctrl.send(AudioWorkerCmd::StopStream);
                                    keep_pipe = false;
                                }
                            }
                        } else {
                            next_wait_ms = 2;
                        }
                    } else {
                        match pipe.timeline.schedule_video_tick(now_qpc) {
                            VideoTickDecision::NotDueYet { wait_hns } => {
                                let wait_100ns = wait_hns.max(2_000); // >= 0.2 ms
                                wait_until_due_or_cmd(
                                    waitable_timer.as_ref(),
                                    cmd_wake_event.as_deref(),
                                    wait_100ns,
                                );
                                next_wait_ms = 0;
                            }
                            VideoTickDecision::Discontinuity { gap_hns } => {
                                log::warn!(
                                    "Video capture discontinuity ({:.1} ms); starting clean epoch",
                                    (gap_hns as f64) / 10_000.0
                                );
                                audio_ctrl.send(AudioWorkerCmd::StopStream);
                                keep_pipe = false;
                            }
                            VideoTickDecision::Emit { pts_hns, .. } => {
                                next_wait_ms = 0;
                                // Check MFT input credit BEFORE running GPU BGRA->NV12 conversion!
                                if pipe.video_encoder.has_input_credit() {
                                    match pipe.capturer.poll_frame(now_qpc) {
                                        Ok(AcquireFrameOutcome::Frame {
                                            frame,
                                            qpc_hns,
                                            is_duplicate: _,
                                        }) => {
                                            if !pipe.origin_sent_to_audio {
                                                let origin = pipe
                                                    .timeline
                                                    .origin_qpc_hns()
                                                    .unwrap_or(qpc_hns);
                                                audio_ctrl.send(AudioWorkerCmd::SetVideoOrigin {
                                                    epoch: pipe.epoch,
                                                    origin_qpc_hns: origin,
                                                });
                                                pipe.origin_sent_to_audio = true;
                                            }
                                            match pipe.video_encoder.encode_frame(frame, pts_hns) {
                                                Ok(out_pkts) => {
                                                    ingest_encoded_video_packets(
                                                        &mut pipe,
                                                        out_pkts,
                                                        &ring_buffer,
                                                        &mut current_phase,
                                                        &mut keep_pipe,
                                                    );
                                                }
                                                Err(e) => {
                                                    schedule_pipeline_recovery(
                                                        format!("H.264 encode failed: {e:#}"),
                                                        &mut recovery_attempt,
                                                        &mut retry_after,
                                                        &mut current_phase,
                                                        &mut last_error,
                                                    );
                                                    audio_ctrl.send(AudioWorkerCmd::StopStream);
                                                    keep_pipe = false;
                                                }
                                            }
                                        }
                                        Ok(AcquireFrameOutcome::WarmingEmpty)
                                        | Ok(AcquireFrameOutcome::DroppedNoFreeSlot) => {}
                                        Ok(AcquireFrameOutcome::OutputDimensionsChanged { .. })
                                        | Ok(AcquireFrameOutcome::ItemClosed) => {
                                            audio_ctrl.send(AudioWorkerCmd::StopStream);
                                            keep_pipe = false;
                                            topology_debounce_until =
                                                Some(Instant::now() + DISPLAY_DEBOUNCE_DURATION);
                                        }
                                        Ok(AcquireFrameOutcome::DeviceLost { hr, reason_hr }) => {
                                            schedule_pipeline_recovery(
                                                format!(
                                                    "GPU device lost ({hr:?}, reason={reason_hr:?})"
                                                ),
                                                &mut recovery_attempt,
                                                &mut retry_after,
                                                &mut current_phase,
                                                &mut last_error,
                                            );
                                            audio_ctrl.send(AudioWorkerCmd::StopStream);
                                            keep_pipe = false;
                                        }
                                        Err(e) => {
                                            schedule_pipeline_recovery(
                                                format!("WGC frame poll error: {e:#}"),
                                                &mut recovery_attempt,
                                                &mut retry_after,
                                                &mut current_phase,
                                                &mut last_error,
                                            );
                                            audio_ctrl.send(AudioWorkerCmd::StopStream);
                                            keep_pipe = false;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if keep_pipe {
                pipeline_opt = Some(pipe);
            } else {
                pipe.retire();
            }
        } else if cfg.monitor_mode == MonitorMode::ActiveGame
            && let Some(ref _frozen_game) = frozen_unfocused_game
            && !is_any_hard_paused
        {
            // While frozen after Active Game grace closed resources, check at 4 Hz if a new/returning game stabilized:
            if game_tracker.accepted_game().is_some()
                && game_tracker.is_accepted_game_still_foreground()
            {
                frozen_unfocused_game = None;
                next_wait_ms = 5;
            } else {
                next_wait_ms = 100;
            }
        }

        // 8. Publish compact status snapshot to UI at most ~2 Hz or on state transitions:
        let should_push_status = last_ui_status_push.elapsed() >= Duration::from_millis(500);
        if should_push_status {
            last_ui_status_push = Instant::now();
            let rb_stats = {
                let rb = ring_buffer.lock();
                (
                    rb.buffered_duration_secs(),
                    rb.global_charged_bytes(),
                    rb.gop_count(),
                    rb.current_game_name().to_string(),
                )
            };

            let mut snap = status_snapshot.lock();
            let phase_changed = snap.phase != current_phase;
            snap.epoch = epoch;
            snap.phase = current_phase.clone();
            snap.saving_active = save_worker.is_busy();
            snap.target_fps = cfg.fps;
            snap.buffered_secs = rb_stats.0;
            snap.charged_bytes = rb_stats.1;
            snap.gop_count = rb_stats.2;
            snap.active_game_name = rb_stats.3;
            snap.pinned_game_stem = game_tracker.pinned_exe_stem().map(str::to_string);
            snap.requested_secs = cfg.buffer_seconds;
            snap.estimated_secs = budget.estimated_seconds;
            snap.planned_mib = budget.planned_mib;
            snap.ceiling_mib = budget.ceiling_mib;
            snap.shortfall_notice = budget.shortfall_notice.clone();
            snap.audio_route = effective_audio_route.clone();
            snap.last_error = last_error.clone();

            if let Some(ref pipe) = pipeline_opt {
                let (sw, sh) = pipe.capturer.source_dimensions();
                let (ow, oh) = pipe.capturer.output_dimensions();
                snap.source_label = pipe.display.short_label();
                snap.source_width = sw;
                snap.source_height = sh;
                snap.output_width = ow;
                snap.output_height = oh;
                snap.encoded_fps = pipe.measured_fps;
                snap.encoder_name = pipe.video_encoder.encoder_name().to_string();
                snap.is_hardware_encoder = pipe.video_encoder.is_hardware();
                snap.hdr_warning = pipe.display.hdr_active;
                snap.dropped_video_ticks = pipe.timeline.dropped_slots();
            }
            drop(snap);

            if phase_changed {
                let _ = ui_tx.try_send(UiEvent::StateUpdated);
                if let Some(ref w) = wake {
                    w.wake();
                }
            }
        }

        if next_wait_ms > 0 {
            wait_until_due_or_cmd(
                waitable_timer.as_ref(),
                cmd_wake_event.as_deref(),
                (next_wait_ms as i64) * 10_000,
            );
        }
    }

    // Orderly deadlock-free shutdown:
    // 1. Signal & join audio worker FIRST and drop `audio_ev_rx` so `event_tx` can never block even if full.
    audio_ctrl.shutdown_and_join();
    drop(audio_ctrl);
    drop(audio_ev_rx);
    // 2. Retire GPU capture + NVENC MFT pipeline.
    if let Some(pipe) = pipeline_opt.take() {
        pipe.retire();
    }
    // 3. Finish/join save worker before `AppMfGuard` calls `MFShutdown`.
    save_worker.shutdown_and_join(false);
}

fn build_epoch_pipeline(
    epoch: u64,
    display: &DisplayCandidate,
    cfg: &FlashClipConfig,
) -> Result<LivePipeline> {
    let d3d = create_d3d11_device_for_display(display.hmonitor(), display.adapter_luid)?;
    let capturer = GpuScreenCapturer::new(
        epoch,
        d3d.device.clone(),
        d3d.context,
        display,
        cfg.output_preset,
        cfg.fps,
        cfg.capture_cursor,
    )?;
    let (out_w, out_h) = capturer.output_dimensions();
    let video_encoder = HardwareH264Encoder::new_for_adapter(
        Some(&d3d.device),
        d3d.adapter_luid,
        false,
        out_w,
        out_h,
        cfg.fps,
        cfg.video_bitrate_bps,
    )?;

    let now = Instant::now();
    Ok(LivePipeline {
        epoch,
        display: display.clone(),
        capturer,
        video_encoder,
        timeline: EpochTimeline::new(epoch, cfg.fps),
        has_received_idr: false,
        origin_sent_to_audio: false,
        started_at: now,
        encoded_frames_window: 0,
        fps_window_start: now,
        measured_fps: 0.0,
        focus_grace_started: None,
    })
}

fn ingest_encoded_video_packets(
    pipe: &mut LivePipeline,
    packets: Vec<crate::ring_buffer::EncodedPacket>,
    ring_buffer: &Arc<Mutex<ReplayRingBuffer>>,
    current_phase: &mut RuntimePhase,
    keep_pipe: &mut bool,
) {
    if packets.is_empty() {
        return;
    }

    if let Some(new_hdr) = pipe.video_encoder.take_sequence_header_changed() {
        let header_compatible = ring_buffer.lock().try_bind_sequence_header(new_hdr);
        if !header_compatible {
            // Mid-stream SPS/PPS change underneath existing GOPs: retire pipeline to start a fresh epoch!
            *keep_pipe = false;
            return;
        }
    } else if !pipe.video_encoder.sequence_header().is_empty() {
        let _ = ring_buffer
            .lock()
            .try_bind_sequence_header(pipe.video_encoder.sequence_header().to_vec());
    }

    let mut rb = ring_buffer.lock();
    for pkt in packets {
        let is_idr = pkt.is_keyframe;
        if rb.push_video_packet_epoch(pipe.epoch, pkt) {
            pipe.encoded_frames_window += 1;
            if is_idr && !pipe.has_received_idr && !pipe.video_encoder.sequence_header().is_empty()
            {
                pipe.has_received_idr = true;
                *current_phase = RuntimePhase::Ready;
            }
        }
    }
    drop(rb);

    let win_elapsed = pipe.fps_window_start.elapsed().as_secs_f32();
    if win_elapsed >= 1.0 {
        pipe.measured_fps = (pipe.encoded_frames_window as f32) / win_elapsed;
        pipe.encoded_frames_window = 0;
        pipe.fps_window_start = Instant::now();
    }
}

fn schedule_pipeline_recovery(
    err_msg: String,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
) {
    log::error!("Pipeline recovery triggered: {err_msg}");
    *last_error = Some(err_msg.clone());
    let delay_ms = RECOVERY_BACKOFF_MS
        .get(*recovery_attempt as usize)
        .copied()
        .unwrap_or(10_000);
    *recovery_attempt = recovery_attempt.saturating_add(1);
    if *recovery_attempt >= 8 {
        *current_phase = RuntimePhase::Faulted(err_msg);
    } else {
        *retry_after = Some(Instant::now() + Duration::from_millis(delay_ms));
        *current_phase = RuntimePhase::Recovering {
            error: err_msg,
            attempt: *recovery_attempt,
        };
    }
}

/// Sleeps on a high-resolution Windows waitable timer + command event with zero busy-spin CPU usage.
fn wait_until_due_or_cmd(
    timer_opt: Option<&OwnedHandle>,
    cmd_event_opt: Option<&OwnedHandle>,
    wait_hns: i64,
) {
    let clamped_hns = wait_hns.clamp(1_000, 2 * HNS_PER_SEC);
    unsafe {
        if let Some(timer) = timer_opt {
            let due_time = -clamped_hns; // Negative = relative 100-ns interval
            if SetWaitableTimer(timer.raw(), &due_time, 0, None, None, false).is_ok() {
                if let Some(cmd_ev) = cmd_event_opt {
                    let handles = [timer.raw(), cmd_ev.raw()];
                    let _ = WaitForMultipleObjects(&handles, false, 250);
                } else {
                    let handles = [timer.raw()];
                    let _ = WaitForMultipleObjects(&handles, false, 250);
                }
                return;
            }
        }
    }
    thread::sleep(Duration::from_nanos((clamped_hns as u64) * 100));
}

/// Compatibility helper executing a synchronous save + optional Discord compression & unconditional clipboard copy.
pub fn save_and_process_snapshot(
    snapshot: &ReplaySnapshot,
    output_root: &Path,
    game_name_override: Option<&str>,
    discord_auto_compress: bool,
    play_sound: bool,
) -> Result<SavedClipReport> {
    let _mf = AppMfGuard::acquire()?;

    let mut snap = snapshot.clone();
    if let Some(g) = game_name_override {
        snap.game_name = crate::config::sanitize_game_name(g);
    }

    let master_outcome = execute_save_job(
        SaveJob {
            kind: SaveKind::FullReplay,
            privacy_revision: 1,
            snapshot: snap.clone(),
            output_root: output_root.to_path_buf(),
            clipboard_seq: 0,
            play_chime_on_success: false,
        },
        None,
    )?;

    let master_path = master_outcome.master_path.expect("FullReplay master_path");
    let master_bytes = master_outcome.master_bytes.unwrap_or(0);

    let (discord_path, discord_bytes, discord_plan, clipboard_path) = if discord_auto_compress {
        let quick_outcome = execute_save_job(
            SaveJob {
                kind: SaveKind::QuickDiscord,
                privacy_revision: 1,
                snapshot: snap,
                output_root: output_root.to_path_buf(),
                clipboard_seq: 0,
                play_chime_on_success: false,
            },
            None,
        )?;
        let s_path = quick_outcome.share_path.expect("QuickDiscord share_path");
        let s_bytes = quick_outcome.share_bytes.unwrap_or(0);
        copy_file_to_clipboard_hdrop(&s_path)?;
        (Some(s_path.clone()), Some(s_bytes), quick_outcome.share_plan, s_path)
    } else {
        (None, None, None, master_path.clone())
    };

    if play_sound {
        play_confirmation_chime();
    }

    Ok(SavedClipReport {
        game_name: master_outcome.game_name,
        master_path,
        master_bytes,
        discord_path,
        discord_bytes,
        discord_plan,
        clipboard_path,
        duration_secs: master_outcome.duration_secs,
    })
}
