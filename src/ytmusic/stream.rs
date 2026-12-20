use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use symphonia::core::io::{MediaSource, ReadOnlySource};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::state::AudioQuality;
use crate::ytmusic::resolver::{
    find_executable, ytdlp_audio_format_selector, ResolvedStream,
};

/// 3 MB circular byte buffer capacity (matches architecture memory budget).
pub const BUFFER_CAPACITY: usize = 3 * 1024 * 1024;

/// HTTP Range chunk size (512 KB, within the 256 KB - 512 KB target range)
/// for faster initial MP4/sidx probing and fewer round trips.
pub const CHUNK_SIZE: usize = 512 * 1024;

/// Smaller first request for fast decoder probing, including after a seek.
pub const INITIAL_CHUNK_SIZE: usize = 64 * 1024;

/// Maximum consecutive transient network retries before triggering re-resolve or erroring.
const MAX_CHUNK_RETRIES: usize = 3;
const MAX_RE_RESOLVES: usize = 2;

/// Callback invoked when a stream URL returns HTTP 403/410 or drops persistently,
/// allowing the Async Controller to re-resolve a fresh URL for `video_id`.
pub type ReResolveFn = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<ResolvedStream>> + Send>> + Send + Sync,
>;

/// Configuration for the `yt-dlp -o -` stdout fallback used when the CDN rejects direct
/// HTTP Range requests before any byte has been buffered.
#[derive(Clone, Debug)]
struct YtDlpFallback {
    video_id: String,
    format_selector: String,
}

struct RingBufferState {
    buf: Vec<u8>,
    head: usize,
    len: usize,
    buffer_start_offset: u64,
    read_offset: u64,
    total_len: Option<u64>,
    eof: bool,
    error: Option<String>,
    generation: u64,
    closed: bool,
    /// True once the source has switched to the non-seekable `yt-dlp` stdout pipe.
    sequential: bool,
}

impl RingBufferState {
    fn new(capacity: usize, total_len: Option<u64>) -> Self {
        Self {
            buf: vec![0u8; capacity],
            head: 0,
            len: 0,
            buffer_start_offset: 0,
            read_offset: 0,
            total_len,
            eof: false,
            error: None,
            generation: 0,
            closed: false,
            sequential: false,
        }
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    fn buffer_end_offset(&self) -> u64 {
        self.buffer_start_offset + self.len as u64
    }

    #[inline]
    fn unread_bytes(&self) -> usize {
        self.buffer_end_offset().saturating_sub(self.read_offset) as usize
    }

    #[inline]
    fn compute_buffered_fraction(&self) -> f32 {
        if let Some(total) = self.total_len.filter(|&t| t > 0) {
            (self.buffer_end_offset() as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            (self.unread_bytes() as f32 / self.capacity().max(1) as f32).clamp(0.0, 1.0)
        }
    }

    /// Appends `data` to the circular buffer, preserving unread bytes and advancing `head`
    /// only over already-consumed bytes if needed.
    fn push_bytes(&mut self, data: &[u8]) {
        let cap = self.capacity();
        if cap == 0 || data.is_empty() {
            return;
        }
        debug_assert!(data.len() <= cap - self.unread_bytes());

        let old_len = self.len;
        let new_len = old_len + data.len();
        if new_len > cap {
            let overflow = new_len - cap;
            self.head = (self.head + overflow) % cap;
            self.buffer_start_offset += overflow as u64;
            self.len = cap;
            let write_idx = (self.head + (cap - data.len())) % cap;
            self.copy_in(write_idx, data);
        } else {
            let write_idx = (self.head + old_len) % cap;
            self.len = new_len;
            self.copy_in(write_idx, data);
        }
    }

    fn copy_in(&mut self, start_idx: usize, data: &[u8]) {
        let cap = self.capacity();
        let first = (cap - start_idx).min(data.len());
        self.buf[start_idx..start_idx + first].copy_from_slice(&data[..first]);
        if first < data.len() {
            let rem = data.len() - first;
            self.buf[..rem].copy_from_slice(&data[first..]);
        }
    }

    /// Reads up to `out.len()` unread bytes starting at `self.read_offset`.
    fn read_available(&mut self, out: &mut [u8]) -> usize {
        let avail = self.unread_bytes();
        let to_copy = out.len().min(avail);
        if to_copy == 0 {
            return 0;
        }

        let cap = self.capacity();
        let rel = (self.read_offset - self.buffer_start_offset) as usize;
        let start_idx = (self.head + rel) % cap;
        let first = (cap - start_idx).min(to_copy);
        out[..first].copy_from_slice(&self.buf[start_idx..start_idx + first]);
        if first < to_copy {
            let rem = to_copy - first;
            out[first..to_copy].copy_from_slice(&self.buf[..rem]);
        }
        self.read_offset += to_copy as u64;
        to_copy
    }
}

struct SharedStream {
    state: Mutex<RingBufferState>,
    cv: Condvar,
    seek_notify: Notify,
    buffered_bits: Arc<AtomicU32>,
    last_error: Arc<Mutex<Option<String>>>,
    probe: Mutex<ProbeDiagnostics>,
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
}

/// Seekable synchronous `Read + Seek` media source backed by an async `reqwest` HTTP Range
/// fetcher and a 3 MB circular byte buffer.
pub struct HttpRangeMediaSource {
    shared: Arc<SharedStream>,
}

impl HttpRangeMediaSource {
    /// Creates a new `HttpRangeMediaSource` and spawns its background HTTP Range fetcher
    /// on the provided Tokio runtime `handle`.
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

    /// Creates a new `HttpRangeMediaSource` with a custom circular buffer capacity.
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
            buffered_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            last_error: Arc::new(Mutex::new(None)),
            probe: Mutex::new(ProbeDiagnostics::new(&initial_stream)),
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

    /// Returns the total byte length if known.
    #[allow(dead_code)]
    pub fn total_len(&self) -> Option<u64> {
        self.shared.state.lock().ok().and_then(|s| s.total_len)
    }

    /// Returns a lock-free `AtomicU32` handle storing `buffered_fraction` (`f32::to_bits`).
    /// Updated on every chunk write and seek so the decoder thread can read it without locking.
    #[allow(dead_code)]
    pub fn buffered_fraction_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.shared.buffered_bits)
    }

    /// Returns the fraction of the stream currently buffered ahead of `read_offset` (0.0..=1.0).
    #[allow(dead_code)]
    pub fn buffered_fraction(&self) -> f32 {
        f32::from_bits(self.shared.buffered_bits.load(Ordering::Relaxed))
    }

    /// Returns a lightweight, cloneable handle for reading buffered statistics from another
    /// thread (e.g. the decoder thread) without retaining the `Read + Seek` source itself.
    #[allow(dead_code)]
    pub fn stats(&self) -> StreamStats {
        StreamStats {
            shared: Arc::clone(&self.shared),
        }
    }
}

/// Cloneable, thread-safe handle exposing buffered-stream statistics.
///
/// Obtained via [`HttpRangeMediaSource::stats`]; safe to hold alongside the source because it
/// only shares the underlying `Arc<SharedStream>`.
#[derive(Clone)]
#[allow(dead_code)]
pub struct StreamStats {
    shared: Arc<SharedStream>,
}

#[allow(dead_code)]
impl StreamStats {
    /// Logs the initial HTTP response details when the decoder cannot identify the stream.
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

    /// Returns the fraction (0.0..=1.0) of the stream buffered ahead of the read cursor.
    pub fn buffered_fraction(&self) -> f32 {
        f32::from_bits(self.shared.buffered_bits.load(Ordering::Relaxed))
    }

    /// Takes and clears the last fatal stream error, if any, so the decoder thread can
    /// surface the underlying HTTP/network failure instead of a generic Symphonia probe error.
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
                return Ok(n);
            }

            // Surface a recorded fatal fetcher error before reporting EOF so the UI shows
            // the real HTTP/network failure instead of Symphonia's generic "end of stream".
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

        // Fast path: target is already inside our 3 MB circular buffer (0 ms network latency).
        if target >= state.buffer_start_offset && target <= state.buffer_end_offset() {
            state.read_offset = target;
            self.shared.sync_buffered_fraction(&state);
            self.shared.cv.notify_all();
            return Ok(target);
        }

        // Cache miss: reset buffer at `target`, bump generation, and wake the async fetcher.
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

        Ok(target)
    }
}

impl MediaSource for HttpRangeMediaSource {
    fn is_seekable(&self) -> bool {
        self.shared
            .state
            .lock()
            .map(|s| !s.sequential && s.total_len.is_some())
            .unwrap_or(false)
    }

    fn byte_len(&self) -> Option<u64> {
        self.shared.state.lock().ok().and_then(|s| {
            if s.sequential {
                None
            } else {
                s.total_len
            }
        })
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
        }

        if eof || total_len.is_some_and(|total| fetch_offset >= total) {
            if let Ok(mut state) = shared.state.lock() {
                if state.generation == generation {
                    state.eof = true;
                    shared.cv.notify_all();
                }
            }
            // Park until a seek or drop happens.
            shared.seek_notify.notified().await;
            continue;
        }

        // Wait until the circular buffer has room for at least some data before issuing a Range GET.
        wait_for_buffer_space(&shared, generation).await;

        let chunk_size = if initial_fetch {
            INITIAL_CHUNK_SIZE
        } else {
            CHUNK_SIZE
        };
        let range_end = match total_len {
            Some(total) if total > 0 => (fetch_offset + chunk_size as u64 - 1).min(total - 1),
            _ => fetch_offset + chunk_size as u64 - 1,
        };

        let fetch_fut = fetch_range_chunk(
            &shared,
            &client,
            &current_url,
            &current_headers,
            fetch_offset,
            range_end,
            total_len,
            generation,
        );
        let result = tokio::select! {
            res = fetch_fut => res,
            _ = shared.seek_notify.notified() => {
                retries = 0;
                continue;
            }
        };

        match result {
            Ok(ChunkOutcome::Completed {
                total_bytes,
                reached_eof,
            }) => {
                retries = 0;
                initial_fetch = false;
                if let Ok(mut state) = shared.state.lock() {
                    if state.generation == generation {
                        if let Some(total) = total_bytes {
                            // Never shrink a resolved total length: some CDNs answer a
                            // query-range chunk with HTTP 200 + Content-Length of just that chunk.
                            state.total_len = Some(state.total_len.map_or(total, |old| old.max(total)));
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
                warn!("HTTP {status} for {video_id} at offset {fetch_offset}; attempting re-resolve ({re_resolves}/{MAX_RE_RESOLVES})");
                if re_resolves >= MAX_RE_RESOLVES || re_resolve.is_none() {
                    let reason = format!(
                        "Stream URL rejected (HTTP {status}) after {MAX_RE_RESOLVES} re-resolves"
                    );
                    if try_ytdlp_fallback(
                        &shared,
                        &fallback,
                        generation,
                        fetch_offset,
                        &reason,
                    )
                    .await
                    {
                        return;
                    }
                    set_fatal_error(&shared, generation, reason);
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
                            if try_ytdlp_fallback(
                                &shared,
                                &fallback,
                                generation,
                                fetch_offset,
                                &reason,
                            )
                            .await
                            {
                                return;
                            }
                            set_fatal_error(&shared, generation, reason);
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
                            if let Ok(new_stream) = (resolver_fn)(video_id.clone()).await {
                                if let Ok(mut probe) = shared.probe.lock() {
                                    *probe = ProbeDiagnostics::new(&new_stream);
                                }
                                current_url = new_stream.url;
                                current_headers = new_stream.http_headers;
                                retries = 0;
                                continue;
                            }
                        }
                    }
                    if try_ytdlp_fallback(&shared, &fallback, generation, fetch_offset, &msg).await
                    {
                        return;
                    }
                    set_fatal_error(&shared, generation, msg);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250 * retries as u64)).await;
            }
            Err(FetchError::Fatal(msg)) => {
                set_fatal_error(&shared, generation, msg);
                return;
            }
        }
    }
}

/// Attempts to serve the stream sequentially from `yt-dlp -o -` stdout when the direct
/// HTTP fetch was rejected before a single byte reached the ring buffer.
async fn try_ytdlp_fallback(
    shared: &Arc<SharedStream>,
    fallback: &Option<YtDlpFallback>,
    generation: u64,
    fetch_offset: u64,
    reason: &str,
) -> bool {
    if fetch_offset != 0 {
        return false;
    }
    let Some(spec) = fallback.clone() else {
        return false;
    };
    {
        let Ok(mut state) = shared.state.lock() else {
            return false;
        };
        if state.generation != generation
            || state.closed
            || state.unread_bytes() != 0
            || state.buffer_end_offset() != 0
        {
            return false;
        }
        state.sequential = true;
        state.total_len = None;
        state.eof = false;
        state.error = None;
        shared.sync_buffered_fraction(&state);
    }

    warn!(
        "Direct stream fetch failed ({reason}); falling back to yt-dlp stdout pipe for {}",
        spec.video_id
    );
    let shared_pipe = Arc::clone(shared);
    let video_id = spec.video_id.clone();
    let result =
        tokio::task::spawn_blocking(move || pump_ytdlp_stdout(&shared_pipe, &spec, generation)).await;
    match result {
        Ok(Ok(())) => {
            info!("yt-dlp stdout fallback stream ended for {video_id}");
        }
        Ok(Err(msg)) => set_fatal_error(shared, generation, msg),
        Err(join_err) => set_fatal_error(
            shared,
            generation,
            format!("yt-dlp stdout fallback task failed: {join_err}"),
        ),
    }
    true
}

/// Runs `yt-dlp ... -o -` and pumps its stdout through a `ReadOnlySource` into the ring buffer.
fn pump_ytdlp_stdout(
    shared: &Arc<SharedStream>,
    spec: &YtDlpFallback,
    generation: u64,
) -> std::result::Result<(), String> {
    let watch_url = format!("https://www.youtube.com/watch?v={}", spec.video_id);
    let ytdlp_path = find_executable("yt-dlp.exe", "yt-dlp.yt-dlp");

    let mut cmd = Command::new(&ytdlp_path);
    cmd.args([
        "--no-config",
        "--no-playlist",
        "--no-warnings",
        "-f",
        &spec.format_selector,
        "-o",
        "-",
        &watch_url,
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Ignore a stale Deno PATH if the parent process had one; yt-dlp needs it for YouTube
    // challenge solving on some formats.
    let deno_path = find_executable("deno.exe", "DenoLand.Deno");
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

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "Failed to launch yt-dlp fallback at '{}': {e}",
            ytdlp_path.display()
        )
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "yt-dlp fallback produced no stdout pipe".to_string())?;
    let stderr_thread = child.stderr.take().map(|mut stderr| {
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        })
    });

    let mut source = ReadOnlySource::new(stdout);
    let mut buf = vec![0u8; 64 * 1024];
    let mut pumped: u64 = 0;
    let mut read_error: Option<String> = None;

    loop {
        match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !push_pipe_bytes(shared, generation, &buf[..n]) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(());
                }
                pumped += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                read_error = Some(e.to_string());
                break;
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for yt-dlp fallback: {e}"))?;
    let stderr_text = stderr_thread
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr_suffix = last_non_empty_line(&stderr_text)
        .map(|line| format!(" (stderr: {line})"))
        .unwrap_or_default();

    if let Some(err) = read_error {
        return Err(format!(
            "yt-dlp fallback stream read failed after {pumped} bytes: {err}"
        ));
    }
    if pumped == 0 {
        return Err(format!(
            "yt-dlp fallback produced no audio data (status: {status}){stderr_suffix}"
        ));
    }
    if !status.success() {
        return Err(format!(
            "yt-dlp fallback exited with {status} after {pumped} bytes{stderr_suffix}"
        ));
    }

    if let Ok(mut state) = shared.state.lock() {
        if state.generation == generation && !state.closed {
            state.eof = true;
            shared.cv.notify_all();
        }
    }
    Ok(())
}

/// Pushes sequentially streamed bytes into the ring buffer, waiting for the reader to drain
/// space when full. Returns `false` if the source was closed or sought (generation changed).
fn push_pipe_bytes(shared: &Arc<SharedStream>, generation: u64, data: &[u8]) -> bool {
    let mut written = 0usize;
    while written < data.len() {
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
            written += n;
        } else {
            let _ = shared.cv.wait_timeout(state, Duration::from_millis(20));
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

async fn wait_for_buffer_space(shared: &Arc<SharedStream>, generation: u64) {
    loop {
        let has_space = {
            let Ok(state) = shared.state.lock() else {
                return;
            };
            if state.closed || state.generation != generation {
                return;
            }
            state.capacity().saturating_sub(state.unread_bytes()) >= 16 * 1024
        };
        if has_space {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

enum ChunkOutcome {
    Completed {
        total_bytes: Option<u64>,
        reached_eof: bool,
    },
    StaleGeneration,
}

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
    fetch_offset: u64,
    range_end: u64,
    known_total: Option<u64>,
    generation: u64,
) -> std::result::Result<ChunkOutcome, FetchError> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(FetchError::Fatal(format!(
            "Invalid stream URL (len={})",
            url.len()
        )));
    }
    let (request_url, range_header, _ipv6_hint) = build_range_request(url, fetch_offset, range_end);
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
    // Diagnostic logging for non-2xx responses at offset 0.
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

        // Capture first 256 bytes of error body for diagnostics.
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

        // Log body prefix as hex or string for debugging.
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
            if fetch_offset > 0 {
                Ok(ChunkOutcome::Completed {
                    total_bytes: known_total,
                    reached_eof: true,
                })
            } else {
                Err(FetchError::Fatal(format!(
                    "Stream server returned HTTP {status} at byte 0"
                )))
            }
        } else {
            Err(FetchError::Transient(format!(
                "Unexpected HTTP status: {status}"
            )))
        };
    }
    if status == StatusCode::FORBIDDEN
        || status == StatusCode::GONE
        || status == StatusCode::NOT_FOUND
    {
        return Err(FetchError::ExpiredUrl(status));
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
    if !status.is_success() {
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

    let mut stream = response.bytes_stream();
    let mut received_any = false;
    let mut skip_remaining = skip_prefix;

    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|e| FetchError::Transient(format!("Stream read error: {e}")))?;
        if chunk.is_empty() {
            continue;
        }
        received_any = true;

        // If the server ignored the requested range (HTTP 200 with the full body), drop the
        // leading bytes so the remaining body is written at the correct buffer offset.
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

        let mut offset = 0usize;
        while offset < data.len() {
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
                tokio::time::sleep(Duration::from_millis(10)).await;
            } else {
                offset += written;
            }
        }
    }

    if !received_any {
        // An empty success response before the known end of the file is a failure, not EOF.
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

    Ok(ChunkOutcome::Completed {
        total_bytes,
        reached_eof: skip_remaining > 0,
    })
}

fn set_fatal_error(shared: &Arc<SharedStream>, generation: u64, msg: String) {
    if let Ok(mut err_guard) = shared.last_error.lock() {
        *err_guard = Some(msg.clone());
    }
    if let Ok(mut state) = shared.state.lock() {
        if state.generation == generation {
            state.error = Some(msg);
            state.eof = false;
            shared.cv.notify_all();
        }
    }
}

/// Builds the request URL and `Range` header value for a byte-range chunk.
///
/// `googlevideo.com` accepts the standard `Range: bytes=start-end` header and replies with
/// HTTP 206 + `Content-Range` (verified against the live CDN). The older `?range=start-end`
/// query form must NOT be used: it returns HTTP 200 with `Content-Length` equal to only the
/// requested chunk and no `Content-Range`, which made the stream look 64 KiB long and caused
/// a premature EOF during probing.
fn build_range_request(
    url: &str,
    fetch_offset: u64,
    range_end: u64,
) -> (String, Option<String>, Option<String>) {
    (
        url.to_string(),
        Some(format!("bytes={fetch_offset}-{range_end}")),
        extract_ipv6_from_url(url),
    )
}

/// Extracts the IPv6 address from a URL's `ip=` query parameter (URL-encoded).
/// Returns `None` if no `ip=` parameter is present or it's not an IPv6 address.
fn extract_ipv6_from_url(url: &str) -> Option<String> {
    // Look for `ip=` or `&ip=` in the query string.
    let query_start = url.find('?')?;
    let query = &url[query_start + 1..];
    
    for param in query.split('&') {
        if let Some(value) = param.strip_prefix("ip=") {
            // URL-decode the value (replace %3A with :).
            let decoded = value.replace("%3A", ":").replace("%3a", ":");
            // Basic IPv6 validation: contains colons and hex digits.
            if decoded.contains(':') && decoded.chars().all(|c| c.is_ascii_hexdigit() || c == ':') {
                return Some(decoded);
            }
        }
    }
    None
}

/// Parses `bytes start-end/total` from an HTTP `Content-Range` header.
fn parse_content_range_total(header: Option<&str>) -> Option<u64> {
    let value = header?.trim();
    let (_, total_str) = value.split_once('/')?;
    if total_str == "*" {
        return None;
    }
    total_str.trim().parse::<u64>().ok()
}

/// Parses an HTTP `Content-Length` header value.
fn parse_content_length(header: Option<&str>) -> Option<u64> {
    header?.trim().parse::<u64>().ok()
}

/// Determines the stream's total byte length and any leading bytes to discard for a response.
///
/// `known_total` comes from the resolver (e.g. yt-dlp's reported file size) and is never
/// shrunk by a response's `Content-Length`. A 200 response without `Content-Range` may be:
///   - the full file because the server ignored `Range` (body starts at byte 0; skip prefix), or
///   - just the requested chunk (body starts at `fetch_offset`; no prefix skip).
/// We distinguish them by comparing `Content-Length` against the known total length.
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
    } else {
        (known_total.or(content_len), 0)
    }
}

/// Consumes up to `*skip_remaining` bytes from the front of `data` and returns the remainder.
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

    #[test]
    fn ring_buffer_wrap_and_in_buffer_seek() {
        let mut rb = RingBufferState::new(16, Some(24));
        rb.push_bytes(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(rb.unread_bytes(), 10);

        let mut out = [0u8; 6];
        assert_eq!(rb.read_available(&mut out), 6);
        assert_eq!(out, [0, 1, 2, 3, 4, 5]);
        assert_eq!(rb.read_offset, 6);

        // Push 10 more bytes; total capacity is 16, so oldest 4 consumed bytes are overwritten.
        rb.push_bytes(&[10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
        assert_eq!(rb.buffer_start_offset, 4);
        assert_eq!(rb.buffer_end_offset(), 20);
        assert_eq!(rb.unread_bytes(), 14);

        let mut out2 = [0u8; 14];
        assert_eq!(rb.read_available(&mut out2), 14);
        assert_eq!(out2, [6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]);
    }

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

        // Offset 0: full body from the start, no prefix skipped.
        let (total0, skip0) =
            compute_range_metadata(StatusCode::OK, None, Some("1234"), 0, None);
        assert_eq!(total0, Some(1234));
        assert_eq!(skip0, 0);

        // Normal 206 response: total from Content-Range and no skip.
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
        // googlevideo `?range=` returns 200 + Content-Length == chunk length, no Content-Range.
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
        let (total, skip) =
            compute_range_metadata(StatusCode::OK, None, Some("6903785"), 65536, Some(6_903_785));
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
        let (url, hdr, _ipv6) = build_range_request(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=123&itag=140",
            0,
            262143,
        );
        assert_eq!(
            url,
            "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=123&itag=140"
        );
        assert_eq!(hdr.as_deref(), Some("bytes=0-262143"));

        let (url2, hdr2, _) = build_range_request("https://cdn.example.com/audio.m4a", 1024, 2047);
        assert_eq!(url2, "https://cdn.example.com/audio.m4a");
        assert_eq!(hdr2.as_deref(), Some("bytes=1024-2047"));
    }

    /// Real end-to-end check: resolves via yt-dlp, streams through reqwest Range chunks,
    /// probes with Symphonia, and decodes the first audio frames.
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
        let client = Client::builder()
            .http1_only()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("reqwest client");
        let handle = Handle::current();
        let source = HttpRangeMediaSource::new(
            &handle,
            client,
            video_id.to_string(),
            stream,
            None,
            None,
        );
        let stats = source.stats();
        let mss = symphonia::core::io::MediaSourceStream::new(Box::new(source), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("m4a");
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .unwrap_or_else(|e| {
                let fatal = stats.take_error();
                panic!("probe failed: {e}; fetcher error: {fatal:?}");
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

    /// Forces the direct HTTP path to receive 403 from a local server, then verifies the
    /// `yt-dlp -o -` stdout fallback streams, probes, and decodes audio packets.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires network access and yt-dlp"]
    async fn live_403_triggers_ytdlp_pipe_fallback_and_decodes() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use symphonia::core::codecs::DecoderOptions;
        use symphonia::core::formats::FormatOptions;
        use symphonia::core::meta::MetadataOptions;
        use symphonia::core::probe::Hint;

        // Minimal HTTP server that always answers 403 Forbidden.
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
        let client = Client::builder()
            .http1_only()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("reqwest client");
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
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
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
        assert!(decoded > 0, "expected decoded frames from fallback, got {decoded}");
    }
}
