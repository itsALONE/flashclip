use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use windows::Win32::Foundation::{
    COLORREF, GetLastError, HWND, LPARAM, LRESULT, RECT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{HDC, InvalidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx, MEASUREITEMSTRUCT, ODT_BUTTON, ODT_COMBOBOX,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL,
    CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST, CBS_HASSTRINGS, CBS_OWNERDRAWFIXED,
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL,
    GWLP_USERDATA, GetWindowTextLengthW, GetWindowTextW, HMENU, IDCANCEL, IDOK, IsWindow,
    SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC,
    WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MEASUREITEM, WM_NCCREATE,
    WM_NCDESTROY, WM_PAINT, WM_SETFONT, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows_core::{HSTRING, PCWSTR, w};

use crate::audio::MicEndpointCandidate;
use crate::budget::{
    ReplayBudgetPlan, SystemMemorySnapshot, plan_replay_budget, probe_system_memory,
};
use crate::config::{
    AudioMode, FlashClipConfig, MonitorMode, OutputPreset, QualityPreset, RamMode,
    format_capture_quality_guidance, infer_quality_preset, is_persistent_monitor_device_path,
    recommended_video_mbps,
};
use crate::control_window::{
    UiWakeHandle, WM_APP_TEST_REENTRANT_DESTROY, WindowCreationGuard,
    attach_rc_userdata_on_nccreate, clone_rc_userdata_from_hwnd, take_rc_userdata_on_ncdestroy,
};
use crate::display::{DisplayCandidate, compute_output_dimensions};
use crate::preview::{QualityPreviewRequest, default_quality_preview_path};
use crate::ui_theme::{
    CB_SETITEMHEIGHT_MSG, CB_SETMINVISIBLE_MSG, CLR_ACCENT, CLR_ACCENT_LIGHT, CLR_CANVAS, CLR_CARD,
    CLR_DROPDOWN_BG, CLR_INPUT_BG, CLR_INPUT_DISABLED, CLR_STATUS_ERR, CLR_STATUS_OK,
    CLR_STATUS_WARN, CLR_TEXT_DISABLED, CLR_TEXT_PRIMARY, CLR_TEXT_SECONDARY, DC_HASDEFID_FLAG,
    DM_GETDEFID_MSG, DarkThemeResources, EditBoxSpec, InsetBannerSpec, STATIC_CLEAN_STYLE,
    SectionCardSpec, apply_ctl_color, apply_win11_dark_window_chrome, delete_font_array,
    draw_dark_combobox_list_item, draw_dark_owner_button, focus_padded_edit_on_parent_click,
    install_dark_button_subclass, install_dark_checkbox_subclass, install_dark_combobox_subclass,
    install_dark_edit_subclass, paint_dark_dialog_surface, paint_hwnd_double_buffered,
    position_padded_edit_control, resize_window_to_client_area, should_route_enter_to_default_cta,
};

const SETTINGS_CLIENT_W_96: i32 = 772;
const SETTINGS_CLIENT_H_96: i32 = 834;
/// Word-wrapping `STATIC` style (`SS_LEFT | SS_NOPREFIX`, without `SS_ENDELLIPSIS`) for the 2-line footer status label.
const STATIC_WRAP_NOPREFIX_STYLE: u32 = 0x0000_0080;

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
    pub record_hotkey: bool,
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
    if dirty.record_hotkey {
        merged.record_hotkey = ui_draft.record_hotkey.clone();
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
        || active.record_hotkey != draft.record_hotkey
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
    PreviewRequested(Box<QualityPreviewRequest>),
    WindowClosed,
}

#[derive(Debug, Clone)]
struct MonitorOption {
    mode: MonitorMode,
    device_path: String,
    label: String,
    native_w: u32,
    native_h: u32,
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
const IDC_CMB_QUALITY: usize = 306;
const IDC_BTN_TEST_PREVIEW: usize = 307;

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
const IDC_EDT_RECORD_HK: usize = 335;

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

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum ValidationTone {
    #[default]
    Neutral,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Copy, Default)]
struct SettingsControls {
    // 1. Capture card:
    lbl_monitor: HWND,
    cmb_monitor: HWND,
    lbl_preset: HWND,
    cmb_preset: HWND,
    lbl_fps: HWND,
    cmb_fps: HWND,
    lbl_quality: HWND,
    cmb_quality: HWND,
    lbl_vbps: HWND,
    edt_vbps_mbps: HWND,
    btn_test_preview: HWND,
    lbl_quality_hint: HWND,
    chk_cursor: HWND,

    // 2. Replay & Memory card:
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

    // 3. Audio, Microphone & Privacy card:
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

    // 4. Shortcuts & System card:
    lbl_quick_hk: HWND,
    edt_quick_hk: HWND,
    lbl_full_hk: HWND,
    edt_full_hk: HWND,
    lbl_record_hk: HWND,
    edt_record_hk: HWND,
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
    hwnd: HWND,
    dpi: u32,
    active_cfg: FlashClipConfig,
    dirty: SettingsDirtyFields,
    sys_mem: SystemMemorySnapshot,
    charged_bytes: usize,
    monitor_options: Vec<MonitorOption>,
    fps_options: Vec<u32>,
    mic_options: Vec<MicOption>,
    suggested_fit_bps: Option<u32>,
    selected_quality_preset: QualityPreset,
    preview_running: bool,
    ram_has_shortfall: bool,
    impact_tone_color: COLORREF,
    validation_tone: ValidationTone,
    theme: DarkThemeResources,
    cards: [SectionCardSpec; 4],
    telemetry_banner: InsetBannerSpec,
    edit_boxes: [EditBoxSpec; 11],
    ctrls: SettingsControls,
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
        let theme = unsafe { DarkThemeResources::new(96) };
        Rc::new(Self {
            suppress_notifications: Cell::new(false),
            fully_initialized: Cell::new(false),
            event_tx,
            wake,
            state: RefCell::new(SettingsWindowState {
                hwnd: HWND::default(),
                dpi: 96,
                active_cfg,
                dirty: SettingsDirtyFields::default(),
                sys_mem,
                charged_bytes,
                monitor_options,
                fps_options,
                mic_options,
                suggested_fit_bps: None,
                selected_quality_preset: QualityPreset::Custom,
                preview_running: false,
                ram_has_shortfall: false,
                impact_tone_color: CLR_TEXT_SECONDARY,
                validation_tone: ValidationTone::Neutral,
                theme,
                cards: [SectionCardSpec {
                    rect: RECT::default(),
                    title: "",
                }; 4],
                telemetry_banner: InsetBannerSpec {
                    rect: RECT::default(),
                    accent_color: CLR_ACCENT,
                },
                edit_boxes: [EditBoxSpec {
                    hwnd: HWND::default(),
                    box_rect: RECT::default(),
                }; 11],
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
            let _ = InvalidateRect(Some(hwnd), None, true);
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
    let (pri_w, pri_h) = displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.first())
        .map(|d| (d.width.max(64), d.height.max(64)))
        .unwrap_or((1920, 1080));

    let mut opts = vec![
        MonitorOption {
            mode: MonitorMode::Primary,
            device_path: String::new(),
            label: "Primary Monitor (Default)".to_string(),
            native_w: pri_w,
            native_h: pri_h,
        },
        MonitorOption {
            mode: MonitorMode::ActiveGame,
            device_path: String::new(),
            label: "Active Game Monitor (Auto-Follow)".to_string(),
            native_w: pri_w,
            native_h: pri_h,
        },
    ];

    for d in displays {
        let trimmed_path = d.device_path.trim();
        let nw = d.width.max(64);
        let nh = d.height.max(64);
        if is_persistent_monitor_device_path(trimmed_path) {
            opts.push(MonitorOption {
                mode: MonitorMode::Specific,
                device_path: trimmed_path.to_string(),
                label: format!("Specific: {}", d.display_label()),
                native_w: nw,
                native_h: nh,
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
                native_w: nw,
                native_h: nh,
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
            native_w: pri_w,
            native_h: pri_h,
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
    unsafe fn apply_fonts_and_layout(&self, hwnd: HWND, dpi: u32) {
        unsafe {
            let (ctrls, fnorm, fsemi, old_fonts) = {
                let Ok(mut st) = self.state.try_borrow_mut() else {
                    return;
                };
                st.hwnd = hwnd;
                st.dpi = dpi;
                let old = st.theme.replace_fonts_for_dpi(dpi);
                (st.ctrls, st.theme.font_normal, st.theme.font_semibold, old)
            };

            let normal_ctrls = [
                ctrls.lbl_monitor,
                ctrls.cmb_monitor,
                ctrls.lbl_preset,
                ctrls.cmb_preset,
                ctrls.lbl_fps,
                ctrls.cmb_fps,
                ctrls.lbl_quality,
                ctrls.cmb_quality,
                ctrls.lbl_vbps,
                ctrls.edt_vbps_mbps,
                ctrls.btn_test_preview,
                ctrls.lbl_quality_hint,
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
                ctrls.lbl_record_hk,
                ctrls.edt_record_hk,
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
            for c in [ctrls.lbl_ram_estimate, ctrls.btn_ok] {
                if !c.0.is_null() {
                    let _ = SendMessageW(
                        c,
                        WM_SETFONT,
                        Some(WPARAM(fsemi.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }

            // Set uniform 32px closed height and 28px dark dropdown item height across all comboboxes:
            let closed_inner_h = scale_dpi_px(26, dpi) as isize;
            let list_item_h = scale_dpi_px(28, dpi) as isize;
            for cmb in [
                ctrls.cmb_monitor,
                ctrls.cmb_preset,
                ctrls.cmb_fps,
                ctrls.cmb_quality,
                ctrls.cmb_buf_preset,
                ctrls.cmb_ram_mode,
                ctrls.cmb_audio_mode,
                ctrls.cmb_mic_device,
            ] {
                if !cmb.0.is_null() {
                    let _ = SendMessageW(
                        cmb,
                        CB_SETITEMHEIGHT_MSG,
                        Some(WPARAM((-1isize) as usize)),
                        Some(LPARAM(closed_inner_h)),
                    );
                    let _ = SendMessageW(
                        cmb,
                        CB_SETITEMHEIGHT_MSG,
                        Some(WPARAM(0)),
                        Some(LPARAM(list_item_h)),
                    );
                    let _ =
                        SendMessageW(cmb, CB_SETMINVISIBLE_MSG, Some(WPARAM(16)), Some(LPARAM(0)));
                }
            }

            delete_font_array(old_fonts);

            let m = scale_dpi_px(16, dpi);
            let w = scale_dpi_px(740, dpi);
            let ix = m + scale_dpi_px(18, dpi);
            let iw = w - scale_dpi_px(36, dpi); // 704px @ 96 DPI
            let lbl_col = scale_dpi_px(124, dpi);
            let cx = ix + scale_dpi_px(130, dpi);
            let full_cw = iw - scale_dpi_px(130, dpi); // 574px @ 96 DPI
            let ctrl_h = scale_dpi_px(32, dpi);
            let chk_h = scale_dpi_px(26, dpi);
            let lbl_h = scale_dpi_px(19, dpi);
            let lbl_dy = scale_dpi_px(7, dpi);
            let drop_h = scale_dpi_px(320, dpi);

            let mv = |ctrl: HWND, x: i32, y: i32, cw: i32, ch: i32| {
                if !ctrl.0.is_null() {
                    let _ = SetWindowPos(ctrl, None, x, y, cw, ch, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            };

            let mut cards = [SectionCardSpec {
                rect: RECT::default(),
                title: "",
            }; 4];
            let mut edits = [EditBoxSpec {
                hwnd: HWND::default(),
                box_rect: RECT::default(),
            }; 11];

            // 1. Capture Card:
            let mut y = scale_dpi_px(14, dpi);
            let g1_h = scale_dpi_px(214, dpi);
            cards[0] = SectionCardSpec {
                rect: RECT {
                    left: m,
                    top: y,
                    right: m + w,
                    bottom: y + g1_h,
                },
                title: "Capture",
            };

            let r1 = y + scale_dpi_px(43, dpi);
            mv(ctrls.lbl_monitor, ix, r1 + lbl_dy, lbl_col, lbl_h);
            mv(ctrls.cmb_monitor, cx, r1, full_cw, drop_h);

            let r2 = y + scale_dpi_px(81, dpi);
            mv(ctrls.lbl_preset, ix, r2 + lbl_dy, lbl_col, lbl_h);
            // 320px wide — displays "Native Display Resolution" and "4K (2160p — 3840×2160)" in full without clipping:
            mv(ctrls.cmb_preset, cx, r2, scale_dpi_px(320, dpi), drop_h);
            mv(
                ctrls.lbl_fps,
                cx + scale_dpi_px(338, dpi),
                r2 + lbl_dy,
                scale_dpi_px(42, dpi),
                lbl_h,
            );
            mv(
                ctrls.cmb_fps,
                cx + scale_dpi_px(382, dpi),
                r2,
                full_cw - scale_dpi_px(382, dpi),
                drop_h,
            );

            let r3 = y + scale_dpi_px(119, dpi);
            mv(ctrls.lbl_quality, ix, r3 + lbl_dy, lbl_col, lbl_h);
            // 224px wide — displays "Balanced (Recommended)" cleanly without truncation:
            mv(ctrls.cmb_quality, cx, r3, scale_dpi_px(224, dpi), drop_h);
            mv(
                ctrls.lbl_vbps,
                cx + scale_dpi_px(240, dpi),
                r3 + lbl_dy,
                scale_dpi_px(84, dpi),
                lbl_h,
            );
            edits[0] = position_padded_edit_control(
                ctrls.edt_vbps_mbps,
                cx + scale_dpi_px(326, dpi),
                r3,
                scale_dpi_px(116, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.btn_test_preview,
                cx + scale_dpi_px(454, dpi),
                r3,
                full_cw - scale_dpi_px(454, dpi),
                ctrl_h,
            );

            let r4 = y + scale_dpi_px(156, dpi);
            mv(ctrls.lbl_quality_hint, cx, r4, full_cw, lbl_h);

            let r5 = y + scale_dpi_px(180, dpi);
            mv(ctrls.chk_cursor, cx, r5, scale_dpi_px(260, dpi), chk_h);

            // 2. Replay & Memory Budget Card:
            y += g1_h + scale_dpi_px(8, dpi);
            let g2_h = scale_dpi_px(174, dpi);
            cards[1] = SectionCardSpec {
                rect: RECT {
                    left: m,
                    top: y,
                    right: m + w,
                    bottom: y + g2_h,
                },
                title: "Replay & Memory Budget",
            };

            let m1 = y + scale_dpi_px(43, dpi);
            mv(ctrls.lbl_buf_preset, ix, m1 + lbl_dy, lbl_col, lbl_h);
            mv(ctrls.cmb_buf_preset, cx, m1, scale_dpi_px(216, dpi), drop_h);
            mv(
                ctrls.lbl_buf_secs,
                cx + scale_dpi_px(232, dpi),
                m1 + lbl_dy,
                scale_dpi_px(64, dpi),
                lbl_h,
            );
            edits[1] = position_padded_edit_control(
                ctrls.edt_buf_secs,
                cx + scale_dpi_px(298, dpi),
                m1,
                scale_dpi_px(82, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.lbl_quick_secs,
                cx + scale_dpi_px(396, dpi),
                m1 + lbl_dy,
                scale_dpi_px(98, dpi),
                lbl_h,
            );
            edits[2] = position_padded_edit_control(
                ctrls.edt_quick_secs,
                cx + scale_dpi_px(498, dpi),
                m1,
                full_cw - scale_dpi_px(498, dpi),
                ctrl_h,
                dpi,
            );

            let m2 = y + scale_dpi_px(81, dpi);
            mv(ctrls.lbl_ram_mode, ix, m2 + lbl_dy, lbl_col, lbl_h);
            // 276px wide — displays "Auto RAM Ceiling (Recommended)" in full without truncation:
            mv(ctrls.cmb_ram_mode, cx, m2, scale_dpi_px(276, dpi), drop_h);
            mv(
                ctrls.lbl_fixed_mib,
                cx + scale_dpi_px(290, dpi),
                m2 + lbl_dy,
                scale_dpi_px(72, dpi),
                lbl_h,
            );
            edits[3] = position_padded_edit_control(
                ctrls.edt_fixed_mib,
                cx + scale_dpi_px(364, dpi),
                m2,
                scale_dpi_px(86, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.btn_fit_bitrate,
                cx + scale_dpi_px(462, dpi),
                m2,
                full_cw - scale_dpi_px(462, dpi),
                ctrl_h,
            );

            let banner_top = y + scale_dpi_px(120, dpi);
            let banner_h = scale_dpi_px(44, dpi);
            let banner_rc = RECT {
                left: ix,
                top: banner_top,
                right: ix + iw,
                bottom: banner_top + banner_h,
            };
            mv(
                ctrls.lbl_ram_estimate,
                ix + scale_dpi_px(14, dpi),
                banner_top + scale_dpi_px(4, dpi),
                iw - scale_dpi_px(24, dpi),
                scale_dpi_px(18, dpi),
            );
            mv(
                ctrls.lbl_restart_impact,
                ix + scale_dpi_px(14, dpi),
                banner_top + scale_dpi_px(23, dpi),
                iw - scale_dpi_px(24, dpi),
                scale_dpi_px(18, dpi),
            );

            // 3. Audio, Microphone & Privacy Card:
            y += g2_h + scale_dpi_px(8, dpi);
            let g3_h = scale_dpi_px(186, dpi);
            cards[2] = SectionCardSpec {
                rect: RECT {
                    left: m,
                    top: y,
                    right: m + w,
                    bottom: y + g3_h,
                },
                title: "Audio, Microphone & Privacy",
            };

            let a1 = y + scale_dpi_px(43, dpi);
            mv(ctrls.lbl_audio_mode, ix, a1 + lbl_dy, lbl_col, lbl_h);
            mv(ctrls.cmb_audio_mode, cx, a1, full_cw, drop_h);

            let a2 = y + scale_dpi_px(79, dpi);
            mv(ctrls.chk_mic_enabled, cx, a2, scale_dpi_px(252, dpi), chk_h);
            mv(
                ctrls.chk_mic_muted,
                cx + scale_dpi_px(270, dpi),
                a2,
                scale_dpi_px(240, dpi),
                chk_h,
            );

            let a3 = y + scale_dpi_px(109, dpi);
            mv(ctrls.lbl_mic_device, ix, a3 + lbl_dy, lbl_col, lbl_h);
            mv(ctrls.cmb_mic_device, cx, a3, full_cw, drop_h);

            let a4 = y + scale_dpi_px(146, dpi);
            mv(ctrls.lbl_sys_gain, ix, a4 + lbl_dy, lbl_col, lbl_h);
            edits[4] = position_padded_edit_control(
                ctrls.edt_sys_gain,
                cx,
                a4,
                scale_dpi_px(82, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.lbl_mic_gain,
                cx + scale_dpi_px(102, dpi),
                a4 + lbl_dy,
                scale_dpi_px(92, dpi),
                lbl_h,
            );
            edits[5] = position_padded_edit_control(
                ctrls.edt_mic_gain,
                cx + scale_dpi_px(196, dpi),
                a4,
                scale_dpi_px(82, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.chk_play_sound,
                cx + scale_dpi_px(302, dpi),
                a4 + scale_dpi_px(3, dpi),
                scale_dpi_px(260, dpi),
                chk_h,
            );

            // 4. Shortcuts & System Card (balanced 2-column grid):
            y += g3_h + scale_dpi_px(8, dpi);
            let g4_h = scale_dpi_px(158, dpi);
            cards[3] = SectionCardSpec {
                rect: RECT {
                    left: m,
                    top: y,
                    right: m + w,
                    bottom: y + g4_h,
                },
                title: "Shortcuts & System",
            };

            let s1 = y + scale_dpi_px(43, dpi);
            mv(ctrls.lbl_quick_hk, ix, s1 + lbl_dy, lbl_col, lbl_h);
            edits[6] = position_padded_edit_control(
                ctrls.edt_quick_hk,
                cx,
                s1,
                scale_dpi_px(172, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.lbl_full_hk,
                cx + scale_dpi_px(196, dpi),
                s1 + lbl_dy,
                scale_dpi_px(110, dpi),
                lbl_h,
            );
            edits[7] = position_padded_edit_control(
                ctrls.edt_full_hk,
                cx + scale_dpi_px(310, dpi),
                s1,
                scale_dpi_px(172, dpi),
                ctrl_h,
                dpi,
            );

            let s2 = y + scale_dpi_px(81, dpi);
            mv(ctrls.lbl_record_hk, ix, s2 + lbl_dy, lbl_col, lbl_h);
            edits[8] = position_padded_edit_control(
                ctrls.edt_record_hk,
                cx,
                s2,
                scale_dpi_px(172, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.lbl_mic_hk,
                cx + scale_dpi_px(196, dpi),
                s2 + lbl_dy,
                scale_dpi_px(110, dpi),
                lbl_h,
            );
            edits[9] = position_padded_edit_control(
                ctrls.edt_mic_hk,
                cx + scale_dpi_px(310, dpi),
                s2,
                scale_dpi_px(172, dpi),
                ctrl_h,
                dpi,
            );

            let s3 = y + scale_dpi_px(119, dpi);
            mv(ctrls.lbl_idle_mins, ix, s3 + lbl_dy, lbl_col, lbl_h);
            edits[10] = position_padded_edit_control(
                ctrls.edt_idle_mins,
                cx,
                s3,
                scale_dpi_px(88, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.chk_startup,
                cx + scale_dpi_px(196, dpi),
                s3 + scale_dpi_px(3, dpi),
                scale_dpi_px(360, dpi),
                chk_h,
            );

            // Footer Bar (2-line non-truncating inline validation/warning status on the left + Save / Apply / Cancel CTAs on the right):
            y += g4_h + scale_dpi_px(10, dpi);
            let btn_h = scale_dpi_px(34, dpi);
            let btn_y = y + scale_dpi_px(3, dpi);
            let save_w = scale_dpi_px(108, dpi);
            let apply_w = scale_dpi_px(100, dpi);
            let cancel_w = scale_dpi_px(96, dpi);
            let btn_gap = scale_dpi_px(8, dpi);
            let btns_total_w = save_w + apply_w + cancel_w + btn_gap * 2;

            mv(
                ctrls.lbl_validation,
                m + scale_dpi_px(2, dpi),
                y + scale_dpi_px(1, dpi),
                (w - btns_total_w - scale_dpi_px(14, dpi)).max(160),
                scale_dpi_px(38, dpi),
            );

            let right_edge = m + w;
            mv(
                ctrls.btn_ok,
                right_edge - btns_total_w,
                btn_y,
                save_w,
                btn_h,
            );
            mv(
                ctrls.btn_apply,
                right_edge - apply_w - cancel_w - btn_gap,
                btn_y,
                apply_w,
                btn_h,
            );
            mv(
                ctrls.btn_cancel,
                right_edge - cancel_w,
                btn_y,
                cancel_w,
                btn_h,
            );

            if let Ok(mut st) = self.state.try_borrow_mut() {
                st.cards = cards;
                st.telemetry_banner.rect = banner_rc;
                st.edit_boxes = edits;
            }
            let _ = InvalidateRect(Some(hwnd), None, true);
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
                        OutputPreset::Uhd2160p => 1,
                        OutputPreset::Qhd1440p => 2,
                        OutputPreset::Fhd1080p | OutputPreset::Fit1080p => 3,
                        OutputPreset::Hd720p | OutputPreset::Fit720p => 4,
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
                    let mon_opt = monitor_options
                        .iter()
                        .find(|o| {
                            o.mode == cfg.monitor_mode
                                && (cfg.monitor_mode != MonitorMode::Specific
                                    || o.device_path
                                        .eq_ignore_ascii_case(cfg.monitor_device_path.trim()))
                        })
                        .or_else(|| monitor_options.first());
                    let (src_w, src_h) = mon_opt
                        .map(|o| (o.native_w, o.native_h))
                        .unwrap_or((1920, 1080));
                    let (out_w, out_h) = compute_output_dimensions(src_w, src_h, cfg.output_preset)
                        .unwrap_or((src_w, src_h));
                    let inferred =
                        infer_quality_preset(out_w, out_h, cfg.fps, cfg.video_bitrate_bps);
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.selected_quality_preset = inferred;
                    }
                    let _ = SendMessageW(
                        ctrls.cmb_quality,
                        CB_SETCURSEL,
                        Some(WPARAM(inferred.dropdown_index())),
                        Some(LPARAM(0)),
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
                if should_write(d.record_hotkey) {
                    set_ctrl_text(ctrls.edt_record_hk, &cfg.record_hotkey);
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
                1 => OutputPreset::Uhd2160p,
                2 => OutputPreset::Qhd1440p,
                3 => OutputPreset::Fhd1080p,
                4 => OutputPreset::Hd720p,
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
                .context("Video bitrate (Mbps) must be a valid number (1..=100)")?;
            if !mbps.is_finite() || !(1.0..=100.0).contains(&mbps) {
                bail!("Video bitrate must be between 1.0 and 100.0 Mbps");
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
            draft.record_hotkey = read_ctrl_text(ctrls.edt_record_hk).trim().to_string();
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

    unsafe fn resolve_draft_capture_dimensions(&self) -> (u32, u32, u32) {
        unsafe {
            let (ctrls, monitor_options, fps_options) = {
                let Ok(st) = self.state.try_borrow() else {
                    return (1920, 1080, 60);
                };
                (st.ctrls, st.monitor_options.clone(), st.fps_options.clone())
            };

            let mon_sel = SendMessageW(
                ctrls.cmb_monitor,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            let (src_w, src_h) = monitor_options
                .get(mon_sel.max(0) as usize)
                .or_else(|| monitor_options.first())
                .map(|o| (o.native_w, o.native_h))
                .unwrap_or((1920, 1080));

            let preset_sel = SendMessageW(
                ctrls.cmb_preset,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            let preset = match preset_sel {
                1 => OutputPreset::Uhd2160p,
                2 => OutputPreset::Qhd1440p,
                3 => OutputPreset::Fhd1080p,
                4 => OutputPreset::Hd720p,
                _ => OutputPreset::Native,
            };
            let (out_w, out_h) =
                compute_output_dimensions(src_w, src_h, preset).unwrap_or((src_w, src_h));

            let fps_sel = SendMessageW(
                ctrls.cmb_fps,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            let fps = fps_options
                .get(fps_sel.max(0) as usize)
                .copied()
                .unwrap_or(60);

            (out_w, out_h, fps)
        }
    }

    /// When a non-`Custom` quality preset is active, recalculates `Video Mbps` for the drafted
    /// `(Monitor Source / Output Size, FPS)` under `SuppressNotificationsGuard` (zero re-entrant `EN_CHANGE`).
    unsafe fn recalculate_bitrate_if_preset_active(&self) {
        unsafe {
            let (selected_quality, edt_vbps) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (st.selected_quality_preset, st.ctrls.edt_vbps_mbps)
            };
            if selected_quality != QualityPreset::Custom {
                let (out_w, out_h, fps) = self.resolve_draft_capture_dimensions();
                let rec_mbps = recommended_video_mbps(out_w, out_h, fps, selected_quality);
                self.mark_dirty(|d| d.video_bitrate = true);
                let _sup = SuppressNotificationsGuard::enter(&self.suppress_notifications);
                set_ctrl_text(edt_vbps, &rec_mbps.to_string());
            }
        }
    }

    /// Infers the matching `QualityPreset` (or `Custom`) after manual typing in `Video Mbps` or `Fit Bitrate`.
    unsafe fn sync_quality_combo_from_typed_bitrate(&self) {
        unsafe {
            let (edt_vbps, cmb_qual) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (st.ctrls.edt_vbps_mbps, st.ctrls.cmb_quality)
            };
            let (out_w, out_h, fps) = self.resolve_draft_capture_dimensions();
            let inferred = read_ctrl_text(edt_vbps)
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && (1.0..=100.0).contains(v))
                .map(|mbps| {
                    let bps = (mbps * 1_000_000.0).round() as u32;
                    infer_quality_preset(out_w, out_h, fps, bps)
                })
                .unwrap_or(QualityPreset::Custom);

            if let Ok(mut st) = self.state.try_borrow_mut() {
                st.selected_quality_preset = inferred;
            }
            let _sup = SuppressNotificationsGuard::enter(&self.suppress_notifications);
            let _ = SendMessageW(
                cmb_qual,
                CB_SETCURSEL,
                Some(WPARAM(inferred.dropdown_index())),
                Some(LPARAM(0)),
            );
        }
    }

    unsafe fn refresh_live_preview(&self) {
        unsafe {
            if self.suppress_notifications.get() {
                return;
            }
            let fresh_mem_opt = probe_system_memory().ok();
            let (parent_hwnd, active_cfg, sys_mem, charged_bytes, ctrls, preview_running) = {
                let Ok(mut st) = self.state.try_borrow_mut() else {
                    return;
                };
                if let Some(fm) = fresh_mem_opt {
                    st.sys_mem = fm;
                }
                (
                    st.hwnd,
                    st.active_cfg.clone(),
                    st.sys_mem,
                    st.charged_bytes,
                    st.ctrls,
                    st.preview_running,
                )
            };

            match self.collect_draft_from_controls() {
                Ok((draft, _dirty)) => {
                    let (out_w, out_h, _ctrl_fps) = self.resolve_draft_capture_dimensions();
                    let eff_quality =
                        infer_quality_preset(out_w, out_h, draft.fps, draft.video_bitrate_bps);
                    let guidance = format_capture_quality_guidance(
                        out_w,
                        out_h,
                        draft.fps,
                        draft.video_bitrate_bps,
                        eff_quality,
                    );
                    set_ctrl_text(ctrls.lbl_quality_hint, &guidance);

                    match evaluate_settings_draft(&active_cfg, &draft, sys_mem, charged_bytes) {
                        Ok(eval) => {
                            let fit_opt = eval.budget.suggested_fit_video_bps;
                            let has_shortfall = eval.budget.shortfall_notice.is_some();
                            let impact_clr = match eval.impact {
                                SettingsChangeImpact::NoChanges => CLR_TEXT_SECONDARY,
                                SettingsChangeImpact::LiveWithoutRestart => CLR_STATUS_OK,
                                SettingsChangeImpact::RestartsCapture { .. } => CLR_ACCENT_LIGHT,
                            };
                            let banner_accent = if has_shortfall {
                                CLR_STATUS_WARN
                            } else if matches!(
                                eval.impact,
                                SettingsChangeImpact::LiveWithoutRestart
                            ) {
                                CLR_STATUS_OK
                            } else {
                                CLR_ACCENT
                            };

                            let mut banner_rc_to_invalidate = None;
                            if let Ok(mut st) = self.state.try_borrow_mut() {
                                st.suggested_fit_bps = fit_opt;
                                st.ram_has_shortfall = has_shortfall;
                                st.impact_tone_color = impact_clr;
                                if !preview_running {
                                    st.validation_tone = ValidationTone::Neutral;
                                }
                                if st.telemetry_banner.accent_color != banner_accent {
                                    st.telemetry_banner.accent_color = banner_accent;
                                    banner_rc_to_invalidate = Some(st.telemetry_banner.rect);
                                }
                            }
                            if let Some(brc) = banner_rc_to_invalidate
                                && !parent_hwnd.0.is_null()
                            {
                                let _ = InvalidateRect(Some(parent_hwnd), Some(&brc), false);
                            }
                            set_ctrl_text(ctrls.lbl_ram_estimate, &eval.ram_summary_line);
                            set_ctrl_text(ctrls.lbl_restart_impact, &eval.impact_summary_line);
                            if !preview_running {
                                set_ctrl_text(
                                    ctrls.lbl_validation,
                                    "Draft valid — click Save or Apply.",
                                );
                            }
                            let _ = EnableWindow(ctrls.btn_fit_bitrate, fit_opt.is_some());
                        }
                        Err(e) => {
                            if let Ok(mut st) = self.state.try_borrow_mut() {
                                st.suggested_fit_bps = None;
                                if !preview_running {
                                    st.validation_tone = ValidationTone::Error;
                                }
                            }
                            let _ = EnableWindow(ctrls.btn_fit_bitrate, false);
                            if !preview_running {
                                set_ctrl_text(ctrls.lbl_validation, &format!("Budget error: {e}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.suggested_fit_bps = None;
                        if !preview_running {
                            st.validation_tone = ValidationTone::Error;
                        }
                    }
                    let _ = EnableWindow(ctrls.btn_fit_bitrate, false);
                    if !preview_running {
                        set_ctrl_text(ctrls.lbl_validation, &format!("Check setting: {e}"));
                    }
                }
            }
        }
    }

    unsafe fn try_start_quality_preview(&self) {
        unsafe {
            let (already_running, ctrls, monitor_options, fps_options) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (
                    st.preview_running,
                    st.ctrls,
                    st.monitor_options.clone(),
                    st.fps_options.clone(),
                )
            };
            if already_running {
                return;
            }

            // Validate drafted settings cleanly BEFORE spawning the 3s preview worker:
            let draft = match self.collect_draft_from_controls() {
                Ok((d, _)) => d,
                Err(e) => {
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.validation_tone = ValidationTone::Error;
                    }
                    set_ctrl_text(ctrls.lbl_validation, &format!("Cannot run preview: {e}"));
                    return;
                }
            };

            // Note: preserve any session-only `gdi://` selection from `cmb_monitor` even though
            // `collect_draft_from_controls` sanitizes non-persistent paths for TOML!
            let mon_sel = SendMessageW(
                ctrls.cmb_monitor,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            let (mon_mode, mon_path) = monitor_options
                .get(mon_sel.max(0) as usize)
                .map(|o| (o.mode, o.device_path.clone()))
                .unwrap_or((draft.monitor_mode, draft.monitor_device_path.clone()));

            let preset_sel = SendMessageW(
                ctrls.cmb_preset,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            let out_preset = match preset_sel {
                1 => OutputPreset::Uhd2160p,
                2 => OutputPreset::Qhd1440p,
                3 => OutputPreset::Fhd1080p,
                4 => OutputPreset::Hd720p,
                _ => OutputPreset::Native,
            };

            let fps_sel = SendMessageW(
                ctrls.cmb_fps,
                CB_GETCURSEL,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0;
            let fps = fps_options
                .get(fps_sel.max(0) as usize)
                .copied()
                .unwrap_or(draft.fps);

            let mbps_raw = read_ctrl_text(ctrls.edt_vbps_mbps);
            let mbps: f64 = match mbps_raw.trim().parse::<f64>() {
                Ok(v) if v.is_finite() && (1.0..=100.0).contains(&v) => v,
                _ => {
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.validation_tone = ValidationTone::Error;
                    }
                    set_ctrl_text(
                        ctrls.lbl_validation,
                        "Cannot run preview: Video bitrate must be between 1.0 and 100.0 Mbps",
                    );
                    return;
                }
            };
            let vbps = (mbps * 1_000_000.0).round() as u32;
            let cursor = is_checked(ctrls.chk_cursor);

            let req = QualityPreviewRequest {
                monitor_mode: mon_mode,
                monitor_device_path: mon_path,
                game_exes: draft.game_exes,
                output_preset: out_preset,
                fps,
                video_bitrate_bps: vbps,
                capture_cursor: cursor,
                duration: Duration::from_secs(3),
                output_path: default_quality_preview_path(),
            };

            if let Ok(mut st) = self.state.try_borrow_mut() {
                st.preview_running = true;
                st.validation_tone = ValidationTone::Neutral;
            }
            let _ = EnableWindow(ctrls.btn_test_preview, false);
            set_ctrl_text(
                ctrls.lbl_validation,
                "Recording 3s quality preview (move mouse/window to test motion)...",
            );
            let _ = self
                .event_tx
                .try_send(SettingsUiEvent::PreviewRequested(Box::new(req)));
            self.wake.wake();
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
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.validation_tone = ValidationTone::Error;
                    }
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
            WM_ERASEBKGND => {
                return LRESULT(1);
            }
            WM_PAINT => {
                let snap_opt = ud.state.try_borrow().ok().map(|st| {
                    (
                        st.dpi,
                        st.theme.font_section,
                        st.cards,
                        st.telemetry_banner,
                        st.edit_boxes,
                    )
                });
                if let Some((dpi, font_sec, cards, banner, edits)) = snap_opt {
                    paint_hwnd_double_buffered(hwnd, |mem_dc, client_rc| {
                        paint_dark_dialog_surface(
                            mem_dc,
                            &client_rc,
                            dpi,
                            font_sec,
                            &cards,
                            std::slice::from_ref(&banner),
                            &edits,
                        );
                    });
                    return LRESULT(0);
                }
            }
            WM_LBUTTONDOWN => {
                let edits_opt = ud.state.try_borrow().ok().map(|st| st.edit_boxes);
                if let Some(edits) = edits_opt
                    && focus_padded_edit_on_parent_click(&edits, lparam)
                {
                    return LRESULT(0);
                }
            }
            WM_MEASUREITEM => {
                let mis = lparam.0 as *mut MEASUREITEMSTRUCT;
                if !mis.is_null() && (*mis).CtlType == ODT_COMBOBOX {
                    let dpi = GetDpiForWindow(hwnd).max(96);
                    (*mis).itemHeight = scale_dpi_px(28, dpi) as u32;
                    return LRESULT(1);
                }
            }
            WM_DRAWITEM => {
                let dis = lparam.0 as *const DRAWITEMSTRUCT;
                if !dis.is_null() {
                    let snap_opt = ud.state.try_borrow().ok().map(|st| {
                        (
                            st.dpi,
                            st.theme.font_normal,
                            st.theme.font_semibold,
                            st.ctrls.btn_ok,
                            st.ctrls.btn_fit_bitrate,
                            st.ctrls.btn_test_preview,
                        )
                    });
                    if let Some((dpi, fnorm, fsemi, btn_ok, btn_fit, btn_preview)) = snap_opt {
                        let d = &*dis;
                        if d.CtlType == ODT_BUTTON {
                            let is_primary = d.hwndItem == btn_ok;
                            let parent_bg = if d.hwndItem == btn_fit || d.hwndItem == btn_preview {
                                CLR_CARD
                            } else {
                                CLR_CANVAS
                            };
                            let font = if is_primary { fsemi } else { fnorm };
                            draw_dark_owner_button(d, dpi, font, is_primary, parent_bg);
                            return LRESULT(1);
                        } else if d.CtlType == ODT_COMBOBOX {
                            draw_dark_combobox_list_item(d, dpi, fnorm);
                            return LRESULT(1);
                        }
                    }
                }
            }
            WM_CTLCOLOREDIT => {
                let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
                let ctrl = HWND(lparam.0 as *mut core::ffi::c_void);
                let brushes_opt = ud
                    .state
                    .try_borrow()
                    .ok()
                    .map(|st| (st.theme.brush_input, st.theme.brush_input_disabled));
                if let Some((br_in, br_dis)) = brushes_opt {
                    let enabled = IsWindowEnabled(ctrl).as_bool();
                    return if enabled {
                        apply_ctl_color(hdc, CLR_TEXT_PRIMARY, CLR_INPUT_BG, br_in)
                    } else {
                        apply_ctl_color(hdc, CLR_TEXT_DISABLED, CLR_INPUT_DISABLED, br_dis)
                    };
                }
            }
            WM_CTLCOLORLISTBOX => {
                let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
                if let Ok(st) = ud.state.try_borrow() {
                    let br = st.theme.brush_dropdown;
                    drop(st);
                    return apply_ctl_color(hdc, CLR_TEXT_PRIMARY, CLR_DROPDOWN_BG, br);
                }
            }
            WM_CTLCOLORBTN => {
                if let Ok(st) = ud.state.try_borrow() {
                    return LRESULT(st.theme.brush_card.0 as isize);
                }
            }
            WM_CTLCOLORSTATIC => {
                let hdc = HDC(wparam.0 as *mut core::ffi::c_void);
                let ctrl = HWND(lparam.0 as *mut core::ffi::c_void);
                let snap_opt = ud.state.try_borrow().ok().map(|st| {
                    let is_edit = st.edit_boxes.iter().any(|eb| eb.hwnd == ctrl);
                    (
                        is_edit,
                        st.ctrls,
                        st.ram_has_shortfall,
                        st.impact_tone_color,
                        st.validation_tone,
                        st.theme.brush_canvas,
                        st.theme.brush_card,
                        st.theme.brush_input,
                        st.theme.brush_input_disabled,
                    )
                });
                if let Some((
                    is_edit,
                    ctrls,
                    shortfall,
                    impact_clr,
                    val_tone,
                    br_canvas,
                    br_card,
                    br_input,
                    br_input_dis,
                )) = snap_opt
                {
                    if is_edit {
                        return apply_ctl_color(
                            hdc,
                            CLR_TEXT_DISABLED,
                            CLR_INPUT_DISABLED,
                            br_input_dis,
                        );
                    }
                    if ctrl == ctrls.lbl_ram_estimate {
                        let fg = if shortfall {
                            CLR_STATUS_WARN
                        } else {
                            CLR_TEXT_PRIMARY
                        };
                        return apply_ctl_color(hdc, fg, CLR_INPUT_BG, br_input);
                    }
                    if ctrl == ctrls.lbl_restart_impact {
                        return apply_ctl_color(hdc, impact_clr, CLR_INPUT_BG, br_input);
                    }
                    if ctrl == ctrls.lbl_validation {
                        let fg = match val_tone {
                            ValidationTone::Neutral => CLR_TEXT_SECONDARY,
                            ValidationTone::Success => CLR_STATUS_OK,
                            ValidationTone::Warning => CLR_STATUS_WARN,
                            ValidationTone::Error => CLR_STATUS_ERR,
                        };
                        return apply_ctl_color(hdc, fg, CLR_CANVAS, br_canvas);
                    }
                    return apply_ctl_color(hdc, CLR_TEXT_SECONDARY, CLR_CARD, br_card);
                }
            }
            DM_GETDEFID_MSG => {
                let btn_ok = ud
                    .state
                    .try_borrow()
                    .ok()
                    .map(|st| st.ctrls.btn_ok)
                    .unwrap_or_default();
                if should_route_enter_to_default_cta(btn_ok) {
                    return LRESULT(((DC_HASDEFID_FLAG << 16) | (IDOK.0 as usize)) as isize);
                }
                return LRESULT(0);
            }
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

                // Repaint closed combobox chevron & focus border immediately on popup open/close:
                if code == 7 || code == 8 {
                    let ctrl_hwnd = HWND(lparam.0 as *mut core::ffi::c_void);
                    if !ctrl_hwnd.0.is_null() {
                        let _ = InvalidateRect(Some(ctrl_hwnd), None, false);
                    }
                    return LRESULT(0);
                }

                if code == CBN_SELCHANGE {
                    let ctrl_hwnd = HWND(lparam.0 as *mut core::ffi::c_void);
                    if !ctrl_hwnd.0.is_null() {
                        let _ = InvalidateRect(Some(ctrl_hwnd), None, false);
                    }
                    if !ud.fully_initialized.get() || ud.suppress_notifications.get() {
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
                            ud.recalculate_bitrate_if_preset_active();
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_PRESET => {
                            ud.mark_dirty(|d| d.output_preset = true);
                            ud.recalculate_bitrate_if_preset_active();
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_FPS => {
                            ud.mark_dirty(|d| d.fps = true);
                            ud.recalculate_bitrate_if_preset_active();
                            ud.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_QUALITY => {
                            let sel = SendMessageW(
                                ctrls.cmb_quality,
                                CB_GETCURSEL,
                                Some(WPARAM(0)),
                                Some(LPARAM(0)),
                            )
                            .0;
                            let chosen = QualityPreset::from_dropdown_index(sel.max(0) as usize);
                            if let Ok(mut st) = ud.state.try_borrow_mut() {
                                st.selected_quality_preset = chosen;
                            }
                            ud.recalculate_bitrate_if_preset_active();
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
                    if !ud.fully_initialized.get() || ud.suppress_notifications.get() {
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
                            ud.sync_quality_combo_from_typed_bitrate();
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
                        IDC_EDT_RECORD_HK => {
                            ud.mark_dirty(|d| d.record_hotkey = true);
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
                            ud.sync_quality_combo_from_typed_bitrate();
                            ud.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_BTN_TEST_PREVIEW => {
                        ud.try_start_quality_preview();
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
                    90,
                    SETTINGS_CLIENT_W_96,
                    SETTINGS_CLIENT_H_96,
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
                let (icon_sm, icon_lg) = ud
                    .state
                    .try_borrow()
                    .map(|st| (st.theme.icon_small, st.theme.icon_big))
                    .unwrap_or_default();
                apply_win11_dark_window_chrome(hwnd, icon_sm, icon_lg);
                resize_window_to_client_area(
                    hwnd,
                    style,
                    WINDOW_EX_STYLE(0),
                    SETTINGS_CLIENT_W_96,
                    SETTINGS_CLIENT_H_96,
                    dpi,
                    true,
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

                let lbl_style = WINDOW_STYLE(STATIC_CLEAN_STYLE);
                let cmb_style = WS_TABSTOP
                    | WS_VSCROLL
                    | WINDOW_STYLE((CBS_DROPDOWNLIST | CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32);
                let edt_style = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
                let chk_style = WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);
                let btn_style = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);

                let mut ctrls = SettingsControls::default();

                // 1. Capture controls (strictly ordered for clean Tab navigation):
                ctrls.lbl_monitor = mk(w!("STATIC"), w!("Monitor Source:"), lbl_style, 0)?;
                ctrls.cmb_monitor = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_MONITOR)?;
                ctrls.lbl_preset = mk(w!("STATIC"), w!("Output Size:"), lbl_style, 0)?;
                ctrls.cmb_preset = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_PRESET)?;
                ctrls.lbl_fps = mk(w!("STATIC"), w!("FPS:"), lbl_style, 0)?;
                ctrls.cmb_fps = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_FPS)?;
                ctrls.lbl_quality = mk(w!("STATIC"), w!("Quality:"), lbl_style, 0)?;
                ctrls.cmb_quality = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_QUALITY)?;
                ctrls.lbl_vbps = mk(w!("STATIC"), w!("Video Mbps:"), lbl_style, 0)?;
                ctrls.edt_vbps_mbps = mk(w!("EDIT"), w!("14"), edt_style, IDC_EDT_VBPS_MBPS)?;
                ctrls.btn_test_preview = mk(
                    w!("BUTTON"),
                    w!("Test (3s)"),
                    btn_style,
                    IDC_BTN_TEST_PREVIEW,
                )?;
                ctrls.lbl_quality_hint = mk(w!("STATIC"), w!(""), lbl_style, 0)?;
                ctrls.chk_cursor = mk(
                    w!("BUTTON"),
                    w!("Capture Mouse Cursor"),
                    chk_style,
                    IDC_CHK_CURSOR,
                )?;

                // 2. Replay & Memory controls:
                ctrls.lbl_buf_preset = mk(w!("STATIC"), w!("Replay Length:"), lbl_style, 0)?;
                ctrls.cmb_buf_preset = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_BUF_PRESET)?;
                ctrls.lbl_buf_secs = mk(w!("STATIC"), w!("Seconds:"), lbl_style, 0)?;
                ctrls.edt_buf_secs = mk(w!("EDIT"), w!("45"), edt_style, IDC_EDT_BUF_SECS)?;
                ctrls.lbl_quick_secs = mk(w!("STATIC"), w!("Quick Cut (s):"), lbl_style, 0)?;
                ctrls.edt_quick_secs = mk(w!("EDIT"), w!("20"), edt_style, IDC_EDT_QUICK_SECS)?;
                ctrls.lbl_ram_mode = mk(w!("STATIC"), w!("RAM Policy:"), lbl_style, 0)?;
                ctrls.cmb_ram_mode = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_RAM_MODE)?;
                ctrls.lbl_fixed_mib = mk(w!("STATIC"), w!("Fixed MiB:"), lbl_style, 0)?;
                ctrls.edt_fixed_mib = mk(w!("EDIT"), w!("256"), edt_style, IDC_EDT_FIXED_MIB)?;
                ctrls.btn_fit_bitrate = mk(
                    w!("BUTTON"),
                    w!("Fit Bitrate"),
                    btn_style,
                    IDC_BTN_FIT_BITRATE,
                )?;
                ctrls.lbl_ram_estimate = mk(w!("STATIC"), w!(""), lbl_style, 0)?;
                ctrls.lbl_restart_impact = mk(w!("STATIC"), w!(""), lbl_style, 0)?;

                // 3. Audio, Mic & Privacy controls:
                ctrls.lbl_audio_mode = mk(w!("STATIC"), w!("System Audio:"), lbl_style, 0)?;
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
                ctrls.lbl_mic_device = mk(w!("STATIC"), w!("Mic Input:"), lbl_style, 0)?;
                ctrls.cmb_mic_device = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_MIC_DEVICE)?;
                ctrls.lbl_sys_gain = mk(w!("STATIC"), w!("System Vol (%):"), lbl_style, 0)?;
                ctrls.edt_sys_gain = mk(w!("EDIT"), w!("100"), edt_style, IDC_EDT_SYS_GAIN)?;
                ctrls.lbl_mic_gain = mk(w!("STATIC"), w!("Mic Vol (%):"), lbl_style, 0)?;
                ctrls.edt_mic_gain = mk(w!("EDIT"), w!("100"), edt_style, IDC_EDT_MIC_GAIN)?;
                ctrls.chk_play_sound = mk(
                    w!("BUTTON"),
                    w!("Play Chime on Save/Copy"),
                    chk_style,
                    IDC_CHK_PLAY_SOUND,
                )?;

                // 4. Shortcuts & System controls:
                ctrls.lbl_quick_hk = mk(w!("STATIC"), w!("Quick Discord:"), lbl_style, 0)?;
                ctrls.edt_quick_hk = mk(w!("EDIT"), w!("F8"), edt_style, IDC_EDT_QUICK_HK)?;
                ctrls.lbl_full_hk = mk(w!("STATIC"), w!("Full Replay:"), lbl_style, 0)?;
                ctrls.edt_full_hk = mk(w!("EDIT"), w!("Alt+F10"), edt_style, IDC_EDT_FULL_HK)?;
                ctrls.lbl_record_hk = mk(w!("STATIC"), w!("Record Toggle:"), lbl_style, 0)?;
                ctrls.edt_record_hk = mk(w!("EDIT"), w!("Alt+F9"), edt_style, IDC_EDT_RECORD_HK)?;
                ctrls.lbl_mic_hk = mk(w!("STATIC"), w!("Mic Mute Key:"), lbl_style, 0)?;
                ctrls.edt_mic_hk = mk(w!("EDIT"), w!(""), edt_style, IDC_EDT_MIC_HK)?;
                ctrls.lbl_idle_mins = mk(w!("STATIC"), w!("Idle Pause (min):"), lbl_style, 0)?;
                ctrls.edt_idle_mins = mk(w!("EDIT"), w!("0"), edt_style, IDC_EDT_IDLE_MINS)?;
                ctrls.chk_startup = mk(
                    w!("BUTTON"),
                    w!("Start FlashClip with Windows (--tray)"),
                    chk_style,
                    IDC_CHK_STARTUP,
                )?;

                // Footer (2-line wrapping `SS_LEFT | SS_NOPREFIX` so conflict/warning hints never truncate):
                ctrls.lbl_validation = mk(
                    w!("STATIC"),
                    w!(""),
                    WINDOW_STYLE(STATIC_WRAP_NOPREFIX_STYLE),
                    0,
                )?;
                ctrls.btn_ok = mk(w!("BUTTON"), w!("Save"), btn_style, IDOK.0 as usize)?;
                ctrls.btn_apply = mk(w!("BUTTON"), w!("Apply"), btn_style, IDC_BTN_APPLY)?;
                ctrls.btn_cancel = mk(w!("BUTTON"), w!("Cancel"), btn_style, IDCANCEL.0 as usize)?;

                // Attach custom Windows 11 dark-mode subclasses (freed deterministically on WM_NCDESTROY):
                for cmb in [
                    ctrls.cmb_monitor,
                    ctrls.cmb_preset,
                    ctrls.cmb_fps,
                    ctrls.cmb_quality,
                    ctrls.cmb_buf_preset,
                    ctrls.cmb_ram_mode,
                    ctrls.cmb_audio_mode,
                    ctrls.cmb_mic_device,
                ] {
                    install_dark_combobox_subclass(cmb, CLR_CARD);
                }
                for edt in [
                    ctrls.edt_vbps_mbps,
                    ctrls.edt_buf_secs,
                    ctrls.edt_quick_secs,
                    ctrls.edt_fixed_mib,
                    ctrls.edt_sys_gain,
                    ctrls.edt_mic_gain,
                    ctrls.edt_quick_hk,
                    ctrls.edt_full_hk,
                    ctrls.edt_record_hk,
                    ctrls.edt_mic_hk,
                    ctrls.edt_idle_mins,
                ] {
                    install_dark_edit_subclass(edt);
                }
                for chk in [
                    ctrls.chk_cursor,
                    ctrls.chk_mic_enabled,
                    ctrls.chk_mic_muted,
                    ctrls.chk_play_sound,
                    ctrls.chk_startup,
                ] {
                    install_dark_checkbox_subclass(chk, CLR_CARD);
                }
                install_dark_button_subclass(ctrls.btn_test_preview, false, CLR_CARD);
                install_dark_button_subclass(ctrls.btn_fit_bitrate, false, CLR_CARD);
                install_dark_button_subclass(ctrls.btn_ok, true, CLR_CANVAS);
                install_dark_button_subclass(ctrls.btn_apply, false, CLR_CANVAS);
                install_dark_button_subclass(ctrls.btn_cancel, false, CLR_CANVAS);

                {
                    let _sup = SuppressNotificationsGuard::enter(&ud.suppress_notifications);
                    for m in &monitor_options {
                        add_combo_item(ctrls.cmb_monitor, &m.label);
                    }
                    for p in [
                        "Native Display Resolution",
                        "4K (2160p — 3840×2160)",
                        "2K (1440p — 2560×1440)",
                        "1080p (1920×1080)",
                        "720p (1280×720)",
                    ] {
                        add_combo_item(ctrls.cmb_preset, p);
                    }
                    for &fps in &fps_options {
                        add_combo_item(ctrls.cmb_fps, &format!("{fps} FPS"));
                    }
                    for qp in QualityPreset::ALL_DROPDOWN {
                        add_combo_item(ctrls.cmb_quality, qp.dropdown_label());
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
                if let Ok(mut st) = ud.state.try_borrow_mut() {
                    st.dirty = SettingsDirtyFields::default();
                }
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

    pub fn audio_mode_combo_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.cmb_audio_mode)
        }
    }

    pub fn quality_combo_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.cmb_quality)
        }
    }

    pub fn preset_combo_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.cmb_preset)
        }
    }

    pub fn fps_combo_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.cmb_fps)
        }
    }

    pub fn video_bitrate_edit_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.edt_vbps_mbps)
        }
    }

    pub fn test_preview_button_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            ud.state
                .try_borrow()
                .ok()
                .map(|st| st.ctrls.btn_test_preview)
        }
    }

    pub fn quality_hint_text_for_test(&self) -> Option<String> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            let lbl = ud
                .state
                .try_borrow()
                .ok()
                .map(|st| st.ctrls.lbl_quality_hint)?;
            Some(read_ctrl_text(lbl))
        }
    }

    pub fn trigger_test_preview_for_test(&self) {
        if !self.is_alive() {
            return;
        }
        unsafe {
            let _ = SendMessageW(
                self.hwnd,
                WM_COMMAND,
                Some(WPARAM(IDC_BTN_TEST_PREVIEW)),
                Some(LPARAM(0)),
            );
        }
    }

    /// Safely marshals the background 3-second quality preview result back onto `SettingsWindow`:
    /// re-enables `Test (3s)` and displays either the green summary or the actionable error in the footer.
    pub fn notify_preview_finished(&self, outcome: std::result::Result<&str, &str>) {
        if !self.is_alive() {
            return;
        }
        unsafe {
            if let Some(ud) = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd) {
                let (btn_prev, lbl_val, msg) = {
                    let Ok(mut st) = ud.state.try_borrow_mut() else {
                        return;
                    };
                    st.preview_running = false;
                    let msg = match outcome {
                        Ok(ok_txt) => {
                            st.validation_tone = ValidationTone::Success;
                            ok_txt
                        }
                        Err(err_txt) => {
                            st.validation_tone = ValidationTone::Error;
                            err_txt
                        }
                    };
                    (st.ctrls.btn_test_preview, st.ctrls.lbl_validation, msg)
                };
                let _ = EnableWindow(btn_prev, true);
                set_ctrl_text(lbl_val, msg);
            }
        }
    }

    pub fn validation_text_for_test(&self) -> Option<String> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd)?;
            let lbl = ud
                .state
                .try_borrow()
                .ok()
                .map(|st| st.ctrls.lbl_validation)?;
            Some(read_ctrl_text(lbl))
        }
    }

    /// Displays an actionable non-blocking amber warning in the 2-line footer (e.g. startup shortcut conflict hint).
    pub fn set_validation_warning(&self, warning_msg: &str) {
        if !self.is_alive() {
            return;
        }
        unsafe {
            if let Some(ud) = clone_rc_userdata_from_hwnd::<SettingsWindowUserData>(self.hwnd) {
                let lbl_val = {
                    let Ok(mut st) = ud.state.try_borrow_mut() else {
                        return;
                    };
                    st.validation_tone = ValidationTone::Warning;
                    st.ctrls.lbl_validation
                };
                set_ctrl_text(lbl_val, warning_msg);
            }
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

    /// Reports the outcome of an Apply / Save transaction back to the open window.
    /// On error (e.g. newly edited OS hotkey conflict), keeps the window open and displays the non-truncated error.
    pub fn notify_apply_outcome(
        &self,
        accepted_cfg: Option<&FlashClipConfig>,
        status_msg: &str,
        close_window: bool,
    ) {
        self.notify_apply_outcome_with_warning(accepted_cfg, status_msg, false, close_window);
    }

    /// Reports the outcome of an Apply / Save transaction with an explicit non-blocking `has_warning` flag
    /// (amber `ValidationTone::Warning` when `accepted_cfg.is_some() && has_warning`).
    pub fn notify_apply_outcome_with_warning(
        &self,
        accepted_cfg: Option<&FlashClipConfig>,
        status_msg: &str,
        has_warning: bool,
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
                    if let Ok(mut st) = ud.state.try_borrow_mut() {
                        st.validation_tone = if has_warning {
                            ValidationTone::Warning
                        } else {
                            ValidationTone::Success
                        };
                    }
                } else if let Ok(mut st) = ud.state.try_borrow_mut() {
                    st.validation_tone = ValidationTone::Error;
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
