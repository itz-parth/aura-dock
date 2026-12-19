use std::sync::{Arc, Mutex};

use tracing::{debug, warn};

/// Logical default width of the taskbar pill widget in DIPs.
pub const PILL_LOGICAL_WIDTH: f32 = 300.0;
/// Minimum logical width when clamped against a left-aligned Start button or narrow taskbar.
pub const PILL_MIN_LOGICAL_WIDTH: f32 = 140.0;
/// Minimum and maximum logical height of the taskbar pill widget.
pub const PILL_MIN_LOGICAL_HEIGHT: f32 = 38.0;
pub const PILL_MAX_LOGICAL_HEIGHT: f32 = 44.0;
/// Horizontal/vertical margin in logical pixels inside the taskbar.
const PILL_MARGIN_LOGICAL: f32 = 8.0;
/// Gap preserved between the pill's right edge and a left-aligned Start button.
const START_GAP_LOGICAL: f32 = 8.0;

/// Platform-independent integer rectangle matching Win32 `RECT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

/// Computes the physical screen rectangle for the left-side taskbar pill widget.
///
/// - Anchored at `x = taskbar_rect.left + scale(8)`
/// - Vertically centered inside `taskbar_rect`
/// - `height = (taskbar_height - scale(8)).clamp(scale(38), scale(44))` (never exceeding `taskbar_height`)
/// - `width` targets `scale(300)` logical px, clamped so it never overlaps `start_btn_left`
///   (if known) or extends past the right edge of `taskbar_rect`.
pub fn compute_pill_rect(
    taskbar_rect: Rect,
    dpi_scale: f32,
    start_btn_left: Option<i32>,
) -> Rect {
    let scale = if dpi_scale.is_finite() && dpi_scale > 0.0 {
        dpi_scale
    } else {
        1.0
    };
    let s = |logical: f32| -> i32 { (logical * scale).round() as i32 };

    let margin = s(PILL_MARGIN_LOGICAL);
    let tb_w = taskbar_rect.width().max(0);
    let tb_h = taskbar_rect.height().max(0);

    let min_h = s(PILL_MIN_LOGICAL_HEIGHT);
    let max_h = s(PILL_MAX_LOGICAL_HEIGHT);
    let height = if tb_h <= 0 {
        min_h
    } else {
        (tb_h - margin).clamp(min_h, max_h).min(tb_h)
    };

    let x = taskbar_rect.left + margin;
    let y = taskbar_rect.top + (tb_h - height) / 2;

    let desired_w = s(PILL_LOGICAL_WIDTH);
    let min_w = s(PILL_MIN_LOGICAL_WIDTH);
    let gap = s(START_GAP_LOGICAL);

    // Available width inside taskbar bounds
    let max_w_taskbar = (tb_w - margin * 2).max(0);
    let mut width = desired_w.min(max_w_taskbar);

    // Clamp so pill never overlaps a left-aligned Start button
    if let Some(start_left) = start_btn_left {
        let max_w_start = (start_left - gap - x).max(0);
        if max_w_start < width {
            width = max_w_start;
        }
    }

    // Only enforce minimum width when space actually permits (avoid overflowing narrow bounds).
    if width < min_w && max_w_taskbar >= min_w && start_btn_left.map(|sl| sl - gap - x >= min_w).unwrap_or(true) {
        width = min_w;
    }

    Rect::new(x, y, x + width, y + height)
}

/// Returns `true` if `taskbar_rect` overlaps `monitor_rect` by at least `min_overlap_px`
/// on both axes. Used to detect when a Windows auto-hide taskbar slides off-screen.
pub fn taskbar_intersects_monitor(taskbar_rect: Rect, monitor_rect: Rect, min_overlap_px: i32) -> bool {
    let overlap_x = taskbar_rect.right.min(monitor_rect.right) - taskbar_rect.left.max(monitor_rect.left);
    let overlap_y = taskbar_rect.bottom.min(monitor_rect.bottom) - taskbar_rect.top.max(monitor_rect.top);
    overlap_x >= min_overlap_px && overlap_y >= min_overlap_px
}

/// Shared flags between the Win32 WndProc hook for the taskbar pill and the Slint UI controller.
#[derive(Debug, Default)]
pub struct PillSharedState {
    pub theme_dirty: bool,
    pub layout_dirty: bool,
    pub is_visible: bool,
    pub is_hidden_for_fullscreen: bool,
}

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::ffi::c_void;

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{BOOL, HWND, LRESULT, RECT};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Shell::{
        SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, FindWindowW, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
        GetWindow, GetWindowLongPtrW, GetWindowRect, IsWindowVisible, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, GWL_EXSTYLE, GWL_STYLE, GW_HWNDPREV, HWND_TOPMOST,
        MA_NOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE,
        SW_SHOWNOACTIVATE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_MOUSEACTIVATE, WM_SETTINGCHANGE,
        WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_THICKFRAME,
    };

    use crate::ui::flyout::{register_window_hook, remove_window_hook, HookResult, WindowHookCallback};
    use crate::ui::theme;

    impl From<RECT> for Rect {
        fn from(r: RECT) -> Self {
            Self {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            }
        }
    }

    impl From<Rect> for RECT {
        fn from(r: Rect) -> Self {
            Self {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            }
        }
    }

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Queries the primary Windows 11 taskbar (`Shell_TrayWnd`) rectangle and DPI scale.
    fn query_taskbar_rect_and_dpi() -> Option<(HWND, Rect, f32)> {
        let class_name = wide_null("Shell_TrayWnd");
        // SAFETY: `class_name` is null-terminated UTF-16.
        let tray = unsafe { FindWindowW(PCWSTR(class_name.as_ptr()), PCWSTR::null()).ok()? };
        if tray.0.is_null() {
            return None;
        }
        let mut rect = RECT::default();
        // SAFETY: valid HWND returned by `FindWindowW`.
        unsafe {
            GetWindowRect(tray, &mut rect).ok()?;
        }
        let dpi = unsafe { GetDpiForWindow(tray) };
        let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
        Some((tray, rect.into(), scale))
    }

    /// Best-effort lookup of the Start button's left edge on `Shell_TrayWnd` so the pill
    /// never overlaps a left-aligned Windows 11 taskbar.
    fn query_start_button_left(tray: HWND) -> Option<i32> {
        let start_class = wide_null("Start");
        // SAFETY: `tray` is valid and `start_class` is null-terminated UTF-16.
        unsafe {
            let start = FindWindowExW(tray, HWND::default(), PCWSTR(start_class.as_ptr()), PCWSTR::null()).ok()?;
            if start.0.is_null() {
                return None;
            }
            let mut rc = RECT::default();
            GetWindowRect(start, &mut rc).ok()?;
            // Ignore zero-sized hidden dummy Start windows
            if rc.right <= rc.left {
                return None;
            }
            Some(rc.left)
        }
    }

    /// Returns `true` when `Shell_TrayWnd` is visible and overlaps the primary monitor
    /// (returns `false` when an auto-hide taskbar has slid off-screen).
    fn is_taskbar_on_screen() -> bool {
        let class_name = wide_null("Shell_TrayWnd");
        // SAFETY: Win32 read-only window/monitor queries on the UI thread.
        unsafe {
            let Ok(tray) = FindWindowW(PCWSTR(class_name.as_ptr()), PCWSTR::null()) else {
                return false;
            };
            if tray.0.is_null() || !IsWindowVisible(tray).as_bool() {
                return false;
            }
            let mut tb_rc = RECT::default();
            if GetWindowRect(tray, &mut tb_rc).is_err() {
                return false;
            }
            let hmon = MonitorFromWindow(tray, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut info).as_bool() {
                return false;
            }
            taskbar_intersects_monitor(tb_rc.into(), info.rcMonitor.into(), 4)
        }
    }

    /// Returns `true` if a fullscreen application is currently active on the primary monitor.
    pub fn is_fullscreen_active() -> bool {
        // SAFETY: Win32 shell/window queries on the UI thread.
        unsafe {
            if let Ok(state) = SHQueryUserNotificationState() {
                if state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE {
                    return true;
                }
            }

            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return false;
            }
            if fg == GetShellWindow() || fg == GetDesktopWindow() {
                return false;
            }

            let tray_class = wide_null("Shell_TrayWnd");
            if let Ok(tray) = FindWindowW(PCWSTR(tray_class.as_ptr()), PCWSTR::null()) {
                if fg == tray {
                    return false;
                }
            }

            // Ignore normal titled/maximized windows (e.g. browsers, IDEs) — only borderless
            // windows covering the full monitor count as true fullscreen.
            let fg_style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
            if (fg_style & WS_CAPTION.0) == WS_CAPTION.0 {
                return false;
            }

            let mut win_rc = RECT::default();
            if GetWindowRect(fg, &mut win_rc).is_err() {
                return false;
            }

            let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut info).as_bool() {
                return false;
            }

            let m = info.rcMonitor;
            win_rc.left <= m.left
                && win_rc.top <= m.top
                && win_rc.right >= m.right
                && win_rc.bottom >= m.bottom
        }
    }

    /// Win32 taskbar pill controller wrapping the Slint `TaskbarPill` window's `HWND`.
    ///
    /// Uses `WS_POPUP` + `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` and returns `MA_NOACTIVATE`
    /// from `WM_MOUSEACTIVATE` so clicking inline controls never steals focus.
    pub struct PillWindow {
        hwnd: HWND,
        slint_window: slint::WindowHandle,
        shared: Arc<Mutex<PillSharedState>>,
        last_rect: Mutex<Option<RECT>>,
    }

    impl Drop for PillWindow {
        fn drop(&mut self) {
            remove_window_hook(self.hwnd);
        }
    }

    impl PillWindow {
        /// Configures `WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, rounded corners,
        /// theme-matched backdrop, and registers the per-HWND hook for `WM_SETTINGCHANGE`,
        /// `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, and `WM_MOUSEACTIVATE`.
        pub fn attach(
            slint_window: &slint::Window,
            is_dark: bool,
            shared: Arc<Mutex<PillSharedState>>,
        ) -> Option<Self> {
            let wh = slint_window.window_handle();
            let raw = match wh.window_handle() {
                Ok(handle) => handle,
                Err(err) => {
                    warn!("pill slint_window.window_handle() failed: {err:?}");
                    return None;
                }
            };
            let hwnd = match raw.as_raw() {
                RawWindowHandle::Win32(h) => HWND(h.hwnd.get() as *mut c_void),
                other => {
                    warn!("Expected Win32 raw window handle for pill, got: {other:?}");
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
                let new_ex_style = (ex_style & !(WS_EX_APPWINDOW.0 as isize))
                    | (WS_EX_TOOLWINDOW.0 as isize)
                    | (WS_EX_NOACTIVATE.0 as isize);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex_style);

                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );

                let corner_pref = DWMWCP_ROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &corner_pref as *const DWM_WINDOW_CORNER_PREFERENCE as *const c_void,
                    std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
                );
            }

            let shared_cb = Arc::clone(&shared);
            let callback: WindowHookCallback = Arc::new(move |msg, _wparam, lparam| {
                match msg {
                    WM_MOUSEACTIVATE => {
                        return HookResult::Return(LRESULT(MA_NOACTIVATE as isize));
                    }
                    WM_SETTINGCHANGE => {
                        if theme::is_immersive_dark_setting_change(lparam) {
                            if let Ok(mut guard) = shared_cb.lock() {
                                guard.theme_dirty = true;
                            }
                        } else {
                            // Taskbar settings / work-area changes can shift Shell_TrayWnd
                            if let Ok(mut guard) = shared_cb.lock() {
                                guard.layout_dirty = true;
                            }
                        }
                    }
                    WM_DISPLAYCHANGE | WM_DPICHANGED => {
                        if let Ok(mut guard) = shared_cb.lock() {
                            guard.layout_dirty = true;
                        }
                    }
                    _ => {}
                }
                HookResult::PassThrough
            });

            register_window_hook(hwnd, callback);

            let pill = Self {
                hwnd,
                slint_window: wh,
                shared,
                last_rect: Mutex::new(None),
            };
            pill.apply_theme(is_dark);
            pill.reanchor();
            Some(pill)
        }

        /// Applies DWM dark mode frame attribute and theme-matched acrylic backdrop.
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

            let tint = if is_dark {
                (20, 22, 34, 210)
            } else {
                (244, 246, 252, 220)
            };
            if let Err(err) = window_vibrancy::apply_acrylic(&self.slint_window, Some(tint)) {
                debug!("pill apply_acrylic unavailable: {err:?}");
            }
        }

        /// Re-queries `Shell_TrayWnd`, Start button bounds, and monitor DPI,
        /// then repositions the pill if its computed rect changed.
        pub fn reanchor(&self) -> bool {
            let Some((tray, tb_rect, dpi_scale)) = query_taskbar_rect_and_dpi() else {
                return false;
            };
            let start_left = query_start_button_left(tray);
            let target: RECT = compute_pill_rect(tb_rect, dpi_scale, start_left).into();

            if target.right <= target.left || target.bottom <= target.top {
                return false;
            }

            let changed = self
                .last_rect
                .lock()
                .map(|prev| {
                    prev.map(|p| {
                        p.left != target.left
                            || p.top != target.top
                            || p.right != target.right
                            || p.bottom != target.bottom
                    })
                    .unwrap_or(true)
                })
                .unwrap_or(true);

            if changed {
                // SAFETY: `self.hwnd` is valid on the UI thread; keep topmost without stealing focus.
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        target.left,
                        target.top,
                        target.right - target.left,
                        target.bottom - target.top,
                        SWP_NOACTIVATE,
                    );
                }
                if let Ok(mut guard) = self.last_rect.lock() {
                    *guard = Some(target);
                }
            }
            changed
        }

        /// Raises the pill above `Shell_TrayWnd` only if the taskbar moved ahead of it in z-order.
        pub fn ensure_above_taskbar(&self) {
            let class_name = wide_null("Shell_TrayWnd");
            // SAFETY: valid HWNDs on the UI thread; read-only z-order walk bounded by a small cap.
            unsafe {
                let Ok(tray) = FindWindowW(PCWSTR(class_name.as_ptr()), PCWSTR::null()) else {
                    return;
                };
                if tray.0.is_null() || !IsWindowVisible(tray).as_bool() {
                    return;
                }
                let mut cur = tray;
                let mut found_above = false;
                for _ in 0..16 {
                    let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                        break;
                    };
                    if prev.0.is_null() {
                        break;
                    }
                    if prev == self.hwnd {
                        found_above = true;
                        break;
                    }
                    cur = prev;
                }
                if !found_above {
                    let _ = SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
        }

        /// Shows the pill without activating it (`SW_SHOWNOACTIVATE`) and keeps it topmost.
        pub fn show(&self) {
            self.reanchor();
            // SAFETY: valid HWND on the UI thread.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            if let Ok(mut guard) = self.shared.lock() {
                guard.is_visible = true;
                guard.is_hidden_for_fullscreen = false;
            }
        }

        /// Hides the pill window.
        pub fn hide(&self) {
            // SAFETY: valid HWND on the UI thread.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            if let Ok(mut guard) = self.shared.lock() {
                guard.is_visible = false;
            }
        }

        /// Updates pill visibility based on user preference (`enabled`) and fullscreen state.
        pub fn sync_visibility(&self, enabled: bool) {
            if !enabled {
                if self.is_visible() {
                    self.hide();
                }
                if let Ok(mut guard) = self.shared.lock() {
                    guard.is_hidden_for_fullscreen = false;
                }
                return;
            }

            let fullscreen = is_fullscreen_active();
            let taskbar_shown = is_taskbar_on_screen();
            if fullscreen || !taskbar_shown {
                if self.is_visible() {
                    self.hide();
                    if let Ok(mut guard) = self.shared.lock() {
                        guard.is_hidden_for_fullscreen = fullscreen;
                    }
                    if fullscreen {
                        debug!("Taskbar pill auto-hidden for fullscreen app");
                    } else {
                        debug!("Taskbar pill auto-hidden because taskbar is off-screen");
                    }
                }
            } else {
                let was_fs = self
                    .shared
                    .lock()
                    .map(|g| g.is_hidden_for_fullscreen)
                    .unwrap_or(false);
                if was_fs || !self.is_visible() {
                    self.show();
                } else {
                    self.ensure_above_taskbar();
                }
            }
        }

        /// Returns the current screen rect of the pill for anchoring the flyout above it.
        pub fn pill_rect(&self) -> Option<Rect> {
            let mut rc = RECT::default();
            // SAFETY: `self.hwnd` is valid on the UI thread.
            unsafe {
                if GetWindowRect(self.hwnd, &mut rc).is_ok() && rc.right > rc.left && rc.bottom > rc.top {
                    return Some(rc.into());
                }
            }
            self.last_rect.lock().ok().and_then(|g| g.map(Into::into))
        }

        pub fn is_visible(&self) -> bool {
            self.shared.lock().map(|g| g.is_visible).unwrap_or(false)
        }
    }
}

#[cfg(windows)]
pub use win32::PillWindow;

#[cfg(not(windows))]
pub fn is_fullscreen_active() -> bool {
    false
}

#[cfg(not(windows))]
pub struct PillWindow {
    shared: Arc<Mutex<PillSharedState>>,
}

#[cfg(not(windows))]
impl PillWindow {
    pub fn attach(
        _slint_window: &slint::Window,
        _is_dark: bool,
        shared: Arc<Mutex<PillSharedState>>,
    ) -> Option<Self> {
        Some(Self { shared })
    }

    pub fn apply_theme(&self, _is_dark: bool) {}
    pub fn reanchor(&self) -> bool {
        false
    }
    pub fn show(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.is_visible = true;
            guard.is_hidden_for_fullscreen = false;
        }
    }
    pub fn hide(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.is_visible = false;
        }
    }
    pub fn sync_visibility(&self, enabled: bool) {
        if enabled {
            self.show();
        } else {
            self.hide();
        }
    }
    pub fn pill_rect(&self) -> Option<Rect> {
        None
    }
    pub fn is_visible(&self) -> bool {
        self.shared.lock().map(|g| g.is_visible).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_pill_rect_standard_1080p_centered_taskbar() {
        let taskbar = Rect::new(0, 1032, 1920, 1080); // 48px tall
        let rc = compute_pill_rect(taskbar, 1.0, Some(780));
        assert_eq!(rc.left, 8);
        assert_eq!(rc.width(), 300);
        assert_eq!(rc.height(), 40); // (48 - 8).clamp(38, 44) = 40
        assert_eq!(rc.top, 1032 + (48 - 40) / 2);
        assert_eq!(rc.bottom, rc.top + 40);
    }

    #[test]
    fn compute_pill_rect_150_percent_dpi_scaling() {
        let taskbar = Rect::new(0, 2088, 3840, 2160); // 72px tall @ 150% (48 logical)
        let rc = compute_pill_rect(taskbar, 1.5, Some(1560));
        assert_eq!(rc.left, 12); // round(8 * 1.5)
        assert_eq!(rc.width(), 450); // round(300 * 1.5)
        assert_eq!(rc.height(), 60); // (72 - 12).clamp(57, 66) = 60
        assert_eq!(rc.top, 2088 + (72 - 60) / 2);
    }

    #[test]
    fn compute_pill_rect_clamps_before_left_aligned_start_button() {
        let taskbar = Rect::new(0, 1032, 1920, 1080);
        let start_left = 200;
        let rc = compute_pill_rect(taskbar, 1.0, Some(start_left));
        assert_eq!(rc.left, 8);
        // right edge must leave an 8px gap before Start button
        assert_eq!(rc.right, start_left - 8);
        assert_eq!(rc.width(), 184);
        assert_eq!(rc.height(), 40);
    }

    #[test]
    fn compute_pill_rect_narrow_taskbar() {
        let taskbar = Rect::new(0, 1032, 220, 1080);
        let rc = compute_pill_rect(taskbar, 1.0, None);
        assert_eq!(rc.left, 8);
        assert_eq!(rc.right, 212); // 220 - 8
        assert_eq!(rc.width(), 204);
        assert_eq!(rc.height(), 40);
    }

    #[test]
    fn compute_pill_rect_height_clamped_to_taskbar_height() {
        let taskbar = Rect::new(0, 1044, 1920, 1080); // 36px tall (shorter than 38px min)
        let rc = compute_pill_rect(taskbar, 1.0, None);
        assert_eq!(rc.height(), 36);
        assert_eq!(rc.top, 1044);
        assert_eq!(rc.bottom, 1080);
    }

    #[test]
    fn taskbar_intersects_monitor_detects_auto_hide_offscreen() {
        let mon = Rect::new(0, 0, 1920, 1080);
        // Normal docked taskbar
        assert!(taskbar_intersects_monitor(Rect::new(0, 1032, 1920, 1080), mon, 4));
        // Auto-hide taskbar slid off bottom edge leaving 2px sliver
        assert!(!taskbar_intersects_monitor(Rect::new(0, 1078, 1920, 1126), mon, 4));
        // Completely off-screen
        assert!(!taskbar_intersects_monitor(Rect::new(0, 1080, 1920, 1128), mon, 4));
    }
}
