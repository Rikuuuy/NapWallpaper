//! Event sources for auto-pause: session lock, power source, and WinEvent hooks that ask for a
//! re-evaluation when windows move, show, hide, minimize or change foreground. Nothing polls.

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::Power::{
    GetSystemPowerStatus, HPOWERNOTIFY, RegisterPowerSettingNotification, SYSTEM_POWER_STATUS,
    UnregisterPowerSettingNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::SystemServices::GUID_ACDC_POWER_SOURCE;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::SHQueryUserNotificationState;
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, DEVICE_NOTIFY_WINDOW_HANDLE, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetForegroundWindow,
    GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, OBJID_WINDOW,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use crate::geom::Rect;
use crate::occlusion::{Pending, WindowInfo};
use crate::platform::desktop::class_is;
use crate::platform::monitor::monitor_for_window;
use crate::platform::window::{WindowHandle, request_reevaluate};

/// Set while a re-evaluation is pending, so a burst of events arms the timer only once.
static PENDING: Pending = Pending::new();

/// Every registration auto-pause needs. Dropping it unhooks and unregisters all of them.
pub struct Watchers {
    controller: WindowHandle,
    session: bool,
    power: Option<HPOWERNOTIFY>,
    hooks: Vec<HWINEVENTHOOK>,
    /// The location hook for the foreground window's process, and that pid.
    location: Option<(HWINEVENTHOOK, u32)>,
}

/// Registers for session and power notifications to `controller` and hooks the window events.
pub fn install(controller: WindowHandle) -> windows::core::Result<Watchers> {
    let mut w = Watchers { controller, session: false, power: None, hooks: Vec::new(), location: None };
    unsafe { WTSRegisterSessionNotification(controller.hwnd(), NOTIFY_FOR_THIS_SESSION) }?;
    w.session = true;
    // Windows sends the current value right after this, which is the initial state.
    let power = unsafe {
        RegisterPowerSettingNotification(
            HANDLE(controller.hwnd().0),
            &GUID_ACDC_POWER_SOURCE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    }?;
    w.power = Some(power);
    // One narrow range per hook, so text and selection events never wake the app.
    for (min, max) in [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ] {
        let hook = hook(min, max, 0);
        if hook.is_invalid() {
            return Err(windows::core::Error::from_thread());
        }
        w.hooks.push(hook);
    }
    w.track_foreground();
    Ok(w)
}

impl Watchers {
    /// Moves the location hook to the current foreground window's process. Maximize, restore
    /// and resize happen to the foreground window; a global location hook would also fire on
    /// every mouse and caret move.
    pub fn track_foreground(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        let mut pid = 0u32;
        if !fg.is_invalid() {
            unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
        }
        if self.location.is_some_and(|(_, p)| p == pid) {
            return;
        }
        if let Some((h, _)) = self.location.take() {
            let _ = unsafe { UnhookWinEvent(h) };
        }
        if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
            return;
        }
        let h = hook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, pid);
        if !h.is_invalid() {
            self.location = Some((h, pid));
        }
    }
}

impl Drop for Watchers {
    fn drop(&mut self) {
        if let Some((h, _)) = self.location.take() {
            let _ = unsafe { UnhookWinEvent(h) };
        }
        for h in self.hooks.drain(..) {
            let _ = unsafe { UnhookWinEvent(h) };
        }
        if let Some(p) = self.power.take() {
            let _ = unsafe { UnregisterPowerSettingNotification(p) };
        }
        if self.session {
            let _ = unsafe { WTSUnRegisterSessionNotification(self.controller.hwnd()) };
        }
    }
}

fn hook(min: u32, max: u32, pid: u32) -> HWINEVENTHOOK {
    unsafe {
        SetWinEventHook(min, max, None, Some(window_event), pid, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS)
    }
}

unsafe extern "system" fn window_event(
    _hook: HWINEVENTHOOK,
    _event: u32,
    window: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || window.is_invalid() {
        return;
    }
    if unsafe { GetAncestor(window, GA_ROOT) } != window {
        return;
    }
    // Foreground changes join the same pending re-evaluation, which also moves the location hook.
    if PENDING.request() {
        request_reevaluate();
    }
}

/// Lets the next window event arm a re-evaluation again.
pub fn clear_pending() {
    PENDING.clear();
}

/// Every top-level window, top of the z-order first.
pub fn snapshot_windows() -> Vec<WindowInfo> {
    let mut out: Vec<WindowInfo> = Vec::new();
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut out as *mut Vec<WindowInfo> as isize)) };
    out
}

unsafe extern "system" fn collect(window: HWND, lparam: LPARAM) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
    out.push(window_info(window));
    TRUE
}

/// The foreground window and the rect of the monitor it is on.
pub fn foreground() -> Option<(WindowInfo, Rect)> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        return None;
    }
    let monitor = monitor_for_window(fg.0 as isize)?;
    Some((window_info(fg), monitor.rect))
}

/// `SHQueryUserNotificationState` as a number; 0 when the call fails.
pub fn notification_state() -> i32 {
    unsafe { SHQueryUserNotificationState() }.map(|s| s.0).unwrap_or(0)
}

/// Whether the machine runs on battery right now. Only for startup, before the first power
/// notification arrives.
pub fn on_battery() -> bool {
    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) }.is_ok() && status.ACLineStatus == 0
}

fn window_info(window: HWND) -> WindowInfo {
    let visible = unsafe { IsWindowVisible(window) }.as_bool();
    if !visible {
        // Never ordinary; skip the rest of the queries.
        return WindowInfo::default();
    }
    let mut cloaked = 0u32;
    let cloaked = unsafe {
        DwmGetWindowAttribute(window, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, size_of::<u32>() as u32)
    }
    .is_ok()
        && cloaked != 0;
    let mut r = RECT::default();
    let framed = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            size_of::<RECT>() as u32,
        )
    };
    if framed.is_err() {
        r = RECT::default();
        let _ = unsafe { GetWindowRect(window, &mut r) };
    }
    let ex = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    let shell = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"].iter().any(|c| class_is(window, c))
        || pid == unsafe { GetCurrentProcessId() };
    WindowInfo {
        rect: Rect::new(r.left, r.top, r.right, r.bottom),
        visible,
        iconic: unsafe { IsIconic(window) }.as_bool(),
        maximized: unsafe { IsZoomed(window) }.as_bool(),
        cloaked,
        tool_window: ex & WS_EX_TOOLWINDOW.0 != 0,
        no_activate: ex & WS_EX_NOACTIVATE.0 != 0,
        app_window: ex & WS_EX_APPWINDOW.0 != 0,
        has_owner: unsafe { GetWindow(window, GW_OWNER) }.is_ok_and(|o| !o.is_invalid()),
        shell,
    }
}
