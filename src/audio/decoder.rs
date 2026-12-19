use std::io::ErrorKind;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use ringbuf::traits::{Observer, Producer, Split};
use ringbuf::{HeapProd, HeapRb};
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
        }
    }

    fn run(&mut self) {
        tracing::info!("Audio decoder thread started");

        loop {
            // 1. Handle device hot-swap if signaled by the CPAL error callback.
            if self.controls.take_device_changed() {
                if let Err(err) = self.rebuild_output() {
                    tracing::error!("Failed to hot-swap audio output device: {err:#}");
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Audio device error: {err}")));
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
            if !self.decode_next_packet() {
                // Track ended or errored; active track was cleared.
                self.wait_for_ringbuf_drain();
            }
        }

        tracing::info!("Audio decoder thread exiting");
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

        // Probe the active WASAPI device format first so the 200 ms PCM ring buffer is sized
        // accurately for 44.1 kHz, 48 kHz, 96 kHz, 192 kHz, or multi-channel DACs.
        let (probe_rate, probe_channels) = AudioOutput::probe_default_format()?;
        let capacity = ((probe_rate as usize) * probe_channels * RINGBUF_DURATION_MS) / 1000;
        let rb = HeapRb::<f32>::new(capacity.max(4096));
        let (prod, cons) = rb.split();

        let out = AudioOutput::open_default(cons, self.controls.clone(), self.event_tx.clone())?;
        let rate = out.sample_rate;
        let channels = out.channels;
        let device_name = out.device_name.clone();

        // Report the active output device + negotiated sample rate to the controller.
        let _ = self.event_tx.try_send(AudioEvent::OutputInfo {
            device_name: device_name.clone(),
            sample_rate_hz: rate,
        });

        self.output = Some(out);
        self.producer = Some(prod);

        // If a track is currently active, reinitialize its resampler for the new device rate/channels.
        if let Some(ref mut active) = self.active {
            if let Some(src_rate) = active.decoder.codec_params().sample_rate {
                active.resampler = if src_rate != rate {
                    Some(TrackResampler::new(src_rate, rate, channels)?)
                } else {
                    None
                };
            }
        }

        tracing::info!("WASAPI output opened: {rate} Hz, {channels} ch");
        Ok((rate, channels))
    }

    fn load_and_play(&mut self, source: HttpRangeMediaSource, format_hint: &str) {
        self.active = None;
        self.pending_pcm.clear();
        self.pending_offset = 0;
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

    /// Decodes the next packet for the active track. Returns `false` when the track ends or errors.
    fn decode_next_packet(&mut self) -> bool {
        let Some(device_out) = self.output.as_ref() else {
            return false;
        };
        let device_rate = device_out.sample_rate;
        let device_channels = device_out.channels;

        let Some(ref mut active) = self.active else {
            return false;
        };

        let packet = match active.format.next_packet() {
            Ok(pkt) => pkt,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                // Flush resampler tail if any.
                if let Some(ref mut resampler) = active.resampler {
                    self.pending_pcm.clear();
                    self.pending_offset = 0;
                    let _ = resampler.flush(&mut self.pending_pcm);
                    self.push_pending_to_ringbuf();
                }
                self.active = None;
                let _ = self.event_tx.try_send(AudioEvent::TrackEnded);
                return false;
            }
            Err(SymphoniaError::ResetRequired) => {
                active.decoder.reset();
                return true;
            }
            Err(err) => {
                let msg = active
                    .stats
                    .take_error()
                    .unwrap_or_else(|| format!("Stream read error: {err}"));
                tracing::error!("Demux error: {msg} (raw: {err})");
                self.active = None;
                let _ = self.event_tx.try_send(AudioEvent::Error(msg));
                return false;
            }
        };

        if packet.track_id() != active.track_id {
            return true;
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
                return true;
            }
            Err(SymphoniaError::IoError(err)) => {
                if let Some(fatal) = active.stats.take_error() {
                    tracing::error!("Fatal stream I/O error during decode: {fatal} (raw: {err})");
                    self.active = None;
                    let _ = self.event_tx.try_send(AudioEvent::Error(fatal));
                    return false;
                }
                return true;
            }
            Err(err) => {
                tracing::error!("Fatal decode error: {err}");
                self.active = None;
                let _ = self
                    .event_tx
                    .try_send(AudioEvent::Error(format!("Decode error: {err}")));
                return false;
            }
        };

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
        if src_rate != device_rate && active.resampler.is_none() {
            match TrackResampler::new(src_rate, device_rate, device_channels) {
                Ok(r) => active.resampler = Some(r),
                Err(err) => {
                    tracing::error!("Resampler creation failed: {err:#}");
                    self.active = None;
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Resampler error: {err}")));
                    return false;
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
                    return false;
                }
            } else {
                let mut adapted = Vec::new();
                adapt_channels(raw_samples, src_channels, device_channels, &mut adapted);
                if let Err(err) = resampler.push_and_process(&adapted, &mut self.pending_pcm) {
                    tracing::error!("Resample error: {err:#}");
                    self.active = None;
                    let _ = self
                        .event_tx
                        .try_send(AudioEvent::Error(format!("Resample error: {err}")));
                    return false;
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
        true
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
        // Allow buffered audio (~200ms) to finish playing when a track ends,
        // while still waking immediately on any new AudioCommand.
        let deadline = Instant::now() + Duration::from_millis(RINGBUF_DURATION_MS as u64);
        while Instant::now() < deadline {
            if let Some(ref prod) = self.producer {
                if prod.is_empty() {
                    break;
                }
            } else {
                break;
            }
            if let Ok(cmd) = self.cmd_rx.recv_timeout(Duration::from_millis(15)) {
                self.handle_command(cmd);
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
