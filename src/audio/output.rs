use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, Stream, StreamConfig};
use crossbeam_channel::Sender;
use ringbuf::traits::{Consumer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::state::AudioEvent;

const RAMP_DURATION_SECS: f32 = 0.008;

#[derive(Clone)]
pub struct OutputControls {
    target_volume_bits: Arc<AtomicU32>,

    paused: Arc<AtomicBool>,

    flush_requested: Arc<AtomicBool>,

    device_changed: Arc<AtomicBool>,
}

impl OutputControls {
    pub fn new(initial_volume: f32) -> Self {
        Self {
            target_volume_bits: Arc::new(AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits())),
            paused: Arc::new(AtomicBool::new(false)),
            flush_requested: Arc::new(AtomicBool::new(false)),
            device_changed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn request_flush(&self) {
        self.flush_requested.store(true, Ordering::Release);
    }

    fn take_flush_requested(&self) -> bool {
        self.flush_requested.swap(false, Ordering::AcqRel)
    }

    pub fn set_volume(&self, volume: f32) {
        self.target_volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn take_device_changed(&self) -> bool {
        self.device_changed.swap(false, Ordering::AcqRel)
    }
}

pub struct AudioOutput {
    _stream: Stream,
    pub sample_rate: u32,
    pub channels: usize,

    pub device_name: String,
}

impl AudioOutput {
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
            current_vol: 0.0,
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
            SampleFormat::I8 => device.build_output_stream(
                &stream_config,
                move |data: &mut [i8], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::I32 => device.build_output_stream(
                &stream_config,
                move |data: &mut [i32], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::I64 => device.build_output_stream(
                &stream_config,
                move |data: &mut [i64], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::U8 => device.build_output_stream(
                &stream_config,
                move |data: &mut [u8], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::U32 => device.build_output_stream(
                &stream_config,
                move |data: &mut [u32], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::U64 => device.build_output_stream(
                &stream_config,
                move |data: &mut [u64], _| state.fill_buffer(data),
                err_fn,
                None,
            )?,
            SampleFormat::F64 => device.build_output_stream(
                &stream_config,
                move |data: &mut [f64], _| state.fill_buffer(data),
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
}

struct CallbackState {
    consumer: HeapCons<f32>,
    controls: OutputControls,
    channels: usize,
    current_vol: f32,
    ramp_step: f32,
}

impl CallbackState {
    #[inline]
    fn fill_buffer<T: Sample + FromSample<f32>>(&mut self, output: &mut [T]) {
        if self.controls.take_flush_requested() {
            self.consumer.clear();
        }
        let paused = self.controls.paused.load(Ordering::Acquire);
        let target_vol = if paused {
            0.0
        } else {
            f32::from_bits(self.controls.target_volume_bits.load(Ordering::Relaxed))
        };

        for frame in output.chunks_mut(self.channels) {
            let diff = target_vol - self.current_vol;
            if diff.abs() <= self.ramp_step {
                self.current_vol = target_vol;
            } else if diff > 0.0 {
                self.current_vol += self.ramp_step;
            } else {
                self.current_vol -= self.ramp_step;
            }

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

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::traits::Producer;

    #[test]
    fn flush_request_clears_buffered_audio_before_mixing() {
        let controls = OutputControls::new(1.0);
        let rb = HeapRb::<f32>::new(64);
        let (mut prod, cons) = rb.split();
        prod.push_slice(&[0.5f32; 32]);

        let mut state = CallbackState {
            consumer: cons,
            controls: controls.clone(),
            channels: 2,
            current_vol: 1.0,
            ramp_step: 1.0,
        };
        let mut out = [0.0f32; 4];
        controls.request_flush();
        state.fill_buffer(&mut out);
        assert!(out.iter().all(|&sample| sample == 0.0));
    }
}
