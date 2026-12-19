use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, Stream, StreamConfig};
use crossbeam_channel::Sender;
use ringbuf::traits::{Consumer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::state::AudioEvent;

/// Target ramp duration in seconds (~8 ms, within the 5-10 ms click-free window).
const RAMP_DURATION_SECS: f32 = 0.008;

/// Shared lock-free controls read by the real-time WASAPI audio callback.
#[derive(Clone)]
pub struct OutputControls {
    /// Target linear volume in `0.0..=1.0`, bit-cast to `u32`.
    target_volume_bits: Arc<AtomicU32>,
    /// Whether playback is currently paused (ramps gain to 0 and holds ringbuf cursor).
    paused: Arc<AtomicBool>,
    /// Set by the CPAL error callback when the audio device disconnects or changes.
    device_changed: Arc<AtomicBool>,
}

impl OutputControls {
    /// Creates a new `OutputControls` initialized with `initial_volume`.
    pub fn new(initial_volume: f32) -> Self {
        Self {
            target_volume_bits: Arc::new(AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits())),
            paused: Arc::new(AtomicBool::new(false)),
            device_changed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Updates the target volume (`0.0..=1.0`).
    pub fn set_volume(&self, volume: f32) {
        self.target_volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Sets the paused state.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    /// Returns and clears the device-changed flag.
    pub fn take_device_changed(&self) -> bool {
        self.device_changed.swap(false, Ordering::AcqRel)
    }
}

/// Active CPAL / WASAPI output stream handle and its negotiated audio format.
pub struct AudioOutput {
    _stream: Stream,
    pub sample_rate: u32,
    pub channels: usize,
    /// Human-readable name of the active output device (e.g. "Headphones (WH-1000XM4)").
    pub device_name: String,
}

impl AudioOutput {
    /// Queries the default WASAPI output device's `(sample_rate_hz, channels)` so the
    /// lock-free PCM ring buffer can be sized accurately before opening the stream.
    #[allow(dead_code)]
    pub fn probe_default_format() -> Result<(u32, usize)> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("No default WASAPI audio output device available")?;
        let supported_config = device
            .default_output_config()
            .context("Failed to query default audio output config")?;
        let stream_config: StreamConfig = supported_config.into();
        Ok((stream_config.sample_rate.0, (stream_config.channels as usize).max(1)))
    }

    /// Opens the default Windows audio output device and creates a lock-free PCM ring buffer
    /// sized for `buffer_duration_ms` using the same device query/config used to open the stream.
    ///
    /// This avoids querying the default device twice (which could race with a device change
    /// between probing the format and opening the stream).
    pub fn open_default_with_buffer(
        controls: OutputControls,
        event_tx: Sender<AudioEvent>,
        buffer_duration_ms: usize,
    ) -> Result<(Self, HeapProd<f32>)> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("No default WASAPI audio output device available")?;

        let device_name = device
            .name()
            .unwrap_or_else(|_| "Unknown output device".to_string());

        let supported_config = device
            .default_output_config()
            .context("Failed to query default audio output config")?;

        let sample_format = supported_config.sample_format();
        let stream_config: StreamConfig = supported_config.into();
        let sample_rate = stream_config.sample_rate.0;
        let channels = (stream_config.channels as usize).max(1);

        let capacity = ((sample_rate as usize) * channels * buffer_duration_ms) / 1000;
        let rb = HeapRb::<f32>::new(capacity.max(4096));
        let (prod, cons) = rb.split();

        let device_changed_flag = Arc::clone(&controls.device_changed);
        let error_tx = event_tx.clone();
        let err_fn = move |err: cpal::StreamError| {
            tracing::warn!("WASAPI stream error (triggering hot-swap): {err}");
            device_changed_flag.store(true, Ordering::Release);
            let _ = error_tx.try_send(AudioEvent::DeviceChanged);
        };

        let mut state = CallbackState {
            consumer: cons,
            controls,
            channels,
            current_vol: 0.0, // Start at 0.0 for a click-free fade-in
            ramp_step: 1.0 / (sample_rate as f32 * RAMP_DURATION_SECS).max(1.0),
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &stream_config,
                move |data: &mut [f32], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream(
                &stream_config,
                move |data: &mut [i16], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::U16 => device.build_output_stream(
                &stream_config,
                move |data: &mut [u16], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            other => {
                anyhow::bail!("Unsupported WASAPI sample format: {other:?}");
            }
        };

        stream
            .play()
            .context("Failed to start WASAPI audio stream")?;

        Ok((
            Self {
                _stream: stream,
                sample_rate,
                channels,
                device_name,
            },
            prod,
        ))
    }

    /// Opens the default Windows audio output device, binds `consumer` to its real-time
    /// callback, and starts playback immediately.
    ///
    /// The callback performs zero heap allocations, acquires zero mutexes, and does zero I/O.
    #[allow(dead_code)]
    pub fn open_default(
        consumer: HeapCons<f32>,
        controls: OutputControls,
        event_tx: Sender<AudioEvent>,
    ) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("No default WASAPI audio output device available")?;

        let device_name = device
            .name()
            .unwrap_or_else(|_| "Unknown output device".to_string());

        let supported_config = device
            .default_output_config()
            .context("Failed to query default audio output config")?;

        let sample_format = supported_config.sample_format();
        let stream_config: StreamConfig = supported_config.into();
        let sample_rate = stream_config.sample_rate.0;
        let channels = stream_config.channels as usize;

        let device_changed_flag = Arc::clone(&controls.device_changed);
        let error_tx = event_tx.clone();
        let err_fn = move |err: cpal::StreamError| {
            tracing::warn!("WASAPI stream error (triggering hot-swap): {err}");
            device_changed_flag.store(true, Ordering::Release);
            let _ = error_tx.try_send(AudioEvent::DeviceChanged);
        };

        let mut state = CallbackState {
            consumer,
            controls,
            channels: channels.max(1),
            current_vol: 0.0, // Start at 0.0 for a click-free fade-in
            ramp_step: 1.0 / (sample_rate as f32 * RAMP_DURATION_SECS).max(1.0),
        };

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &stream_config,
                move |data: &mut [f32], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream(
                &stream_config,
                move |data: &mut [i16], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::U16 => device.build_output_stream(
                &stream_config,
                move |data: &mut [u16], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            other => {
                anyhow::bail!("Unsupported WASAPI sample format: {other:?}");
            }
        };

        stream
            .play()
            .context("Failed to start WASAPI audio stream")?;

        Ok(Self {
            _stream: stream,
            sample_rate,
            channels,
            device_name,
        })
    }
}

struct CallbackState {
    consumer: HeapCons<f32>,
    controls: OutputControls,
    channels: usize,
    current_vol: f32,
    ramp_step: f32,
}

impl CallbackState {
    /// Real-time audio callback: zero allocations, zero locks, zero I/O.
    #[inline]
    fn fill_buffer<T: Sample + FromSample<f32>>(&mut self, output: &mut [T]) {
        let paused = self.controls.paused.load(Ordering::Acquire);
        let target_vol = if paused {
            0.0
        } else {
            f32::from_bits(self.controls.target_volume_bits.load(Ordering::Relaxed))
        };

        for frame in output.chunks_mut(self.channels) {
            // Smoothly ramp volume per frame over ~8 ms to prevent clicks/pops.
            let diff = target_vol - self.current_vol;
            if diff.abs() <= self.ramp_step {
                self.current_vol = target_vol;
            } else if diff > 0.0 {
                self.current_vol += self.ramp_step;
            } else {
                self.current_vol -= self.ramp_step;
            }

            // While paused and fully faded out, hold the ringbuf position and emit silence.
            if paused && self.current_vol == 0.0 {
                for sample in frame.iter_mut() {
                    *sample = T::from_sample(0.0);
                }
                continue;
            }

            for sample in frame.iter_mut() {
                let pcm = self.consumer.try_pop().unwrap_or(0.0);
                *sample = T::from_sample((pcm * self.current_vol).clamp(-1.0, 1.0));
            }
        }
    }
}
