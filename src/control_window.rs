use std::rc::Rc;

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use windows::Win32::Foundation::{
    GetLastError, HWND, LPARAM, LRESULT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA,
    GetWindowLongPtrW, KillTimer, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND, PostMessageW,
    RegisterClassW, SetTimer, SetWindowLongPtrW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
    WM_DISPLAYCHANGE, WM_HOTKEY, WM_NCCREATE, WM_NCDESTROY, WM_POWERBROADCAST, WM_TIMER,
    WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows_core::w;

use crate::config::{
    FlashClipConfig, HOTKEY_ID_FULL, HOTKEY_ID_FULL_ALIAS, HOTKEY_ID_MIC_MUTE, HOTKEY_ID_QUICK,
    HOTKEY_ID_RECORD, ParsedHotkey, parse_hotkey,
};

pub const WM_APP_WAKE: u32 = WM_APP + 1;
/// Test-only message exercising synchronous re-entrant `DestroyWindow(hwnd)` while an outer `wndproc` holds `Rc<UserData>`.
pub const WM_APP_TEST_REENTRANT_DESTROY: u32 = WM_APP + 0x77;
pub const UI_REFRESH_TIMER_ID: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlWindowEvent {
    HotkeyPressed(i32),
    DisplayChanged,
    SystemSuspending,
    SystemResumed,
    SessionLocked,
    SessionUnlocked,
    TimerTick,
    Wake,
}

struct ControlWindowUserData {
    event_tx: Sender<ControlWindowEvent>,
}

/// Attaches heap-allocated `T` to `GWLP_USERDATA` during `WM_NCCREATE` using the Win32 `SetLastError(0)`
/// error-detection contract. If `set_window_long_ptr` returns `prev == 0` with `last_err != 0`,
/// immediately frees `Box::from_raw(raw_ptr)` and returns `false` (so `WM_NCCREATE` returns `LRESULT(0)`
/// to abort `CreateWindowExW` cleanly with zero memory leak and zero double-free).
pub fn attach_userdata_on_nccreate<T, F>(
    init_slot: &mut Option<Box<T>>,
    set_window_long_ptr: F,
) -> bool
where
    F: FnOnce(isize) -> (isize, u32),
{
    let Some(boxed) = init_slot.take() else {
        return true;
    };
    let raw_ptr = Box::into_raw(boxed);
    let (prev, last_err) = set_window_long_ptr(raw_ptr as isize);
    if prev == 0 && last_err != 0 {
        unsafe {
            drop(Box::from_raw(raw_ptr));
        }
        return false;
    }
    true
}

/// Attaches reference-counted `Rc<T>` userdata to `GWLP_USERDATA` during `WM_NCCREATE` using the Win32
/// `SetLastError(0)` contract. Paired with `clone_rc_userdata_from_hwnd` and `take_rc_userdata_on_ncdestroy`,
/// this prevents Use-After-Free when a re-entrant `DestroyWindow` triggers `WM_NCDESTROY` inside an active `wndproc`.
pub fn attach_rc_userdata_on_nccreate<T, F>(
    init_slot: &mut Option<Rc<T>>,
    set_window_long_ptr: F,
) -> bool
where
    F: FnOnce(isize) -> (isize, u32),
{
    let Some(rc_val) = init_slot.take() else {
        return true;
    };
    let raw_ptr = Rc::into_raw(rc_val);
    let (prev, last_err) = set_window_long_ptr(raw_ptr as isize);
    if prev == 0 && last_err != 0 {
        unsafe {
            drop(Rc::from_raw(raw_ptr));
        }
        return false;
    }
    true
}

/// Clones a temporary strong `Rc<T>` from `GWLP_USERDATA` without taking ownership of the window's stored reference,
/// keeping the `T` allocation alive across the entire outer `wndproc` call stack even if `WM_NCDESTROY` runs re-entrantly.
///
/// # Safety
/// `hwnd`'s `GWLP_USERDATA` must either be `0` or a pointer installed by `attach_rc_userdata_on_nccreate::<T, _>` on the same thread.
#[inline]
pub unsafe fn clone_rc_userdata_from_hwnd<T>(hwnd: HWND) -> Option<Rc<T>> {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const T;
        if ptr.is_null() {
            None
        } else {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }
}

/// Clears `GWLP_USERDATA` to `0` and returns the window's stored strong `Rc<T>` during `WM_NCDESTROY`
/// so the window's reference is released at most once.
///
/// # Safety
/// `hwnd`'s `GWLP_USERDATA` must either be `0` or a pointer installed by `attach_rc_userdata_on_nccreate::<T, _>` on the same thread.
#[inline]
pub unsafe fn take_rc_userdata_on_ncdestroy<T>(hwnd: HWND) -> Option<Rc<T>> {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const T;
        if ptr.is_null() {
            None
        } else {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            Some(Rc::from_raw(ptr))
        }
    }
}

/// RAII drop guard wrapping a newly created Win32 parent `HWND` during child control construction.
/// If any child `CreateWindowExW` or initialization step returns `Err` before `disarm()` is called,
/// dropping this guard calls `DestroyWindow(hwnd)`, which synchronously dispatches `WM_NCDESTROY`
/// and frees the attached `GWLP_USERDATA` allocation with zero window or heap leak.
pub struct WindowCreationGuard {
    hwnd: HWND,
    armed: bool,
}

impl WindowCreationGuard {
    #[inline]
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            armed: !hwnd.0.is_null(),
        }
    }

    #[inline]
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    #[inline]
    pub fn disarm(mut self) -> HWND {
        self.armed = false;
        self.hwnd
    }
}

impl Drop for WindowCreationGuard {
    fn drop(&mut self) {
        if self.armed && !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if !cs.is_null() {
                let slot_ptr = (*cs).lpCreateParams as *mut Option<Rc<ControlWindowUserData>>;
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
            drop(take_rc_userdata_on_ncdestroy::<ControlWindowUserData>(hwnd));
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ud_opt = clone_rc_userdata_from_hwnd::<ControlWindowUserData>(hwnd);

        if msg == WM_APP_TEST_REENTRANT_DESTROY {
            let Some(ud) = ud_opt else {
                return LRESULT(0);
            };
            let _ = DestroyWindow(hwnd);
            // `WM_NCDESTROY` already cleared `GWLP_USERDATA` and dropped the window's `Rc`;
            // verify our stack `ud` is still alive (`strong_count >= 1`) and usable without UAF!
            let _ = ud.event_tx.try_send(ControlWindowEvent::Wake);
            return LRESULT(Rc::strong_count(&ud) as isize);
        }

        let ev_opt = match msg {
            WM_HOTKEY => Some(ControlWindowEvent::HotkeyPressed(wparam.0 as i32)),
            WM_DISPLAYCHANGE => Some(ControlWindowEvent::DisplayChanged),
            WM_POWERBROADCAST => match wparam.0 as u32 {
                PBT_APMSUSPEND => Some(ControlWindowEvent::SystemSuspending),
                PBT_APMRESUMEAUTOMATIC => Some(ControlWindowEvent::SystemResumed),
                _ => None,
            },
            WM_WTSSESSION_CHANGE => match wparam.0 as u32 {
                WTS_SESSION_LOCK => Some(ControlWindowEvent::SessionLocked),
                WTS_SESSION_UNLOCK => Some(ControlWindowEvent::SessionUnlocked),
                _ => None,
            },
            WM_TIMER if wparam.0 == UI_REFRESH_TIMER_ID => Some(ControlWindowEvent::TimerTick),
            WM_APP_WAKE => Some(ControlWindowEvent::Wake),
            _ => None,
        };

        if let (Some(ev), Some(ud)) = (ev_opt, ud_opt) {
            let _ = ud.event_tx.try_send(ev);
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// Thread-safe handle allowing worker threads and `muda` menu callbacks to wake the STA message loop immediately.
#[derive(Debug, Clone, Copy)]
pub struct UiWakeHandle {
    hwnd_raw: isize,
}

impl UiWakeHandle {
    pub fn wake(&self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut core::ffi::c_void)
    }
}

/// Hidden top-level Win32 window owning per-instance `GWLP_USERDATA` state (repeatable creation/destruction
/// across tests and Phase 2 windows with zero global `OnceLock` state).
pub struct ControlWindow {
    hwnd: HWND,
    wts_registered: bool,
    timer_active: bool,
}

impl ControlWindow {
    pub fn create(event_tx: Sender<ControlWindowEvent>) -> Result<Self> {
        unsafe {
            let hinstance = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
            let class_name = w!("FlashClipHiddenControlTopWindow");

            let wc = WNDCLASSW {
                lpfnWndProc: Some(control_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let mut init_slot: Option<Rc<ControlWindowUserData>> =
                Some(Rc::new(ControlWindowUserData { event_tx }));
            let init_ptr: *mut Option<Rc<ControlWindowUserData>> = &mut init_slot;

            let hwnd_res = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("FlashClipControl"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                Some(init_ptr.cast()),
            );

            let hwnd = match hwnd_res {
                Ok(h) if !h.0.is_null() => h,
                Ok(_) => {
                    return Err(anyhow!("CreateWindowExW returned null HWND"));
                }
                Err(e) => {
                    return Err(e).context("CreateWindowExW for hidden control window failed");
                }
            };

            let wts_registered =
                WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_ok();
            let timer_active = SetTimer(Some(hwnd), UI_REFRESH_TIMER_ID, 1000, None) != 0;

            Ok(Self {
                hwnd,
                wts_registered,
                timer_active,
            })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn wake_handle(&self) -> UiWakeHandle {
        UiWakeHandle {
            hwnd_raw: self.hwnd.0 as isize,
        }
    }
}

impl Drop for ControlWindow {
    fn drop(&mut self) {
        unsafe {
            if self.timer_active {
                let _ = KillTimer(Some(self.hwnd), UI_REFRESH_TIMER_ID);
            }
            if self.wts_registered {
                let _ = WTSUnRegisterSessionNotification(self.hwnd);
            }
            if !self.hwnd.0.is_null() {
                // DestroyWindow triggers WM_NCDESTROY synchronously, freeing `ControlWindowUserData`.
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ActiveSlot {
    spec: String,
    parsed: Option<ParsedHotkey>,
    registered: bool,
}

/// Formats a concise, actionable conflict warning for one or more global shortcuts occupied by another app.
pub fn format_hotkey_conflict_warning(keys: &[String]) -> Option<String> {
    if keys.is_empty() {
        return None;
    }
    if keys.len() == 1 {
        Some(format!(
            "Conflict: {} is in use by another app (e.g. NVIDIA Overlay)",
            keys[0]
        ))
    } else {
        Some(format!(
            "Conflict: {} in use by another app (e.g. NVIDIA Overlay)",
            keys.join(", ")
        ))
    }
}

/// Outcome of a diff-aware hotkey update when applying settings or reloading config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotkeyDiffApplyOutcome {
    /// Non-blocking warning summarizing any *unchanged* configured shortcuts that remain occupied by another app.
    pub conflict_warning: Option<String>,
}

/// Manages Win32 global hotkeys (`0x1001..=0x1005`) on a `ControlWindow` with diff-aware updates and atomic rollback:
/// unchanged bindings are never torn down or re-registered when saving unrelated settings, while explicitly edited
/// conflicting shortcuts roll back cleanly to the previous working bindings.
#[derive(Default)]
pub struct HotkeyBindings {
    hwnd: Option<HWND>,
    quick: ActiveSlot,
    full: ActiveSlot,
    alias: ActiveSlot,
    mic_mute: ActiveSlot,
    record: ActiveSlot,
    os_mutation_calls: u64,
    pub quick_label: String,
    pub full_label: String,
    pub mic_mute_label: String,
    pub record_label: String,
}

impl HotkeyBindings {
    /// Initial startup registration: binds all available shortcuts without failing startup if one key is taken externally.
    pub fn register_initial(hwnd: HWND, cfg: &FlashClipConfig) -> (Self, Vec<String>) {
        let mut s = Self::default();
        s.hwnd = Some(hwnd);
        let warnings = s.bind_best_effort(cfg);
        (s, warnings)
    }

    /// Total number of Win32 `RegisterHotKey` + `UnregisterHotKey` calls executed on this `HotkeyBindings` instance.
    #[inline]
    pub fn os_mutation_call_count(&self) -> u64 {
        self.os_mutation_calls
    }

    /// Returns any non-empty configured shortcut strings that are currently not registered with Windows
    /// (e.g. occupied by NVIDIA Overlay at startup).
    pub fn unregistered_configured_keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        for slot in [
            &self.quick,
            &self.full,
            &self.alias,
            &self.mic_mute,
            &self.record,
        ] {
            if !slot.registered && !slot.spec.is_empty() && !out.contains(&slot.spec) {
                out.push(slot.spec.clone());
            }
        }
        out
    }

    /// Concise summary warning for any configured shortcuts currently occupied by another application.
    pub fn conflict_summary_warning(&self) -> Option<String> {
        format_hotkey_conflict_warning(&self.unregistered_configured_keys())
    }

    /// Diff-aware hotkey update for `Settings -> Apply / Save` and `ReloadConfig`:
    /// 1. Unchanged shortcut bindings (`prev == next`) are NEVER unregistered or re-registered with Windows.
    /// 2. If an unchanged shortcut failed to register at startup (e.g. occupied by NVIDIA Overlay), it does NOT
    ///    block or roll back saving unrelated audio/capture settings—instead it surfaces a non-blocking `conflict_warning`.
    /// 3. Only shortcuts whose binding actually changed (`prev != next`) are unregistered/registered; if a newly edited
    ///    shortcut conflicts with another app, ONLY the changed slots roll back to their previous state and an actionable
    ///    `Err("Conflict: <Key> is in use by another app (e.g. NVIDIA Overlay)")` is returned.
    pub fn apply_config_diff(
        &mut self,
        prev_cfg: &FlashClipConfig,
        next_cfg: &FlashClipConfig,
    ) -> Result<HotkeyDiffApplyOutcome> {
        let Some(hwnd) = self.hwnd else {
            bail!("HotkeyBindings has no target HWND");
        };

        let next_q = Self::parse_optional(&next_cfg.quick_hotkey)?;
        let next_f = Self::parse_optional(&next_cfg.full_hotkey)?;
        let next_a = Self::parse_optional(&next_cfg.full_alias_hotkey)?;
        let next_m = Self::parse_optional(&next_cfg.mic_mute_hotkey)?;
        let next_r = Self::parse_optional(&next_cfg.record_hotkey)?;

        let prev_q = Self::parse_optional(&prev_cfg.quick_hotkey).ok().flatten();
        let prev_f = Self::parse_optional(&prev_cfg.full_hotkey).ok().flatten();
        let prev_a = Self::parse_optional(&prev_cfg.full_alias_hotkey)
            .ok()
            .flatten();
        let prev_m = Self::parse_optional(&prev_cfg.mic_mute_hotkey)
            .ok()
            .flatten();
        let prev_r = Self::parse_optional(&prev_cfg.record_hotkey).ok().flatten();

        let q_changed = prev_q != next_q;
        let f_changed = prev_f != next_f;
        let a_changed = prev_a != next_a;
        let m_changed = prev_m != next_m;
        let r_changed = prev_r != next_r;

        if !q_changed && !f_changed && !a_changed && !m_changed && !r_changed {
            // Fast path: ZERO hotkey bindings changed — execute zero Win32 unregister/register calls!
            return Ok(HotkeyDiffApplyOutcome {
                conflict_warning: self.conflict_summary_warning(),
            });
        }

        let old_q = self.quick.clone();
        let old_f = self.full.clone();
        let old_a = self.alias.clone();
        let old_m = self.mic_mute.clone();
        let old_r = self.record.clone();

        // Phase A: Unregister ONLY changed slots that were previously registered in Windows
        // (allows key swaps among changed slots while keeping unchanged working hotkeys untouched):
        unsafe {
            if q_changed && old_q.registered {
                self.os_mutation_calls += 1;
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_QUICK);
            }
            if f_changed && old_f.registered {
                self.os_mutation_calls += 1;
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL);
            }
            if a_changed && old_a.registered {
                self.os_mutation_calls += 1;
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL_ALIAS);
            }
            if m_changed && old_m.registered {
                self.os_mutation_calls += 1;
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_MIC_MUTE);
            }
            if r_changed && old_r.registered {
                self.os_mutation_calls += 1;
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_RECORD);
            }
        }

        // Phase B: Register ONLY changed non-empty slots:
        let mut q_new_reg = false;
        let mut f_new_reg = false;
        let mut a_new_reg = false;
        let mut m_new_reg = false;
        let mut r_new_reg = false;
        let mut conflict_key: Option<String> = None;

        if q_changed && let Some(hk) = next_q {
            self.os_mutation_calls += 1;
            if unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID_QUICK, hk.modifiers, hk.vk.0 as u32) }
                .is_ok()
            {
                q_new_reg = true;
            } else {
                conflict_key = Some(next_cfg.quick_hotkey.trim().to_string());
            }
        }

        if conflict_key.is_none()
            && f_changed
            && let Some(hk) = next_f
        {
            self.os_mutation_calls += 1;
            if unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID_FULL, hk.modifiers, hk.vk.0 as u32) }
                .is_ok()
            {
                f_new_reg = true;
            } else {
                conflict_key = Some(next_cfg.full_hotkey.trim().to_string());
            }
        }

        if conflict_key.is_none()
            && a_changed
            && let Some(hk) = next_a
        {
            self.os_mutation_calls += 1;
            if unsafe {
                RegisterHotKey(
                    Some(hwnd),
                    HOTKEY_ID_FULL_ALIAS,
                    hk.modifiers,
                    hk.vk.0 as u32,
                )
            }
            .is_ok()
            {
                a_new_reg = true;
            } else {
                conflict_key = Some(next_cfg.full_alias_hotkey.trim().to_string());
            }
        }

        if conflict_key.is_none()
            && m_changed
            && let Some(hk) = next_m
        {
            self.os_mutation_calls += 1;
            if unsafe {
                RegisterHotKey(Some(hwnd), HOTKEY_ID_MIC_MUTE, hk.modifiers, hk.vk.0 as u32)
            }
            .is_ok()
            {
                m_new_reg = true;
            } else {
                conflict_key = Some(next_cfg.mic_mute_hotkey.trim().to_string());
            }
        }

        if conflict_key.is_none()
            && r_changed
            && let Some(hk) = next_r
        {
            self.os_mutation_calls += 1;
            if unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID_RECORD, hk.modifiers, hk.vk.0 as u32) }
                .is_ok()
            {
                r_new_reg = true;
            } else {
                conflict_key = Some(next_cfg.record_hotkey.trim().to_string());
            }
        }

        if let Some(bad_key) = conflict_key {
            // Roll back ONLY the changed slots we registered/unregistered; unchanged slots remained untouched!
            unsafe {
                if q_new_reg {
                    self.os_mutation_calls += 1;
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_QUICK);
                }
                if f_new_reg {
                    self.os_mutation_calls += 1;
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL);
                }
                if a_new_reg {
                    self.os_mutation_calls += 1;
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL_ALIAS);
                }
                if m_new_reg {
                    self.os_mutation_calls += 1;
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_MIC_MUTE);
                }
                if r_new_reg {
                    self.os_mutation_calls += 1;
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_RECORD);
                }

                let mut res_q = old_q;
                let mut res_f = old_f;
                let mut res_a = old_a;
                let mut res_m = old_m;
                let mut res_r = old_r;

                if q_changed
                    && res_q.registered
                    && let Some(hk) = res_q.parsed
                {
                    self.os_mutation_calls += 1;
                    res_q.registered =
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_QUICK, hk.modifiers, hk.vk.0 as u32)
                            .is_ok();
                }
                if f_changed
                    && res_f.registered
                    && let Some(hk) = res_f.parsed
                {
                    self.os_mutation_calls += 1;
                    res_f.registered =
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_FULL, hk.modifiers, hk.vk.0 as u32)
                            .is_ok();
                }
                if a_changed
                    && res_a.registered
                    && let Some(hk) = res_a.parsed
                {
                    self.os_mutation_calls += 1;
                    res_a.registered = RegisterHotKey(
                        Some(hwnd),
                        HOTKEY_ID_FULL_ALIAS,
                        hk.modifiers,
                        hk.vk.0 as u32,
                    )
                    .is_ok();
                }
                if m_changed
                    && res_m.registered
                    && let Some(hk) = res_m.parsed
                {
                    self.os_mutation_calls += 1;
                    res_m.registered = RegisterHotKey(
                        Some(hwnd),
                        HOTKEY_ID_MIC_MUTE,
                        hk.modifiers,
                        hk.vk.0 as u32,
                    )
                    .is_ok();
                }
                if r_changed
                    && res_r.registered
                    && let Some(hk) = res_r.parsed
                {
                    self.os_mutation_calls += 1;
                    res_r.registered =
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_RECORD, hk.modifiers, hk.vk.0 as u32)
                            .is_ok();
                }

                self.quick = res_q;
                self.full = res_f;
                self.alias = res_a;
                self.mic_mute = res_m;
                self.record = res_r;
            }
            self.refresh_labels();
            bail!("Conflict: {bad_key} is in use by another app (e.g. NVIDIA Overlay)");
        }

        if q_changed {
            self.quick = ActiveSlot {
                spec: next_cfg.quick_hotkey.trim().to_string(),
                parsed: next_q,
                registered: q_new_reg,
            };
        }
        if f_changed {
            self.full = ActiveSlot {
                spec: next_cfg.full_hotkey.trim().to_string(),
                parsed: next_f,
                registered: f_new_reg,
            };
        }
        if a_changed {
            self.alias = ActiveSlot {
                spec: next_cfg.full_alias_hotkey.trim().to_string(),
                parsed: next_a,
                registered: a_new_reg,
            };
        }
        if m_changed {
            self.mic_mute = ActiveSlot {
                spec: next_cfg.mic_mute_hotkey.trim().to_string(),
                parsed: next_m,
                registered: m_new_reg,
            };
        }
        if r_changed {
            self.record = ActiveSlot {
                spec: next_cfg.record_hotkey.trim().to_string(),
                parsed: next_r,
                registered: r_new_reg,
            };
        }

        self.refresh_labels();
        Ok(HotkeyDiffApplyOutcome {
            conflict_warning: self.conflict_summary_warning(),
        })
    }

    /// Transactional rebind used on config reload / settings apply:
    /// supports swapping keys between Quick and Full, and rolls back to the exact previous working bindings
    /// if any non-empty target shortcut cannot be registered with Windows!
    pub fn try_rebind(&mut self, cfg: &FlashClipConfig) -> Result<()> {
        let Some(hwnd) = self.hwnd else {
            bail!("HotkeyBindings has no target HWND");
        };

        let new_q = Self::parse_optional(&cfg.quick_hotkey)?;
        let new_f = Self::parse_optional(&cfg.full_hotkey)?;
        let new_a = Self::parse_optional(&cfg.full_alias_hotkey)?;
        let new_m = Self::parse_optional(&cfg.mic_mute_hotkey)?;
        let new_r = Self::parse_optional(&cfg.record_hotkey)?;

        let prev_q = self.quick.clone();
        let prev_f = self.full.clone();
        let prev_a = self.alias.clone();
        let prev_m = self.mic_mute.clone();
        let prev_r = self.record.clone();

        // Temporarily release existing OS registrations on `hwnd` so key swaps (e.g. Quick <-> Full) don't self-conflict:
        self.unregister_os_only();

        let mut q_ok = false;
        let mut f_ok = false;
        let mut a_ok = false;
        let mut m_ok = false;
        let mut r_ok = false;
        let mut failure_msg: Option<String> = None;

        if let Some(hk) = new_q {
            match unsafe {
                RegisterHotKey(Some(hwnd), HOTKEY_ID_QUICK, hk.modifiers, hk.vk.0 as u32)
            } {
                Ok(()) => q_ok = true,
                Err(e) => {
                    failure_msg = Some(format!(
                        "Failed registering quick_hotkey '{}' (already in use: {e})",
                        cfg.quick_hotkey
                    ));
                }
            }
        }

        if failure_msg.is_none()
            && let Some(hk) = new_f
        {
            match unsafe {
                RegisterHotKey(Some(hwnd), HOTKEY_ID_FULL, hk.modifiers, hk.vk.0 as u32)
            } {
                Ok(()) => f_ok = true,
                Err(e) => {
                    failure_msg = Some(format!(
                        "Failed registering full_hotkey '{}' (already in use: {e})",
                        cfg.full_hotkey
                    ));
                }
            }
        }

        if failure_msg.is_none()
            && let Some(hk) = new_a
        {
            match unsafe {
                RegisterHotKey(
                    Some(hwnd),
                    HOTKEY_ID_FULL_ALIAS,
                    hk.modifiers,
                    hk.vk.0 as u32,
                )
            } {
                Ok(()) => a_ok = true,
                Err(e) => {
                    failure_msg = Some(format!(
                        "Failed registering full_alias_hotkey '{}' (already in use: {e})",
                        cfg.full_alias_hotkey
                    ));
                }
            }
        }

        if failure_msg.is_none()
            && let Some(hk) = new_m
        {
            match unsafe {
                RegisterHotKey(Some(hwnd), HOTKEY_ID_MIC_MUTE, hk.modifiers, hk.vk.0 as u32)
            } {
                Ok(()) => m_ok = true,
                Err(e) => {
                    failure_msg = Some(format!(
                        "Failed registering mic_mute_hotkey '{}' (already in use: {e})",
                        cfg.mic_mute_hotkey
                    ));
                }
            }
        }

        if failure_msg.is_none()
            && let Some(hk) = new_r
        {
            match unsafe {
                RegisterHotKey(Some(hwnd), HOTKEY_ID_RECORD, hk.modifiers, hk.vk.0 as u32)
            } {
                Ok(()) => r_ok = true,
                Err(e) => {
                    failure_msg = Some(format!(
                        "Failed registering record_hotkey '{}' (already in use: {e})",
                        cfg.record_hotkey
                    ));
                }
            }
        }

        if let Some(err) = failure_msg {
            // Undo partial new registrations and restore previous working bindings!
            unsafe {
                if q_ok {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_QUICK);
                }
                if f_ok {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL);
                }
                if a_ok {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL_ALIAS);
                }
                if m_ok {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_MIC_MUTE);
                }
                if r_ok {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_RECORD);
                }
            }
            self.restore_previous(prev_q, prev_f, prev_a, prev_m, prev_r);
            bail!("{err}");
        }

        self.quick = ActiveSlot {
            spec: cfg.quick_hotkey.trim().to_string(),
            parsed: new_q,
            registered: q_ok,
        };
        self.full = ActiveSlot {
            spec: cfg.full_hotkey.trim().to_string(),
            parsed: new_f,
            registered: f_ok,
        };
        self.alias = ActiveSlot {
            spec: cfg.full_alias_hotkey.trim().to_string(),
            parsed: new_a,
            registered: a_ok,
        };
        self.mic_mute = ActiveSlot {
            spec: cfg.mic_mute_hotkey.trim().to_string(),
            parsed: new_m,
            registered: m_ok,
        };
        self.record = ActiveSlot {
            spec: cfg.record_hotkey.trim().to_string(),
            parsed: new_r,
            registered: r_ok,
        };
        self.refresh_labels();
        Ok(())
    }

    fn bind_best_effort(&mut self, cfg: &FlashClipConfig) -> Vec<String> {
        self.unregister_all();
        let Some(hwnd) = self.hwnd else {
            return Vec::new();
        };
        let mut warnings = Vec::new();
        let mut conflicted = Vec::new();

        let q_trim = cfg.quick_hotkey.trim();
        if !q_trim.is_empty() {
            match parse_hotkey(q_trim) {
                Ok(hk) => {
                    self.os_mutation_calls += 1;
                    let ok = unsafe {
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_QUICK, hk.modifiers, hk.vk.0 as u32)
                    }
                    .is_ok();
                    self.quick = ActiveSlot {
                        spec: q_trim.to_string(),
                        parsed: Some(hk),
                        registered: ok,
                    };
                    if !ok {
                        conflicted.push(q_trim.to_string());
                    }
                }
                Err(e) => warnings.push(format!("Invalid quick_hotkey: {e}")),
            }
        }

        let f_trim = cfg.full_hotkey.trim();
        if !f_trim.is_empty() {
            match parse_hotkey(f_trim) {
                Ok(hk) => {
                    self.os_mutation_calls += 1;
                    let ok = unsafe {
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_FULL, hk.modifiers, hk.vk.0 as u32)
                    }
                    .is_ok();
                    self.full = ActiveSlot {
                        spec: f_trim.to_string(),
                        parsed: Some(hk),
                        registered: ok,
                    };
                    if !ok && !conflicted.iter().any(|k| k == f_trim) {
                        conflicted.push(f_trim.to_string());
                    }
                }
                Err(e) => warnings.push(format!("Invalid full_hotkey: {e}")),
            }
        }

        let a_trim = cfg.full_alias_hotkey.trim();
        if !a_trim.is_empty() {
            match parse_hotkey(a_trim) {
                Ok(hk) => {
                    self.os_mutation_calls += 1;
                    let ok = unsafe {
                        RegisterHotKey(
                            Some(hwnd),
                            HOTKEY_ID_FULL_ALIAS,
                            hk.modifiers,
                            hk.vk.0 as u32,
                        )
                    }
                    .is_ok();
                    self.alias = ActiveSlot {
                        spec: a_trim.to_string(),
                        parsed: Some(hk),
                        registered: ok,
                    };
                    if !ok && !conflicted.iter().any(|k| k == a_trim) {
                        conflicted.push(a_trim.to_string());
                    }
                }
                Err(e) => warnings.push(format!("Invalid full_alias_hotkey: {e}")),
            }
        }

        let m_trim = cfg.mic_mute_hotkey.trim();
        if !m_trim.is_empty() {
            match parse_hotkey(m_trim) {
                Ok(hk) => {
                    self.os_mutation_calls += 1;
                    let ok = unsafe {
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_MIC_MUTE, hk.modifiers, hk.vk.0 as u32)
                    }
                    .is_ok();
                    self.mic_mute = ActiveSlot {
                        spec: m_trim.to_string(),
                        parsed: Some(hk),
                        registered: ok,
                    };
                    if !ok && !conflicted.iter().any(|k| k == m_trim) {
                        conflicted.push(m_trim.to_string());
                    }
                }
                Err(e) => warnings.push(format!("Invalid mic_mute_hotkey: {e}")),
            }
        }

        let r_trim = cfg.record_hotkey.trim();
        if !r_trim.is_empty() {
            match parse_hotkey(r_trim) {
                Ok(hk) => {
                    self.os_mutation_calls += 1;
                    let ok = unsafe {
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_RECORD, hk.modifiers, hk.vk.0 as u32)
                    }
                    .is_ok();
                    self.record = ActiveSlot {
                        spec: r_trim.to_string(),
                        parsed: Some(hk),
                        registered: ok,
                    };
                    if !ok && !conflicted.iter().any(|k| k == r_trim) {
                        conflicted.push(r_trim.to_string());
                    }
                }
                Err(e) => warnings.push(format!("Invalid record_hotkey: {e}")),
            }
        }

        if let Some(conflict_msg) = format_hotkey_conflict_warning(&conflicted) {
            warnings.insert(0, conflict_msg);
        }

        self.refresh_labels();
        warnings
    }

    fn restore_previous(
        &mut self,
        mut prev_q: ActiveSlot,
        mut prev_f: ActiveSlot,
        mut prev_a: ActiveSlot,
        mut prev_m: ActiveSlot,
        mut prev_r: ActiveSlot,
    ) {
        if let Some(hwnd) = self.hwnd {
            unsafe {
                if prev_q.registered
                    && let Some(hk) = prev_q.parsed
                {
                    prev_q.registered =
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_QUICK, hk.modifiers, hk.vk.0 as u32)
                            .is_ok();
                }
                if prev_f.registered
                    && let Some(hk) = prev_f.parsed
                {
                    prev_f.registered =
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_FULL, hk.modifiers, hk.vk.0 as u32)
                            .is_ok();
                }
                if prev_a.registered
                    && let Some(hk) = prev_a.parsed
                {
                    prev_a.registered = RegisterHotKey(
                        Some(hwnd),
                        HOTKEY_ID_FULL_ALIAS,
                        hk.modifiers,
                        hk.vk.0 as u32,
                    )
                    .is_ok();
                }
                if prev_m.registered
                    && let Some(hk) = prev_m.parsed
                {
                    prev_m.registered = RegisterHotKey(
                        Some(hwnd),
                        HOTKEY_ID_MIC_MUTE,
                        hk.modifiers,
                        hk.vk.0 as u32,
                    )
                    .is_ok();
                }
                if prev_r.registered
                    && let Some(hk) = prev_r.parsed
                {
                    prev_r.registered =
                        RegisterHotKey(Some(hwnd), HOTKEY_ID_RECORD, hk.modifiers, hk.vk.0 as u32)
                            .is_ok();
                }
            }
        }
        self.quick = prev_q;
        self.full = prev_f;
        self.alias = prev_a;
        self.mic_mute = prev_m;
        self.record = prev_r;
        self.refresh_labels();
    }

    fn refresh_labels(&mut self) {
        self.quick_label = if self.quick.registered {
            self.quick.spec.clone()
        } else {
            String::new()
        };

        let mut full_parts = Vec::new();
        if self.full.registered && !self.full.spec.is_empty() {
            full_parts.push(self.full.spec.clone());
        }
        if self.alias.registered && !self.alias.spec.is_empty() {
            full_parts.push(self.alias.spec.clone());
        }
        self.full_label = full_parts.join(" / ");

        self.mic_mute_label = if self.mic_mute.registered {
            self.mic_mute.spec.clone()
        } else {
            String::new()
        };

        self.record_label = if self.record.registered {
            self.record.spec.clone()
        } else {
            String::new()
        };
    }

    fn parse_optional(spec: &str) -> Result<Option<ParsedHotkey>> {
        let t = spec.trim();
        if t.is_empty() {
            Ok(None)
        } else {
            Ok(Some(parse_hotkey(t)?))
        }
    }

    fn unregister_os_only(&self) {
        if let Some(hwnd) = self.hwnd {
            unsafe {
                if self.quick.registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_QUICK);
                }
                if self.full.registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL);
                }
                if self.alias.registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_FULL_ALIAS);
                }
                if self.mic_mute.registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_MIC_MUTE);
                }
                if self.record.registered {
                    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID_RECORD);
                }
            }
        }
    }

    pub fn unregister_all(&mut self) {
        self.unregister_os_only();
        self.quick = ActiveSlot::default();
        self.full = ActiveSlot::default();
        self.alias = ActiveSlot::default();
        self.mic_mute = ActiveSlot::default();
        self.record = ActiveSlot::default();
        self.quick_label.clear();
        self.full_label.clear();
        self.mic_mute_label.clear();
        self.record_label.clear();
    }
}

impl Drop for HotkeyBindings {
    fn drop(&mut self) {
        self.unregister_all();
    }
}
