use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use windows::Win32::Foundation::{
    GetLastError, HWND, LPARAM, LRESULT, RECT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE, CreateFontW, DEFAULT_CHARSET,
    DeleteObject, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX, BS_PUSHBUTTON,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST, CBS_HASSTRINGS,
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL,
    GWLP_USERDATA, GetWindowTextLengthW, GetWindowTextW, HMENU, IDCANCEL, IDOK, IsWindow,
    SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLOSE, WM_COMMAND, WM_DPICHANGED, WM_NCCREATE, WM_NCDESTROY, WM_SETFONT, WNDCLASSW,
    WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
};
use windows_core::{HSTRING, PCWSTR, w};

use crate::audio::MicEndpointCandidate;
use crate::budget::{
    ReplayBudgetPlan, SystemMemorySnapshot, plan_replay_budget, probe_system_memory,
};
use crate::config::{
    AudioMode, FlashClipConfig, MonitorMode, OutputPreset, RamMode,
    is_persistent_monitor_device_path,
};
use crate::control_window::{
    UiWakeHandle, WM_APP_TEST_REENTRANT_DESTROY, WindowCreationGuard,
    attach_rc_userdata_on_nccreate, clone_rc_userdata_from_hwnd, take_rc_userdata_on_ncdestroy,
};
use crate::display::DisplayCandidate;

const BST_CHECKED_U: usize = 1;
const BST_UNCHECKED_U: usize = 0;

static LIVE_SETTINGS_USERDATA_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently allocated `SettingsWindow` `GWLP_USERDATA` payloads (for leak verification tests).
pub fn live_settings_userdata_count() -> usize {
    LIVE_SETTINGS_USERDATA_COUNT.load(Ordering::Acquire)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsChangeImpact {
    /// Draft matches the currently active configuration.
    NoChanges,
    /// Only buffer limits, RAM ceiling, quick-clip length, gains, unmuting, hotkeys, chime, idle timeout, or startup changed:
    /// applies live without restarting WGC/NVENC or wiping buffered replay frames.
    LiveWithoutRestart,
    /// Capture source, resolution/FPS/bitrate, or audio/mic privacy tightening changed:
    /// restarts the capture epoch and clears unsaved replay history.
    RestartsCapture {
        reasons: Vec<&'static str>,
        resets_privacy_epoch: bool,
    },
}

impl SettingsChangeImpact {
    pub fn summary_line(&self) -> String {
        match self {
            Self::NoChanges => "No pending changes from active configuration.".to_string(),
            Self::LiveWithoutRestart => {
                "Live apply: keeps current replay history running (zero capture restart)."
                    .to_string()
            }
            Self::RestartsCapture { reasons, .. } => {
                format!(
                    "Note: Applying ({}) will restart capture and reset replay history.",
                    reasons.join(", ")
                )
            }
        }
    }
}

/// Tracks which specific fields the user explicitly edited inside an open `SettingsWindow`.
/// On Apply, ONLY dirty fields are merged onto the latest live `FlashClipConfig`, preventing
/// untouched stale controls in Settings from reverting an external Hotkey/Tray mic mute or privacy change!
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettingsDirtyFields {
    pub monitor: bool,
    pub output_preset: bool,
    pub fps: bool,
    pub video_bitrate: bool,
    pub capture_cursor: bool,
    pub buffer_seconds: bool,
    pub quick_seconds: bool,
    pub ram_mode: bool,
    pub max_ram_mib: bool,
    pub audio_mode: bool,
    pub mic_enabled: bool,
    pub mic_muted: bool,
    pub mic_endpoint_id: bool,
    pub system_gain: bool,
    pub mic_gain: bool,
    pub play_sound: bool,
    pub quick_hotkey: bool,
    pub full_hotkey: bool,
    pub mic_mute_hotkey: bool,
    pub idle_minutes: bool,
    pub start_with_windows: bool,
}

/// Merges ONLY user-edited (`dirty`) fields from `ui_draft` onto the latest `live_cfg`, preserving
/// any external live mutations (e.g. Hotkey/Tray `mic_muted`, `mic_enabled`, `audio_mode`) on untouched fields.
pub fn merge_dirty_settings_onto_live(
    live_cfg: &FlashClipConfig,
    ui_draft: &FlashClipConfig,
    dirty: &SettingsDirtyFields,
) -> FlashClipConfig {
    let mut merged = live_cfg.clone();
    if dirty.monitor {
        merged.monitor_mode = ui_draft.monitor_mode;
        merged.monitor_device_path = ui_draft.monitor_device_path.clone();
    }
    if dirty.output_preset {
        merged.output_preset = ui_draft.output_preset;
    }
    if dirty.fps {
        merged.fps = ui_draft.fps;
    }
    if dirty.video_bitrate {
        merged.video_bitrate_bps = ui_draft.video_bitrate_bps;
    }
    if dirty.capture_cursor {
        merged.capture_cursor = ui_draft.capture_cursor;
    }
    if dirty.buffer_seconds {
        merged.buffer_seconds = ui_draft.buffer_seconds;
    }
    if dirty.quick_seconds {
        merged.quick_seconds = ui_draft.quick_seconds;
    }
    if dirty.ram_mode {
        merged.ram_mode = ui_draft.ram_mode;
    }
    if dirty.max_ram_mib {
        merged.max_ram_mib = ui_draft.max_ram_mib;
    }
    if dirty.audio_mode {
        merged.audio_mode = ui_draft.audio_mode;
    }
    if dirty.mic_enabled {
        merged.mic_enabled = ui_draft.mic_enabled;
        if !merged.mic_enabled {
            merged.mic_muted = false;
        }
    }
    if dirty.mic_muted && merged.mic_enabled {
        merged.mic_muted = ui_draft.mic_muted;
    }
    if dirty.mic_endpoint_id {
        merged.mic_endpoint_id = ui_draft.mic_endpoint_id.clone();
    }
    if dirty.system_gain {
        merged.system_gain = ui_draft.system_gain;
    }
    if dirty.mic_gain {
        merged.mic_gain = ui_draft.mic_gain;
    }
    if dirty.play_sound {
        merged.play_sound = ui_draft.play_sound;
    }
    if dirty.quick_hotkey {
        merged.quick_hotkey = ui_draft.quick_hotkey.clone();
    }
    if dirty.full_hotkey {
        merged.full_hotkey = ui_draft.full_hotkey.clone();
    }
    if dirty.mic_mute_hotkey {
        merged.mic_mute_hotkey = ui_draft.mic_mute_hotkey.clone();
    }
    if dirty.idle_minutes {
        merged.idle_minutes = ui_draft.idle_minutes;
    }
    if dirty.start_with_windows {
        merged.start_with_windows = ui_draft.start_with_windows;
    }
    merged
}

#[derive(Debug, Clone)]
pub struct SettingsDraftEvaluation {
    pub normalized: FlashClipConfig,
    pub budget: ReplayBudgetPlan,
    pub impact: SettingsChangeImpact,
    pub notices: Vec<String>,
    pub ram_summary_line: String,
    pub impact_summary_line: String,
}

/// Pure classifier determining whether applying `draft` over `active` can be done live without restarting capture
/// or requires starting a clean capture/privacy epoch.
pub fn classify_settings_change_impact(
    active: &FlashClipConfig,
    draft: &FlashClipConfig,
) -> SettingsChangeImpact {
    let mut reasons = Vec::new();

    let monitor_changed = active.monitor_mode != draft.monitor_mode
        || (draft.monitor_mode == MonitorMode::Specific
            && !active
                .monitor_device_path
                .trim()
                .eq_ignore_ascii_case(draft.monitor_device_path.trim()));
    if monitor_changed {
        reasons.push("monitor source");
    }

    if active.output_preset != draft.output_preset
        || active.fps != draft.fps
        || active.video_bitrate_bps != draft.video_bitrate_bps
    {
        reasons.push("video quality/FPS");
    }

    if active.capture_cursor != draft.capture_cursor {
        reasons.push("cursor capture");
    }

    if active.game_exes != draft.game_exes {
        reasons.push("game allowlist");
    }

    let resets_privacy_epoch = active.requires_audio_privacy_flush(draft);
    if active.audio_mode != draft.audio_mode {
        reasons.push("audio privacy mode");
    }
    let active_mic = active.audio_mode.has_audio() && active.mic_enabled;
    let draft_mic = draft.audio_mode.has_audio() && draft.mic_enabled;
    if active_mic != draft_mic
        || (draft_mic
            && !active
                .mic_endpoint_id
                .trim()
                .eq_ignore_ascii_case(draft.mic_endpoint_id.trim()))
    {
        reasons.push("microphone input");
    } else if !active.mic_muted && draft.mic_muted {
        reasons.push("microphone mute privacy flush");
    }
    if active.audio_bitrate_bps != draft.audio_bitrate_bps && draft.audio_mode.has_audio() {
        reasons.push("audio bitrate");
    }

    if !reasons.is_empty() {
        return SettingsChangeImpact::RestartsCapture {
            reasons,
            resets_privacy_epoch,
        };
    }

    let any_live_diff = active.buffer_seconds != draft.buffer_seconds
        || active.ram_mode != draft.ram_mode
        || (draft.ram_mode == RamMode::Fixed && active.max_ram_mib != draft.max_ram_mib)
        || active.quick_seconds != draft.quick_seconds
        || active.quick_hotkey != draft.quick_hotkey
        || active.full_hotkey != draft.full_hotkey
        || active.full_alias_hotkey != draft.full_alias_hotkey
        || active.mic_mute_hotkey != draft.mic_mute_hotkey
        || active.mic_muted != draft.mic_muted
        || (active.system_gain - draft.system_gain).abs() > 1e-4
        || (active.mic_gain - draft.mic_gain).abs() > 1e-4
        || active.play_sound != draft.play_sound
        || active.idle_minutes != draft.idle_minutes
        || active.start_with_windows != draft.start_with_windows;

    if any_live_diff {
        SettingsChangeImpact::LiveWithoutRestart
    } else {
        SettingsChangeImpact::NoChanges
    }
}

fn format_mm_ss(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Validates a draft `FlashClipConfig`, computes its live RAM budget plan against `sys_mem`,
/// and produces the pre-apply RAM estimate and restart-impact summaries.
pub fn evaluate_settings_draft(
    active: &FlashClipConfig,
    draft: &FlashClipConfig,
    sys_mem: SystemMemorySnapshot,
    already_charged_bytes: usize,
) -> Result<SettingsDraftEvaluation> {
    let mut normalized = draft.clone();
    let mut notices = normalized.validate_and_normalize()?;

    let budget = plan_replay_budget(
        normalized.ram_mode,
        normalized.max_ram_mib,
        normalized.buffer_seconds,
        normalized.fps,
        normalized.video_bitrate_bps,
        normalized.enabled_audio_bitrate_bps(),
        sys_mem,
        already_charged_bytes,
    )?;

    let impact = classify_settings_change_impact(active, &normalized);

    let mode_label = match normalized.ram_mode {
        RamMode::Auto => "Auto",
        RamMode::Fixed => "Fixed",
    };

    let mut ram_summary_line = if let Some(ref shortfall) = budget.shortfall_notice {
        if let Some(fit_bps) = budget.suggested_fit_video_bps {
            format!(
                "RAM Shortfall: {shortfall} (Planned ~{} MiB · Fit option: {:.1} Mbps)",
                budget.planned_mib,
                (fit_bps as f64) / 1_000_000.0
            )
        } else {
            format!(
                "RAM Shortfall: {shortfall} (Planned ~{} MiB)",
                budget.planned_mib
            )
        }
    } else {
        format!(
            "RAM Estimate: ~{} MiB planned (Ceiling: {} MiB {mode_label}) · Est. retention: {}",
            budget.planned_mib,
            budget.ceiling_mib,
            format_mm_ss(budget.estimated_seconds)
        )
    };

    if normalized.quick_seconds > normalized.buffer_seconds {
        ram_summary_line.push_str(&format!(
            " · Quick cut capped to {}s",
            normalized.effective_quick_seconds()
        ));
    }

    let mut impact_summary_line = impact.summary_line();
    if normalized.has_non_persistent_specific_monitor() {
        let warn = "Session-only display (no hardware monitorDevicePath; will not be written to config.toml).";
        notices.push(warn.to_string());
        impact_summary_line.push_str(" · ");
        impact_summary_line.push_str(warn);
    }

    Ok(SettingsDraftEvaluation {
        normalized,
        budget,
        impact,
        notices,
        ram_summary_line,
        impact_summary_line,
    })
}

/// Scales a 96-DPI logical pixel coordinate to `dpi` (`100%` = 96, `150%` = 144, `200%` = 192).
#[inline]
pub fn scale_dpi_px(px_96: i32, dpi: u32) -> i32 {
    ((px_96 as i64 * (dpi.max(96) as i64) + 48) / 96) as i32
}

#[derive(Debug, Clone)]
pub enum SettingsUiEvent {
    ApplyRequested {
        draft: Box<FlashClipConfig>,
        dirty: SettingsDirtyFields,
        close_on_success: bool,
    },
    WindowClosed,
}

#[derive(Debug, Clone)]
struct MonitorOption {
    mode: MonitorMode,
    device_path: String,
    label: String,
}

#[derive(Debug, Clone)]
struct MicOption {
    endpoint_id: String,
    label: String,
}

// ============================================================================
// Lazy Native Win32 Settings Window (`SettingsWindow`)
// ============================================================================

const IDC_CMB_MONITOR: usize = 301;
const IDC_CMB_PRESET: usize = 302;
const IDC_CMB_FPS: usize = 303;
const IDC_EDT_VBPS_MBPS: usize = 304;
const IDC_CHK_CURSOR: usize = 305;

const IDC_CMB_BUF_PRESET: usize = 310;
const IDC_EDT_BUF_SECS: usize = 311;
const IDC_EDT_QUICK_SECS: usize = 312;
const IDC_CMB_RAM_MODE: usize = 313;
const IDC_EDT_FIXED_MIB: usize = 314;
const IDC_BTN_FIT_BITRATE: usize = 315;

const IDC_CMB_AUDIO_MODE: usize = 320;
const IDC_CHK_MIC_ENABLED: usize = 321;
const IDC_CHK_MIC_MUTED: usize = 322;
const IDC_CMB_MIC_DEVICE: usize = 323;
const IDC_EDT_SYS_GAIN: usize = 324;
const IDC_EDT_MIC_GAIN: usize = 325;
const IDC_CHK_PLAY_SOUND: usize = 326;

const IDC_EDT_QUICK_HK: usize = 330;
const IDC_EDT_FULL_HK: usize = 331;
const IDC_EDT_MIC_HK: usize = 332;
const IDC_EDT_IDLE_MINS: usize = 333;
const IDC_CHK_STARTUP: usize = 334;

const IDC_BTN_APPLY: usize = 340;

const BUFFER_PRESET_SECS: &[u32] = &[30, 45, 60, 120, 180, 300, 600];

struct SuppressNotificationsGuard<'a> {
    flag: &'a Cell<bool>,
    prev: bool,
}

impl<'a> SuppressNotificationsGuard<'a> {
    #[inline]
    fn enter(flag: &'a Cell<bool>) -> Self {
        let prev = flag.replace(true);
        Self { flag, prev }
    }
}

impl Drop for SuppressNotificationsGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.flag.set(self.prev);
    }
}

#[derive(Clone, Copy, Default)]
struct SettingsControls {
    // 1. Capture group:
    grp_capture: HWND,
    lbl_monitor: HWND,
    cmb_monitor: HWND,
    lbl_preset: HWND,
    cmb_preset: HWND,
    lbl_fps: HWND,
    cmb_fps: HWND,
    lbl_vbps: HWND,
    edt_vbps_mbps: HWND,
    chk_cursor: HWND,

    // 2. Replay & Memory group:
    grp_memory: HWND,
    lbl_buf_preset: HWND,
    cmb_buf_preset: HWND,
    lbl_buf_secs: HWND,
    edt_buf_secs: HWND,
    lbl_quick_secs: HWND,
    edt_quick_secs: HWND,
    lbl_ram_mode: HWND,
    cmb_ram_mode: HWND,
    lbl_fixed_mib: HWND,
    edt_fixed_mib: HWND,
    btn_fit_bitrate: HWND,
    lbl_ram_estimate: HWND,
    lbl_restart_impact: HWND,

    // 3. Audio, Microphone & Privacy group:
    grp_audio: HWND,
    lbl_audio_mode: HWND,
    cmb_audio_mode: HWND,
    chk_mic_enabled: HWND,
    chk_mic_muted: HWND,
    lbl_mic_device: HWND,
    cmb_mic_device: HWND,
    lbl_sys_gain: HWND,
    edt_sys_gain: HWND,
    lbl_mic_gain: HWND,
    edt_mic_gain: HWND,
    chk_play_sound: HWND,

    // 4. Shortcuts & System group:
    grp_shortcuts: HWND,
    lbl_quick_hk: HWND,
    edt_quick_hk: HWND,
    lbl_full_hk: HWND,
    edt_full_hk: HWND,
    lbl_mic_hk: HWND,
    edt_mic_hk: HWND,
    lbl_idle_mins: HWND,
    edt_idle_mins: HWND,
    chk_startup: HWND,

    // Footer:
    lbl_validation: HWND,
    btn_ok: HWND,
    btn_apply: HWND,
    btn_cancel: HWND,
}

struct SettingsWindowState {
    active_cfg: FlashClipConfig,
    dirty: SettingsDirtyFields,
    sys_mem: SystemMemorySnapshot,
    charged_bytes: usize,
    monitor_options: Vec<MonitorOption>,
    fps_options: Vec<u32>,
    mic_options: Vec<MicOption>,
    suggested_fit_bps: Option<u32>,
    font_normal: HFONT,
    font_bold: HFONT,
    ctrls: SettingsControls,
}

impl Drop for SettingsWindowState {
    fn drop(&mut self) {
        unsafe {
            if !self.font_normal.is_invalid() && !self.font_normal.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font_normal.0));
            }
            if !self.font_bold.is_invalid() && !self.font_bold.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font_bold.0));
            }
        }
    }
}

/// Safe interior-mutable `GWLP_USERDATA` payload for `SettingsWindow`.
/// Zero `Ref` or `RefMut` borrow is ever held across Win32 message-dispatching FFI calls.
struct SettingsWindowUserData {
    suppress_notifications: Cell<bool>,
    fully_initialized: Cell<bool>,
    event_tx: Sender<SettingsUiEvent>,
    wake: UiWakeHandle,
    state: RefCell<SettingsWindowState>,
}

impl SettingsWindowUserData {
    #[allow(clippy::too_many_arguments)]
    fn new(
        active_cfg: FlashClipConfig,
        sys_mem: SystemMemorySnapshot,
        charged_bytes: usize,
        monitor_options: Vec<MonitorOption>,
        fps_options: Vec<u32>,
        mic_options: Vec<MicOption>,
        event_tx: Sender<SettingsUiEvent>,
        wake: UiWakeHandle,
    ) -> Rc<Self> {
        LIVE_SETTINGS_USERDATA_COUNT.fetch_add(1, Ordering::AcqRel);
        Rc::new(Self {
            suppress_notifications: Cell::new(false),
            fully_initialized: Cell::new(false),
            event_tx,
            wake,
            state: RefCell::new(SettingsWindowState {
                active_cfg,
                dirty: SettingsDirtyFields::default(),
                sys_mem,
                charged_bytes,
                monitor_options,
                fps_options,
                mic_options,
                suggested_fit_bps: None,
                font_normal: HFONT::default(),
                font_bold: HFONT::default(),
                ctrls: SettingsControls::default(),
            }),
        })
    }
}

impl Drop for SettingsWindowUserData {
    fn drop(&mut self) {
        LIVE_SETTINGS_USERDATA_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

unsafe fn create_fonts(dpi: u32) -> (HFONT, HFONT) {
    unsafe {
        let h_px = -scale_dpi_px(13, dpi);
        let normal = CreateFontW(
            h_px,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let bold = CreateFontW(
            h_px,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        (normal, bold)
    }
}

unsafe fn read_ctrl_text(hwnd: HWND) -> String {
    unsafe {
        if hwnd.0.is_null() {
            return String::new();
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..copied as usize])
        }
    }
}

unsafe fn set_ctrl_text(hwnd: HWND, text: &str) {
    if !hwnd.0.is_null() {
        let h = HSTRING::from(text);
        unsafe {
            let _ = SetWindowTextW(hwnd, &h);
        }
    }
}

unsafe fn is_checked(hwnd: HWND) -> bool {
    unsafe {
        SendMessageW(hwnd, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0
            == (BST_CHECKED_U as isize)
    }
}

unsafe fn set_checked(hwnd: HWND, checked: bool) {
    let flag = if checked {
        BST_CHECKED_U
    } else {
        BST_UNCHECKED_U
    };
    unsafe {
        let _ = SendMessageW(hwnd, BM_SETCHECK, Some(WPARAM(flag)), Some(LPARAM(0)));
    }
}

unsafe fn add_combo_item(cmb: HWND, text: &str) {
    let h = HSTRING::from(text);
    unsafe {
        let _ = SendMessageW(
            cmb,
            CB_ADDSTRING,
            Some(WPARAM(0)),
            Some(LPARAM(h.as_ptr() as isize)),
        );
    }
}

fn format_mbps_text(video_bitrate_bps: u32) -> String {
    let mbps = (video_bitrate_bps as f64) / 1_000_000.0;
    if (mbps - mbps.round()).abs() < 1e-3 {
        format!("{:.0}", mbps.round())
    } else {
        format!("{mbps:.1}")
    }
}

fn build_monitor_options(
    displays: &[DisplayCandidate],
    cfg: &FlashClipConfig,
) -> Vec<MonitorOption> {
    let mut opts = vec![
        MonitorOption {
            mode: MonitorMode::Primary,
            device_path: String::new(),
            label: "Primary Monitor (Default)".to_string(),
        },
        MonitorOption {
            mode: MonitorMode::ActiveGame,
            device_path: String::new(),
            label: "Active Game Monitor (Auto-Follow)".to_string(),
        },
    ];

    for d in displays {
        let trimmed_path = d.device_path.trim();
        if is_persistent_monitor_device_path(trimmed_path) {
            opts.push(MonitorOption {
                mode: MonitorMode::Specific,
                device_path: trimmed_path.to_string(),
                label: format!("Specific: {}", d.display_label()),
            });
        } else {
            // Session-only choice when hardware `monitorDevicePath` is unavailable (`UPGRADE_PLAN.md` §2.2.3):
            // clearly labeled as session-only and NEVER persisted to `config.toml`!
            let key = format!("gdi://{}", d.gdi_name.trim());
            opts.push(MonitorOption {
                mode: MonitorMode::Specific,
                device_path: key,
                label: format!(
                    "Specific (Session Only — no hardware ID): {}",
                    d.display_label()
                ),
            });
        }
    }

    // Only keep a disconnected Specific entry if its saved key is a stable hardware `monitorDevicePath`!
    if cfg.monitor_mode == MonitorMode::Specific
        && is_persistent_monitor_device_path(&cfg.monitor_device_path)
        && !opts.iter().any(|o| {
            o.mode == MonitorMode::Specific
                && o.device_path
                    .eq_ignore_ascii_case(cfg.monitor_device_path.trim())
        })
    {
        opts.push(MonitorOption {
            mode: MonitorMode::Specific,
            device_path: cfg.monitor_device_path.trim().to_string(),
            label: format!(
                "Specific (Disconnected): {}",
                cfg.monitor_device_path.trim()
            ),
        });
    }

    opts
}

fn build_mic_options(mics: &[MicEndpointCandidate], cfg: &FlashClipConfig) -> Vec<MicOption> {
    let mut opts = vec![MicOption {
        endpoint_id: String::new(),
        label: "System Default Microphone".to_string(),
    }];

    for m in mics {
        let suffix = if m.is_default { " [Default]" } else { "" };
        opts.push(MicOption {
            endpoint_id: m.endpoint_id.clone(),
            label: format!("{}{suffix}", m.friendly_name),
        });
    }

    if !cfg.mic_endpoint_id.trim().is_empty()
        && !opts.iter().any(|o| {
            o.endpoint_id
                .eq_ignore_ascii_case(cfg.mic_endpoint_id.trim())
        })
    {
        opts.push(MicOption {
            endpoint_id: cfg.mic_endpoint_id.trim().to_string(),
            label: format!("Disconnected Microphone ({})", cfg.mic_endpoint_id.trim()),
        });
    }

    opts
}

impl SettingsWindowUserData {
    unsafe fn apply_fonts_and_layout(&self, _hwnd: HWND, dpi: u32) {
        unsafe {
            let (fnorm, fbold) = create_fonts(dpi);
            let (ctrls, old_norm, old_bold) = {
                let Ok(mut st) = self.state.try_borrow_mut() else {
                    if !fnorm.is_invalid() && !fnorm.0.is_null() {
                        let _ = DeleteObject(HGDIOBJ(fnorm.0));
                    }
                    if !fbold.is_invalid() && !fbold.0.is_null() {
                        let _ = DeleteObject(HGDIOBJ(fbold.0));
                    }
                    return;
                };
                let old_n = std::mem::replace(&mut st.font_normal, fnorm);
                let old_b = std::mem::replace(&mut st.font_bold, fbold);
                (st.ctrls, old_n, old_b)
            };

            let normal_ctrls = [
                ctrls.lbl_monitor,
                ctrls.cmb_monitor,
                ctrls.lbl_preset,
                ctrls.cmb_preset,
                ctrls.lbl_fps,
                ctrls.cmb_fps,
                ctrls.lbl_vbps,
                ctrls.edt_vbps_mbps,
                ctrls.chk_cursor,
                ctrls.lbl_buf_preset,
                ctrls.cmb_buf_preset,
                ctrls.lbl_buf_secs,
                ctrls.edt_buf_secs,
                ctrls.lbl_quick_secs,
                ctrls.edt_quick_secs,
                ctrls.lbl_ram_mode,
                ctrls.cmb_ram_mode,
                ctrls.lbl_fixed_mib,
                ctrls.edt_fixed_mib,
                ctrls.btn_fit_bitrate,
                ctrls.lbl_ram_estimate,
                ctrls.lbl_restart_impact,
                ctrls.lbl_audio_mode,
                ctrls.cmb_audio_mode,
                ctrls.chk_mic_enabled,
                ctrls.chk_mic_muted,
                ctrls.lbl_mic_device,
                ctrls.cmb_mic_device,
                ctrls.lbl_sys_gain,
                ctrls.edt_sys_gain,
                ctrls.lbl_mic_gain,
                ctrls.edt_mic_gain,
                ctrls.chk_play_sound,
                ctrls.lbl_quick_hk,
                ctrls.edt_quick_hk,
                ctrls.lbl_full_hk,
                ctrls.edt_full_hk,
                ctrls.lbl_mic_hk,
                ctrls.edt_mic_hk,
                ctrls.lbl_idle_mins,
                ctrls.edt_idle_mins,
                ctrls.chk_startup,
                ctrls.lbl_validation,
                ctrls.btn_apply,
                ctrls.btn_cancel,
            ];
            for c in normal_ctrls {
                if !c.0.is_null() {
                    let _ = SendMessageW(
                        c,
                        WM_SETFONT,
                        Some(WPARAM(fnorm.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            for c in [
                ctrls.grp_capture,
                ctrls.grp_memory,
                ctrls.grp_audio,
                ctrls.grp_shortcuts,
                ctrls.btn_ok,
            ] {
                if !c.0.is_null() {
                    let _ = SendMessageW(
                        c,
                        WM_SETFONT,
                        Some(WPARAM(fbold.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            if !old_norm.is_invalid() && !old_norm.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(old_norm.0));
            }
            if !old_bold.is_invalid() && !old_bold.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(old_bold.0));
            }

            let m = scale_dpi_px(14, dpi);
            let w = scale_dpi_px(584, dpi);
            let ix = m + scale_dpi_px(12, dpi);
            let iw = w - scale_dpi_px(24, dpi);
            let row_h = scale_dpi_px(24, dpi);
            let drop_h = scale_dpi_px(240, dpi);

            let mv = |ctrl: HWND, x: i32, y: i32, cw: i32, ch: i32| {
                if !ctrl.0.is_null() {
                    let _ = SetWindowPos(ctrl, None, x, y, cw, ch, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            };

            // 1. Capture Group:
            let mut y = m;
            let g1_h = scale_dpi_px(120, dpi);
            mv(ctrls.grp_capture, m, y, w, g1_h);

            let r1 = y + scale_dpi_px(24, dpi);
            mv(
                ctrls.lbl_monitor,
                ix,
                r1 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.cmb_monitor,
                ix + scale_dpi_px(114, dpi),
                r1,
                iw - scale_dpi_px(114, dpi),
                drop_h,
            );

            let r2 = y + scale_dpi_px(56, dpi);
            mv(
                ctrls.lbl_preset,
                ix,
                r2 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.cmb_preset,
                ix + scale_dpi_px(114, dpi),
                r2,
                scale_dpi_px(154, dpi),
                drop_h,
            );
            mv(
                ctrls.lbl_fps,
                ix + scale_dpi_px(280, dpi),
                r2 + scale_dpi_px(3, dpi),
                scale_dpi_px(38, dpi),
                row_h,
            );
            mv(
                ctrls.cmb_fps,
                ix + scale_dpi_px(320, dpi),
                r2,
                scale_dpi_px(86, dpi),
                drop_h,
            );
            mv(
                ctrls.lbl_vbps,
                ix + scale_dpi_px(416, dpi),
                r2 + scale_dpi_px(3, dpi),
                scale_dpi_px(82, dpi),
                row_h,
            );
            mv(
                ctrls.edt_vbps_mbps,
                ix + scale_dpi_px(500, dpi),
                r2,
                iw - scale_dpi_px(500, dpi),
                row_h,
            );

            let r3 = y + scale_dpi_px(88, dpi);
            mv(
                ctrls.chk_cursor,
                ix + scale_dpi_px(114, dpi),
                r3,
                scale_dpi_px(220, dpi),
                row_h,
            );

            // 2. Replay & Memory Group:
            y += g1_h + scale_dpi_px(8, dpi);
            let g2_h = scale_dpi_px(142, dpi);
            mv(ctrls.grp_memory, m, y, w, g2_h);

            let m1 = y + scale_dpi_px(24, dpi);
            mv(
                ctrls.lbl_buf_preset,
                ix,
                m1 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.cmb_buf_preset,
                ix + scale_dpi_px(114, dpi),
                m1,
                scale_dpi_px(154, dpi),
                drop_h,
            );
            mv(
                ctrls.lbl_buf_secs,
                ix + scale_dpi_px(280, dpi),
                m1 + scale_dpi_px(3, dpi),
                scale_dpi_px(66, dpi),
                row_h,
            );
            mv(
                ctrls.edt_buf_secs,
                ix + scale_dpi_px(348, dpi),
                m1,
                scale_dpi_px(58, dpi),
                row_h,
            );
            mv(
                ctrls.lbl_quick_secs,
                ix + scale_dpi_px(416, dpi),
                m1 + scale_dpi_px(3, dpi),
                scale_dpi_px(82, dpi),
                row_h,
            );
            mv(
                ctrls.edt_quick_secs,
                ix + scale_dpi_px(500, dpi),
                m1,
                iw - scale_dpi_px(500, dpi),
                row_h,
            );

            let m2 = y + scale_dpi_px(56, dpi);
            mv(
                ctrls.lbl_ram_mode,
                ix,
                m2 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.cmb_ram_mode,
                ix + scale_dpi_px(114, dpi),
                m2,
                scale_dpi_px(154, dpi),
                drop_h,
            );
            mv(
                ctrls.lbl_fixed_mib,
                ix + scale_dpi_px(280, dpi),
                m2 + scale_dpi_px(3, dpi),
                scale_dpi_px(66, dpi),
                row_h,
            );
            mv(
                ctrls.edt_fixed_mib,
                ix + scale_dpi_px(348, dpi),
                m2,
                scale_dpi_px(68, dpi),
                row_h,
            );
            mv(
                ctrls.btn_fit_bitrate,
                ix + scale_dpi_px(428, dpi),
                m2 - scale_dpi_px(1, dpi),
                iw - scale_dpi_px(428, dpi),
                scale_dpi_px(26, dpi),
            );

            mv(
                ctrls.lbl_ram_estimate,
                ix,
                y + scale_dpi_px(90, dpi),
                iw,
                scale_dpi_px(20, dpi),
            );
            mv(
                ctrls.lbl_restart_impact,
                ix,
                y + scale_dpi_px(112, dpi),
                iw,
                scale_dpi_px(20, dpi),
            );

            // 3. Audio, Microphone & Privacy Group:
            y += g2_h + scale_dpi_px(8, dpi);
            let g3_h = scale_dpi_px(148, dpi);
            mv(ctrls.grp_audio, m, y, w, g3_h);

            let a1 = y + scale_dpi_px(24, dpi);
            mv(
                ctrls.lbl_audio_mode,
                ix,
                a1 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.cmb_audio_mode,
                ix + scale_dpi_px(114, dpi),
                a1,
                iw - scale_dpi_px(114, dpi),
                drop_h,
            );

            let a2 = y + scale_dpi_px(56, dpi);
            mv(
                ctrls.chk_mic_enabled,
                ix + scale_dpi_px(114, dpi),
                a2,
                scale_dpi_px(200, dpi),
                row_h,
            );
            mv(
                ctrls.chk_mic_muted,
                ix + scale_dpi_px(326, dpi),
                a2,
                scale_dpi_px(210, dpi),
                row_h,
            );

            let a3 = y + scale_dpi_px(86, dpi);
            mv(
                ctrls.lbl_mic_device,
                ix,
                a3 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.cmb_mic_device,
                ix + scale_dpi_px(114, dpi),
                a3,
                iw - scale_dpi_px(114, dpi),
                drop_h,
            );

            let a4 = y + scale_dpi_px(118, dpi);
            mv(
                ctrls.lbl_sys_gain,
                ix,
                a4 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.edt_sys_gain,
                ix + scale_dpi_px(114, dpi),
                a4,
                scale_dpi_px(58, dpi),
                row_h,
            );
            mv(
                ctrls.lbl_mic_gain,
                ix + scale_dpi_px(188, dpi),
                a4 + scale_dpi_px(3, dpi),
                scale_dpi_px(88, dpi),
                row_h,
            );
            mv(
                ctrls.edt_mic_gain,
                ix + scale_dpi_px(278, dpi),
                a4,
                scale_dpi_px(58, dpi),
                row_h,
            );
            mv(
                ctrls.chk_play_sound,
                ix + scale_dpi_px(354, dpi),
                a4,
                scale_dpi_px(200, dpi),
                row_h,
            );

            // 4. Shortcuts & System Group:
            y += g3_h + scale_dpi_px(8, dpi);
            let g4_h = scale_dpi_px(118, dpi);
            mv(ctrls.grp_shortcuts, m, y, w, g4_h);

            let s1 = y + scale_dpi_px(24, dpi);
            mv(
                ctrls.lbl_quick_hk,
                ix,
                s1 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.edt_quick_hk,
                ix + scale_dpi_px(114, dpi),
                s1,
                scale_dpi_px(108, dpi),
                row_h,
            );
            mv(
                ctrls.lbl_full_hk,
                ix + scale_dpi_px(236, dpi),
                s1 + scale_dpi_px(3, dpi),
                scale_dpi_px(86, dpi),
                row_h,
            );
            mv(
                ctrls.edt_full_hk,
                ix + scale_dpi_px(324, dpi),
                s1,
                scale_dpi_px(108, dpi),
                row_h,
            );

            let s2 = y + scale_dpi_px(56, dpi);
            mv(
                ctrls.lbl_mic_hk,
                ix,
                s2 + scale_dpi_px(3, dpi),
                scale_dpi_px(110, dpi),
                row_h,
            );
            mv(
                ctrls.edt_mic_hk,
                ix + scale_dpi_px(114, dpi),
                s2,
                scale_dpi_px(108, dpi),
                row_h,
            );
            mv(
                ctrls.lbl_idle_mins,
                ix + scale_dpi_px(236, dpi),
                s2 + scale_dpi_px(3, dpi),
                scale_dpi_px(130, dpi),
                row_h,
            );
            mv(
                ctrls.edt_idle_mins,
                ix + scale_dpi_px(368, dpi),
                s2,
                scale_dpi_px(64, dpi),
                row_h,
            );

            let s3 = y + scale_dpi_px(86, dpi);
            mv(
                ctrls.chk_startup,
                ix + scale_dpi_px(114, dpi),
                s3,
                scale_dpi_px(280, dpi),
                row_h,
            );

            // Footer:
            y += g4_h + scale_dpi_px(8, dpi);
            mv(ctrls.lbl_validation, m, y, w, scale_dpi_px(20, dpi));

            y += scale_dpi_px(26, dpi);
            let btn_w = scale_dpi_px(98, dpi);
            let btn_h = scale_dpi_px(30, dpi);
            mv(
                ctrls.btn_ok,
                m + w - btn_w * 3 - scale_dpi_px(16, dpi),
                y,
                btn_w,
                btn_h,
            );
            mv(
                ctrls.btn_apply,
                m + w - btn_w * 2 - scale_dpi_px(8, dpi),
                y,
                btn_w,
                btn_h,
            );
            mv(ctrls.btn_cancel, m + w - btn_w, y, btn_w, btn_h);
        }
    }

    /// Populates controls from `cfg`. When `only_clean` is `Some(dirty)`, updates ONLY controls whose
    /// corresponding field has NOT been edited by the user in this open dialog!
    unsafe fn write_config_to_controls(
        &self,
        cfg: &FlashClipConfig,
        only_clean: Option<SettingsDirtyFields>,
    ) {
        unsafe {
            let (ctrls, monitor_options, fps_options, mic_options) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (
                    st.ctrls,
                    st.monitor_options.clone(),
                    st.fps_options.clone(),
                    st.mic_options.clone(),
                )
            };

            let should_write = |is_dirty: bool| -> bool {
                match only_clean {
                    None => true,
                    Some(_) => !is_dirty,
                }
            };
            let d = only_clean.unwrap_or_default();

            {
                let _sup = SuppressNotificationsGuard::enter(&self.suppress_notifications);

                if should_write(d.monitor) {
                    let mon_idx = monitor_options
                        .iter()
                        .position(|o| {
                            o.mode == cfg.monitor_mode
                                && (cfg.monitor_mode != MonitorMode::Specific
                                    || o.device_path
                                        .eq_ignore_ascii_case(cfg.monitor_device_path.trim()))
                        })
                        .unwrap_or(0);
                    let _ = SendMessageW(
                        ctrls.cmb_monitor,
                        CB_SETCURSEL,
                        Some(WPARAM(mon_idx)),
                        Some(LPARAM(0)),
                    );
                }

                if should_write(d.output_preset) {
                    let preset_idx = match cfg.output_preset {
                        OutputPreset::Native => 0,
                        OutputPreset::Fit1080p => 1,
                        OutputPreset::Fit720p => 2,
                    };
                    let _ = SendMessageW(
                        ctrls.cmb_preset,
                        CB_SETCURSEL,
                        Some(WPARAM(preset_idx)),
                        Some(LPARAM(0)),
                    );
                }

                if should_write(d.fps) {
                    let fps_idx = fps_options.iter().position(|&f| f == cfg.fps).unwrap_or(1);
                    let _ = SendMessageW(
                        ctrls.cmb_fps,
                        CB_SETCURSEL,
                        Some(WPARAM(fps_idx)),
                        Some(LPARAM(0)),
                    );
                }

                if should_write(d.video_bitrate) {
                    set_ctrl_text(
                        ctrls.edt_vbps_mbps,
                        &format_mbps_text(cfg.video_bitrate_bps),
                    );
                }
                if should_write(d.capture_cursor) {
                    set_checked(ctrls.chk_cursor, cfg.capture_cursor);
                }

                if should_write(d.buffer_seconds) {
                    let buf_preset_idx = BUFFER_PRESET_SECS
                        .iter()
                        .position(|&s| s == cfg.buffer_seconds)
                        .unwrap_or(BUFFER_PRESET_SECS.len());
                    let _ = SendMessageW(
                        ctrls.cmb_buf_preset,
                        CB_SETCURSEL,
                        Some(WPARAM(buf_preset_idx)),
                        Some(LPARAM(0)),
                    );
                    set_ctrl_text(ctrls.edt_buf_secs, &cfg.buffer_seconds.to_string());
                }
                if should_write(d.quick_seconds) {
                    set_ctrl_text(ctrls.edt_quick_secs, &cfg.quick_seconds.to_string());
                }

                if should_write(d.ram_mode) {
                    let ram_idx = match cfg.ram_mode {
                        RamMode::Auto => 0,
                        RamMode::Fixed => 1,
                    };
                    let _ = SendMessageW(
                        ctrls.cmb_ram_mode,
                        CB_SETCURSEL,
                        Some(WPARAM(ram_idx)),
                        Some(LPARAM(0)),
                    );
                }
                if should_write(d.max_ram_mib) {
                    set_ctrl_text(ctrls.edt_fixed_mib, &cfg.max_ram_mib.to_string());
                }
                let ram_sel = SendMessageW(
                    ctrls.cmb_ram_mode,
                    CB_GETCURSEL,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                )
                .0;
                let _ = EnableWindow(ctrls.edt_fixed_mib, ram_sel == 1);

                if should_write(d.audio_mode) {
                    let audio_idx = match cfg.audio_mode {
                        AudioMode::ExcludeDiscord => 0,
                        AudioMode::IncludeAll => 1,
                        AudioMode::GameOnly => 2,
                        AudioMode::VideoOnly => 3,
                    };
                    let _ = SendMessageW(
                        ctrls.cmb_audio_mode,
                        CB_SETCURSEL,
                        Some(WPARAM(audio_idx)),
                        Some(LPARAM(0)),
                    );
                }
                if should_write(d.mic_enabled) {
                    set_checked(ctrls.chk_mic_enabled, cfg.mic_enabled);
                }
                if should_write(d.mic_muted) {
                    set_checked(ctrls.chk_mic_muted, cfg.mic_muted);
                }
                if should_write(d.mic_endpoint_id) {
                    let mic_idx = mic_options
                        .iter()
                        .position(|m| {
                            m.endpoint_id
                                .eq_ignore_ascii_case(cfg.mic_endpoint_id.trim())
                        })
                        .unwrap_or(0);
                    let _ = SendMessageW(
                        ctrls.cmb_mic_device,
                        CB_SETCURSEL,
                        Some(WPARAM(mic_idx)),
                        Some(LPARAM(0)),
                    );
                }
                if should_write(d.system_gain) {
                    set_ctrl_text(
                        ctrls.edt_sys_gain,
                        &format!("{}", (cfg.system_gain * 100.0).round() as u32),
                    );
                }
                if should_write(d.mic_gain) {
                    set_ctrl_text(
                        ctrls.edt_mic_gain,
                        &format!("{}", (cfg.mic_gain * 100.0).round() as u32),
                    );
                }
                if should_write(d.play_sound) {
                    set_checked(ctrls.chk_play_sound, cfg.play_sound);
                }

                if should_write(d.quick_hotkey) {
                    set_ctrl_text(ctrls.edt_quick_hk, &cfg.quick_hotkey);
                }
                if should_write(d.full_hotkey) {
                    set_ctrl_text(ctrls.edt_full_hk, &cfg.full_hotkey);
                }
                if should_write(d.mic_mute_hotkey) {
                    set_ctrl_text(ctrls.edt_mic_hk, &cfg.mic_mute_hotkey);
                }
                if should_write(d.idle_minutes) {
                    set_ctrl_text(ctrls.edt_idle_mins, &cfg.idle_minutes.to_string());
                }
                if should_write(d.start_with_windows) {
                    set_checked(ctrls.chk_startup, cfg.start_with_windows);
                }

                update_audio_control_enablement_for_ctrls(&ctrls);
            }

            self.refresh_live_preview();
        }
    }

    unsafe fn collect_draft_from_controls(&self) -> Result<(FlashClipConfig, SettingsDirtyFields)> {
        unsafe {
            let (mut draft, dirty, ctrls, monitor_options, fps_options, mic_options) = {
                let st = self
                    .state
                    .try_borrow()
                    .map_err(|_| anyhow!("Settings state temporarily busy"))?;
                (
                    st.active_cfg.clone(),
                    st.dirty,
                    st.ctrls,
                    st.monitor_options.clone(),
                    st.fps_options.clone(),
                    st.mic_options.clone(),
                )
            };

            let mon_sel = SendMessageW(
                ctrls.cmb_monitor,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            if let Some(opt) = monitor_options.get(mon_sel.max(0) as usize) {
                draft.monitor_mode = opt.mode;
                if opt.mode == MonitorMode::Specific {
                    draft.monitor_device_path = opt.device_path.clone();
                } else if !is_persistent_monitor_device_path(&draft.monitor_device_path) {
                    draft.monitor_device_path.clear();
                }
            }

            let preset_sel = SendMessageW(
                ctrls.cmb_preset,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            draft.output_preset = match preset_sel {
                1 => OutputPreset::Fit1080p,
                2 => OutputPreset::Fit720p,
                _ => OutputPreset::Native,
            };

            let fps_sel = SendMessageW(
                ctrls.cmb_fps,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            if let Some(&fps) = fps_options.get(fps_sel.max(0) as usize) {
                draft.fps = fps;
            }

            let mbps_raw = read_ctrl_text(ctrls.edt_vbps_mbps);
            let mbps: f64 = mbps_raw
                .trim()
                .parse()
                .context("Video bitrate (Mbps) must be a valid number (1..=60)")?;
            if !mbps.is_finite() || !(1.0..=60.0).contains(&mbps) {
                bail!("Video bitrate must be between 1.0 and 60.0 Mbps");
            }
            draft.video_bitrate_bps = (mbps * 1_000_000.0).round() as u32;
            draft.capture_cursor = is_checked(ctrls.chk_cursor);

            let buf_raw = read_ctrl_text(ctrls.edt_buf_secs);
            let buf_secs: u32 = buf_raw
                .trim()
                .parse()
                .context("Replay Seconds must be an integer (5..=1800)")?;
            if !(5..=1_800).contains(&buf_secs) {
                bail!("Replay Seconds must be between 5 and 1800 seconds");
            }
            draft.buffer_seconds = buf_secs;

            let quick_raw = read_ctrl_text(ctrls.edt_quick_secs);
            let quick_secs: u32 = quick_raw
                .trim()
                .parse()
                .context("Quick Clip Seconds must be an integer (5..=60)")?;
            if !(5..=60).contains(&quick_secs) {
                bail!("Quick Clip Seconds must be between 5 and 60 seconds");
            }
            draft.quick_seconds = quick_secs;

            let ram_sel = SendMessageW(
                ctrls.cmb_ram_mode,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            draft.ram_mode = if ram_sel == 1 {
                RamMode::Fixed
            } else {
                RamMode::Auto
            };
            if draft.ram_mode == RamMode::Fixed {
                let mib_raw = read_ctrl_text(ctrls.edt_fixed_mib);
                let mib: usize = mib_raw
                    .trim()
                    .parse()
                    .context("Fixed RAM Cap (MiB) must be an integer (32..=16384)")?;
                if !(32..=16_384).contains(&mib) {
                    bail!("Fixed RAM Cap must be between 32 and 16384 MiB");
                }
                draft.max_ram_mib = mib;
            }

            let audio_sel = SendMessageW(
                ctrls.cmb_audio_mode,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            draft.audio_mode = match audio_sel {
                1 => AudioMode::IncludeAll,
                2 => AudioMode::GameOnly,
                3 => AudioMode::VideoOnly,
                _ => AudioMode::ExcludeDiscord,
            };

            draft.mic_enabled = is_checked(ctrls.chk_mic_enabled);
            draft.mic_muted = is_checked(ctrls.chk_mic_muted);
            let mic_sel = SendMessageW(
                ctrls.cmb_mic_device,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            if let Some(m) = mic_options.get(mic_sel.max(0) as usize) {
                draft.mic_endpoint_id = m.endpoint_id.clone();
            }

            let sys_g_pct: f32 = read_ctrl_text(ctrls.edt_sys_gain)
                .trim()
                .parse()
                .context("System Gain (%) must be a number (0..=400)")?;
            if !sys_g_pct.is_finite() || !(0.0..=400.0).contains(&sys_g_pct) {
                bail!("System Gain (%) must be between 0 and 400%");
            }
            draft.system_gain = (sys_g_pct / 100.0).clamp(0.0, 4.0);

            let mic_g_pct: f32 = read_ctrl_text(ctrls.edt_mic_gain)
                .trim()
                .parse()
                .context("Mic Gain (%) must be a number (0..=400)")?;
            if !mic_g_pct.is_finite() || !(0.0..=400.0).contains(&mic_g_pct) {
                bail!("Mic Gain (%) must be between 0 and 400%");
            }
            draft.mic_gain = (mic_g_pct / 100.0).clamp(0.0, 4.0);
            draft.play_sound = is_checked(ctrls.chk_play_sound);

            draft.quick_hotkey = read_ctrl_text(ctrls.edt_quick_hk).trim().to_string();
            draft.full_hotkey = read_ctrl_text(ctrls.edt_full_hk).trim().to_string();
            draft.mic_mute_hotkey = read_ctrl_text(ctrls.edt_mic_hk).trim().to_string();

            let idle_mins: u32 = read_ctrl_text(ctrls.edt_idle_mins)
                .trim()
                .parse()
                .context("Idle Auto-Pause (minutes) must be an integer (0..=1440)")?;
            if idle_mins > 1_440 {
                bail!("Idle Auto-Pause must be between 0 and 1440 minutes");
            }
            draft.idle_minutes = idle_mins;
            draft.start_with_windows = is_checked(ctrls.chk_startup);

            let active_base = self
                .state
                .try_borrow()
                .map(|st| st.active_cfg.clone())
                .unwrap_or_else(|_| draft.clone());
            let mut effective = merge_dirty_settings_onto_live(&active_base, &draft, &dirty);
            effective.validate_and_normalize()?;
            Ok((effective, dirty))
        }
    }

    unsafe fn refresh_live_preview(&self) {
        unsafe {
            if self.suppress_notifications.get() {
                return;
            }
            let fresh_mem_opt = probe_system_memory().ok();
            let (active_cfg, sys_mem, charged_bytes, ctrls) = {
                let Ok(mut st) = self.state.try_borrow_mut() else {
                    return;
                };
                if let Some(fm) = fresh_mem_opt {
                    st.sys_mem = fm;
                }
                (
                    st.active_cfg.clone(),
                    st.sys_mem,
                    st.charged_bytes,
                    st.ctrls,
                )
            };

            match self.collect_draft_from_controls() {
                Ok((draft, _dirty)) => {
                    match evaluate_settings_draft(&active_cfg, &draft, sys_mem, charged_bytes) {
                        Ok(eval) => {
                            let fit_opt = eval.budget.suggested_fit_video_bps;
                            if let Ok(mut st) = self.state.try_borrow_mut() {
                                st.suggested_fit_bps = fit_opt;
                            }
                            set_ctrl_text(ctrls.lbl_ram_estimate, &eval.ram_summary_line);
                            set_ctrl_text(ctrls.lbl_restart_impact, &eval.impact_summary_line);
                            set_ctrl_text(
                                ctrls.lbl_validation,
                                "Draft valid. Click Apply or OK to save.",
                            );
                            let _ = EnableWindow(ctrls.btn_fit_bitrate, fit_opt.is_some());
                        }
                        Err(e) => {
                            if let Ok(mut st) = self.state.try_borrow_mut() {
                                st.suggested_fit_bps = None;
                            }
                            let _ = EnableWindow(ctrls.btn_fit_bitrate, false);
                            set_ctrl_text(ctrls.lbl_validation, &format!("Budget error: {e}"));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.suggested_fit_bps = None;
                    }
                    let _ = EnableWindow(ctrls.btn_fit_bitrate, false);
                    set_ctrl_text(ctrls.lbl_validation, &format!("Check setting: {e}"));
                }
            }
        }
    }

    unsafe fn try_submit_apply(&self, close_on_success: bool) {
        unsafe {
            let lbl_val = self
                .state
                .try_borrow()
                .ok()
                .map(|st| st.ctrls.lbl_validation)
                .unwrap_or_default();
            match self.collect_draft_from_controls() {
                Ok((draft, dirty)) => {
                    let _ = self.event_tx.try_send(SettingsUiEvent::ApplyRequested {
                        draft: Box::new(draft),
                        dirty,
                        close_on_success,
                    });
                    self.wake.wake();
                }
                Err(e) => {
                    set_ctrl_text(lbl_val, &format!("Cannot apply: {e}"));
                }
            }
        }
    }

    fn mark_dirty<F: FnOnce(&mut SettingsDirtyFields)>(&self, f: F) {
        if let Ok(mut st) = self.state.try_borrow_mut() {
            f(&mut st.dirty);
        }
    }
}

unsafe fn update_audio_control_enablement_for_ctrls(ctrls: &SettingsControls) {
    unsafe {
        let audio_sel = SendMessageW(
            ctrls.cmb_audio_mode,
            CB_GETCURSEL,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
        .0;
        let has_audio = audio_sel != 3; // 3 == VideoOnly
        let mic_on = has_audio && is_checked(ctrls.chk_mic_enabled);
        let _ = EnableWindow(ctrls.chk_mic_enabled, has_audio);
        let _ = EnableWindow(ctrls.chk_mic_muted, mic_on);
        let _ = EnableWindow(ctrls.cmb_mic_device, mic_on);
        let _ = EnableWindow(ctrls.edt_sys_gain, has_audio);
        let _ = EnableWindow(ctrls.edt_mic_gain, mic_on);
    }
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                let slot_ptr = (*cs).lpCreateParams as *mut Option<Rc<SettingsWindowUserData>>;
                if !slot_ptr.is_null() {
                    let attached = attach_rc_userdata_on_nccreate(&mut *slot_ptr, |val| {
                        SetLastError(WIN32_ERROR(0));
                        let prev = SetWindowLongPtrW(hwnd, GWLP_USERDATA, val);
                        let err = GetLastError().0;
                        (prev, err)
                    });
                    if !attached {
                        return LRESULT(0);
                    }
                }
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        if msg == WM_NCDESTROY {
            if let Some(ud) = take_rc_userdata_on_ncdestroy::<SettingsWindowUserData>(hwnd)
                && ud.fully_initialized.replace(false)
            {
                let _ = ud.event_tx.try_send(SettingsUiEvent::WindowClosed);
                ud.wake.wake();
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let Some(ud) = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(hwnd) else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        if msg == WM_APP_TEST_REENTRANT_DESTROY {
            let _sup = SuppressNotificationsGuard::enter(&ud.suppress_notifications);
            let _ = DestroyWindow(hwnd);
            // `WM_NCDESTROY` already dropped the window's stored `Rc`; verify `ud` stays valid across `_sup` drop and state read:
            let fps = ud
                .state
                .try_borrow()
                .map(|st| st.active_cfg.fps as isize)
                .unwrap_or(0);
            let strong = Rc::strong_count(&ud) as isize;
            return LRESULT((strong << 16) | fps);
        }

        match msg {
            WM_DPICHANGED => {
                let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(96);
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    let r = *suggested;
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                ud.apply_fonts_and_layout(hwnd, new_dpi);
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;

                let ctrls = match ud.state.try_borrow() {
                    Ok(st) => st.ctrls,
                    Err(_) => return LRESULT(0),
                };

                if code == CBN_SELCHANGE {
                    if ud.suppress_notifications.get() {
                        return LRESULT(0);
                    }
                    match id {
                        IDC_CMB_BUF_PRESET => {
                            ud.mark_dirty(|d| d.buffer_seconds = true);
                            let sel = SendMessageW(
                                ctrls.cmb_buf_preset,
                                CB_GETCURSEL,
                                Some(WPARAM(0)),
                                Some(LPARAM(0)),
                            )
                            .0;
                            if let Some(&secs) = BUFFER_PRESET_SECS.get(sel.max(0) as usize) {
                                let _sup =
                                    SuppressNotificationsGuard::enter(&ud.suppress_notifications);
                                set_ctrl_text(ctrls.edt_buf_secs, &secs.to_string());
                            }
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_RAM_MODE => {
                            ud.mark_dirty(|d| {
                                d.ram_mode = true;
                                d.max_ram_mib = true;
                            });
                            let sel = SendMessageW(
                                ctrls.cmb_ram_mode,
                                CB_GETCURSEL,
                                Some(WPARAM(0)),
                                Some(LPARAM(0)),
                            )
                            .0;
                            let _ = EnableWindow(ctrls.edt_fixed_mib, sel == 1);
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_AUDIO_MODE => {
                            ud.mark_dirty(|d| d.audio_mode = true);
                            update_audio_control_enablement_for_ctrls(&ctrls);
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_MONITOR => {
                            ud.mark_dirty(|d| d.monitor = true);
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_PRESET => {
                            ud.mark_dirty(|d| d.output_preset = true);
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_FPS => {
                            ud.mark_dirty(|d| d.fps = true);
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_MIC_DEVICE => {
                            ud.mark_dirty(|d| d.mic_endpoint_id = true);
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        _ => {}
                    }
                }

                if code == EN_CHANGE {
                    if ud.suppress_notifications.get() {
                        return LRESULT(0);
                    }
                    if id == IDC_EDT_BUF_SECS {
                        ud.mark_dirty(|d| d.buffer_seconds = true);
                        if let Ok(secs) = read_ctrl_text(ctrls.edt_buf_secs).trim().parse::<u32>() {
                            let p_idx = BUFFER_PRESET_SECS
                                .iter()
                                .position(|&s| s == secs)
                                .unwrap_or(BUFFER_PRESET_SECS.len());
                            let _sup =
                                SuppressNotificationsGuard::enter(&ud.suppress_notifications);
                            let _ = SendMessageW(
                                ctrls.cmb_buf_preset,
                                CB_SETCURSEL,
                                Some(WPARAM(p_idx)),
                                Some(LPARAM(0)),
                            );
                        }
                        ud.refresh_live_preview();
                        return LRESULT(0);
                    }
                    let matched_edit = match id {
                        IDC_EDT_VBPS_MBPS => {
                            ud.mark_dirty(|d| d.video_bitrate = true);
                            true
                        }
                        IDC_EDT_QUICK_SECS => {
                            ud.mark_dirty(|d| d.quick_seconds = true);
                            true
                        }
                        IDC_EDT_FIXED_MIB => {
                            ud.mark_dirty(|d| d.max_ram_mib = true);
                            true
                        }
                        IDC_EDT_SYS_GAIN => {
                            ud.mark_dirty(|d| d.system_gain = true);
                            true
                        }
                        IDC_EDT_MIC_GAIN => {
                            ud.mark_dirty(|d| d.mic_gain = true);
                            true
                        }
                        IDC_EDT_QUICK_HK => {
                            ud.mark_dirty(|d| d.quick_hotkey = true);
                            true
                        }
                        IDC_EDT_FULL_HK => {
                            ud.mark_dirty(|d| d.full_hotkey = true);
                            true
                        }
                        IDC_EDT_MIC_HK => {
                            ud.mark_dirty(|d| d.mic_mute_hotkey = true);
                            true
                        }
                        IDC_EDT_IDLE_MINS => {
                            ud.mark_dirty(|d| d.idle_minutes = true);
                            true
                        }
                        _ => false,
                    };
                    if matched_edit {
                        ud.refresh_live_preview();
                        return LRESULT(0);
                    }
                }

                match id {
                    IDC_CHK_CURSOR => {
                        if !ud.suppress_notifications.get() {
                            ud.mark_dirty(|d| d.capture_cursor = true);
                            ud.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_CHK_MIC_ENABLED => {
                        if !ud.suppress_notifications.get() {
                            ud.mark_dirty(|d| d.mic_enabled = true);
                            update_audio_control_enablement_for_ctrls(&ctrls);
                            ud.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_CHK_MIC_MUTED => {
                        if !ud.suppress_notifications.get() {
                            ud.mark_dirty(|d| d.mic_muted = true);
                            ud.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_CHK_PLAY_SOUND => {
                        if !ud.suppress_notifications.get() {
                            ud.mark_dirty(|d| d.play_sound = true);
                            ud.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_CHK_STARTUP => {
                        if !ud.suppress_notifications.get() {
                            ud.mark_dirty(|d| d.start_with_windows = true);
                            ud.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_BTN_FIT_BITRATE => {
                        let fit_opt = ud
                            .state
                            .try_borrow()
                            .ok()
                            .and_then(|st| st.suggested_fit_bps);
                        if let Some(fit_bps) = fit_opt {
                            ud.mark_dirty(|d| d.video_bitrate = true);
                            let mbps = (fit_bps as f64) / 1_000_000.0;
                            {
                                let _sup =
                                    SuppressNotificationsGuard::enter(&ud.suppress_notifications);
                                set_ctrl_text(ctrls.edt_vbps_mbps, &format!("{mbps:.1}"));
                            }
                            ud.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_BTN_APPLY => {
                        ud.try_submit_apply(false);
                        return LRESULT(0);
                    }
                    x if x == IDOK.0 as usize => {
                        ud.try_submit_apply(true);
                        return LRESULT(0);
                    }
                    x if x == IDCANCEL.0 as usize => {
                        let _ = DestroyWindow(hwnd);
                        return LRESULT(0);
                    }
                    _ => {}
                }
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            _ => {}
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// Lazy on-demand native Win32 Settings window. Allocates zero windows/GDI objects while closed.
pub struct SettingsWindow {
    hwnd: HWND,
}

impl SettingsWindow {
    pub fn open(
        active_cfg: &FlashClipConfig,
        displays: &[DisplayCandidate],
        mics: &[MicEndpointCandidate],
        charged_bytes: usize,
        event_tx: Sender<SettingsUiEvent>,
        wake: UiWakeHandle,
        visible: bool,
    ) -> Result<Self> {
        Self::open_internal(
            active_cfg,
            displays,
            mics,
            charged_bytes,
            event_tx,
            wake,
            visible,
            None,
        )
        .0
    }

    /// Test-support constructor injecting a deterministic child-control creation failure at `fail_at_child_idx`
    /// (`0`-based) and returning `(Err(...), created_parent_hwnd)` to verify RAII `WindowCreationGuard`
    /// destroys the parent `HWND` and frees `GWLP_USERDATA` cleanly.
    pub fn open_with_fail_at_child_for_test(
        active_cfg: &FlashClipConfig,
        displays: &[DisplayCandidate],
        mics: &[MicEndpointCandidate],
        charged_bytes: usize,
        event_tx: Sender<SettingsUiEvent>,
        wake: UiWakeHandle,
        fail_at_child_idx: usize,
    ) -> (Result<Self>, HWND) {
        Self::open_internal(
            active_cfg,
            displays,
            mics,
            charged_bytes,
            event_tx,
            wake,
            false,
            Some(fail_at_child_idx),
        )
    }

    #[allow(clippy::too_many_arguments, clippy::field_reassign_with_default)]
    fn open_internal(
        active_cfg: &FlashClipConfig,
        displays: &[DisplayCandidate],
        mics: &[MicEndpointCandidate],
        charged_bytes: usize,
        event_tx: Sender<SettingsUiEvent>,
        wake: UiWakeHandle,
        visible: bool,
        fail_at_child_idx: Option<usize>,
    ) -> (Result<Self>, HWND) {
        let mut created_parent = HWND::default();
        let res = (|| -> Result<Self> {
            unsafe {
                let icc = INITCOMMONCONTROLSEX {
                    dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                    dwICC: ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
                };
                let _ = InitCommonControlsEx(&icc);

                let hinstance = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
                let class_name = w!("FlashClipNativeSettingsWindow");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(settings_wnd_proc),
                    hInstance: hinstance.into(),
                    hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as *mut core::ffi::c_void),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                let _ = windows::Win32::UI::WindowsAndMessaging::RegisterClassW(&wc);

                let sys_mem = probe_system_memory().unwrap_or(SystemMemorySnapshot {
                    total_phys_bytes: 16 * 1024 * 1024 * 1024,
                    avail_phys_bytes: 8 * 1024 * 1024 * 1024,
                    remaining_commit_bytes: 8 * 1024 * 1024 * 1024,
                });
                let monitor_options = build_monitor_options(displays, active_cfg);
                let mic_options = build_mic_options(mics, active_cfg);
                let mut fps_options = vec![30u32, 60, 120];
                if !fps_options.contains(&active_cfg.fps) {
                    fps_options.push(active_cfg.fps);
                    fps_options.sort_unstable();
                }

                let mut init_slot: Option<Rc<SettingsWindowUserData>> =
                    Some(SettingsWindowUserData::new(
                        active_cfg.clone(),
                        sys_mem,
                        charged_bytes,
                        monitor_options.clone(),
                        fps_options.clone(),
                        mic_options.clone(),
                        event_tx,
                        wake,
                    ));
                let slot_ptr: *mut Option<Rc<SettingsWindowUserData>> = &mut init_slot;

                let style =
                    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    w!("FlashClip Settings"),
                    style,
                    120,
                    100,
                    630,
                    670,
                    None,
                    None,
                    Some(hinstance.into()),
                    Some(slot_ptr.cast()),
                )
                .context("CreateWindowExW for SettingsWindow failed")?;

                if hwnd.0.is_null() {
                    return Err(anyhow!(
                        "CreateWindowExW returned null HWND for SettingsWindow"
                    ));
                }
                created_parent = hwnd;

                // Immediately arm RAII `WindowCreationGuard`: any early `?` below calls `DestroyWindow(hwnd)`
                // and synchronously triggers `WM_NCDESTROY`, freeing `GWLP_USERDATA` with zero leak!
                let hwnd_guard = WindowCreationGuard::new(hwnd);

                let Some(ud) = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(hwnd) else {
                    bail!("SettingsWindow missing GWLP_USERDATA");
                };

                let dpi = GetDpiForWindow(hwnd).max(96);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    120,
                    100,
                    scale_dpi_px(630, dpi),
                    scale_dpi_px(674, dpi),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );

                let mut child_seq = 0usize;
                let mut mk =
                    |cls: PCWSTR, txt: PCWSTR, st_flags: WINDOW_STYLE, id: usize| -> Result<HWND> {
                        let cur_idx = child_seq;
                        child_seq += 1;
                        if fail_at_child_idx == Some(cur_idx) {
                            bail!(
                                "Injected SettingsWindow child creation failure at index {cur_idx}"
                            );
                        }
                        CreateWindowExW(
                            WINDOW_EX_STYLE(0),
                            cls,
                            txt,
                            WS_CHILD | WS_VISIBLE | st_flags,
                            0,
                            0,
                            10,
                            10,
                            Some(hwnd),
                            Some(HMENU(id as *mut core::ffi::c_void)),
                            Some(hinstance.into()),
                            None,
                        )
                        .context("CreateWindowExW child control failed")
                    };

                let cmb_style = WS_TABSTOP
                    | WS_VSCROLL
                    | WINDOW_STYLE((CBS_DROPDOWNLIST | CBS_HASSTRINGS) as u32);
                let edt_style = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | 0x0080_0000);
                let chk_style = WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);

                let mut ctrls = SettingsControls::default();

                // 1. Capture controls (strictly ordered for clean Tab navigation):
                ctrls.grp_capture = mk(
                    w!("BUTTON"),
                    w!("Capture"),
                    WINDOW_STYLE(BS_GROUPBOX as u32),
                    0,
                )?;
                ctrls.lbl_monitor = mk(w!("STATIC"), w!("Monitor Source:"), WINDOW_STYLE(0), 0)?;
                ctrls.cmb_monitor = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_MONITOR)?;
                ctrls.lbl_preset = mk(w!("STATIC"), w!("Output Size:"), WINDOW_STYLE(0), 0)?;
                ctrls.cmb_preset = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_PRESET)?;
                ctrls.lbl_fps = mk(w!("STATIC"), w!("FPS:"), WINDOW_STYLE(0), 0)?;
                ctrls.cmb_fps = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_FPS)?;
                ctrls.lbl_vbps = mk(w!("STATIC"), w!("Video Mbps:"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_vbps_mbps = mk(w!("EDIT"), w!("14"), edt_style, IDC_EDT_VBPS_MBPS)?;
                ctrls.chk_cursor = mk(
                    w!("BUTTON"),
                    w!("Capture Mouse Cursor"),
                    chk_style,
                    IDC_CHK_CURSOR,
                )?;

                // 2. Replay & Memory controls:
                ctrls.grp_memory = mk(
                    w!("BUTTON"),
                    w!("Replay & Memory Budget"),
                    WINDOW_STYLE(BS_GROUPBOX as u32),
                    0,
                )?;
                ctrls.lbl_buf_preset = mk(w!("STATIC"), w!("Replay Length:"), WINDOW_STYLE(0), 0)?;
                ctrls.cmb_buf_preset = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_BUF_PRESET)?;
                ctrls.lbl_buf_secs = mk(w!("STATIC"), w!("Seconds:"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_buf_secs = mk(w!("EDIT"), w!("45"), edt_style, IDC_EDT_BUF_SECS)?;
                ctrls.lbl_quick_secs = mk(w!("STATIC"), w!("Quick Cut (s):"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_quick_secs = mk(w!("EDIT"), w!("20"), edt_style, IDC_EDT_QUICK_SECS)?;
                ctrls.lbl_ram_mode = mk(w!("STATIC"), w!("RAM Policy:"), WINDOW_STYLE(0), 0)?;
                ctrls.cmb_ram_mode = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_RAM_MODE)?;
                ctrls.lbl_fixed_mib = mk(w!("STATIC"), w!("Fixed MiB:"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_fixed_mib = mk(w!("EDIT"), w!("256"), edt_style, IDC_EDT_FIXED_MIB)?;
                ctrls.btn_fit_bitrate = mk(
                    w!("BUTTON"),
                    w!("Fit Bitrate"),
                    WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    IDC_BTN_FIT_BITRATE,
                )?;
                ctrls.lbl_ram_estimate = mk(w!("STATIC"), w!(""), WINDOW_STYLE(0), 0)?;
                ctrls.lbl_restart_impact = mk(w!("STATIC"), w!(""), WINDOW_STYLE(0), 0)?;

                // 3. Audio, Mic & Privacy controls:
                ctrls.grp_audio = mk(
                    w!("BUTTON"),
                    w!("Audio, Microphone & Privacy"),
                    WINDOW_STYLE(BS_GROUPBOX as u32),
                    0,
                )?;
                ctrls.lbl_audio_mode = mk(w!("STATIC"), w!("System Audio:"), WINDOW_STYLE(0), 0)?;
                ctrls.cmb_audio_mode = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_AUDIO_MODE)?;
                ctrls.chk_mic_enabled = mk(
                    w!("BUTTON"),
                    w!("Enable Microphone (Opt-in)"),
                    chk_style,
                    IDC_CHK_MIC_ENABLED,
                )?;
                ctrls.chk_mic_muted = mk(
                    w!("BUTTON"),
                    w!("Mute Microphone Live"),
                    chk_style,
                    IDC_CHK_MIC_MUTED,
                )?;
                ctrls.lbl_mic_device = mk(w!("STATIC"), w!("Mic Input:"), WINDOW_STYLE(0), 0)?;
                ctrls.cmb_mic_device = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_MIC_DEVICE)?;
                ctrls.lbl_sys_gain = mk(w!("STATIC"), w!("System Vol (%):"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_sys_gain = mk(w!("EDIT"), w!("100"), edt_style, IDC_EDT_SYS_GAIN)?;
                ctrls.lbl_mic_gain = mk(w!("STATIC"), w!("Mic Vol (%):"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_mic_gain = mk(w!("EDIT"), w!("100"), edt_style, IDC_EDT_MIC_GAIN)?;
                ctrls.chk_play_sound = mk(
                    w!("BUTTON"),
                    w!("Play Chime on Save/Copy"),
                    chk_style,
                    IDC_CHK_PLAY_SOUND,
                )?;

                // 4. Shortcuts & System controls:
                ctrls.grp_shortcuts = mk(
                    w!("BUTTON"),
                    w!("Shortcuts & System"),
                    WINDOW_STYLE(BS_GROUPBOX as u32),
                    0,
                )?;
                ctrls.lbl_quick_hk = mk(w!("STATIC"), w!("Quick Discord:"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_quick_hk = mk(w!("EDIT"), w!("F8"), edt_style, IDC_EDT_QUICK_HK)?;
                ctrls.lbl_full_hk = mk(w!("STATIC"), w!("Full Replay:"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_full_hk = mk(w!("EDIT"), w!("Alt+F10"), edt_style, IDC_EDT_FULL_HK)?;
                ctrls.lbl_mic_hk = mk(w!("STATIC"), w!("Mic Mute Key:"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_mic_hk = mk(w!("EDIT"), w!(""), edt_style, IDC_EDT_MIC_HK)?;
                ctrls.lbl_idle_mins =
                    mk(w!("STATIC"), w!("Idle Pause (min):"), WINDOW_STYLE(0), 0)?;
                ctrls.edt_idle_mins = mk(w!("EDIT"), w!("0"), edt_style, IDC_EDT_IDLE_MINS)?;
                ctrls.chk_startup = mk(
                    w!("BUTTON"),
                    w!("Start FlashClip with Windows (--tray)"),
                    chk_style,
                    IDC_CHK_STARTUP,
                )?;

                // Footer:
                ctrls.lbl_validation = mk(w!("STATIC"), w!(""), WINDOW_STYLE(0), 0)?;
                ctrls.btn_ok = mk(
                    w!("BUTTON"),
                    w!("OK"),
                    WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                    IDOK.0 as usize,
                )?;
                ctrls.btn_apply = mk(
                    w!("BUTTON"),
                    w!("Apply"),
                    WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    IDC_BTN_APPLY,
                )?;
                ctrls.btn_cancel = mk(
                    w!("BUTTON"),
                    w!("Cancel"),
                    WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                    IDCANCEL.0 as usize,
                )?;

                {
                    let _sup = SuppressNotificationsGuard::enter(&ud.suppress_notifications);
                    for m in &monitor_options {
                        add_combo_item(ctrls.cmb_monitor, &m.label);
                    }
                    for p in [
                        "Native Display Resolution",
                        "Fit 1080p (1920×1080)",
                        "Fit 720p (1280×720)",
                    ] {
                        add_combo_item(ctrls.cmb_preset, p);
                    }
                    for &fps in &fps_options {
                        add_combo_item(ctrls.cmb_fps, &format!("{fps} FPS"));
                    }
                    for label in [
                        "30 Seconds",
                        "45 Seconds",
                        "1 Minute (60s)",
                        "2 Minutes (120s)",
                        "3 Minutes (180s)",
                        "5 Minutes (300s)",
                        "10 Minutes (600s)",
                        "Custom Seconds",
                    ] {
                        add_combo_item(ctrls.cmb_buf_preset, label);
                    }
                    for rm in ["Auto RAM Ceiling (Recommended)", "Fixed RAM Cap (MiB)"] {
                        add_combo_item(ctrls.cmb_ram_mode, rm);
                    }
                    for am in [
                        "Exclude Discord Desktop (Mutes if unavailable)",
                        "Include All Audio (Party / Friends)",
                        "Active Game Audio Only",
                        "Video Only (Audio Off)",
                    ] {
                        add_combo_item(ctrls.cmb_audio_mode, am);
                    }
                    for mic in &mic_options {
                        add_combo_item(ctrls.cmb_mic_device, &mic.label);
                    }
                }

                {
                    let mut st = ud
                        .state
                        .try_borrow_mut()
                        .map_err(|_| anyhow!("SettingsWindow state unexpectedly borrowed"))?;
                    st.ctrls = ctrls;
                }

                ud.apply_fonts_and_layout(hwnd, dpi);
                ud.write_config_to_controls(active_cfg, None);
                ud.fully_initialized.set(true);

                if visible {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                }

                let disarmed = hwnd_guard.disarm();
                Ok(Self { hwnd: disarmed })
            }
        })();
        (res, created_parent)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn is_alive(&self) -> bool {
        !self.hwnd.0.is_null() && unsafe { IsWindow(Some(self.hwnd)).as_bool() }
    }

    pub fn focus(&self) {
        if self.is_alive() {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
    }

    pub fn buffer_seconds_edit_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.edt_buf_secs)
        }
    }

    pub fn monitor_combo_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.cmb_monitor)
        }
    }

    pub fn trigger_apply_for_test(&self, close_on_success: bool) {
        if !self.is_alive() {
            return;
        }
        let id = if close_on_success {
            IDOK.0 as usize
        } else {
            IDC_BTN_APPLY
        };
        unsafe {
            let _ = SendMessageW(self.hwnd, WM_COMMAND, Some(WPARAM(id)), Some(LPARAM(0)));
        }
    }

    /// Synchronizes external live configuration changes (from global Mic Mute hotkey, Tray toggles,
    /// or `ReloadConfig`) into an open `SettingsWindow` immediately without touching user-dirty fields!
    pub fn sync_external_live_config(&self, live_cfg: &FlashClipConfig) {
        if !self.is_alive() {
            return;
        }
        unsafe {
            let Some(ud) = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd) else {
                return;
            };
            let dirty = {
                let Ok(mut st) = ud.state.try_borrow_mut() else {
                    return;
                };
                st.active_cfg = live_cfg.clone();
                st.dirty
            };
            ud.write_config_to_controls(live_cfg, Some(dirty));
        }
    }

    /// Reports the outcome of an Apply / OK transaction back to the open window.
    /// On error (e.g. OS hotkey conflict), keeps the window open and displays the rollback message!
    pub fn notify_apply_outcome(
        &self,
        accepted_cfg: Option<&FlashClipConfig>,
        status_msg: &str,
        close_window: bool,
    ) {
        if !self.is_alive() {
            return;
        }
        unsafe {
            if close_window && accepted_cfg.is_some() {
                let _ = DestroyWindow(self.hwnd);
                return;
            }
            if let Some(ud) = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd) {
                let lbl_val = {
                    let Ok(mut st) = ud.state.try_borrow_mut() else {
                        return;
                    };
                    if let Some(new_active) = accepted_cfg {
                        st.active_cfg = new_active.clone();
                        st.dirty = SettingsDirtyFields::default();
                    }
                    st.ctrls.lbl_validation
                };
                if let Some(new_active) = accepted_cfg {
                    ud.write_config_to_controls(new_active, None);
                }
                set_ctrl_text(lbl_val, status_msg);
            }
        }
    }
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        if self.is_alive() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
