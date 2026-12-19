use std::time::Duration;

use anyhow::{Context, Result};
use tracing::debug;
use ytmapi_rs::auth::noauth::NoAuthToken;
use ytmapi_rs::auth::BrowserToken;
use ytmapi_rs::common::{PlaylistID, VideoID, YoutubeID};
use ytmapi_rs::parse::{PlaylistItem, SearchResultPlaylist};
use ytmapi_rs::query::search::{PlaylistsFilter, SearchQuery};
use ytmapi_rs::query::GetWatchPlaylistQuery;
use ytmapi_rs::YtMusic;

use crate::state::{PlaylistSummary, TrackMetadata};

/// Hard cap on search results to keep memory usage bounded.
pub const MAX_SEARCH_RESULTS: usize = 25;

enum YtSession {
    Unauthenticated(YtMusic<NoAuthToken>),
    Authenticated(YtMusic<BrowserToken>),
}

/// Wrapper around `ytmapi-rs` supporting unauthenticated browsing and optional
/// DPAPI-decrypted cookie authentication.
pub struct YtMusicClient {
    session: YtSession,
}

impl YtMusicClient {
    /// Initializes a `YtMusicClient`, using `cookies` if provided and non-empty,
    /// or falling back to an unauthenticated session.
    pub async fn new(cookies: Option<&str>) -> Result<Self> {
        let session = Self::build_session(cookies).await?;
        Ok(Self { session })
    }

    /// Initializes an unauthenticated `YtMusicClient`.
    pub async fn new_unauthenticated() -> Result<Self> {
        Self::new(None).await
    }

    /// Reconfigures authentication using an optional DPAPI-decrypted cookie string.
    #[allow(dead_code)]
    pub async fn set_cookies(&mut self, cookies: Option<&str>) -> Result<()> {
        self.session = Self::build_session(cookies).await?;
        Ok(())
    }

    /// Returns `true` if the client is currently using cookie authentication.
    #[allow(dead_code)]
    pub fn is_authenticated(&self) -> bool {
        matches!(self.session, YtSession::Authenticated(_))
    }

    async fn build_session(cookies: Option<&str>) -> Result<YtSession> {
        if let Some(raw) = cookies.map(str::trim).filter(|s| !s.is_empty()) {
            // Cookies were explicitly supplied: surface invalid/expired credentials to the
            // caller instead of silently reporting a successful (unauthenticated) session.
            let yt = YtMusic::from_cookie(raw)
                .await
                .map_err(|err| anyhow::anyhow!("Invalid or expired YouTube Music cookies: {err}"))?;
            debug!("Initialized authenticated YtMusicClient");
            return Ok(YtSession::Authenticated(yt));
        }

        let yt = YtMusic::new_unauthenticated()
            .await
            .context("Failed to initialize unauthenticated YtMusic client")?;
        debug!("Initialized unauthenticated YtMusicClient");
        Ok(YtSession::Unauthenticated(yt))
    }

    /// Searches YouTube Music songs for `query`, capped at `MAX_SEARCH_RESULTS` (25).
    pub async fn search(&self, query: &str) -> Result<Vec<TrackMetadata>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let songs = match &self.session {
            YtSession::Unauthenticated(yt) => yt.search_songs(trimmed).await,
            YtSession::Authenticated(yt) => yt.search_songs(trimmed).await,
        }
        .with_context(|| format!("YTMusic song search failed for '{trimmed}'"))?;

        let tracks = songs
            .into_iter()
            .take(MAX_SEARCH_RESULTS)
            .map(|song| TrackMetadata {
                video_id: song.video_id.get_raw().to_string(),
                title: song.title,
                artist: song.artist,
                album: song.album.map(|a| a.name),
                duration: parse_duration_str(&song.duration),
                thumbnail_url: select_best_thumbnail(&song.thumbnails),
            })
            .collect();

        Ok(tracks)
    }

    /// Fetches tracks from a YouTube Music playlist by `playlist_id`.
    pub async fn get_playlist(&self, playlist_id: &str) -> Result<Vec<TrackMetadata>> {
        let pid = PlaylistID::from_raw(playlist_id);
        let playlist = match &self.session {
            YtSession::Unauthenticated(yt) => yt.get_playlist_tracks(&pid).await,
            YtSession::Authenticated(yt) => yt.get_playlist_tracks(&pid).await,
        }
        .with_context(|| format!("Failed to fetch playlist '{playlist_id}'"))?;

        let tracks = playlist
            .into_iter()
            .filter_map(|item| match item {
                PlaylistItem::Song(s) => Some(TrackMetadata {
                    video_id: s.video_id.get_raw().to_string(),
                    title: s.title,
                    artist: s
                        .artists
                        .into_iter()
                        .map(|a| a.name)
                        .collect::<Vec<_>>()
                        .join(", "),
                    album: Some(s.album.name),
                    duration: parse_duration_str(&s.duration),
                    thumbnail_url: select_best_thumbnail(&s.thumbnails),
                }),
                PlaylistItem::Video(v) => Some(TrackMetadata {
                    video_id: v.video_id.get_raw().to_string(),
                    title: v.title,
                    artist: v.channel_name,
                    album: None,
                    duration: parse_duration_str(&v.duration),
                    thumbnail_url: select_best_thumbnail(&v.thumbnails),
                }),
                PlaylistItem::UploadSong(u) => Some(TrackMetadata {
                    video_id: u.video_id.get_raw().to_string(),
                    title: u.title,
                    artist: u
                        .artists
                        .into_iter()
                        .map(|a| a.name)
                        .collect::<Vec<_>>()
                        .join(", "),
                    album: Some(u.album.name),
                    duration: parse_duration_str(&u.duration),
                    thumbnail_url: select_best_thumbnail(&u.thumbnails),
                }),
                PlaylistItem::Episode(_) => None,
            })
            .collect();

        Ok(tracks)
    }

    /// Searches YouTube Music playlists for `query`, capped at `MAX_SEARCH_RESULTS` (25).
    /// Searches YouTube Music playlists for `query`, capped at `MAX_SEARCH_RESULTS` (25).
    pub async fn search_playlists(&self, query: &str) -> Result<Vec<PlaylistSummary>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let q = SearchQuery::new(trimmed).with_filter(PlaylistsFilter);
        let results = match &self.session {
            YtSession::Unauthenticated(yt) => yt.query(q).await,
            YtSession::Authenticated(yt) => yt.query(q).await,
        }
        .with_context(|| format!("YTMusic playlist search failed for '{trimmed}'"))?;

        let playlists = results
            .into_iter()
            .filter_map(|result| match result {
                SearchResultPlaylist::Community(p) => Some(PlaylistSummary {
                    playlist_id: p.playlist_id.get_raw().to_string(),
                    title: p.title,
                    author: p.author,
                    track_count: None,
                    thumbnail_url: select_best_thumbnail(&p.thumbnails),
                }),
                SearchResultPlaylist::Featured(p) => Some(PlaylistSummary {
                    playlist_id: p.playlist_id.get_raw().to_string(),
                    title: p.title,
                    author: p.author,
                    track_count: parse_track_count(&p.songs),
                    thumbnail_url: select_best_thumbnail(&p.thumbnails),
                }),
                SearchResultPlaylist::Podcast(_) | _ => None,
            })
            .take(MAX_SEARCH_RESULTS)
            .collect();

        Ok(playlists)
    }

    /// Fetches YouTube Music "Up Next" / Radio tracks seeded by `video_id`.
    pub async fn get_watch_playlist(&self, video_id: &str) -> Result<Vec<TrackMetadata>> {
        let vid = VideoID::from_raw(video_id);
        let query = GetWatchPlaylistQuery::new_from_video_id(vid);
        let watch = match &self.session {
            YtSession::Unauthenticated(yt) => yt.query(query).await,
            YtSession::Authenticated(yt) => yt.query(query).await,
        }
        .with_context(|| format!("Failed to fetch Up Next / Radio for '{video_id}'"))?;

        let tracks = watch
            .into_iter()
            .filter(|t| t.video_id.get_raw() != video_id)
            .map(|t| TrackMetadata {
                video_id: t.video_id.get_raw().to_string(),
                title: t.title,
                artist: t.author,
                album: None,
                duration: parse_duration_str(&t.duration),
                thumbnail_url: select_best_thumbnail(&t.thumbnails),
            })
            .collect();

        Ok(tracks)
    }
}

/// Picks the highest-resolution thumbnail URL from a `ytmapi-rs` thumbnail slice.
fn select_best_thumbnail(thumbnails: &[ytmapi_rs::common::Thumbnail]) -> String {
    thumbnails
        .iter()
        .max_by_key(|t| t.width * t.height)
        .map(|t| t.url.clone())
        .unwrap_or_default()
}

/// Parses `"25 songs"` or `"1,200 tracks"` into an optional track count.
fn parse_track_count(raw: &str) -> Option<u32> {
    raw.split_whitespace()
        .next()
        .and_then(|tok| tok.replace(',', "").parse::<u32>().ok())
}

/// Parses `"M:SS"` or `"H:MM:SS"` duration strings into [`Duration`].
pub fn parse_duration_str(raw: &str) -> Duration {
    let parts: Vec<u64> = raw
        .trim()
        .split(':')
        .filter_map(|p| p.trim().parse::<u64>().ok())
        .collect();

    let secs = match parts.as_slice() {
        [s] => *s,
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => 0,
    };
    Duration::from_secs(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_duration_formats() {
        assert_eq!(parse_duration_str("3:45"), Duration::from_secs(225));
        assert_eq!(parse_duration_str("1:02:30"), Duration::from_secs(3750));
        assert_eq!(parse_duration_str("42"), Duration::from_secs(42));
        assert_eq!(parse_duration_str(""), Duration::ZERO);
    }

    #[test]
    fn parses_playlist_track_count() {
        assert_eq!(parse_track_count("25 songs"), Some(25));
        assert_eq!(parse_track_count("1,200 songs"), Some(1200));
        assert_eq!(parse_track_count(""), None);
    }
}
