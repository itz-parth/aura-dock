use super::*;

impl DecoderThread {
    pub(super) fn recover_output(&mut self) -> RecoveryStep {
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
                    let generation = self.generation;
                    self.active = None;
                    self.paused = false;
                    self.pending_pcm.clear();
                    self.pending_offset = 0;
                    self.output_recovery_attempts = 0;
                    self.next_output_retry_at = None;
                    self.controls.set_paused(true);
                    let _ = self.event_tx.try_send(AudioEvent::Error {
                        generation,
                        message: format!("Audio output error: {err}"),
                    });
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
}
