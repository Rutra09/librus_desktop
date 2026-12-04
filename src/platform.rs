//! Native window chrome for the frameless shell.
//!
//! The main window is declared `no-frame: true`, so the OS no longer knows
//! where the caption is or where the resize borders are. Instead of
//! re-implementing dragging in Slint (position maths every frame, no snap
//! layouts, no edge resizing), we subclass the HWND and answer `WM_NCHITTEST`
//! with exactly the values Windows would have produced for a normal caption
//! frame. Dragging, double-click-to-maximise, Aero Snap and edge resizing stay
//! native and cost nothing per frame.
//!
//! Everything here is a no-op on other platforms so the rest of the app can
//! call it unconditionally.

/// Height of the custom title bar, in logical pixels. Must match
/// `ui/titlebar.slint` — the hit-test uses it to decide caption vs client.
pub const TITLE_BAR_HEIGHT: f32 = 38.0;

/// Width of the min/max/close cluster, in logical pixels. Must match the three
/// 44 px `WindowButton`s in `ui/titlebar.slint`.
pub const CONTROLS_WIDTH: f32 = 132.0;

/// Resize grip thickness, in logical pixels.
const RESIZE_EDGE: f32 = 6.0;

// Hit-test result codes (winuser.h). Spelled out so the message handler reads
// as prose rather than as magic numbers.
const HTCLIENT: isize = 1;
const HTCAPTION: isize = 2;
const HTLEFT: isize = 10;
const HTRIGHT: isize = 11;
const HTTOP: isize = 12;
const HTTOPLEFT: isize = 13;
const HTTOPRIGHT: isize = 14;
const HTBOTTOM: isize = 15;
const HTBOTTOMLEFT: isize = 16;
const HTBOTTOMRIGHT: isize = 17;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ScreenToClient, HMONITOR,
        MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetCursorPos, GetForegroundWindow, IsZoomed,
    };

    const SUBCLASS_ID: usize = 0x4C42_5253; // "LBRS"

    const WM_GETMINMAXINFO: u32 = 0x0024;
    const WM_NCHITTEST: u32 = 0x0084;

    /// Scale factor captured at install time, used only if `GetDpiForWindow`
    /// ever returns 0.
    static FALLBACK_SCALE_BITS: AtomicU32 = AtomicU32::new(0);

    fn fallback_scale() -> f32 {
        let bits = FALLBACK_SCALE_BITS.load(Ordering::Relaxed);
        if bits == 0 {
            1.0
        } else {
            f32::from_bits(bits)
        }
    }

    /// The HWND behind a Slint window, via the winit backend's raw handle.
    pub fn hwnd_of(window: &slint::Window) -> Option<isize> {
        let handle = window.window_handle();
        let raw = handle.window_handle().ok()?;
        match raw.as_raw() {
            RawWindowHandle::Win32(w) => Some(w.hwnd.get()),
            _ => None,
        }
    }

    fn scale_of(hwnd: HWND) -> f32 {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        if dpi == 0 {
            fallback_scale()
        } else {
            dpi as f32 / 96.0
        }
    }

    /// `GET_X_LPARAM` / `GET_Y_LPARAM`: coordinates arrive packed as signed
    /// 16-bit values, so they have to be sign-extended by hand.
    fn unpack_lparam(lparam: LPARAM) -> (i32, i32) {
        let raw = lparam.0 as u32;
        ((raw as u16 as i16) as i32, ((raw >> 16) as u16 as i16) as i32)
    }

    unsafe extern "system" fn chrome_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        match msg {
            WM_NCHITTEST => {
                let scale = scale_of(hwnd);
                let (sx, sy) = unpack_lparam(lparam);
                let mut pt = POINT { x: sx, y: sy };
                if !unsafe { ScreenToClient(hwnd, &mut pt) }.as_bool() {
                    return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                }

                let mut rect = RECT::default();
                if unsafe { GetClientRect(hwnd, &mut rect) }.is_err() {
                    return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                }

                let w = (rect.right - rect.left) as f32;
                let h = (rect.bottom - rect.top) as f32;
                let x = pt.x as f32;
                let y = pt.y as f32;

                // Resize grips first: they overlap the caption strip by design,
                // exactly like a normal window frame.
                if !unsafe { IsZoomed(hwnd) }.as_bool() {
                    let edge = RESIZE_EDGE * scale;
                    let on_left = x < edge;
                    let on_right = x > w - edge;
                    let on_top = y < edge;
                    let on_bottom = y > h - edge;

                    let hit = if on_top && on_left {
                        Some(HTTOPLEFT)
                    } else if on_top && on_right {
                        Some(HTTOPRIGHT)
                    } else if on_bottom && on_left {
                        Some(HTBOTTOMLEFT)
                    } else if on_bottom && on_right {
                        Some(HTBOTTOMRIGHT)
                    } else if on_left {
                        Some(HTLEFT)
                    } else if on_right {
                        Some(HTRIGHT)
                    } else if on_top {
                        Some(HTTOP)
                    } else if on_bottom {
                        Some(HTBOTTOM)
                    } else {
                        None
                    };

                    if let Some(code) = hit {
                        return LRESULT(code);
                    }
                }

                // Caption strip, minus the window-control cluster on the right.
                let title_h = TITLE_BAR_HEIGHT * scale;
                let controls_w = CONTROLS_WIDTH * scale;
                if y >= 0.0 && y < title_h && x < w - controls_w {
                    return LRESULT(HTCAPTION);
                }

                LRESULT(HTCLIENT)
            }
            WM_GETMINMAXINFO => {
                // Without this a maximised frameless window covers the taskbar:
                // the style has no idea where the monitor's work area is.
                let info = lparam.0 as *mut windows::Win32::UI::WindowsAndMessaging::MINMAXINFO;
                if !info.is_null() {
                    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    if unsafe { GetMonitorInfoW(monitor, &mut mi) }.as_bool() {
                        let work = mi.rcWork;
                        let mon = mi.rcMonitor;
                        unsafe {
                            (*info).ptMaxPosition.x = work.left - mon.left;
                            (*info).ptMaxPosition.y = work.top - mon.top;
                            (*info).ptMaxSize.x = work.right - work.left;
                            (*info).ptMaxSize.y = work.bottom - work.top;
                        }
                    }
                }
                unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
            }
            _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
        }
    }

    pub fn install(window: &slint::Window) -> bool {
        FALLBACK_SCALE_BITS.store(window.scale_factor().to_bits(), Ordering::Relaxed);
        match hwnd_of(window) {
            Some(raw) => {
                install_raw(raw);
                true
            }
            None => false,
        }
    }

    /// Subclass an already-known HWND. Split out from [`install`] so the
    /// deferred installer can call it once the handle shows up.
    pub fn install_raw(raw: isize) {
        let hwnd = HWND(raw as *mut core::ffi::c_void);

        if !unsafe { SetWindowSubclass(hwnd, Some(chrome_proc), SUBCLASS_ID, 0) }.as_bool() {
            log::warn!("window chrome: SetWindowSubclass failed");
        }

        apply_round_corners(raw);
        let dark: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }

    /// Rounded corners (Windows 11; DWM rejects the attribute on Windows 10,
    /// which is fine — the corners simply stay square).
    pub fn apply_round_corners(raw_hwnd: isize) {
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        let pref = DWMWCP_ROUND;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &pref as *const _ as *const core::ffi::c_void,
                std::mem::size_of_val(&pref) as u32,
            );
        }
    }

    pub fn cursor_pos() -> Option<(i32, i32)> {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }

    /// Work area (left, top, right, bottom) of the monitor containing a point.
    pub fn work_area_at(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
        let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        work_area_of(monitor)
    }

    /// Work area of the monitor a window sits on.
    ///
    /// Notifications belong where the user is looking, which is the monitor of
    /// the foreground window — the pointer can be parked on a second screen
    /// while the work happens on the first one.
    pub fn work_area_of_window(raw_hwnd: isize) -> Option<(i32, i32, i32, i32)> {
        if raw_hwnd == 0 {
            return None;
        }
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        work_area_of(monitor)
    }

    fn work_area_of(monitor: HMONITOR) -> Option<(i32, i32, i32, i32)> {
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(monitor, &mut mi) }.as_bool() {
            let w = mi.rcWork;
            Some((w.left, w.top, w.right, w.bottom))
        } else {
            None
        }
    }

    pub fn foreground_hwnd() -> isize {
        unsafe { GetForegroundWindow().0 as isize }
    }

    /// Take a window out of the taskbar and the Alt-Tab switcher, and forbid it
    /// from ever becoming active.
    ///
    /// For the toast: an always-on-top card that pulls the caret out of whatever
    /// the user is typing in is not a notification, it is an interruption. With
    /// `WS_EX_NOACTIVATE` the shell shows it without touching focus, and
    /// `WS_EX_TOOLWINDOW` keeps a 72 px strip out of the window list.
    pub fn make_no_activate(raw_hwnd: isize) {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        };

        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let wanted = style | WS_EX_TOOLWINDOW.0 as isize | WS_EX_NOACTIVATE.0 as isize;
            if wanted != style {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Save dialog
// ---------------------------------------------------------------------------
//
// `GetSaveFileNameW` rather than a file-picker crate: the whole thing is one
// struct and one call, and it renders in the OS language with the OS's own
// places bar. It blocks, which is correct for a modal — the dialog runs its own
// message loop, so the window behind it keeps repainting.

/// Ask the user where to write a file. `None` means the dialog was cancelled.
///
/// `filter` uses the Win32 shape: `"Opis (*.ics)\0*.ics\0\0"` — pairs of
/// description and pattern, terminated by an empty pair.
#[cfg(windows)]
pub fn pick_save_path(
    owner: Option<isize>,
    title: &str,
    default_name: &str,
    filter: &str,
    default_ext: &str,
) -> Option<std::path::PathBuf> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OPENFILENAMEW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    // The dialog writes the chosen path back into this buffer, so it has to
    // outlive the call and start out holding the suggested name.
    let mut buffer = vec![0u16; 1024];
    let seed = wide(default_name);
    let seed_len = seed.len().min(buffer.len());
    buffer[..seed_len].copy_from_slice(&seed[..seed_len]);

    let filter_w = wide(filter);
    let title_w = wide(title);
    let ext_w = wide(default_ext);

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner.map(|h| HWND(h as *mut _)).unwrap_or_default(),
        lpstrFilter: PCWSTR(filter_w.as_ptr()),
        lpstrFile: PWSTR(buffer.as_mut_ptr()),
        nMaxFile: buffer.len() as u32,
        lpstrTitle: PCWSTR(title_w.as_ptr()),
        lpstrDefExt: PCWSTR(ext_w.as_ptr()),
        // NOCHANGEDIR matters: without it the dialog leaves the process CWD
        // somewhere in the user's folders, and a later relative path resolves
        // against the wrong place.
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if !ok.as_bool() {
        return None;
    }

    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    if len == 0 {
        return None;
    }
    Some(std::path::PathBuf::from(String::from_utf16_lossy(
        &buffer[..len],
    )))
}

#[cfg(not(windows))]
pub fn pick_save_path(
    _owner: Option<isize>,
    _title: &str,
    _default_name: &str,
    _filter: &str,
    _default_ext: &str,
) -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
mod imp {
    pub fn install(_window: &slint::Window) -> bool {
        false
    }
    pub fn install_raw(_raw_hwnd: isize) {}
    pub fn apply_round_corners(_raw_hwnd: isize) {}
    pub fn hwnd_of(_window: &slint::Window) -> Option<isize> {
        None
    }
    pub fn cursor_pos() -> Option<(i32, i32)> {
        None
    }
    pub fn work_area_at(_x: i32, _y: i32) -> Option<(i32, i32, i32, i32)> {
        None
    }
    pub fn work_area_of_window(_raw_hwnd: isize) -> Option<(i32, i32, i32, i32)> {
        None
    }
    pub fn foreground_hwnd() -> isize {
        0
    }
    pub fn make_no_activate(_raw_hwnd: isize) {}
}

#[cfg(not(windows))]
pub use imp::*;

// ---------------------------------------------------------------------------
// Focus-loss hook
// ---------------------------------------------------------------------------
//
// The tray flyout must disappear when the user clicks anywhere else. Polling
// `GetForegroundWindow` would wake the process several times a second forever;
// a subclass that reacts to `WM_KILLFOCUS` costs exactly one message per focus
// change instead.

#[cfg(windows)]
mod focus_lost {
    use std::sync::OnceLock;

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};

    const WM_KILLFOCUS: u32 = 0x0008;
    const SUBCLASS_ID: usize = 0x4C42_5246; // "LBRF"

    static CALLBACK: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

    unsafe extern "system" fn focus_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        if msg == WM_KILLFOCUS {
            if let Some(callback) = CALLBACK.get() {
                callback();
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    pub fn install(raw_hwnd: isize, callback: impl Fn() + Send + Sync + 'static) {
        let _ = CALLBACK.set(Box::new(callback));
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        unsafe {
            let _ = SetWindowSubclass(hwnd, Some(focus_proc), SUBCLASS_ID, 0);
        }
    }
}

#[cfg(windows)]
pub use focus_lost::install as on_focus_lost;

#[cfg(not(windows))]
pub fn on_focus_lost(_raw_hwnd: isize, _callback: impl Fn() + Send + Sync + 'static) {}

// ---------------------------------------------------------------------------
// Deferred installation
// ---------------------------------------------------------------------------
//
// Slint only exposes the platform handle once the backend has realised the
// window, which happens inside the event loop — after `main()` has already set
// everything up. A one-shot call therefore always misses; this retries from a
// timer until the handle appears (typically the first or second tick).

#[cfg(windows)]
pub fn install_when_ready<C: slint::ComponentHandle + 'static>(weak: slint::Weak<C>) {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    thread_local! {
        /// Stopped timers stay here for the lifetime of the process; there are
        /// at most two of them and they cost one allocation each.
        static RETRY_TIMERS: RefCell<Vec<slint::Timer>> = const { RefCell::new(Vec::new()) };
    }

    let attempts = Rc::new(Cell::new(0u32));
    let timer = slint::Timer::default();

    {
        let attempts = attempts.clone();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(60),
            move || {
                attempts.set(attempts.get() + 1);

                let done = match weak.upgrade() {
                    Some(component) => install(component.window()),
                    None => true,
                };

                if done || attempts.get() > 50 {
                    if !done {
                        log::warn!(
                            "window chrome: no Win32 handle after 3 s — the window stays fixed"
                        );
                    }
                    RETRY_TIMERS.with(|timers| {
                        for timer in timers.borrow().iter() {
                            timer.stop();
                        }
                    });
                }
            },
        );
    }

    RETRY_TIMERS.with(|timers| timers.borrow_mut().push(timer));
}

#[cfg(not(windows))]
pub fn install_when_ready<C: slint::ComponentHandle + 'static>(_weak: slint::Weak<C>) {}
