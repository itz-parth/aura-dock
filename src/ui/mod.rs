pub mod flyout;
pub mod theme;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use slint::{ComponentHandle, Image, ModelRc, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::state::{
    AppConfig, AudioQuality, PlaybackStatus, RepeatMode, ThemeMode, TrackMetadata, UiCommand,
    UiState,
};
use flyout::{FlyoutSharedState, FlyoutWindow};

slint::include_modules!();

/// Control messages sent from Tray / Single-Instance Wake / Main Controller to the UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlyoutControl {
    Toggle,
    Show,
    Hide,
    Quit,
}

/// Thread-safe handle for controlling the flyout window from non-UI threads (e.g. tray icon).
#[derive(Clone)]
pub struct FlyoutController {
    tx: Sender<FlyoutControl>,
}

impl FlyoutController {
    pub fn toggle(&self) {
        let _ = self.tx.try_send(FlyoutControl::Toggle);
        let _ = slint::invoke_from_event_loop(|| {});
    }

    pub fn show(&self) {
        let _ = self.tx.try_send(FlyoutControl::Show);
        let _ = slint::invoke_from_event_loop(|| {});
    }

    pub fn hide(&self) {
        let _ = self.tx.try_send(FlyoutControl::Hide);
        let _ = slint::invoke_from_event_loop(|| {});
    }

    pub fn quit(&self) {
        let _ = self.tx.try_send(FlyoutControl::Quit);
        let _ = slint::invoke_from_event_loop(|| {});
    }
}

/// Creates a `(FlyoutController, Receiver<FlyoutControl>)` pair before `run_ui` starts.
pub fn create_flyout_controller() -> (FlyoutController, Receiver<FlyoutControl>) {
    let (tx, rx) = crossbeam_channel::bounded(16);
    (FlyoutController { tx }, rx)
}

struct UiCache {
    config: AppConfig,
    search_results: Vec<TrackMetadata>,
    queue: Vec<TrackMetadata>,
    last_art_ptr: Option<Arc<[u8]>>,
    last_is_dark: bool,
}

/// Runs the Slint software-rendered UI and Win32 flyout event loop on the main thread.
///
/// Watch-channel polling runs at ~10 Hz only while the flyout is visible, and pauses at
/// 0 Hz when the flyout is hidden.
pub fn run_ui(
    cmd_tx: mpsc::Sender<UiCommand>,
    mut state_rx: watch::Receiver<UiState>,
    flyout_rx: Receiver<FlyoutControl>,
    hwnd_tx: Option<Sender<isize>>,
) -> anyhow::Result<()> {
    let window = MainWindow::new().map_err(|e| anyhow::anyhow!("Failed to create MainWindow: {e}"))?;

    let initial_state = state_rx.borrow_and_update().clone();
    let initial_dark = theme::resolve_is_dark(initial_state.config.theme_mode);

    // Realize the underlying Win32 HWND via Slint/winit; the handle becomes available once the
    // event loop processes `show()` (see `slint::Window::window_handle` docs).
    let shared = Arc::new(Mutex::new(FlyoutSharedState::default()));
    let flyout_cell: Rc<RefCell<Option<Rc<FlyoutWindow>>>> = Rc::new(RefCell::new(None));

    let cache = Rc::new(RefCell::new(UiCache {
        config: initial_state.config.clone(),
        search_results: Vec::new(),
        queue: Vec::new(),
        last_art_ptr: None,
        last_is_dark: initial_dark,
    }));

    window.set_is_dark(initial_dark);
    apply_state_to_window(&window, &initial_state, &mut cache.borrow_mut());

    // Wire Slint callbacks -> UiCommand
    wire_callbacks(&window, &cmd_tx, &cache, &flyout_cell);

    let state_timer = Rc::new(Timer::default());

    // Helper closure to sync state when visible
    let sync_state = {
        let win_weak = window.as_weak();
        let cache = Rc::clone(&cache);
        let flyout_cell = Rc::clone(&flyout_cell);
        let shared = Arc::clone(&shared);
        let cmd_tx = cmd_tx.clone();
        let state_timer = Rc::clone(&state_timer);

        move |force_sync: bool| {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            let Some(flyout) = flyout_cell.borrow().clone() else {
                return;
            };

            // Check Win32 hook flags (visibility change, WM_SETTINGCHANGE, single-instance wake)
            let (vis_changed, theme_dirty, wake_req) = if let Ok(mut guard) = shared.lock() {
                (
                    guard.visibility_changed.take(),
                    std::mem::take(&mut guard.theme_dirty),
                    std::mem::take(&mut guard.wake_requested),
                )
            } else {
                (None, false, false)
            };

            if wake_req {
                flyout.show_at_cursor();
            }

            if let Some(visible) = vis_changed {
                let _ = cmd_tx.try_send(UiCommand::SetFlyoutVisible(visible));
                if visible {
                    debug!("Flyout visible: resuming UI state polling");
                } else {
                    state_timer.stop();
                    debug!("Flyout hidden: paused UI state polling at 0 Hz");
                }
            }

            if theme_dirty {
                let is_dark = theme::resolve_is_dark(cache.borrow().config.theme_mode);
                if is_dark != cache.borrow().last_is_dark {
                    cache.borrow_mut().last_is_dark = is_dark;
                    win.set_is_dark(is_dark);
                    flyout.apply_theme(is_dark);
                }
            }

            if !flyout.is_visible() {
                return;
            }

            if force_sync || state_rx.has_changed().unwrap_or(false) {
                let snapshot = state_rx.borrow_and_update().clone();
                let mut c = cache.borrow_mut();
                let new_dark = theme::resolve_is_dark(snapshot.config.theme_mode);
                if new_dark != c.last_is_dark {
                    c.last_is_dark = new_dark;
                    win.set_is_dark(new_dark);
                    flyout.apply_theme(new_dark);
                }
                apply_state_to_window(&win, &snapshot, &mut c);
            }
        }
    };

    // Control channel + Win32 hook event drain (0 Hz when idle; woken via slint::invoke_from_event_loop)
    {
        let flyout_cell = Rc::clone(&flyout_cell);
        let state_timer = Rc::clone(&state_timer);
        let cmd_tx = cmd_tx.clone();
        let sync_state = Rc::new(RefCell::new(sync_state));

        let start_polling = {
            let state_timer = Rc::clone(&state_timer);
            let sync_ref = Rc::clone(&sync_state);
            Rc::new(move || {
                (sync_ref.borrow_mut())(true);
                let sync_tick = Rc::clone(&sync_ref);
                state_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
                    (sync_tick.borrow_mut())(false);
                });
            })
        };

        MAIN_THREAD_HANDLER.with(|cell| {
            let flyout_cell = Rc::clone(&flyout_cell);
            let state_timer = Rc::clone(&state_timer);
            let cmd_tx = cmd_tx.clone();
            let start_polling = Rc::clone(&start_polling);
            let sync_state = Rc::clone(&sync_state);

            *cell.borrow_mut() = Some(Box::new(move |ctrl: FlyoutControl| {
                match ctrl {
                    FlyoutControl::Toggle => {
                        if let Some(flyout) = flyout_cell.borrow().clone() {
                            flyout.toggle();
                            if flyout.is_visible() {
                                let _ = cmd_tx.try_send(UiCommand::SetFlyoutVisible(true));
                                start_polling();
                            } else {
                                let _ = cmd_tx.try_send(UiCommand::SetFlyoutVisible(false));
                                state_timer.stop();
                            }
                        }
                    }
                    FlyoutControl::Show => {
                        if let Some(flyout) = flyout_cell.borrow().clone() {
                            flyout.show_at_cursor();
                            let _ = cmd_tx.try_send(UiCommand::SetFlyoutVisible(true));
                            start_polling();
                        }
                    }
                    FlyoutControl::Hide => {
                        if let Some(flyout) = flyout_cell.borrow().clone() {
                            flyout.hide();
                            let _ = cmd_tx.try_send(UiCommand::SetFlyoutVisible(false));
                            state_timer.stop();
                        }
                    }
                    FlyoutControl::Quit => {
                        let _ = cmd_tx.try_send(UiCommand::Quit);
                        let _ = slint::quit_event_loop();
                    }
                }
                (sync_state.borrow_mut())(false);
            }));
        });

        // Dedicated sleeper thread blocks on `flyout_rx` (0% CPU) and wakes Slint on the main thread.
        std::thread::Builder::new()
            .name("ui-control-wake".to_string())
            .spawn(move || {
                while let Ok(ctrl) = flyout_rx.recv() {
                    let _ = slint::invoke_from_event_loop(move || {
                        dispatch_main_thread_handler(ctrl);
                    });
                }
            })
            .ok();
    }

    // Queue window creation, then attach the Win32 FlyoutWindow once the event loop creates the HWND.
    window
        .show()
        .map_err(|e| anyhow::anyhow!("Failed to show MainWindow to initialize HWND: {e}"))?;

    let attach_timer = Rc::new(Timer::default());
    {
        let attach_timer_c = Rc::clone(&attach_timer);
        let win_weak = window.as_weak();
        let flyout_cell_c = Rc::clone(&flyout_cell);
        let shared_c = Arc::clone(&shared);
        let hwnd_tx_cell = Rc::new(RefCell::new(hwnd_tx));
        let attempts = Rc::new(RefCell::new(0u32));

        attach_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(win) = win_weak.upgrade() else {
                attach_timer_c.stop();
                return;
            };
            let is_dark = cache.borrow().last_is_dark;
            if let Some(flyout) = FlyoutWindow::attach(win.window(), is_dark, Arc::clone(&shared_c)) {
                flyout.hide();
                let hwnd_val = flyout.hwnd_isize();
                info!("Attached Win32 FlyoutWindow (hwnd={hwnd_val:#x})");
                if let Some(tx) = hwnd_tx_cell.borrow_mut().take() {
                    let _ = tx.send(hwnd_val);
                }
                *flyout_cell_c.borrow_mut() = Some(Rc::new(flyout));
                attach_timer_c.stop();
            } else {
                let mut n = attempts.borrow_mut();
                *n += 1;
                if *n >= 60 {
                    warn!("Timed out waiting for Win32 HWND after 60 attempts; continuing without Win32 flyout hook");
                    attach_timer_c.stop();
                }
            }
        });
    }

    slint::run_event_loop_until_quit()
        .map_err(|e| anyhow::anyhow!("Slint event loop error: {e}"))?;

    Ok(())
}

thread_local! {
    static MAIN_THREAD_HANDLER: RefCell<Option<Box<dyn FnMut(FlyoutControl)>>> = RefCell::new(None);
}

fn dispatch_main_thread_handler(ctrl: FlyoutControl) {
    MAIN_THREAD_HANDLER.with(|cell| {
        if let Some(handler) = cell.borrow_mut().as_mut() {
            handler(ctrl);
        }
    });
}

fn wire_callbacks(
    window: &MainWindow,
    cmd_tx: &mpsc::Sender<UiCommand>,
    cache: &Rc<RefCell<UiCache>>,
    flyout: &Rc<RefCell<Option<Rc<FlyoutWindow>>>>,
) {
    let tx = cmd_tx.clone();
    window.on_toggle_play_pause(move || {
        let _ = tx.try_send(UiCommand::TogglePlayPause);
    });

    let tx = cmd_tx.clone();
    window.on_next_clicked(move || {
        let _ = tx.try_send(UiCommand::Next);
    });

    let tx = cmd_tx.clone();
    window.on_previous_clicked(move || {
        let _ = tx.try_send(UiCommand::Previous);
    });

    let tx = cmd_tx.clone();
    window.on_seek_requested(move |secs| {
        let clamped = secs.max(0.0);
        let _ = tx.try_send(UiCommand::Seek(Duration::from_secs_f32(clamped)));
    });

    let tx = cmd_tx.clone();
    window.on_volume_changed(move |vol| {
        let _ = tx.try_send(UiCommand::SetVolume(vol.clamp(0.0, 1.0)));
    });

    let tx = cmd_tx.clone();
    window.on_toggle_mute(move || {
        let _ = tx.try_send(UiCommand::ToggleMute);
    });

    let tx = cmd_tx.clone();
    window.on_toggle_shuffle(move || {
        let _ = tx.try_send(UiCommand::ToggleShuffle);
    });

    let tx = cmd_tx.clone();
    window.on_cycle_repeat(move || {
        let _ = tx.try_send(UiCommand::CycleRepeat);
    });

    let tx = cmd_tx.clone();
    window.on_search_submitted(move |query| {
        let q = query.trim().to_string();
        if !q.is_empty() {
            let _ = tx.try_send(UiCommand::Search { query: q });
        }
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_play_search_track(move |idx| {
        if let Some(track) = cache_c.borrow().search_results.get(idx as usize).cloned() {
            let _ = tx.try_send(UiCommand::PlayTrack {
                track,
                replace_queue: true,
            });
        }
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_enqueue_search_track(move |idx| {
        if let Some(track) = cache_c.borrow().search_results.get(idx as usize).cloned() {
            let _ = tx.try_send(UiCommand::Enqueue(track));
        }
    });

    let tx = cmd_tx.clone();
    window.on_play_queue_index(move |idx| {
        if idx >= 0 {
            let _ = tx.try_send(UiCommand::PlayQueueIndex(idx as usize));
        }
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    let win_weak = window.as_weak();
    let flyout_c = Rc::clone(flyout);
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
        if let Some(f) = flyout_c.borrow().as_ref() {
            f.apply_theme(is_dark);
        }
        let _ = tx.try_send(UiCommand::UpdateConfig(c.config.clone()));
    });

    let tx = cmd_tx.clone();
    let cache_c = Rc::clone(cache);
    window.on_toggle_startup(move || {
        let mut c = cache_c.borrow_mut();
        c.config.launch_on_startup = !c.config.launch_on_startup;
        let _ = tx.try_send(UiCommand::UpdateConfig(c.config.clone()));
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
        let _ = tx.try_send(UiCommand::UpdateConfig(c.config.clone()));
    });

    let tx = cmd_tx.clone();
    window.on_save_cookies(move |cookies| {
        let _ = tx.try_send(UiCommand::SaveAuthCookies(cookies.to_string()));
    });

    let tx = cmd_tx.clone();
    window.on_clear_cookies(move || {
        let _ = tx.try_send(UiCommand::ClearAuthCookies);
    });

    let win_weak = window.as_weak();
    window.on_dismiss_error(move || {
        if let Some(w) = win_weak.upgrade() {
            w.set_error_banner(SharedString::default());
        }
    });
}

fn apply_state_to_window(window: &MainWindow, state: &UiState, cache: &mut UiCache) {
    cache.config = state.config.clone();

    if let Some(track) = &state.current_track {
        window.set_track_title(track.title.as_str().into());
        window.set_track_artist(track.artist.as_str().into());
        window.set_track_album(track.album.as_deref().unwrap_or("").into());
        let dur_secs = track.duration.as_secs_f32();
        window.set_duration_secs(dur_secs);
        window.set_duration_text(format_duration(track.duration).into());
    } else {
        window.set_track_title("Nothing Playing".into());
        window.set_track_artist("Select a track from Search".into());
        window.set_track_album("".into());
        window.set_duration_secs(0.0);
        window.set_duration_text("0:00".into());
    }

    // Album art binding (only re-upload when Arc pointer changes)
    match &state.current_art {
        Some(art) => {
            let changed = cache
                .last_art_ptr
                .as_ref()
                .map(|prev| !Arc::ptr_eq(prev, &art.pixels))
                .unwrap_or(true);
            if changed {
                let buf = SharedPixelBuffer::clone_from_slice(&art.pixels, art.width, art.height);
                window.set_album_art(Image::from_rgba8(buf));
                window.set_has_album_art(true);
                cache.last_art_ptr = Some(Arc::clone(&art.pixels));
            }
        }
        None => {
            if cache.last_art_ptr.is_some() {
                window.set_album_art(Image::default());
                window.set_has_album_art(false);
                cache.last_art_ptr = None;
            }
        }
    }

    window.set_playback_status(match state.status {
        PlaybackStatus::Stopped => 0,
        PlaybackStatus::Buffering => 1,
        PlaybackStatus::Playing => 2,
        PlaybackStatus::Paused => 3,
    });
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

    window.set_is_searching(state.is_searching);
    if cache.search_results != state.search_results {
        cache.search_results = state.search_results.clone();
        let items: Vec<TrackItem> = state.search_results.iter().map(to_track_item).collect();
        window.set_search_results(ModelRc::new(VecModel::from(items)));
    }

    if cache.queue != state.queue {
        cache.queue = state.queue.clone();
        let items: Vec<TrackItem> = state.queue.iter().map(to_track_item).collect();
        window.set_queue(ModelRc::new(VecModel::from(items)));
    }
    window.set_queue_index(state.queue_index as i32);

    window.set_theme_mode(match state.config.theme_mode {
        ThemeMode::Auto => 0,
        ThemeMode::Light => 1,
        ThemeMode::Dark => 2,
    });
    window.set_launch_on_startup(state.config.launch_on_startup);
    window.set_audio_quality(match state.config.audio_quality {
        AudioQuality::Normal => 0,
        AudioQuality::High => 1,
    });
    window.set_has_auth_cookies(state.has_auth_cookies);
    window.set_error_banner(state.error_banner.as_deref().unwrap_or("").into());
}

fn to_track_item(track: &TrackMetadata) -> TrackItem {
    TrackItem {
        video_id: track.video_id.as_str().into(),
        title: track.title.as_str().into(),
        artist: track.artist.as_str().into(),
        album: track.album.as_deref().unwrap_or("").into(),
        duration_text: format_duration(track.duration).into(),
        duration_secs: track.duration.as_secs_f32(),
    }
}

fn format_duration(dur: Duration) -> String {
    let total = dur.as_secs();
    let mins = total / 60;
    let secs = total % 60;
    format!("{mins}:{secs:02}")
}
