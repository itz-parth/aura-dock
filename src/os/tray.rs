use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::state::PlaybackStatus;

/// Debounce window preventing a focus-loss auto-hide from immediately
/// reopening the flyout on the same taskbar/tray click.
pub const CLICK_TOGGLE_DEBOUNCE: Duration = Duration::from_millis(150);

const APP_ICO_BYTES: &[u8] = include_bytes!("../../assets/app.ico");

/// High-level actions emitted by the system tray icon and its context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    ToggleFlyout,
    TogglePlayPause,
    Next,
    Previous,
    Quit,
}

/// Returns `true` if a tray toggle click should be suppressed because the flyout
/// was hidden within [`CLICK_TOGGLE_DEBOUNCE`].
pub fn is_toggle_debounced(last_hidden_at: Option<Instant>) -> bool {
    last_hidden_at
        .map(|hidden_at| hidden_at.elapsed() < CLICK_TOGGLE_DEBOUNCE)
        .unwrap_or(false)
}

/// Manages the Windows system tray icon, context menu, and click-toggle debounce.
pub struct SystemTray {
    tray_icon: TrayIcon,
    show_hide_item: MenuItem,
    play_pause_item: MenuItem,
    show_hide_id: MenuId,
    play_pause_id: MenuId,
    next_id: MenuId,
    previous_id: MenuId,
    quit_id: MenuId,
}

impl SystemTray {
    /// Creates and registers the system tray icon with `assets/app.ico` and the
    /// context menu (`Show/Hide`, `Play/Pause`, `Next`, `Previous`, `Quit`).
    pub fn new() -> Result<Self> {
        let icon = load_tray_icon()?;

        let show_hide_item = MenuItem::new("Show Aura-Dock", true, None);
        let play_pause_item = MenuItem::new("Play / Pause", true, None);
        let next_item = MenuItem::new("Next Track", true, None);
        let previous_item = MenuItem::new("Previous Track", true, None);
        let quit_item = MenuItem::new("Quit", true, None);

        let show_hide_id = show_hide_item.id().clone();
        let play_pause_id = play_pause_item.id().clone();
        let next_id = next_item.id().clone();
        let previous_id = previous_item.id().clone();
        let quit_id = quit_item.id().clone();

        let menu = Menu::new();
        menu.append(&show_hide_item)
            .context("failed to append Show/Hide menu item")?;
        menu.append(&PredefinedMenuItem::separator())
            .context("failed to append separator")?;
        menu.append(&play_pause_item)
            .context("failed to append Play/Pause menu item")?;
        menu.append(&next_item)
            .context("failed to append Next menu item")?;
        menu.append(&previous_item)
            .context("failed to append Previous menu item")?;
        menu.append(&PredefinedMenuItem::separator())
            .context("failed to append separator")?;
        menu.append(&quit_item)
            .context("failed to append Quit menu item")?;

        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Aura-Dock - YouTube Music")
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .build()
            .context("failed to build system tray icon")?;

        Ok(Self {
            tray_icon,
            show_hide_item,
            play_pause_item,
            show_hide_id,
            play_pause_id,
            next_id,
            previous_id,
            quit_id,
        })
    }

    /// Drains pending tray icon and context menu events, applying the 150ms
    /// click-toggle debounce against `last_hidden_at`.
    pub fn poll_actions(&self, last_hidden_at: Option<Instant>) -> Vec<TrayAction> {
        let mut actions = Vec::new();

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                if !is_toggle_debounced(last_hidden_at) {
                    actions.push(TrayAction::ToggleFlyout);
                }
            }
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.show_hide_id {
                actions.push(TrayAction::ToggleFlyout);
            } else if event.id == self.play_pause_id {
                actions.push(TrayAction::TogglePlayPause);
            } else if event.id == self.next_id {
                actions.push(TrayAction::Next);
            } else if event.id == self.previous_id {
                actions.push(TrayAction::Previous);
            } else if event.id == self.quit_id {
                actions.push(TrayAction::Quit);
            }
        }

        actions
    }

    /// Updates the `Show/Hide` menu label to reflect flyout visibility.
    pub fn set_flyout_visible(&self, visible: bool) {
        let label = if visible {
            "Hide Aura-Dock"
        } else {
            "Show Aura-Dock"
        };
        self.show_hide_item.set_text(label);
    }

    /// Updates the `Play/Pause` menu label to reflect the current playback state.
    pub fn set_playback_status(&self, status: PlaybackStatus) {
        let label = match status {
            PlaybackStatus::Playing | PlaybackStatus::Buffering => "Pause",
            PlaybackStatus::Paused | PlaybackStatus::Stopped => "Play",
        };
        self.play_pause_item.set_text(label);
    }

    /// Updates the tray icon hover tooltip (e.g., current track title and artist).
    pub fn set_tooltip(&self, tooltip: &str) {
        let _ = self.tray_icon.set_tooltip(Some(tooltip));
    }
}

fn load_tray_icon() -> Result<Icon> {
    let (rgba, width, height) = decode_ico_to_rgba(APP_ICO_BYTES)?;
    Icon::from_rgba(rgba, width, height).context("failed to create tray icon from RGBA")
}

/// Decodes the first entry of a Windows `.ico` file (32bpp DIB or embedded PNG)
/// into top-down RGBA8 pixels.
pub(crate) fn decode_ico_to_rgba(ico_bytes: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    if ico_bytes.len() < 22 {
        return Err(anyhow!("ICO file too short"));
    }

    let icon_type = u16::from_le_bytes([ico_bytes[2], ico_bytes[3]]);
    let count = u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]);
    if icon_type != 1 || count == 0 {
        return Err(anyhow!("invalid ICO header"));
    }

    // First ICONDIRENTRY (bytes 6..22)
    let entry_w = if ico_bytes[6] == 0 {
        256u32
    } else {
        ico_bytes[6] as u32
    };
    let entry_h = if ico_bytes[7] == 0 {
        256u32
    } else {
        ico_bytes[7] as u32
    };
    let data_size = u32::from_le_bytes([
        ico_bytes[14],
        ico_bytes[15],
        ico_bytes[16],
        ico_bytes[17],
    ]) as usize;
    let data_offset = u32::from_le_bytes([
        ico_bytes[18],
        ico_bytes[19],
        ico_bytes[20],
        ico_bytes[21],
    ]) as usize;

    let end = data_offset
        .checked_add(data_size)
        .ok_or_else(|| anyhow!("ICO entry offset overflow"))?;
    if end > ico_bytes.len() {
        return Err(anyhow!("ICO entry extends past EOF"));
    }

    let payload = &ico_bytes[data_offset..end];

    // Check for PNG-compressed ICO entry.
    if payload.starts_with(b"\x89PNG\r\n\x1a\n") {
        let img = image::load_from_memory(payload)
            .context("failed to decode PNG-compressed ICO entry")?
            .to_rgba8();
        let (w, h) = img.dimensions();
        return Ok((img.into_raw(), w, h));
    }

    // Standard DIB (BITMAPINFOHEADER = 40 bytes)
    if payload.len() < 40 {
        return Err(anyhow!("ICO DIB header too short"));
    }
    let header_size = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    let bpp = u16::from_le_bytes([payload[14], payload[15]]);
    if bpp != 32 {
        return Err(anyhow!("unsupported ICO bit depth: {bpp}"));
    }

    let pixel_bytes_len = (entry_w as usize) * (entry_h as usize) * 4;
    let pixels_start = header_size;
    let pixels_end = pixels_start
        .checked_add(pixel_bytes_len)
        .ok_or_else(|| anyhow!("ICO pixel buffer overflow"))?;
    if pixels_end > payload.len() {
        return Err(anyhow!("ICO DIB pixel data truncated"));
    }

    let src = &payload[pixels_start..pixels_end];
    let mut rgba = vec![0u8; pixel_bytes_len];
    let row_stride = (entry_w as usize) * 4;

    // DIB pixels are bottom-up BGRA; convert to top-down RGBA.
    for y in 0..(entry_h as usize) {
        let src_row = (entry_h as usize - 1 - y) * row_stride;
        let dst_row = y * row_stride;
        for x in 0..(entry_w as usize) {
            let s = src_row + x * 4;
            let d = dst_row + x * 4;
            rgba[d] = src[s + 2];     // R
            rgba[d + 1] = src[s + 1]; // G
            rgba[d + 2] = src[s];     // B
            rgba[d + 3] = src[s + 3]; // A
        }
    }

    Ok((rgba, entry_w, entry_h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_ico_decodes_to_rgba() {
        let (rgba, w, h) = decode_ico_to_rgba(APP_ICO_BYTES).expect("app.ico should decode");
        assert_eq!(w, 32);
        assert_eq!(h, 32);
        assert_eq!(rgba.len(), 32 * 32 * 4);
    }

    #[test]
    fn debounce_suppresses_recent_hide() {
        assert!(!is_toggle_debounced(None));
        assert!(is_toggle_debounced(Some(Instant::now())));
        let old = Instant::now() - Duration::from_millis(200);
        assert!(!is_toggle_debounced(Some(old)));
    }
}
