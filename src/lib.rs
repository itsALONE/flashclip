pub mod audio;
pub mod budget;
pub mod capture;
pub mod clipboard;
pub mod color;
pub mod config;
pub mod control_window;
pub mod diagnostics;
pub mod display;
pub mod encoder;
pub mod mixer;
pub mod muxer;
pub mod preview;
pub mod recorder;
pub mod ring_buffer;
pub mod runtime;
pub mod save;
pub mod settings;
pub mod startup;
pub mod timeline;
pub mod transcoder;
pub mod tray;
pub mod trim;
pub mod ui_theme;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, bounded};
use parking_lot::Mutex;
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, SetEvent,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects,
};
use windows::Win32::System::WinRT::RO_INIT_MULTITHREADED;

use crate::audio::{
    AudioCaptureController, AudioControlEvent, AudioPacketMsg, AudioWorkerCmd, GameAudioTarget,
    MicSessionSpec, is_process_still_alive_with_creation_time,
};
use crate::budget::{
    BudgetTracker, ReplayBudgetPlan, SystemMemorySnapshot, plan_replay_budget, probe_system_memory,
};
use crate::capture::{AcquireFrameOutcome, GpuScreenCapturer, create_d3d11_device_for_display};
use crate::clipboard::{copy_file_to_clipboard_hdrop, play_confirmation_chime};
use crate::config::{AudioMode, FlashClipConfig, MonitorMode};
use crate::control_window::UiWakeHandle;
use crate::display::{
    ActiveGameTracker, DisplayCandidate, DisplayResolution, EligibleGameWindow, GameIdentity,
    MonitorSpec, compute_output_dimensions, display_topology_matches, enumerate_displays,
    is_exe_eligible_for_policy, resolve_display_from_candidates,
};
use crate::encoder::HardwareH264Encoder;
use crate::recorder::{ManualRecorderWorker, RecorderWorkerCmd};
use crate::ring_buffer::{HNS_PER_SEC, ReplayRingBuffer, ReplaySnapshot};
use crate::runtime::{
    AppMfGuard, CancelledJobTracker, ComThreadGuard, EffectiveAudioRoute, EffectiveMicStatus,
    EpochHealthGate, OwnedHandle, PauseReason, PrivacyClipboardGate, RuntimePhase,
    RuntimeStatusSnapshot, SaveKind, SaveOutcome, SupervisorCmd, UiEvent, WinRtThreadGuard,
};
use crate::save::{SaveJob, SaveWorker, TrimExportJob, execute_save_job};
use crate::startup::{IdleTransition, evaluate_idle_auto_pause_for_phase, query_system_idle_ms};
use crate::timeline::{EpochTimeline, VideoTickDecision, qpc_now_hns};
use crate::transcoder::DiscordTranscodePlan;

const ACTIVE_GAME_GRACE_DURATION: Duration = Duration::from_secs(2);
const DISPLAY_DEBOUNCE_DURATION: Duration = Duration::from_millis(250);
const MEMORY_PRESSURE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const RECOVERY_BACKOFF_MS: &[u64] = &[250, 1_000, 2_000, 4_000, 10_000];
pub const MAX_RECOVERY_ATTEMPTS: u32 = 8;
pub const EPOCH_EXHAUSTED_FAULT_MSG: &str = "Capture epoch counter exhausted; restart FlashClip";

/// A manual refresh also requests recovery, so it must not outlive an exhaustion fault.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum DeferredDisplayRefresh {
    #[default]
    None,
    Automatic(Instant),
    Manual(Instant),
}

impl DeferredDisplayRefresh {
    fn debounce_topology_change(&mut self) {
        let deadline = Instant::now() + DISPLAY_DEBOUNCE_DURATION;
        *self = match self {
            Self::Manual(_) => Self::Manual(deadline),
            _ => Self::Automatic(deadline),
        };
    }

    fn cancel_manual(&mut self) {
        if matches!(self, Self::Manual(_)) {
            *self = Self::None;
        }
    }

    /// Returns whether the due refresh was manual. Audio privacy rotation can also
    /// fault the epoch between scheduling a manual refresh and its deadline.
    pub fn take_due(&mut self, now: Instant, phase: &RuntimePhase) -> Option<bool> {
        if matches!(phase, RuntimePhase::Faulted(msg) if msg == EPOCH_EXHAUSTED_FAULT_MSG) {
            self.cancel_manual();
        }
        let manual = match self {
            Self::Manual(deadline) if now >= *deadline => true,
            Self::Automatic(deadline) if now >= *deadline => false,
            _ => return None,
        };
        *self = Self::None;
        Some(manual)
    }
}

/// Abstraction over an active video capture/encoder pipeline (`LivePipeline` in production,
/// or an instrumented mock pipeline in regression tests) so `fault_on_epoch_exhaustion` and
/// supervisor command handlers unconditionally retire and clear `*pipeline = None`.
pub trait ActiveCapturePipeline {
    fn pipeline_epoch(&self) -> u64;
    fn retire_pipeline(self);
}

impl ActiveCapturePipeline for () {
    #[inline]
    fn pipeline_epoch(&self) -> u64 {
        0
    }

    #[inline]
    fn retire_pipeline(self) {}
}

/// Advances `*epoch` by `1` using strictly checked arithmetic (`checked_add(1)`),
/// returning `Err(EPOCH_EXHAUSTED_FAULT_MSG)` when `*epoch == u64::MAX` with ZERO `panic!`/`unwrap`/`expect`.
#[inline]
pub fn advance_epoch(epoch: &mut u64) -> std::result::Result<u64, &'static str> {
    let next = epoch.checked_add(1).ok_or(EPOCH_EXHAUSTED_FAULT_MSG)?;
    *epoch = next;
    Ok(next)
}

/// Unconditionally tears down ALL active capture state and transitions into sticky
/// `RuntimePhase::Faulted(EPOCH_EXHAUSTED_FAULT_MSG.to_string())` when `advance_epoch` hits `u64::MAX`:
/// 1. Retires and clears `*pipeline = None` so active video capture/encoding stops immediately.
/// 2. Stops any active audio capture stream via `audio_ctrl.stop_stream_and_wait(...)`, recording
///    departing epoch(s) + `fence_seq` in `retiring_tracker` and honoring any pending privacy boundary.
/// 3. Resets `*force_rebuild = false` and `*retry_after = None`, pauses `ring_buffer`, enters sticky
///    `RuntimePhase::Faulted`, and emits `UiEvent::StateUpdated`.
#[allow(clippy::too_many_arguments)]
pub fn fault_on_epoch_exhaustion<P: ActiveCapturePipeline>(
    err_msg: &'static str,
    reset_audio_privacy: bool,
    pipeline: &mut Option<P>,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    frozen_unfocused_game: &mut Option<String>,
    force_rebuild: &mut bool,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) {
    deferred_refresh.cancel_manual();
    // 1. Immediately retire & clear active video pipeline (`*pipeline = None`):
    let pipe_ep = pipeline.as_ref().map(P::pipeline_epoch).unwrap_or(0);
    if let Some(p) = pipeline.take() {
        p.retire_pipeline();
    }
    *epoch_health_opt = None;
    *frozen_unfocused_game = None;

    // 2. Stop active audio stream via `stop_stream_and_wait`, recording departing epoch + fence_seq:
    let live_worker_ep = audio_ctrl.command_mailbox().active_epoch();
    if pipe_ep != 0 {
        retiring_tracker.record_retiring_epoch(pipe_ep);
    }
    if live_worker_ep != 0 {
        retiring_tracker.record_retiring_epoch(live_worker_ep);
    }
    if epoch != 0
        && (pipe_ep != 0 || live_worker_ep != 0 || retiring_tracker.has_unbound_retiring_epochs())
    {
        retiring_tracker.record_retiring_epoch(epoch);
    }
    let stop_res = audio_ctrl.stop_stream_and_wait(reset_audio_privacy, stop_wait_timeout);
    retiring_tracker.bind_pending_stop_fence(stop_res.fence_seq());

    let confirmed_fences =
        retiring_tracker.collect_confirmed_fences(|fseq| audio_ctrl.is_stop_fence_completed(fseq));
    let drained = audio_ctrl.drain_control_events();
    let mut max_new_privacy_seq: Option<u64> = None;
    for ev in &drained {
        match ev {
            AudioControlEvent::PrivacyRouteChanged {
                privacy_event_seq, ..
            } => {
                if retiring_tracker.should_handle_privacy_event(*privacy_event_seq)
                    && max_new_privacy_seq.is_none_or(|cur| *privacy_event_seq > cur)
                {
                    max_new_privacy_seq = Some(*privacy_event_seq);
                }
            }
            AudioControlEvent::EncoderFailed {
                epoch: failed_ep, ..
            } if retiring_tracker.can_count_failure_for_epoch(*failed_ep, epoch) => {
                retiring_tracker.mark_failure_counted(*failed_ep, epoch);
            }
            _ => {}
        }
    }
    if let Some(max_seq) = max_new_privacy_seq {
        retiring_tracker.mark_privacy_event_handled(max_seq);
        *active_privacy_revision = privacy_gate.advance_past(*active_privacy_revision);
        {
            let mut rb = ring_buffer.lock();
            rb.start_new_epoch_with_privacy(epoch, *active_privacy_revision, None, None, "Desktop");
            rb.set_paused(true);
        }
        let _ = ui_tx.try_send(UiEvent::PrivacyBoundaryReset);
        if let Some(w) = wake {
            w.wake();
        }
    }
    retiring_tracker.prune_fences_for_epoch(&confirmed_fences, epoch);
    if !confirmed_fences.is_empty() {
        audio_ctrl.prune_stale_failures_below(retiring_tracker.min_relevant_epoch(epoch));
    }

    while audio_pkt_rx.try_recv().is_ok() {}
    ring_buffer.lock().set_paused(true);

    // 3. Clear `force_rebuild = false`, `retry_after = None`, enter sticky `RuntimePhase::Faulted`, and emit UI update:
    let msg = err_msg.to_string();
    log::error!("{msg}");
    *force_rebuild = false;
    *retry_after = None;
    *last_error = Some(msg.clone());
    let target_phase = RuntimePhase::Faulted(msg);
    let phase_changed = *current_phase != target_phase;
    *current_phase = target_phase;
    if phase_changed {
        let _ = ui_tx.try_send(UiEvent::StateUpdated);
        if let Some(w) = wake {
            w.wake();
        }
    }
}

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
    privacy_gate: PrivacyClipboardGate,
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
        let privacy_gate = PrivacyClipboardGate::new();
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

        let init_mic_status = if cfg.audio_mode.has_audio() && cfg.mic_enabled {
            EffectiveMicStatus::Initializing
        } else {
            EffectiveMicStatus::Off
        };
        let init_status = RuntimeStatusSnapshot {
            requested_secs: cfg.buffer_seconds,
            estimated_secs: initial_budget.estimated_seconds,
            planned_mib: initial_budget.planned_mib,
            ceiling_mib: initial_budget.ceiling_mib,
            shortfall_notice: initial_budget.shortfall_notice.clone(),
            target_fps: cfg.fps,
            mic_status: init_mic_status,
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
        let priv_clone = privacy_gate.clone();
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
                    priv_clone,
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
            privacy_gate,
            stop_flag,
            worker: Some(worker),
        }
    }

    pub fn privacy_gate(&self) -> &PrivacyClipboardGate {
        &self.privacy_gate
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
    bound_game: Option<GameIdentity>,
    capturer: GpuScreenCapturer,
    video_encoder: HardwareH264Encoder,
    effective_fps: u32,
    fps_clamp_notice: Option<String>,
    timeline: EpochTimeline,
    has_received_idr: bool,
    origin_sent_to_audio: bool,
    started_at: Instant,
    last_reactive_idr_request: Option<Instant>,
    frames: diagnostics::FrameStats,
    last_fresh_qpc: Option<i64>,
    last_idr_pts: Option<i64>,
    encoded_frames_window: u32,
    fps_window_start: Instant,
    measured_fps: f32,
    focus_grace_started: Option<(Instant, i64)>,
}

impl LivePipeline {
    fn record_frame(&mut self, duplicate: bool, qpc: i64) {
        if duplicate {
            self.frames.duplicates += 1;
        } else {
            self.frames.fresh += 1;
            self.last_fresh_qpc = Some(qpc);
        }
    }
    fn request_immediate_idr(&mut self) {
        self.video_encoder.request_keyframe();
        self.last_reactive_idr_request = Some(Instant::now());
    }

    fn request_idr_throttled(&mut self) {
        let due = self
            .last_reactive_idr_request
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(120));
        if due {
            self.request_immediate_idr();
        }
    }

    /// Strict teardown order: flush & shut down encoder MFT BEFORE dropping WGC session/pool and D3D11 device!
    fn retire(mut self) {
        self.video_encoder.flush_and_shutdown();
        drop(self.video_encoder);
        drop(self.capturer);
    }
}

impl ActiveCapturePipeline for LivePipeline {
    #[inline]
    fn pipeline_epoch(&self) -> u64 {
        self.epoch
    }

    #[inline]
    fn retire_pipeline(self) {
        self.retire();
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
        || !old.audio_privacy_route_matches(new)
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
/// (e.g. `ActiveGame` -> `Primary` or `Specific`) or rebuilding a frozen capture contract.
/// Returns `true` ONLY when the ring buffer was genuinely frozen and was unfrozen (requiring an immediate IDR);
/// benign config reloads in `Primary`/`Specific` return `false` without setting `awaiting_clean_idr`.
pub fn reconcile_monitor_mode_transition(
    old_mode: MonitorMode,
    new_mode: MonitorMode,
    restart_needed: bool,
    frozen_unfocused_game: &mut Option<String>,
    current_phase: &mut RuntimePhase,
    game_tracker: &mut ActiveGameTracker,
    ring_buffer: &Mutex<ReplayRingBuffer>,
) -> bool {
    if old_mode == MonitorMode::ActiveGame && new_mode != MonitorMode::ActiveGame {
        game_tracker.clear_accepted();
    }

    if new_mode != MonitorMode::ActiveGame || old_mode != new_mode || restart_needed {
        let had_frozen_flag = frozen_unfocused_game.take().is_some();
        let ring_was_frozen = ring_buffer.lock().is_frozen();
        if had_frozen_flag || ring_was_frozen {
            ring_buffer.lock().unfreeze_requiring_idr();
            if matches!(
                *current_phase,
                RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable { .. })
            ) {
                *current_phase = RuntimePhase::Starting;
            }
            return true;
        }
        if new_mode != MonitorMode::ActiveGame
            && matches!(
                *current_phase,
                RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable { .. })
            )
        {
            *current_phase = RuntimePhase::Starting;
        }
    }
    false
}

/// Sampled foreground focus state at the 4 Hz game-tracker poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForegroundFocusSample {
    EligibleGame(EligibleGameWindow),
    TransientShellOrSelf,
    NonGameDesktopApp,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GamePollDecision {
    pub request_keyframe: bool,
    pub rebuild_epoch: bool,
    pub unfreeze_same_monitor_active_game: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEpochAudioTarget {
    pub game_target: Option<GameAudioTarget>,
    pub pinned_exe_stem: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayRefreshOutcome {
    pub topology_changed: bool,
    pub force_rebuild: bool,
}

/// Evaluates a debounced display refresh (`manual == false` for automatic `WM_DISPLAYCHANGE` / WGC events;
/// `manual == true` for explicit user `RefreshDisplays`):
/// - Automatic + identical topology fingerprint: complete no-op (`force_rebuild = false`, `recovery_attempt` & `Faulted` untouched).
/// - Automatic + changed topology: updates `prev_displays` and rebuilds for the new layout when not `Faulted`,
///   WITHOUT resetting `recovery_attempt` and WITHOUT clearing `RuntimePhase::Faulted`.
/// - Manual (`RefreshDisplays`): updates `prev_displays`, calls `reset_phase_for_retry` (resetting `recovery_attempt = 0`
///   and exiting `Faulted`), and forces a clean rebuild (`force_rebuild = true`).
#[allow(clippy::too_many_arguments)]
pub fn reconcile_display_refresh(
    manual: bool,
    prev_displays: &mut Vec<DisplayCandidate>,
    fresh_displays: Vec<DisplayCandidate>,
    active_pipeline_display: Option<&DisplayCandidate>,
    current_phase: &mut RuntimePhase,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    last_error: &mut Option<String>,
) -> DisplayRefreshOutcome {
    let active_changed = active_pipeline_display.is_some_and(|active| {
        !fresh_displays
            .iter()
            .any(|d| d.same_topology_fingerprint(active))
    });
    let topology_changed =
        active_changed || !display_topology_matches(prev_displays, &fresh_displays);
    *prev_displays = fresh_displays;

    if manual {
        reset_phase_for_retry(current_phase, recovery_attempt, retry_after, last_error);
        return DisplayRefreshOutcome {
            topology_changed,
            force_rebuild: true,
        };
    }

    if !topology_changed {
        return DisplayRefreshOutcome {
            topology_changed: false,
            force_rebuild: false,
        };
    }

    // Automatic topology change: rebuild cleanly for the new display layout ONLY if not `Faulted`,
    // preserving `recovery_attempt`, `retry_after`, and `RuntimePhase::Faulted` untouched!
    let is_faulted = matches!(*current_phase, RuntimePhase::Faulted(_));
    DisplayRefreshOutcome {
        topology_changed: true,
        force_rebuild: !is_faulted,
    }
}

/// Clears the active game pin (`ClearPinnedGame`) along with `accepted_game`, `active_game_identity`,
/// and any stale pin-derived freeze or game attribution state so subsequent polls re-evaluate strictly against `game_exes`.
#[allow(clippy::too_many_arguments)]
pub fn apply_clear_pinned_game(
    monitor_mode: MonitorMode,
    audio_mode: AudioMode,
    game_tracker: &mut ActiveGameTracker,
    active_game_identity: &mut Option<GameIdentity>,
    frozen_unfocused_game: &mut Option<String>,
    current_phase: &mut RuntimePhase,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
) -> bool {
    let was_faulted = matches!(
        *current_phase,
        RuntimePhase::Faulted(_) | RuntimePhase::Recovering { .. }
    );
    if !game_tracker.clear_pin() {
        return false;
    }

    *active_game_identity = None;
    let had_frozen_flag = frozen_unfocused_game.take().is_some();
    {
        let mut rb = ring_buffer.lock();
        if had_frozen_flag || rb.is_frozen() {
            rb.unfreeze_requiring_idr();
        }
        rb.set_current_game_name("Desktop");
    }
    if matches!(
        *current_phase,
        RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable { .. })
    ) {
        *current_phase = RuntimePhase::Starting;
    }

    reset_phase_for_retry(current_phase, recovery_attempt, retry_after, last_error);
    monitor_mode == MonitorMode::ActiveGame || audio_mode == AudioMode::GameOnly || was_faulted
}

/// Fail-closed `AudioMode::GameOnly` target resolver for epoch start/rebuild:
/// - Rejects any unverified candidate (`pid == 0` or `create_time_100ns == 0`) or exited process (`!is_alive`).
/// - When `pinned_exe_stem` is `Some(pin)`, strictly restricts audio targeting to a live verified process
///   whose `exe_stem` matches `pin` (case-insensitively). If the pinned game has exited — even while another
///   eligible game or application is in the foreground — returns `game_target: None, pinned_exe_stem: Some(pin)`
///   so `GameOnly` stays muted until the user unpins, pins a new game, relaunches the pinned game, or switches audio mode.
pub fn resolve_epoch_game_audio_target<F>(
    pinned_exe_stem: Option<&str>,
    active_game_identity: &mut Option<GameIdentity>,
    bound_identity: Option<&GameIdentity>,
    last_seen_eligible: Option<&EligibleGameWindow>,
    is_alive: F,
) -> ResolvedEpochAudioTarget
where
    F: FnMut(u32, u64) -> bool,
{
    resolve_epoch_game_audio_target_for_policy(
        pinned_exe_stem,
        &[],
        active_game_identity,
        bound_identity,
        last_seen_eligible,
        is_alive,
    )
}

/// Policy-aware `AudioMode::GameOnly` target resolver enforcing both `pinned_exe_stem` AND `configured_game_exes`.
/// Never resurrects a departed game's identity from stale cached `last_seen_eligible` state when focus has left the game
/// (`active_game_identity == None && bound_identity == None`), preventing 250ms rebuild / ring-buffer wipe thrashing!
pub fn resolve_epoch_game_audio_target_for_policy<F>(
    pinned_exe_stem: Option<&str>,
    configured_game_exes: &[String],
    active_game_identity: &mut Option<GameIdentity>,
    bound_identity: Option<&GameIdentity>,
    _last_seen_eligible: Option<&EligibleGameWindow>,
    mut is_alive: F,
) -> ResolvedEpochAudioTarget
where
    F: FnMut(u32, u64) -> bool,
{
    let pin_opt = pinned_exe_stem
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let mut verify_alive_and_policy = |cand: &GameIdentity| -> bool {
        if !cand.is_verified() {
            return false;
        }
        if !is_exe_eligible_for_policy(&cand.exe_stem, pin_opt.as_deref(), configured_game_exes) {
            return false;
        }
        is_alive(cand.pid, cand.create_time_100ns)
    };

    if active_game_identity
        .as_ref()
        .is_some_and(|id| !verify_alive_and_policy(id))
    {
        *active_game_identity = None;
    }

    if let Some(bid) = bound_identity {
        if verify_alive_and_policy(bid) {
            *active_game_identity = Some(bid.clone());
        } else {
            *active_game_identity = None;
        }
    }

    let chosen_target = active_game_identity
        .as_ref()
        .and_then(|aid| aid.try_to_audio_target());

    ResolvedEpochAudioTarget {
        game_target: chosen_target,
        pinned_exe_stem: pin_opt,
    }
}

/// Pure, unit-testable foreground game transition reconciler handling:
/// - Same-monitor Game A -> Game B transitions (updating `(pid, create_time_100ns, name)` identity,
///   requesting a fresh IDR keyframe, and starting a new epoch when `AudioMode::GameOnly` is active so Game A's audio never bleeds into Game B).
/// - Ignoring transient tray/taskbar/FlashClip clicks so gameplay attribution and audio target are preserved.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_foreground_game_poll(
    monitor_mode: MonitorMode,
    audio_mode: AudioMode,
    configured_game_exes: &[String],
    now: Instant,
    sample: ForegroundFocusSample,
    active_pipeline_monitor: Option<isize>,
    is_hard_paused: bool,
    active_game_identity: &mut Option<GameIdentity>,
    frozen_unfocused_game: &mut Option<String>,
    game_tracker: &mut ActiveGameTracker,
    ring_buffer: &Mutex<ReplayRingBuffer>,
) -> GamePollDecision {
    let mut decision = GamePollDecision::default();

    if monitor_mode == MonitorMode::ActiveGame {
        if let Some(pin) = game_tracker.pinned_exe_stem()
            && active_game_identity
                .as_ref()
                .is_some_and(|cur| !cur.exe_stem.eq_ignore_ascii_case(pin))
        {
            *active_game_identity = None;
        }
        let cand_opt = match sample {
            ForegroundFocusSample::EligibleGame(w) => {
                if active_pipeline_monitor.is_none()
                    && !is_exe_eligible_for_policy(
                        &w.exe_stem,
                        game_tracker.pinned_exe_stem(),
                        configured_game_exes,
                    )
                {
                    *active_game_identity = None;
                    game_tracker.clear_accepted();
                }
                Some(w)
            }
            ForegroundFocusSample::TransientShellOrSelf => None,
            ForegroundFocusSample::NonGameDesktopApp => {
                game_tracker.clear_last_seen_eligible();
                if active_pipeline_monitor.is_none() {
                    *active_game_identity = None;
                    game_tracker.clear_accepted();
                }
                None
            }
        };
        if let Some(accepted) =
            game_tracker.observe_candidate_for_active_game(cand_opt, configured_game_exes, now)
        {
            if game_tracker
                .pinned_exe_stem()
                .is_some_and(|pin| !accepted.exe_stem.eq_ignore_ascii_case(pin))
            {
                return decision;
            }
            let accepted_id = accepted.identity();
            let game_changed = active_game_identity
                .as_ref()
                .is_none_or(|prev| !prev.same_process(&accepted_id));

            match active_pipeline_monitor {
                None => {
                    if !is_hard_paused {
                        *frozen_unfocused_game = None;
                        *active_game_identity = Some(accepted_id);
                        decision.rebuild_epoch = true;
                    }
                }
                Some(cur_hmon) if cur_hmon != accepted.hmonitor_raw => {
                    *frozen_unfocused_game = None;
                    *active_game_identity = Some(accepted_id);
                    decision.rebuild_epoch = true;
                }
                Some(_same_hmon) if game_changed => {
                    *frozen_unfocused_game = None;
                    *active_game_identity = Some(accepted_id.clone());
                    if audio_mode == AudioMode::GameOnly {
                        decision.rebuild_epoch = true;
                    } else {
                        ring_buffer
                            .lock()
                            .set_current_game_name(&accepted_id.game_name);
                        decision.unfreeze_same_monitor_active_game = true;
                        decision.request_keyframe = true;
                    }
                }
                Some(_) => {}
            }
        }
        return decision;
    }

    // MonitorMode::Primary | MonitorMode::Specific:
    match sample {
        ForegroundFocusSample::TransientShellOrSelf => {
            // Ignore tray menu / taskbar click completely!
        }
        ForegroundFocusSample::NonGameDesktopApp => {
            game_tracker.clear_last_seen_eligible();
            game_tracker.clear_accepted();
            let had_active_game = active_game_identity.take().is_some();
            if active_pipeline_monitor.is_some() {
                let mut rb = ring_buffer.lock();
                if !rb.current_game_name().eq_ignore_ascii_case("Desktop") {
                    rb.set_current_game_name("Desktop");
                    decision.request_keyframe = true;
                }
            }
            if had_active_game && audio_mode == AudioMode::GameOnly && !is_hard_paused {
                decision.rebuild_epoch = true;
            }
        }
        ForegroundFocusSample::EligibleGame(fg_win) => {
            if !fg_win.is_verified() {
                return decision;
            }
            game_tracker.record_eligible_foreground(fg_win.clone());
            let new_id = fg_win.identity();

            let eligible_for_policy = is_exe_eligible_for_policy(
                &new_id.exe_stem,
                game_tracker.pinned_exe_stem(),
                configured_game_exes,
            );
            if eligible_for_policy {
                {
                    let mut rb = ring_buffer.lock();
                    if rb.current_game_name() != new_id.game_name {
                        rb.set_current_game_name(&new_id.game_name);
                        decision.request_keyframe = true;
                    }
                }
                let identity_changed = active_game_identity
                    .as_ref()
                    .is_none_or(|prev| !prev.same_process(&new_id));
                if identity_changed {
                    *active_game_identity = Some(new_id);
                    if audio_mode == AudioMode::GameOnly && !is_hard_paused {
                        decision.rebuild_epoch = true;
                    }
                }
            } else if game_tracker.pinned_exe_stem().is_some() {
                // Active pin is in effect and foreground app is a different game:
                // keep pipeline & attribution completely stable without thrashing; only purge if `active_game_identity` violated the pin.
                if let Some(pin) = game_tracker.pinned_exe_stem()
                    && active_game_identity
                        .as_ref()
                        .is_some_and(|cur| !cur.exe_stem.eq_ignore_ascii_case(pin))
                {
                    *active_game_identity = None;
                    if audio_mode == AudioMode::GameOnly && !is_hard_paused {
                        decision.rebuild_epoch = true;
                    }
                }
            } else {
                // Unpinned, and foreground app is outside `configured_game_exes`:
                // transition attribution to "Desktop" and clear previous `active_game_identity` & `accepted_game` ONCE
                // so neither previous game audio (`GameOnly`) nor Idle Gamepad Veto lingers on non-`game_exes` apps!
                game_tracker.clear_accepted();
                if active_pipeline_monitor.is_some() {
                    let mut rb = ring_buffer.lock();
                    if !rb.current_game_name().eq_ignore_ascii_case("Desktop") {
                        rb.set_current_game_name("Desktop");
                        decision.request_keyframe = true;
                    }
                }
                if active_game_identity.take().is_some()
                    && audio_mode == AudioMode::GameOnly
                    && !is_hard_paused
                {
                    decision.rebuild_epoch = true;
                }
            }
        }
    }

    decision
}

/// Determines whether an active, verified, live eligible game is currently vetoing desktop idle auto-pause
/// (Gamepad / controller play veto). Strictly requires `active_game_identity` to be live & non-cleared
/// (never falling back to a stale background `accepted_game`), clears stale `active_game_identity` if the game
/// process exited, and never vetoes desktop idle pause when focus has already left (`frozen_unfocused_game` / `in_focus_grace`).
pub fn is_eligible_game_vetoing_idle<F>(
    active_game_identity: &mut Option<GameIdentity>,
    accepted_game: Option<&EligibleGameWindow>,
    frozen_unfocused_game: &Option<String>,
    in_focus_grace: bool,
    mut is_alive: F,
) -> bool
where
    F: FnMut(u32, u64) -> bool,
{
    let _ = accepted_game;
    if frozen_unfocused_game.is_some() || in_focus_grace {
        return false;
    }
    if let Some(ref id) = *active_game_identity {
        if id.is_verified() && is_alive(id.pid, id.create_time_100ns) {
            return true;
        }
        *active_game_identity = None;
        return false;
    }
    false
}

/// Rotates the supervisor's active epoch and `privacy_revision` on an audio/microphone privacy boundary change
/// (such as a Windows default microphone switch while `mic_enabled` is active), purging pre-switch buffered
/// history from `ring_buffer` and notifying the UI via `UiEvent::PrivacyBoundaryReset`.
pub fn apply_privacy_boundary_epoch_reset(
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
) {
    let _ = try_apply_privacy_boundary_epoch_reset(
        epoch,
        active_privacy_revision,
        privacy_gate,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
    );
}

pub fn try_apply_privacy_boundary_epoch_reset(
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
) -> std::result::Result<u64, &'static str> {
    *active_privacy_revision = privacy_gate.advance_past(*active_privacy_revision);
    let advance_res = advance_epoch(epoch);
    while audio_pkt_rx.try_recv().is_ok() {}
    {
        let mut rb = ring_buffer.lock();
        rb.start_new_epoch_with_privacy(*epoch, *active_privacy_revision, None, None, "Desktop");
        if advance_res.is_err() {
            rb.set_paused(true);
        }
    }
    let _ = ui_tx.try_send(UiEvent::PrivacyBoundaryReset);
    if let Some(w) = wake {
        w.wake();
    }
    advance_res
}

const MAX_TRACKED_RETIRING_EPOCHS: usize = 16;

/// Monotonic retiring-epoch range `[min_epoch..=max_epoch]` awaiting confirmation of `fence_seq`
/// (`0` while unbound before `bind_pending_stop_fence` assigns a non-zero stop fence) plus one subsequent
/// post-confirmation mailbox drain. When capacity `MAX_TRACKED_RETIRING_EPOCHS` is full of unconfirmed spans,
/// the two oldest unconfirmed spans are coalesced rather than evicted so an unconfirmed epoch is NEVER dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiringEpochSpan {
    pub min_epoch: u64,
    pub max_epoch: u64,
    pub fence_seq: u64,
}

impl RetiringEpochSpan {
    #[inline]
    pub fn contains(&self, epoch: u64) -> bool {
        epoch >= self.min_epoch && epoch <= self.max_epoch
    }

    #[inline]
    pub fn merge(a: Self, b: Self) -> Self {
        let merged_fence_seq = if a.fence_seq == 0 || b.fence_seq == 0 {
            0
        } else {
            a.fence_seq.max(b.fence_seq)
        };
        Self {
            min_epoch: a.min_epoch.min(b.min_epoch),
            max_epoch: a.max_epoch.max(b.max_epoch),
            fence_seq: merged_fence_seq,
        }
    }
}

/// Tracks unconfirmed retiring audio epoch spans (coalescing oldest spans when full rather than evicting,
/// and clearing ONLY after `is_stop_fence_completed(fence_seq)` confirms + one final post-confirmation drain),
/// non-evicting `BTreeSet<u64>` failure accounting for all epochs `>= oldest_unconfirmed_min_epoch`,
/// and monotonic `privacy_event_seq` deduplication across epoch rebuilds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetiringAudioEpochTracker {
    retiring_spans: std::collections::VecDeque<RetiringEpochSpan>,
    counted_failed_epochs: std::collections::BTreeSet<u64>,
    last_handled_privacy_event_seq: u64,
}

impl RetiringAudioEpochTracker {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn is_tracking_retiring_epoch(&self, epoch: u64) -> bool {
        epoch != 0 && self.retiring_spans.iter().any(|span| span.contains(epoch))
    }

    #[inline]
    pub fn pending_retiring_count(&self) -> usize {
        self.retiring_spans.len()
    }

    #[inline]
    pub fn retiring_spans(&self) -> &std::collections::VecDeque<RetiringEpochSpan> {
        &self.retiring_spans
    }

    #[inline]
    pub fn oldest_unconfirmed_min_epoch(&self) -> Option<u64> {
        self.retiring_spans.iter().map(|s| s.min_epoch).min()
    }

    /// Computes `min(current_epoch, oldest_unconfirmed_retiring_min_epoch)` (or `current_epoch` when no
    /// unconfirmed retiring spans exist), below which epochs are provably retired and ineligible.
    #[inline]
    pub fn min_relevant_epoch(&self, current_epoch: u64) -> u64 {
        match self.oldest_unconfirmed_min_epoch() {
            Some(oldest_min) => current_epoch.min(oldest_min),
            None => current_epoch,
        }
    }

    #[inline]
    pub fn last_handled_privacy_event_seq(&self) -> u64 {
        self.last_handled_privacy_event_seq
    }

    #[inline]
    pub fn should_handle_privacy_event(&self, seq: u64) -> bool {
        seq > self.last_handled_privacy_event_seq
    }

    #[inline]
    pub fn mark_privacy_event_handled(&mut self, seq: u64) {
        if seq > self.last_handled_privacy_event_seq {
            self.last_handled_privacy_event_seq = seq;
        }
    }

    /// Advances `last_handled_privacy_event_seq` for any `PrivacyRouteChanged` drained during an explicit
    /// supervisor-initiated privacy flush (`ApplyConfig`, `Pause`, `SetMicMuted(true)`) that already bumped
    /// `privacy_revision` and reset the ring buffer.
    pub fn observe_privacy_events_already_flushed(&mut self, events: &[AudioControlEvent]) {
        for ev in events {
            if let AudioControlEvent::PrivacyRouteChanged {
                privacy_event_seq, ..
            } = ev
            {
                self.mark_privacy_event_handled(*privacy_event_seq);
            }
        }
    }

    pub fn record_retiring_epoch(&mut self, epoch: u64) {
        self.record_retiring_epoch_with_fence(epoch, 0);
    }

    /// Prunes any confirmed fences (`confirmed_fences`) first, then registers `epoch` (with `fence_seq`).
    /// If `MAX_TRACKED_RETIRING_EPOCHS` (16) is still full with unconfirmed entries, coalesces the two oldest
    /// unconfirmed spans into `{ min_epoch: a.min_epoch.min(b.min_epoch), max_epoch: a.max_epoch.max(b.max_epoch), fence_seq: ... }`.
    pub fn record_retiring_epoch_pruning(
        &mut self,
        epoch: u64,
        fence_seq: u64,
        confirmed_fences: &[u64],
        current_epoch: u64,
    ) {
        self.prune_fences_for_epoch(confirmed_fences, current_epoch);
        self.record_retiring_epoch_with_fence(epoch, fence_seq);
    }

    /// Registers a retiring epoch (optionally already associated with `fence_seq`).
    /// Never evicts an unconfirmed retiring epoch: if `MAX_TRACKED_RETIRING_EPOCHS` (16) is full,
    /// coalesces the two oldest spans into a single covering `[min_epoch..=max_epoch]` span.
    pub fn record_retiring_epoch_with_fence(&mut self, epoch: u64, fence_seq: u64) {
        if epoch == 0 {
            return;
        }
        if let Some(existing) = self.retiring_spans.iter_mut().find(|s| s.contains(epoch)) {
            if fence_seq == 0 {
                existing.fence_seq = 0;
            } else if existing.fence_seq != 0 {
                existing.fence_seq = existing.fence_seq.max(fence_seq);
            }
            return;
        }
        while self.retiring_spans.len() >= MAX_TRACKED_RETIRING_EPOCHS {
            let Some(a) = self.retiring_spans.pop_front() else {
                break;
            };
            let Some(b) = self.retiring_spans.pop_front() else {
                self.retiring_spans.push_front(a);
                break;
            };
            self.retiring_spans
                .push_front(RetiringEpochSpan::merge(a, b));
        }
        self.retiring_spans.push_back(RetiringEpochSpan {
            min_epoch: epoch,
            max_epoch: epoch,
            fence_seq,
        });
    }

    /// Attaches `fence_seq` to any newly recorded retiring spans that do not yet have a stop fence assigned (`fence_seq == 0`).
    pub fn bind_pending_stop_fence(&mut self, fence_seq: u64) {
        if fence_seq == 0 {
            return;
        }
        for span in &mut self.retiring_spans {
            if span.fence_seq == 0 {
                span.fence_seq = fence_seq;
            }
        }
    }

    #[inline]
    pub fn has_unbound_retiring_epochs(&self) -> bool {
        self.retiring_spans.iter().any(|s| s.fence_seq == 0)
    }

    /// Snapshots all tracked non-zero `fence_seq` values that `is_completed` confirms BEFORE a mailbox drain runs,
    /// guaranteeing happens-before visibility of any final `EncoderFailed` published before fence completion.
    pub fn collect_confirmed_fences<F>(&self, mut is_completed: F) -> Vec<u64>
    where
        F: FnMut(u64) -> bool,
    {
        let mut confirmed = Vec::new();
        for span in &self.retiring_spans {
            if span.fence_seq != 0
                && !confirmed.contains(&span.fence_seq)
                && is_completed(span.fence_seq)
            {
                confirmed.push(span.fence_seq);
            }
        }
        confirmed
    }

    /// Prunes ONLY retiring spans whose `fence_seq` (`!= 0`) was already confirmed BEFORE the completed mailbox drain,
    /// and prunes `counted_failed_epochs` strictly below `min(current_epoch, oldest_unconfirmed_min_epoch)`.
    pub fn prune_fences_for_epoch(&mut self, confirmed_fences: &[u64], current_epoch: u64) {
        if !confirmed_fences.is_empty() {
            self.retiring_spans
                .retain(|span| span.fence_seq == 0 || !confirmed_fences.contains(&span.fence_seq));
        }
        self.prune_counted_failures(current_epoch);
    }

    pub fn prune_fences(&mut self, confirmed_fences: &[u64]) {
        if !confirmed_fences.is_empty() {
            self.retiring_spans
                .retain(|span| span.fence_seq == 0 || !confirmed_fences.contains(&span.fence_seq));
        }
    }

    /// Prunes `counted_failed_epochs` strictly for epochs `< min(current_epoch, oldest_unconfirmed_min_epoch)`
    /// (never evicting ANY epoch `>= oldest_unconfirmed_min_epoch`).
    pub fn prune_counted_failures(&mut self, current_epoch: u64) {
        let floor = match self.oldest_unconfirmed_min_epoch() {
            Some(oldest_min) => current_epoch.min(oldest_min),
            None => current_epoch.saturating_sub(32),
        };
        if floor > 0 {
            self.counted_failed_epochs = self.counted_failed_epochs.split_off(&floor);
        }
    }

    #[inline]
    pub fn has_counted_failure(&self, ev_epoch: u64) -> bool {
        self.counted_failed_epochs.contains(&ev_epoch)
    }

    #[inline]
    pub fn can_count_failure_for_epoch(&self, ev_epoch: u64, batch_epoch: u64) -> bool {
        ev_epoch != 0
            && !self.has_counted_failure(ev_epoch)
            && (ev_epoch == batch_epoch || self.is_tracking_retiring_epoch(ev_epoch))
    }

    /// Records `ev_epoch` as counted in `BTreeSet<u64>` (pruning strictly `< min(current_epoch, oldest_unconfirmed_min_epoch)`),
    /// WITHOUT removing `ev_epoch` from `retiring_spans` until its stop fence confirms + post-confirmation drain finishes.
    pub fn mark_failure_counted(&mut self, ev_epoch: u64, current_epoch: u64) {
        if ev_epoch == 0 {
            return;
        }
        self.counted_failed_epochs.insert(ev_epoch);
        self.prune_counted_failures(current_epoch);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioControlBatchOutcome {
    pub retire_pipeline: bool,
    pub stop_audio_stream: bool,
    pub stop_reset_privacy: bool,
    pub cancel_active_save: bool,
    pub force_rebuild: bool,
    pub encoder_failed_handled: bool,
}

/// Evaluates all drained `AudioControlEvent`s against `batch_epoch = *epoch` (and any unconfirmed retiring epoch spans),
/// honoring `PrivacyRouteChanged` strictly by monotonic `privacy_event_seq > last_handled_privacy_event_seq`
/// and counting ALL distinct eligible `EncoderFailed` epochs present in the batch without losing or double-counting any.
#[allow(clippy::too_many_arguments)]
pub fn process_drained_audio_control_batch_with_tracker(
    drained_events: Vec<AudioControlEvent>,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
) -> AudioControlBatchOutcome {
    process_drained_audio_control_batch_with_confirmed_fences(
        drained_events,
        &[],
        retiring_tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        recovery_attempt,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
    )
}

#[allow(clippy::too_many_arguments)]
fn process_drained_audio_control_batch_with_confirmed_fences(
    drained_events: Vec<AudioControlEvent>,
    confirmed_fences_before_drain: &[u64],
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
) -> AudioControlBatchOutcome {
    let batch_epoch = *epoch;
    let mut outcome = AudioControlBatchOutcome::default();
    let mut max_new_privacy_seq: Option<u64> = None;
    let mut privacy_retiring_epochs: Vec<u64> = Vec::new();
    let mut privacy_change_reason: Option<String> = None;
    let mut route_invalidated_reason: Option<String> = None;
    let mut raw_encoder_failures: Vec<(u64, String)> = Vec::new();

    for ctrl_ev in drained_events {
        match ctrl_ev {
            AudioControlEvent::EpochFormat {
                epoch: ev_ep,
                config,
                route,
            } => {
                if ev_ep == batch_epoch {
                    if let Some(h) = epoch_health_opt.as_mut() {
                        h.on_audio_epoch_format(ev_ep, route.clone(), Instant::now());
                    }
                    *effective_audio_route = route;
                    ring_buffer.lock().set_audio_config(config);
                }
            }
            AudioControlEvent::MicStatusChanged {
                epoch: ev_ep,
                status,
            } => {
                if ev_ep == batch_epoch {
                    *effective_mic_status = status;
                }
            }
            AudioControlEvent::PrivacyRouteChanged {
                epoch: ev_ep,
                privacy_event_seq,
                reason,
            } => {
                // NEVER drop `PrivacyRouteChanged` merely because `ev_ep != batch_epoch` (e.g. after a
                // non-privacy `RouteInvalidated` already bumped `*epoch`): evaluate strictly by monotonic `privacy_event_seq`!
                if retiring_tracker.should_handle_privacy_event(privacy_event_seq) {
                    if max_new_privacy_seq.is_none_or(|cur| privacy_event_seq > cur) {
                        max_new_privacy_seq = Some(privacy_event_seq);
                        privacy_change_reason = Some(reason);
                    }
                    if !privacy_retiring_epochs.contains(&ev_ep) {
                        privacy_retiring_epochs.push(ev_ep);
                    }
                }
            }
            AudioControlEvent::RouteInvalidated {
                epoch: ev_ep,
                reason,
            } => {
                if ev_ep == batch_epoch && route_invalidated_reason.is_none() {
                    route_invalidated_reason = Some(reason);
                }
            }
            AudioControlEvent::EncoderFailed {
                epoch: ev_ep,
                error,
            } => {
                if ev_ep != 0 && !raw_encoder_failures.iter().any(|(ep, _)| *ep == ev_ep) {
                    raw_encoder_failures.push((ev_ep, error));
                }
            }
        }
    }

    // 1. Evaluate each exact failed epoch individually against eligibility (`batch_epoch`, unconfirmed
    // `retiring_spans`, or `privacy_retiring_epochs`) and `counted_failed_epochs` BEFORE pruning
    // `confirmed_fences_before_drain` (so any final failure from a fence confirmed right before this drain
    // is counted, while an epoch that did NOT fail is NEVER falsely counted!):
    let distinct_eligible_failures: Vec<(u64, String)> = raw_encoder_failures
        .into_iter()
        .filter(|(ev_ep, _)| {
            *ev_ep != 0
                && !retiring_tracker.has_counted_failure(*ev_ep)
                && (*ev_ep == batch_epoch
                    || retiring_tracker.is_tracking_retiring_epoch(*ev_ep)
                    || privacy_retiring_epochs.contains(ev_ep))
        })
        .collect();

    // 2. Prune spans whose stop fences were ALREADY confirmed before this drain BEFORE registering new spans:
    if !confirmed_fences_before_drain.is_empty() {
        retiring_tracker.prune_fences_for_epoch(confirmed_fences_before_drain, *epoch);
    }

    // 3. Apply privacy boundary rotation and register retiring epochs (coalescing oldest spans if 16 unconfirmed):
    if let Some(max_seq) = max_new_privacy_seq {
        let reason = privacy_change_reason
            .as_deref()
            .unwrap_or("Audio privacy route changed");
        log::info!(
            "Audio privacy boundary changed (seq={max_seq}, {reason}); bumping privacy revision and rotating epoch"
        );
        retiring_tracker.mark_privacy_event_handled(max_seq);
        let cur_ep_for_prune = *epoch;
        for ep in privacy_retiring_epochs {
            retiring_tracker.record_retiring_epoch_pruning(
                ep,
                0,
                confirmed_fences_before_drain,
                cur_ep_for_prune,
            );
        }
        retiring_tracker.record_retiring_epoch_pruning(
            batch_epoch,
            0,
            confirmed_fences_before_drain,
            cur_ep_for_prune,
        );
        outcome.retire_pipeline = true;
        outcome.stop_audio_stream = true;
        outcome.stop_reset_privacy = true;
        outcome.cancel_active_save = true;
        if let Err(exhausted_msg) = try_apply_privacy_boundary_epoch_reset(
            epoch,
            active_privacy_revision,
            privacy_gate,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
        ) {
            *epoch_health_opt = None;
            let msg = exhausted_msg.to_string();
            log::error!("{msg}");
            *retry_after = None;
            *last_error = Some(msg.clone());
            let target_phase = RuntimePhase::Faulted(msg);
            if *current_phase != target_phase {
                *current_phase = target_phase;
                let _ = ui_tx.try_send(UiEvent::StateUpdated);
                if let Some(w) = wake {
                    w.wake();
                }
            }
            outcome.encoder_failed_handled = true;
            outcome.force_rebuild = false;
        }
    }

    // 4. Escalate `recovery_attempt` deterministically for EVERY distinct eligible exact failed epoch:
    if !distinct_eligible_failures.is_empty() {
        for (failed_ep, err) in distinct_eligible_failures {
            retiring_tracker.mark_failure_counted(failed_ep, *epoch);
            if let Some(h) = epoch_health_opt.as_mut() {
                h.on_error(failed_ep);
            }
            if matches!(*current_phase, RuntimePhase::Faulted(_)) {
                *retry_after = None;
            } else {
                schedule_pipeline_recovery(
                    format!("Audio encoder failure: {err}"),
                    recovery_attempt,
                    retry_after,
                    current_phase,
                    last_error,
                );
            }
        }
        retiring_tracker.prune_counted_failures(*epoch);
        *epoch_health_opt = None;
        outcome.retire_pipeline = true;
        outcome.stop_audio_stream = true;
        outcome.encoder_failed_handled = true;
        // Respect `retry_after` backoff / `RuntimePhase::Faulted` instead of immediate unthrottled rebuild:
        outcome.force_rebuild = false;
    } else if outcome.encoder_failed_handled {
        outcome.force_rebuild = false;
    } else if max_new_privacy_seq.is_some() {
        *epoch_health_opt = None;
        outcome.force_rebuild = true;
    } else if let Some(reason) = route_invalidated_reason {
        log::info!("Audio route invalidated ({reason}); resetting replay epoch");
        outcome.force_rebuild = true;
    }

    outcome
}

/// Evaluates all drained `AudioControlEvent`s against a single snapshotted `batch_epoch = *epoch`
/// so a `PrivacyRouteChanged` advancing `*epoch` can NEVER swallow a concurrent same-epoch `EncoderFailed`
/// (preserving both mandatory privacy flushing AND monotonic `recovery_attempt` escalation to `RuntimePhase::Faulted`).
#[allow(clippy::too_many_arguments)]
pub fn process_drained_audio_control_batch(
    drained_events: Vec<AudioControlEvent>,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
) -> AudioControlBatchOutcome {
    let mut tracker = RetiringAudioEpochTracker::new();
    process_drained_audio_control_batch_with_tracker(
        drained_events,
        &mut tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        recovery_attempt,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
    )
}

/// Drains `AudioControlMailbox`, fences outgoing audio worker teardown when `stop_audio_stream` is triggered,
/// and keeps `retiring_epoch` active if `stop_stream_and_wait` times out — pruning a retiring epoch ONLY after
/// `is_stop_fence_completed(fence_seq)` returns `true` AND one final post-confirmation mailbox drain has completed.
#[allow(clippy::too_many_arguments)]
pub fn drain_and_process_audio_control_with_stop_fence(
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
) -> AudioControlBatchOutcome {
    drain_and_process_audio_control_with_stop_fence_timeout(
        audio_ctrl,
        retiring_tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        recovery_attempt,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
        Duration::from_millis(250),
    )
}

/// Timeout-configurable variant of `drain_and_process_audio_control_with_stop_fence`.
#[allow(clippy::too_many_arguments)]
pub fn drain_and_process_audio_control_with_stop_fence_timeout(
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) -> AudioControlBatchOutcome {
    let live_worker_epoch = audio_ctrl.command_mailbox().active_epoch();
    // Snapshot fences ALREADY confirmed BEFORE draining `first_batch` so happens-before guarantees
    // any `EncoderFailed` emitted before fence completion is included in `first_batch`:
    let pre_confirmed_fences =
        retiring_tracker.collect_confirmed_fences(|fseq| audio_ctrl.is_stop_fence_completed(fseq));
    let first_out = process_drained_audio_control_batch_with_confirmed_fences(
        audio_ctrl.drain_control_events(),
        &pre_confirmed_fences,
        retiring_tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        recovery_attempt,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
    );
    if !first_out.stop_audio_stream {
        retiring_tracker.prune_fences_for_epoch(&pre_confirmed_fences, *epoch);
        if !pre_confirmed_fences.is_empty() {
            audio_ctrl.prune_stale_failures_below(retiring_tracker.min_relevant_epoch(*epoch));
        }
        return first_out;
    }

    if live_worker_epoch != 0 {
        retiring_tracker.record_retiring_epoch(live_worker_epoch);
    }
    let wait_res = audio_ctrl.stop_stream_and_wait(first_out.stop_reset_privacy, stop_wait_timeout);
    retiring_tracker.bind_pending_stop_fence(wait_res.fence_seq());

    // Snapshot fences confirmed BEFORE the post-stop drain runs (never clearing timed-out fences!):
    let mut post_confirmed_fences =
        retiring_tracker.collect_confirmed_fences(|fseq| audio_ctrl.is_stop_fence_completed(fseq));
    for fseq in pre_confirmed_fences {
        if !post_confirmed_fences.contains(&fseq) {
            post_confirmed_fences.push(fseq);
        }
    }

    let post_stop_events = audio_ctrl.drain_control_events();
    if post_stop_events.is_empty() {
        retiring_tracker.prune_fences_for_epoch(&post_confirmed_fences, *epoch);
        if !post_confirmed_fences.is_empty() {
            audio_ctrl.prune_stale_failures_below(retiring_tracker.min_relevant_epoch(*epoch));
        }
        return AudioControlBatchOutcome {
            stop_audio_stream: false,
            ..first_out
        };
    }

    let second_out = process_drained_audio_control_batch_with_confirmed_fences(
        post_stop_events,
        &post_confirmed_fences,
        retiring_tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        recovery_attempt,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
    );
    if second_out.stop_reset_privacy || retiring_tracker.has_unbound_retiring_epochs() {
        let wait_res2 =
            audio_ctrl.stop_stream_and_wait(second_out.stop_reset_privacy, stop_wait_timeout);
        retiring_tracker.bind_pending_stop_fence(wait_res2.fence_seq());
    }
    retiring_tracker.prune_fences_for_epoch(&post_confirmed_fences, *epoch);
    if !post_confirmed_fences.is_empty() {
        audio_ctrl.prune_stale_failures_below(retiring_tracker.min_relevant_epoch(*epoch));
    }

    let encoder_failed_handled =
        first_out.encoder_failed_handled || second_out.encoder_failed_handled;
    AudioControlBatchOutcome {
        retire_pipeline: first_out.retire_pipeline || second_out.retire_pipeline,
        stop_audio_stream: false,
        stop_reset_privacy: first_out.stop_reset_privacy || second_out.stop_reset_privacy,
        cancel_active_save: first_out.cancel_active_save || second_out.cancel_active_save,
        force_rebuild: if encoder_failed_handled {
            false
        } else {
            first_out.force_rebuild || second_out.force_rebuild
        },
        encoder_failed_handled,
    }
}

/// Returns the highest-priority active hard-pause phase (`SessionLocked` > `SystemSuspended` > `Manual` > `IdleTimeout`),
/// or `None` when no pause condition is active.
#[inline]
pub fn active_hard_pause_phase(
    manual_paused: bool,
    session_locked: bool,
    system_suspended: bool,
    idle_paused: bool,
) -> Option<RuntimePhase> {
    if session_locked {
        Some(RuntimePhase::Paused(PauseReason::SessionLocked))
    } else if system_suspended {
        Some(RuntimePhase::Paused(PauseReason::SystemSuspended))
    } else if manual_paused {
        Some(RuntimePhase::Paused(PauseReason::Manual))
    } else if idle_paused {
        Some(RuntimePhase::Paused(PauseReason::IdleTimeout))
    } else {
        None
    }
}

/// Executes an explicit supervisor-initiated audio privacy teardown (`Pause`, `ApplyConfig` with
/// `requires_audio_privacy_flush`, or `SetMicMuted(true)`):
/// 1. Drains & processes any pre-stop `AudioControlMailbox` events against the outgoing `*epoch`
///    and unconfirmed `retiring_spans` (marking `PrivacyRouteChanged` seqs observed so privacy is flushed
///    once below, while counting EVERY eligible `EncoderFailed` toward `recovery_attempt` / `RuntimePhase::Faulted`).
/// 2. Registers `prev_epoch = *epoch` in `retiring_tracker`, fences & stops the outgoing audio stream,
///    rotates `*active_privacy_revision` + `*epoch`, and re-drains post-stop `AudioControlMailbox` events
///    so any `EncoderFailed` emitted by `prev_epoch` during teardown is also counted without loss or double-counting
///    (and keeps `prev_epoch` tracked if `stop_stream_and_wait` times out).
/// 3. Purges queued AAC packets, clears `ring_buffer` (`set_paused(set_ring_paused)`), and emits `UiEvent::PrivacyBoundaryReset`.
#[allow(clippy::too_many_arguments)]
pub fn execute_privacy_teardown_preserving_control_events(
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    next_idle_audio_route: EffectiveAudioRoute,
    next_mic_status: EffectiveMicStatus,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    set_ring_paused: bool,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) -> bool {
    let pre_confirmed_fences =
        retiring_tracker.collect_confirmed_fences(|fseq| audio_ctrl.is_stop_fence_completed(fseq));
    let pre_stop_events = audio_ctrl.drain_control_events();
    retiring_tracker.observe_privacy_events_already_flushed(&pre_stop_events);
    let pre_out = if !pre_stop_events.is_empty() || !pre_confirmed_fences.is_empty() {
        process_drained_audio_control_batch_with_confirmed_fences(
            pre_stop_events,
            &pre_confirmed_fences,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            effective_audio_route,
            effective_mic_status,
            recovery_attempt,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
        )
    } else {
        AudioControlBatchOutcome::default()
    };

    let prev_epoch = *epoch;
    retiring_tracker.record_retiring_epoch(prev_epoch);
    *epoch_health_opt = None;
    let stop_res = audio_ctrl.stop_stream_and_wait(true, stop_wait_timeout);
    retiring_tracker.bind_pending_stop_fence(stop_res.fence_seq());

    *active_privacy_revision = privacy_gate.advance_past(*active_privacy_revision);
    let epoch_exhausted_err = advance_epoch(epoch).err();

    let mut post_confirmed_fences =
        retiring_tracker.collect_confirmed_fences(|fseq| audio_ctrl.is_stop_fence_completed(fseq));
    for fseq in &pre_confirmed_fences {
        if !post_confirmed_fences.contains(fseq) {
            post_confirmed_fences.push(*fseq);
        }
    }
    let post_stop_events = audio_ctrl.drain_control_events();
    retiring_tracker.observe_privacy_events_already_flushed(&post_stop_events);
    let post_out = if !post_stop_events.is_empty() {
        process_drained_audio_control_batch_with_confirmed_fences(
            post_stop_events,
            &post_confirmed_fences,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            effective_audio_route,
            effective_mic_status,
            recovery_attempt,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
        )
    } else {
        retiring_tracker.prune_fences_for_epoch(&post_confirmed_fences, *epoch);
        AudioControlBatchOutcome::default()
    };
    if !post_confirmed_fences.is_empty() {
        audio_ctrl.prune_stale_failures_below(retiring_tracker.min_relevant_epoch(*epoch));
    }

    *effective_audio_route = next_idle_audio_route;
    *effective_mic_status = next_mic_status;
    while audio_pkt_rx.try_recv().is_ok() {}
    {
        let mut rb = ring_buffer.lock();
        rb.start_new_epoch_with_privacy(*epoch, *active_privacy_revision, None, None, "Desktop");
        rb.set_paused(set_ring_paused || epoch_exhausted_err.is_some());
    }
    let _ = ui_tx.try_send(UiEvent::PrivacyBoundaryReset);
    if let Some(w) = wake {
        w.wake();
    }
    if let Some(exhausted_msg) = epoch_exhausted_err {
        let mut no_pipe: Option<()> = None;
        let mut no_frozen: Option<String> = None;
        let mut rebuild_flag = false;
        fault_on_epoch_exhaustion(
            exhausted_msg,
            true,
            &mut no_pipe,
            audio_ctrl,
            retiring_tracker,
            *epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            &mut no_frozen,
            &mut rebuild_flag,
            deferred_refresh,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
            stop_wait_timeout,
        );
        return true;
    }

    pre_out.encoder_failed_handled || post_out.encoder_failed_handled
}

/// Stops and fences a departing non-privacy audio epoch (`departing_epoch`, plus any distinct live
/// worker epoch still active in `AudioCommandMailbox`) via `stop_stream_and_wait`, registering
/// `(departing_epoch, fence_seq)` in `RetiringAudioEpochTracker` and draining pre/post-stop control
/// events so a late `EncoderFailed` emitted by the departing worker before shutdown completes is NEVER
/// discarded as stale (and remains tracked across subsequent drains if `stop_stream_and_wait` times out).
#[allow(clippy::too_many_arguments)]
pub fn retire_departing_audio_epoch_for_rebuild(
    departing_epoch: u64,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) -> AudioControlBatchOutcome {
    let live_worker_epoch = audio_ctrl.command_mailbox().active_epoch();
    let pre_confirmed_fences =
        retiring_tracker.collect_confirmed_fences(|fseq| audio_ctrl.is_stop_fence_completed(fseq));
    let pre_events = audio_ctrl.drain_control_events();
    let pre_out = if !pre_events.is_empty() || !pre_confirmed_fences.is_empty() {
        process_drained_audio_control_batch_with_confirmed_fences(
            pre_events,
            &pre_confirmed_fences,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            effective_audio_route,
            effective_mic_status,
            recovery_attempt,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
        )
    } else {
        AudioControlBatchOutcome::default()
    };

    if departing_epoch != 0 {
        retiring_tracker.record_retiring_epoch(departing_epoch);
    }
    if live_worker_epoch != 0 && live_worker_epoch != departing_epoch {
        retiring_tracker.record_retiring_epoch(live_worker_epoch);
    }
    if *epoch != 0 && *epoch != departing_epoch && pre_out.stop_audio_stream {
        retiring_tracker.record_retiring_epoch(*epoch);
    }
    *epoch_health_opt = None;
    let stop_res = audio_ctrl.stop_stream_and_wait(pre_out.stop_reset_privacy, stop_wait_timeout);
    retiring_tracker.bind_pending_stop_fence(stop_res.fence_seq());

    let mut post_confirmed_fences =
        retiring_tracker.collect_confirmed_fences(|fseq| audio_ctrl.is_stop_fence_completed(fseq));
    for fseq in pre_confirmed_fences {
        if !post_confirmed_fences.contains(&fseq) {
            post_confirmed_fences.push(fseq);
        }
    }

    let post_events = audio_ctrl.drain_control_events();
    let post_out = if !post_events.is_empty() {
        let out = process_drained_audio_control_batch_with_confirmed_fences(
            post_events,
            &post_confirmed_fences,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            effective_audio_route,
            effective_mic_status,
            recovery_attempt,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
        );
        if out.stop_reset_privacy || retiring_tracker.has_unbound_retiring_epochs() {
            let wait_res2 =
                audio_ctrl.stop_stream_and_wait(out.stop_reset_privacy, stop_wait_timeout);
            retiring_tracker.bind_pending_stop_fence(wait_res2.fence_seq());
        }
        out
    } else {
        retiring_tracker.prune_fences_for_epoch(&post_confirmed_fences, *epoch);
        AudioControlBatchOutcome::default()
    };

    if !post_confirmed_fences.is_empty() {
        audio_ctrl.prune_stale_failures_below(retiring_tracker.min_relevant_epoch(*epoch));
    }

    let encoder_failed_handled = pre_out.encoder_failed_handled || post_out.encoder_failed_handled;
    AudioControlBatchOutcome {
        retire_pipeline: true,
        stop_audio_stream: false,
        stop_reset_privacy: pre_out.stop_reset_privacy || post_out.stop_reset_privacy,
        cancel_active_save: pre_out.cancel_active_save || post_out.cancel_active_save,
        force_rebuild: if encoder_failed_handled {
            false
        } else {
            pre_out.force_rebuild || post_out.force_rebuild
        },
        encoder_failed_handled,
    }
}

/// Prepares to start a new capture pipeline epoch (`DisplayResolution::Resolved`):
/// 1. Ensures any departing active audio epoch (or unbound retiring span) is stopped via `stop_stream_and_wait`
///    and registered with its `fence_seq` in `RetiringAudioEpochTracker` BEFORE `*epoch` advances.
///    If draining that departing epoch surfaces an `EncoderFailed` (arming backoff or escalating to `Faulted`),
///    returns `None` so backoff / `RuntimePhase::Faulted` is strictly respected.
/// 2. Advances `*epoch` via non-panicking `advance_epoch(epoch)`. If `*epoch == u64::MAX`, tears down any
///    active `pipeline` + `audio_ctrl` cleanly via `fault_on_epoch_exhaustion`, transitions immediately into
///    sticky `RuntimePhase::Faulted("Capture epoch counter exhausted; restart FlashClip")` (`retry_after = None`),
///    and returns `None` without panicking.
#[allow(clippy::too_many_arguments)]
pub fn prepare_pipeline_rebuild_epoch_with_pipeline<P: ActiveCapturePipeline>(
    force_retire_departing_epoch: bool,
    pipeline: &mut Option<P>,
    frozen_unfocused_game: &mut Option<String>,
    force_rebuild: &mut bool,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
    cancel_active_save_out: &mut bool,
) -> Option<u64> {
    if force_retire_departing_epoch
        || audio_ctrl.command_mailbox().active_epoch() != 0
        || retiring_tracker.has_unbound_retiring_epochs()
    {
        let out = retire_departing_audio_epoch_for_rebuild(
            *epoch,
            audio_ctrl,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            effective_audio_route,
            effective_mic_status,
            recovery_attempt,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
            stop_wait_timeout,
        );
        if out.cancel_active_save {
            *cancel_active_save_out = true;
        }
        if out.encoder_failed_handled || matches!(*current_phase, RuntimePhase::Faulted(_)) {
            return None;
        }
    }

    match advance_epoch(epoch) {
        Ok(next_epoch) => Some(next_epoch),
        Err(exhausted_msg) => {
            fault_on_epoch_exhaustion(
                exhausted_msg,
                false,
                pipeline,
                audio_ctrl,
                retiring_tracker,
                *epoch,
                active_privacy_revision,
                privacy_gate,
                epoch_health_opt,
                frozen_unfocused_game,
                force_rebuild,
                deferred_refresh,
                retry_after,
                current_phase,
                last_error,
                ring_buffer,
                audio_pkt_rx,
                ui_tx,
                wake,
                stop_wait_timeout,
            );
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_pipeline_rebuild_epoch(
    force_retire_departing_epoch: bool,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
    cancel_active_save_out: &mut bool,
) -> Option<u64> {
    let mut no_pipe: Option<()> = None;
    let mut no_frozen: Option<String> = None;
    let mut rebuild_flag = false;
    prepare_pipeline_rebuild_epoch_with_pipeline(
        force_retire_departing_epoch,
        &mut no_pipe,
        &mut no_frozen,
        &mut rebuild_flag,
        audio_ctrl,
        retiring_tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        recovery_attempt,
        deferred_refresh,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
        stop_wait_timeout,
        cancel_active_save_out,
    )
}

/// Handles `SupervisorCmd::Pause(reason)` without ever discarding `EncoderFailed` events from
/// `AudioControlMailbox` (both pre-stop and post-stop fence):
/// - Increments `recovery_attempt` for any eligible `EncoderFailed` and escalates to `RuntimePhase::Faulted`
///   if `MAX_RECOVERY_ATTEMPTS` is reached (keeping `Faulted` sticky).
/// - Otherwise transitions to `RuntimePhase::Paused(...)` while preserving `recovery_attempt` across `Pause` -> `Resume`.
/// - Always enforces the `UPGRADE_PLAN.md:97` privacy invariant (bumps `privacy_revision`, clears buffered RAM history,
///   sets `ring_buffer` paused, and emits `UiEvent::PrivacyBoundaryReset`).
#[allow(clippy::too_many_arguments)]
pub fn handle_supervisor_pause_command(
    reason: PauseReason,
    cfg: &FlashClipConfig,
    pinned_exe_stem: Option<&str>,
    manual_paused: &mut bool,
    session_locked: &mut bool,
    system_suspended: &mut bool,
    frozen_unfocused_game: &mut Option<String>,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) {
    match reason {
        PauseReason::Manual => *manual_paused = true,
        PauseReason::SessionLocked => *session_locked = true,
        PauseReason::SystemSuspended => *system_suspended = true,
        _ => *manual_paused = true,
    }
    *frozen_unfocused_game = None;
    let next_route = idle_audio_route_for_mode(cfg.audio_mode, pinned_exe_stem);
    let next_mic = if cfg.audio_mode.has_audio() && cfg.mic_enabled {
        EffectiveMicStatus::Initializing
    } else {
        EffectiveMicStatus::Off
    };
    let _ = execute_privacy_teardown_preserving_control_events(
        audio_ctrl,
        retiring_tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        next_route,
        next_mic,
        recovery_attempt,
        deferred_refresh,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        true,
        audio_pkt_rx,
        ui_tx,
        wake,
        stop_wait_timeout,
    );
    if matches!(*current_phase, RuntimePhase::Faulted(_)) {
        *retry_after = None;
    } else {
        *current_phase = RuntimePhase::Paused(if *session_locked {
            PauseReason::SessionLocked
        } else if *system_suspended {
            PauseReason::SystemSuspended
        } else {
            PauseReason::Manual
        });
    }
}

/// Handles `SupervisorCmd::Resume(reason)`:
/// - Preserves accumulated `recovery_attempt` (and unconfirmed retiring audio epochs) across `Pause` -> `Resume`
///   whenever not in `RuntimePhase::Faulted(_)` so failures before/during `Pause` still escalate to `Faulted`.
/// - Resets out of `RuntimePhase::Faulted(_)` ONLY on an explicit user `PauseReason::Manual` resume/retry
///   (draining any pending privacy/control events first); automatic `SessionLocked` / `SystemSuspended` / `IdleTimeout`
///   wake events NEVER clear `RuntimePhase::Faulted(_)`.
/// - Returns `true` (`force_rebuild`) when capture should immediately start/rebuild.
#[allow(clippy::too_many_arguments)]
pub fn handle_supervisor_resume_command(
    reason: PauseReason,
    manual_paused: &mut bool,
    session_locked: &mut bool,
    system_suspended: &mut bool,
    idle_paused: &mut bool,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) -> bool {
    let entered_already_faulted = matches!(*current_phase, RuntimePhase::Faulted(_));
    match reason {
        PauseReason::Manual => *manual_paused = false,
        PauseReason::SessionLocked => *session_locked = false,
        PauseReason::SystemSuspended => *system_suspended = false,
        PauseReason::IdleTimeout => *idle_paused = false,
        _ => *manual_paused = false,
    }

    if !*manual_paused && !*session_locked && !*system_suspended {
        *idle_paused = false;
        ring_buffer.lock().set_paused(false);

        if entered_already_faulted {
            if *epoch == u64::MAX {
                let mut no_pipe: Option<()> = None;
                let mut no_frozen: Option<String> = None;
                let mut rebuild_flag = false;
                fault_on_epoch_exhaustion(
                    EPOCH_EXHAUSTED_FAULT_MSG,
                    false,
                    &mut no_pipe,
                    audio_ctrl,
                    retiring_tracker,
                    *epoch,
                    active_privacy_revision,
                    privacy_gate,
                    epoch_health_opt,
                    &mut no_frozen,
                    &mut rebuild_flag,
                    deferred_refresh,
                    retry_after,
                    current_phase,
                    last_error,
                    ring_buffer,
                    audio_pkt_rx,
                    ui_tx,
                    wake,
                    stop_wait_timeout,
                );
                return false;
            }
            if matches!(reason, PauseReason::Manual) {
                let _ = drain_and_process_audio_control_with_stop_fence_timeout(
                    audio_ctrl,
                    retiring_tracker,
                    epoch,
                    active_privacy_revision,
                    privacy_gate,
                    epoch_health_opt,
                    effective_audio_route,
                    effective_mic_status,
                    recovery_attempt,
                    retry_after,
                    current_phase,
                    last_error,
                    ring_buffer,
                    audio_pkt_rx,
                    ui_tx,
                    wake,
                    stop_wait_timeout,
                );
                // Keep all unconfirmed `retiring_spans` (and `counted_failed_epochs >= oldest_unconfirmed_min_epoch`)
                // intact until their stop fence is confirmed + drained!
                reset_phase_for_retry(current_phase, recovery_attempt, retry_after, last_error);
                return true;
            }
            *retry_after = None;
            return false;
        }

        let batch_out = drain_and_process_audio_control_with_stop_fence_timeout(
            audio_ctrl,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            effective_audio_route,
            effective_mic_status,
            recovery_attempt,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
            stop_wait_timeout,
        );
        if matches!(*current_phase, RuntimePhase::Faulted(_)) {
            *retry_after = None;
            return false;
        }
        if batch_out.encoder_failed_handled {
            return false;
        }
        *retry_after = None;
        if matches!(*current_phase, RuntimePhase::Paused(_)) {
            *current_phase = RuntimePhase::Starting;
        }
        true
    } else {
        if !matches!(*current_phase, RuntimePhase::Faulted(_)) {
            *current_phase = RuntimePhase::Paused(if *session_locked {
                PauseReason::SessionLocked
            } else if *system_suspended {
                PauseReason::SystemSuspended
            } else {
                PauseReason::Manual
            });
        }
        false
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApplyConfigRecoveryDecision {
    pub retire_pipeline: bool,
    pub cancel_active_save: bool,
    pub force_rebuild: bool,
    pub request_immediate_idr: bool,
}

/// Handles audio privacy teardown, lossless `AudioControlMailbox` processing, and recovery state
/// transitions for `SupervisorCmd::ApplyConfig`:
/// - NEVER discards drained `EncoderFailed` or `PrivacyRouteChanged` events.
/// - When NOT already in `RuntimePhase::Faulted(_)` (`entered_already_faulted == false`), preserves
///   `recovery_attempt` and unconfirmed retiring audio epochs across live, privacy-tightening, and
///   contract-restart `ApplyConfig` updates, escalating deterministically to `RuntimePhase::Faulted`
///   when `MAX_RECOVERY_ATTEMPTS` is reached.
/// - Resets `recovery_attempt = 0` / exits `Faulted` ONLY when `entered_already_faulted == true`
///   (explicit user `ApplyConfig` to recover from an already-faulted state), after honoring any
///   pending privacy boundary.
#[allow(clippy::too_many_arguments)]
pub fn handle_supervisor_apply_config_audio_and_recovery(
    entered_already_faulted: bool,
    restart_needed: bool,
    privacy_route_changed: bool,
    mix_params_changed: bool,
    unfroze_needs_idr: bool,
    cfg: &FlashClipConfig,
    pinned_exe_stem: Option<&str>,
    manual_paused: bool,
    session_locked: bool,
    system_suspended: bool,
    idle_paused: &mut bool,
    frozen_unfocused_game: &mut Option<String>,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    epoch: &mut u64,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    effective_audio_route: &mut EffectiveAudioRoute,
    effective_mic_status: &mut EffectiveMicStatus,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) -> ApplyConfigRecoveryDecision {
    let mut decision = ApplyConfigRecoveryDecision::default();

    let mut woke_from_idle_pause = false;
    if cfg.idle_minutes == 0 && *idle_paused {
        *idle_paused = false;
        if !manual_paused && !session_locked && !system_suspended {
            ring_buffer.lock().set_paused(false);
            woke_from_idle_pause = true;
        }
    }

    let hard_pause_phase = active_hard_pause_phase(
        manual_paused,
        session_locked,
        system_suspended,
        *idle_paused,
    );
    let is_hard_paused = hard_pause_phase.is_some();

    if entered_already_faulted {
        if privacy_route_changed {
            decision.retire_pipeline = true;
            decision.cancel_active_save = true;
            *frozen_unfocused_game = None;
            let next_route = idle_audio_route_for_mode(cfg.audio_mode, pinned_exe_stem);
            let next_mic = if cfg.audio_mode.has_audio() && cfg.mic_enabled {
                EffectiveMicStatus::Initializing
            } else {
                EffectiveMicStatus::Off
            };
            let _ = execute_privacy_teardown_preserving_control_events(
                audio_ctrl,
                retiring_tracker,
                epoch,
                active_privacy_revision,
                privacy_gate,
                epoch_health_opt,
                effective_audio_route,
                effective_mic_status,
                next_route,
                next_mic,
                recovery_attempt,
                deferred_refresh,
                retry_after,
                current_phase,
                last_error,
                ring_buffer,
                is_hard_paused,
                audio_pkt_rx,
                ui_tx,
                wake,
                stop_wait_timeout,
            );
        } else {
            if mix_params_changed {
                audio_ctrl.send(AudioWorkerCmd::UpdateMixParams {
                    system_gain: cfg.system_gain,
                    mic_gain: cfg.mic_gain,
                    mic_muted: cfg.mic_muted,
                });
            }
            let batch_out = drain_and_process_audio_control_with_stop_fence_timeout(
                audio_ctrl,
                retiring_tracker,
                epoch,
                active_privacy_revision,
                privacy_gate,
                epoch_health_opt,
                effective_audio_route,
                effective_mic_status,
                recovery_attempt,
                retry_after,
                current_phase,
                last_error,
                ring_buffer,
                audio_pkt_rx,
                ui_tx,
                wake,
                stop_wait_timeout,
            );
            decision.retire_pipeline = true;
            decision.cancel_active_save = batch_out.cancel_active_save;
        }

        if *epoch == u64::MAX {
            let mut no_pipe: Option<()> = None;
            let mut rebuild_flag = false;
            fault_on_epoch_exhaustion(
                EPOCH_EXHAUSTED_FAULT_MSG,
                false,
                &mut no_pipe,
                audio_ctrl,
                retiring_tracker,
                *epoch,
                active_privacy_revision,
                privacy_gate,
                epoch_health_opt,
                frozen_unfocused_game,
                &mut rebuild_flag,
                deferred_refresh,
                retry_after,
                current_phase,
                last_error,
                ring_buffer,
                audio_pkt_rx,
                ui_tx,
                wake,
                stop_wait_timeout,
            );
            decision.retire_pipeline = true;
            decision.force_rebuild = false;
            return decision;
        }
        // Keep all unconfirmed `retiring_spans` (and `counted_failed_epochs >= oldest_unconfirmed_min_epoch`)
        // intact until their stop fence is confirmed + drained!
        reset_phase_for_retry(current_phase, recovery_attempt, retry_after, last_error);
        if let Some(paused_phase) = hard_pause_phase {
            *current_phase = paused_phase;
            decision.force_rebuild = false;
        } else {
            decision.force_rebuild = true;
        }
        return decision;
    }

    if privacy_route_changed {
        decision.retire_pipeline = true;
        decision.cancel_active_save = true;
        *frozen_unfocused_game = None;
        let next_route = idle_audio_route_for_mode(cfg.audio_mode, pinned_exe_stem);
        let next_mic = if cfg.audio_mode.has_audio() && cfg.mic_enabled {
            EffectiveMicStatus::Initializing
        } else {
            EffectiveMicStatus::Off
        };
        let cfg_failed = execute_privacy_teardown_preserving_control_events(
            audio_ctrl,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            effective_audio_route,
            effective_mic_status,
            next_route,
            next_mic,
            recovery_attempt,
            deferred_refresh,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            is_hard_paused,
            audio_pkt_rx,
            ui_tx,
            wake,
            stop_wait_timeout,
        );
        if matches!(*current_phase, RuntimePhase::Faulted(_)) {
            *retry_after = None;
            decision.force_rebuild = false;
        } else if let Some(paused_phase) = hard_pause_phase {
            *current_phase = paused_phase;
            decision.force_rebuild = false;
        } else if cfg_failed {
            decision.force_rebuild = false;
        } else {
            *retry_after = None;
            if matches!(*current_phase, RuntimePhase::Paused(_)) {
                *current_phase = RuntimePhase::Starting;
            }
            decision.force_rebuild = true;
        }
        return decision;
    }

    if mix_params_changed {
        audio_ctrl.send(AudioWorkerCmd::UpdateMixParams {
            system_gain: cfg.system_gain,
            mic_gain: cfg.mic_gain,
            mic_muted: cfg.mic_muted,
        });
    }

    let batch_out = drain_and_process_audio_control_with_stop_fence_timeout(
        audio_ctrl,
        retiring_tracker,
        epoch,
        active_privacy_revision,
        privacy_gate,
        epoch_health_opt,
        effective_audio_route,
        effective_mic_status,
        recovery_attempt,
        retry_after,
        current_phase,
        last_error,
        ring_buffer,
        audio_pkt_rx,
        ui_tx,
        wake,
        stop_wait_timeout,
    );
    if batch_out.retire_pipeline {
        decision.retire_pipeline = true;
    }
    if batch_out.cancel_active_save {
        decision.cancel_active_save = true;
    }

    if matches!(*current_phase, RuntimePhase::Faulted(_)) {
        decision.retire_pipeline = true;
        *epoch_health_opt = None;
        *retry_after = None;
        decision.force_rebuild = false;
        return decision;
    }
    if batch_out.encoder_failed_handled {
        decision.retire_pipeline = true;
        *epoch_health_opt = None;
        if let Some(paused_phase) = hard_pause_phase {
            *current_phase = paused_phase;
        }
        decision.force_rebuild = false;
        return decision;
    }

    if restart_needed {
        decision.retire_pipeline = true;
        *epoch_health_opt = None;
        let mut post_restart_failed = false;
        if !batch_out.stop_reset_privacy {
            let post_out = retire_departing_audio_epoch_for_rebuild(
                *epoch,
                audio_ctrl,
                retiring_tracker,
                epoch,
                active_privacy_revision,
                privacy_gate,
                epoch_health_opt,
                effective_audio_route,
                effective_mic_status,
                recovery_attempt,
                retry_after,
                current_phase,
                last_error,
                ring_buffer,
                audio_pkt_rx,
                ui_tx,
                wake,
                stop_wait_timeout,
            );
            if post_out.cancel_active_save {
                decision.cancel_active_save = true;
            }
            post_restart_failed = post_out.encoder_failed_handled;
        }

        if matches!(*current_phase, RuntimePhase::Faulted(_)) {
            *retry_after = None;
            decision.force_rebuild = false;
        } else if let Some(paused_phase) = hard_pause_phase {
            *current_phase = paused_phase;
            decision.force_rebuild = false;
        } else if post_restart_failed {
            decision.force_rebuild = false;
        } else if *epoch == u64::MAX {
            let mut no_pipe: Option<()> = None;
            let mut rebuild_flag = false;
            fault_on_epoch_exhaustion(
                EPOCH_EXHAUSTED_FAULT_MSG,
                false,
                &mut no_pipe,
                audio_ctrl,
                retiring_tracker,
                *epoch,
                active_privacy_revision,
                privacy_gate,
                epoch_health_opt,
                frozen_unfocused_game,
                &mut rebuild_flag,
                deferred_refresh,
                retry_after,
                current_phase,
                last_error,
                ring_buffer,
                audio_pkt_rx,
                ui_tx,
                wake,
                stop_wait_timeout,
            );
            decision.retire_pipeline = true;
            decision.force_rebuild = false;
        } else {
            *retry_after = None;
            if matches!(*current_phase, RuntimePhase::Paused(_)) {
                *current_phase = RuntimePhase::Starting;
            }
            decision.force_rebuild = true;
        }
        return decision;
    }

    if let Some(paused_phase) = hard_pause_phase {
        *current_phase = paused_phase;
        decision.force_rebuild = false;
    } else if woke_from_idle_pause || batch_out.force_rebuild {
        if *epoch == u64::MAX {
            let mut no_pipe: Option<()> = None;
            let mut rebuild_flag = false;
            fault_on_epoch_exhaustion(
                EPOCH_EXHAUSTED_FAULT_MSG,
                false,
                &mut no_pipe,
                audio_ctrl,
                retiring_tracker,
                *epoch,
                active_privacy_revision,
                privacy_gate,
                epoch_health_opt,
                frozen_unfocused_game,
                &mut rebuild_flag,
                deferred_refresh,
                retry_after,
                current_phase,
                last_error,
                ring_buffer,
                audio_pkt_rx,
                ui_tx,
                wake,
                stop_wait_timeout,
            );
            decision.retire_pipeline = true;
            decision.force_rebuild = false;
            return decision;
        }
        if matches!(*current_phase, RuntimePhase::Paused(_)) {
            *current_phase = RuntimePhase::Starting;
        }
        decision.force_rebuild = true;
    } else if unfroze_needs_idr {
        decision.request_immediate_idr = true;
    }

    decision
}

/// Handles `SupervisorCmd::RefreshDisplays`:
/// - Never clears unconfirmed `RetiringEpochSpan`s before fence confirmation + post-confirmation drain.
/// - On `epoch == u64::MAX`, unconditionally tears down active `pipeline` + `audio_ctrl`, clears
///   `force_rebuild = false` and `retry_after = None`, and transitions into sticky `RuntimePhase::Faulted`.
#[allow(clippy::too_many_arguments)]
pub fn handle_supervisor_refresh_displays_command<P: ActiveCapturePipeline>(
    epoch: u64,
    pipeline: &mut Option<P>,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    frozen_unfocused_game: &mut Option<String>,
    force_rebuild: &mut bool,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) {
    if epoch == u64::MAX {
        fault_on_epoch_exhaustion(
            EPOCH_EXHAUSTED_FAULT_MSG,
            false,
            pipeline,
            audio_ctrl,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            frozen_unfocused_game,
            force_rebuild,
            deferred_refresh,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
            stop_wait_timeout,
        );
    } else {
        reset_phase_for_retry(current_phase, recovery_attempt, retry_after, last_error);
        *deferred_refresh =
            DeferredDisplayRefresh::Manual(Instant::now() + DISPLAY_DEBOUNCE_DURATION);
    }
}

/// Handles `SupervisorCmd::PinCurrentGame`:
/// - Never clears unconfirmed `RetiringEpochSpan`s before fence confirmation + post-confirmation drain.
/// - On `epoch == u64::MAX`, unconditionally tears down active `pipeline` + `audio_ctrl`, clears
///   `force_rebuild = false` and `retry_after = None`, and transitions into sticky `RuntimePhase::Faulted`.
#[allow(clippy::too_many_arguments)]
pub fn handle_supervisor_pin_current_game_command<P: ActiveCapturePipeline>(
    epoch: u64,
    monitor_mode: MonitorMode,
    audio_mode: AudioMode,
    game_tracker: &mut ActiveGameTracker,
    active_game_identity: &mut Option<GameIdentity>,
    pipeline: &mut Option<P>,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    frozen_unfocused_game: &mut Option<String>,
    force_rebuild: &mut bool,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) {
    let was_faulted = matches!(
        *current_phase,
        RuntimePhase::Faulted(_) | RuntimePhase::Recovering { .. }
    );
    let pinned_opt = game_tracker.pin_last_seen_or_foreground();
    if pinned_opt.is_some() {
        *active_game_identity = game_tracker
            .last_seen_eligible()
            .filter(|g| g.is_verified())
            .map(|g| g.identity());
    }
    if epoch == u64::MAX {
        fault_on_epoch_exhaustion(
            EPOCH_EXHAUSTED_FAULT_MSG,
            false,
            pipeline,
            audio_ctrl,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            frozen_unfocused_game,
            force_rebuild,
            deferred_refresh,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
            stop_wait_timeout,
        );
        return;
    }
    if pinned_opt.is_some() {
        reset_phase_for_retry(current_phase, recovery_attempt, retry_after, last_error);
        if monitor_mode == MonitorMode::ActiveGame
            || audio_mode == AudioMode::GameOnly
            || was_faulted
        {
            *force_rebuild = true;
        }
    }
}

/// Handles `SupervisorCmd::ClearPinnedGame`:
/// - Never clears unconfirmed `RetiringEpochSpan`s before fence confirmation + post-confirmation drain.
/// - On `epoch == u64::MAX`, unconditionally clears the pin, tears down active `pipeline` + `audio_ctrl`,
///   clears `force_rebuild = false` and `retry_after = None`, and transitions into sticky `RuntimePhase::Faulted`.
#[allow(clippy::too_many_arguments)]
pub fn handle_supervisor_clear_pinned_game_command<P: ActiveCapturePipeline>(
    epoch: u64,
    monitor_mode: MonitorMode,
    audio_mode: AudioMode,
    game_tracker: &mut ActiveGameTracker,
    active_game_identity: &mut Option<GameIdentity>,
    pipeline: &mut Option<P>,
    audio_ctrl: &AudioCaptureController,
    retiring_tracker: &mut RetiringAudioEpochTracker,
    active_privacy_revision: &mut u64,
    privacy_gate: &PrivacyClipboardGate,
    epoch_health_opt: &mut Option<EpochHealthGate>,
    frozen_unfocused_game: &mut Option<String>,
    force_rebuild: &mut bool,
    recovery_attempt: &mut u32,
    deferred_refresh: &mut DeferredDisplayRefresh,
    retry_after: &mut Option<Instant>,
    current_phase: &mut RuntimePhase,
    last_error: &mut Option<String>,
    ring_buffer: &Mutex<ReplayRingBuffer>,
    audio_pkt_rx: &Receiver<AudioPacketMsg>,
    ui_tx: &Sender<UiEvent>,
    wake: Option<&UiWakeHandle>,
    stop_wait_timeout: Duration,
) {
    if epoch == u64::MAX {
        let _ = game_tracker.clear_pin();
        *active_game_identity = None;
        fault_on_epoch_exhaustion(
            EPOCH_EXHAUSTED_FAULT_MSG,
            false,
            pipeline,
            audio_ctrl,
            retiring_tracker,
            epoch,
            active_privacy_revision,
            privacy_gate,
            epoch_health_opt,
            frozen_unfocused_game,
            force_rebuild,
            deferred_refresh,
            retry_after,
            current_phase,
            last_error,
            ring_buffer,
            audio_pkt_rx,
            ui_tx,
            wake,
            stop_wait_timeout,
        );
        return;
    }
    if apply_clear_pinned_game(
        monitor_mode,
        audio_mode,
        game_tracker,
        active_game_identity,
        frozen_unfocused_game,
        current_phase,
        recovery_attempt,
        retry_after,
        last_error,
        ring_buffer,
    ) {
        *force_rebuild = true;
    }
}

/// Drains `TrimWindow` close/cancel/request events strictly BEFORE `UiEvent::SaveCompleted` outcomes are processed
/// in the STA turn, synchronously recording any cancelled `job_id` in `cancelled_jobs` and forwarding `CancelJob`.
pub fn drain_trim_ui_events<FCancel, FSubmit>(
    trim_ev_rx: &Receiver<crate::trim::TrimUiEvent>,
    trim_win: &mut Option<crate::trim::TrimWindow>,
    cancelled_jobs: &CancelledJobTracker,
    ui_locked_or_suspended: bool,
    mut on_cancel_job: FCancel,
    mut on_submit_trim: FSubmit,
) where
    FCancel: FnMut(u64),
    FSubmit: FnMut(u64, PathBuf, i64, i64),
{
    while let Ok(tev) = trim_ev_rx.try_recv() {
        match tev {
            crate::trim::TrimUiEvent::WindowClosed { cancelled_job_id } => {
                if let Some(job_id) = cancelled_job_id {
                    cancelled_jobs.record_cancelled(job_id);
                    on_cancel_job(job_id);
                }
                *trim_win = None;
            }
            crate::trim::TrimUiEvent::CancelTrim { job_id } => {
                cancelled_jobs.record_cancelled(job_id);
                on_cancel_job(job_id);
            }
            crate::trim::TrimUiEvent::RequestTrim {
                job_id,
                source_path,
                in_hns,
                out_hns,
            } => {
                if ui_locked_or_suspended {
                    if let Some(tw) = trim_win.as_ref() {
                        let _ = tw.notify_job_finished(
                            job_id,
                            "Trim rejected while workstation is locked or suspended.",
                        );
                    }
                    continue;
                }
                on_submit_trim(job_id, source_path, in_hns, out_hns);
            }
        }
    }
}

/// Certifies whether a completed `QuickDiscord` or `TrimDiscord` export is permitted to auto-copy to the clipboard.
/// Rejects any outcome whose `job_id` was cancelled (including a close/cancel processed in the exact same STA turn!),
/// any outcome arriving while locked or suspended, or any outcome whose `privacy_revision` is stale.
#[inline]
pub fn admits_outcome_auto_clipboard_copy(
    outcome: &SaveOutcome,
    cancelled_jobs: &CancelledJobTracker,
    privacy_gate: &PrivacyClipboardGate,
    ui_session_locked: bool,
    ui_system_suspended: bool,
) -> bool {
    matches!(outcome.kind, SaveKind::QuickDiscord | SaveKind::TrimDiscord)
        && !ui_session_locked
        && !ui_system_suspended
        && !cancelled_jobs.is_cancelled(outcome.job_id)
        && privacy_gate.admits_clipboard_copy(outcome.privacy_revision)
}

/// Computes the explicit idle/waiting audio route label when no capture pipeline is active.
pub fn idle_audio_route_for_mode(
    audio_mode: AudioMode,
    pinned_exe_stem: Option<&str>,
) -> EffectiveAudioRoute {
    match audio_mode {
        AudioMode::VideoOnly => EffectiveAudioRoute::VideoOnly,
        AudioMode::GameOnly => match pinned_exe_stem.map(str::trim).filter(|s| !s.is_empty()) {
            Some(pin) => EffectiveAudioRoute::WaitingForPinnedGame {
                pinned_stem: pin.to_string(),
            },
            None => EffectiveAudioRoute::WaitingForGameAudio,
        },
        AudioMode::ExcludeDiscord | AudioMode::IncludeAll => EffectiveAudioRoute::Initializing,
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
    privacy_gate: PrivacyClipboardGate,
    stop_flag: Arc<AtomicBool>,
    ui_tx: Sender<UiEvent>,
    wake: Option<UiWakeHandle>,
) {
    let mut epoch: u64 = 1;
    let mut active_privacy_revision: u64 = privacy_gate.current_revision();
    ring_buffer
        .lock()
        .set_privacy_revision(active_privacy_revision);

    let mut manual_paused = false;
    let mut session_locked = false;
    let mut system_suspended = false;
    let mut idle_paused = false;
    let mut frozen_unfocused_game: Option<String> = None;
    let mut active_game_identity: Option<GameIdentity> = None;

    let mut displays = enumerate_displays();
    let _ = ui_tx.try_send(UiEvent::DisplaysUpdated(displays.clone()));

    let mut game_tracker = ActiveGameTracker::new();
    let (audio_pkt_tx, audio_pkt_rx) = bounded::<AudioPacketMsg>(256);
    let mut audio_ctrl =
        AudioCaptureController::spawn_with_wake(audio_pkt_tx, cmd_wake_event.clone());
    let mut save_worker = SaveWorker::spawn(ui_tx.clone(), wake);
    let mut manual_recorder = ManualRecorderWorker::spawn(ui_tx.clone(), wake);
    let mut recording_wanted = false;
    let mut recording_session_announced = false;
    let mut recorder_bound_epoch: u64 = 0;
    let mut recorder_sent_audio_format = false;
    let mut recorder_sent_seq_hdr = false;

    let waitable_timer = create_high_res_timer();

    let mut pipeline_opt: Option<LivePipeline> = None;
    let mut epoch_health_opt: Option<EpochHealthGate> = None;
    let mut retiring_audio_tracker = RetiringAudioEpochTracker::new();
    let mut current_phase = RuntimePhase::Starting;
    let mut effective_audio_route =
        idle_audio_route_for_mode(cfg.audio_mode, game_tracker.pinned_exe_stem());
    let mut effective_mic_status = if cfg.audio_mode.has_audio() && cfg.mic_enabled {
        EffectiveMicStatus::Initializing
    } else {
        EffectiveMicStatus::Off
    };
    let mut last_error: Option<String> = None;
    let mut recovery_attempt: u32 = 0;
    let mut retry_after: Option<Instant> = None;
    let mut deferred_refresh = DeferredDisplayRefresh::None;
    let mut last_color_check = Instant::now();
    let mut last_game_poll = Instant::now() - Duration::from_secs(1);
    let mut last_idle_check = Instant::now();
    let mut last_mem_check = Instant::now();
    let mut last_ui_status_push = Instant::now() - Duration::from_secs(2);
    let mut latest_applied_revision: u64 = 0;

    while !stop_flag.load(Ordering::Acquire) {
        // 1. Drain supervisor commands strictly in FIFO order so `ApplyConfig` / `SessionLocked`
        // privacy transitions synchronously bump the epoch and flush pre-change audio BEFORE any subsequent `Save`!
        let mut force_rebuild = false;

        // Sync ONLY if the background manual recorder explicitly auto-stopped this exact session
        // (e.g. disk full / unrecoverable I/O error)—never falsely disarming during async startup or rapid toggle!
        if recording_wanted
            && recorder_bound_epoch != 0
            && manual_recorder.was_current_session_auto_stopped()
        {
            recording_wanted = false;
            recording_session_announced = false;
            recorder_bound_epoch = 0;
            recorder_sent_audio_format = false;
            recorder_sent_seq_hdr = false;
            last_ui_status_push = Instant::now() - Duration::from_secs(2);
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                SupervisorCmd::Stop => {
                    stop_flag.store(true, Ordering::Release);
                    break;
                }
                SupervisorCmd::ApplyConfig { revision, config } => {
                    if revision < latest_applied_revision {
                        continue;
                    }
                    latest_applied_revision = revision;
                    let new_cfg = *config;

                    let old_mode = cfg.monitor_mode;
                    let restart_needed = capture_contract_changed(&cfg, &new_cfg);
                    let privacy_route_changed = cfg.requires_audio_privacy_flush(&new_cfg);
                    let mix_params_changed = (cfg.system_gain - new_cfg.system_gain).abs() > 1e-5
                        || (cfg.mic_gain - new_cfg.mic_gain).abs() > 1e-5
                        || cfg.mic_muted != new_cfg.mic_muted;
                    let entered_already_faulted = matches!(current_phase, RuntimePhase::Faulted(_));
                    cfg = new_cfg;

                    let unfroze_needs_idr = reconcile_monitor_mode_transition(
                        old_mode,
                        cfg.monitor_mode,
                        restart_needed,
                        &mut frozen_unfocused_game,
                        &mut current_phase,
                        &mut game_tracker,
                        &ring_buffer,
                    );
                    if game_tracker.accepted_game().is_some_and(|g| {
                        !is_exe_eligible_for_policy(
                            &g.exe_stem,
                            game_tracker.pinned_exe_stem(),
                            &cfg.game_exes,
                        )
                    }) {
                        game_tracker.clear_accepted();
                    }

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

                    if (privacy_route_changed || restart_needed || entered_already_faulted)
                        && let Some(p) = pipeline_opt.take()
                    {
                        p.retire();
                    }

                    let cfg_decision = handle_supervisor_apply_config_audio_and_recovery(
                        entered_already_faulted,
                        restart_needed,
                        privacy_route_changed,
                        mix_params_changed,
                        unfroze_needs_idr,
                        &cfg,
                        game_tracker.pinned_exe_stem(),
                        manual_paused,
                        session_locked,
                        system_suspended,
                        &mut idle_paused,
                        &mut frozen_unfocused_game,
                        &audio_ctrl,
                        &mut retiring_audio_tracker,
                        &mut epoch,
                        &mut active_privacy_revision,
                        &privacy_gate,
                        &mut epoch_health_opt,
                        &mut effective_audio_route,
                        &mut effective_mic_status,
                        &mut recovery_attempt,
                        &mut deferred_refresh,
                        &mut retry_after,
                        &mut current_phase,
                        &mut last_error,
                        &ring_buffer,
                        &audio_pkt_rx,
                        &ui_tx,
                        wake.as_ref(),
                        Duration::from_millis(250),
                    );
                    if cfg_decision.retire_pipeline
                        && let Some(p) = pipeline_opt.take()
                    {
                        p.retire();
                    }
                    if cfg_decision.cancel_active_save {
                        save_worker.request_cancel_active();
                    }
                    if cfg_decision.force_rebuild {
                        force_rebuild = true;
                    } else if matches!(
                        current_phase,
                        RuntimePhase::Faulted(_)
                            | RuntimePhase::Paused(_)
                            | RuntimePhase::Recovering { .. }
                    ) {
                        force_rebuild = false;
                    } else if cfg_decision.request_immediate_idr
                        && let Some(ref mut pipe) = pipeline_opt
                    {
                        pipe.request_immediate_idr();
                    }
                }
                SupervisorCmd::DisplayTopologyChanged => {
                    // Automatic OS `WM_DISPLAYCHANGE`: debounce topology check WITHOUT resetting `recovery_attempt`
                    // or clearing `RuntimePhase::Faulted`!
                    deferred_refresh.debounce_topology_change();
                }
                SupervisorCmd::RefreshDisplays => {
                    handle_supervisor_refresh_displays_command(
                        epoch,
                        &mut pipeline_opt,
                        &audio_ctrl,
                        &mut retiring_audio_tracker,
                        &mut active_privacy_revision,
                        &privacy_gate,
                        &mut epoch_health_opt,
                        &mut frozen_unfocused_game,
                        &mut force_rebuild,
                        &mut recovery_attempt,
                        &mut deferred_refresh,
                        &mut retry_after,
                        &mut current_phase,
                        &mut last_error,
                        &ring_buffer,
                        &audio_pkt_rx,
                        &ui_tx,
                        wake.as_ref(),
                        Duration::from_millis(250),
                    );
                }
                SupervisorCmd::Pause(reason) => {
                    // If manual direct-to-disk recording is active, flush & finalize it cleanly BEFORE
                    // entering hard pause / lock / sleep so pre-pause footage is saved intact and zero post-pause frames record:
                    if recording_wanted || manual_recorder.is_active() {
                        if let Some(ref mut pipe) = pipeline_opt
                            && let Ok(mut ready) = pipe.video_encoder.poll_ready_packets()
                        {
                            if let Some(tail) = pipe.video_encoder.flush_pending_tail() {
                                ready.push(tail);
                            }
                            let mut keep = true;
                            ingest_encoded_video_packets(
                                pipe,
                                ready,
                                &ring_buffer,
                                &mut current_phase,
                                epoch_health_opt.as_mut(),
                                Some(&manual_recorder),
                                &mut recorder_sent_seq_hdr,
                                &mut keep,
                            );
                        }
                        recording_wanted = false;
                        recording_session_announced = false;
                        recorder_bound_epoch = 0;
                        recorder_sent_audio_format = false;
                        recorder_sent_seq_hdr = false;
                        manual_recorder.send(RecorderWorkerCmd::FinalizeStop {
                            play_chime: false,
                            reason: Some("Recording saved & stopped on pause".to_string()),
                        });
                    }
                    // Privacy rule (UPGRADE_PLAN.md §2.2 line 97): lock, suspend, AND manual privacy pause
                    // immediately close capture resources, bump epoch + `privacy_revision`, cancel active exports,
                    // and purge buffered private RAM history — while processing all drained `EncoderFailed` events!
                    if let Some(p) = pipeline_opt.take() {
                        p.retire();
                    }
                    save_worker.request_cancel_active();
                    force_rebuild = false;
                    handle_supervisor_pause_command(
                        reason,
                        &cfg,
                        game_tracker.pinned_exe_stem(),
                        &mut manual_paused,
                        &mut session_locked,
                        &mut system_suspended,
                        &mut frozen_unfocused_game,
                        &audio_ctrl,
                        &mut retiring_audio_tracker,
                        &mut epoch,
                        &mut active_privacy_revision,
                        &privacy_gate,
                        &mut epoch_health_opt,
                        &mut effective_audio_route,
                        &mut effective_mic_status,
                        &mut recovery_attempt,
                        &mut deferred_refresh,
                        &mut retry_after,
                        &mut current_phase,
                        &mut last_error,
                        &ring_buffer,
                        &audio_pkt_rx,
                        &ui_tx,
                        wake.as_ref(),
                        Duration::from_millis(250),
                    );
                }
                SupervisorCmd::Resume(reason) => {
                    let was_all_paused_before = manual_paused || session_locked || system_suspended;
                    let should_rebuild = handle_supervisor_resume_command(
                        reason,
                        &mut manual_paused,
                        &mut session_locked,
                        &mut system_suspended,
                        &mut idle_paused,
                        &audio_ctrl,
                        &mut retiring_audio_tracker,
                        &mut epoch,
                        &mut active_privacy_revision,
                        &privacy_gate,
                        &mut epoch_health_opt,
                        &mut effective_audio_route,
                        &mut effective_mic_status,
                        &mut recovery_attempt,
                        &mut deferred_refresh,
                        &mut retry_after,
                        &mut current_phase,
                        &mut last_error,
                        &ring_buffer,
                        &audio_pkt_rx,
                        &ui_tx,
                        wake.as_ref(),
                        Duration::from_millis(250),
                    );
                    if was_all_paused_before
                        && !manual_paused
                        && !session_locked
                        && !system_suspended
                    {
                        displays = enumerate_displays();
                        let _ = ui_tx.try_send(UiEvent::DisplaysUpdated(displays.clone()));
                    }
                    if should_rebuild {
                        force_rebuild = true;
                    } else if matches!(
                        current_phase,
                        RuntimePhase::Faulted(_)
                            | RuntimePhase::Paused(_)
                            | RuntimePhase::Recovering { .. }
                    ) {
                        force_rebuild = false;
                    }
                }
                SupervisorCmd::PinCurrentGame => {
                    handle_supervisor_pin_current_game_command(
                        epoch,
                        cfg.monitor_mode,
                        cfg.audio_mode,
                        &mut game_tracker,
                        &mut active_game_identity,
                        &mut pipeline_opt,
                        &audio_ctrl,
                        &mut retiring_audio_tracker,
                        &mut active_privacy_revision,
                        &privacy_gate,
                        &mut epoch_health_opt,
                        &mut frozen_unfocused_game,
                        &mut force_rebuild,
                        &mut recovery_attempt,
                        &mut deferred_refresh,
                        &mut retry_after,
                        &mut current_phase,
                        &mut last_error,
                        &ring_buffer,
                        &audio_pkt_rx,
                        &ui_tx,
                        wake.as_ref(),
                        Duration::from_millis(250),
                    );
                }
                SupervisorCmd::ClearPinnedGame => {
                    handle_supervisor_clear_pinned_game_command(
                        epoch,
                        cfg.monitor_mode,
                        cfg.audio_mode,
                        &mut game_tracker,
                        &mut active_game_identity,
                        &mut pipeline_opt,
                        &audio_ctrl,
                        &mut retiring_audio_tracker,
                        &mut active_privacy_revision,
                        &privacy_gate,
                        &mut epoch_health_opt,
                        &mut frozen_unfocused_game,
                        &mut force_rebuild,
                        &mut recovery_attempt,
                        &mut deferred_refresh,
                        &mut retry_after,
                        &mut current_phase,
                        &mut last_error,
                        &ring_buffer,
                        &audio_pkt_rx,
                        &ui_tx,
                        wake.as_ref(),
                        Duration::from_millis(250),
                    );
                }
                SupervisorCmd::SetMicMuted(muted) => {
                    let tightened = !cfg.mic_muted && muted;
                    cfg.mic_muted = muted;
                    audio_ctrl.send(AudioWorkerCmd::UpdateMixParams {
                        system_gain: cfg.system_gain,
                        mic_gain: cfg.mic_gain,
                        mic_muted: muted,
                    });
                    if tightened {
                        // Muting the microphone (`false -> true`) tightens privacy: bump `privacy_revision`,
                        // flush pre-mute buffered audio in FIFO order, and process all drained `EncoderFailed` events!
                        if let Some(p) = pipeline_opt.take() {
                            p.retire();
                        }
                        save_worker.request_cancel_active();
                        frozen_unfocused_game = None;
                        let hard_pause_phase = active_hard_pause_phase(
                            manual_paused,
                            session_locked,
                            system_suspended,
                            idle_paused,
                        );
                        let is_hard_paused = hard_pause_phase.is_some();
                        let next_route = idle_audio_route_for_mode(
                            cfg.audio_mode,
                            game_tracker.pinned_exe_stem(),
                        );
                        let next_mic = if cfg.audio_mode.has_audio() && cfg.mic_enabled {
                            EffectiveMicStatus::Initializing
                        } else {
                            EffectiveMicStatus::Off
                        };
                        let mute_failed = execute_privacy_teardown_preserving_control_events(
                            &audio_ctrl,
                            &mut retiring_audio_tracker,
                            &mut epoch,
                            &mut active_privacy_revision,
                            &privacy_gate,
                            &mut epoch_health_opt,
                            &mut effective_audio_route,
                            &mut effective_mic_status,
                            next_route,
                            next_mic,
                            &mut recovery_attempt,
                            &mut deferred_refresh,
                            &mut retry_after,
                            &mut current_phase,
                            &mut last_error,
                            &ring_buffer,
                            is_hard_paused,
                            &audio_pkt_rx,
                            &ui_tx,
                            wake.as_ref(),
                            Duration::from_millis(250),
                        );
                        if matches!(current_phase, RuntimePhase::Faulted(_)) {
                            retry_after = None;
                            force_rebuild = false;
                        } else if let Some(paused_phase) = hard_pause_phase {
                            current_phase = paused_phase;
                            force_rebuild = false;
                        } else {
                            force_rebuild = !mute_failed;
                        }
                    }
                }
                SupervisorCmd::CancelActiveSave => {
                    save_worker.request_cancel_active();
                }
                SupervisorCmd::CancelJob { job_id } => {
                    save_worker.request_cancel_job(job_id);
                }
                SupervisorCmd::ToggleRecording | SupervisorCmd::SetRecording(_) => {
                    let target_on = match cmd {
                        SupervisorCmd::ToggleRecording => !recording_wanted,
                        SupervisorCmd::SetRecording(v) => v,
                        _ => unreachable!(),
                    };
                    if target_on {
                        let hard_paused =
                            manual_paused || session_locked || system_suspended || idle_paused;
                        if hard_paused || matches!(current_phase, RuntimePhase::Faulted(_)) {
                            let _ = ui_tx.try_send(UiEvent::RecordingRejected {
                                reason: "Cannot start recording while capture is paused or faulted"
                                    .to_string(),
                            });
                            if let Some(ref w) = wake {
                                w.wake();
                            }
                        } else if !recording_wanted {
                            recording_wanted = true;
                            recording_session_announced = false;
                            recorder_bound_epoch = 0;
                            recorder_sent_audio_format = false;
                            recorder_sent_seq_hdr = false;
                            if let Some(ref mut pipe) = pipeline_opt {
                                arm_manual_recorder_for_epoch(
                                    pipe,
                                    &cfg,
                                    &ring_buffer,
                                    &effective_audio_route,
                                    &manual_recorder,
                                    &mut recorder_bound_epoch,
                                    &mut recorder_sent_audio_format,
                                    &mut recorder_sent_seq_hdr,
                                    true,
                                );
                                recording_session_announced = true;
                            }
                            last_ui_status_push = Instant::now() - Duration::from_secs(2);
                        }
                    } else if recording_wanted || manual_recorder.is_active() {
                        if let Some(ref mut pipe) = pipeline_opt
                            && let Ok(mut ready) = pipe.video_encoder.poll_ready_packets()
                        {
                            if let Some(tail) = pipe.video_encoder.flush_pending_tail() {
                                ready.push(tail);
                            }
                            let mut keep = true;
                            ingest_encoded_video_packets(
                                pipe,
                                ready,
                                &ring_buffer,
                                &mut current_phase,
                                epoch_health_opt.as_mut(),
                                Some(&manual_recorder),
                                &mut recorder_sent_seq_hdr,
                                &mut keep,
                            );
                        }
                        recording_wanted = false;
                        recording_session_announced = false;
                        recorder_bound_epoch = 0;
                        recorder_sent_audio_format = false;
                        recorder_sent_seq_hdr = false;
                        let allow_chime =
                            cfg.play_sound && !effective_audio_route.would_capture_own_chime();
                        manual_recorder.send(RecorderWorkerCmd::FinalizeStop {
                            play_chime: allow_chime,
                            reason: None,
                        });
                        last_ui_status_push = Instant::now() - Duration::from_secs(2);
                    }
                }
                SupervisorCmd::SubmitTrim {
                    job_id,
                    source_path,
                    trim_start_hns,
                    trim_end_hns,
                    clipboard_seq,
                    privacy_revision,
                } => {
                    if session_locked || system_suspended {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedEmpty {
                            job_id,
                            kind: SaveKind::TrimDiscord,
                            reason: "Trim rejected while workstation is locked or suspended"
                                .to_string(),
                        });
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        continue;
                    }
                    if save_worker.is_busy() {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedBusy {
                            job_id,
                            kind: SaveKind::TrimDiscord,
                        });
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        continue;
                    }
                    let effective_trim_privacy_rev = if privacy_revision != 0
                        && privacy_revision == active_privacy_revision
                        && active_privacy_revision == privacy_gate.current_revision()
                    {
                        privacy_revision
                    } else {
                        0
                    };
                    let allow_chime =
                        cfg.play_sound && !effective_audio_route.would_capture_own_chime();

                    let trim_job = TrimExportJob {
                        source_path,
                        trim_start_hns,
                        trim_end_hns,
                        output_root: cfg.output_dir.clone(),
                        privacy_revision: effective_trim_privacy_rev,
                        clipboard_seq,
                        play_chime_on_success: allow_chime,
                    };
                    if !save_worker.try_submit_trim_with_id(job_id, trim_job) {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedBusy {
                            job_id,
                            kind: SaveKind::TrimDiscord,
                        });
                    }
                    if let Some(ref w) = wake {
                        w.wake();
                    }
                }
                SupervisorCmd::Save {
                    job_id,
                    kind,
                    pressed_qpc_hns,
                    clipboard_seq,
                    privacy_revision,
                } => {
                    if manual_paused || session_locked || system_suspended {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedEmpty {
                            job_id,
                            kind,
                            reason: "Capture is paused (replay history cleared for privacy)"
                                .to_string(),
                        });
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        continue;
                    }
                    if save_worker.is_busy() {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedBusy { job_id, kind });
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        continue;
                    }

                    // Flush the 1-frame duration-resolver tail packet into BOTH the ring and any active manual recording:
                    if let Some(ref mut pipe) = pipeline_opt
                        && let Ok(mut ready) = pipe.video_encoder.poll_ready_packets()
                    {
                        if let Some(tail_pkt) = pipe.video_encoder.flush_pending_tail() {
                            ready.push(tail_pkt);
                        }
                        let rec_tap = (recording_wanted && recorder_bound_epoch == pipe.epoch)
                            .then_some(&manual_recorder);
                        let mut keep = true;
                        ingest_encoded_video_packets(
                            pipe,
                            ready,
                            &ring_buffer,
                            &mut current_phase,
                            epoch_health_opt.as_mut(),
                            rec_tap,
                            &mut recorder_sent_seq_hdr,
                            &mut keep,
                        );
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
                            SaveKind::TrimDiscord => None,
                        }
                    };

                    let Some(snapshot) = snap_opt else {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedEmpty {
                            job_id,
                            kind,
                            reason: "No IDR keyframe replay buffered yet".to_string(),
                        });
                        if let Some(ref w) = wake {
                            w.wake();
                        }
                        continue;
                    };

                    // Compute effective privacy stamp strictly from the snapshot's actual recorded video/audio blocks
                    // AND suppress auto-copy (`0`) if a UI privacy tightening has already bumped `privacy_gate` ahead of `active_privacy_revision`:
                    let pending_privacy_tightening =
                        privacy_gate.current_revision() > active_privacy_revision;
                    let effective_clip_privacy_rev = snapshot
                        .effective_privacy_stamp(privacy_revision, pending_privacy_tightening);

                    // Suppress confirmation chime when default endpoint loopback would record it into the live ring!
                    let allow_chime =
                        cfg.play_sound && !effective_audio_route.would_capture_own_chime();

                    let job = SaveJob {
                        kind,
                        privacy_revision: effective_clip_privacy_rev,
                        snapshot,
                        output_root: cfg.output_dir.clone(),
                        clipboard_seq,
                        play_chime_on_success: allow_chime,
                    };

                    if !save_worker.try_submit_with_id(job_id, job) {
                        let _ = ui_tx.try_send(UiEvent::SaveRejectedBusy { job_id, kind });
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

        // 2. Debounced display topology refresh (`WM_DISPLAYCHANGE` vs manual `RefreshDisplays`):
        // Windows can change Advanced Color or SDR white without a resolution broadcast.
        if pipeline_opt.is_some()
            && last_color_check.elapsed() >= Duration::from_secs(5)
            && deferred_refresh == DeferredDisplayRefresh::None
        {
            deferred_refresh = DeferredDisplayRefresh::Automatic(Instant::now());
        }
        if let Some(user_refresh) = deferred_refresh.take_due(Instant::now(), &current_phase) {
            last_color_check = Instant::now();
            let fresh_displays = enumerate_displays();
            let active_disp_ref = pipeline_opt.as_ref().map(|p| &p.display);

            let outcome = reconcile_display_refresh(
                user_refresh,
                &mut displays,
                fresh_displays,
                active_disp_ref,
                &mut current_phase,
                &mut recovery_attempt,
                &mut retry_after,
                &mut last_error,
            );

            if user_refresh || outcome.topology_changed {
                let _ = ui_tx.try_send(UiEvent::DisplaysUpdated(displays.clone()));
                if let Some(ref w) = wake {
                    w.wake();
                }
            }
            if outcome.force_rebuild {
                force_rebuild = true;
            }
        }

        // 3a. Drain lossless decoupled audio control/status transitions FIRST against a snapshotted `batch_epoch`,
        // fence outgoing audio teardown when stopping streams, and re-drain post-stop so any `EncoderFailed`
        // emitted by `prev_epoch` before thread stop completes still increments `recovery_attempt` / escalates to `Faulted`:
        let batch_out = drain_and_process_audio_control_with_stop_fence(
            &audio_ctrl,
            &mut retiring_audio_tracker,
            &mut epoch,
            &mut active_privacy_revision,
            &privacy_gate,
            &mut epoch_health_opt,
            &mut effective_audio_route,
            &mut effective_mic_status,
            &mut recovery_attempt,
            &mut retry_after,
            &mut current_phase,
            &mut last_error,
            &ring_buffer,
            &audio_pkt_rx,
            &ui_tx,
            wake.as_ref(),
        );
        if batch_out.retire_pipeline
            && let Some(p) = pipeline_opt.take()
        {
            p.retire();
        }
        if batch_out.stop_audio_stream {
            let stop_out = retire_departing_audio_epoch_for_rebuild(
                epoch,
                &audio_ctrl,
                &mut retiring_audio_tracker,
                &mut epoch,
                &mut active_privacy_revision,
                &privacy_gate,
                &mut epoch_health_opt,
                &mut effective_audio_route,
                &mut effective_mic_status,
                &mut recovery_attempt,
                &mut retry_after,
                &mut current_phase,
                &mut last_error,
                &ring_buffer,
                &audio_pkt_rx,
                &ui_tx,
                wake.as_ref(),
                Duration::from_millis(250),
            );
            if stop_out.cancel_active_save {
                save_worker.request_cancel_active();
            }
        }
        if batch_out.cancel_active_save {
            save_worker.request_cancel_active();
        }
        if batch_out.encoder_failed_handled {
            force_rebuild = false;
            if let Some(paused_phase) = active_hard_pause_phase(
                manual_paused,
                session_locked,
                system_suspended,
                idle_paused,
            ) && !matches!(current_phase, RuntimePhase::Faulted(_))
            {
                current_phase = paused_phase;
            }
        } else if batch_out.force_rebuild {
            force_rebuild = true;
        }

        // Propagate newly resolved audio format (or muted no-track audio state) to an active manual recording segment:
        if recording_wanted && recorder_bound_epoch == epoch && !recorder_sent_audio_format {
            let live_acfg = ring_buffer.lock().audio_config().cloned();
            if let Some(acfg) = live_acfg {
                manual_recorder.send(RecorderWorkerCmd::UpdateAudioFormat {
                    epoch,
                    audio_cfg: Some(acfg),
                });
                recorder_sent_audio_format = true;
            } else if !cfg.audio_mode.has_audio()
                || !effective_audio_route.requires_live_aac_packets_for_health()
            {
                manual_recorder.send(RecorderWorkerCmd::UpdateAudioFormat {
                    epoch,
                    audio_cfg: None,
                });
                recorder_sent_audio_format = true;
            }
        }

        // 3b. Drain compressed AAC data packets from the bounded packet queue (filtering strictly by active `epoch` and never ingesting while `Faulted`):
        while let Ok(pkt_msg) = audio_pkt_rx.try_recv() {
            if !matches!(current_phase, RuntimePhase::Faulted(_)) && pkt_msg.epoch == epoch {
                let in_focus_grace = pipeline_opt
                    .as_ref()
                    .is_some_and(|p| p.focus_grace_started.is_some());
                if recording_wanted && recorder_bound_epoch == pkt_msg.epoch && !in_focus_grace {
                    manual_recorder.send(RecorderWorkerCmd::AudioPacket {
                        epoch: pkt_msg.epoch,
                        packet: pkt_msg.packet.clone(),
                    });
                }
                if ring_buffer
                    .lock()
                    .push_audio_packet_epoch(pkt_msg.epoch, pkt_msg.packet)
                    && let Some(ref mut h) = epoch_health_opt
                {
                    h.on_audio_packet(pkt_msg.epoch, Instant::now());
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

        // 5. Periodic 4 Hz foreground game tracker poll (updates game attribution + same-monitor game/audio switching):
        if last_game_poll.elapsed() >= Duration::from_millis(250) {
            last_game_poll = Instant::now();
            let now_inst = Instant::now();
            let sample = if let Some(fg_game) = game_tracker.refresh_last_seen_foreground() {
                ForegroundFocusSample::EligibleGame(fg_game)
            } else if crate::config::is_transient_shell_or_self_foreground() {
                ForegroundFocusSample::TransientShellOrSelf
            } else {
                ForegroundFocusSample::NonGameDesktopApp
            };

            let active_mon = pipeline_opt.as_ref().map(|p| p.display.hmonitor_raw);
            let is_hard_paused = manual_paused || session_locked || system_suspended;
            let decision = reconcile_foreground_game_poll(
                cfg.monitor_mode,
                cfg.audio_mode,
                &cfg.game_exes,
                now_inst,
                sample,
                active_mon,
                is_hard_paused,
                &mut active_game_identity,
                &mut frozen_unfocused_game,
                &mut game_tracker,
                &ring_buffer,
            );

            if decision.rebuild_epoch {
                force_rebuild = true;
            } else if let Some(ref mut pipe) = pipeline_opt {
                if decision.unfreeze_same_monitor_active_game {
                    pipe.bound_game = active_game_identity.clone();
                    if pipe.focus_grace_started.take().is_some() {
                        let paused_delta = pipe.timeline.end_pause(qpc_now_hns());
                        ring_buffer.lock().unfreeze_requiring_idr();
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
                if decision.request_keyframe {
                    pipe.request_immediate_idr();
                }
            }
        }

        // 5b. Periodic 1-second optional idle auto-pause check (wrap-safe `GetLastInputInfo`, vetoed ONLY by active live game; NEVER overwrites `Faulted`):
        if last_idle_check.elapsed() >= Duration::from_secs(1) {
            last_idle_check = Instant::now();
            let hard_paused = manual_paused || session_locked || system_suspended;
            let is_faulted = matches!(current_phase, RuntimePhase::Faulted(_));
            let in_focus_grace = pipeline_opt
                .as_ref()
                .is_some_and(|p| p.focus_grace_started.is_some());
            let eligible_game_active = is_eligible_game_vetoing_idle(
                &mut active_game_identity,
                game_tracker.accepted_game(),
                &frozen_unfocused_game,
                in_focus_grace,
                is_process_still_alive_with_creation_time,
            );
            if let Some(idle_ms) = query_system_idle_ms() {
                match evaluate_idle_auto_pause_for_phase(
                    cfg.idle_minutes,
                    idle_ms,
                    idle_paused,
                    hard_paused,
                    is_faulted,
                    eligible_game_active,
                ) {
                    IdleTransition::EnterIdlePause => {
                        if recording_wanted || manual_recorder.is_active() {
                            recording_wanted = false;
                            recording_session_announced = false;
                            recorder_bound_epoch = 0;
                            recorder_sent_audio_format = false;
                            manual_recorder.send(RecorderWorkerCmd::FinalizeStop {
                                play_chime: false,
                                reason: Some("Recording saved & stopped on idle pause".to_string()),
                            });
                        }
                        idle_paused = true;
                        frozen_unfocused_game = None;
                        let departing_ep = pipeline_opt.as_ref().map(|p| p.epoch).unwrap_or(epoch);
                        if let Some(p) = pipeline_opt.take() {
                            p.retire();
                        }
                        epoch_health_opt = None;
                        let idle_stop_out = retire_departing_audio_epoch_for_rebuild(
                            departing_ep,
                            &audio_ctrl,
                            &mut retiring_audio_tracker,
                            &mut epoch,
                            &mut active_privacy_revision,
                            &privacy_gate,
                            &mut epoch_health_opt,
                            &mut effective_audio_route,
                            &mut effective_mic_status,
                            &mut recovery_attempt,
                            &mut retry_after,
                            &mut current_phase,
                            &mut last_error,
                            &ring_buffer,
                            &audio_pkt_rx,
                            &ui_tx,
                            wake.as_ref(),
                            Duration::from_millis(250),
                        );
                        if idle_stop_out.cancel_active_save {
                            save_worker.request_cancel_active();
                        }
                        ring_buffer.lock().set_paused(true);
                        if matches!(current_phase, RuntimePhase::Faulted(_)) {
                            retry_after = None;
                        } else {
                            current_phase = RuntimePhase::Paused(PauseReason::IdleTimeout);
                        }
                    }
                    IdleTransition::ExitIdlePause => {
                        idle_paused = false;
                        if !hard_paused && !matches!(current_phase, RuntimePhase::Faulted(_)) {
                            ring_buffer.lock().set_paused(false);
                            if matches!(current_phase, RuntimePhase::Paused(_)) {
                                current_phase = RuntimePhase::Starting;
                            }
                            force_rebuild = true;
                        }
                    }
                    IdleTransition::NoChange => {}
                }
            }
        }

        // 6. Rebuild / start capture epoch when needed and not paused or in backoff:
        let is_any_hard_paused = manual_paused || session_locked || system_suspended || idle_paused;
        if force_rebuild && !is_any_hard_paused {
            let departing_ep = pipeline_opt.as_ref().map(|p| p.epoch).unwrap_or(epoch);
            if let Some(p) = pipeline_opt.take() {
                p.retire();
            }
            epoch_health_opt = None;
            let rebuild_stop_out = retire_departing_audio_epoch_for_rebuild(
                departing_ep,
                &audio_ctrl,
                &mut retiring_audio_tracker,
                &mut epoch,
                &mut active_privacy_revision,
                &privacy_gate,
                &mut epoch_health_opt,
                &mut effective_audio_route,
                &mut effective_mic_status,
                &mut recovery_attempt,
                &mut retry_after,
                &mut current_phase,
                &mut last_error,
                &ring_buffer,
                &audio_pkt_rx,
                &ui_tx,
                wake.as_ref(),
                Duration::from_millis(250),
            );
            if rebuild_stop_out.cancel_active_save {
                save_worker.request_cancel_active();
            }
        }

        if pipeline_opt.is_none() && cfg.audio_mode == AudioMode::GameOnly {
            effective_audio_route =
                idle_audio_route_for_mode(cfg.audio_mode, game_tracker.pinned_exe_stem());
        }

        if !is_any_hard_paused
            && pipeline_opt.is_none()
            && frozen_unfocused_game.is_none()
            && retry_after.is_none_or(|t| Instant::now() >= t)
            && !matches!(current_phase, RuntimePhase::Faulted(_))
        {
            retry_after = None;
            let fresh_enum = enumerate_displays();
            if !display_topology_matches(&displays, &fresh_enum) {
                displays = fresh_enum;
                let _ = ui_tx.try_send(UiEvent::DisplaysUpdated(displays.clone()));
                if let Some(ref w) = wake {
                    w.wake();
                }
            }

            let resolution = match cfg.monitor_mode {
                MonitorMode::Primary | MonitorMode::Specific => {
                    let spec = MonitorSpec::from_config(cfg.monitor_mode, &cfg.monitor_device_path);
                    resolve_display_from_candidates(&displays, &spec)
                }
                MonitorMode::ActiveGame => {
                    if let Some(accepted) = game_tracker.accepted_game()
                        && game_tracker.is_accepted_game_still_foreground_for_policy(&cfg.game_exes)
                        && let Some(disp) = displays
                            .iter()
                            .find(|d| d.hmonitor_raw == accepted.hmonitor_raw)
                    {
                        DisplayResolution::Resolved(disp.clone())
                    } else {
                        let wait_reason = match game_tracker.pinned_exe_stem() {
                            Some(pin) => format!("Waiting for pinned game '{pin}'"),
                            None => "Waiting for eligible foreground game".to_string(),
                        };
                        DisplayResolution::WaitingForDisplay {
                            reason: wait_reason,
                        }
                    }
                }
            };

            match resolution {
                DisplayResolution::WaitingForDisplay { reason } => {
                    current_phase = RuntimePhase::WaitingForDisplay(reason);
                }
                DisplayResolution::Resolved(target_disp) => {
                    let mut cancel_save_before_start = false;
                    let next_epoch_opt = prepare_pipeline_rebuild_epoch_with_pipeline(
                        false,
                        &mut pipeline_opt,
                        &mut frozen_unfocused_game,
                        &mut force_rebuild,
                        &audio_ctrl,
                        &mut retiring_audio_tracker,
                        &mut epoch,
                        &mut active_privacy_revision,
                        &privacy_gate,
                        &mut epoch_health_opt,
                        &mut effective_audio_route,
                        &mut effective_mic_status,
                        &mut recovery_attempt,
                        &mut deferred_refresh,
                        &mut retry_after,
                        &mut current_phase,
                        &mut last_error,
                        &ring_buffer,
                        &audio_pkt_rx,
                        &ui_tx,
                        wake.as_ref(),
                        Duration::from_millis(250),
                        &mut cancel_save_before_start,
                    );
                    if cancel_save_before_start {
                        save_worker.request_cancel_active();
                    }
                    if next_epoch_opt.is_some() {
                        let (initial_game_name, bound_identity_opt) = if cfg.monitor_mode
                            == MonitorMode::ActiveGame
                        {
                            let id = game_tracker
                                .accepted_game()
                                .filter(|g| {
                                    g.is_verified()
                                        && is_exe_eligible_for_policy(
                                            &g.exe_stem,
                                            game_tracker.pinned_exe_stem(),
                                            &cfg.game_exes,
                                        )
                                })
                                .map(|g| g.identity());
                            let label = id
                                .as_ref()
                                .map(|g| g.game_name.clone())
                                .unwrap_or_else(|| "Desktop".to_string());
                            (label, id)
                        } else if let Some(fg) = game_tracker.refresh_last_seen_foreground() {
                            if is_exe_eligible_for_policy(
                                &fg.exe_stem,
                                game_tracker.pinned_exe_stem(),
                                &cfg.game_exes,
                            ) {
                                let id = fg.identity();
                                (id.game_name.clone(), Some(id))
                            } else {
                                active_game_identity = None;
                                ("Desktop".to_string(), None)
                            }
                        } else if crate::config::is_transient_shell_or_self_foreground() {
                            let fallback_id = active_game_identity
                                .clone()
                                .or_else(|| game_tracker.last_seen_eligible().map(|g| g.identity()))
                                .filter(|id| {
                                    id.is_verified()
                                        && is_exe_eligible_for_policy(
                                            &id.exe_stem,
                                            game_tracker.pinned_exe_stem(),
                                            &cfg.game_exes,
                                        )
                                        && is_process_still_alive_with_creation_time(
                                            id.pid,
                                            id.create_time_100ns,
                                        )
                                });
                            let prev = ring_buffer.lock().current_game_name().to_string();
                            let label = if !prev.is_empty() && !prev.eq_ignore_ascii_case("Desktop")
                            {
                                prev
                            } else {
                                fallback_id
                                    .as_ref()
                                    .map(|g| g.game_name.clone())
                                    .unwrap_or_else(|| "Desktop".to_string())
                            };
                            (label, fallback_id)
                        } else {
                            // Non-game desktop app is in the foreground: clear stale game identity so
                            // `GameOnly` stays fail-closed without 250ms rebuild thrashing!
                            game_tracker.clear_last_seen_eligible();
                            active_game_identity = None;
                            ("Desktop".to_string(), None)
                        };

                        // Fail-closed GameOnly audio target resolution enforcing both `pinned_exe_stem` and `cfg.game_exes`:
                        let resolved_audio = resolve_epoch_game_audio_target_for_policy(
                            game_tracker.pinned_exe_stem(),
                            &cfg.game_exes,
                            &mut active_game_identity,
                            bound_identity_opt.as_ref(),
                            game_tracker.last_seen_eligible(),
                            is_process_still_alive_with_creation_time,
                        );

                        match build_epoch_pipeline(epoch, &target_disp, bound_identity_opt, &cfg) {
                            Ok(mut pipe) => {
                                let vcfg = pipe.video_encoder.video_codec_config();
                                {
                                    let mut rb = ring_buffer.lock();
                                    rb.start_new_epoch_with_privacy(
                                        epoch,
                                        active_privacy_revision,
                                        Some(vcfg),
                                        None,
                                        &initial_game_name,
                                    );
                                    rb.set_paused(false);
                                }
                                let epoch_expects_audio = match cfg.audio_mode {
                                    AudioMode::VideoOnly => false,
                                    AudioMode::IncludeAll | AudioMode::ExcludeDiscord => true,
                                    AudioMode::GameOnly => resolved_audio.game_target.is_some(),
                                };
                                if epoch_expects_audio
                                    && !effective_audio_route.requires_live_aac_packets_for_health()
                                {
                                    effective_audio_route = EffectiveAudioRoute::Initializing;
                                }
                                audio_ctrl.send(AudioWorkerCmd::StartEpochWithMix {
                                    epoch,
                                    mode: cfg.audio_mode,
                                    bitrate_bps: cfg.audio_bitrate_bps,
                                    game_target: resolved_audio.game_target,
                                    pinned_exe_stem: resolved_audio.pinned_exe_stem,
                                    mic: MicSessionSpec {
                                        enabled: cfg.mic_enabled,
                                        muted: cfg.mic_muted,
                                        endpoint_id: cfg.mic_endpoint_id.clone(),
                                        system_gain: cfg.system_gain,
                                        mic_gain: cfg.mic_gain,
                                    },
                                });
                                pipe.request_immediate_idr();
                                if recording_wanted {
                                    let announce_first = !recording_session_announced;
                                    arm_manual_recorder_for_epoch(
                                        &mut pipe,
                                        &cfg,
                                        &ring_buffer,
                                        &effective_audio_route,
                                        &manual_recorder,
                                        &mut recorder_bound_epoch,
                                        &mut recorder_sent_audio_format,
                                        &mut recorder_sent_seq_hdr,
                                        announce_first,
                                    );
                                    recording_session_announced = true;
                                }
                                current_phase = RuntimePhase::Warming;
                                // Do NOT reset `recovery_attempt = 0` yet! `EpochHealthGate` resets `recovery_attempt`
                                // only after BOTH video IDR and expected audio/AAC health survive `EPOCH_HEALTH_STABILITY_WINDOW`!
                                epoch_health_opt = Some(EpochHealthGate::new(
                                    epoch,
                                    cfg.audio_mode,
                                    Instant::now(),
                                ));
                                pipeline_opt = Some(pipe);
                            }
                            Err(e) => {
                                epoch_health_opt = None;
                                schedule_pipeline_recovery(
                                    format!("{e:#}"),
                                    &mut recovery_attempt,
                                    &mut retry_after,
                                    &mut current_phase,
                                    &mut last_error,
                                );
                            }
                        }
                    }
                }
            }
        }

        // 7. Drive active 60 FPS GPU capture tick & Active Game focus rules:
        let mut next_wait_ms: u32 = 50;

        if matches!(current_phase, RuntimePhase::Faulted(_)) {
            if recording_wanted || manual_recorder.is_active() {
                recording_wanted = false;
                recording_session_announced = false;
                recorder_bound_epoch = 0;
                recorder_sent_audio_format = false;
                manual_recorder.send(RecorderWorkerCmd::FinalizeStop {
                    play_chime: false,
                    reason: Some("Recording saved & stopped due to capture fault".to_string()),
                });
            }
            if let Some(stale_pipe) = pipeline_opt.take() {
                let departing_ep = stale_pipe.epoch;
                stale_pipe.retire();
                epoch_health_opt = None;
                let _ = retire_departing_audio_epoch_for_rebuild(
                    departing_ep,
                    &audio_ctrl,
                    &mut retiring_audio_tracker,
                    &mut epoch,
                    &mut active_privacy_revision,
                    &privacy_gate,
                    &mut epoch_health_opt,
                    &mut effective_audio_route,
                    &mut effective_mic_status,
                    &mut recovery_attempt,
                    &mut retry_after,
                    &mut current_phase,
                    &mut last_error,
                    &ring_buffer,
                    &audio_pkt_rx,
                    &ui_tx,
                    wake.as_ref(),
                    Duration::from_millis(250),
                );
            }
        }

        if let Some(mut pipe) = pipeline_opt.take() {
            let mut keep_pipe = true;
            let now_qpc = qpc_now_hns();

            // Active Game per-frame focus guard (checks the exact `(pid, create_time_100ns)` bound to this pipeline!):
            if cfg.monitor_mode == MonitorMode::ActiveGame {
                if !game_tracker.is_bound_game_still_foreground(pipe.bound_game.as_ref()) {
                    if let Some((grace_start, _)) = pipe.focus_grace_started {
                        if grace_start.elapsed() >= ACTIVE_GAME_GRACE_DURATION {
                            // 2-second grace expired: close GPU & audio capture resources while PRESERVING frozen gameplay history in RAM!
                            if recording_wanted || manual_recorder.is_active() {
                                recording_wanted = false;
                                recording_session_announced = false;
                                recorder_bound_epoch = 0;
                                recorder_sent_audio_format = false;
                                manual_recorder.send(RecorderWorkerCmd::FinalizeStop {
                                    play_chime: false,
                                    reason: Some(
                                        "Recording saved & stopped (active game unfocused)"
                                            .to_string(),
                                    ),
                                });
                            }
                            let saved_game_label =
                                ring_buffer.lock().current_game_name().to_string();
                            keep_pipe = false;
                            epoch_health_opt = None;
                            game_tracker.clear_accepted();
                            active_game_identity = None;
                            if cfg.audio_mode == AudioMode::GameOnly {
                                effective_audio_route = idle_audio_route_for_mode(
                                    cfg.audio_mode,
                                    game_tracker.pinned_exe_stem(),
                                );
                            }
                            frozen_unfocused_game = Some(saved_game_label.clone());
                            current_phase =
                                RuntimePhase::Paused(PauseReason::GameUnfocusedLastAvailable {
                                    game_name: saved_game_label,
                                });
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
                    // Exact same bound game `(pid, create_time_100ns)` returned to foreground within the 2s grace window!
                    // Subtract identical paused interval from both timelines, unfreeze requiring a clean IDR, and resume!
                    let paused_delta = pipe.timeline.end_pause(now_qpc);
                    ring_buffer.lock().unfreeze_requiring_idr();
                    pipe.request_immediate_idr();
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
                let rec_tap = (recording_wanted && recorder_bound_epoch == pipe.epoch)
                    .then_some(&manual_recorder);
                // First drain any ready async NVENC output packets & input credits:
                match pipe.video_encoder.poll_ready_packets() {
                    Ok(ready_pkts) => {
                        ingest_encoded_video_packets(
                            &mut pipe,
                            ready_pkts,
                            &ring_buffer,
                            &mut current_phase,
                            epoch_health_opt.as_mut(),
                            rec_tap,
                            &mut recorder_sent_seq_hdr,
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
                                    is_duplicate,
                                }) => {
                                    pipe.record_frame(is_duplicate, qpc_hns);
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
                                            let rec_tap0 = (recording_wanted
                                                && recorder_bound_epoch == pipe.epoch)
                                                .then_some(&manual_recorder);
                                            ingest_encoded_video_packets(
                                                &mut pipe,
                                                out_pkts,
                                                &ring_buffer,
                                                &mut current_phase,
                                                epoch_health_opt.as_mut(),
                                                rec_tap0,
                                                &mut recorder_sent_seq_hdr,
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
                                    keep_pipe = false;
                                    deferred_refresh.debounce_topology_change();
                                }
                                Ok(AcquireFrameOutcome::DeviceLost { hr, reason_hr }) => {
                                    schedule_pipeline_recovery(
                                        format!("GPU device lost ({hr:?}, reason={reason_hr:?})"),
                                        &mut recovery_attempt,
                                        &mut retry_after,
                                        &mut current_phase,
                                        &mut last_error,
                                    );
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
                                            is_duplicate,
                                        }) => {
                                            pipe.record_frame(is_duplicate, qpc_hns);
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
                                                    let rec_tap_n = (recording_wanted
                                                        && recorder_bound_epoch == pipe.epoch)
                                                        .then_some(&manual_recorder);
                                                    ingest_encoded_video_packets(
                                                        &mut pipe,
                                                        out_pkts,
                                                        &ring_buffer,
                                                        &mut current_phase,
                                                        epoch_health_opt.as_mut(),
                                                        rec_tap_n,
                                                        &mut recorder_sent_seq_hdr,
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
                                                    keep_pipe = false;
                                                }
                                            }
                                        }
                                        Ok(AcquireFrameOutcome::WarmingEmpty)
                                        | Ok(AcquireFrameOutcome::DroppedNoFreeSlot) => {}
                                        Ok(AcquireFrameOutcome::OutputDimensionsChanged {
                                            ..
                                        })
                                        | Ok(AcquireFrameOutcome::ItemClosed) => {
                                            keep_pipe = false;
                                            deferred_refresh.debounce_topology_change();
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
                if pipe.focus_grace_started.is_none()
                    && epoch_health_opt
                        .as_mut()
                        .is_some_and(|h| h.check_ready_to_reset_recovery(Instant::now()))
                {
                    recovery_attempt = 0;
                    last_error = None;
                }
                pipeline_opt = Some(pipe);
            } else {
                epoch_health_opt = None;
                let departing_ep = pipe.epoch;
                pipe.retire();
                let pipe_stop_out = retire_departing_audio_epoch_for_rebuild(
                    departing_ep,
                    &audio_ctrl,
                    &mut retiring_audio_tracker,
                    &mut epoch,
                    &mut active_privacy_revision,
                    &privacy_gate,
                    &mut epoch_health_opt,
                    &mut effective_audio_route,
                    &mut effective_mic_status,
                    &mut recovery_attempt,
                    &mut retry_after,
                    &mut current_phase,
                    &mut last_error,
                    &ring_buffer,
                    &audio_pkt_rx,
                    &ui_tx,
                    wake.as_ref(),
                    Duration::from_millis(250),
                );
                if pipe_stop_out.cancel_active_save {
                    save_worker.request_cancel_active();
                }
                if matches!(current_phase, RuntimePhase::Faulted(_)) {
                    frozen_unfocused_game = None;
                }
            }
        } else if cfg.monitor_mode == MonitorMode::ActiveGame
            && let Some(ref _frozen_game) = frozen_unfocused_game
            && !is_any_hard_paused
        {
            // While frozen after Active Game grace closed resources, check at 4 Hz if a new/returning game stabilized:
            if game_tracker.accepted_game().is_some()
                && game_tracker.is_accepted_game_still_foreground_for_policy(&cfg.game_exes)
            {
                frozen_unfocused_game = None;
                next_wait_ms = 5;
            } else {
                next_wait_ms = 100;
            }
        }

        // If the epoch bound to an active manual recording has retired (e.g. display disconnect / backoff / WaitingForDisplay),
        // finalize & publish that finished segment immediately so `.partial.mp4` never lingers while waiting for the next epoch:
        if recording_wanted
            && recorder_bound_epoch != 0
            && pipeline_opt
                .as_ref()
                .is_none_or(|p| p.epoch != recorder_bound_epoch)
        {
            let retired_ep = recorder_bound_epoch;
            recorder_bound_epoch = 0;
            recorder_sent_audio_format = false;
            recorder_sent_seq_hdr = false;
            manual_recorder.send(RecorderWorkerCmd::FlushRetiredEpoch {
                retired_epoch: retired_ep,
            });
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
                    rb.live_charged_bytes(),
                    rb.dropped_due_to_pressure(),
                )
            };

            let gpu_bytes = pipeline_opt.as_ref().and_then(|p| p.capturer.gpu_usage());
            let mut snap = status_snapshot.lock();
            let phase_changed = snap.phase != current_phase;
            let rec_now = recording_wanted || manual_recorder.is_active();
            let rec_changed = snap.recording_active != rec_now;
            snap.epoch = epoch;
            snap.phase = current_phase.clone();
            snap.saving_active = save_worker.is_busy();
            snap.recording_active = rec_now;
            snap.recording_secs = if rec_now {
                manual_recorder.recorded_secs()
            } else {
                0
            };
            snap.target_fps = pipeline_opt
                .as_ref()
                .map(|p| p.effective_fps)
                .unwrap_or(cfg.fps);
            snap.fps_clamp_notice = pipeline_opt
                .as_ref()
                .and_then(|p| p.fps_clamp_notice.clone());
            snap.buffered_secs = rb_stats.0;
            snap.charged_bytes = rb_stats.1;
            snap.detached_bytes = rb_stats.1.saturating_sub(rb_stats.4);
            snap.cap_bytes = budget.hard_cap_bytes;
            snap.pressure_drops = rb_stats.5;
            snap.monitor_mode = cfg.monitor_mode;
            snap.audio_mode = cfg.audio_mode;
            snap.gop_count = rb_stats.2;
            snap.active_game_name = rb_stats.3;
            snap.pinned_game_stem = game_tracker.pinned_exe_stem().map(str::to_string);
            snap.requested_secs = cfg.buffer_seconds;
            snap.estimated_secs = budget.estimated_seconds;
            snap.planned_mib = budget.planned_mib;
            snap.ceiling_mib = budget.ceiling_mib;
            snap.shortfall_notice = budget.shortfall_notice.clone();
            snap.audio_route = effective_audio_route.clone();
            snap.mic_status = if !cfg.audio_mode.has_audio() || !cfg.mic_enabled {
                EffectiveMicStatus::Off
            } else {
                effective_mic_status.clone()
            };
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
                snap.hdr_warning = pipe.display.hdr_active && pipe.capturer.hdr_mapped();
                snap.frames = pipe.frames;
                snap.frames.gpu_bytes = gpu_bytes;
                snap.frames.submitted = pipe.video_encoder.submitted();
                snap.frames.last_fresh_ms = pipe
                    .last_fresh_qpc
                    .map(|t| qpc_now_hns().saturating_sub(t).max(0) as u64 / 10000);
                snap.dropped_video_ticks = pipe
                    .timeline
                    .scheduled_slots()
                    .saturating_sub(snap.frames.submitted);
            } else {
                snap.frames = Default::default();
                snap.hdr_warning = false;
                snap.encoded_fps = 0.;
                snap.is_hardware_encoder = false;
                snap.dropped_video_ticks = 0;
                snap.source_width = 0;
                snap.source_height = 0;
                snap.output_width = 0;
                snap.output_height = 0;
            }
            drop(snap);

            if phase_changed || rec_changed {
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
    // 1. Signal & join audio worker FIRST and drop `audio_pkt_rx` so `packet_tx` can never block even if full.
    audio_ctrl.shutdown_and_join();
    drop(audio_ctrl);
    drop(audio_pkt_rx);
    // 2. Retire GPU capture + NVENC MFT pipeline.
    if let Some(pipe) = pipeline_opt.take() {
        pipe.retire();
    }
    // 3. Finish/join manual recorder & save worker before `AppMfGuard` calls `MFShutdown`.
    manual_recorder.shutdown_and_join();
    save_worker.shutdown_and_join(false);
}

#[allow(clippy::too_many_arguments)]
fn arm_manual_recorder_for_epoch(
    pipe: &mut LivePipeline,
    cfg: &FlashClipConfig,
    ring_buffer: &Arc<Mutex<ReplayRingBuffer>>,
    effective_audio_route: &EffectiveAudioRoute,
    manual_recorder: &ManualRecorderWorker,
    recorder_bound_epoch: &mut u64,
    recorder_sent_audio_format: &mut bool,
    recorder_sent_seq_hdr: &mut bool,
    announce_start: bool,
) {
    let (game_name, initial_audio_cfg) = {
        let rb = ring_buffer.lock();
        (
            rb.current_game_name().to_string(),
            rb.audio_config().cloned(),
        )
    };
    let vcfg = pipe.video_encoder.video_codec_config();
    let expect_audio =
        cfg.audio_mode.has_audio() && effective_audio_route.requires_live_aac_packets_for_health();
    let allow_chime = cfg.play_sound && !effective_audio_route.would_capture_own_chime();
    *recorder_bound_epoch = pipe.epoch;
    *recorder_sent_audio_format = initial_audio_cfg.is_some() || !expect_audio;
    *recorder_sent_seq_hdr = !vcfg.sequence_header.is_empty();
    manual_recorder.send(RecorderWorkerCmd::BeginOrRollSegment {
        epoch: pipe.epoch,
        game_name,
        output_root: cfg.output_dir.clone(),
        video_cfg: vcfg,
        initial_audio_cfg,
        expect_audio,
        announce_start,
        play_chime: allow_chime,
    });
    pipe.request_immediate_idr();
}

fn build_epoch_pipeline(
    epoch: u64,
    display: &DisplayCandidate,
    bound_game: Option<GameIdentity>,
    cfg: &FlashClipConfig,
) -> Result<LivePipeline> {
    match build_epoch_pipeline_attempt(epoch, display, bound_game.clone(), cfg) {
        Ok(pipe) => Ok(pipe),
        Err(error) if display.hdr_active && format!("{error:#}").contains("HDR unsupported") => {
            // Keep the monitor and adapter selection, but use the SDR WGC path when the
            // optional FP16/Direct2D graph is unavailable on this adapter or driver.
            // The failed attempt owns only local COM/GPU handles, so dropping its error
            // and retrying here releases them before the fallback starts.
            let mut sdr_display = display.clone();
            sdr_display.hdr_active = false;
            sdr_display.hdr_profile = None;
            build_epoch_pipeline_attempt(epoch, &sdr_display, bound_game, cfg)
                .with_context(|| format!("HDR mapping unavailable, using SDR capture: {error:#}"))
        }
        Err(error) => Err(error),
    }
}

fn build_epoch_pipeline_attempt(
    epoch: u64,
    display: &DisplayCandidate,
    bound_game: Option<GameIdentity>,
    cfg: &FlashClipConfig,
) -> Result<LivePipeline> {
    let d3d = create_d3d11_device_for_display(display.hmonitor(), display.adapter_luid)?;
    let est_src_w = display.width.max(64);
    let est_src_h = display.height.max(64);
    let (est_out_w, est_out_h) =
        compute_output_dimensions(est_src_w, est_src_h, cfg.output_preset)?;

    // Build graceful hardware FPS candidate ladder (e.g. 120 -> 60 -> 30) so high-res combinations like
    // `4K @ 120 FPS` clamp cleanly to `60 FPS` on GPUs whose H.264 encoder caps at Level 5.2 instead of boot-looping!
    let mut fps_candidates = vec![cfg.fps];
    if cfg.fps > 60 {
        fps_candidates.push(60);
    }
    if cfg.fps > 30 {
        fps_candidates.push(30);
    }
    let _ = (est_out_w, est_out_h);

    let mut capturer = GpuScreenCapturer::new(
        epoch,
        d3d.device.clone(),
        d3d.context.clone(),
        display,
        cfg.output_preset,
        cfg.fps,
        cfg.capture_cursor,
    )?;
    let (out_w, out_h) = capturer.output_dimensions();

    let mut chosen_encoder: Option<(HardwareH264Encoder, u32)> = None;
    let mut first_enc_err = None;
    for &try_fps in &fps_candidates {
        match HardwareH264Encoder::new_for_adapter(
            Some(&d3d.device),
            d3d.adapter_luid,
            false,
            out_w,
            out_h,
            try_fps,
            cfg.video_bitrate_bps,
        ) {
            Ok(enc) => {
                chosen_encoder = Some((enc, try_fps));
                break;
            }
            Err(e) => {
                if first_enc_err.is_none() {
                    first_enc_err = Some(e);
                }
            }
        }
    }

    let (video_encoder, effective_fps) = match chosen_encoder {
        Some(pair) => pair,
        None => return Err(first_enc_err.unwrap()),
    };

    let fps_clamp_notice = if effective_fps != cfg.fps {
        // Recreate capturer with matched `effective_fps` video processor rate descriptor:
        drop(capturer);
        capturer = GpuScreenCapturer::new(
            epoch,
            d3d.device.clone(),
            d3d.context,
            display,
            cfg.output_preset,
            effective_fps,
            cfg.capture_cursor,
        )?;
        Some(format!(
            "Clamped {}fps → {}fps (GPU H.264 limit at {}×{})",
            cfg.fps, effective_fps, out_w, out_h
        ))
    } else {
        None
    };

    let now = Instant::now();
    Ok(LivePipeline {
        epoch,
        display: display.clone(),
        bound_game,
        capturer,
        video_encoder,
        effective_fps,
        fps_clamp_notice,
        timeline: EpochTimeline::new(epoch, effective_fps),
        has_received_idr: false,
        origin_sent_to_audio: false,
        started_at: now,
        last_reactive_idr_request: None,
        frames: Default::default(),
        last_fresh_qpc: None,
        last_idr_pts: None,
        encoded_frames_window: 0,
        fps_window_start: now,
        measured_fps: 0.0,
        focus_grace_started: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn ingest_encoded_video_packets(
    pipe: &mut LivePipeline,
    packets: Vec<crate::ring_buffer::EncodedPacket>,
    ring_buffer: &Arc<Mutex<ReplayRingBuffer>>,
    current_phase: &mut RuntimePhase,
    mut epoch_health: Option<&mut EpochHealthGate>,
    recorder_tap: Option<&ManualRecorderWorker>,
    recorder_sent_seq_hdr: &mut bool,
    keep_pipe: &mut bool,
) {
    if packets.is_empty() {
        return;
    }

    if let Some(new_hdr) = pipe.video_encoder.take_sequence_header_changed() {
        let header_compatible = ring_buffer.lock().try_bind_sequence_header(new_hdr.clone());
        if !header_compatible {
            // Mid-stream SPS/PPS change underneath existing GOPs: retire pipeline to start a fresh epoch!
            *keep_pipe = false;
            return;
        }
        if let Some(rec) = recorder_tap {
            rec.send(RecorderWorkerCmd::UpdateSequenceHeader {
                epoch: pipe.epoch,
                sequence_header: new_hdr,
            });
            *recorder_sent_seq_hdr = true;
        }
    } else if !pipe.video_encoder.sequence_header().is_empty() {
        let hdr = pipe.video_encoder.sequence_header();
        let _ = ring_buffer.lock().try_bind_sequence_header(hdr.to_vec());
        if let Some(rec) = recorder_tap
            && !*recorder_sent_seq_hdr
        {
            rec.send(RecorderWorkerCmd::UpdateSequenceHeader {
                epoch: pipe.epoch,
                sequence_header: hdr.to_vec(),
            });
            *recorder_sent_seq_hdr = true;
        }
    }

    let mut rb = ring_buffer.lock();
    for pkt in packets {
        pipe.frames.encoded += 1;
        let is_idr = pkt.is_keyframe;
        if is_idr {
            pipe.frames
                .first_idr_ms
                .get_or_insert(pipe.started_at.elapsed().as_millis() as u64);
            pipe.frames.idr_interval_ms = pipe
                .last_idr_pts
                .replace(pkt.pts_hns)
                .map(|prev| pkt.pts_hns.saturating_sub(prev).max(0) as u64 / 10000);
        }
        if let Some(rec) = recorder_tap {
            rec.send(RecorderWorkerCmd::VideoPacket {
                epoch: pipe.epoch,
                packet: pkt.clone(),
            });
        }
        if rb.push_video_packet_epoch(pipe.epoch, pkt) {
            pipe.encoded_frames_window += 1;
            if is_idr && !pipe.has_received_idr && !pipe.video_encoder.sequence_header().is_empty()
            {
                pipe.has_received_idr = true;
                *current_phase = RuntimePhase::Ready;
                if let Some(ref mut h) = epoch_health {
                    h.on_video_idr(pipe.epoch, Instant::now());
                }
            }
        }
    }
    let awaiting_idr_after_ingest = rb.is_awaiting_clean_idr();
    drop(rb);

    // Whenever the ring buffer requires a fresh IDR on an active live encoder (e.g. after pressure/runaway drop or unfreeze),
    // explicitly force an immediate IDR keyframe so intermediate frames aren't dropped for up to 1.5s!
    if awaiting_idr_after_ingest && *keep_pipe {
        pipe.request_idr_throttled();
    }

    let win_elapsed = pipe.fps_window_start.elapsed().as_secs_f32();
    if win_elapsed >= 1.0 {
        pipe.measured_fps = (pipe.encoded_frames_window as f32) / win_elapsed;
        pipe.encoded_frames_window = 0;
        pipe.fps_window_start = Instant::now();
    }
}

pub fn schedule_pipeline_recovery(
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
    if *recovery_attempt < MAX_RECOVERY_ATTEMPTS {
        *recovery_attempt += 1;
    }
    if *recovery_attempt >= MAX_RECOVERY_ATTEMPTS {
        *retry_after = None;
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
        (
            Some(s_path.clone()),
            Some(s_bytes),
            quick_outcome.share_plan,
            s_path,
        )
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
