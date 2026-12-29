#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod os;
mod state;
mod ui;
mod ytmusic;

mod app_tray;
mod controller;
mod logging;

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{mpsc, watch};
use tracing::{error, info};

use app_tray::MAIN_TRAY;
use controller::{run_controller, ControllerChannels};
use logging::init_logging;
use os::instance::ensure_single_instance;
use os::tray::SystemTray;
use state::{AudioCommand, AudioEvent, PlaybackStatus, UiCommand, UiState};

fn main() -> Result<()> {
    let _instance_guard = match ensure_single_instance()? {
        Some(guard) => guard,
        None => return Ok(()),
    };

    let _log_guard = init_logging();
    logging::install_panic_hook();
    info!("Starting Aura-Dock (rust-ytm-widget)");

    let initial_config = config::load_config();
    let has_cookies = config::has_auth_cookies();
    let initial_volume = initial_config.volume;

    let initial_state = UiState {
        status: PlaybackStatus::Stopped,
        volume: initial_config.volume,
        shuffle: initial_config.shuffle,
        repeat: initial_config.repeat,
        show_taskbar_pill: initial_config.show_taskbar_pill,
        config: initial_config.clone(),
        has_auth_cookies: has_cookies,
        ..UiState::default()
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("aura-dock-tokio")
        .enable_all()
        .build()
        .context("Failed to build Tokio 2-worker runtime")?;

    let (ui_cmd_tx, ui_cmd_rx) = mpsc::channel::<UiCommand>(64);
    let (ui_state_tx, ui_state_rx) = watch::channel::<UiState>(initial_state);
    let (audio_cmd_tx, audio_cmd_rx) = crossbeam_channel::bounded::<AudioCommand>(16);
    let (audio_event_tx, audio_event_rx) = crossbeam_channel::bounded::<AudioEvent>(64);
    let (flyout_ctrl, flyout_rx) = ui::create_flyout_controller();
    let (hwnd_tx, hwnd_rx) = crossbeam_channel::bounded::<isize>(1);

    let _decoder_handle = audio::spawn_decoder_thread(audio_cmd_rx, audio_event_tx, initial_volume)
        .context("Failed to spawn audio decoder thread")?;

    match SystemTray::new() {
        Ok(tray) => {
            tray.set_pill_visible(initial_config.show_taskbar_pill);
            MAIN_TRAY.with(|cell| *cell.borrow_mut() = Some(tray));
        }
        Err(err) => error!("Failed to initialize system tray icon: {err}"),
    }

    let rt_handle = runtime.handle().clone();
    let ctrl_ui_tx = ui_cmd_tx.clone();
    let ctrl_flyout = flyout_ctrl.clone();

    runtime.spawn(async move {
        run_controller(
            rt_handle,
            initial_config,
            ControllerChannels {
                ui_cmd_tx: ctrl_ui_tx,
                ui_cmd_rx,
                ui_state_tx,
                audio_cmd_tx,
                audio_event_rx,
                flyout_ctrl: ctrl_flyout,
                hwnd_rx,
            },
        )
        .await;
    });

    let ui_result = ui::run_ui(ui_cmd_tx, ui_state_rx, flyout_rx, Some(hwnd_tx));

    MAIN_TRAY.with(|cell| *cell.borrow_mut() = None);

    info!("Shutting down Aura-Dock");
    if let Err(err) = &ui_result {
        error!("UI event loop exited with error: {err}");
    }
    runtime.shutdown_timeout(Duration::from_secs(2));
    ui_result
}
