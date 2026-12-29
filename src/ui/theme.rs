use crate::state::ThemeMode;

#[cfg(windows)]
use windows::Win32::Foundation::LPARAM;

#[cfg(windows)]
const PERSONALIZE_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";
#[cfg(windows)]
const APPS_USE_LIGHT_THEME: &str = "AppsUseLightTheme";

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

pub fn resolve_is_dark(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Auto => is_windows_dark_mode(),
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    }
}

#[cfg(windows)]
pub fn is_immersive_dark_setting_change(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return true;
    }
    let addr = lparam.0 as usize;
    if addr < 0x10000 || !addr.is_multiple_of(std::mem::align_of::<u16>()) {
        return false;
    }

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
