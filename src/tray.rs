use anyhow::{Context, Result};
use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    /// Actively capturing & buffering to RAM (emerald green badge).
    Buffering,
    /// Replay capture paused (slate gray badge).
    Paused,
    /// Snapshotting RAM buffer, muxing MP4 & compressing <9.5 MB Discord MP4 (electric blue badge).
    Saving,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    SaveClipNow,
    TogglePause,
    SetBufferSeconds(u32),
    ToggleDiscordAutoCopy,
    OpenClipsFolder,
    OpenConfigFile,
    Quit,
}

pub struct FlashClipTray {
    tray_icon: TrayIcon,
    icon_green: Icon,
    icon_gray: Icon,
    icon_blue: Icon,
    status: TrayStatus,
    pause_item: MenuItem,
    buf_30_item: CheckMenuItem,
    buf_45_item: CheckMenuItem,
    buf_60_item: CheckMenuItem,
    discord_toggle_item: CheckMenuItem,
    id_save: MenuId,
    id_pause: MenuId,
    id_buf_30: MenuId,
    id_buf_45: MenuId,
    id_buf_60: MenuId,
    id_discord: MenuId,
    id_open_folder: MenuId,
    id_open_config: MenuId,
    id_quit: MenuId,
}

/// Renders a crisp anti-aliased 32x32 RGBA circular badge icon with a white lightning-flash glyph.
fn build_badge_icon(rgb: [u8; 3]) -> Result<Icon> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let center = 15.5_f32;
    let outer_r = 14.2_f32;
    let border_r = 12.6_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = (x as f32) - center;
            let dy = (y as f32) - center;
            let dist = (dx * dx + dy * dy).sqrt();

            if dist > outer_r + 0.8 {
                continue;
            }

            // Smooth anti-aliased outer edge
            let edge_alpha = ((outer_r + 0.8 - dist) / 1.1).clamp(0.0, 1.0);

            // Subtle bright rim + deep fill gradient
            let grad = ((1.0 - (dy / outer_r) * 0.18).clamp(0.78, 1.18)) as f32;
            let is_rim = dist >= border_r;

            let mut r = ((rgb[0] as f32) * grad).clamp(0.0, 255.0);
            let mut g = ((rgb[1] as f32) * grad).clamp(0.0, 255.0);
            let mut b = ((rgb[2] as f32) * grad).clamp(0.0, 255.0);

            if is_rim {
                r = (r * 1.15 + 22.0).min(255.0);
                g = (g * 1.15 + 22.0).min(255.0);
                b = (b * 1.15 + 22.0).min(255.0);
            }

            // Crisp stylized lightning bolt glyph inside the badge
            let nx = (x as f32) / 31.0;
            let ny = (y as f32) / 31.0;
            let upper_bolt = ny >= 0.22
                && ny <= 0.54
                && nx >= (0.52 - (ny - 0.22) * 0.55)
                && nx <= (0.66 - (ny - 0.22) * 0.25);
            let mid_bar = ny >= 0.46 && ny <= 0.55 && nx >= 0.34 && nx <= 0.66;
            let lower_bolt = ny >= 0.47
                && ny <= 0.78
                && nx >= (0.44 - (ny - 0.47) * 0.32)
                && nx <= (0.62 - (ny - 0.47) * 0.68);

            if upper_bolt || mid_bar || lower_bolt {
                r = 252.0;
                g = 254.0;
                b = 255.0;
            }

            let idx = (y * SIZE + x) * 4;
            rgba[idx] = r as u8;
            rgba[idx + 1] = g as u8;
            rgba[idx + 2] = b as u8;
            rgba[idx + 3] = (edge_alpha * 255.0) as u8;
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).context("Failed creating RGBA tray icon")
}

impl FlashClipTray {
    pub fn new(
        buffer_seconds: u32,
        discord_auto_compress: bool,
        hotkey_label: &str,
    ) -> Result<Self> {
        let icon_green = build_badge_icon([28, 198, 96])?;
        let icon_gray = build_badge_icon([118, 126, 138])?;
        let icon_blue = build_badge_icon([42, 138, 248])?;

        let menu = Menu::new();

        let save_item = MenuItem::new(format!("Save Clip Now ({hotkey_label})"), true, None);
        let pause_item = MenuItem::new("Pause Buffering", true, None);

        let buffer_submenu = Submenu::new("Buffer Length", true);
        let buf_30_item = CheckMenuItem::new("30 Seconds", true, buffer_seconds == 30, None);
        let buf_45_item = CheckMenuItem::new("45 Seconds", true, buffer_seconds == 45, None);
        let buf_60_item = CheckMenuItem::new("60 Seconds", true, buffer_seconds == 60, None);
        buffer_submenu.append(&buf_30_item)?;
        buffer_submenu.append(&buf_45_item)?;
        buffer_submenu.append(&buf_60_item)?;

        let discord_toggle_item = CheckMenuItem::new(
            "Discord <9.5 MB Auto-Copy",
            true,
            discord_auto_compress,
            None,
        );

        let open_folder_item = MenuItem::new("Open Clips Folder", true, None);
        let open_config_item = MenuItem::new("Open config.toml", true, None);
        let quit_item = MenuItem::new("Quit FlashClip", true, None);

        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();
        let sep3 = PredefinedMenuItem::separator();

        menu.append(&save_item)?;
        menu.append(&pause_item)?;
        menu.append(&sep1)?;
        menu.append(&buffer_submenu)?;
        menu.append(&discord_toggle_item)?;
        menu.append(&sep2)?;
        menu.append(&open_folder_item)?;
        menu.append(&open_config_item)?;
        menu.append(&sep3)?;
        menu.append(&quit_item)?;

        let id_save = save_item.id().clone();
        let id_pause = pause_item.id().clone();
        let id_buf_30 = buf_30_item.id().clone();
        let id_buf_45 = buf_45_item.id().clone();
        let id_buf_60 = buf_60_item.id().clone();
        let id_discord = discord_toggle_item.id().clone();
        let id_open_folder = open_folder_item.id().clone();
        let id_open_config = open_config_item.id().clone();
        let id_quit = quit_item.id().clone();

        let tooltip = format!("FlashClip — Buffering ({buffer_seconds}s RAM | {hotkey_label})");
        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(&tooltip)
            .with_icon(icon_green.clone())
            .build()
            .context("Failed creating Windows system tray icon")?;

        Ok(Self {
            tray_icon,
            icon_green,
            icon_gray,
            icon_blue,
            status: TrayStatus::Buffering,
            pause_item,
            buf_30_item,
            buf_45_item,
            buf_60_item,
            discord_toggle_item,
            id_save,
            id_pause,
            id_buf_30,
            id_buf_45,
            id_buf_60,
            id_discord,
            id_open_folder,
            id_open_config,
            id_quit,
        })
    }

    pub fn set_status(
        &mut self,
        status: TrayStatus,
        buffer_seconds: u32,
        hotkey_label: &str,
    ) {
        if self.status != status {
            self.status = status;
            let icon = match status {
                TrayStatus::Buffering => self.icon_green.clone(),
                TrayStatus::Paused => self.icon_gray.clone(),
                TrayStatus::Saving => self.icon_blue.clone(),
            };
            let _ = self.tray_icon.set_icon(Some(icon));
        }

        let tooltip = match status {
            TrayStatus::Buffering => {
                self.pause_item.set_text("Pause Buffering");
                format!("FlashClip — Buffering ({buffer_seconds}s RAM | {hotkey_label})")
            }
            TrayStatus::Paused => {
                self.pause_item.set_text("Resume Buffering");
                "FlashClip — Paused (0% GPU/Disk)".to_string()
            }
            TrayStatus::Saving => {
                "FlashClip — Saving & Compressing (<9.5 MB Discord MP4)...".to_string()
            }
        };
        let _ = self.tray_icon.set_tooltip(Some(tooltip));
    }

    pub fn update_buffer_checks(&self, secs: u32) {
        self.buf_30_item.set_checked(secs == 30);
        self.buf_45_item.set_checked(secs == 45);
        self.buf_60_item.set_checked(secs == 60);
    }

    pub fn update_discord_check(&self, checked: bool) {
        self.discord_toggle_item.set_checked(checked);
    }

    pub fn poll_menu_command(&self) -> Option<TrayCommand> {
        let Ok(event) = MenuEvent::receiver().try_recv() else {
            return None;
        };

        let id = event.id;
        if id == self.id_save {
            Some(TrayCommand::SaveClipNow)
        } else if id == self.id_pause {
            Some(TrayCommand::TogglePause)
        } else if id == self.id_buf_30 {
            Some(TrayCommand::SetBufferSeconds(30))
        } else if id == self.id_buf_45 {
            Some(TrayCommand::SetBufferSeconds(45))
        } else if id == self.id_buf_60 {
            Some(TrayCommand::SetBufferSeconds(60))
        } else if id == self.id_discord {
            Some(TrayCommand::ToggleDiscordAutoCopy)
        } else if id == self.id_open_folder {
            Some(TrayCommand::OpenClipsFolder)
        } else if id == self.id_open_config {
            Some(TrayCommand::OpenConfigFile)
        } else if id == self.id_quit {
            Some(TrayCommand::Quit)
        } else {
            None
        }
    }
}
