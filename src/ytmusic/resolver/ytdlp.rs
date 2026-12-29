use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use super::*;

const YTDLP_RESOLVE_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) fn validate_video_id(video_id: &str) -> Result<()> {
    let valid = !video_id.is_empty()
        && video_id.len() <= 64
        && video_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !valid {
        anyhow::bail!("Invalid YouTube video ID");
    }
    Ok(())
}

impl StreamResolver {
    pub(super) async fn resolve_via_rusty_ytdl(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let video = Video::new(&watch_url)
            .with_context(|| format!("Failed to construct Video for {video_id}"))?;

        let info = video
            .get_info()
            .await
            .with_context(|| format!("Failed to fetch stream info for {video_id}"))?;

        let (selected, format_hint) = select_best_audio_format(&info.formats, quality)
            .ok_or_else(|| {
                warn!(
                    "No playable audio stream with valid HTTP URL for {video_id} ({} total formats returned by rusty_ytdl)",
                    info.formats.len()
                );
                anyhow::anyhow!(
                    "No playable audio stream found for {video_id} ({} formats, none had a valid stream URL)",
                    info.formats.len()
                )
            })?;

        if !selected.url.starts_with("http://") && !selected.url.starts_with("https://") {
            warn!(
                "Resolved URL for {video_id} is invalid (len={}, starts_with={:?})",
                selected.url.len(),
                selected.url.chars().take(16).collect::<String>()
            );
            anyhow::bail!("Resolved stream URL for {video_id} is not a valid HTTP(S) URL");
        }

        let content_length = selected
            .content_length
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok());
        let bitrate = selected.average_bitrate.unwrap_or(selected.bitrate);

        debug!(
            "Resolved {video_id} via rusty_ytdl: hint={format_hint}, bitrate={bitrate}, content_length={content_length:?}"
        );

        Ok(ResolvedStream {
            video_id: video_id.to_string(),
            url: selected.url.clone(),
            format_hint,
            protocol: if selected.url.starts_with("https://") {
                "https"
            } else {
                "http"
            }
            .to_string(),
            ext: selected.mime_type.container.clone(),
            content_length,
            bitrate,
            http_headers: Vec::new(),
            resolved_at: Instant::now(),
        })
    }
}

pub(super) fn select_best_audio_format(
    formats: &[VideoFormat],
    quality: AudioQuality,
) -> Option<(VideoFormat, String)> {
    let audio_only: Vec<&VideoFormat> = formats
        .iter()
        .filter(|f| f.has_audio && !f.has_video && is_direct_stream_url(&f.url))
        .collect();

    let m4a_aac: Vec<&VideoFormat> = audio_only
        .iter()
        .copied()
        .filter(|f| is_m4a_aac(f))
        .collect();

    if let Some(best) = pick_by_quality(&m4a_aac, quality) {
        return Some((best.clone(), "m4a".to_string()));
    }

    let opus_webm: Vec<&VideoFormat> = audio_only
        .iter()
        .copied()
        .filter(|f| is_opus_webm(f))
        .collect();

    if let Some(best) = pick_by_quality(&opus_webm, quality) {
        return Some((best.clone(), "webm".to_string()));
    }

    if let Some(best) = pick_by_quality(&audio_only, quality) {
        let hint = infer_format_hint(best);
        return Some((best.clone(), hint));
    }

    let opts = VideoOptions {
        quality: match quality {
            AudioQuality::High => VideoQuality::HighestAudio,
            AudioQuality::Normal => VideoQuality::LowestAudio,
        },
        filter: VideoSearchOptions::Audio,
        ..Default::default()
    };
    choose_format(formats, &opts)
        .ok()
        .filter(|fmt| is_direct_stream_url(&fmt.url))
        .map(|fmt| {
            let hint = infer_format_hint(&fmt);
            (fmt, hint)
        })
}

pub(super) fn pick_by_quality<'a>(
    candidates: &[&'a VideoFormat],
    quality: AudioQuality,
) -> Option<&'a VideoFormat> {
    if candidates.is_empty() {
        return None;
    }

    let bitrate_of = |f: &&VideoFormat| f.average_bitrate.unwrap_or(f.bitrate);

    match quality {
        AudioQuality::High => candidates
            .iter()
            .copied()
            .filter(|f| {
                let br = bitrate_of(f);
                (NORMAL_TARGET_BITRATE..=HIGH_MAX_BITRATE).contains(&br)
            })
            .min_by_key(|f| bitrate_of(f).abs_diff(HIGH_PREFERRED_BITRATE))
            .or_else(|| candidates.iter().copied().max_by_key(bitrate_of)),
        AudioQuality::Normal => candidates
            .iter()
            .copied()
            .min_by_key(|f| bitrate_of(f).abs_diff(NORMAL_TARGET_BITRATE)),
    }
}

pub(super) fn is_opus_webm(fmt: &VideoFormat) -> bool {
    let container = fmt.mime_type.container.to_ascii_lowercase();
    let has_opus = fmt
        .mime_type
        .codecs
        .iter()
        .any(|c| c.to_ascii_lowercase().contains("opus"));
    container.contains("webm") || has_opus
}

pub(super) fn is_m4a_aac(fmt: &VideoFormat) -> bool {
    let container = fmt.mime_type.container.to_ascii_lowercase();
    let has_aac = fmt
        .mime_type
        .codecs
        .iter()
        .any(|c| c.to_ascii_lowercase().contains("mp4a"));
    container.contains("mp4") || container.contains("m4a") || has_aac
}

pub(super) fn infer_format_hint(fmt: &VideoFormat) -> String {
    if is_opus_webm(fmt) {
        "webm".to_string()
    } else {
        "m4a".to_string()
    }
}

pub(super) fn is_direct_stream_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !lower.contains(".m3u8")
        && !lower.contains("manifest.googlevideo.com")
}

pub(crate) fn ytdlp_audio_format_selector(quality: AudioQuality) -> &'static str {
    match quality {
        AudioQuality::High => "bestaudio[ext=m4a][protocol=https]/bestaudio[protocol=https]/bestaudio[protocol!=m3u8_native][protocol!=m3u8]",
        AudioQuality::Normal => "bestaudio[ext=m4a][abr<=140][protocol=https]/bestaudio[abr<=140][protocol=https]/bestaudio[protocol=https]/bestaudio[protocol!=m3u8_native][protocol!=m3u8]",
    }
}

fn ytdlp_command(
    ytdlp_path: &Path,
    deno_path: Option<&Path>,
    format_selector: &str,
    watch_url: &str,
    prefer_visionos: bool,
) -> Command {
    let mut cmd = Command::new(ytdlp_path);
    cmd.args([
        "--no-config",
        "--skip-download",
        "--no-playlist",
        "--no-warnings",
    ]);
    if prefer_visionos {
        cmd.args(["--extractor-args", "youtube:player_client=visionos"]);
    }
    cmd.args([
        "-f",
        format_selector,
        "--print",
        "%(protocol)s\t%(ext)s\t%(abr)s\t%(filesize)s\t%(http_headers)j\t%(url)s",
        "--",
        watch_url,
    ]);

    if let Some(deno_path) = deno_path.filter(|p| p.is_file()) {
        if let Some(deno_dir) = deno_path.parent() {
            let mut paths: Vec<PathBuf> = std::env::var_os("PATH")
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

    cmd
}

fn run_command_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_thread = stdout_pipe.map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_thread = stderr_pipe.map(|mut r| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(t) = stdout_thread {
                    let _ = t.join();
                }
                if let Some(t) = stderr_thread {
                    let _ = t.join();
                }
                anyhow::bail!("yt-dlp timed out after {}s", timeout.as_secs());
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };

    let stdout = stdout_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();
    let stderr = stderr_thread
        .and_then(|t| t.join().ok())
        .unwrap_or_default();

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

pub(crate) fn find_executable(exe_name: &str, winget_package_prefix: &str) -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let winget_root = PathBuf::from(local_app_data)
            .join("Microsoft")
            .join("WinGet");
        let link_candidate = winget_root.join("Links").join(exe_name);
        if link_candidate.is_file() {
            return Some(link_candidate);
        }
        let pkgs_dir = winget_root.join("Packages");
        let pkg_underscore_prefix = format!("{winget_package_prefix}_");
        if let Ok(entries) = std::fs::read_dir(&pkgs_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str == winget_package_prefix || name_str.starts_with(&pkg_underscore_prefix)
                {
                    let candidate = entry.path().join(exe_name);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
    }

    None
}

pub(crate) async fn resolve_via_ytdlp(
    video_id: &str,
    quality: AudioQuality,
) -> Result<ResolvedStream> {
    validate_video_id(video_id)?;
    let video_id = video_id.to_string();
    tokio::task::spawn_blocking(move || {
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let format_selector = ytdlp_audio_format_selector(quality);

        let ytdlp_path = find_executable("yt-dlp.exe", "yt-dlp.yt-dlp")
            .ok_or_else(|| anyhow::anyhow!("yt-dlp.exe not found in PATH or WinGet"))?;
        let deno_path = find_executable("deno.exe", "DenoLand.Deno");

        let run = |prefer_visionos: bool| -> Result<Output> {
            let mut cmd = ytdlp_command(
                &ytdlp_path,
                deno_path.as_deref(),
                format_selector,
                &watch_url,
                prefer_visionos,
            );
            run_command_with_timeout(&mut cmd, YTDLP_RESOLVE_TIMEOUT).with_context(|| {
                format!(
                    "Failed to run yt-dlp at '{}' (is it installed?)",
                    ytdlp_path.display()
                )
            })
        };

        let first_output = run(true)?;
        let output = if first_output.status.success() {
            first_output
        } else {
            let first_error = last_non_empty_line(&String::from_utf8_lossy(&first_output.stderr))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("exited with {}", first_output.status));
            warn!(
                "yt-dlp preferred client failed for {video_id} ({first_error}); retrying with default clients"
            );
            run(false)?
        };

        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr_last_line = last_non_empty_line(&stderr);
        let stderr_suffix = || {
            stderr_last_line
                .map(|line| format!(" (stderr: {line})"))
                .unwrap_or_default()
        };

        if !output.status.success() {
            let detail = stderr_last_line.unwrap_or("no stderr output");
            anyhow::bail!("yt-dlp exited with {}: {detail}", output.status);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout
            .lines()
            .find(|l| !l.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("yt-dlp returned empty output{}", stderr_suffix()))?;

        let mut parts = line.splitn(6, '\t');
        let protocol = parts.next().unwrap_or("").trim();
        let ext = parts.next().unwrap_or("m4a").trim();
        let abr_kbps = parts.next().unwrap_or("").trim().parse::<f64>().ok();
        let content_length = parts.next().unwrap_or("").trim().parse::<u64>().ok();
        let headers_json = parts.next().unwrap_or("").trim();
        let url = parts.next().unwrap_or("").trim();

        let http_headers = parse_flat_json_headers(headers_json);

        if !is_direct_stream_url(url) {
            anyhow::bail!(
                "yt-dlp returned an invalid or manifest URL (len={}){}",
                url.len(),
                stderr_suffix()
            );
        }

        let format_hint = if ext.eq_ignore_ascii_case("webm") {
            "webm".to_string()
        } else {
            "m4a".to_string()
        };
        let bitrate = abr_kbps.map(|k| (k * 1000.0) as u64).unwrap_or(0);

        let header_names: Vec<&str> = http_headers.iter().map(|(k, _)| k.as_str()).collect();
        info!(
            "Resolved {video_id} via yt-dlp ({}): hint={format_hint}, bitrate={bitrate}, content_length={content_length:?}, headers={}",
            ytdlp_path.display(),
            http_headers.len()
        );
        debug!("yt-dlp stream headers forwarded: {header_names:?}");

        Ok(ResolvedStream {
            video_id,
            url: url.to_string(),
            format_hint,
            protocol: protocol.to_string(),
            ext: ext.to_string(),
            content_length,
            bitrate,
            http_headers,
            resolved_at: Instant::now(),
        })
    })
    .await
    .context("yt-dlp blocking task panicked")?
}

pub(super) fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
}

pub(super) fn parse_flat_json_headers(json: &str) -> Vec<(String, String)> {
    let Ok(map) = serde_json::from_str::<serde_json::Map<String, Value>>(json) else {
        return Vec::new();
    };

    let mut headers = Vec::new();
    for (key, value) in map {
        let Some(val_str) = value.as_str() else {
            continue;
        };
        let lower_key = key.to_ascii_lowercase();
        let allowed = matches!(
            lower_key.as_str(),
            "user-agent"
                | "accept"
                | "accept-language"
                | "referer"
                | "origin"
                | "sec-fetch-mode"
                | "sec-fetch-site"
                | "sec-fetch-dest"
        );
        if allowed && !val_str.is_empty() {
            headers.push((key, val_str.to_string()));
        }
    }

    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_manifest_urls() {
        assert!(is_direct_stream_url("https://example.com/audio?itag=140"));
        assert!(!is_direct_stream_url("https://example.com/audio.M3U8?x=1"));
        assert!(!is_direct_stream_url(
            "https://manifest.googlevideo.com/path"
        ));
        assert!(!is_direct_stream_url("file:///audio.m4a"));
    }

    #[test]
    fn last_non_empty_line_skips_trailing_blank_lines() {
        assert_eq!(
            last_non_empty_line("line one\nERROR: Sign in to confirm you're not a bot\n \r\n\n"),
            Some("ERROR: Sign in to confirm you're not a bot")
        );
        assert_eq!(last_non_empty_line("single line"), Some("single line"));
        assert_eq!(last_non_empty_line(" \n\t\r\n"), None);
        assert_eq!(last_non_empty_line(""), None);
    }

    #[test]
    fn ytdlp_command_prefers_visionos_client_when_requested() {
        let args = |prefer_visionos| {
            let cmd = ytdlp_command(
                Path::new("yt-dlp.exe"),
                None,
                "bestaudio",
                "https://www.youtube.com/watch?v=test",
                prefer_visionos,
            );
            cmd.get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        let preferred = args(true);
        let default = args(false);
        assert!(preferred.windows(2).any(|pair| {
            pair[0] == "--extractor-args" && pair[1] == "youtube:player_client=visionos"
        }));
        assert!(!default.iter().any(|arg| arg == "--extractor-args"));
        assert!(preferred.windows(2).any(|pair| {
            pair[0] == "--" && pair[1] == "https://www.youtube.com/watch?v=test"
        }));
    }

    #[test]
    fn validate_video_id_rejects_invalid_characters() {
        assert!(validate_video_id("dQw4w9WgXcQ").is_ok());
        assert!(validate_video_id("-bc_123-XYZ").is_ok());
        assert!(validate_video_id("").is_err());
        assert!(validate_video_id("abc&list=evil").is_err());
        assert!(validate_video_id("abc?foo=bar").is_err());
        assert!(validate_video_id("abc/def").is_err());
    }

    #[test]
    fn parse_flat_json_headers_extracts_ytdlp_headers() {
        let raw = r#"{"User-Agent": "Mozilla/5.0 (Windows NT 10.0)", "Referer": "https://music.youtube.com/", "Origin": "https://music.youtube.com", "Accept": "text/html,*/*;q=0.8", "Accept-Language": "en-US,en;q=0.9", "Range": "bytes=0-1", "Host": "example.com", "Extra": 123, "Sec-Fetch-Mode": "navigate"}"#;
        let parsed = parse_flat_json_headers(raw);
        let get = |name: &str| {
            parsed
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(parsed.len(), 6);
        assert_eq!(get("User-Agent"), Some("Mozilla/5.0 (Windows NT 10.0)"));
        assert_eq!(get("Referer"), Some("https://music.youtube.com/"));
        assert_eq!(get("Origin"), Some("https://music.youtube.com"));
        assert_eq!(get("Accept"), Some("text/html,*/*;q=0.8"));
        assert_eq!(get("Accept-Language"), Some("en-US,en;q=0.9"));
        assert_eq!(get("Sec-Fetch-Mode"), Some("navigate"));
    }

    #[test]
    fn parse_flat_json_headers_handles_unicode_escapes() {
        let raw = r#"{"User-Agent": "Test\u0020Agent", "Accept": "text\u002fplain"}"#;
        let parsed = parse_flat_json_headers(raw);
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains(&("User-Agent".to_string(), "Test Agent".to_string())));
        assert!(parsed.contains(&("Accept".to_string(), "text/plain".to_string())));
    }
}
