# Privacy Policy & Disclaimer

## Unofficial Client Notice
Aura-Dock is an independent, unofficial desktop client and is **not affiliated with, endorsed by, or sponsored by Google LLC or YouTube**. All trademarks belong to their respective owners.

## Data Storage & Privacy
Aura-Dock does **not** collect telemetry, analytics, or personal data, and does **not** operate any backend servers.

All data stays locally on your Windows device:
- **Settings**: `%APPDATA%\aura-dock\config.toml` (volume, theme, playback preferences).
- **Optional Auth Cookies**: `%APPDATA%\aura-dock\auth.bin`, encrypted at rest using the Windows Data Protection API (`DPAPI`, scoped to your Windows user account). Browser cookies grant full Google account session access; only paste them if you trust your device, and use **Settings → Clear** to delete them at any time.
- **Logs & Crash Reports**: `%LOCALAPPDATA%\aura-dock\logs\app.log` (daily rotating, 2 files retained) and `crash.log` (written only if a panic occurs).

## Network Connections
Aura-Dock connects directly from your machine to YouTube / YouTube Music endpoints to search tracks, load playlists/thumbnails, and stream audio.
