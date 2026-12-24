//! NVIDIA Parakeet TDT through ONNX Runtime, on the processor.
//!
//! The names of the graph inputs and the greedy decoding follow onnx-asr, the
//! project that the exported models are made for
//! (<https://github.com/istupakov/onnx-asr>, MIT).

use std::{
    ffi::OsStr,
    fs,
    path::Path,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use ort::{
    logging::LogLevel,
    session::{RunOptions, Session},
    value::{DynTensor, Tensor, TensorElementType, TensorRef, ValueType},
};

use crate::{
    engine::{DecodeAbort, DecodeControl, inference_threads},
    file_transcription::quietest_place,
    inference::is_attached_punctuation,
};

const SAMPLES_PER_SECOND: usize = 16_000;
/// One step of the encoder's output: 80 ms.
const FRAME_CS: i64 = 8;
/// Greedy decoding leaves a frame after this many tokens.
const MAX_TOKENS_PER_FRAME: usize = 10;
/// Attention over a whole recording costs memory by the square of its length,
/// so a long one is cut in a pause.
const MAX_CHUNK_SAMPLES: usize = 60 * SAMPLES_PER_SECOND;
const MIN_CHUNK_SAMPLES: usize = 40 * SAMPLES_PER_SECOND;
const QUIET_WINDOW_SAMPLES: usize = 3 * SAMPLES_PER_SECOND / 10;
/// A pause between two sentences that divides them into two phrases.
const SENTENCE_PAUSE_FRAMES: usize = 2;
/// A phrase without an end for this long is divided at a short pause.
const LONG_PHRASE_FRAMES: usize = 150;
const LONG_PHRASE_PAUSE_FRAMES: usize = 3;
const CANCEL_POLL: Duration = Duration::from_millis(20);

const ENCODER_FILE: &str = "-encoder.int8.onnx";
const DECODER_FILE: &str = "-decoder.int8.onnx";
const FEATURES_FILE: &str = "-features.onnx";
const VOCABULARY_FILE: &str = "-vocab.txt";

pub(crate) struct ParakeetModel {
    features: Session,
    encoder: Session,
    decoder: Session,
    vocabulary: Vocabulary,
    /// Layers and width of the decoder's memory.
    state_size: (i64, i64),
    /// Exports differ in the integer type of these two inputs of the decoder.
    wide_targets: bool,
    wide_length: bool,
}

/// A piece of a sentence with its time in the audio.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Phrase {
    pub(crate) text: String,
    pub(crate) start_cs: i64,
    pub(crate) end_cs: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Token {
    id: usize,
    start: usize,
    end: usize,
}

struct Frames {
    values: Vec<f32>,
    width: usize,
    count: usize,
}

impl ParakeetModel {
    /// Whether this is the main file of a Parakeet model.
    pub(crate) fn owns(path: &Path) -> bool {
        path.extension() == Some(OsStr::new("onnx"))
    }

    pub(crate) fn load(encoder: &Path) -> Result<Self> {
        let name = encoder
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_suffix(ENCODER_FILE))
            .context("the file is not the encoder of a Parakeet model")?;
        let file = |suffix: &str| encoder.with_file_name(format!("{name}{suffix}"));
        let vocabulary_file = file(VOCABULARY_FILE);
        let vocabulary = Vocabulary::parse(
            &fs::read_to_string(&vocabulary_file)
                .with_context(|| format!("could not read {}", vocabulary_file.display()))?,
        )?;
        let decoder = open(&file(DECODER_FILE), 1)?;
        let (_, state) = input(&decoder, "input_states_1")?;
        let state_size = match state {
            [layers, _, width] if *layers > 0 && *width > 0 => (*layers, *width),
            other => bail!("the Parakeet decoder has an unexpected memory shape {other:?}"),
        };
        let wide =
            |name| input(&decoder, name).map(|(element, _)| element == TensorElementType::Int64);
        let (wide_targets, wide_length) = (wide("targets")?, wide("target_length")?);
        Ok(Self {
            features: open(&file(FEATURES_FILE), 1)?,
            encoder: open(encoder, usize::try_from(inference_threads()).unwrap_or(1))?,
            decoder,
            vocabulary,
            state_size,
            wide_targets,
            wide_length,
        })
    }

    /// Writes down 16 kHz mono audio.
    pub(crate) fn transcribe(
        &mut self,
        audio: &[f32],
        control: DecodeControl<'_>,
    ) -> Result<Vec<Phrase>> {
        let DecodeControl {
            abort,
            mut progress,
            ..
        } = control;
        let mut phrases = Vec::new();
        let mut start = 0;
        while start < audio.len() {
            let chunk = &audio[start..start + chunk_length(&audio[start..])];
            let frames = self.encode(chunk, abort.as_ref())?;
            let tokens = self.decode(&frames, abort.as_ref())?;
            let offset = i64::try_from(start / (SAMPLES_PER_SECOND / 100))?;
            phrases.extend(
                self.vocabulary
                    .phrases(&tokens)
                    .into_iter()
                    .map(|phrase| Phrase {
                        start_cs: phrase.start_cs + offset,
                        end_cs: phrase.end_cs + offset,
                        ..phrase
                    }),
            );
            start += chunk.len();
            if let Some(progress) = progress.as_mut() {
                progress();
            }
        }
        Ok(phrases)
    }

    fn encode(&mut self, audio: &[f32], abort: Option<&DecodeAbort>) -> Result<Frames> {
        let samples = i64::try_from(audio.len())?;
        let features = self
            .features
            .run(ort::inputs! {
                "waveforms" => TensorRef::from_array_view(([1, samples], audio))?,
                "waveforms_lens" => Tensor::from_array(([1_i64], vec![samples]))?,
            })
            .context("could not prepare the sound for Parakeet")?;
        let inputs = ort::inputs! {
            "audio_signal" => features.get("features").context("no sound features")?,
            "length" => features.get("features_lens").context("no length of the features")?,
        };
        let encoder = &mut self.encoder;
        cancellable(abort, move |options| {
            let encoded = encoder.run_with_options(inputs, options)?;
            let (shape, values) = encoded
                .get("outputs")
                .context("the Parakeet encoder gave no output")?
                .try_extract_tensor::<f32>()?;
            let (_, lengths) = encoded
                .get("encoded_lengths")
                .context("the Parakeet encoder gave no length")?
                .try_extract_tensor::<i64>()?;
            let &[1, width, count] = &**shape else {
                bail!("the Parakeet encoder gave an unexpected shape {shape:?}");
            };
            let (width, count) = (usize::try_from(width)?, usize::try_from(count)?);
            // Low-precision arithmetic may overestimate the length.
            let used = usize::try_from(*lengths.first().context("no length")?)?.min(count);
            let values = (0..used)
                .flat_map(|frame| (0..width).map(move |row| values[row * count + frame]))
                .collect();
            Ok(Frames {
                values,
                width,
                count: used,
            })
        })
    }

    fn decode(&mut self, frames: &Frames, abort: Option<&DecodeAbort>) -> Result<Vec<Token>> {
        let (layers, width) = self.state_size;
        let state_shape = [layers, 1, width];
        let mut memory = [(); 2].map(|()| vec![0.0_f32; (layers * width) as usize]);
        let mut tokens = Vec::<Token>::new();
        let mut frame = 0;
        let mut emitted = 0;
        while frame < frames.count {
            if abort.is_some_and(DecodeAbort::was_cancelled) {
                bail!("the transcription was cancelled");
            }
            let last = tokens
                .last()
                .map_or(self.vocabulary.blank, |token| token.id);
            let encoded = &frames.values[frame * frames.width..(frame + 1) * frames.width];
            let outputs = self.decoder.run(ort::inputs! {
                "encoder_outputs" =>
                    TensorRef::from_array_view(([1, i64::try_from(frames.width)?, 1], encoded))?,
                "targets" => integers(self.wide_targets, &[1, 1], last)?,
                "target_length" => integers(self.wide_length, &[1], 1)?,
                "input_states_1" => TensorRef::from_array_view((state_shape, &*memory[0]))?,
                "input_states_2" => TensorRef::from_array_view((state_shape, &*memory[1]))?,
            })?;
            let output = |name: &str| -> Result<&[f32]> {
                Ok(outputs
                    .get(name)
                    .with_context(|| format!("the Parakeet decoder gave no {name}"))?
                    .try_extract_tensor::<f32>()?
                    .1)
            };
            let scores = output("outputs")?;
            ensure!(
                scores.len() > self.vocabulary.pieces.len(),
                "the Parakeet decoder does not match its vocabulary"
            );
            let (words, durations) = scores.split_at(self.vocabulary.pieces.len());
            // The model writes "unknown" for signs outside its vocabulary. The
            // next best token says more than a gap.
            let id = highest(words, self.vocabulary.unknown);
            let duration = highest(durations, None);
            if id != self.vocabulary.blank {
                tokens.push(Token {
                    id,
                    start: frame,
                    end: frame + duration,
                });
                emitted += 1;
                memory[0].copy_from_slice(output("output_states_1")?);
                memory[1].copy_from_slice(output("output_states_2")?);
            }
            if duration > 0 || id == self.vocabulary.blank || emitted == MAX_TOKENS_PER_FRAME {
                frame += duration.max(1);
                emitted = 0;
            }
        }
        Ok(tokens)
    }
}

fn open(path: &Path, threads: usize) -> Result<Session> {
    let session = || -> ort::Result<Session> {
        Session::builder()?
            .with_intra_threads(threads)?
            // Errors come back as results. The runtime would also print each
            // cancelled pass as an error.
            .with_log_level(LogLevel::Fatal)?
            .commit_from_file(path)
    };
    session().with_context(|| format!("could not load {}", path.display()))
}

fn input<'a>(session: &'a Session, name: &str) -> Result<(TensorElementType, &'a [i64])> {
    let input = session
        .inputs()
        .iter()
        .find(|input| input.name() == name)
        .with_context(|| format!("the Parakeet decoder has no input {name}"))?;
    match input.dtype() {
        ValueType::Tensor { ty, shape, .. } => Ok((*ty, shape)),
        other => bail!("the Parakeet input {name} has an unexpected type {other:?}"),
    }
}

fn integers(wide: bool, shape: &[i64], value: usize) -> Result<DynTensor> {
    Ok(if wide {
        Tensor::from_array((shape.to_vec(), vec![i64::try_from(value)?]))?.upcast()
    } else {
        Tensor::from_array((shape.to_vec(), vec![i32::try_from(value)?]))?.upcast()
    })
}

fn highest(scores: &[f32], except: Option<usize>) -> usize {
    scores
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != except)
        .fold((0, f32::NEG_INFINITY), |best, (index, score)| {
            if *score > best.1 {
                (index, *score)
            } else {
                best
            }
        })
        .0
}

/// Runs one pass of the encoder. A cancelled one stops between two of its
/// steps, so the next dictation does not wait for it.
fn cancellable<T>(
    abort: Option<&DecodeAbort>,
    run: impl FnOnce(&RunOptions) -> Result<T>,
) -> Result<T> {
    let options = RunOptions::new()?;
    let Some(abort) = abort else {
        return run(&options);
    };
    thread::scope(|scope| {
        // Closes when the pass ends in any way, also by a panic.
        let (running, finished) = mpsc::channel::<()>();
        scope.spawn({
            let options = &options;
            move || {
                while finished.recv_timeout(CANCEL_POLL) == Err(RecvTimeoutError::Timeout) {
                    if abort.was_cancelled() {
                        let _ = options.terminate();
                        return;
                    }
                }
            }
        });
        let result = run(&options);
        drop(running);
        result
    })
}

fn chunk_length(audio: &[f32]) -> usize {
    if audio.len() <= MAX_CHUNK_SAMPLES {
        audio.len()
    } else {
        quietest_place(
            &audio[..MAX_CHUNK_SAMPLES],
            MIN_CHUNK_SAMPLES,
            QUIET_WINDOW_SAMPLES,
        )
    }
}

struct Vocabulary {
    /// Text of each token. A word begins with a space. Control signs are empty.
    pieces: Vec<String>,
    blank: usize,
    unknown: Option<usize>,
}

impl Vocabulary {
    fn parse(text: &str) -> Result<Self> {
        let mut pieces = Vec::new();
        let (mut blank, mut unknown) = (None, None);
        for line in text.lines() {
            let (piece, id) = line
                .rsplit_once(' ')
                .context("the Parakeet vocabulary has an unreadable line")?;
            ensure!(
                id.parse() == Ok(pieces.len()),
                "the Parakeet vocabulary is not in order"
            );
            match piece {
                "<blk>" => blank = Some(pieces.len()),
                "<unk>" => unknown = Some(pieces.len()),
                _ => {}
            }
            pieces.push(
                if piece.len() > 2 && piece.starts_with('<') && piece.ends_with('>') {
                    String::new()
                } else {
                    piece.replace('\u{2581}', " ")
                },
            );
        }
        Ok(Self {
            blank: blank.context("the Parakeet vocabulary has no blank token")?,
            pieces,
            unknown,
        })
    }

    /// Joins the tokens to phrases that end with a sentence and a pause.
    fn phrases(&self, tokens: &[Token]) -> Vec<Phrase> {
        let mut phrases = Vec::new();
        let mut current: Option<(String, usize, usize)> = None;
        for token in tokens {
            let piece = self.pieces[token.id].as_str();
            if piece.is_empty() {
                continue;
            }
            if let Some((text, start, end)) = current.take_if(|(text, start, end)| {
                let pause = token.start.saturating_sub(*end);
                piece.starts_with(' ')
                    && (text.ends_with(['.', '!', '?', '…']) && pause >= SENTENCE_PAUSE_FRAMES
                        || end.saturating_sub(*start) >= LONG_PHRASE_FRAMES
                            && pause >= LONG_PHRASE_PAUSE_FRAMES)
            }) {
                phrases.push(phrase(&text, start, end));
            }
            let (text, _, end) = current.get_or_insert((String::new(), token.start, token.start));
            text.push_str(piece);
            // A full stop lasts through the pause after it. The words end before.
            if !piece.trim().chars().all(is_attached_punctuation) {
                *end = token.end;
            }
        }
        phrases.extend(current.map(|(text, start, end)| phrase(&text, start, end)));
        phrases.retain(|phrase| !phrase.text.is_empty());
        phrases
    }
}

fn phrase(text: &str, start: usize, end: usize) -> Phrase {
    let mut written = String::with_capacity(text.len());
    let mut signs = text.trim().chars().peekable();
    while let Some(sign) = signs.next() {
        // ".5" and ".NET" keep the space before their dot.
        if is_attached_punctuation(sign)
            && written.ends_with(' ')
            && !signs.peek().is_some_and(|next| next.is_alphanumeric())
        {
            written.pop();
        }
        written.push(sign);
    }
    let centiseconds =
        |frame: usize| i64::try_from(frame).unwrap_or(i64::MAX / FRAME_CS) * FRAME_CS;
    Phrase {
        text: written,
        start_cs: centiseconds(start),
        end_cs: centiseconds(end),
    }
}

#[cfg(test)]
mod tests;
