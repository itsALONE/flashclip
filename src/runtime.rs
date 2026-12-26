use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{MFSTARTUP_FULL, MFShutdown, MFStartup, MF_VERSION};
use windows::Win32::System::Com::{COINIT, CoInitializeEx, CoUninitialize};
use windows::Win32::System::WinRT::{RO_INIT_TYPE, RoInitialize, RoUninitialize};

use crate::config::{AudioMode, FlashClipConfig};
use crate::display::DisplayCandidate;
use crate::transcoder::DiscordTranscodePlan;

static MF_ACTIVE_GUARDS: AtomicUsize = AtomicUsize::new(0);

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
            Ok(Self { should_uninit: true })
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
            Ok(()) => Ok(Self { should_uninit: true }),
            Err(e) if e.code() == S_FALSE => Ok(Self { should_uninit: true }),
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseReason {
    Manual,
    SessionLocked,
    SystemSuspended,
    /// Active Game focus left to desktop/tray; compressed gameplay history remains ready to save!
    GameUnfocusedLastAvailable { game_name: String },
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
pub enum EffectiveAudioRoute {
    #[default]
    Initializing,
    ExcludingDiscord { pid: u32 },
    MutedExclusionUnavailable { reason: String },
    IncludingAllExcludingSelf,
    DefaultEndpointLoopback,
    GameOnly { pid: u32, game_name: String },
    WaitingForPinnedGame { pinned_stem: String },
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

    pub fn current_revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Bumps the privacy revision atomically (used on `SessionLocked`, `SystemSuspending`, and privacy route changes).
    pub fn bump(&self) -> u64 {
        let mut cur = self.revision.load(Ordering::Acquire);
        loop {
            let next = cur.wrapping_add(1).max(1);
            match self.revision.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Advances the gate to at least `min_next` (or bumps by 1 if currently `<= prev_rev`),
    /// avoiding double-bumps when UI and supervisor coordinate on the same transition.
    pub fn advance_past(&self, prev_rev: u64) -> u64 {
        let cur = self.current_revision();
        if cur > prev_rev {
            cur
        } else {
            self.bump()
        }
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

    /// Bumps the privacy revision whenever the audio privacy route changes.
    pub fn on_audio_mode_change(&self, old_mode: AudioMode, new_mode: AudioMode) -> bool {
        if old_mode != new_mode {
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

#[derive(Debug, Clone)]
pub struct SaveOutcome {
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
pub enum UiEvent {
    StateUpdated,
    DisplaysUpdated(Vec<DisplayCandidate>),
    SaveRejectedBusy,
    SaveRejectedEmpty(String),
    SaveCompleted(Result<Box<SaveOutcome>, String>),
}

#[derive(Debug, Clone)]
pub enum SupervisorCmd {
    ApplyConfig {
        revision: u64,
        config: Box<FlashClipConfig>,
    },
    RefreshDisplays,
    Pause(PauseReason),
    Resume(PauseReason),
    PinCurrentGame,
    ClearPinnedGame,
    Save {
        kind: SaveKind,
        pressed_qpc_hns: i64,
        clipboard_seq: u32,
        privacy_revision: u64,
    },
    CancelActiveSave,
    Stop,
}

#[derive(Debug, Clone)]
pub struct RuntimeStatusSnapshot {
    pub epoch: u64,
    pub phase: RuntimePhase,
    pub saving_active: bool,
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
    pub last_error: Option<String>,
}

impl Default for RuntimeStatusSnapshot {
    fn default() -> Self {
        Self {
            epoch: 0,
            phase: RuntimePhase::Starting,
            saving_active: false,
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
            last_error: None,
        }
    }
}
