mod bindings;

use bindings::{apply_state_to_windows, wire_callbacks};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlyoutControl {
    Toggle,
    SyncState,
    Quit,
}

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

pub fn create_flyout_controller() -> (FlyoutController, Receiver<FlyoutControl>) {
    let (tx, rx) = crossbeam_channel::bounded(16);
    (FlyoutController { tx }, rx)
}

pub fn clamp_relative_seek(position: Duration, duration: Duration, delta_secs: f32) -> Duration {
    if duration.is_zero() {
        return Duration::ZERO;
    }
    let target = (position.as_secs_f32() + delta_secs).clamp(0.0, duration.as_secs_f32());
    Duration::from_secs_f32(target)
}

pub fn adjust_volume_by_scroll(current: f32, delta_y: f32) -> f32 {
    if delta_y.abs() < f32::EPSILON {
        return current.clamp(0.0, 1.0);
    }
    let step = if delta_y > 0.0 { 0.05 } else { -0.05 };
    (current + step).clamp(0.0, 1.0)
}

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

pub fn format_quality_label(format_hint: &str, bitrate_kbps: u32, quality: AudioQuality) -> String {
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
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_ytdlp_available(
        crate::ytmusic::resolver::find_executable("yt-dlp.exe", "yt-dlp.yt-dlp").is_some(),
    );
    window.set_deno_available(
        crate::ytmusic::resolver::find_executable("deno.exe", "DenoLand.Deno").is_some(),
    );
    apply_state_to_windows(&window, &pill, &initial_state, &mut cache.borrow_mut());

    let flyout = flyout_cell;
    let pill_win = pill_cell;
    let state_timer = Rc::new(Timer::default());
    let wave_timer = Rc::new(Timer::default());

    let update_wave_timer = {
        let win_weak = window.as_weak();
        let pill_weak = pill.as_weak();
        let cache = Rc::clone(&cache);
        let flyout = Rc::clone(&flyout);
        let pill_win = Rc::clone(&pill_win);
        let wave_timer = Rc::clone(&wave_timer);

        Rc::new(move |status: PlaybackStatus| {
            let flyout_vis = flyout.borrow().as_ref().is_some_and(|f| f.is_visible());
            let pill_vis = pill_win.borrow().as_ref().is_some_and(|p| p.is_visible());
            let any_visible = flyout_vis || pill_vis;
            if status == PlaybackStatus::Playing && any_visible {
                if !wave_timer.running() {
                    let win_w = win_weak.clone();
                    let pill_w = pill_weak.clone();
                    let cache_w = Rc::clone(&cache);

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

    wire_callbacks(&window, &pill, &cmd_tx, &cache, &flyout, &pill_win);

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

            let (pill_theme_dirty, pill_layout_dirty) = if let Ok(mut guard) = pill_shared.lock() {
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

            let flyout_vis = flyout.borrow().as_ref().is_some_and(|f| f.is_visible());
            let should_poll =
                flyout_vis || matches!(status, PlaybackStatus::Playing | PlaybackStatus::Buffering);
            if !should_poll && state_timer.running() {
                state_timer.stop();
                debug!("Flyout hidden & playback idle: paused UI state polling at 0 Hz");
            }
        }))
    };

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
        assert_eq!(format_quality_label("webm", 0, AudioQuality::High), "WEBM");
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
