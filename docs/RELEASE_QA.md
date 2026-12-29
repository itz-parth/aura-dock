# Aura-Dock Release QA Checklist

Run through this checklist before promoting a tagged GitHub Release from draft to public.

## Build & Packaging
- [ ] `cargo test --locked` passes on Windows.
- [ ] `cargo clippy --all-targets --locked -- -W clippy::all` has 0 warnings.
- [ ] `cargo audit` reports no unaddressed vulnerabilities.
- [ ] Release binary (`aura-dock.exe`) and SHA-256 checksum generated.
- [ ] Inno Setup installer (`packaging/installer.iss`) installs cleanly to `%LOCALAPPDATA%\Programs\Aura-Dock`.
- [ ] Uninstaller removes startup registry key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run\AuraDock`) and prompts before removing `%APPDATA%\aura-dock` and `%LOCALAPPDATA%\aura-dock`.
- [ ] Windows executable properties show correct version, product name, and icon.

## Display & Taskbar
- [ ] Primary monitor at 100%, 125%, 150%, and 200% DPI scaling.
- [ ] Multi-monitor setup with mixed DPI scaling (move taskbar/focus between monitors).
- [ ] Windows 11 centered Start button and left-aligned Start button (pill clamps cleanly).
- [ ] Taskbar auto-hide hides the pill when off-screen and restores it when shown.
- [ ] Fullscreen D3D game and borderless fullscreen video auto-hide the pill.
- [ ] Light mode, Dark mode, and Auto theme switching update flyout, pill, and Mica/Acrylic tint.

## Audio & Network
- [ ] Playback starts promptly on both InnerTube primary path and `yt-dlp` fallback.
- [ ] Seeking works on direct HTTPS streams and degrades gracefully on non-seekable `yt-dlp` pipe fallback.
- [ ] Pausing while buffering does not briefly play audio.
- [ ] Bluetooth / USB headset disconnect and reconnect hot-swaps WASAPI output cleanly.
- [ ] Sample rate changes (44.1 / 48 / 96 kHz) play without distortion.
- [ ] Sleep / wake resume and offline launch show a recoverable error banner (no crash).

## Auth & Diagnostics
- [ ] Valid YouTube Music cookies validate, encrypt via DPAPI, persist across restart, and clear `cookie-input`.
- [ ] Invalid / expired cookies show an error banner and are not saved.
- [ ] Clearing cookies removes `%APPDATA%\aura-dock\auth.bin` and falls back to unauthenticated mode.
- [ ] Settings → About & Diagnostics displays accurate version, `yt-dlp`/`deno` status, and opens logs folder.
- [ ] Simulated panic writes to `%LOCALAPPDATA%\aura-dock\logs\crash.log`.
