use super::*;

fn send_ui_cmd(tx: &mpsc::Sender<UiCommand>, cmd: UiCommand) {
    if let Err(err) = tx.try_send(cmd) {
        warn!("Dropped UI command because controller channel is unavailable: {err}");
    }
}

pub(super) fn wire_callbacks(
    window: &MainWindow,
    pill: &TaskbarPill,
    cmd_tx: &mpsc::Sender<UiCommand>,
    cache: &Rc<RefCell<UiCache>>,
    flyout: &Rc<RefCell<Option<Rc<FlyoutWindow>>>>,
    pill_win: &Rc<RefCell<Option<Rc<PillWindow>>>>,
) {
    wire_playback_callbacks(window, cmd_tx, cache, flyout);
    wire_library_callbacks(window, cmd_tx, cache);
    wire_settings_callbacks(window, cmd_tx, cache, pill, flyout, pill_win);
    wire_pill_callbacks(window, cmd_tx, cache, pill, flyout, pill_win);
}

fn wire_playback_callbacks(
    window: &MainWindow,
    cmd_tx: &mpsc::Sender<UiCommand>,
    cache: &Rc<RefCell<UiCache>>,
    flyout: &Rc<RefCell<Option<Rc<FlyoutWindow>>>>,
) {
    let flyout_c = Rc::clone(flyout);
    let tx = cmd_tx.clone();
    window.on_hide_flyout(move || {
        if let Some(ref f) = *flyout_c.borrow() {
            f.hide();
        }
        send_ui_cmd(&tx, UiCommand::SetFlyoutVisible(false));
    });

    let tx = cmd_tx.clone();
    window.on_toggle_play_pause(move || {
        send_ui_cmd(&tx, UiCommand::TogglePlayPause);
    });

    let tx = cmd_tx.clone();
    window.on_next_clicked(move || {
        send_ui_cmd(&tx, UiCommand::Next);
    });

    let tx = cmd_tx.clone();
    window.on_previous_clicked(move || {
        send_ui_cmd(&tx, UiCommand::Previous);
    });

    let tx = cmd_tx.clone();
    window.on_seek_requested(move |secs| {
        let clamped = secs.max(0.0);
        send_ui_cmd(&tx, UiCommand::Seek(Duration::from_secs_f32(clamped)));
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_seek_relative(move |delta| {
        let c = cache_c.borrow();
        let target = clamp_relative_seek(c.position, c.duration, delta);
        send_ui_cmd(&tx, UiCommand::Seek(target));
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    let win_weak = window.as_weak();
    window.on_volume_changed(move |vol| {
        let clamped = vol.clamp(0.0, 1.0);
        cache_c.borrow_mut().volume = clamped;
        if let Some(w) = win_weak.upgrade() {
            w.set_volume(clamped);
            if clamped > 0.0 {
                w.set_is_muted(false);
            }
        }
        send_ui_cmd(&tx, UiCommand::SetVolume(clamped));
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    let win_weak = window.as_weak();
    window.on_volume_scroll(move |delta| {
        let new_vol = {
            let mut c = cache_c.borrow_mut();
            c.volume = adjust_volume_by_scroll(c.volume, delta);
            c.volume
        };
        if let Some(w) = win_weak.upgrade() {
            w.set_volume(new_vol);
            if new_vol > 0.0 {
                w.set_is_muted(false);
            }
        }
        send_ui_cmd(&tx, UiCommand::SetVolume(new_vol));
    });

    let tx = cmd_tx.clone();
    window.on_toggle_mute(move || {
        send_ui_cmd(&tx, UiCommand::ToggleMute);
    });

    let tx = cmd_tx.clone();
    window.on_toggle_shuffle(move || {
        send_ui_cmd(&tx, UiCommand::ToggleShuffle);
    });

    let tx = cmd_tx.clone();
    window.on_cycle_repeat(move || {
        send_ui_cmd(&tx, UiCommand::CycleRepeat);
    });
}

fn wire_library_callbacks(
    window: &MainWindow,
    cmd_tx: &mpsc::Sender<UiCommand>,
    cache: &Rc<RefCell<UiCache>>,
) {
    let tx = cmd_tx.clone();
    window.on_search_submitted(move |query, mode_id| {
        let q = query.trim().to_string();
        if !q.is_empty() {
            let mode = if mode_id == 1 {
                SearchMode::Playlists
            } else {
                SearchMode::Songs
            };
            send_ui_cmd(&tx, UiCommand::Search { query: q, mode });
        }
    });

    let win_weak = window.as_weak();
    window.on_set_search_mode(move |mode_id| {
        if let Some(w) = win_weak.upgrade() {
            w.set_search_mode(mode_id);
        }
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_play_search_track(move |idx| {
        if let Some(track) = cache_c.borrow().search_results.get(idx as usize).cloned() {
            send_ui_cmd(
                &tx,
                UiCommand::PlayTrack {
                    track,
                    replace_queue: true,
                },
            );
        }
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_enqueue_search_track(move |idx| {
        if let Some(track) = cache_c.borrow().search_results.get(idx as usize).cloned() {
            send_ui_cmd(&tx, UiCommand::Enqueue(track));
        }
    });

    let tx = cmd_tx.clone();
    window.on_open_playlist(move |playlist_id| {
        send_ui_cmd(&tx, UiCommand::OpenPlaylist(playlist_id.to_string()));
    });

    let tx = cmd_tx.clone();
    window.on_play_queue_index(move |idx| {
        if idx >= 0 {
            send_ui_cmd(&tx, UiCommand::PlayQueueIndex(idx as usize));
        }
    });

    let tx = cmd_tx.clone();
    window.on_remove_queue_index(move |idx| {
        if idx >= 0 {
            send_ui_cmd(&tx, UiCommand::RemoveQueueIndex(idx as usize));
        }
    });

    let tx = cmd_tx.clone();
    window.on_clear_upcoming_queue(move || {
        send_ui_cmd(&tx, UiCommand::ClearUpcomingQueue);
    });
}

fn wire_settings_callbacks(
    window: &MainWindow,
    cmd_tx: &mpsc::Sender<UiCommand>,
    cache: &Rc<RefCell<UiCache>>,
    pill: &TaskbarPill,
    flyout: &Rc<RefCell<Option<Rc<FlyoutWindow>>>>,
    pill_win: &Rc<RefCell<Option<Rc<PillWindow>>>>,
) {
    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    let win_weak = window.as_weak();
    let pill_weak = pill.as_weak();
    let flyout_c = Rc::clone(flyout);
    let pill_win_c = Rc::clone(pill_win);
    window.on_set_theme_mode(move |mode_id| {
        let mode = match mode_id {
            1 => ThemeMode::Light,
            2 => ThemeMode::Dark,
            _ => ThemeMode::Auto,
        };
        let mut c = cache_c.borrow_mut();
        c.config.theme_mode = mode;
        let is_dark = theme::resolve_is_dark(mode);
        c.last_is_dark = is_dark;
        if let Some(w) = win_weak.upgrade() {
            w.set_is_dark(is_dark);
        }
        if let Some(p) = pill_weak.upgrade() {
            p.set_is_dark(is_dark);
        }
        if let Some(ref f) = *flyout_c.borrow() {
            f.apply_theme(is_dark);
        }
        if let Some(ref pw) = *pill_win_c.borrow() {
            pw.apply_theme(is_dark);
        }
        send_ui_cmd(&tx, UiCommand::UpdateConfig(c.config.clone()));
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_toggle_startup(move || {
        let mut c = cache_c.borrow_mut();
        c.config.launch_on_startup = !c.config.launch_on_startup;
        send_ui_cmd(&tx, UiCommand::UpdateConfig(c.config.clone()));
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    let pill_win_c = Rc::clone(pill_win);
    window.on_toggle_taskbar_pill(move || {
        let enabled = {
            let mut c = cache_c.borrow_mut();
            c.config.show_taskbar_pill = !c.config.show_taskbar_pill;
            c.config.show_taskbar_pill
        };
        if let Some(ref pw) = *pill_win_c.borrow() {
            pw.sync_visibility(enabled);
        }
        send_ui_cmd(&tx, UiCommand::SetTaskbarPillVisible(enabled));
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_set_audio_quality(move |q_id| {
        let mut c = cache_c.borrow_mut();
        c.config.audio_quality = if q_id == 0 {
            AudioQuality::Normal
        } else {
            AudioQuality::High
        };
        send_ui_cmd(&tx, UiCommand::UpdateConfig(c.config.clone()));
    });

    let tx = cmd_tx.clone();
    window.on_save_cookies(move |cookies| {
        let trimmed = cookies.trim();
        if !trimmed.is_empty() {
            send_ui_cmd(&tx, UiCommand::SaveAuthCookies(trimmed.to_string()));
        }
    });

    let tx = cmd_tx.clone();
    window.on_clear_cookies(move || {
        send_ui_cmd(&tx, UiCommand::ClearAuthCookies);
    });

    window.on_open_logs(move || {
        if let Ok(dir) = crate::config::logs_dir() {
            #[cfg(windows)]
            {
                let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
            }
            #[cfg(not(windows))]
            {
                let _ = dir;
            }
        }
    });

    let tx = cmd_tx.clone();
    let win_weak = window.as_weak();
    window.on_dismiss_error(move || {
        if let Some(w) = win_weak.upgrade() {
            w.set_error_banner(SharedString::default());
        }
        send_ui_cmd(&tx, UiCommand::DismissError);
    });
}

fn wire_pill_callbacks(
    window: &MainWindow,
    cmd_tx: &mpsc::Sender<UiCommand>,
    cache: &Rc<RefCell<UiCache>>,
    pill: &TaskbarPill,
    flyout: &Rc<RefCell<Option<Rc<FlyoutWindow>>>>,
    pill_win: &Rc<RefCell<Option<Rc<PillWindow>>>>,
) {
    let flyout_c = Rc::clone(flyout);
    let pill_win_c = Rc::clone(pill_win);
    let tx = cmd_tx.clone();
    pill.on_pill_clicked(move || {
        if let Some(ref f) = *flyout_c.borrow() {
            if let Some(rect) = pill_win_c.borrow().as_ref().and_then(|p| p.pill_rect()) {
                f.toggle_anchored_to_rect(rect);
            } else {
                f.toggle();
            }
            send_ui_cmd(&tx, UiCommand::SetFlyoutVisible(f.is_visible()));
        }
    });

    let flyout_c = Rc::clone(flyout);
    let pill_win_c = Rc::clone(pill_win);
    let tx = cmd_tx.clone();
    pill.on_right_clicked(move || {
        if let Some(ref f) = *flyout_c.borrow() {
            if let Some(rect) = pill_win_c.borrow().as_ref().and_then(|p| p.pill_rect()) {
                f.toggle_anchored_to_rect(rect);
            } else {
                f.toggle();
            }
            send_ui_cmd(&tx, UiCommand::SetFlyoutVisible(f.is_visible()));
        }
    });

    let tx = cmd_tx.clone();
    pill.on_play_pause_clicked(move || {
        send_ui_cmd(&tx, UiCommand::TogglePlayPause);
    });

    let tx = cmd_tx.clone();
    pill.on_next_clicked(move || {
        send_ui_cmd(&tx, UiCommand::Next);
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    let win_weak = window.as_weak();
    pill.on_volume_scroll(move |delta| {
        let new_vol = {
            let mut c = cache_c.borrow_mut();
            c.volume = adjust_volume_by_scroll(c.volume, delta);
            c.volume
        };
        if let Some(w) = win_weak.upgrade() {
            w.set_volume(new_vol);
            if new_vol > 0.0 {
                w.set_is_muted(false);
            }
        }
        send_ui_cmd(&tx, UiCommand::SetVolume(new_vol));
    });
}

pub(super) fn apply_state_to_windows(
    window: &MainWindow,
    pill: &TaskbarPill,
    state: &UiState,
    cache: &mut UiCache,
) {
    cache.config = state.config.clone();
    cache.position = state.position;
    cache.volume = state.volume;
    cache.status = state.status;

    if let Some(track) = &state.current_track {
        cache.duration = track.duration;
        window.set_has_current_track(true);
        window.set_track_title(track.title.as_str().into());
        window.set_track_artist(track.artist.as_str().into());
        window.set_track_album(track.album.as_deref().unwrap_or("").into());
        window.set_duration_secs(track.duration.as_secs_f32());
        let dur_text = format_duration(track.duration);
        window.set_duration_text(dur_text.as_str().into());

        let label = format!("{} — {}", track.title, track.artist);
        pill.set_track_label(label.into());
        let time_text = format!("{} / {}", format_duration(state.position), dur_text);
        pill.set_time_text(time_text.into());
        let progress = if track.duration.is_zero() {
            0.0
        } else {
            (state.position.as_secs_f32() / track.duration.as_secs_f32()).clamp(0.0, 1.0)
        };
        pill.set_progress_fraction(progress);
    } else {
        cache.duration = Duration::ZERO;
        window.set_has_current_track(false);
        window.set_track_title("Nothing Playing".into());
        window.set_track_artist("Select a track from Search".into());
        window.set_track_album("".into());
        window.set_duration_secs(0.0);
        window.set_duration_text("0:00".into());

        pill.set_track_label("".into());
        pill.set_time_text("".into());
        pill.set_progress_fraction(0.0);
    }

    match &state.current_art {
        Some(art) => {
            let changed = cache
                .last_art_ptr
                .as_ref()
                .map(|prev| !Arc::ptr_eq(prev, &art.pixels))
                .unwrap_or(true);
            if changed {
                let img = rgba_to_slint_image(art);
                window.set_album_art(img.clone());
                window.set_has_album_art(true);
                pill.set_album_art(img);
                pill.set_has_album_art(true);
                cache.last_art_ptr = Some(Arc::clone(&art.pixels));
            }
        }
        None => {
            if cache.last_art_ptr.is_some() {
                window.set_album_art(Image::default());
                window.set_has_album_art(false);
                pill.set_album_art(Image::default());
                pill.set_has_album_art(false);
                cache.last_art_ptr = None;
            }
        }
    }

    if let Some(next_track) = &state.up_next_track {
        window.set_has_up_next(true);
        window.set_up_next_title(next_track.title.as_str().into());
        window.set_up_next_artist(next_track.artist.as_str().into());
    } else {
        window.set_has_up_next(false);
        window.set_up_next_title("".into());
        window.set_up_next_artist("".into());
    }
    match &state.up_next_art {
        Some(art) => {
            let changed = cache
                .last_up_next_art_ptr
                .as_ref()
                .map(|prev| !Arc::ptr_eq(prev, &art.pixels))
                .unwrap_or(true);
            if changed {
                window.set_up_next_art(rgba_to_slint_image(art));
                window.set_has_up_next_art(true);
                cache.last_up_next_art_ptr = Some(Arc::clone(&art.pixels));
            }
        }
        None => {
            if cache.last_up_next_art_ptr.is_some() {
                window.set_up_next_art(Image::default());
                window.set_has_up_next_art(false);
                cache.last_up_next_art_ptr = None;
            }
        }
    }

    let status_int = match state.status {
        PlaybackStatus::Stopped => 0,
        PlaybackStatus::Buffering => 1,
        PlaybackStatus::Playing => 2,
        PlaybackStatus::Paused => 3,
    };
    window.set_playback_status(status_int);
    pill.set_playback_status(status_int);

    window.set_position_secs(state.position.as_secs_f32());
    window.set_position_text(format_duration(state.position).into());
    window.set_buffered_fraction(state.buffered_fraction);
    window.set_volume(state.volume);
    window.set_is_muted(state.is_muted);
    window.set_shuffle(state.shuffle);
    window.set_repeat_mode(match state.repeat {
        RepeatMode::Off => 0,
        RepeatMode::All => 1,
        RepeatMode::One => 2,
    });

    window.set_output_device_name(state.output_device_name.as_str().into());
    window.set_sample_rate_text(format_sample_rate(state.output_sample_rate_hz).into());
    window.set_quality_label(
        format_quality_label(
            &state.stream_format_hint,
            state.stream_bitrate_kbps,
            state.config.audio_quality,
        )
        .into(),
    );

    window.set_is_searching(state.is_searching);
    window.set_search_mode(match state.search_mode {
        SearchMode::Songs => 0,
        SearchMode::Playlists => 1,
    });

    let current_art_urls: Vec<String> = state
        .search_art
        .iter()
        .map(|(url, _)| url.clone())
        .collect();
    let art_dirty = cache.search_art_urls != current_art_urls;
    let art_map = build_art_lookup(state);
    if cache.search_results != state.search_results || art_dirty {
        cache.search_results = state.search_results.clone();
        let items: Vec<TrackItem> = state
            .search_results
            .iter()
            .map(|t| to_track_item(t, art_map.get(t.thumbnail_url.as_str()).copied()))
            .collect();
        window.set_search_results(ModelRc::new(VecModel::from(items)));
    }

    if cache.playlist_results != state.playlist_results || art_dirty {
        cache.playlist_results = state.playlist_results.clone();
        let items: Vec<PlaylistItem> = state
            .playlist_results
            .iter()
            .map(|p| to_playlist_item(p, art_map.get(p.thumbnail_url.as_str()).copied()))
            .collect();
        window.set_playlist_results(ModelRc::new(VecModel::from(items)));
    }
    cache.search_art_urls = current_art_urls;

    if cache.queue != state.queue || art_dirty {
        cache.queue = state.queue.clone();
        let items: Vec<TrackItem> = state
            .queue
            .iter()
            .map(|t| to_track_item(t, art_map.get(t.thumbnail_url.as_str()).copied()))
            .collect();
        window.set_queue(ModelRc::new(VecModel::from(items)));
    }
    window.set_queue_index(state.queue_index as i32);

    window.set_theme_mode(match state.config.theme_mode {
        ThemeMode::Auto => 0,
        ThemeMode::Light => 1,
        ThemeMode::Dark => 2,
    });
    window.set_launch_on_startup(state.config.launch_on_startup);
    window.set_show_taskbar_pill(state.show_taskbar_pill);
    window.set_audio_quality(match state.config.audio_quality {
        AudioQuality::Normal => 0,
        AudioQuality::High => 1,
    });
    window.set_has_auth_cookies(state.has_auth_cookies);
    window.set_auth_feedback(state.auth_feedback.as_deref().unwrap_or("").into());
    window.set_error_banner(state.error_banner.as_deref().unwrap_or("").into());
}

fn build_art_lookup(state: &UiState) -> HashMap<&str, &AlbumArtRgba> {
    let mut map: HashMap<&str, &AlbumArtRgba> = state
        .search_art
        .iter()
        .map(|(url, art)| (url.as_str(), art))
        .collect();
    if let (Some(track), Some(art)) = (&state.current_track, &state.current_art) {
        if !track.thumbnail_url.is_empty() {
            map.insert(track.thumbnail_url.as_str(), art);
        }
    }
    if let (Some(track), Some(art)) = (&state.up_next_track, &state.up_next_art) {
        if !track.thumbnail_url.is_empty() {
            map.insert(track.thumbnail_url.as_str(), art);
        }
    }
    map
}

fn rgba_to_slint_image(art: &AlbumArtRgba) -> Image {
    let buf = SharedPixelBuffer::clone_from_slice(&art.pixels, art.width, art.height);
    Image::from_rgba8(buf)
}

fn to_track_item(track: &TrackMetadata, art: Option<&AlbumArtRgba>) -> TrackItem {
    let (thumbnail, has_thumbnail) = match art {
        Some(a) => (rgba_to_slint_image(a), true),
        None => (Image::default(), false),
    };
    TrackItem {
        video_id: track.video_id.as_str().into(),
        title: track.title.as_str().into(),
        artist: track.artist.as_str().into(),
        album: track.album.as_deref().unwrap_or("").into(),
        duration_text: format_duration(track.duration).into(),
        duration_secs: track.duration.as_secs_f32(),
        thumbnail,
        has_thumbnail,
    }
}

fn to_playlist_item(pl: &PlaylistSummary, art: Option<&AlbumArtRgba>) -> PlaylistItem {
    let (thumbnail, has_thumbnail) = match art {
        Some(a) => (rgba_to_slint_image(a), true),
        None => (Image::default(), false),
    };
    let track_count_text = pl
        .track_count
        .map(|n| format!("{n} tracks"))
        .unwrap_or_default();
    PlaylistItem {
        playlist_id: pl.playlist_id.as_str().into(),
        title: pl.title.as_str().into(),
        author: pl.author.as_str().into(),
        track_count_text: track_count_text.into(),
        thumbnail,
        has_thumbnail,
    }
}
