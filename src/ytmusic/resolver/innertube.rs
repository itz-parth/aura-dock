use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) struct InnerTubeClient {
    client_name: &'static str,
    client_version: &'static str,
    pub(super) header_client_name: &'static str,
    user_agent: &'static str,
}

impl InnerTubeClient {
    pub(super) const ANDROID_VR: Self = Self {
        client_name: "ANDROID_VR",
        client_version: "1.60.19",
        header_client_name: "28",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
    };

    pub(super) const IOS: Self = Self {
        client_name: "IOS",
        client_version: "7.33",
        header_client_name: "5",
        user_agent: "com.apple.iphoneos.music/7.33 (iPhone; CPU OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1",
    };

    fn http_headers(&self) -> Vec<(String, String)> {
        vec![
            ("User-Agent".to_string(), self.user_agent.to_string()),
            (
                "X-YouTube-Client-Name".to_string(),
                self.header_client_name.to_string(),
            ),
            (
                "X-YouTube-Client-Version".to_string(),
                self.client_version.to_string(),
            ),
        ]
    }
}

#[derive(Clone, Debug)]
pub(super) struct InnertubeCandidate {
    url: String,
    format_hint: String,
    bitrate: u64,
    content_length: Option<u64>,
}

pub(super) fn parse_content_length(value: &Value) -> Option<u64> {
    match value {
        Value::String(s) => s.trim().parse::<u64>().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

pub(super) fn innertube_playability_error(json: &Value) -> Option<String> {
    let status_obj = json.get("playabilityStatus")?;
    let status = status_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    if status == "OK" {
        return None;
    }
    let reason = status_obj
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("no reason provided");
    Some(format!("InnerTube playabilityStatus={status}: {reason}"))
}

impl StreamResolver {
    pub(super) async fn resolve_via_innertube(
        &self,
        video_id: &str,
        quality: AudioQuality,
    ) -> Result<ResolvedStream> {
        let body_av = serde_json::json!({
            "videoId": video_id,
            "context": {
                "client": {
                    "clientName": "ANDROID_VR",
                    "clientVersion": "1.60.19",
                    "deviceMake": "Oculus",
                    "deviceModel": "Quest 3",
                    "osName": "Android",
                    "osVersion": "12L",
                    "androidSdkVersion": 32,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "contentCheckOk": true,
            "racyCheckOk": true
        });

        let body_ios = serde_json::json!({
            "videoId": video_id,
            "context": {
                "client": {
                    "clientName": "IOS",
                    "clientVersion": "7.33",
                    "deviceMake": "iPhone",
                    "deviceModel": "iPhone",
                    "osName": "iOS",
                    "osVersion": "17_0",
                    "androidSdkVersion": 0,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "contentCheckOk": true,
            "racyCheckOk": true
        });

        let av_client = InnerTubeClient::ANDROID_VR;
        let response_av = self
            .client
            .post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
            .header("Content-Type", "application/json")
            .header("User-Agent", av_client.user_agent)
            .header("X-YouTube-Client-Name", av_client.header_client_name)
            .header("X-YouTube-Client-Version", av_client.client_version)
            .body(body_av.to_string())
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .context("InnerTube player ANDROID_VR request timed out or failed")?;

        let status_av = response_av.status();

        if status_av.is_success() {
            let json_av = response_av
                .json::<Value>()
                .await
                .context("Failed to parse InnerTube player JSON")?;
            return self
                .parse_innertube_formats(json_av, video_id, quality, &av_client)
                .await;
        }

        let ios_client = InnerTubeClient::IOS;
        let response_ios = self
            .client
            .post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
            .header("Content-Type", "application/json")
            .header("User-Agent", ios_client.user_agent)
            .header("X-YouTube-Client-Name", ios_client.header_client_name)
            .header("X-YouTube-Client-Version", ios_client.client_version)
            .body(body_ios.to_string())
            .timeout(Duration::from_secs(4))
            .send()
            .await
            .context("InnerTube player IOS request timed out or failed")?;

        let status_ios = response_ios.status();

        if status_ios.is_success() {
            let json_ios = response_ios
                .json::<Value>()
                .await
                .context("Failed to parse InnerTube player JSON")?;
            return self
                .parse_innertube_formats(json_ios, video_id, quality, &ios_client)
                .await;
        }

        warn!(
            "InnerTube ANDROID_VR returned {} and IOS returned {} for {}",
            status_av, status_ios, video_id
        );
        Err(anyhow::anyhow!(
            "InnerTube player both ANDROID_VR and IOS failed for {}",
            video_id
        ))
    }

    pub(super) async fn parse_innertube_formats(
        &self,
        json: Value,
        video_id: &str,
        quality: AudioQuality,
        client: &InnerTubeClient,
    ) -> Result<ResolvedStream> {
        let started = Instant::now();

        if let Some(err) = innertube_playability_error(&json) {
            warn!("{err}");
            return Err(anyhow::anyhow!(err));
        }

        let mut candidates: Vec<InnertubeCandidate> = Vec::new();

        if let Some(formats) = json
            .get("streamingData")
            .and_then(|s| s.get("adaptiveFormats"))
            .and_then(|a| a.as_array())
        {
            for fmt_val in formats {
                let Some(fmt) = fmt_val.as_object() else {
                    continue;
                };

                if fmt.contains_key("signatureCipher") || fmt.contains_key("cipher") {
                    continue;
                }

                let url = fmt.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let lower = url.to_ascii_lowercase();

                if lower.contains(".m3u8") || lower.contains("manifest.googlevideo.com") {
                    continue;
                }
                if !lower.starts_with("http://") && !lower.starts_with("https://") {
                    continue;
                }

                let mime_lower = fmt
                    .get("mimeType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !mime_lower.starts_with("audio/") {
                    continue;
                }

                let is_mp4 = mime_lower.contains("mp4") || mime_lower.contains("m4a");
                let is_webm = mime_lower.contains("webm");
                if !is_mp4 && !is_webm {
                    continue;
                }
                let format_hint = if is_mp4 { "m4a" } else { "webm" }.to_string();

                let bitrate = fmt
                    .get("averageBitrate")
                    .or_else(|| fmt.get("bitrate"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);

                let content_length = fmt.get("contentLength").and_then(parse_content_length);

                candidates.push(InnertubeCandidate {
                    url: url.to_string(),
                    format_hint,
                    bitrate,
                    content_length,
                });
            }
        }

        let selected =
            Self::select_innertube_by_quality(&candidates, quality).ok_or_else(|| {
                anyhow::anyhow!(
                    "No playable audio format found in InnerTube response for {video_id}"
                )
            })?;

        let InnertubeCandidate {
            url,
            format_hint,
            bitrate,
            content_length,
        } = selected;

        let ext = if format_hint == "m4a" {
            "m4a".to_string()
        } else {
            "webm".to_string()
        };

        let content_length = content_length.or_else(|| {
            json.get("streamingData")
                .and_then(|s| s.get("contentLength"))
                .and_then(parse_content_length)
        });

        let protocol = "https".to_string();

        info!(
            "Resolved {video_id} via InnerTube ({}) in {:?}: hint={format_hint}, bitrate={bitrate}, content_length={content_length:?}",
            client.client_name,
            started.elapsed(),
            format_hint = format_hint,
            bitrate = bitrate,
            content_length = content_length
        );

        Ok(ResolvedStream {
            video_id: video_id.to_string(),
            url,
            format_hint: format_hint.clone(),
            protocol,
            ext,
            content_length,
            bitrate,
            http_headers: client.http_headers(),
            resolved_at: Instant::now(),
        })
    }

    fn select_innertube_by_quality(
        candidates: &[InnertubeCandidate],
        quality: AudioQuality,
    ) -> Option<InnertubeCandidate> {
        if candidates.is_empty() {
            return None;
        }

        match quality {
            AudioQuality::High => candidates
                .iter()
                .filter(|c| (NORMAL_TARGET_BITRATE..=HIGH_MAX_BITRATE).contains(&c.bitrate))
                .min_by_key(|c| c.bitrate.abs_diff(HIGH_PREFERRED_BITRATE))
                .or_else(|| candidates.iter().max_by_key(|c| c.bitrate))
                .cloned(),
            AudioQuality::Normal => candidates
                .iter()
                .min_by_key(|c| c.bitrate.abs_diff(NORMAL_TARGET_BITRATE))
                .cloned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playability_status_error_formats_status_and_reason() {
        let json = serde_json::json!({
            "playabilityStatus": {
                "status": "LOGIN_REQUIRED",
                "reason": "Sign in to confirm you're not a bot"
            }
        });
        assert_eq!(
            innertube_playability_error(&json).as_deref(),
            Some("InnerTube playabilityStatus=LOGIN_REQUIRED: Sign in to confirm you're not a bot")
        );

        let ok = serde_json::json!({ "playabilityStatus": { "status": "OK" } });
        assert_eq!(innertube_playability_error(&ok), None);
    }

    #[tokio::test]
    async fn innertube_playability_status_error_surfaces_reason() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "playabilityStatus": {
                "status": "UNPLAYABLE",
                "reason": "This video is not available in your country"
            },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        let err = result.expect_err("non-OK playabilityStatus must fail");
        let message = err.to_string();
        assert!(
            message.contains("UNPLAYABLE"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("This video is not available in your country"),
            "missing playability reason: {message}"
        );
    }

    fn test_resolver() -> StreamResolver {
        StreamResolver::new(ReqwestClient::new())
    }

    #[tokio::test]
    async fn innertube_prefers_mp4_over_webm() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio.webm",
                        "mimeType": "audio/webm; codecs=opus",
                        "averageBitrate": 160000
                    },
                    {
                        "url": "https://example.com/audio.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.format_hint, "m4a");
        assert_eq!(stream.url, "https://example.com/audio.m4a");
    }

    #[tokio::test]
    async fn innertube_skips_signature_cipher() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_ciphered.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "signatureCipher": "s=abc",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_clean.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_clean.m4a");
    }

    #[tokio::test]
    async fn innertube_skips_cipher_key() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_ciphered.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "cipher": "s=abc",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_clean.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_clean.m4a");
    }

    #[tokio::test]
    async fn innertube_does_not_reject_url_containing_cipher() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_cipher_named.m4a?cipher=1",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap().url,
            "https://example.com/audio_cipher_named.m4a?cipher=1"
        );
    }

    #[tokio::test]
    async fn innertube_rejects_m3u8_and_manifest() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio.m3u8",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://manifest.googlevideo.com/api/manifest",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_valid.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_valid.m4a");
    }

    #[tokio::test]
    async fn innertube_high_quality_prefers_sweet_spot() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_low.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 64000
                    },
                    {
                        "url": "https://example.com/audio_high.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000
                    },
                    {
                        "url": "https://example.com/audio_sweet.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::High,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_sweet.m4a");
    }

    #[tokio::test]
    async fn innertube_normal_quality_prefers_under_128kbps() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_256.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000
                    },
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/audio_64.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 64000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_128.m4a");
    }

    #[tokio::test]
    async fn innertube_no_playable_format_returns_error() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/video.mp4",
                        "mimeType": "video/mp4; codecs=avc1.42E01E",
                        "averageBitrate": 1000000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn innertube_rejects_video_only_mime_types() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/video.mp4",
                        "mimeType": "video/mp4; codecs=avc1.42E01E,mp4a.40.2",
                        "averageBitrate": 128000
                    },
                    {
                        "url": "https://example.com/video.webm",
                        "mimeType": "video/webm; codecs=vp9,opus",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn innertube_bitrate_falls_back_to_bitrate_field() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_low.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "bitrate": 64000
                    },
                    {
                        "url": "https://example.com/audio_target.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "bitrate": 160000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::High,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_target.m4a");
        assert_eq!(stream.bitrate, 160_000);
    }

    #[tokio::test]
    async fn innertube_content_length_parsed_from_chosen_format() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_high.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000,
                        "contentLength": "999999"
                    },
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000,
                        "contentLength": "123456"
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.url, "https://example.com/audio_128.m4a");
        assert_eq!(stream.content_length, Some(123_456));
    }

    #[tokio::test]
    async fn innertube_content_length_falls_back_to_streaming_data() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "contentLength": "654321",
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        assert_eq!(stream.content_length, Some(654_321));
    }

    #[tokio::test]
    async fn innertube_normal_quality_picks_128k_not_lowest() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_32.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 32000
                    },
                    {
                        "url": "https://example.com/audio_192.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 192000
                    },
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().url, "https://example.com/audio_128.m4a");
    }

    #[tokio::test]
    async fn innertube_high_quality_ignores_very_low_bitrate() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_32.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 32000
                    },
                    {
                        "url": "https://example.com/audio_48.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 48000
                    },
                    {
                        "url": "https://example.com/audio_160.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 160000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::High,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().url, "https://example.com/audio_160.m4a");
    }

    #[tokio::test]
    async fn innertube_high_quality_falls_back_to_highest() {
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_32.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 32000
                    },
                    {
                        "url": "https://example.com/audio_48.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 48000
                    },
                    {
                        "url": "https://example.com/audio_256.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 256000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::High,
                &InnerTubeClient::ANDROID_VR,
            )
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().url, "https://example.com/audio_256.m4a");
    }

    #[tokio::test]
    async fn innertube_ios_client_uses_id_5_and_matching_headers() {
        assert_eq!(InnerTubeClient::IOS.header_client_name, "5");
        let resolver = test_resolver();
        let json = serde_json::json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "url": "https://example.com/audio_128.m4a",
                        "mimeType": "audio/mp4; codecs=mp4a.40.2",
                        "averageBitrate": 128000
                    }
                ]
            }
        });
        let result = resolver
            .parse_innertube_formats(
                json,
                "test_video",
                AudioQuality::Normal,
                &InnerTubeClient::IOS,
            )
            .await;
        assert!(result.is_ok());
        let stream = result.unwrap();
        let header = |name: &str| {
            stream
                .http_headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(header("X-YouTube-Client-Name"), Some("5"));
        assert_eq!(header("X-YouTube-Client-Version"), Some("7.33"));
        assert!(header("User-Agent").is_some_and(|ua| ua.contains("com.apple.iphoneos.music/7.33")));
    }
}
