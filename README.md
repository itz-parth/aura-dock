# Aura-Dock

[![Rust](https://img.shields.io/badge/rust-1.82+-orange.svg?style=flat-square)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/platform/windows-11-lightgray.svg?style=flat-square)](https://www.microsoft.com/windows)
[![License](https://img.shields.io/badge/license-Unspecified-lightgrey.svg?style=flat-square)](LICENSE)

A lightweight, native Windows 11 YouTube Music taskbar widget and flyout player built in Rust with **Slint** (software renderer), **Symphonia**, **CPAL (WASAPI)**, and **yt-dlp**.

Click the compact **taskbar pill** on the left side of the Windows 11 taskbar (or the system tray icon) to open a glassmorphic flyout with full playback controls, YouTube Music search, playlists, queue management, and OS media integration.

---

## Table of Contents

- [Download](#download)
- [Features](#features)
- [Architecture](#architecture)
- [Prerequisites](#prerequisites)
- [Build & Run](#build--run)
- [Configuration, Auth & Logs](#configuration-auth--logs)
- [Project Layout](#project-layout)
- [Troubleshooting](#troubleshooting)
- [Contributing](#contributing)
- [License](#license)

---

## Download

Download the latest Windows build directly from **[GitHub Releases](https://github.com/itz-parth/aura-dock/releases/latest)**:

- **Installer (recommended):** `aura-dock-vX.Y.Z-setup-x64.exe` — per-user install (no admin required), Start Menu shortcut, optional launch on startup, clean uninstall.
- **Portable:** `aura-dock-vX.Y.Z-windows-x64.exe` — single standalone executable.
- Each release includes `.sha256` checksums.

> **Note:** Unsigned beta builds may trigger a Windows Defender SmartScreen prompt (`More info` → `Run anyway`). See [Privacy & Disclaimer](docs/PRIVACY.md) for details.

---

## Features

- **Left-Side Windows 11 Taskbar Pill**
  - Compact, borderless, non-activating (`WS_POPUP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`) pill docked in the left Widgets zone of `Shell_TrayWnd`
  - 28×28 rounded album art (or Aura-Dock icon when idle), elided track label + elapsed/total time, 7-bar animated cyan-to-purple waveform (≤12 FPS only while playing), and inline **Play/Pause** & **Next** buttons
  - Mouse-wheel volume control (±5% steps) and automatic left-edge flyout anchoring
  - Auto-clamps away from the Start button and adapts to `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, and Light/Dark theme changes
  - Automatic fullscreen hiding (restores cleanly when exiting fullscreen) and z-order keeper so taskbar clicks never bury it
- **Modern Glassmorphic Flyout UI**
  - `396×580` frameless window with Mica/Acrylic backdrop, DWM rounded corners, `PerMonitorV2` DPI awareness, and cyan-to-purple Aura accent gradient (`#38d9ff` → `#a855f7`)
  - **Now Playing:** `164×164` album art with quality badge, 3-layer seek bar (base + buffered progress + gradient fill + thumb), 7-control transport row (`Shuffle`, `Prev`, `-10s`, `Play/Pause`, `+10s`, `Next`, `Repeat`), volume slider + wheel, active **WASAPI** output badge, and clickable **Up Next** peek card
  - **Search:** `Songs` and `Playlists` filter chips, numbered rows with `40×40` thumbnails, Play/Enqueue, and playlist loading
  - **Queue:** `Up Next ({count} Tracks)` with active-track highlight, hover remove (`✕`), and `Clear` upcoming button
  - **Settings:** Theme (`Auto` / `Light` / `Dark`), Audio Quality (`Normal` / `High`), **Show Taskbar Pill** toggle, Launch on Startup, and DPAPI-encrypted cookie import
  - **Persistent Mini-Player Footer** on Search, Queue, and Settings tabs with `WASAPI: {device} ({rate}kHz)` badge
- **Real-Time Low-Footprint Audio & Streaming**
  - Dedicated OS decoder thread (`symphonia` for M4A/AAC & WebM + `rubato` sample-rate conversion)
  - Lock-free SPSC `ringbuf` (~200 ms PCM) feeding the real-time CPAL WASAPI callback (zero allocations/locks/I/O)
  - Live `buffered_fraction` telemetry, click-free `AtomicU32` volume ramping, and automatic audio device hot-swap
  - Stream resolution via `yt-dlp` (primary, auto-discovered on `PATH` and WinGet directories with hidden console window) and `rusty_ytdl` (fallback)
  - Seekable HTTP `Range` streaming (`HttpRangeMediaSource`) with a 3 MB circular byte buffer and expired-URL re-resolution
  - `T - 15s` next-track pre-fetching, **0 Hz** idle polling when flyout is hidden & playback is stopped/paused, and bounded `128×128` RGBA8 LRU album art cache (20 items)
- **Windows OS Integration**
  - System tray fallback menu (`Show/Hide Flyout`, `Show/Hide Taskbar Pill`, `Play/Pause`, `Next`, `Previous`, `Quit`)
  - Windows System Media Transport Controls (SMTC) via `souvlaki` for hardware media keys and the Action Center media card
  - Single-instance enforcement (`Local\AuraDock_SingleInstance` + `AuraDock_Wake` broadcast)
  - Optional launch-on-startup registry toggle (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraDock`)
  - Optional browser cookie import encrypted with **Windows DPAPI** (`auth.bin`)

---

## Architecture

Aura-Dock isolates work across **four execution contexts** connected by bounded channels and a lock-free ring buffer:

```text
Main Thread (UI & Win32 Loop)
  Slint (software renderer): TaskbarPill + MainWindow flyout,
  per-HWND Win32 hooks, tray-icon, Mica/DWM, DPI, theme sync
        │  UiCommand (mpsc, cap=64)    ▲  UiState (watch)
        ▼                              │
Async Controller (Tokio, 2 worker threads)
  ytmapi-rs client, yt-dlp/rusty_ytdl resolver, HTTP Range fetcher,
  LRU album art cache, SMTC bridge (souvlaki), config.toml
        │  AudioCommand (crossbeam)    ▲  AudioEvent (crossbeam)
        ▼                              │
Decoder Thread (dedicated OS thread)
  Symphonia demux/decode + Rubato resampler + OutputInfo / buffered_fraction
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
# Type-check & lint
cargo check
cargo clippy --all-targets -- -D warnings

# Run unit tests (78 tests: queue, SMTC, tray, flyout, pill geometry, stream, resolver, art cache, config)
cargo test

# Run debug build
cargo run

# Build optimized standalone release executable
# (opt-level = "z", full LTO, codegen-units = 1, strip, panic = "abort")
cargo build --release
.\target\release\aura-dock.exe
```

---

## Configuration, Auth & Logs

| Item | Location |
| :--- | :--- |
| Config file | `%APPDATA%\aura-dock\config.toml` |
| Encrypted cookies (DPAPI) | `%APPDATA%\aura-dock\auth.bin` |
| Rolling logs (max 2 × 1 MB) | `%LOCALAPPDATA%\aura-dock\logs\app.*.log` |
| Startup registry entry | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraDock` |

---

## Project Layout

```text
├── build.rs                 # Slint compilation, DPI manifest & icon embedding
├── assets/
│   ├── app.ico              # Application & tray icon
│   └── app.manifest         # PerMonitorV2 DPI & visual styles manifest
├── ui/
│   ├── theme.slint          # Shared Dark/Light Aura glassmorphic design tokens
│   ├── pill.slint           # Left-side Windows 11 taskbar pill widget
│   ├── main.slint           # Flyout shell, header, tab bar, mini-player footer
│   ├── now_playing.slint    # Album art, waveform, 3-layer seek bar, transport, WASAPI pill
│   ├── search.slint         # Songs/Playlists search & thumbnail results
│   ├── queue.slint          # Up Next queue view with clear/remove actions
│   └── settings.slint       # Theme, quality, pill toggle, startup, cookie auth
└── src/
    ├── main.rs              # Single-instance guard, logging, controller loop
    ├── config.rs            # config.toml, DPAPI cookies, startup registry
    ├── state.rs             # Shared domain types & channel contracts
    ├── audio/               # Symphonia decoder, CPAL WASAPI output, QueueManager
    ├── ytmusic/             # YTMusic client, yt-dlp/rusty_ytdl resolver, HTTP range stream, art cache
    ├── ui/                  # Dual-window Slint loop, per-HWND flyout hooks, taskbar pill, theme sync
    └── os/                  # System tray icon & Windows SMTC bridge
```

---

## Troubleshooting

- **Taskbar pill not visible:** Verify **Show Taskbar Pill** is enabled in Settings (or the system tray menu). If Windows taskbar auto-hide is enabled or you use multiple monitors, the pill docks to the primary `Shell_TrayWnd`.
- **`Failed to resolve stream` error:** Verify `yt-dlp` is installed (`yt-dlp --version`). Aura-Dock automatically checks `PATH`, `%LOCALAPPDATA%\Microsoft\WinGet\Links`, and `%LOCALAPPDATA%\Microsoft\WinGet\Packages\`. For region/bot-gated tracks or private playlists, import YouTube Music browser cookies in **Settings**.
- **Debugging startup or playback issues:** Check the latest log file in `%LOCALAPPDATA%\aura-dock\logs\`.

---

## Contributing

Aura-Dock is a Windows-only Rust application. Contributions are welcome — please open an issue to discuss proposed changes before submitting a pull request.

### Development workflow

1. Fork the repository and create a feature branch from `main`.
2. Install the prerequisites (Rust, VS Build Tools with VCTools, yt-dlp).
3. Run `cargo check` and `cargo clippy --all-targets -- -D warnings` to type-check and lint.
4. Run `cargo test` to execute the unit tests.
5. Build with `cargo build --release` and run `.\target\release\aura-dock.exe` to verify.
6. Commit your changes and open a pull request against `main`.

Please match the existing code style (Rust 2021 edition, clippy-clean with `-D warnings`) and keep Windows-specific code behind `#[cfg(windows)]` where applicable.

---

## License

This project does not currently include a `LICENSE` file. Unless a license is added, all rights are reserved and the source may not be reused without permission.
