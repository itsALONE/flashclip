use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, HWND, MAX_PATH};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};
use windows_core::PWSTR;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FlashClipConfig {
    /// Ring buffer duration in seconds (30, 45, or 60 recommended).
    pub buffer_seconds: u32,
    /// Hard RAM cap in megabytes for encoded GOP packets in memory.
    pub max_ram_mb: usize,
    /// Capture frame rate (60 FPS default).
    pub fps: u32,
    /// Real-time hardware H.264 master recording bitrate in bits/sec.
    pub video_bitrate_bps: u32,
    /// Real-time AAC audio bitrate in bits/sec (96000, 128000, 160000, or 192000).
    pub audio_bitrate_bps: u32,
    /// Primary global clip hotkey (e.g. "F8" or "Alt+F10").
    pub hotkey: String,
    /// Optional secondary global clip hotkey (e.g. "Alt+F10"). Empty string disables.
    pub secondary_hotkey: String,
    /// Automatically transcode a <9.5 MB Discord-ready MP4 and copy it as CF_HDROP.
    pub discord_auto_compress: bool,
    /// Play subtle confirmation chime when clip finishes copying to clipboard.
    pub play_sound: bool,
    /// Include mouse cursor in screen capture.
    pub capture_cursor: bool,
    /// Use Windows 11 Process Loopback to exclude Discord voice chat when Discord is running.
    pub exclude_discord_audio: bool,
    /// Base directory for saved clips (%USERPROFILE%\Videos\FlashClip by default).
    pub output_dir: PathBuf,
}

impl Default for FlashClipConfig {
    fn default() -> Self {
        let base_videos = dirs::video_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("FlashClip");

        Self {
            buffer_seconds: 45,
            max_ram_mb: 90,
            fps: 60,
            video_bitrate_bps: 14_000_000,
            audio_bitrate_bps: 160_000,
            hotkey: "F8".to_string(),
            secondary_hotkey: "Alt+F10".to_string(),
            discord_auto_compress: true,
            play_sound: true,
            capture_cursor: true,
            exclude_discord_audio: true,
            output_dir: base_videos,
        }
}
}

impl FlashClipConfig {
    pub fn config_path() -> PathBuf {
        // Prefer local portable config.toml next to executable if already created by user,
        // otherwise %APPDATA%\FlashClip\config.toml.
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

    pub fn load_or_create() -> Result<(Self, PathBuf)> {
        let path = Self::config_path();
        Self::load_or_create_at(&path)
    }

    pub fn load_or_create_at(path: &Path) -> Result<(Self, PathBuf)> {
        if path.exists() {
            let raw = fs::read_to_string(path)
                .with_context(|| format!("Failed reading config at {}", path.display()))?;
            let mut cfg: Self = toml::from_str(&raw)
                .with_context(|| format!("Failed parsing TOML at {}", path.display()))?;
            cfg.sanitize_in_place();
            Ok((cfg, path.to_path_buf()))
        } else {
            let mut cfg = Self::default();
            cfg.sanitize_in_place();
            cfg.save_to(path)?;
            Ok((cfg, path.to_path_buf()))
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed creating config dir {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).context("Failed serializing FlashClipConfig")?;
        let header = "# FlashClip Configuration (Pure-Rust Windows 11 Instant Replay)\n\
                      # Hotkeys support F1..F24 and modifiers Ctrl+, Alt+, Shift+, Win+ (e.g. \"F8\", \"Alt+F10\").\n\n";
        fs::write(path, format!("{header}{body}"))
            .with_context(|| format!("Failed writing config to {}", path.display()))?;
        Ok(())
    }

    pub fn sanitize_in_place(&mut self) {
        self.buffer_seconds = self.buffer_seconds.clamp(5, 120);
        self.max_ram_mb = self.max_ram_mb.clamp(16, 512);
        self.fps = self.fps.clamp(15, 120);
        self.video_bitrate_bps = self.video_bitrate_bps.clamp(1_000_000, 50_000_000);
        self.audio_bitrate_bps = match self.audio_bitrate_bps {
            0..=112_000 => 96_000,
            112_001..=144_000 => 128_000,
            144_001..=176_000 => 160_000,
            _ => 192_000,
        };
    }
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
        0x70 + (f_num - 1) // VK_F1 = 0x70 .. VK_F24 = 0x87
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

    Ok(ParsedHotkey {
        modifiers,
        vk: VIRTUAL_KEY(vk_code),
    })
}

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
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

/// Sanitizes an arbitrary process executable name or window title into a clean, safe Windows folder name.
pub fn sanitize_game_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Desktop".to_string();
    }

    // Strip directory components ONLY when `trimmed` looks like a filesystem path
    // (drive path `C:\...`, UNC `\\...`, or `.exe` path), preserving `/` in window titles!
    let bytes = trimmed.as_bytes();
    let looks_like_drive_path = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let looks_like_unc_path = trimmed.starts_with(r"\\");
    let ends_with_exe =
        trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".exe");

    let file_part = if looks_like_drive_path || looks_like_unc_path || ends_with_exe {
        trimmed
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(trimmed)
            .trim()
    } else {
        trimmed
    };

    // Case-insensitive strip of ".exe" suffix.
    let stem = if file_part.len() > 4 && file_part[file_part.len() - 4..].eq_ignore_ascii_case(".exe")
    {
        &file_part[..file_part.len() - 4]
    } else {
        file_part
    };

    let lower_stem = stem.trim().to_ascii_lowercase();
    if lower_stem.is_empty() || DESKTOP_SHELL_PROCESSES.contains(&lower_stem.as_str()) {
        return "Desktop".to_string();
    }

    // Replace illegal Win32 filename characters and ASCII control characters.
    let mut cleaned = String::with_capacity(stem.len());
    let mut prev_space = false;
    for ch in stem.chars() {
        let illegal = matches!(
            ch,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
        ) || ch.is_control();
        if illegal || ch.is_whitespace() {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push('_');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }

    // Trim trailing/leading dots, spaces, and underscores (Windows forbids trailing dots/spaces).
    let cleaned = cleaned
        .trim_matches(|c: char| c == '.' || c == ' ' || c == '_')
        .to_string();

    if cleaned.is_empty() {
        return "Desktop".to_string();
    }

    // Cap length at 64 chars on a valid UTF-8 boundary.
    let mut truncated = String::new();
    for ch in cleaned.chars().take(64) {
        truncated.push(ch);
    }
    let truncated = truncated
        .trim_end_matches(|c: char| c == '.' || c == ' ' || c == '_')
        .to_string();

    if truncated.is_empty() {
        return "Desktop".to_string();
    }

    // Guard against DOS reserved device names (case-insensitive, with or without extension).
    let base_before_dot = truncated.split('.').next().unwrap_or(&truncated);
    if WINDOWS_RESERVED_NAMES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(base_before_dot))
    {
        return format!("{truncated}_Game");
    }

    truncated
}

/// Queries the active foreground Win32 window's process name (and PID) to organize clips by game.
pub fn detect_foreground_game_and_pid() -> (String, Option<u32>) {
    unsafe {
        let hwnd: HWND = GetForegroundWindow();
        if hwnd.0.is_null() {
            return ("Desktop".to_string(), None);
        }

        let mut pid: u32 = 0;
        let _tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return ("Desktop".to_string(), None);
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
                let name = sanitize_game_name(&exe_path);
                if name != "Desktop" {
                    return (name, Some(pid));
                }
            }
        }

        // Fallback to window title if process image query wasn't informative.
        let mut title_buf = [0u16; 256];
        let copied = GetWindowTextW(hwnd, &mut title_buf);
        if copied > 0 {
            let title = String::from_utf16_lossy(&title_buf[..copied as usize]);
            let sanitized = sanitize_game_name(&title);
            return (sanitized, Some(pid));
        }

        ("Desktop".to_string(), Some(pid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_game_name_standard_executables() {
        assert_eq!(
            sanitize_game_name(r"C:\Program Files (x86)\Steam\steamapps\common\Elden Ring\Game\eldenring.exe"),
            "eldenring"
        );
        assert_eq!(sanitize_game_name("Counter-Strike 2.EXE"), "Counter-Strike_2");
        assert_eq!(sanitize_game_name(" Helldivers2.exe "), "Helldivers2");
    }

    #[test]
    fn test_sanitize_game_name_illegal_chars_and_trailing_dots() {
        assert_eq!(
            sanitize_game_name("Cyberpunk: 2077 / <Phantom>*?|\"Liberty\"... "),
            "Cyberpunk_2077_Phantom_Liberty"
        );
        assert_eq!(sanitize_game_name("...:::???***..."), "Desktop");
    }

    #[test]
    fn test_sanitize_game_name_reserved_dos_names_and_shell() {
        assert_eq!(sanitize_game_name("CON.exe"), "CON_Game");
        assert_eq!(sanitize_game_name("nul"), "nul_Game");
        assert_eq!(sanitize_game_name("LPT1.remastered"), "LPT1.remastered_Game");
        assert_eq!(sanitize_game_name(r"C:\Windows\explorer.exe"), "Desktop");
        assert_eq!(sanitize_game_name(""), "Desktop");
    }

    #[test]
    fn test_parse_hotkeys() {
        let f8 = parse_hotkey("F8").unwrap();
        assert_eq!(f8.vk, VIRTUAL_KEY(0x77));
        assert_eq!(f8.modifiers, MOD_NOREPEAT);

        let alt_f10 = parse_hotkey("Alt + F10").unwrap();
        assert_eq!(alt_f10.vk, VIRTUAL_KEY(0x79));
        assert_eq!(alt_f10.modifiers, MOD_NOREPEAT | MOD_ALT);

        let combo = parse_hotkey("Ctrl+Shift+R").unwrap();
        assert_eq!(combo.vk, VIRTUAL_KEY(b'R' as u16));
        assert_eq!(combo.modifiers, MOD_NOREPEAT | MOD_CONTROL | MOD_SHIFT);

        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("Alt+").is_err());
    }
}
