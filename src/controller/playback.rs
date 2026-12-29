use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::app_tray::{update_tray_status, update_tray_tooltip};
use crate::os::smtc::SmtcManager;
use crate::state::{AppConfig, AudioCommand, PlaybackStatus, TrackMetadata, UiState};
use crate::ytmusic::art_cache::ArtCache;
use crate::ytmusic::client::YtMusicClient;
use crate::ytmusic::resolver::StreamResolver;
use crate::ytmusic::stream::{HttpRangeMediaSource, ReResolveFn};

use super::ControllerMsg;

pub(super) struct TrackServices<'a> {
    pub(super) first_audio_started: &'a Mutex<Option<(Instant, bool)>>,
    pub(super) audio_cmd_tx: &'a crossbeam_channel::Sender<AudioCommand>,
    pub(super) resolver: &'a Arc<StreamResolver>,
    pub(super) art_cache: &'a Arc<ArtCache>,
    pub(super) yt_client: &'a Option<Arc<YtMusicClient>>,
    pub(super) stream_client: &'a reqwest::Client,
    pub(super) internal_tx: &'a mpsc::Sender<ControllerMsg>,
    pub(super) handle: &'a Handle,
}

pub(super) fn start_track(
    track: TrackMetadata,
    gen: u64,
    state: &mut UiState,
    config: &AppConfig,
    smtc: &mut Option<SmtcManager>,
    services: TrackServices<'_>,
    should_fetch_up_next: bool,
) {
    let TrackServices {
        first_audio_started,
        audio_cmd_tx,
        resolver,
        art_cache,
        yt_client,
        stream_client,
        internal_tx,
        handle,
    } = services;
    *first_audio_started.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), false));
    // Stop the previous track immediately while the new stream URL resolves;
    // otherwise old audio keeps playing behind a "Buffering" UI.
    super::send_audio(audio_cmd_tx, AudioCommand::Stop);
    state.status = PlaybackStatus::Buffering;
    state.current_track = Some(track.clone());
    state.current_art = art_cache.get_cached(&track.thumbnail_url);
    state.position = Duration::ZERO;
    state.buffered_fraction = 0.0;
    state.stream_format_hint.clear();
    state.stream_bitrate_kbps = 0;
    state.error_banner = None;

    if let Some(smtc_mgr) = smtc.as_mut() {
        let _ = smtc_mgr.update_metadata(Some(&track));
        let _ = smtc_mgr.update_playback(PlaybackStatus::Buffering, Some(Duration::ZERO));
    }
    update_tray_status(PlaybackStatus::Buffering);
    update_tray_tooltip(format!("Aura-Dock — {} • {}", track.title, track.artist));

    let res_clone = Arc::clone(resolver);
    let quality = config.audio_quality;
    let client_clone = stream_client.clone();
    let tx_stream = internal_tx.clone();
    let h_clone = handle.clone();
    let vid = track.video_id.clone();

    tokio::spawn(async move {
        match res_clone.resolve(&vid, quality).await {
            Ok(resolved) => {
                let format_hint = resolved.format_hint.clone();
                let bitrate_kbps = (resolved.bitrate / 1000) as u32;
                let re_res_resolver = Arc::clone(&res_clone);
                let re_resolve: ReResolveFn = Arc::new(move |v: String| {
                    let r = Arc::clone(&re_res_resolver);
                    Box::pin(async move { r.resolve_uncached(&v, quality).await })
                });
                let source = HttpRangeMediaSource::new(
                    &h_clone,
                    client_clone,
                    vid,
                    resolved,
                    Some(re_resolve),
                    Some(quality),
                );
                let _ = tx_stream
                    .send(ControllerMsg::StreamReady {
                        gen,
                        source,
                        format_hint,
                        bitrate_kbps,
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

    if should_fetch_up_next {
        if let Some(yt_clone) = yt_client.clone() {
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
    }
}
