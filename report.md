# Aura-Dock — Project Report

| | |
|---|---|
| **Project (folder)** | `Aura-Dock` |
| **Crate name** | `rust-ytm-widget` v0.1.0 (Rust edition 2021) |
| **Product name** | Aura-Dock — "Lightweight Windows 11 YouTube Music taskbar flyout widget" |
| **Report date** | 2026-12-19 |
| **Location** | `C:\Users\Partha\Documents\codes\Aura-Dock` |
| **Version control** | None (directory is **not** a git repository; no `.gitignore`, CI, README, or LICENSE present) |
| **Code size** | ~6,029 lines across 24 `.rs`/`.slint` files (4,102 Rust, 1,219 Slint UI, plus build script) |
| **Latest build** | `target\release\rust-ytm-widget.exe` — 17.08 MB, built 2026-12-19 11:46 (debug build: 75.63 MB) |

---

## 1. Executive Summary

Aura-Dock is a standalone, single-binary Windows 11 desktop application that embeds a compact YouTube Music player in a **taskbar-anchored flyout** (modeled on the Windows 11 Weather/Widgets flyout). It is triggered from a system-tray icon, plays tracks streamed from YouTube Music, and integrates with the OS through System Media Transport Controls (SMTC), the system tray, and Windows light/dark theme sync.

The implementation faithfully follows the in-repo design document `windows-11-rust-ytmusic-widget-architecture.md` and realizes essentially all of its four roadmap phases:

- **UI:** Slint declarative UI rendered with the **software backend** (no GPU context), themed with Mica/Acrylic backdrops, DWM rounded corners, and PerMonitorV2 DPI.
- **Music:** YouTube Music search / Up Next radio via `ytmapi-rs`, direct stream URL resolution via `yt-dlp` (primary) with `rusty_ytdl` (fallback), and a fully custom **async-HTTP → sync seekable media source** bridge.
- **Audio:** A dedicated decoder thread (Symphonia + rubato resampler) feeding a lock-free PCM ring buffer consumed by a real-time CPAL/WASAPI callback — the classic 4-context real-time audio topology.
- **OS integration:** Single-instance mutex + wake broadcast, system tray with context menu, SMTC media-key/lock-screen integration, DPAPI-encrypted cookie auth, HKCU Run startup toggle, and rolling file logs.

The release binary is **17.08 MB**, slightly above the design doc's 8–15 MB target but a reasonable result for a feature-complete player with LTO + size-optimized profile enabled. Unit-test coverage exists for the pure-logic modules (15 tests), and the codebase is consistently documented with doc comments and SAFETY notes around all `unsafe` blocks.

**Overall maturity:** functional and architecturally complete for a v0.1.0; the main gaps are polish items (dead `buffered_fraction` binding, unused playlist API, no persistence of queue/state across restarts, no CI/version control) rather than structural deficiencies.

---

## 2. Product Overview

### 2.1 What the app does

1. Runs as a single instance; creates a hidden system-tray icon (custom `app.ico`) and a hidden frameless flyout window.
2. Left-clicking the tray icon toggles a **380×540 logical-pixel flyout** positioned above the taskbar, centered horizontally on the cursor, snapped to the nearest monitor's work area.
3. The flyout has four tabs:
   - **Now Playing** — 128×128 album art, title/artist/album, debounced seek bar with buffered fraction, transport controls (shuffle, previous, play/pause, next, repeat Off/All/One), volume slider with mute.
   - **Search** — free-text YouTube Music song search (capped at 25 results), per-row Play and Enqueue (+) buttons.
   - **Queue** — "Up Next" list with active-track indicator, click-to-play; auto-populated from YTMusic radio/Up-Next when playback starts from a sparse queue.
   - **Settings** — theme (Auto/Light/Dark), audio quality (Normal ~64 kbps / High 128–160 kbps), launch-on-startup toggle, and a DPAPI cookie import/clear box for authenticated YTMusic access.
4. Playback: resolves a direct audio stream URL, streams it via HTTP Range into a 3 MB circular buffer, decodes (M4A/AAC preferred, WebM/Opus fallback), resamples if needed, and plays through WASAPI with click-free volume ramps.
5. OS integration: hardware media keys / lock screen / Action Center card via SMTC (play, pause, next, previous, seek, relative ±10 s seek, stop→pause), tray tooltip shows the current track, tray menu mirrors transport controls, and the app hides automatically on focus loss.
6. Error surfacing: a dismissible red error banner inside the flyout for search failures, stream resolution failures, decoder errors, etc.

### 2.2 Design goals (from the architecture document)

| Goal | Target | Status in code |
|---|---|---|
| Platform | Windows 11, `x86_64-pc-windows-msvc` | ✅ Win32-specific code with `#[cfg(windows)]` + non-Windows stubs |
| Distribution | Single portable `.exe`, no external DLLs | ✅ rustls (no OpenSSL); ⚠️ optional external dependency on `yt-dlp.exe`/`deno.exe` if present (falls back to `rusty_ytdl`) |
| Idle RAM / CPU | 8–15 MB / 0.0 % | Plausible by design (0 Hz UI polling when hidden, sleeper wake thread); not measured in-repo |
| Playing (hidden) RAM / CPU | 15–25 MB / 0.2–0.8 % | Not measured in-repo |
| Flyout open latency | < 10 ms | ✅ Window created once at startup and kept hidden; show is a `SetWindowPos` call |
| Seek latency | < 300 ms | ✅ In-buffer seeks are 0 ms network; out-of-buffer seeks abort + re-Range-GET |
| Audio dropouts | Zero during UI/network spikes | ✅ 200 ms PCM ring buffer decouples decoder from real-time callback |
| Binary size | ~8–15 MB | ⚠️ Release binary is 17.08 MB |

---

## 3. Repository Layout

```text
Aura-Dock/
├── Cargo.toml                                 # deps + size-optimized release profile
├── Cargo.lock                                 # pinned dependency graph
├── build.rs                                   # Slint compile + Windows icon/manifest embedding
├── windows-11-rust-ytmusic-widget-architecture.md   # 329-line design/architecture document
├── assets/
│   ├── app.ico                                # 4.2 KB tray/exe icon (32×32, decodable DIB/PNG)
│   └── app.manifest                           # PerMonitorV2 DPI + common-controls + Win10/11 compat
├── ui/                                        # Slint declarative UI (1,219 lines)
│   ├── main.slint                             # Flyout shell: window, tab bar, error banner, 192 lines
│   ├── now_playing.slint                      # Art, seek bar, transport, volume — 346 lines
│   ├── search.slint                           # Search box + results list — 139 lines
│   ├── queue.slint                            # Theme global + TrackItem struct + queue list — 107 lines
│   └── settings.slint                         # Theme/quality/startup/cookies — 235 lines
├── src/                                       # Rust source (4,102 lines)
│   ├── main.rs                                # Bootstrap, single-instance, logging, controller — 785 lines
│   ├── state.rs                               # Domain types, UiCommand/UiState, AudioCommand/Event — 177 lines
│   ├── config.rs                              # config.toml, DPAPI auth.bin, Run registry — 202 lines
│   ├── ui/
│   │   ├── mod.rs                             # Slint wiring, watch polling, state→UI mapping — 492 lines
│   │   ├── flyout.rs                          # Win32 flyout: styles, DWM, positioning, hooks — 330 lines
│   │   └── theme.rs                           # Registry light/dark read + WM_SETTINGCHANGE — 56 lines
│   ├── ytmusic/
│   │   ├── client.rs                          # ytmapi-rs wrapper: search/playlist/watch-playlist — 192 lines
│   │   ├── resolver.rs                        # yt-dlp + rusty_ytdl URL resolution, T-15s prefetch — 443 lines
│   │   ├── stream.rs                          # HttpRangeMediaSource (async→sync Read+Seek) — 584 lines
│   │   ├── art_cache.rs                       # 128×128 RGBA8 LRU thumbnail cache — 138 lines
│   │   └── mod.rs
│   ├── audio/
│   │   ├── decoder.rs                         # Symphonia decode + rubato resample thread — 620 lines
│   │   ├── output.rs                          # CPAL/WASAPI callback, volume ramp — 167 lines
│   │   ├── queue.rs                           # Queue, shuffle order, repeat, history — 344 lines
│   │   └── mod.rs
│   └── os/
│       ├── tray.rs                            # System tray icon/menu/debounce + ICO decoder — 243 lines
│       ├── smtc.rs                            # souvlaki SMTC bridge — 208 lines
│       └── mod.rs
└── target/                                    # Build artifacts (debug + release exes)
```

Notably **absent**: `README.md`, `LICENSE`, `.gitignore`, `.git/`, CI workflows, `tests/` integration directory (tests are inline `#[cfg(test)]` modules), and any packaging scripts (e.g., WiX/NSIS).

---

## 4. Technology Stack

Direct dependencies from `Cargo.toml` (resolved versions from `Cargo.lock`):

| Layer | Crate (requested → resolved) | Role |
|---|---|---|
| GUI | `slint` 1.8 → **1.19.1** (features: `backend-winit`, `renderer-software`, `compat-1-2`, `raw-window-handle-06`) | Declarative UI, **software renderer** (no GPU context; enables transparency + low footprint) |
| Win32 | `windows` 0.58 (0.58.0; note lock also contains transitive 0.44.0 / 0.54.0 / 0.62.2 from other crates) | DWM, GDI/monitor geometry, HiDPI, DPAPI, mutexes, window styling |
| Tray | `tray-icon` 0.19 → 0.19.3 | System tray icon + context menu |
| Vibrancy | `window-vibrancy` 0.5 → 0.5.3 | Mica (Acrylic fallback) backdrops |
| Window handles | `raw-window-handle` 0.6 | Extract the Win32 `HWND` from Slint/winit |
| Async | `tokio` 1.40 → 1.54.2 (`rt-multi-thread`, `net`, `time`, `sync`, `macros`) | 2-worker runtime for controller + fetchers |
| HTTP | `reqwest` 0.12 → 0.12.28 (**rustls-tls**, `stream`) | Range-chunk fetching, thumbnails; TLS without OpenSSL DLLs |
| YTMusic API | `ytmapi-rs` 0.2 → 0.2.4 | InnerTube search, playlists, watch-playlist (radio) |
| Stream resolution | `rusty_ytdl` 0.7 → 0.7.4 | Fallback direct-URL resolution |
| Decode | `symphonia` 0.5 → 0.5.5 (isomp4, aac, mkv, ogg, vorbis, mp3) | Pure-Rust demux/decode |
| Audio out | `cpal` 0.15 → 0.15.3 | WASAPI default output stream |
| PCM transport | `ringbuf` 0.4 → 0.4.8 | Lock-free SPSC f32 ring buffer (~200 ms) |
| Resample | `rubato` 0.15 → 0.15.0 | FFT fixed in/out rate conversion |
| Channels | `crossbeam-channel` 0.5 | Controller ↔ decoder-thread commands/events |
| OS media | `souvlaki` 0.8 → 0.8.3 | Windows SMTC (media keys, lock screen, media card) |
| Images | `image` 0.25 → 0.25.10 (jpeg, png, webp) | Thumbnail decode + ICO parsing |
| Cache | `lru` 0.12 → 0.12.5 | Bounded album-art LRU |
| Config | `serde` + `toml` 0.8, `directories` 5.0 | `%APPDATA%` config.toml |
| Registry | `winreg` 0.52 | Startup Run key, theme detection |
| Logging | `tracing` + `tracing-subscriber` (env-filter) + `tracing-appender` | Rolling daily logs |
| Errors/util | `anyhow` 1.0, `thiserror` 1.0 (declared, unused in code), `rand` 0.8 | Error handling, shuffle RNG |
| Build | `slint-build` 1.8, `winresource` 0.1 | UI codegen, exe resource embedding |

Design choices worth calling out:

- **rustls everywhere** keeps the distribution DLL-free.
- **Slint software renderer** trades some rendering speed for zero GPU driver memory and easy per-pixel transparency over the Mica/Acrylic backdrop.
- **`thiserror` is declared but never used** — all error handling is `anyhow::Result` + `Context`.
- **`global-hotkey`** appears in the architecture doc's stack table but was **not** adopted; media-key control comes exclusively through SMTC.

---

## 5. Architecture

### 5.1 Four-context threading model

The application partitions work into four isolated execution contexts communicating only via bounded channels and the lock-free ring buffer (mirroring §2 of the architecture doc):

```text
┌─ 1. MAIN THREAD (Slint UI + Win32 message loop) ─────────────────────────┐
│  • Slint software-rendered flyout (created once, kept hidden)            │
│  • SystemTray (must live on the Win32 message-loop thread)               │
│  • WndProc hook: WM_ACTIVATE auto-hide, WM_CLOSE→hide,                   │
│    WM_SETTINGCHANGE theme sync, single-instance wake message             │
│  • DWM rounded corners + dark mode, Mica/Acrylic backdrop                │
│  • UI state polling @10 Hz only while flyout visible (0 Hz hidden)       │
└──────┬ UiCommand (tokio mpsc, cap 64)          ▲ UiState (tokio watch) ──┘
       │                                         │ (10 Hz poll while visible)
┌──────▼─ 2. ASYNC CONTROLLER (tokio, 2 workers, "aura-dock-tokio") ───────┐
│  • run_controller(): select! over UI cmds / internal msgs / 40 ms tick   │
│  • YtMusicClient (search, watch-playlist), StreamResolver (+T-15s        │
│    prefetch), ArtCache (LRU), QueueManager, SmtcManager, config I/O      │
│  • Spawns per-track tasks: stream resolve, art fetch, up-next fetch      │
│  • Internal ControllerMsg channel (mpsc, cap 32)                         │
│  • Loads SMTC once the UI thread reports the flyout HWND                 │
└──────┬ AudioCommand (crossbeam, cap 16)         ▲ AudioEvent (crossbeam, cap 64)
       │                                          │
┌──────▼─ 3. DECODER THREAD ("aura-audio-decoder", dedicated OS thread) ───┐
│  • Symphonia probe/demux/decode (M4A/AAC or WebM/Opus)                   │
│  • rubato FftFixedInOut resampler + channel adaptation (1↔2, n→m)        │
│  • Pushes f32 PCM into lock-free HeapRb (~200 ms @48 kHz stereo ≈ 76.8 KB)│
└──────────────────────────────┬ ringbuf (SPSC) ────────────────────────────┘
┌──────────────────────────────▼─ 4. WASAPI REAL-TIME CALLBACK (CPAL) ─────┐
│  • Zero allocation, zero locks, zero I/O per callback                    │
│  • Lock-free atomics for volume/paused; ~8 ms linear gain ramp           │
│  • Emits silence while paused/faded; device-change error → hot-swap      │
└───────────────────────────────────────────────────────────────────────────┘
```

A fifth small helper thread, **`ui-control-wake`**, blocks on the flyout-control channel (0 % CPU) and wakes the Slint event loop via `slint::invoke_from_event_loop` when tray/single-instance events arrive — this is what keeps hidden-idle CPU at ~0 %.

### 5.2 Channel contracts (`src/state.rs`)

| Channel | Type / capacity | Direction | Payload |
|---|---|---|---|
| UI commands | `tokio::sync::mpsc`, 64 | UI/tray/SMTC → controller | `UiCommand` (18 variants: Search, PlayTrack, Enqueue, PlayQueueIndex, TogglePlayPause, Play, Pause, Next, Previous, Seek, SetVolume, ToggleMute, ToggleShuffle, CycleRepeat, SetFlyoutVisible, UpdateConfig, SaveAuthCookies, ClearAuthCookies, Quit) |
| UI state | `tokio::sync::watch` | controller → UI | `UiState` snapshot (latest-wins; no stale backlog while hidden) |
| Internal controller messages | `tokio::sync::mpsc`, 32 | spawned tasks → controller loop | `ControllerMsg` (SearchDone, ArtLoaded, UpNextLoaded, StreamReady{gen}, StreamFailed{gen}) |
| Audio commands | `crossbeam`, 16 | controller → decoder thread | `AudioCommand` (LoadAndPlay, Pause, Resume, Seek, SetVolume, Stop) |
| Audio events | `crossbeam`, 64 | decoder thread → controller | `AudioEvent` (PositionUpdate, Buffering, TrackEnded, DeviceChanged, Error) |
| Flyout control | `crossbeam`, 16 | main thread → UI thread | `FlyoutControl` (Toggle, Show, Hide, Quit) |
| HWND handoff | `crossbeam`, 1 | UI thread → controller | flyout `isize` (for SMTC attach) |

Key domain types: `TrackMetadata` (video_id, title, artist, album, duration, thumbnail_url), `PlaybackStatus` (Stopped/Buffering/Playing/Paused), `RepeatMode` (Off/All/One with `next()` cycle), `ThemeMode` (Auto/Light/Dark), `AudioQuality` (Normal/High, default High), `AppConfig`, `AlbumArtRgba` (128×128 RGBA8 with `Arc<[u8]>` pixels for zero-copy `watch` sharing).

**Race-safety pattern:** every track load carries a monotonically increasing generation counter (`load_gen: AtomicU64`). `StreamReady`/`StreamFailed` messages from resolved streams are discarded unless `load_gen` still matches, so rapid track switching can never play a stale stream.

### 5.3 Key sequence flows (as implemented)

**Play from search** — UI sends `PlayTrack{replace_queue:true}` → controller queues it, bumps generation, sets status `Buffering`, updates SMTC + tray tooltip → spawns three concurrent tasks: (1) resolve stream URL → build `HttpRangeMediaSource` (which immediately starts a 256 KB Range fetch) → `ControllerMsg::StreamReady`; (2) fetch + downscale album art to the LRU cache → `ArtLoaded`; (3) fetch Up-Next radio if queue has ≤1 item → `UpNextLoaded`. On `StreamReady` the controller forwards `AudioCommand::LoadAndPlay` to the decoder; the decoder probes Symphonia, builds the resampler if `src_rate != device_rate`, and starts filling the ring buffer; the WASAPI callback fades in over ~8 ms.

**Seek** — the Slint seek bar is drag-debounced (only fires `seek-requested` on pointer-up) → `UiCommand::Seek` → `AudioCommand::Seek` → decoder clears pending PCM, resets the resampler, and calls `symphonia FormatReader::seek(SeekMode::Coarse, …)`, which lands on `HttpRangeMediaSource::seek`. If the target byte offset is inside the 3 MB circular buffer it is an instant cursor move (0 ms network); otherwise the buffer is reset at the target, a generation bump aborts the in-flight chunk fetch, and the fetcher issues a fresh `Range: bytes=<offset>-` GET.

**Gapless transition** — on every throttled `PositionUpdate` (200 ms), the controller calls `StreamResolver::maybe_prefetch`: when `position + 15 s ≥ duration`, it spawns a background resolve of `peek_next()` (shuffle/repeat-aware) and caches the result. On `AudioEvent::TrackEnded` the next track resolves from cache almost instantly.

**Track-ended / repeat semantics** — `QueueManager::advance_next(manual_skip)`: with `RepeatMode::One` and `manual_skip=false` the same track is returned again; a manual Next skips forward. Shuffle uses a permutation order rebuilt to keep the current track first; `RepeatMode::All` reshuffles a full pass on wrap.

---

## 6. Module Deep-Dives

### 6.1 `src/main.rs` — bootstrap & async controller (785 lines)

- **Startup sequence:** single-instance check → rolling-file logging init → load `config.toml` + probe for `auth.bin` → build 2-worker tokio runtime → create all channels → spawn decoder thread → create `SystemTray` (stored in a thread-local `MAIN_TRAY`, kept on the main thread) → spawn `run_controller` → run Slint UI loop → shutdown (drop tray, 2 s runtime timeout).
- **Single instance** (`ensure_single_instance`): `CreateMutexW("Global\RustYtmWidget_SingleInstance")`; if `ERROR_ALREADY_EXISTS`, broadcasts registered window message `RustYtmWidget_Wake` via `SendNotifyMessageW(HWND_BROADCAST, …)` and exits `Ok(())`. The running instance's WndProc hook sets `wake_requested`, and the UI shows the flyout at the cursor. A `SingleInstanceGuard` RAII type closes the handle on drop.
- **Logging** (`init_logging`): `tracing-appender` `RollingFileAppender` with **daily rotation, max 2 files**, prefix `app`, suffix `log`, in `%LOCALAPPDATA%\ytm-widget\logs`; non-blocking writer; `EnvFilter` from `RUST_LOG` defaulting to `info`.
- **`run_controller`**: the heart of the app — a `tokio::select!` loop over (a) UI commands, (b) internal task messages, (c) a **40 ms tick** (`MissedTickBehavior::Skip`) that attaches SMTC when the HWND arrives, polls tray events, and drains `AudioEvent`s (position updates also drive the T-15 s prefetch and SMTC position sync; `Buffering` events flip status; `TrackEnded` advances the queue; `DeviceChanged` logs; `Error` sets the banner).
- **Command handling details:** `SetVolume` clamps, persists config, clears mute; `Previous` restarts the track if position > 3 s, else goes to the previous queue item; `UpdateConfig` reconciles the startup registry key, shuffle/repeat, and persists; `SaveAuthCookies`/`ClearAuthCookies` swap the `YtMusicClient` live; `Quit` stops audio and asks the UI to quit the event loop.
- **Tray bridges** (`update_tray_status/tooltip/flyout_visible`, `poll_tray_on_main_thread`): all tray mutation is marshalled onto the Slint event loop via `invoke_from_event_loop`; the poll is skipped entirely when both tray event receivers are empty.
- `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` — release builds get no console window.

### 6.2 `src/state.rs` — contracts (177 lines)

Pure data module: all shared enums/structs listed in §5.2, plus `UiState` fields (`current_art`, `is_searching`, `has_auth_cookies`, `error_banner`, …) and `AppConfig` defaults (volume 0.8, quality High, theme Auto). Serde derives on config-adjacent types enable TOML persistence.

### 6.3 `src/config.rs` — persistence & OS identity (202 lines)

- **Paths:** `%APPDATA%\ytm-widget\config.toml` (config), `%APPDATA%\ytm-widget\auth.bin` (DPAPI-encrypted cookies), `%LOCALAPPDATA%\ytm-widget\logs\` (logs).
- **Load/save:** TOML with `#[serde(default)]` forward-compat; volume clamped on load; parse failures fall back to defaults with a warning. `launch_on_startup` is **re-read from the registry on every load** (registry is the source of truth, config file value is ignored).
- **DPAPI:** `save_auth_cookies`/`load_auth_cookies` use `CryptProtectData`/`CryptUnprotectData` with `CRYPTPROTECT_UI_FORBIDDEN`, binding the secret to the current Windows user; empty input clears the file; non-Windows stubs return errors/None. All `unsafe` blocks carry SAFETY comments and `LocalFree` the output blobs.
- **Startup:** `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\YtmWidget` = quoted `current_exe()` path; delete is tolerant of `NotFound`.

### 6.4 `src/ytmusic/` — YouTube Music integration

**`client.rs` (192 lines)** — `YtMusicClient` wraps `ytmapi-rs` with an internal `YtSession` enum (`Authenticated(YtMusic<BrowserToken>)` | `Unauthenticated(YtMusic<NoAuthToken>)`). Cookie init failure gracefully degrades to unauthenticated. `search()` maps InnerTube results to `TrackMetadata` capped at `MAX_SEARCH_RESULTS = 25`, picking the largest thumbnail; `get_playlist()` handles Song/Video/UploadSong playlist items (Episode filtered out); `get_watch_playlist()` fetches radio/Up-Next seeded by a video id. Helpers: `parse_duration_str` ("M:SS"/"H:MM:SS"/"SS") and `select_best_thumbnail`. ⚠️ `get_playlist`, `set_cookies`, and `is_authenticated` are currently **not called** by the controller (playlist browsing UI does not exist; cookie swaps rebuild the client instead).

**`resolver.rs` (443 lines)** — `StreamResolver` with two-level resolution:

1. **Primary: `yt-dlp` subprocess** (`resolve_via_ytdlp`, run via `spawn_blocking`). Locates `yt-dlp.exe` on `PATH` or in WinGet `Links`/`Packages` dirs (`find_executable`), similarly locates `deno.exe` (needed by modern yt-dlp for YouTube's JS challenge) and injects its directory into the child `PATH`. Runs with `CREATE_NO_WINDOW`, `--no-playlist --no-warnings --print "%(ext)s\t%(abr)s\t%(filesize)s\t%(url)s"`, and quality-dependent selectors (`bestaudio[ext=m4a]/…` for High; `bestaudio[ext=m4a][abr<=140]/…` for Normal). Parses the TSV line and validates the URL is http(s).
2. **Fallback: `rusty_ytdl`** (`resolve_via_rusty_ytdl`) with a custom `select_best_audio_format`: audio-only formats, **M4A/AAC preferred** (native Symphonia 0.5 support), then Opus/WebM, then anything; quality-aware bitrate picking (High → 128–160 kbps sweet spot else highest; Normal → closest to 128 kbps), with `choose_format` as last resort.

Caching/prefetch: resolved URLs get a conservative **5-hour TTL** (`STREAM_URL_TTL`, YouTube's real expiry ~6 h); `maybe_prefetch` triggers at **T-15 s** (`PREFETCH_LEAD_TIME`) using `should_prefetch(position, duration)`, guarded by an in-flight dedupe map so the same track is never resolved twice concurrently. Both failure paths log and the controller surfaces a banner.

**`stream.rs` (584 lines)** — the async→sync bridge, `HttpRangeMediaSource`:

- Implements `std::io::Read + Seek` **and** Symphonia's `MediaSource` (`is_seekable`/`byte_len`).
- Backed by a **3 MB circular byte buffer** (`RingBufferState`: head/len/buffer_start_offset/read_offset/total_len/eof/error/generation/closed) guarded by a `Mutex` + `Condvar`, plus a tokio `Notify` for seek wakeups. Producer = background fetcher task; consumer = decoder thread only (never the WASAPI callback).
- Fetcher loop (`run_fetcher`): waits for ≥16 KiB free space, issues `Range: bytes=<end>-<end+256KB-1>` GETs (`CHUNK_SIZE = 256 KiB`), streams bytes into the buffer with backpressure sleeps, and parses `Content-Range` totals. Error taxonomy: `ExpiredUrl` (HTTP 403/410 → invoke the `ReResolveFn` callback for a fresh URL, up to unbounded re-resolves on expiry), `Transient` (up to `MAX_CHUNK_RETRIES = 3` with 250 ms·n backoff, then up to `MAX_RE_RESOLVES = 2` URL re-resolves, then fatal), `Fatal` (bad URL/builder errors). `416 Range Not Satisfiable` is treated as EOF. A generation counter makes seeks abort stale chunk work; `Drop` closes the source and wakes all waiters.
- `buffered_fraction()` is implemented (fraction of total length buffered) but **never called** by the controller — see §9 gaps.
- Unit tests: circular-buffer wrap + in-buffer seek arithmetic; `Content-Range` parsing.

**`art_cache.rs` (138 lines)** — `ArtCache`: thread-safe `LruCache<String, AlbumArtRgba>` capped at **20 items** (~1.28 MB). `get_or_fetch` downloads (shared 20 s-timeout reqwest client), decodes JPEG/PNG/WebP on `spawn_blocking`, and `resize_to_fill`s to **128×128** with Triangle filtering into `Arc<[u8]>` pixels. Tests verify LRU eviction order and downscale output dimensions.

### 6.5 `src/audio/` — real-time audio engine

**`queue.rs` (344 lines)** — `QueueManager`: plain `Vec<TrackMetadata>` + index, a shuffle permutation (`shuffle_order`/`shuffle_pos`), repeat mode, and a `VecDeque` history capped at **`MAX_HISTORY_LEN = 50`**. Operations: `play_track` (replace-queue or play-next), `enqueue` (shuffle-aware random insertion point), `append_up_next` (dedupes by video_id), `play_index`, `peek_next` (repeat/shuffle-aware, non-mutating — feeds prefetch), `advance_next(manual_skip)`, `previous` (wraps under Repeat All). Shuffle rebuilds keep the current track pinned first. Five unit tests cover repeat-off termination, repeat-all wrap both directions, repeat-one semantics (loop on natural end vs. skip on manual), full-coverage shuffle, and history capping.

**`decoder.rs` (620 lines)** — dedicated thread `aura-audio-decoder`:

- Owns the Symphonia `FormatReader`/`Decoder`, an optional `TrackResampler` (rubato `FftFixedInOut`, 1024-frame chunks, with interleave/de-interleave staging and a `process_partial` flush at EOF), the `HeapProd<f32>` producer half, and the `AudioOutput` handle.
- Loop: handle device hot-swaps → drain commands (blocking `recv` when idle/paused, `try_recv` while decoding) → flush pending PCM into the ring buffer (8 ms sleeps when full so commands stay responsive) → decode the next packet.
- `load_and_play`: emits `Buffering(true)`, ensures output, probes with an extension/MIME hint from the resolver, selects the first non-NULL codec track, builds decoder + resampler (only when `src_rate != device_rate`), then emits `Buffering(false)` + `PositionUpdate(0)`.
- `decode_next_packet`: handles `UnexpectedEof` (flush resampler tail → `TrackEnded`), `ResetRequired` (decoder reset), corrupt-frame skips, and mid-stream sample-rate changes (resampler re-creation). Emits throttled `PositionUpdate`s every **200 ms** from packet timestamps.
- Channel adaptation (`adapt_channels`): mono→stereo duplication, stereo→mono averaging, and generic n→m truncation/zero-fill.
- Ring buffer sized for **200 ms** at 48 kHz stereo (19,200 samples ≈ 76.8 KB); `wait_for_ringbuf_drain` lets the tail play out on track end while still waking on new commands.
- `rebuild_output` drops the old WASAPI stream, reopens the default device, and re-creates the resampler for the new device rate/channels — the hot-swap path for unplugged headphones/Bluetooth.

**`output.rs` (167 lines)** — CPAL/WASAPI output:

- `OutputControls`: lock-free shared state read by the real-time callback — target volume as `AtomicU32` (bit-cast f32), `AtomicBool` paused, `AtomicBool` device-changed (set by the CPAL error callback, which also emits `AudioEvent::DeviceChanged`).
- `AudioOutput::open_default` negotiates the device's default config (F32/I16/U16 sample formats all supported) and starts the stream immediately.
- `CallbackState::fill_buffer` — the real-time callback: **zero allocations, zero locks, zero I/O**; per-frame linear volume ramp over **~8 ms** (`RAMP_DURATION_SECS = 0.008`) toward target (or 0 when paused); while paused-and-faded it emits silence **without consuming** the ring buffer (pause holds position); samples are clamped to [-1, 1] and converted via `FromSample`. Starts at gain 0 for a click-free fade-in.

### 6.6 `src/os/` — Windows integration

**`tray.rs` (243 lines)** — `SystemTray`:

- Builds the icon from `assets/app.ico` via a **hand-rolled ICO decoder** (`decode_ico_to_rgba`): validates the ICON header, reads the first `ICONDIRENTRY, handles both PNG-compressed entries (via the `image` crate) and 32bpp bottom-up BGRA DIBs (converted to top-down RGBA with overflow checks). Tests assert the shipped `app.ico` decodes to 32×32 and that the debounce predicate works.
- Context menu: *Show/Hide Aura-Dock* (label swaps with visibility), separator, *Play/Pause* (label swaps Play/Pause with status), *Next Track*, *Previous Track*, separator, *Quit*; `with_menu_on_left_click(false)` so left-click toggles the flyout instead.
- `poll_actions(last_hidden_at)` drains `TrayIconEvent` (left-button-up → ToggleFlyout, subject to the **150 ms** `CLICK_TOGGLE_DEBOUNCE`) and `MenuEvent`s into `TrayAction`s. ⚠️ The controller currently always passes `None` for `last_hidden_at` (main.rs), so tray-side debouncing is inert; the effective debounce lives in `FlyoutWindow::toggle()` reading shared state (see §9).
- Tooltip/label updaters: `set_tooltip` (current track), `set_playback_status`, `set_flyout_visible`.

**`smtc.rs` (208 lines)** — `SmtcManager` over `souvlaki`:

- `PlatformConfig { dbus_name: "aura_dock", display_name: "Aura-Dock", hwnd: Some(flyout_hwnd) }`; rejects null HWNDs.
- `attach` forwards SMTC events into the `UiCommand` channel: Play/Pause/Toggle/Next/Previous/Quit, `SetPosition` → absolute seek, `Seek`/`SeekBy` → relative seeks clamped to [0, duration] (default step **10 s**), Stop → Pause. Position/duration are mirrored in `AtomicU64`s so the event closure can compute seek targets without touching controller state.
- `update_metadata` pushes title/artist/album/cover-URL/duration; `update_playback` maps `PlaybackStatus` → SMTC playback state (Buffering is reported as Paused-with-progress) and stores position.
- Two unit tests: relative-seek clamping and event→command mapping.

### 6.7 `src/ui/` — flyout window & Slint binding

**`flyout.rs` (330 lines)** — the Win32 flyout mechanics (Windows-only impl; a non-Windows stub keeps the crate compiling):

- `FlyoutWindow::attach` grabs the `HWND` from Slint's raw window handle, restyles it to `WS_POPUP` (clears `WS_CAPTION`/`WS_THICKFRAME`) + `WS_EX_TOOLWINDOW` (clears `WS_EX_APPWINDOW`; hides from Alt+Tab/taskbar), refreshes the frame, sets **DWM rounded corners** (`DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`), registers the `RustYtmWidget_Wake` message, and **subclasses the WndProc** (`SetWindowLongPtrW(GWLP_WNDPROC)`) with a `flyout_wndproc` that chains to the original via `CallWindowProcW`:
  - `WM_ACTIVATE` + `WA_INACTIVE` → auto-hide, record `last_hidden_at`, flag `visibility_changed(false)`;
  - `WM_CLOSE` → hide instead of destroy (swallowed);
  - `WM_SETTINGCHANGE` with `"ImmersiveColorSet"` LPARAM → flag `theme_dirty`;
  - the registered wake message → flag `wake_requested` (single-instance second-launch wake).
- `apply_theme`: DWM immersive dark mode + `window_vibrancy::apply_mica`, falling back to `apply_acrylic` (dark tint `(32,32,32,185)`, light `(243,243,243,185)`).
- `show_at_cursor`: `GetCursorPos` → `MonitorFromPoint(MONITOR_DEFAULTTONEAREST)` → `GetMonitorInfoW(rcWork)` → `GetDpiForWindow` scale; physical size = logical 380×540 × DPI/96; x centered on cursor clamped to `[left+12, right−w−12]`; y anchored `rcWork.bottom − h − 12`; `SetWindowPos(HWND_TOPMOST, SWP_SHOWWINDOW)` + `SetForegroundWindow`.
- `toggle` honors the 150 ms debounce against auto-hide; `hide` records the timestamp. `FlyoutSharedState` (`Arc<Mutex<…>>`) is the bridge between the WndProc hook and the UI-thread controller.

**`ui/mod.rs` (492 lines)** — Slint integration:

- `FlyoutController` (thread-safe `Clone` handle: toggle/show/hide/quit via a crossbeam channel + `invoke_from_event_loop` wake) and a `ui-control-wake` sleeper thread that marshals controls onto the main thread through a thread-local `MAIN_THREAD_HANDLER`.
- `run_ui`: creates `MainWindow`, applies initial theme/state, wires **19 Slint callbacks** → `UiCommand`s, then shows the window to realize the HWND and polls (16 ms timer, up to 60 attempts) until `FlyoutWindow::attach` succeeds; the HWND is handed to the controller for SMTC.
- **State sync strategy:** a 100 ms `Timer` runs only while the flyout is visible (`start_polling` on show, `stop` on hide) and only re-renders when `state_rx.has_changed()`; on hide, polling drops to 0 Hz. A `UiCache` diffs config/search-results/queue and — crucially — compares the album art `Arc<[u8]>` **pointer** (`Arc::ptr_eq`) so pixel buffers are only re-uploaded to Slint when the art actually changes.
- Win32 hook flags are drained in the same tick: `wake_requested` → `show_at_cursor`; `visibility_changed` → `SetFlyoutVisible` command + polling start/stop; `theme_dirty` → re-resolve dark mode and re-apply DWM/vibrancy.
- `apply_state_to_window` maps `UiState` onto every window property (statuses as ints, `TrackItem` model rows via `ModelRc<VecModel>`, formatted durations `M:SS`, error banner, etc.).

**`theme.rs` (56 lines)** — reads `HKCU\…\Themes\Personalize\AppsUseLightTheme` (0 = dark) for `ThemeMode::Auto`; `is_immersive_dark_setting_change` scans the `WM_SETTINGCHANGE` LPARAM UTF-16 string (bounded to 64 code units) for `"ImmersiveColorSet"`.

### 6.8 Slint UI (`ui/*.slint`, 1,219 lines)

- **`main.slint`** — frameless 380×540 `MainWindow`, transparent background over the Mica/Acrylic backdrop; `is-dark` drives a global `Theme`; 4-tab bar (Now Playing / Search / Queue / Settings); conditional error banner (red `#e81123`, dismiss ✕); 18 declared callbacks. All enums cross the boundary as ints (documented in comments).
- **`queue.slint`** — defines the shared `TrackItem` struct and the **`Theme` global**: dark/light token sets (surface `#202020cc`/`#f3f3f3d8`, cards, borders, text, Win11-style accent `#60cdff`/`#0067c0`, track/bar colors, danger). Semi-transparent surfaces let the vibrancy backdrop show through. `QueueView` renders the Up Next list (52 px rows, active row accent-bordered with ▶ indicator, click-to-play, empty-state message).
- **`now_playing.slint`** — 128×128 rounded art (♫ placeholder), elided metadata, custom seek bar with **three layers** (track bg, buffered fraction, active progress) + hover-growing thumb and pointer-event drag logic that only commits on pointer-up (`seek-requested`), "Buffering…" indicator, transport row (shuffle ⇄, prev ⏮, 50 px accent play/pause, next ⏭, repeat ↻/↻1), and a volume slider with 3-tier mute icon (🔇/🔉/🔊) and % readout.
- **`search.slint`** — LineEdit + Search button ("…" while searching), searching/empty states, 54 px result rows with ▶ (play, switches to Now Playing tab via `main.slint`) and + (enqueue) buttons.
- **`settings.slint`** — Theme segmented control (Auto/Light/Dark), Audio Quality segmented control (labels "~64 kbps" / "128–160 kbps"), animated launch-on-startup toggle switch, and the cookie box (multi-line TextInput, "Save & Encrypt" / conditional "Clear", Saved/None status).

---

## 7. Build System & Distribution

### 7.1 `build.rs`

- Emits `rerun-if-changed` for all five `.slint` files and both assets.
- `slint_build::compile("ui/main.slint")` generates the Rust bindings (`slint::include_modules!()` in `ui/mod.rs`).
- On Windows, `winresource` embeds `assets/app.ico` as the exe icon and `assets/app.manifest`.

### 7.2 `assets/app.manifest`

- Identity `AuraDock.YtmWidget` v0.1.0.0, amd64; description "Aura-Dock Windows 11 YouTube Music Widget".
- Common-Controls v6 dependency; supportedOS GUID `{8e0f7a12-…}` (Windows 10/11); **`dpiAware true/pm` + `dpiAwareness PerMonitorV2`** — the foundation for the flyout's physical-pixel positioning math.

### 7.3 Release profile

```toml
[profile.release]
opt-level = "z"      # size-optimized
lto = true           # full LTO
codegen-units = 1    # max dead-code elimination
strip = true         # no debug symbols
panic = "abort"      # no unwinding tables
```

### 7.4 Artifacts

| Artifact | Size | Built |
|---|---|---|
| `target\release\rust-ytm-widget.exe` | **17.08 MB** | 2026-12-19 11:46 |
| `target\debug\rust-ytm-widget.exe` | 75.63 MB | 2026-12-19 10:52 |

The 17.08 MB release binary is modestly above the doc's 8–15 MB target — expected given Slint, Symphonia codecs (mp3/aac/vorbis/opus/mkv), reqwest+rustls, and CPAL/WASAPI are all statically linked. Further shrink options (not yet taken): drop unused Symphonia codecs, `wasipanic`-style feature trimming, or UPX (not recommended for AV-friendliness).

### 7.5 Runtime dependencies & optional externals

- **Required at runtime:** none beyond Windows itself (pure single exe).
- **Optional, auto-detected:** `yt-dlp.exe` and `deno.exe` (PATH, then `%LOCALAPPDATA%\Microsoft\WinGet\Links` and `Packages\yt-dlp.yt-dlp*`). When absent, resolution silently falls back to `rusty_ytdl` — which tends to break as YouTube updates its player JS, so installing yt-dlp is strongly recommended for reliability.

---

## 8. Testing

**15 inline unit tests** (`cargo test`), all in pure-logic modules — no integration/E2E tests:

| File | Tests | Coverage |
|---|---|---|
| `audio/queue.rs` | 5 | Repeat Off/All/One semantics (incl. repeat-one manual-skip), full-coverage shuffle, 50-item history cap |
| `ytmusic/stream.rs` | 2 | Circular buffer wrap + in-buffer seek arithmetic; `Content-Range` header parsing |
| `ytmusic/art_cache.rs` | 2 | LRU eviction above 20 items; 128×128 RGBA8 downscale |
| `os/tray.rs` | 2 | Shipped `app.ico` decodes to 32×32 RGBA; 150 ms debounce predicate |
| `os/smtc.rs` | 2 | Relative-seek clamping to [0, duration]; SMTC event→UiCommand mapping |
| `ytmusic/resolver.rs` | 1 | T-15 s prefetch trigger window |
| `ytmusic/client.rs` | 1 | Duration string parsing ("3:45", "1:02:30", "42", "") |

Well-chosen targets (the risky pure logic), but the async controller, HTTP fetcher resilience paths, and decoder thread have no automated tests.

---

## 9. Findings: Gaps, Risks & Observations

### 9.1 Functional gaps vs. the architecture document

1. **`buffered_fraction` is dead.** `HttpRangeMediaSource::buffered_fraction()` exists and is correct, but the controller never calls it; `UiState.buffered_fraction` stays 0.0 forever, so the seek bar's buffered track never renders. (Fix: sample `source.buffered_fraction()` on the 40 ms tick — but note the source is moved into the decoder thread, so it would need an `AudioEvent` or shared handle.)
2. **No playlist/library browsing.** `YtMusicClient::get_playlist` is implemented but unreachable from the UI; Settings has no way to open Liked Songs/playlists. Cookie auth exists solely to future-gate this.
3. **`global-hotkey` never adopted** (doc's stack table lists it). Media keys work only through SMTC, which requires the OS to show the app as a media session — fine, but no app-defined global hotkeys (e.g., Play/Pause when no media session is active).
4. **"Optional Taskbar Pill"** from the doc's topology diagram is not implemented (tray icon only).
5. **Phase 1 (headless CLI player)** was skipped — the project went straight to the full stack. Not a defect, just a roadmap deviation.
6. **No queue/history persistence** across restarts (config persists; queue, history, and last track do not).

### 9.2 Code-level observations

7. **Tray debounce is double-implemented and one side is inert.** `SystemTray::poll_actions(last_hidden_at)` is always called with `None` from `main.rs`, so `is_toggle_debounced` never fires there; the real 150 ms debounce lives in `FlyoutWindow::toggle()`. Works, but the dead parameter is confusing.
8. **`FlyoutController::show()`/`hide()` are unused** (only `toggle`/`quit` are called); the single-instance wake path bypasses the controller and calls `flyout.show_at_cursor()` directly from the UI tick.
9. **`YtMusicClient::set_cookies`/`is_authenticated` unused** — cookie changes rebuild the whole client (acceptable, but the API suggests intended reuse).
10. **`thiserror` declared but unused**; all errors are `anyhow`.
11. **Four `windows` crate versions in the lockfile** (0.44.0, 0.54.0, 0.58.0, 0.62.2) — 0.58 is the direct dep; the others are transitive (tray-icon, window-vibrancy, souvlaki, etc.). Binary bloat + compile-time cost; unavoidable without upstream updates.
12. **`slint` resolved to 1.19.1** while `Cargo.toml` asks for "1.8" — semver-compatible, but the lock (not the manifest) is the source of truth here.
13. **SMTC reports `Buffering` as `Paused`** (with progress) — a reasonable mapping, but the lock-screen card may briefly show a paused state during buffering.
14. **`AudioCommand::Stop` pauses rather than tears down output** — the WASAPI stream and ring buffer survive across tracks (good for latency), and `load_and_play` resets everything anyway.
15. **WndProc subclassing uses a process-global `OnceLock`** (`HOOK_CTX`) — fine for the single-window design, but a second window could never be hooked.
16. **`is_immersive_dark_setting_change` reads up to 64 UTF-16 code units from an LPARAM pointer** — bounded and SAFETY-documented, but inherently relies on Win32's contract for `WM_SETTINGCHANGE`.
17. **Error banner dismissal is client-side only** (`set_error_banner("")`); the controller's `state.error_banner` persists until the next event, so a re-render tick could resurrect it. (Minor: polling only re-applies on `has_changed`, so in practice it stays dismissed.)
18. **`UiCommand::SetFlyoutVisible` only updates the tray menu label** — the doc envisioned pausing UI progress ticks when hidden; that's instead handled directly in the UI timer logic. Equivalent outcome, different mechanism.
19. **No `README`, no version control, no CI, no license, no packaging.** For a personal tool this is fine; for distribution it's the biggest non-code gap. The mutex name and registered message still use the old `RustYtmWidget_*` identifiers while the product is branded Aura-Dock (cosmetic inconsistency).

### 9.3 Risk register

| Risk | Likelihood | Impact | Mitigation present |
|---|---|---|---|
| YouTube breaks `rusty_ytdl` resolution | High (over time) | Playback fails without yt-dlp | yt-dlp primary path; WinGet auto-detect; clear error banner |
| Stream URL expiry mid-listen (403/410) | Medium | Track stalls | Automatic re-resolve + byte-offset resume |
| Audio device unplug/Bluetooth drop | Medium | Audio stops | CPAL error → `DeviceChanged` → seamless stream rebuild at current position |
| Corrupt/nasty stream data | Low | Decoder stall | Per-frame error skips, `ResetRequired` handling, fatal-error banner |
| YouTube ToS / account risk with cookie auth | User's call | Account flagging | Cookies optional, DPAPI-encrypted at rest, clearable from UI |
| Slint software-renderer perf on 4K scaling | Low | UI jank | PerMonitorV2 + physical-pixel sizing; 10 Hz polling cap |

---

## 10. Recommendations (priority order)

1. **Put the project under git** (with a `.gitignore` for `target/`) and add a `README.md` covering the yt-dlp/deno optional dependency and the cookie-import flow.
2. **Wire up `buffered_fraction`** (e.g., have the decoder report it alongside `PositionUpdate`, or keep a shared `Arc` to the source's stats) so the seek bar's buffered track works as designed.
3. **Surface playlists**: a "Liked Songs / Playlists" entry point using the already-implemented `get_playlist` (cookie auth is the prerequisite users will want anyway).
4. **Persist last session** (queue, index, volume already persist; add last track + queue) for a true daily-driver feel.
5. **Clean up dead APIs** (`FlyoutController::show/hide`, tray `last_hidden_at` parameter, `thiserror`, unused client methods) or use them; align branding strings (`RustYtmWidget_*` mutex/message vs. "Aura-Dock").
6. **Add CI** (GitHub Actions: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, release build) — the 15 unit tests are a solid foundation to gate on.
7. **Consider integration tests** for the controller's command handling (the generation-counter logic and queue interactions are the most bug-prone areas and are currently untested).
8. **Binary size**: if 17 MB matters, trim Symphonia codec features to what YouTube actually serves (mp4a + opus) and re-measure.

---

## 11. Appendix

### 11.1 Key constants & tunables

| Constant | Value | Location | Meaning |
|---|---|---|---|
| `BUFFER_CAPACITY` | 3 MiB | `ytmusic/stream.rs` | Circular HTTP byte buffer |
| `CHUNK_SIZE` | 256 KiB | `ytmusic/stream.rs` | HTTP Range chunk size |
| `MAX_CHUNK_RETRIES` / `MAX_RE_RESOLVES` | 3 / 2 | `ytmusic/stream.rs` | Transient retry + URL re-resolve budget |
| `RINGBUF_DURATION_MS` | 200 ms | `audio/decoder.rs` | PCM ring buffer depth (~76.8 KB @48 kHz stereo) |
| `POSITION_EMIT_INTERVAL` | 200 ms | `audio/decoder.rs` | Position-update throttle |
| `RESAMPLER_CHUNK_FRAMES` | 1024 | `audio/decoder.rs` | rubato FFT chunk |
| `RAMP_DURATION_SECS` | 8 ms | `audio/output.rs` | Volume fade ramp |
| `PREFETCH_LEAD_TIME` | 15 s | `ytmusic/resolver.rs` | T-15 s next-track URL prefetch |
| `STREAM_URL_TTL` | 5 h | `ytmusic/resolver.rs` | Conservative URL expiry |
| `NORMAL/HIGH_PREFERRED_BITRATE` | 128k / 160k | `ytmusic/resolver.rs` | Quality targets |
| `MAX_SEARCH_RESULTS` | 25 | `ytmusic/client.rs` | Search cap |
| `ART_SIZE` / `MAX_ART_CACHE_ITEMS` | 128 px / 20 | `ytmusic/art_cache.rs` | Art dims / LRU cap (~1.28 MB) |
| `MAX_HISTORY_LEN` | 50 | `audio/queue.rs` | Playback history cap |
| `CLICK_TOGGLE_DEBOUNCE` / `CLICK_DEBOUNCE_MS` | 150 ms | `os/tray.rs`, `ui/flyout.rs` | Auto-hide reopen debounce |
| `FLYOUT_LOGICAL_WIDTH/HEIGHT` | 380×540 | `ui/flyout.rs` | Flyout size (×DPI scale) |
| `MARGIN_LOGICAL` | 12 px | `ui/flyout.rs` | Work-area margin |
| Controller tick | 40 ms | `main.rs` | SMTC attach / tray poll / audio-event drain |
| UI state poll | 100 ms | `ui/mod.rs` | Watch-channel sync (only while visible) |
| Tokio workers | 2 | `main.rs` | Runtime size |
| reqwest timeout | 20 s | `main.rs` | Shared HTTP client |
| SMTC relative seek step | 10 s | `os/smtc.rs` | Default ±seek |
| Log rotation | Daily, max 2 | `main.rs` | `app*.log` in `%LOCALAPPDATA%` |

### 11.2 OS integration surface

| Integration | Mechanism | Identifier |
|---|---|---|
| Single instance | Named mutex + broadcast message | `Global\RustYtmWidget_SingleInstance`, `RustYtmWidget_Wake` |
| Startup | HKCU Run key | `YtmWidget` = quoted exe path |
| Theme detection | Registry + broadcast | `AppsUseLightTheme`, `WM_SETTINGCHANGE`/"ImmersiveColorSet" |
| Media session | souvlaki SMTC | dbus `aura_dock`, display "Aura-Dock", attached to flyout HWND |
| Backdrop | window-vibrancy | Mica → Acrylic fallback, dark/light tints |
| Window chrome | DWM + styles | `DWMWCP_ROUND`, `DWMWA_USE_IMMERSIVE_DARK_MODE`, `WS_POPUP|WS_EX_TOOLWINDOW` |
| Tray | tray-icon | tooltip "Aura-Dock — {title} • {artist}", 5-item menu |
| Cookies | DPAPI | `CryptProtectData`/`CryptUnprotectData`, `CRYPTPROTECT_UI_FORBIDDEN` |

### 11.3 File inventory (lines of code)

| File | Lines | | File | Lines |
|---|---:|---|---|---:|
| `src/main.rs` | 785 | | `ui/now_playing.slint` | 346 |
| `src/audio/decoder.rs` | 620 | | `src/audio/queue.rs` | 344 |
| `src/ytmusic/stream.rs` | 584 | | `src/ui/flyout.rs` | 330 |
| `src/ui/mod.rs` | 492 | | `ui/settings.slint` | 235 |
| `src/ytmusic/resolver.rs` | 443 | | `src/os/tray.rs` | 243 |
| `src/os/smtc.rs` | 208 | | `src/config.rs` | 202 |
| `ui/main.slint` | 192 | | `src/ytmusic/client.rs` | 192 |
| `src/state.rs` | 177 | | `src/audio/output.rs` | 167 |
| `ui/search.slint` | 139 | | `src/ytmusic/art_cache.rs` | 138 |
| `ui/queue.slint` | 107 | | `src/ui/theme.rs` | 56 |
| `build.rs` | 16 | | `src/audio/mod.rs` + `src/os/mod.rs` + `src/ytmusic/mod.rs` | 13 |
| **Total** | **6,029** | | | |

---

*Report generated 2026-12-19 from a full read of the source tree (all 24 source/UI files, build script, manifest, architecture document, `Cargo.toml`/`Cargo.lock`, and build artifacts).*
