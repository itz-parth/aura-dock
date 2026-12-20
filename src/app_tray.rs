use std::cell::RefCell;

use tokio::sync::mpsc;

use crate::os::tray::{SystemTray, TrayAction};
use crate::state::{PlaybackStatus, UiCommand};
use crate::ui::FlyoutController;

thread_local! {
    pub(crate) static MAIN_TRAY: RefCell<Option<SystemTray>> = const { RefCell::new(None) };
}

pub(crate) fn update_tray_status(status: PlaybackStatus) {
    let _ = slint::invoke_from_event_loop(move || {
        MAIN_TRAY.with(|cell| {
            if let Some(tray) = cell.borrow().as_ref() {
                tray.set_playback_status(status);
            }
        });
    });
}

pub(crate) fn update_tray_tooltip(tooltip: String) {
    let _ = slint::invoke_from_event_loop(move || {
        MAIN_TRAY.with(|cell| {
            if let Some(tray) = cell.borrow().as_ref() {
                tray.set_tooltip(&tooltip);
            }
        });
    });
}

pub(crate) fn update_tray_flyout_visible(visible: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        MAIN_TRAY.with(|cell| {
            if let Some(tray) = cell.borrow().as_ref() {
                tray.set_flyout_visible(visible);
            }
        });
    });
}

pub(crate) fn update_tray_pill_visible(visible: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        MAIN_TRAY.with(|cell| {
            if let Some(tray) = cell.borrow().as_ref() {
                tray.set_pill_visible(visible);
            }
        });
    });
}
pub(crate) fn poll_tray_on_main_thread(
    flyout_ctrl: FlyoutController,
    ui_cmd_tx: mpsc::Sender<UiCommand>,
) {
    if tray_icon::TrayIconEvent::receiver().is_empty()
        && tray_icon::menu::MenuEvent::receiver().is_empty()
    {
        return;
    }
    let _ = slint::invoke_from_event_loop(move || {
        let actions = MAIN_TRAY.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|t| t.poll_actions())
                .unwrap_or_default()
        });
        for action in actions {
            match action {
                TrayAction::ToggleFlyout => flyout_ctrl.toggle(),
                TrayAction::ToggleTaskbarPill => {
                    let _ = ui_cmd_tx.try_send(UiCommand::ToggleTaskbarPill);
                }
                TrayAction::TogglePlayPause => {
                    let _ = ui_cmd_tx.try_send(UiCommand::TogglePlayPause);
                }
                TrayAction::Next => {
                    let _ = ui_cmd_tx.try_send(UiCommand::Next);
                }
                TrayAction::Previous => {
                    let _ = ui_cmd_tx.try_send(UiCommand::Previous);
                }
                TrayAction::Quit => {
                    let _ = ui_cmd_tx.try_send(UiCommand::Quit);
                }
            }
        }
    });
}
