//! The notification-area icon and its popup menu.
use std::cell::{Cell, RefCell};
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BringWindowToTop, CheckMenuRadioItem, CreatePopupMenu, DestroyMenu, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, HMENU, IDI_APPLICATION,
    LoadIconW, MF_BYCOMMAND, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, PostMessageW,
    SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTALIGN,
    TPM_RIGHTBUTTON, TPM_TOPALIGN, TPM_VERTICAL, TPM_WORKAREA, TPMPARAMS, TrackPopupMenuEx, WM_NULL,
};
use windows::core::{HSTRING, PCWSTR};

use crate::diag;
use crate::fit::FitMode;
use crate::menu::MenuCommand;
use crate::pacing::FpsCap;
use crate::platform::window::{WM_APP_TRAY, WindowHandle};

/// The icon's id under the controller window.
const TRAY_ID: u32 = 1;

/// What the menu shows as checked or worded differently.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrayMenuState {
    pub paused_manually: bool,
    pub fit: FitMode,
    pub fps: FpsCap,
    pub pause_on_fullscreen: bool,
    pub pause_when_covered: bool,
    pub pause_on_battery: bool,
    pub start_with_windows: bool,
}

/// The tray icon; removed when dropped.
pub struct Tray {
    data: RefCell<NOTIFYICONDATAW>,
    /// The tooltip Explorer shows now; unchanged text is not sent again.
    tip: RefCell<String>,
}

impl Tray {
    /// Adds the icon. Its mouse and keyboard events reach `controller` as `WM_APP_TRAY`.
    pub fn add(controller: WindowHandle, tooltip: &str) -> windows::core::Result<Tray> {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: controller.hwnd(),
            uID: TRAY_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: unsafe { LoadIconW(None, IDI_APPLICATION) }?,
            ..Default::default()
        };
        set_tip(&mut data, tooltip);
        let tray = Tray { data: RefCell::new(data), tip: RefCell::new(tooltip.to_owned()) };
        tray.register()?;
        Ok(tray)
    }

    pub fn set_tooltip(&self, text: &str) {
        if *self.tip.borrow() == text {
            return;
        }
        *self.tip.borrow_mut() = text.to_owned();
        let mut data = self.data.borrow_mut();
        set_tip(&mut data, text);
        if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &*data) }.as_bool() {
            diag!("tray tooltip update failed");
        }
    }

    /// Shows a warning notification from the icon without blocking; nothing waits for it.
    pub fn notify_warning(&self, title: &str, text: &str) {
        // A copy, so later tooltip updates don't show the notification again.
        let mut data = *self.data.borrow();
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_WARNING;
        copy_wide(&mut data.szInfoTitle, title);
        copy_wide(&mut data.szInfo, text);
        if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool() {
            diag!("tray notification failed");
        }
    }

    /// Adds the icon again after Explorer restarted (`TaskbarCreated`).
    pub fn readd(&self) {
        if let Err(e) = self.register() {
            diag!("tray re-add failed: {e}");
        }
    }

    fn register(&self) -> windows::core::Result<()> {
        let mut data = self.data.borrow_mut();
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &*data) }.as_bool() {
            return Err(windows::core::Error::from_thread());
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        if !unsafe { Shell_NotifyIconW(NIM_SETVERSION, &*data) }.as_bool() {
            diag!("tray NIM_SETVERSION failed");
        }
        Ok(())
    }

    /// Caches what the menu shows; the controller wndproc builds the menu from it without
    /// asking the app, so nothing can delay `SetForegroundWindow`.
    pub fn set_menu_state(&self, state: TrayMenuState) {
        MENU_STATE.with(|s| s.set(Some(state)));
    }
}

thread_local! {
    /// The state the menu shows, set by `Tray::set_menu_state` on the UI thread.
    static MENU_STATE: Cell<Option<TrayMenuState>> = const { Cell::new(None) };
    /// True while a menu is open; a click then must not open a second one.
    static MENU_OPEN: Cell<bool> = const { Cell::new(false) };
}

/// Shows the menu at the icon right away, from the controller wndproc that received the tray
/// callback (`x`, `y` is the anchor Explorer sent with `message`), and waits for a choice.
/// `None` when dismissed, when a menu is already open, or before any state was cached.
pub fn show_menu(hwnd: HWND, message: u32, x: i32, y: i32) -> Option<MenuCommand> {
    let received = Instant::now();
    if MENU_OPEN.with(Cell::get) {
        crate::log!("tray: message {message:#x} ignored, menu already open");
        return None;
    }
    let state = MENU_STATE.with(Cell::get)?;
    let menu = match build_menu(&state) {
        Ok(m) => m,
        Err(e) => {
            diag!("tray menu failed: {e}");
            return None;
        }
    };
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    };
    let icon = unsafe { Shell_NotifyIconGetRect(&id) }.ok();
    let mut pt = POINT { x, y };
    if pt.x == 0 && pt.y == 0 {
        if let Some(r) = icon {
            pt = POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 };
        } else {
            let _ = unsafe { GetCursorPos(&mut pt) };
        }
    }
    // Open away from the screen edge the taskbar is on, so the menu sits beside the icon.
    let (mut h, mut v) = (TPM_LEFTALIGN, TPM_TOPALIGN);
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if unsafe { GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut info) }.as_bool() {
        let work = info.rcWork;
        if pt.x > (work.left + work.right) / 2 {
            h = TPM_RIGHTALIGN;
        }
        if pt.y > (work.top + work.bottom) / 2 {
            v = TPM_BOTTOMALIGN;
        }
    }
    let align = h | v;
    let params = icon.map(|r| TPMPARAMS { cbSize: size_of::<TPMPARAMS>() as u32, rcExclude: r });
    let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_WORKAREA | TPM_VERTICAL | align;
    // Without foreground the menu opens hidden and does not close on a click elsewhere.
    let fg = force_foreground(hwnd);
    let fg_at = received.elapsed();
    MENU_OPEN.with(|o| o.set(true));
    let cmd = unsafe {
        let cmd = TrackPopupMenuEx(menu, flags.0, pt.x, pt.y, hwnd, params.as_ref().map(|p| p as *const _));
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        // Also destroys the submenus.
        let _ = DestroyMenu(menu);
        cmd.0
    };
    MENU_OPEN.with(|o| o.set(false));
    let menu_at = received.elapsed();
    crate::log!(
        "tray: message {message:#x} anchor=({},{}) received=0ms foreground={fg}@{}ms menu_returned@{}ms result={cmd}",
        pt.x,
        pt.y,
        fg_at.as_millis(),
        menu_at.as_millis()
    );
    MenuCommand::from_id(cmd as u32)
}

/// Makes `hwnd` the foreground window. When Windows refuses, joins the foreground window's
/// input queue for the call, the standard way a tray app takes foreground for its menu.
fn force_foreground(hwnd: HWND) -> bool {
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() {
            return true;
        }
        let other = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let me = GetCurrentThreadId();
        let attached = other != 0 && other != me && AttachThreadInput(me, other, true).as_bool();
        let fg = SetForegroundWindow(hwnd).as_bool();
        let _ = BringWindowToTop(hwnd);
        if attached {
            let _ = AttachThreadInput(me, other, false);
        }
        fg
    }
}
impl Drop for Tray {
    fn drop(&mut self) {
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &*self.data.borrow()) };
        MENU_STATE.with(|s| s.set(None));
    }
}

/// Copies `text` into `szTip`, cut to fit with its terminator.
fn set_tip(data: &mut NOTIFYICONDATAW, text: &str) {
    copy_wide(&mut data.szTip, text);
}

/// Copies `text` into a fixed UTF-16 buffer, cut to fit with its terminator.
fn copy_wide(buf: &mut [u16], text: &str) {
    buf.fill(0);
    let room = buf.len().saturating_sub(1);
    for (dst, src) in buf.iter_mut().zip(text.encode_utf16().take(room)) {
        *dst = src;
    }
}

fn build_menu(s: &TrayMenuState) -> windows::core::Result<HMENU> {
    unsafe {
        let fit = CreatePopupMenu()?;
        for (mode, label) in [
            (FitMode::Fill, "Fill"),
            (FitMode::Fit, "Fit"),
            (FitMode::Stretch, "Stretch"),
            (FitMode::Center, "Center"),
        ] {
            item(fit, MenuCommand::Fit(mode), label, false)?;
        }
        let fit_ids = (MenuCommand::Fit(FitMode::Fill).id(), MenuCommand::Fit(FitMode::Center).id());
        CheckMenuRadioItem(fit, fit_ids.0, fit_ids.1, MenuCommand::Fit(s.fit).id(), MF_BYCOMMAND.0)?;

        let fps = CreatePopupMenu()?;
        for (cap, label) in [
            (FpsCap::Source, "Source rate"),
            (FpsCap::Fps15, "15 FPS"),
            (FpsCap::Fps24, "24 FPS"),
            (FpsCap::Fps30, "30 FPS"),
            (FpsCap::Fps60, "60 FPS"),
        ] {
            item(fps, MenuCommand::Fps(cap), label, false)?;
        }
        let fps_ids = (MenuCommand::Fps(FpsCap::Source).id(), MenuCommand::Fps(FpsCap::Fps60).id());
        CheckMenuRadioItem(fps, fps_ids.0, fps_ids.1, MenuCommand::Fps(s.fps).id(), MF_BYCOMMAND.0)?;

        let menu = CreatePopupMenu()?;
        item(menu, MenuCommand::ChooseFile, "Choose wallpaper\u{2026}", false)?;
        item(menu, MenuCommand::TogglePause, if s.paused_manually { "Resume" } else { "Pause" }, false)?;
        AppendMenuW(menu, MF_POPUP, fit.0 as usize, &HSTRING::from("Fit mode"))?;
        AppendMenuW(menu, MF_POPUP, fps.0 as usize, &HSTRING::from("FPS cap"))?;
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        item(menu, MenuCommand::TogglePauseOnFullscreen, "Pause on fullscreen", s.pause_on_fullscreen)?;
        item(menu, MenuCommand::TogglePauseWhenCovered, "Pause when desktop is covered", s.pause_when_covered)?;
        item(menu, MenuCommand::TogglePauseOnBattery, "Pause on battery", s.pause_on_battery)?;
        item(menu, MenuCommand::ToggleStartWithWindows, "Start with Windows", s.start_with_windows)?;
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        item(menu, MenuCommand::Exit, "Exit", false)?;
        Ok(menu)
    }
}

fn item(menu: HMENU, cmd: MenuCommand, label: &str, checked: bool) -> windows::core::Result<()> {
    let flags = if checked { MF_STRING | MF_CHECKED } else { MF_STRING };
    unsafe { AppendMenuW(menu, flags, cmd.id() as usize, &HSTRING::from(label)) }
}
