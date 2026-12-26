use std::ptr;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::Sender;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, KillTimer, PBT_APMRESUMEAUTOMATIC,
    PBT_APMSUSPEND, PostMessageW, RegisterClassW, SetTimer, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_APP, WM_DISPLAYCHANGE, WM_HOTKEY, WM_POWERBROADCAST, WM_TIMER, WM_WTSSESSION_CHANGE,
    WNDCLASSW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows_core::w;

pub const WM_APP_WAKE: u32 = WM_APP + 1;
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

static WINDOW_EVENT_TX: OnceLock<Sender<ControlWindowEvent>> = OnceLock::new();

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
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

    if let Some(ev) = ev_opt
        && let Some(tx) = WINDOW_EVENT_TX.get()
    {
        let _ = tx.try_send(ev);
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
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

/// Hidden top-level Win32 window (NOT `HWND_MESSAGE`, because top-level windows receive `WM_DISPLAYCHANGE` & `WM_POWERBROADCAST`)
/// serving as the clipboard owner, hotkey target, and session/display broadcast sink.
pub struct ControlWindow {
    hwnd: HWND,
    wts_registered: bool,
    timer_active: bool,
}

impl ControlWindow {
    pub fn create(event_tx: Sender<ControlWindowEvent>) -> Result<Self> {
        let _ = WINDOW_EVENT_TX.set(event_tx);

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

            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                w!("FlashClipControl"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None, // Top-level window so Windows delivers WM_DISPLAYCHANGE & WM_POWERBROADCAST!
                None,
                Some(hinstance.into()),
                Some(ptr::null()),
            )
            .context("CreateWindowExW for hidden top-level control window failed")?;

            if hwnd.0.is_null() {
                return Err(anyhow!("CreateWindowExW returned null HWND"));
            }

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
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
