use std::{
    cell::RefCell,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rust_model_manager::{
    BuiltInCatalog, CancelToken, DownloadProgress, HttpFetcher, InstallPhase, ModelDescriptor,
    ModelInstallError, ModelInstaller, ModelTier,
};
use rust_platform_windows::{SingleInstanceGuard, WorkerJob};
use rust_protocol::ModelSummary;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

pub(crate) const HELPER_ARG: &str = "--model-io-helper";
const REQUEST_LIMIT: usize = 1024;
const REPLY_LIMIT: usize = 64 * 1024;
const ENSURE_IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);
const INVENTORY_IDLE_LIMIT: Duration = Duration::from_secs(15);
const REMOVE_IDLE_LIMIT: Duration = Duration::from_secs(30);
const EXIT_LIMIT: Duration = Duration::from_secs(10);
const PREVIOUS_EXIT_LIMIT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
pub(crate) enum ModelIoRequest {
    Inventory { selected_model_id: String },
    Ensure { catalog_id: String },
    Remove { catalog_id: String },
}

#[derive(Serialize, Deserialize)]
pub(crate) enum ModelIoResult {
    Inventory { models: Vec<ModelSummary> },
    Installed,
    Removed { removed_bytes: u64 },
}

impl ModelIoRequest {
    fn idle_limit(&self) -> Duration {
        match self {
            Self::Inventory { .. } => INVENTORY_IDLE_LIMIT,
            Self::Ensure { .. } => ENSURE_IDLE_LIMIT,
            Self::Remove { .. } => REMOVE_IDLE_LIMIT,
        }
    }

    fn accepts(&self, result: &ModelIoResult) -> bool {
        matches!(
            (self, result),
            (Self::Inventory { .. }, ModelIoResult::Inventory { .. })
                | (Self::Ensure { .. }, ModelIoResult::Installed)
                | (Self::Remove { .. }, ModelIoResult::Removed { .. })
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Downloading,
    Verifying,
    Installing,
    Ready,
}

impl From<InstallPhase> for Phase {
    fn from(phase: InstallPhase) -> Self {
        match phase {
            InstallPhase::Downloading => Self::Downloading,
            InstallPhase::Verifying => Self::Verifying,
            InstallPhase::Installing => Self::Installing,
            InstallPhase::Ready => Self::Ready,
        }
    }
}

impl From<Phase> for InstallPhase {
    fn from(phase: Phase) -> Self {
        match phase {
            Phase::Downloading => Self::Downloading,
            Phase::Verifying => Self::Verifying,
            Phase::Installing => Self::Installing,
            Phase::Ready => Self::Ready,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum HelperEvent {
    Activity,
    Progress {
        phase: Phase,
        bytes_received: u64,
        total_bytes: u64,
    },
    Finished(std::result::Result<ModelIoResult, String>),
}

#[derive(Default)]
pub(crate) struct ModelIo {
    // Even after a timeout the old process must exit before another request.
    pending: Option<OwnedHelper>,
}

struct OwnedHelper {
    child: Child,
    job: Option<WorkerJob>,
}

impl OwnedHelper {
    fn terminate(&mut self) {
        // Close the nested job even when a direct kill fails. The process
        // handle stays available for try_wait until termination is confirmed.
        drop(self.job.take());
        let _ = self.child.kill();
    }
}

impl Drop for OwnedHelper {
    fn drop(&mut self) {
        if self.job.is_some() {
            self.terminate();
        }
    }
}

impl ModelIo {
    pub(crate) fn execute(
        &mut self,
        request: ModelIoRequest,
        cancellation: &CancelToken,
        progress: impl FnMut(DownloadProgress),
    ) -> Result<ModelIoResult> {
        let started_waiting = Instant::now();
        while let Some(helper) = &mut self.pending {
            if cancellation.is_cancelled() {
                return Err(ModelInstallError::Cancelled.into());
            }
            if helper.child.try_wait()?.is_some() {
                self.pending = None;
                break;
            }
            let remaining = PREVIOUS_EXIT_LIMIT.saturating_sub(started_waiting.elapsed());
            ensure!(
                !remaining.is_zero(),
                "The previous speech model operation is still stopping."
            );
            thread::sleep(POLL_INTERVAL.min(remaining));
        }
        if cancellation.is_cancelled() {
            return Err(ModelInstallError::Cancelled.into());
        }
        let request_frame = encode_frame(&request, REQUEST_LIMIT)?;
        let result = self
            .spawn(request_frame)
            .and_then(|events| self.monitor(events, request.idle_limit(), cancellation, progress));
        match result {
            Ok(reply) => {
                if let Some(mut helper) = self.pending.take() {
                    drop(helper.job.take());
                }
                let reply = reply.map_err(anyhow::Error::msg)?;
                ensure!(request.accepts(&reply), "Unexpected speech model result.");
                Ok(reply)
            }
            Err(error) => {
                if let Some(helper) = &mut self.pending {
                    helper.terminate();
                }
                Err(error)
            }
        }
    }

    fn spawn(&mut self, request: Vec<u8>) -> Result<Receiver<Result<HelperEvent>>> {
        let job = WorkerJob::new().map_err(anyhow::Error::msg)?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(HELPER_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn().context("Start the speech model helper")?;
        let helper = self.pending.insert(OwnedHelper {
            child,
            job: Some(job),
        });
        helper
            .job
            .as_ref()
            .expect("the new helper owns its job")
            .assign(&helper.child)
            .map_err(anyhow::Error::msg)
            .context("Contain the speech model helper in its own job")?;

        let stdin = helper.child.stdin.take().context("Missing helper stdin")?;
        let stdout = helper
            .child
            .stdout
            .take()
            .context("Missing helper stdout")?;
        let (sender, events) = mpsc::sync_channel(8);
        // No request can reach the helper before its job owns the child.
        // Neither the stdin write nor the stdout read blocks supervision.
        thread::Builder::new()
            .name("speech-model-helper-pipe".into())
            .spawn(move || {
                if let Err(error) = exchange(stdin, stdout, &request, &sender) {
                    let _ = sender.send(Err(error));
                }
            })
            .context("Start the speech model helper pipe")?;
        Ok(events)
    }

    fn monitor(
        &mut self,
        events: Receiver<Result<HelperEvent>>,
        idle_limit: Duration,
        cancellation: &CancelToken,
        mut progress: impl FnMut(DownloadProgress),
    ) -> Result<std::result::Result<ModelIoResult, String>> {
        let helper = self.pending.as_mut().expect("the helper was started");
        let mut activity = Instant::now();
        let mut downloaded = 0;
        let mut terminal = None;
        let mut closed = false;
        loop {
            if cancellation.is_cancelled() {
                return Err(ModelInstallError::Cancelled.into());
            }
            if let Some(exit) = helper.child.try_wait()? {
                ensure!(exit.success(), "The speech model helper exited: {exit}");
                if closed {
                    return terminal
                        .map(|(_, result)| result)
                        .context("The speech model helper exited without a result");
                }
            }
            if let Some((at, _)) = &terminal {
                ensure!(
                    Instant::now().saturating_duration_since(*at) < EXIT_LIMIT,
                    "The speech model helper did not exit after reporting its result."
                );
            } else {
                ensure!(
                    activity.elapsed() < idle_limit,
                    "The speech model operation made no progress for {} seconds.",
                    idle_limit.as_secs()
                );
            }

            if closed {
                thread::sleep(POLL_INTERVAL);
                continue;
            }
            match events.recv_timeout(POLL_INTERVAL) {
                Ok(event) => {
                    let event = event?;
                    ensure!(
                        terminal.is_none(),
                        "The speech model helper sent data after its result."
                    );
                    match event {
                        HelperEvent::Activity => activity = Instant::now(),
                        HelperEvent::Progress {
                            phase,
                            bytes_received,
                            total_bytes,
                        } => {
                            if phase == Phase::Downloading {
                                if bytes_received > downloaded {
                                    activity = Instant::now();
                                }
                                downloaded = bytes_received;
                            }
                            progress(DownloadProgress {
                                phase: phase.into(),
                                bytes_received,
                                total_bytes,
                            });
                        }
                        HelperEvent::Finished(result) => terminal = Some((Instant::now(), result)),
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    ensure!(
                        terminal.is_some(),
                        "The speech model helper closed its output without a result."
                    );
                    closed = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

fn exchange(
    mut stdin: ChildStdin,
    stdout: ChildStdout,
    request: &[u8],
    events: &SyncSender<Result<HelperEvent>>,
) -> Result<()> {
    stdin
        .write_all(request)
        .context("Send speech model request")?;
    drop(stdin);
    let mut stdout = BufReader::new(stdout);
    while let Some(event) = read_frame(&mut stdout, REPLY_LIMIT)? {
        if events.send(Ok(event)).is_err() {
            break;
        }
    }
    Ok(())
}

fn read_frame<T: DeserializeOwned>(reader: &mut impl BufRead, limit: usize) -> Result<Option<T>> {
    let mut frame = Vec::new();
    if reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut frame)?
        == 0
    {
        return Ok(None);
    }
    ensure!(
        frame.len() <= limit,
        "Speech model frame exceeds its byte limit."
    );
    ensure!(frame.pop() == Some(b'\n'), "Incomplete speech model frame.");
    serde_json::from_slice(&frame)
        .map(Some)
        .context("Decode speech model frame")
}

fn encode_frame(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut frame = serde_json::to_vec(value)?;
    ensure!(
        frame.len() < limit,
        "Speech model frame exceeds its byte limit."
    );
    frame.push(b'\n');
    Ok(frame)
}

pub(crate) fn run_helper() -> Result<()> {
    let mut stdin = io::stdin().lock();
    let request = read_frame(&mut stdin, REQUEST_LIMIT)?.context("Missing speech model request")?;
    ensure!(
        read_frame::<ModelIoRequest>(&mut stdin, REQUEST_LIMIT)?.is_none(),
        "Expected exactly one speech model request."
    );
    let stdout = io::stdout().lock();
    let output = RefCell::new(HelperOutput {
        writer: stdout,
        failure: None,
        last_progress: None,
        last_activity: None,
    });
    let outcome = handle_request(request, &output).map_err(|error| format!("{error:#}"));
    let mut output = output.into_inner();
    if let Some(error) = output.failure.take() {
        return Err(error);
    }
    output.send(&HelperEvent::Finished(outcome));
    if let Some(error) = output.failure {
        return Err(error);
    }
    Ok(())
}

struct HelperOutput<W> {
    writer: W,
    failure: Option<anyhow::Error>,
    last_progress: Option<(Phase, Instant)>,
    last_activity: Option<Instant>,
}

impl<W: Write> HelperOutput<W> {
    fn send(&mut self, event: &HelperEvent) {
        if self.failure.is_none() {
            self.failure = (|| {
                self.writer.write_all(&encode_frame(event, REPLY_LIMIT)?)?;
                self.writer.flush()?;
                Ok(())
            })()
            .err();
        }
    }

    fn activity(&mut self) {
        if self
            .last_activity
            .is_none_or(|last| last.elapsed() >= ACTIVITY_INTERVAL)
        {
            self.last_activity = Some(Instant::now());
            self.send(&HelperEvent::Activity);
        }
    }

    fn progress(&mut self, progress: DownloadProgress) {
        let phase = Phase::from(progress.phase);
        if self
            .last_progress
            .is_none_or(|(last, at)| last != phase || at.elapsed() >= PROGRESS_INTERVAL)
        {
            self.last_progress = Some((phase, Instant::now()));
            self.send(&HelperEvent::Progress {
                phase,
                bytes_received: progress.bytes_received,
                total_bytes: progress.total_bytes,
            });
        }
    }
}

fn handle_request(
    request: ModelIoRequest,
    output: &RefCell<HelperOutput<impl Write>>,
) -> Result<ModelIoResult> {
    let models_root = crate::application_data_root().join("models");
    let _guard = lock_profile_models(&models_root)?;
    let installer = ModelInstaller::new(models_root);
    let catalog = BuiltInCatalog::load()?;
    let activity = || output.borrow_mut().activity();
    match request {
        ModelIoRequest::Inventory { selected_model_id } => {
            let models = catalog
                .models
                .iter()
                .map(|model| {
                    let installed = installer
                        .is_installed_with_activity(model, activity)
                        .with_context(|| format!("Check speech model {}", model.id))?;
                    activity();
                    Ok(ModelSummary {
                        catalog_id: model.id.clone(),
                        display_name: model.display_name.clone(),
                        description: model.description.clone(),
                        size_bytes: model.artifact.bytes,
                        installed,
                        selected: model.id == selected_model_id,
                        recommended: model.tier == ModelTier::Recommended,
                        supports_speech_translation: model.supports_speech_translation,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(ModelIoResult::Inventory { models })
        }
        ModelIoRequest::Ensure { catalog_id } => {
            let model = catalog
                .find(&catalog_id)
                .with_context(|| format!("unknown model: {catalog_id}"))?;
            try_adopt_existing_windows_model(&installer, model);
            let fetcher = HttpFetcher::new("model-manager")?;
            installer.ensure_installed_with_activity(
                model,
                &fetcher,
                |progress| output.borrow_mut().progress(progress),
                activity,
            )?;
            Ok(ModelIoResult::Installed)
        }
        ModelIoRequest::Remove { catalog_id } => {
            let model = catalog
                .find(&catalog_id)
                .with_context(|| format!("unknown model: {catalog_id}"))?;
            let removed_bytes = installer.remove(model)?.removed_bytes;
            Ok(ModelIoResult::Removed { removed_bytes })
        }
    }
}

fn lock_profile_models(root: &Path) -> Result<SingleInstanceGuard> {
    // Use a kernel object so checking an installed model does not require
    // write access to its directory. The handle dies with the helper.
    let path = canonical_profile_path(root)?;
    let digest = Sha256::digest(path.to_string_lossy().to_lowercase().as_bytes());
    let name = format!(r"Global\SayFlex.SpeechModels.{digest:x}");
    SingleInstanceGuard::acquire_exclusive(&name)
        .map_err(anyhow::Error::msg)
        .context("Open the speech model profile lock")?
        .context("Another speech model operation is still using this profile.")
}

fn canonical_profile_path(root: &Path) -> io::Result<PathBuf> {
    // Resolve directory aliases even when the profile or its models folder
    // does not exist yet. A read-only inventory need not create either one.
    let mut directory = root;
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(directory) {
            Ok(mut parent) => {
                parent.extend(missing.into_iter().rev());
                return Ok(parent);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) = (directory.parent(), directory.file_name()) else {
                    return Err(error);
                };
                missing.push(name);
                directory = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Reuses the model the earlier Windows application already verified, without
/// copying or modifying it.
fn try_adopt_existing_windows_model(installer: &ModelInstaller, model: &ModelDescriptor) {
    if rust_app_core::product::is_test_build() {
        return;
    }
    let destination = installer.model_path(model);
    if destination.exists() {
        return;
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let existing = Path::new(&local)
        .join("Keyboop")
        .join("models")
        .join(&model.artifact.file_name);
    if fs::metadata(&existing).is_ok_and(|metadata| metadata.len() == model.artifact.bytes)
        && let Err(error) = fs::hard_link(&existing, &destination)
    {
        eprintln!(
            "could not adopt existing model {}: {error}",
            existing.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{HelperEvent, ModelIoRequest, ModelIoResult, encode_frame, read_frame};

    #[test]
    fn oversized_and_unterminated_frames_are_rejected() {
        let mut oversized = Cursor::new(b"\"Activity\"\n");
        assert!(read_frame::<HelperEvent>(&mut oversized, 8).is_err());
        let mut partial = Cursor::new(b"\"Activity\"");
        assert!(read_frame::<HelperEvent>(&mut partial, 32).is_err());
        let mut empty = Cursor::new(b"");
        assert!(read_frame::<HelperEvent>(&mut empty, 32).unwrap().is_none());
    }

    #[test]
    fn a_terminal_result_must_match_the_request_kind() {
        let request = ModelIoRequest::Remove {
            catalog_id: "model".into(),
        };
        let reply = HelperEvent::Finished(Ok(ModelIoResult::Removed { removed_bytes: 12 }));
        let frame = encode_frame(&reply, 256).unwrap();
        let decoded = read_frame::<HelperEvent>(&mut Cursor::new(frame), 256).unwrap();
        let Some(HelperEvent::Finished(Ok(result))) = decoded else {
            panic!("expected a terminal removal result");
        };
        assert!(request.accepts(&result));
        assert!(
            !ModelIoRequest::Ensure {
                catalog_id: "model".into()
            }
            .accepts(&result)
        );
    }
}
