use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::state::{PlaybackStatus, TrackMetadata, UiCommand};

const DEFAULT_RELATIVE_SEEK_STEP: Duration = Duration::from_secs(10);

/// Bridges Windows System Media Transport Controls (SMTC) via `souvlaki`
/// to the Async Controller's [`UiCommand`] channel.
pub struct SmtcManager {
    controls: MediaControls,
    position_ms: Arc<AtomicU64>,
    duration_ms: Arc<AtomicU64>,
}

impl SmtcManager {
    /// Initializes Windows SMTC attached to the given Win32 `HWND` (`isize`)
    /// and forwards hardware/overlay media events to `ui_tx`.
    pub fn new(hwnd: isize, ui_tx: mpsc::Sender<UiCommand>) -> Result<Self> {
        if hwnd == 0 {
            return Err(anyhow!("cannot initialize SMTC with null HWND"));
        }

        let config = PlatformConfig {
            dbus_name: "aura_dock",
            display_name: "Aura-Dock",
            hwnd: Some(hwnd as *mut c_void),
        };

        let mut controls = MediaControls::new(config)
            .map_err(|err| anyhow!("failed to create souvlaki MediaControls: {err:?}"))?;

        let position_ms = Arc::new(AtomicU64::new(0));
        let duration_ms = Arc::new(AtomicU64::new(0));
        let pos_ref = Arc::clone(&position_ms);
        let dur_ref = Arc::clone(&duration_ms);

        controls
            .attach(move |event: MediaControlEvent| {
                let current_pos = Duration::from_millis(pos_ref.load(Ordering::Relaxed));
                let total_dur = Duration::from_millis(dur_ref.load(Ordering::Relaxed));

                if let Some(cmd) = map_media_event(event, current_pos, total_dur) {
                    if let Err(err) = ui_tx.try_send(cmd) {
                        warn!("failed to forward SMTC event to UiCommand channel: {err}");
                    }
                }
            })
            .map_err(|err| anyhow!("failed to attach SMTC event handler: {err:?}"))?;

        Ok(Self {
            controls,
            position_ms,
            duration_ms,
        })
    }

    /// Updates Windows SMTC track metadata (title, artist, album, thumbnail URL, duration).
    pub fn update_metadata(&mut self, track: Option<&TrackMetadata>) -> Result<()> {
        let Some(track) = track else {
            self.duration_ms.store(0, Ordering::Relaxed);
            self.controls
                .set_metadata(MediaMetadata {
                    title: None,
                    album: None,
                    artist: None,
                    cover_url: None,
                    duration: None,
                })
                .map_err(|err| anyhow!("failed to clear SMTC metadata: {err:?}"))
                .context("SMTC metadata clear")?;
            return Ok(());
        };

        self.duration_ms
            .store(track.duration.as_millis() as u64, Ordering::Relaxed);

        let cover_url = if track.thumbnail_url.is_empty() {
            None
        } else {
            Some(track.thumbnail_url.as_str())
        };

        self.controls
            .set_metadata(MediaMetadata {
                title: Some(track.title.as_str()),
                album: track.album.as_deref(),
                artist: Some(track.artist.as_str()),
                cover_url,
                duration: Some(track.duration),
            })
            .map_err(|err| anyhow!("failed to set SMTC metadata: {err:?}"))
    }

    /// Updates Windows SMTC playback status and timeline position.
    pub fn update_playback(
        &mut self,
        status: PlaybackStatus,
        position: Option<Duration>,
    ) -> Result<()> {
        if let Some(pos) = position {
            self.position_ms
                .store(pos.as_millis() as u64, Ordering::Relaxed);
        } else if status == PlaybackStatus::Stopped {
            self.position_ms.store(0, Ordering::Relaxed);
        }

        let progress = position.map(MediaPosition);
        let playback = match status {
            PlaybackStatus::Stopped => MediaPlayback::Stopped,
            PlaybackStatus::Paused | PlaybackStatus::Buffering => {
                MediaPlayback::Paused { progress }
            }
            PlaybackStatus::Playing => MediaPlayback::Playing { progress },
        };

        self.controls
            .set_playback(playback)
            .map_err(|err| anyhow!("failed to set SMTC playback status: {err:?}"))
    }
}

fn map_media_event(
    event: MediaControlEvent,
    current_pos: Duration,
    total_dur: Duration,
) -> Option<UiCommand> {
    match event {
        MediaControlEvent::Play => Some(UiCommand::Play),
        MediaControlEvent::Pause => Some(UiCommand::Pause),
        MediaControlEvent::Toggle => Some(UiCommand::TogglePlayPause),
        MediaControlEvent::Next => Some(UiCommand::Next),
        MediaControlEvent::Previous => Some(UiCommand::Previous),
        MediaControlEvent::Stop => Some(UiCommand::Stop),
        MediaControlEvent::SetPosition(MediaPosition(pos)) => {
            Some(UiCommand::Seek(clamp_seek_position(pos, total_dur)))
        }
        MediaControlEvent::Seek(direction) => Some(UiCommand::Seek(compute_seek_target(
            current_pos,
            total_dur,
            direction,
            DEFAULT_RELATIVE_SEEK_STEP,
        ))),
        MediaControlEvent::SeekBy(direction, offset) => Some(UiCommand::Seek(compute_seek_target(
            current_pos,
            total_dur,
            direction,
            offset,
        ))),
        MediaControlEvent::Quit => Some(UiCommand::Quit),
        other => {
            debug!("ignoring unhandled SMTC MediaControlEvent: {other:?}");
            None
        }
    }
}

fn compute_seek_target(
    current_pos: Duration,
    total_dur: Duration,
    direction: SeekDirection,
    offset: Duration,
) -> Duration {
    match direction {
        SeekDirection::Forward => {
            clamp_seek_position(current_pos.saturating_add(offset), total_dur)
        }
        SeekDirection::Backward => current_pos.saturating_sub(offset),
    }
}

fn clamp_seek_position(target: Duration, total_dur: Duration) -> Duration {
    if total_dur.is_zero() {
        target
    } else {
        target.min(total_dur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_seek_clamps_to_bounds() {
        let dur = Duration::from_secs(120);
        assert_eq!(
            compute_seek_target(
                Duration::from_secs(5),
                dur,
                SeekDirection::Backward,
                Duration::from_secs(10),
            ),
            Duration::ZERO
        );
        assert_eq!(
            compute_seek_target(
                Duration::from_secs(115),
                dur,
                SeekDirection::Forward,
                Duration::from_secs(10),
            ),
            dur
        );
    }

    #[test]
    fn maps_smtc_events_to_ui_commands() {
        assert!(matches!(
            map_media_event(MediaControlEvent::Play, Duration::ZERO, Duration::ZERO),
            Some(UiCommand::Play)
        ));
        assert!(matches!(
            map_media_event(MediaControlEvent::Toggle, Duration::ZERO, Duration::ZERO),
            Some(UiCommand::TogglePlayPause)
        ));
        assert!(matches!(
            map_media_event(
                MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs(42))),
                Duration::ZERO,
                Duration::from_secs(100),
            ),
            Some(UiCommand::Seek(d)) if d == Duration::from_secs(42)
        ));
        assert!(matches!(
            map_media_event(
                MediaControlEvent::Stop,
                Duration::from_secs(10),
                Duration::from_secs(100),
            ),
            Some(UiCommand::Stop)
        ));
    }

    #[test]
    fn absolute_seek_clamps_to_duration() {
        let dur = Duration::from_secs(100);
        assert!(matches!(
            map_media_event(
                MediaControlEvent::SetPosition(MediaPosition(Duration::from_secs(150))),
                Duration::ZERO,
                dur,
            ),
            Some(UiCommand::Seek(d)) if d == dur
        ));
        // Unknown duration leaves the requested position unclamped.
        let requested = Duration::from_secs(150);
        assert!(matches!(
            map_media_event(
                MediaControlEvent::SetPosition(MediaPosition(requested)),
                Duration::ZERO,
                Duration::ZERO,
            ),
            Some(UiCommand::Seek(d)) if d == requested
        ));
    }
}
