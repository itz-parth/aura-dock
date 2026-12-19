pub mod flyout;
pub mod pill;
pub mod theme;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use slint::{
    ComponentHandle, Image, ModelRc, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel,
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::state::{
    AlbumArtRgba, AppConfig, AudioQuality, PlaybackStatus, PlaylistSummary, RepeatMode, SearchMode,
    ThemeMode, TrackMetadata, UiCommand, UiState,
};
use flyout::{FlyoutSharedState, FlyoutWindow};
use pill::{PillSharedState, PillWindow};

slint::include_modules!();

/// Control messages sent from Tray / Single-Instance Wake / Main Controller to the UI thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlyoutControl {
    Toggle,
    SyncState,
    Quit,
}

/// Thread-safe handle for controlling the flyout & pill windows from non-UI threads.
#[derive(Clone)]
pub struct FlyoutController {
    tx: Sender<FlyoutControl>,
}

impl FlyoutController {
    pub fn toggle(&self) {
        let _ = self.tx.try_send(FlyoutControl::Toggle);
        let _ = slint::invoke_from_event_loop(|| {});
    }

    pub fn notify_state_changed(&self) {
        let _ = self.tx.try_send(FlyoutControl::SyncState);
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

/// Pure helper to clamp relative `-10s`/`+10s` seek targets within `[0, duration]`.
pub fn clamp_relative_seek(position: Duration, duration: Duration, delta_secs: f32) -> Duration {
    if duration.is_zero() {
        return Duration::ZERO;
    }
    let target = (position.as_secs_f32() + delta_secs).clamp(0.0, duration.as_secs_f32());
    Duration::from_secs_f32(target)
}

/// Pure helper to adjust volume from mouse-wheel scroll delta.
pub fn adjust_volume_by_scroll(current: f32, delta_y: f32) -> f32 {
    if delta_y.abs() < f32::EPSILON {
        return current.clamp(0.0, 1.0);
    }
    let step = if delta_y > 0.0 { 0.05 } else { -0.05 };
    (current + step).clamp(0.0, 1.0)
}

/// Formats a sample rate in Hz (e.g. `44100` -> `"44.1 kHz"`, `48000` -> `"48 kHz"`).
pub fn format_sample_rate(hz: u32) -> String {
    if hz == 0 {
        return String::new();
    }
    if hz.is_multiple_of(1000) {
        format!("{} kHz", hz / 1000)
    } else {
        let s = format!("{:.1}", hz as f32 / 1000.0);
        format!("{} kHz", s.trim_end_matches('0').trim_end_matches('.'))
    }
}

/// Formats the live stream quality badge (e.g. `"M4A • 128 kbps"` or fallback `"High Quality"`).
pub fn format_quality_label(
    format_hint: &str,
    bitrate_kbps: u32,
    quality: AudioQuality,
) -> String {
    let fmt = format_hint.trim().to_uppercase();
    match (fmt.is_empty(), bitrate_kbps > 0) {
        (false, true) => format!("{fmt} • {bitrate_kbps} kbps"),
        (false, false) => fmt,
        (true, true) => format!("{bitrate_kbps} kbps"),
        (true, false) => match quality {
            AudioQuality::Normal => "Normal Quality".to_string(),
            AudioQuality::High => "High Quality".to_string(),
        },
    }
}

struct UiCache {
    config: AppConfig,
    position: Duration,
    duration: Duration,
    volume: f32,
    status: PlaybackStatus,
    search_results: Vec<TrackMetadata>,
    playlist_results: Vec<PlaylistSummary>,
    search_art_urls: Vec<String>,
    queue: Vec<TrackMetadata>,
    last_art_ptr: Option<Arc<[u8]>>,
    last_up_next_art_ptr: Option<Arc<[u8]>>,
    last_is_dark: bool,
    wave_phase: f32,
    last_fullscreen_check: Instant,
}

/// Runs the Slint software-rendered UI (Flyout + Taskbar Pill) on the main thread.
///
/// Watch-channel polling pauses at 0 Hz when the flyout is hidden and playback is
/// Stopped/Paused; the waveform timer ticks at <=12 FPS only while Playing.
pub fn run_ui(
    cmd_tx: mpsc::Sender<UiCommand>,
    mut state_rx: watch::Receiver<UiState>,
    flyout_rx: Receiver<FlyoutControl>,
    hwnd_tx: Option<Sender<isize>>,
) -> anyhow::Result<()> {
    let window =
        MainWindow::new().map_err(|e| anyhow::anyhow!("Failed to create MainWindow: {e}"))?;
    let pill =
        TaskbarPill::new().map_err(|e| anyhow::anyhow!("Failed to create TaskbarPill: {e}"))?;

    let initial_state = state_rx.borrow_and_update().clone();
    let initial_dark = theme::resolve_is_dark(initial_state.config.theme_mode);

    let shared = Arc::new(Mutex::new(FlyoutSharedState::default()));
    let pill_shared = Arc::new(Mutex::new(PillSharedState::default()));
    let flyout_cell: Rc<RefCell<Option<Rc<FlyoutWindow>>>> = Rc::new(RefCell::new(None));
    let pill_cell: Rc<RefCell<Option<Rc<PillWindow>>>> = Rc::new(RefCell::new(None));

    let cache = Rc::new(RefCell::new(UiCache {
        config: initial_state.config.clone(),
        position: initial_state.position,
        duration: initial_state
            .current_track
            .as_ref()
            .map(|t| t.duration)
            .unwrap_or(Duration::ZERO),
        volume: initial_state.volume,
        status: initial_state.status,
        search_results: Vec::new(),
        playlist_results: Vec::new(),
        search_art_urls: Vec::new(),
        queue: Vec::new(),
        last_art_ptr: None,
        last_up_next_art_ptr: None,
        last_is_dark: initial_dark,
        wave_phase: 0.0,
        last_fullscreen_check: Instant::now(),
    }));

    window.set_is_dark(initial_dark);
    pill.set_is_dark(initial_dark);
    apply_state_to_windows(&window, &pill, &initial_state, &mut cache.borrow_mut());

    let flyout = flyout_cell;
    let pill_win = pill_cell;
    let state_timer = Rc::new(Timer::default());
    let wave_timer = Rc::new(Timer::default());

    // Helper to start/stop the <=12 FPS waveform timer strictly while Playing
    let update_wave_timer = {
        let win_weak = window.as_weak();
        let pill_weak = pill.as_weak();
        let cache = Rc::clone(&cache);
        let flyout = Rc::clone(&flyout);
        let pill_win = Rc::clone(&pill_win);
        let wave_timer = Rc::clone(&wave_timer);

        Rc::new(move |status: PlaybackStatus| {
            let flyout_vis = flyout
                .borrow()
                .as_ref()
                .is_some_and(|f| f.is_visible());
            let pill_vis = pill_win
                .borrow()
                .as_ref()
                .is_some_and(|p| p.is_visible());
            let any_visible = flyout_vis || pill_vis;
            if status == PlaybackStatus::Playing && any_visible {
                if !wave_timer.running() {
                    let win_w = win_weak.clone();
                    let pill_w = pill_weak.clone();
                    let cache_w = Rc::clone(&cache);
                    // ~12 FPS (83ms)
                    wave_timer.start(TimerMode::Repeated, Duration::from_millis(83), move || {
                        let phase = {
                            let mut c = cache_w.borrow_mut();
                            c.wave_phase = (c.wave_phase + 0.35) % (std::f32::consts::TAU);
                            c.wave_phase
                        };
                        if let Some(w) = win_w.upgrade() {
                            w.set_wave_phase(phase);
                        }
                        if let Some(p) = pill_w.upgrade() {
                            p.set_wave_phase(phase);
                        }
                    });
                }
            } else if wave_timer.running() {
                wave_timer.stop();
            }
        })
    };

    // Wire Slint callbacks -> UiCommand
    wire_callbacks(&window, &pill, &cmd_tx, &cache, &flyout, &pill_win);

    // Sync state closure
    let sync_state = {
        let win_weak = window.as_weak();
        let pill_weak = pill.as_weak();
        let cache = Rc::clone(&cache);
        let flyout = Rc::clone(&flyout);
        let pill_win = Rc::clone(&pill_win);
        let shared = Arc::clone(&shared);
        let pill_shared = Arc::clone(&pill_shared);
        let cmd_tx = cmd_tx.clone();
        let state_timer = Rc::clone(&state_timer);
        let update_wave_timer = Rc::clone(&update_wave_timer);

        Rc::new(RefCell::new(move |force_sync: bool| {
            let (Some(win), Some(pill_ui)) = (win_weak.upgrade(), pill_weak.upgrade()) else {
                return;
            };

            let (vis_changed, theme_dirty, wake_req) = if let Ok(mut guard) = shared.lock() {
                (
                    guard.visibility_changed.take(),
                    std::mem::take(&mut guard.theme_dirty),
                    std::mem::take(&mut guard.wake_requested),
                )
            } else {
                (None, false, false)
            };

            let (pill_theme_dirty, pill_layout_dirty) =
                if let Ok(mut guard) = pill_shared.lock() {
                    (
                        std::mem::take(&mut guard.theme_dirty),
                        std::mem::take(&mut guard.layout_dirty),
                    )
                } else {
                    (false, false)
                };

            if wake_req {
                if let Some(ref f) = *flyout.borrow() {
                    f.show_at_cursor();
                }
            }

            if let Some(visible) = vis_changed {
                let _ = cmd_tx.try_send(UiCommand::SetFlyoutVisible(visible));
                if visible {
                    debug!("Flyout visible: resuming UI state polling");
                } else {
                    debug!("Flyout hidden");
                }
            }

            if pill_layout_dirty {
                if let Some(ref pw) = *pill_win.borrow() {
                    pw.reanchor();
                }
            }

            if theme_dirty || pill_theme_dirty {
                let is_dark = theme::resolve_is_dark(cache.borrow().config.theme_mode);
                if is_dark != cache.borrow().last_is_dark {
                    cache.borrow_mut().last_is_dark = is_dark;
                    win.set_is_dark(is_dark);
                    pill_ui.set_is_dark(is_dark);
                    if let Some(ref f) = *flyout.borrow() {
                        f.apply_theme(is_dark);
                    }
                    if let Some(ref pw) = *pill_win.borrow() {
                        pw.apply_theme(is_dark);
                    }
                }
            }

            // Periodically sync pill fullscreen auto-hide (~1s) while polling is active
            if cache.borrow().last_fullscreen_check.elapsed() >= Duration::from_secs(1) {
                cache.borrow_mut().last_fullscreen_check = Instant::now();
                let show_pill = cache.borrow().config.show_taskbar_pill;
                if let Some(ref pw) = *pill_win.borrow() {
                    pw.sync_visibility(show_pill);
                }
            }

            let changed = state_rx.has_changed().unwrap_or(false);
            if force_sync || changed {
                let snapshot = state_rx.borrow_and_update().clone();
                let mut c = cache.borrow_mut();
                let new_dark = theme::resolve_is_dark(snapshot.config.theme_mode);
                if new_dark != c.last_is_dark {
                    c.last_is_dark = new_dark;
                    win.set_is_dark(new_dark);
                    pill_ui.set_is_dark(new_dark);
                    if let Some(ref f) = *flyout.borrow() {
                        f.apply_theme(new_dark);
                    }
                    if let Some(ref pw) = *pill_win.borrow() {
                        pw.apply_theme(new_dark);
                    }
                }
                if let Some(ref pw) = *pill_win.borrow() {
                    pw.sync_visibility(snapshot.show_taskbar_pill);
                }
                apply_state_to_windows(&win, &pill_ui, &snapshot, &mut c);
            }

            let status = cache.borrow().status;
            update_wave_timer(status);

            let flyout_vis = flyout
                .borrow()
                .as_ref()
                .is_some_and(|f| f.is_visible());
            let should_poll = flyout_vis
                || matches!(status, PlaybackStatus::Playing | PlaybackStatus::Buffering);
            if !should_poll && state_timer.running() {
                state_timer.stop();
                debug!("Flyout hidden & playback idle: paused UI state polling at 0 Hz");
            }
        }))
    };

    // Helper to ensure polling timer is running when active
    let ensure_polling = {
        let state_timer = Rc::clone(&state_timer);
        let sync_ref = Rc::clone(&sync_state);
        Rc::new(move || {
            (sync_ref.borrow_mut())(true);
            if !state_timer.running() {
                let sync_tick = Rc::clone(&sync_ref);
                state_timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
                    (sync_tick.borrow_mut())(false);
                });
            }
        })
    };

    MAIN_THREAD_HANDLER.with(|cell| {
        let flyout = Rc::clone(&flyout);
        let pill_win = Rc::clone(&pill_win);
        let cmd_tx = cmd_tx.clone();
        let ensure_polling = Rc::clone(&ensure_polling);

        *cell.borrow_mut() = Some(Box::new(move |ctrl: FlyoutControl| match ctrl {
            FlyoutControl::Toggle => {
                if let Some(ref f) = *flyout.borrow() {
                    if let Some(rect) = pill_win.borrow().as_ref().and_then(|p| p.pill_rect()) {
                        f.toggle_anchored_to_rect(rect);
                    } else {
                        f.toggle();
                    }
                    let _ = cmd_tx.try_send(UiCommand::SetFlyoutVisible(f.is_visible()));
                }
                ensure_polling();
            }
            FlyoutControl::SyncState => {
                ensure_polling();
            }
            FlyoutControl::Quit => {
                let _ = cmd_tx.try_send(UiCommand::Quit);
                let _ = slint::quit_event_loop();
            }
        }));
    });

    // Sleeper thread blocks on `flyout_rx` (0% CPU) and wakes Slint on the main thread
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

    // Queue window creation on winit; attach Win32 hooks once the event loop creates both HWNDs.
    // Create the flyout off-screen so it cannot flash visibly before `FlyoutWindow::attach`
    // hides it (the first show methods position it explicitly).
    #[cfg(windows)]
    window
        .window()
        .set_position(slint::PhysicalPosition::new(-32000, -32000));
    window
        .show()
        .map_err(|e| anyhow::anyhow!("Failed to show MainWindow to initialize HWND: {e}"))?;
    pill.show()
        .map_err(|e| anyhow::anyhow!("Failed to show TaskbarPill to initialize HWND: {e}"))?;

    let attach_timer = Rc::new(Timer::default());
    {
        let attach_timer_c = Rc::clone(&attach_timer);
        let win_weak = window.as_weak();
        let pill_weak = pill.as_weak();
        let flyout_c = Rc::clone(&flyout);
        let pill_win_c = Rc::clone(&pill_win);
        let shared_c = Arc::clone(&shared);
        let pill_shared_c = Arc::clone(&pill_shared);
        let cache_c = Rc::clone(&cache);
        let hwnd_tx_cell = Rc::new(RefCell::new(hwnd_tx));
        let attempts = Rc::new(RefCell::new(0u32));

        attach_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let is_dark = cache_c.borrow().last_is_dark;
            let show_pill = cache_c.borrow().config.show_taskbar_pill;

            if flyout_c.borrow().is_none() {
                if let Some(win) = win_weak.upgrade() {
                    if let Some(fw) =
                        FlyoutWindow::attach(win.window(), is_dark, Arc::clone(&shared_c))
                    {
                        fw.hide();
                        let hwnd_val = fw.hwnd_isize();
                        info!("Attached Win32 FlyoutWindow (hwnd={hwnd_val:#x})");
                        if let Some(tx) = hwnd_tx_cell.borrow_mut().take() {
                            let _ = tx.send(hwnd_val);
                        }
                        *flyout_c.borrow_mut() = Some(Rc::new(fw));
                    }
                }
            }

            if pill_win_c.borrow().is_none() {
                if let Some(p) = pill_weak.upgrade() {
                    if let Some(pw) =
                        PillWindow::attach(p.window(), is_dark, Arc::clone(&pill_shared_c))
                    {
                        pw.sync_visibility(show_pill);
                        info!("Attached Win32 PillWindow (visible={})", pw.is_visible());
                        *pill_win_c.borrow_mut() = Some(Rc::new(pw));
                    }
                }
            }

            let both_done = flyout_c.borrow().is_some() && pill_win_c.borrow().is_some();
            if both_done {
                attach_timer_c.stop();
                return;
            }

            let mut n = attempts.borrow_mut();
            *n += 1;
            if *n >= 60 {
                if flyout_c.borrow().is_none() {
                    warn!("Timed out waiting for FlyoutWindow HWND after 60 attempts");
                }
                if pill_win_c.borrow().is_none() {
                    warn!("Timed out waiting for PillWindow HWND after 60 attempts");
                }
                attach_timer_c.stop();
            }
        });
    }

    // Lightweight 1 Hz Win32-only keeper (zero Slint redraws, zero watch polling) so clicking the
    // Windows 11 taskbar never buries the pill behind `Shell_TrayWnd`, and fullscreen exit restores it.
    // It also drains idle theme/layout dirty flags (WM_SETTINGCHANGE / WM_DISPLAYCHANGE /
    // WM_DPICHANGED) while the state timer is paused at 0 Hz, and picks up pending state updates.
    let pill_keeper_timer = Rc::new(Timer::default());
    {
        let pill_win_c = Rc::clone(&pill_win);
        let cache_c = Rc::clone(&cache);
        let sync_c = Rc::clone(&sync_state);
        pill_keeper_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let show_pill = cache_c.borrow().config.show_taskbar_pill;
            if let Some(ref pw) = *pill_win_c.borrow() {
                pw.sync_visibility(show_pill);
            }
            (sync_c.borrow_mut())(false);
        });
    }

    slint::run_event_loop_until_quit()
        .map_err(|e| anyhow::anyhow!("Slint event loop error: {e}"))?;

    Ok(())
}

type MainThreadHandler = Box<dyn FnMut(FlyoutControl)>;

thread_local! {
    static MAIN_THREAD_HANDLER: RefCell<Option<MainThreadHandler>> = RefCell::new(None);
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
    pill: &TaskbarPill,
    cmd_tx: &mpsc::Sender<UiCommand>,
    cache: &Rc<RefCell<UiCache>>,
    flyout: &Rc<RefCell<Option<Rc<FlyoutWindow>>>>,
    pill_win: &Rc<RefCell<Option<Rc<PillWindow>>>>,
) {
    let flyout_c = Rc::clone(flyout);
    let tx = cmd_tx.clone();
    window.on_hide_flyout(move || {
        if let Some(ref f) = *flyout_c.borrow() {
            f.hide();
        }
        let _ = tx.try_send(UiCommand::SetFlyoutVisible(false));
    });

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
    let cache_c = Rc::clone(cache);
    window.on_seek_relative(move |delta| {
        let c = cache_c.borrow();
        let target = clamp_relative_seek(c.position, c.duration, delta);
        let _ = tx.try_send(UiCommand::Seek(target));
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
        let _ = tx.try_send(UiCommand::SetVolume(clamped));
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
        let _ = tx.try_send(UiCommand::SetVolume(new_vol));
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
    window.on_search_submitted(move |query, mode_id| {
        let q = query.trim().to_string();
        if !q.is_empty() {
            let mode = if mode_id == 1 {
                SearchMode::Playlists
            } else {
                SearchMode::Songs
            };
            let _ = tx.try_send(UiCommand::Search { query: q, mode });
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
    window.on_open_playlist(move |playlist_id| {
        let _ = tx.try_send(UiCommand::OpenPlaylist(playlist_id.to_string()));
    });

    let tx = cmd_tx.clone();
    window.on_play_queue_index(move |idx| {
        if idx >= 0 {
            let _ = tx.try_send(UiCommand::PlayQueueIndex(idx as usize));
        }
    });

    let tx = cmd_tx.clone();
    window.on_remove_queue_index(move |idx| {
        if idx >= 0 {
            let _ = tx.try_send(UiCommand::RemoveQueueIndex(idx as usize));
        }
    });

    let tx = cmd_tx.clone();
    window.on_clear_upcoming_queue(move || {
        let _ = tx.try_send(UiCommand::ClearUpcomingQueue);
    });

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
        let _ = tx.try_send(UiCommand::SetTaskbarPillVisible(enabled));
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
        let trimmed = cookies.trim();
        if !trimmed.is_empty() {
            let _ = tx.try_send(UiCommand::SaveAuthCookies(trimmed.to_string()));
        }
    });

    let tx = cmd_tx.clone();
    window.on_clear_cookies(move || {
        let _ = tx.try_send(UiCommand::ClearAuthCookies);
    });

    let tx = cmd_tx.clone();
    let win_weak = window.as_weak();
    window.on_dismiss_error(move || {
        if let Some(w) = win_weak.upgrade() {
            w.set_error_banner(SharedString::default());
        }
        let _ = tx.try_send(UiCommand::DismissError);
    });

    // TaskbarPill callbacks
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
            let _ = tx.try_send(UiCommand::SetFlyoutVisible(f.is_visible()));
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
            let _ = tx.try_send(UiCommand::SetFlyoutVisible(f.is_visible()));
        }
    });

    let tx = cmd_tx.clone();
    pill.on_play_pause_clicked(move || {
        let _ = tx.try_send(UiCommand::TogglePlayPause);
    });

    let tx = cmd_tx.clone();
    pill.on_next_clicked(move || {
        let _ = tx.try_send(UiCommand::Next);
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
        let _ = tx.try_send(UiCommand::SetVolume(new_vol));
    });
}

fn apply_state_to_windows(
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

    // Current album art (only re-upload when Arc pointer changes)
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

    // Up Next peek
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

fn format_duration(dur: Duration) -> String {
    let total = dur.as_secs();
    let mins = total / 60;
    let secs = total % 60;
    format!("{mins}:{secs:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_seek_clamps_to_bounds() {
        let dur = Duration::from_secs(120);
        assert_eq!(
            clamp_relative_seek(Duration::from_secs(3), dur, -10.0),
            Duration::ZERO
        );
        assert_eq!(
            clamp_relative_seek(Duration::from_secs(115), dur, 10.0),
            dur
        );
        assert_eq!(
            clamp_relative_seek(Duration::from_secs(40), dur, 10.0),
            Duration::from_secs(50)
        );
        assert_eq!(
            clamp_relative_seek(Duration::from_secs(40), dur, -10.0),
            Duration::from_secs(30)
        );
        assert_eq!(
            clamp_relative_seek(Duration::from_secs(10), Duration::ZERO, 10.0),
            Duration::ZERO
        );
    }

    #[test]
    fn volume_scroll_clamps_between_zero_and_one() {
        assert!((adjust_volume_by_scroll(0.5, 120.0) - 0.55).abs() < 1e-5);
        assert!((adjust_volume_by_scroll(0.5, -120.0) - 0.45).abs() < 1e-5);
        assert_eq!(adjust_volume_by_scroll(0.0, -120.0), 0.0);
        assert_eq!(adjust_volume_by_scroll(1.0, 120.0), 1.0);
    }

    #[test]
    fn format_duration_formats_minutes_and_seconds() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0:00");
        assert_eq!(format_duration(Duration::from_secs(65)), "1:05");
        assert_eq!(format_duration(Duration::from_secs(242)), "4:02");
    }

    #[test]
    fn format_sample_rate_handles_decimal_and_integer_khz() {
        assert_eq!(format_sample_rate(0), "");
        assert_eq!(format_sample_rate(44100), "44.1 kHz");
        assert_eq!(format_sample_rate(48000), "48 kHz");
        assert_eq!(format_sample_rate(96000), "96 kHz");
    }

    #[test]
    fn format_quality_label_prefers_live_stream_telemetry() {
        assert_eq!(
            format_quality_label("m4a", 128, AudioQuality::High),
            "M4A • 128 kbps"
        );
        assert_eq!(
            format_quality_label("webm", 0, AudioQuality::High),
            "WEBM"
        );
        assert_eq!(
            format_quality_label("", 0, AudioQuality::Normal),
            "Normal Quality"
        );
        assert_eq!(
            format_quality_label("", 0, AudioQuality::High),
            "High Quality"
        );
    }
}
