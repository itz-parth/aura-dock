use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reqwest::Client as ReqwestClient;
use rusty_ytdl::{Video, VideoFormat, VideoOptions, VideoQuality, VideoSearchOptions, choose_format};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::state::AudioQuality;

/** Pre-fetch next track's stream URL when remaining playback time is <= 15 seconds. */
pub const PREFETCH_LEAD_TIME: Duration = Duration::from_secs(15);

/** Conservative TTL for YouTube stream URLs (YouTube URLs typically expire after ~6 hours). */
const STREAM_URL_TTL: Duration = Duration::from_secs(5 * 3600);

/** Target bitrate for Normal quality (128 kbps). */
const NORMAL_TARGET_BITRATE: u64 = 128_000;

/** Target bitrate for High quality (160 kbps preferred). */
const HIGH_PREFERRED_BITRATE: u64 = 160_000;

/** Upper bound of the preferred High quality bitrate window. */
const HIGH_MAX_BITRATE: u64 = 192_000;

/** Metadata for an InnerTube player client (used for both requests and stream headers). */
#[derive(Clone, Copy, Debug)]
struct InnerTubeClient {
    client_name: &'static str,
    client_version: &'static str,
    header_client_name: &'static str,
    user_agent: &'static str,
}

impl InnerTubeClient {
    const ANDROID_VR: Self = Self {
        client_name: "ANDROID_VR",
        client_version: "1.60.19",
        header_client_name: "28",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
    };

    const IOS: Self = Self {
        client_name: "IOS",
        client_version: "7.33",
        header_client_name: "5",
        user_agent: "com.apple.iphoneos.music/7.33 (iPhone; CPU OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1",
    };

    fn http_headers(&self) -> Vec<(String, String)> {
        vec![
            ("User-Agent".to_string(), self.user_agent.to_string()),
            (
                "X-YouTube-Client-Name".to_string(),
                self.header_client_name.to_string(),
            ),
            (
                "X-YouTube-Client-Version".to_string(),
                self.client_version.to_string(),
            ),
        ]
    }
}

/// A playable audio candidate extracted from InnerTube `adaptiveFormats`.
#[derive(Clone, Debug)]
struct InnertubeCandidate {
    url: String,
    format_hint: String,
    bitrate: u64,
    content_length: Option<u64>,
}

fn parse_content_length(value: &Value) -> Option<u64> {
    match value {
        Value::String(s) => s.trim().parse::<u64>().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// Returns a concise, user-actionable error when an InnerTube `/player` response reports a
/// non-OK `playabilityStatus` (for example `LOGIN_REQUIRED` or `ERROR`).
fn innertube_playability_error(json: &Value) -> Option<String> {
    let status_obj = json.get("playabilityStatus")?;
    let status = status_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    if status == "OK" {
        return None;
    }
    let reason = status_obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("no reason provided");
    Some(format!("InnerTube playabilityStatus={status}: {reason}"))
}

/** Resolved direct audio stream metadata returned by [`StreamResolver`]. */
#[derive(Clone, Debug)]
pub struct ResolvedStream {
    pub video_id: String,
    pub url: String,
    /// Container extension hint for Symphonia (`"webm"` or `"m4a"`).
    pub format_hint: String,
    /// Original format metadata reported by the resolver.
    pub protocol: String,
    pub ext: String,
    pub content_length: Option<u64>,
    #[allow(dead_code)]
    pub bitrate: u64,
    /// HTTP headers returned by `yt-dlp` (e.g. `User-Agent`) needed to avoid CDN HTTP 403s.
    pub http_headers: Vec<(String, String)>,
    pub resolved_at: Instant,
}

impl ResolvedStream {
    /// Returns `true` if the resolved URL has exceeded its conservative TTL.
    pub fn is_expired(&self) -> bool {
        self.resolved_at.elapsed() >= STREAM_URL_TTL
    }
}

/// Just-in-time stream URL resolver with M4A/AAC preference (native Symphonia support),
/// Opus/WebM fallback, and T-15s background pre-fetching.
#[derive(Clone, Default)]
pub struct StreamResolver {
    client: ReqwestClient,
    prefetched: Arc<Mutex<HashMap<String, ResolvedStream>>>,
    in_flight: Arc<Mutex<HashMap<String, watch::Sender<()>>>>,
}

impl StreamResolver {
    /// Creates a new [`StreamResolver`] with a shared `reqwest` HTTP client.
    pub fn new(client: ReqwestClient) -> Self {
        Self {
            client,
            ..Default::default()
        }
    }

    /// Resolves a direct audio stream URL for `video_id`, returning a pre-fetched
    /// entry if one is already cached and unexpired, or awaiting an in-flight
    /// prefetch for the same `video_id` instead of spawning a duplicate `yt-dlp` process.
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
                flights.as_ref().and_then(|f| f.get(video_id).map(|tx| tx.subscribe()))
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

    /// Sends a POST to the YouTube InnerTube `/player` endpoint to resolve a direct
    /// audio stream URL purely in Rust (no `yt-dlp.exe`, no `deno.exe`).
    /// Parses `streamingData.adaptiveFormats` directly from the JSON response,
    /// preferring audio/mp4 (M4A/AAC) then audio/webm (Opus), skipping
    /// signatureCipher/cipher and rejecting .m3u8 / manifest.googlevideo.com URLs.
    /// Retries once with the IOS client context if the ANDROID_VR request yields no result.
    async fn resolve_via_innertube(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        let body_av = serde_json::json!({
            "videoId": video_id,
            "context": {
                "client": {
                    "clientName": "ANDROID_VR",
                    "clientVersion": "1.60.19",
                    "deviceMake": "Oculus",
                    "deviceModel": "Quest 3",
                    "osName": "Android",
                    "osVersion": "12L",
                    "androidSdkVersion": 32,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "contentCheckOk": true,
            "racyCheckOk": true
        });

        let body_ios = serde_json::json!({
            "videoId": video_id,
            "context": {
                "client": {
                    "clientName": "IOS",
                    "clientVersion": "7.33",
                    "deviceMake": "iPhone",
                    "deviceModel": "iPhone",
                    "osName": "iOS",
                    "osVersion": "17_0",
                    "androidSdkVersion": 0,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "contentCheckOk": true,
            "racyCheckOk": true
        });

        // Attempt 1: ANDROID_VR (single POST, bind response, check status, parse JSON).
        let av_client = InnerTubeClient::ANDROID_VR;
        let response_av = self
            .client
            .post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
            .header("Content-Type", "application/json")
            .header("User-Agent", av_client.user_agent)
            .header("X-YouTube-Client-Name", av_client.header_client_name)
            .header("X-YouTube-Client-Version", av_client.client_version)
            .body(body_av.to_string())
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .context("InnerTube player ANDROID_VR request timed out or failed")?;

        let status_av = response_av.status();

        if status_av.is_success() {
            let json_av = response_av
                .json::<Value>()
                .await
                .context("Failed to parse InnerTube player JSON")?;
            return self
                .parse_innertube_formats(json_av, video_id, quality, &av_client)
                .await;
        }

        // ANDROID_VR failed; try IOS fallback (attempt 2).
        let ios_client = InnerTubeClient::IOS;
        let response_ios = self
            .client
            .post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
            .header("Content-Type", "application/json")
            .header("User-Agent", ios_client.user_agent)
            .header("X-YouTube-Client-Name", ios_client.header_client_name)
            .header("X-YouTube-Client-Version", ios_client.client_version)
            .body(body_ios.to_string())
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .context("InnerTube player IOS request timed out or failed")?;

        let status_ios = response_ios.status();

        if status_ios.is_success() {
            let json_ios = response_ios
                .json::<Value>()
                .await
                .context("Failed to parse InnerTube player JSON")?;
            return self
                .parse_innertube_formats(json_ios, video_id, quality, &ios_client)
                .await;
        }

        // Both attempts failed
        warn!(
            "InnerTube ANDROID_VR returned {} and IOS returned {} for {}",
            status_av, status_ios, video_id
        );
        Err(anyhow::anyhow!(
            "InnerTube player both ANDROID_VR and IOS failed for {}",
            video_id
        ))
    }

    /// Shared format-parsing logic for InnerTube JSON responses.
    async fn parse_innertube_formats(
        &self,
        json: Value,
        video_id: &str,
        quality: AudioQuality,
        client: &InnerTubeClient,
    ) -> Result<ResolvedStream> {
        let started = Instant::now();

        // A non-OK playability status (e.g. LOGIN_REQUIRED, age/region restriction, or
        // bot check) means no playable formats will be present. Return immediately with
        // the exact reason so the caller can fall through to yt-dlp.
        if let Some(err) = innertube_playability_error(&json) {
            warn!("{err}");
            return Err(anyhow::anyhow!(err));
        }

        // Collect all valid audio candidates from adaptiveFormats.
        let mut candidates: Vec<InnertubeCandidate> = Vec::new();

        if let Some(formats) = json
            .get("streamingData")
            .and_then(|s| s.get("adaptiveFormats"))
            .and_then(|a| a.as_array())
        {
            for fmt_val in formats {
                let Some(fmt) = fmt_val.as_object() else {
                    continue;
                };

                // Skip formats protected by signatureCipher / cipher keys.
                if fmt.contains_key("signatureCipher") || fmt.contains_key("cipher") {
                    continue;
                }

                let url = fmt.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let lower = url.to_ascii_lowercase();

                // Reject manifest / HLS URLs and non-HTTP(S) URLs.
                if lower.contains(".m3u8") || lower.contains("manifest.googlevideo.com") {
                    continue;
                }
                if !lower.starts_with("http://") && !lower.starts_with("https://") {
                    continue;
                }

                // Accept audio-only formats; reject progressive video muxes.
                let mime_lower = fmt
                    .get("mimeType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !mime_lower.starts_with("audio/") {
                    continue;
                }

                let is_mp4 = mime_lower.contains("mp4") || mime_lower.contains("m4a");
                let is_webm = mime_lower.contains("webm");
                if !is_mp4 && !is_webm {
                    continue;
                }
                let format_hint = if is_mp4 { "m4a" } else { "webm" }.to_string();

                let bitrate = fmt
                    .get("averageBitrate")
                    .or_else(|| fmt.get("bitrate"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                let content_length = fmt.get("contentLength").and_then(parse_content_length);

                candidates.push(InnertubeCandidate {
                    url: url.to_string(),
                    format_hint,
                    bitrate,
                    content_length,
                });
            }
        }

        // Select the best candidate using the shared quality bitrate logic.
        let selected = Self::select_innertube_by_quality(&candidates, quality).ok_or_else(|| {
            anyhow::anyhow!("No playable audio format found in InnerTube response for {video_id}")
        })?;

        let InnertubeCandidate {
            url,
            format_hint,
            bitrate,
            content_length,
        } = selected;

        let ext = if format_hint == "m4a" {
            "m4a".to_string()
        } else {
            "webm".to_string()
        };

        let content_length = content_length.or_else(|| {
            json.get("streamingData")
                .and_then(|s| s.get("contentLength"))
                .and_then(parse_content_length)
        });

        let protocol = "https".to_string();

        info!(
            "Resolved {video_id} via InnerTube ({}) in {:?}: hint={format_hint}, bitrate={bitrate}, content_length={content_length:?}",
            client.client_name,
            started.elapsed(),
            format_hint = format_hint,
            bitrate = bitrate,
            content_length = content_length
        );

        Ok(ResolvedStream {
            video_id: video_id.to_string(),
            url,
            format_hint: format_hint.clone(),
            protocol,
            ext,
            content_length,
            bitrate,
            http_headers: client.http_headers(),
            resolved_at: Instant::now(),
        })
    }

    /// Selects the best InnerTube audio candidate using the shared quality logic:
    /// - High: closest to 160 kbps within the 128–192 kbps window, else highest overall.
    /// - Normal: bitrate closest to 128 kbps (min abs_diff).
    fn select_innertube_by_quality(
        candidates: &[InnertubeCandidate],
        quality: AudioQuality,
    ) -> Option<InnertubeCandidate> {
        if candidates.is_empty() {
            return None;
        }

        match quality {
            AudioQuality::High => candidates
                .iter()
                .filter(|c| (NORMAL_TARGET_BITRATE..=HIGH_MAX_BITRATE).contains(&c.bitrate))
                .min_by_key(|c| c.bitrate.abs_diff(HIGH_PREFERRED_BITRATE))
                .or_else(|| candidates.iter().max_by_key(|c| c.bitrate))
                .cloned(),
            AudioQuality::Normal => candidates
                .iter()
                .min_by_key(|c| c.bitrate.abs_diff(NORMAL_TARGET_BITRATE))
                .cloned(),
        }
    }

    /// Forces a fresh stream URL resolution for `video_id` (used on HTTP 403/410 re-resolve).
    /// Tries InnerTube fast-path first, then `yt-dlp`, then `rusty_ytdl`.
    pub async fn resolve_uncached(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        let started = Instant::now();
        self.invalidate_prefetch(video_id);

        // 1) Try InnerTube fast-path (no yt-dlp/deno cold start).
        match self.resolve_via_innertube(video_id, quality).await {
            Ok(stream) => {
                info!(resolve_ms = started.elapsed().as_millis() as u64, backend = "innertube", "Stream resolved");
                Ok(stream)
            }
            Err(primary_err) => {
                warn!("InnerTube fast-path failed for {video_id} ({primary_err}); trying yt-dlp fallback");
                // 2) Try yt-dlp fallback.
                match resolve_via_ytdlp(video_id, quality).await {
                    Ok(stream) => {
                        info!(resolve_ms = started.elapsed().as_millis() as u64, backend = "yt-dlp", "Stream resolved");
                        Ok(stream)
                    }
                    Err(yt_dlp_err) => {
                        warn!(
                            "yt-dlp failed for {video_id} ({}); trying rusty_ytdl fallback",
                            yt_dlp_err
                        );
                        // 3) Try rusty_ytdl fallback.
                        match self.resolve_via_rusty_ytdl(video_id, quality).await {
                            Ok(stream) => {
                                info!(resolve_ms = started.elapsed().as_millis() as u64, backend = "rusty_ytdl", "Stream resolved");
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

    async fn resolve_via_rusty_ytdl(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let video = Video::new(&watch_url)
            .with_context(|| format!("Failed to construct Video for {video_id}"))?;

        let info = video
            .get_info()
            .await
            .with_context(|| format!("Failed to fetch stream info for {video_id}"))?;

        let (selected, format_hint) = select_best_audio_format(&info.formats, quality)
            .ok_or_else(|| {
                warn!(
                    "No playable audio stream with valid HTTP URL for {video_id} ({} total formats returned by rusty_ytdl)",
                    info.formats.len()
                );
                anyhow::anyhow!(
                    "No playable audio stream found for {video_id} ({} formats, none had a valid stream URL)",
                    info.formats.len()
                )
            })?;

        if !selected.url.starts_with("http://") && !selected.url.starts_with("https://") {
            warn!(
                "Resolved URL for {video_id} is invalid (len={}, starts_with={:?})",
                selected.url.len(),
                selected.url.chars().take(16).collect::<String>()
            );
            anyhow::bail!("Resolved stream URL for {video_id} is not a valid HTTP(S) URL");
        }

        let content_length = selected
            .content_length
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok());
        let bitrate = selected.average_bitrate.unwrap_or(selected.bitrate);

        debug!(
            "Resolved {video_id} via rusty_ytdl: hint={format_hint}, bitrate={bitrate}, content_length={content_length:?}"
        );

        Ok(ResolvedStream {
            video_id: video_id.to_string(),
            url: selected.url.clone(),
            format_hint,
            protocol: if selected.url.starts_with("https://") { "https" } else { "http" }.to_string(),
            ext: selected.mime_type.container.clone(),
            content_length,
            bitrate,
            http_headers: Vec::new(),
            resolved_at: Instant::now(),
        })
    }

    /// Checks whether `position` is within `PREFETCH_LEAD_TIME` (15s) of `duration`,
    /// and if so spawns a background task to pre-resolve `next_video_id`.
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

    /// Immediately spawns a background task to pre-resolve `video_id` unless it is
    /// already cached and unexpired (or currently in flight).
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
                || cache.get(video_id).is_some_and(|stream| !stream.is_expired())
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
                                if let Some(oldest) = cache.iter().min_by_key(|(_, entry)| entry.resolved_at).map(|(id, _)| id.clone()) {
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

    /// Clears any cached pre-fetched stream for `video_id`.
    pub fn invalidate_prefetch(&self, video_id: &str) {
        if let Ok(mut guard) = self.prefetched.lock() {
            guard.remove(video_id);
        }
    }
}

/// Returns `true` when playback is within 15 seconds of `duration` (and `duration > 0`).
pub fn should_prefetch(position: Duration, duration: Duration) -> bool {
    if duration.is_zero() {
        return false;
    }
    position.saturating_add(PREFETCH_LEAD_TIME) >= duration
}

/// Selects the best audio stream, preferring M4A/AAC (decoded natively by Symphonia 0.5)
/// with Opus/WebM fallback.
fn select_best_audio_format(
    formats: &[VideoFormat],
    quality: AudioQuality,
) -> Option<(VideoFormat, String)> {
    let audio_only: Vec<&VideoFormat> = formats
        .iter()
        .filter(|f| f.has_audio && !f.has_video && is_direct_stream_url(&f.url))
        .collect();

    let m4a_aac: Vec<&VideoFormat> = audio_only
        .iter()
        .copied()
        .filter(|f| is_m4a_aac(f))
        .collect();

    if let Some(best) = pick_by_quality(&m4a_aac, quality) {
        return Some((best.clone(), "m4a".to_string()));
    }

    let opus_webm: Vec<&VideoFormat> = audio_only
        .iter()
        .copied()
        .filter(|f| is_opus_webm(f))
        .collect();

    if let Some(best) = pick_by_quality(&opus_webm, quality) {
        return Some((best.clone(), "webm".to_string()));
    }

    if let Some(best) = pick_by_quality(&audio_only, quality) {
        let hint = infer_format_hint(best);
        return Some((best.clone(), hint));
    }

    // Last resort: delegate to rusty_ytdl's choose_format.
    let opts = VideoOptions {
        quality: match quality {
            AudioQuality::High => VideoQuality::HighestAudio,
            AudioQuality::Normal => VideoQuality::LowestAudio,
        },
        filter: VideoSearchOptions::Audio,
        ..Default::default()
    };
    choose_format(formats, &opts)
        .ok()
        .filter(|fmt| is_direct_stream_url(&fmt.url))
        .map(|fmt| {
            let hint = infer_format_hint(&fmt);
            (fmt, hint)
        })
}

/// Prefers streams closest to 160 kbps within 128-192 kbps for High (else highest
/// available), and closest to 128 kbps for Normal.
fn pick_by_quality<'a>(candidates: &[&'a VideoFormat], quality: AudioQuality) -> Option<&'a VideoFormat> {
    if candidates.is_empty() {
        return None;
    }

    let bitrate_of = |f: &&VideoFormat| f.average_bitrate.unwrap_or(f.bitrate);

    match quality {
        AudioQuality::High => candidates
            .iter()
            .copied()
            .filter(|f| {
                let br = bitrate_of(f);
                (NORMAL_TARGET_BITRATE..=HIGH_MAX_BITRATE).contains(&br)
            })
            .min_by_key(|f| bitrate_of(f).abs_diff(HIGH_PREFERRED_BITRATE))
            .or_else(|| candidates.iter().copied().max_by_key(bitrate_of)),
        AudioQuality::Normal => candidates
            .iter()
            .copied()
            .min_by_key(|f| bitrate_of(f).abs_diff(NORMAL_TARGET_BITRATE)),
    }
}

fn is_opus_webm(fmt: &VideoFormat) -> bool {
    let container = fmt.mime_type.container.to_ascii_lowercase();
    let has_opus = fmt
        .mime_type
        .codecs
        .iter()
        .any(|c| c.to_ascii_lowercase().contains("opus"));
    container.contains("webm") || has_opus
}

fn is_m4a_aac(fmt: &VideoFormat) -> bool {
    let container = fmt.mime_type.container.to_ascii_lowercase();
    let has_aac = fmt
        .mime_type
        .codecs
        .iter()
        .any(|c| c.to_ascii_lowercase().contains("mp4a"));
    container.contains("mp4") || container.contains("m4a") || has_aac
}

fn infer_format_hint(fmt: &VideoFormat) -> String {
    if is_opus_webm(fmt) {
        "webm".to_string()
    } else {
        "m4a".to_string()
    }
}

fn is_direct_stream_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !lower.contains(".m3u8")
        && !lower.contains("manifest.googlevideo.com")
}

/// Format selector shared by URL resolution and the `yt-dlp -o -` stdout fallback.
pub(crate) fn ytdlp_audio_format_selector(quality: AudioQuality) -> &'static str {
    match quality {
        AudioQuality::High => "bestaudio[ext=m4a][protocol=https]/bestaudio[protocol=https]/bestaudio[protocol!=m3u8_native][protocol!=m3u8]",
        AudioQuality::Normal => "bestaudio[ext=m4a][abr<=140][protocol=https]/bestaudio[abr<=140][protocol=https]/bestaudio[protocol=https]/bestaudio[protocol!=m3u8_native][protocol!=m3u8]",
    }
}

/// Locates an executable on `PATH`, or in WinGet's Links/Packages directories on Windows.
pub(crate) fn find_executable(exe_name: &str, winget_package_prefix: &str) -> std::path::PathBuf {
    use std::path::PathBuf;

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let winget_root = PathBuf::from(local_app_data).join("Microsoft").join("WinGet");
        let link_candidate = winget_root.join("Links").join(exe_name);
        if link_candidate.is_file() {
            return link_candidate;
        }
        let pkgs_dir = winget_root.join("Packages");
        if let Ok(entries) = std::fs::read_dir(&pkgs_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name
                    .to_string_lossy()
                    .starts_with(winget_package_prefix)
                {
                    let candidate = entry.path().join(exe_name);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
    }

    PathBuf::from(exe_name)
}

/// Resolves a direct audio stream URL using `yt-dlp` (checking PATH and WinGet install dirs,
/// and hiding the console window on Windows).
pub(crate) async fn resolve_via_ytdlp(video_id: &str, quality: AudioQuality) -> Result<ResolvedStream> {
    let video_id = video_id.to_string();
    tokio::task::spawn_blocking(move || {
        use std::process::Command;

        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let format_selector = ytdlp_audio_format_selector(quality);

        let ytdlp_path = find_executable("yt-dlp.exe", "yt-dlp.yt-dlp");
        let deno_path = find_executable("deno.exe", "DenoLand.Deno");

        let mut cmd = Command::new(&ytdlp_path);
        cmd.args([
            "--no-config",
            "--skip-download",
            "-f",
            format_selector,
            "--no-playlist",
            "--no-warnings",
            "--print",
            "%(protocol)s\t%(ext)s\t%(abr)s\t%(filesize)s\t%(http_headers)j\t%(url)s",
            &watch_url,
        ]);

        // Ensure Deno's directory is visible to yt-dlp even if the parent process has a stale PATH.
        if deno_path.is_file() {
            if let Some(deno_dir) = deno_path.parent() {
                let mut paths: Vec<std::path::PathBuf> = std::env::var_os("PATH")
                    .map(|p| std::env::split_paths(&p).collect())
                    .unwrap_or_default();
                let deno_dir_buf = deno_dir.to_path_buf();
                if !paths.contains(&deno_dir_buf) {
                    paths.insert(0, deno_dir_buf);
                    if let Ok(joined) = std::env::join_paths(paths) {
                        cmd.env("PATH", joined);
                    }
                }
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let output = cmd.output().with_context(|| {
            format!(
                "Failed to launch yt-dlp at '{}' (is it installed?)",
                ytdlp_path.display()
            )
        })?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr_last_line = last_non_empty_line(&stderr);
        let stderr_suffix = || {
            stderr_last_line
                .map(|line| format!(" (stderr: {line})"))
                .unwrap_or_default()
        };

        if !output.status.success() {
            let detail = stderr_last_line.unwrap_or("no stderr output");
            anyhow::bail!("yt-dlp exited with {}: {detail}", output.status);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("yt-dlp returned empty output{}", stderr_suffix()))?;

        let mut parts = line.splitn(6, '\t');
        let protocol = parts.next().unwrap_or("").trim();
        let ext = parts.next().unwrap_or("m4a").trim();
        let abr_kbps = parts.next().unwrap_or("").trim().parse::<f64>().ok();
        let content_length = parts.next().unwrap_or("").trim().parse::<u64>().ok();
        let headers_json = parts.next().unwrap_or("").trim();
        let url = parts.next().unwrap_or("").trim();

        let http_headers = parse_flat_json_headers(headers_json);

        if !is_direct_stream_url(url) {
            anyhow::bail!(
                "yt-dlp returned an invalid or manifest URL (len={}){}",
                url.len(),
                stderr_suffix()
            );
        }

        let format_hint = if ext.eq_ignore_ascii_case("webm") {
            "webm".to_string()
        } else {
            "m4a".to_string()
        };
        let bitrate = abr_kbps.map(|k| (k * 1000.0) as u64).unwrap_or(0);

        let header_names: Vec<&str> = http_headers.iter().map(|(k, _)| k.as_str()).collect();
        info!(
            "Resolved {video_id} via yt-dlp ({}): hint={format_hint}, bitrate={bitrate}, content_length={content_length:?}, headers={}",
            ytdlp_path.display(),
            http_headers.len()
        );
        debug!("yt-dlp stream headers forwarded: {header_names:?}");

        Ok(ResolvedStream {
            video_id,
            url: url.to_string(),
            format_hint,
            protocol: protocol.to_string(),
            ext: ext.to_string(),
            content_length,
            bitrate,
            http_headers,
            resolved_at: Instant::now(),
        })
    })
    .await
    .context("yt-dlp blocking task panicked")?
}

/// Returns the last non-empty, trimmed line of process output (e.g. yt-dlp `stderr`).
fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
}

/// Parses a flat JSON string object (such as `yt-dlp`'s `%(http_headers)j` output) into
/// `(name, value)` HTTP header pairs, forwarding only `User-Agent`, `Referer`, and `Origin`.
fn parse_flat_json_headers(json: &str) -> Vec<(String, String)> {
    let inner = json
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or("");
    if inner.trim().is_empty() {
        return Vec::new();
    }

    let mut headers = Vec::new();
    let mut chars = inner.chars().peekable();

    let parse_str = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| -> Option<String> {
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == ',' {
                chars.next();
            } else {
                break;
            }
        }
        if chars.next()? != '"' {
            return None;
        }
        let mut out = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next()? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                },
                other => out.push(other),
            }
        }
        None
    };

    while let Some(key) = parse_str(&mut chars) {
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == ':' {
                chars.next();
            } else {
                break;
            }
        }
        let Some(value) = parse_str(&mut chars) else {
            break;
        };
        let lower_key = key.to_ascii_lowercase();
        let allowed = matches!(
            lower_key.as_str(),
            "user-agent"
                | "accept"
                | "accept-language"
                | "referer"
                | "origin"
                | "sec-fetch-mode"
                | "sec-fetch-site"
                | "sec-fetch-dest"
        );
        if allowed && !value.is_empty() {
            headers.push((key, value));
        }
    }

    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_manifest_urls() {
        assert!(is_direct_stream_url("https://example.com/audio?itag=140"));
        assert!(!is_direct_stream_url("https://example.com/audio.M3U8?x=1"));
        assert!(!is_direct_stream_url("https://manifest.googlevideo.com/path"));
        assert!(!is_direct_stream_url("file:///audio.m4a"));
    }

    #[test]
    fn last_non_empty_line_skips_trailing_blank_lines() {
        assert_eq!(
            last_non_empty_line("line one\nERROR: Sign in to confirm you're not a bot\n \r\n\n"),
            Some("ERROR: Sign in to confirm you're not a bot")
        );
        assert_eq!(last_non_empty_line("single line"), Some("single line"));
        assert_eq!(last_non_empty_line(" \n\t\r\n"), None);
        assert_eq!(last_non_empty_line(""), None);
    }

    #[test]
    fn playability_status_error_formats_status_and_reason() {
        let json = serde_json::json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "Sign in to confirm you're not a bot"
            }
        });
        assert_eq!(
            innertube_playability_error(&json).as_deref(),
            Some("InnerTube playabilityStatus=LOGIN_REQUIRED: Sign in to confirm you're not a bot")
        );

        let ok = serde_json::json!({ "playabilityStatus": { "status": "OK" } });
        assert_eq!(innertube_playability_error(&ok), None);
    }

    #[tokio::test]
    async fn innertube_playability_status_error_surfaces_reason() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "playabilityStatus": {
                "status": "UNPLAYABLE",
                "reason": "This video is not available in your country"
            },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        let err = result.expect_err("non-OK playabilityStatus must fail");
        let message = err.to_string();
        assert!(message.contains("UNPLAYABLE"), "unexpected error: {message}");
        assert!(
            message.contains("This video is not available in your country"),
            "missing playability reason: {message}"
        );
    }

    #[test]
    fn parse_flat_json_headers_extracts_ytdlp_headers() {
        let raw = r#"{"User-Agent": "Mozilla/5.0 (Windows NT 10.0)", "Referer": "https://music.youtube.com/", "Origin": "https://music.youtube.com", "Accept": "text/html,*/*;q=0.8", "Accept-Language": "en-US,en;q=0.9", "Range": "bytes=0-1", "Host": "example.com", "Sec-Fetch-Mode": "navigate"}"#;
        let parsed = parse_flat_json_headers(raw);
        assert_eq!(parsed.len(), 6);
        assert_eq!(
            parsed[0],
            (
                "User-Agent".to_string(),
                "Mozilla/5.0 (Windows NT 10.0)".to_string()
            )
        );
        assert_eq!(
            parsed[1],
            ("Referer".to_string(), "https://music.youtube.com/".to_string())
        );
        assert_eq!(
            parsed[2],
            ("Origin".to_string(), "https://music.youtube.com".to_string())
        );
        assert_eq!(
            parsed[3],
            ("Accept".to_string(), "text/html,*/*;q=0.8".to_string())
        );
        assert_eq!(
            parsed[4],
            ("Accept-Language".to_string(), "en-US,en;q=0.9".to_string())
        );
        assert_eq!(
            parsed[5],
            ("Sec-Fetch-Mode".to_string(), "navigate".to_string())
        );
    }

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

    fn test_resolver() -> StreamResolver {
        StreamResolver::new(ReqwestClient::new())
    }

    #[tokio::test]
    async fn innertube_prefers_mp4_over_webm() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio.webm",
                        "mimeType": "audio/webm; codecs=opus",
                        "averageBitrate": 160000
                    },
                    {
                        "url": "https://example.com/audio.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.format_hint, "m4a");
        assert_eq!(stream.url, "https://example.com/audio.m4a");
    }

    #[tokio::test]
    async fn innertube_skips_signature_cipher() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_ciphered.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "signatureCipher": "s=abc",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_clean.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_clean.m4a");
    }

    #[tokio::test]
    async fn innertube_skips_cipher_key() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_ciphered.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "cipher": "s=abc",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_clean.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_clean.m4a");
    }

    #[tokio::test]
    async fn innertube_does_not_reject_url_containing_cipher() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_cipher_named.m4a?cipher=1",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap().url,
            "https://example.com/audio_cipher_named.m4a?cipher=1"
        );
    }

    #[tokio::test]
    async fn innertube_rejects_m3u8_and_manifest() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio.m3u8",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://manifest.googlevideo.com/api/manifest",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_valid.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_valid.m4a");
    }

    #[tokio::test]
    async fn innertube_high_quality_prefers_sweet_spot() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_low.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 64000
                    },
                    {
                        "url": "https://example.com/audio_high.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000
                    },
                    {
                        "url": "https://example.com/audio_sweet.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::High, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_sweet.m4a");
    }

    #[tokio::test]
    async fn innertube_normal_quality_prefers_under_128kbps() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_256.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000
                    },
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_64.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 64000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_128.m4a");
    }

    #[tokio::test]
    async fn innertube_no_playable_format_returns_error() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/video.mp4",
                        "mimeType": "video/mp4; codecs=avc1.42E01E",
                        "averageBitrate": 1000000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn innertube_rejects_video_only_mime_types() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/video.mp4",
                        "mimeType": "video/mp4; codecs=avc1.42E01E,mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/video.webm",
                        "mimeType": "video/webm; codecs=vp9,opus",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn innertube_bitrate_falls_back_to_bitrate_field() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_low.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "bitrate": 64000
                    },
                    {
                        "url": "https://example.com/audio_target.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "bitrate": 160000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::High, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_target.m4a");
        assert_eq!(stream.bitrate, 160_000);
    }

    #[tokio::test]
    async fn innertube_content_length_parsed_from_chosen_format() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_high.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000,
                        "contentLength": "999999"
                    },
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000,
                        "contentLength": "123456"
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_128.m4a");
        assert_eq!(stream.content_length, Some(123_456));
    }

    #[tokio::test]
    async fn innertube_content_length_falls_back_to_streaming_data() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "contentLength": "654321",
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.content_length, Some(654_321));
    }

    #[tokio::test]
    async fn innertube_normal_quality_picks_128k_not_lowest() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_32.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 32000
                    },
                    {
                        "url": "https://example.com/audio_192.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 192000
                    },
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().url, "https://example.com/audio_128.m4a");
    }

    #[tokio::test]
    async fn innertube_high_quality_ignores_very_low_bitrate() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_32.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 32000
                    },
                    {
                        "url": "https://example.com/audio_48.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 48000
                    },
                    {
                        "url": "https://example.com/audio_160.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 160000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::High, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().url, "https://example.com/audio_160.m4a");
    }

    #[tokio::test]
    async fn innertube_high_quality_falls_back_to_highest() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_32.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 32000
                    },
                    {
                        "url": "https://example.com/audio_48.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 48000
                    },
                    {
                        "url": "https://example.com/audio_256.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::High, &InnerTubeClient::ANDROID_VR)
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().url, "https://example.com/audio_256.m4a");
    }

    #[tokio::test]
    async fn innertube_ios_client_uses_id_5_and_matching_headers() {
        assert_eq!(InnerTubeClient::IOS.header_client_name, "5");
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(json, "test_video", AudioQuality::Normal, &InnerTubeClient::IOS)
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        let header = |name: &str| {
            stream
                .http_headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(header("X-YouTube-Client-Name"), Some("5"));
        assert_eq!(header("X-YouTube-Client-Version"), Some("7.33"));
        assert!(header("User-Agent").is_some_and(|ua| ua.contains("com.apple.iphoneos.music/7.33")));
    }
}