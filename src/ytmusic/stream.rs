use super::buffer::RingBufferState;
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use symphonia::core::io::MediaSource;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::state::AudioQuality;
use crate::ytmusic::resolver::{
    find_executable, validate_video_id, ytdlp_audio_format_selector, ResolvedStream,
};

pub const BUFFER_CAPACITY: usize = 3 * 1024 * 1024;

pub const CHUNK_SIZE: usize = 512 * 1024;

pub const INITIAL_CHUNK_SIZE: usize = 64 * 1024;

const MAX_CHUNK_RETRIES: usize = 3;
const MAX_RE_RESOLVES: usize = 2;

const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the HTTP client used for streaming media bodies.
///
/// This client intentionally has no total-request timeout: a response body can stay
/// open for a long time while the ring buffer applies backpressure, and a request-wide
/// timeout would abort otherwise healthy playback. `read_timeout` still catches a
/// connection that stops making progress.
pub(crate) fn build_stream_http_client() -> Result<Client> {
    build_stream_http_client_with_read_timeout(STREAM_READ_TIMEOUT)
}

fn build_stream_http_client_with_read_timeout(read_timeout: Duration) -> Result<Client> {
    Client::builder()
        .http1_only()
        .connect_timeout(STREAM_CONNECT_TIMEOUT)
        .read_timeout(read_timeout)
        .build()
        .context("Failed to build streaming HTTP client")
}

pub type ReResolveFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<ResolvedStream>> + Send>> + Send + Sync,
>;

#[derive(Clone, Debug)]
struct YtDlpFallback {
    video_id: String,
    format_selector: String,
}

struct SharedStream {
    state: Mutex<RingBufferState>,
    cv: Condvar,
    seek_notify: Notify,
    space_notify: Notify,
    buffered_bits: Arc<AtomicU32>,
    last_error: Arc<Mutex<Option<String>>>,
    probe: Mutex<ProbeDiagnostics>,
    seeking_enabled: AtomicBool,
}

struct ProbeDiagnostics {
    protocol: String,
    ext: String,
    content_type: Option<String>,
    prefix: Vec<u8>,
}

impl ProbeDiagnostics {
    fn new(stream: &ResolvedStream) -> Self {
        Self {
            protocol: stream.protocol.clone(),
            ext: stream.ext.clone(),
            content_type: None,
            prefix: Vec::new(),
        }
    }
}

impl SharedStream {
    fn sync_buffered_fraction(&self, state: &RingBufferState) {
        let frac = state.compute_buffered_fraction();
        self.buffered_bits.store(frac.to_bits(), Ordering::Relaxed);
    }

    fn is_seekable(&self, state: &RingBufferState) -> bool {
        // Keep the source non-seekable during Symphonia's initial probe. Symphonia's
        // MP4 reader scans every top-level atom to EOF when the source reports seekable,
        // which forces a full-file range traversal before playback can begin.
        self.seeking_enabled.load(Ordering::Acquire)
            && !state.sequential
            && state.total_len.is_some()
    }
}

pub struct HttpRangeMediaSource {
    shared: Arc<SharedStream>,
}

impl HttpRangeMediaSource {
    pub fn new(
        handle: &Handle,
        client: Client,
        video_id: String,
        initial_stream: ResolvedStream,
        re_resolve: Option<ReResolveFn>,
        fallback_quality: Option<AudioQuality>,
    ) -> Self {
        Self::with_capacity(
            handle,
            client,
            video_id,
            initial_stream,
            re_resolve,
            fallback_quality,
            BUFFER_CAPACITY,
        )
    }

    pub fn with_capacity(
        handle: &Handle,
        client: Client,
        video_id: String,
        initial_stream: ResolvedStream,
        re_resolve: Option<ReResolveFn>,
        fallback_quality: Option<AudioQuality>,
        buffer_capacity: usize,
    ) -> Self {
        let fallback = fallback_quality.map(|quality| YtDlpFallback {
            video_id: video_id.clone(),
            format_selector: ytdlp_audio_format_selector(quality).to_string(),
        });
        let shared = Arc::new(SharedStream {
            state: Mutex::new(RingBufferState::new(
                buffer_capacity.max(CHUNK_SIZE),
                initial_stream.content_length,
            )),
            cv: Condvar::new(),
            seek_notify: Notify::new(),
            space_notify: Notify::new(),
            buffered_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            last_error: Arc::new(Mutex::new(None)),
            probe: Mutex::new(ProbeDiagnostics::new(&initial_stream)),
            seeking_enabled: AtomicBool::new(false),
        });

        let fetcher_shared = Arc::clone(&shared);
        handle.spawn(async move {
            run_fetcher(
                fetcher_shared,
                client,
                video_id,
                initial_stream.url,
                initial_stream.http_headers,
                re_resolve,
                fallback,
            )
            .await;
        });

        Self { shared }
    }

    pub fn stats(&self) -> StreamStats {
        StreamStats {
            shared: Arc::clone(&self.shared),
        }
    }
}

#[derive(Clone)]
pub struct StreamStats {
    shared: Arc<SharedStream>,
}

impl StreamStats {
    /// Allow seeks once Symphonia's initial probe has completed without a full-file scan.
    pub fn enable_seeking(&self) {
        self.shared.seeking_enabled.store(true, Ordering::Release);
    }

    pub fn log_probe_failure(&self, error: &dyn std::fmt::Display) {
        if let Ok(probe) = self.shared.probe.lock() {
            warn!(
                protocol = %probe.protocol,
                ext = %probe.ext,
                content_type = ?probe.content_type,
                first_16_bytes = ?probe.prefix,
                "Stream probe failed: {error}"
            );
        }
    }

    pub fn buffered_fraction(&self) -> f32 {
        f32::from_bits(self.shared.buffered_bits.load(Ordering::Relaxed))
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared
            .last_error
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }
}

impl Drop for HttpRangeMediaSource {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.closed = true;
        }
        self.shared.cv.notify_all();
        self.shared.seek_notify.notify_waiters();
        self.shared.space_notify.notify_waiters();
    }
}

impl Read for HttpRangeMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("Stream mutex poisoned"))?;

        loop {
            if state.closed {
                return Ok(0);
            }

            if state.unread_bytes() > 0 {
                let n = state.read_available(buf);
                self.shared.sync_buffered_fraction(&state);
                self.shared.cv.notify_all();
                self.shared.space_notify.notify_waiters();
                return Ok(n);
            }

            if let Some(err) = &state.error {
                return Err(io::Error::other(err.clone()));
            }

            if state.eof {
                return Ok(0);
            }

            state = self
                .shared
                .cv
                .wait(state)
                .map_err(|_| io::Error::other("Stream condvar poisoned"))?;
        }
    }
}

impl Seek for HttpRangeMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| io::Error::other("Stream mutex poisoned"))?;

        if state.sequential {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Seeking is not supported while streaming via the yt-dlp fallback pipe",
            ));
        }

        let target: i64 = match pos {
            SeekFrom::Start(offset) => i64::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Seek offset overflow"))?,
            SeekFrom::Current(delta) => {
                (state.read_offset as i64)
                    .checked_add(delta)
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "Seek offset overflow")
                    })?
            }
            SeekFrom::End(delta) => {
                let total = state.total_len.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Cannot seek from end when stream length is unknown",
                    )
                })?;
                (total as i64).checked_add(delta).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Seek offset overflow")
                })?
            }
        };

        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot seek before byte 0",
            ));
        }

        let target = target as u64;

        if target >= state.buffer_start_offset && target <= state.buffer_end_offset() {
            state.read_offset = target;
            self.shared.sync_buffered_fraction(&state);
            self.shared.cv.notify_all();
            return Ok(target);
        }

        state.generation = state.generation.wrapping_add(1);
        state.head = 0;
        state.len = 0;
        state.buffer_start_offset = target;
        state.read_offset = target;
        state.eof = state.total_len.is_some_and(|total| target >= total);
        state.error = None;
        if let Ok(mut err_guard) = self.shared.last_error.lock() {
            *err_guard = None;
        }
        self.shared.sync_buffered_fraction(&state);

        self.shared.cv.notify_all();
        self.shared.seek_notify.notify_waiters();
        self.shared.space_notify.notify_waiters();

        Ok(target)
    }
}

impl MediaSource for HttpRangeMediaSource {
    fn is_seekable(&self) -> bool {
        self.shared
            .state
            .lock()
            .map(|s| self.shared.is_seekable(&s))
            .unwrap_or(false)
    }

    fn byte_len(&self) -> Option<u64> {
        self.shared
            .state
            .lock()
            .ok()
            .and_then(|s| if s.sequential { None } else { s.total_len })
    }
}

async fn run_fetcher(
    shared: Arc<SharedStream>,
    client: Client,
    video_id: String,
    mut current_url: String,
    mut current_headers: Vec<(String, String)>,
    re_resolve: Option<ReResolveFn>,
    fallback: Option<YtDlpFallback>,
) {
    let mut retries = 0usize;
    let mut re_resolves = 0usize;
    let mut fetch_generation = None;
    let mut initial_fetch = true;

    loop {
        // Register for seek notifications before inspecting state so a seek racing
        // with the state check (especially while parked at EOF) cannot be lost.
        let seek_notified = shared.seek_notify.notified();
        tokio::pin!(seek_notified);
        let _ = seek_notified.as_mut().enable();

        let (fetch_offset, total_len, generation, closed, eof) = {
            let Ok(state) = shared.state.lock() else {
                return;
            };
            (
                state.buffer_end_offset(),
                state.total_len,
                state.generation,
                state.closed,
                state.eof,
            )
        };

        if closed {
            return;
        }

        if fetch_generation != Some(generation) {
            fetch_generation = Some(generation);
            initial_fetch = true;
            retries = 0;
            re_resolves = 0;
        }

        if eof || total_len.is_some_and(|total| fetch_offset >= total) {
            if let Ok(mut state) = shared.state.lock() {
                if state.generation == generation && !state.closed {
                    state.eof = true;
                    shared.cv.notify_all();
                }
            }

            seek_notified.await;
            continue;
        }

        let chunk_size = if initial_fetch {
            INITIAL_CHUNK_SIZE
        } else {
            CHUNK_SIZE
        };
        let chunk_bytes = match total_len {
            Some(total) if total > fetch_offset => {
                (total - fetch_offset).min(chunk_size as u64)
            }
            _ => chunk_size as u64,
        };

        // Wait until the entire response chunk fits in the ring buffer. Consuming the
        // HTTP body only after there is room for all of it avoids holding a response
        // body open under backpressure for tens of seconds.
        if !wait_for_buffer_space(&shared, generation, chunk_bytes as usize).await {
            continue;
        }

        let range_end = fetch_offset + chunk_bytes - 1;
        let fetch_fut = fetch_range_chunk(
            &shared,
            &client,
            &current_url,
            &current_headers,
            fetch_offset..=range_end,
            total_len,
            generation,
        );
        let result = tokio::select! {
            res = fetch_fut => res,
            _ = &mut seek_notified => {
                retries = 0;
                re_resolves = 0;
                continue;
            }
        };

        match result {
            Ok(ChunkOutcome::Completed {
                total_bytes,
                reached_eof,
            }) => {
                retries = 0;
                re_resolves = 0;
                initial_fetch = false;
                if let Ok(mut state) = shared.state.lock() {
                    if state.generation == generation {
                        if let Some(total) = total_bytes {
                            state.total_len =
                                Some(state.total_len.map_or(total, |old| old.max(total)));
                        }
                        if reached_eof
                            || state
                                .total_len
                                .is_some_and(|t| state.buffer_end_offset() >= t)
                        {
                            state.eof = true;
                        }
                        shared.sync_buffered_fraction(&state);
                        shared.cv.notify_all();
                    }
                }
            }
            Ok(ChunkOutcome::StaleGeneration) => {
                retries = 0;
            }
            Err(FetchError::ExpiredUrl(status)) => {
                if fetch_offset == 0 {
                    // A freshly resolved URL rejected at byte 0 is usually a client/header
                    // rejection rather than expiry. Re-resolving repeats the same slow yt-dlp
                    // extraction and returns another URL that fails the same way, so fall back
                    // to the yt-dlp pipe immediately when available.
                    let reason = format!("Stream URL rejected (HTTP {status}) at byte 0");
                    if try_ytdlp_fallback(&shared, &fallback, generation, &reason).await {
                        return;
                    }
                }
                warn!("HTTP {status} for {video_id} at offset {fetch_offset}; attempting re-resolve ({re_resolves}/{MAX_RE_RESOLVES})");
                if re_resolves >= MAX_RE_RESOLVES || re_resolve.is_none() {
                    let reason = format!(
                        "Stream URL rejected (HTTP {status}) after {MAX_RE_RESOLVES} re-resolves"
                    );
                    if try_ytdlp_fallback(&shared, &fallback, generation, &reason).await {
                        return;
                    }
                    if !set_fatal_error(&shared, generation, reason) {
                        continue;
                    }
                    return;
                }
                if let Some(ref resolver_fn) = re_resolve {
                    re_resolves += 1;
                    match (resolver_fn)(video_id.clone()).await {
                        Ok(new_stream) => {
                            debug!("Re-resolved stream URL for {video_id}");
                            if let Ok(mut probe) = shared.probe.lock() {
                                *probe = ProbeDiagnostics::new(&new_stream);
                            }
                            current_url = new_stream.url;
                            current_headers = new_stream.http_headers;
                            retries = 0;
                            continue;
                        }
                        Err(err) => {
                            let reason = format!(
                                "Failed to re-resolve expired stream URL (HTTP {status}): {err}"
                            );
                            if try_ytdlp_fallback(&shared, &fallback, generation, &reason).await {
                                return;
                            }
                            if !set_fatal_error(&shared, generation, reason) {
                                continue;
                            }
                            return;
                        }
                    }
                }
            }
            Err(FetchError::Transient(msg)) => {
                retries += 1;
                warn!(
                    "Transient stream error for {video_id} (attempt {retries}/{MAX_CHUNK_RETRIES}): {msg}"
                );
                if retries >= MAX_CHUNK_RETRIES {
                    if re_resolves < MAX_RE_RESOLVES {
                        if let Some(ref resolver_fn) = re_resolve {
                            re_resolves += 1;
                            match (resolver_fn)(video_id.clone()).await {
                                Ok(new_stream) => {
                                    debug!("Re-resolved stream URL after transient error for {video_id}");
                                    if let Ok(mut probe) = shared.probe.lock() {
                                        *probe = ProbeDiagnostics::new(&new_stream);
                                    }
                                    current_url = new_stream.url;
                                    current_headers = new_stream.http_headers;
                                    retries = 0;
                                    continue;
                                }
                                Err(err) => {
                                    warn!(
                                        "Failed to re-resolve stream URL for {video_id} after transient error: {err}"
                                    );
                                }
                            }
                        }
                    }
                    if try_ytdlp_fallback(&shared, &fallback, generation, &msg).await {
                        return;
                    }
                    if !set_fatal_error(&shared, generation, msg) {
                        continue;
                    }
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250 * retries as u64)).await;
            }
            Err(FetchError::Fatal(msg)) => {
                if try_ytdlp_fallback(&shared, &fallback, generation, &msg).await {
                    return;
                }
                if !set_fatal_error(&shared, generation, msg) {
                    continue;
                }
                return;
            }
        }
    }
}

async fn try_ytdlp_fallback(
    shared: &Arc<SharedStream>,
    fallback: &Option<YtDlpFallback>,
    generation: u64,
    reason: &str,
) -> bool {
    let Some(spec) = fallback.clone() else {
        return false;
    };
    let skip_bytes = {
        let Ok(mut state) = shared.state.lock() else {
            return false;
        };
        if state.generation != generation || state.closed {
            return false;
        }
        // The pipe starts at byte zero of the stream. Bytes already buffered (or
        // already consumed) must be skipped so newly pushed bytes line up with the
        // ring buffer's absolute offsets.
        let skip_bytes = state.buffer_end_offset();
        state.sequential = true;
        state.total_len = None;
        state.eof = false;
        state.error = None;
        shared.sync_buffered_fraction(&state);
        skip_bytes
    };

    warn!(
        "Direct stream fetch failed ({reason}); falling back to yt-dlp stdout pipe for {} at offset {skip_bytes}",
        spec.video_id
    );
    let video_id = spec.video_id.clone();
    match pump_ytdlp_stdout(shared, &spec, generation, skip_bytes).await {
        Ok(()) => {
            info!("yt-dlp stdout fallback stream ended for {video_id}");
        }
        Err(msg) => {
            set_fatal_error(shared, generation, msg);
        }
    }
    true
}

struct PipeAttemptError {
    message: String,
    retryable: bool,
}

struct PipeAttemptCtx<'a> {
    shared: &'a Arc<SharedStream>,
    spec: &'a YtDlpFallback,
    generation: u64,
    skip_bytes: u64,
    watch_url: &'a str,
    ytdlp_path: &'a std::path::Path,
    deno_path: Option<&'a std::path::Path>,
}

async fn pump_ytdlp_stdout(
    shared: &Arc<SharedStream>,
    spec: &YtDlpFallback,
    generation: u64,
    skip_bytes: u64,
) -> std::result::Result<(), String> {
    if let Err(err) = validate_video_id(&spec.video_id) {
        return Err(err.to_string());
    }
    let watch_url = format!("https://www.youtube.com/watch?v={}", spec.video_id);
    let Some(ytdlp_path) = find_executable("yt-dlp.exe", "yt-dlp.yt-dlp") else {
        return Err("yt-dlp.exe not found in PATH or WinGet".to_string());
    };
    let deno_path = find_executable("deno.exe", "DenoLand.Deno");
    let ctx = PipeAttemptCtx {
        shared,
        spec,
        generation,
        skip_bytes,
        watch_url: &watch_url,
        ytdlp_path: &ytdlp_path,
        deno_path: deno_path.as_deref(),
    };

    match pump_ytdlp_stdout_attempt(&ctx, true).await {
        Ok(()) => Ok(()),
        Err(err) if err.retryable => {
            warn!(
                "yt-dlp pipe fallback with visionos client failed ({}); retrying with default clients",
                err.message
            );
            pump_ytdlp_stdout_attempt(&ctx, false)
                .await
                .map_err(|err| err.message)
        }
        Err(err) => Err(err.message),
    }
}

async fn pump_ytdlp_stdout_attempt(
    ctx: &PipeAttemptCtx<'_>,
    prefer_visionos: bool,
) -> std::result::Result<(), PipeAttemptError> {
    let PipeAttemptCtx {
        shared,
        spec,
        generation,
        skip_bytes,
        watch_url,
        ytdlp_path,
        deno_path,
    } = *ctx;
    let mut cmd = Command::new(ytdlp_path);
    cmd.kill_on_drop(true);
    cmd.args(["--no-config", "--no-playlist", "--no-warnings"]);
    if prefer_visionos {
        cmd.args(["--extractor-args", "youtube:player_client=visionos"]);
    }
    cmd.args(["-f", &spec.format_selector, "-o", "-", "--", watch_url]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(deno_path) = deno_path.filter(|p| p.is_file()) {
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
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| PipeAttemptError {
        message: format!(
            "Failed to launch yt-dlp fallback at '{}': {e}",
            ytdlp_path.display()
        ),
        retryable: false,
    })?;
    let mut stdout = child.stdout.take().ok_or_else(|| PipeAttemptError {
        message: "yt-dlp fallback produced no stdout pipe".to_string(),
        retryable: false,
    })?;
    let stderr_task = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text).await;
            text
        })
    });

    let mut buf = vec![0u8; 64 * 1024];
    let mut skip_remaining = skip_bytes;
    let mut pumped: u64 = 0;
    let mut read_error: Option<String> = None;

    let cancel_notified = shared.seek_notify.notified();
    tokio::pin!(cancel_notified);
    let _ = cancel_notified.as_mut().enable();

    loop {
        if is_stream_cancelled(shared, generation) {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Ok(());
        }
        let read_res = tokio::select! {
            res = stdout.read(&mut buf) => res,
            _ = &mut cancel_notified => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Ok(());
            }
        };
        match read_res {
            Ok(0) => break,
            Ok(n) => {
                let data = strip_leading_skipped_bytes(&buf[..n], &mut skip_remaining);
                if data.is_empty() {
                    continue;
                }
                if !push_pipe_bytes_async(shared, generation, data).await {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Ok(());
                }
                pumped += data.len() as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                read_error = Some(e.to_string());
                break;
            }
        }
    }

    let status = child.wait().await.map_err(|e| PipeAttemptError {
        message: format!("Failed waiting for yt-dlp fallback: {e}"),
        retryable: false,
    })?;
    let stderr_text = match stderr_task {
        Some(handle) => handle.await.unwrap_or_default(),
        None => String::new(),
    };
    let stderr_suffix = last_non_empty_line(&stderr_text)
        .map(|line| format!(" (stderr: {line})"))
        .unwrap_or_default();

    if let Some(err) = read_error {
        return Err(PipeAttemptError {
            message: format!("yt-dlp fallback stream read failed after {pumped} bytes: {err}"),
            retryable: pumped == 0,
        });
    }
    if skip_remaining > 0 {
        return Err(PipeAttemptError {
            message: format!(
                "yt-dlp fallback ended {} bytes before the requested offset {skip_bytes} (status: {status}){stderr_suffix}",
                skip_remaining
            ),
            retryable: pumped == 0,
        });
    }
    if pumped == 0 {
        return Err(PipeAttemptError {
            message: format!(
                "yt-dlp fallback produced no audio data (status: {status}){stderr_suffix}"
            ),
            retryable: true,
        });
    }
    if !status.success() {
        return Err(PipeAttemptError {
            message: format!(
                "yt-dlp fallback exited with {status} after {pumped} bytes{stderr_suffix}"
            ),
            retryable: false,
        });
    }

    if let Ok(mut state) = shared.state.lock() {
        if state.generation == generation && !state.closed {
            state.eof = true;
            shared.cv.notify_all();
        }
    }
    Ok(())
}

fn is_stream_cancelled(shared: &Arc<SharedStream>, generation: u64) -> bool {
    shared
        .state
        .lock()
        .map(|state| state.closed || state.generation != generation)
        .unwrap_or(true)
}

async fn push_pipe_bytes_async(shared: &Arc<SharedStream>, generation: u64, data: &[u8]) -> bool {
    let mut written = 0usize;
    while written < data.len() {
        let notified = shared.space_notify.notified();
        tokio::pin!(notified);
        let _ = notified.as_mut().enable();

        let pushed = {
            let Ok(mut state) = shared.state.lock() else {
                return false;
            };
            if state.closed || state.generation != generation {
                return false;
            }
            let free = state.capacity().saturating_sub(state.unread_bytes());
            if free > 0 {
                let n = free.min(data.len() - written);
                state.push_bytes(&data[written..written + n]);
                shared.sync_buffered_fraction(&state);
                shared.cv.notify_all();
                n
            } else {
                0
            }
        };
        if pushed > 0 {
            written += pushed;
        } else {
            notified.await;
        }
    }
    true
}

fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
}

async fn wait_for_buffer_space(
    shared: &Arc<SharedStream>,
    generation: u64,
    required_bytes: usize,
) -> bool {
    loop {
        let notified = shared.space_notify.notified();
        tokio::pin!(notified);
        let _ = notified.as_mut().enable();

        let has_space = {
            let Ok(state) = shared.state.lock() else {
                return false;
            };
            if state.closed || state.generation != generation {
                return false;
            }
            state.capacity().saturating_sub(state.unread_bytes()) >= required_bytes
        };
        if has_space {
            return true;
        }
        notified.await;
    }
}

enum ChunkOutcome {
    Completed {
        total_bytes: Option<u64>,
        reached_eof: bool,
    },
    StaleGeneration,
}

#[derive(Debug)]
enum FetchError {
    ExpiredUrl(StatusCode),
    Transient(String),
    Fatal(String),
}

async fn fetch_range_chunk(
    shared: &Arc<SharedStream>,
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    range: std::ops::RangeInclusive<u64>,
    known_total: Option<u64>,
    generation: u64,
) -> std::result::Result<ChunkOutcome, FetchError> {
    let (fetch_offset, range_end) = range.into_inner();
    let allowed_scheme = url.starts_with("https://")
        || (cfg!(test) && (url.starts_with("http://127.0.0.1:") || url.starts_with("http://[::1]:")));
    if !allowed_scheme {
        return Err(FetchError::Fatal(format!(
            "Invalid stream URL (len={})",
            url.len()
        )));
    }
    let (request_url, range_header) = build_range_request(url, fetch_offset, range_end);
    let mut sent_header_names: Vec<String> = headers
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    sent_header_names.push("range".to_string());

    let mut req = client.get(&request_url);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(rh) = range_header {
        req = req.header(reqwest::header::RANGE, rh);
    }
    let response = req.send().await.map_err(|e| {
        if e.is_builder() {
            FetchError::Fatal(format!("Invalid stream URL / HTTP builder error: {e}"))
        } else {
            FetchError::Transient(format!("HTTP request error: {e}"))
        }
    })?;

    let status = response.status();
    let url_obj = reqwest::Url::parse(url).ok();
    let host = url_obj.as_ref().and_then(|u| u.host_str());
    let path = url_obj.as_ref().map(|u| u.path()).unwrap_or("");
    let response_content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let response_content_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let response_content_length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    if fetch_offset == 0 {
        if let Ok(mut probe) = shared.probe.lock() {
            probe.content_type = response_content_type.clone();
            probe.prefix.clear();
        }
        info!(
            status = %status,
            host = ?host,
            path = %path,
            content_type = ?response_content_type,
            content_range = ?response_content_range,
            content_length = ?response_content_length,
            request_range = format!("{fetch_offset}-{range_end}"),
            headers_sent = ?sent_header_names,
            "Stream HTTP response at byte 0"
        );
    }

    if fetch_offset == 0 && !status.is_success() {
        let content_type = response_content_type.as_deref().unwrap_or("unknown");
        let mut response_header_names = Vec::new();
        for (name, _) in response.headers() {
            response_header_names.push(name.as_str());
        }

        warn!(
            status = %status,
            host = ?host,
            path = %path,
            content_type = %content_type,
            headers_sent = ?sent_header_names,
            response_headers = ?response_header_names,
            "HTTP error response for stream URL"
        );

        let mut body = response.bytes_stream();
        let mut body_prefix = Vec::new();
        while let Some(Ok(chunk)) = body.next().await {
            if body_prefix.len() < 256 {
                let remaining = 256 - body_prefix.len();
                body_prefix.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
            }
            if let Ok(mut probe) = shared.probe.lock() {
                let remaining = 16usize.saturating_sub(probe.prefix.len());
                probe
                    .prefix
                    .extend_from_slice(&chunk[..remaining.min(chunk.len())]);
                if probe.prefix.len() >= 16 {
                    break;
                }
            } else {
                break;
            }
        }

        if !body_prefix.is_empty() {
            let body_str = String::from_utf8_lossy(&body_prefix);
            warn!(body_prefix = %body_str, "Error response body (first 256 bytes)");
        }

        return if status == StatusCode::FORBIDDEN
            || status == StatusCode::GONE
            || status == StatusCode::NOT_FOUND
        {
            Err(FetchError::ExpiredUrl(status))
        } else if status == StatusCode::RANGE_NOT_SATISFIABLE {
            Err(FetchError::Fatal(format!(
                "Stream server returned HTTP {status} at byte 0"
            )))
        } else {
            Err(FetchError::Transient(format!(
                "Unexpected HTTP status: {status}"
            )))
        };
    }
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        if fetch_offset > 0 {
            return Ok(ChunkOutcome::Completed {
                total_bytes: known_total,
                reached_eof: true,
            });
        }
        return Err(FetchError::Fatal(format!(
            "Stream server returned HTTP {status} at byte 0"
        )));
    }
    if status == StatusCode::FORBIDDEN
        || status == StatusCode::GONE
        || status == StatusCode::NOT_FOUND
    {
        if fetch_offset != 0 {
            warn!(
                status = %status,
                host = ?host,
                path = %path,
                request_offset = fetch_offset,
                content_type = ?response_content_type,
                content_range = ?response_content_range,
                headers_sent = ?sent_header_names,
                "HTTP error response for stream URL at non-zero offset"
            );
        }
        return Err(FetchError::ExpiredUrl(status));
    }
    if !status.is_success() {
        if fetch_offset != 0 {
            warn!(
                status = %status,
                host = ?host,
                path = %path,
                request_offset = fetch_offset,
                content_type = ?response_content_type,
                content_range = ?response_content_range,
                headers_sent = ?sent_header_names,
                "Unexpected HTTP status for stream URL"
            );
        }
        return Err(FetchError::Transient(format!(
            "Unexpected HTTP status: {status}"
        )));
    }

    let content_range = response_content_range.as_deref();
    let content_length = response_content_length.as_deref();
    let (total_bytes, skip_prefix) = compute_range_metadata(
        status,
        content_range,
        content_length,
        fetch_offset,
        known_total,
    );
    let content_range_skip = validate_content_range_start(content_range, fetch_offset)
        .map_err(FetchError::Transient)?;
    let skip_prefix = skip_prefix.saturating_add(content_range_skip);

    let max_push_bytes = range_end.saturating_sub(fetch_offset).saturating_add(1) as usize;
    let mut stream = response.bytes_stream();
    let mut received_any = false;
    let mut pushed_any = false;
    let mut pushed_total = 0usize;
    let mut stopped_at_cap = false;
    let mut skip_remaining = skip_prefix;

    'body: while let Some(item) = stream.next().await {
        let chunk = item.map_err(|e| FetchError::Transient(format!("Stream read error: {e}")))?;
        if chunk.is_empty() {
            continue;
        }
        received_any = true;

        let data = strip_leading_skipped_bytes(&chunk[..], &mut skip_remaining);
        if data.is_empty() {
            continue;
        }

        if fetch_offset == 0 {
            if let Ok(mut probe) = shared.probe.lock() {
                let remaining = 16usize.saturating_sub(probe.prefix.len());
                probe
                    .prefix
                    .extend_from_slice(&data[..remaining.min(data.len())]);
            }
        }

        let cap_remaining = max_push_bytes.saturating_sub(pushed_total);
        if cap_remaining == 0 {
            stopped_at_cap = true;
            break 'body;
        }
        let data = &data[..data.len().min(cap_remaining)];

        let mut offset = 0usize;
        while offset < data.len() {
            let notified = shared.space_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();

            let written = {
                let Ok(mut state) = shared.state.lock() else {
                    return Ok(ChunkOutcome::StaleGeneration);
                };
                if state.closed || state.generation != generation {
                    return Ok(ChunkOutcome::StaleGeneration);
                }
                if let Some(total) = total_bytes {
                    state.total_len = Some(state.total_len.map_or(total, |old| old.max(total)));
                }
                let free = state.capacity().saturating_sub(state.unread_bytes());
                if free > 0 {
                    let n = free.min(data.len() - offset);
                    state.push_bytes(&data[offset..offset + n]);
                    shared.sync_buffered_fraction(&state);
                    shared.cv.notify_all();
                    n
                } else {
                    0
                }
            };

            if written == 0 {
                notified.await;
            } else {
                offset += written;
            }
        }
        pushed_any = true;
        pushed_total += data.len();
        if pushed_total >= max_push_bytes {
            stopped_at_cap = true;
            break 'body;
        }
    }

    if skip_remaining > 0 {
        return Err(FetchError::Transient(format!(
            "HTTP response body ended before requested offset {fetch_offset} ({} bytes still to skip)",
            skip_remaining
        )));
    }
    if !received_any {
        if total_bytes.is_some_and(|t| fetch_offset >= t) {
            return Ok(ChunkOutcome::Completed {
                total_bytes,
                reached_eof: true,
            });
        }
        return Err(FetchError::Transient(format!(
            "Empty HTTP response body at byte {fetch_offset} (status {status})"
        )));
    }
    if !pushed_any {
        if total_bytes.is_some_and(|t| fetch_offset >= t) {
            return Ok(ChunkOutcome::Completed {
                total_bytes,
                reached_eof: true,
            });
        }
        return Err(FetchError::Transient(format!(
            "HTTP response produced no new data at byte {fetch_offset} (status {status})"
        )));
    }

    let reached_eof = match total_bytes {
        Some(total) => fetch_offset.saturating_add(pushed_total as u64) >= total,
        None => !stopped_at_cap,
    };
    Ok(ChunkOutcome::Completed {
        total_bytes,
        reached_eof,
    })
}

fn set_fatal_error(shared: &Arc<SharedStream>, generation: u64, msg: String) -> bool {
    // Lock order is state -> last_error everywhere (Seek also follows this order).
    // Also ignore errors produced by a superseded generation so stale failures do
    // not leak into a later seek or track.
    let Ok(mut state) = shared.state.lock() else {
        return false;
    };
    if state.generation != generation || state.closed {
        return false;
    }
    state.error = Some(msg.clone());
    state.eof = false;
    if let Ok(mut err_guard) = shared.last_error.lock() {
        *err_guard = Some(msg);
    }
    shared.cv.notify_all();
    true
}

fn build_range_request(url: &str, fetch_offset: u64, range_end: u64) -> (String, Option<String>) {
    (
        url.to_string(),
        Some(format!("bytes={fetch_offset}-{range_end}")),
    )
}

fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let value = header.trim();
    let (unit, rest) = value.split_once(char::is_whitespace)?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total_str) = rest.trim().split_once('/')?;
    let (start_str, end_str) = range.trim().split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    if start > end {
        return None;
    }
    let total_str = total_str.trim();
    let total = if total_str == "*" {
        None
    } else {
        Some(total_str.parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

fn parse_content_range_total(header: Option<&str>) -> Option<u64> {
    let (_, _, total) = parse_content_range(header?)?;
    total
}

fn validate_content_range_start(
    content_range: Option<&str>,
    fetch_offset: u64,
) -> std::result::Result<u64, String> {
    let Some(header) = content_range else {
        return Ok(0);
    };
    if header.trim().is_empty() {
        return Ok(0);
    }
    let Some((start, _end, _total)) = parse_content_range(header) else {
        return Err(format!("Unparseable Content-Range header: {header:?}"));
    };
    if start > fetch_offset {
        return Err(format!(
            "Content-Range starts at byte {start}, but byte {fetch_offset} was requested"
        ));
    }
    Ok(fetch_offset - start)
}

fn parse_content_length(header: Option<&str>) -> Option<u64> {
    header?.trim().parse::<u64>().ok()
}

fn compute_range_metadata(
    status: StatusCode,
    content_range: Option<&str>,
    content_length: Option<&str>,
    fetch_offset: u64,
    known_total: Option<u64>,
) -> (Option<u64>, u64) {
    let content_len = parse_content_length(content_length);
    if let Some(total) = parse_content_range_total(content_range) {
        return (Some(total), 0);
    }

    if status == StatusCode::OK {
        let mut skip_prefix = 0u64;
        if fetch_offset > 0 {
            let looks_like_full_body = match (known_total, content_len) {
                (Some(known), Some(len)) => len >= known,
                (None, Some(_)) => true,
                _ => false,
            };
            if looks_like_full_body {
                skip_prefix = fetch_offset;
            }
        }
        let total = match (known_total, content_len) {
            (Some(known), Some(len)) => Some(known.max(len)),
            (Some(known), None) => Some(known),
            (None, len) => len,
        };
        (total, skip_prefix)
    } else if status == StatusCode::PARTIAL_CONTENT {
        // A 206 without a parseable Content-Range only tells us about this chunk;
        // never treat its Content-Length as the total stream length.
        (known_total, 0)
    } else {
        (known_total.or(content_len), 0)
    }
}

fn strip_leading_skipped_bytes<'a>(data: &'a [u8], skip_remaining: &mut u64) -> &'a [u8] {
    if *skip_remaining == 0 {
        return data;
    }
    let skip = (*skip_remaining).min(data.len() as u64) as usize;
    *skip_remaining -= skip as u64;
    &data[skip..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn parse_content_range_header() {
        assert_eq!(
            parse_content_range_total(Some("bytes 0-262143/1048576")),
            Some(1_048_576)
        );
        assert_eq!(parse_content_range_total(Some("bytes 0-100/*")), None);
        assert_eq!(parse_content_range_total(None), None);
    }

    #[test]
    fn validate_content_range_start_rejects_wrong_offset() {
        assert_eq!(
            validate_content_range_start(Some("bytes 1024-2047/4096"), 1024),
            Ok(0)
        );
        assert_eq!(
            validate_content_range_start(Some("bytes 0-1023/4096"), 1024),
            Ok(1024)
        );
        assert!(validate_content_range_start(Some("bytes 2048-4095/4096"), 1024).is_err());
        assert!(validate_content_range_start(Some("bytes garbage"), 1024).is_err());
        assert_eq!(validate_content_range_start(None, 1024), Ok(0));
    }

    #[test]
    fn partial_content_without_content_range_does_not_invent_total_length() {
        let (total, skip) =
            compute_range_metadata(StatusCode::PARTIAL_CONTENT, None, Some("65536"), 65536, None);
        assert_eq!(total, None);
        assert_eq!(skip, 0);

        let (known_total, skip_known) = compute_range_metadata(
            StatusCode::PARTIAL_CONTENT,
            None,
            Some("65536"),
            65536,
            Some(1_000_000),
        );
        assert_eq!(known_total, Some(1_000_000));
        assert_eq!(skip_known, 0);
    }

    fn test_shared(capacity: usize, total_len: Option<u64>) -> Arc<SharedStream> {
        Arc::new(SharedStream {
            state: Mutex::new(RingBufferState::new(capacity, total_len)),
            cv: Condvar::new(),
            seek_notify: Notify::new(),
            space_notify: Notify::new(),
            buffered_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            last_error: Arc::new(Mutex::new(None)),
            probe: Mutex::new(ProbeDiagnostics {
                protocol: "https".to_string(),
                ext: "m4a".to_string(),
                content_type: None,
                prefix: Vec::new(),
            }),
            seeking_enabled: AtomicBool::new(false),
        })
    }

    #[test]
    fn set_fatal_error_ignores_stale_generation() {
        let shared = test_shared(1024, Some(2048));
        {
            let mut state = shared.state.lock().unwrap();
            state.generation = 5;
        }
        assert!(!set_fatal_error(&shared, 4, "stale error".to_string()));
        assert!(shared.state.lock().unwrap().error.is_none());
        assert!(shared.last_error.lock().unwrap().is_none());

        assert!(set_fatal_error(&shared, 5, "current error".to_string()));
        assert_eq!(
            shared.state.lock().unwrap().error.as_deref(),
            Some("current error")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_range_caps_200_full_body_and_skips_prefix() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut req = [0u8; 2048];
            let _ = conn.read(&mut req);
            let body: Vec<u8> = (0u8..100).collect();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            use std::io::Write as _;
            conn.write_all(head.as_bytes()).unwrap();
            conn.write_all(&body).unwrap();
        });

        let client = build_stream_http_client().expect("client");
        let shared = test_shared(1024, None);
        let outcome = fetch_range_chunk(
            &shared,
            &client,
            &format!("http://{addr}/audio"),
            &[],
            10..=19,
            None,
            0,
        )
        .await
        .expect("fetch should succeed");

        match outcome {
            ChunkOutcome::Completed {
                total_bytes,
                reached_eof,
            } => {
                assert_eq!(total_bytes, Some(100));
                assert!(!reached_eof);
            }
            ChunkOutcome::StaleGeneration => panic!("unexpected stale generation"),
        }

        let mut state = shared.state.lock().unwrap();
        assert_eq!(state.buffer_start_offset, 0);
        assert_eq!(state.buffer_end_offset(), 10);
        let mut out = [0u8; 16];
        let n = state.read_available(&mut out);
        assert_eq!(n, 10);
        assert_eq!(&out[..n], &(10u8..20).collect::<Vec<_>>()[..]);
        drop(state);
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_range_rejects_mismatched_content_range() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut req = [0u8; 2048];
            let _ = conn.read(&mut req);
            use std::io::Write as _;
            let _ = conn.write_all(
                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 500-599/1000\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
            );
        });

        let client = build_stream_http_client().expect("client");
        let shared = test_shared(1024, None);
        let err = fetch_range_chunk(
            &shared,
            &client,
            &format!("http://{addr}/audio"),
            &[],
            0..=9,
            None,
            0,
        )
        .await
        .err()
        .expect("mismatched Content-Range must fail");
        assert!(matches!(err, FetchError::Transient(msg) if msg.contains("Content-Range")));
        server.join().unwrap();
    }

    #[test]
    fn parse_content_length_header() {
        assert_eq!(parse_content_length(Some("1048576")), Some(1_048_576));
        assert_eq!(parse_content_length(Some(" 2048 \r\n")), Some(2048));
        assert_eq!(parse_content_length(Some("not-a-number")), None);
        assert_eq!(parse_content_length(Some("")), None);
        assert_eq!(parse_content_length(None), None);
    }

    #[test]
    fn range_ignored_200_uses_content_length_and_skips_prefix() {
        let (total, skip) =
            compute_range_metadata(StatusCode::OK, None, Some("5000000"), 524_288, None);
        assert_eq!(total, Some(5_000_000));
        assert_eq!(skip, 524_288);

        let (total0, skip0) = compute_range_metadata(StatusCode::OK, None, Some("1234"), 0, None);
        assert_eq!(total0, Some(1234));
        assert_eq!(skip0, 0);

        let (total206, skip206) = compute_range_metadata(
            StatusCode::PARTIAL_CONTENT,
            Some("bytes 1024-2047/4096"),
            Some("1024"),
            1024,
            Some(4096),
        );
        assert_eq!(total206, Some(4096));
        assert_eq!(skip206, 0);
    }

    #[test]
    fn partial_200_chunk_does_not_shrink_known_total_or_skip_prefix() {
        let (total, skip) =
            compute_range_metadata(StatusCode::OK, None, Some("65536"), 0, Some(6_903_785));
        assert_eq!(total, Some(6_903_785));
        assert_eq!(skip, 0);

        let (total_mid, skip_mid) =
            compute_range_metadata(StatusCode::OK, None, Some("65536"), 65536, Some(6_903_785));
        assert_eq!(total_mid, Some(6_903_785));
        assert_eq!(skip_mid, 0);
    }

    #[test]
    fn full_200_body_at_nonzero_offset_skips_prefix() {
        let (total, skip) = compute_range_metadata(
            StatusCode::OK,
            None,
            Some("6903785"),
            65536,
            Some(6_903_785),
        );
        assert_eq!(total, Some(6_903_785));
        assert_eq!(skip, 65536);
    }

    #[test]
    fn strip_leading_skipped_bytes_across_chunks() {
        let chunks: [&[u8]; 3] = [b"abcd", b"efgh", b"ijkl"];
        let mut skip_remaining = 6u64;
        let mut collected = Vec::new();
        for chunk in chunks {
            let data = strip_leading_skipped_bytes(chunk, &mut skip_remaining);
            collected.extend_from_slice(data);
        }
        assert_eq!(skip_remaining, 0);
        assert_eq!(collected, b"ghijkl");
    }

    #[test]
    fn build_range_request_uses_range_header_for_googlevideo() {
        let (url, hdr) = build_range_request(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=123&itag=140",
            0,
            262143,
        );
        assert_eq!(
            url,
            "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=123&itag=140"
        );
        assert_eq!(hdr.as_deref(), Some("bytes=0-262143"));

        let (url2, hdr2) = build_range_request("https://cdn.example.com/audio.m4a", 1024, 2047);
        assert_eq!(url2, "https://cdn.example.com/audio.m4a");
        assert_eq!(hdr2.as_deref(), Some("bytes=1024-2047"));
    }

    #[test]
    fn stream_is_not_seekable_until_probe_enables_seeking() {
        let shared = Arc::new(SharedStream {
            state: Mutex::new(RingBufferState::new(64 * 1024, Some(1_000_000))),
            cv: Condvar::new(),
            seek_notify: Notify::new(),
            space_notify: Notify::new(),
            buffered_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            last_error: Arc::new(Mutex::new(None)),
            probe: Mutex::new(ProbeDiagnostics {
                protocol: "https".to_string(),
                ext: "m4a".to_string(),
                content_type: None,
                prefix: Vec::new(),
            }),
            seeking_enabled: AtomicBool::new(false),
        });
        let source = HttpRangeMediaSource {
            shared: Arc::clone(&shared),
        };
        assert!(!source.is_seekable());

        StreamStats {
            shared: Arc::clone(&shared),
        }
        .enable_seeking();
        assert!(source.is_seekable());

        shared.state.lock().unwrap().sequential = true;
        assert!(!source.is_seekable());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires network access and yt-dlp"]
    async fn live_stream_probes_and_decodes_first_packets() {
        use symphonia::core::codecs::DecoderOptions;
        use symphonia::core::formats::FormatOptions;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::probe::Hint;

        let video_id = "d7MDzmchS50";
        let stream = crate::ytmusic::resolver::resolve_via_ytdlp(video_id, AudioQuality::High)
            .await
            .expect("yt-dlp resolve should succeed");
        let client = build_stream_http_client().expect("reqwest stream client");
        let handle = Handle::current();
        let source =
            HttpRangeMediaSource::new(&handle, client, video_id.to_string(), stream, None, None);
        let stats = source.stats();
        let mss = symphonia::core::io::MediaSourceStream::new(Box::new(source), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("m4a");
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .unwrap_or_else(|e| {
                let fatal = stats.take_error();
                panic!("probe failed: {e}; fetcher error: {fatal:?}");
            });
        stats.enable_seeking();
        let mut format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
            .expect("audio track");
        let track_id = track.id;
        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .expect("decoder");
        let mut decoded = 0usize;
        for _ in 0..30 {
            let packet = format.next_packet().unwrap_or_else(|e| {
                let fatal = stats.take_error();
                panic!("next_packet failed: {e}; fetcher error: {fatal:?}");
            });
            if packet.track_id() != track_id {
                continue;
            }
            let buf = decoder.decode(&packet).expect("decode audio packet");
            if buf.frames() > 0 {
                decoded += 1;
            }
        }
        assert!(decoded > 0, "expected decoded frames, got {decoded}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires network access and yt-dlp"]
    async fn live_403_triggers_ytdlp_pipe_fallback_and_decodes() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use symphonia::core::codecs::DecoderOptions;
        use symphonia::core::formats::FormatOptions;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::probe::Hint;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 403 server");
        let addr = listener.local_addr().expect("local addr");
        let _server = thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut conn = conn;
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = [0u8; 1024];
                let _ = conn.read(&mut req);
                let _ = conn.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden",
                );
                let _ = conn.flush();
            }
        });

        let video_id = "d7MDzmchS50";
        let fake = ResolvedStream {
            video_id: video_id.to_string(),
            url: format!("http://{addr}/videoplayback"),
            format_hint: "m4a".to_string(),
            protocol: "http".to_string(),
            ext: "m4a".to_string(),
            content_length: Some(6_903_785),
            bitrate: 129_526,
            http_headers: vec![],
            resolved_at: std::time::Instant::now(),
        };
        let client = build_stream_http_client().expect("reqwest stream client");
        let source = HttpRangeMediaSource::new(
            &Handle::current(),
            client,
            video_id.to_string(),
            fake,
            None,
            Some(AudioQuality::High),
        );
        let stats = source.stats();
        let mss = symphonia::core::io::MediaSourceStream::new(Box::new(source), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("m4a");
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .unwrap_or_else(|e| {
                let fatal = stats.take_error();
                panic!("fallback probe failed: {e}; fetcher error: {fatal:?}");
            });
        let mut format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
            .expect("audio track");
        let track_id = track.id;
        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .expect("decoder");
        let mut decoded = 0usize;
        for _ in 0..30 {
            let packet = format.next_packet().unwrap_or_else(|e| {
                let fatal = stats.take_error();
                panic!("fallback next_packet failed: {e}; fetcher error: {fatal:?}");
            });
            if packet.track_id() != track_id {
                continue;
            }
            let buf = decoder.decode(&packet).expect("decode fallback packet");
            if buf.frames() > 0 {
                decoded += 1;
            }
        }
        assert!(
            decoded > 0,
            "expected decoded frames from fallback, got {decoded}"
        );
    }
}
