# Architecture: Lightweight Rust Windows 11 YouTube Music Widget

## 1. Overview & Design Goals

A standalone, lightweight Windows 11 taskbar music player powered by the YouTube Music API. Clicking the taskbar trigger opens a compact, native flyout (similar to the Windows 11 Weather/Widgets flyout) with full playback controls, search, queue management, and OS media integration.

### Engineering Targets

* **Platform:** Windows 11 (`x86_64-pc-windows-msvc`)
* **Distribution:** Single portable `.exe` (\~8–15 MB, zero external DLLs)
* **Resource Footprint:**
  * **Idle (hidden):** 8–15 MB RAM, 0.0% CPU
  * **Playing (hidden):** 15–25 MB RAM, 0.2–0.8% CPU
  * **Playing (flyout open):** 25–45 MB RAM, 1–3% CPU
* **Responsiveness:** Flyout open latency `< 10 ms`; track seek latency `< 300 ms`; zero audio dropouts during UI interaction or network spikes.

---

## 2. System Topology & Threading Model

To guarantee glitch-free audio and 60 FPS UI while staying lightweight, the application is partitioned into **four isolated execution contexts** communicating strictly via bounded channels and lock-free ring buffers.

```text
+-----------------------------------------------------------------------------+
|  1. MAIN THREAD (UI & Win32 Message Loop)                                   |
|  - Slint (Software Renderer) Flyout Window                                  |
|  - System Tray Icon / Optional Taskbar Pill                                 |
|  - Win32 Hooks: Mica, Rounded Corners, DPI, Focus-Loss Hide, Theme Sync     |
+----------------------+--------------------------------^---------------------+
                       | UiCommand (tokio::mpsc, cap=64)| UiState (watch)
                       v                                |
+-----------------------------------------------------------------------------+
|  2. ASYNC CONTROLLER (Tokio Multi-Thread Runtime, 2 Worker Threads)         |
|  - YTMusic Client (Search, Playlists, Up Next / Radio)                      |
|  - Just-in-Time Stream URL Resolver + Pre-fetcher (T - 15s)                 |
|  - HTTP Range Chunk Fetcher -> Sync Bridge Buffer                           |
|  - Album Art Downloader + Downscaler + Bounded LRU Cache                    |
|  - Windows SMTC Bridge (souvlaki) + Config Persistence (config.toml)        |
+----------------------+--------------------------------^---------------------+
                       | AudioCommand (crossbeam, cap=16)| AudioEvent (crossbeam)
                       v                                |
+-----------------------------------------------------------------------------+
|  3. DECODER THREAD (Dedicated OS Thread)                                    |
|  - Symphonia Demuxer & Decoder (WebM/Opus, MP4/AAC)                         |
|  - Sample Rate Converter (rubato, if track Hz != WASAPI device Hz)          |
|  - Writes decoded f32 PCM frames into Lock-Free SPSC Ring Buffer            |
+---------------------------------------+-------------------------------------+
                                        | Lock-Free SPSC RingBuffer (ringbuf)
                                        | (~200ms of f32 PCM samples)
                                        v
+-----------------------------------------------------------------------------+
|  4. AUDIO OUTPUT CALLBACK (Real-Time OS Thread owned by CPAL / WASAPI)      |
|  - NEVER allocates, NEVER locks mutexes, NEVER does I/O                     |
|  - Reads f32 PCM from ringbuf, applies smooth volume ramp, outputs to DAC   |
+-----------------------------------------------------------------------------+
```

### Why 4 Contexts Instead of 3?

Separating the **Decoder Thread** from the **WASAPI Audio Callback** via a lock-free Single-Producer Single-Consumer (`ringbuf`) buffer is critical for real-time audio. If `symphonia` or an HTTP read stalls for 50ms, the WASAPI callback simply drains the \~200ms PCM buffer instead of crackling or stalling the Windows audio engine.

---

## 3. Recommended Tech Stack

| Layer | Crate(s) | Rationale |
| :--- | :--- | :--- |
| **GUI Framework** | `slint` (Software backend) | Native Windows 11 look, declarative `.slint` layouts, avoids the 20–40 MB GPU driver memory overhead of D3D/OpenGL contexts. |
| **Win32 & Windowing** | `windows`, `tray-icon`, `window-vibrancy` | Direct Win32 bindings for taskbar geometry, DPI, DWM rounded corners, Mica/Acrylic, DPAPI encryption, and single-instance mutex. |
| **Async Runtime** | `tokio` (2 workers), `reqwest` (rustls) | Lightweight async I/O; `rustls` avoids OpenSSL DLL dependencies. |
| **YouTube Music API** | `ytmapi-rs`, `rusty_ytdl` | `ytmapi-rs` handles InnerTube search/playlists/radio; `rusty_ytdl` resolves direct Opus/M4A stream URLs. |
| **Audio Pipeline** | `symphonia`, `cpal`, `ringbuf`, `rubato` | Pure-Rust decoding, WASAPI output, lock-free PCM transport, and high-quality resampling when device/track sample rates differ. |
| **OS Media & Keys** | `souvlaki`, `global-hotkey` | Windows SMTC (hardware media keys, lock screen, Action Center media card). |
| **Image & Cache** | `image`, `lru` | Downscales album art to `128x128` RGBA8 and bounds memory usage. |
| **Config & Logging** | `serde`, `toml`, `directories`, `winreg`, `tracing`, `tracing-appender` | `%APPDATA%` config, Startup registry key, and size-capped rolling logs. |

---

## 4. Core Data Models & Channel Contracts

Using explicit immutable snapshots and command enums eliminates shared `Arc<Mutex<...>>` contention across threads.

```rust
// --- Core Domain Types ---
pub struct TrackMetadata {
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Duration,
    pub thumbnail_url: String,
}

pub enum PlaybackStatus { Stopped, Buffering, Playing, Paused }
pub enum RepeatMode { Off, All, One }

// --- UI -> Async Controller (tokio::sync::mpsc, cap = 64) ---
pub enum UiCommand {
    Search { query: String },
    PlayTrack { track: TrackMetadata, replace_queue: bool },
    Enqueue(TrackMetadata),
    TogglePlayPause,
    Next,
    Previous,
    Seek(Duration),
    SetVolume(f32),          // 0.0..=1.0
    ToggleMute,
    ToggleShuffle,
    CycleRepeat,
    SetFlyoutVisible(bool),  // Pauses UI progress ticks when hidden
    UpdateConfig(AppConfig),
}

// --- Async Controller -> UI (tokio::sync::watch) ---
// Using `watch` ensures the UI always reads the latest state and never
// builds up a backlog of stale frames while the flyout is hidden.
pub struct UiState {
    pub status: PlaybackStatus,
    pub current_track: Option<TrackMetadata>,
    pub position: Duration,
    pub buffered_fraction: f32,
    pub volume: f32,
    pub is_muted: bool,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub queue: Vec<TrackMetadata>,
    pub queue_index: usize,
    pub search_results: Vec<TrackMetadata>,
    pub error_banner: Option<String>,
}

// --- Async Controller <-> Decoder Thread (crossbeam_channel) ---
pub enum AudioCommand {
    LoadAndPlay { source: HttpRangeMediaSource, format_hint: String },
    Pause,
    Resume,
    Seek(Duration),
    SetVolume(f32),
    Stop,
}

pub enum AudioEvent {
    PositionUpdate(Duration),
    Buffering(bool),
    TrackEnded,
    DeviceChanged,
    Error(String),
}
```

---

## 5. Key Sequence Flows

### 5.1 Playing a Track from Search

1. **UI Thread:** User clicks a search result $\rightarrow$ sends `UiCommand::PlayTrack`.
2. **Async Controller:**
   * Updates `UiState.status = Buffering` and pushes to `watch` channel.
   * Spawns concurrent tasks:
     1. Resolve direct audio stream URL (preferring `Opus/WebM` 128–160 kbps, fallback `M4A/AAC`).
     2. Fetch & downscale album art thumbnail (`128x128`) into LRU cache.
     3. Fetch YouTube Music "Up Next" / Radio tracks if queue is empty.
   * Constructs `HttpRangeMediaSource` (starts downloading first 256 KB chunk).
   * Sends `AudioCommand::LoadAndPlay` to Decoder Thread.
   * Updates Windows SMTC (`souvlaki`) with title, artist, and thumbnail.
3. **Decoder Thread:** Probes container via `symphonia`, initializes `rubato` resampler (if needed), and fills `ringbuf` with PCM frames.
4. **WASAPI Callback:** Begins draining `ringbuf` with a 10ms fade-in ramp to prevent audio clicks.

### 5.2 Seeking (Scrubbing the Progress Bar)

1. **UI Thread:** User drags slider; UI only updates local slider preview until mouse-up (debounced), then sends `UiCommand::Seek(target_time)`.
2. **Decoder Thread:** Receives `AudioCommand::Seek`:
   * Clears `ringbuf` (with a 5ms fade-out ramp).
   * Calls `symphonia::FormatReader::seek(SeekMode::Coarse, SeekTo::Time { ... })`.
   * `symphonia` invokes `Seek::seek(SeekFrom::Start(byte_offset))` on `HttpRangeMediaSource`.
3. **HttpRangeMediaSource:**
   * If `byte_offset` is already inside the in-memory ring buffer, moves read cursor instantly (`0 ms` network latency).
   * Otherwise, aborts the current HTTP stream task, flushes the buffer, and opens a new `reqwest` GET with `Range: bytes=<byte_offset>-`.

### 5.3 Gapless / Smooth Track Transitions

* When `position >= duration - 15s`, the Async Controller **pre-resolves** the next track's stream URL (avoiding the \~400–800ms resolution delay when the current track ends).
* On `AudioEvent::TrackEnded`, the controller immediately hands the pre-resolved stream to the Decoder Thread.

---

## 6. Component Deep-Dives

### 6.1 Windows 11 Flyout & Win32 Mechanics

Windows 11 removed native DeskBands, so the Weather-widget UX is implemented via a **Trigger + Persistent Hidden Flyout**:

* **DPI Awareness:** Embed a Windows application manifest in `build.rs` setting `<dpiAwareness>PerMonitorV2</dpiAwareness>`. All layout math uses physical pixels from Win32 APIs divided by `GetDpiForWindow(hwnd) / 96.0`.
* **Window Creation:**
  * Style: `WS_POPUP` (frameless), Extended Style: `WS_EX_TOOLWINDOW` (hides it from Alt+Tab and the taskbar).
  * Created once at startup and kept hidden (`ShowWindow(hwnd, SW_HIDE)`). Reopening takes `< 10 ms`.
* **Windows 11 Visual Polish (DWM):**
  * Rounded Corners: `DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND)`
  * Dark Mode Frame: `DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, is_dark)`
  * Backdrop: `window-vibrancy::apply_mica` (or `apply_acrylic` fallback) synced with Windows Light/Dark theme.
* **Smart Positioning Math:**
  1. On tray/trigger click, get cursor position via `GetCursorPos(&mut pt)`.
  2. Query `hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)` and `GetMonitorInfoW(hmon, &mut info)`.
  3. Use `info.rcWork` (screen area *excluding* the taskbar).
  4. Anchor flyout horizontally centered on `pt.x` (clamped to `[rcWork.left + 12, rcWork.right - width - 12]`) and vertically at `rcWork.bottom - height - 12`.
  5. Call `SetWindowPos(hwnd, HWND_TOPMOST, x, y, width, height, SWP_SHOWWINDOW)` and `SetForegroundWindow(hwnd)`.
* **Auto-Dismiss & Click-Toggle Debounce:**
  * Listen for `WM_ACTIVATE` where `LOWORD(wparam) == WA_INACTIVE` $\rightarrow$ call `ShowWindow(hwnd, SW_HIDE)` and record `last_hidden_at = Instant::now()`.
  * On tray icon click: if `last_hidden_at.elapsed() < 150ms`, ignore the click (prevents the flyout from hiding on focus-loss and immediately reopening on the same tray click).
* **Single-Instance Enforcement:**
  * Call `CreateMutexW(None, false, "Global\\RustYtmWidget_SingleInstance")` at startup.
  * If `GetLastError() == ERROR_ALREADY_EXISTS`, broadcast a custom `RegisterWindowMessageW("RustYtmWidget_Wake")` to open the existing instance's flyout and exit.

### 6.2 Seekable HTTP Streaming (`HttpRangeMediaSource`)

`symphonia` requires a synchronous `Read + Seek` source, while `reqwest` is asynchronous. Bridge them cleanly:

* **Internal Buffer:** A 3 MB circular byte buffer shared between a Tokio background download task (producer) and `HttpRangeMediaSource::read()` (consumer), synchronized via a `Condvar` + `Mutex` (only touched by the Decoder Thread, never the WASAPI callback).
* **Chunked Fetching:** Requests data in 256 KB–512 KB HTTP `Range` chunks to avoid YouTube's per-stream throttling and to keep idle network usage low.
* **Resilience:** If a chunk returns HTTP `403` (expired URL after \~6 hours) or drops due to Wi-Fi sleep/wake, the fetcher transparently asks the Async Controller to re-resolve the stream URL and resumes from the exact `byte_offset`.

### 6.3 Real-Time Audio Engine (`symphonia` + `cpal`)

* **Sample Rate Normalization:** YouTube Opus streams are 48,000 Hz, while many Windows Bluetooth/USB DACs run at 44,100 Hz. If `track_rate != device_rate`, pass decoded frames through `rubato::FftFixedInOut` on the Decoder Thread before pushing to `ringbuf`.
* **Click-Free Volume & Pause:** Store target volume in an `AtomicU32` (bit-cast `f32`). Inside the WASAPI callback, linearly interpolate `current_vol` toward `target_vol` over \~5ms (\~240 samples) to eliminate audible pops.
* **Audio Device Hot-Swap:** When headphones are unplugged or Bluetooth disconnects, `cpal`'s error callback fires `AudioEvent::DeviceChanged`. The Decoder Thread drops the dead `cpal::Stream`, queries the new default Windows audio device, and rebuilds the stream seamlessly without losing the current track position.

### 6.4 Memory Budget & Optimization Strategy

To stay within **15–25 MB RAM** during background playback:

| Subsystem | Target RAM | Enforcement Mechanism |
| :--- | :--- | :--- |
| Rust Runtime + Tokio (2 workers) | \~4–6 MB | Minimal Tokio features (`rt-multi-thread`, `net`, `time`, `sync`). |
| Slint UI (Software Renderer) | \~4–6 MB | No GPU context; UI progress ticks paused (`0 Hz`) when flyout is hidden. |
| Audio Stream & PCM Buffers | \~3.5 MB | 3 MB HTTP byte buffer + \~200ms `ringbuf` (\~150 KB). |
| Album Art LRU Cache | \~1.5 MB | Downscale all thumbnails to `128x128` RGBA8 (64 KB each); cap at 20 items. |
| YTMusic Metadata & Queue | \~1–2 MB | Cap search results to 25 items; cap playback history to 50 items. |
| **Total (Background Playing)** | **\~14–19 MB** | Verified via Windows Task Manager / Process Explorer Private Bytes. |

---

## 7. Security, Persistence & Observability

* **Config File (`%APPDATA%\ytm-widget\config.toml`):**
  * Stores `volume`, `shuffle`, `repeat`, `theme_mode` (`Auto | Light | Dark`), `audio_quality` (`Normal | High`), and `launch_on_startup`.
* **Auth Cookie Protection:**
  * If the user imports YTMusic browser cookies for Liked Songs/Playlists, encrypt the cookie string using **Windows DPAPI** (`CryptProtectData`) before writing to disk (`auth.bin`). This ties the secret to the current Windows user account without needing a master password.
* **Windows Startup Registry:**
  * Toggle `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\YtmWidget` pointing to `std::env::current_exe()`.
* **Logging:**
  * Use `tracing` + `tracing-appender` writing to `%LOCALAPPDATA%\ytm-widget\logs\app.log` (max 2 rotated files, 1 MB each) so bugs can be diagnosed without a console window.

---

## 8. Project Directory Structure

```text
rust-ytm-widget/
├── Cargo.toml                  # Dependencies + size-optimized release profile
├── build.rs                    # Embeds PerMonitorV2 DPI manifest & .ico resource
├── assets/
│   ├── app.ico                 # Tray & executable icon
│   └── app.manifest            # Windows 11 DPI & visual styles manifest
├── ui/                         # Slint declarative UI components
│   ├── main.slint              # Flyout shell, Mica background, tab bar, theme tokens
│   ├── now_playing.slint       # Album art, marquee title, seek bar, transport, volume
│   ├── search.slint            # Search box + virtualized results list
│   ├── queue.slint             # Up Next list + active track indicator
│   └── settings.slint          # Theme, startup toggle, audio quality, cookie import
└── src/
    ├── main.rs                 # Single-instance mutex, logging, thread/channel wiring
    ├── config.rs               # config.toml, DPAPI cookie storage, Startup registry
    ├── state.rs                # TrackMetadata, UiCommand, UiState, AudioCommand/Event
    ├── ui/
    │   ├── mod.rs              # Slint event loop, watch-channel polling, image binding
    │   ├── flyout.rs           # Win32 positioning, Mica, rounded corners, auto-hide
    │   └── theme.rs            # Registry Light/Dark read + WM_SETTINGCHANGE listener
    ├── ytmusic/
    │   ├── client.rs           # ytmapi-rs wrapper (search, playlists, Up Next)
    │   ├── resolver.rs         # Just-in-time Opus/M4A URL resolver + pre-fetcher
    │   ├── stream.rs           # HttpRangeMediaSource (async reqwest -> sync Read+Seek)
    │   └── art_cache.rs        # Thumbnail downloader, 128x128 resizer, LRU cache
    ├── audio/
    │   ├── decoder.rs          # Symphonia demux/decode + rubato resampler
    │   ├── output.rs           # CPAL WASAPI stream, ringbuf consumer, volume ramp
    │   └── queue.rs            # Queue state, shuffle order, repeat & history logic
    └── os/
        ├── tray.rs             # System tray icon, context menu, click debounce
        └── smtc.rs             # Windows SMTC (souvlaki) metadata & media key bridge
```

---

## 9. Release Optimization (`Cargo.toml`)

```toml
[profile.release]
opt-level = "z"      # Optimize aggressively for binary size
lto = true           # Full Link-Time Optimization across crates
codegen-units = 1    # Better dead-code elimination
strip = true         # Strip debug symbols from final .exe
panic = "abort"      # Remove stack unwinding tables
```

---

## 10. Phased Implementation Roadmap

### Phase 1: Headless CLI Player (Weeks 1–2)

* **Goal:** Validate YTMusic search, stream resolution, and audio playback without UI/Win32 complexity.
* **Deliverables:** `ytmusic/client.rs`, `ytmusic/resolver.rs`, basic `rodio` (or `symphonia` + `cpal`) playback from terminal commands (`search`, `play`, `pause`, `next`).

### Phase 2: Real-Time Audio & Seekable Streaming (Weeks 2–4)

* **Goal:** Implement the 4-context threading model and resilient HTTP `Range` seeking.
* **Deliverables:** `HttpRangeMediaSource`, `ringbuf` PCM pipeline, `rubato` resampling, queue/shuffle/repeat logic, and `T - 15s` URL pre-fetching.

### Phase 3: Windows 11 Flyout UI (Weeks 4–6)

* **Goal:** Build the Weather-widget UX.
* **Deliverables:** Slint views (`now_playing`, `search`, `queue`, `settings`), `tray-icon` trigger, Win32 `rcWork` positioning, Mica/rounded corners, and `WM_ACTIVATE` auto-hide with click debounce.

### Phase 4: OS Integration, Hardening & Packaging (Weeks 6–7)

* **Goal:** Daily-driver polish and resource verification.
* **Deliverables:** `souvlaki` SMTC media keys, Light/Dark theme sync, DPAPI cookie storage, Startup registry toggle, single-instance mutex, and `--release` `.exe` profiling.