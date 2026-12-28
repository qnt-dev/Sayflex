use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use rust_protocol::{
    DictationLanguage, SessionId, SpeechOutputMode, SpeechWorkerEvent, Transcript,
    TranscriptionLatency,
};

use crate::{
    audio::RecordedAudio,
    engine::{DecodeAbort, DecodeControl, EngineTranscript, LocalEngine},
    history_actor::{HistoryCommand, queue_completion},
    parakeet::ParakeetModel,
    transcription_mailbox::{SessionCancellationSet, SessionPublicationGuard},
};

const MAX_PREVIEW_COMPLETION_TAIL_MS: u64 = 1_200;
/// Shorter previews rarely hold a segment that can be kept.
const REUSABLE_PREVIEW_MS: u64 = 6_000;
const SETTLED_SILENCE_MS: u64 = 170;
const UNSETTLED_EDGE_MS: u64 = 1_200;
const SEGMENT_LEAD_IN_MS: u64 = 200;
const MIN_SPECULATIVE_AUDIO_MS: u64 = 650;

#[derive(Debug, Clone, Copy)]
struct PreviewCandidate {
    session_id: SessionId,
    source_start_sample: usize,
    source_sample_count: usize,
    sample_rate_hz: u32,
    generation: u64,
    fast_release: bool,
}

impl PreviewCandidate {
    /// A short preview is nearly always one segment, and the last segment is
    /// decoded again anyway. Waiting for it only delays the text.
    fn may_complete_a_segment(&self) -> bool {
        let samples = self
            .source_sample_count
            .saturating_sub(self.source_start_sample) as u64;
        samples * 1_000 / u64::from(self.sample_rate_hz.max(1)) >= REUSABLE_PREVIEW_MS
    }
}

struct PreviewResult {
    session_id: SessionId,
    output_mode: SpeechOutputMode,
    transcript: EngineTranscript,
}

/// What became of one passage of a file.
pub(crate) enum FilePart {
    Heard(EngineTranscript),
    NoSpeech,
    /// A dictation needed the model, or the file was cancelled.
    Interrupted,
    NoModel,
    Failed(String),
}

enum InferenceCommand {
    Load {
        catalog_id: String,
        path: PathBuf,
        selected: bool,
    },
    SetLanguage(DictationLanguage),
    /// Spellings the recognizer should expect, or none.
    SetVocabulary(Option<String>),
    /// Recreates a model that was released from memory by the Resources page.
    /// It is queued before preview/finalize work for the new session.
    PrepareIfNeeded,
    Preview {
        recording: RecordedAudio,
        output_mode: SpeechOutputMode,
        generation: u64,
    },
    Finalize {
        recording: RecordedAudio,
        output_mode: SpeechOutputMode,
        audio_finalize_ms: u64,
        release_started: Instant,
        abort: DecodeAbort,
        publication: SessionPublicationGuard,
    },
    /// One passage of a file.
    File {
        recording: RecordedAudio,
        output_mode: SpeechOutputMode,
        abort: DecodeAbort,
        reply: SyncSender<FilePart>,
    },
    /// Releases the local model and its backend allocations. Cloud-only mode
    /// must not keep VRAM or RAM occupied by an engine it cannot route to.
    Unload {
        only_catalog_id: Option<String>,
        acknowledged: Option<SyncSender<Option<String>>>,
        retain_reload_target: bool,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct InferenceHandle {
    commands: Sender<InferenceCommand>,
    events: Sender<SpeechWorkerEvent>,
    generation: Arc<AtomicU64>,
    active_session: Arc<Mutex<Option<SessionId>>>,
    candidate: Arc<Mutex<Option<PreviewCandidate>>>,
    preview_in_flight: Arc<AtomicBool>,
    stable_source_sample_count: Arc<AtomicUsize>,
    cancellations: SessionCancellationSet,
    stopping: Arc<AtomicBool>,
    finalizing_session: Arc<Mutex<Option<SessionId>>>,
    file_active: Arc<AtomicBool>,
    model_on_processor: Arc<AtomicBool>,
}

impl InferenceHandle {
    pub fn start(
        events: mpsc::Sender<SpeechWorkerEvent>,
        history: mpsc::Sender<HistoryCommand>,
    ) -> std::io::Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(1));
        let actor_generation = Arc::clone(&generation);
        let preview_in_flight = Arc::new(AtomicBool::new(false));
        let actor_preview_in_flight = Arc::clone(&preview_in_flight);
        let stable_source_sample_count = Arc::new(AtomicUsize::new(0));
        let actor_stable_source_sample_count = Arc::clone(&stable_source_sample_count);
        let cancellations = SessionCancellationSet::default();
        let finalizing_session = Arc::new(Mutex::new(None));
        let actor_finalizing_session = Arc::clone(&finalizing_session);
        let actor_events = events.clone();
        thread::Builder::new()
            .name("speech-inference".to_owned())
            .spawn(move || {
                inference_loop(
                    receiver,
                    actor_generation,
                    actor_preview_in_flight,
                    actor_stable_source_sample_count,
                    actor_finalizing_session,
                    actor_events,
                    history,
                )
            })?;
        Ok(Self {
            commands,
            events,
            generation,
            active_session: Arc::new(Mutex::new(None)),
            candidate: Arc::new(Mutex::new(None)),
            preview_in_flight,
            stable_source_sample_count,
            cancellations,
            stopping: Arc::new(AtomicBool::new(false)),
            finalizing_session,
            file_active: Arc::default(),
            model_on_processor: Arc::default(),
        })
    }

    /// Whether the chosen model runs on the processor in every build. Its
    /// previews then cost as much as those of the CPU build.
    pub fn model_runs_on_processor(&self) -> bool {
        self.model_on_processor.load(Ordering::Acquire)
    }

    pub fn load_model(&self, catalog_id: String, path: PathBuf, selected: bool) {
        self.reset_segmented_session();
        self.model_on_processor
            .store(ParakeetModel::owns(&path), Ordering::Release);
        if let Err(error) = self.commands.send(InferenceCommand::Load {
            catalog_id,
            path,
            selected,
        }) {
            eprintln!("could not queue speech model load: {error}");
        }
    }

    pub fn unload_model(&self) {
        self.reset_segmented_session();
        if let Err(error) = self.commands.send(InferenceCommand::Unload {
            only_catalog_id: None,
            acknowledged: None,
            retain_reload_target: false,
        }) {
            eprintln!("could not queue speech model unload: {error}");
        }
    }

    pub fn unload_model_for_memory(&self) {
        self.reset_segmented_session();
        if let Err(error) = self.commands.send(InferenceCommand::Unload {
            only_catalog_id: None,
            acknowledged: None,
            retain_reload_target: true,
        }) {
            eprintln!("could not queue speech model memory release: {error}");
        }
    }

    pub fn prepare_if_needed(&self) {
        if let Err(error) = self.commands.send(InferenceCommand::PrepareIfNeeded) {
            eprintln!("could not queue speech model reload: {error}");
        }
    }

    /// Waits until the inference actor has dropped `catalog_id`, if that is the
    /// model it currently owns. Returning `None` means another model (or no
    /// model) was resident, so deleting this catalog entry is still safe.
    pub fn unload_model_if_and_wait(&self, catalog_id: &str) -> Result<Option<String>, String> {
        self.reset_segmented_session();
        let (acknowledged, answer) = mpsc::sync_channel(0);
        self.commands
            .send(InferenceCommand::Unload {
                only_catalog_id: Some(catalog_id.to_owned()),
                acknowledged: Some(acknowledged),
                retain_reload_target: false,
            })
            .map_err(|error| format!("could not queue speech model unload: {error}"))?;
        answer
            .recv_timeout(Duration::from_secs(30))
            .map_err(|error| format!("speech model unload was not acknowledged: {error}"))
    }

    #[must_use]
    pub fn has_active_session(&self) -> bool {
        recover_lock(&self.active_session).is_some()
    }

    pub fn has_active_work(&self) -> bool {
        self.dictation_is_active() || self.file_active.load(Ordering::Acquire)
    }

    pub(crate) fn dictation_is_active(&self) -> bool {
        self.has_active_session() || recover_lock(&self.finalizing_session).is_some()
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    pub(crate) fn set_file_active(&self, active: bool) {
        self.file_active.store(active, Ordering::Release);
    }

    /// Waits for its turn and for the result.
    pub(crate) fn transcribe_file_part(
        &self,
        recording: RecordedAudio,
        output_mode: SpeechOutputMode,
        cancelled: &Arc<AtomicBool>,
    ) -> FilePart {
        let (reply, answer) = mpsc::sync_channel(1);
        self.prepare_if_needed();
        let sent = self.commands.send(InferenceCommand::File {
            recording,
            output_mode,
            abort: DecodeAbort::File {
                cancelled: Arc::clone(cancelled),
                dictation: self.clone(),
                interrupted: Arc::default(),
            },
            reply,
        });
        match sent.ok().and_then(|()| answer.recv().ok()) {
            Some(part) => part,
            None => FilePart::Failed("the speech engine stopped".into()),
        }
    }

    pub fn set_language(&self, language: DictationLanguage) {
        // Discard any old-language preview. Authoritative decoding has
        // its own per-session cancellation and can finish unchanged.
        self.reset_segmented_session();
        if let Err(error) = self.commands.send(InferenceCommand::SetLanguage(language)) {
            eprintln!("could not queue speech language change: {error}");
        }
    }

    pub fn set_vocabulary(&self, vocabulary: Option<String>) {
        if let Err(error) = self
            .commands
            .send(InferenceCommand::SetVocabulary(vocabulary))
        {
            eprintln!("could not queue dictation words: {error}");
        }
    }

    pub fn begin_session(&self, session_id: SessionId) {
        self.reset_segmented_session();
        self.cancellations.complete(session_id);
        *recover_lock(&self.active_session) = Some(session_id);
    }

    /// Releases only this capture's ownership. A cloud request can finish after
    /// the user has already started another dictation.
    pub(crate) fn finish_session(&self, session_id: SessionId) {
        let mut active = recover_lock(&self.active_session);
        if *active == Some(session_id) {
            *active = None;
        }
    }

    pub fn cancel_session(&self, session_id: SessionId) {
        self.cancellations.cancel(session_id);
        let mut active = recover_lock(&self.active_session);
        let finalizing = *recover_lock(&self.finalizing_session) == Some(session_id);
        if *active == Some(session_id) || (active.is_none() && finalizing) {
            *active = None;
            drop(active);
            self.reset_segmented_session();
        }
    }

    pub(crate) fn cancellations(&self) -> SessionCancellationSet {
        self.cancellations.clone()
    }

    pub fn complete_cancelled_session(&self, session_id: SessionId) {
        self.cancellations.complete(session_id);
    }

    #[must_use]
    pub fn preview_in_flight(&self) -> bool {
        self.preview_in_flight.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn stable_source_sample_count(&self) -> usize {
        self.stable_source_sample_count.load(Ordering::Acquire)
    }

    /// Cancels a preview that no longer reaches the live audio edge. Already
    /// committed segments remain available as an authoritative stable prefix.
    pub fn cancel_stale_preview_for_new_audio(&self) {
        self.cancel_preview_generation();
    }

    pub fn request_preview(
        &self,
        recording: RecordedAudio,
        output_mode: SpeechOutputMode,
        fast_release: bool,
    ) -> bool {
        if recording.segment_duration_ms() < MIN_SPECULATIVE_AUDIO_MS {
            return false;
        }
        // Finalization closes capture ownership before inspecting the candidate
        // and enqueuing the final decode. Publish both preview records first.
        let active = recover_lock(&self.active_session);
        if *active != Some(recording.session_id) {
            return false;
        }
        if self
            .preview_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let generation = self.generation.load(Ordering::Acquire);
        let candidate = PreviewCandidate {
            session_id: recording.session_id,
            source_start_sample: recording.source_start_sample,
            source_sample_count: recording.source_total_samples,
            sample_rate_hz: recording.sample_rate_hz,
            generation,
            fast_release,
        };
        match self.commands.send(InferenceCommand::Preview {
            recording,
            output_mode,
            generation,
        }) {
            Ok(()) => {
                *recover_lock(&self.candidate) = Some(candidate);
                true
            }
            Err(_) => {
                self.preview_in_flight.store(false, Ordering::Release);
                false
            }
        }
    }

    pub fn finalize(
        &self,
        recording: RecordedAudio,
        output_mode: SpeechOutputMode,
        audio_finalize_ms: u64,
        release_started: Instant,
    ) {
        let session_id = recording.session_id;
        *recover_lock(&self.finalizing_session) = Some(session_id);
        self.finish_session(session_id);
        let candidate = *recover_lock(&self.candidate);
        let allow_preview_completion = candidate.is_some_and(|candidate| {
            // An unfinished efficient preview can delay final decoding and
            // may have no stable segment to reuse. Committed prefixes survive
            // generation cancellation.
            candidate.fast_release
                && candidate.may_complete_a_segment()
                && candidate.session_id == recording.session_id
                && candidate.generation == self.generation.load(Ordering::Acquire)
                && candidate.sample_rate_hz == recording.sample_rate_hz
                && quiet_tail_after(&recording, candidate.source_sample_count)
        });
        if !allow_preview_completion {
            self.cancel_preview_generation();
        }
        let publication = self.cancellations.watcher(session_id);
        let abort = DecodeAbort::Final {
            publication: publication.clone(),
            stopping: Arc::clone(&self.stopping),
        };
        // Publish this before handing work to the actor so Queued precedes Started.
        let _ = self
            .events
            .send(SpeechWorkerEvent::LocalInferenceQueued { session_id });
        if let Err(error) = self.commands.send(InferenceCommand::Finalize {
            recording,
            output_mode,
            audio_finalize_ms,
            release_started,
            abort,
            publication,
        }) {
            *recover_lock(&self.finalizing_session) = None;
            eprintln!("could not queue final transcription: {error}");
        }
    }

    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        self.reset_segmented_session();
        let _ = self.commands.send(InferenceCommand::Shutdown);
    }

    fn cancel_preview_generation(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        *recover_lock(&self.candidate) = None;
    }

    fn reset_segmented_session(&self) {
        self.cancel_preview_generation();
        self.stable_source_sample_count.store(0, Ordering::Release);
    }
}

fn inference_loop(
    commands: mpsc::Receiver<InferenceCommand>,
    generation: Arc<AtomicU64>,
    preview_in_flight: Arc<AtomicBool>,
    stable_source_sample_count: Arc<AtomicUsize>,
    finalizing_session: Arc<Mutex<Option<SessionId>>>,
    events: mpsc::Sender<SpeechWorkerEvent>,
    history: mpsc::Sender<HistoryCommand>,
) {
    let mut engine = LocalEngine::new();
    let mut loaded_catalog_id: Option<String> = None;
    let mut reload_target: Option<(String, PathBuf)> = None;
    let mut stable_prefix: Option<PreviewResult> = None;
    let mut selected_language = DictationLanguage::Auto;
    for command in commands {
        match command {
            InferenceCommand::Load {
                catalog_id,
                path,
                selected,
            } => {
                stable_prefix = None;
                reload_target = Some((catalog_id.clone(), path.clone()));
                let previously_loaded = loaded_catalog_id.take();
                engine.set_language(selected_language.locale());
                let _ = events.send(SpeechWorkerEvent::ModelPrepareStarted {
                    catalog_id: catalog_id.clone(),
                });
                match engine.prepare(&path) {
                    Ok(prepared) => {
                        let _ = events.send(SpeechWorkerEvent::ModelReady {
                            catalog_id: catalog_id.clone(),
                            path: path.display().to_string(),
                            backend: prepared.backend.to_owned(),
                            load_duration_ms: prepared.load_duration_ms,
                            warmup_duration_ms: prepared.warmup_duration_ms,
                        });
                        loaded_catalog_id = Some(catalog_id.clone());
                        let _ = events.send(SpeechWorkerEvent::LocalModelState {
                            catalog_id: loaded_catalog_id.clone(),
                            loaded: true,
                        });
                        if selected {
                            let _ = events.send(SpeechWorkerEvent::ModelSelected { catalog_id });
                        }
                    }
                    Err(error) => {
                        let _ = events.send(SpeechWorkerEvent::LocalModelState {
                            catalog_id: previously_loaded,
                            loaded: false,
                        });
                        let _ = events.send(SpeechWorkerEvent::Failed {
                            session_id: None,
                            code: preparation_failure(&path).to_owned(),
                            message: format!("{error:#}"),
                            retryable: true,
                            attempts: Vec::new(),
                        });
                    }
                }
            }
            InferenceCommand::PrepareIfNeeded => {
                if loaded_catalog_id.is_some() {
                    continue;
                }
                let Some((catalog_id, path)) = reload_target.clone() else {
                    continue;
                };
                stable_prefix = None;
                engine.set_language(selected_language.locale());
                let _ = events.send(SpeechWorkerEvent::ModelPrepareStarted {
                    catalog_id: catalog_id.clone(),
                });
                match engine.prepare(&path) {
                    Ok(prepared) => {
                        let _ = events.send(SpeechWorkerEvent::ModelReady {
                            catalog_id: catalog_id.clone(),
                            path: path.display().to_string(),
                            backend: prepared.backend.to_owned(),
                            load_duration_ms: prepared.load_duration_ms,
                            warmup_duration_ms: prepared.warmup_duration_ms,
                        });
                        loaded_catalog_id = Some(catalog_id.clone());
                        let _ = events.send(SpeechWorkerEvent::LocalModelState {
                            catalog_id: Some(catalog_id),
                            loaded: true,
                        });
                    }
                    Err(error) => {
                        let _ = events.send(SpeechWorkerEvent::LocalModelState {
                            catalog_id: None,
                            loaded: false,
                        });
                        let _ = events.send(SpeechWorkerEvent::Failed {
                            session_id: None,
                            code: preparation_failure(&path).to_owned(),
                            message: format!("{error:#}"),
                            retryable: true,
                            attempts: Vec::new(),
                        });
                    }
                }
            }
            InferenceCommand::SetLanguage(language) => {
                stable_prefix = None;
                stable_source_sample_count.store(0, Ordering::Release);
                selected_language = language;
                engine.set_language(language.locale());
            }
            InferenceCommand::SetVocabulary(vocabulary) => engine.set_vocabulary(vocabulary),
            InferenceCommand::Preview {
                recording,
                output_mode,
                generation: preview_generation,
            } => {
                let _preview_guard = PreviewInFlightGuard(&preview_in_flight);
                if generation.load(Ordering::Acquire) != preview_generation {
                    continue;
                }
                let existing_prefix = stable_prefix
                    .as_ref()
                    .filter(|preview| {
                        preview.session_id == recording.session_id
                            && preview.output_mode == output_mode
                            && preview.transcript.source_sample_count
                                == recording.source_start_sample
                    })
                    .map(|preview| preview.transcript.clone());
                if recording.source_start_sample > 0 && existing_prefix.is_none() {
                    // The model or the language was reset meanwhile. Committing
                    // this preview would drop everything said before it.
                    stable_source_sample_count.store(0, Ordering::Release);
                    continue;
                }
                let prompt = existing_prefix
                    .as_ref()
                    .map(|prefix| context_prompt(&prefix.text));
                let result = engine.transcribe_with_prompt(
                    &recording,
                    output_mode,
                    prompt.as_deref(),
                    existing_prefix
                        .as_ref()
                        .and_then(|prefix| prefix.source_language),
                    DecodeControl {
                        abort: Some(DecodeAbort::Preview {
                            current: Arc::clone(&generation),
                            expected: preview_generation,
                        }),
                        language: None,
                        progress: None,
                    },
                );
                if generation.load(Ordering::Acquire) != preview_generation {
                    continue;
                }
                match result {
                    Ok(preview) => {
                        if let Some(transcript) = advance_stable_prefix(
                            existing_prefix.as_ref(),
                            &preview,
                            &SegmentEdge::of(&recording),
                        ) {
                            stable_source_sample_count
                                .store(transcript.source_sample_count, Ordering::Release);
                            stable_prefix = Some(PreviewResult {
                                session_id: recording.session_id,
                                output_mode,
                                transcript,
                            });
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "speculative transcript was not usable for {}: {error:#}",
                            recording.session_id
                        );
                    }
                }
            }
            InferenceCommand::Finalize {
                recording,
                output_mode,
                audio_finalize_ms,
                release_started,
                abort,
                publication,
            } => {
                let session_id = recording.session_id;
                if publication.is_cancelled() {
                    let _ = events.send(SpeechWorkerEvent::Cancelled { session_id });
                    publication.complete();
                    clear_finalizing_session(&finalizing_session, session_id);
                    continue;
                }
                let final_queue_wait_ms =
                    elapsed_ms(release_started).saturating_sub(audio_finalize_ms);
                let stable_prefix = stable_prefix.take().filter(|preview| {
                    preview.session_id == recording.session_id
                        && preview.output_mode == output_mode
                        && preview.transcript.source_sample_count <= recording.source_total_samples
                });
                let _ = events.send(SpeechWorkerEvent::LocalInferenceStarted { session_id });
                let mut sequence = 0;
                let mut advanced = || {
                    if !publication.is_cancelled() {
                        sequence += 1;
                        let _ = events.send(SpeechWorkerEvent::LocalInferenceAdvanced {
                            session_id,
                            sequence,
                        });
                    }
                };
                let (engine_result, speculative_reuse) = match stable_prefix.as_ref() {
                    Some(prefix) => (
                        finalize_from_stable_prefix(
                            &mut engine,
                            &recording,
                            output_mode,
                            &prefix.transcript,
                            abort,
                            &mut advanced,
                        ),
                        true,
                    ),
                    None => (
                        engine.transcribe(
                            &recording,
                            output_mode,
                            DecodeControl::final_pass(abort, &mut advanced),
                        ),
                        false,
                    ),
                };
                let _ = events.send(SpeechWorkerEvent::LocalInferenceFinished { session_id });
                stable_source_sample_count.store(0, Ordering::Release);
                let mut terminal_transferred = false;
                match engine_result {
                    Ok(result) => {
                        let created_unix_ms = crate::unix_ms();
                        let transcript = Transcript {
                            session_id: recording.session_id,
                            text: result.text,
                            language: result.language,
                            audio_duration_ms: result.audio_duration_ms,
                            processing_duration_ms: result.inference_ms,
                            provider: None,
                            latency: TranscriptionLatency {
                                audio_finalize_ms,
                                preprocessing_ms: result.preprocessing_ms,
                                final_queue_wait_ms,
                                inference_ms: result.inference_ms,
                                after_release_ms: elapsed_ms(release_started),
                                speculative_reuse,
                            },
                        };
                        terminal_transferred = queue_completion(
                            transcript,
                            created_unix_ms,
                            &history,
                            &publication,
                            &events,
                        );
                    }
                    Err(error) => {
                        // A key press too short to hold a word is no failure.
                        let code = if error.is::<crate::vad::NoSpeech>()
                            || recording.duration_ms < crate::audio::MIN_AUDIO_MS
                        {
                            "no_speech"
                        } else {
                            "transcription"
                        };
                        if !publish_terminal_if_current(&publication, || {
                            let _ = events.send(SpeechWorkerEvent::Failed {
                                session_id: Some(session_id),
                                code: code.to_owned(),
                                message: format!("{error:#}"),
                                retryable: true,
                                attempts: Vec::new(),
                            });
                        }) {
                            let _ = events.send(SpeechWorkerEvent::Cancelled { session_id });
                        }
                    }
                }
                if !terminal_transferred {
                    publication.complete();
                }
                clear_finalizing_session(&finalizing_session, session_id);
            }
            InferenceCommand::File {
                recording,
                output_mode,
                abort,
                reply,
            } => {
                let part = if loaded_catalog_id.is_none() {
                    FilePart::NoModel
                } else if abort.was_cancelled() {
                    FilePart::Interrupted
                } else {
                    let result = engine.transcribe_with_prompt(
                        &recording,
                        output_mode,
                        None,
                        None,
                        DecodeControl {
                            abort: Some(abort.clone()),
                            // A file may be in a language this user does not
                            // speak, whatever is set for dictations.
                            language: Some("auto"),
                            progress: None,
                        },
                    );
                    match result {
                        // An aborted pass may still return its first words.
                        _ if abort.was_cancelled() => FilePart::Interrupted,
                        Ok(transcript) => FilePart::Heard(transcript),
                        Err(error) if error.is::<crate::vad::NoSpeech>() => FilePart::NoSpeech,
                        Err(error) => FilePart::Failed(format!("{error:#}")),
                    }
                };
                let _ = reply.send(part);
            }
            InferenceCommand::Unload {
                only_catalog_id,
                acknowledged,
                retain_reload_target,
            } => {
                let matches = loaded_catalog_id.is_none()
                    || only_catalog_id
                        .as_ref()
                        .is_none_or(|expected| loaded_catalog_id.as_ref() == Some(expected));
                let unloaded = if matches {
                    stable_prefix = None;
                    engine.release_runtime();
                    engine.set_language(selected_language.locale());
                    let unloaded = loaded_catalog_id.take();
                    reload_target = retained_reload_target(reload_target, retain_reload_target);
                    let _ = events.send(SpeechWorkerEvent::LocalModelState {
                        catalog_id: unloaded.clone(),
                        loaded: false,
                    });
                    unloaded
                } else {
                    None
                };
                if let Some(acknowledged) = acknowledged {
                    let _ = acknowledged.send(unloaded);
                }
            }
            InferenceCommand::Shutdown => break,
        }
    }
}

/// Whisper fails here when the graphics card cannot run it, and the desktop
/// then tries the next backend. That does not help a model without one.
fn preparation_failure(model: &Path) -> &'static str {
    if ParakeetModel::owns(model) {
        "model_load"
    } else {
        "model_prepare"
    }
}

fn retained_reload_target(
    target: Option<(String, PathBuf)>,
    retain: bool,
) -> Option<(String, PathBuf)> {
    retain.then_some(target).flatten()
}

fn publish_terminal_if_current(
    publication: &SessionPublicationGuard,
    publish: impl FnOnce(),
) -> bool {
    publication.try_publish(publish)
}

fn clear_finalizing_session(
    finalizing_session: &Mutex<Option<SessionId>>,
    completed_session: SessionId,
) {
    let mut finalizing = recover_lock(finalizing_session);
    if *finalizing == Some(completed_session) {
        *finalizing = None;
    }
}

/// Where a preview may be cut.
struct SegmentEdge {
    /// Segments that end later than this are decoded again.
    trusted_until: usize,
    /// How far before a segment its first sound may lie.
    lead_in: usize,
}

impl SegmentEdge {
    fn of(recording: &RecordedAudio) -> Self {
        let samples = |milliseconds: u64| {
            (u64::from(recording.sample_rate_hz) * milliseconds / 1_000) as usize
        };
        // A window cut in the middle of speech makes its last words, and their
        // times, less certain than words followed by silence.
        let ends_in_speech = !has_trailing_silence(recording, SETTLED_SILENCE_MS);
        Self {
            trusted_until: if ends_in_speech {
                recording
                    .source_total_samples
                    .saturating_sub(samples(UNSETTLED_EDGE_MS))
            } else {
                recording.source_total_samples
            },
            lead_in: samples(SEGMENT_LEAD_IN_MS),
        }
    }
}

fn advance_stable_prefix(
    existing: Option<&EngineTranscript>,
    preview: &EngineTranscript,
    edge: &SegmentEdge,
) -> Option<EngineTranscript> {
    // A streaming Whisper hypothesis is allowed to revise its final segment.
    // Commit only segments that precede it, then decode that final segment again
    // after key release with the complete acoustic context.
    let provisional = preview.segments.last()?;
    let completed = preview
        .segments
        .iter()
        .take(preview.segments.len().saturating_sub(1))
        .take_while(|segment| {
            segment.source_start_sample < provisional.source_start_sample
                && segment.source_end_sample <= provisional.source_start_sample
                && segment.source_end_sample <= edge.trusted_until
        })
        .collect::<Vec<_>>();
    let Some(last_completed) = completed.last() else {
        return existing.cloned();
    };
    // The next segment may begin a little before its time stamp. Take the
    // pause before it along, but nothing that was already written down.
    let boundary = preview.segments[completed.len()]
        .source_start_sample
        .saturating_sub(edge.lead_in)
        .max(last_completed.source_end_sample);

    let completed_text = completed.iter().fold(String::new(), |text, segment| {
        join_transcript_text(&text, &segment.text)
    });
    let text = existing.map_or_else(
        || completed_text.clone(),
        |prefix| join_transcript_text(&prefix.text, &completed_text),
    );
    Some(EngineTranscript {
        text,
        language: if preview.language == "und" {
            existing.map_or_else(|| "und".to_owned(), |prefix| prefix.language.clone())
        } else {
            preview.language.clone()
        },
        source_language: existing
            .and_then(|prefix| prefix.source_language)
            .or(preview.source_language),
        audio_duration_ms: preview.audio_duration_ms,
        source_sample_count: boundary,
        preprocessing_ms: preview.preprocessing_ms,
        inference_ms: preview.inference_ms,
        segments: Vec::new(),
    })
}

fn finalize_from_stable_prefix(
    engine: &mut LocalEngine,
    recording: &RecordedAudio,
    output_mode: SpeechOutputMode,
    prefix: &EngineTranscript,
    abort: DecodeAbort,
    progress: &mut dyn FnMut(),
) -> anyhow::Result<EngineTranscript> {
    if prefix.source_sample_count >= recording.source_total_samples {
        return engine.transcribe(
            recording,
            output_mode,
            DecodeControl::final_pass(abort, progress),
        );
    }

    let Some(tail) = recording.segment_from_absolute(prefix.source_sample_count) else {
        return engine.transcribe(
            recording,
            output_mode,
            DecodeControl::final_pass(abort, progress),
        );
    };
    // Whisper needs a small amount of audio to decode reliably. A sub-180 ms
    // spoken tail is rare, but re-running the authoritative recording is safer
    // than silently dropping a final syllable.
    if tail.segment_duration_ms() < crate::audio::MIN_AUDIO_MS {
        return engine.transcribe(
            recording,
            output_mode,
            DecodeControl::final_pass(abort, progress),
        );
    }
    let prompt = context_prompt(&prefix.text);
    let tail_result = engine.transcribe_with_prompt(
        &tail,
        output_mode,
        Some(&prompt),
        prefix.source_language,
        DecodeControl::final_pass(abort.clone(), &mut *progress),
    );
    finish_segmented_tail(&tail, prefix, tail_result, || {
        engine.transcribe(
            recording,
            output_mode,
            DecodeControl::final_pass(abort, progress),
        )
    })
}

fn finish_segmented_tail(
    tail: &RecordedAudio,
    prefix: &EngineTranscript,
    tail_result: anyhow::Result<EngineTranscript>,
    transcribe_full: impl FnOnce() -> anyhow::Result<EngineTranscript>,
) -> anyhow::Result<EngineTranscript> {
    match tail_result {
        Ok(segment) => Ok(merge_engine_transcripts(prefix, segment)),
        // The isolated tail can have too little detected speech for decoding.
        Err(error)
            if error.is::<crate::vad::NoSpeech>()
                && crate::vad::tail_signal_end(&tail.samples, tail.sample_rate_hz).is_none() =>
        {
            Ok(EngineTranscript {
                audio_duration_ms: tail.duration_ms,
                source_sample_count: tail.source_total_samples,
                ..prefix.clone()
            })
        }
        Err(error) => {
            eprintln!(
                "segmented final tail was not usable; falling back to authoritative pass: {error:#}"
            );
            transcribe_full()
        }
    }
}

fn merge_engine_transcripts(
    prefix: &EngineTranscript,
    mut segment: EngineTranscript,
) -> EngineTranscript {
    segment.text = join_transcript_text(&prefix.text, &segment.text);
    if segment.language == "und" {
        segment.language.clone_from(&prefix.language);
    }
    segment.source_language = prefix.source_language.or(segment.source_language);
    segment
}

fn context_prompt(text: &str) -> String {
    const MAX_PROMPT_CHARS: usize = 240;
    let mut reversed = text
        .chars()
        .rev()
        .take(MAX_PROMPT_CHARS)
        .collect::<Vec<_>>();
    reversed.reverse();
    reversed.into_iter().collect()
}

fn join_transcript_text(prefix: &str, segment: &str) -> String {
    let prefix = prefix.trim();
    let segment = segment.trim();
    if prefix.is_empty() {
        return segment.to_owned();
    }
    if segment.is_empty() {
        return prefix.to_owned();
    }

    let previous = prefix.chars().next_back();
    let next = segment.chars().next();
    let joins_without_space = next.is_some_and(is_attached_punctuation)
        || previous
            .zip(next)
            .is_some_and(|(left, right)| is_cjk_character(left) && is_cjk_character(right));
    if joins_without_space {
        format!("{prefix}{segment}")
    } else {
        format!("{prefix} {segment}")
    }
}

pub(crate) fn is_attached_punctuation(value: char) -> bool {
    matches!(
        value,
        '.' | ',' | '!' | '?' | ':' | ';' | ')' | ']' | '}' | '…' | '，' | '。' | '！' | '？'
    )
}

fn is_cjk_character(value: char) -> bool {
    matches!(
        value as u32,
        0x3040..=0x30ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
    )
}

struct PreviewInFlightGuard<'a>(&'a AtomicBool);

impl Drop for PreviewInFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn recover_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn quiet_tail_after(recording: &RecordedAudio, source_sample_count: usize) -> bool {
    if source_sample_count < recording.source_start_sample
        || source_sample_count > recording.source_total_samples
    {
        return false;
    }
    let tail_samples = recording.source_total_samples - source_sample_count;
    let tail_ms = tail_samples as u64 * 1000 / u64::from(recording.sample_rate_hz.max(1));
    tail_ms <= MAX_PREVIEW_COMPLETION_TAIL_MS
        && !tail_contains_speech(recording, source_sample_count)
}

pub(crate) fn tail_contains_speech(recording: &RecordedAudio, source_sample_count: usize) -> bool {
    if source_sample_count < recording.source_start_sample
        || source_sample_count >= recording.source_total_samples
    {
        return false;
    }
    let local_source_sample_count = source_sample_count - recording.source_start_sample;
    let source = &recording.samples[..local_source_sample_count];
    let tail = &recording.samples[local_source_sample_count..];
    let reference_rms = rms(source);
    // This intentionally favors correctness over reuse. Noise can cause a full fallback;
    // quiet speech must never be discarded merely to hit a latency target.
    let threshold = (reference_rms * 0.18).clamp(0.006, 0.024);
    let block = (recording.sample_rate_hz as usize / 50).max(1);
    tail.chunks(block).any(|samples| rms(samples) > threshold)
}

pub fn has_trailing_silence(recording: &RecordedAudio, silence_ms: u64) -> bool {
    let silence_samples = (u64::from(recording.sample_rate_hz) * silence_ms / 1000) as usize;
    if recording.samples.len() <= silence_samples || silence_samples == 0 {
        return false;
    }
    let split = recording.samples.len() - silence_samples;
    !tail_contains_speech(recording, recording.source_start_sample + split)
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex, TryLockError,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use rust_protocol::{SessionId, SpeechOutputMode, SpeechWorkerEvent};

    use super::{
        InferenceCommand, InferenceHandle, SegmentEdge, advance_stable_prefix, context_prompt,
        finish_segmented_tail, has_trailing_silence, join_transcript_text,
        publish_terminal_if_current, quiet_tail_after, retained_reload_target,
    };
    use crate::{
        audio::RecordedAudio,
        engine::{EngineSegment, EngineTranscript},
        transcription_mailbox::{SessionCancellationSet, SessionPublicationGuard},
    };

    fn recording(samples: Vec<f32>, rate: u32) -> RecordedAudio {
        RecordedAudio {
            session_id: SessionId::new(),
            duration_ms: samples.len() as u64 * 1000 / u64::from(rate),
            source_start_sample: 0,
            source_total_samples: samples.len(),
            samples,
            sample_rate_hz: rate,
        }
    }

    fn inference_without_actor() -> (InferenceHandle, mpsc::Receiver<InferenceCommand>) {
        let (commands, queued) = mpsc::channel();
        let (events, _) = mpsc::channel();
        (
            InferenceHandle {
                commands,
                events,
                generation: Arc::new(AtomicU64::new(1)),
                active_session: Arc::new(Mutex::new(None)),
                candidate: Arc::new(Mutex::new(None)),
                preview_in_flight: Arc::new(AtomicBool::new(false)),
                stable_source_sample_count: Arc::new(AtomicUsize::new(0)),
                cancellations: SessionCancellationSet::default(),
                stopping: Arc::new(AtomicBool::new(false)),
                finalizing_session: Arc::new(Mutex::new(None)),
                file_active: Arc::default(),
                model_on_processor: Arc::default(),
            },
            queued,
        )
    }

    #[test]
    fn a_parakeet_failure_does_not_blame_the_graphics_backend() {
        let folder = tempfile::tempdir().unwrap();
        let (events, received) = mpsc::channel();
        let (history, _history) = mpsc::channel();
        let inference = InferenceHandle::start(events, history).unwrap();
        for (file, expected, on_processor) in [
            ("missing-encoder.int8.onnx", "model_load", true),
            ("missing.bin", "model_prepare", false),
        ] {
            inference.load_model("chosen".into(), folder.path().join(file), true);
            let code = loop {
                let event = received.recv_timeout(Duration::from_secs(30)).unwrap();
                if let SpeechWorkerEvent::Failed { code, .. } = event {
                    break code;
                }
            };
            assert_eq!(code, expected);
            assert_eq!(inference.model_runs_on_processor(), on_processor);
        }
    }

    #[test]
    fn preview_submission_holds_capture_ownership_until_candidate_publication() {
        let (inference, queued) = inference_without_actor();
        let audio = recording(vec![0.08; 16_000], 16_000);
        inference.begin_session(audio.session_id);

        let (command, ownership_held, submitted) = thread::scope(|scope| {
            let candidate = inference.candidate.lock().unwrap();
            let submission = scope.spawn(|| {
                inference.request_preview(audio, SpeechOutputMode::OriginalLanguage, true)
            });
            let command = queued.recv_timeout(Duration::from_secs(1));
            let ownership_held = matches!(
                inference.active_session.try_lock(),
                Err(TryLockError::WouldBlock)
            );
            drop(candidate);
            (command, ownership_held, submission.join().unwrap())
        });

        assert!(matches!(command, Ok(InferenceCommand::Preview { .. })));
        assert!(submitted);
        assert!(
            ownership_held,
            "finish_session must wait for preview submission"
        );
    }

    #[test]
    fn release_preempts_efficient_preview_but_allows_fast_preview_with_quiet_tail() {
        // A one-second preview holds nothing that could be reused, so waiting
        // for it would only delay the text.
        for (fast_release, seconds, waits) in [(false, 7, false), (true, 7, true), (true, 1, false)]
        {
            let (inference, queued) = inference_without_actor();
            let spoken = 16_000 * seconds;
            let mut final_audio = vec![0.08; spoken];
            final_audio.extend(vec![0.0; 4_000]);
            let final_audio = recording(final_audio, 16_000);
            let mut preview = recording(final_audio.samples[..spoken].to_vec(), 16_000);
            preview.session_id = final_audio.session_id;

            inference.begin_session(final_audio.session_id);
            inference
                .stable_source_sample_count
                .store(8_000, Ordering::Release);
            let output_mode = SpeechOutputMode::OriginalLanguage;
            assert!(inference.request_preview(preview, output_mode, fast_release));
            let Ok(InferenceCommand::Preview { generation, .. }) = queued.try_recv() else {
                panic!("expected a queued preview");
            };

            inference.finalize(final_audio, output_mode, 0, Instant::now());

            assert!(matches!(
                queued.try_recv(),
                Ok(InferenceCommand::Finalize { .. })
            ));
            assert_eq!(
                inference.generation.load(Ordering::Acquire) == generation,
                waits
            );
            assert_eq!(inference.stable_source_sample_count(), 8_000);
        }
    }

    #[test]
    fn unload_acknowledges_only_after_the_actor_reports_no_resident_model() {
        let (events, received_events) = mpsc::channel();
        let (history, _received_history) = mpsc::channel();
        let inference = InferenceHandle::start(events, history).unwrap();

        assert_eq!(
            inference.unload_model_if_and_wait("not-loaded").unwrap(),
            None
        );
        let event = received_events
            .recv_timeout(Duration::from_secs(1))
            .expect("the actor must report residency before acknowledging unload");
        assert_eq!(
            event,
            SpeechWorkerEvent::LocalModelState {
                catalog_id: None,
                loaded: false,
            }
        );
        inference.shutdown();
    }

    #[test]
    fn cancelling_older_local_finalization_preserves_newer_capture() {
        let (events, received_events) = mpsc::channel();
        let (history, _received_history) = mpsc::channel();
        let inference = InferenceHandle::start(events, history).unwrap();
        // Hold the real inference owner at its unload acknowledgement until
        // both captures overlap, without loading a model or recording audio.
        let (acknowledged, release) = mpsc::sync_channel(0);
        inference
            .commands
            .send(super::InferenceCommand::Unload {
                only_catalog_id: None,
                acknowledged: Some(acknowledged),
                retain_reload_target: false,
            })
            .unwrap();
        assert!(matches!(
            received_events
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            SpeechWorkerEvent::LocalModelState { .. }
        ));
        let audio = recording(vec![0.0; 160], 16_000);
        let older = audio.session_id;
        let newer = SessionId::new();
        inference.begin_session(older);
        inference.finalize(
            audio,
            rust_protocol::SpeechOutputMode::OriginalLanguage,
            0,
            std::time::Instant::now(),
        );
        assert!(
            inference.has_active_work(),
            "a queued final decode still owns the model"
        );
        assert_eq!(
            received_events
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            SpeechWorkerEvent::LocalInferenceQueued { session_id: older }
        );
        inference.begin_session(newer);
        inference.cancel_session(older);
        let newer_is_active = inference.has_active_session();
        drop(release);
        assert_eq!(
            received_events
                .recv_timeout(Duration::from_secs(1))
                .unwrap(),
            SpeechWorkerEvent::Cancelled { session_id: older }
        );
        inference.cancel_session(newer);
        inference.shutdown();
        assert!(
            newer_is_active,
            "cancelling an older finalization must not release the newer capture"
        );
    }

    #[test]
    fn cancellation_before_final_publication_blocks_ui_and_history() {
        let cancellations = SessionCancellationSet::default();
        let session_id = SessionId::new();
        let publication = SessionPublicationGuard::new(cancellations.clone(), session_id);
        let mut ui_published = false;
        let mut history_published = false;
        cancellations.cancel(session_id);

        let published = publish_terminal_if_current(&publication, || {
            ui_published = true;
            history_published = true;
        });

        assert!(!published);
        assert!(!ui_published);
        assert!(!history_published);
    }

    #[test]
    fn manual_memory_release_keeps_the_model_needed_by_the_next_dictation() {
        let target = (
            "speech-model".to_owned(),
            std::path::PathBuf::from("model.bin"),
        );

        assert_eq!(
            retained_reload_target(Some(target.clone()), true),
            Some(target)
        );
        assert_eq!(
            retained_reload_target(Some(("other".into(), "other.bin".into())), false),
            None
        );
    }

    #[test]
    fn a_short_silent_tail_can_finish_an_in_flight_preview() {
        let mut samples = vec![0.08_f32; 16_000];
        samples.extend(vec![0.0; 4_000]);
        let audio = recording(samples, 16_000);
        assert!(has_trailing_silence(&audio, 200));
        assert!(quiet_tail_after(&audio, 16_000));
    }

    #[test]
    fn speech_in_tail_cancels_an_outdated_preview() {
        let mut samples = vec![0.08_f32; 16_000];
        samples.extend(vec![0.07; 2_000]);
        let audio = recording(samples, 16_000);
        assert!(!quiet_tail_after(&audio, 16_000));
    }

    #[test]
    fn unrecognized_tail_reuses_the_prefix_only_when_quiet() {
        let prefix = transcript("Готовая фраза.", 16_000, Vec::new());
        let mut samples = vec![0.08; 16_000];
        samples.resize(20_000, 0.0);
        let quiet = recording(samples.clone(), 16_000)
            .segment_from_absolute(prefix.source_sample_count)
            .unwrap();
        let result =
            finish_segmented_tail(&quiet, &prefix, Err(crate::vad::NoSpeech.into()), || {
                panic!("a quiet tail should not require decoding the recording again");
            })
            .unwrap();
        assert_eq!(result.text, prefix.text);
        assert_eq!(result.source_sample_count, 20_000);

        samples[16_000..17_280].fill(0.003);
        let sounding = recording(samples, 16_000)
            .segment_from_absolute(prefix.source_sample_count)
            .unwrap();
        let result =
            finish_segmented_tail(&sounding, &prefix, Err(crate::vad::NoSpeech.into()), || {
                Ok(transcript("Готовая фраза. Да.", 20_000, Vec::new()))
            })
            .unwrap();
        assert_eq!(result.text, "Готовая фраза. Да.");
    }

    const SETTLED: SegmentEdge = SegmentEdge {
        trusted_until: usize::MAX,
        lead_in: 0,
    };

    #[test]
    fn a_segment_at_the_cut_edge_of_a_window_is_decoded_again() {
        let preview = transcript(
            "Раз. Два. Три.",
            192_000,
            vec![
                segment("Раз.", 0, 80_000),
                segment("Два.", 80_000, 180_000),
                segment("Три.", 180_000, 192_000),
            ],
        );
        let mut samples = vec![0.08_f32; 192_000];
        let speaking = SegmentEdge::of(&recording(samples.clone(), 16_000));
        let stable = advance_stable_prefix(None, &preview, &speaking).unwrap();
        assert_eq!(stable.text, "Раз.");
        assert_eq!(stable.source_sample_count, 80_000);

        samples[184_000..].fill(0.0);
        let paused = SegmentEdge::of(&recording(samples, 16_000));
        let stable = advance_stable_prefix(None, &preview, &paused).unwrap();
        assert_eq!(stable.text, "Раз. Два.");
        assert_eq!(stable.source_sample_count, 180_000);
    }

    #[test]
    fn the_next_part_starts_in_the_pause_before_it() {
        let preview = |gap_start| {
            transcript(
                "Раз. Два.",
                64_000,
                vec![
                    segment("Раз.", 0, gap_start),
                    segment("Два.", 32_000, 64_000),
                ],
            )
        };
        let edge = SegmentEdge {
            trusted_until: usize::MAX,
            lead_in: 3_200,
        };
        let start = |gap_start| {
            advance_stable_prefix(None, &preview(gap_start), &edge)
                .unwrap()
                .source_sample_count
        };
        assert_eq!(start(16_000), 28_800);
        // Never back into the words that are already written down.
        assert_eq!(start(31_000), 31_000);
    }

    #[test]
    fn preview_never_commits_its_final_segment() {
        let preview = transcript(
            "Первое предложение. Второе окончание.",
            32_000,
            vec![
                segment("Первое предложение.", 0, 16_000),
                segment("Второе окончание.", 16_000, 32_000),
            ],
        );

        let stable =
            advance_stable_prefix(None, &preview, &SETTLED).expect("first segment is stable");
        assert_eq!(stable.text, "Первое предложение.");
        assert_eq!(stable.source_sample_count, 16_000);
    }

    #[test]
    fn a_single_segment_preview_remains_fully_provisional() {
        let preview = transcript(
            "Окончание ещё может измениться.",
            16_000,
            vec![segment("Окончание ещё может измениться.", 0, 16_000)],
        );

        assert!(advance_stable_prefix(None, &preview, &SETTLED).is_none());
    }

    #[test]
    fn completed_segments_advance_an_existing_stable_prefix() {
        let existing = transcript("Уже проверено.", 16_000, Vec::new());
        let preview = transcript(
            "Новая стабильная часть. Последний фрагмент.",
            48_000,
            vec![
                segment("Новая стабильная часть.", 16_000, 32_000),
                segment("Последний фрагмент.", 32_000, 48_000),
            ],
        );

        let stable = advance_stable_prefix(Some(&existing), &preview, &SETTLED)
            .expect("prefix should advance");
        assert_eq!(stable.text, "Уже проверено. Новая стабильная часть.");
        assert_eq!(stable.source_sample_count, 32_000);
    }

    #[test]
    fn segmented_transcripts_join_without_damaging_punctuation_or_cjk() {
        assert_eq!(
            join_transcript_text("A completed phrase", "continues here."),
            "A completed phrase continues here."
        );
        assert_eq!(
            join_transcript_text("A completed phrase", ", with detail."),
            "A completed phrase, with detail."
        );
        assert_eq!(join_transcript_text("你好", "世界"), "你好世界");
    }

    #[test]
    fn context_prompt_is_bounded_to_recent_characters() {
        let source = format!("old {}", "x".repeat(400));
        let prompt = context_prompt(&source);
        assert_eq!(prompt.chars().count(), 240);
        assert!(prompt.chars().all(|character| character == 'x'));
    }

    fn transcript(
        text: &str,
        source_sample_count: usize,
        segments: Vec<EngineSegment>,
    ) -> EngineTranscript {
        EngineTranscript {
            text: text.to_owned(),
            language: "ru".to_owned(),
            source_language: Some("ru"),
            audio_duration_ms: source_sample_count as u64 / 16,
            source_sample_count,
            preprocessing_ms: 1,
            inference_ms: 1,
            segments,
        }
    }

    fn segment(text: &str, start: usize, end: usize) -> EngineSegment {
        EngineSegment {
            text: text.to_owned(),
            source_start_sample: start,
            source_end_sample: end,
        }
    }
}
