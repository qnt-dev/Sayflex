#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    env,
    io::{self, BufRead, BufReader, BufWriter, Write},
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use anyhow::{Context, Result, anyhow};
#[cfg(feature = "screen-translation")]
use oar_ocr_core::core::OrtGlobalThreadPoolOptions;
use rust_ocr_engine::{
    CancellationToken, MAX_OCR_IMAGE_BYTES, OcrEngine, OcrError, decode_rgba_request,
};
#[cfg(feature = "screen-translation")]
use rust_ocr_engine::{PpOcrAdapter, PpOcrModelPaths};
use rust_protocol::{
    OcrFailureKind, OcrWireCommand, OcrWorkerCommand, OcrWorkerEvent, PROTOCOL_VERSION, RequestId,
};

// A full RGBA image encoded as padded Base64, plus the JSON envelope.
const MAX_OCR_COMMAND_BYTES: usize = MAX_OCR_IMAGE_BYTES.div_ceil(3) * 4 + 16 * 1024;

#[derive(Clone)]
struct EventWriter {
    events: Sender<OcrWorkerEvent>,
}

impl EventWriter {
    fn stdout() -> Result<(Self, JoinHandle<()>)> {
        let (events, receiver) = mpsc::channel::<OcrWorkerEvent>();
        let output_thread = thread::Builder::new()
            .name("ocr-worker-json-output".to_owned())
            .spawn(move || {
                let stdout = io::stdout();
                let mut writer = BufWriter::new(stdout.lock());
                for event in receiver {
                    if serde_json::to_writer(&mut writer, &event).is_err()
                        || writer.write_all(b"\n").is_err()
                        || writer.flush().is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok((Self { events }, output_thread))
    }

    fn send(&self, event: OcrWorkerEvent) -> Result<()> {
        self.events
            .send(event)
            .map_err(|error| anyhow!("OCR event stream closed: {error}"))
    }

    #[cfg(test)]
    fn test_channel() -> (Self, mpsc::Receiver<OcrWorkerEvent>) {
        let (events, receiver) = mpsc::channel();
        (Self { events }, receiver)
    }
}

struct ActiveRequest {
    request_id: RequestId,
    generation: u64,
    cancellation: CancellationToken,
}

struct RecognitionJob {
    active: ActiveRequest,
    width: u32,
    height: u32,
    stride: u32,
    rgba_base64: EncodedPixels,
    language_policy: rust_protocol::OcrLanguagePolicy,
}

enum EncodedPixels {
    InCommand { line: String, span: Range<usize> },
    Owned(String),
}

impl EncodedPixels {
    fn as_str(&self) -> &str {
        match self {
            Self::InCommand { line, span } => &line[span.clone()],
            Self::Owned(encoded) => encoded,
        }
    }
}

enum CommandLine {
    Bytes(Vec<u8>),
    TooLong,
}

fn read_command_line(reader: &mut impl BufRead, limit: usize) -> io::Result<Option<CommandLine>> {
    let mut bytes = Vec::new();
    loop {
        let buffer = match reader.fill_buf() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if buffer.is_empty() {
            return Ok((!bytes.is_empty()).then_some(CommandLine::Bytes(bytes)));
        }

        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let data_len = newline.unwrap_or(buffer.len());
        let consumed = data_len + usize::from(newline.is_some());
        if data_len > limit - bytes.len() {
            drop(bytes);
            reader.consume(consumed);
            if newline.is_none() {
                reader.skip_until(b'\n')?;
            }
            return Ok(Some(CommandLine::TooLong));
        }

        let total = bytes.len() + data_len;
        if total > bytes.capacity() {
            let capacity = bytes.capacity().saturating_mul(2).max(total).min(limit);
            bytes
                .try_reserve_exact(capacity - bytes.len())
                .map_err(io::Error::other)?;
        }
        bytes.extend_from_slice(&buffer[..data_len]);
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(Some(CommandLine::Bytes(bytes)));
        }
    }
}

fn parse_command(line: String) -> Result<OcrWireCommand<EncodedPixels>, serde_json::Error> {
    if let Ok(command) = serde_json::from_str::<OcrWireCommand<&str>>(&line) {
        // Store an offset, so the input buffer can move to the inference
        // queue without a second allocation for its large Base64 field.
        let located = command.map_pixels(|encoded| {
            let span = (encoded.as_ptr() as usize)
                .checked_sub(line.as_ptr() as usize)
                .and_then(|start| start.checked_add(encoded.len()).map(|end| start..end))
                .filter(|span| line.get(span.clone()).is_some());
            span.ok_or_else(|| encoded.to_owned())
        });
        return Ok(located.map_pixels(|located| match located {
            Ok(span) => EncodedPixels::InCommand { line, span },
            Err(encoded) => EncodedPixels::Owned(encoded),
        }));
    }
    // Escaped JSON strings cannot borrow from their source bytes. Accept the
    // older owned representation for those commands.
    serde_json::from_str::<OcrWorkerCommand>(&line)
        .map(|command| command.map_pixels(EncodedPixels::Owned))
}

#[derive(Default)]
struct RecognitionQueue {
    active: Option<ActiveRequest>,
    pending: Option<RecognitionJob>,
    shutdown: bool,
}

struct RuntimeInner {
    engine: Option<OcrEngine>,
    writer: EventWriter,
    queue: Mutex<RecognitionQueue>,
    queue_changed: Condvar,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    next_generation: AtomicU64,
}

#[derive(Clone)]
struct WorkerRuntime {
    inner: Arc<RuntimeInner>,
}

impl WorkerRuntime {
    fn new(engine: Option<OcrEngine>, writer: EventWriter) -> Self {
        let runtime = Self {
            inner: Arc::new(RuntimeInner {
                engine,
                writer,
                queue: Mutex::new(RecognitionQueue::default()),
                queue_changed: Condvar::new(),
                worker_thread: Mutex::new(None),
                next_generation: AtomicU64::new(1),
            }),
        };
        let worker_runtime = runtime.clone();
        let worker = thread::Builder::new()
            .name("ocr-inference".to_owned())
            .spawn(move || worker_runtime.run_queue())
            .expect("could not start the OCR inference thread");
        *lock(&runtime.inner.worker_thread) = Some(worker);
        runtime
    }

    #[cfg(test)]
    fn unavailable(writer: EventWriter) -> Self {
        Self::new(None, writer)
    }

    fn handle(&self, command: OcrWireCommand<EncodedPixels>) -> bool {
        match command {
            OcrWireCommand::Recognize {
                request_id,
                width,
                height,
                stride,
                pixel_format: _,
                language_policy,
                rgba_base64,
            } => {
                let generation = self.inner.next_generation.fetch_add(1, Ordering::Relaxed);
                let cancellation = CancellationToken::new();
                let job = RecognitionJob {
                    active: ActiveRequest {
                        request_id,
                        generation,
                        cancellation: cancellation.clone(),
                    },
                    width,
                    height,
                    stride,
                    rgba_base64,
                    language_policy,
                };
                let replaced = {
                    let mut queue = lock(&self.inner.queue);
                    if queue.shutdown {
                        return false;
                    }
                    queue.pending.replace(job)
                };
                if let Some(replaced) = replaced {
                    replaced.active.cancellation.cancel();
                    let _ = self.inner.writer.send(OcrWorkerEvent::Cancelled {
                        request_id: replaced.active.request_id,
                    });
                }
                self.inner.queue_changed.notify_one();
                true
            }
            OcrWireCommand::Cancel { request_id } => {
                let pending_cancelled = {
                    let mut queue = lock(&self.inner.queue);
                    let active_cancelled = queue
                        .active
                        .as_ref()
                        .is_some_and(|active| active.request_id == request_id);
                    if let Some(active) = queue
                        .active
                        .as_ref()
                        .filter(|active| active.request_id == request_id)
                    {
                        active.cancellation.cancel();
                    }
                    let pending_cancelled = if queue
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.active.request_id == request_id)
                        && let Some(pending) = queue.pending.take()
                    {
                        pending.active.cancellation.cancel();
                        true
                    } else {
                        false
                    };
                    pending_cancelled && !active_cancelled
                };
                if pending_cancelled {
                    let _ = self
                        .inner
                        .writer
                        .send(OcrWorkerEvent::Cancelled { request_id });
                }
                true
            }
            OcrWireCommand::Shutdown => {
                self.shutdown();
                false
            }
        }
    }

    fn run_queue(&self) {
        loop {
            let job = {
                let mut queue = lock(&self.inner.queue);
                while queue.pending.is_none() && !queue.shutdown {
                    queue = self
                        .inner
                        .queue_changed
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
                if queue.shutdown {
                    return;
                }
                let job = queue.pending.take().expect("pending OCR job disappeared");
                queue.active = Some(ActiveRequest {
                    request_id: job.active.request_id,
                    generation: job.active.generation,
                    cancellation: job.active.cancellation.clone(),
                });
                job
            };
            self.process_recognition(
                job.active.request_id,
                job.active.generation,
                job.width,
                job.height,
                job.stride,
                job.rgba_base64,
                job.language_policy,
                job.active.cancellation,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_recognition(
        &self,
        request_id: RequestId,
        generation: u64,
        width: u32,
        height: u32,
        stride: u32,
        rgba_base64: EncodedPixels,
        language_policy: rust_protocol::OcrLanguagePolicy,
        cancellation: CancellationToken,
    ) {
        // The inference loop is serialized, so these markers identify the
        // adapter's diagnostics even when successive images have the same size.
        eprintln!(
            "ocr_job request={request_id} generation={generation} stage=started dimensions={width}x{height}"
        );
        let started = Instant::now();
        // One bad image must not end the only inference thread: the process
        // would stay alive and never answer again.
        let result = catch_unwind(AssertUnwindSafe(|| {
            let image = if cancellation.is_cancelled() {
                Err(OcrError::Cancelled)
            } else {
                decode_rgba_request(width, height, stride, rgba_base64.as_str())
            };
            drop(rgba_base64);
            image.and_then(|image| {
                if cancellation.is_cancelled() {
                    return Err(OcrError::Cancelled);
                }
                self.inner
                    .engine
                    .as_ref()
                    .ok_or(OcrError::ModelUnavailable)?
                    .recognize(&image, &language_policy, &cancellation)
            })
        }))
        .unwrap_or(Err(OcrError::Engine));

        let current = self.finish_if_current(request_id, generation);
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let outcome = match (&result, current) {
            (_, false) => "discarded",
            (Ok(_), true) => "recognized",
            (Err(OcrError::Cancelled), true) => "cancelled",
            (Err(_), true) => "failed",
        };
        eprintln!(
            "ocr_job request={request_id} generation={generation} stage=finished outcome={outcome} duration_ms={elapsed_ms}"
        );
        if !current {
            return;
        }
        match result {
            Ok(document) => {
                let average_confidence = if document.lines.is_empty() {
                    0
                } else {
                    document
                        .lines
                        .iter()
                        .map(|line| u64::from(line.confidence_milli))
                        .sum::<u64>()
                        / document.lines.len() as u64
                };
                eprintln!(
                    "ocr request={request_id} dimensions={width}x{height} lines={} confidence_milli={average_confidence} duration_ms={elapsed_ms}",
                    document.lines.len()
                );
                let _ = self.inner.writer.send(OcrWorkerEvent::Recognized {
                    request_id,
                    lines: document.lines,
                    language: document.language,
                    processing_duration_ms: elapsed_ms,
                });
            }
            Err(OcrError::Cancelled) => {
                let _ = self
                    .inner
                    .writer
                    .send(OcrWorkerEvent::Cancelled { request_id });
            }
            Err(error) => {
                eprintln!(
                    "ocr request={request_id} dimensions={width}x{height} failure={} duration_ms={elapsed_ms}",
                    failure_label(error)
                );
                let _ = self.inner.writer.send(OcrWorkerEvent::Failed {
                    request_id,
                    kind: failure_kind(error),
                    message: error_message(error).to_owned(),
                });
            }
        }
    }

    fn finish_if_current(&self, request_id: RequestId, generation: u64) -> bool {
        let mut queue = lock(&self.inner.queue);
        if queue.active.as_ref().is_some_and(|active| {
            active.request_id == request_id && active.generation == generation
        }) {
            queue.active = None;
            true
        } else {
            false
        }
    }

    fn shutdown(&self) {
        let cancelled = {
            let mut queue = lock(&self.inner.queue);
            queue.shutdown = true;
            let mut cancelled = Vec::with_capacity(1);
            if let Some(active) = queue.active.as_ref() {
                active.cancellation.cancel();
            }
            if let Some(pending) = queue.pending.take() {
                pending.active.cancellation.cancel();
                if queue
                    .active
                    .as_ref()
                    .is_none_or(|active| active.request_id != pending.active.request_id)
                {
                    cancelled.push(pending.active.request_id);
                }
            }
            cancelled
        };
        for request_id in cancelled {
            let _ = self
                .inner
                .writer
                .send(OcrWorkerEvent::Cancelled { request_id });
        }
        self.inner.queue_changed.notify_all();
        if let Some(handle) = lock(&self.inner.worker_thread).take() {
            let _ = handle.join();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

const fn failure_kind(error: OcrError) -> OcrFailureKind {
    match error {
        OcrError::ModelUnavailable => OcrFailureKind::ModelUnavailable,
        OcrError::LanguageUnavailable => OcrFailureKind::LanguageUnavailable,
        OcrError::InvalidImage | OcrError::ImageTooLarge => OcrFailureKind::InvalidImage,
        OcrError::Engine => OcrFailureKind::Engine,
        OcrError::Cancelled => OcrFailureKind::Cancelled,
    }
}

const fn failure_label(error: OcrError) -> &'static str {
    match error {
        OcrError::ModelUnavailable => "model_unavailable",
        OcrError::LanguageUnavailable => "language_unavailable",
        OcrError::InvalidImage => "invalid_image",
        OcrError::ImageTooLarge => "image_too_large",
        OcrError::Engine => "engine",
        OcrError::Cancelled => "cancelled",
    }
}

const fn error_message(error: OcrError) -> &'static str {
    match error {
        OcrError::ModelUnavailable => "The local OCR model is unavailable.",
        OcrError::LanguageUnavailable => "The requested OCR language is unavailable.",
        OcrError::InvalidImage | OcrError::ImageTooLarge => "The captured image is invalid.",
        OcrError::Engine => "The local OCR engine failed.",
        OcrError::Cancelled => "The OCR request was cancelled.",
    }
}

#[cfg(feature = "screen-translation")]
fn configured_engine() -> (Option<OcrEngine>, &'static str) {
    let bundle = rust_model_manager::screen_ocr_bundle();
    let executable = env::current_exe().ok();
    let candidates = ocr_bundle_candidates(
        &bundle.id,
        env::var_os("SAYFLEX_OCR_BUNDLE").map(PathBuf::from),
        executable.as_deref(),
        &rust_app_core::product::data_root(),
    );
    let Some(root) = candidates.into_iter().find(|root| {
        let Some(installer_root) = root.parent().map(PathBuf::from) else {
            return false;
        };
        let installer = rust_model_manager::BundleInstaller::new(installer_root);
        installer.bundle_path(&bundle) == *root && installer.is_installed(&bundle).unwrap_or(false)
    }) else {
        return (None, "ppocrv5-cpu-unavailable");
    };
    // The worker runs one inference job at a time. Share the default-sized
    // ONNX Runtime pools across the detector, orientation model and recognizers.
    match OrtGlobalThreadPoolOptions::new().commit() {
        Ok(true) => {}
        Ok(false) => eprintln!("ocr startup: keeping the existing ONNX Runtime configuration"),
        Err(error) => {
            eprintln!("ocr startup: could not configure shared ONNX Runtime pools: {error}")
        }
    }

    let paths = PpOcrModelPaths::from_bundle_root(root);
    match PpOcrAdapter::load(&paths) {
        Ok(adapter) => (Some(OcrEngine::new(Arc::new(adapter))), "ppocrv5-cpu"),
        Err(_) => (None, "ppocrv5-cpu-unavailable"),
    }
}

#[cfg(feature = "screen-translation")]
fn ocr_bundle_candidates(
    bundle_id: &str,
    override_root: Option<PathBuf>,
    executable: Option<&std::path::Path>,
    data_root: &std::path::Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(3);
    if let Some(root) = override_root {
        candidates.push(root);
    }
    if let Some(application_root) = executable.and_then(std::path::Path::parent) {
        candidates.push(application_root.join("ocr-models").join(bundle_id));
    }
    candidates.push(data_root.join("ocr-models").join(bundle_id));
    candidates.dedup();
    candidates
}

#[cfg(feature = "screen-translation")]
fn install_ocr_models() -> Result<()> {
    let bundle = rust_model_manager::screen_ocr_bundle();
    let root = env::var_os("SAYFLEX_OCR_BUNDLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            rust_app_core::product::data_root()
                .join("ocr-models")
                .join(&bundle.id)
        });
    let installer_root = root
        .parent()
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("the OCR bundle path has no parent"))?;
    let installer = rust_model_manager::BundleInstaller::new(installer_root);
    if installer.bundle_path(&bundle) != root {
        return Err(anyhow!(
            "the OCR bundle path does not match its catalog identity"
        ));
    }
    if let Err(error) = installer.remove_abandoned_downloads([bundle.id.as_str()]) {
        eprintln!("ocr_model_install abandoned_downloads=kept error={error}");
    }
    let fetcher = rust_model_manager::HttpFetcher::new("ocr-models")?;
    let mut last_phase = None;
    let mut last_progress_bucket = u64::MAX;
    installer.ensure_installed(&bundle, &fetcher, |progress| {
        let progress_bucket = progress
            .bytes_received
            .saturating_mul(20)
            .checked_div(progress.total_bytes.max(1))
            .unwrap_or(0);
        if last_phase != Some(progress.phase) || last_progress_bucket != progress_bucket {
            eprintln!(
                "ocr_model_install phase={:?} bytes_received={} total_bytes={}",
                progress.phase, progress.bytes_received, progress.total_bytes
            );
            last_phase = Some(progress.phase);
            last_progress_bucket = progress_bucket;
        }
    })?;
    Ok(())
}

#[cfg(not(feature = "screen-translation"))]
fn configured_engine() -> (Option<OcrEngine>, &'static str) {
    let _ = PathBuf::new();
    (None, "disabled")
}

fn main() -> Result<()> {
    rust_platform_windows::configure_safe_dll_search()?;
    #[cfg(feature = "screen-translation")]
    if env::args().any(|argument| argument == "--install-models") {
        install_ocr_models()?;
        return Ok(());
    }
    if env::args().any(|argument| argument == "--build-id") {
        println!("{}", rust_protocol::BUILD_COMMIT);
        return Ok(());
    }
    if env::args().any(|argument| argument == "--protocol-version") {
        println!("{PROTOCOL_VERSION}");
        return Ok(());
    }

    let (writer, output_thread) = EventWriter::stdout()?;
    let (engine, engine_name) = configured_engine();
    writer.send(OcrWorkerEvent::Ready {
        protocol_version: PROTOCOL_VERSION,
        engine: engine_name.to_owned(),
    })?;
    let runtime = WorkerRuntime::new(engine, writer.clone());
    let stdin = io::stdin();
    let mut input = BufReader::new(stdin.lock());
    while let Some(line) = read_command_line(&mut input, MAX_OCR_COMMAND_BYTES)
        .context("failed to read OCR command")?
    {
        let CommandLine::Bytes(bytes) = line else {
            eprintln!("ocr invalid_command reason=frame_too_large");
            continue;
        };
        let Ok(line) = String::from_utf8(bytes) else {
            eprintln!("ocr invalid_command reason=invalid_utf8");
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(command) = parse_command(line) else {
            eprintln!("ocr invalid_command");
            continue;
        };
        if !runtime.handle(command) {
            break;
        }
    }
    runtime.shutdown();
    drop(runtime);
    drop(writer);
    output_thread
        .join()
        .map_err(|_| anyhow!("OCR output thread panicked"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        io::BufReader,
        path::{Path, PathBuf},
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use base64::Engine as _;
    use image::{Rgba, RgbaImage};
    use rust_ocr_engine::{CancellationToken, InferenceAdapter, OcrDocument, OcrError};
    use rust_protocol::{
        OcrFailureKind, OcrLanguagePolicy, OcrLine, OcrPixelFormat, OcrWireCommand, OcrWorkerEvent,
        PhysicalRect, RequestId,
    };

    use super::{
        CommandLine, EncodedPixels, EventWriter, WorkerRuntime, ocr_bundle_candidates,
        parse_command, read_command_line,
    };

    #[test]
    fn oversized_ocr_frames_do_not_discard_the_next_command() {
        let mut input = BufReader::with_capacity(3, &b"abcd\n0123456789\nab\r\nend"[..]);
        assert!(matches!(
            read_command_line(&mut input, 4).unwrap(),
            Some(CommandLine::Bytes(bytes)) if bytes.as_slice() == b"abcd"
        ));
        assert!(matches!(
            read_command_line(&mut input, 4).unwrap(),
            Some(CommandLine::TooLong)
        ));
        assert!(matches!(
            read_command_line(&mut input, 4).unwrap(),
            Some(CommandLine::Bytes(bytes)) if bytes.as_slice() == b"ab\r"
        ));
        assert!(matches!(
            read_command_line(&mut input, 4).unwrap(),
            Some(CommandLine::Bytes(bytes)) if bytes.as_slice() == b"end"
        ));
        assert!(read_command_line(&mut input, 4).unwrap().is_none());
    }

    #[test]
    fn an_unterminated_oversized_ocr_frame_is_discarded_at_eof() {
        let mut input = BufReader::with_capacity(2, &b"0123456789"[..]);
        assert!(matches!(
            read_command_line(&mut input, 2).unwrap(),
            Some(CommandLine::TooLong)
        ));
        assert!(read_command_line(&mut input, 2).unwrap().is_none());
    }

    struct FixtureAdapter;

    impl InferenceAdapter for FixtureAdapter {
        fn recognize(
            &self,
            _image: &RgbaImage,
            _language_policy: &OcrLanguagePolicy,
            _cancellation: &CancellationToken,
        ) -> Result<OcrDocument, OcrError> {
            Ok(OcrDocument {
                lines: vec![OcrLine {
                    quad: None,
                    text: "recognized".to_owned(),
                    bounds: PhysicalRect {
                        x: 1,
                        y: 2,
                        width: 3,
                        height: 4,
                    },
                    confidence_milli: 950,
                    ocr_readings_disagree: false,
                }],
                language: Some("en".to_owned()),
            })
        }
    }

    struct BlockingAdapter {
        gate: Arc<(Mutex<bool>, Condvar)>,
        started: Arc<(Mutex<bool>, Condvar)>,
    }

    impl InferenceAdapter for BlockingAdapter {
        fn recognize(
            &self,
            _image: &RgbaImage,
            _language_policy: &OcrLanguagePolicy,
            cancellation: &CancellationToken,
        ) -> Result<OcrDocument, OcrError> {
            let (started, started_changed) = &*self.started;
            *started.lock().unwrap() = true;
            started_changed.notify_all();
            let (open, changed) = &*self.gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = changed.wait(open).unwrap();
            }
            if cancellation.is_cancelled() {
                Err(OcrError::Cancelled)
            } else {
                Ok(OcrDocument {
                    lines: Vec::new(),
                    language: None,
                })
            }
        }
    }

    struct SerialAdapter {
        gate: Arc<(Mutex<usize>, Condvar)>,
        started: Arc<(Mutex<usize>, Condvar)>,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    impl InferenceAdapter for SerialAdapter {
        fn recognize(
            &self,
            _image: &RgbaImage,
            _language_policy: &OcrLanguagePolicy,
            cancellation: &CancellationToken,
        ) -> Result<OcrDocument, OcrError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            let (started, changed) = &*self.started;
            *started.lock().unwrap() += 1;
            changed.notify_all();

            let (permits, released) = &*self.gate;
            let mut permits = permits.lock().unwrap();
            while *permits == 0 {
                permits = released.wait(permits).unwrap();
            }
            *permits -= 1;
            self.active.fetch_sub(1, Ordering::SeqCst);
            if cancellation.is_cancelled() {
                Err(OcrError::Cancelled)
            } else {
                Ok(OcrDocument {
                    lines: Vec::new(),
                    language: None,
                })
            }
        }
    }

    fn request(request_id: RequestId, pixels: &str) -> OcrWireCommand<EncodedPixels> {
        OcrWireCommand::Recognize {
            request_id,
            width: 1,
            height: 1,
            stride: 4,
            pixel_format: OcrPixelFormat::Rgba8,
            language_policy: OcrLanguagePolicy::Auto,
            rgba_base64: EncodedPixels::Owned(pixels.to_owned()),
        }
    }

    #[test]
    fn unescaped_pixels_keep_the_original_command_allocation() {
        let original =
            request(RequestId::new(), "AQID/w==").map_pixels(|pixels| pixels.as_str().to_owned());
        let line = serde_json::to_string(&original).unwrap();
        let original_buffer = line.as_ptr();
        let decoded = parse_command(line).unwrap();
        let OcrWireCommand::Recognize { rgba_base64, .. } = decoded else {
            panic!("expected an OCR recognition command");
        };
        assert_eq!(rgba_base64.as_str(), "AQID/w==");
        let EncodedPixels::InCommand { line, .. } = rgba_base64 else {
            panic!("unescaped pixels should borrow the input line");
        };
        assert_eq!(line.as_ptr(), original_buffer);
    }

    #[test]
    fn escaped_base64_is_still_accepted() {
        let original =
            request(RequestId::new(), "AQID/w==").map_pixels(|pixels| pixels.as_str().to_owned());
        let line = serde_json::to_string(&original)
            .unwrap()
            .replace("AQID/w==", r"\u0041QID\/w==");
        let decoded = parse_command(line).unwrap();
        assert_eq!(
            decoded.map_pixels(|pixels| pixels.as_str().to_owned()),
            original
        );
    }

    #[test]
    fn packaged_ocr_models_are_considered_before_per_user_models() {
        let candidates = ocr_bundle_candidates(
            "bundle-id",
            None,
            Some(Path::new(r"C:\Program Files\SayFlex\SayFlex.Ocr.exe")),
            Path::new(r"C:\Users\me\AppData\Local\SayFlex"),
        );
        assert_eq!(
            candidates,
            [
                PathBuf::from(r"C:\Program Files\SayFlex\ocr-models\bundle-id"),
                PathBuf::from(r"C:\Users\me\AppData\Local\SayFlex\ocr-models\bundle-id"),
            ]
        );
    }

    #[test]
    fn invalid_image_is_typed_without_echoing_payload() {
        let (writer, events) = EventWriter::test_channel();
        let runtime = WorkerRuntime::unavailable(writer);
        let request_id = RequestId::new();

        runtime.handle(request(request_id, "private-screen-pixels"));

        let event = events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            event,
            OcrWorkerEvent::Failed {
                request_id,
                kind: OcrFailureKind::InvalidImage,
                message: "The captured image is invalid.".to_owned(),
            }
        );
        assert!(!format!("{event:?}").contains("private-screen-pixels"));
        runtime.shutdown();
    }

    #[test]
    fn a_panic_during_recognition_fails_one_request_and_keeps_serving() {
        struct PanickingOnceAdapter(AtomicUsize);

        impl InferenceAdapter for PanickingOnceAdapter {
            fn recognize(
                &self,
                image: &RgbaImage,
                language_policy: &OcrLanguagePolicy,
                cancellation: &CancellationToken,
            ) -> Result<OcrDocument, OcrError> {
                assert_ne!(
                    self.0.fetch_add(1, Ordering::SeqCst),
                    0,
                    "expected test panic"
                );
                FixtureAdapter.recognize(image, language_policy, cancellation)
            }
        }

        let (writer, events) = EventWriter::test_channel();
        let engine =
            rust_ocr_engine::OcrEngine::new(Arc::new(PanickingOnceAdapter(AtomicUsize::new(0))));
        let runtime = WorkerRuntime::new(Some(engine), writer);
        let pixels = base64::engine::general_purpose::STANDARD.encode([1_u8, 2, 3, 255]);
        let failed = RequestId::new();
        runtime.handle(request(failed, &pixels));
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            OcrWorkerEvent::Failed {
                request_id: failed,
                kind: OcrFailureKind::Engine,
                message: "The local OCR engine failed.".to_owned(),
            }
        );

        let next = RequestId::new();
        runtime.handle(request(next, &pixels));
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            OcrWorkerEvent::Recognized { request_id, .. } if request_id == next
        ));
        runtime.shutdown();
    }

    #[test]
    fn recognized_event_preserves_geometry() {
        let (writer, events) = EventWriter::test_channel();
        let engine = rust_ocr_engine::OcrEngine::new(Arc::new(FixtureAdapter));
        let runtime = WorkerRuntime::new(Some(engine), writer);
        let request_id = RequestId::new();
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(RgbaImage::from_pixel(1, 1, Rgba([1, 2, 3, 255])).as_raw());

        runtime.handle(request(request_id, &pixels));

        let event = events.recv_timeout(Duration::from_secs(2)).unwrap();
        let OcrWorkerEvent::Recognized {
            lines, language, ..
        } = event
        else {
            panic!("expected recognized event");
        };
        assert_eq!(lines[0].bounds.x, 1);
        assert_eq!(language.as_deref(), Some("en"));
        runtime.shutdown();
    }

    #[test]
    fn cancellation_is_reported_only_after_active_inference_has_returned() {
        let (writer, events) = EventWriter::test_channel();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let engine = rust_ocr_engine::OcrEngine::new(Arc::new(BlockingAdapter {
            gate: Arc::clone(&gate),
            started: Arc::clone(&started),
        }));
        let runtime = WorkerRuntime::new(Some(engine), writer);
        let request_id = RequestId::new();
        let pixels = base64::engine::general_purpose::STANDARD.encode([1_u8, 2, 3, 255]);
        runtime.handle(request(request_id, &pixels));
        let (has_started, started_changed) = &*started;
        let guard = has_started.lock().unwrap();
        let (guard, timeout) = started_changed
            .wait_timeout_while(guard, Duration::from_secs(2), |started| !*started)
            .unwrap();
        assert!(!timeout.timed_out());
        drop(guard);
        runtime.handle(OcrWireCommand::Cancel { request_id });

        assert!(events.recv_timeout(Duration::from_millis(50)).is_err());
        let (open, changed) = &*gate;
        *open.lock().unwrap() = true;
        changed.notify_all();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            OcrWorkerEvent::Cancelled { request_id }
        );
        runtime.shutdown();
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn recognition_is_serialized_and_only_the_newest_pending_request_is_kept() {
        let (writer, events) = EventWriter::test_channel();
        let gate = Arc::new((Mutex::new(0), Condvar::new()));
        let started = Arc::new((Mutex::new(0), Condvar::new()));
        let adapter = Arc::new(SerialAdapter {
            gate: Arc::clone(&gate),
            started: Arc::clone(&started),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        });
        let engine = rust_ocr_engine::OcrEngine::new(adapter.clone());
        let runtime = WorkerRuntime::new(Some(engine), writer);
        let pixels = base64::engine::general_purpose::STANDARD.encode([1_u8, 2, 3, 255]);
        let first = RequestId::new();
        let replaced = RequestId::new();
        let newest = RequestId::new();

        runtime.handle(request(first, &pixels));
        let (started_count, changed) = &*started;
        let guard = started_count.lock().unwrap();
        let (guard, timeout) = changed
            .wait_timeout_while(guard, Duration::from_secs(2), |count| *count < 1)
            .unwrap();
        assert!(!timeout.timed_out());
        drop(guard);

        runtime.handle(request(replaced, &pixels));
        runtime.handle(request(newest, &pixels));
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            OcrWorkerEvent::Cancelled {
                request_id: replaced
            }
        );

        let (permits, released) = &*gate;
        *permits.lock().unwrap() += 1;
        released.notify_all();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            OcrWorkerEvent::Recognized { request_id, .. } if request_id == first
        ));

        let guard = started_count.lock().unwrap();
        let (guard, timeout) = changed
            .wait_timeout_while(guard, Duration::from_secs(2), |count| *count < 2)
            .unwrap();
        assert!(!timeout.timed_out());
        drop(guard);
        *permits.lock().unwrap() += 1;
        released.notify_all();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)).unwrap(),
            OcrWorkerEvent::Recognized { request_id, .. } if request_id == newest
        ));
        assert_eq!(adapter.max_active.load(Ordering::SeqCst), 1);
        runtime.shutdown();
    }
}
