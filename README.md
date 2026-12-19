# aura-dock

Lightweight Windows 11 YouTube Music taskbar/tray widget written in Rust with Slint (software renderer), Symphonia, CPAL (WASAPI), and `yt-dlp`.

## Features
- Frameless Windows 11 flyout with Mica/Acrylic backdrop, rounded corners, and Light/Dark theme sync
- System tray icon with Show/Hide, Play/Pause, Next, Previous, and Quit menu + 150 ms click-toggle debounce
- Search YouTube Music, manage queue/shuffle/repeat, and pre-fetch upcoming tracks (`T - 15s`)
- Real-time lock-free audio pipeline (`symphonia` + `rubato` + `ringbuf` + `cpal` WASAPI)
- Seekable HTTP `Range` streaming (`HttpRangeMediaSource`) with 3 MB circular buffer
- Bounded `128×128` RGBA8 LRU album art cache (20 items)
- Windows SMTC media keys integration (`souvlaki`)
- DPAPI-encrypted optional browser cookie storage (`auth.bin`) and startup registry toggle

## Build & Run
Prerequisites: Rust (`x86_64-pc-windows-msvc`), Visual Studio 2022 Build Tools (C++ workload + Windows SDK), and [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) (recommended for reliable stream resolution).

```powershell
cargo test
cargo build --release
.\target\release\rust-ytm-widget.exe
```

## Architecture
See [windows-11-rust-ytmusic-widget-architecture.md](windows-11-rust-ytmusic-widget-architecture.md).
