use std::path::Path;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, GetLastError, SetLastError,
    WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_core::{HSTRING, PCWSTR};

use crate::config::normalize_process_exe_stem;
use crate::runtime::OwnedHandle;

/// Standard per-user Windows Run registry subkey (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).
pub const WINDOWS_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Registry value name owned by FlashClip inside the `Run` key.
pub const FLASHCLIP_RUN_VALUE_NAME: &str = "FlashClip";
/// Default executable stem used to verify registry value ownership before overwriting or removing.
pub const FLASHCLIP_EXE_STEM: &str = "flashclip";
/// Session-local named mutex enforcing one tray instance per Windows desktop session.
pub const DEFAULT_SINGLE_INSTANCE_MUTEX: &str = r"Local\FlashClip_SessionInstance_v2";
/// Maximum allowed UTF-16 command length for `HKCU\...\Run` value (including `--tray` argument).
pub const MAX_RUN_COMMAND_UTF16_LEN: usize = 2047;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryRunEntry {
    Missing,
    OwnedString(String),
    ForeignString(String),
    ForeignNonString(REG_VALUE_TYPE),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupSyncOutcome {
    /// Wrote or updated `"\"<exe>\" --tray"` (including moved portable EXE path updates) and verified via read-back.
    EnabledVerified {
        command: String,
        updated_moved_exe: bool,
    },
    /// Registry already contained the exact expected command for the current EXE path.
    AlreadyUpToDate { command: String },
    /// Startup disabled and no registry entry existed.
    DisabledNotPresent,
    /// Startup disabled and removed FlashClip's owned registry value.
    RemovedOwnedValue,
    /// A registry value with the same name exists, but points to a non-FlashClip executable; left untouched for safety.
    SkippedForeignValue { existing: String },
}

/// Formats and validates the quoted per-user startup command (`"\"C:\path with spaces\flashclip.exe\" --tray"`).
pub fn format_startup_run_command(exe_path: &Path) -> Result<String> {
    if !exe_path.is_absolute() {
        bail!(
            "Startup executable path must be absolute: {}",
            exe_path.display()
        );
    }
    let raw = exe_path
        .to_str()
        .context("Startup executable path contains invalid UTF-8")?
        .trim();
    if raw.is_empty() {
        bail!("Startup executable path cannot be empty");
    }
    if raw.contains('"') || raw.contains('\0') {
        bail!("Startup executable path contains disallowed quote or NUL character");
    }

    let command = format!("\"{raw}\" --tray");
    let utf16_len = command.encode_utf16().count();
    if utf16_len > MAX_RUN_COMMAND_UTF16_LEN {
        bail!(
            "Startup command length ({utf16_len} UTF-16 units) exceeds safe registry limit ({MAX_RUN_COMMAND_UTF16_LEN})"
        );
    }
    Ok(command)
}

/// Extracts the leading executable path token from a Windows `Run` command line (handling quoted paths with spaces).
pub fn extract_command_exe_token(command_line: &str) -> Option<&str> {
    let trimmed = command_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end_quote = rest.find('"')?;
        let token = rest[..end_quote].trim();
        if token.is_empty() { None } else { Some(token) }
    } else {
        let token = trimmed.split_whitespace().next()?.trim();
        if token.is_empty() { None } else { Some(token) }
    }
}

/// Verifies whether an existing `Run` registry value belongs to `expected_exe_stem` (e.g. `"flashclip"`).
/// Prevents deleting or clobbering a foreign application's registry value while recognizing moved portable `flashclip.exe` paths!
pub fn is_owned_startup_command(raw_value: &str, expected_exe_stem: &str) -> bool {
    let Some(exe_token) = extract_command_exe_token(raw_value) else {
        return false;
    };
    let basename = exe_token
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_token)
        .trim();
    let bytes = basename.as_bytes();
    if bytes.len() < 5 || !bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        return false;
    }
    let stem = normalize_process_exe_stem(basename);
    !stem.is_empty() && stem.eq_ignore_ascii_case(expected_exe_stem.trim())
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Inspects `HKCU\<subkey_path>\<value_name>` with strict `REG_VALUE_TYPE` checking:
/// - Any non-`REG_SZ` value (`REG_DWORD`, `REG_BINARY`, `REG_EXPAND_SZ`, `REG_MULTI_SZ`, etc.) is classified
///   strictly as `RegistryRunEntry::ForeignNonString(val_type)` and NEVER coerced to an empty string!
/// - Only a `REG_SZ` value matching `is_owned_startup_command(..., expected_exe_stem)` is classified as `OwnedString`.
pub fn inspect_hkcu_run_entry(
    subkey_path: &str,
    value_name: &str,
    expected_exe_stem: &str,
) -> Result<RegistryRunEntry> {
    unsafe {
        let subkey_h = HSTRING::from(subkey_path);
        let mut hkey = HKEY::default();
        let open_rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &subkey_h,
            Some(0),
            KEY_QUERY_VALUE | KEY_READ,
            &mut hkey,
        );
        if open_rc == ERROR_FILE_NOT_FOUND {
            return Ok(RegistryRunEntry::Missing);
        }
        if open_rc != ERROR_SUCCESS {
            bail!(
                "RegOpenKeyExW failed for HKCU\\{subkey_path} (win32={})",
                open_rc.0
            );
        }
        let _guard = RegKeyGuard(hkey);

        let val_h = HSTRING::from(value_name);
        let mut val_type = REG_VALUE_TYPE(0);
        let mut byte_len: u32 = 0;
        let query_len_rc = RegQueryValueExW(
            hkey,
            &val_h,
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        );
        if query_len_rc == ERROR_FILE_NOT_FOUND {
            return Ok(RegistryRunEntry::Missing);
        }
        if query_len_rc != ERROR_SUCCESS {
            bail!(
                "RegQueryValueExW size probe failed for '{}' (win32={})",
                value_name,
                query_len_rc.0
            );
        }

        // Strict type check: NEVER coerce non-REG_SZ values to `""`!
        if val_type != REG_SZ {
            return Ok(RegistryRunEntry::ForeignNonString(val_type));
        }
        if byte_len == 0 {
            return Ok(RegistryRunEntry::ForeignString(String::new()));
        }

        let u16_cap = (byte_len as usize).div_ceil(2) + 1;
        let mut buf = vec![0u16; u16_cap];
        let mut actual_bytes = (buf.len() * 2) as u32;
        let read_rc = RegQueryValueExW(
            hkey,
            &val_h,
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut actual_bytes),
        );
        if read_rc != ERROR_SUCCESS {
            bail!(
                "RegQueryValueExW read failed for '{}' (win32={})",
                value_name,
                read_rc.0
            );
        }
        if val_type != REG_SZ {
            return Ok(RegistryRunEntry::ForeignNonString(val_type));
        }

        let read_u16 = (actual_bytes as usize) / 2;
        let slice = &buf[..read_u16.min(buf.len())];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..end]);

        if is_owned_startup_command(&text, expected_exe_stem) {
            Ok(RegistryRunEntry::OwnedString(text))
        } else {
            Ok(RegistryRunEntry::ForeignString(text))
        }
    }
}

/// Reads an optional `REG_SZ` string value from `HKCU\<subkey_path>\<value_name>`,
/// returning an explicit error if a non-`REG_SZ` value exists.
pub fn read_hkcu_sz_value(subkey_path: &str, value_name: &str) -> Result<Option<String>> {
    match inspect_hkcu_run_entry(subkey_path, value_name, FLASHCLIP_EXE_STEM)? {
        RegistryRunEntry::Missing => Ok(None),
        RegistryRunEntry::OwnedString(s) | RegistryRunEntry::ForeignString(s) => Ok(Some(s)),
        RegistryRunEntry::ForeignNonString(vt) => {
            bail!(
                "Registry value '{}' has non-REG_SZ type ({})",
                value_name,
                vt.0
            )
        }
    }
}

/// Synchronizes per-user Windows Startup registration in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\FlashClip`.
pub fn sync_startup_registration(enabled: bool, exe_path: &Path) -> Result<StartupSyncOutcome> {
    let stem = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(normalize_process_exe_stem)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| FLASHCLIP_EXE_STEM.to_string());

    sync_startup_registration_in_subkey(
        WINDOWS_RUN_SUBKEY,
        FLASHCLIP_RUN_VALUE_NAME,
        enabled,
        exe_path,
        &stem,
    )
}

/// Parameterized `HKCU` startup synchronizer supporting isolated registry subkeys for deterministic testing:
/// - Validates path & quotes spaces (`"\"<exe>\" --tray"`).
/// - Never overwrites or deletes an unowned foreign registry entry.
/// - Automatically updates moved portable `.exe` paths when `enabled == true`.
/// - Reads back written values to certify persistence.
pub fn sync_startup_registration_in_subkey(
    subkey_path: &str,
    value_name: &str,
    enabled: bool,
    exe_path: &Path,
    expected_exe_stem: &str,
) -> Result<StartupSyncOutcome> {
    let existing_entry = inspect_hkcu_run_entry(subkey_path, value_name, expected_exe_stem)?;

    if !enabled {
        match existing_entry {
            RegistryRunEntry::Missing => return Ok(StartupSyncOutcome::DisabledNotPresent),
            RegistryRunEntry::ForeignString(existing) => {
                return Ok(StartupSyncOutcome::SkippedForeignValue { existing });
            }
            RegistryRunEntry::ForeignNonString(vt) => {
                bail!(
                    "Refusing to delete foreign non-REG_SZ registry value '{}' (type={})",
                    value_name,
                    vt.0
                );
            }
            RegistryRunEntry::OwnedString(_) => {}
        }

        unsafe {
            let subkey_h = HSTRING::from(subkey_path);
            let mut hkey = HKEY::default();
            let open_rc = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &subkey_h,
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            );
            if open_rc == ERROR_FILE_NOT_FOUND {
                return Ok(StartupSyncOutcome::DisabledNotPresent);
            }
            if open_rc != ERROR_SUCCESS {
                bail!(
                    "RegOpenKeyExW(KEY_SET_VALUE) failed for HKCU\\{subkey_path} (win32={})",
                    open_rc.0
                );
            }
            let _guard = RegKeyGuard(hkey);
            let val_h = HSTRING::from(value_name);
            let del_rc = RegDeleteValueW(hkey, &val_h);
            if del_rc != ERROR_SUCCESS && del_rc != ERROR_FILE_NOT_FOUND {
                bail!(
                    "RegDeleteValueW failed for '{}' (win32={})",
                    value_name,
                    del_rc.0
                );
            }
        }
        return Ok(StartupSyncOutcome::RemovedOwnedValue);
    }

    let desired_cmd = format_startup_run_command(exe_path)?;
    let updated_moved_exe = match existing_entry {
        RegistryRunEntry::Missing => false,
        RegistryRunEntry::ForeignString(existing) => {
            return Ok(StartupSyncOutcome::SkippedForeignValue { existing });
        }
        RegistryRunEntry::ForeignNonString(vt) => {
            bail!(
                "Refusing to overwrite foreign non-REG_SZ registry value '{}' (type={})",
                value_name,
                vt.0
            );
        }
        RegistryRunEntry::OwnedString(cur_val) => {
            if cur_val == desired_cmd {
                return Ok(StartupSyncOutcome::AlreadyUpToDate {
                    command: desired_cmd,
                });
            }
            true
        }
    };

    unsafe {
        let subkey_h = HSTRING::from(subkey_path);
        let mut hkey = HKEY::default();
        let create_rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &subkey_h,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE | KEY_QUERY_VALUE,
            None,
            &mut hkey,
            None,
        );
        if create_rc != ERROR_SUCCESS {
            bail!(
                "RegCreateKeyExW failed for HKCU\\{subkey_path} (win32={})",
                create_rc.0
            );
        }
        let _guard = RegKeyGuard(hkey);

        let val_h = HSTRING::from(value_name);
        let mut utf16: Vec<u16> = desired_cmd.encode_utf16().collect();
        utf16.push(0);
        let bytes = std::slice::from_raw_parts(utf16.as_ptr().cast::<u8>(), utf16.len() * 2);

        let set_rc = RegSetValueExW(hkey, &val_h, Some(0), REG_SZ, Some(bytes));
        if set_rc != ERROR_SUCCESS {
            bail!(
                "RegSetValueExW failed for '{}' (win32={})",
                value_name,
                set_rc.0
            );
        }
    }

    // Read back registration immediately via strict typed probe to certify persistence!
    match inspect_hkcu_run_entry(subkey_path, value_name, expected_exe_stem)? {
        RegistryRunEntry::OwnedString(read_back) if read_back == desired_cmd => {
            Ok(StartupSyncOutcome::EnabledVerified {
                command: desired_cmd,
                updated_moved_exe,
            })
        }
        other => bail!(
            "Startup registry read-back verification failed: wrote '{}', read {:?}",
            desired_cmd,
            other
        ),
    }
}

/// Removes an isolated test subkey under `HKCU` (used strictly by automated tests).
pub fn delete_hkcu_test_subkey(subkey_path: &str) -> Result<()> {
    if !subkey_path.contains("FlashClip_Test_") {
        bail!("Refusing to delete non-test HKCU subkey: {subkey_path}");
    }
    unsafe {
        let subkey_h = HSTRING::from(subkey_path);
        let rc = RegDeleteKeyW(HKEY_CURRENT_USER, &subkey_h);
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            bail!("RegDeleteKeyW failed for {subkey_path} (win32={})", rc.0);
        }
    }
    Ok(())
}

/// RAII guard holding the per-session named Win32 mutex so at most one tray instance runs per user session.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    _handle: OwnedHandle,
}

impl SingleInstanceGuard {
    pub fn try_acquire_default() -> Result<Option<Self>> {
        Self::try_acquire_named(DEFAULT_SINGLE_INSTANCE_MUTEX)
    }

    pub fn try_acquire_named(mutex_name: &str) -> Result<Option<Self>> {
        if mutex_name.trim().is_empty() {
            bail!("Mutex name cannot be empty");
        }
        unsafe {
            let name_h = HSTRING::from(mutex_name);
            SetLastError(WIN32_ERROR(0));
            let raw_h = CreateMutexW(None, false, &name_h)
                .with_context(|| format!("CreateMutexW failed for '{mutex_name}'"))?;
            let last_err = GetLastError();
            let Some(owned) = OwnedHandle::new(raw_h) else {
                bail!("CreateMutexW returned null handle for '{mutex_name}'");
            };
            if last_err == ERROR_ALREADY_EXISTS {
                // Drop `owned` immediately and report an existing session instance.
                drop(owned);
                return Ok(None);
            }
            Ok(Some(Self { _handle: owned }))
        }
    }
}

/// Wrap-safe 32-bit `GetTickCount()` idle duration computation (`now_tick_ms.wrapping_sub(last_input_tick_ms)`),
/// immune to the 49.7-day `u32` tick rollover.
#[inline]
pub fn compute_wrap_safe_idle_ms(now_tick_ms: u32, last_input_tick_ms: u32) -> u32 {
    now_tick_ms.wrapping_sub(last_input_tick_ms)
}

/// Queries live Windows user input idle milliseconds via `GetLastInputInfo` + `GetTickCount`.
pub fn query_system_idle_ms() -> Option<u32> {
    unsafe {
        let mut lii = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if !GetLastInputInfo(&mut lii).as_bool() {
            return None;
        }
        let now_tick = GetTickCount();
        Some(compute_wrap_safe_idle_ms(now_tick, lii.dwTime))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleTransition {
    NoChange,
    EnterIdlePause,
    ExitIdlePause,
}

/// Evaluates optional idle auto-pause (`idle_minutes > 0`) with strict controller/gamepad veto
/// AND sticky `RuntimePhase::Faulted` protection:
/// - Never enters or exits idle auto-pause while `is_faulted == true` (preserving `Faulted` and `recovery_attempt`
///   until explicit user action).
/// - Never triggers or overrides `hard_paused` (`manual_paused || session_locked || system_suspended`).
/// - Whenever an eligible game is actively running (`eligible_game_active == true`), idle timeout is vetoed to protect
///   gamepad/controller play (where `GetLastInputInfo` may not advance), and any active `idle_paused` state wakes immediately.
pub fn evaluate_idle_auto_pause_for_phase(
    idle_minutes: u32,
    idle_elapsed_ms: u32,
    currently_idle_paused: bool,
    hard_paused: bool,
    is_faulted: bool,
    eligible_game_active: bool,
) -> IdleTransition {
    if is_faulted || hard_paused {
        return IdleTransition::NoChange;
    }
    if idle_minutes == 0 {
        return if currently_idle_paused {
            IdleTransition::ExitIdlePause
        } else {
            IdleTransition::NoChange
        };
    }
    if eligible_game_active {
        return if currently_idle_paused {
            IdleTransition::ExitIdlePause
        } else {
            IdleTransition::NoChange
        };
    }

    let threshold_ms = (idle_minutes as u64)
        .saturating_mul(60_000)
        .min(u32::MAX as u64) as u32;

    if !currently_idle_paused && idle_elapsed_ms >= threshold_ms {
        IdleTransition::EnterIdlePause
    } else if currently_idle_paused && idle_elapsed_ms < threshold_ms {
        IdleTransition::ExitIdlePause
    } else {
        IdleTransition::NoChange
    }
}

pub fn evaluate_idle_auto_pause(
    idle_minutes: u32,
    idle_elapsed_ms: u32,
    currently_idle_paused: bool,
    hard_paused: bool,
    eligible_game_active: bool,
) -> IdleTransition {
    evaluate_idle_auto_pause_for_phase(
        idle_minutes,
        idle_elapsed_ms,
        currently_idle_paused,
        hard_paused,
        false,
        eligible_game_active,
    )
}
