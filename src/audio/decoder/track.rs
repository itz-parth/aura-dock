use super::*;

impl DecoderThread {
    pub(super) fn load_and_play(
        &mut self,
        source: HttpRangeMediaSource,
        format_hint: &str,
        generation: u64,
        start_paused: bool,
    ) {
        self.generation = generation;
        self.active = None;
        self.pending_pcm.clear();
        self.pending_offset = 0;
        self.consecutive_decode_io_errors = 0;
        self.paused = start_paused;
        self.controls.request_flush();
        self.controls.set_paused(start_paused);

        let _ = self.event_tx.try_send(AudioEvent::Buffering {
            generation,
            is_buffering: true,
        });

        let (device_rate, device_channels) = match self.ensure_output() {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::error!("Failed to initialize audio output: {err:#}");
                let _ = self.event_tx.try_send(AudioEvent::Buffering {
                    generation,
                    is_buffering: false,
                });
                let _ = self.event_tx.try_send(AudioEvent::Error {
                    generation,
                    message: format!("Audio output error: {err}"),
                });
                return;
            }
        };

        let stats = source.stats();
        let mss = MediaSourceStream::new(Box::new(source), Default::default());
        let mut hint = Hint::new();
        if !format_hint.is_empty() {
            if format_hint.contains('/') {
                hint.mime_type(format_hint);
            } else {
                hint.with_extension(format_hint);
            }
        }

        let probed = match symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        ) {
            Ok(probed) => probed,
            Err(err) => {
                stats.log_probe_failure(&err);
                let msg = stats
                    .take_error()
                    .unwrap_or_else(|| format!("Unsupported stream: {err}"));
                tracing::error!("Symphonia probe failed: {msg} (raw: {err})");
                let _ = self.event_tx.try_send(AudioEvent::Buffering {
                    generation,
                    is_buffering: false,
                });
                let _ = self.event_tx.try_send(AudioEvent::Error {
                    generation,
                    message: msg,
                });
                return;
            }
        };

        let format = probed.format;
        stats.enable_seeking();
        let Some(track) = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        else {
            let _ = self.event_tx.try_send(AudioEvent::Buffering {
                generation,
                is_buffering: false,
            });
            let _ = self.event_tx.try_send(AudioEvent::Error {
                generation,
                message: "No audio track found in stream".into(),
            });
            return;
        };

        let track_id = track.id;
        let codec_params = track.codec_params.clone();
        let time_base = codec_params.time_base;

        let decoder = match symphonia::default::get_codecs()
            .make(&codec_params, &DecoderOptions::default())
        {
            Ok(dec) => dec,
            Err(err) => {
                tracing::error!("Symphonia decoder init failed: {err}");
                let _ = self.event_tx.try_send(AudioEvent::Buffering {
                    generation,
                    is_buffering: false,
                });
                let _ = self.event_tx.try_send(AudioEvent::Error {
                    generation,
                    message: format!("Codec error: {err}"),
                });
                return;
            }
        };

        let resampler = match codec_params.sample_rate {
            Some(src_rate) if src_rate != device_rate => {
                match TrackResampler::new(src_rate, device_rate, device_channels) {
                    Ok(r) => Some(r),
                    Err(err) => {
                        tracing::error!("Resampler init failed: {err:#}");
                        let _ = self.event_tx.try_send(AudioEvent::Buffering {
                            generation,
                            is_buffering: false,
                        });
                        let _ = self.event_tx.try_send(AudioEvent::Error {
                            generation,
                            message: format!("Resampler error: {err}"),
                        });
                        return;
                    }
                }
            }
            _ => None,
        };

        self.active = Some(ActiveTrack {
            format,
            decoder,
            track_id,
            time_base,
            sample_buf: None,
            sample_buf_spec: None,
            resampler,
            last_position_emit: Instant::now() - POSITION_EMIT_INTERVAL,
            stats: stats.clone(),
        });

        let _ = self.event_tx.try_send(AudioEvent::Buffering {
            generation,
            is_buffering: false,
        });
        let _ = self.event_tx.try_send(AudioEvent::PositionUpdate {
            generation,
            position: Duration::ZERO,
            buffered_fraction: stats.buffered_fraction(),
        });
    }

    pub(super) fn seek_active(&mut self, target: Duration) {
        let Some(ref mut active) = self.active else {
            return;
        };

        self.pending_pcm.clear();
        self.pending_offset = 0;
        self.consecutive_decode_io_errors = 0;
        if let Some(ref mut resampler) = active.resampler {
            resampler.reset();
        }

        let seek_to = SeekTo::Time {
            time: Time::from(target),
            track_id: Some(active.track_id),
        };

        match active.format.seek(SeekMode::Coarse, seek_to) {
            Ok(seeked) => {
                active.decoder.reset();
                self.controls.request_flush();
                let pos = active
                    .time_base
                    .map(|tb| {
                        let t = tb.calc_time(seeked.actual_ts);
                        Duration::from_secs(t.seconds) + Duration::from_secs_f64(t.frac)
                    })
                    .unwrap_or(target);
                let _ = self.event_tx.try_send(AudioEvent::PositionUpdate {
                    generation: self.generation,
                    position: pos,
                    buffered_fraction: active.stats.buffered_fraction(),
                });
            }
            Err(err) => {
                // A failed seek (for example while on the non-seekable yt-dlp
                // pipe fallback) should not stop playback. The next decoded
                // packet will refresh the position in the UI.
                tracing::warn!("Seek failed (playback continues): {err}");
            }
        }
    }
}
