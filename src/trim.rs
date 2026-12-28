use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use windows::Win32::Foundation::{
    COLORREF, GetLastError, HWND, LPARAM, LRESULT, RECT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::Graphics::Gdi::{HDC, InvalidateRect};
use windows::Win32::Media::MediaFoundation::{
    IMFSourceReader, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_PD_DURATION,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MFCreateSourceReaderFromURL,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Variant::VT_UI8;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx, MEASUREITEMSTRUCT, ODT_BUTTON, ODT_COMBOBOX, TBM_SETPOS, TBM_SETRANGEMAX,
    TBM_SETRANGEMIN, TBS_AUTOTICKS, TBS_HORZ, TRACKBAR_CLASSW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBN_SELCHANGE,
    CBS_DROPDOWNLIST, CBS_HASSTRINGS, CBS_OWNERDRAWFIXED, CREATESTRUCTW, CreateWindowExW,
    DefWindowProcW, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL, GWLP_USERDATA, GetWindowTextLengthW,
    GetWindowTextW, HMENU, IDCANCEL, IDOK, IsWindow, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE,
    SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
    SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DPICHANGED,
    WM_DRAWITEM, WM_ERASEBKGND, WM_HSCROLL, WM_LBUTTONDOWN, WM_MEASUREITEM, WM_NCCREATE,
    WM_NCDESTROY, WM_PAINT, WM_SETFONT, WM_USER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN,
    WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows_core::{HSTRING, PCWSTR, w};

use crate::control_window::{
    UiWakeHandle, WM_APP_TEST_REENTRANT_DESTROY, WindowCreationGuard,
    attach_rc_userdata_on_nccreate, clone_rc_userdata_from_hwnd, take_rc_userdata_on_ncdestroy,
};
use crate::ring_buffer::HNS_PER_SEC;
use crate::runtime::{AppMfGuard, CancelledJobTracker, ComThreadGuard, next_export_job_id};
use crate::transcoder::{
    DISCORD_MAX_BYTES, DiscordTranscodePlan, MAX_QUICK_GAMING_SECONDS, TranscodePlanDecision,
    plan_discord_transcode,
};
use crate::ui_theme::{
    CB_SETITEMHEIGHT_MSG, CB_SETMINVISIBLE_MSG, CLR_ACCENT, CLR_ACCENT_LIGHT, CLR_CANVAS, CLR_CARD,
    CLR_DROPDOWN_BG, CLR_INPUT_BG, CLR_INPUT_DISABLED, CLR_STATUS_ERR, CLR_STATUS_OK,
    CLR_STATUS_WARN, CLR_TEXT_DISABLED, CLR_TEXT_PRIMARY, CLR_TEXT_SECONDARY, DC_HASDEFID_FLAG,
    DM_GETDEFID_MSG, DarkThemeResources, EditBoxSpec, InsetBannerSpec, STATIC_CLEAN_STYLE,
    SectionCardSpec, apply_ctl_color, apply_win11_dark_window_chrome, delete_font_array,
    draw_dark_combobox_list_item, draw_dark_owner_button, focus_padded_edit_on_parent_click,
    install_dark_button_subclass, install_dark_combobox_subclass, install_dark_edit_subclass,
    install_dark_trackbar_subclass, paint_dark_dialog_surface, paint_hwnd_double_buffered,
    position_padded_edit_control, resize_window_to_client_area, should_route_enter_to_default_cta,
};

const TRIM_CLIENT_W_96: i32 = 668;
const TRIM_CLIENT_H_96: i32 = 502;

/// `<commctrl.h>` `#define TBM_GETPOS (WM_USER)` (`0x0400`).
const TBM_GETPOS_MSG: u32 = WM_USER;

/// Minimum valid trim cut duration (`0.50 s` = `5,000,000` hns).
pub const MIN_TRIM_DURATION_HNS: i64 = 5_000_000;
/// Slider permille granularity (`0..=1000`).
pub const SLIDER_MAX_PERMILLE: i32 = 1_000;

static LIVE_TRIM_USERDATA_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently allocated `TrimWindow` `GWLP_USERDATA` payloads (for leak verification tests).
pub fn live_trim_userdata_count() -> usize {
    LIVE_TRIM_USERDATA_COUNT.load(Ordering::Acquire)
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrimClipInfo {
    pub path: PathBuf,
    pub file_bytes: u64,
    pub duration_hns: i64,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub has_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrimRangeStatus {
    Valid {
        in_hns: i64,
        out_hns: i64,
        cut_hns: i64,
        plan: DiscordTranscodePlan,
        estimated_bytes: u64,
    },
    NeedsShorterCut {
        in_hns: i64,
        out_hns: i64,
        cut_hns: i64,
        max_seconds: u32,
        suggested_in_hns: i64,
        suggested_out_hns: i64,
    },
    InvalidRange {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub enum TrimUiEvent {
    RequestTrim {
        job_id: u64,
        source_path: PathBuf,
        in_hns: i64,
        out_hns: i64,
    },
    CancelTrim {
        job_id: u64,
    },
    WindowClosed {
        cancelled_job_id: Option<u64>,
    },
}

fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

/// Probes an MP4 file's metadata and **immediately releases `IMFSourceReader`** so zero file handles
/// or persistent GPU/preview surfaces stay open while the Trimmer UI is displayed.
pub fn probe_trim_source(path: &Path) -> Result<TrimClipInfo> {
    let meta = fs::metadata(path)
        .with_context(|| format!("Clip file does not exist: {}", path.display()))?;
    let file_bytes = meta.len();
    if file_bytes == 0 {
        bail!("Clip file is empty (0 bytes): {}", path.display());
    }

    let _com = ComThreadGuard::init(COINIT_MULTITHREADED)?;
    let _mf = AppMfGuard::acquire()?;

    unsafe {
        let url = HSTRING::from(path.as_os_str());
        let reader: IMFSourceReader = MFCreateSourceReaderFromURL(&url, None)
            .with_context(|| format!("Could not open MP4 container: {}", path.display()))?;

        let duration_hns = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()
            .and_then(|prop| {
                let inner = &*prop.Anonymous.Anonymous;
                if inner.vt == VT_UI8 && inner.Anonymous.uhVal > 0 {
                    Some(inner.Anonymous.uhVal.min(i64::MAX as u64) as i64)
                } else {
                    None
                }
            })
            .unwrap_or(0);

        if duration_hns < min_trim_container_floor_hns() {
            bail!(
                "Clip duration ({:.2}s) is too short to trim",
                (duration_hns as f64) / (HNS_PER_SEC as f64)
            );
        }

        let v_mt = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .context("MP4 has no valid video track")?;
        let (width, height) = unpack_u32_pair(v_mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0));
        let (fps_num, fps_den) = unpack_u32_pair(
            v_mt.GetUINT64(&MF_MT_FRAME_RATE)
                .unwrap_or((60u64 << 32) | 1),
        );
        if width < 64 || height < 64 {
            bail!("Invalid video dimensions {}x{}", width, height);
        }

        let has_audio = reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
            .is_ok();

        // Explicit drop releases Win32 file handle immediately before returning!
        drop(v_mt);
        drop(reader);

        Ok(TrimClipInfo {
            path: path.to_path_buf(),
            file_bytes,
            duration_hns,
            duration_secs: (duration_hns as f64) / (HNS_PER_SEC as f64),
            width,
            height,
            fps_num: fps_num.max(1),
            fps_den: fps_den.max(1),
            has_audio,
        })
    }
}

#[inline]
const fn min_trim_container_floor_hns() -> i64 {
    2_000_000 // 0.20s container floor
}

/// Scans `output_root` and its immediate `<GameName>` folders for finalized `.mp4` clips (ignoring `.partial.mp4`),
/// sorted newest-first, preferring master Full Replays and local recovery clips ahead of already-trimmed `_discord.mp4` shares.
pub fn discover_recent_local_clips(output_root: &Path, max_clips: usize) -> Vec<PathBuf> {
    if max_clips == 0 || !output_root.exists() {
        return Vec::new();
    }

    let mut found: Vec<(PathBuf, bool, SystemTime)> = Vec::new();
    let mut dirs_to_scan = vec![output_root.to_path_buf()];

    if let Ok(entries) = fs::read_dir(output_root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                dirs_to_scan.push(p);
            }
        }
    }

    for dir in dirs_to_scan {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let lower = fname.to_ascii_lowercase();
            if !lower.ends_with(".mp4") || lower.ends_with(".partial.mp4") || lower.starts_with('.')
            {
                continue;
            }
            let is_master_or_recovery =
                !lower.ends_with("_discord.mp4") && !lower.ends_with("_trim_discord.mp4");
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            found.push((p, is_master_or_recovery, mtime));
        }
    }

    // Sort strictly newest-first by modification time (tie-breaking masters ahead of shares):
    found.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.1.cmp(&a.1)));
    found
        .into_iter()
        .take(max_clips)
        .map(|(p, _, _)| p)
        .collect()
}

/// Formats a 100-ns timestamp into `M:SS.t` (e.g. `"0:20.0"`, `"4:45.3"`).
pub fn format_hns_timecode(hns: i64) -> String {
    let clamped = hns.max(0);
    let tenths_total = (clamped + 500_000) / 1_000_000;
    let tenths = tenths_total % 10;
    let total_secs = tenths_total / 10;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}.{tenths}")
}

/// Parses either plain seconds (`"20"`, `"12.5"`) or `MM:SS(.t)` / `HH:MM:SS(.t)` (`"2:15.5"`) into 100-ns ticks.
pub fn parse_timecode_to_hns(raw: &str) -> Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Timecode cannot be empty");
    }

    let parts: Vec<&str> = trimmed.split(':').collect();
    let total_secs: f64 = match parts.as_slice() {
        [sec_str] => sec_str
            .trim()
            .parse::<f64>()
            .with_context(|| format!("Invalid seconds value '{trimmed}'"))?,
        [min_str, sec_str] => {
            let mins = min_str
                .trim()
                .parse::<u64>()
                .with_context(|| format!("Invalid minutes in '{trimmed}'"))?;
            let secs = sec_str
                .trim()
                .parse::<f64>()
                .with_context(|| format!("Invalid seconds in '{trimmed}'"))?;
            if !(0.0..60.0).contains(&secs) {
                bail!("Seconds part in '{trimmed}' must be in 0..60");
            }
            (mins as f64) * 60.0 + secs
        }
        [hr_str, min_str, sec_str] => {
            let hrs = hr_str
                .trim()
                .parse::<u64>()
                .with_context(|| format!("Invalid hours in '{trimmed}'"))?;
            let mins = min_str
                .trim()
                .parse::<u64>()
                .with_context(|| format!("Invalid minutes in '{trimmed}'"))?;
            let secs = sec_str
                .trim()
                .parse::<f64>()
                .with_context(|| format!("Invalid seconds in '{trimmed}'"))?;
            if mins >= 60 || !(0.0..60.0).contains(&secs) {
                bail!("Minutes/seconds out of range in '{trimmed}'");
            }
            (hrs as f64) * 3600.0 + (mins as f64) * 60.0 + secs
        }
        _ => bail!("Unrecognized timecode format '{trimmed}' (use MM:SS.t or seconds)"),
    };

    if !total_secs.is_finite() || total_secs < 0.0 || total_secs > 86_400.0 {
        bail!("Timecode '{trimmed}' is out of valid range");
    }

    Ok((total_secs * (HNS_PER_SEC as f64)).round() as i64)
}

/// Computes `(in_hns, out_hns)` for a `"Last N seconds"` tail preset, clamped safely within `[0, duration_hns]`.
pub fn apply_tail_preset(duration_hns: i64, last_seconds: u32) -> (i64, i64) {
    let dur = duration_hns.max(MIN_TRIM_DURATION_HNS);
    let cut = ((last_seconds.max(1) as i64) * HNS_PER_SEC).min(dur);
    let in_hns = (dur - cut).max(0);
    (in_hns, dur)
}

/// Converts slider permille positions (`0..=1000`) into clamped `(in_hns, out_hns)` preserving `>= MIN_TRIM_DURATION_HNS`.
pub fn slider_permille_to_hns_range(
    duration_hns: i64,
    in_permille: i32,
    out_permille: i32,
    moved_in: bool,
) -> (i64, i64) {
    let dur = duration_hns.max(MIN_TRIM_DURATION_HNS);
    let p_in = in_permille.clamp(0, SLIDER_MAX_PERMILLE) as i128;
    let p_out = out_permille.clamp(0, SLIDER_MAX_PERMILLE) as i128;

    let mut in_hns = ((dur as i128 * p_in) / (SLIDER_MAX_PERMILLE as i128)) as i64;
    let mut out_hns = ((dur as i128 * p_out) / (SLIDER_MAX_PERMILLE as i128)) as i64;
    let min_gap = MIN_TRIM_DURATION_HNS.min(dur);

    if out_hns - in_hns < min_gap {
        if moved_in {
            in_hns = (out_hns - min_gap).max(0);
            out_hns = (in_hns + min_gap).min(dur);
        } else {
            out_hns = (in_hns + min_gap).min(dur);
            in_hns = (out_hns - min_gap).max(0);
        }
    }
    (in_hns, out_hns)
}

#[inline]
pub fn hns_to_slider_permille(duration_hns: i64, pos_hns: i64) -> i32 {
    if duration_hns <= 0 {
        return 0;
    }
    let clamped = pos_hns.clamp(0, duration_hns) as i128;
    let perm = ((clamped * (SLIDER_MAX_PERMILLE as i128)) + (duration_hns as i128 / 2))
        / (duration_hns as i128);
    perm.clamp(0, SLIDER_MAX_PERMILLE as i128) as i32
}

/// Validates `[in_hns, out_hns)` against `clip` and computes the exact Discord `< 9.5 MB` transcode plan
/// (or returns `NeedsShorterCut { max_seconds, ... }` without silently shortening the user's selection!).
pub fn evaluate_trim_selection(clip: &TrimClipInfo, in_hns: i64, out_hns: i64) -> TrimRangeStatus {
    if in_hns < 0 {
        return TrimRangeStatus::InvalidRange {
            reason: "Start time (In) cannot be negative".to_string(),
        };
    }
    // Allow tiny 0.1s timecode display rounding at the exact end of the container:
    if out_hns > clip.duration_hns + 1_200_000 {
        return TrimRangeStatus::InvalidRange {
            reason: format!(
                "End time ({}) exceeds clip length ({})",
                format_hns_timecode(out_hns),
                format_hns_timecode(clip.duration_hns)
            ),
        };
    }
    let clamped_out = out_hns.min(clip.duration_hns);
    if clamped_out <= in_hns {
        return TrimRangeStatus::InvalidRange {
            reason: "End time (Out) must be greater than Start time (In)".to_string(),
        };
    }
    let cut_hns = clamped_out - in_hns;
    let min_req = MIN_TRIM_DURATION_HNS.min(clip.duration_hns);
    if cut_hns < min_req {
        return TrimRangeStatus::InvalidRange {
            reason: "Selection must be at least 0.5 seconds".to_string(),
        };
    }

    match plan_discord_transcode(
        clip.width,
        clip.height,
        clip.fps_num,
        clip.fps_den,
        cut_hns,
        clip.has_audio,
    ) {
        Ok(TranscodePlanDecision::Ready(plan)) => {
            let total_bps = (plan.video_bitrate_bps as u128) + (plan.audio_bitrate_bps as u128);
            let est_payload = (total_bps * (cut_hns as u128)) / (8 * (HNS_PER_SEC as u128));
            let est_muxed = ((est_payload * 103) / 100).min((DISCORD_MAX_BYTES - 1) as u128) as u64;
            TrimRangeStatus::Valid {
                in_hns,
                out_hns: clamped_out,
                cut_hns,
                plan,
                estimated_bytes: est_muxed,
            }
        }
        Ok(TranscodePlanDecision::NeedsTrim { max_seconds }) => {
            let max_cut = (max_seconds as i64) * HNS_PER_SEC;
            let suggested_out = clamped_out;
            let suggested_in = (suggested_out - max_cut).max(0);
            TrimRangeStatus::NeedsShorterCut {
                in_hns,
                out_hns: clamped_out,
                cut_hns,
                max_seconds,
                suggested_in_hns: suggested_in,
                suggested_out_hns: suggested_out,
            }
        }
        Err(e) => TrimRangeStatus::InvalidRange {
            reason: format!("{e}"),
        },
    }
}

// ============================================================================
// Lazy Native Win32 Trimmer Dialog (`TrimWindow`)
// ============================================================================

const IDC_CLIP_COMBO: usize = 201;
const IDC_BTN_REFRESH_CLIPS: usize = 202;
const IDC_SLIDER_IN: usize = 203;
const IDC_SLIDER_OUT: usize = 204;
const IDC_EDIT_IN: usize = 205;
const IDC_EDIT_OUT: usize = 206;
const IDC_BTN_LAST_15: usize = 207;
const IDC_BTN_LAST_20: usize = 208;
const IDC_BTN_LAST_30: usize = 209;
const IDC_BTN_LAST_45: usize = 210;
const IDC_BTN_LAST_60: usize = 211;
const IDC_BTN_FIT_MAX: usize = 212;
const IDC_BTN_CANCEL_JOB: usize = 213;

#[inline]
fn scale_px(px_96: i32, dpi: u32) -> i32 {
    ((px_96 as i64 * dpi.max(96) as i64 + 48) / 96) as i32
}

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
struct TrimControls {
    cmb_clips: HWND,
    btn_refresh: HWND,
    lbl_source_meta: HWND,

    lbl_slider_in: HWND,
    sld_in: HWND,
    lbl_slider_out: HWND,
    sld_out: HWND,
    lbl_in_edit: HWND,
    edt_in: HWND,
    lbl_out_edit: HWND,
    edt_out: HWND,

    btn_last_15: HWND,
    btn_last_20: HWND,
    btn_last_30: HWND,
    btn_last_45: HWND,
    btn_last_60: HWND,
    btn_fit_max: HWND,

    lbl_plan_summary: HWND,
    lbl_status_msg: HWND,

    btn_trim_copy: HWND,
    btn_cancel_job: HWND,
    btn_close: HWND,
}

struct TrimWindowState {
    hwnd: HWND,
    dpi: u32,
    output_root: PathBuf,
    clips: Vec<PathBuf>,
    current_clip: Option<TrimClipInfo>,
    evaluation: TrimRangeStatus,
    export_busy: bool,
    active_trim_job_id: Option<u64>,
    plan_tone_color: COLORREF,
    status_tone_color: COLORREF,
    theme: DarkThemeResources,
    cards: [SectionCardSpec; 3],
    summary_banner: InsetBannerSpec,
    edit_boxes: [EditBoxSpec; 2],
    ctrls: TrimControls,
}

/// Safe interior-mutable `GWLP_USERDATA` container for `TrimWindow`.
/// Never holds a `Ref` / `RefMut` borrow across Win32 message-dispatching FFI calls (`SetWindowTextW`,
/// `SendMessageW`, `EnableWindow`, `SetWindowPos`, `ShowWindow`, `DestroyWindow`), eliminating synchronous
/// `EN_CHANGE` / `CBN_SELCHANGE` `&mut` aliasing UB.
struct TrimWindowUserData {
    suppress_notifications: Cell<bool>,
    fully_initialized: Cell<bool>,
    cancelled_tracker: Option<CancelledJobTracker>,
    event_tx: Sender<TrimUiEvent>,
    wake: UiWakeHandle,
    state: RefCell<TrimWindowState>,
}

impl TrimWindowUserData {
    fn new(
        output_root: PathBuf,
        event_tx: Sender<TrimUiEvent>,
        wake: UiWakeHandle,
        cancelled_tracker: Option<CancelledJobTracker>,
    ) -> Rc<Self> {
        LIVE_TRIM_USERDATA_COUNT.fetch_add(1, Ordering::AcqRel);
        let theme = unsafe { DarkThemeResources::new(96) };
        Rc::new(Self {
            suppress_notifications: Cell::new(false),
            fully_initialized: Cell::new(false),
            cancelled_tracker,
            event_tx,
            wake,
            state: RefCell::new(TrimWindowState {
                hwnd: HWND::default(),
                dpi: 96,
                output_root,
                clips: Vec::new(),
                current_clip: None,
                evaluation: TrimRangeStatus::InvalidRange {
                    reason: "Initializing...".to_string(),
                },
                export_busy: false,
                active_trim_job_id: None,
                plan_tone_color: CLR_TEXT_PRIMARY,
                status_tone_color: CLR_TEXT_SECONDARY,
                theme,
                cards: [SectionCardSpec {
                    rect: RECT::default(),
                    title: "",
                }; 3],
                summary_banner: InsetBannerSpec {
                    rect: RECT::default(),
                    accent_color: CLR_ACCENT,
                },
                edit_boxes: [EditBoxSpec {
                    hwnd: HWND::default(),
                    box_rect: RECT::default(),
                }; 2],
                ctrls: TrimControls::default(),
            }),
        })
    }
}

impl Drop for TrimWindowUserData {
    fn drop(&mut self) {
        LIVE_TRIM_USERDATA_COUNT.fetch_sub(1, Ordering::AcqRel);
    }
}

unsafe fn read_hwnd_text(hwnd: HWND) -> String {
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

unsafe fn set_hwnd_text(hwnd: HWND, text: &str) {
    if !hwnd.0.is_null() {
        let h = HSTRING::from(text);
        unsafe {
            let _ = SetWindowTextW(hwnd, &h);
        }
    }
}

impl TrimWindowUserData {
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
                ctrls.cmb_clips,
                ctrls.btn_refresh,
                ctrls.lbl_source_meta,
                ctrls.lbl_slider_in,
                ctrls.sld_in,
                ctrls.lbl_slider_out,
                ctrls.sld_out,
                ctrls.lbl_in_edit,
                ctrls.edt_in,
                ctrls.lbl_out_edit,
                ctrls.edt_out,
                ctrls.btn_last_15,
                ctrls.btn_last_20,
                ctrls.btn_last_30,
                ctrls.btn_last_45,
                ctrls.btn_last_60,
                ctrls.btn_fit_max,
                ctrls.lbl_status_msg,
                ctrls.btn_cancel_job,
                ctrls.btn_close,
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
            for c in [ctrls.lbl_plan_summary, ctrls.btn_trim_copy] {
                if !c.0.is_null() {
                    let _ = SendMessageW(
                        c,
                        WM_SETFONT,
                        Some(WPARAM(fsemi.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }

            if !ctrls.cmb_clips.0.is_null() {
                let _ = SendMessageW(
                    ctrls.cmb_clips,
                    CB_SETITEMHEIGHT_MSG,
                    Some(WPARAM((-1isize) as usize)),
                    Some(LPARAM(scale_px(26, dpi) as isize)),
                );
                let _ = SendMessageW(
                    ctrls.cmb_clips,
                    CB_SETITEMHEIGHT_MSG,
                    Some(WPARAM(0)),
                    Some(LPARAM(scale_px(28, dpi) as isize)),
                );
                let _ = SendMessageW(
                    ctrls.cmb_clips,
                    CB_SETMINVISIBLE_MSG,
                    Some(WPARAM(16)),
                    Some(LPARAM(0)),
                );
            }

            delete_font_array(old_fonts);

            let m = scale_px(16, dpi);
            let w = scale_px(636, dpi);
            let inner_x = m + scale_px(18, dpi);
            let inner_w = w - scale_px(36, dpi); // 600px @ 96 DPI
            let ctrl_h = scale_px(32, dpi);

            let mv = |ctrl: HWND, x: i32, y: i32, cw: i32, ch: i32| {
                if !ctrl.0.is_null() {
                    let _ = SetWindowPos(ctrl, None, x, y, cw, ch, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            };

            let mut cards = [SectionCardSpec {
                rect: RECT::default(),
                title: "",
            }; 3];
            let mut edits = [EditBoxSpec {
                hwnd: HWND::default(),
                box_rect: RECT::default(),
            }; 2];

            // 1. Saved Local Clip Card:
            let mut y = scale_px(14, dpi);
            let grp1_h = scale_px(110, dpi);
            cards[0] = SectionCardSpec {
                rect: RECT {
                    left: m,
                    top: y,
                    right: m + w,
                    bottom: y + grp1_h,
                },
                title: "Saved Local Clip",
            };
            let btn_ref_w = scale_px(98, dpi);
            mv(
                ctrls.cmb_clips,
                inner_x,
                y + scale_px(44, dpi),
                inner_w - btn_ref_w - scale_px(10, dpi),
                scale_px(480, dpi),
            );
            mv(
                ctrls.btn_refresh,
                inner_x + inner_w - btn_ref_w,
                y + scale_px(44, dpi),
                btn_ref_w,
                ctrl_h,
            );
            mv(
                ctrls.lbl_source_meta,
                inner_x,
                y + scale_px(82, dpi),
                inner_w,
                scale_px(19, dpi),
            );

            // 2. Trim Selection Range Card:
            y += grp1_h + scale_px(10, dpi);
            let grp2_h = scale_px(196, dpi);
            cards[1] = SectionCardSpec {
                rect: RECT {
                    left: m,
                    top: y,
                    right: m + w,
                    bottom: y + grp2_h,
                },
                title: "Trim Selection Range (In / Out)",
            };

            let lbl_w = scale_px(54, dpi);
            mv(
                ctrls.lbl_slider_in,
                inner_x,
                y + scale_px(48, dpi),
                lbl_w,
                scale_px(20, dpi),
            );
            mv(
                ctrls.sld_in,
                inner_x + lbl_w,
                y + scale_px(43, dpi),
                inner_w - lbl_w,
                scale_px(30, dpi),
            );
            mv(
                ctrls.lbl_slider_out,
                inner_x,
                y + scale_px(82, dpi),
                lbl_w,
                scale_px(20, dpi),
            );
            mv(
                ctrls.sld_out,
                inner_x + lbl_w,
                y + scale_px(77, dpi),
                inner_w - lbl_w,
                scale_px(30, dpi),
            );

            let edit_y = y + scale_px(114, dpi);
            mv(
                ctrls.lbl_in_edit,
                inner_x,
                edit_y + scale_px(7, dpi),
                scale_px(82, dpi),
                scale_px(19, dpi),
            );
            edits[0] = position_padded_edit_control(
                ctrls.edt_in,
                inner_x + scale_px(86, dpi),
                edit_y,
                scale_px(112, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.lbl_out_edit,
                inner_x + scale_px(218, dpi),
                edit_y + scale_px(7, dpi),
                scale_px(90, dpi),
                scale_px(19, dpi),
            );
            edits[1] = position_padded_edit_control(
                ctrls.edt_out,
                inner_x + scale_px(312, dpi),
                edit_y,
                scale_px(112, dpi),
                ctrl_h,
                dpi,
            );
            mv(
                ctrls.btn_fit_max,
                inner_x + inner_w - scale_px(136, dpi),
                edit_y,
                scale_px(136, dpi),
                ctrl_h,
            );

            let preset_y = y + scale_px(154, dpi);
            let p_btn_w = scale_px(112, dpi);
            let p_gap = (inner_w - p_btn_w * 5) / 4;
            for (idx, b) in [
                ctrls.btn_last_15,
                ctrls.btn_last_20,
                ctrls.btn_last_30,
                ctrls.btn_last_45,
                ctrls.btn_last_60,
            ]
            .into_iter()
            .enumerate()
            {
                mv(
                    b,
                    inner_x + (idx as i32) * (p_btn_w + p_gap),
                    preset_y,
                    p_btn_w,
                    scale_px(30, dpi),
                );
            }

            // 3. Discord Quality & Size Budget Card:
            y += grp2_h + scale_px(10, dpi);
            let grp3_h = scale_px(100, dpi);
            cards[2] = SectionCardSpec {
                rect: RECT {
                    left: m,
                    top: y,
                    right: m + w,
                    bottom: y + grp3_h,
                },
                title: "Discord Quality & Size Budget",
            };
            let banner_top = y + scale_px(43, dpi);
            let banner_rc = RECT {
                left: inner_x,
                top: banner_top,
                right: inner_x + inner_w,
                bottom: banner_top + scale_px(46, dpi),
            };
            mv(
                ctrls.lbl_plan_summary,
                inner_x + scale_px(14, dpi),
                banner_top + scale_px(5, dpi),
                inner_w - scale_px(24, dpi),
                scale_px(18, dpi),
            );
            mv(
                ctrls.lbl_status_msg,
                inner_x + scale_px(14, dpi),
                banner_top + scale_px(24, dpi),
                inner_w - scale_px(24, dpi),
                scale_px(18, dpi),
            );

            // Footer CTAs:
            y += grp3_h + scale_px(14, dpi);
            let trim_btn_w = scale_px(216, dpi);
            let cancel_btn_w = scale_px(120, dpi);
            let close_btn_w = scale_px(110, dpi);
            let btn_h = scale_px(34, dpi);
            mv(
                ctrls.btn_trim_copy,
                m + w - trim_btn_w - cancel_btn_w - close_btn_w - scale_px(16, dpi),
                y,
                trim_btn_w,
                btn_h,
            );
            mv(
                ctrls.btn_cancel_job,
                m + w - cancel_btn_w - close_btn_w - scale_px(8, dpi),
                y,
                cancel_btn_w,
                btn_h,
            );
            mv(ctrls.btn_close, m + w - close_btn_w, y, close_btn_w, btn_h);

            if let Ok(mut st) = self.state.try_borrow_mut() {
                st.cards = cards;
                st.summary_banner.rect = banner_rc;
                st.edit_boxes = edits;
            }
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }

    unsafe fn reload_clip_list(&self, preferred_clip: Option<&Path>) {
        unsafe {
            let (output_root, ctrls) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (st.output_root.clone(), st.ctrls)
            };

            let mut discovered = discover_recent_local_clips(&output_root, 16);
            if let Some(pref) = preferred_clip
                && pref.exists()
                && !discovered.iter().any(|p| p == pref)
            {
                discovered.insert(0, pref.to_path_buf());
            }

            {
                let _sup = SuppressNotificationsGuard::enter(&self.suppress_notifications);
                let _ = SendMessageW(
                    ctrls.cmb_clips,
                    CB_RESETCONTENT,
                    Some(WPARAM(0)),
                    Some(LPARAM(0)),
                );

                if discovered.is_empty() {
                    let empty_label = HSTRING::from("(No saved MP4 clips found in output folder)");
                    let _ = SendMessageW(
                        ctrls.cmb_clips,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(empty_label.as_ptr() as isize)),
                    );
                    let _ = SendMessageW(
                        ctrls.cmb_clips,
                        CB_SETCURSEL,
                        Some(WPARAM(0)),
                        Some(LPARAM(0)),
                    );
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.clips.clear();
                        st.current_clip = None;
                    }
                    set_hwnd_text(
                        ctrls.lbl_source_meta,
                        "Save a Full Replay (Alt+F10) first, then click Refresh.",
                    );
                    drop(_sup);
                    self.refresh_evaluation_from_range(0, 0);
                    return;
                }

                let mut selected_idx = 0usize;
                for (idx, p) in discovered.iter().enumerate() {
                    if preferred_clip.is_some_and(|pref| pref == p.as_path()) {
                        selected_idx = idx;
                    }
                    let game = p
                        .parent()
                        .and_then(|d| d.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("Clips");
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("clip.mp4");
                    let label = HSTRING::from(format!("{game} / {fname}"));
                    let _ = SendMessageW(
                        ctrls.cmb_clips,
                        CB_ADDSTRING,
                        Some(WPARAM(0)),
                        Some(LPARAM(label.as_ptr() as isize)),
                    );
                }
                let _ = SendMessageW(
                    ctrls.cmb_clips,
                    CB_SETCURSEL,
                    Some(WPARAM(selected_idx)),
                    Some(LPARAM(0)),
                );

                if let Ok(mut st) = self.state.try_borrow_mut() {
                    st.clips = discovered;
                }
                drop(_sup);
                self.load_selected_clip(selected_idx);
            }
        }
    }

    unsafe fn load_selected_clip(&self, index: usize) {
        unsafe {
            let (path_opt, ctrls) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (st.clips.get(index).cloned(), st.ctrls)
            };

            let Some(path) = path_opt else {
                if let Ok(mut st) = self.state.try_borrow_mut() {
                    st.current_clip = None;
                }
                self.refresh_evaluation_from_range(0, 0);
                return;
            };

            match probe_trim_source(&path) {
                Ok(info) => {
                    let fps = (info.fps_num as f64) / (info.fps_den.max(1) as f64);
                    let mb = (info.file_bytes as f64) / 1_000_000.0;
                    let audio_txt = if info.has_audio {
                        "AAC Audio"
                    } else {
                        "Video Only"
                    };
                    let meta_line = format!(
                        "Source: {}×{} @ {:.0} fps · Duration {} ({mb:.1} MB) · {audio_txt}",
                        info.width,
                        info.height,
                        fps,
                        format_hns_timecode(info.duration_hns)
                    );
                    let (def_in, def_out) = apply_tail_preset(info.duration_hns, 20);
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.current_clip = Some(info);
                    }
                    set_hwnd_text(ctrls.lbl_source_meta, &meta_line);
                    self.set_range_controls_and_evaluate(def_in, def_out, true, true);
                }
                Err(e) => {
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.current_clip = None;
                    }
                    set_hwnd_text(ctrls.lbl_source_meta, &format!("Cannot open clip: {e}"));
                    self.refresh_evaluation_from_range(0, 0);
                }
            }
        }
    }

    unsafe fn set_range_controls_and_evaluate(
        &self,
        in_hns: i64,
        out_hns: i64,
        update_edits: bool,
        update_sliders: bool,
    ) {
        unsafe {
            let (dur, ctrls) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                let d = st
                    .current_clip
                    .as_ref()
                    .map(|c| c.duration_hns)
                    .unwrap_or(0);
                (d, st.ctrls)
            };

            {
                let _sup = SuppressNotificationsGuard::enter(&self.suppress_notifications);
                if update_sliders {
                    let p_in = hns_to_slider_permille(dur, in_hns);
                    let p_out = hns_to_slider_permille(dur, out_hns);
                    let _ = SendMessageW(
                        ctrls.sld_in,
                        TBM_SETPOS,
                        Some(WPARAM(1)),
                        Some(LPARAM(p_in as isize)),
                    );
                    let _ = SendMessageW(
                        ctrls.sld_out,
                        TBM_SETPOS,
                        Some(WPARAM(1)),
                        Some(LPARAM(p_out as isize)),
                    );
                }
                if update_edits {
                    set_hwnd_text(ctrls.edt_in, &format_hns_timecode(in_hns));
                    set_hwnd_text(ctrls.edt_out, &format_hns_timecode(out_hns));
                }
            }

            self.refresh_evaluation_from_range(in_hns, out_hns);
        }
    }

    unsafe fn refresh_evaluation_from_range(&self, in_hns: i64, out_hns: i64) {
        unsafe {
            let (parent_hwnd, clip_opt, export_busy, ctrls) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (st.hwnd, st.current_clip.clone(), st.export_busy, st.ctrls)
            };

            let Some(clip) = clip_opt else {
                let mut brc = None;
                if let Ok(mut st) = self.state.try_borrow_mut() {
                    st.evaluation = TrimRangeStatus::InvalidRange {
                        reason: "No valid local MP4 clip selected".to_string(),
                    };
                    st.plan_tone_color = CLR_TEXT_SECONDARY;
                    st.status_tone_color = CLR_TEXT_SECONDARY;
                    if st.summary_banner.accent_color != CLR_ACCENT {
                        st.summary_banner.accent_color = CLR_ACCENT;
                        brc = Some(st.summary_banner.rect);
                    }
                }
                if let Some(rc) = brc
                    && !parent_hwnd.0.is_null()
                {
                    let _ = InvalidateRect(Some(parent_hwnd), Some(&rc), false);
                }
                set_hwnd_text(ctrls.lbl_plan_summary, "Select a saved clip above to trim.");
                let _ = EnableWindow(ctrls.btn_trim_copy, false);
                let _ = EnableWindow(ctrls.btn_fit_max, false);
                let _ = EnableWindow(ctrls.btn_cancel_job, export_busy);
                return;
            };

            let eval = evaluate_trim_selection(&clip, in_hns, out_hns);
            let (plan_text, status_text_opt, enable_trim, enable_fit, plan_clr, status_clr, accent) =
                match &eval {
                    TrimRangeStatus::Valid {
                        in_hns: s,
                        out_hns: e,
                        cut_hns,
                        plan,
                        estimated_bytes,
                    } => {
                        let v_mbps = (plan.video_bitrate_bps as f64) / 1_000_000.0;
                        let est_mb = (*estimated_bytes as f64) / 1_000_000.0;
                        let p_txt = format!(
                            "Cut: {} ({} → {}) · {}×{} @ {}fps ({v_mbps:.2} Mbps) · Est ~{est_mb:.1} MB (< 9.5 MB)",
                            format_hns_timecode(*cut_hns),
                            format_hns_timecode(*s),
                            format_hns_timecode(*e),
                            plan.width,
                            plan.height,
                            plan.fps
                        );
                        let s_txt = if !export_busy {
                            Some(
                                "Ready: Source MP4 stays untouched; trimmed share copies to clipboard (Ctrl+V)."
                                    .to_string(),
                            )
                        } else {
                            None
                        };
                        let st_clr = if export_busy {
                            CLR_ACCENT_LIGHT
                        } else {
                            CLR_STATUS_OK
                        };
                        (
                            p_txt,
                            s_txt,
                            !export_busy,
                            false,
                            CLR_TEXT_PRIMARY,
                            st_clr,
                            CLR_STATUS_OK,
                        )
                    }
                    TrimRangeStatus::NeedsShorterCut {
                        cut_hns,
                        max_seconds,
                        ..
                    } => {
                        let p_txt = format!(
                            "Selection ({}) exceeds Discord quality budget — maximum {}s allowed.",
                            format_hns_timecode(*cut_hns),
                            max_seconds
                        );
                        let s_txt = Some(format!(
                            "Click 'Fit Max ({max_seconds}s)' or shorten In/Out before trimming."
                        ));
                        (
                            p_txt,
                            s_txt,
                            false,
                            !export_busy,
                            CLR_STATUS_WARN,
                            CLR_TEXT_SECONDARY,
                            CLR_STATUS_WARN,
                        )
                    }
                    TrimRangeStatus::InvalidRange { reason } => (
                        format!("Invalid range: {reason}"),
                        None,
                        false,
                        false,
                        CLR_STATUS_ERR,
                        CLR_TEXT_SECONDARY,
                        CLR_STATUS_ERR,
                    ),
                };

            let mut brc = None;
            if let Ok(mut st) = self.state.try_borrow_mut() {
                st.evaluation = eval;
                st.plan_tone_color = plan_clr;
                if status_text_opt.is_some() {
                    st.status_tone_color = status_clr;
                }
                if st.summary_banner.accent_color != accent {
                    st.summary_banner.accent_color = accent;
                    brc = Some(st.summary_banner.rect);
                }
            }
            if let Some(rc) = brc
                && !parent_hwnd.0.is_null()
            {
                let _ = InvalidateRect(Some(parent_hwnd), Some(&rc), false);
            }

            set_hwnd_text(ctrls.lbl_plan_summary, &plan_text);
            if let Some(st_msg) = status_text_opt {
                set_hwnd_text(ctrls.lbl_status_msg, &st_msg);
            }
            let _ = EnableWindow(ctrls.btn_trim_copy, enable_trim);
            let _ = EnableWindow(ctrls.btn_fit_max, enable_fit);
            let _ = EnableWindow(ctrls.btn_cancel_job, export_busy);
        }
    }

    unsafe fn on_edit_changed(&self) {
        unsafe {
            if self.suppress_notifications.get() {
                return;
            }
            let (dur_opt, ctrls) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (st.current_clip.as_ref().map(|c| c.duration_hns), st.ctrls)
            };
            let Some(dur) = dur_opt else {
                return;
            };

            let in_txt = read_hwnd_text(ctrls.edt_in);
            let out_txt = read_hwnd_text(ctrls.edt_out);
            match (
                parse_timecode_to_hns(&in_txt),
                parse_timecode_to_hns(&out_txt),
            ) {
                (Ok(in_hns), Ok(out_hns)) => {
                    {
                        let _sup = SuppressNotificationsGuard::enter(&self.suppress_notifications);
                        let p_in = hns_to_slider_permille(dur, in_hns);
                        let p_out = hns_to_slider_permille(dur, out_hns);
                        let _ = SendMessageW(
                            ctrls.sld_in,
                            TBM_SETPOS,
                            Some(WPARAM(1)),
                            Some(LPARAM(p_in as isize)),
                        );
                        let _ = SendMessageW(
                            ctrls.sld_out,
                            TBM_SETPOS,
                            Some(WPARAM(1)),
                            Some(LPARAM(p_out as isize)),
                        );
                    }
                    self.refresh_evaluation_from_range(in_hns, out_hns);
                }
                (Err(e), _) | (_, Err(e)) => {
                    let err_str = format!("{e}");
                    let mut brc = None;
                    let parent_hwnd = self
                        .state
                        .try_borrow()
                        .ok()
                        .map(|st| st.hwnd)
                        .unwrap_or_default();
                    if let Ok(mut st) = self.state.try_borrow_mut() {
                        st.evaluation = TrimRangeStatus::InvalidRange {
                            reason: err_str.clone(),
                        };
                        st.plan_tone_color = CLR_STATUS_ERR;
                        if st.summary_banner.accent_color != CLR_STATUS_ERR {
                            st.summary_banner.accent_color = CLR_STATUS_ERR;
                            brc = Some(st.summary_banner.rect);
                        }
                    }
                    if let Some(rc) = brc
                        && !parent_hwnd.0.is_null()
                    {
                        let _ = InvalidateRect(Some(parent_hwnd), Some(&rc), false);
                    }
                    set_hwnd_text(
                        ctrls.lbl_plan_summary,
                        &format!("Timecode error: {err_str}"),
                    );
                    let _ = EnableWindow(ctrls.btn_trim_copy, false);
                    let _ = EnableWindow(ctrls.btn_fit_max, false);
                }
            }
        }
    }

    unsafe fn on_slider_scrolled(&self, moved_hwnd: HWND) {
        unsafe {
            if self.suppress_notifications.get() {
                return;
            }
            let (dur_opt, ctrls) = {
                let Ok(st) = self.state.try_borrow() else {
                    return;
                };
                (st.current_clip.as_ref().map(|c| c.duration_hns), st.ctrls)
            };
            let Some(dur) = dur_opt else {
                return;
            };

            let p_in = SendMessageW(
                ctrls.sld_in,
                TBM_GETPOS_MSG,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as i32;
            let p_out = SendMessageW(
                ctrls.sld_out,
                TBM_GETPOS_MSG,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            )
            .0 as i32;
            let moved_in = moved_hwnd == ctrls.sld_in;
            let (in_hns, out_hns) = slider_permille_to_hns_range(dur, p_in, p_out, moved_in);
            self.set_range_controls_and_evaluate(in_hns, out_hns, true, true);
        }
    }
}

unsafe extern "system" fn trim_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                let slot_ptr = (*cs).lpCreateParams as *mut Option<Rc<TrimWindowUserData>>;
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
            if let Some(ud) = take_rc_userdata_on_ncdestroy::<TrimWindowUserData>(hwnd)
                && ud.fully_initialized.replace(false)
            {
                let cancelled_job_id = ud
                    .state
                    .try_borrow_mut()
                    .ok()
                    .and_then(|mut st| st.active_trim_job_id.take());
                if let (Some(jid), Some(tracker)) = (cancelled_job_id, &ud.cancelled_tracker) {
                    tracker.record_cancelled(jid);
                }
                let _ = ud
                    .event_tx
                    .try_send(TrimUiEvent::WindowClosed { cancelled_job_id });
                ud.wake.wake();
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let Some(ud) = clone_rc_userdata_from_hwnd::<TrimWindowUserData>(hwnd) else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        if msg == WM_APP_TEST_REENTRANT_DESTROY {
            let _sup = SuppressNotificationsGuard::enter(&ud.suppress_notifications);
            let _ = DestroyWindow(hwnd);
            // `WM_NCDESTROY` already dropped the window's stored `Rc`; verify `ud` remains valid across `_sup` drop and state read:
            let has_root = ud
                .state
                .try_borrow()
                .map(|st| usize::from(!st.output_root.as_os_str().is_empty()) as isize)
                .unwrap_or(0);
            let strong = Rc::strong_count(&ud) as isize;
            return LRESULT((strong << 16) | has_root);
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
                        st.summary_banner,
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
                    (*mis).itemHeight = scale_px(28, dpi) as u32;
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
                            st.ctrls,
                        )
                    });
                    if let Some((dpi, fnorm, fsemi, ctrls)) = snap_opt {
                        let d = &*dis;
                        if d.CtlType == ODT_BUTTON {
                            let is_primary = d.hwndItem == ctrls.btn_trim_copy;
                            let on_canvas = d.hwndItem == ctrls.btn_trim_copy
                                || d.hwndItem == ctrls.btn_cancel_job
                                || d.hwndItem == ctrls.btn_close;
                            let parent_bg = if on_canvas { CLR_CANVAS } else { CLR_CARD };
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
                        st.plan_tone_color,
                        st.status_tone_color,
                        st.theme.brush_card,
                        st.theme.brush_input,
                        st.theme.brush_input_disabled,
                    )
                });
                if let Some((
                    is_edit,
                    ctrls,
                    plan_clr,
                    status_clr,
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
                    if ctrl == ctrls.lbl_plan_summary {
                        return apply_ctl_color(hdc, plan_clr, CLR_INPUT_BG, br_input);
                    }
                    if ctrl == ctrls.lbl_status_msg {
                        return apply_ctl_color(hdc, status_clr, CLR_INPUT_BG, br_input);
                    }
                    return apply_ctl_color(hdc, CLR_TEXT_SECONDARY, CLR_CARD, br_card);
                }
            }
            DM_GETDEFID_MSG => {
                let btn_trim = ud
                    .state
                    .try_borrow()
                    .ok()
                    .map(|st| st.ctrls.btn_trim_copy)
                    .unwrap_or_default();
                if should_route_enter_to_default_cta(btn_trim) {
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
            WM_HSCROLL => {
                if ud.suppress_notifications.get() {
                    return LRESULT(0);
                }
                let ctrl_hwnd = HWND(lparam.0 as *mut core::ffi::c_void);
                let is_slider = ud.state.try_borrow().ok().is_some_and(|st| {
                    ctrl_hwnd == st.ctrls.sld_in || ctrl_hwnd == st.ctrls.sld_out
                });
                if is_slider {
                    ud.on_slider_scrolled(ctrl_hwnd);
                    return LRESULT(0);
                }
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;

                if id == IDC_CLIP_COMBO && (code == 7 || code == 8) {
                    let ctrl_hwnd = HWND(lparam.0 as *mut core::ffi::c_void);
                    if !ctrl_hwnd.0.is_null() {
                        let _ = InvalidateRect(Some(ctrl_hwnd), None, false);
                    }
                    return LRESULT(0);
                }

                if id == IDC_CLIP_COMBO && code == CBN_SELCHANGE {
                    let ctrl_hwnd = HWND(lparam.0 as *mut core::ffi::c_void);
                    if !ctrl_hwnd.0.is_null() {
                        let _ = InvalidateRect(Some(ctrl_hwnd), None, false);
                    }
                    if ud.suppress_notifications.get() {
                        return LRESULT(0);
                    }
                    let cmb = ud
                        .state
                        .try_borrow()
                        .ok()
                        .map(|st| st.ctrls.cmb_clips)
                        .unwrap_or_default();
                    if !cmb.0.is_null() {
                        let sel =
                            SendMessageW(cmb, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
                        if sel >= 0 {
                            ud.load_selected_clip(sel as usize);
                        }
                    }
                    return LRESULT(0);
                }
                if (id == IDC_EDIT_IN || id == IDC_EDIT_OUT) && code == EN_CHANGE {
                    if !ud.suppress_notifications.get() {
                        ud.on_edit_changed();
                    }
                    return LRESULT(0);
                }

                match id {
                    IDC_BTN_REFRESH_CLIPS => {
                        let cur_path = ud
                            .state
                            .try_borrow()
                            .ok()
                            .and_then(|st| st.current_clip.as_ref().map(|c| c.path.clone()));
                        ud.reload_clip_list(cur_path.as_deref());
                        return LRESULT(0);
                    }
                    IDC_BTN_LAST_15 | IDC_BTN_LAST_20 | IDC_BTN_LAST_30 | IDC_BTN_LAST_45
                    | IDC_BTN_LAST_60 => {
                        let secs = match id {
                            IDC_BTN_LAST_15 => 15,
                            IDC_BTN_LAST_20 => 20,
                            IDC_BTN_LAST_30 => 30,
                            IDC_BTN_LAST_45 => 45,
                            _ => MAX_QUICK_GAMING_SECONDS,
                        };
                        let dur_opt = ud
                            .state
                            .try_borrow()
                            .ok()
                            .and_then(|st| st.current_clip.as_ref().map(|c| c.duration_hns));
                        if let Some(dur) = dur_opt {
                            let (s, e) = apply_tail_preset(dur, secs);
                            ud.set_range_controls_and_evaluate(s, e, true, true);
                        }
                        return LRESULT(0);
                    }
                    IDC_BTN_FIT_MAX => {
                        let fit_opt = ud.state.try_borrow().ok().and_then(|st| {
                            if let TrimRangeStatus::NeedsShorterCut {
                                suggested_in_hns,
                                suggested_out_hns,
                                ..
                            } = st.evaluation
                            {
                                Some((suggested_in_hns, suggested_out_hns))
                            } else {
                                None
                            }
                        });
                        if let Some((s, e)) = fit_opt {
                            ud.set_range_controls_and_evaluate(s, e, true, true);
                        }
                        return LRESULT(0);
                    }
                    x if x == IDOK.0 as usize => {
                        let launch_opt = {
                            let Ok(mut st) = ud.state.try_borrow_mut() else {
                                return LRESULT(0);
                            };
                            if !st.export_busy
                                && let (
                                    Some(clip),
                                    TrimRangeStatus::Valid {
                                        in_hns, out_hns, ..
                                    },
                                ) = (&st.current_clip, &st.evaluation)
                            {
                                let job_id = next_export_job_id();
                                let req = (job_id, clip.path.clone(), *in_hns, *out_hns, st.ctrls);
                                st.export_busy = true;
                                st.active_trim_job_id = Some(job_id);
                                Some(req)
                            } else {
                                None
                            }
                        };
                        if let Some((job_id, source_path, in_hns, out_hns, ctrls)) = launch_opt {
                            if let Ok(mut st) = ud.state.try_borrow_mut() {
                                st.status_tone_color = CLR_ACCENT_LIGHT;
                            }
                            set_hwnd_text(
                                ctrls.lbl_status_msg,
                                "Trimming & compressing for Discord (< 9.5 MB)...",
                            );
                            let _ = EnableWindow(ctrls.btn_trim_copy, false);
                            let _ = EnableWindow(ctrls.btn_cancel_job, true);
                            let _ = ud.event_tx.try_send(TrimUiEvent::RequestTrim {
                                job_id,
                                source_path,
                                in_hns,
                                out_hns,
                            });
                            ud.wake.wake();
                        }
                        return LRESULT(0);
                    }
                    IDC_BTN_CANCEL_JOB => {
                        let cancel_opt = ud.state.try_borrow().ok().and_then(|st| {
                            if st.export_busy {
                                st.active_trim_job_id
                                    .map(|jid| (jid, st.ctrls.lbl_status_msg))
                            } else {
                                None
                            }
                        });
                        if let Some((job_id, lbl_status)) = cancel_opt {
                            if let Some(ref tracker) = ud.cancelled_tracker {
                                tracker.record_cancelled(job_id);
                            }
                            if let Ok(mut st) = ud.state.try_borrow_mut() {
                                st.status_tone_color = CLR_STATUS_WARN;
                            }
                            set_hwnd_text(lbl_status, "Cancelling active trim...");
                            let _ = ud.event_tx.try_send(TrimUiEvent::CancelTrim { job_id });
                            ud.wake.wake();
                        }
                        return LRESULT(0);
                    }
                    x if x == IDCANCEL.0 as usize => {
                        // DestroyWindow dispatches WM_NCDESTROY synchronously, emitting
                        // `WindowClosed { cancelled_job_id }` for any active in-flight trim job!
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

/// Lazy on-demand Win32 Trimmer dialog wrapper. Allocates zero resources until opened by the user.
pub struct TrimWindow {
    hwnd: HWND,
}

impl TrimWindow {
    pub fn open(
        output_root: PathBuf,
        preferred_clip: Option<&Path>,
        event_tx: Sender<TrimUiEvent>,
        wake: UiWakeHandle,
        visible: bool,
    ) -> Result<Self> {
        Self::open_internal(
            output_root,
            preferred_clip,
            event_tx,
            wake,
            None,
            visible,
            None,
        )
        .0
    }

    pub fn open_with_cancel_tracker(
        output_root: PathBuf,
        preferred_clip: Option<&Path>,
        event_tx: Sender<TrimUiEvent>,
        wake: UiWakeHandle,
        cancelled_tracker: CancelledJobTracker,
        visible: bool,
    ) -> Result<Self> {
        Self::open_internal(
            output_root,
            preferred_clip,
            event_tx,
            wake,
            Some(cancelled_tracker),
            visible,
            None,
        )
        .0
    }

    /// Test-support constructor injecting a deterministic child-control creation failure at `fail_at_child_idx`
    /// (`0`-based) and returning `(Err(...), created_parent_hwnd)` to verify RAII `WindowCreationGuard`
    /// destroys the parent `HWND` and frees `GWLP_USERDATA` cleanly.
    pub fn open_with_fail_at_child_for_test(
        output_root: PathBuf,
        preferred_clip: Option<&Path>,
        event_tx: Sender<TrimUiEvent>,
        wake: UiWakeHandle,
        fail_at_child_idx: usize,
    ) -> (Result<Self>, HWND) {
        Self::open_internal(
            output_root,
            preferred_clip,
            event_tx,
            wake,
            None,
            false,
            Some(fail_at_child_idx),
        )
    }

    fn open_internal(
        output_root: PathBuf,
        preferred_clip: Option<&Path>,
        event_tx: Sender<TrimUiEvent>,
        wake: UiWakeHandle,
        cancelled_tracker: Option<CancelledJobTracker>,
        visible: bool,
        fail_at_child_idx: Option<usize>,
    ) -> (Result<Self>, HWND) {
        let mut created_parent = HWND::default();
        let res = (|| -> Result<Self> {
            #[allow(clippy::field_reassign_with_default)]
            unsafe {
                let icc = INITCOMMONCONTROLSEX {
                    dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                    dwICC: ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
                };
                let _ = InitCommonControlsEx(&icc);

                let hinstance = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
                let class_name = w!("FlashClipNativeTrimWindow");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(trim_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                register_class_ignore_exists(&wc);

                let mut init_slot: Option<Rc<TrimWindowUserData>> = Some(TrimWindowUserData::new(
                    output_root,
                    event_tx,
                    wake,
                    cancelled_tracker,
                ));
                let slot_ptr: *mut Option<Rc<TrimWindowUserData>> = &mut init_slot;

                let style =
                    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    w!("FlashClip — Trim Clip for Discord (< 9.5 MB)"),
                    style,
                    140,
                    120,
                    TRIM_CLIENT_W_96,
                    TRIM_CLIENT_H_96,
                    None,
                    None,
                    Some(hinstance.into()),
                    Some(slot_ptr.cast()),
                )
                .context("CreateWindowExW for TrimWindow failed")?;

                if hwnd.0.is_null() {
                    return Err(anyhow!("CreateWindowExW returned null HWND for TrimWindow"));
                }
                created_parent = hwnd;

                // Immediately arm RAII `WindowCreationGuard`: any early `?` below destroys `hwnd`
                // and synchronously runs `WM_NCDESTROY`, freeing `GWLP_USERDATA` with zero leak!
                let hwnd_guard = WindowCreationGuard::new(hwnd);

                let Some(ud) = clone_rc_userdata_from_hwnd::<TrimWindowUserData>(hwnd) else {
                    bail!("TrimWindow missing GWLP_USERDATA after creation");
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
                    TRIM_CLIENT_W_96,
                    TRIM_CLIENT_H_96,
                    dpi,
                    true,
                );

                let mut child_seq = 0usize;
                let mut mk =
                    |cls: PCWSTR, txt: PCWSTR, st_flags: WINDOW_STYLE, id: usize| -> Result<HWND> {
                        let cur_idx = child_seq;
                        child_seq += 1;
                        if fail_at_child_idx == Some(cur_idx) {
                            bail!("Injected TrimWindow child creation failure at index {cur_idx}");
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
                let btn_style = WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
                let edt_style = WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);

                let mut ctrls = TrimControls::default();
                ctrls.cmb_clips = mk(
                    w!("COMBOBOX"),
                    w!(""),
                    WS_TABSTOP
                        | WS_VSCROLL
                        | WINDOW_STYLE(
                            (CBS_DROPDOWNLIST | CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32,
                        ),
                    IDC_CLIP_COMBO,
                )?;
                ctrls.btn_refresh = mk(
                    w!("BUTTON"),
                    w!("Refresh"),
                    btn_style,
                    IDC_BTN_REFRESH_CLIPS,
                )?;
                ctrls.lbl_source_meta = mk(w!("STATIC"), w!(""), lbl_style, 0)?;

                ctrls.lbl_slider_in = mk(w!("STATIC"), w!("Start:"), lbl_style, 0)?;
                ctrls.sld_in = mk(
                    TRACKBAR_CLASSW,
                    w!(""),
                    WS_TABSTOP | WINDOW_STYLE(TBS_HORZ | TBS_AUTOTICKS),
                    IDC_SLIDER_IN,
                )?;
                ctrls.lbl_slider_out = mk(w!("STATIC"), w!("End:"), lbl_style, 0)?;
                ctrls.sld_out = mk(
                    TRACKBAR_CLASSW,
                    w!(""),
                    WS_TABSTOP | WINDOW_STYLE(TBS_HORZ | TBS_AUTOTICKS),
                    IDC_SLIDER_OUT,
                )?;

                for sld in [ctrls.sld_in, ctrls.sld_out] {
                    let _ = SendMessageW(sld, TBM_SETRANGEMIN, Some(WPARAM(0)), Some(LPARAM(0)));
                    let _ = SendMessageW(
                        sld,
                        TBM_SETRANGEMAX,
                        Some(WPARAM(1)),
                        Some(LPARAM(SLIDER_MAX_PERMILLE as isize)),
                    );
                }

                ctrls.lbl_in_edit = mk(w!("STATIC"), w!("In (MM:SS):"), lbl_style, 0)?;
                ctrls.edt_in = mk(w!("EDIT"), w!("0:00.0"), edt_style, IDC_EDIT_IN)?;
                ctrls.lbl_out_edit = mk(w!("STATIC"), w!("Out (MM:SS):"), lbl_style, 0)?;
                ctrls.edt_out = mk(w!("EDIT"), w!("0:20.0"), edt_style, IDC_EDIT_OUT)?;
                ctrls.btn_fit_max = mk(
                    w!("BUTTON"),
                    w!("Fit Max (60s)"),
                    btn_style,
                    IDC_BTN_FIT_MAX,
                )?;

                ctrls.btn_last_15 = mk(w!("BUTTON"), w!("Last 15s"), btn_style, IDC_BTN_LAST_15)?;
                ctrls.btn_last_20 = mk(w!("BUTTON"), w!("Last 20s"), btn_style, IDC_BTN_LAST_20)?;
                ctrls.btn_last_30 = mk(w!("BUTTON"), w!("Last 30s"), btn_style, IDC_BTN_LAST_30)?;
                ctrls.btn_last_45 = mk(w!("BUTTON"), w!("Last 45s"), btn_style, IDC_BTN_LAST_45)?;
                ctrls.btn_last_60 = mk(w!("BUTTON"), w!("Last 60s"), btn_style, IDC_BTN_LAST_60)?;

                ctrls.lbl_plan_summary = mk(w!("STATIC"), w!(""), lbl_style, 0)?;
                ctrls.lbl_status_msg = mk(w!("STATIC"), w!(""), lbl_style, 0)?;

                ctrls.btn_trim_copy = mk(
                    w!("BUTTON"),
                    w!("Trim & Copy for Discord"),
                    btn_style,
                    IDOK.0 as usize,
                )?;
                ctrls.btn_cancel_job = mk(
                    w!("BUTTON"),
                    w!("Cancel Trim"),
                    btn_style,
                    IDC_BTN_CANCEL_JOB,
                )?;
                ctrls.btn_close = mk(
                    w!("BUTTON"),
                    w!("Close (Esc)"),
                    btn_style,
                    IDCANCEL.0 as usize,
                )?;

                install_dark_combobox_subclass(ctrls.cmb_clips, CLR_CARD);
                install_dark_trackbar_subclass(ctrls.sld_in, CLR_CARD);
                install_dark_trackbar_subclass(ctrls.sld_out, CLR_CARD);
                install_dark_edit_subclass(ctrls.edt_in);
                install_dark_edit_subclass(ctrls.edt_out);
                for card_btn in [
                    ctrls.btn_refresh,
                    ctrls.btn_fit_max,
                    ctrls.btn_last_15,
                    ctrls.btn_last_20,
                    ctrls.btn_last_30,
                    ctrls.btn_last_45,
                    ctrls.btn_last_60,
                ] {
                    install_dark_button_subclass(card_btn, false, CLR_CARD);
                }
                install_dark_button_subclass(ctrls.btn_trim_copy, true, CLR_CANVAS);
                install_dark_button_subclass(ctrls.btn_cancel_job, false, CLR_CANVAS);
                install_dark_button_subclass(ctrls.btn_close, false, CLR_CANVAS);

                {
                    let mut st = ud
                        .state
                        .try_borrow_mut()
                        .map_err(|_| anyhow!("TrimWindow state unexpectedly borrowed"))?;
                    st.ctrls = ctrls;
                }

                ud.apply_fonts_and_layout(hwnd, dpi);
                ud.reload_clip_list(preferred_clip);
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
            #[allow(clippy::field_reassign_with_default)]
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
    }

    pub fn edit_in_hwnd(&self) -> Option<HWND> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<TrimWindowUserData>(self.hwnd)?;
            ud.state.try_borrow().ok().map(|st| st.ctrls.edt_in)
        }
    }

    pub fn is_export_busy(&self) -> bool {
        if !self.is_alive() {
            return false;
        }
        unsafe {
            let Some(ud) = clone_rc_userdata_from_hwnd::<TrimWindowUserData>(self.hwnd) else {
                return false;
            };
            ud.state.try_borrow().ok().is_some_and(|st| st.export_busy)
        }
    }

    pub fn active_trim_job_id(&self) -> Option<u64> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<TrimWindowUserData>(self.hwnd)?;
            ud.state
                .try_borrow()
                .ok()
                .and_then(|st| st.active_trim_job_id)
        }
    }

    /// Programmatically starts a trim job on this `TrimWindow` (used by tests when no probed MP4 is loaded),
    /// returning the allocated monotonic `job_id` and emitting `TrimUiEvent::RequestTrim`.
    pub fn begin_trim_job_for_test(
        &self,
        source_path: PathBuf,
        in_hns: i64,
        out_hns: i64,
    ) -> Option<u64> {
        if !self.is_alive() {
            return None;
        }
        unsafe {
            let ud = clone_rc_userdata_from_hwnd::<TrimWindowUserData>(self.hwnd)?;
            let (job_id, ctrls) = {
                let mut st = ud.state.try_borrow_mut().ok()?;
                if st.export_busy {
                    return None;
                }
                let jid = next_export_job_id();
                st.export_busy = true;
                st.active_trim_job_id = Some(jid);
                (jid, st.ctrls)
            };
            set_hwnd_text(
                ctrls.lbl_status_msg,
                "Trimming & compressing for Discord (< 9.5 MB)...",
            );
            let _ = EnableWindow(ctrls.btn_trim_copy, false);
            let _ = EnableWindow(ctrls.btn_cancel_job, true);
            let _ = ud.event_tx.try_send(TrimUiEvent::RequestTrim {
                job_id,
                source_path,
                in_hns,
                out_hns,
            });
            ud.wake.wake();
            Some(job_id)
        }
    }

    /// Updates `TrimWindow` ONLY if `job_id` matches its active in-flight trim job (`active_trim_job_id == Some(job_id)`).
    /// Returns `true` if `job_id` matched and cleared `export_busy`; returns `false` (leaving `export_busy` and
    /// `active_trim_job_id` untouched!) if `job_id` belonged to an unrelated rejected/completed `F8` or `Alt+F10` save.
    pub fn notify_job_finished(&self, job_id: u64, message: &str) -> bool {
        if !self.is_alive() {
            return false;
        }
        unsafe {
            let Some(ud) = clone_rc_userdata_from_hwnd::<TrimWindowUserData>(self.hwnd) else {
                return false;
            };
            let matched = {
                let Ok(mut st) = ud.state.try_borrow_mut() else {
                    return false;
                };
                if st.active_trim_job_id != Some(job_id) {
                    return false;
                }
                st.export_busy = false;
                st.active_trim_job_id = None;
                let msg_lower = message.to_ascii_lowercase();
                st.status_tone_color = if msg_lower.contains("fail") || msg_lower.contains("error")
                {
                    CLR_STATUS_ERR
                } else if msg_lower.contains("cancel") {
                    CLR_STATUS_WARN
                } else {
                    CLR_STATUS_OK
                };
                let can_trim = matches!(st.evaluation, TrimRangeStatus::Valid { .. });
                let can_fit = matches!(st.evaluation, TrimRangeStatus::NeedsShorterCut { .. });
                Some((st.ctrls, can_trim, can_fit))
            };
            if let Some((ctrls, can_trim, can_fit)) = matched {
                set_hwnd_text(ctrls.lbl_status_msg, message);
                let _ = EnableWindow(ctrls.btn_trim_copy, can_trim);
                let _ = EnableWindow(ctrls.btn_fit_max, can_fit);
                let _ = EnableWindow(ctrls.btn_cancel_job, false);
                true
            } else {
                false
            }
        }
    }
}

impl Drop for TrimWindow {
    fn drop(&mut self) {
        if self.is_alive() {
            #[allow(clippy::field_reassign_with_default)]
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe fn register_class_ignore_exists(wc: &WNDCLASSW) {
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::RegisterClassW(wc);
    }
}
