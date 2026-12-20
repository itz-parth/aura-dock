use anyhow::{Context, Result};
use rubato::{FftFixedInOut, Resampler};

const RESAMPLER_CHUNK_FRAMES: usize = 1024;

pub(super) struct TrackResampler {
    inner: FftFixedInOut<f32>,

    pub(super) in_rate: u32,
    channels: usize,
    staging_interleaved: Vec<f32>,
    planar_in: Vec<Vec<f32>>,
}

impl TrackResampler {
    pub(super) fn new(in_rate: u32, out_rate: u32, channels: usize) -> Result<Self> {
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

    pub(super) fn reset(&mut self) {
        self.inner.reset();
        self.staging_interleaved.clear();
    }

    pub(super) fn push_and_process(
        &mut self,
        interleaved: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<()> {
        self.staging_interleaved.extend_from_slice(interleaved);

        loop {
            let needed_frames = self.inner.input_frames_next();
            let needed_samples = needed_frames * self.channels;
            if self.staging_interleaved.len() < needed_samples {
                break;
            }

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

    pub(super) fn flush(&mut self, out: &mut Vec<f32>) -> Result<()> {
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

pub(super) fn adapt_channels(input: &[f32], src_ch: usize, dst_ch: usize, out: &mut Vec<f32>) {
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
