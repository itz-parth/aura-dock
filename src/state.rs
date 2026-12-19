use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ytmusic::stream::HttpRangeMediaSource;

/// Metadata describing a YouTube Music track.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackMetadata {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Duration,
    pub thumbnail_url: String,
}

/// Current playback state of the audio engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaybackStatus {
    #[default]
    Stopped,
    Buffering,
    Playing,
    Paused,
}

/// Queue repeat behavior.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    /// Cycles through `Off -> All -> One -> Off`.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}

/// UI theme preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
}

/// Preferred audio stream quality.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioQuality {
    Normal,
    #[default]
    High,
}

/// Persistent user configuration stored in `%APPDATA%\ytm-widget\config.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub volume: f32,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub theme_mode: ThemeMode,
    pub audio_quality: AudioQuality,
    pub launch_on_startup: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            volume: 0.8,
            shuffle: false,
            repeat: RepeatMode::Off,
            theme_mode: ThemeMode::Auto,
            audio_quality: AudioQuality::High,
            launch_on_startup: false,
        }
    }
}

/// Downscaled 128x128 RGBA8 album art image for zero-copy sharing via `watch`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumArtRgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<[u8]>,
}

/// Commands sent from UI / Tray / SMTC to the Async Controller (`tokio::sync::mpsc`, cap = 64).
#[derive(Debug)]
pub enum UiCommand {
    Search {
        query: String,
    },
    PlayTrack {
        track: TrackMetadata,
        replace_queue: bool,
    },
    Enqueue(TrackMetadata),
    PlayQueueIndex(usize),
    TogglePlayPause,
    Play,
    Pause,
    Next,
    Previous,
    Seek(Duration),
    SetVolume(f32),
    ToggleMute,
    ToggleShuffle,
    CycleRepeat,
    SetFlyoutVisible(bool),
    UpdateConfig(AppConfig),
    SaveAuthCookies(String),
    ClearAuthCookies,
    Quit,
}

/// Immutable state snapshot pushed from the Async Controller to the UI (`tokio::sync::watch`).
#[derive(Clone, Debug, PartialEq)]
pub struct UiState {
    pub status: PlaybackStatus,
    pub current_track: Option<TrackMetadata>,
    pub current_art: Option<AlbumArtRgba>,
    pub position: Duration,
    pub buffered_fraction: f32,
    pub volume: f32,
    pub is_muted: bool,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub queue: Vec<TrackMetadata>,
    pub queue_index: usize,
    pub search_results: Vec<TrackMetadata>,
    pub is_searching: bool,
    pub config: AppConfig,
    pub has_auth_cookies: bool,
    pub error_banner: Option<String>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            current_track: None,
            current_art: None,
            position: Duration::ZERO,
            buffered_fraction: 0.0,
            volume: 0.8,
            is_muted: false,
            shuffle: false,
            repeat: RepeatMode::Off,
            queue: Vec::new(),
            queue_index: 0,
            search_results: Vec::new(),
            is_searching: false,
            config: AppConfig::default(),
            has_auth_cookies: false,
            error_banner: None,
        }
    }
}

/// Commands sent from the Async Controller to the dedicated Decoder Thread (`crossbeam_channel`, cap = 16).
pub enum AudioCommand {
    LoadAndPlay {
        source: HttpRangeMediaSource,
        format_hint: String,
    },
    Pause,
    Resume,
    Seek(Duration),
    SetVolume(f32),
    Stop,
}

/// Events emitted by the Decoder Thread / WASAPI Output back to the Async Controller.
#[derive(Clone, Debug)]
pub enum AudioEvent {
    PositionUpdate(Duration),
    Buffering(bool),
    TrackEnded,
    DeviceChanged,
    Error(String),
}
