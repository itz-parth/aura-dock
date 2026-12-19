#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod os;
mod state;
mod ui;
mod ytmusic;

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

use crate::audio::QueueManager;
use crate::os::smtc::SmtcManager;
use crate::os::tray::{SystemTray, TrayAction};
use crate::state::{
    AppConfig, AudioCommand, AudioEvent, PlaybackStatus, TrackMetadata, UiCommand, UiState,
};
use crate::ui::FlyoutController;
use crate::ytmusic::art_cache::ArtCache;
use crate::ytmusic::client::YtMusicClient;
use crate::ytmusic::resolver::StreamResolver;
use crate::ytmusic::stream::{HttpRangeMediaSource, ReResolveFn};

thread_local! {
    static MAIN_TRAY: RefCell<Option<SystemTray>> = const { RefCell::new(None) };
}

fn update_tray_status(status: PlaybackStatus) {
    let _ = slint::invoke_from_event_loop(move || {
        MAIN_TRAY.with(|cell| {
            if let Some(tray) = cell.borrow().as_ref() {
                tray.set_playback_status(status);
            }
        });
    });
}

fn update_tray_tooltip(tooltip: String) {
    let _ = slint::invoke_from_event_loop(move || {
        MAIN_TRAY.with(|cell| {
            if let Some(tray) = cell.borrow().as_ref() {
                tray.set_tooltip(&tooltip);
            }
        });
    });
}

fn update_tray_flyout_visible(visible: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        MAIN_TRAY.with(|cell| {
            if let Some(tray) = cell.borrow().as_ref() {
                tray.set_flyout_visible(visible);
            }
        });
    });
}

fn poll_tray_on_main_thread(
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
                .map(|t| t.poll_actions(None))
                .unwrap_or_default()
        });
        for action in actions {
            match action {
                TrayAction::ToggleFlyout => flyout_ctrl.toggle(),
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

fn main() -> Result<()> {
    let _instance_guard = match ensure_single_instance()? {
        Some(guard) => guard,
        None => return Ok(()),
    };

    let _log_guard = init_logging();
    info!("Starting Aura-Dock (rust-ytm-widget)");

    let initial_config = config::load_config();
    let has_cookies = config::has_auth_cookies();
    let initial_volume = initial_config.volume;

    let initial_state = UiState {
        status: PlaybackStatus::Stopped,
        volume: initial_config.volume,
        shuffle: initial_config.shuffle,
        repeat: initial_config.repeat,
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

    let _decoder_handle =
        audio::spawn_decoder_thread(audio_cmd_rx, audio_event_tx, initial_volume)
            .context("Failed to spawn audio decoder thread")?;

    // SystemTray must be created and kept on the main thread that pumps the Win32 message loop.
    match SystemTray::new() {
        Ok(tray) => MAIN_TRAY.with(|cell| *cell.borrow_mut() = Some(tray)),
        Err(err) => error!("Failed to initialize system tray icon: {err}"),
    }

    let rt_handle = runtime.handle().clone();
    let ctrl_ui_tx = ui_cmd_tx.clone();
    let ctrl_flyout = flyout_ctrl.clone();

    runtime.spawn(async move {
        run_controller(
            rt_handle,
            initial_config,
            ctrl_ui_tx,
            ui_cmd_rx,
            ui_state_tx,
            audio_cmd_tx,
            audio_event_rx,
            ctrl_flyout,
            hwnd_rx,
        )
        .await;
    });

    // Run Slint UI & Win32 event loop on the main thread.
    let ui_result = ui::run_ui(ui_cmd_tx, ui_state_rx, flyout_rx, Some(hwnd_tx));

    MAIN_TRAY.with(|cell| *cell.borrow_mut() = None);

    info!("Shutting down Aura-Dock");
    if let Err(err) = &ui_result {
        error!("UI event loop exited with error: {err}");
    }
    runtime.shutdown_timeout(Duration::from_secs(2));
    ui_result
}

/// Ensures only one instance of Aura-Dock runs per user session.
/// If another instance is already running, broadcasts `RustYtmWidget_Wake` and returns `Ok(None)`.
#[cfg(windows)]
fn ensure_single_instance() -> Result<Option<SingleInstanceGuard>> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, RegisterWindowMessageW, SendNotifyMessageW,
    };
    use windows::core::w;

    // SAFETY: `CreateMutexW` is called with a static null-terminated wide string literal.
    let handle = unsafe { CreateMutexW(None, false, w!("Global\\RustYtmWidget_SingleInstance")) }
        .context("CreateMutexW failed")?;

    // SAFETY: `GetLastError` reads thread-local Win32 error immediately after `CreateMutexW`.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
            let wake_msg = RegisterWindowMessageW(w!("RustYtmWidget_Wake"));
            if wake_msg != 0 {
                let _ = SendNotifyMessageW(HWND_BROADCAST, wake_msg, WPARAM(0), LPARAM(0));
            }
        }
        return Ok(None);
    }

    Ok(Some(SingleInstanceGuard(handle)))
}

#[cfg(windows)]
struct SingleInstanceGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid mutex handle owned by this guard.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(not(windows))]
fn ensure_single_instance() -> Result<Option<()>> {
    Ok(Some(()))
}

/// Initializes `tracing` + `tracing-appender` writing to `%LOCALAPPDATA%\ytm-widget\logs\app.log`.
fn init_logging() -> Option<WorkerGuard> {
    let logs_dir = match config::logs_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Failed to resolve logs directory: {err}");
            return None;
        }
    };

    let file_appender = match RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .max_log_files(2)
        .filename_prefix("app")
        .filename_suffix("log")
        .build(&logs_dir)
    {
        Ok(appender) => appender,
        Err(err) => {
            eprintln!("Failed to initialize rolling log appender: {err}");
            return None;
        }
    };

    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();

    Some(guard)
}

#[allow(clippy::too_many_arguments)]
async fn run_controller(
    handle: Handle,
    initial_config: AppConfig,
    ui_cmd_tx: mpsc::Sender<UiCommand>,
    mut ui_cmd_rx: mpsc::Receiver<UiCommand>,
    ui_state_tx: watch::Sender<UiState>,
    audio_cmd_tx: Sender<AudioCommand>,
    audio_event_rx: Receiver<AudioEvent>,
    flyout_ctrl: FlyoutController,
    hwnd_rx: Receiver<isize>,
) {
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let resolver = Arc::new(StreamResolver::new());
    let art_cache = Arc::new(ArtCache::new(http_client.clone()));
    let mut queue = QueueManager::new(initial_config.shuffle, initial_config.repeat);

    let cookies = match config::load_auth_cookies() {
        Ok(c) => c,
        Err(err) => {
            warn!("Failed to decrypt saved auth cookies: {err}");
            None
        }
    };

    let mut yt_client = match YtMusicClient::new(cookies.as_deref()).await {
        Ok(client) => Arc::new(client),
        Err(err) => {
            warn!("Failed to initialize authenticated YtMusicClient: {err}; falling back to unauthenticated");
            Arc::new(
                YtMusicClient::new_unauthenticated()
                    .await
                    .expect("Unauthenticated YtMusicClient initialization"),
            )
        }
    };

    let mut smtc: Option<SmtcManager> = None;
    let mut state = ui_state_tx.borrow().clone();
    let mut config = initial_config;
    let load_gen = Arc::new(AtomicU64::new(0));

    // Internal channel for async background tasks (search results, art, up-next, stream load)
    enum ControllerMsg {
        SearchDone {
            query: String,
            result: Result<Vec<TrackMetadata>>,
        },
        ArtLoaded {
            video_id: String,
            art: crate::state::AlbumArtRgba,
        },
        UpNextLoaded {
            for_video_id: String,
            tracks: Vec<TrackMetadata>,
        },
        StreamReady {
            gen: u64,
            track: TrackMetadata,
            source: HttpRangeMediaSource,
            format_hint: String,
        },
        StreamFailed {
            gen: u64,
            error: String,
        },
    }

    let (internal_tx, mut internal_rx) = mpsc::channel::<ControllerMsg>(32);
    let mut tick = tokio::time::interval(Duration::from_millis(40));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let publish_state = |tx: &watch::Sender<UiState>, s: &UiState| {
        let _ = tx.send(s.clone());
    };

    let sync_queue_to_state = |q: &QueueManager, s: &mut UiState| {
        s.queue = q.queue().to_vec();
        s.queue_index = q.queue_index();
        s.shuffle = q.shuffle();
        s.repeat = q.repeat();
    };

    let start_track = |track: TrackMetadata,
                       gen: u64,
                       state: &mut UiState,
                       config: &AppConfig,
                       smtc: &mut Option<SmtcManager>,
                       resolver: &Arc<StreamResolver>,
                       art_cache: &Arc<ArtCache>,
                       yt_client: &Arc<YtMusicClient>,
                       http_client: &reqwest::Client,
                       internal_tx: &mpsc::Sender<ControllerMsg>,
                       handle: &Handle,
                       should_fetch_up_next: bool| {
        state.status = PlaybackStatus::Buffering;
        state.current_track = Some(track.clone());
        state.current_art = art_cache.get_cached(&track.thumbnail_url);
        state.position = Duration::ZERO;
        state.buffered_fraction = 0.0;
        state.error_banner = None;

        if let Some(smtc_mgr) = smtc.as_mut() {
            let _ = smtc_mgr.update_metadata(Some(&track));
            let _ = smtc_mgr.update_playback(PlaybackStatus::Buffering, Some(Duration::ZERO));
        }
        update_tray_status(PlaybackStatus::Buffering);
        update_tray_tooltip(format!("Aura-Dock — {} • {}", track.title, track.artist));

        // 1. Resolve stream URL + construct HttpRangeMediaSource
        let res_clone = Arc::clone(resolver);
        let quality = config.audio_quality;
        let client_clone = http_client.clone();
        let tx_stream = internal_tx.clone();
        let h_clone = handle.clone();
        let track_for_stream = track.clone();

        tokio::spawn(async move {
            match res_clone.resolve(&track_for_stream.video_id, quality).await {
                Ok(resolved) => {
                    let format_hint = resolved.format_hint.clone();
                    let re_res_resolver = Arc::clone(&res_clone);
                    let re_resolve: ReResolveFn = Arc::new(move |vid: String| {
                        let r = Arc::clone(&re_res_resolver);
                        Box::pin(async move { r.resolve_uncached(&vid, quality).await })
                    });
                    let source = HttpRangeMediaSource::new(
                        &h_clone,
                        client_clone,
                        track_for_stream.video_id.clone(),
                        resolved,
                        Some(re_resolve),
                    );
                    let _ = tx_stream
                        .send(ControllerMsg::StreamReady {
                            gen,
                            track: track_for_stream,
                            source,
                            format_hint,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = tx_stream
                        .send(ControllerMsg::StreamFailed {
                            gen,
                            error: format!("Failed to resolve stream: {err}"),
                        })
                        .await;
                }
            }
        });

        // 2. Fetch & downscale album art (128x128 RGBA8) if not already cached
        if state.current_art.is_none() && !track.thumbnail_url.is_empty() {
            let art_clone = Arc::clone(art_cache);
            let tx_art = internal_tx.clone();
            let url = track.thumbnail_url.clone();
            let vid = track.video_id.clone();
            tokio::spawn(async move {
                if let Ok(art) = art_clone.get_or_fetch(&url).await {
                    let _ = tx_art
                        .send(ControllerMsg::ArtLoaded { video_id: vid, art })
                        .await;
                }
            });
        }

        // 3. Populate Up Next radio tracks if queue has no upcoming items
        if should_fetch_up_next {
            let yt_clone = Arc::clone(yt_client);
            let tx_up = internal_tx.clone();
            let vid = track.video_id.clone();
            tokio::spawn(async move {
                if let Ok(tracks) = yt_clone.get_watch_playlist(&vid).await {
                    let _ = tx_up
                        .send(ControllerMsg::UpNextLoaded {
                            for_video_id: vid,
                            tracks,
                        })
                        .await;
                }
            });
        }
    };

    loop {
        tokio::select! {
            Some(cmd) = ui_cmd_rx.recv() => {
                match cmd {
                    UiCommand::Search { query } => {
                        let trimmed = query.trim().to_string();
                        if trimmed.is_empty() {
                            state.search_results.clear();
                            state.is_searching = false;
                            publish_state(&ui_state_tx, &state);
                            continue;
                        }
                        state.is_searching = true;
                        state.error_banner = None;
                        publish_state(&ui_state_tx, &state);

                        let yt_clone = Arc::clone(&yt_client);
                        let tx_search = internal_tx.clone();
                        tokio::spawn(async move {
                            let result = yt_clone.search(&trimmed).await;
                            let _ = tx_search.send(ControllerMsg::SearchDone { query: trimmed, result }).await;
                        });
                    }
                    UiCommand::PlayTrack { track, replace_queue } => {
                        queue.play_track(track.clone(), replace_queue);
                        sync_queue_to_state(&queue, &mut state);
                        let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                        let need_up_next = queue.queue().len() <= 1;
                        start_track(
                            track, gen, &mut state, &config, &mut smtc,
                            &resolver, &art_cache, &yt_client, &http_client, &internal_tx, &handle,
                            need_up_next,
                        );
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Enqueue(track) => {
                        queue.enqueue(track);
                        sync_queue_to_state(&queue, &mut state);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::PlayQueueIndex(idx) => {
                        if let Some(track) = queue.play_index(idx).cloned() {
                            sync_queue_to_state(&queue, &mut state);
                            let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                            start_track(
                                track, gen, &mut state, &config, &mut smtc,
                                &resolver, &art_cache, &yt_client, &http_client, &internal_tx, &handle,
                                false,
                            );
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    UiCommand::TogglePlayPause => {
                        match state.status {
                            PlaybackStatus::Playing => {
                                let _ = audio_cmd_tx.send(AudioCommand::Pause);
                                state.status = PlaybackStatus::Paused;
                            }
                            PlaybackStatus::Paused => {
                                let _ = audio_cmd_tx.send(AudioCommand::Resume);
                                state.status = PlaybackStatus::Playing;
                            }
                            PlaybackStatus::Stopped => {
                                if let Some(track) = queue.current().cloned() {
                                    let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                                    start_track(
                                        track, gen, &mut state, &config, &mut smtc,
                                        &resolver, &art_cache, &yt_client, &http_client, &internal_tx, &handle,
                                        false,
                                    );
                                }
                            }
                            PlaybackStatus::Buffering => {}
                        }
                        if let Some(smtc_mgr) = smtc.as_mut() {
                            let _ = smtc_mgr.update_playback(state.status, Some(state.position));
                        }
                        update_tray_status(state.status);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Play => {
                        if state.status == PlaybackStatus::Paused {
                            let _ = audio_cmd_tx.send(AudioCommand::Resume);
                            state.status = PlaybackStatus::Playing;
                        } else if state.status == PlaybackStatus::Stopped {
                            if let Some(track) = queue.current().cloned() {
                                let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                                start_track(
                                    track, gen, &mut state, &config, &mut smtc,
                                    &resolver, &art_cache, &yt_client, &http_client, &internal_tx, &handle,
                                    false,
                                );
                            }
                        }
                        if let Some(smtc_mgr) = smtc.as_mut() {
                            let _ = smtc_mgr.update_playback(state.status, Some(state.position));
                        }
                        update_tray_status(state.status);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Pause => {
                        if matches!(state.status, PlaybackStatus::Playing | PlaybackStatus::Buffering) {
                            let _ = audio_cmd_tx.send(AudioCommand::Pause);
                            state.status = PlaybackStatus::Paused;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(state.position));
                            }
                            update_tray_status(state.status);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    UiCommand::Next => {
                        if let Some(next_track) = queue.advance_next(true).cloned() {
                            sync_queue_to_state(&queue, &mut state);
                            let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                            start_track(
                                next_track, gen, &mut state, &config, &mut smtc,
                                &resolver, &art_cache, &yt_client, &http_client, &internal_tx, &handle,
                                false,
                            );
                        } else {
                            let _ = audio_cmd_tx.send(AudioCommand::Stop);
                            state.status = PlaybackStatus::Stopped;
                            state.position = Duration::ZERO;
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Previous => {
                        if state.position > Duration::from_secs(3) {
                            let _ = audio_cmd_tx.send(AudioCommand::Seek(Duration::ZERO));
                            state.position = Duration::ZERO;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(Duration::ZERO));
                            }
                        } else if let Some(prev_track) = queue.previous().cloned() {
                            sync_queue_to_state(&queue, &mut state);
                            let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                            start_track(
                                prev_track, gen, &mut state, &config, &mut smtc,
                                &resolver, &art_cache, &yt_client, &http_client, &internal_tx, &handle,
                                false,
                            );
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Seek(target) => {
                        let _ = audio_cmd_tx.send(AudioCommand::Seek(target));
                        state.position = target;
                        if let Some(smtc_mgr) = smtc.as_mut() {
                            let _ = smtc_mgr.update_playback(state.status, Some(target));
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::SetVolume(vol) => {
                        let clamped = vol.clamp(0.0, 1.0);
                        state.volume = clamped;
                        state.is_muted = false;
                        config.volume = clamped;
                        let _ = audio_cmd_tx.send(AudioCommand::SetVolume(clamped));
                        let _ = config::save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::ToggleMute => {
                        state.is_muted = !state.is_muted;
                        let effective = if state.is_muted { 0.0 } else { state.volume };
                        let _ = audio_cmd_tx.send(AudioCommand::SetVolume(effective));
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::ToggleShuffle => {
                        let shuffled = queue.toggle_shuffle();
                        config.shuffle = shuffled;
                        sync_queue_to_state(&queue, &mut state);
                        let _ = config::save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::CycleRepeat => {
                        let repeat = queue.cycle_repeat();
                        config.repeat = repeat;
                        sync_queue_to_state(&queue, &mut state);
                        let _ = config::save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::SetFlyoutVisible(visible) => {
                        update_tray_flyout_visible(visible);
                    }
                    UiCommand::UpdateConfig(new_cfg) => {
                        if new_cfg.launch_on_startup != config.launch_on_startup {
                            if let Err(err) = config::set_launch_on_startup(new_cfg.launch_on_startup) {
                                warn!("Failed to update startup registry key: {err}");
                                state.error_banner = Some(format!("Startup registry error: {err}"));
                            }
                        }
                        if new_cfg.shuffle != config.shuffle {
                            queue.set_shuffle(new_cfg.shuffle);
                        }
                        if new_cfg.repeat != config.repeat {
                            queue.set_repeat(new_cfg.repeat);
                        }
                        config = new_cfg;
                        config.volume = config.volume.clamp(0.0, 1.0);
                        state.config = config.clone();
                        sync_queue_to_state(&queue, &mut state);
                        let _ = config::save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::SaveAuthCookies(raw_cookies) => {
                        match config::save_auth_cookies(&raw_cookies) {
                            Ok(()) => {
                                let new_client = YtMusicClient::new(Some(raw_cookies.trim())).await;
                                match new_client {
                                    Ok(c) => {
                                        yt_client = Arc::new(c);
                                        state.has_auth_cookies = config::has_auth_cookies();
                                        state.error_banner = None;
                                    }
                                    Err(err) => {
                                        state.error_banner = Some(format!("Cookie auth error: {err}"));
                                    }
                                }
                            }
                            Err(err) => {
                                state.error_banner = Some(format!("Failed to encrypt cookies: {err}"));
                            }
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::ClearAuthCookies => {
                        let _ = config::clear_auth_cookies();
                        if let Ok(c) = YtMusicClient::new_unauthenticated().await {
                            yt_client = Arc::new(c);
                        }
                        state.has_auth_cookies = false;
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Quit => {
                        let _ = audio_cmd_tx.send(AudioCommand::Stop);
                        flyout_ctrl.quit();
                        break;
                    }
                }
            }

            Some(msg) = internal_rx.recv() => {
                match msg {
                    ControllerMsg::SearchDone { query: _, result } => {
                        state.is_searching = false;
                        match result {
                            Ok(results) => state.search_results = results,
                            Err(err) => state.error_banner = Some(format!("Search failed: {err}")),
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    ControllerMsg::ArtLoaded { video_id, art } => {
                        if state.current_track.as_ref().map(|t| t.video_id.as_str()) == Some(video_id.as_str()) {
                            state.current_art = Some(art);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    ControllerMsg::UpNextLoaded { for_video_id, tracks } => {
                        if state.current_track.as_ref().map(|t| t.video_id.as_str()) == Some(for_video_id.as_str()) {
                            let filtered: Vec<TrackMetadata> = tracks
                                .into_iter()
                                .filter(|t| t.video_id != for_video_id)
                                .collect();
                            queue.append_up_next(filtered);
                            sync_queue_to_state(&queue, &mut state);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    ControllerMsg::StreamReady { gen, track: _, source, format_hint } => {
                        if load_gen.load(Ordering::SeqCst) == gen {
                            if let Err(err) = audio_cmd_tx.send(AudioCommand::LoadAndPlay { source, format_hint }) {
                                error!("Failed to send LoadAndPlay to decoder thread: {err}");
                                state.status = PlaybackStatus::Stopped;
                                state.error_banner = Some("Audio decoder unavailable".to_string());
                                publish_state(&ui_state_tx, &state);
                            }
                        } else {
                            debug!("Discarding stale resolved stream (gen {gen})");
                        }
                    }
                    ControllerMsg::StreamFailed { gen, error } => {
                        error!("StreamFailed (gen={gen}): {error}");
                        if load_gen.load(Ordering::SeqCst) == gen {
                            state.status = PlaybackStatus::Stopped;
                            state.error_banner = Some(error);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                }
            }

            _ = tick.tick() => {
                // Bind SMTC once the UI thread has attached the Win32 HWND.
                if smtc.is_none() {
                    if let Ok(hwnd) = hwnd_rx.try_recv() {
                        match SmtcManager::new(hwnd, ui_cmd_tx.clone()) {
                            Ok(mgr) => {
                                smtc = Some(mgr);
                                info!("Windows SMTC attached to flyout HWND {hwnd}");
                            }
                            Err(err) => warn!("Failed to initialize SMTC: {err}"),
                        }
                    }
                }

                // Poll SystemTray events on the main thread only when events are pending.
                poll_tray_on_main_thread(flyout_ctrl.clone(), ui_cmd_tx.clone());

                // Drain AudioEvent channel from Decoder Thread.
                let mut state_dirty = false;
                while let Ok(ev) = audio_event_rx.try_recv() {
                    match ev {
                        AudioEvent::PositionUpdate(pos) => {
                            state.position = pos;
                            if state.status == PlaybackStatus::Buffering {
                                state.status = PlaybackStatus::Playing;
                            }
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(pos));
                            }
                            // T-15s pre-fetching for gapless track transition.
                            if let (Some(curr), Some(next)) = (state.current_track.as_ref(), queue.peek_next()) {
                                resolver.maybe_prefetch(
                                    &handle,
                                    &next.video_id,
                                    config.audio_quality,
                                    pos,
                                    curr.duration,
                                );
                            }
                            state_dirty = true;
                        }
                        AudioEvent::Buffering(is_buffering) => {
                            state.status = if is_buffering {
                                PlaybackStatus::Buffering
                            } else {
                                PlaybackStatus::Playing
                            };
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(state.position));
                            }
                            update_tray_status(state.status);
                            state_dirty = true;
                        }
                        AudioEvent::TrackEnded => {
                            if let Some(next_track) = queue.advance_next(false).cloned() {
                                sync_queue_to_state(&queue, &mut state);
                                let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                                start_track(
                                    next_track, gen, &mut state, &config, &mut smtc,
                                    &resolver, &art_cache, &yt_client, &http_client, &internal_tx, &handle,
                                    false,
                                );
                            } else {
                                state.status = PlaybackStatus::Stopped;
                                state.position = Duration::ZERO;
                                if let Some(smtc_mgr) = smtc.as_mut() {
                                    let _ = smtc_mgr.update_playback(PlaybackStatus::Stopped, Some(Duration::ZERO));
                                }
                                update_tray_status(PlaybackStatus::Stopped);
                            }
                            state_dirty = true;
                        }
                        AudioEvent::DeviceChanged => {
                            info!("Audio output device changed; decoder hot-swapped WASAPI stream");
                        }
                        AudioEvent::Error(err) => {
                            warn!("Audio decoder error: {err}");
                            state.status = PlaybackStatus::Stopped;
                            state.error_banner = Some(err);
                            state_dirty = true;
                        }
                    }
                }
                if state_dirty {
                    publish_state(&ui_state_tx, &state);
                }
            }
        }
    }
}
