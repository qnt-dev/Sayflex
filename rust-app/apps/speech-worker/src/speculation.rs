use std::{
    sync::mpsc::{self, Sender},
    thread,
    time::{Duration, Instant},
};

use rust_protocol::{SessionId, SpeechOutputMode};

use crate::{
    audio::AudioSnapshotSource,
    inference::{InferenceHandle, has_trailing_silence, tail_contains_speech},
};

const SCHEDULER_TICK: Duration = Duration::from_millis(45);
const FIRST_PREVIEW_AFTER: Duration = Duration::from_millis(650);
const MIN_NEW_AUDIO_MS: u64 = 420;
const PREVIEW_COOLDOWN: Duration = Duration::from_millis(850);
const REQUIRED_TRAILING_SILENCE_MS: u64 = 170;
const EFFICIENT_MAX_PREVIEWS_PER_SESSION: u32 = 2;
const CONTINUOUS_SPEECH_PREVIEW_MS: u64 = 8_000;
// A preview must never grow into a second full transcription of an arbitrarily
// long uncommitted tail. Stable segments are excluded before this limit is
// evaluated, so long dictations still benefit whenever segmentation advances.
const MAX_SPECULATIVE_TAIL_MS: u64 = 12_000;
// Twelve seconds can come back as one segment, or hold a long pause. Nothing
// can be committed then, and the same window would be offered for ever. Whisper
// itself reads thirty seconds at a time.
const GROWN_SPECULATIVE_TAIL_MS: [u64; 2] = [20_000, 28_000];
/// Speech without a pause is previewed again only after this much more of it.
const CONTINUOUS_SPEECH_STEP_MS: u64 = 2_500;

enum SpeculationCommand {
    Begin {
        session_id: SessionId,
        output_mode: SpeechOutputMode,
        fast_release_previews: bool,
    },
    Stop {
        session_id: SessionId,
    },
    Shutdown,
}

struct ActiveSession {
    session_id: SessionId,
    output_mode: SpeechOutputMode,
    started: Instant,
    last_preview_at: Option<Instant>,
    preview_count: u32,
    fast_release_previews: bool,
    last_preview_range: Option<(usize, usize)>,
    /// How often the window grew since the last committed segment.
    growth: usize,
}

impl ActiveSession {
    fn grow(&mut self) {
        self.growth = (self.growth + 1).min(GROWN_SPECULATIVE_TAIL_MS.len());
    }
}

#[derive(Clone)]
pub struct SpeculationScheduler {
    commands: Sender<SpeculationCommand>,
}

impl SpeculationScheduler {
    pub fn start(
        snapshots: AudioSnapshotSource,
        inference: InferenceHandle,
    ) -> std::io::Result<Self> {
        let (commands, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("speech-speculation-scheduler".to_owned())
            .spawn(move || {
                let mut active: Option<ActiveSession> = None;
                loop {
                    let command = if active.is_some() {
                        receiver.recv_timeout(SCHEDULER_TICK)
                    } else {
                        receiver
                            .recv()
                            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                    };
                    match command {
                        Ok(SpeculationCommand::Begin {
                            session_id,
                            output_mode,
                            fast_release_previews,
                        }) => {
                            active = Some(ActiveSession {
                                session_id,
                                output_mode,
                                started: Instant::now(),
                                last_preview_at: None,
                                preview_count: 0,
                                fast_release_previews,
                                last_preview_range: None,
                                growth: 0,
                            });
                        }
                        Ok(SpeculationCommand::Stop { session_id }) => {
                            if active
                                .as_ref()
                                .is_some_and(|session| session.session_id == session_id)
                            {
                                active = None;
                            }
                        }
                        Ok(SpeculationCommand::Shutdown)
                        | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }

                    let Some(session) = active.as_mut() else {
                        continue;
                    };
                    if !preview_budget_available(
                        session.fast_release_previews,
                        session.preview_count,
                    ) || session.started.elapsed() < FIRST_PREVIEW_AFTER
                        || session
                            .last_preview_at
                            .is_some_and(|last| last.elapsed() < PREVIEW_COOLDOWN)
                        || inference.preview_in_flight()
                    {
                        continue;
                    }
                    let stable_source_sample_count = inference.stable_source_sample_count();
                    let already_previewed_through = session
                        .last_preview_range
                        .filter(|&(start, _)| start == stable_source_sample_count)
                        .map(|(_, end)| end);
                    if already_previewed_through.is_none() {
                        session.growth = 0;
                    }
                    let Some(recording) = snapshots.snapshot_from(
                        session.session_id,
                        stable_source_sample_count,
                        window_ms(session.growth),
                        session.fast_release_previews,
                        already_previewed_through,
                    ) else {
                        continue;
                    };
                    let new_audio_ms = recording.segment_duration_ms();
                    let unseen_ms = already_previewed_through.map(|end| {
                        recording.source_total_samples.saturating_sub(end) as u64 * 1_000
                            / u64::from(recording.sample_rate_hz.max(1))
                    });
                    let range = (
                        recording.source_start_sample,
                        recording.source_total_samples,
                    );
                    let continuous_speech_window = session.fast_release_previews
                        && new_audio_ms >= CONTINUOUS_SPEECH_PREVIEW_MS
                        && unseen_ms.is_none_or(|unseen| unseen >= CONTINUOUS_SPEECH_STEP_MS);
                    let window_is_full = new_audio_ms >= window_ms(session.growth);
                    // Only silence since the last preview: the same words again.
                    let nothing_new = already_previewed_through
                        .is_some_and(|end| !tail_contains_speech(&recording, end));
                    if nothing_new && window_is_full {
                        session.grow();
                    }
                    if new_audio_ms < MIN_NEW_AUDIO_MS
                        || nothing_new
                        || (!continuous_speech_window
                            && !has_trailing_silence(&recording, REQUIRED_TRAILING_SILENCE_MS))
                    {
                        continue;
                    }
                    inference.cancel_stale_preview_for_new_audio();
                    if inference.request_preview(
                        recording,
                        session.output_mode,
                        session.fast_release_previews,
                    ) {
                        session.last_preview_at = Some(Instant::now());
                        session.preview_count = session.preview_count.saturating_add(1);
                        session.last_preview_range = Some(range);
                        if window_is_full {
                            session.grow();
                        }
                    }
                }
            })?;
        Ok(Self { commands })
    }

    pub fn begin(
        &self,
        session_id: SessionId,
        output_mode: SpeechOutputMode,
        fast_release_previews: bool,
    ) {
        let _ = self.commands.send(SpeculationCommand::Begin {
            session_id,
            output_mode,
            fast_release_previews,
        });
    }

    pub fn stop(&self, session_id: SessionId) {
        let _ = self.commands.send(SpeculationCommand::Stop { session_id });
    }

    pub fn shutdown(&self) {
        let _ = self.commands.send(SpeculationCommand::Shutdown);
    }
}

/// A window that was offered in full and committed nothing grows.
fn window_ms(growth: usize) -> u64 {
    growth
        .checked_sub(1)
        .map_or(MAX_SPECULATIVE_TAIL_MS, |step| {
            GROWN_SPECULATIVE_TAIL_MS[step.min(GROWN_SPECULATIVE_TAIL_MS.len() - 1)]
        })
}

const fn preview_budget_available(fast_release_previews: bool, preview_count: u32) -> bool {
    fast_release_previews || preview_count < EFFICIENT_MAX_PREVIEWS_PER_SESSION
}

#[cfg(test)]
mod tests {
    use super::{preview_budget_available, window_ms};

    #[test]
    fn a_window_that_commits_nothing_grows_up_to_what_whisper_reads_at_once() {
        assert_eq!(
            [0, 1, 2, 9].map(window_ms),
            [12_000, 20_000, 28_000, 28_000]
        );
    }

    #[test]
    fn fastest_profile_never_silently_caps_release_preparation() {
        assert!(preview_budget_available(true, u32::MAX));
    }

    #[test]
    fn efficient_profile_has_an_explicit_two_preview_budget() {
        assert!(preview_budget_available(false, 0));
        assert!(preview_budget_available(false, 1));
        assert!(!preview_budget_available(false, 2));
    }
}
