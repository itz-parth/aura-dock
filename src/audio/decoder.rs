use std::io::ErrorKind;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use ringbuf::traits::{Observer, Producer};
use ringbuf::HeapProd;
use rubato::{FftFixedInOut, Resampler};
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use crate::audio::output::{AudioOutput, OutputControls};
use crate::state::{AudioCommand, AudioEvent};
use crate::ytmusic::stream::{HttpRangeMediaSource, StreamStats};

/// Target lock-free PCM ring buffer capacity in milliseconds.
const RINGBUF_DURATION_MS: usize = 200;
/// Rubato FFT chunk size (frames per channel).
const RESAMPLER_CHUNK_FRAMES: usize = 1024;
/// Minimum interval between `PositionUpdate` events sent to the Async Controller.
const POSITION_EMIT_INTERVAL: Duration = Duration::from_millis(200);
/// Backoff after a transient decode I/O error that has no fatal stream error yet.
const TRANSIENT_DECODE_IO_BACKOFF: Duration = Duration::from_millis(10);
/// Consecutive transient decode I/O errors before treating the failure as fatal.
const MAX_TRANSIENT_DECODE_IO_ERRORS: u32 = 5;
/// Maximum output-device reopen attempts before surfacing an error.
const MAX_OUTPUT_RECOVERY_ATTEMPTS: u32 = 5;
/// Initial and maximum delay between output-device reopen attempts.
const OUTPUT_RECOVERY_BASE_BACKOFF_MS: u64 = 100;
const OUTPUT_RECOVERY_MAX_BACKOFF_MS: u64 = 1600;
/// Extra grace after the nominal ring-buffer duration when flushing/draining at track end.
const TRACK_END_DRAIN_GRACE_MS: u64 = 1000;

/// Outcome of a single `decode_next_packet` step.
enum DecodeOutcome {
    Continue,
    Ended,
    Error,
}

/// Outcome of an output-device recovery attempt.
enum RecoveryStep {
    /// Loop around again (after a backoff sleep or a handled command).
    Retry,
    /// Output is open and decoding can resume.
    Ready,
    /// Command channel disconnected; exit the decoder thread.
    Disconnected,
}

/// Spawns the dedicated OS decoder thread.
///
/// The decoder thread owns the `symphonia` demuxer/decoder, optional `rubato` resampler,
/// the producer half of the lock-free PCM `ringbuf`, and the `AudioOutput` stream handle.
pub fn spawn_decoder_thread(
    cmd_rx: Receiver<AudioCommand>,
    event_tx: Sender<AudioEvent>,
    initial_volume: f32,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("aura-audio-decoder".to_string())
        .spawn(move || {
            let mut runner = DecoderThread::new(cmd_rx, event_tx, initial_volume);
            runner.run();
        })
}

struct ActiveTrack {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    sample_buf: Option<SampleBuffer<f32>>,
    resampler: Option<TrackResampler>,
    last_position_emit: Instant,
    /// Cloneable handle for reading the buffered fraction of the active stream.
    stats: StreamStats,
}

struct TrackResampler {
    inner: FftFixedInOut<f32>,
    /// Input sample rate this resampler was created for; used to detect mid-stream rate changes.
    in_rate: u32,
    channels: usize,
    staging_interleaved: Vec<f32>,
    planar_in: Vec<Vec<f32>>,
}

impl TrackResampler {
    fn new(in_rate: u32, out_rate: u32, channels: usize) -> Result<Self> {
        let inner = FftFixedInOut::<f32>::new(
            in_rate as usize,
            out_rate as usize,
            RESAMPLER_CHUNK_FRAMES,
            channels,
        )
        .context("Failed to initialize rubato FftFixedInOut resampler")?;

        let chunk_frames = inner.input_frames_next();
        let planar_in = vec![vec![0.0; chunk_frames]; channels];

        Ok(Self {
            inner,
            in_rate,
            channels,
            staging_interleaved: Vec::with_capacity(chunk_frames * channels * 2),
            planar_in,
        })
    }

    fn reset(&mut self) {
        self.inner.reset();
        self.staging_interleaved.clear();
    }

    fn push_and_process(&mut self, interleaved: &[f32], out: &mut Vec<f32>) -> Result<()> {
        self.staging_interleaved.extend_from_slice(interleaved);

        loop {
            let needed_frames = self.inner.input_frames_next();
            let needed_samples = needed_frames * self.channels;
            if self.staging_interleaved.len() < needed_samples {
                break;
            }

            // De-interleave `needed_frames` into `self.planar_in`.
            for ch in 0..self.channels {
                self.planar_in[ch].resize(needed_frames, 0.0);
            }
            for frame_idx in 0..needed_frames {
                let base = frame_idx * self.channels;
                for ch in 0..self.channels {
                    self.planar_in[ch][frame_idx] = self.staging_interleaved[base + ch];
                }
            }
            self.staging_interleaved.drain(..needed_samples);

            let resampled = self
                .inner
                .process(&self.planar_in, None)
                .context("Rubato resampling failed")?;

            interleave_planar(&resampled, self.channels, out);
        }

        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<f32>) -> Result<()> {
        if self.staging_interleaved.is_empty() {
            return Ok(());
        }
        let remaining_frames = self.staging_interleaved.len() / self.channels;
        if remaining_frames == 0 {
            self.staging_interleaved.clear();
            return Ok(());
        }

        for ch in 0..self.channels {
            self.planar_in[ch].clear();
            self.planar_in[ch].resize(remaining_frames, 0.0);
        }
        for frame_idx in 0..remaining_frames {
            let base = frame_idx * self.channels;
            for ch in 0..self.channels {
                self.planar_in[ch][frame_idx] = self.staging_interleaved[base + ch];
            }
        }
        self.staging_interleaved.clear();

        let resampled = self
            .inner
            .process_partial(Some(&self.planar_in), None)
            .context("Rubato partial flush failed")?;
        interleave_planar(&resampled, self.channels, out);
        Ok(())
    }
}

fn interleave_planar(resampled: &[Vec<f32>], channels: usize, out: &mut Vec<f32>) {
    let out_frames = resampled.first().map_or(0, Vec::len);
    out.reserve(out_frames * channels);
    for frame_idx in 0..out_frames {
        for channel in resampled.iter().take(channels) {
            out.push(channel[frame_idx]);
        }
    }
}

struct DecoderThread {
    cmd_rx: Receiver<AudioCommand>,
    event_tx: Sender<AudioEvent>,
    controls: OutputControls,
    output: Option<AudioOutput>,
    producer: Option<HeapProd<f32>>,
    active: Option<ActiveTrack>,
    paused: bool,
    pending_pcm: Vec<f32>,
    pending_offset: usize,
    /// Reusable channel-adaptation scratch buffer (avoids per-packet allocation).
    adapt_buf: Vec<f32>,
    consecutive_decode_io_errors: u32,
    output_recovery_attempts: u32,
    next_output_retry_at: Option<Instant>,
}

impl DecoderThread {
    fn new(
        cmd_rx: Receiver<AudioCommand>,
        event_tx: Sender<AudioEvent>,
        initial_volume: f32,
    ) -> Self {
        Self {
            cmd_rx,
            event_tx,
            controls: OutputControls::new(initial_volume),
            output: None,
            producer: None,
            active: None,
            paused: false,
            pending_pcm: Vec::with_capacity(8192),
            pending_offset: 0,
            adapt_buf: Vec::with_capacity(8192),
            consecutive_decode_io_errors: 0,
            output_recovery_attempts: 0,
            next_output_retry_at: None,
        }
    }

    fn run(&mut self) {
        tracing::info!("Audio decoder thread started");

        loop {
            // 1. Handle device hot-swap if signaled by the CPAL error callback.
            if self.controls.take_device_changed() {
                if let Err(err) = self.rebuild_output() {
                    tracing::warn!("Failed to hot-swap audio output device: {err:#}");
                    if self.active.is_none() {
                        let _ = self
                            .event_tx
                            .try_send(AudioEvent::Error(format!("Audio device error: {err}")));
                    }
                    // If a track is active, the recovery path below retries with backoff
                    // and only surfaces an error after repeated failures.
                }
            }

            // 1b. If output is missing while a track is active (e.g. failed hot-swap open),
            // retry opening it with bounded backoff instead of spinning with `output == None`.
            if self.active.is_some() && self.output.is_none() {
                match self.recover_output() {
                    RecoveryStep::Disconnected => break,
                    RecoveryStep::Retry => continue,
                    RecoveryStep::Ready => {}
                }
            }

            // 2. Drain any pending commands without blocking if we are actively decoding.
            if self.active.is_none() || self.paused {
                match self.cmd_rx.recv() {
                    Ok(cmd) => {
                        if !self.handle_command(cmd) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
                continue;
            }

            while let Ok(cmd) = self.cmd_rx.try_recv() {
                if !self.handle_command(cmd) {
                    return;
                }
            }

            if self.active.is_none() || self.paused {
                continue;
            }

            // 3. Flush any remaining PCM from the previous decoded packet into ringbuf.
            if self.pending_offset < self.pending_pcm.len() {
                self.push_pending_to_ringbuf();
                if self.pending_offset < self.pending_pcm.len() {
                    // Ringbuf is full (~200ms buffered); yield briefly so commands stay responsive.
                    thread::sleep(Duration::from_millis(8));
                    continue;
                }
            }

            // 4. Decode the next packet and push PCM into ringbuf.
            match self.decode_next_packet() {
                DecodeOutcome::Continue => {}
                DecodeOutcome::Ended => self.finish_track(),
                DecodeOutcome::Error => {
                    // Track errored; drain any already-buffered audio while staying responsive.
                    self.pending_pcm.clear();
                    self.pending_offset = 0;
                    self.wait_for_ringbuf_drain();
                }
            }
        }

        tracing::info!("Audio decoder thread exiting");
    }

    /// Retries opening the output device with bounded exponential backoff while a track is active.
    fn recover_output(&mut self) -> RecoveryStep {
        if let Some(next_at) = self.next_output_retry_at {
            let now = Instant::now();
            if now < next_at {
                let wait = (next_at - now).min(Duration::from_millis(25));
                match self.cmd_rx.recv_timeout(wait) {
                    Ok(cmd) => {
                        if !self.handle_command(cmd) {
                            return RecoveryStep::Disconnected;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return RecoveryStep::Disconnected,
                }
                return RecoveryStep::Retry;
            }
        }

        match self.rebuild_output() {
            Ok(_) => {
                tracing::info!("Audio output recovered");
                RecoveryStep::Ready
            }
            Err(err) => {
                self.output_recovery_attempts = self.output_recovery_attempts.saturating_add(1);
                if self.output_recovery_attempts >= MAX_OUTPUT_RECOVERY_ATTEMPTS {
                    tracing::error!(
                        "Audio output recovery failed after {} attempts: {err:#}",
                        self.output_recovery_attempts
                    );
                    self.active = None;
                    self.paused = false;
                    self.pending_pcm.clear();
                    self.pending_offset = 0;
                    self.output_recovery_attempts = 0;
                    self.next_output_retry_at = None;
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Audio output error: {err}")));
                } else {
                    let exp = (self.output_recovery_attempts - 1).min(10);
                    let delay_ms = (OUTPUT_RECOVERY_BASE_BACKOFF_MS << exp)
                        .min(OUTPUT_RECOVERY_MAX_BACKOFF_MS);
                    self.next_output_retry_at =
                        Some(Instant::now() + Duration::from_millis(delay_ms));
                    tracing::warn!(
                        "Audio output reopen failed (attempt {}/{}): {err:#}; retrying in {delay_ms} ms",
                        self.output_recovery_attempts,
                        MAX_OUTPUT_RECOVERY_ATTEMPTS
                    );
                }
                RecoveryStep::Retry
            }
        }
    }

    /// Returns `false` if the channel disconnected (never happens unless dropped).
    fn handle_command(&mut self, cmd: AudioCommand) -> bool {
        match cmd {
            AudioCommand::LoadAndPlay {
                source,
                format_hint,
            } => {
                self.load_and_play(source, &format_hint);
            }
            AudioCommand::Pause => {
                self.paused = true;
                self.controls.set_paused(true);
            }
            AudioCommand::Resume => {
                self.paused = false;
                self.controls.set_paused(false);
            }
            AudioCommand::Seek(target) => {
                self.seek_active(target);
            }
            AudioCommand::SetVolume(vol) => {
                self.controls.set_volume(vol);
            }
            AudioCommand::Stop => {
                self.active = None;
                self.paused = false;
                self.pending_pcm.clear();
                self.pending_offset = 0;
                self.consecutive_decode_io_errors = 0;
                self.controls.set_paused(true);
            }
        }
        true
    }

    fn ensure_output(&mut self) -> Result<(u32, usize)> {
        if let Some(ref out) = self.output {
            return Ok((out.sample_rate, out.channels));
        }
        self.rebuild_output()
    }

    fn rebuild_output(&mut self) -> Result<(u32, usize)> {
        // Drop the old stream before opening the new default device.
        self.output = None;
        self.producer = None;
        self.pending_pcm.clear();
        self.pending_offset = 0;

        // Query the device and size the ~200 ms ring buffer from the same config in one step,
        // avoiding the probe-vs-open device-change race.
        let (out, prod) = AudioOutput::open_default_with_buffer(
            self.controls.clone(),
            self.event_tx.clone(),
            RINGBUF_DURATION_MS,
        )?;
        let rate = out.sample_rate;
        let channels = out.channels;
        let device_name = out.device_name.clone();

        // If a track is currently active, prepare its resampler for the new device rate/channels
        // before committing the new output handle.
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

        // Report the active output device + negotiated sample rate to the controller.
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

    fn load_and_play(&mut self, source: HttpRangeMediaSource, format_hint: &str) {
        self.active = None;
        self.pending_pcm.clear();
        self.pending_offset = 0;
        self.consecutive_decode_io_errors = 0;
        self.paused = false;
        self.controls.set_paused(false);

        let _ = self.event_tx.try_send(AudioEvent::Buffering(true));

        let (device_rate, device_channels) = match self.ensure_output() {
            Ok(cfg) => cfg,
            Err(err) => {
                tracing::error!("Failed to initialize audio output: {err:#}");
                let _ = self.event_tx.try_send(AudioEvent::Buffering(false));
                let _ = self
                    .event_tx
                    .try_send(AudioEvent::Error(format!("Audio output error: {err}")));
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
                let _ = self.event_tx.try_send(AudioEvent::Buffering(false));
                let _ = self.event_tx.try_send(AudioEvent::Error(msg));
                return;
            }
        };

        let format = probed.format;
        let Some(track) = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        else {
            let _ = self.event_tx.try_send(AudioEvent::Buffering(false));
            let _ = self
                .event_tx
                .try_send(AudioEvent::Error("No audio track found in stream".into()));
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
                let _ = self.event_tx.try_send(AudioEvent::Buffering(false));
                let _ = self
                    .event_tx
                    .try_send(AudioEvent::Error(format!("Codec error: {err}")));
                return;
            }
        };

        let resampler = match codec_params.sample_rate {
            Some(src_rate) if src_rate != device_rate => {
                match TrackResampler::new(src_rate, device_rate, device_channels) {
                    Ok(r) => Some(r),
                    Err(err) => {
                        tracing::error!("Resampler init failed: {err:#}");
                        let _ = self.event_tx.try_send(AudioEvent::Buffering(false));
                        let _ = self
                            .event_tx
                            .try_send(AudioEvent::Error(format!("Resampler error: {err}")));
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
            resampler,
            last_position_emit: Instant::now() - POSITION_EMIT_INTERVAL,
            stats: stats.clone(),
        });

        let _ = self.event_tx.try_send(AudioEvent::Buffering(false));
        let _ = self.event_tx.try_send(AudioEvent::PositionUpdate {
            position: Duration::ZERO,
            buffered_fraction: stats.buffered_fraction(),
        });
    }

    fn seek_active(&mut self, target: Duration) {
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
                let pos = active
                    .time_base
                    .map(|tb| {
                        let t = tb.calc_time(seeked.actual_ts);
                        Duration::from_secs(t.seconds) + Duration::from_secs_f64(t.frac)
                    })
                    .unwrap_or(target);
                let _ = self.event_tx.try_send(AudioEvent::PositionUpdate {
                    position: pos,
                    buffered_fraction: active.stats.buffered_fraction(),
                });
            }
            Err(err) => {
                tracing::warn!("Seek failed: {err}");
                let _ = self
                    .event_tx
                    .try_send(AudioEvent::Error(format!("Seek failed: {err}")));
            }
        }
    }

    /// Decodes the next packet for the active track.
    fn decode_next_packet(&mut self) -> DecodeOutcome {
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
                // Flush the resampler tail into pending PCM. `run()` pushes the tail fully into
                // the ring buffer and waits for the ring buffer to drain before emitting
                // `TrackEnded`, so an immediate LoadAndPlay cannot clip the last ~200 ms.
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
                self.active = None;
                let _ = self.event_tx.try_send(AudioEvent::Error(msg));
                return DecodeOutcome::Error;
            }
        };

        if packet.track_id() != active.track_id {
            return DecodeOutcome::Continue;
        }

        // Emit throttled position updates.
        if let Some(tb) = active.time_base {
            if active.last_position_emit.elapsed() >= POSITION_EMIT_INTERVAL {
                let t = tb.calc_time(packet.ts());
                let pos = Duration::from_secs(t.seconds) + Duration::from_secs_f64(t.frac);
                let _ = self.event_tx.try_send(AudioEvent::PositionUpdate {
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
                    self.active = None;
                    self.consecutive_decode_io_errors = 0;
                    let _ = self.event_tx.try_send(AudioEvent::Error(fatal));
                    return DecodeOutcome::Error;
                }
                self.consecutive_decode_io_errors =
                    self.consecutive_decode_io_errors.saturating_add(1);
                if self.consecutive_decode_io_errors >= MAX_TRANSIENT_DECODE_IO_ERRORS {
                    tracing::error!(
                        "Fatal stream I/O error during decode after {} consecutive failures: {err}",
                        self.consecutive_decode_io_errors
                    );
                    self.active = None;
                    self.consecutive_decode_io_errors = 0;
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Stream I/O error: {err}")));
                    return DecodeOutcome::Error;
                }
                tracing::warn!(
                    "Transient stream I/O error during decode ({}/{}): {err}",
                    self.consecutive_decode_io_errors,
                    MAX_TRANSIENT_DECODE_IO_ERRORS
                );
                // Avoid a tight spin while the stream is briefly starved; a new command can
                // still be processed on the next loop iteration.
                thread::sleep(TRANSIENT_DECODE_IO_BACKOFF);
                return DecodeOutcome::Continue;
            }
            Err(err) => {
                tracing::error!("Fatal decode error: {err}");
                self.active = None;
                let _ = self
                    .event_tx
                    .try_send(AudioEvent::Error(format!("Decode error: {err}")));
                return DecodeOutcome::Error;
            }
        };
        self.consecutive_decode_io_errors = 0;

        let spec = *decoded.spec();
        let src_channels = spec.channels.count().max(1);
        let src_rate = spec.rate;

        // Lazily initialize or resize SampleBuffer<f32>.
        let need_new_buf = match active.sample_buf.as_ref() {
            Some(buf) => buf.capacity() < decoded.capacity(),
            None => true,
        };
        if need_new_buf {
            active.sample_buf = Some(SampleBuffer::<f32>::new(
                decoded.capacity() as u64,
                SignalSpec::new(src_rate, spec.channels),
            ));
        }

        let sample_buf = active.sample_buf.as_mut().expect("sample_buf initialized");
        sample_buf.copy_interleaved_ref(decoded);
        let raw_samples = sample_buf.samples();

        // Ensure resampler matches current decoded sample rate (handles mid-stream rate changes).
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
                    self.active = None;
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Resampler error: {err}")));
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
                    self.active = None;
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Resample error: {err}")));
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
                if let Err(err) = resampler.push_and_process(&self.adapt_buf, &mut self.pending_pcm) {
                    tracing::error!("Resample error: {err:#}");
                    self.active = None;
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Resample error: {err}")));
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
        DecodeOutcome::Continue
    }

    /// Pushes any flushed tail fully into the ring buffer, waits for the ring buffer to empty,
    /// and only then emits `TrackEnded`. A new LoadAndPlay/Stop aborts the event.
    fn finish_track(&mut self) {
        let deadline = Instant::now()
            + Duration::from_millis(RINGBUF_DURATION_MS as u64 + TRACK_END_DRAIN_GRACE_MS);

        if self.poll_track_end_commands() {
            return;
        }

        // Push the flushed resampler tail until it is fully accepted; the producer may return 0
        // when the ring buffer is momentarily full.
        while self.pending_offset < self.pending_pcm.len() {
            self.push_pending_to_ringbuf();
            if self.pending_offset >= self.pending_pcm.len() {
                break;
            }
            match self.cmd_rx.recv_timeout(Duration::from_millis(8)) {
                Ok(cmd) => {
                    let abort = Self::command_aborts_track_end(&cmd);
                    if !self.handle_command(cmd) {
                        return;
                    }
                    if abort || self.active.is_some() {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if Instant::now() >= deadline {
                tracing::warn!("Timed out pushing resampler tail into ring buffer");
                break;
            }
        }
        self.pending_pcm.clear();
        self.pending_offset = 0;

        if self.poll_track_end_commands() {
            return;
        }

        // Wait until the ring buffer is empty so buffered audio finishes playing before TrackEnded.
        loop {
            if self.poll_track_end_commands() {
                return;
            }
            let empty = match self.producer.as_ref() {
                Some(prod) => prod.is_empty(),
                None => true,
            };
            if empty || Instant::now() >= deadline {
                break;
            }
            match self.cmd_rx.recv_timeout(Duration::from_millis(15)) {
                Ok(cmd) => {
                    let abort = Self::command_aborts_track_end(&cmd);
                    if !self.handle_command(cmd) {
                        return;
                    }
                    if abort || self.active.is_some() {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        // Final check for a command that arrived just as the ring buffer emptied.
        if self.poll_track_end_commands() || self.active.is_some() {
            return;
        }
        let _ = self.event_tx.try_send(AudioEvent::TrackEnded);
    }

    /// Handles any queued commands without blocking; returns `true` if draining should abort
    /// (new track loaded, stopped, or command channel disconnected).
    fn poll_track_end_commands(&mut self) -> bool {
        loop {
            match self.cmd_rx.try_recv() {
                Ok(cmd) => {
                    let abort = Self::command_aborts_track_end(&cmd);
                    if !self.handle_command(cmd) {
                        return true;
                    }
                    if abort || self.active.is_some() {
                        return true;
                    }
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => return true,
            }
        }
    }

    fn command_aborts_track_end(cmd: &AudioCommand) -> bool {
        matches!(cmd, AudioCommand::LoadAndPlay { .. } | AudioCommand::Stop)
    }

    fn push_pending_to_ringbuf(&mut self) {
        let Some(ref mut prod) = self.producer else {
            self.pending_offset = self.pending_pcm.len();
            return;
        };

        let slice = &self.pending_pcm[self.pending_offset..];
        if slice.is_empty() {
            return;
        }
        let pushed = prod.push_slice(slice);
        self.pending_offset += pushed;
    }

    fn wait_for_ringbuf_drain(&mut self) {
        // Allow buffered audio (~200ms) to finish playing after an error,
        // while still waking immediately on any new AudioCommand.
        let deadline = Instant::now()
            + Duration::from_millis(RINGBUF_DURATION_MS as u64 + TRACK_END_DRAIN_GRACE_MS);
        while Instant::now() < deadline {
            if let Some(ref prod) = self.producer {
                if prod.is_empty() {
                    break;
                }
            } else {
                break;
            }
            if let Ok(cmd) = self.cmd_rx.recv_timeout(Duration::from_millis(15)) {
                if !self.handle_command(cmd) {
                    return;
                }
                if self.active.is_some() {
                    break;
                }
            }
        }
    }
}

/// Adapts interleaved `f32` samples from `src_ch` channels to `dst_ch` channels.
fn adapt_channels(input: &[f32], src_ch: usize, dst_ch: usize, out: &mut Vec<f32>) {
    if src_ch == 0 || dst_ch == 0 {
        return;
    }
    let frames = input.len() / src_ch;
    out.reserve(frames * dst_ch);

    match (src_ch, dst_ch) {
        (1, 2) => {
            for &s in input {
                out.push(s);
                out.push(s);
            }
        }
        (2, 1) => {
            for &[l, r] in input.as_chunks::<2>().0 {
                out.push((l + r) * 0.5);
            }
        }
        _ => {
            for frame in input.chunks_exact(src_ch) {
                for ch in 0..dst_ch {
                    out.push(frame.get(ch).copied().unwrap_or(0.0));
                }
            }
        }
    }
}
