mod library;
mod playback;

use library::{fetch_search_thumbnails, sync_queue_to_state};
use playback::{start_track, TrackServices};

use crate::config;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, SendError, Sender, TrySendError};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

use crate::audio::QueueManager;
use crate::os::smtc::SmtcManager;
use crate::state::{
    AlbumArtRgba, AppConfig, AudioCommand, AudioEvent, PlaybackStatus, PlaylistSummary, SearchMode,
    TrackMetadata, UiCommand, UiState,
};
use crate::ui::FlyoutController;
use crate::ytmusic::art_cache::ArtCache;
use crate::ytmusic::client::YtMusicClient;
use crate::ytmusic::resolver::StreamResolver;
use crate::ytmusic::stream::{build_stream_http_client, HttpRangeMediaSource};

use crate::app_tray::{
    poll_tray_on_main_thread, update_tray_flyout_visible, update_tray_pill_visible,
    update_tray_status,
};

enum ControllerMsg {
    SongsSearchDone {
        gen: u64,
        result: Result<Vec<TrackMetadata>>,
    },
    PlaylistsSearchDone {
        gen: u64,
        result: Result<Vec<PlaylistSummary>>,
    },
    PlaylistOpened {
        gen: u64,
        result: Result<Vec<TrackMetadata>>,
    },
    ArtLoaded {
        video_id: String,
        art: AlbumArtRgba,
    },
    UpNextArtLoaded {
        url: String,
        art: AlbumArtRgba,
    },
    SearchArtLoaded {
        url: String,
        art: AlbumArtRgba,
    },
    UpNextLoaded {
        for_video_id: String,
        tracks: Vec<TrackMetadata>,
    },
    StreamReady {
        gen: u64,
        source: HttpRangeMediaSource,
        format_hint: String,
        bitrate_kbps: u32,
    },
    StreamFailed {
        gen: u64,
        error: String,
    },
}

const MAX_SEARCH_ART_ENTRIES: usize = 25;

fn spawn_save_config(cfg: &AppConfig) {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(err) = config::save_config(&cfg) {
            warn!("Failed to save config: {err}");
        }
    });
}

fn send_audio(tx: &Sender<AudioCommand>, cmd: AudioCommand) -> bool {
    match tx.try_send(cmd) {
        Ok(()) => true,
        Err(TrySendError::Full(cmd)) => {
            let result = tokio::task::block_in_place(|| tx.send(cmd));
            match result {
                Ok(()) => true,
                Err(SendError(_cmd)) => {
                    warn!("Audio decoder thread disconnected; dropped audio command");
                    false
                }
            }
        }
        Err(TrySendError::Disconnected(_cmd)) => {
            warn!("Audio decoder thread disconnected; dropped audio command");
            false
        }
    }
}

pub(crate) struct ControllerChannels {
    pub(crate) ui_cmd_tx: mpsc::Sender<UiCommand>,
    pub(crate) ui_cmd_rx: mpsc::Receiver<UiCommand>,
    pub(crate) ui_state_tx: watch::Sender<UiState>,
    pub(crate) audio_cmd_tx: Sender<AudioCommand>,
    pub(crate) audio_event_rx: Receiver<AudioEvent>,
    pub(crate) flyout_ctrl: FlyoutController,
    pub(crate) hwnd_rx: Receiver<isize>,
}

pub(crate) async fn run_controller(
    handle: Handle,
    initial_config: AppConfig,
    channels: ControllerChannels,
) {
    let ControllerChannels {
        ui_cmd_tx,
        mut ui_cmd_rx,
        ui_state_tx,
        audio_cmd_tx,
        audio_event_rx,
        flyout_ctrl,
        hwnd_rx,
    } = channels;
    let http_client = reqwest::Client::builder()
        .http1_only()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    // Streaming media bodies can live for the whole track and intentionally apply
    // backpressure via the ring buffer, so they must not use the 20s API timeout.
    let stream_http_client = build_stream_http_client().unwrap_or_else(|err| {
        warn!("Failed to build dedicated streaming HTTP client ({err:#}); using shared client");
        http_client.clone()
    });

    let warmup_client = http_client.clone();
    tokio::spawn(async move {
        let _ = warmup_client
            .head("https://music.youtube.com")
            .timeout(Duration::from_secs(4))
            .send()
            .await;
    });

    let resolver = Arc::new(StreamResolver::new(http_client.clone()));
    let art_cache = Arc::new(ArtCache::new(http_client.clone()));
    let mut queue = QueueManager::new(initial_config.shuffle, initial_config.repeat);

    let cookies = match config::load_auth_cookies() {
        Ok(c) => c,
        Err(err) => {
            warn!("Failed to decrypt saved auth cookies: {err}");
            None
        }
    };

    let mut yt_client: Option<Arc<YtMusicClient>> = match YtMusicClient::new(cookies.as_deref()).await {
        Ok(client) => Some(Arc::new(client)),
        Err(err) => {
            warn!("Failed to initialize authenticated YtMusicClient: {err}; falling back to unauthenticated");
            match YtMusicClient::new_unauthenticated().await {
                Ok(client) => Some(Arc::new(client)),
                Err(unauth_err) => {
                    warn!("Failed to initialize unauthenticated YtMusicClient (offline?): {unauth_err}");
                    None
                }
            }
        }
    };

    let mut smtc: Option<SmtcManager> = None;
    let mut state = ui_state_tx.borrow().clone();
    if yt_client.is_none() {
        state.error_banner = Some("YouTube Music unavailable (offline?) — retry search when connected".to_string());
    }
    let mut config = initial_config;
    let mut pending_config_save: Option<Instant> = None;
    let load_gen = Arc::new(AtomicU64::new(0));
    let first_audio_started = Mutex::new(None::<(Instant, bool)>);

    let mut search_gen: u64 = 0;

    let (internal_tx, mut internal_rx) = mpsc::channel::<ControllerMsg>(64);
    let mut tick = tokio::time::interval(Duration::from_millis(40));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let publish_state = |tx: &watch::Sender<UiState>, s: &UiState| {
        let _ = tx.send(s.clone());
        flyout_ctrl.notify_state_changed();
    };

    loop {
        tokio::select! {
            Some(cmd) = ui_cmd_rx.recv() => {
                match cmd {
                    UiCommand::Search { query, mode } => {
                        let trimmed = query.trim().to_string();
                        search_gen = search_gen.wrapping_add(1);
                        let gen = search_gen;
                        state.search_mode = mode;
                        if trimmed.is_empty() {
                            state.search_results.clear();
                            state.playlist_results.clear();
                            state.search_art.clear();
                            state.is_searching = false;
                            publish_state(&ui_state_tx, &state);
                            continue;
                        }
                        state.is_searching = true;
                        state.error_banner = None;
                        publish_state(&ui_state_tx, &state);

                        if yt_client.is_none() {
                            if let Ok(c) = YtMusicClient::new_unauthenticated().await {
                                yt_client = Some(Arc::new(c));
                            }
                        }
                        let Some(yt_clone) = yt_client.clone() else {
                            state.is_searching = false;
                            state.error_banner = Some("YouTube Music unavailable (offline?)".to_string());
                            publish_state(&ui_state_tx, &state);
                            continue;
                        };
                        let tx_search = internal_tx.clone();
                        tokio::spawn(async move {
                            match mode {
                                SearchMode::Songs => {
                                    let result = yt_clone.search(&trimmed).await;
                                    let _ = tx_search.send(ControllerMsg::SongsSearchDone { gen, result }).await;
                                }
                                SearchMode::Playlists => {
                                    let result = yt_clone.search_playlists(&trimmed).await;
                                    let _ = tx_search.send(ControllerMsg::PlaylistsSearchDone { gen, result }).await;
                                }
                            }
                        });
                    }
                    UiCommand::OpenPlaylist(playlist_id) => {
                        let trimmed = playlist_id.trim().to_string();
                        if trimmed.is_empty() {
                            continue;
                        }
                        search_gen = search_gen.wrapping_add(1);
                        let gen = search_gen;
                        state.is_searching = true;
                        state.error_banner = None;
                        publish_state(&ui_state_tx, &state);

                        if yt_client.is_none() {
                            if let Ok(c) = YtMusicClient::new_unauthenticated().await {
                                yt_client = Some(Arc::new(c));
                            }
                        }
                        let Some(yt_clone) = yt_client.clone() else {
                            state.is_searching = false;
                            state.error_banner = Some("YouTube Music unavailable (offline?)".to_string());
                            publish_state(&ui_state_tx, &state);
                            continue;
                        };
                        let tx_pl = internal_tx.clone();
                        tokio::spawn(async move {
                            let result = yt_clone.get_playlist(&trimmed).await;
                            let _ = tx_pl.send(ControllerMsg::PlaylistOpened { gen, result }).await;
                        });
                    }
                    UiCommand::PlayTrack { track, replace_queue } => {
                        queue.play_track(track.clone(), replace_queue);
                        sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                        let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                        let need_up_next = queue.queue().len() <= 1;
                        start_track(
                            track, gen, &mut state, &config, &mut smtc,
                            TrackServices {
                                first_audio_started: &first_audio_started,
                                audio_cmd_tx: &audio_cmd_tx,
                                resolver: &resolver,
                                art_cache: &art_cache,
                                yt_client: &yt_client,
                                stream_client: &stream_http_client,
                                internal_tx: &internal_tx,
                                handle: &handle,
                            },
                            need_up_next,
                        );
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Enqueue(track) => {
                        queue.enqueue(track);
                        sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::PlayQueueIndex(idx) => {
                        if let Some(track) = queue.play_index(idx).cloned() {
                            sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                            let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                            start_track(
                                track, gen, &mut state, &config, &mut smtc,
                                TrackServices {
                                first_audio_started: &first_audio_started,
                                audio_cmd_tx: &audio_cmd_tx,
                                resolver: &resolver,
                                art_cache: &art_cache,
                                yt_client: &yt_client,
                                stream_client: &stream_http_client,
                                internal_tx: &internal_tx,
                                handle: &handle,
                            },
                                false,
                            );
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    UiCommand::RemoveQueueIndex(idx) => {
                        if queue.remove_index(idx).is_some() {
                            sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    UiCommand::ClearUpcomingQueue => {
                        if queue.clear_upcoming() > 0 {
                            sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    UiCommand::TogglePlayPause => {
                        match state.status {
                            PlaybackStatus::Playing | PlaybackStatus::Buffering => {
                                send_audio(&audio_cmd_tx, AudioCommand::Pause);
                                state.status = PlaybackStatus::Paused;
                            }
                            PlaybackStatus::Paused => {
                                send_audio(&audio_cmd_tx, AudioCommand::Resume);
                                state.status = PlaybackStatus::Playing;
                            }
                            PlaybackStatus::Stopped => {
                                if let Some(track) = queue.current().cloned() {
                                    let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                                    start_track(
                                        track, gen, &mut state, &config, &mut smtc,
                                        TrackServices {
                                first_audio_started: &first_audio_started,
                                audio_cmd_tx: &audio_cmd_tx,
                                resolver: &resolver,
                                art_cache: &art_cache,
                                yt_client: &yt_client,
                                stream_client: &stream_http_client,
                                internal_tx: &internal_tx,
                                handle: &handle,
                            },
                                        false,
                                    );
                                }
                            }
                        }
                        if let Some(smtc_mgr) = smtc.as_mut() {
                            let _ = smtc_mgr.update_playback(state.status, Some(state.position));
                        }
                        update_tray_status(state.status);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Play => {
                        if state.status == PlaybackStatus::Paused {
                            send_audio(&audio_cmd_tx, AudioCommand::Resume);
                            state.status = PlaybackStatus::Playing;
                        } else if state.status == PlaybackStatus::Stopped {
                            if let Some(track) = queue.current().cloned() {
                                let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                                start_track(
                                    track, gen, &mut state, &config, &mut smtc,
                                    TrackServices {
                                first_audio_started: &first_audio_started,
                                audio_cmd_tx: &audio_cmd_tx,
                                resolver: &resolver,
                                art_cache: &art_cache,
                                yt_client: &yt_client,
                                stream_client: &stream_http_client,
                                internal_tx: &internal_tx,
                                handle: &handle,
                            },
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
                            send_audio(&audio_cmd_tx, AudioCommand::Pause);
                            state.status = PlaybackStatus::Paused;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(state.position));
                            }
                            update_tray_status(state.status);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    UiCommand::Stop => {
                        load_gen.fetch_add(1, Ordering::SeqCst);
                        send_audio(&audio_cmd_tx, AudioCommand::Stop);
                        state.status = PlaybackStatus::Stopped;
                        state.position = Duration::ZERO;
                        state.buffered_fraction = 0.0;
                        state.stream_format_hint.clear();
                        state.stream_bitrate_kbps = 0;
                        *first_audio_started.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        if let Some(smtc_mgr) = smtc.as_mut() {
                            let _ = smtc_mgr.update_playback(PlaybackStatus::Stopped, Some(Duration::ZERO));
                        }
                        update_tray_status(PlaybackStatus::Stopped);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Next => {
                        if let Some(next_track) = queue.advance_next(true).cloned() {
                            sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                            let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                            start_track(
                                next_track, gen, &mut state, &config, &mut smtc,
                                TrackServices {
                                first_audio_started: &first_audio_started,
                                audio_cmd_tx: &audio_cmd_tx,
                                resolver: &resolver,
                                art_cache: &art_cache,
                                yt_client: &yt_client,
                                stream_client: &stream_http_client,
                                internal_tx: &internal_tx,
                                handle: &handle,
                            },
                                false,
                            );
                        } else {
                            load_gen.fetch_add(1, Ordering::SeqCst);
                            send_audio(&audio_cmd_tx, AudioCommand::Stop);
                            state.status = PlaybackStatus::Stopped;
                            state.position = Duration::ZERO;
                            state.buffered_fraction = 0.0;
                            state.stream_format_hint.clear();
                            state.stream_bitrate_kbps = 0;
                            *first_audio_started.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(PlaybackStatus::Stopped, Some(Duration::ZERO));
                            }
                            update_tray_status(PlaybackStatus::Stopped);
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Previous => {
                        if state.position > Duration::from_secs(3) {
                            send_audio(&audio_cmd_tx, AudioCommand::Seek(Duration::ZERO));
                            state.position = Duration::ZERO;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(Duration::ZERO));
                            }
                        } else {
                            let before_index = queue.queue_index();
                            let before_id = queue.current().map(|t| t.video_id.clone());
                            if let Some(prev_track) = queue.previous().cloned() {
                                let same_track = queue.queue_index() == before_index
                                    && before_id.as_deref() == Some(prev_track.video_id.as_str());
                                if same_track {


                                    send_audio(&audio_cmd_tx, AudioCommand::Seek(Duration::ZERO));
                                    state.position = Duration::ZERO;
                                    if let Some(smtc_mgr) = smtc.as_mut() {
                                        let _ = smtc_mgr.update_playback(state.status, Some(Duration::ZERO));
                                    }
                                } else {
                                    sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                                    let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                                    start_track(
                                        prev_track, gen, &mut state, &config, &mut smtc,
                                        TrackServices {
                                first_audio_started: &first_audio_started,
                                audio_cmd_tx: &audio_cmd_tx,
                                resolver: &resolver,
                                art_cache: &art_cache,
                                yt_client: &yt_client,
                                stream_client: &stream_http_client,
                                internal_tx: &internal_tx,
                                handle: &handle,
                            },
                                        false,
                                    );
                                }
                            }
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Seek(target) => {

                        if state.current_track.is_some()
                            && matches!(state.status, PlaybackStatus::Playing | PlaybackStatus::Paused)
                        {
                            let target = if let Some(track) = state.current_track.as_ref() {
                                if track.duration.is_zero() {
                                    target
                                } else {
                                    target.min(track.duration)
                                }
                            } else {
                                target
                            };
                            send_audio(&audio_cmd_tx, AudioCommand::Seek(target));
                            state.position = target;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(target));
                            }
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    UiCommand::SetVolume(vol) => {
                        let clamped = vol.clamp(0.0, 1.0);
                        state.volume = clamped;
                        if clamped > 0.0 {
                            state.is_muted = false;
                        }
                        config.volume = clamped;
                        state.config.volume = clamped;
                        let effective = if state.is_muted { 0.0 } else { clamped };
                        send_audio(&audio_cmd_tx, AudioCommand::SetVolume(effective));
                        pending_config_save = Some(Instant::now() + Duration::from_millis(400));
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::ToggleMute => {
                        state.is_muted = !state.is_muted;
                        let effective = if state.is_muted { 0.0 } else { state.volume };
                        send_audio(&audio_cmd_tx, AudioCommand::SetVolume(effective));
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::ToggleShuffle => {
                        let shuffled = queue.toggle_shuffle();
                        config.shuffle = shuffled;
                        state.config.shuffle = shuffled;
                        sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                        spawn_save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::CycleRepeat => {
                        let repeat = queue.cycle_repeat();
                        config.repeat = repeat;
                        state.config.repeat = repeat;
                        sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                        spawn_save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::SetFlyoutVisible(visible) => {
                        update_tray_flyout_visible(visible);
                    }
                    UiCommand::SetTaskbarPillVisible(visible) => {
                        state.show_taskbar_pill = visible;
                        config.show_taskbar_pill = visible;
                        state.config.show_taskbar_pill = visible;
                        update_tray_pill_visible(visible);
                        spawn_save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::ToggleTaskbarPill => {
                        let visible = !state.show_taskbar_pill;
                        state.show_taskbar_pill = visible;
                        config.show_taskbar_pill = visible;
                        state.config.show_taskbar_pill = visible;
                        update_tray_pill_visible(visible);
                        spawn_save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::DismissError => {
                        state.error_banner = None;
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::UpdateConfig(mut new_cfg) => {
                        if new_cfg.launch_on_startup != config.launch_on_startup {
                            let enabled = new_cfg.launch_on_startup;
                            let reg_result = tokio::task::spawn_blocking(move || {
                                config::set_launch_on_startup(enabled)
                            })
                            .await;
                            match reg_result {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => {
                                    warn!("Failed to update startup registry key: {err}");
                                    state.error_banner =
                                        Some(format!("Startup registry error: {err}"));
                                    new_cfg.launch_on_startup = config.launch_on_startup;
                                }
                                Err(join_err) => {
                                    warn!("Startup registry task failed: {join_err}");
                                    new_cfg.launch_on_startup = config.launch_on_startup;
                                }
                            }
                        }
                        if new_cfg.shuffle != config.shuffle {
                            queue.set_shuffle(new_cfg.shuffle);
                        }
                        if new_cfg.repeat != config.repeat {
                            queue.set_repeat(new_cfg.repeat);
                        }
                        if new_cfg.show_taskbar_pill != config.show_taskbar_pill {
                            update_tray_pill_visible(new_cfg.show_taskbar_pill);
                        }
                        config = new_cfg;
                        config.volume = config.volume.clamp(0.0, 1.0);
                        state.show_taskbar_pill = config.show_taskbar_pill;
                        state.config = config.clone();
                        sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                        spawn_save_config(&config);
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::SaveAuthCookies(raw_cookies) => {
                        let trimmed = raw_cookies.trim().to_string();
                        state.auth_feedback = Some("Validating cookies…".to_string());
                        state.error_banner = None;
                        publish_state(&ui_state_tx, &state);

                        match YtMusicClient::new(Some(&trimmed)).await {
                            Ok(c) => {
                                let to_save = trimmed.clone();
                                let save_res = tokio::task::spawn_blocking(move || {
                                    config::save_auth_cookies(&to_save)
                                })
                                .await;
                                match save_res {
                                    Ok(Ok(())) => {
                                        yt_client = Some(Arc::new(c));
                                        state.has_auth_cookies = true;
                                        state.error_banner = None;
                                        state.auth_feedback =
                                            Some("Cookies validated and saved".to_string());
                                    }
                                    Ok(Err(err)) => {
                                        state.error_banner =
                                            Some(format!("Failed to encrypt cookies: {err}"));
                                        state.auth_feedback = Some(
                                            "Cookies validated but could not be saved".to_string(),
                                        );
                                    }
                                    Err(join_err) => {
                                        state.error_banner =
                                            Some(format!("Failed to save cookies: {join_err}"));
                                        state.auth_feedback = Some(
                                            "Cookies validated but could not be saved".to_string(),
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                state.error_banner = Some(format!("Cookie auth error: {err}"));
                                state.has_auth_cookies = tokio::task::spawn_blocking(
                                    config::has_auth_cookies,
                                )
                                .await
                                .unwrap_or(false);
                                state.auth_feedback =
                                    Some("Cookies rejected — not saved".to_string());
                            }
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::ClearAuthCookies => {
                        let _ = tokio::task::spawn_blocking(config::clear_auth_cookies).await;
                        yt_client = YtMusicClient::new_unauthenticated().await.ok().map(Arc::new);
                        state.has_auth_cookies = false;
                        state.error_banner = None;
                        state.auth_feedback = Some("Cookies cleared".to_string());
                        publish_state(&ui_state_tx, &state);
                    }
                    UiCommand::Quit => {
                        if pending_config_save.take().is_some() {
                            let _ = config::save_config(&config);
                        }
                        send_audio(&audio_cmd_tx, AudioCommand::Stop);
                        flyout_ctrl.quit();
                        break;
                    }
                }
            }

            Some(msg) = internal_rx.recv() => {
                match msg {
                    ControllerMsg::SongsSearchDone { gen, result } => {
                        if gen != search_gen {
                            debug!("Discarding stale song search response (gen {gen}, current {search_gen})");
                            continue;
                        }
                        state.is_searching = false;
                        match result {
                            Ok(results) => {
                                let urls: Vec<String> = results.iter().map(|t| t.thumbnail_url.clone()).collect();
                                if let Some(first) = results.first() {
                                    resolver.prefetch_now(&handle, &first.video_id, config.audio_quality);
                                }
                                state.search_results = results;
                                fetch_search_thumbnails(urls, &mut state, &art_cache, &internal_tx);
                            }
                            Err(err) => state.error_banner = Some(format!("Search failed: {err}")),
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    ControllerMsg::PlaylistsSearchDone { gen, result } => {
                        if gen != search_gen {
                            debug!("Discarding stale playlist search response (gen {gen}, current {search_gen})");
                            continue;
                        }
                        state.is_searching = false;
                        match result {
                            Ok(results) => {
                                let urls: Vec<String> = results.iter().map(|p| p.thumbnail_url.clone()).collect();
                                state.playlist_results = results;
                                fetch_search_thumbnails(urls, &mut state, &art_cache, &internal_tx);
                            }
                            Err(err) => state.error_banner = Some(format!("Playlist search failed: {err}")),
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    ControllerMsg::PlaylistOpened { gen, result } => {
                        if gen != search_gen {
                            debug!("Discarding stale playlist-open response (gen {gen}, current {search_gen})");
                            continue;
                        }
                        state.is_searching = false;
                        match result {
                            Ok(tracks) => {
                                let urls: Vec<String> = tracks.iter().map(|t| t.thumbnail_url.clone()).collect();
                                state.search_mode = SearchMode::Songs;
                                state.search_results = tracks;
                                fetch_search_thumbnails(urls, &mut state, &art_cache, &internal_tx);
                            }
                            Err(err) => state.error_banner = Some(format!("Failed to open playlist: {err}")),
                        }
                        publish_state(&ui_state_tx, &state);
                    }
                    ControllerMsg::ArtLoaded { video_id, art } => {
                        if state.current_track.as_ref().map(|t| t.video_id.as_str()) == Some(video_id.as_str()) {
                            state.current_art = Some(art);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    ControllerMsg::UpNextArtLoaded { url, art } => {
                        if state.up_next_track.as_ref().map(|t| t.thumbnail_url.as_str()) == Some(url.as_str()) {
                            state.up_next_art = Some(art);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    ControllerMsg::SearchArtLoaded { url, art } => {


                        let belongs = state.search_results.iter().any(|t| t.thumbnail_url == url)
                            || state.playlist_results.iter().any(|p| p.thumbnail_url == url)
                            || state.queue.iter().any(|t| t.thumbnail_url == url);
                        if !belongs {
                            debug!("Discarding stale search thumbnail for {url}");
                            continue;
                        }
                        if state.search_art.len() < MAX_SEARCH_ART_ENTRIES
                            && !state.search_art.iter().any(|(u, _)| u == &url)
                        {
                            state.search_art.push((url, art));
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
                            sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                    ControllerMsg::StreamReady { gen, source, format_hint, bitrate_kbps } => {
                        if load_gen.load(Ordering::SeqCst) == gen {
                            state.stream_format_hint = format_hint.clone();
                            state.stream_bitrate_kbps = bitrate_kbps;
                            let start_paused = state.status == PlaybackStatus::Paused;
                            let sent = send_audio(
                                &audio_cmd_tx,
                                AudioCommand::LoadAndPlay {
                                    source,
                                    format_hint,
                                    generation: gen,
                                    start_paused,
                                },
                            );
                            if !sent {
                                error!("Failed to send LoadAndPlay to decoder thread");
                                state.status = PlaybackStatus::Stopped;
                                state.stream_format_hint.clear();
                                state.stream_bitrate_kbps = 0;
                                state.error_banner = Some("Audio decoder unavailable".to_string());
                                *first_audio_started.lock().unwrap_or_else(|e| e.into_inner()) = None;
                                if let Some(smtc_mgr) = smtc.as_mut() {
                                    let _ = smtc_mgr.update_playback(PlaybackStatus::Stopped, Some(state.position));
                                }
                                update_tray_status(PlaybackStatus::Stopped);
                            }
                            publish_state(&ui_state_tx, &state);
                        } else {
                            debug!("Discarding stale resolved stream (gen {gen})");
                        }
                    }
                    ControllerMsg::StreamFailed { gen, error } => {
                        if load_gen.load(Ordering::SeqCst) == gen {
                            load_gen.fetch_add(1, Ordering::SeqCst);
                            send_audio(&audio_cmd_tx, AudioCommand::Stop);
                            state.status = PlaybackStatus::Stopped;
                            state.position = Duration::ZERO;
                            state.error_banner = Some(error);
                            *first_audio_started.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(PlaybackStatus::Stopped, Some(Duration::ZERO));
                            }
                            update_tray_status(PlaybackStatus::Stopped);
                            publish_state(&ui_state_tx, &state);
                        }
                    }
                }
            }

            _ = tick.tick() => {
                if let Some(deadline) = pending_config_save {
                    if Instant::now() >= deadline {
                        pending_config_save = None;
                        let cfg_clone = config.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = config::save_config(&cfg_clone);
                        });
                    }
                }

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


                poll_tray_on_main_thread(flyout_ctrl.clone(), ui_cmd_tx.clone());


                let mut state_dirty = false;
                while let Ok(ev) = audio_event_rx.try_recv() {
                    let current_gen = load_gen.load(Ordering::SeqCst);
                    match &ev {
                        AudioEvent::PositionUpdate { generation, .. }
                        | AudioEvent::Buffering { generation, .. }
                        | AudioEvent::TrackEnded { generation }
                        | AudioEvent::Error { generation, .. } => {
                            if *generation != current_gen {
                                debug!(
                                    "Discarding stale audio event {ev:?} (gen {generation}, current {current_gen})"
                                );
                                continue;
                            }
                        }
                        AudioEvent::OutputInfo { .. } | AudioEvent::DeviceChanged => {}
                    }

                    if matches!(
                        ev,
                        AudioEvent::PositionUpdate { .. }
                            | AudioEvent::Buffering {
                                is_buffering: false,
                                ..
                            }
                    ) {
                        let mut timer = first_audio_started.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some((started, true)) = *timer {
                            info!(time_to_first_audio_ms = started.elapsed().as_millis() as u64, "First audio ready");
                            *timer = None;
                        }
                    }
                    match ev {
                        AudioEvent::PositionUpdate { position, buffered_fraction, .. } => {
                            state.position = position;
                            state.buffered_fraction = buffered_fraction;
                            if state.status == PlaybackStatus::Buffering {
                                state.status = PlaybackStatus::Playing;
                                update_tray_status(PlaybackStatus::Playing);
                            }
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(position));
                            }

                            if let (Some(curr), Some(next)) = (state.current_track.as_ref(), queue.peek_next()) {
                                resolver.maybe_prefetch(
                                    &handle,
                                    &next.video_id,
                                    config.audio_quality,
                                    position,
                                    curr.duration,
                                );
                            }
                            state_dirty = true;
                        }
                        AudioEvent::OutputInfo { device_name, sample_rate_hz } => {
                            state.output_device_name = device_name;
                            state.output_sample_rate_hz = sample_rate_hz;
                            state_dirty = true;
                        }
                        AudioEvent::Buffering { is_buffering, .. } => {
                            let was_paused = state.status == PlaybackStatus::Paused;
                            state.status = if is_buffering {
                                if was_paused { PlaybackStatus::Paused } else { PlaybackStatus::Buffering }
                            } else if was_paused {
                                PlaybackStatus::Paused
                            } else {



                                if let Some((_, ready)) = first_audio_started.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                                    *ready = true;
                                }
                                PlaybackStatus::Playing
                            };
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(state.status, Some(state.position));
                            }
                            update_tray_status(state.status);
                            state_dirty = true;
                        }
                        AudioEvent::TrackEnded { .. } => {
                            if let Some(next_track) = queue.advance_next(false).cloned() {
                                sync_queue_to_state(&queue, &mut state, &art_cache, &internal_tx);
                                let gen = load_gen.fetch_add(1, Ordering::SeqCst) + 1;
                                start_track(
                                    next_track, gen, &mut state, &config, &mut smtc,
                                    TrackServices {
                                first_audio_started: &first_audio_started,
                                audio_cmd_tx: &audio_cmd_tx,
                                resolver: &resolver,
                                art_cache: &art_cache,
                                yt_client: &yt_client,
                                stream_client: &stream_http_client,
                                internal_tx: &internal_tx,
                                handle: &handle,
                            },
                                    false,
                                );
                            } else {
                                load_gen.fetch_add(1, Ordering::SeqCst);
                                state.status = PlaybackStatus::Stopped;
                                state.position = Duration::ZERO;
                                state.buffered_fraction = 0.0;
                                state.stream_format_hint.clear();
                                state.stream_bitrate_kbps = 0;
                                *first_audio_started.lock().unwrap_or_else(|e| e.into_inner()) = None;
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
                        AudioEvent::Error { message, .. } => {
                            warn!("Audio decoder error: {message}");
                            // Invalidate any remaining events from the failed load.
                            load_gen.fetch_add(1, Ordering::SeqCst);
                            state.status = PlaybackStatus::Stopped;
                            state.position = Duration::ZERO;
                            state.buffered_fraction = 0.0;
                            state.stream_format_hint.clear();
                            state.stream_bitrate_kbps = 0;
                            state.error_banner = Some(message);
                            *first_audio_started.lock().unwrap_or_else(|e| e.into_inner()) = None;
                            if let Some(smtc_mgr) = smtc.as_mut() {
                                let _ = smtc_mgr.update_playback(PlaybackStatus::Stopped, Some(Duration::ZERO));
                            }
                            update_tray_status(PlaybackStatus::Stopped);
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
