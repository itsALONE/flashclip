use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows_core::{BOOL, PCWSTR};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardCopyOutcome {
    Copied,
    SkippedSequenceChanged {
        expected_seq: u32,
        actual_seq: u32,
    },
}

/// Captures the current Windows clipboard sequence number at hotkey/menu press time.
#[inline]
pub fn capture_clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Normalizes a Win32 path for `CF_HDROP` (`DROPFILES`), preserving UNC network paths properly:
/// - `\\?\UNC\server\share\clip.mp4` -> `\\server\share\clip.mp4`
/// - `\\?\C:\Users\...\clip.mp4`     -> `C:\Users\...\clip.mp4`
/// - `\\server\share\clip.mp4`       -> `\\server\share\clip.mp4`
pub fn normalize_win32_hdrop_path(path: &Path) -> PathBuf {
    let abs = if path.exists() {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
    } else {
        std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
    };

    normalize_verbatim_str(&abs.to_string_lossy())
}

pub fn normalize_verbatim_str(s: &str) -> PathBuf {
    if s.len() >= 8 && s[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", &s[8..]))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        PathBuf::from(s)
    }
}

fn open_clipboard_with_retry(owner_hwnd: Option<HWND>) -> Result<()> {
    let hwnd_opt = owner_hwnd.filter(|h| !h.0.is_null());
    let mut last_err = None;
    for _ in 0..10 {
        match unsafe { OpenClipboard(hwnd_opt) } {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                thread::sleep(Duration::from_millis(12));
            }
        }
    }
    Err(anyhow!(
        "OpenClipboard failed after bounded retries: {:?}",
        last_err
    ))
}

struct ClipboardCloseGuard;

impl Drop for ClipboardCloseGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Prepares the Unicode `DROPFILES` buffer, opens the clipboard with `owner_hwnd`, verifies that
/// `GetClipboardSequenceNumber()` has not changed since `expected_seq` (if supplied), and transfers `CF_HDROP` ownership.
pub fn copy_file_to_clipboard_hdrop_guarded(
    owner_hwnd: Option<HWND>,
    path: &Path,
    expected_seq: Option<u32>,
) -> Result<ClipboardCopyOutcome> {
    let clean_path = normalize_win32_hdrop_path(path);
    if !clean_path.exists() {
        bail!(
            "Cannot copy non-existent file to clipboard: {}",
            clean_path.display()
        );
    }

    let mut utf16_list: Vec<u16> = clean_path.as_os_str().encode_wide().collect();
    utf16_list.push(0);
    utf16_list.push(0);

    let header_bytes = std::mem::size_of::<DROPFILES>();
    let paths_bytes = utf16_list.len() * std::mem::size_of::<u16>();
    let total_bytes = header_bytes + paths_bytes;

    unsafe {
        let hglobal: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)
            .context("GlobalAlloc for CF_HDROP failed")?;

        let locked_ptr = GlobalLock(hglobal);
        if locked_ptr.is_null() {
            let _ = GlobalFree(Some(hglobal));
            bail!("GlobalLock returned null for CF_HDROP buffer");
        }

        let dropfiles = DROPFILES {
            pFiles: header_bytes as u32,
            pt: POINT { x: 0, y: 0 },
            fNC: BOOL(0),
            fWide: BOOL(1),
        };
        ptr::write_unaligned(locked_ptr as *mut DROPFILES, dropfiles);

        let dst_utf16 = (locked_ptr as *mut u8).add(header_bytes) as *mut u16;
        ptr::copy_nonoverlapping(utf16_list.as_ptr(), dst_utf16, utf16_list.len());
        let _ = GlobalUnlock(hglobal);

        if let Err(e) = open_clipboard_with_retry(owner_hwnd) {
            let _ = GlobalFree(Some(hglobal));
            return Err(e);
        }
        let _close_guard = ClipboardCloseGuard;

        // Re-check clipboard sequence WHILE holding the open clipboard lock so a late export
        // never clobbers text/images the user copied while compression was running!
        if let Some(exp_seq) = expected_seq {
            let cur_seq = GetClipboardSequenceNumber();
            if exp_seq == 0 || cur_seq == 0 || cur_seq != exp_seq {
                let _ = GlobalFree(Some(hglobal));
                return Ok(ClipboardCopyOutcome::SkippedSequenceChanged {
                    expected_seq: exp_seq,
                    actual_seq: cur_seq,
                });
            }
        }

        if let Err(e) = EmptyClipboard().context("EmptyClipboard failed") {
            let _ = GlobalFree(Some(hglobal));
            return Err(e);
        }

        if let Err(e) = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hglobal.0)))
            .context("SetClipboardData(CF_HDROP) failed")
        {
            // Ownership transfers ONLY when SetClipboardData succeeds.
            let _ = GlobalFree(Some(hglobal));
            return Err(e);
        }

        Ok(ClipboardCopyOutcome::Copied)
    }
}

/// Unconditional `CF_HDROP` copy helper (used for explicit "Copy Last Clip" user actions and `--test-clipboard`).
pub fn copy_file_to_clipboard_hdrop(path: &Path) -> Result<()> {
    let _ = copy_file_to_clipboard_hdrop_guarded(None, path, None)?;
    Ok(())
}

/// Reads back the current `CF_HDROP` file list from the Windows clipboard via `DragQueryFileW`.
pub fn read_clipboard_hdrop_files() -> Result<Vec<PathBuf>> {
    open_clipboard_with_retry(None)?;
    let _close_guard = ClipboardCloseGuard;

    unsafe {
        let handle = GetClipboardData(CF_HDROP.0 as u32)
            .context("Clipboard does not currently contain CF_HDROP data")?;
        if handle.0.is_null() {
            bail!("GetClipboardData(CF_HDROP) returned null handle");
        }

        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
        let mut files = Vec::with_capacity(count as usize);

        for idx in 0..count {
            let char_len = DragQueryFileW(hdrop, idx, None);
            if char_len == 0 {
                continue;
            }
            let mut buf = vec![0u16; (char_len + 1) as usize];
            let copied = DragQueryFileW(hdrop, idx, Some(&mut buf));
            if copied > 0 {
                files.push(PathBuf::from(String::from_utf16_lossy(
                    &buf[..copied as usize],
                )));
            }
        }
        Ok(files)
    }
}

fn confirmation_chime_wav() -> &'static [u8] {
    static WAV_BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    WAV_BYTES.get_or_init(|| {
        let sample_rate: u32 = 44_100;
        let duration_ms: usize = 130;
        let total_samples = (sample_rate as usize * duration_ms) / 1000;
        let split_sample = total_samples / 2;

        let mut pcm = Vec::with_capacity(total_samples);
        for i in 0..total_samples {
            let t = (i as f32) / (sample_rate as f32);
            let (freq, local_pos, seg_len) = if i < split_sample {
                (880.0_f32, i, split_sample)
            } else {
                (1318.51_f32, i - split_sample, total_samples - split_sample)
            };

            let norm = (local_pos as f32) / (seg_len.max(1) as f32);
            let attack = (norm * 8.0).min(1.0);
            let decay = (1.0 - norm).powf(1.6);
            let amp = 0.16 * attack * decay;

            let sample = (2.0 * std::f32::consts::PI * freq * t).sin() * amp;
            pcm.push((sample * 32767.0) as i16);
        }

        let data_bytes = (pcm.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for s in pcm {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        wav
    })
}

pub fn play_confirmation_chime() {
    let wav = confirmation_chime_wav();
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}
