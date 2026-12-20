mod innertube;
mod ytdlp;

pub(crate) use ytdlp::resolve_via_ytdlp;
pub(crate) use ytdlp::{find_executable, ytdlp_audio_format_selector};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reqwest::Client as ReqwestClient;
use rusty_ytdl::{
    choose_format, Video, VideoFormat, VideoOptions, VideoQuality, VideoSearchOptions,
};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::state::AudioQuality;

pub const PREFETCH_LEAD_TIME: Duration = Duration::from_secs(15);

const STREAM_URL_TTL: Duration = Duration::from_secs(5 * 3600);

const NORMAL_TARGET_BITRATE: u64 = 128_000;

const HIGH_PREFERRED_BITRATE: u64 = 160_000;

const HIGH_MAX_BITRATE: u64 = 192_000;

#[derive(Clone, Debug)]
pub struct ResolvedStream {
    pub video_id: String,
    pub url: String,

    pub format_hint: String,

    pub protocol: String,
    pub ext: String,
    pub content_length: Option<u64>,
    pub bitrate: u64,

    pub http_headers: Vec<(String, String)>,
    pub resolved_at: Instant,
}

impl ResolvedStream {
    pub fn is_expired(&self) -> bool {
        self.resolved_at.elapsed() >= STREAM_URL_TTL
    }
}

#[derive(Clone, Default)]
pub struct StreamResolver {
    client: ReqwestClient,
    prefetched: Arc<Mutex<HashMap<String, ResolvedStream>>>,
    in_flight: Arc<Mutex<HashMap<String, watch::Sender<()>>>>,
}

impl StreamResolver {
    pub fn new(client: ReqwestClient) -> Self {
        Self {
            client,
            ..Default::default()
        }
    }

    pub async fn resolve(&self, video_id: &str, quality: AudioQuality) -> Result<ResolvedStream> {
        let started = Instant::now();
        loop {
            let pending = {
                let flights = self.in_flight.lock().ok();
                if let Some(cached) = self.take_prefetched(video_id) {
                    debug!("Using pre-fetched stream URL for {video_id}");
                    info!(video_id = %cached.video_id, resolve_ms = started.elapsed().as_millis() as u64, backend = "cache", "Stream resolved");
                    return Ok(cached);
                }
                flights
                    .as_ref()
                    .and_then(|f| f.get(video_id).map(|tx| tx.subscribe()))
            };
            let Some(mut pending) = pending else { break };
            debug!("Awaiting in-flight pre-fetch for {video_id}");
            let _ = pending.changed().await;
        }

        self.resolve_uncached(video_id, quality).await
    }

    fn take_prefetched(&self, video_id: &str) -> Option<ResolvedStream> {
        let mut cache = self.prefetched.lock().ok()?;
        cache.remove(video_id).filter(|stream| !stream.is_expired())
    }

    pub async fn resolve_uncached(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        let started = Instant::now();
        self.invalidate_prefetch(video_id);

        match self.resolve_via_innertube(video_id, quality).await {
            Ok(stream) => {
                info!(
                    resolve_ms = started.elapsed().as_millis() as u64,
                    backend = "innertube",
                    "Stream resolved"
                );
                Ok(stream)
            }
            Err(primary_err) => {
                warn!("InnerTube fast-path failed for {video_id} ({primary_err}); trying yt-dlp fallback");

                match resolve_via_ytdlp(video_id, quality).await {
                    Ok(stream) => {
                        info!(
                            resolve_ms = started.elapsed().as_millis() as u64,
                            backend = "yt-dlp",
                            "Stream resolved"
                        );
                        Ok(stream)
                    }
                    Err(yt_dlp_err) => {
                        warn!(
                            "yt-dlp failed for {video_id} ({}); trying rusty_ytdl fallback",
                            yt_dlp_err
                        );

                        match self.resolve_via_rusty_ytdl(video_id, quality).await {
                            Ok(stream) => {
                                info!(
                                    resolve_ms = started.elapsed().as_millis() as u64,
                                    backend = "rusty_ytdl",
                                    "Stream resolved"
                                );
                                Ok(stream)
                            }
                            Err(fallback_err) => {
                                warn!(
                                    "rusty_ytdl fallback also failed for {video_id}: {fallback_err}"
                                );
                                Err(anyhow::anyhow!(
                                    "Failed to resolve stream for {video_id}: innertube=({primary_err}); yt-dlp=({yt_dlp_err}); rusty_ytdl=({fallback_err})"
                                ))
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn maybe_prefetch(
        &self,
        handle: &Handle,
        next_video_id: &str,
        quality: AudioQuality,
        position: Duration,
        duration: Duration,
    ) {
        if !should_prefetch(position, duration) {
            return;
        }
        self.prefetch_now(handle, next_video_id, quality);
    }

    pub fn prefetch_now(&self, handle: &Handle, video_id: &str, quality: AudioQuality) {
        if video_id.trim().is_empty() {
            return;
        }

        {
            let Ok(mut in_flight) = self.in_flight.lock() else {
                return;
            };
            let Ok(cache) = self.prefetched.lock() else {
                return;
            };
            if in_flight.contains_key(video_id)
                || cache
                    .get(video_id)
                    .is_some_and(|stream| !stream.is_expired())
            {
                return;
            }
            let (tx, _) = watch::channel(());
            in_flight.insert(video_id.to_string(), tx);
        }

        let resolver = self.clone();
        let target_id = video_id.to_string();
        handle.spawn(async move {
            debug!("Pre-fetching stream URL for {target_id}");
            let result = resolver.resolve_uncached(&target_id, quality).await;
            if let Ok(mut in_flight) = resolver.in_flight.lock() {
                match result {
                    Ok(stream) => {
                        if let Ok(mut cache) = resolver.prefetched.lock() {
                            cache.retain(|_, entry| !entry.is_expired());
                            if cache.len() >= 8 {
                                if let Some(oldest) = cache
                                    .iter()
                                    .min_by_key(|(_, entry)| entry.resolved_at)
                                    .map(|(id, _)| id.clone())
                                {
                                    cache.remove(&oldest);
                                }
                            }
                            cache.insert(target_id.clone(), stream);
                        }
                    }
                    Err(err) => warn!("Pre-fetch failed for {target_id}: {err}"),
                }
                in_flight.remove(&target_id);
            }
        });
    }

    pub fn invalidate_prefetch(&self, video_id: &str) {
        if let Ok(mut guard) = self.prefetched.lock() {
            guard.remove(video_id);
        }
    }
}

pub fn should_prefetch(position: Duration, duration: Duration) -> bool {
    if duration.is_zero() {
        return false;
    }
    position.saturating_add(PREFETCH_LEAD_TIME) >= duration
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefetch_trigger_respects_15s_window() {
        assert!(!should_prefetch(Duration::from_secs(10), Duration::ZERO));
        assert!(!should_prefetch(
            Duration::from_secs(100),
            Duration::from_secs(180)
        ));
        assert!(should_prefetch(
            Duration::from_secs(165),
            Duration::from_secs(180)
        ));
        assert!(should_prefetch(
            Duration::from_secs(175),
            Duration::from_secs(180)
        ));
    }
}
