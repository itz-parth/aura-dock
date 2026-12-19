use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{debug, warn};

pub const FLYOUT_LOGICAL_WIDTH: f32 = 380.0;
pub const FLYOUT_LOGICAL_HEIGHT: f32 = 540.0;
const MARGIN_LOGICAL: f32 = 12.0;
const CLICK_DEBOUNCE_MS: u64 = 150;

/// Shared state between the Win32 WndProc hook and the Slint UI controller.
#[derive(Debug)]
pub struct FlyoutSharedState {
    pub is_visible: bool,
    pub last_hidden_at: Option<Instant>,
    pub theme_dirty: bool,
    pub wake_requested: bool,
    pub visibility_changed: Option<bool>,
}

impl Default for FlyoutSharedState {
    fn default() -> Self {
        Self {
            is_visible: false,
            last_hidden_at: None,
            theme_dirty: false,
            wake_requested: false,
            visibility_changed: None,
        }
    }
}

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GetCursorPos, GetWindowLongPtrW, RegisterWindowMessageW,
        SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE, GWL_STYLE,
        GWLP_WNDPROC, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SWP_SHOWWINDOW, SW_HIDE, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE, WM_SETTINGCHANGE, WNDPROC,
        WS_CAPTION, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_POPUP, WS_THICKFRAME,
    };

    use crate::ui::theme;

    struct HookContext {
        prev_wndproc: isize,
        wake_msg: u32,
        shared: Arc<Mutex<FlyoutSharedState>>,
    }

    static HOOK_CTX: OnceLock<HookContext> = OnceLock::new();

    unsafe extern "system" fn flyout_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if let Some(ctx) = HOOK_CTX.get() {
            if msg == WM_ACTIVATE {
                let active_state = (wparam.0 & 0xFFFF) as u32;
                if active_state == WA_INACTIVE {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    if let Ok(mut guard) = ctx.shared.lock() {
                        if guard.is_visible {
                            guard.is_visible = false;
                            guard.last_hidden_at = Some(Instant::now());
                            guard.visibility_changed = Some(false);
                        }
                    }
                }
            } else if msg == WM_CLOSE {
                let _ = ShowWindow(hwnd, SW_HIDE);
                if let Ok(mut guard) = ctx.shared.lock() {
                    if guard.is_visible {
                        guard.is_visible = false;
                        guard.last_hidden_at = Some(Instant::now());
                        guard.visibility_changed = Some(false);
                    }
                }
                return LRESULT(0);
            } else if msg == WM_SETTINGCHANGE {
                if theme::is_immersive_dark_setting_change(lparam) {
                    if let Ok(mut guard) = ctx.shared.lock() {
                        guard.theme_dirty = true;
                    }
                }
            } else if ctx.wake_msg != 0 && msg == ctx.wake_msg {
                if let Ok(mut guard) = ctx.shared.lock() {
                    guard.wake_requested = true;
                }
            }

            let prev: WNDPROC = std::mem::transmute(ctx.prev_wndproc);
            return CallWindowProcW(prev, hwnd, msg, wparam, lparam);
        }

        LRESULT(0)
    }

    /// Win32 flyout controller wrapping the Slint window's `HWND`.
    pub struct FlyoutWindow {
        hwnd: HWND,
        slint_window: slint::WindowHandle,
        shared: Arc<Mutex<FlyoutSharedState>>,
    }

    impl FlyoutWindow {
        /// Configures `WS_POPUP | WS_EX_TOOLWINDOW`, DWM rounded corners, dark mode,
        /// Mica/Acrylic backdrop, and installs the `WM_ACTIVATE` / `WM_SETTINGCHANGE` hook.
        pub fn attach(
            slint_window: &slint::Window,
            is_dark: bool,
            shared: Arc<Mutex<FlyoutSharedState>>,
        ) -> Option<Self> {
            let wh = slint_window.window_handle();
            let raw = match wh.window_handle() {
                Ok(handle) => handle,
                Err(err) => {
                    warn!("slint_window.window_handle() failed: {err:?}");
                    return None;
                }
            };
            let hwnd = match raw.as_raw() {
                RawWindowHandle::Win32(h) => HWND(h.hwnd.get() as *mut c_void),
                other => {
                    warn!("Expected Win32 raw window handle, got: {other:?}");
                    return None;
                }
            };

            // SAFETY: `hwnd` is a valid Win32 window handle owned by the Slint/winit main thread.
            unsafe {
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                let new_style = (style
                    & !(WS_CAPTION.0 as isize)
                    & !(WS_THICKFRAME.0 as isize))
                    | (WS_POPUP.0 as isize);
                SetWindowLongPtrW(hwnd, GWL_STYLE, new_style);

                let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let new_ex_style =
                    (ex_style & !(WS_EX_APPWINDOW.0 as isize)) | (WS_EX_TOOLWINDOW.0 as isize);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex_style);

                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
                );

                let corner_pref = DWMWCP_ROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &corner_pref as *const DWM_WINDOW_CORNER_PREFERENCE as *const c_void,
                    std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );

                // Register single-instance wake message
                let wake_wide: Vec<u16> = "RustYtmWidget_Wake\0".encode_utf16().collect();
                let wake_msg = RegisterWindowMessageW(PCWSTR(wake_wide.as_ptr()));

                let prev_wndproc = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
                if HOOK_CTX
                    .set(HookContext {
                        prev_wndproc,
                        wake_msg,
                        shared: Arc::clone(&shared),
                    })
                    .is_ok()
                {
                    SetWindowLongPtrW(hwnd, GWLP_WNDPROC, flyout_wndproc as *const () as isize);
                }

                // Start hidden at boot
                let _ = ShowWindow(hwnd, SW_HIDE);
            }

            let flyout = Self {
                hwnd,
                slint_window: wh,
                shared,
            };
            flyout.apply_theme(is_dark);
            Some(flyout)
        }

        /// Applies DWM dark mode attribute and Mica (with Acrylic fallback) backdrop.
        pub fn apply_theme(&self, is_dark: bool) {
            // SAFETY: `self.hwnd` is valid on the UI thread.
            unsafe {
                let dark_val = BOOL::from(is_dark);
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    &dark_val as *const BOOL as *const c_void,
                    std::mem::size_of::<BOOL>() as u32,
                );
            }

            if let Err(err) = window_vibrancy::apply_mica(&self.slint_window, Some(is_dark)) {
                debug!("apply_mica unavailable ({err:?}), falling back to acrylic");
                let tint = if is_dark {
                    (32, 32, 32, 185)
                } else {
                    (243, 243, 243, 185)
                };
                if let Err(acr_err) = window_vibrancy::apply_acrylic(&self.slint_window, Some(tint))
                {
                    warn!("apply_acrylic fallback also failed: {acr_err:?}");
                }
            }
        }

        /// Shows and positions the flyout above the taskbar near the cursor using `rcWork`.
        pub fn show_at_cursor(&self) {
            // SAFETY: Win32 monitor/cursor/window calls on the main UI thread.
            unsafe {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);

                let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let _ = GetMonitorInfoW(hmon, &mut info);
                let rc = info.rcWork;

                let dpi = GetDpiForWindow(self.hwnd);
                let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };

                let phys_w = (FLYOUT_LOGICAL_WIDTH * scale).round() as i32;
                let phys_h = (FLYOUT_LOGICAL_HEIGHT * scale).round() as i32;
                let margin = (MARGIN_LOGICAL * scale).round() as i32;

                let min_x = rc.left + margin;
                let max_x = (rc.right - phys_w - margin).max(min_x);
                let x = (pt.x - phys_w / 2).clamp(min_x, max_x);
                let y = (rc.bottom - phys_h - margin).max(rc.top + margin);

                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    phys_w,
                    phys_h,
                    SWP_SHOWWINDOW,
                );
                let _ = SetForegroundWindow(self.hwnd);
            }

            if let Ok(mut guard) = self.shared.lock() {
                guard.is_visible = true;
                guard.visibility_changed = Some(true);
            }
        }

        /// Hides the flyout and records `last_hidden_at` for 150ms click-toggle debounce.
        pub fn hide(&self) {
            // SAFETY: `self.hwnd` is valid on the UI thread.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            if let Ok(mut guard) = self.shared.lock() {
                guard.is_visible = false;
                guard.last_hidden_at = Some(Instant::now());
                guard.visibility_changed = Some(false);
            }
        }

        /// Toggles flyout visibility while respecting the 150ms `WA_INACTIVE` click-toggle debounce.
        pub fn toggle(&self) {
            let (is_visible, recently_hidden) = self
                .shared
                .lock()
                .map(|g| {
                    let recent = g
                        .last_hidden_at
                        .map(|t| t.elapsed() < Duration::from_millis(CLICK_DEBOUNCE_MS))
                        .unwrap_or(false);
                    (g.is_visible, recent)
                })
                .unwrap_or((false, false));

            if is_visible {
                self.hide();
            } else if !recently_hidden {
                self.show_at_cursor();
            }
        }

        pub fn is_visible(&self) -> bool {
            self.shared.lock().map(|g| g.is_visible).unwrap_or(false)
        }

        pub fn hwnd_isize(&self) -> isize {
            self.hwnd.0 as isize
        }
    }
}

#[cfg(windows)]
pub use win32::FlyoutWindow;

#[cfg(not(windows))]
pub struct FlyoutWindow {
    shared: Arc<Mutex<FlyoutSharedState>>,
}

#[cfg(not(windows))]
impl FlyoutWindow {
    pub fn attach(
        _slint_window: &slint::Window,
        _is_dark: bool,
        shared: Arc<Mutex<FlyoutSharedState>>,
    ) -> Option<Self> {
        Some(Self { shared })
    }

    pub fn apply_theme(&self, _is_dark: bool) {}

    pub fn show_at_cursor(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.is_visible = true;
            guard.visibility_changed = Some(true);
        }
    }

    pub fn hide(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.is_visible = false;
            guard.last_hidden_at = Some(Instant::now());
            guard.visibility_changed = Some(false);
        }
    }

    pub fn toggle(&self) {
        let is_vis = self.is_visible();
        if is_vis {
            self.hide();
        } else {
            self.show_at_cursor();
        }
    }

    pub fn is_visible(&self) -> bool {
        self.shared.lock().map(|g| g.is_visible).unwrap_or(false)
    }

    pub fn hwnd_isize(&self) -> isize {
        0
    }
}
