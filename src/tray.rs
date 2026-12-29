use std::path::Path;

use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::budget::MIB;
use crate::config::{AudioMode, FlashClipConfig, MonitorMode, OutputPreset};
use crate::control_window::UiWakeHandle;
use crate::display::DisplayCandidate;
use crate::runtime::{RuntimePhase, RuntimeStatusSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayBadgeColor {
    /// Ready & actively buffering fresh frames into RAM (emerald green).
    GreenReady,
    /// Starting, warming, paused, waiting for display, or faulted (slate gray).
    GrayInactive,
    /// Actively muxing or compressing clip (electric blue).
    BlueSaving,
    /// Actively streaming direct-to-disk manual recording (crimson red + recording badge dot).
    RedRecording,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    SaveQuickDiscord,
    SaveFullReplay,
    ToggleRecording,
    OpenTrimWindow,
    CopyLastDiscordClip,
    CopyDiagnostics,
    TogglePause,
    SelectMonitorPrimary,
    SelectMonitorActiveGame,
    PinCurrentGame,
    ClearPinnedGame,
    SelectSpecificDisplay(String),
    RefreshDisplays,
    SetOutputPreset(OutputPreset),
    SetFps(u32),
    SetBufferSeconds(u32),
    SetQuickSeconds(u32),
    SetAudioMode(AudioMode),
    ToggleMicEnabled,
    ToggleMicMuted,
    OpenSettingsWindow,
    OpenClipsFolder,
    OpenConfigFile,
    ReloadConfig,
    Quit,
}

/// Installs the `muda` global menu event callback BEFORE constructing any `Menu` items.
/// Queues only `MenuId` onto `menu_tx` and posts `WM_APP_WAKE` to the STA UI thread.
pub fn install_menu_event_handler(menu_tx: Sender<MenuId>, wake: UiWakeHandle) {
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        let _ = menu_tx.try_send(event.id);
        wake.wake();
    })));
}

fn build_badge_icon(rgb: [u8; 3], recording_dot: bool) -> Result<Icon> {
    const SIZE: usize = 32;
    let rgba = crate::ui_theme::render_flashclip_tray_badge_rgba(SIZE, rgb, recording_dot);
    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).context("Failed creating RGBA tray icon")
}

fn format_mm_ss(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Escapes literal `&` into `&&` for Win32 native popup menu labels (`AppendMenuW` / `ModifyMenuW`),
/// preventing Windows from swallowing `&` as a keyboard accelerator prefix.
pub fn escape_win32_menu_text(text: &str) -> String {
    text.replace('&', "&&")
}

/// Resolves the shortcut badge label shown next to a tray menu action:
/// prefers the OS-active hotkey string when registered, and falls back to the configured shortcut
/// in `FlashClipConfig` when non-empty (so `[F8]`, `[Alt+F10]`, and `[Alt+F9]` stay visible
/// consistently even if another background overlay temporarily holds the chord, while omitting
/// brackets when the user explicitly clears a shortcut to `""`).
pub fn resolve_menu_hotkey_label(active_hk: &str, cfg_primary: &str, cfg_alias: &str) -> String {
    let active = active_hk.trim();
    if !active.is_empty() {
        return active.to_string();
    }
    let mut parts = Vec::new();
    let p = cfg_primary.trim();
    if !p.is_empty() {
        parts.push(p);
    }
    let a = cfg_alias.trim();
    if !a.is_empty() {
        parts.push(a);
    }
    parts.join(" / ")
}

/// Formats the concise runtime phase & resolution summary for the tray status row,
/// stripping redundant trailing `(W×H)` from `snap.source_label` so native capture
/// renders `Ready · Primary AW2725DF (2560×1440 @ 60fps)` without duplicating `(2560×1440)`.
pub fn format_tray_phase_status_text(snap: &RuntimeStatusSnapshot) -> String {
    let has_active_dims = snap.source_width > 0 && snap.output_width > 0;
    let res_part = if has_active_dims {
        if snap.source_width == snap.output_width && snap.source_height == snap.output_height {
            format!(
                "{}×{} @ {}fps",
                snap.output_width, snap.output_height, snap.target_fps
            )
        } else {
            format!(
                "{}×{} → {}×{} @ {}fps",
                snap.source_width,
                snap.source_height,
                snap.output_width,
                snap.output_height,
                snap.target_fps
            )
        }
    } else {
        "No active stream".to_string()
    };

    let clean_source = if has_active_dims {
        let suffix_unicode = format!(" ({}×{})", snap.source_width, snap.source_height);
        let suffix_ascii = format!(" ({}x{})", snap.source_width, snap.source_height);
        snap.source_label
            .strip_suffix(&suffix_unicode)
            .or_else(|| snap.source_label.strip_suffix(&suffix_ascii))
            .unwrap_or(&snap.source_label)
            .trim()
    } else {
        snap.source_label.trim()
    };

    let hdr_warn = if snap.hdr_warning { " [HDR->SDR]" } else { "" };

    match &snap.phase {
        RuntimePhase::Starting => "Starting".to_string(),
        RuntimePhase::Warming => format!("Warming · {clean_source} ({res_part})"),
        RuntimePhase::Ready => format!("Ready · {clean_source} ({res_part}){hdr_warn}"),
        RuntimePhase::Paused(reason) => reason.label(),
        RuntimePhase::WaitingForDisplay(why) => format!("Waiting · {why}"),
        RuntimePhase::Recovering { error, attempt } => {
            format!("Recovering (#{attempt}) · {error}")
        }
        RuntimePhase::Faulted(err) => format!("Faulted · {err}"),
        RuntimePhase::Stopping => "Stopping...".to_string(),
    }
}

fn display_selection_key(d: &DisplayCandidate) -> String {
    if !d.device_path.trim().is_empty() {
        d.device_path.trim().to_string()
    } else {
        format!("gdi://{}", d.gdi_name.trim())
    }
}

struct DynamicDisplayEntry {
    id: MenuId,
    key: String,
    item: CheckMenuItem,
}

pub struct FlashClipTray {
    tray_icon: TrayIcon,
    icon_green: Icon,
    icon_gray: Icon,
    icon_blue: Icon,
    icon_red_rec: Icon,
    badge_color: TrayBadgeColor,
    record_hk_label: String,

    status_line_item: MenuItem,
    memory_line_item: MenuItem,
    audio_line_item: MenuItem,

    quick_save_item: MenuItem,
    full_save_item: MenuItem,
    record_toggle_item: MenuItem,
    trim_clip_item: MenuItem,
    copy_last_item: MenuItem,
    pause_item: MenuItem,

    display_submenu: Submenu,
    mon_primary_item: CheckMenuItem,
    mon_active_game_item: CheckMenuItem,
    pin_game_item: MenuItem,
    clear_pin_game_item: MenuItem,
    refresh_displays_item: MenuItem,
    dynamic_displays: Vec<DynamicDisplayEntry>,

    preset_native_item: CheckMenuItem,
    preset_4k_item: CheckMenuItem,
    preset_2k_item: CheckMenuItem,
    preset_1080_item: CheckMenuItem,
    preset_720_item: CheckMenuItem,
    fps_120_item: CheckMenuItem,
    fps_60_item: CheckMenuItem,
    fps_30_item: CheckMenuItem,

    buf_items: Vec<(u32, CheckMenuItem, MenuId)>,
    quick_items: Vec<(u32, CheckMenuItem, MenuId)>,

    audio_excl_discord_item: CheckMenuItem,
    audio_incl_all_item: CheckMenuItem,
    audio_game_only_item: CheckMenuItem,
    audio_video_only_item: CheckMenuItem,
    mic_enable_item: CheckMenuItem,
    mic_mute_item: CheckMenuItem,

    id_quick_save: MenuId,
    id_full_save: MenuId,
    id_record_toggle: MenuId,
    id_trim_clip: MenuId,
    id_copy_last: MenuId,
    id_diagnostics: MenuId,
    id_pause: MenuId,
    id_mon_primary: MenuId,
    id_mon_active_game: MenuId,
    id_pin_game: MenuId,
    id_clear_pin_game: MenuId,
    id_refresh_displays: MenuId,
    id_preset_native: MenuId,
    id_preset_4k: MenuId,
    id_preset_2k: MenuId,
    id_preset_1080: MenuId,
    id_preset_720: MenuId,
    id_fps_120: MenuId,
    id_fps_60: MenuId,
    id_fps_30: MenuId,
    id_audio_excl: MenuId,
    id_audio_all: MenuId,
    id_audio_game: MenuId,
    id_audio_none: MenuId,
    id_mic_enable: MenuId,
    id_mic_mute: MenuId,
    id_open_settings: MenuId,
    id_open_folder: MenuId,
    id_open_config: MenuId,
    id_reload_config: MenuId,
    id_quit: MenuId,
}

impl FlashClipTray {
    pub fn new(
        cfg: &FlashClipConfig,
        displays: &[DisplayCandidate],
        quick_hk_label: &str,
        full_hk_label: &str,
        record_hk_label: &str,
    ) -> Result<Self> {
        let icon_green = build_badge_icon([0x10, 0xB9, 0x81], false)?;
        let icon_gray = build_badge_icon([0x52, 0x5E, 0x72], false)?;
        let icon_blue = build_badge_icon([0x3B, 0x82, 0xF6], false)?;
        let icon_red_rec = build_badge_icon([0xDC, 0x26, 0x26], true)?;

        let menu = Menu::new();

        // Live telemetry header rows (disabled informational items):
        let status_line_item = MenuItem::new("Status: Starting capture...", false, None);
        let memory_line_item = MenuItem::new(
            format!("Replay: 0:00 / {}", format_mm_ss(cfg.buffer_seconds)),
            false,
            None,
        );
        let audio_line_item = MenuItem::new(
            format!("Audio: {} · Mic off", cfg.audio_mode.label()),
            false,
            None,
        );

        let eff_quick_hk = resolve_menu_hotkey_label(quick_hk_label, &cfg.quick_hotkey, "");
        let eff_full_hk =
            resolve_menu_hotkey_label(full_hk_label, &cfg.full_hotkey, &cfg.full_alias_hotkey);
        let eff_rec_hk = resolve_menu_hotkey_label(record_hk_label, &cfg.record_hotkey, "");

        let quick_label =
            Self::format_quick_menu_label(cfg.effective_quick_seconds(), &eff_quick_hk);
        let full_label = Self::format_full_menu_label(cfg.buffer_seconds, &eff_full_hk);
        let rec_label = Self::format_record_menu_label(false, 0, &eff_rec_hk);
        let quick_save_item = MenuItem::new(quick_label, true, None);
        let full_save_item = MenuItem::new(full_label, true, None);
        let record_toggle_item = MenuItem::new(rec_label, true, None);
        let trim_clip_item = MenuItem::new("Trim Saved Clip for Discord (<9.5 MB)...", true, None);
        let copy_last_item = MenuItem::new("Copy Last Discord Clip", false, None);
        let pause_item = MenuItem::new("Pause Buffering", true, None);

        // Display Source Submenu (note: warn that switching restarts replay):
        let display_submenu = Submenu::new("Display Source (Switching restarts replay)", true);
        let mon_primary_item = CheckMenuItem::new(
            "Primary Monitor (Default)",
            true,
            cfg.monitor_mode == MonitorMode::Primary,
            None,
        );
        let mon_active_game_item = CheckMenuItem::new(
            "Active Game Monitor (Auto-Follow)",
            true,
            cfg.monitor_mode == MonitorMode::ActiveGame,
            None,
        );
        let pin_game_item = MenuItem::new("Use Current / Last Focused Game", true, None);
        let clear_pin_game_item = MenuItem::new("Clear Pinned Game", false, None);
        let refresh_displays_item = MenuItem::new("Refresh Connected Displays", true, None);

        display_submenu.append(&mon_primary_item)?;
        display_submenu.append(&mon_active_game_item)?;
        display_submenu.append(&pin_game_item)?;
        display_submenu.append(&clear_pin_game_item)?;
        display_submenu.append(&PredefinedMenuItem::separator())?;

        let mut dynamic_displays = Vec::with_capacity(displays.len());
        for d in displays {
            let key = display_selection_key(d);
            let checked = cfg.monitor_mode == MonitorMode::Specific
                && !cfg.monitor_device_path.is_empty()
                && cfg.monitor_device_path.eq_ignore_ascii_case(&key);
            let item = CheckMenuItem::new(
                escape_win32_menu_text(&d.display_label()),
                true,
                checked,
                None,
            );
            display_submenu.append(&item)?;
            dynamic_displays.push(DynamicDisplayEntry {
                id: item.id().clone(),
                key,
                item,
            });
        }
        display_submenu.append(&PredefinedMenuItem::separator())?;
        display_submenu.append(&refresh_displays_item)?;

        // Output Quality Submenu:
        let quality_submenu = Submenu::new("Output Quality (Switching restarts replay)", true);
        let preset_native_item = CheckMenuItem::new(
            "Native Display Resolution",
            true,
            cfg.output_preset == OutputPreset::Native,
            None,
        );
        let preset_4k_item = CheckMenuItem::new(
            "4K (2160p — 3840×2160)",
            true,
            cfg.output_preset == OutputPreset::Uhd2160p,
            None,
        );
        let preset_2k_item = CheckMenuItem::new(
            "2K (1440p — 2560×1440)",
            true,
            cfg.output_preset == OutputPreset::Qhd1440p,
            None,
        );
        let preset_1080_item = CheckMenuItem::new(
            "1080p (1920×1080)",
            true,
            matches!(
                cfg.output_preset,
                OutputPreset::Fhd1080p | OutputPreset::Fit1080p
            ),
            None,
        );
        let preset_720_item = CheckMenuItem::new(
            "720p (1280×720)",
            true,
            matches!(
                cfg.output_preset,
                OutputPreset::Hd720p | OutputPreset::Fit720p
            ),
            None,
        );
        let fps_120_item = CheckMenuItem::new("120 FPS", true, cfg.fps == 120, None);
        let fps_60_item = CheckMenuItem::new("60 FPS", true, cfg.fps == 60, None);
        let fps_30_item = CheckMenuItem::new("30 FPS", true, cfg.fps == 30, None);
        quality_submenu.append(&preset_native_item)?;
        quality_submenu.append(&preset_4k_item)?;
        quality_submenu.append(&preset_2k_item)?;
        quality_submenu.append(&preset_1080_item)?;
        quality_submenu.append(&preset_720_item)?;
        quality_submenu.append(&PredefinedMenuItem::separator())?;
        quality_submenu.append(&fps_120_item)?;
        quality_submenu.append(&fps_60_item)?;
        quality_submenu.append(&fps_30_item)?;

        // Multi-Minute Replay Length Submenu (live resize without capture restart!):
        let buffer_submenu = Submenu::new("Replay Buffer Length", true);
        let presets_sec: &[(u32, &str)] = &[
            (30, "30 Seconds (~66 MiB)"),
            (45, "45 Seconds (~96 MiB)"),
            (60, "1 Minute (~127 MiB)"),
            (120, "2 Minutes (~250 MiB)"),
            (180, "3 Minutes (~372 MiB)"),
            (300, "5 Minutes (~617 MiB)"),
        ];
        let mut buf_items = Vec::with_capacity(presets_sec.len());
        for &(secs, label) in presets_sec {
            let item = CheckMenuItem::new(label, true, cfg.buffer_seconds == secs, None);
            buffer_submenu.append(&item)?;
            let id = item.id().clone();
            buf_items.push((secs, item, id));
        }

        // Quick Discord Duration Submenu:
        let quick_submenu = Submenu::new("Quick Discord Cut Length", true);
        let quick_presets: &[(u32, &str)] = &[
            (15, "Last 15 Seconds"),
            (20, "Last 20 Seconds (Default)"),
            (30, "Last 30 Seconds"),
            (45, "Last 45 Seconds"),
            (60, "Last 60 Seconds"),
        ];
        let mut quick_items = Vec::with_capacity(quick_presets.len());
        for &(secs, label) in quick_presets {
            let item = CheckMenuItem::new(label, true, cfg.quick_seconds == secs, None);
            quick_submenu.append(&item)?;
            let id = item.id().clone();
            quick_items.push((secs, item, id));
        }

        // Audio & Privacy Submenu (`&&` escapes literal `&` in Win32 native popup menus):
        let audio_submenu = Submenu::new("Audio && Privacy (Switching resets replay)", true);
        let audio_excl_discord_item = CheckMenuItem::new(
            "Exclude Discord Desktop (Mutes if unavailable)",
            true,
            cfg.audio_mode == AudioMode::ExcludeDiscord,
            None,
        );
        let audio_incl_all_item = CheckMenuItem::new(
            "Include All Audio (Party / Friends)",
            true,
            cfg.audio_mode == AudioMode::IncludeAll,
            None,
        );
        let audio_game_only_item = CheckMenuItem::new(
            "Active Game Audio Only",
            true,
            cfg.audio_mode == AudioMode::GameOnly,
            None,
        );
        let audio_video_only_item = CheckMenuItem::new(
            "Video Only (Audio Off)",
            true,
            cfg.audio_mode == AudioMode::VideoOnly,
            None,
        );
        let mic_enable_item = CheckMenuItem::new(
            "Enable Microphone Mixing (Resets replay)",
            cfg.audio_mode.has_audio(),
            cfg.mic_enabled,
            None,
        );
        let mic_mute_item = CheckMenuItem::new(
            "Mute Microphone Live",
            cfg.audio_mode.has_audio() && cfg.mic_enabled,
            cfg.mic_muted,
            None,
        );
        audio_submenu.append(&audio_excl_discord_item)?;
        audio_submenu.append(&audio_incl_all_item)?;
        audio_submenu.append(&audio_game_only_item)?;
        audio_submenu.append(&audio_video_only_item)?;
        audio_submenu.append(&PredefinedMenuItem::separator())?;
        audio_submenu.append(&mic_enable_item)?;
        audio_submenu.append(&mic_mute_item)?;

        let open_settings_item = MenuItem::new("Settings...", true, None);
        let open_folder_item = MenuItem::new("Open Clips Folder", true, None);
        let open_config_item = MenuItem::new("Open config.toml", true, None);
        let reload_config_item = MenuItem::new("Reload config.toml", true, None);
        let quit_item = MenuItem::new("Quit FlashClip", true, None);

        menu.append(&status_line_item)?;
        menu.append(&memory_line_item)?;
        menu.append(&audio_line_item)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quick_save_item)?;
        menu.append(&full_save_item)?;
        menu.append(&record_toggle_item)?;
        menu.append(&trim_clip_item)?;
        menu.append(&copy_last_item)?;
        menu.append(&pause_item)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&display_submenu)?;
        menu.append(&quality_submenu)?;
        menu.append(&buffer_submenu)?;
        menu.append(&quick_submenu)?;
        menu.append(&audio_submenu)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&open_settings_item)?;
        menu.append(&open_folder_item)?;
        menu.append(&open_config_item)?;
        menu.append(&reload_config_item)?;
        let diagnostics = MenuItem::new("Copy Redacted Diagnostics", true, None);
        menu.append(&diagnostics)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit_item)?;

        let id_quick_save = quick_save_item.id().clone();
        let id_full_save = full_save_item.id().clone();
        let id_record_toggle = record_toggle_item.id().clone();
        let id_trim_clip = trim_clip_item.id().clone();
        let id_copy_last = copy_last_item.id().clone();
        let id_pause = pause_item.id().clone();
        let id_mon_primary = mon_primary_item.id().clone();
        let id_mon_active_game = mon_active_game_item.id().clone();
        let id_pin_game = pin_game_item.id().clone();
        let id_clear_pin_game = clear_pin_game_item.id().clone();
        let id_refresh_displays = refresh_displays_item.id().clone();
        let id_preset_native = preset_native_item.id().clone();
        let id_preset_4k = preset_4k_item.id().clone();
        let id_preset_2k = preset_2k_item.id().clone();
        let id_preset_1080 = preset_1080_item.id().clone();
        let id_preset_720 = preset_720_item.id().clone();
        let id_fps_120 = fps_120_item.id().clone();
        let id_fps_60 = fps_60_item.id().clone();
        let id_fps_30 = fps_30_item.id().clone();
        let id_audio_excl = audio_excl_discord_item.id().clone();
        let id_audio_all = audio_incl_all_item.id().clone();
        let id_audio_game = audio_game_only_item.id().clone();
        let id_audio_none = audio_video_only_item.id().clone();
        let id_mic_enable = mic_enable_item.id().clone();
        let id_mic_mute = mic_mute_item.id().clone();
        let id_open_settings = open_settings_item.id().clone();
        let id_open_folder = open_folder_item.id().clone();
        let id_open_config = open_config_item.id().clone();
        let id_reload_config = reload_config_item.id().clone();
        let id_quit = quit_item.id().clone();

        // Start in honest Gray state until capture supervisor publishes `RuntimePhase::Ready`!
        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("FlashClip · Starting capture...")
            .with_icon(icon_gray.clone())
            .build()
            .context("Failed creating Windows system tray icon")?;

        Ok(Self {
            tray_icon,
            icon_green,
            icon_gray,
            icon_blue,
            icon_red_rec,
            badge_color: TrayBadgeColor::GrayInactive,
            record_hk_label: eff_rec_hk,
            status_line_item,
            memory_line_item,
            audio_line_item,
            quick_save_item,
            full_save_item,
            record_toggle_item,
            trim_clip_item,
            copy_last_item,
            pause_item,
            display_submenu,
            mon_primary_item,
            mon_active_game_item,
            pin_game_item,
            clear_pin_game_item,
            refresh_displays_item,
            dynamic_displays,
            preset_native_item,
            preset_4k_item,
            preset_2k_item,
            preset_1080_item,
            preset_720_item,
            fps_120_item,
            fps_60_item,
            fps_30_item,
            buf_items,
            quick_items,
            audio_excl_discord_item,
            audio_incl_all_item,
            audio_game_only_item,
            audio_video_only_item,
            mic_enable_item,
            mic_mute_item,
            id_quick_save,
            id_full_save,
            id_record_toggle,
            id_trim_clip,
            id_copy_last,
            id_diagnostics: diagnostics.id().clone(),
            id_pause,
            id_mon_primary,
            id_mon_active_game,
            id_pin_game,
            id_clear_pin_game,
            id_refresh_displays,
            id_preset_native,
            id_preset_4k,
            id_preset_2k,
            id_preset_1080,
            id_preset_720,
            id_fps_120,
            id_fps_60,
            id_fps_30,
            id_audio_excl,
            id_audio_all,
            id_audio_game,
            id_audio_none,
            id_mic_enable,
            id_mic_mute,
            id_open_settings,
            id_open_folder,
            id_open_config,
            id_reload_config,
            id_quit,
        })
    }

    fn format_quick_menu_label(effective_secs: u32, hk: &str) -> String {
        if hk.is_empty() {
            format!("Quick Discord Clip — Last {effective_secs}s (<9.5 MB + Copy)")
        } else {
            format!("Quick Discord Clip — Last {effective_secs}s (<9.5 MB + Copy) [{hk}]")
        }
    }

    fn format_full_menu_label(buf_secs: u32, hk: &str) -> String {
        let dur = format_mm_ss(buf_secs);
        if hk.is_empty() {
            format!("Save Full Replay — Up to {dur} (Master Quality)")
        } else {
            format!("Save Full Replay — Up to {dur} (Master Quality) [{hk}]")
        }
    }

    fn format_record_menu_label(recording_active: bool, rec_secs: u32, hk: &str) -> String {
        if recording_active {
            let dur = format_mm_ss(rec_secs);
            if hk.is_empty() {
                format!("● Stop Recording ({dur})")
            } else {
                format!("● Stop Recording ({dur}) [{hk}]")
            }
        } else if hk.is_empty() {
            "Start Recording (Direct to Disk)".to_string()
        } else {
            format!("Start Recording (Direct to Disk) [{hk}]")
        }
    }

    pub fn set_last_clip_available(&self, path_opt: Option<&Path>) {
        match path_opt {
            Some(p) => {
                let name = escape_win32_menu_text(
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("last_discord.mp4"),
                );
                self.copy_last_item
                    .set_text(format!("Copy Last Discord Clip ({name})"));
                self.copy_last_item.set_enabled(true);
            }
            None => {
                self.copy_last_item.set_text("Copy Last Discord Clip");
                self.copy_last_item.set_enabled(false);
            }
        }
    }

    /// Rebuilds the dynamic monitor items inside `display_submenu` whenever `WM_DISPLAYCHANGE` or `RefreshDisplays` fires.
    pub fn sync_display_list(&mut self, displays: &[DisplayCandidate], cfg: &FlashClipConfig) {
        for old in self.dynamic_displays.drain(..) {
            let _ = self.display_submenu.remove(&old.item);
        }
        let _ = self.display_submenu.remove(&self.refresh_displays_item);

        for d in displays {
            let key = display_selection_key(d);
            let checked = cfg.monitor_mode == MonitorMode::Specific
                && !cfg.monitor_device_path.is_empty()
                && cfg.monitor_device_path.eq_ignore_ascii_case(&key);
            let item = CheckMenuItem::new(
                escape_win32_menu_text(&d.display_label()),
                true,
                checked,
                None,
            );
            if self.display_submenu.append(&item).is_ok() {
                self.dynamic_displays.push(DynamicDisplayEntry {
                    id: item.id().clone(),
                    key,
                    item,
                });
            }
        }
        let _ = self.display_submenu.append(&self.refresh_displays_item);
    }

    pub fn sync_config_checks(
        &mut self,
        cfg: &FlashClipConfig,
        quick_hk_label: &str,
        full_hk_label: &str,
        record_hk_label: &str,
    ) {
        let eff_quick_hk = resolve_menu_hotkey_label(quick_hk_label, &cfg.quick_hotkey, "");
        let eff_full_hk =
            resolve_menu_hotkey_label(full_hk_label, &cfg.full_hotkey, &cfg.full_alias_hotkey);
        let eff_rec_hk = resolve_menu_hotkey_label(record_hk_label, &cfg.record_hotkey, "");

        let recording_now = self.badge_color == TrayBadgeColor::RedRecording;
        self.record_hk_label = eff_rec_hk;
        self.quick_save_item.set_text(Self::format_quick_menu_label(
            cfg.effective_quick_seconds(),
            &eff_quick_hk,
        ));
        self.full_save_item.set_text(Self::format_full_menu_label(
            cfg.buffer_seconds,
            &eff_full_hk,
        ));
        if !recording_now {
            self.record_toggle_item
                .set_text(Self::format_record_menu_label(
                    false,
                    0,
                    &self.record_hk_label,
                ));
        }

        self.mon_primary_item
            .set_checked(cfg.monitor_mode == MonitorMode::Primary);
        self.mon_active_game_item
            .set_checked(cfg.monitor_mode == MonitorMode::ActiveGame);
        for d in &self.dynamic_displays {
            let checked = cfg.monitor_mode == MonitorMode::Specific
                && !cfg.monitor_device_path.is_empty()
                && cfg.monitor_device_path.eq_ignore_ascii_case(&d.key);
            d.item.set_checked(checked);
        }

        self.preset_native_item
            .set_checked(cfg.output_preset == OutputPreset::Native);
        self.preset_4k_item
            .set_checked(cfg.output_preset == OutputPreset::Uhd2160p);
        self.preset_2k_item
            .set_checked(cfg.output_preset == OutputPreset::Qhd1440p);
        self.preset_1080_item.set_checked(matches!(
            cfg.output_preset,
            OutputPreset::Fhd1080p | OutputPreset::Fit1080p
        ));
        self.preset_720_item.set_checked(matches!(
            cfg.output_preset,
            OutputPreset::Hd720p | OutputPreset::Fit720p
        ));
        self.fps_120_item.set_checked(cfg.fps == 120);
        self.fps_60_item.set_checked(cfg.fps == 60);
        self.fps_30_item.set_checked(cfg.fps == 30);

        for (secs, item, _) in &self.buf_items {
            item.set_checked(cfg.buffer_seconds == *secs);
        }
        for (secs, item, _) in &self.quick_items {
            item.set_checked(cfg.quick_seconds == *secs);
        }

        self.audio_excl_discord_item
            .set_checked(cfg.audio_mode == AudioMode::ExcludeDiscord);
        self.audio_incl_all_item
            .set_checked(cfg.audio_mode == AudioMode::IncludeAll);
        self.audio_game_only_item
            .set_checked(cfg.audio_mode == AudioMode::GameOnly);
        self.audio_video_only_item
            .set_checked(cfg.audio_mode == AudioMode::VideoOnly);
        self.mic_enable_item.set_enabled(cfg.audio_mode.has_audio());
        self.mic_enable_item
            .set_checked(cfg.audio_mode.has_audio() && cfg.mic_enabled);
        self.mic_mute_item
            .set_enabled(cfg.audio_mode.has_audio() && cfg.mic_enabled);
        self.mic_mute_item.set_checked(cfg.mic_muted);
        let _ = &self.trim_clip_item;
    }

    /// Refreshes badge color, concise tooltip, and detailed status menu lines from a `RuntimeStatusSnapshot`.
    pub fn apply_runtime_status(
        &mut self,
        snap: &RuntimeStatusSnapshot,
        notice_override: Option<&str>,
    ) {
        let desired_color = if snap.recording_active {
            TrayBadgeColor::RedRecording
        } else if snap.saving_active {
            TrayBadgeColor::BlueSaving
        } else if matches!(snap.phase, RuntimePhase::Ready) {
            TrayBadgeColor::GreenReady
        } else {
            TrayBadgeColor::GrayInactive
        };

        if self.badge_color != desired_color {
            self.badge_color = desired_color;
            let icon = match desired_color {
                TrayBadgeColor::GreenReady => self.icon_green.clone(),
                TrayBadgeColor::GrayInactive => self.icon_gray.clone(),
                TrayBadgeColor::BlueSaving => self.icon_blue.clone(),
                TrayBadgeColor::RedRecording => self.icon_red_rec.clone(),
            };
            let _ = self.tray_icon.set_icon(Some(icon));
        }

        self.record_toggle_item
            .set_text(Self::format_record_menu_label(
                snap.recording_active,
                snap.recording_secs,
                &self.record_hk_label,
            ));

        let is_manual_paused = matches!(
            snap.phase,
            RuntimePhase::Paused(crate::runtime::PauseReason::Manual)
        );
        self.pause_item.set_text(if is_manual_paused {
            "Resume Buffering"
        } else {
            "Pause Buffering"
        });

        if let Some(ref pinned) = snap.pinned_game_stem {
            let clean_pin = escape_win32_menu_text(pinned);
            self.pin_game_item
                .set_text(format!("Pinned Game: {clean_pin} (Click to re-pin)"));
            self.clear_pin_game_item.set_enabled(true);
        } else {
            self.pin_game_item
                .set_text("Use Current / Last Focused Game");
            self.clear_pin_game_item.set_enabled(false);
        }

        let phase_text = format_tray_phase_status_text(snap);

        let clamp_tag = snap
            .fps_clamp_notice
            .as_deref()
            .map(|c| format!(" · {c}"))
            .unwrap_or_default();

        let status_line = if snap.recording_active {
            let rec_mm_ss = format_mm_ss(snap.recording_secs);
            if let Some(note) = notice_override {
                format!("● Recording ({rec_mm_ss}) · {note} · {phase_text}{clamp_tag}")
            } else {
                format!("● Recording ({rec_mm_ss}) · {phase_text}{clamp_tag}")
            }
        } else if snap.saving_active {
            format!("Saving clip... · {phase_text}{clamp_tag}")
        } else if let Some(note) = notice_override {
            format!("{note} · {phase_text}{clamp_tag}")
        } else {
            format!("Status: {phase_text}{clamp_tag}")
        };
        self.status_line_item
            .set_text(escape_win32_menu_text(&status_line));

        let cur_secs = snap.buffered_secs.round().max(0.0) as u32;
        let used_mib = snap.charged_bytes / MIB;
        let mem_line = if let Some(ref shortfall) = snap.shortfall_notice {
            format!(
                "Replay: {} buffered ({shortfall} · {used_mib}/{} MiB)",
                format_mm_ss(cur_secs),
                snap.ceiling_mib
            )
        } else {
            format!(
                "Replay: {} / {} ({used_mib} / {} MiB RAM)",
                format_mm_ss(cur_secs),
                format_mm_ss(snap.requested_secs),
                snap.planned_mib
            )
        };
        self.memory_line_item.set_text(mem_line);

        let audio_line = format!(
            "Audio: {} · {}",
            snap.audio_route.short_label(),
            snap.mic_status.short_label()
        );
        self.audio_line_item.set_text(audio_line);

        // Keep Win32 tray tooltip concise (<= 120 chars) alongside text state:
        let short_state = if snap.saving_active {
            "Saving..."
        } else {
            match &snap.phase {
                RuntimePhase::Ready => "Ready",
                RuntimePhase::Warming | RuntimePhase::Starting => "Warming",
                RuntimePhase::Paused(_) => "Paused",
                RuntimePhase::WaitingForDisplay(_) => "Waiting",
                RuntimePhase::Recovering { .. } => "Recovering",
                RuntimePhase::Faulted(_) => "Faulted",
                RuntimePhase::Stopping => "Stopping",
            }
        };
        let mut tooltip = if snap.recording_active {
            let rec_mm_ss = format_mm_ss(snap.recording_secs);
            if snap.output_width > 0 {
                format!(
                    "FlashClip — Recording ({rec_mm_ss}) · {}×{} {}fps · {}",
                    snap.output_width,
                    snap.output_height,
                    snap.target_fps,
                    snap.audio_route.short_label()
                )
            } else {
                format!("FlashClip — Recording ({rec_mm_ss})")
            }
        } else if snap.output_width > 0 {
            format!(
                "FlashClip · {short_state} · {}×{} {}fps · {}/{} · {} · {}",
                snap.output_width,
                snap.output_height,
                snap.target_fps,
                format_mm_ss(cur_secs),
                format_mm_ss(snap.requested_secs),
                snap.audio_route.short_label(),
                snap.mic_status.short_label()
            )
        } else {
            format!("FlashClip · {phase_text}")
        };
        if tooltip.chars().count() > 120 {
            tooltip = tooltip.chars().take(120).collect();
        }
        let _ = self.tray_icon.set_tooltip(Some(tooltip));
    }

    pub fn map_menu_id(&self, id: &MenuId) -> Option<TrayCommand> {
        if *id == self.id_quick_save {
            return Some(TrayCommand::SaveQuickDiscord);
        }
        if *id == self.id_full_save {
            return Some(TrayCommand::SaveFullReplay);
        }
        if *id == self.id_record_toggle {
            return Some(TrayCommand::ToggleRecording);
        }
        if *id == self.id_trim_clip {
            return Some(TrayCommand::OpenTrimWindow);
        }
        if *id == self.id_diagnostics {
            return Some(TrayCommand::CopyDiagnostics);
        }
        if *id == self.id_copy_last {
            return Some(TrayCommand::CopyLastDiscordClip);
        }
        if *id == self.id_pause {
            return Some(TrayCommand::TogglePause);
        }
        if *id == self.id_mon_primary {
            return Some(TrayCommand::SelectMonitorPrimary);
        }
        if *id == self.id_mon_active_game {
            return Some(TrayCommand::SelectMonitorActiveGame);
        }
        if *id == self.id_pin_game {
            return Some(TrayCommand::PinCurrentGame);
        }
        if *id == self.id_clear_pin_game {
            return Some(TrayCommand::ClearPinnedGame);
        }
        if *id == self.id_refresh_displays {
            return Some(TrayCommand::RefreshDisplays);
        }
        for d in &self.dynamic_displays {
            if *id == d.id {
                return Some(TrayCommand::SelectSpecificDisplay(d.key.clone()));
            }
        }
        if *id == self.id_preset_native {
            return Some(TrayCommand::SetOutputPreset(OutputPreset::Native));
        }
        if *id == self.id_preset_4k {
            return Some(TrayCommand::SetOutputPreset(OutputPreset::Uhd2160p));
        }
        if *id == self.id_preset_2k {
            return Some(TrayCommand::SetOutputPreset(OutputPreset::Qhd1440p));
        }
        if *id == self.id_preset_1080 {
            return Some(TrayCommand::SetOutputPreset(OutputPreset::Fhd1080p));
        }
        if *id == self.id_preset_720 {
            return Some(TrayCommand::SetOutputPreset(OutputPreset::Hd720p));
        }
        if *id == self.id_fps_120 {
            return Some(TrayCommand::SetFps(120));
        }
        if *id == self.id_fps_60 {
            return Some(TrayCommand::SetFps(60));
        }
        if *id == self.id_fps_30 {
            return Some(TrayCommand::SetFps(30));
        }
        for (secs, _, bid) in &self.buf_items {
            if *id == *bid {
                return Some(TrayCommand::SetBufferSeconds(*secs));
            }
        }
        for (secs, _, qid) in &self.quick_items {
            if *id == *qid {
                return Some(TrayCommand::SetQuickSeconds(*secs));
            }
        }
        if *id == self.id_audio_excl {
            return Some(TrayCommand::SetAudioMode(AudioMode::ExcludeDiscord));
        }
        if *id == self.id_audio_all {
            return Some(TrayCommand::SetAudioMode(AudioMode::IncludeAll));
        }
        if *id == self.id_audio_game {
            return Some(TrayCommand::SetAudioMode(AudioMode::GameOnly));
        }
        if *id == self.id_audio_none {
            return Some(TrayCommand::SetAudioMode(AudioMode::VideoOnly));
        }
        if *id == self.id_mic_enable {
            return Some(TrayCommand::ToggleMicEnabled);
        }
        if *id == self.id_mic_mute {
            return Some(TrayCommand::ToggleMicMuted);
        }
        if *id == self.id_open_settings {
            return Some(TrayCommand::OpenSettingsWindow);
        }
        if *id == self.id_open_folder {
            return Some(TrayCommand::OpenClipsFolder);
        }
        if *id == self.id_open_config {
            return Some(TrayCommand::OpenConfigFile);
        }
        if *id == self.id_reload_config {
            return Some(TrayCommand::ReloadConfig);
        }
        if *id == self.id_quit {
            return Some(TrayCommand::Quit);
        }
        None
    }
}
