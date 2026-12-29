use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use directories::BaseDirs;
use tracing::{debug, warn};

use crate::state::AppConfig;

const APP_FOLDER: &str = "aura-dock";
const CONFIG_FILE: &str = "config.toml";
const AUTH_FILE: &str = "auth.bin";

#[cfg(windows)]
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE_NAME: &str = "AuraDock";

pub fn config_dir() -> Result<PathBuf> {
    let base = BaseDirs::new().context("Failed to resolve Windows user directories")?;
    let dir = base.config_dir().join(APP_FOLDER);
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create config dir {}", dir.display()))?;
    }
    Ok(dir)
}

pub fn logs_dir() -> Result<PathBuf> {
    let base = BaseDirs::new().context("Failed to resolve Windows local data directory")?;
    let dir = base.data_local_dir().join(APP_FOLDER).join("logs");
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create logs dir {}", dir.display()))?;
    }
    Ok(dir)
}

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

#[cfg(test)]
fn parse_config_str(contents: &str) -> AppConfig {
    let mut cfg = toml::from_str::<AppConfig>(contents).unwrap_or_default();
    cfg.volume = cfg.volume.clamp(0.0, 1.0);
    cfg
}

fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<()> {
    let tmp_path = path.with_extension("tmp");
    fs::write(&tmp_path, data)
        .with_context(|| format!("Failed to write temp file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("Failed to rename {} to {}", tmp_path.display(), path.display()))?;
    Ok(())
}

fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

pub fn save_config(config: &AppConfig) -> Result<()> {
    let dir = config_dir()?;
    let path = dir.join(CONFIG_FILE);
    let toml_str = toml::to_string_pretty(config).context("Failed to serialize config")?;
    write_atomic(&path, toml_str.as_bytes())
        .with_context(|| format!("Failed to write config to {}", path.display()))?;
    debug!("Saved config to {}", path.display());
    Ok(())
}

pub fn has_auth_cookies() -> bool {
    config_dir()
        .map(|dir| dir.join(AUTH_FILE).exists())
        .unwrap_or(false)
}

pub fn clear_auth_cookies() -> Result<()> {
    let path = config_dir()?.join(AUTH_FILE);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("Failed to remove {}", path.display()))?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn save_auth_cookies(cookies: &str) -> Result<()> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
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

    let protect_result = unsafe {
        CryptProtectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .context("CryptProtectData failed")
    };
    zeroize_bytes(&mut input_bytes);
    protect_result?;

    let encrypted = unsafe {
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

    let path = config_dir()?.join(AUTH_FILE);
    write_atomic(&path, &encrypted)
        .with_context(|| format!("Failed to write encrypted cookies to {}", path.display()))?;

    Ok(())
}

#[cfg(not(windows))]
pub fn save_auth_cookies(_cookies: &str) -> Result<()> {
    anyhow::bail!("DPAPI cookie encryption is only supported on Windows")
}

#[cfg(windows)]
pub fn load_auth_cookies() -> Result<Option<String>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let path = config_dir()?.join(AUTH_FILE);
    if !path.exists() {
        return Ok(None);
    }

    let mut encrypted =
        fs::read(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    if encrypted.is_empty() {
        return Ok(None);
    }

    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(encrypted.len()).context("Encrypted cookie payload too large")?,
        pbData: encrypted.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    let mut decrypted = unsafe {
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

    let text = match String::from_utf8(decrypted.clone()) {
        Ok(s) => s,
        Err(err) => {
            zeroize_bytes(&mut decrypted);
            return Err(err).context("Decrypted cookies are not valid UTF-8");
        }
    };
    zeroize_bytes(&mut decrypted);
    Ok(Some(text))
}

#[cfg(not(windows))]
pub fn load_auth_cookies() -> Result<Option<String>> {
    Ok(None)
}

#[cfg(windows)]
pub fn set_launch_on_startup(enabled: bool) -> Result<()> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (run_key, _) = hkcu
        .create_subkey(RUN_SUBKEY)
        .context("Failed to open HKCU Run registry key")?;

    if enabled {
        let exe_path = std::env::current_exe().context("Failed to resolve current_exe path")?;
        let quoted = format!("\"{}\"", exe_path.display());
        run_key
            .set_value(RUN_VALUE_NAME, &quoted)
            .context("Failed to set AuraDock startup registry value")?;
    } else {
        match run_key.delete_value(RUN_VALUE_NAME) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).context("Failed to delete AuraDock startup registry value")
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_launch_on_startup(_enabled: bool) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
pub fn is_launch_on_startup_enabled() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    hkcu.open_subkey(RUN_SUBKEY)
        .and_then(|key| key.get_value::<String, _>(RUN_VALUE_NAME))
        .is_ok()
}

#[cfg(not(windows))]
pub fn is_launch_on_startup_enabled() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AudioQuality, RepeatMode, ThemeMode};

    #[test]
    fn parse_config_clamps_volume_and_defaults_missing_fields() {
        let high = parse_config_str("volume = 2.5\n");
        assert_eq!(high.volume, 1.0);
        assert!(high.show_taskbar_pill);

        let low = parse_config_str("volume = -0.3\n");
        assert_eq!(low.volume, 0.0);

        let invalid = parse_config_str("not valid toml = =");
        assert_eq!(invalid, AppConfig::default());
    }

    #[test]
    fn config_round_trips_through_toml() {
        let cfg = AppConfig {
            volume: 0.42,
            shuffle: true,
            repeat: RepeatMode::One,
            theme_mode: ThemeMode::Dark,
            audio_quality: AudioQuality::Normal,
            launch_on_startup: false,
            show_taskbar_pill: false,
        };
        let serialized = toml::to_string_pretty(&cfg).expect("serialize config");
        let parsed = parse_config_str(&serialized);
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn write_atomic_creates_and_replaces_file() {
        let dir = std::env::temp_dir().join(format!(
            "aura-dock-config-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("config.toml");

        write_atomic(&path, b"first").expect("first write");
        assert_eq!(fs::read(&path).expect("read first"), b"first");

        write_atomic(&path, b"second").expect("second write");
        assert_eq!(fs::read(&path).expect("read second"), b"second");
        assert!(!path.with_extension("tmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
