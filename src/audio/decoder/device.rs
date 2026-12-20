use super::*;

impl DecoderThread {
    pub(super) fn ensure_output(&mut self) -> Result<(u32, usize)> {
        if let Some(ref out) = self.output {
            return Ok((out.sample_rate, out.channels));
        }
        self.rebuild_output()
    }

    pub(super) fn rebuild_output(&mut self) -> Result<(u32, usize)> {
        self.output = None;
        self.producer = None;
        self.pending_pcm.clear();
        self.pending_offset = 0;

        let (out, prod) = AudioOutput::open_default_with_buffer(
            self.controls.clone(),
            self.event_tx.clone(),
            RINGBUF_DURATION_MS,
        )?;
        let rate = out.sample_rate;
        let channels = out.channels;
        let device_name = out.device_name.clone();

        let new_resampler = if let Some(ref active) = self.active {
            match active.decoder.codec_params().sample_rate {
                Some(src_rate) if src_rate != rate => {
                    Some(TrackResampler::new(src_rate, rate, channels)?)
                }
                _ => None,
            }
        } else {
            None
        };

        let _ = self.event_tx.try_send(AudioEvent::OutputInfo {
            device_name,
            sample_rate_hz: rate,
        });

        self.output = Some(out);
        self.producer = Some(prod);
        self.consecutive_decode_io_errors = 0;
        self.output_recovery_attempts = 0;
        self.next_output_retry_at = None;

        if let Some(ref mut active) = self.active {
            active.resampler = new_resampler;
        }

        tracing::info!("WASAPI output opened: {rate} Hz, {channels} ch");
        Ok((rate, channels))
    }
}
