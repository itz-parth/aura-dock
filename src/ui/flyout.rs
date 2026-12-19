use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use crate::ui::pill::Rect;

pub const FLYOUT_LOGICAL_WIDTH: f32 = 396.0;
pub const FLYOUT_LOGICAL_HEIGHT: f32 = 580.0;
const MARGIN_LOGICAL: f32 = 12.0;
pub const CLICK_DEBOUNCE_MS: u64 = 150;

/// Single-instance wake message name shared across Aura-Dock windows.
pub const WAKE_MESSAGE_NAME: &str = "AuraDock_Wake";

/// Pure helper checking whether enough time has passed since hiding to reopen the flyout.
/// Prevents a click on the tray icon or taskbar pill from triggering `WA_INACTIVE` hide
/// followed immediately by a reopen on the same click.
pub fn should_reopen_after_hide(last_hidden_at: Option<Instant>, now: Instant) -> bool {
    match last_hidden_at {
        Some(t) => now.saturating_duration_since(t) >= Duration::from_millis(CLICK_DEBOUNCE_MS),
        None => true,
    }
}

/// Shared state between the Win32 WndProc hook and the Slint UI controller.
#[derive(Debug, Default)]
pub struct FlyoutSharedState {
    pub is_visible: bool,
    pub last_hidden_at: Option<Instant>,
    pub theme_dirty: bool,
    pub wake_requested: bool,
    pub visibility_changed: Option<bool>,
}

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::LazyLock;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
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

    /// Action returned by a per-HWND message hook callback.
    pub enum HookResult {
        /// Forward the message to the previous WndProc.
        PassThrough,
        /// Consume the message and return this `LRESULT` directly.
        Return(LRESULT),
    }

    /// Callback invoked for every message received by a hooked Win32 window.
    pub type WindowHookCallback = Arc<dyn Fn(u32, WPARAM, LPARAM) -> HookResult + Send + Sync>;

    /// Per-HWND subclass state stored in the thread-safe global registry.
    pub struct WindowHookState {
        pub prev_wndproc: isize,
        pub callback: WindowHookCallback,
    }

    static HOOK_REGISTRY: LazyLock<Mutex<HashMap<isize, WindowHookState>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    unsafe extern "system" fn shared_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let key = hwnd.0 as isize;
        // Clone the Arc and copy prev_wndproc, then drop the registry lock BEFORE invoking
        // the callback or CallWindowProcW to avoid deadlocks on re-entrant messages.
        let entry = HOOK_REGISTRY
            .lock()
            .ok()
            .and_then(|map| map.get(&key).map(|s| (s.prev_wndproc, Arc::clone(&s.callback))));

        if let Some((prev_wndproc, callback)) = entry {
            if let HookResult::Return(res) = callback(msg, wparam, lparam) {
                return res;
            }
            let prev: WNDPROC = std::mem::transmute(prev_wndproc);
            return CallWindowProcW(prev, hwnd, msg, wparam, lparam);
        }

        LRESULT(0)
    }

    /// Registers a per-HWND WndProc hook in the thread-safe global registry.
    ///
    /// Safe to call independently for multiple windows (e.g. Flyout and Taskbar Pill).
    pub fn register_window_hook(hwnd: HWND, callback: WindowHookCallback) -> bool {
        let key = hwnd.0 as isize;
        if key == 0 {
            return false;
        }

        let mut map = match HOOK_REGISTRY.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };

        if let Some(existing) = map.get_mut(&key) {
            existing.callback = callback;
            return true;
        }

        // SAFETY: `hwnd` is a valid Win32 window handle owned by the calling UI thread.
        let prev_wndproc = unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) };
        if prev_wndproc == 0 {
            return false;
        }

        map.insert(
            key,
            WindowHookState {
                prev_wndproc,
                callback,
            },
        );
        drop(map);

        // SAFETY: Replacing GWLP_WNDPROC with our dispatch trampoline after recording `prev_wndproc`.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, shared_wndproc as *const () as isize);
        }
        true
    }

    /// Restores the original WndProc for `hwnd` and removes it from the registry.
    pub fn remove_window_hook(hwnd: HWND) {
        let key = hwnd.0 as isize;
        if key == 0 {
            return;
        }

        let removed = HOOK_REGISTRY.lock().ok().and_then(|mut map| map.remove(&key));
        if let Some(state) = removed {
            // SAFETY: Restoring the saved original WndProc for `hwnd`.
            unsafe {
                let current = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
                if current == shared_wndproc as *const () as isize {
                    SetWindowLongPtrW(hwnd, GWLP_WNDPROC, state.prev_wndproc);
                }
            }
        }
    }

    /// Registers/returns the single-instance `AuraDock_Wake` Win32 message ID.
    pub fn wake_message_id() -> u32 {
        let wake_wide: Vec<u16> = format!("{WAKE_MESSAGE_NAME}\0").encode_utf16().collect();
        // SAFETY: null-terminated UTF-16 string passed to `RegisterWindowMessageW`.
        unsafe { RegisterWindowMessageW(PCWSTR(wake_wide.as_ptr())) }
    }

    /// Win32 flyout controller wrapping the Slint window's `HWND`.
    pub struct FlyoutWindow {
        hwnd: HWND,
        slint_window: slint::WindowHandle,
        shared: Arc<Mutex<FlyoutSharedState>>,
    }

    impl Drop for FlyoutWindow {
        fn drop(&mut self) {
            remove_window_hook(self.hwnd);
        }
    }

    impl FlyoutWindow {
        /// Configures `WS_POPUP | WS_EX_TOOLWINDOW`, DWM rounded corners, dark mode,
        /// Mica/Acrylic backdrop, and installs the per-HWND `WM_ACTIVATE` / `WM_SETTINGCHANGE` hook.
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
            }

            let wake_msg = wake_message_id();
            let shared_cb = Arc::clone(&shared);
            let hwnd_val = hwnd.0 as isize;
            let callback: WindowHookCallback = Arc::new(move |msg, wparam, lparam| {
                let hwnd = HWND(hwnd_val as *mut c_void);
                if msg == WM_ACTIVATE {
                    let active_state = (wparam.0 & 0xFFFF) as u32;
                    if active_state == WA_INACTIVE {
                        // SAFETY: valid HWND on the UI thread.
                        unsafe {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        }
                        if let Ok(mut guard) = shared_cb.lock() {
                            if guard.is_visible {
                                guard.is_visible = false;
                                guard.last_hidden_at = Some(Instant::now());
                                guard.visibility_changed = Some(false);
                            }
                        }
                    }
                } else if msg == WM_CLOSE {
                    // SAFETY: valid HWND on the UI thread.
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    if let Ok(mut guard) = shared_cb.lock() {
                        if guard.is_visible {
                            guard.is_visible = false;
                            guard.last_hidden_at = Some(Instant::now());
                            guard.visibility_changed = Some(false);
                        }
                    }
                    return HookResult::Return(LRESULT(0));
                } else if msg == WM_SETTINGCHANGE {
                    if theme::is_immersive_dark_setting_change(lparam) {
                        if let Ok(mut guard) = shared_cb.lock() {
                            guard.theme_dirty = true;
                        }
                    }
                } else if wake_msg != 0 && msg == wake_msg {
                    if let Ok(mut guard) = shared_cb.lock() {
                        guard.wake_requested = true;
                    }
                }
                HookResult::PassThrough
            });

            register_window_hook(hwnd, callback);

            // Start hidden at boot
            // SAFETY: valid HWND on the UI thread.
            unsafe {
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
                    (20, 22, 34, 195)
                } else {
                    (244, 246, 252, 200)
                };
                if let Err(acr_err) = window_vibrancy::apply_acrylic(&self.slint_window, Some(tint))
                {
                    warn!("apply_acrylic fallback also failed: {acr_err:?}");
                }
            }
        }

        /// Shows and positions the flyout directly above `anchor_rect` (e.g. the taskbar pill),
        /// anchored at `x = anchor_rect.left`, `y = anchor_rect.top - flyout_h - margin`,
        /// clamped to the monitor's `rcWork`.
        pub fn show_anchored_to_rect(&self, anchor_rect: Rect) {
            let anchor: RECT = anchor_rect.into();
            // SAFETY: Win32 monitor/window calls on the main UI thread.
            unsafe {
                let hmon = MonitorFromRect(&anchor, MONITOR_DEFAULTTONEAREST);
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
                let x = anchor.left.clamp(min_x, max_x);

                let min_y = rc.top + margin;
                let max_y = (rc.bottom - phys_h - margin).max(min_y);
                let y = (anchor.top - phys_h - margin).clamp(min_y, max_y);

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

        /// Toggles flyout visibility near cursor while respecting the 150ms `WA_INACTIVE` debounce.
        pub fn toggle(&self) {
            let (is_visible, can_reopen) = self
                .shared
                .lock()
                .map(|g| (g.is_visible, should_reopen_after_hide(g.last_hidden_at, Instant::now())))
                .unwrap_or((false, true));

            if is_visible {
                self.hide();
            } else if can_reopen {
                self.show_at_cursor();
            }
        }

        /// Toggles flyout visibility anchored to `anchor_rect` (e.g. taskbar pill click),
        /// respecting the 150ms `WA_INACTIVE` debounce so clicking the pill closes cleanly.
        pub fn toggle_anchored_to_rect(&self, anchor_rect: Rect) {
            let (is_visible, can_reopen) = self
                .shared
                .lock()
                .map(|g| (g.is_visible, should_reopen_after_hide(g.last_hidden_at, Instant::now())))
                .unwrap_or((false, true));

            if is_visible {
                self.hide();
            } else if can_reopen {
                self.show_anchored_to_rect(anchor_rect);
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
pub use win32::{
    register_window_hook, remove_window_hook, FlyoutWindow, HookResult, WindowHookCallback,
};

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

    pub fn show_anchored_to_rect(&self, _anchor_rect: Rect) {
        self.show_at_cursor();
    }

    pub fn hide(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.is_visible = false;
            guard.last_hidden_at = Some(Instant::now());
            guard.visibility_changed = Some(false);
        }
    }

    pub fn toggle(&self) {
        let (is_visible, can_reopen) = self
            .shared
            .lock()
            .map(|g| (g.is_visible, should_reopen_after_hide(g.last_hidden_at, Instant::now())))
            .unwrap_or((false, true));

        if is_visible {
            self.hide();
        } else if can_reopen {
            self.show_at_cursor();
        }
    }

    pub fn toggle_anchored_to_rect(&self, anchor_rect: Rect) {
        let (is_visible, can_reopen) = self
            .shared
            .lock()
            .map(|g| (g.is_visible, should_reopen_after_hide(g.last_hidden_at, Instant::now())))
            .unwrap_or((false, true));

        if is_visible {
            self.hide();
        } else if can_reopen {
            self.show_anchored_to_rect(anchor_rect);
        }
    }

    pub fn is_visible(&self) -> bool {
        self.shared.lock().map(|g| g.is_visible).unwrap_or(false)
    }

    pub fn hwnd_isize(&self) -> isize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_allows_reopen_when_never_hidden() {
        assert!(should_reopen_after_hide(None, Instant::now()));
    }

    #[test]
    fn debounce_blocks_immediate_reopen_within_150ms() {
        let t0 = Instant::now();
        assert!(!should_reopen_after_hide(
            Some(t0),
            t0 + Duration::from_millis(50)
        ));
        assert!(!should_reopen_after_hide(
            Some(t0),
            t0 + Duration::from_millis(149)
        ));
        assert!(should_reopen_after_hide(
            Some(t0),
            t0 + Duration::from_millis(150)
        ));
        assert!(should_reopen_after_hide(
            Some(t0),
            t0 + Duration::from_millis(300)
        ));
    }
}
