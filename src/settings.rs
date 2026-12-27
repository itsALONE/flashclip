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
    CBN_SELCHANGE, CBS_DROPDOWNLIST, CBS_HASSTRINGS, CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL,
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL,
    GWLP_USERDATA, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, HMENU, IDCANCEL, IDOK,
    IsWindow, SWP_NOACTIVATE, SWP_NOZORDER, SW_RESTORE, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_DPICHANGED, WM_NCCREATE, WM_NCDESTROY,
    WM_SETFONT, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_OVERLAPPED,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows_core::{HSTRING, PCWSTR, w};

use crate::audio::MicEndpointCandidate;
use crate::budget::{
    ReplayBudgetPlan, SystemMemorySnapshot, plan_replay_budget, probe_system_memory,
};
use crate::config::{AudioMode, FlashClipConfig, MonitorMode, OutputPreset, RamMode};
use crate::control_window::{UiWakeHandle, attach_userdata_on_nccreate};
use crate::display::DisplayCandidate;

const BST_CHECKED_U: usize = 1;
const BST_UNCHECKED_U: usize = 0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsChangeImpact {
    /// Draft matches the currently active configuration.
    NoChanges,
    /// Only buffer limits, RAM ceiling, quick-clip length, gains/mute, hotkeys, chime, idle timeout, or startup changed:
    /// applies live without restarting WGC/NVENC or wiping buffered replay frames.
    LiveWithoutRestart,
    /// Capture source, resolution/FPS/bitrate, or audio/mic privacy route changed:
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
                "Live apply: keeps current replay history running (zero capture restart).".to_string()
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

    let resets_privacy_epoch = !active.audio_privacy_route_matches(draft);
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
    let notices = normalized.validate_and_normalize()?;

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

    let impact_summary_line = impact.summary_line();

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

struct SettingsWindowState {
    event_tx: Sender<SettingsUiEvent>,
    wake: UiWakeHandle,
    active_cfg: FlashClipConfig,
    sys_mem: SystemMemorySnapshot,
    charged_bytes: usize,
    monitor_options: Vec<MonitorOption>,
    fps_options: Vec<u32>,
    mic_options: Vec<MicOption>,
    suggested_fit_bps: Option<u32>,
    syncing_controls: bool,

    font_normal: HFONT,
    font_bold: HFONT,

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

fn build_monitor_options(displays: &[DisplayCandidate], cfg: &FlashClipConfig) -> Vec<MonitorOption> {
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
        let key = if !d.device_path.trim().is_empty() {
            d.device_path.trim().to_string()
        } else {
            format!("gdi://{}", d.gdi_name.trim())
        };
        opts.push(MonitorOption {
            mode: MonitorMode::Specific,
            device_path: key,
            label: format!("Specific: {}", d.display_label()),
        });
    }

    if cfg.monitor_mode == MonitorMode::Specific
        && !cfg.monitor_device_path.trim().is_empty()
        && !opts.iter().any(|o| {
            o.mode == MonitorMode::Specific
                && o.device_path
                    .eq_ignore_ascii_case(cfg.monitor_device_path.trim())
        })
    {
        opts.push(MonitorOption {
            mode: MonitorMode::Specific,
            device_path: cfg.monitor_device_path.trim().to_string(),
            label: format!("Specific (Disconnected): {}", cfg.monitor_device_path.trim()),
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
        && !opts
            .iter()
            .any(|o| o.endpoint_id.eq_ignore_ascii_case(cfg.mic_endpoint_id.trim()))
    {
        opts.push(MicOption {
            endpoint_id: cfg.mic_endpoint_id.trim().to_string(),
            label: format!("Disconnected Microphone ({})", cfg.mic_endpoint_id.trim()),
        });
    }

    opts
}

impl SettingsWindowState {
    unsafe fn apply_fonts_and_layout(&mut self, hwnd: HWND, dpi: u32) {
        unsafe {
            if !self.font_normal.is_invalid() && !self.font_normal.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font_normal.0));
            }
            if !self.font_bold.is_invalid() && !self.font_bold.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.font_bold.0));
            }
            let (fnorm, fbold) = create_fonts(dpi);
            self.font_normal = fnorm;
            self.font_bold = fbold;

            let normal_ctrls = [
                self.lbl_monitor,
                self.cmb_monitor,
                self.lbl_preset,
                self.cmb_preset,
                self.lbl_fps,
                self.cmb_fps,
                self.lbl_vbps,
                self.edt_vbps_mbps,
                self.chk_cursor,
                self.lbl_buf_preset,
                self.cmb_buf_preset,
                self.lbl_buf_secs,
                self.edt_buf_secs,
                self.lbl_quick_secs,
                self.edt_quick_secs,
                self.lbl_ram_mode,
                self.cmb_ram_mode,
                self.lbl_fixed_mib,
                self.edt_fixed_mib,
                self.btn_fit_bitrate,
                self.lbl_ram_estimate,
                self.lbl_restart_impact,
                self.lbl_audio_mode,
                self.cmb_audio_mode,
                self.chk_mic_enabled,
                self.chk_mic_muted,
                self.lbl_mic_device,
                self.cmb_mic_device,
                self.lbl_sys_gain,
                self.edt_sys_gain,
                self.lbl_mic_gain,
                self.edt_mic_gain,
                self.chk_play_sound,
                self.lbl_quick_hk,
                self.edt_quick_hk,
                self.lbl_full_hk,
                self.edt_full_hk,
                self.lbl_mic_hk,
                self.edt_mic_hk,
                self.lbl_idle_mins,
                self.edt_idle_mins,
                self.chk_startup,
                self.lbl_validation,
                self.btn_apply,
                self.btn_cancel,
            ];
            for c in normal_ctrls {
                if !c.0.is_null() {
                    let _ = SendMessageW(c, WM_SETFONT, Some(WPARAM(fnorm.0 as usize)), Some(LPARAM(1)));
                }
            }
            for c in [
                self.grp_capture,
                self.grp_memory,
                self.grp_audio,
                self.grp_shortcuts,
                self.btn_ok,
            ] {
                if !c.0.is_null() {
                    let _ = SendMessageW(c, WM_SETFONT, Some(WPARAM(fbold.0 as usize)), Some(LPARAM(1)));
                }
            }

            let m = scale_dpi_px(14, dpi);
            let w = scale_dpi_px(584, dpi);
            let ix = m + scale_dpi_px(12, dpi);
            let iw = w - scale_dpi_px(24, dpi);
            let row_h = scale_dpi_px(24, dpi);
            let drop_h = scale_dpi_px(240, dpi);

            let mv = |ctrl: HWND, x: i32, y: i32, cw: i32, ch: i32| {
                if !ctrl.0.is_null() {
                    let _ = SetWindowPos(
                        ctrl,
                        None,
                        x,
                        y,
                        cw,
                        ch,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            };

            // 1. Capture Group:
            let mut y = m;
            let g1_h = scale_dpi_px(120, dpi);
            mv(self.grp_capture, m, y, w, g1_h);

            let r1 = y + scale_dpi_px(24, dpi);
            mv(self.lbl_monitor, ix, r1 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(
                self.cmb_monitor,
                ix + scale_dpi_px(114, dpi),
                r1,
                iw - scale_dpi_px(114, dpi),
                drop_h,
            );

            let r2 = y + scale_dpi_px(56, dpi);
            mv(self.lbl_preset, ix, r2 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(self.cmb_preset, ix + scale_dpi_px(114, dpi), r2, scale_dpi_px(154, dpi), drop_h);
            mv(
                self.lbl_fps,
                ix + scale_dpi_px(280, dpi),
                r2 + scale_dpi_px(3, dpi),
                scale_dpi_px(38, dpi),
                row_h,
            );
            mv(self.cmb_fps, ix + scale_dpi_px(320, dpi), r2, scale_dpi_px(86, dpi), drop_h);
            mv(
                self.lbl_vbps,
                ix + scale_dpi_px(416, dpi),
                r2 + scale_dpi_px(3, dpi),
                scale_dpi_px(82, dpi),
                row_h,
            );
            mv(
                self.edt_vbps_mbps,
                ix + scale_dpi_px(500, dpi),
                r2,
                iw - scale_dpi_px(500, dpi),
                row_h,
            );

            let r3 = y + scale_dpi_px(88, dpi);
            mv(self.chk_cursor, ix + scale_dpi_px(114, dpi), r3, scale_dpi_px(220, dpi), row_h);

            // 2. Replay & Memory Group:
            y += g1_h + scale_dpi_px(8, dpi);
            let g2_h = scale_dpi_px(142, dpi);
            mv(self.grp_memory, m, y, w, g2_h);

            let m1 = y + scale_dpi_px(24, dpi);
            mv(self.lbl_buf_preset, ix, m1 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(
                self.cmb_buf_preset,
                ix + scale_dpi_px(114, dpi),
                m1,
                scale_dpi_px(154, dpi),
                drop_h,
            );
            mv(
                self.lbl_buf_secs,
                ix + scale_dpi_px(280, dpi),
                m1 + scale_dpi_px(3, dpi),
                scale_dpi_px(66, dpi),
                row_h,
            );
            mv(
                self.edt_buf_secs,
                ix + scale_dpi_px(348, dpi),
                m1,
                scale_dpi_px(58, dpi),
                row_h,
            );
            mv(
                self.lbl_quick_secs,
                ix + scale_dpi_px(416, dpi),
                m1 + scale_dpi_px(3, dpi),
                scale_dpi_px(82, dpi),
                row_h,
            );
            mv(
                self.edt_quick_secs,
                ix + scale_dpi_px(500, dpi),
                m1,
                iw - scale_dpi_px(500, dpi),
                row_h,
            );

            let m2 = y + scale_dpi_px(56, dpi);
            mv(self.lbl_ram_mode, ix, m2 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(
                self.cmb_ram_mode,
                ix + scale_dpi_px(114, dpi),
                m2,
                scale_dpi_px(154, dpi),
                drop_h,
            );
            mv(
                self.lbl_fixed_mib,
                ix + scale_dpi_px(280, dpi),
                m2 + scale_dpi_px(3, dpi),
                scale_dpi_px(66, dpi),
                row_h,
            );
            mv(
                self.edt_fixed_mib,
                ix + scale_dpi_px(348, dpi),
                m2,
                scale_dpi_px(68, dpi),
                row_h,
            );
            mv(
                self.btn_fit_bitrate,
                ix + scale_dpi_px(428, dpi),
                m2 - scale_dpi_px(1, dpi),
                iw - scale_dpi_px(428, dpi),
                scale_dpi_px(26, dpi),
            );

            mv(
                self.lbl_ram_estimate,
                ix,
                y + scale_dpi_px(90, dpi),
                iw,
                scale_dpi_px(20, dpi),
            );
            mv(
                self.lbl_restart_impact,
                ix,
                y + scale_dpi_px(112, dpi),
                iw,
                scale_dpi_px(20, dpi),
            );

            // 3. Audio, Microphone & Privacy Group:
            y += g2_h + scale_dpi_px(8, dpi);
            let g3_h = scale_dpi_px(148, dpi);
            mv(self.grp_audio, m, y, w, g3_h);

            let a1 = y + scale_dpi_px(24, dpi);
            mv(self.lbl_audio_mode, ix, a1 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(
                self.cmb_audio_mode,
                ix + scale_dpi_px(114, dpi),
                a1,
                iw - scale_dpi_px(114, dpi),
                drop_h,
            );

            let a2 = y + scale_dpi_px(56, dpi);
            mv(self.chk_mic_enabled, ix + scale_dpi_px(114, dpi), a2, scale_dpi_px(200, dpi), row_h);
            mv(self.chk_mic_muted, ix + scale_dpi_px(326, dpi), a2, scale_dpi_px(210, dpi), row_h);

            let a3 = y + scale_dpi_px(86, dpi);
            mv(self.lbl_mic_device, ix, a3 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(
                self.cmb_mic_device,
                ix + scale_dpi_px(114, dpi),
                a3,
                iw - scale_dpi_px(114, dpi),
                drop_h,
            );

            let a4 = y + scale_dpi_px(118, dpi);
            mv(self.lbl_sys_gain, ix, a4 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(self.edt_sys_gain, ix + scale_dpi_px(114, dpi), a4, scale_dpi_px(58, dpi), row_h);
            mv(
                self.lbl_mic_gain,
                ix + scale_dpi_px(188, dpi),
                a4 + scale_dpi_px(3, dpi),
                scale_dpi_px(88, dpi),
                row_h,
            );
            mv(self.edt_mic_gain, ix + scale_dpi_px(278, dpi), a4, scale_dpi_px(58, dpi), row_h);
            mv(self.chk_play_sound, ix + scale_dpi_px(354, dpi), a4, scale_dpi_px(200, dpi), row_h);

            // 4. Shortcuts & System Group:
            y += g3_h + scale_dpi_px(8, dpi);
            let g4_h = scale_dpi_px(118, dpi);
            mv(self.grp_shortcuts, m, y, w, g4_h);

            let s1 = y + scale_dpi_px(24, dpi);
            mv(self.lbl_quick_hk, ix, s1 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(self.edt_quick_hk, ix + scale_dpi_px(114, dpi), s1, scale_dpi_px(108, dpi), row_h);
            mv(
                self.lbl_full_hk,
                ix + scale_dpi_px(236, dpi),
                s1 + scale_dpi_px(3, dpi),
                scale_dpi_px(86, dpi),
                row_h,
            );
            mv(self.edt_full_hk, ix + scale_dpi_px(324, dpi), s1, scale_dpi_px(108, dpi), row_h);

            let s2 = y + scale_dpi_px(56, dpi);
            mv(self.lbl_mic_hk, ix, s2 + scale_dpi_px(3, dpi), scale_dpi_px(110, dpi), row_h);
            mv(self.edt_mic_hk, ix + scale_dpi_px(114, dpi), s2, scale_dpi_px(108, dpi), row_h);
            mv(
                self.lbl_idle_mins,
                ix + scale_dpi_px(236, dpi),
                s2 + scale_dpi_px(3, dpi),
                scale_dpi_px(130, dpi),
                row_h,
            );
            mv(self.edt_idle_mins, ix + scale_dpi_px(368, dpi), s2, scale_dpi_px(64, dpi), row_h);

            let s3 = y + scale_dpi_px(86, dpi);
            mv(self.chk_startup, ix + scale_dpi_px(114, dpi), s3, scale_dpi_px(280, dpi), row_h);

            // Footer:
            y += g4_h + scale_dpi_px(8, dpi);
            mv(self.lbl_validation, m, y, w, scale_dpi_px(20, dpi));

            y += scale_dpi_px(26, dpi);
            let btn_w = scale_dpi_px(98, dpi);
            let btn_h = scale_dpi_px(30, dpi);
            mv(
                self.btn_ok,
                m + w - btn_w * 3 - scale_dpi_px(16, dpi),
                y,
                btn_w,
                btn_h,
            );
            mv(
                self.btn_apply,
                m + w - btn_w * 2 - scale_dpi_px(8, dpi),
                y,
                btn_w,
                btn_h,
            );
            mv(self.btn_cancel, m + w - btn_w, y, btn_w, btn_h);

            let _ = hwnd;
        }
    }

    unsafe fn populate_controls_from_config(&mut self, cfg: &FlashClipConfig) {
        unsafe {
            self.syncing_controls = true;

            // Monitor selection:
            let mon_idx = self
                .monitor_options
                .iter()
                .position(|o| {
                    o.mode == cfg.monitor_mode
                        && (cfg.monitor_mode != MonitorMode::Specific
                            || o.device_path
                                .eq_ignore_ascii_case(cfg.monitor_device_path.trim()))
                })
                .unwrap_or(0);
            let _ = SendMessageW(self.cmb_monitor, CB_SETCURSEL, Some(WPARAM(mon_idx)), Some(LPARAM(0)));

            // Output preset:
            let preset_idx = match cfg.output_preset {
                OutputPreset::Native => 0,
                OutputPreset::Fit1080p => 1,
                OutputPreset::Fit720p => 2,
            };
            let _ = SendMessageW(
                self.cmb_preset,
                CB_SETCURSEL,
                Some(WPARAM(preset_idx)),
                Some(LPARAM(0)),
            );

            // FPS:
            let fps_idx = self
                .fps_options
                .iter()
                .position(|&f| f == cfg.fps)
                .unwrap_or(1);
            let _ = SendMessageW(self.cmb_fps, CB_SETCURSEL, Some(WPARAM(fps_idx)), Some(LPARAM(0)));

            let mbps = (cfg.video_bitrate_bps as f64) / 1_000_000.0;
            let mbps_str = if (mbps - mbps.round()).abs() < 1e-3 {
                format!("{:.0}", mbps.round())
            } else {
                format!("{mbps:.1}")
            };
            set_ctrl_text(self.edt_vbps_mbps, &mbps_str);
            set_checked(self.chk_cursor, cfg.capture_cursor);

            // Buffer duration & preset:
            let buf_preset_idx = BUFFER_PRESET_SECS
                .iter()
                .position(|&s| s == cfg.buffer_seconds)
                .unwrap_or(BUFFER_PRESET_SECS.len());
            let _ = SendMessageW(
                self.cmb_buf_preset,
                CB_SETCURSEL,
                Some(WPARAM(buf_preset_idx)),
                Some(LPARAM(0)),
            );
            set_ctrl_text(self.edt_buf_secs, &cfg.buffer_seconds.to_string());
            set_ctrl_text(self.edt_quick_secs, &cfg.quick_seconds.to_string());

            let ram_idx = match cfg.ram_mode {
                RamMode::Auto => 0,
                RamMode::Fixed => 1,
            };
            let _ = SendMessageW(self.cmb_ram_mode, CB_SETCURSEL, Some(WPARAM(ram_idx)), Some(LPARAM(0)));
            set_ctrl_text(self.edt_fixed_mib, &cfg.max_ram_mib.to_string());
            let _ = EnableWindow(self.edt_fixed_mib, cfg.ram_mode == RamMode::Fixed);

            // Audio & Mic:
            let audio_idx = match cfg.audio_mode {
                AudioMode::ExcludeDiscord => 0,
                AudioMode::IncludeAll => 1,
                AudioMode::GameOnly => 2,
                AudioMode::VideoOnly => 3,
            };
            let _ = SendMessageW(
                self.cmb_audio_mode,
                CB_SETCURSEL,
                Some(WPARAM(audio_idx)),
                Some(LPARAM(0)),
            );
            set_checked(self.chk_mic_enabled, cfg.mic_enabled);
            set_checked(self.chk_mic_muted, cfg.mic_muted);

            let mic_idx = self
                .mic_options
                .iter()
                .position(|m| m.endpoint_id.eq_ignore_ascii_case(cfg.mic_endpoint_id.trim()))
                .unwrap_or(0);
            let _ = SendMessageW(self.cmb_mic_device, CB_SETCURSEL, Some(WPARAM(mic_idx)), Some(LPARAM(0)));

            set_ctrl_text(
                self.edt_sys_gain,
                &format!("{}", (cfg.system_gain * 100.0).round() as u32),
            );
            set_ctrl_text(
                self.edt_mic_gain,
                &format!("{}", (cfg.mic_gain * 100.0).round() as u32),
            );
            set_checked(self.chk_play_sound, cfg.play_sound);

            // Shortcuts & System:
            set_ctrl_text(self.edt_quick_hk, &cfg.quick_hotkey);
            set_ctrl_text(self.edt_full_hk, &cfg.full_hotkey);
            set_ctrl_text(self.edt_mic_hk, &cfg.mic_mute_hotkey);
            set_ctrl_text(self.edt_idle_mins, &cfg.idle_minutes.to_string());
            set_checked(self.chk_startup, cfg.start_with_windows);

            self.update_audio_control_enablement();
            self.syncing_controls = false;
            self.refresh_live_preview();
        }
    }

    unsafe fn update_audio_control_enablement(&self) {
        unsafe {
            let audio_sel = SendMessageW(self.cmb_audio_mode, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            let has_audio = audio_sel != 3; // 3 == VideoOnly
            let mic_on = has_audio && is_checked(self.chk_mic_enabled);
            let _ = EnableWindow(self.chk_mic_enabled, has_audio);
            let _ = EnableWindow(self.chk_mic_muted, mic_on);
            let _ = EnableWindow(self.cmb_mic_device, mic_on);
            let _ = EnableWindow(self.edt_sys_gain, has_audio);
            let _ = EnableWindow(self.edt_mic_gain, mic_on);
        }
    }

    unsafe fn collect_draft_from_controls(&self) -> Result<FlashClipConfig> {
        unsafe {
            let mut draft = self.active_cfg.clone();

            let mon_sel = SendMessageW(self.cmb_monitor, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            if let Some(opt) = self.monitor_options.get(mon_sel.max(0) as usize) {
                draft.monitor_mode = opt.mode;
                if opt.mode == MonitorMode::Specific {
                    draft.monitor_device_path = opt.device_path.clone();
                }
            }

            let preset_sel = SendMessageW(self.cmb_preset, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            draft.output_preset = match preset_sel {
                1 => OutputPreset::Fit1080p,
                2 => OutputPreset::Fit720p,
                _ => OutputPreset::Native,
            };

            let fps_sel = SendMessageW(self.cmb_fps, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            if let Some(&fps) = self.fps_options.get(fps_sel.max(0) as usize) {
                draft.fps = fps;
            }

            let mbps_raw = read_ctrl_text(self.edt_vbps_mbps);
            let mbps: f64 = mbps_raw
                .trim()
                .parse()
                .context("Video bitrate (Mbps) must be a valid number (1..=60)")?;
            if !mbps.is_finite() || !(1.0..=60.0).contains(&mbps) {
                bail!("Video bitrate must be between 1.0 and 60.0 Mbps");
            }
            draft.video_bitrate_bps = (mbps * 1_000_000.0).round() as u32;
            draft.capture_cursor = is_checked(self.chk_cursor);

            let buf_raw = read_ctrl_text(self.edt_buf_secs);
            let buf_secs: u32 = buf_raw
                .trim()
                .parse()
                .context("Replay Seconds must be an integer (5..=1800)")?;
            if !(5..=1_800).contains(&buf_secs) {
                bail!("Replay Seconds must be between 5 and 1800 seconds");
            }
            draft.buffer_seconds = buf_secs;

            let quick_raw = read_ctrl_text(self.edt_quick_secs);
            let quick_secs: u32 = quick_raw
                .trim()
                .parse()
                .context("Quick Clip Seconds must be an integer (5..=60)")?;
            if !(5..=60).contains(&quick_secs) {
                bail!("Quick Clip Seconds must be between 5 and 60 seconds");
            }
            draft.quick_seconds = quick_secs;

            let ram_sel = SendMessageW(self.cmb_ram_mode, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            draft.ram_mode = if ram_sel == 1 {
                RamMode::Fixed
            } else {
                RamMode::Auto
            };
            if draft.ram_mode == RamMode::Fixed {
                let mib_raw = read_ctrl_text(self.edt_fixed_mib);
                let mib: usize = mib_raw
                    .trim()
                    .parse()
                    .context("Fixed RAM Cap (MiB) must be an integer (32..=16384)")?;
                if !(32..=16_384).contains(&mib) {
                    bail!("Fixed RAM Cap must be between 32 and 16384 MiB");
                }
                draft.max_ram_mib = mib;
            }

            let audio_sel = SendMessageW(self.cmb_audio_mode, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            draft.audio_mode = match audio_sel {
                1 => AudioMode::IncludeAll,
                2 => AudioMode::GameOnly,
                3 => AudioMode::VideoOnly,
                _ => AudioMode::ExcludeDiscord,
            };

            draft.mic_enabled = is_checked(self.chk_mic_enabled);
            draft.mic_muted = is_checked(self.chk_mic_muted);
            let mic_sel = SendMessageW(self.cmb_mic_device, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            if let Some(m) = self.mic_options.get(mic_sel.max(0) as usize) {
                draft.mic_endpoint_id = m.endpoint_id.clone();
            }

            let sys_g_pct: f32 = read_ctrl_text(self.edt_sys_gain)
                .trim()
                .parse()
                .context("System Gain (%) must be a number (0..=400)")?;
            if !sys_g_pct.is_finite() || !(0.0..=400.0).contains(&sys_g_pct) {
                bail!("System Gain (%) must be between 0 and 400%");
            }
            draft.system_gain = (sys_g_pct / 100.0).clamp(0.0, 4.0);

            let mic_g_pct: f32 = read_ctrl_text(self.edt_mic_gain)
                .trim()
                .parse()
                .context("Mic Gain (%) must be a number (0..=400)")?;
            if !mic_g_pct.is_finite() || !(0.0..=400.0).contains(&mic_g_pct) {
                bail!("Mic Gain (%) must be between 0 and 400%");
            }
            draft.mic_gain = (mic_g_pct / 100.0).clamp(0.0, 4.0);
            draft.play_sound = is_checked(self.chk_play_sound);

            draft.quick_hotkey = read_ctrl_text(self.edt_quick_hk).trim().to_string();
            draft.full_hotkey = read_ctrl_text(self.edt_full_hk).trim().to_string();
            draft.mic_mute_hotkey = read_ctrl_text(self.edt_mic_hk).trim().to_string();

            let idle_mins: u32 = read_ctrl_text(self.edt_idle_mins)
                .trim()
                .parse()
                .context("Idle Auto-Pause (minutes) must be an integer (0..=1440)")?;
            if idle_mins > 1_440 {
                bail!("Idle Auto-Pause must be between 0 and 1440 minutes");
            }
            draft.idle_minutes = idle_mins;
            draft.start_with_windows = is_checked(self.chk_startup);

            draft.validate_and_normalize()?;
            Ok(draft)
        }
    }

    unsafe fn refresh_live_preview(&mut self) {
        unsafe {
            if self.syncing_controls {
                return;
            }
            if let Ok(fresh_mem) = probe_system_memory() {
                self.sys_mem = fresh_mem;
            }
            match self.collect_draft_from_controls() {
                Ok(draft) => {
                    match evaluate_settings_draft(
                        &self.active_cfg,
                        &draft,
                        self.sys_mem,
                        self.charged_bytes,
                    ) {
                        Ok(eval) => {
                            self.suggested_fit_bps = eval.budget.suggested_fit_video_bps;
                            set_ctrl_text(self.lbl_ram_estimate, &eval.ram_summary_line);
                            set_ctrl_text(self.lbl_restart_impact, &eval.impact_summary_line);
                            set_ctrl_text(
                                self.lbl_validation,
                                "Draft valid. Click Apply or OK to save.",
                            );
                            let _ = EnableWindow(
                                self.btn_fit_bitrate,
                                self.suggested_fit_bps.is_some(),
                            );
                        }
                        Err(e) => {
                            self.suggested_fit_bps = None;
                            let _ = EnableWindow(self.btn_fit_bitrate, false);
                            set_ctrl_text(self.lbl_validation, &format!("Budget error: {e}"));
                        }
                    }
                }
                Err(e) => {
                    self.suggested_fit_bps = None;
                    let _ = EnableWindow(self.btn_fit_bitrate, false);
                    set_ctrl_text(self.lbl_validation, &format!("Check setting: {e}"));
                }
            }
        }
    }

    unsafe fn try_submit_apply(&mut self, close_on_success: bool) {
        unsafe {
            match self.collect_draft_from_controls() {
                Ok(draft) => {
                    let _ = self.event_tx.try_send(SettingsUiEvent::ApplyRequested {
                        draft: Box::new(draft),
                        close_on_success,
                    });
                    self.wake.wake();
                }
                Err(e) => {
                    set_ctrl_text(self.lbl_validation, &format!("Cannot apply: {e}"));
                }
            }
        }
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
                let slot_ptr = (*cs).lpCreateParams as *mut Option<Box<SettingsWindowState>>;
                if !slot_ptr.is_null() {
                    let attached = attach_userdata_on_nccreate(&mut *slot_ptr, |val| {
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

        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsWindowState;
        if msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if !state_ptr.is_null() {
                let boxed = Box::from_raw(state_ptr);
                let _ = boxed.event_tx.try_send(SettingsUiEvent::WindowClosed);
                boxed.wake.wake();
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        if state_ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let st = &mut *state_ptr;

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
                st.apply_fonts_and_layout(hwnd, new_dpi);
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;

                if code == CBN_SELCHANGE {
                    match id {
                        IDC_CMB_BUF_PRESET => {
                            if !st.syncing_controls {
                                let sel = SendMessageW(
                                    st.cmb_buf_preset,
                                    CB_GETCURSEL,
                                    Some(WPARAM(0)),
                                    Some(LPARAM(0)),
                                )
                                .0;
                                if let Some(&secs) = BUFFER_PRESET_SECS.get(sel.max(0) as usize) {
                                    st.syncing_controls = true;
                                    set_ctrl_text(st.edt_buf_secs, &secs.to_string());
                                    st.syncing_controls = false;
                                }
                                st.refresh_live_preview();
                            }
                            return LRESULT(0);
                        }
                        IDC_CMB_RAM_MODE => {
                            let sel = SendMessageW(
                                st.cmb_ram_mode,
                                CB_GETCURSEL,
                                Some(WPARAM(0)),
                                Some(LPARAM(0)),
                            )
                            .0;
                            let _ = EnableWindow(st.edt_fixed_mib, sel == 1);
                            st.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_AUDIO_MODE => {
                            st.update_audio_control_enablement();
                            st.refresh_live_preview();
                            return LRESULT(0);
                        }
                        IDC_CMB_MONITOR | IDC_CMB_PRESET | IDC_CMB_FPS | IDC_CMB_MIC_DEVICE => {
                            st.refresh_live_preview();
                            return LRESULT(0);
                        }
                        _ => {}
                    }
                }

                if code == EN_CHANGE {
                    if id == IDC_EDT_BUF_SECS && !st.syncing_controls {
                        if let Ok(secs) = read_ctrl_text(st.edt_buf_secs).trim().parse::<u32>() {
                            let p_idx = BUFFER_PRESET_SECS
                                .iter()
                                .position(|&s| s == secs)
                                .unwrap_or(BUFFER_PRESET_SECS.len());
                            st.syncing_controls = true;
                            let _ = SendMessageW(
                                st.cmb_buf_preset,
                                CB_SETCURSEL,
                                Some(WPARAM(p_idx)),
                                Some(LPARAM(0)),
                            );
                            st.syncing_controls = false;
                        }
                        st.refresh_live_preview();
                        return LRESULT(0);
                    }
                    if matches!(
                        id,
                        IDC_EDT_VBPS_MBPS
                            | IDC_EDT_QUICK_SECS
                            | IDC_EDT_FIXED_MIB
                            | IDC_EDT_SYS_GAIN
                            | IDC_EDT_MIC_GAIN
                            | IDC_EDT_QUICK_HK
                            | IDC_EDT_FULL_HK
                            | IDC_EDT_MIC_HK
                            | IDC_EDT_IDLE_MINS
                    ) {
                        st.refresh_live_preview();
                        return LRESULT(0);
                    }
                }

                match id {
                    IDC_CHK_CURSOR
                    | IDC_CHK_MIC_ENABLED
                    | IDC_CHK_MIC_MUTED
                    | IDC_CHK_PLAY_SOUND
                    | IDC_CHK_STARTUP => {
                        if id == IDC_CHK_MIC_ENABLED {
                            st.update_audio_control_enablement();
                        }
                        st.refresh_live_preview();
                        return LRESULT(0);
                    }
                    IDC_BTN_FIT_BITRATE => {
                        if let Some(fit_bps) = st.suggested_fit_bps {
                            let mbps = (fit_bps as f64) / 1_000_000.0;
                            set_ctrl_text(st.edt_vbps_mbps, &format!("{mbps:.1}"));
                            st.refresh_live_preview();
                        }
                        return LRESULT(0);
                    }
                    IDC_BTN_APPLY => {
                        st.try_submit_apply(false);
                        return LRESULT(0);
                    }
                    x if x == IDOK.0 as usize => {
                        st.try_submit_apply(true);
                        return LRESULT(0);
                    }
                    x if x == IDCANCEL.0 as usize => {
                        // Cancel: discard draft completely and close window!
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

            let mut init_slot: Option<Box<SettingsWindowState>> =
                Some(Box::new(SettingsWindowState {
                    event_tx,
                    wake,
                    active_cfg: active_cfg.clone(),
                    sys_mem,
                    charged_bytes,
                    monitor_options,
                    fps_options,
                    mic_options,
                    suggested_fit_bps: None,
                    syncing_controls: false,
                    font_normal: HFONT::default(),
                    font_bold: HFONT::default(),
                    grp_capture: HWND::default(),
                    lbl_monitor: HWND::default(),
                    cmb_monitor: HWND::default(),
                    lbl_preset: HWND::default(),
                    cmb_preset: HWND::default(),
                    lbl_fps: HWND::default(),
                    cmb_fps: HWND::default(),
                    lbl_vbps: HWND::default(),
                    edt_vbps_mbps: HWND::default(),
                    chk_cursor: HWND::default(),
                    grp_memory: HWND::default(),
                    lbl_buf_preset: HWND::default(),
                    cmb_buf_preset: HWND::default(),
                    lbl_buf_secs: HWND::default(),
                    edt_buf_secs: HWND::default(),
                    lbl_quick_secs: HWND::default(),
                    edt_quick_secs: HWND::default(),
                    lbl_ram_mode: HWND::default(),
                    cmb_ram_mode: HWND::default(),
                    lbl_fixed_mib: HWND::default(),
                    edt_fixed_mib: HWND::default(),
                    btn_fit_bitrate: HWND::default(),
                    lbl_ram_estimate: HWND::default(),
                    lbl_restart_impact: HWND::default(),
                    grp_audio: HWND::default(),
                    lbl_audio_mode: HWND::default(),
                    cmb_audio_mode: HWND::default(),
                    chk_mic_enabled: HWND::default(),
                    chk_mic_muted: HWND::default(),
                    lbl_mic_device: HWND::default(),
                    cmb_mic_device: HWND::default(),
                    lbl_sys_gain: HWND::default(),
                    edt_sys_gain: HWND::default(),
                    lbl_mic_gain: HWND::default(),
                    edt_mic_gain: HWND::default(),
                    chk_play_sound: HWND::default(),
                    grp_shortcuts: HWND::default(),
                    lbl_quick_hk: HWND::default(),
                    edt_quick_hk: HWND::default(),
                    lbl_full_hk: HWND::default(),
                    edt_full_hk: HWND::default(),
                    lbl_mic_hk: HWND::default(),
                    edt_mic_hk: HWND::default(),
                    lbl_idle_mins: HWND::default(),
                    edt_idle_mins: HWND::default(),
                    chk_startup: HWND::default(),
                    lbl_validation: HWND::default(),
                    btn_ok: HWND::default(),
                    btn_apply: HWND::default(),
                    btn_cancel: HWND::default(),
                }));
            let slot_ptr: *mut Option<Box<SettingsWindowState>> = &mut init_slot;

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
                return Err(anyhow!("CreateWindowExW returned null HWND for SettingsWindow"));
            }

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

            let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsWindowState;
            if st_ptr.is_null() {
                let _ = DestroyWindow(hwnd);
                bail!("SettingsWindow missing GWLP_USERDATA");
            }
            let st = &mut *st_ptr;

            let mk = |cls: PCWSTR, txt: PCWSTR, st_flags: WINDOW_STYLE, id: usize| -> Result<HWND> {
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

            let cmb_style =
                WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((CBS_DROPDOWNLIST | CBS_HASSTRINGS) as u32);
            let edt_style = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | 0x0080_0000);
            let chk_style = WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);

            // 1. Capture controls (strictly ordered for clean Tab navigation):
            st.grp_capture = mk(w!("BUTTON"), w!("Capture"), WINDOW_STYLE(BS_GROUPBOX as u32), 0)?;
            st.lbl_monitor = mk(w!("STATIC"), w!("Monitor Source:"), WINDOW_STYLE(0), 0)?;
            st.cmb_monitor = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_MONITOR)?;
            st.lbl_preset = mk(w!("STATIC"), w!("Output Size:"), WINDOW_STYLE(0), 0)?;
            st.cmb_preset = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_PRESET)?;
            st.lbl_fps = mk(w!("STATIC"), w!("FPS:"), WINDOW_STYLE(0), 0)?;
            st.cmb_fps = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_FPS)?;
            st.lbl_vbps = mk(w!("STATIC"), w!("Video Mbps:"), WINDOW_STYLE(0), 0)?;
            st.edt_vbps_mbps = mk(w!("EDIT"), w!("14"), edt_style, IDC_EDT_VBPS_MBPS)?;
            st.chk_cursor = mk(w!("BUTTON"), w!("Capture Mouse Cursor"), chk_style, IDC_CHK_CURSOR)?;

            // 2. Replay & Memory controls:
            st.grp_memory = mk(
                w!("BUTTON"),
                w!("Replay & Memory Budget"),
                WINDOW_STYLE(BS_GROUPBOX as u32),
                0,
            )?;
            st.lbl_buf_preset = mk(w!("STATIC"), w!("Replay Length:"), WINDOW_STYLE(0), 0)?;
            st.cmb_buf_preset = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_BUF_PRESET)?;
            st.lbl_buf_secs = mk(w!("STATIC"), w!("Seconds:"), WINDOW_STYLE(0), 0)?;
            st.edt_buf_secs = mk(w!("EDIT"), w!("45"), edt_style, IDC_EDT_BUF_SECS)?;
            st.lbl_quick_secs = mk(w!("STATIC"), w!("Quick Cut (s):"), WINDOW_STYLE(0), 0)?;
            st.edt_quick_secs = mk(w!("EDIT"), w!("20"), edt_style, IDC_EDT_QUICK_SECS)?;
            st.lbl_ram_mode = mk(w!("STATIC"), w!("RAM Policy:"), WINDOW_STYLE(0), 0)?;
            st.cmb_ram_mode = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_RAM_MODE)?;
            st.lbl_fixed_mib = mk(w!("STATIC"), w!("Fixed MiB:"), WINDOW_STYLE(0), 0)?;
            st.edt_fixed_mib = mk(w!("EDIT"), w!("256"), edt_style, IDC_EDT_FIXED_MIB)?;
            st.btn_fit_bitrate = mk(
                w!("BUTTON"),
                w!("Fit Bitrate"),
                WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                IDC_BTN_FIT_BITRATE,
            )?;
            st.lbl_ram_estimate = mk(w!("STATIC"), w!(""), WINDOW_STYLE(0), 0)?;
            st.lbl_restart_impact = mk(w!("STATIC"), w!(""), WINDOW_STYLE(0), 0)?;

            // 3. Audio, Mic & Privacy controls:
            st.grp_audio = mk(
                w!("BUTTON"),
                w!("Audio, Microphone & Privacy"),
                WINDOW_STYLE(BS_GROUPBOX as u32),
                0,
            )?;
            st.lbl_audio_mode = mk(w!("STATIC"), w!("System Audio:"), WINDOW_STYLE(0), 0)?;
            st.cmb_audio_mode = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_AUDIO_MODE)?;
            st.chk_mic_enabled = mk(
                w!("BUTTON"),
                w!("Enable Microphone (Opt-in)"),
                chk_style,
                IDC_CHK_MIC_ENABLED,
            )?;
            st.chk_mic_muted = mk(
                w!("BUTTON"),
                w!("Mute Microphone Live"),
                chk_style,
                IDC_CHK_MIC_MUTED,
            )?;
            st.lbl_mic_device = mk(w!("STATIC"), w!("Mic Input:"), WINDOW_STYLE(0), 0)?;
            st.cmb_mic_device = mk(w!("COMBOBOX"), w!(""), cmb_style, IDC_CMB_MIC_DEVICE)?;
            st.lbl_sys_gain = mk(w!("STATIC"), w!("System Vol (%):"), WINDOW_STYLE(0), 0)?;
            st.edt_sys_gain = mk(w!("EDIT"), w!("100"), edt_style, IDC_EDT_SYS_GAIN)?;
            st.lbl_mic_gain = mk(w!("STATIC"), w!("Mic Vol (%):"), WINDOW_STYLE(0), 0)?;
            st.edt_mic_gain = mk(w!("EDIT"), w!("100"), edt_style, IDC_EDT_MIC_GAIN)?;
            st.chk_play_sound = mk(
                w!("BUTTON"),
                w!("Play Chime on Save/Copy"),
                chk_style,
                IDC_CHK_PLAY_SOUND,
            )?;

            // 4. Shortcuts & System controls:
            st.grp_shortcuts = mk(
                w!("BUTTON"),
                w!("Shortcuts & System"),
                WINDOW_STYLE(BS_GROUPBOX as u32),
                0,
            )?;
            st.lbl_quick_hk = mk(w!("STATIC"), w!("Quick Discord:"), WINDOW_STYLE(0), 0)?;
            st.edt_quick_hk = mk(w!("EDIT"), w!("F8"), edt_style, IDC_EDT_QUICK_HK)?;
            st.lbl_full_hk = mk(w!("STATIC"), w!("Full Replay:"), WINDOW_STYLE(0), 0)?;
            st.edt_full_hk = mk(w!("EDIT"), w!("Alt+F10"), edt_style, IDC_EDT_FULL_HK)?;
            st.lbl_mic_hk = mk(w!("STATIC"), w!("Mic Mute Key:"), WINDOW_STYLE(0), 0)?;
            st.edt_mic_hk = mk(w!("EDIT"), w!(""), edt_style, IDC_EDT_MIC_HK)?;
            st.lbl_idle_mins = mk(w!("STATIC"), w!("Idle Pause (min):"), WINDOW_STYLE(0), 0)?;
            st.edt_idle_mins = mk(w!("EDIT"), w!("0"), edt_style, IDC_EDT_IDLE_MINS)?;
            st.chk_startup = mk(
                w!("BUTTON"),
                w!("Start FlashClip with Windows (--tray)"),
                chk_style,
                IDC_CHK_STARTUP,
            )?;

            // Footer:
            st.lbl_validation = mk(w!("STATIC"), w!(""), WINDOW_STYLE(0), 0)?;
            st.btn_ok = mk(
                w!("BUTTON"),
                w!("OK"),
                WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                IDOK.0 as usize,
            )?;
            st.btn_apply = mk(
                w!("BUTTON"),
                w!("Apply"),
                WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                IDC_BTN_APPLY,
            )?;
            st.btn_cancel = mk(
                w!("BUTTON"),
                w!("Cancel"),
                WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                IDCANCEL.0 as usize,
            )?;

            // Populate dropdown items:
            for m in &st.monitor_options {
                add_combo_item(st.cmb_monitor, &m.label);
            }
            for p in [
                "Native Display Resolution",
                "Fit 1080p (1920×1080)",
                "Fit 720p (1280×720)",
            ] {
                add_combo_item(st.cmb_preset, p);
            }
            for &fps in &st.fps_options {
                add_combo_item(st.cmb_fps, &format!("{fps} FPS"));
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
                add_combo_item(st.cmb_buf_preset, label);
            }
            for rm in ["Auto RAM Ceiling (Recommended)", "Fixed RAM Cap (MiB)"] {
                add_combo_item(st.cmb_ram_mode, rm);
            }
            for am in [
                "Exclude Discord Desktop (Mutes if unavailable)",
                "Include All Audio (Party / Friends)",
                "Active Game Audio Only",
                "Video Only (Audio Off)",
            ] {
                add_combo_item(st.cmb_audio_mode, am);
            }
            for mic in &st.mic_options {
                add_combo_item(st.cmb_mic_device, &mic.label);
            }

            st.apply_fonts_and_layout(hwnd, dpi);
            let cfg_copy = st.active_cfg.clone();
            st.populate_controls_from_config(&cfg_copy);

            if visible {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }

            Ok(Self { hwnd })
        }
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
            let st_ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut SettingsWindowState;
            if !st_ptr.is_null() {
                let st = &mut *st_ptr;
                if let Some(new_active) = accepted_cfg {
                    st.active_cfg = new_active.clone();
                    st.refresh_live_preview();
                }
                set_ctrl_text(st.lbl_validation, status_msg);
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
