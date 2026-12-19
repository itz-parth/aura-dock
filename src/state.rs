use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ytmusic::stream::HttpRangeMediaSource;

fn default_true() -> bool {
    true
}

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

/// Metadata describing a YouTube Music playlist in search results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistSummary {
    pub playlist_id: String,
    pub title: String,
    pub author: String,
    pub track_count: Option<u32>,
    pub thumbnail_url: String,
}

/// Search tab mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchMode {
    #[default]
    Songs,
    Playlists,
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
    #[serde(default = "default_true")]
    pub show_taskbar_pill: bool,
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
            show_taskbar_pill: true,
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

/// Commands sent from UI / Pill / Tray / SMTC to the Async Controller (`tokio::sync::mpsc`, cap = 64).
#[derive(Debug)]
pub enum UiCommand {
    Search {
        query: String,
        mode: SearchMode,
    },
    OpenPlaylist(String),
    PlayTrack {
        track: TrackMetadata,
        replace_queue: bool,
    },
    Enqueue(TrackMetadata),
    PlayQueueIndex(usize),
    RemoveQueueIndex(usize),
    ClearUpcomingQueue,
    TogglePlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    Seek(Duration),
    SetVolume(f32),
    ToggleMute,
    ToggleShuffle,
    CycleRepeat,
    SetFlyoutVisible(bool),
    SetTaskbarPillVisible(bool),
    ToggleTaskbarPill,
    DismissError,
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
    pub up_next_track: Option<TrackMetadata>,
    pub up_next_art: Option<AlbumArtRgba>,
    pub position: Duration,
    pub buffered_fraction: f32,
    pub volume: f32,
    pub is_muted: bool,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub queue: Vec<TrackMetadata>,
    pub queue_index: usize,
    pub search_mode: SearchMode,
    pub search_results: Vec<TrackMetadata>,
    pub playlist_results: Vec<PlaylistSummary>,
    /// Bounded thumbnail cache for search/playlist rows, keyed by `thumbnail_url`.
    pub search_art: Vec<(String, AlbumArtRgba)>,
    pub is_searching: bool,
    pub output_device_name: String,
    pub output_sample_rate_hz: u32,
    pub stream_format_hint: String,
    pub stream_bitrate_kbps: u32,
    pub show_taskbar_pill: bool,
    pub config: AppConfig,
    pub has_auth_cookies: bool,
    /// Deferred result message for the cookie save/clear flow (shown in Settings).
    pub auth_feedback: Option<String>,
    pub error_banner: Option<String>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            current_track: None,
            current_art: None,
            up_next_track: None,
            up_next_art: None,
            position: Duration::ZERO,
            buffered_fraction: 0.0,
            volume: 0.8,
            is_muted: false,
            shuffle: false,
            repeat: RepeatMode::Off,
            queue: Vec::new(),
            queue_index: 0,
            search_mode: SearchMode::Songs,
            search_results: Vec::new(),
            playlist_results: Vec::new(),
            search_art: Vec::new(),
            is_searching: false,
            output_device_name: String::new(),
            output_sample_rate_hz: 0,
            stream_format_hint: String::new(),
            stream_bitrate_kbps: 0,
            show_taskbar_pill: true,
            config: AppConfig::default(),
            has_auth_cookies: false,
            auth_feedback: None,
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

impl std::fmt::Debug for AudioCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AudioCommand::LoadAndPlay { format_hint, .. } => {
                write!(f, "LoadAndPlay(format_hint={format_hint})")
            }
            AudioCommand::Pause => write!(f, "Pause"),
            AudioCommand::Resume => write!(f, "Resume"),
            AudioCommand::Seek(d) => write!(f, "Seek({d:?})"),
            AudioCommand::SetVolume(v) => write!(f, "SetVolume({v})"),
            AudioCommand::Stop => write!(f, "Stop"),
        }
    }
}

/// Events emitted by the Decoder Thread / WASAPI Output back to the Async Controller.
#[derive(Clone, Debug)]
pub enum AudioEvent {
    PositionUpdate {
        position: Duration,
        buffered_fraction: f32,
    },
    OutputInfo {
        device_name: String,
        sample_rate_hz: u32,
    },
    Buffering(bool),
    TrackEnded,
    DeviceChanged,
    Error(String),
}
