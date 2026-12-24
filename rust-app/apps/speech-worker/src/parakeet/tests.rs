//! The real models are far too large for a test. These tiny graphs have the
//! same inputs and outputs: every 80 ms of "sound" carries the number of a
//! rule, and the rules say what the decoder answers.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rust_protocol::{SessionId, SpeechOutputMode};

use super::{
    MAX_CHUNK_SAMPLES, MIN_CHUNK_SAMPLES, ParakeetModel, Phrase, Token, Vocabulary, chunk_length,
};
use crate::{
    audio::RecordedAudio,
    engine::{DecodeAbort, DecodeControl, LocalEngine},
    vad::NoSpeech,
};

const FRAME: usize = 1_280;
const WORDS: [&str; 9] = [
    "<unk>",
    "<|special|>",
    "\u{2581}При",
    "вет",
    ".",
    "\u{2581}Как",
    "?",
    "\u{2581}wrong",
    "<blk>",
];
const UNKNOWN: usize = 0;
const WRONG: usize = 7;
const BLANK: usize = 8;
const DURATIONS: usize = 5;
/// Tokens written so far, as far as the rules tell them apart.
const COUNTS: usize = 8;

/// Frame number, tokens written so far, last token → token, frames to skip.
type Rules = HashMap<(usize, usize, usize), (usize, usize)>;

/// "Привет." in frames 2 to 4, a pause, "Как?" in frames 7 and 8.
fn greeting() -> (Vec<usize>, Rules) {
    let rules = HashMap::from([
        // Two tokens in one frame: the first one stays in it.
        ((1, 0, BLANK), (2, 0)),
        ((1, 1, 2), (3, 1)),
        ((2, 2, 3), (4, 1)),
        ((3, 3, 4), (5, 1)),
        ((4, 4, 5), (6, 1)),
        // Skips the two frames after it, which would write "wrong".
        ((5, 5, 6), (BLANK, 3)),
    ]);
    (vec![0, 0, 1, 2, 0, 0, 0, 3, 4, 5, 6, 6, 0], rules)
}

fn sound(frames: &[usize]) -> Vec<f32> {
    frames
        .iter()
        .flat_map(|rule| std::iter::repeat_n(*rule as f32 / 1_000.0, FRAME))
        .collect()
}

fn install(folder: &Path, rules: &Rules, integer: i64, slow_encoder: bool) -> PathBuf {
    let file = |suffix: &str| folder.join(format!("tiny{suffix}"));
    let vocabulary = WORDS
        .iter()
        .enumerate()
        .map(|(id, word)| format!("{word} {id}\n"))
        .collect::<String>();
    fs::write(file(super::VOCABULARY_FILE), vocabulary).unwrap();
    fs::write(file(super::FEATURES_FILE), onnx::features()).unwrap();
    fs::write(file(super::DECODER_FILE), onnx::decoder(rules, integer)).unwrap();
    let encoder = file(super::ENCODER_FILE);
    fs::write(&encoder, onnx::encoder(slow_encoder)).unwrap();
    encoder
}

#[test]
fn tokens_become_phrases_with_times() {
    // Exports use 32-bit or 64-bit integers for the last token.
    for integer in [onnx::INT32, onnx::INT64] {
        let folder = tempfile::tempdir().unwrap();
        let (frames, rules) = greeting();
        let mut model =
            ParakeetModel::load(&install(folder.path(), &rules, integer, false)).unwrap();
        let mut steps = 0;
        let mut progress = || steps += 1;
        let phrases = model
            .transcribe(
                &sound(&frames),
                DecodeControl {
                    progress: Some(&mut progress),
                    ..DecodeControl::default()
                },
            )
            .unwrap();
        assert_eq!(
            phrases,
            [
                Phrase {
                    text: "Привет.".to_owned(),
                    start_cs: 16,
                    end_cs: 24,
                },
                Phrase {
                    text: "Как?".to_owned(),
                    start_cs: 56,
                    end_cs: 64,
                },
            ]
        );
        assert_eq!(steps, 1);
    }
}

#[test]
fn the_engine_runs_parakeet_like_whisper() {
    let folder = tempfile::tempdir().unwrap();
    let (frames, rules) = greeting();
    let path = install(folder.path(), &rules, onnx::INT32, false);
    let mut engine = LocalEngine::new();
    let samples = sound(&frames);
    let recording = |samples: Vec<f32>| RecordedAudio {
        session_id: SessionId::new(),
        sample_rate_hz: 16_000,
        source_start_sample: 1_000,
        source_total_samples: 1_000 + samples.len(),
        duration_ms: samples.len() as u64 / 16,
        samples,
    };
    let transcribe = |engine: &mut LocalEngine, samples: &[f32], mode| {
        engine.transcribe(&recording(samples.to_vec()), mode, DecodeControl::default())
    };
    let original = SpeechOutputMode::OriginalLanguage;
    assert!(transcribe(&mut engine, &samples, original).is_err());
    engine.prepare(&path).unwrap();
    // A second request does not load the files again.
    assert_eq!(engine.prepare(&path).unwrap().load_duration_ms, 0);

    let heard = transcribe(&mut engine, &samples, original).unwrap();
    assert_eq!(heard.text, "Привет. Как?");
    // The model does not tell which language it heard.
    assert_eq!(heard.language, "und");
    assert_eq!(heard.segments.len(), 2);
    assert_eq!(heard.segments[1].source_start_sample, 1_000 + 7 * FRAME);
    assert_eq!(heard.segments[1].source_end_sample, 1_000 + 8 * FRAME);

    engine.set_language(Some("ru-RU"));
    let heard = transcribe(&mut engine, &samples, original).unwrap();
    assert_eq!(heard.language, "ru");
    assert!(
        transcribe(&mut engine, &samples, SpeechOutputMode::TranslateToEnglish)
            .unwrap_err()
            .to_string()
            .contains("speech translation")
    );
    let silence = transcribe(&mut engine, &sound(&[0; 10]), original).unwrap_err();
    assert!(silence.is::<NoSpeech>());

    engine.release_runtime();
    assert!(transcribe(&mut engine, &samples, original).is_err());
}

#[test]
fn an_unknown_sign_gives_way_to_the_next_best_token() {
    let folder = tempfile::tempdir().unwrap();
    let rules = HashMap::from([((1, 0, BLANK), (UNKNOWN, 1))]);
    let mut model =
        ParakeetModel::load(&install(folder.path(), &rules, onnx::INT32, false)).unwrap();
    let frames = model.encode(&sound(&[1]), None).unwrap();
    let tokens = model.decode(&frames, None).unwrap();
    // The graph gives the second best score to the token after it.
    assert_eq!(
        tokens,
        [Token {
            id: UNKNOWN + 1,
            start: 0,
            end: 1
        }]
    );
    // That one is a control sign, so nobody sees it in the text.
    assert_eq!(model.vocabulary.phrases(&tokens), []);
}

#[test]
fn a_cancelled_pass_does_not_run_to_its_end() {
    let folder = tempfile::tempdir().unwrap();
    let (frames, rules) = greeting();
    let path = install(folder.path(), &rules, onnx::INT32, true);
    let mut model = ParakeetModel::load(&path).unwrap();
    let current = Arc::new(AtomicU64::new(1));
    let abort = DecodeAbort::Preview {
        current: Arc::clone(&current),
        expected: 1,
    };
    let started = Instant::now();
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        current.store(2, Ordering::Release);
    });
    let result = model.transcribe(
        &sound(&frames),
        DecodeControl {
            abort: Some(abort),
            ..DecodeControl::default()
        },
    );
    canceller.join().unwrap();
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn missing_or_foreign_files_are_named() {
    let folder = tempfile::tempdir().unwrap();
    let (_, rules) = greeting();
    let path = install(folder.path(), &rules, onnx::INT32, false);
    assert!(ParakeetModel::owns(&path));
    assert!(!ParakeetModel::owns(Path::new("ggml-small.bin")));
    fs::write(folder.path().join("tiny-decoder.int8.onnx"), b"not a graph").unwrap();
    let error = format!("{:#}", ParakeetModel::load(&path).err().unwrap());
    assert!(error.contains("tiny-decoder.int8.onnx"), "{error}");
    fs::remove_file(folder.path().join("tiny-vocab.txt")).unwrap();
    let error = format!("{:#}", ParakeetModel::load(&path).err().unwrap());
    assert!(error.contains("tiny-vocab.txt"), "{error}");
    assert!(ParakeetModel::load(&folder.path().join("other.onnx")).is_err());
}

#[test]
fn a_long_recording_is_cut_in_a_pause() {
    assert_eq!(chunk_length(&[0.1; 500]), 500);
    let mut audio = vec![0.1; MAX_CHUNK_SAMPLES + 5];
    let pause = MIN_CHUNK_SAMPLES + 100_000;
    audio[pause..pause + 8_000].fill(0.0);
    let cut = chunk_length(&audio);
    assert!((pause..pause + 8_000).contains(&cut), "{cut}");
}

#[test]
fn a_phrase_ends_only_between_words() {
    let vocabulary = Vocabulary::parse(
        "<unk> 0\n\u{2581}one 1\n\u{2581}two 2\nth 3\n. 4\n\u{2581}. 5\n\u{2581}.5 6\n<blk> 7\n",
    )
    .unwrap();
    let phrases = |tokens: &[(usize, usize, usize)]| {
        let tokens = tokens
            .iter()
            .map(|&(id, start, end)| Token { id, start, end })
            .collect::<Vec<_>>();
        vocabulary
            .phrases(&tokens)
            .into_iter()
            .map(|phrase| phrase.text)
            .collect::<Vec<_>>()
    };
    // The full stop lasts through the pause, the phrase still ends.
    assert_eq!(phrases(&[(1, 0, 2), (4, 2, 6), (2, 6, 8)]), ["one.", "two"]);
    // Without a pause, or without a sentence, it goes on.
    assert_eq!(phrases(&[(1, 0, 2), (4, 2, 3), (2, 3, 5)]), ["one. two"]);
    assert_eq!(phrases(&[(1, 0, 2), (2, 30, 32)]), ["one two"]);
    // A very long one is divided at a pause, but never inside a word.
    assert_eq!(phrases(&[(1, 0, 160), (2, 170, 171)]), ["one", "two"]);
    assert_eq!(phrases(&[(1, 0, 160), (3, 170, 171)]), ["oneth"]);
    // A sign belongs to the word before it, a number does not.
    assert_eq!(phrases(&[(1, 0, 2), (5, 2, 3)]), ["one."]);
    assert_eq!(phrases(&[(1, 0, 2), (6, 2, 3)]), ["one .5"]);
    assert!(Vocabulary::parse("one 0\ntwo 2\n<blk> 1\n").is_err());
    assert!(Vocabulary::parse("one 0\n").is_err());
}

/// Just enough of the ONNX file format (protocol buffers) to write the graphs.
mod onnx {
    use super::{BLANK, COUNTS, DURATIONS, FRAME, Rules, UNKNOWN, WORDS, WRONG};

    pub(super) const FLOAT: i64 = 1;
    pub(super) const INT32: i64 = 6;
    pub(super) const INT64: i64 = 7;

    fn varint(mut value: u64, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn number(field: u64, value: i64) -> Vec<u8> {
        let mut out = Vec::new();
        varint(field << 3, &mut out);
        varint(value as u64, &mut out);
        out
    }

    fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint(field << 3 | 2, &mut out);
        varint(value.len() as u64, &mut out);
        out.extend_from_slice(value);
        out
    }

    fn attribute(name: &str, values: &[i64]) -> Vec<u8> {
        let mut out = bytes(1, name.as_bytes());
        for value in values {
            out.extend(number(8, *value));
        }
        out.extend(number(20, 7));
        bytes(5, &out)
    }

    fn single(name: &str, value: i64) -> Vec<u8> {
        bytes(
            5,
            &[bytes(1, name.as_bytes()), number(3, value), number(20, 2)].concat(),
        )
    }

    fn node(operator: &str, inputs: &[&str], outputs: &[&str], attributes: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for input in inputs {
            out.extend(bytes(1, input.as_bytes()));
        }
        for output in outputs {
            out.extend(bytes(2, output.as_bytes()));
        }
        out.extend(bytes(4, operator.as_bytes()));
        out.extend(attributes.concat());
        bytes(1, &out)
    }

    fn tensor(name: &str, kind: i64, dimensions: &[i64], raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for dimension in dimensions {
            out.extend(number(1, *dimension));
        }
        out.extend(number(2, kind));
        out.extend(bytes(8, name.as_bytes()));
        out.extend(bytes(9, raw));
        bytes(5, &out)
    }

    fn integers(name: &str, dimensions: &[i64], values: &[i64]) -> Vec<u8> {
        let raw = values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>();
        tensor(name, INT64, dimensions, &raw)
    }

    fn floats(name: &str, dimensions: &[i64], values: &[f32]) -> Vec<u8> {
        let raw = values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect::<Vec<_>>();
        tensor(name, FLOAT, dimensions, &raw)
    }

    /// An input (11) or an output (12). A dimension of 0 is left open.
    fn value(field: u64, name: &str, kind: i64, dimensions: &[i64]) -> Vec<u8> {
        let shape = dimensions
            .iter()
            .flat_map(|dimension| {
                bytes(
                    1,
                    &if *dimension == 0 {
                        bytes(2, b"any")
                    } else {
                        number(1, *dimension)
                    },
                )
            })
            .collect::<Vec<_>>();
        let tensor = [number(1, kind), bytes(2, &shape)].concat();
        bytes(
            field,
            &[bytes(1, name.as_bytes()), bytes(2, &bytes(1, &tensor))].concat(),
        )
    }

    fn graph(parts: &[Vec<u8>]) -> Vec<u8> {
        [parts.concat(), bytes(2, b"tiny")].concat()
    }

    fn model(parts: &[Vec<u8>]) -> Vec<u8> {
        [
            number(1, 8),
            bytes(8, &number(2, 17)),
            bytes(7, &graph(parts)),
        ]
        .concat()
    }

    pub(super) fn features() -> Vec<u8> {
        model(&[
            node("Unsqueeze", &["waveforms", "one"], &["features"], &[]),
            node("Identity", &["waveforms_lens"], &["features_lens"], &[]),
            integers("one", &[1], &[1]),
            value(11, "waveforms", FLOAT, &[0, 0]),
            value(11, "waveforms_lens", INT64, &[0]),
            value(12, "features", FLOAT, &[0, 1, 0]),
            value(12, "features_lens", INT64, &[0]),
        ])
    }

    /// The mean of each frame. The slow one first computes for a minute.
    pub(super) fn encoder(slow: bool) -> Vec<u8> {
        let frame = FRAME as i64;
        let mut parts = vec![
            node(
                "AveragePool",
                &["audio_signal"],
                &["pooled"],
                &[
                    attribute("kernel_shape", &[frame]),
                    attribute("strides", &[frame]),
                ],
            ),
            node("Div", &["length", "frame"], &["encoded_lengths"], &[]),
            integers("frame", &[1], &[frame]),
            value(11, "audio_signal", FLOAT, &[0, 1, 0]),
            value(11, "length", INT64, &[0]),
            value(12, "outputs", FLOAT, &[0, 1, 0]),
            value(12, "encoded_lengths", INT64, &[0]),
        ];
        if slow {
            let body = graph(&[
                node("Identity", &["go"], &["go_on"], &[]),
                node("Sin", &["before"], &["after"], &[]),
                value(11, "turn", INT64, &[]),
                value(11, "go", 9, &[]),
                value(11, "before", FLOAT, &[0, 1, 0]),
                value(12, "go_on", 9, &[]),
                value(12, "after", FLOAT, &[0, 1, 0]),
            ]);
            let body = bytes(
                5,
                &[bytes(1, b"body"), bytes(6, &body), number(20, 5)].concat(),
            );
            parts.push(integers("turns", &[], &[60_000_000]));
            parts.push(node(
                "Loop",
                &["turns", "", "pooled"],
                &["outputs"],
                &[body],
            ));
        } else {
            parts.push(node("Identity", &["pooled"], &["outputs"], &[]));
        }
        model(&parts)
    }

    /// Looks up the answer by the rule of the frame, by the tokens counted in
    /// its memory, and by the last token. Anything without a rule writes "wrong".
    pub(super) fn decoder(rules: &Rules, integer: i64) -> Vec<u8> {
        let numbers = 1 + rules.keys().map(|key| key.0).max().unwrap_or(0).max(6);
        let (words, width) = (WORDS.len(), WORDS.len() + DURATIONS);
        let mut answers = Vec::new();
        for frame in 0..numbers {
            for count in 0..COUNTS {
                for last in 0..words {
                    let (token, skip) = match rules.get(&(frame, count, last)) {
                        Some(rule) => *rule,
                        // Silence.
                        None if frame == 0 => (BLANK, 1),
                        None => (WRONG, 1),
                    };
                    let mut row = vec![0.0; width];
                    row[token] = 2.0;
                    if token == UNKNOWN {
                        row[token + 1] = 1.0;
                    }
                    row[words + skip] = 1.0;
                    answers.extend(row);
                }
            }
        }
        let (words, width, counts) = (words as i64, width as i64, COUNTS as i64);
        model(&[
            node("Mul", &["encoder_outputs", "thousand"], &["scaled"], &[]),
            node("Round", &["scaled"], &["rounded"], &[]),
            node("Cast", &["rounded"], &["frame"], &[single("to", INT64)]),
            node("Reshape", &["frame", "flat"], &["frame1"], &[]),
            node(
                "Cast",
                &["input_states_1"],
                &["count"],
                &[single("to", INT64)],
            ),
            node("Reshape", &["count", "flat"], &["count1"], &[]),
            node("Cast", &["targets"], &["last"], &[single("to", INT64)]),
            node("Reshape", &["last", "flat"], &["last1"], &[]),
            node("Mul", &["frame1", "frame_step"], &["frame2"], &[]),
            node("Mul", &["count1", "words"], &["count2"], &[]),
            node("Add", &["frame2", "count2"], &["both"], &[]),
            node("Add", &["both", "last1"], &["row"], &[]),
            node("Gather", &["answers", "row"], &["answer"], &[]),
            node("Reshape", &["answer", "answer_shape"], &["outputs"], &[]),
            node(
                "Add",
                &["input_states_1", "unit"],
                &["output_states_1"],
                &[],
            ),
            node("Identity", &["input_states_2"], &["output_states_2"], &[]),
            floats("thousand", &[1], &[1_000.0]),
            floats("unit", &[1], &[1.0]),
            integers("flat", &[1], &[1]),
            integers("frame_step", &[1], &[counts * words]),
            integers("words", &[1], &[words]),
            integers("answer_shape", &[4], &[1, 1, 1, width]),
            floats(
                "answers",
                &[numbers as i64 * counts * words, width],
                &answers,
            ),
            value(11, "encoder_outputs", FLOAT, &[0, 1, 0]),
            value(11, "targets", integer, &[0, 0]),
            value(11, "target_length", integer, &[0]),
            value(11, "input_states_1", FLOAT, &[1, 0, 1]),
            value(11, "input_states_2", FLOAT, &[1, 0, 1]),
            value(12, "outputs", FLOAT, &[0, 0, 0, width]),
            value(12, "output_states_1", FLOAT, &[1, 0, 1]),
            value(12, "output_states_2", FLOAT, &[1, 0, 1]),
        ])
    }
}
