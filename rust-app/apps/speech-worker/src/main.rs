mod audio;
#[cfg(test)]
#[path = "../build_metadata.rs"]
mod build_metadata;
mod engine;
mod file_transcription;
mod history;
mod history_actor;
mod inference;
mod model_actor;
mod model_io;
mod parakeet;
mod speculation;
mod transcription;
mod transcription_mailbox;
mod vad;

use std::{
    env,
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use audio::{AudioRecorder, RecordedAudio, RecordingStop};
use engine::{DecodeControl, LocalEngine};
use history_actor::HistoryCommand;
use inference::InferenceHandle;
use model_actor::{EnsureMode, ModelCommand, catalog_summaries};
use rust_app_core::dictation_words::{WordReplacements, normalized_list, recognition_hint};
use rust_model_manager::{BuiltInCatalog, ModelCatalog, ModelInstaller};
use rust_protocol::{
    PROTOCOL_VERSION, SessionId, SpeechOutputMode, SpeechWorkerCommand, SpeechWorkerEvent,
    Transcript, TranscriptionLatency,
};
use speculation::SpeculationScheduler;
use transcription::TranscriptionCommand;

/// Whether this build can run a speculative pass without the final one paying
/// for it.
///
/// There is one inference actor. On a GPU a speculative pass over the
/// uncommitted tail finishes in a fraction of a second, so the final job that
/// queues behind it waits for almost nothing and the preview is free. On the
/// CPU build the same pass takes seconds, and the final job — the one whose
/// text actually gets typed — waits for every one of them: a dictation that
/// should have taken a hundred seconds took a hundred and ninety-five, and the
/// difference was entirely previews nobody read.
///
/// The CPU build always uses the bounded efficient profile. Accelerated
/// builds may opt into unlimited eligible previews.
const FAST_RELEASE_SUPPORTED: bool = cfg!(any(feature = "cuda", feature = "vulkan"));

/// Whether the user requested the fast-release profile and this build supports it.
const fn fast_release_enabled(requested: bool) -> bool {
    requested && FAST_RELEASE_SUPPORTED
}

/// The router owns every cloud-first request and every request for which the
/// local route is disabled. The second clause makes a freshly changed
/// cloud-only configuration safe even before the router actor has observed
/// its own copy of the provider list.
const fn use_routing_actor(local_model_enabled: bool, router_prefers_cloud: bool) -> bool {
    !local_model_enabled || router_prefers_cloud
}

fn main() -> Result<()> {
    rust_platform_windows::configure_safe_dll_search()?;
    if env::args().nth(1).as_deref() == Some(model_io::HELPER_ARG) {
        return model_io::run_helper();
    }
    // Asked by the release check, which otherwise has no way to find out what a
    // packaged worker speaks short of driving a whole handshake.
    if env::args().any(|argument| argument == "--build-id") {
        println!("{}", rust_protocol::BUILD_COMMIT);
        return Ok(());
    }
    if env::args().any(|argument| argument == "--protocol-version") {
        println!("{PROTOCOL_VERSION}");
        return Ok(());
    }
    engine::configure_native_logging();
    if env::args().nth(1).as_deref() == Some("--transcribe-wav") {
        return transcribe_wav_diagnostic();
    }
    if env::args().nth(1).as_deref() == Some("--transcribe-file") {
        return transcribe_file_diagnostic();
    }
    let protocol_smoke = env::args().any(|argument| argument == "--protocol-smoke");
    if protocol_smoke {
        require_smoke_opt_in("SAYFLEX_RUN_PROTOCOL_SMOKE")?;
    }

    let (event_sender, event_receiver) = mpsc::channel::<SpeechWorkerEvent>();
    thread::Builder::new()
        .name("speech-worker-json-output".to_owned())
        .spawn(move || {
            let stdout = io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            for event in event_receiver {
                if serde_json::to_writer(&mut writer, &event).is_err()
                    || writer.write_all(b"\n").is_err()
                    || writer.flush().is_err()
                {
                    break;
                }
            }
        })?;

    if let Err(error) = run(event_sender.clone(), protocol_smoke) {
        let _ = event_sender.send(SpeechWorkerEvent::Failed {
            session_id: None,
            code: "worker_fatal".to_owned(),
            message: format!("{error:#}"),
            retryable: false,
            attempts: Vec::new(),
        });
        return Err(error);
    }
    Ok(())
}

/// Refuses a test-only mode unless the caller asked for it explicitly.
///
/// These modes are reachable in a release build, so the opt-in is what keeps
/// them out of the ordinary application lifecycle.
fn require_smoke_opt_in(variable: &str) -> Result<()> {
    if env::var(variable).is_ok_and(|value| value == "1") {
        return Ok(());
    }
    anyhow::bail!("{variable}=1 is required for this diagnostic mode")
}

/// `--transcribe-file <audio or video> <model>`: the whole path of a file,
/// without the application.
fn transcribe_file_diagnostic() -> Result<()> {
    let mut arguments = env::args().skip(2);
    let media = arguments
        .next()
        .context("--transcribe-file requires a media file")?;
    let model = arguments
        .next()
        .context("--transcribe-file requires a model path")?;
    let (events, results) = mpsc::channel();
    let store = env::temp_dir().join(format!("sayflex-diagnostic-{}.json", std::process::id()));
    let history = history_actor::start(store, events.clone())?;
    let inference = InferenceHandle::start(events.clone(), history.commands())?;
    inference.load_model("diagnostic".into(), model.into(), false);
    let files = file_transcription::FileTranscriber::new(events, history.commands(), inference);
    files.start(rust_protocol::RequestId::new(), media.into());
    for event in results {
        println!("{}", serde_json::to_string(&event)?);
        if matches!(
            event,
            SpeechWorkerEvent::FileTranscribed { .. }
                | SpeechWorkerEvent::FileTranscriptionFailed { .. }
        ) {
            break;
        }
    }
    Ok(())
}

fn transcribe_wav_diagnostic() -> Result<()> {
    let mut arguments = env::args().skip(2);
    let wav_path = arguments
        .next()
        .context("--transcribe-wav requires a WAV path")?;
    let model_path = arguments
        .next()
        .context("--transcribe-wav requires a model path")?;
    let output_mode = match arguments.next().as_deref() {
        None | Some("--original-language") => SpeechOutputMode::OriginalLanguage,
        Some("--translate-to-english") => SpeechOutputMode::TranslateToEnglish,
        Some(argument) => {
            anyhow::bail!(
                "unsupported --transcribe-wav output mode {argument}; use \
                 --original-language or --translate-to-english"
            );
        }
    };
    let vocabulary =
        arguments.find_map(|argument| argument.strip_prefix("--words=").map(str::to_owned));
    let mut reader = hound::WavReader::open(&wav_path)?;
    let specification = reader.spec();
    let channels = usize::from(specification.channels.max(1));
    let interleaved = match specification.sample_format {
        hound::SampleFormat::Int => reader
            .samples::<i16>()
            .map(|sample| sample.map(|sample| f32::from(sample) / f32::from(i16::MAX)))
            .collect::<std::result::Result<Vec<_>, _>>()?,
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<std::result::Result<Vec<_>, _>>()?,
    };
    let samples = interleaved
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect::<Vec<_>>();
    let duration_ms = samples.len() as u64 * 1000 / u64::from(specification.sample_rate.max(1));
    let recording = audio::RecordedAudio {
        session_id: SessionId::new(),
        source_start_sample: 0,
        source_total_samples: samples.len(),
        samples,
        sample_rate_hz: specification.sample_rate,
        duration_ms,
    };
    let mut engine = LocalEngine::new();
    engine.set_vocabulary(vocabulary);
    engine.prepare(Path::new(&model_path))?;
    let started = Instant::now();
    let result = engine.transcribe(&recording, output_mode, DecodeControl::default())?;
    let transcript = Transcript {
        session_id: recording.session_id,
        text: result.text,
        language: result.language,
        audio_duration_ms: result.audio_duration_ms,
        processing_duration_ms: result.inference_ms,
        provider: None,
        latency: TranscriptionLatency {
            preprocessing_ms: result.preprocessing_ms,
            inference_ms: result.inference_ms,
            after_release_ms: elapsed_ms(started),
            ..Default::default()
        },
    };
    println!("{}", serde_json::to_string(&transcript)?);
    Ok(())
}

/// Runs the worker.
///
/// `protocol_smoke` keeps everything that speaks the protocol and leaves out
/// everything that needs hardware: no microphone is opened and no model is
/// loaded. It exists so a test can start this exact binary and check the
/// handshake, the version and the shape of the replies — the contract the
/// desktop depends on — on a machine with no sound card and no gigabytes to
/// download. Recording commands answer with a failure rather than pretending.
pub(crate) enum WorkerInput {
    CommandLine(io::Result<String>),
    EndOfInput,
    CaptureFinished {
        recording: RecordedAudio,
        reason: RecordingStop,
    },
}

fn run(events: Sender<SpeechWorkerEvent>, protocol_smoke: bool) -> Result<()> {
    let catalog = BuiltInCatalog::load()?;
    let data_root = application_data_root();
    if protocol_smoke {
        let installer = ModelInstaller::new(data_root.join("models"));
        return run_protocol_smoke(&events, &catalog, &installer);
    }
    let history_actor = history_actor::start(data_root.join("history.json"), events.clone())?;
    let history = history_actor.commands();
    let (worker_inputs, inputs) = mpsc::channel();
    let mut recorder = AudioRecorder::new(events.clone(), worker_inputs.clone());
    thread::Builder::new()
        .name("speech-command-input".to_owned())
        .spawn(move || {
            for line in BufReader::new(io::stdin().lock()).lines() {
                let read_failed = line.is_err();
                if worker_inputs.send(WorkerInput::CommandLine(line)).is_err() || read_failed {
                    return;
                }
            }
            let _ = worker_inputs.send(WorkerInput::EndOfInput);
        })?;
    let inference = InferenceHandle::start(events.clone(), history.clone())?;
    let models = model_actor::start(
        catalog.clone(),
        data_root.join("models"),
        events.clone(),
        inference.clone(),
    )?;
    let speculation = SpeculationScheduler::start(recorder.snapshot_source(), inference.clone())?;
    let transcription = transcription::start(
        data_root.join("credentials.dat"),
        events.clone(),
        history.clone(),
        inference.clone(),
    )?;
    let files = file_transcription::FileTranscriber::new(
        events.clone(),
        history.clone(),
        inference.clone(),
    );
    let mut output_mode = SpeechOutputMode::OriginalLanguage;
    let mut fast_release_previews = fast_release_enabled(true);
    let mut selected_model_id = catalog.default_model.clone();
    let mut local_model_enabled = true;
    let mut capturing_session = None;

    for input in inputs {
        let line = match input {
            WorkerInput::CommandLine(line) => line?,
            WorkerInput::EndOfInput => break,
            WorkerInput::CaptureFinished { recording, reason } => {
                let session_id = recording.session_id;
                if capturing_session != Some(session_id) {
                    continue;
                }
                capturing_session = None;
                speculation.stop(session_id);
                if recording.samples.is_empty() {
                    inference.cancel_session(session_id);
                    let _ = events.send(SpeechWorkerEvent::Failed {
                        session_id: Some(session_id),
                        code: "microphone_stream".to_owned(),
                        message: "The microphone stopped before any audio was captured.".to_owned(),
                        retryable: true,
                        attempts: Vec::new(),
                    });
                    inference.complete_cancelled_session(session_id);
                    continue;
                }
                let notice = match reason {
                    RecordingStop::Limit => SpeechWorkerEvent::RecordingLimitReached { session_id },
                    RecordingStop::Interrupted => {
                        SpeechWorkerEvent::RecordingInterrupted { session_id }
                    }
                };
                let _ = events.send(notice);
                let _ = events.send(SpeechWorkerEvent::Processing { session_id });
                finalize_recording(
                    recording,
                    output_mode,
                    local_model_enabled,
                    &inference,
                    &transcription,
                    0,
                    Instant::now(),
                );
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let command = match serde_json::from_str::<SpeechWorkerCommand>(&line) {
            Ok(command) => command,
            Err(error) => {
                let _ = events.send(SpeechWorkerEvent::Failed {
                    session_id: None,
                    code: "invalid_command".to_owned(),
                    message: error.to_string(),
                    retryable: false,
                    attempts: Vec::new(),
                });
                continue;
            }
        };

        match command {
            SpeechWorkerCommand::Initialize {
                selected_model_id: requested,
                output_mode: requested_output_mode,
                dictation_language: requested_dictation_language,
                history_enabled,
                fast_release_previews: requested_fast_release_previews,
                prepare_local_model,
            } => {
                let _ = history.send(HistoryCommand::SetEnabled {
                    enabled: history_enabled,
                });
                output_mode = requested_output_mode;
                inference.set_language(requested_dictation_language);
                transcription.send(TranscriptionCommand::SetLanguage(
                    requested_dictation_language,
                ));
                fast_release_previews = fast_release_enabled(requested_fast_release_previews);
                selected_model_id = if catalog.find(&requested).is_some() {
                    requested
                } else {
                    catalog.default_model.clone()
                };
                local_model_enabled = prepare_local_model;
                models.cancel();
                let _ = events.send(SpeechWorkerEvent::Ready {
                    protocol_version: PROTOCOL_VERSION,
                    selected_model_id: selected_model_id.clone(),
                    models: catalog_summaries(&catalog, &selected_model_id),
                });
                if !local_model_enabled {
                    models.send(ModelCommand::Deactivate);
                }
                models.send(ModelCommand::Inventory {
                    selected_model_id: selected_model_id.clone(),
                });
                if local_model_enabled {
                    models.send(ModelCommand::Ensure {
                        catalog_id: selected_model_id.clone(),
                        mode: EnsureMode::Prepare {
                            announce_selection: false,
                        },
                    });
                }
            }
            SpeechWorkerCommand::Begin {
                session_id,
                started_unix_ms: _,
            } => {
                let result = if capturing_session.is_none() {
                    recorder.begin(session_id)
                } else {
                    Err(anyhow::anyhow!(audio::RECORDING_IS_ACTIVE))
                };
                match result {
                    Ok(()) => {
                        capturing_session = Some(session_id);
                        if local_model_enabled {
                            inference.prepare_if_needed();
                        }
                        inference.begin_session(session_id);
                        if !use_routing_actor(local_model_enabled, transcription.prefers_cloud()) {
                            speculation.begin(
                                session_id,
                                output_mode,
                                fast_release_previews && !inference.model_runs_on_processor(),
                            );
                        }
                        let _ = events.send(SpeechWorkerEvent::Listening { session_id });
                    }
                    Err(error) => {
                        // The event carries only the outermost message; the
                        // Windows error behind it belongs in the log.
                        eprintln!("could not begin recording: {error:#}");
                        let message = error.to_string();
                        let code = if message == audio::RECORDING_IS_ACTIVE {
                            "recording_busy"
                        } else {
                            "recording_begin"
                        };
                        let _ = events.send(SpeechWorkerEvent::Failed {
                            session_id: Some(session_id),
                            code: code.to_owned(),
                            message,
                            retryable: true,
                            attempts: Vec::new(),
                        });
                    }
                }
            }
            SpeechWorkerCommand::End { session_id } => {
                if capturing_session != Some(session_id) {
                    // Automatic completion or cancellation already owns this capture.
                    continue;
                }
                speculation.stop(session_id);
                let release_started = Instant::now();
                match recorder.end(session_id) {
                    Ok(Some(recording)) => {
                        capturing_session = None;
                        let _ = events.send(SpeechWorkerEvent::Processing { session_id });
                        finalize_recording(
                            recording,
                            output_mode,
                            local_model_enabled,
                            &inference,
                            &transcription,
                            elapsed_ms(release_started),
                            release_started,
                        );
                    }
                    // The audio thread already queued this recording for automatic finalization.
                    Ok(None) => {}
                    Err(error) => {
                        capturing_session = None;
                        inference.cancel_session(session_id);
                        let _ = events.send(SpeechWorkerEvent::Failed {
                            session_id: Some(session_id),
                            code: "recording_end".to_owned(),
                            message: error.to_string(),
                            retryable: true,
                            attempts: Vec::new(),
                        });
                        inference.complete_cancelled_session(session_id);
                    }
                }
            }
            SpeechWorkerCommand::Cancel { session_id } => {
                speculation.stop(session_id);
                inference.cancel_session(session_id);
                // A walk already under way stops between providers, and a
                // late answer is not delivered into a window the user has
                // moved on from.
                transcription.cancel(session_id);
                if capturing_session == Some(session_id) {
                    capturing_session = None;
                    recorder.cancel(session_id);
                    let _ = events.send(SpeechWorkerEvent::Cancelled { session_id });
                    // No finalization job exists for a capture still owned by this loop.
                    inference.complete_cancelled_session(session_id);
                }
            }
            SpeechWorkerCommand::UnloadLocalModel => {
                if inference.has_active_work() {
                    let _ = events.send(SpeechWorkerEvent::Failed {
                        session_id: None,
                        code: "model_busy".to_owned(),
                        message:
                            "Finish the active transcription before releasing its local model."
                                .to_owned(),
                        retryable: true,
                        attempts: Vec::new(),
                    });
                } else {
                    inference.unload_model_for_memory();
                }
            }
            SpeechWorkerCommand::EnsureModel { catalog_id } => {
                let mode = if local_model_enabled && catalog_id == selected_model_id {
                    EnsureMode::Prepare {
                        announce_selection: false,
                    }
                } else {
                    EnsureMode::DownloadOnly
                };
                models.send(ModelCommand::Ensure { catalog_id, mode });
            }
            SpeechWorkerCommand::CancelModelInstall => models.cancel(),
            SpeechWorkerCommand::SetTranscriptionProviders { providers } => {
                let enable_local = providers
                    .iter()
                    .any(|provider| provider.id == "local" && provider.enabled);
                if enable_local != local_model_enabled {
                    local_model_enabled = enable_local;
                    if enable_local {
                        models.send(ModelCommand::Ensure {
                            catalog_id: selected_model_id.clone(),
                            mode: EnsureMode::Prepare {
                                announce_selection: false,
                            },
                        });
                    } else {
                        models.deactivate();
                    }
                }
                transcription.send(TranscriptionCommand::SetProviders(providers));
            }
            SpeechWorkerCommand::SetProviderCredential {
                operation_id,
                provider_id,
                secret,
            } => {
                transcription.send(TranscriptionCommand::SetCredential {
                    operation_id,
                    provider_id,
                    secret,
                });
            }
            SpeechWorkerCommand::GetTranscriptionProviders => {
                transcription.send(TranscriptionCommand::ReportStatus);
            }
            SpeechWorkerCommand::SelectModel { catalog_id } => {
                if catalog.find(&catalog_id).is_none() {
                    let _ = events.send(SpeechWorkerEvent::Failed {
                        session_id: None,
                        code: "model_select".to_owned(),
                        message: format!("unknown model: {catalog_id}"),
                        retryable: false,
                        attempts: Vec::new(),
                    });
                    continue;
                }
                // Choosing another model abandons an installation that is
                // still running for the previous one.
                models.cancel();
                selected_model_id.clone_from(&catalog_id);
                if local_model_enabled {
                    models.send(ModelCommand::Ensure {
                        catalog_id,
                        mode: EnsureMode::Prepare {
                            announce_selection: true,
                        },
                    });
                } else {
                    models.send(ModelCommand::Inventory {
                        selected_model_id: catalog_id,
                    });
                }
            }
            SpeechWorkerCommand::RemoveModel { catalog_id } => {
                if local_model_enabled && catalog_id == selected_model_id {
                    let _ = events.send(SpeechWorkerEvent::Failed {
                        session_id: None,
                        code: "model_in_use".to_owned(),
                        message: "Switch off the local speech provider before removing its selected model."
                            .to_owned(),
                        retryable: true,
                        attempts: Vec::new(),
                    });
                } else {
                    models.remove(catalog_id);
                }
            }
            SpeechWorkerCommand::SetOutputMode {
                output_mode: requested,
            } => {
                output_mode = requested;
            }
            SpeechWorkerCommand::SetDictationLanguage { language } => {
                inference.set_language(language);
                transcription.send(TranscriptionCommand::SetLanguage(language));
            }
            SpeechWorkerCommand::SetFastReleasePreviews { enabled } => {
                fast_release_previews = fast_release_enabled(enabled);
            }
            SpeechWorkerCommand::SetDictationWords { words } => {
                let words = normalized_list(&words);
                let hint = recognition_hint(&words);
                inference.set_vocabulary(hint.clone());
                transcription.send(TranscriptionCommand::SetVocabulary(hint));
                let _ = history.send(HistoryCommand::SetReplacements(WordReplacements::new(
                    &words,
                )));
            }
            SpeechWorkerCommand::TranscribeFile { request_id, path } => {
                files.start(request_id, path.into());
            }
            SpeechWorkerCommand::CancelFileTranscription { request_id } => {
                files.cancel(request_id);
            }
            SpeechWorkerCommand::SetFillerCleanup { level } => {
                let _ = history.send(HistoryCommand::SetFillerCleanup(level));
            }
            SpeechWorkerCommand::GetHistory { limit } => {
                let _ = history.send(HistoryCommand::Latest { limit });
            }
            SpeechWorkerCommand::SetHistoryEnabled { enabled } => {
                let _ = history.send(HistoryCommand::SetEnabled { enabled });
            }
            SpeechWorkerCommand::ClearHistory => {
                let _ = history.send(HistoryCommand::Clear);
            }
            SpeechWorkerCommand::Shutdown => break,
        }
    }

    files.shutdown();
    models.shutdown();
    transcription.send(TranscriptionCommand::Shutdown);
    speculation.shutdown();
    inference.shutdown();
    history_actor.shutdown_and_join()?;
    Ok(())
}

fn finalize_recording(
    recording: RecordedAudio,
    output_mode: SpeechOutputMode,
    local_model_enabled: bool,
    inference: &InferenceHandle,
    transcription: &transcription::TranscriptionActor,
    audio_finalize_ms: u64,
    release_started: Instant,
) {
    if use_routing_actor(local_model_enabled, transcription.prefers_cloud()) {
        transcription.send(TranscriptionCommand::Finalize {
            recording: Box::new(recording),
            output_mode,
            audio_finalize_ms,
            release_started,
        });
    } else {
        inference.finalize(recording, output_mode, audio_finalize_ms, release_started);
    }
}

/// The command loop with nothing behind it but the catalogue.
fn run_protocol_smoke(
    events: &Sender<SpeechWorkerEvent>,
    catalog: &ModelCatalog,
    installer: &ModelInstaller,
) -> Result<()> {
    let stdin = io::stdin();
    for line in BufReader::new(stdin.lock()).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let command = match serde_json::from_str::<SpeechWorkerCommand>(&line) {
            Ok(command) => command,
            Err(error) => {
                let _ = events.send(SpeechWorkerEvent::Failed {
                    session_id: None,
                    code: "invalid_command".to_owned(),
                    message: error.to_string(),
                    retryable: false,
                    attempts: Vec::new(),
                });
                continue;
            }
        };
        match command {
            SpeechWorkerCommand::Initialize {
                selected_model_id, ..
            } => {
                let selected_model_id = if catalog.find(&selected_model_id).is_some() {
                    selected_model_id
                } else {
                    catalog.default_model.clone()
                };
                let mut models = catalog_summaries(catalog, &selected_model_id);
                for (summary, model) in models.iter_mut().zip(&catalog.models) {
                    summary.installed = installer.is_installed(model).unwrap_or(false);
                }
                let _ = events.send(SpeechWorkerEvent::Ready {
                    protocol_version: PROTOCOL_VERSION,
                    selected_model_id,
                    models,
                });
            }
            SpeechWorkerCommand::Begin { session_id, .. }
            | SpeechWorkerCommand::End { session_id }
            | SpeechWorkerCommand::Cancel { session_id } => {
                let _ = events.send(SpeechWorkerEvent::Failed {
                    session_id: Some(session_id),
                    code: "protocol_smoke".to_owned(),
                    message: "this diagnostic mode records nothing".to_owned(),
                    retryable: false,
                    attempts: Vec::new(),
                });
            }
            SpeechWorkerCommand::GetHistory { .. } => {
                let _ = events.send(SpeechWorkerEvent::History {
                    entries: Vec::new(),
                });
            }
            SpeechWorkerCommand::Shutdown => break,
            _ => {}
        }
    }
    Ok(())
}

fn application_data_root() -> PathBuf {
    rust_app_core::product::data_root()
}

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod speculation_policy_tests {
    use super::{FAST_RELEASE_SUPPORTED, fast_release_enabled, use_routing_actor};

    #[test]
    fn fast_release_requires_the_preference_and_a_supported_build() {
        assert!(!fast_release_enabled(false));
        assert_eq!(
            fast_release_enabled(true),
            FAST_RELEASE_SUPPORTED,
            "only GPU worker builds can use the fast-release profile"
        );
    }

    #[test]
    fn cpu_build_uses_the_efficient_profile_even_if_fast_release_is_requested() {
        if cfg!(not(any(feature = "cuda", feature = "vulkan"))) {
            assert!(!fast_release_enabled(true));
        }
    }

    #[test]
    fn cloud_only_never_takes_the_local_path_during_a_provider_update() {
        assert!(use_routing_actor(false, false));
        assert!(use_routing_actor(false, true));
        assert!(!use_routing_actor(true, false));
        assert!(use_routing_actor(true, true));
    }
}
