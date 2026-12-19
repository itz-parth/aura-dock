use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use symphonia::core::io::MediaSource;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tracing::{debug, warn};

use crate::ytmusic::resolver::ResolvedStream;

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
    ) -> Self {
        Self::with_capacity(
            handle,
            client,
            video_id,
            initial_stream,
            re_resolve,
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
        buffer_capacity: usize,
    ) -> Self {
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
            )
            .await;
        });

        Self { shared }
    }

    /// Returns the total byte length if known.
    pub fn total_len(&self) -> Option<u64> {
        self.shared
            .state
            .lock()
            .ok()
            .and_then(|s| s.total_len)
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

            if state.eof {
                return Ok(0);
            }

            if let Some(err) = &state.error {
                return Err(io::Error::other(err.clone()));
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

        let target: i64 = match pos {
            SeekFrom::Start(offset) => i64::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Seek offset overflow"))?,
            SeekFrom::Current(delta) => (state.read_offset as i64)
                .checked_add(delta)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Seek offset overflow"))?,
            SeekFrom::End(delta) => {
                let total = state.total_len.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Cannot seek from end when stream length is unknown",
                    )
                })?;
                (total as i64)
                    .checked_add(delta)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Seek offset overflow"))?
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
        self.total_len().is_some()
    }

    fn byte_len(&self) -> Option<u64> {
        self.total_len()
    }
}

async fn run_fetcher(
    shared: Arc<SharedStream>,
    client: Client,
    video_id: String,
    mut current_url: String,
    mut current_headers: Vec<(String, String)>,
    re_resolve: Option<ReResolveFn>,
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

        let chunk_size = if initial_fetch { INITIAL_CHUNK_SIZE } else { CHUNK_SIZE };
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
            Ok(ChunkOutcome::Completed { total_bytes, reached_eof }) => {
                retries = 0;
                initial_fetch = false;
                if let Ok(mut state) = shared.state.lock() {
                    if state.generation == generation {
                        if let Some(total) = total_bytes {
                            state.total_len = Some(total);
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
                if re_resolves >= MAX_RE_RESOLVES {
                    set_fatal_error(
                        &shared,
                        generation,
                        format!("Stream URL rejected (HTTP {status}) after {MAX_RE_RESOLVES} re-resolves"),
                    );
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
                            set_fatal_error(
                                &shared,
                                generation,
                                format!("Failed to re-resolve expired stream URL: {err}"),
                            );
                            return;
                        }
                    }
                } else {
                    set_fatal_error(
                        &shared,
                        generation,
                        format!("Stream URL expired (HTTP {status}) without re-resolver"),
                    );
                    return;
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
    generation: u64,
) -> std::result::Result<ChunkOutcome, FetchError> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(FetchError::Fatal(format!(
            "Invalid stream URL (len={})",
            url.len()
        )));
    }
    let (request_url, range_header) = build_range_request(url, fetch_offset, range_end);
    let mut req = client.get(&request_url);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(rh) = range_header {
        req = req.header(reqwest::header::RANGE, rh);
    }
    let response = req
        .send()
        .await
        .map_err(|e| {
            if e.is_builder() {
                FetchError::Fatal(format!("Invalid stream URL / HTTP builder error: {e}"))
            } else {
                FetchError::Transient(format!("HTTP request error: {e}"))
            }
        })?;

    let status = response.status();
    if fetch_offset == 0 {
        if let Ok(mut probe) = shared.probe.lock() {
            probe.content_type = response.headers().get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()).map(str::to_owned);
            probe.prefix.clear();
        }
    }
    // Preserve the response prefix for diagnostics even when the server returns an error.
    if fetch_offset == 0 && !status.is_success() {
        let mut body = response.bytes_stream();
        while let Some(Ok(chunk)) = body.next().await {
            if let Ok(mut probe) = shared.probe.lock() {
                let remaining = 16usize.saturating_sub(probe.prefix.len());
                probe.prefix.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
                if probe.prefix.len() >= 16 {
                    break;
                }
            } else {
                break;
            }
        }
        return if status == StatusCode::FORBIDDEN || status == StatusCode::GONE {
            Err(FetchError::ExpiredUrl(status))
        } else if status == StatusCode::RANGE_NOT_SATISFIABLE {
            Ok(ChunkOutcome::Completed { total_bytes: None, reached_eof: true })
        } else {
            Err(FetchError::Transient(format!("Unexpected HTTP status: {status}")))
        };
    }
    if status == StatusCode::FORBIDDEN || status == StatusCode::GONE {
        return Err(FetchError::ExpiredUrl(status));
    }
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        return Ok(ChunkOutcome::Completed {
            total_bytes: None,
            reached_eof: true,
        });
    }
    if !status.is_success() {
        return Err(FetchError::Transient(format!("Unexpected HTTP status: {status}")));
    }

    let content_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok());
    let content_length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok());
    let (total_bytes, skip_prefix) =
        compute_range_metadata(status, content_range, content_length, fetch_offset);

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
                probe.prefix.extend_from_slice(&data[..remaining.min(data.len())]);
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
                    state.total_len = Some(total);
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

    Ok(ChunkOutcome::Completed {
        total_bytes,
        reached_eof: !received_any || skip_remaining > 0,
    })
}

fn set_fatal_error(shared: &Arc<SharedStream>, generation: u64, msg: String) {
    if let Ok(mut err_guard) = shared.last_error.lock() {
        *err_guard = Some(msg.clone());
    }
    if let Ok(mut state) = shared.state.lock() {
        if state.generation == generation {
            state.error = Some(msg);
            shared.cv.notify_all();
        }
    }
}

/// Builds `(request_url, optional_range_header)` for a byte-range chunk.
///
/// For `googlevideo.com` CDN URLs, YouTube expects `?range={start}-{end}` as a query
/// parameter rather than an HTTP `Range:` header. Non-GoogleVideo URLs use standard `Range:`.
fn build_range_request(url: &str, fetch_offset: u64, range_end: u64) -> (String, Option<String>) {
    let host_part = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split(&['/', '?'][..])
        .next()
        .unwrap_or("");
    if host_part.eq_ignore_ascii_case("googlevideo.com")
        || host_part.to_ascii_lowercase().ends_with(".googlevideo.com")
    {
        let sep = if url.contains('?') { '&' } else { '?' };
        (format!("{url}{sep}range={fetch_offset}-{range_end}"), None)
    } else {
        (
            url.to_string(),
            Some(format!("bytes={fetch_offset}-{range_end}")),
        )
    }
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
/// For an HTTP 200 response without `Content-Range` (e.g. googlevideo ignoring `?range=`),
/// the body starts at byte 0 and its full length comes from `Content-Length`. When a non-zero
/// offset was requested, `fetch_offset` leading bytes must be skipped before buffering.
fn compute_range_metadata(
    status: StatusCode,
    content_range: Option<&str>,
    content_length: Option<&str>,
    fetch_offset: u64,
) -> (Option<u64>, u64) {
    let mut total_bytes = parse_content_range_total(content_range);
    let mut skip_prefix = 0u64;
    if status == StatusCode::OK && content_range.is_none() {
        if total_bytes.is_none() {
            total_bytes = parse_content_length(content_length);
        }
        if fetch_offset > 0 {
            skip_prefix = fetch_offset;
        }
    }
    (total_bytes, skip_prefix)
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
        assert_eq!(
            out2,
            [6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]
        );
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
        let (total, skip) = compute_range_metadata(
            StatusCode::OK,
            None,
            Some("5000000"),
            524_288,
        );
        assert_eq!(total, Some(5_000_000));
        assert_eq!(skip, 524_288);

        // Offset 0: full body from the start, no prefix skipped.
        let (total0, skip0) = compute_range_metadata(StatusCode::OK, None, Some("1234"), 0);
        assert_eq!(total0, Some(1234));
        assert_eq!(skip0, 0);

        // Normal 206 response: total from Content-Range and no skip.
        let (total206, skip206) = compute_range_metadata(
            StatusCode::PARTIAL_CONTENT,
            Some("bytes 1024-2047/4096"),
            Some("1024"),
            1024,
        );
        assert_eq!(total206, Some(4096));
        assert_eq!(skip206, 0);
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
    fn build_range_request_uses_query_param_for_googlevideo() {
        let (url, hdr) = build_range_request(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=123&itag=140",
            0,
            262143,
        );
        assert_eq!(
            url,
            "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=123&itag=140&range=0-262143"
        );
        assert!(hdr.is_none());

        let (url2, hdr2) = build_range_request("https://cdn.example.com/audio.m4a", 1024, 2047);
        assert_eq!(url2, "https://cdn.example.com/audio.m4a");
        assert_eq!(hdr2.as_deref(), Some("bytes=1024-2047"));
    }
}
