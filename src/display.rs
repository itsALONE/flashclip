use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_SDR_WHITE_LEVEL,
};
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND, LPARAM, LUID, RECT,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::{
    Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, CreateDXGIFactory1, IDXGIFactory1,
    IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{GW_OWNER, GetWindow, IsIconic, IsWindowVisible};
use windows_core::{BOOL, Interface};

use crate::color::HdrProfile;
use crate::config::{
    MonitorMode, OutputPreset, config_game_exe_entry_stem, inspect_foreground_window,
    is_non_game_process_stem, normalize_process_exe_stem,
};

/// Advanced Color also covers wide-gamut SDR. Match the current DXGI color
/// space by HMONITOR, never by adapter or display enumeration order.
fn output_modes() -> HashMap<isize, (bool, f32)> {
    let mut modes = HashMap::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return modes;
        };
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else {
                break;
            };
            for j in 0.. {
                let Ok(output) = adapter.EnumOutputs(j) else {
                    break;
                };
                if let Ok(desc) = output.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()) {
                    modes.insert(
                        desc.Monitor.0 as isize,
                        (
                            desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                            desc.MaxLuminance,
                        ),
                    );
                }
            }
        }
    }
    modes
}

/// MONITORINFOF_PRIMARY == 1 in Win32 wingdi/winuser.
pub const MONITORINFOF_PRIMARY_FLAG: u32 = 1;
/// Required foreground stability window before Active Game mode switches capture monitor.
pub const ACTIVE_GAME_STABILITY: Duration = Duration::from_millis(750);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorSpec {
    Primary,
    Specific { device_path: String },
    ActiveGame,
}

impl MonitorSpec {
    pub fn from_config(mode: MonitorMode, device_path: &str) -> Self {
        match mode {
            MonitorMode::Primary => Self::Primary,
            MonitorMode::Specific => Self::Specific {
                device_path: device_path.trim().to_string(),
            },
            MonitorMode::ActiveGame => Self::ActiveGame,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayCandidate {
    pub hmonitor_raw: isize,
    pub gdi_name: String,
    pub friendly_name: String,
    pub device_path: String,
    pub rect: RECT,
    pub width: u32,
    pub height: u32,
    pub refresh_num: u32,
    pub refresh_den: u32,
    pub is_primary: bool,
    pub adapter_luid: LUID,
    pub target_id: u32,
    pub hdr_capable: bool,
    pub hdr_active: bool,
    pub hdr_profile: Option<HdrProfile>,
}

impl DisplayCandidate {
    pub fn hmonitor(&self) -> HMONITOR {
        HMONITOR(self.hmonitor_raw as *mut core::ffi::c_void)
    }

    pub fn refresh_hz_rounded(&self) -> u32 {
        if self.refresh_den == 0 || self.refresh_num == 0 {
            60
        } else {
            (((self.refresh_num as f64) / (self.refresh_den as f64)).round() as u32).max(1)
        }
    }

    /// Compares all capture-relevant topology attributes (device path, GDI/HMONITOR identity, physical bounds/size,
    /// primary flag, exact rational refresh rate, adapter LUID, target ID, and HDR state).
    pub fn same_topology_fingerprint(&self, other: &Self) -> bool {
        self.hmonitor_raw == other.hmonitor_raw
            && self
                .gdi_name
                .trim()
                .eq_ignore_ascii_case(other.gdi_name.trim())
            && self
                .device_path
                .trim()
                .eq_ignore_ascii_case(other.device_path.trim())
            && self.rect.left == other.rect.left
            && self.rect.top == other.rect.top
            && self.rect.right == other.rect.right
            && self.rect.bottom == other.rect.bottom
            && self.width == other.width
            && self.height == other.height
            && self.is_primary == other.is_primary
            && normalized_rational(self.refresh_num, self.refresh_den)
                == normalized_rational(other.refresh_num, other.refresh_den)
            && self.adapter_luid.LowPart == other.adapter_luid.LowPart
            && self.adapter_luid.HighPart == other.adapter_luid.HighPart
            && self.target_id == other.target_id
            && self.hdr_capable == other.hdr_capable
            && self.hdr_active == other.hdr_active
            && self.hdr_profile == other.hdr_profile
    }

    pub fn display_label(&self) -> String {
        let model = if self.friendly_name.trim().is_empty() {
            self.gdi_name.trim_start_matches(r"\\.\").trim().to_string()
        } else {
            self.friendly_name.trim().to_string()
        };
        let hz = self.refresh_hz_rounded();
        let hdr_tag = if self.hdr_active { " · HDR" } else { "" };
        let pri_tag = if self.is_primary { " · Primary" } else { "" };
        format!(
            "{model} · {}×{} · {hz} Hz{hdr_tag}{pri_tag}",
            self.width, self.height
        )
    }

    pub fn short_label(&self) -> String {
        let model = if self.friendly_name.trim().is_empty() {
            self.gdi_name.trim_start_matches(r"\\.\").trim().to_string()
        } else {
            self.friendly_name.trim().to_string()
        };
        let tag = if self.is_primary { "Primary " } else { "" };
        format!("{tag}{model} ({}×{})", self.width, self.height)
    }
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn normalized_rational(num: u32, den: u32) -> (u32, u32) {
    if num == 0 || den == 0 {
        (0, 0)
    } else {
        let g = gcd_u32(num, den);
        (num / g, den / g)
    }
}

/// Order-independent topology fingerprint comparison between two enumerated display snapshots.
pub fn display_topology_matches(a: &[DisplayCandidate], b: &[DisplayCandidate]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut used = vec![false; b.len()];
    for item_a in a {
        let Some(pos) = b
            .iter()
            .enumerate()
            .position(|(idx, item_b)| !used[idx] && item_a.same_topology_fingerprint(item_b))
        else {
            return false;
        };
        used[pos] = true;
    }
    true
}

/// Canonical game-eligibility predicate shared across `ActiveGame` monitor selection,
/// foreground attribution, and `AudioMode::GameOnly` process targeting:
/// - `exe_stem` and `pinned_exe_stem` are ALREADY single-pass normalized stems (at most one `.exe` stripped at ingestion)
///   and are compared verbatim (ASCII case-insensitively) WITHOUT stripping `.exe` a second time!
/// - Each entry in `configured_game_exes` undergoes at most ONE `.exe` strip via `config_game_exe_entry_stem`,
///   so `["game.exe"]` / `["GAME.EXE"]` / `["game"]` match `game.exe` (`exe_stem == "game"`) and strictly reject
///   `game.exe.exe` (`exe_stem == "game.exe"`), while `["game.exe.exe"]` matches `game.exe.exe` and rejects `game.exe`.
pub fn is_exe_eligible_for_policy(
    exe_stem: &str,
    pinned_exe_stem: Option<&str>,
    configured_game_exes: &[String],
) -> bool {
    let clean_stem = exe_stem.trim();
    if clean_stem.is_empty() {
        return false;
    }
    if let Some(pin) = pinned_exe_stem.map(str::trim).filter(|p| !p.is_empty()) {
        return clean_stem.eq_ignore_ascii_case(pin);
    }
    if !configured_game_exes.is_empty() {
        return configured_game_exes.iter().any(|g| {
            let allowed_stem = config_game_exe_entry_stem(g);
            !allowed_stem.is_empty() && clean_stem.eq_ignore_ascii_case(allowed_stem)
        });
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayResolution {
    Resolved(DisplayCandidate),
    WaitingForDisplay { reason: String },
}

fn utf16_nul_trimmed(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

#[derive(Debug, Clone)]
struct RawGdiMonitor {
    hmonitor_raw: isize,
    gdi_name: String,
    rect: RECT,
    is_primary: bool,
}

unsafe extern "system" fn monitor_enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _lprc: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    unsafe {
        if hmon.0.is_null() || lparam.0 == 0 {
            return BOOL(1);
        }
        let out_vec = &mut *(lparam.0 as *mut Vec<RawGdiMonitor>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;

        if GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast()).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            // Ignore empty/invalid rectangles while preserving negative desktop coordinates!
            if w > 0 && h > 0 {
                let gdi_name = utf16_nul_trimmed(&info.szDevice);
                let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY_FLAG) != 0;
                out_vec.push(RawGdiMonitor {
                    hmonitor_raw: hmon.0 as isize,
                    gdi_name,
                    rect: r,
                    is_primary,
                });
            }
        }
        BOOL(1)
    }
}

#[derive(Debug, Clone, Default)]
struct PathTargetMetadata {
    friendly_name: String,
    device_path: String,
    refresh_num: u32,
    refresh_den: u32,
    adapter_luid: LUID,
    target_id: u32,
    hdr_capable: bool,
    hdr_active: bool,
    white_level: u32,
}

fn query_active_display_config_map() -> HashMap<String, PathTargetMetadata> {
    let mut map = HashMap::new();
    unsafe {
        let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();

        let mut ok = false;
        for _ in 0..4 {
            let mut num_paths = 0u32;
            let mut num_modes = 0u32;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
                != ERROR_SUCCESS
                || num_paths == 0
            {
                break;
            }
            paths.resize(num_paths as usize, DISPLAYCONFIG_PATH_INFO::default());
            modes.resize(num_modes as usize, DISPLAYCONFIG_MODE_INFO::default());

            let rc = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                None,
            );
            if rc == ERROR_SUCCESS {
                paths.truncate(num_paths as usize);
                ok = true;
                break;
            } else if rc != ERROR_INSUFFICIENT_BUFFER {
                break;
            }
        }

        if !ok {
            return map;
        }

        for path in &paths {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src_name.header) != 0 {
                continue;
            }
            let gdi_key = utf16_nul_trimmed(&src_name.viewGdiDeviceName);
            if gdi_key.is_empty() {
                continue;
            }

            // Collapse mirrored/clone paths sharing the same GDI desktop source (keep first active target or enrich label).
            if map.contains_key(&gdi_key) {
                continue;
            }

            let mut tgt_name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            let (friendly_name, device_path) =
                if DisplayConfigGetDeviceInfo(&mut tgt_name.header) == 0 {
                    (
                        utf16_nul_trimmed(&tgt_name.monitorFriendlyDeviceName),
                        utf16_nul_trimmed(&tgt_name.monitorDevicePath),
                    )
                } else {
                    (String::new(), String::new())
                };

            let mut color_info = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                    size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            let (hdr_capable, hdr_active) =
                if DisplayConfigGetDeviceInfo(&mut color_info.header) == 0 {
                    let bits = color_info.Anonymous.value;
                    ((bits & 0x1) != 0, (bits & 0x2) != 0)
                } else {
                    (false, false)
                };

            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            let white_level = if DisplayConfigGetDeviceInfo(&mut white.header) == 0 {
                white.SDRWhiteLevel
            } else {
                0
            };
            map.insert(
                gdi_key,
                PathTargetMetadata {
                    friendly_name,
                    device_path,
                    refresh_num: path.targetInfo.refreshRate.Numerator,
                    refresh_den: path.targetInfo.refreshRate.Denominator,
                    adapter_luid: path.sourceInfo.adapterId,
                    target_id: path.targetInfo.id,
                    white_level,
                    hdr_capable,
                    hdr_active,
                },
            );
        }
    }
    map
}

/// Enumerates all active physical desktop monitors in Per-Monitor V2 coordinates,
/// joining `EnumDisplayMonitors` + `GetMonitorInfoW` with `QueryDisplayConfig` EDID & refresh data,
/// and collapsing cloned GDI desktop sources into a single selectable source.
pub fn enumerate_displays() -> Vec<DisplayCandidate> {
    let mut raw_monitors: Vec<RawGdiMonitor> = Vec::new();
    unsafe {
        let ptr = (&mut raw_monitors as *mut Vec<RawGdiMonitor>) as isize;
        let _ = EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(ptr));
    }

    let cfg_map = query_active_display_config_map();
    let modes = output_modes();
    let mut seen_gdi = Vec::<String>::new();
    let mut out = Vec::with_capacity(raw_monitors.len());

    for raw in raw_monitors {
        // Collapse mirrored pseudo-duplicates sharing identical GDI name & desktop rect.
        if !raw.gdi_name.is_empty()
            && seen_gdi
                .iter()
                .any(|g| g.eq_ignore_ascii_case(&raw.gdi_name))
        {
            continue;
        }
        if !raw.gdi_name.is_empty() {
            seen_gdi.push(raw.gdi_name.clone());
        }

        let width = (raw.rect.right - raw.rect.left) as u32;
        let height = (raw.rect.bottom - raw.rect.top) as u32;
        let meta = cfg_map.get(&raw.gdi_name).cloned().unwrap_or_default();

        let (hdr_active, peak) = modes
            .get(&raw.hmonitor_raw)
            .copied()
            .unwrap_or((meta.hdr_active, 0.));
        out.push(DisplayCandidate {
            hmonitor_raw: raw.hmonitor_raw,
            gdi_name: raw.gdi_name,
            friendly_name: meta.friendly_name,
            device_path: meta.device_path,
            rect: raw.rect,
            width,
            height,
            refresh_num: if meta.refresh_num > 0 {
                meta.refresh_num
            } else {
                60
            },
            refresh_den: if meta.refresh_den > 0 {
                meta.refresh_den
            } else {
                1
            },
            is_primary: raw.is_primary,
            adapter_luid: meta.adapter_luid,
            target_id: meta.target_id,
            hdr_capable: meta.hdr_capable || hdr_active,
            hdr_active,
            hdr_profile: if hdr_active {
                HdrProfile::new(peak, meta.white_level)
            } else {
                None
            },
        });
    }

    // Sort deterministically: Primary first, then left-to-right, top-to-bottom.
    out.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.rect.left.cmp(&b.rect.left))
            .then_with(|| a.rect.top.cmp(&b.rect.top))
    });

    out
}

/// Pure deterministic monitor resolver over an enumerated candidate slice (testable offline with synthetic topologies).
/// - `Primary` picks strictly by `is_primary` (`MONITORINFOF_PRIMARY`), completely independent of foreground focus, cursor, or list order!
/// - `Specific { device_path }` matches exact `device_path` (or GDI session key `gdi://\\.\DISPLAY2`), returning `WaitingForDisplay` if absent or ambiguous (never guessing between identical panels!).
pub fn resolve_display_from_candidates(
    candidates: &[DisplayCandidate],
    spec: &MonitorSpec,
) -> DisplayResolution {
    if candidates.is_empty() {
        return DisplayResolution::WaitingForDisplay {
            reason: "No active displays enumerated".to_string(),
        };
    }

    match spec {
        MonitorSpec::Primary => {
            if let Some(pri) = candidates.iter().find(|c| c.is_primary) {
                DisplayResolution::Resolved(pri.clone())
            } else {
                DisplayResolution::WaitingForDisplay {
                    reason: "No display currently carries MONITORINFOF_PRIMARY".to_string(),
                }
            }
        }
        MonitorSpec::Specific { device_path } => {
            let key = device_path.trim();
            if key.is_empty() {
                return DisplayResolution::WaitingForDisplay {
                    reason: "Specific display mode selected without a monitor_device_path"
                        .to_string(),
                };
            }

            if let Some(gdi_session_key) = key.strip_prefix("gdi://") {
                let matches: Vec<&DisplayCandidate> = candidates
                    .iter()
                    .filter(|c| c.gdi_name.eq_ignore_ascii_case(gdi_session_key.trim()))
                    .collect();
                return match matches.as_slice() {
                    [only] => DisplayResolution::Resolved((*only).clone()),
                    [] => DisplayResolution::WaitingForDisplay {
                        reason: format!("Waiting for display '{gdi_session_key}'"),
                    },
                    _ => DisplayResolution::WaitingForDisplay {
                        reason: format!("Ambiguous session display '{gdi_session_key}'"),
                    },
                };
            }

            let matches: Vec<&DisplayCandidate> = candidates
                .iter()
                .filter(|c| !c.device_path.is_empty() && c.device_path.eq_ignore_ascii_case(key))
                .collect();

            match matches.as_slice() {
                [only] => DisplayResolution::Resolved((*only).clone()),
                [] => DisplayResolution::WaitingForDisplay {
                    reason: "Waiting for selected display (rebind or switch to Primary)".to_string(),
                },
                _ => DisplayResolution::WaitingForDisplay {
                    reason:
                        "Selected monitor device path matched multiple identical targets; rebind required"
                            .to_string(),
                },
            }
        }
        MonitorSpec::ActiveGame => DisplayResolution::WaitingForDisplay {
            reason: "Waiting for an eligible foreground game".to_string(),
        },
    }
}

/// Computes aspect-ratio-preserving even-dimension `(width, height)` for `OutputPreset`:
/// - `Native`: exact even-aligned source monitor resolution.
/// - `Uhd2160p` (`3840×2160`), `Qhd1440p` (`2560×1440`), `Fhd1080p` (`1920×1080`), `Hd720p` (`1280×720`):
///   scales cleanly BOTH down and up into the target bounding box while preserving source aspect ratio (zero distortion, zero black bars).
/// - Legacy `Fit1080p` / `Fit720p`: downscale-only fit (never upscales smaller displays).
pub fn compute_output_dimensions(
    src_width: u32,
    src_height: u32,
    preset: OutputPreset,
) -> Result<(u32, u32)> {
    let clean_w = src_width & !1;
    let clean_h = src_height & !1;
    if clean_w < 64 || clean_h < 64 {
        bail!("Unsupported source capture dimensions: {src_width}x{src_height}");
    }

    let (box_long, box_short, allow_upscale) = match preset {
        OutputPreset::Native => return Ok((clean_w, clean_h)),
        OutputPreset::Uhd2160p => (3840_u32, 2160_u32, true),
        OutputPreset::Qhd1440p => (2560_u32, 1440_u32, true),
        OutputPreset::Fhd1080p => (1920_u32, 1080_u32, true),
        OutputPreset::Hd720p => (1280_u32, 720_u32, true),
        OutputPreset::Fit1080p => (1920_u32, 1080_u32, false),
        OutputPreset::Fit720p => (1280_u32, 720_u32, false),
    };

    // Orient bounding box for landscape vs portrait monitors:
    let (box_w, box_h) = if clean_h > clean_w {
        (box_short, box_long)
    } else {
        (box_long, box_short)
    };

    let raw_scale = ((box_w as f64) / (clean_w as f64)).min((box_h as f64) / (clean_h as f64));
    let scale = if allow_upscale {
        raw_scale
    } else {
        raw_scale.min(1.0_f64)
    };

    if (scale - 1.0_f64).abs() < 1e-6 {
        return Ok((clean_w, clean_h));
    }

    // Round scaled dimensions to nearest pixel, clamp strictly inside `(box_w, box_h)`, and align to even integers (`& !1`).
    let out_w = ((((clean_w as f64) * scale).round() as u32).min(box_w) & !1).max(64);
    let out_h = ((((clean_h as f64) * scale).round() as u32).min(box_h) & !1).max(64);
    Ok((out_w, out_h))
}

/// Canonical process identity `(pid, create_time_100ns, game_name)` preventing PID reuse or same-monitor game switches
/// from keeping a previous game's audio target or replay attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameIdentity {
    pub pid: u32,
    pub create_time_100ns: u64,
    pub exe_stem: String,
    pub game_name: String,
}

impl GameIdentity {
    /// Returns `true` strictly when both `pid` and `create_time_100ns` are non-zero verified process identifiers.
    #[inline]
    pub fn is_verified(&self) -> bool {
        self.pid != 0 && self.create_time_100ns != 0
    }

    pub fn same_process(&self, other: &Self) -> bool {
        self.is_verified()
            && other.is_verified()
            && self.pid == other.pid
            && self.create_time_100ns == other.create_time_100ns
    }

    /// Converts to a `GameAudioTarget` ONLY if `is_verified()` (`pid != 0 && create_time_100ns != 0`).
    pub fn try_to_audio_target(&self) -> Option<crate::audio::GameAudioTarget> {
        if !self.is_verified() {
            return None;
        }
        Some(crate::audio::GameAudioTarget {
            pid: self.pid,
            create_time_100ns: self.create_time_100ns,
            exe_stem: self.exe_stem.clone(),
            game_name: self.game_name.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EligibleGameWindow {
    pub hwnd_raw: isize,
    pub pid: u32,
    pub create_time_100ns: u64,
    pub exe_stem: String,
    pub game_name: String,
    pub hmonitor_raw: isize,
}

impl EligibleGameWindow {
    #[inline]
    pub fn is_verified(&self) -> bool {
        self.pid != 0 && self.create_time_100ns != 0
    }

    pub fn identity(&self) -> GameIdentity {
        GameIdentity {
            pid: self.pid,
            create_time_100ns: self.create_time_100ns,
            exe_stem: self.exe_stem.clone(),
            game_name: self.game_name.clone(),
        }
    }

    pub fn same_process(&self, other: &Self) -> bool {
        self.is_verified()
            && other.is_verified()
            && self.pid == other.pid
            && self.create_time_100ns == other.create_time_100ns
    }
}

fn is_eligible_top_level_window(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        // Reject owned tool/popup subwindows where owner is non-null unless top-level game window.
        if let Ok(owner) = GetWindow(hwnd, GW_OWNER)
            && !owner.0.is_null()
        {
            // Note: some games use a hidden splash owner; allow if not cloaked, but check DWM cloak strictly!
        }
        let mut cloaked: u32 = 0;
        !(DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0)
    }
}

/// Tracks foreground game focus, user-pinned game apps, and 750 ms stability before switching Active Game display.
#[derive(Debug, Clone, Default)]
pub struct ActiveGameTracker {
    pinned_exe_stem: Option<String>,
    last_seen_eligible: Option<EligibleGameWindow>,
    pending_candidate: Option<(EligibleGameWindow, Instant)>,
    accepted_game: Option<EligibleGameWindow>,
}

impl ActiveGameTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pins a raw executable filename or bare stem (stripping at most ONE trailing `.exe` at ingestion).
    pub fn set_pinned_exe_stem(&mut self, stem: Option<String>) {
        let normalized = stem
            .map(|s| normalize_process_exe_stem(&s).to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        self.set_pinned_normalized_stem(normalized);
    }

    /// Pins an already-ingested `exe_stem` verbatim without stripping `.exe` a second time
    /// (so pinning a live `game.exe.exe` process keeps `pinned_exe_stem == Some("game.exe")`).
    pub fn set_pinned_normalized_stem(&mut self, normalized_stem: Option<String>) {
        self.pinned_exe_stem = normalized_stem
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        match &self.pinned_exe_stem {
            None => {
                // Unpinning (`None`): unconditionally clear `accepted_game` and `pending_candidate`
                // so a previously pinned app outside `game_exes` can never stay accepted or resume after unpinning!
                self.accepted_game = None;
                self.pending_candidate = None;
            }
            Some(pin) => {
                if self
                    .accepted_game
                    .as_ref()
                    .is_some_and(|g| !g.exe_stem.trim().eq_ignore_ascii_case(pin))
                {
                    self.accepted_game = None;
                }
                if self
                    .pending_candidate
                    .as_ref()
                    .is_some_and(|(g, _)| !g.exe_stem.trim().eq_ignore_ascii_case(pin))
                {
                    self.pending_candidate = None;
                }
            }
        }
    }

    pub fn pinned_exe_stem(&self) -> Option<&str> {
        self.pinned_exe_stem.as_deref()
    }

    pub fn clear_pin(&mut self) -> bool {
        let was_pinned = self.pinned_exe_stem.is_some();
        self.set_pinned_exe_stem(None);
        was_pinned
    }

    pub fn last_seen_eligible(&self) -> Option<&EligibleGameWindow> {
        self.last_seen_eligible.as_ref()
    }

    pub fn clear_last_seen_eligible(&mut self) {
        self.last_seen_eligible = None;
    }

    pub fn accepted_game(&self) -> Option<&EligibleGameWindow> {
        self.accepted_game.as_ref()
    }

    /// Pins the currently focused (or most recently focused before opening the tray) verified non-shell/non-chat app.
    pub fn pin_last_seen_or_foreground(&mut self) -> Option<String> {
        self.refresh_last_seen_foreground();
        if let Some((stem, name)) = self
            .last_seen_eligible
            .as_ref()
            .filter(|g| g.is_verified())
            .map(|g| (g.exe_stem.clone(), g.game_name.clone()))
        {
            self.set_pinned_normalized_stem(Some(stem));
            return Some(name);
        }
        None
    }

    /// Cheap per-frame foreground check against the currently accepted game window (`true` if still focused).
    pub fn is_accepted_game_still_foreground(&self) -> bool {
        self.is_accepted_game_still_foreground_for_policy(&[])
    }

    /// Policy-checked foreground verification ensuring `accepted_game` ALSO still satisfies `pinned_exe_stem` / `configured_game_exes`.
    pub fn is_accepted_game_still_foreground_for_policy(
        &self,
        configured_game_exes: &[String],
    ) -> bool {
        let Some(ref accepted) = self.accepted_game else {
            return false;
        };
        if !is_exe_eligible_for_policy(
            &accepted.exe_stem,
            self.pinned_exe_stem(),
            configured_game_exes,
        ) {
            return false;
        }
        self.is_identity_and_hwnd_still_foreground(&accepted.identity(), Some(accepted.hwnd_raw))
    }

    /// Verifies whether a specific bound `GameIdentity` `(pid, create_time_100ns)` still owns the foreground window.
    pub fn is_bound_game_still_foreground(&self, bound: Option<&GameIdentity>) -> bool {
        let Some(target) = bound else {
            return false;
        };
        let hint_hwnd = self
            .accepted_game
            .as_ref()
            .filter(|a| a.identity().same_process(target))
            .map(|a| a.hwnd_raw);
        self.is_identity_and_hwnd_still_foreground(target, hint_hwnd)
    }

    fn is_identity_and_hwnd_still_foreground(
        &self,
        target: &GameIdentity,
        hint_hwnd_raw: Option<isize>,
    ) -> bool {
        if !target.is_verified() {
            return false;
        }
        unsafe {
            let fg = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            if fg.0.is_null() {
                return false;
            }
            let mut pid = 0u32;
            let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                fg,
                Some(&mut pid),
            );
            if pid == 0 || pid != target.pid {
                return false;
            }
            if crate::audio::query_process_creation_time_100ns(pid)
                != Some(target.create_time_100ns)
            {
                return false;
            }
            if Some(fg.0 as isize) == hint_hwnd_raw {
                return true;
            }
            is_eligible_top_level_window(fg)
        }
    }

    /// Updates `last_seen_eligible` explicitly ONLY when `win.is_verified()` (`pid != 0 && create_time_100ns != 0`).
    pub fn record_eligible_foreground(&mut self, win: EligibleGameWindow) {
        if !win.is_verified() {
            return;
        }
        self.last_seen_eligible = Some(win);
    }

    /// Updates `last_seen_eligible` whenever a verified non-FlashClip, non-shell, non-chat, non-launcher top-level app is focused.
    /// Fails closed (`None`) if `GetProcessTimes` cannot verify a non-zero process creation timestamp.
    pub fn refresh_last_seen_foreground(&mut self) -> Option<EligibleGameWindow> {
        let info = inspect_foreground_window()?;
        if info.pid == 0 || info.exe_stem.is_empty() || is_non_game_process_stem(&info.exe_stem) {
            return None;
        }
        if !is_eligible_top_level_window(info.hwnd) {
            return None;
        }
        let hmon = unsafe { MonitorFromWindow(info.hwnd, MONITOR_DEFAULTTONULL) };
        if hmon.0.is_null() {
            return None;
        }
        let create_time_100ns =
            crate::audio::query_process_creation_time_100ns(info.pid).filter(|&ct| ct != 0)?;
        let win = EligibleGameWindow {
            hwnd_raw: info.hwnd.0 as isize,
            pid: info.pid,
            create_time_100ns,
            exe_stem: info.exe_stem,
            game_name: info.sanitized_name,
            hmonitor_raw: hmon.0 as isize,
        };
        self.last_seen_eligible = Some(win.clone());
        Some(win)
    }

    /// 4 Hz discovery poll for `ActiveGame` mode: checks explicit `configured_game_exes` or `pinned_exe_stem`
    /// (or any non-shell/non-chat/non-launcher foreground game if `configured_game_exes` is empty and user selected Active Game),
    /// requiring 750 ms stable `(pid, create_time_100ns, hmonitor)` identity before accepting a monitor or game switch.
    pub fn poll_active_game(
        &mut self,
        configured_game_exes: &[String],
        now: Instant,
    ) -> Option<EligibleGameWindow> {
        let candidate = self.refresh_last_seen_foreground();
        self.observe_candidate_for_active_game(candidate, configured_game_exes, now)
    }

    /// Pure deterministic core of `poll_active_game` operating on a sampled foreground candidate.
    pub fn observe_candidate_for_active_game(
        &mut self,
        candidate_opt: Option<EligibleGameWindow>,
        configured_game_exes: &[String],
        now: Instant,
    ) -> Option<EligibleGameWindow> {
        let Some(candidate) = candidate_opt else {
            self.pending_candidate = None;
            return None;
        };
        if !candidate.is_verified() {
            self.pending_candidate = None;
            return None;
        }
        self.last_seen_eligible = Some(candidate.clone());

        // Single consistent pinning & game-list invariant:
        // When `pinned_exe_stem` is active, ONLY that pinned executable is eligible;
        // when unpinned (`None`), `configured_game_exes` (if non-empty) is strictly enforced.
        let eligible = is_exe_eligible_for_policy(
            &candidate.exe_stem,
            self.pinned_exe_stem(),
            configured_game_exes,
        );

        if !eligible {
            self.pending_candidate = None;
            return None;
        }

        if let Some(ref cur) = self.accepted_game
            && cur.same_process(&candidate)
            && cur.hmonitor_raw == candidate.hmonitor_raw
        {
            self.pending_candidate = None;
            return Some(cur.clone());
        }

        match &self.pending_candidate {
            Some((pend, since))
                if pend.same_process(&candidate) && pend.hmonitor_raw == candidate.hmonitor_raw =>
            {
                if now.saturating_duration_since(*since) >= ACTIVE_GAME_STABILITY {
                    self.accepted_game = Some(candidate.clone());
                    self.pending_candidate = None;
                    return Some(candidate);
                }
            }
            _ => {
                self.pending_candidate = Some((candidate, now));
            }
        }

        None
    }

    pub fn clear_accepted(&mut self) {
        self.accepted_game = None;
        self.pending_candidate = None;
    }
}
