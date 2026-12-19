# Aura-Dock

A lightweight, native Windows 11 YouTube Music tray widget built in Rust with **Slint** (software renderer), **Symphonia**, **CPAL (WASAPI)**, and **yt-dlp**.

Click the system tray icon to open a compact, frameless Windows 11 flyout with full playback controls, YouTube Music search, queue management, settings, and OS media integration.

---

## Features

- **Native Windows 11 Flyout**
  - Frameless `WS_POPUP | WS_EX_TOOLWINDOW` window hidden from Alt+Tab and the taskbar
  - Mica backdrop (with Acrylic fallback), DWM rounded corners, and `PerMonitorV2` DPI awareness
  - Automatic Light / Dark / Auto theme sync via `AppsUseLightTheme` and `WM_SETTINGCHANGE`
  - Smart `rcWork` positioning near the cursor, `WM_ACTIVATE` auto-hide, and 150 ms click-toggle debounce
- **YouTube Music Playback & Queue**
  - Search YouTube Music (up to 25 results) with instant play and enqueue actions
  - Queue management with Fisher-Yates shuffle, repeat (`Off` / `All` / `One`), and 50-item playback history
  - Automatic `T - 15s` pre-fetching for smooth track transitions
  - Stream resolution via `yt-dlp` (primary, auto-discovered on `PATH` and WinGet directories with hidden console window) and `rusty_ytdl` (fallback)
  - Seekable HTTP `Range` streaming (`HttpRangeMediaSource`) with a 3 MB circular byte buffer and expired-URL re-resolution
- **Real-Time Low-Footprint Audio**
  - Dedicated OS decoder thread (`symphonia` for M4A/AAC & WebM + `rubato` sample-rate conversion)
  - Lock-free SPSC `ringbuf` (~200 ms PCM) feeding the real-time CPAL WASAPI callback
  - Click-free `AtomicU32` volume ramping and automatic audio device hot-swap handling
  - Software-rendered Slint UI with **0 Hz** state polling when the flyout is hidden
  - Bounded `128×128` RGBA8 LRU album art cache (20 items)
- **Windows OS Integration**
  - System tray icon with context menu (`Show/Hide`, `Play/Pause`, `Next`, `Previous`, `Quit`)
  - Windows System Media Transport Controls (SMTC) via `souvlaki` for hardware media keys and the Action Center media card
  - Single-instance enforcement (`Global\RustYtmWidget_SingleInstance` + wake broadcast)
  - Optional launch-on-startup registry toggle (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\YtmWidget`)
  - Optional browser cookie import encrypted with **Windows DPAPI** (`auth.bin`)

---

## Architecture

Aura-Dock isolates work across **four execution contexts** connected by bounded channels and a lock-free ring buffer:

```text
Main Thread (UI & Win32 Loop)
  Slint (software renderer), tray-icon, Mica/DWM, DPI, theme sync
        │  UiCommand (mpsc, cap=64)    ▲  UiState (watch)
        ▼                              │
Async Controller (Tokio, 2 worker threads)
  ytmapi-rs client, yt-dlp/rusty_ytdl resolver, HTTP Range fetcher,
  LRU album art cache, SMTC bridge (souvlaki), config.toml
        │  AudioCommand (crossbeam)    ▲  AudioEvent (crossbeam)
        ▼                              │
Decoder Thread (dedicated OS thread)
  Symphonia demux/decode + Rubato resampler
        │  Lock-free SPSC ringbuf (~200 ms f32 PCM)
        ▼
WASAPI Audio Callback (CPAL real-time thread)
  Zero allocations, zero locks, smooth volume ramp
```

---

## Prerequisites

- **Windows 11** (`x86_64-pc-windows-msvc`)
- **Rust toolchain** (`rustup` / `cargo`)
- **Visual Studio 2022 Build Tools** with the **Desktop development with C++** (`VCTools`) workload and Windows SDK
- **[yt-dlp](https://github.com/yt-dlp/yt-dlp)** (recommended for reliable stream URL resolution; `winget install yt-dlp.yt-dlp` also installs Deno for YouTube JS challenges)

```powershell
# Install toolchain dependencies via winget
winget install -e --id Rustlang.Rustup
winget install -e --id Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
winget install -e --id yt-dlp.yt-dlp
```

---

## Build & Run

```powershell
# Type-check
cargo check

# Run unit tests (queue, SMTC, tray, HTTP range stream, resolver, art cache)
cargo test

# Run debug build
cargo run

# Build optimized standalone release executable
# (opt-level = "z", full LTO, codegen-units = 1, strip, panic = "abort")
cargo build --release
.\target\release\rust-ytm-widget.exe
```

---

## Configuration, Auth & Logs

| Item | Location |
| :--- | :--- |
| Config file | `%APPDATA%\ytm-widget\config.toml` |
| Encrypted cookies (DPAPI) | `%APPDATA%\ytm-widget\auth.bin` |
| Rolling logs (max 2 × 1 MB) | `%LOCALAPPDATA%\ytm-widget\logs\app.*.log` |
| Startup registry entry | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\YtmWidget` |

---

## Project Layout

```text
├── build.rs                 # Slint compilation, DPI manifest & icon embedding
├── assets/
│   ├── app.ico              # Application & tray icon
│   └── app.manifest         # PerMonitorV2 DPI & visual styles manifest
├── ui/
│   ├── main.slint           # Flyout shell, tab bar, theme tokens
│   ├── now_playing.slint    # Album art, seek bar, transport, volume
│   ├── search.slint         # Search input & results list
│   ├── queue.slint          # Up Next queue view
│   └── settings.slint       # Theme, startup, audio quality, cookie import
└── src/
    ├── main.rs              # Single-instance guard, logging, controller loop
    ├── config.rs            # config.toml, DPAPI cookies, startup registry
    ├── state.rs             # Shared domain types & channel contracts
    ├── audio/               # Symphonia decoder, CPAL output, QueueManager
    ├── ytmusic/             # YTMusic client, resolver, HTTP range stream, art cache
    ├── ui/                  # Slint loop, Win32 flyout mechanics, theme sync
    └── os/                  # System tray icon & Windows SMTC bridge
```

---

## Troubleshooting

- **Flyout icon not visible on the taskbar:** Check the Windows notification overflow (`^` near the clock) — Aura-Dock runs from the system tray.
- **`Failed to resolve stream` error:** Verify `yt-dlp` is installed (`yt-dlp --version`). Aura-Dock automatically checks `PATH`, `%LOCALAPPDATA%\Microsoft\WinGet\Links`, and `%LOCALAPPDATA%\Microsoft\WinGet\Packages\`. For region/bot-gated tracks or private playlists, import YouTube Music browser cookies in **Settings**.
- **Debugging startup or playback issues:** Check the latest log file in `%LOCALAPPDATA%\ytm-widget\logs\`.
