use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use directories::BaseDirs;
use tracing::{debug, warn};

use crate::state::AppConfig;

const APP_FOLDER: &str = "ytm-widget";
const CONFIG_FILE: &str = "config.toml";
const AUTH_FILE: &str = "auth.bin";

#[cfg(windows)]
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE_NAME: &str = "YtmWidget";

/// Returns `%APPDATA%\ytm-widget`, creating it if necessary.
pub fn config_dir() -> Result<PathBuf> {
    let base = BaseDirs::new().context("Failed to resolve Windows user directories")?;
    let dir = base.config_dir().join(APP_FOLDER);
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create config dir {}", dir.display()))?;
    }
    Ok(dir)
}

/// Returns `%LOCALAPPDATA%\ytm-widget\logs`, creating it if necessary.
pub fn logs_dir() -> Result<PathBuf> {
    let base = BaseDirs::new().context("Failed to resolve Windows local data directory")?;
    let dir = base.data_local_dir().join(APP_FOLDER).join("logs");
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create logs dir {}", dir.display()))?;
    }
    Ok(dir)
}

/// Loads `config.toml` from `%APPDATA%\ytm-widget\config.toml`, returning defaults if missing or invalid.
pub fn load_config() -> AppConfig {
    let Ok(dir) = config_dir() else {
        return AppConfig::default();
    };
    let path = dir.join(CONFIG_FILE);
    let mut cfg = match fs::read_to_string(&path) {
        Ok(contents) => toml::from_str::<AppConfig>(&contents).unwrap_or_else(|err| {
            warn!("Failed to parse {}: {err}; using defaults", path.display());
            AppConfig::default()
        }),
        Err(_) => AppConfig::default(),
    };
    cfg.volume = cfg.volume.clamp(0.0, 1.0);
    cfg.launch_on_startup = is_launch_on_startup_enabled();
    cfg
}

/// Persists `AppConfig` to `%APPDATA%\ytm-widget\config.toml`.
pub fn save_config(config: &AppConfig) -> Result<()> {
    let dir = config_dir()?;
    let path = dir.join(CONFIG_FILE);
    let toml_str = toml::to_string_pretty(config).context("Failed to serialize config")?;
    fs::write(&path, toml_str)
        .with_context(|| format!("Failed to write config to {}", path.display()))?;
    debug!("Saved config to {}", path.display());
    Ok(())
}

/// Returns `true` if encrypted auth cookies (`auth.bin`) are present on disk.
pub fn has_auth_cookies() -> bool {
    config_dir()
        .map(|dir| dir.join(AUTH_FILE).exists())
        .unwrap_or(false)
}

/// Removes `auth.bin` if present.
pub fn clear_auth_cookies() -> Result<()> {
    let path = config_dir()?.join(AUTH_FILE);
    if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    }
    Ok(())
}

/// Encrypts `cookies` using Windows DPAPI (`CryptProtectData`) and writes it to `auth.bin`.
#[cfg(windows)]
pub fn save_auth_cookies(cookies: &str) -> Result<()> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB, CryptProtectData,
    };

    let trimmed = cookies.trim();
    if trimmed.is_empty() {
        return clear_auth_cookies();
    }

    let mut input_bytes = trimmed.as_bytes().to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input_bytes.len()).context("Cookie payload too large")?,
        pbData: input_bytes.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    // SAFETY: `in_blob` points to `input_bytes` for the duration of the call; `out_blob` is freed via `LocalFree`.
    unsafe {
        CryptProtectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .context("CryptProtectData failed")?;

        let encrypted = if !out_blob.pbData.is_null() {
            let bytes = if out_blob.cbData > 0 {
                std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
            bytes
        } else {
            Vec::new()
        };

        let path = config_dir()?.join(AUTH_FILE);
        fs::write(&path, encrypted)
            .with_context(|| format!("Failed to write encrypted cookies to {}", path.display()))?;
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn save_auth_cookies(_cookies: &str) -> Result<()> {
    anyhow::bail!("DPAPI cookie encryption is only supported on Windows")
}

/// Reads `auth.bin` and decrypts it using Windows DPAPI (`CryptUnprotectData`).
#[cfg(windows)]
pub fn load_auth_cookies() -> Result<Option<String>> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB, CryptUnprotectData,
    };

    let path = config_dir()?.join(AUTH_FILE);
    if !path.exists() {
        return Ok(None);
    }

    let mut encrypted = fs::read(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if encrypted.is_empty() {
        return Ok(None);
    }

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(encrypted.len()).context("Encrypted cookie payload too large")?,
        pbData: encrypted.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    // SAFETY: `in_blob` points to `encrypted` for the duration of the call; `out_blob` is freed via `LocalFree`.
    let decrypted = unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .context("CryptUnprotectData failed")?;

        if !out_blob.pbData.is_null() {
            let bytes = if out_blob.cbData > 0 {
                std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
            bytes
        } else {
            Vec::new()
        }
    };

    let text = String::from_utf8(decrypted).context("Decrypted cookies are not valid UTF-8")?;
    Ok(Some(text))
}

#[cfg(not(windows))]
pub fn load_auth_cookies() -> Result<Option<String>> {
    Ok(None)
}

/// Toggles `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\YtmWidget` pointing to the current executable.
#[cfg(windows)]
pub fn set_launch_on_startup(enabled: bool) -> Result<()> {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (run_key, _) = hkcu
        .create_subkey(RUN_SUBKEY)
        .context("Failed to open HKCU Run registry key")?;

    if enabled {
        let exe_path = std::env::current_exe().context("Failed to resolve current_exe path")?;
        let quoted = format!("\"{}\"", exe_path.display());
        run_key
            .set_value(RUN_VALUE_NAME, &quoted)
            .context("Failed to set YtmWidget startup registry value")?;
    } else {
        match run_key.delete_value(RUN_VALUE_NAME) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("Failed to delete YtmWidget startup registry value"),
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_launch_on_startup(_enabled: bool) -> Result<()> {
    Ok(())
}

/// Checks whether `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\YtmWidget` is currently set.
#[cfg(windows)]
pub fn is_launch_on_startup_enabled() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    hkcu.open_subkey(RUN_SUBKEY)
        .and_then(|key| key.get_value::<String, _>(RUN_VALUE_NAME))
        .is_ok()
}

#[cfg(not(windows))]
pub fn is_launch_on_startup_enabled() -> bool {
    false
}
