use std::{
    ffi::{CStr, c_char, c_void},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result, bail};
use rust_protocol::SpeechOutputMode;
use whisper_rs::{
    FullParams, GGMLLogLevel, SamplingStrategy, WhisperContext, WhisperContextParameters,
    WhisperState, get_lang_id, get_lang_str,
};

use whisper_rs::whisper_rs_sys::{ggml_log_level, whisper_context, whisper_state};

use crate::{
    audio::{MIN_AUDIO_MS, RecordedAudio, resample_bandlimited},
    inference::InferenceHandle,
    parakeet::ParakeetModel,
    transcription_mailbox::SessionPublicationGuard,
    vad::{self, NoSpeech, SpeechGate},
};

#[cfg(all(feature = "cuda", feature = "vulkan"))]
compile_error!("the speech worker must be built for exactly one GPU backend");

const WHISPER_SAMPLE_RATE: u32 = 16_000;
const WARMUP_SAMPLES: usize = WHISPER_SAMPLE_RATE as usize;
// Two complete Whisper windows. Keep the existing behavior for short recordings.
const LONG_DICTATION_SAMPLES: usize = 60 * WHISPER_SAMPLE_RATE as usize;

pub(crate) fn configure_native_logging() {
    // The callback has static lifetime, passes no user data, and ignores write failures.
    unsafe { whisper_rs::set_log_callback(Some(native_log), std::ptr::null_mut()) };
}

unsafe extern "C" fn native_log(level: ggml_log_level, message: *const c_char, _: *mut c_void) {
    if !matches!(
        GGMLLogLevel::from(level),
        GGMLLogLevel::Warn | GGMLLogLevel::Error
    ) || message.is_null()
    {
        return;
    }
    // Whisper supplies a NUL-terminated message valid for this callback.
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let _ = io::stderr().lock().write_all(message.as_bytes());
}

#[derive(Debug, Clone)]
pub struct PreparedModel {
    pub load_duration_ms: u64,
    pub warmup_duration_ms: u64,
    pub backend: &'static str,
}

#[derive(Debug, Clone)]
pub struct EngineTranscript {
    pub text: String,
    pub language: String,
    pub source_language: Option<&'static str>,
    pub audio_duration_ms: u64,
    pub source_sample_count: usize,
    pub preprocessing_ms: u64,
    pub inference_ms: u64,
    pub segments: Vec<EngineSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSegment {
    pub text: String,
    pub source_start_sample: usize,
    pub source_end_sample: usize,
}

struct DecodedTranscript {
    text: String,
    language: String,
    source_language: Option<&'static str>,
    segments: Vec<DecodedSegment>,
}

#[derive(Clone, Copy)]
struct WhisperDecodePolicy {
    no_timestamps: bool,
    single_segment: bool,
    independent_windows: bool,
}

const fn whisper_decode_policy(
    single_segment: bool,
    sample_count: usize,
    output_mode: SpeechOutputMode,
) -> WhisperDecodePolicy {
    WhisperDecodePolicy {
        // Only the warm-up probe is intentionally a timestamp-free single
        // segment. Real transcripts need segment boundaries so speculative
        // work can become a reusable stable prefix.
        no_timestamps: single_segment,
        single_segment,
        // Also for the tail after a reused beginning. It lost this protection
        // before, because it always carries that beginning as its prompt.
        independent_windows: !single_segment
            && sample_count >= LONG_DICTATION_SAMPLES
            && matches!(output_mode, SpeechOutputMode::OriginalLanguage),
    }
}

struct DecodedSegment {
    text: String,
    start_timestamp_cs: i64,
    end_timestamp_cs: i64,
}

#[derive(Clone)]
pub(crate) enum DecodeAbort {
    Preview {
        current: Arc<AtomicU64>,
        expected: u64,
    },
    Final {
        publication: SessionPublicationGuard,
        stopping: Arc<AtomicBool>,
    },
    /// A passage of a file. A dictation always comes first.
    File {
        cancelled: Arc<AtomicBool>,
        dictation: InferenceHandle,
        /// Stays set: the dictation may be over before the pass has stopped.
        interrupted: Arc<AtomicBool>,
    },
}

impl DecodeAbort {
    pub(crate) fn was_cancelled(&self) -> bool {
        match self {
            Self::Preview { current, expected } => current.load(Ordering::Acquire) != *expected,
            Self::Final {
                publication,
                stopping,
            } => stopping.load(Ordering::Acquire) || publication.is_cancelled(),
            Self::File {
                cancelled,
                dictation,
                interrupted,
            } => {
                if cancelled.load(Ordering::Acquire)
                    || dictation.is_stopping()
                    || dictation.dictation_is_active()
                {
                    interrupted.store(true, Ordering::Release);
                }
                interrupted.load(Ordering::Acquire)
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct DecodeControl<'a> {
    pub(crate) abort: Option<DecodeAbort>,
    /// Wins over the language of the user's dictations.
    pub(crate) language: Option<&'a str>,
    pub(crate) progress: Option<&'a mut dyn FnMut()>,
}

impl<'a> DecodeControl<'a> {
    pub(crate) fn final_pass(abort: DecodeAbort, progress: &'a mut dyn FnMut()) -> Self {
        Self {
            abort: Some(abort),
            language: None,
            progress: Some(progress),
        }
    }
}

/// The local speech model in use: Whisper, or Parakeet when its file is loaded.
pub struct LocalEngine {
    loaded_path: Option<PathBuf>,
    parakeet: Option<ParakeetModel>,
    context: Option<WhisperContext>,
    state: Option<WhisperState>,
    direct_translation_supported: bool,
    language: Option<String>,
    vocabulary: Option<String>,
    /// Languages of this Windows user, most preferred first. "Auto" chooses
    /// among these instead of all 99 Whisper languages.
    user_languages: Vec<(String, i32)>,
    speech_gate: Option<SpeechGate>,
    speech_gate_attempted: bool,
}

impl LocalEngine {
    pub fn new() -> Self {
        Self {
            loaded_path: None,
            parakeet: None,
            context: None,
            state: None,
            language: None,
            vocabulary: None,
            direct_translation_supported: false,
            user_languages: ranked_language_candidates(
                &rust_platform_windows::user_language_codes(),
            ),
            speech_gate: None,
            speech_gate_attempted: false,
        }
    }

    /// Loads the voice activity model once. Without it, the no-speech rule
    /// after decoding still applies.
    fn ensure_speech_gate(&mut self) {
        if self.speech_gate_attempted {
            return;
        }
        self.speech_gate_attempted = true;
        self.speech_gate = SpeechGate::load_bundled();
    }

    /// Spellings to expect, kept across model reloads like the language.
    pub fn set_vocabulary(&mut self, vocabulary: Option<String>) {
        self.vocabulary = vocabulary;
    }

    pub fn set_language(&mut self, language: Option<&str>) {
        self.language = language.map(whisper_language_code).map(str::to_owned);
    }

    /// Releases native model/backend allocations while preserving user
    /// configuration that must be reapplied to the next runtime instance.
    pub fn release_runtime(&mut self) {
        // WhisperState borrows model-owned native data conceptually, so release
        // it before the context. This is also the peak-memory boundary used by
        // model replacement: no second context is allocated while one is live.
        self.state = None;
        self.context = None;
        self.parakeet = None;
        self.loaded_path = None;
        self.direct_translation_supported = false;
    }

    #[cfg(test)]
    fn configured_language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    /// Loads the model and performs one silent pass. Once this returns, a user gesture never
    /// pays model I/O, CUDA context creation, or first-kernel initialization.
    pub fn prepare(&mut self, model_path: &Path) -> Result<PreparedModel> {
        if self.loaded_path.as_deref() == Some(model_path)
            && (self.parakeet.is_some() || self.context.is_some() && self.state.is_some())
        {
            return Ok(PreparedModel {
                load_duration_ms: 0,
                warmup_duration_ms: 0,
                backend: backend_name(),
            });
        }

        self.release_runtime();

        if ParakeetModel::owns(model_path) {
            return self.prepare_parakeet(model_path);
        }
        let load_started = Instant::now();
        let model = model_path
            .to_str()
            .context("model path is not valid Unicode")?;
        let mut parameters = WhisperContextParameters::default();
        parameters
            .use_gpu(cfg!(any(feature = "cuda", feature = "vulkan")))
            .flash_attn(cfg!(feature = "cuda"));
        let context = WhisperContext::new_with_params(model, parameters)
            .context("could not load the Whisper model")?;
        let model_type = context
            .model_type_readable_str_lossy()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let direct_translation_supported = supports_direct_translation(
            &model_type,
            context.model_n_text_layer(),
            context.model_n_text_state(),
        );
        let state = context
            .create_state()
            .context("could not create reusable Whisper inference state")?;
        let load_duration_ms = elapsed_ms(load_started);

        self.context = Some(context);
        self.state = Some(state);
        self.loaded_path = Some(model_path.to_owned());
        self.direct_translation_supported = direct_translation_supported;
        self.ensure_speech_gate();

        // The silent pass proves that a GPU has compatible kernels. A CPU has
        // nothing to prove, and the pass cost seconds at every start there.
        if backend_name() == "cpu" {
            return Ok(PreparedModel {
                load_duration_ms,
                warmup_duration_ms: 0,
                backend: backend_name(),
            });
        }
        let warmup_started = Instant::now();
        let silence = vec![0.0_f32; WARMUP_SAMPLES];
        // Model loading alone does not prove that the selected GPU contains
        // compatible kernels. A full silent pass is the backend capability
        // probe; no-speech is a valid result, while a compute error is not.
        if let Err(error) = self.run_whisper(
            &silence,
            SpeechOutputMode::OriginalLanguage,
            true,
            None,
            None,
            DecodeControl::default(),
        ) {
            self.release_runtime();
            return Err(error).context("speech backend warm-up probe failed");
        }

        Ok(PreparedModel {
            load_duration_ms,
            warmup_duration_ms: elapsed_ms(warmup_started),
            backend: backend_name(),
        })
    }

    fn prepare_parakeet(&mut self, model_path: &Path) -> Result<PreparedModel> {
        let load_started = Instant::now();
        let mut model = ParakeetModel::load(model_path)?;
        let load_duration_ms = elapsed_ms(load_started);
        // Shows before the first dictation whether the four files work together.
        let warmup_started = Instant::now();
        model
            .transcribe(&vec![0.0; WARMUP_SAMPLES], DecodeControl::default())
            .context("the Parakeet model did not pass its first run")?;
        self.parakeet = Some(model);
        self.loaded_path = Some(model_path.to_owned());
        self.ensure_speech_gate();
        Ok(PreparedModel {
            load_duration_ms,
            warmup_duration_ms: elapsed_ms(warmup_started),
            // The desktop compares this with the program it has started. The
            // model itself runs on the processor in each of them.
            backend: backend_name(),
        })
    }

    pub(crate) fn transcribe(
        &mut self,
        recording: &RecordedAudio,
        output_mode: SpeechOutputMode,
        control: DecodeControl<'_>,
    ) -> Result<EngineTranscript> {
        self.transcribe_with_prompt(recording, output_mode, None, None, control)
    }

    pub(crate) fn transcribe_with_prompt(
        &mut self,
        recording: &RecordedAudio,
        output_mode: SpeechOutputMode,
        initial_prompt: Option<&str>,
        source_language_hint: Option<&str>,
        control: DecodeControl<'_>,
    ) -> Result<EngineTranscript> {
        if recording.segment_duration_ms() < MIN_AUDIO_MS || recording.samples.is_empty() {
            bail!("recording is too short");
        }
        if recording
            .source_start_sample
            .saturating_add(recording.samples.len())
            != recording.source_total_samples
        {
            bail!("recording segment does not match its absolute source range");
        }
        if self.state.is_none() && self.parakeet.is_none() {
            bail!("the speech model is not prepared");
        }
        if output_mode == SpeechOutputMode::TranslateToEnglish && !self.direct_translation_supported
        {
            bail!(
                "the selected speech model is optimized for transcription and does not \
                 support reliable speech translation"
            );
        }

        let preprocessing_started = Instant::now();
        let audio = resample_bandlimited(
            &recording.samples,
            recording.sample_rate_hz,
            WHISPER_SAMPLE_RATE,
        );
        let preprocessing_ms = elapsed_ms(preprocessing_started);
        let inference_started = Instant::now();
        let decode_end = if let Some(gate) = self.speech_gate.as_mut() {
            match gate.speech_extent(&audio) {
                Ok(speech) if speech.duration_ms < vad::MIN_SPEECH_MS => {
                    return Err(NoSpeech.into());
                }
                Ok(speech) => speech.padded_end(&audio),
                // A detector failure must not lose a dictation: decode anyway.
                Err(error) => {
                    eprintln!("voice activity detection failed: {error:#}");
                    audio.len()
                }
            }
        } else {
            audio.len()
        };
        let audio = &audio[..decode_end];
        let decoded = if self.parakeet.is_some() {
            self.run_parakeet(audio, control)?
        } else {
            self.run_whisper(
                audio,
                output_mode,
                false,
                initial_prompt,
                source_language_hint,
                control,
            )?
        };
        let segments = decoded
            .segments
            .into_iter()
            .map(|segment| EngineSegment {
                text: segment.text,
                source_start_sample: source_sample_at_timestamp(
                    recording,
                    segment.start_timestamp_cs,
                ),
                source_end_sample: source_sample_at_timestamp(recording, segment.end_timestamp_cs),
            })
            .collect();

        Ok(EngineTranscript {
            text: decoded.text,
            language: decoded.language,
            source_language: decoded.source_language,
            audio_duration_ms: recording.duration_ms,
            source_sample_count: recording.source_total_samples,
            preprocessing_ms,
            inference_ms: elapsed_ms(inference_started),
            segments,
        })
    }

    /// Parakeet takes neither a language nor a prompt: it hears which of its
    /// languages is spoken, but does not name it.
    fn run_parakeet(
        &mut self,
        audio: &[f32],
        control: DecodeControl<'_>,
    ) -> Result<DecodedTranscript> {
        let language = match control.language {
            Some(_) => None,
            None => self.language.clone(),
        };
        let segments = self
            .parakeet
            .as_mut()
            .context("the Parakeet model is not prepared")?
            .transcribe(audio, control)?
            .into_iter()
            .map(|phrase| DecodedSegment {
                text: phrase.text,
                start_timestamp_cs: phrase.start_cs,
                end_timestamp_cs: phrase.end_cs,
            })
            .collect::<Vec<_>>();
        if segments.is_empty() {
            return Err(NoSpeech.into());
        }
        Ok(DecodedTranscript {
            text: segments
                .iter()
                .map(|segment| segment.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            language: language.unwrap_or_else(|| "und".to_owned()),
            source_language: None,
            segments,
        })
    }

    fn run_whisper(
        &mut self,
        audio: &[f32],
        output_mode: SpeechOutputMode,
        single_segment: bool,
        initial_prompt: Option<&str>,
        source_language_hint: Option<&str>,
        control: DecodeControl<'_>,
    ) -> Result<DecodedTranscript> {
        let language = match control
            .language
            .map(str::to_owned)
            .or_else(|| self.language.clone())
            .or_else(|| source_language_hint.map(str::to_owned))
        {
            Some(language) => Some(language),
            None if single_segment => None,
            None => self.likely_user_language(audio)?,
        };
        let end_of_text = self
            .context
            .as_ref()
            .context("Whisper model is not prepared")?
            .token_eot();
        let state = self
            .state
            .as_mut()
            .context("Whisper inference state is not prepared")?;
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        let decode_policy = whisper_decode_policy(single_segment, audio.len(), output_mode);
        params.set_n_threads(inference_threads());
        params.set_language(language.as_deref());
        params.set_translate(output_mode == SpeechOutputMode::TranslateToEnglish);
        params.set_no_context(true);
        if decode_policy.independent_windows {
            // no_context clears previous calls, but whisper.cpp still feeds its own text
            // into later windows of this call. Repeated predictions can replace new speech.
            params.set_n_max_text_ctx(0);
        }
        // The warm-up probe decodes silence, and independent windows read no
        // prompt at all. Everything else sees the taught names first and the
        // words just before this audio last, where they weigh the most.
        let vocabulary = self.vocabulary.as_deref().filter(|_| !single_segment);
        let prompt = [vocabulary, initial_prompt]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !prompt.is_empty() {
            params.set_initial_prompt(&prompt);
        }
        params.set_no_timestamps(decode_policy.no_timestamps);
        params.set_single_segment(decode_policy.single_segment);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_special(false);
        params.set_print_timestamps(false);

        if let Some(abort) = control.abort.as_ref() {
            // whisper_full() is synchronous. The stack reference remains valid for the complete
            // native call and avoids the allocation leak in whisper-rs 0.16's closure wrapper.
            unsafe {
                params.set_abort_callback(Some(abort_callback));
                params.set_abort_callback_user_data(
                    std::ptr::from_ref(abort).cast_mut().cast::<c_void>(),
                );
            }
        }

        let mut progress = control
            .progress
            .map(|notify| NativeProgress { notify, percent: 0 });
        if let Some(progress) = progress.as_mut() {
            // Like the abort callback, this only borrows a stack value for full().
            unsafe {
                params.set_progress_callback(Some(progress_callback));
                params
                    .set_progress_callback_user_data(std::ptr::from_mut(progress).cast::<c_void>());
            }
        }

        state
            .full(params, audio)
            .context("Whisper inference failed")?;

        let mut raw_text = String::new();
        let mut segments = Vec::new();
        for segment in state.as_iter() {
            if !single_segment {
                let text_tokens = (0..segment.n_tokens())
                    .filter_map(|index| segment.get_token(index))
                    .map(|token| token.token_data())
                    .filter(|data| data.id < end_of_text)
                    .map(|data| data.plog)
                    .collect::<Vec<_>>();
                let average_log_probability = if text_tokens.is_empty() {
                    f32::NEG_INFINITY
                } else {
                    text_tokens.iter().sum::<f32>() / text_tokens.len() as f32
                };
                if vad::is_silence_segment(segment.no_speech_probability(), average_log_probability)
                {
                    continue;
                }
            }
            let raw_segment = segment
                .to_str()
                .context("Whisper returned invalid transcript text")?;
            raw_text.push_str(raw_segment);
            let text = normalize_transcript(raw_segment);
            if !text.is_empty() {
                segments.push(DecodedSegment {
                    text,
                    start_timestamp_cs: segment.start_timestamp(),
                    end_timestamp_cs: segment.end_timestamp(),
                });
            }
        }
        let text = normalize_transcript(&raw_text);
        if text.is_empty() {
            return Err(NoSpeech.into());
        }
        let source_language = get_lang_str(state.full_lang_id_from_state());
        let language = if output_mode == SpeechOutputMode::TranslateToEnglish {
            "en"
        } else {
            source_language.unwrap_or("und")
        }
        .to_owned();
        Ok(DecodedTranscript {
            text,
            language,
            source_language,
            segments,
        })
    }
}

impl LocalEngine {
    /// With "Auto", the most likely of the user's own languages. One language
    /// needs no detection; several are compared with Whisper's language
    /// probabilities before decoding the first segment.
    fn likely_user_language(&mut self, audio: &[f32]) -> Result<Option<String>> {
        match self.user_languages.as_slice() {
            [] => Ok(None),
            [(only, _)] => Ok(Some(only.clone())),
            _ => {
                let state = self
                    .state
                    .as_mut()
                    .context("Whisper inference state is not prepared")?;
                let threads = inference_threads() as usize;
                state
                    .pcm_to_mel(audio, threads)
                    .context("could not prepare audio for language detection")?;
                let (_, probabilities) = state
                    .lang_detect(0, threads)
                    .context("Whisper language detection failed")?;
                Ok(choose_user_language(&self.user_languages, &probabilities))
            }
        }
    }
}

fn whisper_language_code(locale: &str) -> &str {
    match locale.split('-').next().unwrap_or(locale) {
        "nb" | "nn" => "no",
        "fil" => "tl",
        primary => primary,
    }
}

fn ranked_language_candidates(locales: &[String]) -> Vec<(String, i32)> {
    let mut candidates = Vec::new();
    for locale in locales {
        let code = whisper_language_code(locale);
        if let Some(id) = get_lang_id(code)
            && !candidates.iter().any(|(_, existing_id)| *existing_id == id)
        {
            candidates.push((code.to_owned(), id));
        }
    }
    candidates
}

fn choose_user_language(candidates: &[(String, i32)], probabilities: &[f32]) -> Option<String> {
    candidates
        .iter()
        .filter_map(|(code, id)| {
            let probability = *probabilities.get(usize::try_from(*id).ok()?)?;
            Some((code, probability))
        })
        // On a tie, the earlier (more preferred) language wins.
        .fold(None::<(&String, f32)>, |best, candidate| match best {
            Some(best) if best.1 >= candidate.1 => Some(best),
            _ => Some(candidate),
        })
        .map(|(code, _)| code.clone())
}

fn source_sample_at_timestamp(recording: &RecordedAudio, timestamp_cs: i64) -> usize {
    let timestamp_cs = u64::try_from(timestamp_cs.max(0)).unwrap_or(0);
    let local_sample = timestamp_cs
        .saturating_mul(u64::from(recording.sample_rate_hz))
        .checked_div(100)
        .unwrap_or(0);
    let local_sample = usize::try_from(local_sample)
        .unwrap_or(usize::MAX)
        .min(recording.samples.len());
    recording.source_start_sample.saturating_add(local_sample)
}

unsafe extern "C" fn abort_callback(user_data: *mut c_void) -> bool {
    if user_data.is_null() {
        return false;
    }
    unsafe { &*user_data.cast::<DecodeAbort>() }.was_cancelled()
}

struct NativeProgress<'a> {
    notify: &'a mut dyn FnMut(),
    percent: i32,
}

impl NativeProgress<'_> {
    fn observe(&mut self, percent: i32) {
        if percent > self.percent && percent <= 100 {
            self.percent = percent;
            (self.notify)();
        }
    }
}

unsafe extern "C" fn progress_callback(
    _: *mut whisper_context,
    _: *mut whisper_state,
    percent: i32,
    user_data: *mut c_void,
) {
    // Whisper calls this on the calling thread from its synchronous decode loop.
    unsafe { &mut *user_data.cast::<NativeProgress<'_>>() }.observe(percent);
}

pub(crate) fn inference_threads() -> i32 {
    let available = std::thread::available_parallelism().map_or(8, usize::from);
    #[cfg(windows)]
    let available = rust_platform_windows::current_process_affinity_count()
        .map_or(available, |allowed| allowed.min(available));
    available.min(12) as i32
}

const fn backend_name() -> &'static str {
    if cfg!(feature = "cuda") {
        "cuda"
    } else if cfg!(feature = "vulkan") {
        "vulkan"
    } else {
        "cpu"
    }
}

fn supports_direct_translation(model_type: &str, text_layers: i32, text_state: i32) -> bool {
    let explicitly_turbo = model_type.to_ascii_lowercase().contains("turbo");
    let structurally_turbo = text_layers == 4 && text_state >= 1_000;
    !explicitly_turbo && !structurally_turbo
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn normalize_transcript(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use rust_protocol::{SessionId, SpeechOutputMode};

    use super::{
        LONG_DICTATION_SAMPLES, LocalEngine, choose_user_language, inference_threads,
        normalize_transcript, ranked_language_candidates, source_sample_at_timestamp,
        supports_direct_translation, whisper_decode_policy,
    };

    #[test]
    fn a_native_pass_reports_only_increasing_valid_progress() {
        let mut milestones = 0;
        let mut notify = || milestones += 1;
        let mut pass = super::NativeProgress {
            notify: &mut notify,
            percent: 0,
        };
        for percent in [-1, 0, 20, 20, 15, 50, 101, 100, 100] {
            pass.observe(percent);
        }
        assert_eq!(milestones, 3);

        // A separate native pass starts at zero when a speculative tail
        // needs to be retried on the whole recording.
        let mut notify = || milestones += 1;
        let mut fallback = super::NativeProgress {
            notify: &mut notify,
            percent: 0,
        };
        fallback.observe(10);
        assert_eq!(milestones, 4);
    }

    #[test]
    fn a_preview_epoch_change_does_not_cancel_an_older_final_decode() {
        use crate::transcription_mailbox::SessionCancellationSet;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };

        let cancellations = SessionCancellationSet::default();
        let older = SessionId::new();
        let newer = SessionId::new();
        let preview_generation = Arc::new(AtomicU64::new(1));
        let preview = super::DecodeAbort::Preview {
            current: Arc::clone(&preview_generation),
            expected: 1,
        };
        let final_decode = super::DecodeAbort::Final {
            publication: cancellations.watcher(older),
            stopping: Arc::new(AtomicBool::new(false)),
        };

        preview_generation.store(2, Ordering::Release);
        cancellations.cancel(newer);
        assert!(preview.was_cancelled());
        assert!(!final_decode.was_cancelled());
        cancellations.cancel(older);
        assert!(final_decode.was_cancelled());
    }

    #[test]
    fn auto_language_normalizes_windows_aliases_and_keeps_preference_order() {
        let locales = ["nb", "en", "fil", "no", "tl"].map(str::to_owned);
        let candidates = ranked_language_candidates(&locales);
        let codes: Vec<_> = candidates.iter().map(|(code, _)| code.as_str()).collect();
        assert_eq!(codes, ["no", "en", "tl"]);
    }

    #[test]
    fn auto_language_picks_the_most_likely_of_the_users_languages() {
        let candidates = [("ru".to_owned(), 2), ("en".to_owned(), 0)];
        let mut probabilities = vec![0.0_f32; 100];
        probabilities[0] = 0.30; // en
        probabilities[2] = 0.55; // ru
        probabilities[4] = 0.90; // fr: not one of the user's languages
        assert_eq!(
            choose_user_language(&candidates, &probabilities).as_deref(),
            Some("ru")
        );
        probabilities[0] = 0.55;
        assert_eq!(
            choose_user_language(&candidates, &probabilities).as_deref(),
            Some("ru"),
            "a tie keeps the more preferred language"
        );
    }
    use crate::audio::RecordedAudio;

    #[test]
    fn transcript_whitespace_is_stable_for_insertion_and_history() {
        assert_eq!(normalize_transcript("  Hello,\n world!  "), "Hello, world!");
    }

    #[test]
    fn inference_thread_count_is_bounded_for_desktop_responsiveness() {
        let threads = inference_threads();
        assert!((1..=12).contains(&threads));
        #[cfg(windows)]
        if let Some(allowed) = rust_platform_windows::current_process_affinity_count() {
            assert!(
                threads as usize <= allowed,
                "{threads} inference threads exceed the {allowed} available processors"
            );
        }
    }

    #[test]
    fn turbo_is_not_advertised_as_a_translation_model() {
        assert!(!supports_direct_translation("large v3 turbo", 4, 1280));
        assert!(!supports_direct_translation("large v3", 4, 1280));
        assert!(supports_direct_translation("large v3", 32, 1280));
        assert!(supports_direct_translation("medium", 24, 1024));
        assert!(supports_direct_translation("tiny", 4, 384));
    }

    #[test]
    fn segment_timestamps_map_to_absolute_source_samples() {
        let recording = RecordedAudio {
            session_id: SessionId::new(),
            samples: vec![0.0; 48_000],
            sample_rate_hz: 48_000,
            source_start_sample: 96_000,
            source_total_samples: 144_000,
            duration_ms: 3_000,
        };

        assert_eq!(source_sample_at_timestamp(&recording, 25), 108_000);
        assert_eq!(source_sample_at_timestamp(&recording, 100), 144_000);
        assert_eq!(source_sample_at_timestamp(&recording, 500), 144_000);
        assert_eq!(source_sample_at_timestamp(&recording, -10), 96_000);
    }

    #[test]
    fn reusable_transcription_keeps_segment_timestamps_enabled() {
        let policy = whisper_decode_policy(false, 16_000, SpeechOutputMode::OriginalLanguage);

        assert!(!policy.no_timestamps);
        assert!(!policy.single_segment);
    }

    #[test]
    fn a_long_dictation_decodes_windows_independently() {
        let mode = SpeechOutputMode::OriginalLanguage;
        let samples = LONG_DICTATION_SAMPLES;
        let policy = whisper_decode_policy(false, samples, mode);
        assert!(policy.independent_windows);
        assert!(!policy.no_timestamps);
        assert!(!whisper_decode_policy(false, samples - 1, mode).independent_windows);
        assert!(!whisper_decode_policy(true, samples, mode).independent_windows);
        assert!(
            !whisper_decode_policy(false, samples, SpeechOutputMode::TranslateToEnglish)
                .independent_windows
        );
    }

    #[test]
    fn releasing_runtime_preserves_the_configured_language() {
        let mut engine = LocalEngine::new();
        engine.set_language(Some("ru-RU"));

        engine.release_runtime();

        assert_eq!(engine.configured_language(), Some("ru"));
    }
}
