use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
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
    SuppressedByPrivacy {
        expected_privacy_revision: u64,
        actual_privacy_revision: u64,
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

#[inline]
fn check_live_privacy_guard(
    privacy_guard: Option<&(u64, Arc<AtomicU64>)>,
) -> std::result::Result<(), ClipboardCopyOutcome> {
    if let Some((expected_rev, live_rev)) = privacy_guard {
        let actual_rev = live_rev.load(Ordering::SeqCst);
        if *expected_rev == 0 || actual_rev != *expected_rev {
            return Err(ClipboardCopyOutcome::SuppressedByPrivacy {
                expected_privacy_revision: *expected_rev,
                actual_privacy_revision: actual_rev,
            });
        }
    }
    Ok(())
}

static LIVE_CLIPBOARD_HGLOBAL_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Returns the number of currently owned (not yet freed or transferred to OS clipboard) `HGLOBAL` allocations.
#[inline]
pub fn live_clipboard_hglobal_count() -> usize {
    LIVE_CLIPBOARD_HGLOBAL_COUNT.load(Ordering::Acquire)
}

struct OwnedHGlobal(Option<HGLOBAL>);

impl OwnedHGlobal {
    #[inline]
    fn new(h: HGLOBAL) -> Self {
        LIVE_CLIPBOARD_HGLOBAL_COUNT.fetch_add(1, Ordering::AcqRel);
        Self(Some(h))
    }

    #[inline]
    fn raw(&self) -> HGLOBAL {
        self.0.expect("OwnedHGlobal still armed")
    }

    #[inline]
    fn disarm(&mut self) {
        if self.0.take().is_some() {
            LIVE_CLIPBOARD_HGLOBAL_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for OwnedHGlobal {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            LIVE_CLIPBOARD_HGLOBAL_COUNT.fetch_sub(1, Ordering::AcqRel);
            unsafe {
                let _ = GlobalFree(Some(h));
            }
        }
    }
}

/// Explicit tray action. Only the allow-listed report can be copied here.
pub fn copy_diagnostics(owner: HWND, status: &crate::runtime::RuntimeStatusSnapshot) -> Result<()> {
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    if owner.0.is_null() {
        bail!("Missing clipboard owner");
    }
    let sequence = capture_clipboard_sequence();
    let data: Vec<u16> = crate::diagnostics::report(Some(status))
        .replace('\n', "\r\n")
        .encode_utf16()
        .chain([0])
        .collect();
    unsafe {
        let mut memory =
            OwnedHGlobal::new(GlobalAlloc(GMEM_MOVEABLE, data.len() * size_of::<u16>())?);
        let dst = GlobalLock(memory.raw()).cast::<u16>();
        if dst.is_null() {
            bail!("Cannot lock clipboard allocation");
        }
        ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        let _ = GlobalUnlock(memory.raw());
        open_clipboard_with_retry(Some(owner))?;
        let _close = ClipboardCloseGuard;
        if sequence == 0 || capture_clipboard_sequence() != sequence {
            bail!("Clipboard changed");
        }
        EmptyClipboard()?;
        SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(memory.raw().0)))?;
        memory.disarm();
    }
    Ok(())
}

struct ClipboardCloseGuard;

impl Drop for ClipboardCloseGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Prepares the Unicode `DROPFILES` buffer and writes `CF_HDROP` while enforcing `Ordering::SeqCst`
/// `privacy_revision` checks at all three TOCTOU race boundaries:
/// 1. Before EVERY `OpenClipboard` retry attempt.
/// 2. Immediately AFTER `OpenClipboard` succeeds and BEFORE `EmptyClipboard` / `SetClipboardData`.
/// 3. Immediately AFTER `SetClipboardData` and BEFORE `CloseClipboard` (calling `EmptyClipboard()` while still
///    holding the OS clipboard lock to revoke the write before any process can read it if `privacy_revision` changed).
pub fn copy_file_to_clipboard_guarded(
    owner_hwnd: Option<HWND>,
    path: &Path,
    expected_seq: Option<u32>,
    privacy_guard: Option<(u64, Arc<AtomicU64>)>,
) -> Result<ClipboardCopyOutcome> {
    copy_file_to_clipboard_guarded_with_hooks(
        owner_hwnd,
        path,
        expected_seq,
        privacy_guard,
        |_| {},
        || {},
        || {},
    )
}

/// Hookable core of `copy_file_to_clipboard_guarded` enabling deterministic regression testing at all 3 race points.
pub fn copy_file_to_clipboard_guarded_with_hooks<FBeforeOpen, FAfterOpen, FAfterSet>(
    owner_hwnd: Option<HWND>,
    path: &Path,
    expected_seq: Option<u32>,
    privacy_guard: Option<(u64, Arc<AtomicU64>)>,
    mut on_before_open_attempt: FBeforeOpen,
    mut on_after_open_before_set: FAfterOpen,
    mut on_after_set_before_close: FAfterSet,
) -> Result<ClipboardCopyOutcome>
where
    FBeforeOpen: FnMut(usize),
    FAfterOpen: FnMut(),
    FAfterSet: FnMut(),
{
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
        let hglobal_raw: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)
            .context("GlobalAlloc for CF_HDROP failed")?;
        let mut hglobal_guard = OwnedHGlobal::new(hglobal_raw);

        let locked_ptr = GlobalLock(hglobal_guard.raw());
        if locked_ptr.is_null() {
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
        let _ = GlobalUnlock(hglobal_guard.raw());

        // Race Point 1: Verify `live_privacy_revision == expected_privacy_revision` before EVERY `OpenClipboard` attempt!
        let hwnd_opt = owner_hwnd.filter(|h| !h.0.is_null());
        let mut opened = false;
        let mut last_open_err = None;
        for attempt in 0..10 {
            on_before_open_attempt(attempt);
            if let Err(suppressed) = check_live_privacy_guard(privacy_guard.as_ref()) {
                return Ok(suppressed);
            }
            match OpenClipboard(hwnd_opt) {
                Ok(()) => {
                    opened = true;
                    break;
                }
                Err(e) => {
                    last_open_err = Some(e);
                    thread::sleep(Duration::from_millis(12));
                }
            }
        }
        if !opened {
            return Err(anyhow!(
                "OpenClipboard failed after bounded retries: {:?}",
                last_open_err
            ));
        }
        let _close_guard = ClipboardCloseGuard;

        // Race Point 2: Re-verify `live_privacy_revision` immediately AFTER `OpenClipboard` succeeds and BEFORE
        // `EmptyClipboard` / `SetClipboardData` (aborting cleanly while preserving prior clipboard contents & freeing `HGLOBAL`)!
        on_after_open_before_set();
        if let Err(suppressed) = check_live_privacy_guard(privacy_guard.as_ref()) {
            return Ok(suppressed);
        }

        // Re-check clipboard sequence WHILE holding the open clipboard lock so a late export
        // never clobbers text/images the user copied while compression was running!
        if let Some(exp_seq) = expected_seq {
            let cur_seq = GetClipboardSequenceNumber();
            if exp_seq == 0 || cur_seq == 0 || cur_seq != exp_seq {
                return Ok(ClipboardCopyOutcome::SkippedSequenceChanged {
                    expected_seq: exp_seq,
                    actual_seq: cur_seq,
                });
            }
        }

        EmptyClipboard().context("EmptyClipboard failed")?;

        let raw_handle = HANDLE(hglobal_guard.raw().0);
        SetClipboardData(CF_HDROP.0 as u32, Some(raw_handle))
            .context("SetClipboardData(CF_HDROP) failed")?;
        // Ownership of `HGLOBAL` transferred to the OS clipboard on `SetClipboardData` success:
        hglobal_guard.disarm();

        // Race Point 3: Re-verify `live_privacy_revision` immediately AFTER `SetClipboardData` and BEFORE `CloseClipboard`
        // (while still holding the OS clipboard lock so no external process can observe the write):
        // if `privacy_revision` changed mid-write, immediately revoke via `EmptyClipboard()` before `CloseClipboard()`!
        on_after_set_before_close();
        if let Err(suppressed) = check_live_privacy_guard(privacy_guard.as_ref()) {
            let _ = EmptyClipboard();
            return Ok(suppressed);
        }

        Ok(ClipboardCopyOutcome::Copied)
    }
}

/// Sequence-guarded `CF_HDROP` copy helper without privacy revision gating (used for explicit user `Copy Last Clip`).
pub fn copy_file_to_clipboard_hdrop_guarded(
    owner_hwnd: Option<HWND>,
    path: &Path,
    expected_seq: Option<u32>,
) -> Result<ClipboardCopyOutcome> {
    copy_file_to_clipboard_guarded(owner_hwnd, path, expected_seq, None)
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
