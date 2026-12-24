//! Writes down audio and video files with the local model.
//!
//! The file is read in passages of at most half a minute, cut at a quiet place.
//! Whisper hears half a minute at a time anyway, and a dictation that starts
//! meanwhile takes the model over: the interrupted passage is heard again.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
    thread,
    time::Duration,
};

use rust_platform_windows::media_audio::{MediaAudio, MediaAudioError};
use rust_protocol::{
    FileSegment, FileTranscriptionFailure, RequestId, SessionId, SpeechOutputMode,
    SpeechWorkerEvent,
};

use crate::{
    audio::RecordedAudio,
    history_actor::HistoryCommand,
    inference::{FilePart, InferenceHandle},
};

const MAX_PASSAGE_MS: u64 = 29_000;
/// The quiet place to cut at is looked for from here on.
const MIN_PASSAGE_MS: u64 = 15_000;
const QUIET_WINDOW_MS: u64 = 300;
/// The engine refuses shorter recordings.
const SHORTEST_PASSAGE_MS: u64 = 1_000;
const DICTATION_POLL: Duration = Duration::from_millis(100);

struct Failure(FileTranscriptionFailure, String);

impl From<MediaAudioError> for Failure {
    fn from(error: MediaAudioError) -> Self {
        let failure = match error {
            MediaAudioError::NoSound => FileTranscriptionFailure::NoSound,
            MediaAudioError::NoMediaFeatures => FileTranscriptionFailure::NoMediaFeatures,
            MediaAudioError::Unreadable(_) => FileTranscriptionFailure::Unreadable,
        };
        Self(failure, error.to_string())
    }
}

struct Job {
    request_id: RequestId,
    cancelled: Arc<AtomicBool>,
}

pub(crate) struct FileTranscriber {
    job: Arc<Mutex<Option<Job>>>,
    events: Sender<SpeechWorkerEvent>,
    history: Sender<HistoryCommand>,
    inference: InferenceHandle,
}

impl FileTranscriber {
    pub(crate) fn new(
        events: Sender<SpeechWorkerEvent>,
        history: Sender<HistoryCommand>,
        inference: InferenceHandle,
    ) -> Self {
        Self {
            job: Arc::default(),
            events,
            history,
            inference,
        }
    }

    pub(crate) fn start(&self, request_id: RequestId, path: PathBuf) {
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut job = self.job.lock().unwrap_or_else(PoisonError::into_inner);
            if job.is_some() {
                self.fail(
                    request_id,
                    Failure(FileTranscriptionFailure::Busy, "a file is active".into()),
                );
                return;
            }
            *job = Some(Job {
                request_id,
                cancelled: Arc::clone(&cancelled),
            });
        }
        self.inference.set_file_active(true);
        let worker = Self {
            job: Arc::clone(&self.job),
            events: self.events.clone(),
            history: self.history.clone(),
            inference: self.inference.clone(),
        };
        let started = thread::Builder::new()
            .name("file-transcription".to_owned())
            .spawn(move || {
                // Also when the reader or the model code panics: a stuck job
                // would refuse every later file.
                let _finished = Finished(&worker);
                match worker.transcribe(request_id, &path, &cancelled) {
                    Ok(result) => {
                        let _ = worker.history.send(result);
                    }
                    Err(failure) => worker.fail(request_id, failure),
                }
            });
        if let Err(error) = started {
            drop(Finished(self));
            self.fail(
                request_id,
                Failure(FileTranscriptionFailure::Failed, error.to_string()),
            );
        }
    }

    pub(crate) fn cancel(&self, request_id: RequestId) {
        self.cancel_if(|job| job.request_id == request_id);
    }

    pub(crate) fn shutdown(&self) {
        self.cancel_if(|_| true);
    }

    fn cancel_if(&self, wanted: impl Fn(&Job) -> bool) {
        let job = self.job.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(job) = job.as_ref().filter(|job| wanted(job)) {
            job.cancelled.store(true, Ordering::Release);
        }
    }

    fn fail(&self, request_id: RequestId, Failure(failure, message): Failure) {
        let _ = self
            .events
            .send(SpeechWorkerEvent::FileTranscriptionFailed {
                request_id,
                failure,
                message,
            });
    }

    fn transcribe(
        &self,
        request_id: RequestId,
        path: &Path,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<HistoryCommand, Failure> {
        let mut audio = MediaAudio::open(path)?;
        let mut result = Heard::default();
        let mut passages = Passages {
            rate: audio.sample_rate_hz(),
            ..Passages::default()
        };
        let heard = self.hear_all(
            request_id,
            &mut audio,
            &mut passages,
            &mut result,
            cancelled,
        );
        let complete = match heard {
            Ok(()) if audio.broke_off() && result.segments.is_empty() => {
                return Err(Failure(
                    FileTranscriptionFailure::Unreadable,
                    "the file broke off".into(),
                ));
            }
            Ok(()) => !audio.broke_off(),
            // What was written down so far may be hours of work.
            Err(Failure(failure, message))
                if failure != FileTranscriptionFailure::Cancelled
                    && !result.segments.is_empty() =>
            {
                eprintln!("file transcription stopped early: {failure:?} {message}");
                false
            }
            Err(failure) => return Err(failure),
        };
        if passages.position_ms() == 0 {
            return Err(MediaAudioError::NoSound.into());
        }
        if result.segments.is_empty() {
            return Err(Failure(
                FileTranscriptionFailure::NoSpeech,
                "no speech was recognized".into(),
            ));
        }
        let language = result
            .languages
            .into_iter()
            .max_by_key(|(_, total)| *total)
            .map_or_else(|| "und".to_owned(), |(language, _)| language);
        Ok(HistoryCommand::PublishFile {
            request_id,
            language,
            duration_ms: result.heard_until_ms,
            complete,
            segments: result.segments,
        })
    }

    fn hear_all(
        &self,
        request_id: RequestId,
        audio: &mut MediaAudio,
        passages: &mut Passages,
        result: &mut Heard,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<(), Failure> {
        let mut fresh = Vec::new();
        loop {
            let finished = !audio.read(&mut fresh)?;
            let rate = audio.sample_rate_hz();
            if rate != passages.rate {
                self.hear_ready(passages, true, result, cancelled)?;
                passages.change_rate(rate);
            }
            passages.samples.append(&mut fresh);
            let before = passages.position_ms();
            self.hear_ready(passages, finished, result, cancelled)?;
            if passages.position_ms() > before {
                let _ = self
                    .events
                    .send(SpeechWorkerEvent::FileTranscriptionAdvanced {
                        request_id,
                        position_ms: passages.position_ms(),
                        duration_ms: audio.duration_ms(),
                    });
            }
            if finished {
                return Ok(());
            }
        }
    }

    fn hear_ready(
        &self,
        passages: &mut Passages,
        finished: bool,
        result: &mut Heard,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<(), Failure> {
        let rate = passages.rate;
        while let Some((start_ms, samples)) = passages.next(finished) {
            if cancelled.load(Ordering::Acquire) {
                return Err(Failure(FileTranscriptionFailure::Cancelled, String::new()));
            }
            let duration_ms = milliseconds(samples.len(), rate);
            // A gap in the sound track. The model would invent words for it.
            if samples.iter().all(|sample| *sample == 0.0) {
                result.heard_until_ms = passages.position_ms();
                continue;
            }
            let recording = RecordedAudio {
                session_id: SessionId::new(),
                source_start_sample: 0,
                source_total_samples: samples.len(),
                samples,
                sample_rate_hz: rate,
                duration_ms,
            };
            let part = self.hear(recording, cancelled)?;
            result.heard_until_ms = passages.position_ms();
            let Some(part) = part else {
                continue;
            };
            match result
                .languages
                .iter_mut()
                .find(|(known, _)| *known == part.language)
            {
                Some((_, total)) => *total += duration_ms,
                None => result.languages.push((part.language, duration_ms)),
            }
            result
                .segments
                .extend(part.segments.into_iter().map(|segment| FileSegment {
                    start_ms: start_ms + milliseconds(segment.source_start_sample, rate),
                    end_ms: start_ms + milliseconds(segment.source_end_sample, rate),
                    text: segment.text,
                }));
        }
        Ok(())
    }

    /// One passage. `None` when nobody speaks in it.
    fn hear(
        &self,
        recording: RecordedAudio,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Option<crate::engine::EngineTranscript>, Failure> {
        loop {
            while self.inference.dictation_is_active() && !cancelled.load(Ordering::Acquire) {
                thread::sleep(DICTATION_POLL);
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(Failure(FileTranscriptionFailure::Cancelled, String::new()));
            }
            match self
                .inference
                // The Files page offers no translation, so the setting for
                // dictations does not count here.
                .transcribe_file_part(
                    recording.clone(),
                    SpeechOutputMode::OriginalLanguage,
                    cancelled,
                ) {
                FilePart::Heard(transcript) => return Ok(Some(transcript)),
                FilePart::NoSpeech => return Ok(None),
                FilePart::Interrupted => {}
                FilePart::NoModel => {
                    return Err(Failure(
                        FileTranscriptionFailure::NoModel,
                        "no local speech model is ready".into(),
                    ));
                }
                FilePart::Failed(message) => {
                    return Err(Failure(FileTranscriptionFailure::Failed, message));
                }
            }
        }
    }
}

#[derive(Default)]
struct Heard {
    segments: Vec<FileSegment>,
    /// How long each language was spoken.
    languages: Vec<(String, u64)>,
    heard_until_ms: u64,
}

struct Finished<'job>(&'job FileTranscriber);

impl Drop for Finished<'_> {
    fn drop(&mut self) {
        *self.0.job.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.0.inference.set_file_active(false);
    }
}

fn milliseconds(samples: usize, rate: u32) -> u64 {
    samples as u64 * 1_000 / u64::from(rate.max(1))
}

/// The sound that was read but not heard yet.
#[derive(Default)]
struct Passages {
    samples: Vec<f32>,
    rate: u32,
    /// How many samples were handed out at this rate, and where that began.
    /// Adding up rounded passages would move the subtitles of a long file.
    handed_out: usize,
    rate_since_ms: u64,
}

impl Passages {
    fn position_ms(&self) -> u64 {
        self.rate_since_ms + milliseconds(self.handed_out, self.rate)
    }

    fn change_rate(&mut self, rate: u32) {
        self.rate_since_ms = self.position_ms();
        self.handed_out = 0;
        self.rate = rate;
    }

    /// The next passage with its place in the file, once enough was read.
    fn next(&mut self, finished: bool) -> Option<(u64, Vec<f32>)> {
        let samples = |time: u64| (time * u64::from(self.rate) / 1_000) as usize;
        let longest = samples(MAX_PASSAGE_MS);
        let end = if self.samples.len() > longest {
            quietest_place(
                &self.samples[..longest],
                samples(MIN_PASSAGE_MS),
                samples(QUIET_WINDOW_MS),
            )
        } else if finished && !self.samples.is_empty() {
            self.samples.len()
        } else {
            return None;
        };
        let rest = self.samples.split_off(end);
        let mut passage = std::mem::replace(&mut self.samples, rest);
        let start_ms = self.position_ms();
        self.handed_out += passage.len();
        // The last word of a file may stand alone in a short passage.
        let shortest = samples(SHORTEST_PASSAGE_MS);
        if passage.len() < shortest {
            passage.resize(shortest, 0.0);
        }
        Some((start_ms, passage))
    }
}

/// The middle of the quietest window that begins at `from` or later.
pub(crate) fn quietest_place(samples: &[f32], from: usize, window: usize) -> usize {
    let step = (window / 6).max(1);
    let energy = |start: usize| {
        samples[start..start + window]
            .iter()
            .map(|sample| f64::from(sample * sample))
            .sum::<f64>()
    };
    (from..samples.len().saturating_sub(window))
        .step_by(step)
        // On a tie the later place wins: longer passages carry more context.
        .fold(None, |best: Option<(usize, f64)>, start| {
            let energy = energy(start);
            match best {
                Some((_, least)) if least < energy => best,
                _ => Some((start, energy)),
            }
        })
        .map_or(samples.len(), |(start, _)| start + window / 2)
}

#[cfg(test)]
mod tests {
    use super::{MAX_PASSAGE_MS, MIN_PASSAGE_MS, Passages, quietest_place};

    const RATE: u32 = 1_000;

    #[test]
    fn a_passage_ends_in_the_pause() {
        let mut samples = vec![0.5; 40_000];
        samples[20_000..20_600].fill(0.0);
        // Too early: the passage would be needlessly short.
        samples[5_000..6_000].fill(0.0);
        let mut passages = Passages {
            samples,
            rate: RATE,
            ..Passages::default()
        };
        let (start, first) = passages.next(false).unwrap();
        assert_eq!(start, 0);
        assert!((20_000..=20_600).contains(&first.len()), "{}", first.len());
        assert!(passages.next(false).is_none());
        let (start, last) = passages.next(true).unwrap();
        assert_eq!(start, first.len() as u64);
        assert_eq!(first.len() + last.len(), 40_000);
        assert!(passages.next(true).is_none());
        assert_eq!(passages.position_ms(), 40_000);
    }

    #[test]
    fn no_sound_is_lost_without_a_pause() {
        let mut passages = Passages {
            samples: vec![0.5; 100_000],
            rate: RATE,
            ..Passages::default()
        };
        let mut heard = 0;
        while let Some((start, passage)) = passages.next(true) {
            assert_eq!(start, heard);
            heard += passage.len() as u64;
            assert!(passage.len() as u64 <= MAX_PASSAGE_MS);
        }
        assert_eq!(heard, 100_000);
    }

    #[test]
    fn a_short_rest_is_filled_with_silence() {
        let mut passages = Passages {
            samples: vec![0.5; 300],
            rate: RATE,
            handed_out: 29_000,
            ..Passages::default()
        };
        let (start, passage) = passages.next(true).unwrap();
        assert_eq!((start, passage.len()), (29_000, 1_000));
        assert_eq!(passages.position_ms(), 29_300);
    }

    #[test]
    fn the_cut_never_leaves_the_allowed_range() {
        let place = quietest_place(&vec![0.0; 29_000], MIN_PASSAGE_MS as usize, 300);
        assert!((15_000..=29_000).contains(&place));
        assert_eq!(quietest_place(&[0.0; 10], 0, 300), 10);
    }
}
