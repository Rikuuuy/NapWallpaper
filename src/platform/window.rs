//! The hidden controller window with the message loop, and the wallpaper windows.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

use windows::Win32::Foundation::{
    COLORREF, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::POWERBROADCAST_SETTING;
use windows::Win32::System::SystemServices::GUID_ACDC_POWER_SOURCE;
use windows::Win32::UI::Shell::{NIN_SELECT, NINF_KEY};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GW_HWNDNEXT, GWLP_USERDATA,
    GetClientRect, GetMessageW, GetWindow, GetWindowLongPtrW, HTTRANSPARENT, HWND_TOP, IsWindow, KillTimer, LWA_ALPHA, MA_NOACTIVATE,
    MSG, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SPI_SETDESKWALLPAPER,
    SPI_SETWORKAREA, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos, SET_WINDOW_POS_FLAGS,
    TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION,
    WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_POWERBROADCAST, WM_QUERYENDSESSION,
    WM_SETTINGCHANGE, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSEXW, WNDPROC, WS_CHILD, PBT_APMRESUMEAUTOMATIC,
    PBT_POWERSETTINGCHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::geom::{Rect, Size, to_host_client};
use crate::platform::desktop::{AttachError, Host, class_is, host_client_origin};

pub const WM_APP_RENDER: u32 = WM_APP + 1;
pub const WM_APP_TRAY: u32 = WM_APP + 2;
pub const WM_APP_WALLPAPER_DESTROYED: u32 = WM_APP + 4;

/// `GWLP_USERDATA` marker set by `WallpaperWindow::destroy` before `DestroyWindow`.
const DESTROYING: isize = 1;

/// The controller window, for code that has no `Ui` (console handler, wallpaper wndproc).
static CONTROLLER: AtomicIsize = AtomicIsize::new(0);

/// A raw window handle that can cross threads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowHandle(pub isize);

impl WindowHandle {
    pub fn is_alive(self) -> bool {
        self.0 != 0 && unsafe { IsWindow(Some(self.hwnd())) }.as_bool()
    }

    pub(crate) fn hwnd(self) -> HWND {
        HWND(self.0 as *mut core::ffi::c_void)
    }

    fn from_hwnd(h: HWND) -> Self {
        WindowHandle(h.0 as isize)
    }
}

/// Something the UI thread has to react to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UiEvent {
    Close,
    EndSession,
    TaskbarCreated,
    WallpaperDestroyed,
    LayoutChanged,
    Render,
    /// An item chosen from the tray menu, which the controller wndproc already showed.
    TrayCommand(crate::menu::MenuCommand),
    /// Windows moved, showed, hid or changed foreground since the last re-evaluation.
    Reevaluate,
    SessionLock(bool),
    PowerSource { on_battery: bool },
    Resumed,
    /// The startup/recovery frame-check timer fired (see `watchdog`).
    Watchdog,
}

/// Explorer's `TaskbarCreated` broadcast message id (0 until `Ui::create`).
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// Timer on the controller that collapses a burst of display/setting changes into one event.
const LAYOUT_DEBOUNCE_TIMER: usize = 1;
const LAYOUT_DEBOUNCE_MS: u32 = 300;
/// One-shot timer for the startup/recovery frame check.
const WATCHDOG_TIMER: usize = 2;
/// One-shot timer that gathers a burst of window events into one re-evaluation. `WM_TIMER` is
/// only delivered when no posted message or input is waiting, so a tray click goes first.
const REEVALUATE_TIMER: usize = 3;

/// The handler passed to `Ui::run`, with its lifetime erased.
type HandlerPtr = *mut (dyn FnMut(UiEvent) + 'static);

thread_local! {
    /// Events produced by the controller wndproc, consumed only by `dispatch_events`.
    static EVENTS: RefCell<VecDeque<UiEvent>> = const { RefCell::new(VecDeque::new()) };
    /// Set only while `Ui::run` is running.
    static HANDLER: Cell<Option<HandlerPtr>> = const { Cell::new(None) };
    /// True while the handler runs; the re-entrancy guard.
    static IN_HANDLER: Cell<bool> = const { Cell::new(false) };
}

fn push_event(e: UiEvent) {
    EVENTS.with(|q| q.borrow_mut().push_back(e));
}

/// Hands every queued event to the `Ui::run` handler, unless the handler is already running
/// (a nested modal loop inside it); then the events wait until it returns.
fn dispatch_events() {
    if IN_HANDLER.with(Cell::get) {
        return;
    }
    let Some(handler) = HANDLER.with(Cell::get) else { return };
    IN_HANDLER.with(|g| g.set(true));
    while let Some(e) = pop_event() {
        // SAFETY: `Ui::run` clears HANDLER before the handler it points to goes away, and the
        // guard above makes this the only live reference to it.
        unsafe { (*handler)(e) };
    }
    IN_HANDLER.with(|g| g.set(false));
}

fn pop_event() -> Option<UiEvent> {
    EVENTS.with(|q| q.borrow_mut().pop_front())
}

/// The hidden top-level controller window and the UI thread's message loop.
pub struct Ui {
    hwnd: HWND,
}

impl Ui {
    /// Creates the controller. It is a never-shown top-level `WS_POPUP` tool window rather than
    /// a message-only window, because broadcasts like `TaskbarCreated` and `WM_DISPLAYCHANGE`
    /// never reach message-only windows.
    pub fn create() -> windows::core::Result<Ui> {
        let instance = instance()?;
        TASKBAR_CREATED.store(unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }, Ordering::SeqCst);
        register_class(instance, w!("NapWallpaperController"), Some(controller_proc))?;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("NapWallpaperController"),
                w!("NapWallpaper"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        }?;
        CONTROLLER.store(hwnd.0 as isize, Ordering::SeqCst);
        Ok(Ui { hwnd })
    }

    pub fn handle(&self) -> WindowHandle {
        WindowHandle::from_hwnd(self.hwnd)
    }

    /// Runs the message loop until `Ui::quit`. The wndproc queues events; `handler` gets them
    /// after each dispatched message, and right away for `TaskbarCreated` and `EndSession`,
    /// which arrive as sent messages that `GetMessageW` handles without returning (and the
    /// session may end as soon as `WM_ENDSESSION` returns). An event that arrives while
    /// `handler` runs a nested loop (modal dialog, popup menu) waits in the queue and is handled
    /// after `handler` returns, so `handler` is never re-entered.
    pub fn run(self, mut handler: impl FnMut(UiEvent)) -> windows::core::Result<()> {
        let handler: &mut dyn FnMut(UiEvent) = &mut handler;
        // SAFETY: only the lifetime is erased; HANDLER is cleared below, before `handler` goes away.
        let ptr: HandlerPtr = unsafe { std::mem::transmute(handler as *mut dyn FnMut(UiEvent)) };
        HANDLER.with(|h| h.set(Some(ptr)));
        // Events queued before the loop (during a startup message box) would otherwise wait
        // for the next message.
        dispatch_events();
        let mut msg = MSG::default();
        let result = loop {
            let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if r.0 == -1 {
                break Err(windows::core::Error::from_thread());
            }
            if r.0 == 0 {
                break Ok(());
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            dispatch_events();
        };
        HANDLER.with(|h| h.set(None));
        CONTROLLER.store(0, Ordering::SeqCst);
        let _ = unsafe { DestroyWindow(self.hwnd) };
        result
    }

    /// Ends `Ui::run` after the current event.
    pub fn quit() {
        unsafe { PostQuitMessage(0) };
    }
}

unsafe extern "system" fn controller_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            push_event(UiEvent::Close);
            LRESULT(0)
        }
        WM_APP_RENDER => {
            push_event(UiEvent::Render);
            LRESULT(0)
        }
        WM_APP_WALLPAPER_DESTROYED => {
            push_event(UiEvent::WallpaperDestroyed);
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            let event = match wparam.0 as u32 {
                WTS_SESSION_LOCK => Some(UiEvent::SessionLock(true)),
                WTS_SESSION_UNLOCK => Some(UiEvent::SessionLock(false)),
                _ => None,
            };
            if let Some(e) = event {
                push_event(e);
                dispatch_events();
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            crate::diag!("WM_POWERBROADCAST {:#x}", wparam.0);
            let event = match wparam.0 as u32 {
                PBT_POWERSETTINGCHANGE => {
                    // SAFETY: for PBT_POWERSETTINGCHANGE, lParam points to a POWERBROADCAST_SETTING.
                    let setting = unsafe { &*(lparam.0 as *const POWERBROADCAST_SETTING) };
                    (setting.PowerSetting == GUID_ACDC_POWER_SOURCE && setting.DataLength >= 4).then(|| {
                        // 0 = AC, 1 = battery, 2 = short-term UPS.
                        let value = unsafe { std::ptr::read_unaligned(setting.Data.as_ptr() as *const u32) };
                        UiEvent::PowerSource { on_battery: value != 0 }
                    })
                }
                PBT_APMRESUMEAUTOMATIC => Some(UiEvent::Resumed),
                _ => None,
            };
            if let Some(e) = event {
                push_event(e);
                dispatch_events();
            }
            LRESULT(1)
        }
        WM_APP_TRAY => {
            // NOTIFYICON_VERSION_4: the event is in LOWORD(lParam).
            let event = (lparam.0 as u32) & 0xFFFF;
            if event == WM_CONTEXTMENU || event == NIN_SELECT || event == NIN_SELECT | NINF_KEY {
                // The anchor (icon position, screen coordinates) is in wParam: GET_X/Y_LPARAM.
                let x = (wparam.0 & 0xFFFF) as u16 as i16 as i32;
                let y = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                // Shown here, synchronously, so foreground is taken while the click is fresh.
                // WM_LBUTTONUP / WM_RBUTTONUP duplicates of the same click are ignored above.
                if let Some(cmd) = crate::platform::tray::show_menu(hwnd, event, x, y) {
                    push_event(UiEvent::TrayCommand(cmd));
                    dispatch_events();
                }
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            arm_layout_debounce(hwnd);
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if wparam.0 == SPI_SETWORKAREA.0 as usize || wparam.0 == SPI_SETDESKWALLPAPER.0 as usize {
                arm_layout_debounce(hwnd);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_TIMER if wparam.0 == LAYOUT_DEBOUNCE_TIMER => {
            let _ = unsafe { KillTimer(Some(hwnd), LAYOUT_DEBOUNCE_TIMER) };
            push_event(UiEvent::LayoutChanged);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == REEVALUATE_TIMER => {
            let _ = unsafe { KillTimer(Some(hwnd), REEVALUATE_TIMER) };
            push_event(UiEvent::Reevaluate);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == WATCHDOG_TIMER => {
            let _ = unsafe { KillTimer(Some(hwnd), WATCHDOG_TIMER) };
            push_event(UiEvent::Watchdog);
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                push_event(UiEvent::EndSession);
                dispatch_events();
            }
            LRESULT(0)
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::SeqCst) => {
            push_event(UiEvent::TaskbarCreated);
            dispatch_events();
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// (Re)starts the one-shot debounce timer; it only exists after a display or setting change.
fn arm_layout_debounce(hwnd: HWND) {
    unsafe { SetTimer(Some(hwnd), LAYOUT_DEBOUNCE_TIMER, LAYOUT_DEBOUNCE_MS, None) };
}

/// (Re)starts the one-shot frame-check timer on controller.
pub fn arm_watchdog(controller: WindowHandle, ms: u32) {
    unsafe { SetTimer(Some(controller.hwnd()), WATCHDOG_TIMER, ms, None) };
}

/// Stops the frame-check timer, if it runs.
pub fn cancel_watchdog(controller: WindowHandle) {
    let _ = unsafe { KillTimer(Some(controller.hwnd()), WATCHDOG_TIMER) };
}

/// Arms the same debounce from the UI thread's WinEvent callback (Explorer changed the host).
pub(crate) fn request_layout_check() {
    let controller = CONTROLLER.load(Ordering::SeqCst);
    if controller != 0 {
        arm_layout_debounce(WindowHandle(controller).hwnd());
    }
}

/// Starts the one-shot re-evaluation timer, from the UI thread's WinEvent callback.
pub(crate) fn request_reevaluate() {
    let controller = CONTROLLER.load(Ordering::SeqCst);
    if controller != 0 {
        let hwnd = WindowHandle(controller).hwnd();
        unsafe { SetTimer(Some(hwnd), REEVALUATE_TIMER, crate::occlusion::REEVALUATE_DELAY_MS, None) };
    }
}

/// Tells the controller `target` (from any thread) that render events are waiting.
pub fn post_render_notification(target: WindowHandle) {
    let _ = unsafe { PostMessageW(Some(target.hwnd()), WM_APP_RENDER, WPARAM(0), LPARAM(0)) };
}

/// A non-activating child window behind the desktop icons, covering one monitor.
pub struct WallpaperWindow {
    hwnd: HWND,
}

impl WallpaperWindow {
    /// Creates a hidden wallpaper window under `host` covering `screen_rect` (physical pixels).
    pub fn create_attached(host: &Host, screen_rect: Rect) -> Result<WallpaperWindow, AttachError> {
        let instance = instance()?;
        register_class(instance, w!("NapWallpaperWindow"), Some(wallpaper_proc))?;
        let r = to_host_client(screen_rect, host_client_origin(host));
        let ex_style = match host {
            Host::Raised { .. } => WS_EX_NOACTIVATE | WS_EX_LAYERED,
            Host::Classic { .. } => WS_EX_NOACTIVATE,
        };
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                w!("NapWallpaperWindow"),
                w!("NapWallpaper wallpaper"),
                WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                r.left,
                r.top,
                r.width(),
                r.height(),
                Some(host.parent()),
                None,
                Some(instance),
                None,
            )
        }?;
        let window = WallpaperWindow { hwnd };
        let placed = unsafe {
            match *host {
                Host::Raised { defview, .. } => {
                    SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA).and_then(|()| {
                        // Directly below DefView, so the icons stay on top.
                        SetWindowPos(
                            hwnd,
                            Some(HWND(defview as *mut core::ffi::c_void)),
                            r.left,
                            r.top,
                            r.width(),
                            r.height(),
                            SWP_NOACTIVATE,
                        )
                    })
                }
                Host::Classic { .. } => {
                    SetWindowPos(hwnd, Some(HWND_TOP), r.left, r.top, r.width(), r.height(), SWP_NOACTIVATE)
                }
            }
        };
        if let Err(e) = placed {
            window.destroy();
            return Err(e.into());
        }
        Ok(window)
    }

    pub fn handle(&self) -> WindowHandle {
        WindowHandle::from_hwnd(self.hwnd)
    }

    pub fn show(&self) {
        self.set_flags(SWP_SHOWWINDOW);
    }

    pub fn hide(&self) {
        self.set_flags(SWP_HIDEWINDOW);
    }

    /// Moves and resizes the window to cover `screen_rect` again (after a layout change). On the
    /// Raised layout it also goes back directly below DefView if Explorer put a window (its new
    /// wallpaper `WorkerW`) in between; when nothing is in between the z-order is left alone.
    pub fn set_rect(&self, host: &Host, screen_rect: Rect) {
        let r = to_host_client(screen_rect, host_client_origin(host));
        let below = match *host {
            Host::Raised { defview, .. } if !self.directly_below(defview) => {
                Some(HWND(defview as *mut core::ffi::c_void))
            }
            _ => None,
        };
        let flags = if below.is_some() { SWP_NOACTIVATE } else { SWP_NOACTIVATE | SWP_NOZORDER };
        let _ = unsafe { SetWindowPos(self.hwnd, below, r.left, r.top, r.width(), r.height(), flags) };
    }

    /// Whether only other wallpaper windows sit between DefView and this window.
    fn directly_below(&self, defview: isize) -> bool {
        let mut next = unsafe { GetWindow(HWND(defview as *mut core::ffi::c_void), GW_HWNDNEXT) };
        while let Ok(w) = next {
            if w == self.hwnd {
                return true;
            }
            if !class_is(w, "NapWallpaperWindow") {
                return false;
            }
            next = unsafe { GetWindow(w, GW_HWNDNEXT) };
        }
        false
    }

    pub fn client_size(&self) -> Size {
        let mut rc = RECT::default();
        let _ = unsafe { GetClientRect(self.hwnd, &mut rc) };
        Size { width: (rc.right - rc.left).max(0) as u32, height: (rc.bottom - rc.top).max(0) as u32 }
    }

    /// Destroys the window without reporting it as lost to the controller.
    pub fn destroy(self) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, DESTROYING);
            let _ = DestroyWindow(self.hwnd);
        }
    }

    fn set_flags(&self, show: SET_WINDOW_POS_FLAGS) {
        let flags = show | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER;
        let _ = unsafe { SetWindowPos(self.hwnd, None, 0, 0, 0, 0, flags) };
    }
}

unsafe extern "system" fn wallpaper_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // The swap chain draws the window; there is nothing to paint. `ValidateRect` alone
            // left this hidden child of Progman getting WM_PAINT about 100k times a second,
            // which kept the UI thread at 100% and starved its timers.
            let mut ps = PAINTSTRUCT::default();
            unsafe {
                BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // Destroyed by someone else (Explorer restart took the host down): tell the controller.
            if unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } != DESTROYING {
                let controller = CONTROLLER.load(Ordering::SeqCst);
                if controller != 0 {
                    let _ = unsafe {
                        PostMessageW(
                            Some(WindowHandle(controller).hwnd()),
                            WM_APP_WALLPAPER_DESTROYED,
                            WPARAM(hwnd.0 as usize),
                            LPARAM(0),
                        )
                    };
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn instance() -> windows::core::Result<HINSTANCE> {
    Ok(unsafe { GetModuleHandleW(None) }?.into())
}

/// Registers a window class; a class that is already registered is fine.
fn register_class(instance: HINSTANCE, name: PCWSTR, proc_: WNDPROC) -> windows::core::Result<()> {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: proc_,
        hInstance: instance,
        lpszClassName: name,
        ..Default::default()
    };
    if unsafe { RegisterClassExW(&class) } == 0 {
        let e = windows::core::Error::from_thread();
        if e.code() != ERROR_CLASS_ALREADY_EXISTS.to_hresult() {
            return Err(e);
        }
    }
    Ok(())
}
