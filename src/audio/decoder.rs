mod decode;
mod device;
mod recovery;
mod track;

use std::io::ErrorKind;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use ringbuf::traits::{Observer, Producer};
use ringbuf::HeapProd;
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use crate::audio::output::{AudioOutput, OutputControls};
use crate::audio::resampler::{adapt_channels, TrackResampler};
use crate::state::{AudioCommand, AudioEvent};
use crate::ytmusic::stream::{HttpRangeMediaSource, StreamStats};

const RINGBUF_DURATION_MS: usize = 200;

const POSITION_EMIT_INTERVAL: Duration = Duration::from_millis(200);

const TRANSIENT_DECODE_IO_BACKOFF: Duration = Duration::from_millis(10);

const MAX_TRANSIENT_DECODE_IO_ERRORS: u32 = 5;

const MAX_OUTPUT_RECOVERY_ATTEMPTS: u32 = 5;

const OUTPUT_RECOVERY_BASE_BACKOFF_MS: u64 = 100;
const OUTPUT_RECOVERY_MAX_BACKOFF_MS: u64 = 1600;

const TRACK_END_DRAIN_GRACE_MS: u64 = 1000;

enum DecodeOutcome {
    Continue,
    Ended,
    Error,
}

enum RecoveryStep {
    Retry,

    Ready,

    Disconnected,
}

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
    sample_buf_spec: Option<SignalSpec>,
    resampler: Option<TrackResampler>,
    last_position_emit: Instant,
    first_packet_decoded: bool,

    stats: StreamStats,
}

struct DecoderThread {
    cmd_rx: Receiver<AudioCommand>,
    event_tx: Sender<AudioEvent>,
    controls: OutputControls,
    output: Option<AudioOutput>,
    producer: Option<HeapProd<f32>>,
    active: Option<ActiveTrack>,
    generation: u64,
    paused: bool,
    pending_pcm: Vec<f32>,
    pending_offset: usize,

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
            generation: 0,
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
            if self.controls.take_device_changed() {
                if let Err(err) = self.rebuild_output() {
                    tracing::warn!("Failed to hot-swap audio output device: {err:#}");
                    if self.active.is_none() {
                        let _ = self.event_tx.try_send(AudioEvent::Error {
                            generation: self.generation,
                            message: format!("Audio device error: {err}"),
                        });
                    }
                }
            }

            if self.active.is_some() && self.output.is_none() {
                match self.recover_output() {
                    RecoveryStep::Disconnected => break,
                    RecoveryStep::Retry => continue,
                    RecoveryStep::Ready => {}
                }
            }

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

            if self.pending_offset < self.pending_pcm.len() {
                self.push_pending_to_ringbuf();
                if self.pending_offset < self.pending_pcm.len() {
                    thread::sleep(Duration::from_millis(8));
                    continue;
                }
            }

            match self.decode_next_packet() {
                DecodeOutcome::Continue => {}
                DecodeOutcome::Ended => self.finish_track(),
                DecodeOutcome::Error => {
                    self.pending_pcm.clear();
                    self.pending_offset = 0;
                    self.wait_for_ringbuf_drain();
                }
            }
        }

        tracing::info!("Audio decoder thread exiting");
    }

    fn handle_command(&mut self, cmd: AudioCommand) -> bool {
        match cmd {
            AudioCommand::LoadAndPlay {
                source,
                format_hint,
                generation,
                start_paused,
            } => {
                self.load_and_play(source, &format_hint, generation, start_paused);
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
                self.output_recovery_attempts = 0;
                self.next_output_retry_at = None;
                self.controls.request_flush();
                self.controls.set_paused(true);
            }
        }
        true
    }

    fn finish_track(&mut self) {
        let deadline = Instant::now()
            + Duration::from_millis(RINGBUF_DURATION_MS as u64 + TRACK_END_DRAIN_GRACE_MS);

        if self.poll_track_end_commands() {
            return;
        }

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

        if self.poll_track_end_commands() || self.active.is_some() {
            return;
        }
        let _ = self.event_tx.try_send(AudioEvent::TrackEnded {
            generation: self.generation,
        });
    }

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
