#[cfg(feature = "comparators")]
mod comparators;
mod geometry;
mod metrics;
mod shipped_fixtures;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use clap::Parser;
use rust_protocol::{
    OcrFailureKind, OcrLanguagePolicy, OcrPixelFormat, OcrWorkerCommand, OcrWorkerEvent,
    PROTOCOL_VERSION, RequestId,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const WORKER_EVENT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Parser)]
#[command(about = "Reproducible SayFlex screen OCR candidate benchmark")]
struct Args {
    #[arg(long)]
    manifest: PathBuf,
    #[cfg(feature = "comparators")]
    #[arg(long, required_unless_present_any = ["check_shipped_fixtures", "measure_worker_quality"])]
    models: Option<PathBuf>,
    #[cfg(feature = "comparators")]
    #[arg(long, required_unless_present_any = ["check_shipped_fixtures", "measure_worker_quality"])]
    model_artifacts: Option<PathBuf>,
    /// Check the repository's pinned OCR fixtures using only the supplied worker and bundle.
    #[arg(long)]
    check_shipped_fixtures: bool,
    /// Measure the supplied worker on a separate manifest without saving recognized text.
    #[arg(long, conflicts_with = "check_shipped_fixtures")]
    measure_worker_quality: bool,
    #[arg(long)]
    output_jsonl: PathBuf,
    #[arg(long)]
    ocr_worker: Option<PathBuf>,
    #[arg(long)]
    ocr_bundle: Option<PathBuf>,
    #[cfg(feature = "comparators")]
    #[arg(long, default_value_t = 30)]
    iterations: u32,
    #[cfg(feature = "comparators")]
    #[arg(long)]
    tesseract_exe: Option<PathBuf>,
    #[cfg(feature = "comparators")]
    #[arg(long)]
    tessdata: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct FixtureManifest {
    schema_version: u32,
    fixtures: Vec<Fixture>,
}

#[derive(Debug, Clone, Deserialize)]
struct Fixture {
    file: String,
    #[serde(default = "automatic_language")]
    language: String,
    #[cfg(feature = "comparators")]
    category: String,
    expected: String,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    reference_visual_rows: Option<Vec<geometry::NormalizedBounds>>,
}

fn automatic_language() -> String {
    "auto".into()
}

fn main() -> Result<()> {
    let args = Args::parse();
    #[cfg(not(feature = "comparators"))]
    if !args.check_shipped_fixtures && !args.measure_worker_quality {
        bail!("pass --check-shipped-fixtures or --measure-worker-quality, or enable comparators");
    }
    #[cfg(feature = "comparators")]
    if args.iterations == 0 {
        bail!("--iterations must be greater than zero");
    }

    let manifest_bytes = fs::read(&args.manifest)
        .with_context(|| format!("read manifest {}", args.manifest.display()))?;
    let manifest: FixtureManifest = serde_json::from_slice(&manifest_bytes)
        .with_context(|| format!("parse manifest {}", args.manifest.display()))?;
    if manifest.schema_version != 1 {
        bail!("unsupported manifest schema {}", manifest.schema_version);
    }
    let fixture_root = args
        .manifest
        .parent()
        .ok_or_else(|| anyhow!("manifest has no parent directory"))?;

    if let Some(parent) = args.output_jsonl.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create output directory {}", parent.display()))?;
    }
    let mut writer = BufWriter::new(
        File::create(&args.output_jsonl)
            .with_context(|| format!("create {}", args.output_jsonl.display()))?,
    );

    if args.measure_worker_quality {
        return shipped_fixtures::measure(&args, &manifest.fixtures, fixture_root, &mut writer);
    }
    #[cfg(feature = "comparators")]
    if !args.check_shipped_fixtures {
        return comparators::run(&args, &manifest.fixtures, fixture_root, &mut writer);
    }
    shipped_fixtures::run(&args, &manifest.fixtures, fixture_root, &mut writer)
}

struct WorkerSession {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    events: mpsc::Receiver<Result<OcrWorkerEvent, String>>,
}

impl WorkerSession {
    fn spawn(executable: &Path, bundle: &Path) -> Result<Self> {
        require_file(executable)?;
        require_file(&bundle.join("bundle.verified.json"))?;
        let mut command = Command::new(executable);
        command
            .env("SAYFLEX_OCR_BUNDLE", bundle)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(directory) = executable.parent() {
            command.current_dir(directory);
        }
        configure_hidden_process(&mut command);
        let mut child = command
            .spawn()
            .with_context(|| format!("start shipped OCR worker {}", executable.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("OCR worker stdin was not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("OCR worker stdout was not piped"))?;
        let (sender, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let event = line
                    .map_err(|error| format!("read OCR worker event: {error}"))
                    .and_then(|line| {
                        serde_json::from_str::<OcrWorkerEvent>(&line)
                            .map_err(|error| format!("parse OCR worker event: {error}"))
                    });
                if sender.send(event).is_err() {
                    break;
                }
            }
        });
        let session = Self {
            child,
            stdin: BufWriter::new(stdin),
            events,
        };
        match session.recv_event()? {
            OcrWorkerEvent::Ready {
                protocol_version,
                engine,
            } if protocol_version == PROTOCOL_VERSION && engine == "ppocrv5-cpu" => Ok(session),
            OcrWorkerEvent::Ready {
                protocol_version,
                engine,
            } => bail!("OCR worker is not ready: protocol={protocol_version}, engine={engine}"),
            event => bail!("OCR worker emitted {event:?} before Ready"),
        }
    }

    fn recv_event(&self) -> Result<OcrWorkerEvent> {
        self.events
            .recv_timeout(WORKER_EVENT_TIMEOUT)
            .map_err(|error| anyhow!("wait for OCR worker event: {error}"))?
            .map_err(anyhow::Error::msg)
    }

    fn read_image(
        &mut self,
        image: &image::RgbaImage,
        language_policy: OcrLanguagePolicy,
    ) -> Result<(RequestId, OcrWorkerEvent, Duration)> {
        let request_id = RequestId::new();
        let command = OcrWorkerCommand::Recognize {
            request_id,
            width: image.width(),
            height: image.height(),
            stride: image.width().saturating_mul(4),
            pixel_format: OcrPixelFormat::Rgba8,
            language_policy,
            rgba_base64: base64::engine::general_purpose::STANDARD.encode(image.as_raw()),
        };
        serde_json::to_writer(&mut self.stdin, &command)?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        let started = Instant::now();
        let event = self.recv_event()?;
        Ok((request_id, event, started.elapsed()))
    }

    fn shutdown(&mut self) {
        if serde_json::to_writer(&mut self.stdin, &OcrWorkerCommand::Shutdown).is_ok() {
            let _ = self.stdin.write_all(b"\n");
            let _ = self.stdin.flush();
        }
        for _ in 0..40 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for WorkerSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Uses the same confidence floor and visual row reconstruction as screen translation.
fn application_visual_rows(
    lines: &[rust_protocol::OcrLine],
) -> Vec<rust_ocr_engine::ReconstructedVisualRow> {
    /// `MIN_ADMITTED_OCR_CONFIDENCE_MILLI` in the desktop.
    const MIN_ADMITTED_OCR_CONFIDENCE_MILLI: u16 = 350;
    rust_ocr_engine::reconstruct_text(lines, MIN_ADMITTED_OCR_CONFIDENCE_MILLI)
        .map(|reconstructed| rust_ocr_engine::reconstruct_visual_rows(&reconstructed.elements))
        .unwrap_or_default()
}

fn paragraph_text(paragraphs: &[rust_ocr_engine::ReconstructedVisualRow]) -> String {
    paragraphs
        .iter()
        .map(|row| row.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(any(feature = "comparators", test))]
fn application_text(lines: &[rust_protocol::OcrLine]) -> String {
    paragraph_text(&rust_ocr_engine::reconstruct_visual_paragraphs(
        &application_visual_rows(lines),
    ))
}

fn worker_lines(
    expected_request_id: RequestId,
    event: OcrWorkerEvent,
    wall_time: Duration,
) -> Result<(Vec<rust_protocol::OcrLine>, f64)> {
    let event_request_id = match &event {
        OcrWorkerEvent::Recognized { request_id, .. }
        | OcrWorkerEvent::Failed { request_id, .. }
        | OcrWorkerEvent::Cancelled { request_id } => *request_id,
        OcrWorkerEvent::Ready { .. } => bail!("unexpected OCR Ready event during recognition"),
    };
    if event_request_id != expected_request_id {
        bail!("unexpected OCR request {event_request_id}; expected {expected_request_id}");
    }
    match event {
        OcrWorkerEvent::Recognized {
            lines,
            processing_duration_ms,
            ..
        } => Ok((lines, processing_duration_ms as f64)),
        OcrWorkerEvent::Failed {
            kind: OcrFailureKind::NoText,
            ..
        } => Ok((Vec::new(), wall_time.as_secs_f64() * 1000.0)),
        OcrWorkerEvent::Failed { kind, message, .. } => {
            bail!("OCR worker failed ({kind:?}): {message}")
        }
        OcrWorkerEvent::Cancelled { .. } => bail!("OCR worker cancelled the benchmark request"),
        OcrWorkerEvent::Ready { .. } => unreachable!(),
    }
}

#[cfg(windows)]
fn configure_hidden_process(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_hidden_process(_command: &mut Command) {}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn require_file(path: &Path) -> Result<()> {
    if path.is_file() {
        Ok(())
    } else {
        bail!("required file not found: {}", path.display())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rust_protocol::{OcrFailureKind, OcrLine, OcrWorkerEvent, PhysicalRect, RequestId};

    use super::{application_text, worker_lines};

    #[test]
    fn shipped_worker_result_preserves_every_line_and_protocol_latency() {
        let request_id = RequestId::new();
        let event = OcrWorkerEvent::Recognized {
            request_id,
            lines: vec![
                OcrLine {
                    quad: None,
                    text: "Damage +25%".to_owned(),
                    bounds: PhysicalRect {
                        x: 8,
                        y: 10,
                        width: 140,
                        height: 20,
                    },
                    confidence_milli: 991,
                    ocr_readings_disagree: false,
                },
                OcrLine {
                    quad: None,
                    text: "12:45 / 99".to_owned(),
                    bounds: PhysicalRect {
                        x: 8,
                        y: 36,
                        width: 120,
                        height: 20,
                    },
                    confidence_milli: 974,
                    ocr_readings_disagree: false,
                },
            ],
            language: Some("en".to_owned()),
            processing_duration_ms: 37,
        };

        let (lines, elapsed_ms) = worker_lines(request_id, event, Duration::from_millis(90))
            .expect("the matching shipped-worker response must be accepted");

        assert_eq!(application_text(&lines), "Damage +25%\n12:45 / 99");
        assert_eq!(elapsed_ms, 37.0);
    }

    #[test]
    fn shipped_worker_no_text_is_a_successful_empty_recognition() {
        let request_id = RequestId::new();
        let event = OcrWorkerEvent::Failed {
            request_id,
            kind: OcrFailureKind::NoText,
            message: "No text was found.".to_owned(),
        };

        let (lines, elapsed_ms) = worker_lines(request_id, event, Duration::from_millis(11))
            .expect("a blank fixture is a valid OCR result");

        assert!(application_text(&lines).is_empty());
        assert_eq!(elapsed_ms, 11.0);
    }

    #[test]
    fn shipped_worker_rejects_a_response_for_another_request() {
        let expected = RequestId::new();
        let event = OcrWorkerEvent::Cancelled {
            request_id: RequestId::new(),
        };

        let error = worker_lines(expected, event, Duration::from_millis(1)).unwrap_err();

        assert!(error.to_string().contains("unexpected OCR request"));
    }
}
