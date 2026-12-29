use super::*;

impl DecoderThread {
    pub(super) fn decode_next_packet(&mut self) -> DecodeOutcome {
        let Some(device_out) = self.output.as_ref() else {
            return DecodeOutcome::Continue;
        };
        let device_rate = device_out.sample_rate;
        let device_channels = device_out.channels;

        let Some(ref mut active) = self.active else {
            return DecodeOutcome::Continue;
        };

        let packet = match active.format.next_packet() {
            Ok(pkt) => pkt,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                if let Some(fatal) = active.stats.take_error() {
                    tracing::error!("Stream I/O error reported at demux EOF: {fatal}");
                    let generation = self.generation;
                    self.active = None;
                    self.consecutive_decode_io_errors = 0;
                    let _ = self.event_tx.try_send(AudioEvent::Error {
                        generation,
                        message: fatal,
                    });
                    return DecodeOutcome::Error;
                }
                self.pending_pcm.clear();
                self.pending_offset = 0;
                if let Some(ref mut resampler) = active.resampler {
                    if let Err(flush_err) = resampler.flush(&mut self.pending_pcm) {
                        tracing::warn!("Resampler tail flush failed: {flush_err:#}");
                    }
                }
                self.active = None;
                self.consecutive_decode_io_errors = 0;
                return DecodeOutcome::Ended;
            }
            Err(SymphoniaError::ResetRequired) => {
                active.decoder.reset();
                return DecodeOutcome::Continue;
            }
            Err(err) => {
                let msg = active
                    .stats
                    .take_error()
                    .unwrap_or_else(|| format!("Stream read error: {err}"));
                tracing::error!("Demux error: {msg} (raw: {err})");
                let generation = self.generation;
                self.active = None;
                let _ = self.event_tx.try_send(AudioEvent::Error {
                    generation,
                    message: msg,
                });
                return DecodeOutcome::Error;
            }
        };

        if packet.track_id() != active.track_id {
            return DecodeOutcome::Continue;
        }

        if let Some(tb) = active.time_base {
            if active.last_position_emit.elapsed() >= POSITION_EMIT_INTERVAL {
                let t = tb.calc_time(packet.ts());
                let pos = Duration::from_secs(t.seconds) + Duration::from_secs_f64(t.frac);
                let _ = self.event_tx.try_send(AudioEvent::PositionUpdate {
                    generation: self.generation,
                    position: pos,
                    buffered_fraction: active.stats.buffered_fraction(),
                });
                active.last_position_emit = Instant::now();
            }
        }

        let decoded = match active.decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(msg)) => {
                tracing::warn!("Skipping corrupt audio frame: {msg}");
                return DecodeOutcome::Continue;
            }
            Err(SymphoniaError::IoError(err)) => {
                if let Some(fatal) = active.stats.take_error() {
                    tracing::error!("Fatal stream I/O error during decode: {fatal} (raw: {err})");
                    let generation = self.generation;
                    self.active = None;
                    self.consecutive_decode_io_errors = 0;
                    let _ = self.event_tx.try_send(AudioEvent::Error {
                        generation,
                        message: fatal,
                    });
                    return DecodeOutcome::Error;
                }
                self.consecutive_decode_io_errors =
                    self.consecutive_decode_io_errors.saturating_add(1);
                if self.consecutive_decode_io_errors >= MAX_TRANSIENT_DECODE_IO_ERRORS {
                    tracing::error!(
                        "Fatal stream I/O error during decode after {} consecutive failures: {err}",
                        self.consecutive_decode_io_errors
                    );
                    let generation = self.generation;
                    self.active = None;
                    self.consecutive_decode_io_errors = 0;
                    let _ = self.event_tx.try_send(AudioEvent::Error {
                        generation,
                        message: format!("Stream I/O error: {err}"),
                    });
                    return DecodeOutcome::Error;
                }
                tracing::warn!(
                    "Transient stream I/O error during decode ({}/{}): {err}",
                    self.consecutive_decode_io_errors,
                    MAX_TRANSIENT_DECODE_IO_ERRORS
                );

                active.decoder.reset();
                thread::sleep(TRANSIENT_DECODE_IO_BACKOFF);
                return DecodeOutcome::Continue;
            }
            Err(err) => {
                tracing::error!("Fatal decode error: {err}");
                let generation = self.generation;
                self.active = None;
                let _ = self.event_tx.try_send(AudioEvent::Error {
                    generation,
                    message: format!("Decode error: {err}"),
                });
                return DecodeOutcome::Error;
            }
        };
        self.consecutive_decode_io_errors = 0;

        let spec = *decoded.spec();
        let src_channels = spec.channels.count().max(1);
        let src_rate = spec.rate;

        let need_new_buf = match active.sample_buf.as_ref() {
            Some(buf) => {
                buf.capacity() < decoded.capacity() || active.sample_buf_spec != Some(spec)
            }
            None => true,
        };
        if need_new_buf {
            active.sample_buf = Some(SampleBuffer::<f32>::new(
                decoded.capacity() as u64,
                SignalSpec::new(src_rate, spec.channels),
            ));
            active.sample_buf_spec = Some(spec);
        }

        let sample_buf = active.sample_buf.as_mut().expect("sample_buf initialized");
        sample_buf.copy_interleaved_ref(decoded);
        let raw_samples = sample_buf.samples();

        if src_rate == device_rate {
            active.resampler = None;
        } else if active
            .resampler
            .as_ref()
            .is_none_or(|r| r.in_rate != src_rate)
        {
            match TrackResampler::new(src_rate, device_rate, device_channels) {
                Ok(r) => active.resampler = Some(r),
                Err(err) => {
                    tracing::error!("Resampler creation failed: {err:#}");
                    let generation = self.generation;
                    self.active = None;
                    let _ = self.event_tx.try_send(AudioEvent::Error {
                        generation,
                        message: format!("Resampler error: {err}"),
                    });
                    return DecodeOutcome::Error;
                }
            }
        }

        self.pending_pcm.clear();
        self.pending_offset = 0;

        if let Some(ref mut resampler) = active.resampler {
            if src_channels == device_channels {
                if let Err(err) = resampler.push_and_process(raw_samples, &mut self.pending_pcm) {
                    tracing::error!("Resample error: {err:#}");
                    let generation = self.generation;
                    self.active = None;
                    let _ = self.event_tx.try_send(AudioEvent::Error {
                        generation,
                        message: format!("Resample error: {err}"),
                    });
                    return DecodeOutcome::Error;
                }
            } else {
                self.adapt_buf.clear();
                adapt_channels(
                    raw_samples,
                    src_channels,
                    device_channels,
                    &mut self.adapt_buf,
                );
                if let Err(err) = resampler.push_and_process(&self.adapt_buf, &mut self.pending_pcm)
                {
                    tracing::error!("Resample error: {err:#}");
                    let generation = self.generation;
                    self.active = None;
                    let _ = self.event_tx.try_send(AudioEvent::Error {
                        generation,
                        message: format!("Resample error: {err}"),
                    });
                    return DecodeOutcome::Error;
                }
            }
        } else if src_channels == device_channels {
            self.pending_pcm.extend_from_slice(raw_samples);
        } else {
            adapt_channels(
                raw_samples,
                src_channels,
                device_channels,
                &mut self.pending_pcm,
            );
        }

        self.push_pending_to_ringbuf();
        if let Some(ref mut active) = self.active {
            if !active.first_packet_decoded {
                active.first_packet_decoded = true;
                let _ = self.event_tx.try_send(AudioEvent::Buffering {
                    generation: self.generation,
                    is_buffering: false,
                });
            }
        }
        DecodeOutcome::Continue
    }
}
