use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusty_ytdl::{Video, VideoFormat, VideoOptions, VideoQuality, VideoSearchOptions, choose_format};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::state::AudioQuality;

/// Pre-fetch next track's stream URL when remaining playback time is <= 15 seconds.
pub const PREFETCH_LEAD_TIME: Duration = Duration::from_secs(15);

/// Conservative TTL for YouTube stream URLs (YouTube URLs typically expire after ~6 hours).
const STREAM_URL_TTL: Duration = Duration::from_secs(5 * 3600);

/// Target bitrate for Normal quality (128 kbps).
const NORMAL_TARGET_BITRATE: u64 = 128_000;

/// Target bitrate ceiling for High quality Opus (160 kbps preferred, or highest available).
const HIGH_PREFERRED_BITRATE: u64 = 160_000;

/// Resolved direct audio stream metadata returned by [`StreamResolver`].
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
    prefetched: Arc<Mutex<Option<ResolvedStream>>>,
    in_flight: Arc<Mutex<Option<String>>>,
    prefetch_notify: Arc<Notify>,
}

impl StreamResolver {
    /// Creates a new [`StreamResolver`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves a direct audio stream URL for `video_id`, returning a pre-fetched
    /// entry if one is already cached and unexpired, or awaiting an in-flight
    /// prefetch for the same `video_id` instead of spawning a duplicate `yt-dlp` process.
    pub async fn resolve(&self, video_id: &str, quality: AudioQuality) -> Result<ResolvedStream> {
        if let Some(cached) = self.take_prefetched(video_id) {
            debug!("Using T-15s pre-fetched stream URL for {video_id}");
            return Ok(cached);
        }

        loop {
            let notified = self.prefetch_notify.notified();
            let waiting_on_same = self
                .in_flight
                .lock()
                .ok()
                .is_some_and(|g| g.as_deref() == Some(video_id));
            if !waiting_on_same {
                break;
            }
            debug!("Awaiting in-flight pre-fetch for {video_id}");
            notified.await;
            if let Some(cached) = self.take_prefetched(video_id) {
                debug!("Using completed in-flight pre-fetch for {video_id}");
                return Ok(cached);
            }
        }

        self.resolve_uncached(video_id, quality).await
    }

    /// Forces a fresh stream URL resolution for `video_id` (used on HTTP 403/410 re-resolve).
    /// Tries `yt-dlp` first (stays current with YouTube player JS) and falls back to `rusty_ytdl`.
    pub async fn resolve_uncached(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        self.invalidate_prefetch(video_id);

        match resolve_via_ytdlp(video_id, quality).await {
            Ok(stream) => Ok(stream),
            Err(primary_err) => {
                warn!("yt-dlp failed for {video_id} ({primary_err}); trying rusty_ytdl fallback");
                match self.resolve_via_rusty_ytdl(video_id, quality).await {
                    Ok(stream) => Ok(stream),
                    Err(fallback_err) => {
                        warn!("rusty_ytdl fallback also failed for {video_id}: {fallback_err}");
                        Err(anyhow::anyhow!(
                            "Failed to resolve stream for {video_id}: yt-dlp=({primary_err}); rusty_ytdl=({fallback_err})"
                        ))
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

        if let Ok(guard) = self.prefetched.lock() {
            if let Some(existing) = guard.as_ref() {
                if existing.video_id == video_id && !existing.is_expired() {
                    return;
                }
            }
        }

        {
            let Ok(mut in_flight) = self.in_flight.lock() else {
                return;
            };
            if in_flight.as_deref() == Some(video_id) {
                return;
            }
            *in_flight = Some(video_id.to_string());
        }

        let resolver = self.clone();
        let target_id = video_id.to_string();
        handle.spawn(async move {
            debug!("Pre-fetching stream URL for {target_id}");
            match resolver.resolve_uncached(&target_id, quality).await {
                Ok(stream) => {
                    if let Ok(mut guard) = resolver.prefetched.lock() {
                        *guard = Some(stream);
                    }
                }
                Err(err) => {
                    warn!("Pre-fetch failed for {target_id}: {err}");
                }
            }
            if let Ok(mut in_flight) = resolver.in_flight.lock() {
                if in_flight.as_deref() == Some(target_id.as_str()) {
                    *in_flight = None;
                }
            }
            resolver.prefetch_notify.notify_waiters();
        });
    }

    /// Clears any cached pre-fetched stream for `video_id`.
    pub fn invalidate_prefetch(&self, video_id: &str) {
        if let Ok(mut guard) = self.prefetched.lock() {
            if guard.as_ref().is_some_and(|s| s.video_id == video_id) {
                *guard = None;
            }
        }
    }

    fn take_prefetched(&self, video_id: &str) -> Option<ResolvedStream> {
        let mut guard = self.prefetched.lock().ok()?;
        let matches = guard
            .as_ref()
            .is_some_and(|s| s.video_id == video_id && !s.is_expired());
        if matches {
            guard.take()
        } else {
            None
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

fn pick_by_quality<'a>(candidates: &[&'a VideoFormat], quality: AudioQuality) -> Option<&'a VideoFormat> {
    if candidates.is_empty() {
        return None;
    }

    let bitrate_of = |f: &&VideoFormat| f.average_bitrate.unwrap_or(f.bitrate);

    match quality {
        AudioQuality::High => {
            // Prefer streams in the 128-160 kbps sweet spot, otherwise highest available.
            candidates
                .iter()
                .copied()
                .filter(|f| {
                    let br = bitrate_of(f);
                    (NORMAL_TARGET_BITRATE..=HIGH_PREFERRED_BITRATE).contains(&br)
                })
                .max_by_key(bitrate_of)
                .or_else(|| candidates.iter().copied().max_by_key(bitrate_of))
        }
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

/// Locates an executable on `PATH`, or in WinGet's Links/Packages directories on Windows.
fn find_executable(exe_name: &str, winget_package_prefix: &str) -> std::path::PathBuf {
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
async fn resolve_via_ytdlp(video_id: &str, quality: AudioQuality) -> Result<ResolvedStream> {
    let video_id = video_id.to_string();
    tokio::task::spawn_blocking(move || {
        use std::process::Command;

        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let format_selector = match quality {
            AudioQuality::High => "bestaudio[ext=m4a][protocol=https]/140[protocol=https]/bestaudio[acodec^=mp4a][protocol=https]/bestaudio[protocol=https]",
            AudioQuality::Normal => "140[protocol=https]/bestaudio[ext=m4a][abr<=140][protocol=https]/bestaudio[ext=m4a][protocol=https]/bestaudio[protocol=https]",
        };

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

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("yt-dlp exited with {}: {}", output.status, stderr.trim());
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("yt-dlp returned empty output"))?;

        let mut parts = line.splitn(6, '\t');
        let protocol = parts.next().unwrap_or("").trim();
        let ext = parts.next().unwrap_or("m4a").trim();
        let abr_kbps = parts.next().unwrap_or("").trim().parse::<f64>().ok();
        let content_length = parts.next().unwrap_or("").trim().parse::<u64>().ok();
        let headers_json = parts.next().unwrap_or("").trim();
        let url = parts.next().unwrap_or("").trim();

        let http_headers = parse_flat_json_headers(headers_json);

        if !is_direct_stream_url(url) {
            anyhow::bail!("yt-dlp returned an invalid or manifest URL (len={})", url.len());
        }

        let format_hint = if ext.eq_ignore_ascii_case("webm") {
            "webm".to_string()
        } else {
            "m4a".to_string()
        };
        let bitrate = abr_kbps.map(|k| (k * 1000.0) as u64).unwrap_or(0);

        info!(
            "Resolved {video_id} via yt-dlp ({}): hint={format_hint}, bitrate={bitrate}, content_length={content_length:?}, headers={}",
            ytdlp_path.display(),
            http_headers.len()
        );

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
        let allowed = key.eq_ignore_ascii_case("user-agent")
            || key.eq_ignore_ascii_case("referer")
            || key.eq_ignore_ascii_case("origin");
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
    fn parse_flat_json_headers_extracts_ytdlp_headers() {
        let raw = r#"{"User-Agent": "Mozilla/5.0 (Windows NT 10.0)", "Referer": "https://music.youtube.com/", "Origin": "https://music.youtube.com", "Accept": "text/html,*/*;q=0.8", "Accept-Language": "en-US,en;q=0.9", "Range": "bytes=0-1", "Host": "example.com", "Sec-Fetch-Mode": "navigate"}"#;
        let parsed = parse_flat_json_headers(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], ("User-Agent".to_string(), "Mozilla/5.0 (Windows NT 10.0)".to_string()));
        assert_eq!(parsed[1], ("Referer".to_string(), "https://music.youtube.com/".to_string()));
        assert_eq!(parsed[2], ("Origin".to_string(), "https://music.youtube.com".to_string()));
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
}
