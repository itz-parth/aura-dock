use crate::state::ThemeMode;

#[cfg(windows)]
use windows::Win32::Foundation::LPARAM;

#[cfg(windows)]
const PERSONALIZE_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
#[cfg(windows)]
const APPS_USE_LIGHT_THEME: &str = "AppsUseLightTheme";

/// Reads `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`.
/// Returns `true` when Windows is using Dark mode (`AppsUseLightTheme == 0`).
#[cfg(windows)]
pub fn is_windows_dark_mode() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu
        .open_subkey(PERSONALIZE_SUBKEY)
        .and_then(|key| key.get_value::<u32, _>(APPS_USE_LIGHT_THEME))
    {
        Ok(value) => value == 0,
        Err(_) => false,
    }
}

#[cfg(not(windows))]
pub fn is_windows_dark_mode() -> bool {
    true
}

/// Resolves whether the UI should render in Dark mode for the configured `ThemeMode`.
pub fn resolve_is_dark(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Auto => is_windows_dark_mode(),
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    }
}

/// Checks whether a `WM_SETTINGCHANGE` `LPARAM` refers to `ImmersiveColorSet` (Windows theme change).
#[cfg(windows)]
pub fn is_immersive_dark_setting_change(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return true;
    }
    if !(lparam.0 as usize).is_multiple_of(std::mem::align_of::<u16>()) {
        return false;
    }

    // SAFETY: Windows passes a null-terminated UTF-16 string pointer in `LPARAM` for `WM_SETTINGCHANGE`
    // when non-zero (e.g., "ImmersiveColorSet"). We verify alignment above and bound the scan to 64 code units.
    unsafe {
        let ptr = lparam.0 as *const u16;
        let mut len = 0usize;
        while len < 64 && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        String::from_utf16_lossy(slice) == "ImmersiveColorSet"
    }
}

#[cfg(not(windows))]
pub fn is_immersive_dark_setting_change(_lparam: isize) -> bool {
    false
}
