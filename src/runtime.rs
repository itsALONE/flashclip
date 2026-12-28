use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::Mutex as ParkingMutex;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT, CoInitializeEx, CoUninitialize};
use windows::Win32::System::WinRT::{RO_INIT_TYPE, RoInitialize, RoUninitialize};

use crate::config::{AudioMode, FlashClipConfig};
use crate::display::DisplayCandidate;
use crate::transcoder::DiscordTranscodePlan;

static MF_ACTIVE_GUARDS: AtomicUsize = AtomicUsize::new(0);
static EXPORT_JOB_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Allocates a strictly monotonic non-zero export `job_id` distinguishing concurrent/sequential Quick, Full, and Trim requests.
pub fn next_export_job_id() -> u64 {
    EXPORT_JOB_ID_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Returns the number of currently active `AppMfGuard` instances (each backed 1-to-1 by `MFStartup`/`MFShutdown`).
pub fn active_mf_guard_count() -> usize {
    MF_ACTIVE_GUARDS.load(Ordering::Acquire)
}

/// Balanced Media Foundation startup/shutdown RAII guard.
/// Windows `mfplat.dll` internally reference-counts every `MFStartup` call 1-to-1 against `MFShutdown`;
/// therefore every `AppMfGuard::acquire()` calls `MFStartup` and every `Drop` calls `MFShutdown`.
pub struct AppMfGuard {
    active: bool,
}

impl AppMfGuard {
    pub fn acquire() -> Result<Self> {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;
        }
        MF_ACTIVE_GUARDS.fetch_add(1, Ordering::AcqRel);
        Ok(Self { active: true })
    }
}

impl Drop for AppMfGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            MF_ACTIVE_GUARDS.fetch_sub(1, Ordering::AcqRel);
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

/// Thread-scoped COM initialization guard that balances `CoInitializeEx` (`S_OK` and `S_FALSE`) with `CoUninitialize`.
pub struct ComThreadGuard {
    should_uninit: bool,
}

impl ComThreadGuard {
    pub fn init(coinit: COINIT) -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, coinit) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized in compatible/existing apartment; do not uninitialize caller's apartment.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            hr.ok().context("CoInitializeEx failed")?;
            Ok(Self {
                should_uninit: false,
            })
        }
    }
}

impl Drop for ComThreadGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Thread-scoped WinRT initialization guard that balances `RoInitialize` (`S_OK` and `S_FALSE`) with `RoUninitialize`.
pub struct WinRtThreadGuard {
    should_uninit: bool,
}

impl WinRtThreadGuard {
    pub fn init(init_type: RO_INIT_TYPE) -> Result<Self> {
        match unsafe { RoInitialize(init_type) } {
            Ok(()) => Ok(Self {
                should_uninit: true,
            }),
            Err(e) if e.code() == S_FALSE => Ok(Self {
                should_uninit: true,
            }),
            Err(e) if e.code() == RPC_E_CHANGED_MODE => Ok(Self {
                should_uninit: false,
            }),
            Err(e) => Err(e).context("RoInitialize failed"),
        }
    }
}

impl Drop for WinRtThreadGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                RoUninitialize();
            }
        }
    }
}

/// RAII wrapper around raw Win32 `HANDLE` (events, waitable timers, process handles).
#[derive(Debug)]
pub struct OwnedHandle(pub HANDLE);

unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub fn new(h: HANDLE) -> Option<Self> {
        if h.is_invalid() || h.0.is_null() {
            None
        } else {
            Some(Self(h))
        }
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveKind {
    /// `F8`: Snapshot last `quick_seconds`, compress strictly `< 9,500,000` bytes, copy `CF_HDROP` if clipboard unchanged.
    QuickDiscord,
    /// `Alt+F10`: Stream-copy full retained replay at original master quality without touching clipboard.
    FullReplay,
    /// Phase 2 Trimmer: Decode-trim `[in_hns, out_hns)` from a finalized local MP4 into `< 9,500,000` bytes + copy `CF_HDROP`.
    TrimDiscord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseReason {
    Manual,
    SessionLocked,
    SystemSuspended,
    /// Active Game focus left to desktop/tray; compressed gameplay history remains ready to save!
    GameUnfocusedLastAvailable {
        game_name: String,
    },
    IdleTimeout,
}

impl PauseReason {
    pub fn label(&self) -> String {
        match self {
            Self::Manual => "Paused (Manual)".to_string(),
            Self::SessionLocked => "Paused (Session Locked)".to_string(),
            Self::SystemSuspended => "Paused (System Sleep)".to_string(),
            Self::GameUnfocusedLastAvailable { game_name } => {
                format!("Paused · last game ({game_name}) available")
            }
            Self::IdleTimeout => "Paused (Idle)".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimePhase {
    Starting,
    Warming,
    Ready,
    Paused(PauseReason),
    WaitingForDisplay(String),
    Recovering { error: String, attempt: u32 },
    Faulted(String),
    Stopping,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EffectiveMicStatus {
    #[default]
    Off,
    Initializing,
    Active {
        device_label: String,
        muted: bool,
    },
    Unavailable {
        reason: String,
    },
}

impl EffectiveMicStatus {
    pub fn short_label(&self) -> String {
        match self {
            Self::Off => "Mic off".to_string(),
            Self::Initializing => "Mic init...".to_string(),
            Self::Active {
                device_label,
                muted,
            } => {
                if *muted {
                    if device_label.trim().is_empty() {
                        "Mic muted".to_string()
                    } else {
                        format!("Mic muted ({device_label})")
                    }
                } else if device_label.trim().is_empty() {
                    "Mic on".to_string()
                } else {
                    format!("Mic on ({device_label})")
                }
            }
            Self::Unavailable { reason } => format!("Mic unavailable ({reason})"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EffectiveAudioRoute {
    #[default]
    Initializing,
    ExcludingDiscord {
        pid: u32,
    },
    MutedExclusionUnavailable {
        reason: String,
    },
    IncludingAllExcludingSelf,
    DefaultEndpointLoopback,
    GameOnly {
        pid: u32,
        game_name: String,
    },
    WaitingForPinnedGame {
        pinned_stem: String,
    },
    WaitingForGameAudio,
    VideoOnly,
}

impl EffectiveAudioRoute {
    pub fn short_label(&self) -> String {
        match self {
            Self::Initializing => "Audio init...".to_string(),
            Self::ExcludingDiscord { pid } => format!("Discord excluded (PID {pid})"),
            Self::MutedExclusionUnavailable { reason } => {
                format!("System audio muted ({reason})")
            }
            Self::IncludingAllExcludingSelf => "All system audio".to_string(),
            Self::DefaultEndpointLoopback => "Default speakers loopback".to_string(),
            Self::GameOnly { game_name, .. } => format!("Game audio only ({game_name})"),
            Self::WaitingForPinnedGame { pinned_stem } => {
                format!("System audio muted (pinned '{pinned_stem}' not running)")
            }
            Self::WaitingForGameAudio => "System audio muted (waiting for game)".to_string(),
            Self::VideoOnly => "Video only (audio off)".to_string(),
        }
    }

    pub fn would_capture_own_chime(&self) -> bool {
        matches!(self, Self::DefaultEndpointLoopback)
    }

    /// Returns `true` when an active WASAPI capture + AAC encoding stream is expected to produce live AAC packets,
    /// and `false` when audio is intentionally disabled or fail-closed muted (`VideoOnly`, `WaitingForPinnedGame`,
    /// `WaitingForGameAudio`, or `MutedExclusionUnavailable`).
    pub fn requires_live_aac_packets_for_health(&self) -> bool {
        match self {
            Self::ExcludingDiscord { .. }
            | Self::IncludingAllExcludingSelf
            | Self::DefaultEndpointLoopback
            | Self::GameOnly { .. }
            | Self::Initializing => true,
            Self::VideoOnly
            | Self::WaitingForPinnedGame { .. }
            | Self::WaitingForGameAudio
            | Self::MutedExclusionUnavailable { .. } => false,
        }
    }
}

/// Minimum continuous error-free runtime (2.5 seconds) required after video IDR (and active AAC packet flow,
/// when an active audio route is expected) before resetting `recovery_attempt = 0`.
pub const EPOCH_HEALTH_STABILITY_WINDOW: Duration = Duration::from_millis(2_500);

/// End-to-end epoch health gate preventing premature `recovery_attempt = 0` resets before both video IDR
/// and expected audio/AAC encoding have proven healthy across `EPOCH_HEALTH_STABILITY_WINDOW`.
#[derive(Debug, Clone)]
pub struct EpochHealthGate {
    epoch: u64,
    audio_mode: AudioMode,
    started_at: Instant,
    video_idr_at: Option<Instant>,
    audio_format_route: Option<(EffectiveAudioRoute, Instant)>,
    first_aac_packet_at: Option<Instant>,
    failed: bool,
    recovery_reset_completed: bool,
}

impl EpochHealthGate {
    pub fn new(epoch: u64, audio_mode: AudioMode, now: Instant) -> Self {
        let initial_format = if audio_mode == AudioMode::VideoOnly {
            Some((EffectiveAudioRoute::VideoOnly, now))
        } else {
            None
        };
        Self {
            epoch,
            audio_mode,
            started_at: now,
            video_idr_at: None,
            audio_format_route: initial_format,
            first_aac_packet_at: None,
            failed: false,
            recovery_reset_completed: false,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn on_video_idr(&mut self, epoch: u64, now: Instant) {
        if epoch == self.epoch && self.video_idr_at.is_none() {
            self.video_idr_at = Some(now);
        }
    }

    pub fn on_audio_epoch_format(&mut self, epoch: u64, route: EffectiveAudioRoute, now: Instant) {
        if epoch == self.epoch {
            self.audio_format_route = Some((route, now));
        }
    }

    pub fn on_audio_packet(&mut self, epoch: u64, now: Instant) {
        if epoch == self.epoch && self.first_aac_packet_at.is_none() {
            self.first_aac_packet_at = Some(now);
        }
    }

    pub fn on_error(&mut self, epoch: u64) {
        if epoch == self.epoch {
            self.failed = true;
        }
    }

    /// Returns `true` strictly once when this epoch has confirmed end-to-end video + audio/AAC health
    /// without errors across `EPOCH_HEALTH_STABILITY_WINDOW`, allowing `recovery_attempt` to reset to `0`.
    pub fn check_ready_to_reset_recovery(&mut self, now: Instant) -> bool {
        if self.failed || self.recovery_reset_completed {
            return false;
        }
        let Some(v_idr_at) = self.video_idr_at else {
            return false;
        };
        if now.saturating_duration_since(self.started_at) < EPOCH_HEALTH_STABILITY_WINDOW
            || now.saturating_duration_since(v_idr_at) < EPOCH_HEALTH_STABILITY_WINDOW
        {
            return false;
        }

        if self.audio_mode == AudioMode::VideoOnly {
            self.recovery_reset_completed = true;
            return true;
        }

        let Some((ref route, fmt_at)) = self.audio_format_route else {
            return false;
        };
        if now.saturating_duration_since(fmt_at) < EPOCH_HEALTH_STABILITY_WINDOW {
            return false;
        }

        if route.requires_live_aac_packets_for_health() {
            let Some(aac_at) = self.first_aac_packet_at else {
                return false;
            };
            if now.saturating_duration_since(aac_at) < EPOCH_HEALTH_STABILITY_WINDOW {
                return false;
            }
        }

        self.recovery_reset_completed = true;
        true
    }
}

#[derive(Debug, Clone)]
pub enum ClipboardStatus {
    NotRequested,
    ReadyToCopy { path: PathBuf, press_seq: u32 },
    Copied { path: PathBuf },
    SkippedSequenceChanged { path: PathBuf },
    Failed { path: PathBuf, error: String },
}

/// Shared atomic monotonic privacy epoch gate preventing completed save jobs or buffered packets
/// from an older privacy state (pre-session-lock, pre-suspend, or pre-privacy-tightening audio route)
/// from ever being auto-copied onto the Windows clipboard.
#[derive(Debug, Clone)]
pub struct PrivacyClipboardGate {
    revision: Arc<AtomicU64>,
}

impl Default for PrivacyClipboardGate {
    fn default() -> Self {
        Self::new()
    }
}

impl PrivacyClipboardGate {
    pub fn new() -> Self {
        Self {
            revision: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Exposes the shared authoritative `Arc<AtomicU64>` live `privacy_revision` counter so `clipboard.rs`
    /// can verify `Ordering::SeqCst` invariants directly around `OpenClipboard` / `SetClipboardData` / `CloseClipboard`.
    #[inline]
    pub fn shared_revision_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.revision)
    }

    pub fn current_revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Bumps the privacy revision atomically with `Ordering::SeqCst` (used on `SessionLocked`, `SystemSuspending`,
    /// manual pause, mic mute tightening, and privacy route changes).
    pub fn bump(&self) -> u64 {
        let mut cur = self.revision.load(Ordering::SeqCst);
        loop {
            let next = cur.wrapping_add(1).max(1);
            match self
                .revision
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Advances the gate to at least `min_next` (or bumps by 1 if currently `<= prev_rev`),
    /// avoiding double-bumps when UI and supervisor coordinate on the same transition.
    pub fn advance_past(&self, prev_rev: u64) -> u64 {
        let cur = self.revision.load(Ordering::SeqCst);
        if cur > prev_rev { cur } else { self.bump() }
    }

    /// Returns `true` when `new_mode` tightens or changes the audio privacy boundary relative to `old_mode`
    /// (including transitions into `ExcludeDiscord`, `GameOnly`, or `VideoOnly`).
    pub fn is_stricter_audio_transition(old_mode: AudioMode, new_mode: AudioMode) -> bool {
        if old_mode == new_mode {
            return false;
        }
        matches!(
            new_mode,
            AudioMode::ExcludeDiscord | AudioMode::GameOnly | AudioMode::VideoOnly
        )
    }

    /// Bumps the privacy revision whenever the audio privacy route (or microphone route) changes.
    pub fn on_audio_mode_change(&self, old_mode: AudioMode, new_mode: AudioMode) -> bool {
        if old_mode != new_mode {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Bumps the privacy revision whenever the audio/microphone privacy route changes
    /// OR when an active unmuted microphone is muted (`mic_muted: false -> true`).
    pub fn on_audio_config_change(
        &self,
        old_cfg: &FlashClipConfig,
        new_cfg: &FlashClipConfig,
    ) -> bool {
        if old_cfg.requires_audio_privacy_flush(new_cfg) {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Returns `true` strictly when `outcome_revision` is non-zero and equals the currently active live privacy revision.
    pub fn admits_clipboard_copy(&self, outcome_revision: u64) -> bool {
        outcome_revision != 0 && outcome_revision == self.current_revision()
    }
}

/// Thread-safe bounded tracker of cancelled export `job_id`s shared between `TrimWindow`'s `wndproc`
/// and the STA coordinator loop so closing/cancelling a trim job synchronously marks its `job_id`
/// cancelled before any already-queued `UiEvent::SaveCompleted` can auto-copy to the clipboard.
#[derive(Debug, Clone, Default)]
pub struct CancelledJobTracker {
    ids: Arc<ParkingMutex<VecDeque<u64>>>,
}

impl CancelledJobTracker {
    pub fn new() -> Self {
        Self {
            ids: Arc::new(ParkingMutex::new(VecDeque::with_capacity(128))),
        }
    }

    pub fn record_cancelled(&self, job_id: u64) {
        if job_id == 0 {
            return;
        }
        let mut q = self.ids.lock();
        if !q.contains(&job_id) {
            if q.len() >= 128 {
                q.pop_front();
            }
            q.push_back(job_id);
        }
    }

    pub fn is_cancelled(&self, job_id: u64) -> bool {
        if job_id == 0 {
            return false;
        }
        self.ids.lock().contains(&job_id)
    }
}

#[derive(Debug, Clone)]
pub struct SaveOutcome {
    pub job_id: u64,
    pub kind: SaveKind,
    pub privacy_revision: u64,
    pub game_name: String,
    pub master_path: Option<PathBuf>,
    pub master_bytes: Option<u64>,
    pub share_path: Option<PathBuf>,
    pub share_bytes: Option<u64>,
    pub share_plan: Option<DiscordTranscodePlan>,
    pub duration_secs: f64,
    pub elapsed_ms: u128,
    pub clipboard: ClipboardStatus,
    pub play_chime: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SaveErrorReport {
    pub job_id: u64,
    pub kind: SaveKind,
    pub error: String,
}

#[derive(Debug, Clone)]
pub enum UiEvent {
    StateUpdated,
    DisplaysUpdated(Vec<DisplayCandidate>),
    /// Fired when an asynchronous audio/privacy change (e.g. default microphone hot-switch) bumps `privacy_revision` and flushes history.
    PrivacyBoundaryReset,
    SaveRejectedBusy {
        job_id: u64,
        kind: SaveKind,
    },
    SaveRejectedEmpty {
        job_id: u64,
        kind: SaveKind,
        reason: String,
    },
    SaveCompleted(Result<Box<SaveOutcome>, SaveErrorReport>),
    RecordingStarted {
        game_name: String,
        play_chime: bool,
    },
    RecordingSegmentSaved {
        path: PathBuf,
        bytes: u64,
        duration_secs: f64,
    },
    RecordingStopped {
        path: Option<PathBuf>,
        bytes: u64,
        duration_secs: f64,
        play_chime: bool,
        reason: Option<String>,
    },
    RecordingRejected {
        reason: String,
    },
    RecordingFailed {
        error: String,
    },
}

#[derive(Debug, Clone)]
pub enum SupervisorCmd {
    ApplyConfig {
        revision: u64,
        config: Box<FlashClipConfig>,
    },
    /// Automatic OS `WM_DISPLAYCHANGE` notification: re-enumerates displays, performs a strict no-op when
    /// the topology fingerprint is unchanged, and never resets `recovery_attempt` or clears `RuntimePhase::Faulted`.
    DisplayTopologyChanged,
    /// Explicit user-triggered manual refresh from the tray/UI: re-enumerates displays, resets `recovery_attempt`,
    /// exits `RuntimePhase::Faulted`, and forces a clean pipeline rebuild.
    RefreshDisplays,
    Pause(PauseReason),
    Resume(PauseReason),
    PinCurrentGame,
    ClearPinnedGame,
    SetMicMuted(bool),
    Save {
        job_id: u64,
        kind: SaveKind,
        pressed_qpc_hns: i64,
        clipboard_seq: u32,
        privacy_revision: u64,
    },
    SubmitTrim {
        job_id: u64,
        source_path: PathBuf,
        trim_start_hns: i64,
        trim_end_hns: i64,
        clipboard_seq: u32,
        privacy_revision: u64,
    },
    CancelJob {
        job_id: u64,
    },
    CancelActiveSave,
    ToggleRecording,
    SetRecording(bool),
    Stop,
}

#[derive(Debug, Clone)]
pub struct RuntimeStatusSnapshot {
    pub epoch: u64,
    pub phase: RuntimePhase,
    pub saving_active: bool,
    pub recording_active: bool,
    pub recording_secs: u32,
    pub fps_clamp_notice: Option<String>,
    pub source_label: String,
    pub source_width: u32,
    pub source_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub target_fps: u32,
    pub encoded_fps: f32,
    pub encoder_name: String,
    pub is_hardware_encoder: bool,
    pub hdr_warning: bool,
    pub frames: crate::diagnostics::FrameStats,
    pub detached_bytes: usize,
    pub cap_bytes: usize,
    pub pressure_drops: u64,
    pub monitor_mode: crate::config::MonitorMode,
    pub audio_mode: AudioMode,
    pub active_game_name: String,
    pub pinned_game_stem: Option<String>,
    pub buffered_secs: f64,
    pub requested_secs: u32,
    pub estimated_secs: u32,
    pub charged_bytes: usize,
    pub planned_mib: usize,
    pub ceiling_mib: usize,
    pub shortfall_notice: Option<String>,
    pub gop_count: usize,
    pub dropped_video_ticks: u64,
    pub audio_route: EffectiveAudioRoute,
    pub mic_status: EffectiveMicStatus,
    pub last_error: Option<String>,
}

impl Default for RuntimeStatusSnapshot {
    fn default() -> Self {
        Self {
            epoch: 0,
            phase: RuntimePhase::Starting,
            saving_active: false,
            recording_active: false,
            recording_secs: 0,
            fps_clamp_notice: None,
            source_label: "Initializing...".to_string(),
            source_width: 0,
            source_height: 0,
            output_width: 0,
            output_height: 0,
            target_fps: 60,
            encoded_fps: 0.0,
            encoder_name: String::new(),
            is_hardware_encoder: false,
            hdr_warning: false,
            frames: Default::default(),
            detached_bytes: 0,
            cap_bytes: 0,
            pressure_drops: 0,
            monitor_mode: Default::default(),
            audio_mode: Default::default(),
            active_game_name: "Desktop".to_string(),
            pinned_game_stem: None,
            buffered_secs: 0.0,
            requested_secs: 45,
            estimated_secs: 45,
            charged_bytes: 0,
            planned_mib: 96,
            ceiling_mib: 512,
            shortfall_notice: None,
            gop_count: 0,
            dropped_video_ticks: 0,
            audio_route: EffectiveAudioRoute::Initializing,
            mic_status: EffectiveMicStatus::Off,
            last_error: None,
        }
    }
}
