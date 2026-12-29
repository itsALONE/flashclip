use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, HWND, MAX_PATH};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};
use windows_core::{HSTRING, PWSTR};

pub const CONFIG_SCHEMA_VERSION: u32 = 2;
pub const MAX_VIDEO_BITRATE_BPS: u32 = 100_000_000;

/// Valid Win32 application-defined RegisterHotKey IDs (must lie inside 0x0000..=0xBFFF).
pub const HOTKEY_ID_QUICK: i32 = 0x1001;
pub const HOTKEY_ID_FULL: i32 = 0x1002;
pub const HOTKEY_ID_FULL_ALIAS: i32 = 0x1003;
pub const HOTKEY_ID_MIC_MUTE: i32 = 0x1004;
pub const HOTKEY_ID_RECORD: i32 = 0x1005;

fn default_record_hotkey() -> String {
    "Alt+F9".to_string()
}

static TEMP_CONFIG_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMode {
    #[default]
    Primary,
    Specific,
    ActiveGame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OutputPreset {
    #[default]
    Native,
    #[serde(rename = "uhd_2160p", alias = "4k", alias = "2160p", alias = "uhd_4k")]
    Uhd2160p,
    #[serde(rename = "qhd_1440p", alias = "2k", alias = "1440p", alias = "qhd_2k")]
    Qhd1440p,
    #[serde(rename = "fhd_1080p", alias = "1080p")]
    Fhd1080p,
    #[serde(rename = "hd_720p", alias = "720p")]
    Hd720p,
    #[serde(rename = "fit_1080p")]
    Fit1080p,
    #[serde(rename = "fit_720p")]
    Fit720p,
}

impl OutputPreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Uhd2160p => "4K (2160p)",
            Self::Qhd1440p => "2K (1440p)",
            Self::Fhd1080p => "1080p",
            Self::Hd720p => "720p",
            Self::Fit1080p => "Fit 1080p",
            Self::Fit720p => "Fit 720p",
        }
    }

    pub fn dropdown_label(self) -> &'static str {
        match self {
            Self::Native => "Native Display Resolution",
            Self::Uhd2160p => "4K (2160p — 3840×2160)",
            Self::Qhd1440p => "2K (1440p — 2560×1440)",
            Self::Fhd1080p | Self::Fit1080p => "1080p (1920×1080)",
            Self::Hd720p | Self::Fit720p => "720p (1280×720)",
        }
    }
}

/// Smart H.264 gameplay quality tier for interactive bitrate guidance in `FlashClip Settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreset {
    Compact,
    #[default]
    Balanced,
    High,
    Ultra,
    Custom,
}

impl QualityPreset {
    pub const ALL_DROPDOWN: [Self; 5] = [
        Self::Compact,
        Self::Balanced,
        Self::High,
        Self::Ultra,
        Self::Custom,
    ];

    pub const AUTO_TIERS: [Self; 4] = [Self::Compact, Self::Balanced, Self::High, Self::Ultra];

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Balanced => "Balanced",
            Self::High => "High",
            Self::Ultra => "Ultra",
            Self::Custom => "Custom",
        }
    }

    pub fn dropdown_label(self) -> &'static str {
        match self {
            Self::Compact => "Compact",
            Self::Balanced => "Balanced (Recommended)",
            Self::High => "High",
            Self::Ultra => "Ultra",
            Self::Custom => "Custom",
        }
    }

    pub fn short_hint(self) -> &'static str {
        match self {
            Self::Compact => "Space-saving for long sessions",
            Self::Balanced => "Balanced clarity & size",
            Self::High => "Great for fast gameplay",
            Self::Ultra => "Maximum showcase detail",
            Self::Custom => "Custom manual bitrate",
        }
    }

    pub fn dropdown_index(self) -> usize {
        match self {
            Self::Compact => 0,
            Self::Balanced => 1,
            Self::High => 2,
            Self::Ultra => 3,
            Self::Custom => 4,
        }
    }

    pub fn from_dropdown_index(idx: usize) -> Self {
        match idx {
            0 => Self::Compact,
            1 => Self::Balanced,
            2 => Self::High,
            3 => Self::Ultra,
            _ => Self::Custom,
        }
    }
}

fn interpolate_fps_anchors(anchors_30_60_120: [f64; 3], fps: u32) -> f64 {
    let f = fps.max(1) as f64;
    let [b30, b60, b120] = anchors_30_60_120;
    if fps == 30 {
        b30
    } else if fps == 60 {
        b60
    } else if fps == 120 {
        b120
    } else if f < 30.0 {
        b30 * (f / 30.0).powf(0.75)
    } else if f < 60.0 {
        let t = (f - 30.0) / 30.0;
        b30 + t * (b60 - b30)
    } else if f < 120.0 {
        let t = (f - 60.0) / 60.0;
        b60 + t * (b120 - b60)
    } else {
        b120 * (f / 120.0).powf(0.75)
    }
}

/// Deterministic H.264 gameplay bitrate recommendation (`4..=100` Mbps) for `(width, height, fps, preset)`:
/// - `1080p`: `30fps` (`6 / 10 / 16 / 24`), `60fps` (`10 / 16 / 24 / 35`), `120fps` (`16 / 24 / 38 / 55`)
/// - `2K (1440p)`: `30fps` (`10 / 16 / 24 / 36`), `60fps` (`16 / 28 / 42 / 60`), `120fps` (`26 / 44 / 65 / 90`)
/// - `4K (2160p)`: `30fps` (`20 / 32 / 48 / 70`), `60fps` (`35 / 55 / 75 / 100`), `120fps` (`50 / 75 / 95 / 100`)
/// - Smoothly interpolates / scales by pixel count & frame rate for non-standard native resolutions (e.g. `3440×1440`, `1280×720`).
pub fn recommended_video_mbps(width: u32, height: u32, fps: u32, preset: QualityPreset) -> u32 {
    let tier_idx = match preset {
        QualityPreset::Compact => 0,
        QualityPreset::Balanced | QualityPreset::Custom => 1,
        QualityPreset::High => 2,
        QualityPreset::Ultra => 3,
    };

    // Per-resolution `[30fps, 60fps, 120fps]` anchors for `[Compact, Balanced, High, Ultra]`:
    const TABLE_1080P: [[f64; 3]; 4] = [
        [6.0, 10.0, 16.0],
        [10.0, 16.0, 24.0],
        [16.0, 24.0, 38.0],
        [24.0, 35.0, 55.0],
    ];
    const TABLE_1440P: [[f64; 3]; 4] = [
        [10.0, 16.0, 26.0],
        [16.0, 28.0, 44.0],
        [24.0, 42.0, 65.0],
        [36.0, 60.0, 90.0],
    ];
    const TABLE_2160P: [[f64; 3]; 4] = [
        [20.0, 35.0, 50.0],
        [32.0, 55.0, 75.0],
        [48.0, 75.0, 95.0],
        [70.0, 100.0, 100.0],
    ];

    const PIX_1080: u64 = 1920 * 1080; // 2,073,600
    const PIX_1440: u64 = 2560 * 1440; // 3,686,400
    const PIX_2160: u64 = 3840 * 2160; // 8,294,400

    let pixels = (width.max(1) as u64).saturating_mul(height.max(1) as u64);
    let m1080 = interpolate_fps_anchors(TABLE_1080P[tier_idx], fps);
    let m1440 = interpolate_fps_anchors(TABLE_1440P[tier_idx], fps);
    let m2160 = interpolate_fps_anchors(TABLE_2160P[tier_idx], fps);

    let raw_mbps = if pixels == PIX_1080 {
        m1080
    } else if pixels == PIX_1440 {
        m1440
    } else if pixels == PIX_2160 {
        m2160
    } else if pixels < PIX_1080 {
        m1080 * ((pixels as f64) / (PIX_1080 as f64)).powf(0.80)
    } else if pixels < PIX_1440 {
        let t = ((pixels - PIX_1080) as f64) / ((PIX_1440 - PIX_1080) as f64);
        m1080 + t * (m1440 - m1080)
    } else if pixels < PIX_2160 {
        let t = ((pixels - PIX_1440) as f64) / ((PIX_2160 - PIX_1440) as f64);
        m1440 + t * (m2160 - m1440)
    } else {
        m2160 * ((pixels as f64) / (PIX_2160 as f64)).powf(0.80)
    };

    (raw_mbps.round() as i64).clamp(4, 100) as u32
}

/// Infers the matching `QualityPreset` for an existing `video_bitrate_bps` at `(width, height, fps)`,
/// returning `QualityPreset::Custom` whenever `video_bitrate_bps` is not an exact preset match.
pub fn infer_quality_preset(
    width: u32,
    height: u32,
    fps: u32,
    video_bitrate_bps: u32,
) -> QualityPreset {
    for preset in QualityPreset::AUTO_TIERS {
        let rec_bps = recommended_video_mbps(width, height, fps, preset) * 1_000_000;
        if video_bitrate_bps == rec_bps {
            return preset;
        }
    }
    QualityPreset::Custom
}

/// Formats the live muted `Capture` card quality & disk-rate guidance line, e.g.:
/// `2560×1440 @ 60 FPS · High (42 Mbps · ~315 MB/min · Great for fast gameplay)`
pub fn format_capture_quality_guidance(
    width: u32,
    height: u32,
    fps: u32,
    video_bitrate_bps: u32,
    preset: QualityPreset,
) -> String {
    let mbps = (video_bitrate_bps as f64) / 1_000_000.0;
    let mbps_txt = if (mbps - mbps.round()).abs() < 1e-3 {
        format!("{:.0}", mbps.round())
    } else {
        format!("{mbps:.1}")
    };
    let mb_per_min = ((mbps * 60.0) / 8.0).round().max(1.0) as u64;
    format!(
        "{width}×{height} @ {fps} FPS · {} ({mbps_txt} Mbps · ~{mb_per_min} MB/min · {})",
        preset.label(),
        preset.short_hint()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RamMode {
    #[default]
    Auto,
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    #[default]
    ExcludeDiscord,
    IncludeAll,
    GameOnly,
    VideoOnly,
}

impl AudioMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::ExcludeDiscord => "Exclude Discord",
            Self::IncludeAll => "Include All Audio",
            Self::GameOnly => "Game Only",
            Self::VideoOnly => "Video Only",
        }
    }

    pub fn has_audio(self) -> bool {
        !matches!(self, Self::VideoOnly)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FlashClipConfig {
    pub schema_version: u32,
    /// Display capture target (`primary`, `specific`, or `active_game`).
    pub monitor_mode: MonitorMode,
    /// Persistent Win32 monitor device path used when `monitor_mode = "specific"`.
    pub monitor_device_path: String,
    /// Explicit eligible game executable stems/names for `active_game` and `game_only` modes.
    pub game_exes: Vec<String>,
    /// Output resolution scaling (`native`, `fit_1080p`, `fit_720p`).
    pub output_preset: OutputPreset,
    /// Capture frame rate (`30`, `60`, or up to `120` FPS).
    pub fps: u32,
    /// Master hardware H.264 bitrate in bits/sec.
    pub video_bitrate_bps: u32,
    /// Master AAC audio bitrate in bits/sec (`96000`, `128000`, `160000`, `192000`).
    pub audio_bitrate_bps: u32,
    /// Replay ring buffer duration in seconds (`5..=1800`, presets `30/45/60/120/180/300`).
    pub buffer_seconds: u32,
    /// Encoded RAM budget policy (`auto` or `fixed`).
    pub ram_mode: RamMode,
    /// Explicit encoded RAM ceiling in binary MiB when `ram_mode = "fixed"`.
    #[serde(alias = "max_ram_mb")]
    pub max_ram_mib: usize,
    /// Quick Discord clip duration in seconds (`5..=60`, effective cut capped to `buffer_seconds`).
    pub quick_seconds: u32,
    /// Global shortcut for Quick Discord `<9.5 MB` clip + auto-copy (`""` = unbound).
    pub quick_hotkey: String,
    /// Global shortcut for Full Replay passthrough save (`""` = unbound).
    pub full_hotkey: String,
    /// Optional extra alias shortcut for Full Replay (`""` = unbound).
    pub full_alias_hotkey: String,
    /// Global shortcut to toggle direct-to-disk manual recording (`"Alt+F9"` default; `""` = unbound).
    #[serde(default = "default_record_hotkey")]
    pub record_hotkey: String,
    /// Explicit audio capture & privacy policy.
    pub audio_mode: AudioMode,
    /// Independent microphone opt-in (off by default; Phase 2 mixer).
    pub mic_enabled: bool,
    /// Live microphone mute state when `mic_enabled = true` (`false` by default).
    pub mic_muted: bool,
    /// Specific WASAPI `eCapture` endpoint ID (`""` = system default microphone).
    pub mic_endpoint_id: String,
    /// Optional global shortcut to toggle live microphone mute (`""` = unbound).
    pub mic_mute_hotkey: String,
    pub system_gain: f32,
    pub mic_gain: f32,
    /// Optional idle auto-pause timeout in minutes (`0` = disabled).
    pub idle_minutes: u32,
    /// Per-user Windows startup opt-in (`false` by default).
    pub start_with_windows: bool,
    /// Play subtle confirmation chime on save/copy success (suppressed when chime could re-enter unprotected loopback).
    pub play_sound: bool,
    /// Include hardware mouse cursor in WGC capture.
    pub capture_cursor: bool,
    /// Root output directory for saved clips (`%USERPROFILE%\Videos\FlashClip`).
    pub output_dir: PathBuf,
}

impl Default for FlashClipConfig {
    fn default() -> Self {
        let base_videos = dirs::video_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("FlashClip");

        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            monitor_mode: MonitorMode::Primary,
            monitor_device_path: String::new(),
            game_exes: Vec::new(),
            output_preset: OutputPreset::Native,
            fps: 60,
            video_bitrate_bps: 14_000_000,
            audio_bitrate_bps: 160_000,
            buffer_seconds: 45,
            ram_mode: RamMode::Auto,
            max_ram_mib: 256,
            quick_seconds: 20,
            quick_hotkey: "F8".to_string(),
            full_hotkey: "Alt+F10".to_string(),
            full_alias_hotkey: String::new(),
            record_hotkey: default_record_hotkey(),
            audio_mode: AudioMode::ExcludeDiscord,
            mic_enabled: false,
            mic_muted: false,
            mic_endpoint_id: String::new(),
            mic_mute_hotkey: String::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
            idle_minutes: 0,
            start_with_windows: false,
            play_sound: true,
            capture_cursor: true,
            output_dir: base_videos,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConfigLoadReport {
    pub path: PathBuf,
    pub migrated_from_v1: bool,
    pub backup_path: Option<PathBuf>,
    pub notices: Vec<String>,
}

/// Raw schema-v1 legacy structure parsed before any v1 clamping or v2 defaults are applied.
#[derive(Debug, Deserialize, Default)]
struct LegacyV1Probe {
    schema_version: Option<u32>,
    buffer_seconds: Option<u32>,
    max_ram_mb: Option<usize>,
    max_ram_mib: Option<usize>,
    fps: Option<u32>,
    video_bitrate_bps: Option<u32>,
    audio_bitrate_bps: Option<u32>,
    hotkey: Option<String>,
    secondary_hotkey: Option<String>,
    discord_auto_compress: Option<bool>,
    play_sound: Option<bool>,
    capture_cursor: Option<bool>,
    exclude_discord_audio: Option<bool>,
    output_dir: Option<PathBuf>,
}

impl FlashClipConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let portable = dir.join("config.toml");
            if portable.exists() {
                return portable;
            }
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("FlashClip")
            .join("config.toml")
    }

    pub fn load_or_create() -> Result<(Self, ConfigLoadReport)> {
        let path = Self::config_path();
        Self::load_or_create_at(&path)
    }

    pub fn load_or_create_at(path: &Path) -> Result<(Self, ConfigLoadReport)> {
        if !path.exists() {
            let mut cfg = Self::default();
            let notices = cfg.validate_and_normalize()?;
            cfg.save_to_atomic(path)?;
            return Ok((
                cfg,
                ConfigLoadReport {
                    path: path.to_path_buf(),
                    migrated_from_v1: false,
                    backup_path: None,
                    notices,
                },
            ));
        }

        let raw = fs::read_to_string(path)
            .with_context(|| format!("Failed reading config at {}", path.display()))?;
        let (cfg, mut report) = Self::parse_and_migrate_str(&raw)
            .with_context(|| format!("Invalid configuration in {}", path.display()))?;
        report.path = path.to_path_buf();

        if report.migrated_from_v1 {
            // Back up legacy v1 file once before writing migrated v2 atomically.
            let bak = path.with_extension("toml.v1.bak");
            if !bak.exists() && fs::copy(path, &bak).is_ok() {
                report.backup_path = Some(bak);
            }
            if let Err(e) = cfg.save_to_atomic(path) {
                report.notices.push(format!(
                    "Session-only migration (failed writing config): {e}"
                ));
            }
        }

        Ok((cfg, report))
    }

    /// Parses either a v2 TOML document or migrates a legacy v1 TOML document without clobbering user intent.
    pub fn parse_and_migrate_str(raw: &str) -> Result<(Self, ConfigLoadReport)> {
        let table: toml::Table = toml::from_str(raw).context("TOML syntax error")?;

        let detected_version = match table.get("schema_version") {
            Some(v) => {
                let ver_i64 = v
                    .as_integer()
                    .context("`schema_version` must be a positive integer")?;
                if ver_i64 <= 0 || ver_i64 > u32::MAX as i64 {
                    bail!("Unsupported `schema_version` value: {ver_i64}");
                }
                Some(ver_i64 as u32)
            }
            None => None,
        };

        let is_v1 = match detected_version {
            Some(2) => false,
            Some(1) => true,
            None => {
                // Treat unversioned files containing v2-only keys as v2, otherwise v1 legacy.
                let has_v2_keys = table.contains_key("monitor_mode")
                    || table.contains_key("ram_mode")
                    || table.contains_key("quick_hotkey")
                    || table.contains_key("full_hotkey")
                    || table.contains_key("audio_mode")
                    || table.contains_key("output_preset");
                !has_v2_keys
            }
            Some(other) => {
                bail!(
                    "Unsupported config schema_version = {other} (this build supports up to v{CONFIG_SCHEMA_VERSION})"
                );
            }
        };

        if is_v1 {
            let v1: LegacyV1Probe =
                toml::from_str(raw).context("Failed parsing legacy v1 config fields")?;
            let _ = v1.schema_version;
            let mut cfg = Self::default();
            let mut notices = Vec::new();

            if let Some(secs) = v1.buffer_seconds {
                cfg.buffer_seconds = secs;
            }
            if let Some(fps) = v1.fps {
                cfg.fps = fps;
            }
            if let Some(vbps) = v1.video_bitrate_bps {
                cfg.video_bitrate_bps = vbps;
            }
            if let Some(abps) = v1.audio_bitrate_bps {
                cfg.audio_bitrate_bps = abps;
            }
            if let Some(snd) = v1.play_sound {
                cfg.play_sound = snd;
            }
            if let Some(cur) = v1.capture_cursor {
                cfg.capture_cursor = cur;
            }
            if let Some(dir) = v1.output_dir {
                cfg.output_dir = dir;
            }

            // RAM policy migration: stock 90 MB -> Auto; non-stock explicit values -> Fixed.
            let legacy_ram = v1.max_ram_mib.or(v1.max_ram_mb);
            match legacy_ram {
                None | Some(90) => {
                    cfg.ram_mode = RamMode::Auto;
                    notices.push(
                        "Migrated legacy stock 90 MiB RAM cap to dynamic Auto RAM mode."
                            .to_string(),
                    );
                }
                Some(custom_mib) => {
                    cfg.ram_mode = RamMode::Fixed;
                    cfg.max_ram_mib = custom_mib.max(32);
                    notices.push(format!(
                        "Preserved custom legacy RAM cap ({custom_mib} MiB) as Fixed RAM mode."
                    ));
                }
            }

            // Hotkey & auto-compress split migration:
            let auto_compress = v1.discord_auto_compress.unwrap_or(true);
            let legacy_primary = v1.hotkey.unwrap_or_else(|| "F8".to_string());
            let legacy_secondary = v1.secondary_hotkey.unwrap_or_else(|| "Alt+F10".to_string());

            if auto_compress {
                cfg.quick_hotkey = legacy_primary.trim().to_string();
                cfg.full_hotkey = legacy_secondary.trim().to_string();
                cfg.full_alias_hotkey.clear();
                notices.push(format!(
                    "Migrated hotkeys: Quick Discord (<9.5 MB + clipboard) = '{}', Full Replay (master only) = '{}'.",
                    cfg.quick_hotkey, cfg.full_hotkey
                ));
            } else {
                cfg.quick_hotkey.clear();
                cfg.full_hotkey = legacy_primary.trim().to_string();
                cfg.full_alias_hotkey = legacy_secondary.trim().to_string();
                notices.push(
                    "Legacy discord_auto_compress=false migrated: Quick Discord hotkey left unbound; Full Replay saves master without modifying clipboard."
                        .to_string(),
                );
            }

            cfg.audio_mode = if v1.exclude_discord_audio.unwrap_or(true) {
                AudioMode::ExcludeDiscord
            } else {
                AudioMode::IncludeAll
            };

            // Never enable microphone or startup automatically during migration.
            cfg.mic_enabled = false;
            cfg.start_with_windows = false;
            cfg.schema_version = CONFIG_SCHEMA_VERSION;
            cfg.clear_default_record_hotkey_if_colliding();

            let mut norm_notices = cfg.validate_and_normalize()?;
            notices.append(&mut norm_notices);

            Ok((
                cfg,
                ConfigLoadReport {
                    path: PathBuf::new(),
                    migrated_from_v1: true,
                    backup_path: None,
                    notices,
                },
            ))
        } else {
            let had_explicit_record_hotkey = table.contains_key("record_hotkey");
            let mut cfg: Self = toml::from_str(raw).context("Failed parsing v2 config fields")?;
            cfg.schema_version = CONFIG_SCHEMA_VERSION;
            if !had_explicit_record_hotkey {
                cfg.clear_default_record_hotkey_if_colliding();
            }
            let mut notices = cfg.validate_and_normalize()?;
            if cfg.has_non_persistent_specific_monitor() {
                cfg.monitor_mode = MonitorMode::Primary;
                cfg.monitor_device_path.clear();
                notices.push(
                    "Ignored non-persistent GDI display identifier in config.toml; fell back to Primary monitor."
                        .to_string(),
                );
            }
            Ok((
                cfg,
                ConfigLoadReport {
                    path: PathBuf::new(),
                    migrated_from_v1: false,
                    backup_path: None,
                    notices,
                },
            ))
        }
    }

    /// Validates invariants, checks hotkey conflicts, and normalizes numeric ranges cleanly.
    pub fn validate_and_normalize(&mut self) -> Result<Vec<String>> {
        let mut notices = Vec::new();

        self.schema_version = CONFIG_SCHEMA_VERSION;

        if !(5..=1_800).contains(&self.buffer_seconds) {
            let clamped = self.buffer_seconds.clamp(5, 1_800);
            notices.push(format!(
                "Clamped buffer_seconds from {}s to {}s (allowed 5..=1800s).",
                self.buffer_seconds, clamped
            ));
            self.buffer_seconds = clamped;
        }

        if !(5..=60).contains(&self.quick_seconds) {
            let clamped = self.quick_seconds.clamp(5, 60);
            notices.push(format!(
                "Clamped quick_seconds from {}s to {}s (allowed 5..=60s).",
                self.quick_seconds, clamped
            ));
            self.quick_seconds = clamped;
        }

        if self.quick_seconds > self.buffer_seconds {
            notices.push(format!(
                "Quick Discord clip ({}s) exceeds replay length ({}s); effective Quick cut will be {}s.",
                self.quick_seconds, self.buffer_seconds, self.buffer_seconds
            ));
        }

        self.fps = self.fps.clamp(15, 120);
        self.video_bitrate_bps = self
            .video_bitrate_bps
            .clamp(1_000_000, MAX_VIDEO_BITRATE_BPS);
        self.audio_bitrate_bps = match self.audio_bitrate_bps {
            0..=112_000 => 96_000,
            112_001..=144_000 => 128_000,
            144_001..=176_000 => 160_000,
            _ => 192_000,
        };

        if self.ram_mode == RamMode::Fixed && self.max_ram_mib == 0 {
            bail!("`max_ram_mib` must be > 0 when `ram_mode = \"fixed\"`");
        }
        if self.ram_mode == RamMode::Fixed && self.max_ram_mib < 32 {
            notices.push(format!(
                "Raised fixed max_ram_mib from {} MiB to minimum 32 MiB.",
                self.max_ram_mib
            ));
            self.max_ram_mib = 32;
        }

        self.system_gain = self.system_gain.clamp(0.0, 4.0);
        self.mic_gain = self.mic_gain.clamp(0.0, 4.0);
        self.idle_minutes = self.idle_minutes.min(1_440);

        self.quick_hotkey = self.quick_hotkey.trim().to_string();
        self.full_hotkey = self.full_hotkey.trim().to_string();
        self.full_alias_hotkey = self.full_alias_hotkey.trim().to_string();
        self.record_hotkey = self.record_hotkey.trim().to_string();
        self.mic_mute_hotkey = self.mic_mute_hotkey.trim().to_string();
        self.mic_endpoint_id = self.mic_endpoint_id.trim().to_string();

        // Scrub any leftover session-transient GDI identifier (`gdi://...`, `\\.\DISPLAY...`) whenever
        // `monitor_mode` is `Primary` or `ActiveGame` so it can never linger in memory or on disk.
        if self.monitor_mode != MonitorMode::Specific
            && !self.monitor_device_path.trim().is_empty()
            && !is_persistent_monitor_device_path(&self.monitor_device_path)
        {
            self.monitor_device_path.clear();
        }

        // Validate non-empty hotkey syntax and ensure no duplicate bindings across actions.
        let hk_quick = if self.quick_hotkey.is_empty() {
            None
        } else {
            Some(parse_hotkey(&self.quick_hotkey).context("Invalid `quick_hotkey`")?)
        };
        let hk_full = if self.full_hotkey.is_empty() {
            None
        } else {
            Some(parse_hotkey(&self.full_hotkey).context("Invalid `full_hotkey`")?)
        };
        let hk_alias = if self.full_alias_hotkey.is_empty() {
            None
        } else {
            Some(parse_hotkey(&self.full_alias_hotkey).context("Invalid `full_alias_hotkey`")?)
        };
        let hk_mic = if self.mic_mute_hotkey.is_empty() {
            None
        } else {
            Some(parse_hotkey(&self.mic_mute_hotkey).context("Invalid `mic_mute_hotkey`")?)
        };
        let hk_rec = if self.record_hotkey.is_empty() {
            None
        } else {
            Some(parse_hotkey(&self.record_hotkey).context("Invalid `record_hotkey`")?)
        };

        if let (Some(q), Some(f)) = (hk_quick, hk_full)
            && q == f
        {
            bail!(
                "`quick_hotkey` ('{}') and `full_hotkey` ('{}') resolve to the same shortcut",
                self.quick_hotkey,
                self.full_hotkey
            );
        }
        if let (Some(q), Some(a)) = (hk_quick, hk_alias)
            && q == a
        {
            bail!(
                "`quick_hotkey` ('{}') and `full_alias_hotkey` ('{}') resolve to the same shortcut",
                self.quick_hotkey,
                self.full_alias_hotkey
            );
        }
        if let (Some(m), Some(q)) = (hk_mic, hk_quick)
            && m == q
        {
            bail!(
                "`mic_mute_hotkey` ('{}') and `quick_hotkey` ('{}') resolve to the same shortcut",
                self.mic_mute_hotkey,
                self.quick_hotkey
            );
        }
        if let (Some(m), Some(f)) = (hk_mic, hk_full)
            && m == f
        {
            bail!(
                "`mic_mute_hotkey` ('{}') and `full_hotkey` ('{}') resolve to the same shortcut",
                self.mic_mute_hotkey,
                self.full_hotkey
            );
        }
        if let (Some(m), Some(a)) = (hk_mic, hk_alias)
            && m == a
        {
            bail!(
                "`mic_mute_hotkey` ('{}') and `full_alias_hotkey` ('{}') resolve to the same shortcut",
                self.mic_mute_hotkey,
                self.full_alias_hotkey
            );
        }
        if let Some(r) = hk_rec {
            for (other, field, raw_val) in [
                (hk_quick, "quick_hotkey", &self.quick_hotkey),
                (hk_full, "full_hotkey", &self.full_hotkey),
                (hk_alias, "full_alias_hotkey", &self.full_alias_hotkey),
                (hk_mic, "mic_mute_hotkey", &self.mic_mute_hotkey),
            ] {
                if other == Some(r) {
                    bail!(
                        "`record_hotkey` ('{}') and `{field}` ('{raw_val}') resolve to the same shortcut",
                        self.record_hotkey
                    );
                }
            }
        }
        if let (Some(f), Some(a)) = (hk_full, hk_alias)
            && f == a
        {
            // Redundant alias identical to full_hotkey: clear the duplicate alias quietly.
            self.full_alias_hotkey.clear();
        }

        // Normalize configured `game_exes` entries to canonical idempotent lowercase `.exe` filenames
        // (e.g. "game" / "GAME.EXE" -> "game.exe", while "game.exe.exe" stays "game.exe.exe").
        for g in &mut self.game_exes {
            *g = normalize_config_game_exe_entry(g);
        }
        self.game_exes.retain(|g| !g.is_empty());

        Ok(notices)
    }

    fn clear_default_record_hotkey_if_colliding(&mut self) {
        let Ok(rec_hk) = parse_hotkey(&self.record_hotkey) else {
            return;
        };
        let collides = [
            &self.quick_hotkey,
            &self.full_hotkey,
            &self.full_alias_hotkey,
            &self.mic_mute_hotkey,
        ]
        .into_iter()
        .any(|s| !s.trim().is_empty() && parse_hotkey(s).ok() == Some(rec_hk));
        if collides {
            self.record_hotkey.clear();
        }
    }

    pub fn effective_quick_seconds(&self) -> u32 {
        self.quick_seconds.min(self.buffer_seconds).max(1)
    }

    pub fn enabled_audio_bitrate_bps(&self) -> u32 {
        if self.audio_mode.has_audio() {
            self.audio_bitrate_bps
        } else {
            0
        }
    }

    /// Returns `true` when the hardware audio capture/privacy route (system `audio_mode`, `mic_enabled`,
    /// and selected `mic_endpoint_id` when enabled) is identical between `self` and `other`.
    pub fn audio_privacy_route_matches(&self, other: &Self) -> bool {
        if self.audio_mode != other.audio_mode {
            return false;
        }
        let self_mic = self.audio_mode.has_audio() && self.mic_enabled;
        let other_mic = other.audio_mode.has_audio() && other.mic_enabled;
        if self_mic != other_mic {
            return false;
        }
        if self_mic
            && !self
                .mic_endpoint_id
                .trim()
                .eq_ignore_ascii_case(other.mic_endpoint_id.trim())
        {
            return false;
        }
        true
    }

    /// Returns `true` whenever transitioning from `self` to `next` changes the audio/mic capture route
    /// OR tightens microphone privacy by muting an unmuted microphone (`mic_muted: false -> true`).
    /// When `true`, the supervisor MUST bump `PrivacyClipboardGate`, synchronously flush pre-change/pre-mute
    /// buffered audio in FIFO order, and suppress auto-clipboard copy for stale saves!
    pub fn requires_audio_privacy_flush(&self, next: &Self) -> bool {
        if !self.audio_privacy_route_matches(next) {
            return true;
        }
        // Transitioning `mic_muted` from unmuted (`false`) -> muted (`true`) tightens privacy!
        !self.mic_muted && next.mic_muted
    }

    /// Returns `true` when `monitor_mode == Specific` uses a session-transient GDI identifier (`gdi://DISPLAY...`
    /// or `\\.\DISPLAY...`) or an empty device path that must NEVER be persisted to `config.toml`.
    pub fn has_non_persistent_specific_monitor(&self) -> bool {
        self.monitor_mode == MonitorMode::Specific
            && !is_persistent_monitor_device_path(&self.monitor_device_path)
    }

    /// Produces a persistence-safe clone guaranteed never to write session-transient `gdi://DISPLAY...`
    /// (or `\\.\DISPLAY...`) identifiers into `config.toml` under ANY `MonitorMode` (`Specific`, `Primary`, or `ActiveGame`).
    pub fn sanitized_for_toml_persistence(
        &self,
        fallback_persistent: Option<&Self>,
    ) -> (Self, Option<String>) {
        if !self.has_non_persistent_specific_monitor() {
            let mut clean = self.clone();
            if !clean.monitor_device_path.trim().is_empty()
                && !is_persistent_monitor_device_path(&clean.monitor_device_path)
            {
                clean.monitor_device_path.clear();
            }
            return (clean, None);
        }

        let mut clean = self.clone();
        if let Some(prev) = fallback_persistent
            && !prev.has_non_persistent_specific_monitor()
        {
            clean.monitor_mode = prev.monitor_mode;
            clean.monitor_device_path = if prev.monitor_mode == MonitorMode::Specific
                && is_persistent_monitor_device_path(&prev.monitor_device_path)
            {
                prev.monitor_device_path.trim().to_string()
            } else {
                String::new()
            };
        } else {
            clean.monitor_mode = MonitorMode::Primary;
            clean.monitor_device_path.clear();
        }

        // Belt-and-suspenders post-condition: non-persistent monitor strings never survive into TOML.
        if !clean.monitor_device_path.trim().is_empty()
            && !is_persistent_monitor_device_path(&clean.monitor_device_path)
        {
            clean.monitor_device_path.clear();
            if clean.monitor_mode == MonitorMode::Specific {
                clean.monitor_mode = MonitorMode::Primary;
            }
        }

        let warning = "Selected display lacks a stable hardware device path; applied for this session only (not persisted to config.toml).".to_string();
        (clean, Some(warning))
    }

    /// Atomically persists configuration via a same-directory temporary file and `MoveFileExW`.
    /// Enforces the Phase 1/2 monitor identity invariant: session-transient `gdi://DISPLAY...` keys are never written to TOML.
    pub fn save_to_atomic(&self, path: &Path) -> Result<()> {
        let _ = self.save_to_atomic_with_fallback(path, None)?;
        Ok(())
    }

    /// Atomically persists configuration while sanitizing any session-transient monitor key (preserving `fallback_persistent`'s
    /// stable monitor setting on disk when provided) and returning an optional session-only warning notice.
    pub fn save_to_atomic_with_fallback(
        &self,
        path: &Path,
        fallback_persistent: Option<&Self>,
    ) -> Result<Option<String>> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed creating config dir {}", parent.display()))?;

        let (persisted_cfg, session_notice) =
            self.sanitized_for_toml_persistence(fallback_persistent);
        let body =
            toml::to_string_pretty(&persisted_cfg).context("Failed serializing FlashClipConfig")?;
        let header = "# FlashClip v2 Configuration (Pure-Rust Windows 11 Instant Replay)\n\
                      # monitor_mode: \"primary\" | \"specific\" | \"active_game\"\n\
                      # output_preset: \"native\" | \"uhd_2160p\" | \"qhd_1440p\" | \"fhd_1080p\" | \"hd_720p\" | \"fit_1080p\" | \"fit_720p\"\n\
                      # ram_mode: \"auto\" | \"fixed\"   |   audio_mode: \"exclude_discord\" | \"include_all\" | \"game_only\" | \"video_only\"\n\n";

        let seq = TEMP_CONFIG_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));

        fs::write(&tmp_path, format!("{header}{body}"))
            .with_context(|| format!("Failed writing temp config {}", tmp_path.display()))?;

        unsafe {
            let src_h = HSTRING::from(tmp_path.as_os_str());
            let dst_h = HSTRING::from(path.as_os_str());
            if let Err(e) = MoveFileExW(
                &src_h,
                &dst_h,
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            ) {
                let _ = fs::remove_file(&tmp_path);
                return Err(e)
                    .with_context(|| format!("Atomic MoveFileExW failed for {}", path.display()));
            }
        }

        Ok(session_notice)
    }
}

/// Returns `true` strictly for stable hardware Win32 monitor device paths (never empty, never `gdi://...`,
/// and never transient GDI names like `\\.\DISPLAY1` or `DISPLAY1`).
pub fn is_persistent_monitor_device_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !(lower.starts_with("gdi://")
        || lower.starts_with(r"\\.\display")
        || lower.starts_with("display"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub modifiers: HOT_KEY_MODIFIERS,
    pub vk: VIRTUAL_KEY,
}

pub fn parse_hotkey(spec: &str) -> Result<ParsedHotkey> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        bail!("Hotkey specification cannot be empty");
    }

    let mut modifiers = MOD_NOREPEAT;
    let mut key_token: Option<&str> = None;

    for part in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let upper = part.to_ascii_uppercase();
        match upper.as_str() {
            "ALT" => modifiers |= MOD_ALT,
            "CTRL" | "CONTROL" => modifiers |= MOD_CONTROL,
            "SHIFT" => modifiers |= MOD_SHIFT,
            "WIN" | "SUPER" | "META" => modifiers |= MOD_WIN,
            _ => {
                if key_token.is_some() {
                    bail!("Hotkey '{spec}' contains multiple non-modifier keys");
                }
                key_token = Some(part);
            }
        }
    }

    let key = key_token
        .with_context(|| format!("Hotkey '{spec}' is missing a primary key"))?
        .to_ascii_uppercase();

    let vk_code: u16 = if let Some(num_str) = key.strip_prefix('F')
        && let Ok(f_num) = num_str.parse::<u16>()
        && (1..=24).contains(&f_num)
    {
        0x70 + (f_num - 1)
    } else if key.len() == 1 {
        let b = key.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            b as u16
        } else {
            bail!("Unsupported single-character key '{key}' in hotkey '{spec}'");
        }
    } else {
        match key.as_str() {
            "INSERT" | "INS" => 0x2D,
            "DELETE" | "DEL" => 0x2E,
            "HOME" => 0x24,
            "END" => 0x23,
            "PGUP" | "PAGEUP" => 0x21,
            "PGDN" | "PAGEDOWN" => 0x22,
            "SPACE" => 0x20,
            "TAB" => 0x09,
            "PRINTSCREEN" | "PRTSC" => 0x2C,
            "SCROLLLOCK" => 0x91,
            "PAUSE" => 0x13,
            _ => bail!("Unsupported key '{key}' in hotkey '{spec}'"),
        }
    };

    // Win32 RegisterHotKey reserves unmodified VK_F12 (0x7B) for the kernel/user debugger.
    if vk_code == 0x7B && modifiers == MOD_NOREPEAT {
        bail!("Unmodified F12 is reserved by Windows; choose another F-key or add a modifier");
    }

    Ok(ParsedHotkey {
        modifiers,
        vk: VIRTUAL_KEY(vk_code),
    })
}

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
    "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub const NON_GAME_PROCESS_STEMS: &[&str] = &[
    "explorer",
    "shellexperiencehost",
    "searchhost",
    "startmenuexperiencehost",
    "applicationframehost",
    "systemsettings",
    "textinputhost",
    "lockapp",
    "dwm",
    "taskmgr",
    "cmd",
    "powershell",
    "pwsh",
    "windowsterminal",
    "conhost",
    "flashclip",
    "discord",
    "discordptb",
    "discordcanary",
    "slack",
    "teams",
    "ms-teams",
    "steam",
    "steamwebhelper",
    "epicgameslauncher",
    "battle.net",
    "riotclientux",
    "eadesktop",
    "upc",
    "galaxyclient",
];

const DESKTOP_SHELL_PROCESSES: &[&str] = &[
    "explorer",
    "shellexperiencehost",
    "searchhost",
    "startmenuexperiencehost",
    "applicationframehost",
    "lockapp",
    "dwm",
    "flashclip",
];

/// UTF-8-safe single-pass case-insensitive `.exe` suffix stripper (strips at most ONE trailing `.exe`,
/// never panicking on multi-byte Unicode boundaries).
pub fn strip_exe_suffix(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        // Since bytes[len - 4] == b'.' (0x2E ASCII), len - 4 is guaranteed to be a valid UTF-8 char boundary.
        &s[..bytes.len() - 4]
    } else {
        s
    }
}

/// Single-pass raw process filename/path normalizer used strictly at Win32 process-name ingestion:
/// extracts the basename and strips at most ONE trailing `.exe` (ASCII case-insensitively).
/// Example: `"C:\\Games\\game.exe"` -> `"game"`, `"C:\\Games\\GAME.EXE"` -> `"GAME"`,
/// `"C:\\Games\\game.exe.exe"` -> `"game.exe"`.
pub fn normalize_process_exe_stem(raw_path_or_filename: &str) -> String {
    let trimmed = raw_path_or_filename.trim();
    let file_name = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    strip_exe_suffix(file_name).trim().to_string()
}

/// Extracts the single-pass expected stem from a `game_exes` configuration entry (stripping at most ONE `.exe`).
/// Works identically on both `FlashClipConfig`-validated entries (`"game.exe"`, `"game.exe.exe"`)
/// and raw caller entries (`"game"`, `"GAME.EXE"`, `"game.exe.exe"`).
pub fn config_game_exe_entry_stem(entry: &str) -> &str {
    let trimmed = entry.trim();
    let file_name = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    strip_exe_suffix(file_name).trim()
}

/// Canonicalizes a `config.toml` `game_exes` entry into a clean, idempotent lowercase `.exe` filename:
/// - Bare `"game"`, `"game.exe"`, or `"GAME.EXE"` -> `"game.exe"`
/// - `"game.exe.exe"` or `"GAME.EXE.EXE"` -> `"game.exe.exe"` (stays distinguishable from `"game.exe"` across reloads!)
/// - Empty or `".exe"` -> `""`
pub fn normalize_config_game_exe_entry(raw: &str) -> String {
    let stem = config_game_exe_entry_stem(raw);
    if stem.is_empty() {
        String::new()
    } else {
        format!("{}.exe", stem.to_ascii_lowercase())
    }
}

/// Checks whether an already-ingested `exe_stem` belongs to a known shell/chat/browser/launcher non-game process.
/// Does NOT strip `.exe` a second time so `explorer.exe.exe` (`exe_stem == "explorer.exe"`) never spoofs `explorer.exe`.
pub fn is_non_game_process_stem(stem: &str) -> bool {
    let clean = stem.trim().to_ascii_lowercase();
    clean.is_empty() || NON_GAME_PROCESS_STEMS.contains(&clean.as_str())
}

/// Returns `true` when the foreground window is FlashClip itself (e.g. its tray popup menu),
/// null (transitional focus switch), or the Windows taskbar/shell (`explorer`, `shellexperiencehost`, etc.).
/// Used to prevent a tray-icon click from resetting active game attribution to `"Desktop"`.
pub fn is_transient_shell_or_self_foreground() -> bool {
    unsafe {
        let hwnd: HWND = GetForegroundWindow();
        if hwnd.0.is_null() {
            return true;
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return true;
        }
    }
    match inspect_foreground_window() {
        None => true,
        Some(info) => {
            let lower = info.exe_stem.trim().to_ascii_lowercase();
            lower.is_empty() || DESKTOP_SHELL_PROCESSES.contains(&lower.as_str())
        }
    }
}

/// Sanitizes an arbitrary process path, executable name, or UTF-8 window title into a safe Windows directory name.
pub fn sanitize_game_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Desktop".to_string();
    }

    let bytes = trimmed.as_bytes();
    let looks_like_drive_path = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let looks_like_unc_path = trimmed.starts_with(r"\\");
    let ends_with_exe = bytes.len() > 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe");

    let file_part = if looks_like_drive_path || looks_like_unc_path || ends_with_exe {
        trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim()
    } else {
        trimmed
    };

    let stem = strip_exe_suffix(file_part);
    let lower_stem = stem.trim().to_ascii_lowercase();
    if lower_stem.is_empty() || DESKTOP_SHELL_PROCESSES.contains(&lower_stem.as_str()) {
        return "Desktop".to_string();
    }

    let mut cleaned = String::with_capacity(stem.len());
    let mut prev_sep = false;
    for ch in stem.chars() {
        let illegal =
            matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control();
        if illegal || ch.is_whitespace() {
            if !prev_sep && !cleaned.is_empty() {
                cleaned.push('_');
                prev_sep = true;
            }
        } else {
            cleaned.push(ch);
            prev_sep = false;
        }
    }

    let cleaned = cleaned.trim_matches(['.', ' ', '_']).to_string();
    if cleaned.is_empty() {
        return "Desktop".to_string();
    }

    // Truncate on UTF-8 char count (never raw byte index) up to 64 characters.
    let truncated: String = cleaned.chars().take(64).collect();
    let truncated = truncated.trim_end_matches(['.', ' ', '_']).to_string();
    if truncated.is_empty() {
        return "Desktop".to_string();
    }

    // Check reserved DOS device names against the stem BEFORE the first dot (`CON.txt` is reserved on Win32!).
    // Prefix with `Game_` so the stem before `.` is `Game_CON` rather than `CON`.
    let base_before_dot = truncated.split('.').next().unwrap_or(&truncated);
    let is_reserved_ascii = WINDOWS_RESERVED_NAMES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(base_before_dot));
    let is_reserved_superscript = matches!(
        base_before_dot.to_lowercase().as_str(),
        "com\u{00b9}"
            | "com\u{00b2}"
            | "com\u{00b3}"
            | "lpt\u{00b9}"
            | "lpt\u{00b2}"
            | "lpt\u{00b3}"
    );

    if is_reserved_ascii || is_reserved_superscript {
        let prefixed: String = format!("Game_{truncated}").chars().take(64).collect();
        return prefixed.trim_end_matches(['.', ' ', '_']).to_string();
    }

    truncated
}

#[derive(Debug, Clone)]
pub struct ForegroundProcessInfo {
    pub hwnd: HWND,
    pub pid: u32,
    pub exe_stem: String,
    pub sanitized_name: String,
}

/// Queries the foreground window's owning process executable (without relying on window title for attribution unless exe unavailable).
pub fn inspect_foreground_window() -> Option<ForegroundProcessInfo> {
    unsafe {
        let hwnd: HWND = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }

        let mut pid: u32 = 0;
        let _tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return None;
        }

        if let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; MAX_PATH as usize * 2];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(proc_handle);

            if ok.is_ok() && len > 0 {
                let exe_path = String::from_utf16_lossy(&buf[..len as usize]);
                let exe_stem = normalize_process_exe_stem(&exe_path);
                let sanitized_name = sanitize_game_name(&exe_path);
                return Some(ForegroundProcessInfo {
                    hwnd,
                    pid,
                    exe_stem,
                    sanitized_name,
                });
            }
        }

        let mut title_buf = [0u16; 256];
        let copied = GetWindowTextW(hwnd, &mut title_buf);
        if copied > 0 {
            let title = String::from_utf16_lossy(&title_buf[..copied as usize]);
            let sanitized_name = sanitize_game_name(&title);
            return Some(ForegroundProcessInfo {
                hwnd,
                pid,
                exe_stem: String::new(),
                sanitized_name,
            });
        }

        None
    }
}

pub fn detect_foreground_game_and_pid() -> (String, Option<u32>) {
    match inspect_foreground_window() {
        Some(info) => {
            if is_non_game_process_stem(&info.exe_stem) {
                ("Desktop".to_string(), Some(info.pid))
            } else {
                (info.sanitized_name, Some(info.pid))
            }
        }
        None => ("Desktop".to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_game_name_unicode_and_reserved_basenames() {
        assert_eq!(
            sanitize_game_name(
                r"C:\Program Files (x86)\Steam\steamapps\common\Elden Ring\Game\eldenring.exe"
            ),
            "eldenring"
        );
        // Short multi-byte UTF-8 strings (1-3 bytes/chars) must never panic on `.exe` suffix check:
        assert_eq!(sanitize_game_name("原神"), "原神");
        assert_eq!(sanitize_game_name("أ"), "أ");
        assert_eq!(sanitize_game_name("龍.exe"), "龍");
        assert_eq!(
            sanitize_game_name("Cyberpunk: 2077 / <Phantom>*?|\"Liberty\"... "),
            "Cyberpunk_2077_Phantom_Liberty"
        );
        // Reserved DOS names with extensions must NOT leave `CON.` as the stem before `.`:
        assert_eq!(sanitize_game_name("CON.exe"), "Game_CON");
        assert_eq!(sanitize_game_name("CON.txt"), "Game_CON.txt");
        assert_eq!(
            sanitize_game_name("LPT1.remastered"),
            "Game_LPT1.remastered"
        );
        assert_eq!(sanitize_game_name("nul"), "Game_nul");
        assert_eq!(sanitize_game_name(r"C:\Windows\explorer.exe"), "Desktop");
    }

    #[test]
    fn test_parse_hotkeys_and_f12_reservation() {
        let f8 = parse_hotkey("F8").unwrap();
        assert_eq!(f8.vk, VIRTUAL_KEY(0x77));
        assert_eq!(f8.modifiers, MOD_NOREPEAT);

        // Bare F12 is reserved by Win32 debugger; Ctrl+F12 is permitted:
        assert!(parse_hotkey("F12").is_err());
        assert!(parse_hotkey("Alt+F12").is_ok());
    }
}
