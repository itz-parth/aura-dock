mod innertube;
mod ytdlp;

pub(crate) use ytdlp::resolve_via_ytdlp;
pub(crate) use ytdlp::{find_executable, validate_video_id, ytdlp_audio_format_selector};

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

const PREFETCH_RETRY_COOLDOWN: Duration = Duration::from_secs(30);

type PrefetchKey = (String, AudioQuality);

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
    prefetched: Arc<Mutex<HashMap<PrefetchKey, ResolvedStream>>>,
    in_flight: Arc<Mutex<HashMap<PrefetchKey, watch::Sender<()>>>>,
    last_prefetch_attempt: Arc<Mutex<HashMap<PrefetchKey, Instant>>>,
}

struct InFlightGuard {
    resolver: StreamResolver,
    key: PrefetchKey,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut in_flight) = self.resolver.in_flight.lock() {
            in_flight.remove(&self.key);
        }
    }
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
        let key: PrefetchKey = (video_id.to_string(), quality);
        loop {
            let pending = {
                let flights = self.in_flight.lock().ok();
                if let Some(cached) = self.take_prefetched(&key) {
                    debug!("Using pre-fetched stream URL for {video_id}");
                    info!(video_id = %cached.video_id, resolve_ms = started.elapsed().as_millis() as u64, backend = "cache", "Stream resolved");
                    return Ok(cached);
                }
                flights
                    .as_ref()
                    .and_then(|f| f.get(&key).map(|tx| tx.subscribe()))
            };
            let Some(mut pending) = pending else { break };
            debug!("Awaiting in-flight pre-fetch for {video_id}");
            let _ = pending.changed().await;
        }

        self.resolve_uncached(video_id, quality).await
    }

    fn take_prefetched(&self, key: &PrefetchKey) -> Option<ResolvedStream> {
        let mut cache = self.prefetched.lock().ok()?;
        let entry = cache.remove(key);
        if let Ok(mut attempts) = self.last_prefetch_attempt.lock() {
            attempts.remove(key);
        }
        entry.filter(|stream| !stream.is_expired())
    }

    pub async fn resolve_uncached(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        validate_video_id(video_id)?;
        let started = Instant::now();
        self.invalidate_prefetch(video_id, quality);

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
        let key: PrefetchKey = (video_id.to_string(), quality);

        {
            let Ok(mut in_flight) = self.in_flight.lock() else {
                return;
            };
            let Ok(cache) = self.prefetched.lock() else {
                return;
            };
            let Ok(mut attempts) = self.last_prefetch_attempt.lock() else {
                return;
            };
            if in_flight.contains_key(&key)
                || cache
                    .get(&key)
                    .is_some_and(|stream| !stream.is_expired())
                || attempts
                    .get(&key)
                    .is_some_and(|last| last.elapsed() < PREFETCH_RETRY_COOLDOWN)
            {
                return;
            }
            let (tx, _) = watch::channel(());
            in_flight.insert(key.clone(), tx);
            attempts.insert(key.clone(), Instant::now());
        }

        let resolver = self.clone();
        let target_id = video_id.to_string();
        handle.spawn(async move {
            let _guard = InFlightGuard {
                resolver: resolver.clone(),
                key: key.clone(),
            };
            debug!("Pre-fetching stream URL for {target_id}");
            let result = resolver.resolve_uncached(&target_id, quality).await;
            match result {
                Ok(stream) => {
                    if let Ok(mut cache) = resolver.prefetched.lock() {
                        cache.retain(|_, entry| !entry.is_expired());
                        if cache.len() >= 8 {
                            if let Some(oldest) = cache
                                .iter()
                                .min_by_key(|(_, entry)| entry.resolved_at)
                                .map(|(key, _)| key.clone())
                            {
                                cache.remove(&oldest);
                            }
                        }
                        cache.insert(key.clone(), stream);
                    }
                    if let Ok(mut attempts) = resolver.last_prefetch_attempt.lock() {
                        attempts.remove(&key);
                    }
                }
                Err(err) => {
                    warn!("Pre-fetch failed for {target_id}: {err}");
                    if let Ok(mut attempts) = resolver.last_prefetch_attempt.lock() {
                        attempts.insert(key.clone(), Instant::now());
                    }
                }
            }
        });
    }

    pub fn invalidate_prefetch(&self, video_id: &str, quality: AudioQuality) {
        let key: PrefetchKey = (video_id.to_string(), quality);
        if let Ok(mut guard) = self.prefetched.lock() {
            guard.remove(&key);
        }
        if let Ok(mut attempts) = self.last_prefetch_attempt.lock() {
            attempts.remove(&key);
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

    fn test_resolved(video_id: &str, bitrate: u64) -> ResolvedStream {
        ResolvedStream {
            video_id: video_id.to_string(),
            url: format!("https://example.com/{video_id}"),
            format_hint: "m4a".to_string(),
            protocol: "https".to_string(),
            ext: "m4a".to_string(),
            content_length: Some(1000),
            bitrate,
            http_headers: Vec::new(),
            resolved_at: Instant::now(),
        }
    }

    #[test]
    fn prefetch_cache_is_keyed_by_quality() {
        let resolver = StreamResolver::default();
        let high_key = ("vid".to_string(), AudioQuality::High);
        let normal_key = ("vid".to_string(), AudioQuality::Normal);
        resolver
            .prefetched
            .lock()
            .unwrap()
            .insert(high_key.clone(), test_resolved("vid", 160_000));
        resolver
            .prefetched
            .lock()
            .unwrap()
            .insert(normal_key.clone(), test_resolved("vid", 64_000));

        let taken = resolver.take_prefetched(&high_key).expect("high quality cache");
        assert_eq!(taken.bitrate, 160_000);
        assert!(resolver.prefetched.lock().unwrap().contains_key(&normal_key));
    }

    #[test]
    fn in_flight_guard_removes_entry_on_drop() {
        let resolver = StreamResolver::default();
        let key = ("vid".to_string(), AudioQuality::High);
        let (tx, _) = watch::channel(());
        resolver.in_flight.lock().unwrap().insert(key.clone(), tx);
        {
            let _guard = InFlightGuard {
                resolver: resolver.clone(),
                key: key.clone(),
            };
            assert!(resolver.in_flight.lock().unwrap().contains_key(&key));
        }
        assert!(!resolver.in_flight.lock().unwrap().contains_key(&key));
    }
}
