#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod block_translation;
mod compact_glossary;
mod compact_pivot;
mod compact_spanish;
mod glossary;
mod glossary_actor;
mod history;
mod history_actor;
mod provider_actor;
mod providers;
mod rewriting;
mod runtime;
mod screen_diagnostics;

use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, BufReader, BufWriter, Write},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow, bail};
use glossary_actor::GlossaryActor;
use history_actor::TranslationHistoryActor;
use runtime::{LlamaRuntimeManager, RUNTIME_DOWNLOAD_BYTES};
use rust_model_manager::{BundleInstaller, CancelToken, HttpFetcher, ModelInstallError};
use rust_protocol::{
    BlockCompletion, GlossaryOrigin, PROTOCOL_VERSION, RequestId, ScreenBlockId, ScreenTextBlock,
    ScreenTranslationDirection, SourceContext, TranslatedScreenBlock, TranslationAttemptReport,
    TranslationBackendCapabilities, TranslationFailureKind, TranslationFailureReport,
    TranslationHistoryEntry, TranslationLanguage, TranslationLanguagePolicy,
    TranslationModelSummary, TranslationProviderEntry, TranslationResult, TranslationTier,
    TranslationWorkerCommand, TranslationWorkerEvent,
};
use rust_translation_engine::{
    RewriteRefused, TranslationCancelled, TranslationCatalog, TranslationEngine, TranslationOutput,
    TranslationPackDescriptor, detect_language_with_policy, detect_screen_prose_language,
    latin_function_word_language, reliable_latin_language, same_script,
    screen_has_english_interface_labels, screen_text_already_in_target,
    translation_operation_timeout,
};

use crate::providers::{Providers, Routed};
use crate::rewriting::RewriteServices;
use crate::{
    block_translation::{BlockTranslationPlan, validate_completed_blocks, validate_partial_block},
    provider_actor::ProviderActorHandle,
};

#[derive(Debug)]
struct TranslationRequestFailure(TranslationFailureReport);

impl std::fmt::Display for TranslationRequestFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0.detail)
    }
}

impl std::error::Error for TranslationRequestFailure {}

fn request_failure(
    kind: TranslationFailureKind,
    detail: impl Into<String>,
    attempts: Vec<TranslationAttemptReport>,
) -> anyhow::Error {
    TranslationRequestFailure(TranslationFailureReport {
        kind,
        provider_id: None,
        retry_after_ms: None,
        required_catalog_id: None,
        detail: detail.into(),
        attempts,
    })
    .into()
}

#[derive(Clone)]
struct EventWriter {
    events: Sender<TranslationWorkerEvent>,
}

impl EventWriter {
    fn start() -> Result<(Self, JoinHandle<()>)> {
        let (events, receiver) = mpsc::channel::<TranslationWorkerEvent>();
        let thread = thread::Builder::new()
            .name("translation-worker-json-output".to_owned())
            .spawn(move || {
                let mut writer = BufWriter::new(io::stdout());
                for event in receiver {
                    if serde_json::to_writer(&mut writer, &event).is_err()
                        || writer.write_all(b"\n").is_err()
                        || writer.flush().is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok((Self { events }, thread))
    }

    fn send(&self, event: &TranslationWorkerEvent) -> Result<()> {
        self.events
            .send(event.clone())
            .map_err(|error| anyhow!("translation event stream closed: {error}"))
    }
}

static NEXT_MODEL_PREPARATION: AtomicU64 = AtomicU64::new(1);

/// A model operation holding the shared worker state. Drop sends the terminal
/// event before another thread can acquire that state and announce new work.
struct ModelPreparation<'a> {
    writer: &'a EventWriter,
    operation_id: u64,
}

impl<'a> ModelPreparation<'a> {
    fn begin(writer: &'a EventWriter) -> Self {
        let operation_id = NEXT_MODEL_PREPARATION.fetch_add(1, Ordering::Relaxed);
        let _ = writer.send(&TranslationWorkerEvent::ModelPreparationStarted { operation_id });
        Self {
            writer,
            operation_id,
        }
    }
}

impl Drop for ModelPreparation<'_> {
    fn drop(&mut self) {
        let _ = self
            .writer
            .send(&TranslationWorkerEvent::ModelPreparationFinished {
                operation_id: self.operation_id,
            });
    }
}

/// Installation commands, run on their own thread.
///
/// Installing a pack downloads the llama.cpp runtime and several gigabytes of
/// weights. Doing that inside the loop that reads standard input stopped the
/// worker from reading anything else for the duration, so neither a
/// cancellation nor a shutdown could reach it.
enum InstallCommand {
    Initialize {
        selected_catalog_id: Option<String>,
        selected_tier: Option<TranslationTier>,
        keep_warm: bool,
        prepare_local_model: bool,
        skip_local_prepare: bool,
    },
    EnsureModel {
        catalog_id: String,
    },
    RemoveModel {
        catalog_id: String,
    },
    SelectModel {
        catalog_id: String,
        keep_warm: bool,
    },
    SetLocalEnabled {
        enabled: bool,
    },
    /// Drops only the resident engine. Selection, provider order and installed
    /// files stay intact so the next local request can prepare it again.
    UnloadResident,
    Shutdown,
}

struct QueuedInstallCommand {
    command: InstallCommand,
    cancels_at_send: u64,
}

impl QueuedInstallCommand {
    fn begin(
        self,
        cancellation: &CancelToken,
        current_cancels: impl FnOnce() -> u64,
    ) -> Option<InstallCommand> {
        if matches!(self.command, InstallCommand::Shutdown) {
            return Some(self.command);
        }
        // Clear cancellation from the previous command before sampling the
        // generation. A cancellation after that sample must stay set for
        // the command we are about to run.
        cancellation.reset();
        command_after_queued_cancellation(self.command, self.cancels_at_send, current_cancels())
    }
}

/// Applies cancellations that happened while a command was waiting in the
/// mailbox. Expensive work and a request to re-enable the local engine may be
/// superseded. Initialization still has to announce Ready, but must no longer
/// prepare a model after cloud-only mode was requested. Disabling and an
/// explicitly confirmed removal are durable control decisions and must not be
/// erased by a later cancellation.
fn command_after_queued_cancellation(
    mut command: InstallCommand,
    cancels_at_send: u64,
    current_cancels: u64,
) -> Option<InstallCommand> {
    if cancels_at_send == current_cancels {
        return Some(command);
    }
    match &mut command {
        InstallCommand::Initialize {
            skip_local_prepare, ..
        } => {
            *skip_local_prepare = true;
            Some(command)
        }
        InstallCommand::EnsureModel { .. }
        | InstallCommand::SelectModel { .. }
        | InstallCommand::SetLocalEnabled { enabled: true } => None,
        InstallCommand::RemoveModel { .. }
        | InstallCommand::SetLocalEnabled { enabled: false }
        | InstallCommand::UnloadResident
        | InstallCommand::Shutdown => Some(command),
    }
}

struct InstallActor {
    commands: Sender<QueuedInstallCommand>,
    cancellation: CancelToken,
    cancels: Arc<AtomicU64>,
}

impl InstallActor {
    fn start(
        state: Arc<Mutex<WorkerState>>,
        writer: EventWriter,
        cancellation: CancelToken,
    ) -> Result<(Self, JoinHandle<()>)> {
        let (commands, requests) = mpsc::channel::<QueuedInstallCommand>();
        let worker_cancellation = cancellation.clone();
        let cancels = Arc::new(AtomicU64::new(0));
        let worker_cancels = Arc::clone(&cancels);
        let thread = thread::Builder::new()
            .name("translation-model-installer".to_owned())
            .spawn(move || {
                for request in requests {
                    if matches!(request.command, InstallCommand::Shutdown) {
                        break;
                    }
                    let mut state = recover_lock(&state);
                    let Some(command) = request.begin(&worker_cancellation, || {
                        worker_cancels.load(Ordering::Acquire)
                    }) else {
                        continue;
                    };
                    let preparation = ModelPreparation::begin(&writer);
                    // Read before the command is consumed: a failure has to say
                    // which row it belongs to, and after this the command is
                    // gone.
                    let installing = installing_catalog_id(&command);
                    let failure_code = install_failure_code(&command);
                    if let Err(error) =
                        run_install(command, &mut state, &writer, preparation.operation_id)
                    {
                        let cancelled = error
                            .downcast_ref::<ModelInstallError>()
                            .is_some_and(|error| matches!(error, ModelInstallError::Cancelled));
                        let _ = writer.send(&TranslationWorkerEvent::Failed {
                            request_id: None,
                            // The row that was installing gets its own failure,
                            // so it can stop offering a Cancel for a download
                            // that is already over.
                            catalog_id: installing,
                            code: if cancelled {
                                "model_install_cancelled".to_owned()
                            } else {
                                failure_code.to_owned()
                            },
                            message: format!("{error:#}"),
                            retryable: true,
                        });
                    }
                }
            })?;
        Ok((
            Self {
                commands,
                cancellation,
                cancels,
            },
            thread,
        ))
    }

    fn send(&self, command: InstallCommand) {
        let _ = self.commands.send(QueuedInstallCommand {
            command,
            cancels_at_send: self.cancels.load(Ordering::Acquire),
        });
    }

    fn cancel(&self) {
        self.cancels.fetch_add(1, Ordering::AcqRel);
        self.cancellation.cancel();
    }
}

fn install_failure_code(command: &InstallCommand) -> &'static str {
    match command {
        InstallCommand::RemoveModel { .. } => "model_remove",
        _ => "translation_worker",
    }
}

struct WorkerState {
    catalog: TranslationCatalog,
    installer: BundleInstaller,
    runtime: LlamaRuntimeManager,
    fetcher: HttpFetcher,
    selected_catalog_id: Option<String>,
    selected_tier: Option<TranslationTier>,
    keep_warm: bool,
    local_model_enabled: bool,
    engine: Option<TranslationEngine>,
    /// The last Compact route via English, cached independently of the direct engine.
    compact_pivot: Option<compact_pivot::CompactPivot>,
    /// When the resident engine finished loading or last finished a request.
    engine_last_used: Option<Instant>,
    locale: String,
    history: TranslationHistoryActor,
}

/// Keep-warm keeps the compact model (tens of MB in RAM) loaded for good. A
/// contextual model holds gigabytes of RAM or VRAM (5.7 GB measured for 9B),
/// so it is released after this long without a request.
const CONTEXTUAL_MODEL_IDLE_RELEASE: Duration = Duration::from_secs(10 * 60);
const IDLE_RELEASE_CHECK: Duration = Duration::from_secs(30);

impl WorkerState {
    /// Releases an idle contextual (llama.cpp) engine. The compact engine stays.
    fn release_idle_contextual_engine(&mut self, writer: &EventWriter, now: Instant) -> Result<()> {
        let idle = self.engine_last_used.is_some_and(|used| {
            now.saturating_duration_since(used) >= CONTEXTUAL_MODEL_IDLE_RELEASE
        });
        let contextual = self.engine.as_ref().is_some_and(|engine| {
            self.catalog
                .by_id(engine.catalog_id())
                .is_some_and(|pack| pack.backend.requires_llama_runtime())
        });
        if idle && contextual {
            self.clear_compact_pivot(writer)?;
            self.engine_last_used = None;
            release_engine(&mut self.engine, writer, true)?;
        }
        Ok(())
    }
}

/// Checks twice a minute whether a contextual model has gone unused.
fn start_idle_release(state: Arc<Mutex<WorkerState>>, writer: EventWriter) -> Result<Periodic> {
    Periodic::start("translation-idle-release", IDLE_RELEASE_CHECK, move || {
        poll_idle_release(&state, &writer, Instant::now())
    })
}

fn poll_idle_release(state: &Mutex<WorkerState>, writer: &EventWriter, now: Instant) -> bool {
    let mut state = match state.try_lock() {
        Ok(state) => state,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        // A request or installation owns the model. Check again next tick.
        Err(TryLockError::WouldBlock) => return true,
    };
    // An error means the desktop closed our output; the worker is ending.
    state.release_idle_contextual_engine(writer, now).is_ok()
}

/// A thread that runs `tick` every `period` until `tick` returns false or the
/// handle is stopped.
///
/// The idle release holds an `EventWriter`, and the output thread ends only
/// when every writer is gone: a thread that could not be stopped kept the
/// worker alive after `Shutdown` and after its input closed.
struct Periodic {
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Periodic {
    fn start(
        name: &str,
        period: Duration,
        mut tick: impl FnMut() -> bool + Send + 'static,
    ) -> Result<Self> {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(period) {
                    if !tick() {
                        return;
                    }
                }
            })?;
        Ok(Self { stop, thread })
    }

    fn stop(self) {
        drop(self.stop);
        let _ = self.thread.join();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LocalPackSelectionError {
    NoSelection,
    UnsupportedPair,
    Missing { catalog_id: String },
}

impl std::fmt::Display for LocalPackSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSelection => formatter.write_str("no translation model is selected"),
            Self::UnsupportedPair => {
                formatter.write_str("the translation model does not support this language pair")
            }
            Self::Missing { catalog_id } => {
                write!(
                    formatter,
                    "translation package {catalog_id} is not installed"
                )
            }
        }
    }
}

impl std::error::Error for LocalPackSelectionError {}

enum RequestEngine<'a> {
    Direct(&'a mut TranslationEngine),
    ViaEnglish(&'a mut compact_pivot::CompactPivot),
}

fn compact_pivot_packs(
    catalog: &TranslationCatalog,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<(&TranslationPackDescriptor, &TranslationPackDescriptor)> {
    let english = TranslationLanguage::English;
    if source == target
        || source == english
        || target == english
        || catalog.compact_for_pair(source, target).is_some()
    {
        return None;
    }
    Some((
        catalog.compact_for_pair(source, english)?,
        catalog.compact_for_pair(english, target)?,
    ))
}

fn require_installed_pivot(
    packs: (&TranslationPackDescriptor, &TranslationPackDescriptor),
    mut installed: impl FnMut(&str) -> bool,
) -> std::result::Result<(), LocalPackSelectionError> {
    for pack in [packs.0, packs.1] {
        if !installed(&pack.id) {
            return Err(LocalPackSelectionError::Missing {
                catalog_id: pack.id.clone(),
            });
        }
    }
    Ok(())
}

fn select_local_catalog_id(
    catalog: &TranslationCatalog,
    selected_tier: Option<TranslationTier>,
    selected_catalog_id: Option<&str>,
    source: TranslationLanguage,
    target: TranslationLanguage,
    is_installed: impl Fn(&str) -> bool,
) -> std::result::Result<String, LocalPackSelectionError> {
    let pack = match selected_tier {
        Some(TranslationTier::Compact) => catalog
            .compact_for_pair(source, target)
            .ok_or(LocalPackSelectionError::UnsupportedPair)?,
        Some(tier @ (TranslationTier::Tiny | TranslationTier::Teacher)) => {
            if let Some(catalog_id) = selected_catalog_id {
                catalog
                    .by_id(catalog_id)
                    .filter(|pack| pack.tier == tier)
                    .or_else(|| catalog.by_tier(tier))
            } else {
                catalog.by_tier(tier)
            }
            .ok_or(LocalPackSelectionError::NoSelection)?
        }
        None => return Err(LocalPackSelectionError::NoSelection),
    };
    if !pack.supports(source, target) {
        return Err(LocalPackSelectionError::UnsupportedPair);
    }
    if !is_installed(&pack.id) {
        return Err(LocalPackSelectionError::Missing {
            catalog_id: pack.id.clone(),
        });
    }
    Ok(pack.id.clone())
}

fn local_direction_fallback(
    catalog: &TranslationCatalog,
    selected_tier: Option<TranslationTier>,
    selected_catalog_id: Option<&str>,
    detected: (TranslationLanguage, TranslationLanguage),
    target_named: Option<TranslationLanguage>,
    policy: TranslationLanguagePolicy,
    is_installed: impl Fn(&str) -> bool,
) -> (TranslationLanguage, TranslationLanguage) {
    // An explicit destination or a catalog-supported pivot keeps the detected
    // pair, so a missing required leg can be reported under its actual name.
    if target_named.is_some()
        || selected_tier == Some(TranslationTier::Compact)
            && compact_pivot_packs(catalog, detected.0, detected.1).is_some()
    {
        return detected;
    }
    let selectable = |source: TranslationLanguage, target: TranslationLanguage| {
        source != target
            && select_local_catalog_id(
                catalog,
                selected_tier,
                selected_catalog_id,
                source,
                target,
                &is_installed,
            )
            .is_ok()
    };
    let (source, target) = detected;
    if selectable(source, target) {
        return detected;
    }
    let installed = catalog
        .packs
        .iter()
        .filter(|pack| is_installed(&pack.id))
        .flat_map(|pack| pack.languages.iter().copied())
        .collect::<Vec<_>>();
    [policy.primary, policy.secondary]
        .into_iter()
        .chain(installed)
        .filter(|candidate| *candidate != source && same_script(*candidate, source))
        .map(|candidate| (candidate, policy.target_for(candidate)))
        .find(|(candidate, target)| selectable(*candidate, *target))
        .unwrap_or(detected)
}

fn replace_resident_resource<T, E>(
    slot: &mut Option<T>,
    announce_release: impl FnOnce() -> Result<(), E>,
    create: impl FnOnce() -> Result<T, E>,
) -> Result<(), E> {
    // Dropping the old process before invoking the factory prevents the peak
    // where two model allocations briefly coexist in RAM or VRAM.
    let released = slot.take().is_some();
    if released {
        announce_release()?;
    }
    *slot = Some(create()?);
    Ok(())
}

fn release_resident_resource<T>(slot: &mut Option<T>) -> Option<T> {
    slot.take()
}

impl WorkerState {
    fn new(history: TranslationHistoryActor) -> Result<Self> {
        let root = data_root();
        Ok(Self {
            catalog: TranslationCatalog::load()?,
            installer: BundleInstaller::new(root.join("translation-models")),
            runtime: LlamaRuntimeManager::new(root.join("runtimes")),
            fetcher: HttpFetcher::new("translation-model-manager")?,
            selected_catalog_id: None,
            selected_tier: None,
            keep_warm: true,
            local_model_enabled: true,
            engine: None,
            compact_pivot: None,
            engine_last_used: None,
            locale: system_language(),
            history,
        })
    }

    fn compact_pivot_loaded(&self) -> bool {
        self.compact_pivot
            .as_ref()
            .is_some_and(compact_pivot::CompactPivot::has_resident_runtime)
    }

    fn report_compact_pivot(&self, writer: &EventWriter, loaded: bool) -> Result<()> {
        writer.send(&TranslationWorkerEvent::LocalModelState {
            catalog_id: self
                .engine
                .as_ref()
                .map(|engine| engine.catalog_id().to_owned()),
            loaded: self.engine.is_some(),
            idle_release: false,
            compact_pivot_loaded: Some(loaded),
        })
    }

    fn clear_compact_pivot(&mut self, writer: &EventWriter) -> Result<()> {
        let was_loaded = self.compact_pivot_loaded();
        self.compact_pivot = None;
        if was_loaded {
            self.report_compact_pivot(writer, false)?;
        }
        Ok(())
    }

    fn pack(&self, catalog_id: &str) -> Result<&TranslationPackDescriptor> {
        self.catalog
            .by_id(catalog_id)
            .ok_or_else(|| anyhow!("translation model is missing from the catalog"))
    }

    fn model_installed(&self, catalog_id: &str) -> bool {
        self.pack(catalog_id).ok().is_some_and(|pack| {
            self.installer
                .is_installed(&pack.as_bundle())
                .unwrap_or(false)
        })
    }

    fn initial_selection(
        &self,
        requested_catalog_id: Option<&str>,
        requested_tier: Option<TranslationTier>,
    ) -> Option<(String, TranslationTier)> {
        if let Some(catalog_id) = requested_catalog_id
            && self.model_installed(catalog_id)
        {
            let pack = self.pack(catalog_id).ok()?;
            return Some((pack.id.clone(), pack.tier));
        }
        let installed_for_tier = |tier| {
            self.catalog
                .packs
                .iter()
                .find(|pack| pack.tier == tier && self.model_installed(&pack.id))
        };
        let tier = choose_initial_tier(
            requested_tier,
            installed_for_tier(TranslationTier::Compact).is_some(),
            installed_for_tier(TranslationTier::Tiny).is_some(),
            installed_for_tier(TranslationTier::Teacher).is_some(),
        )?;
        let pack = installed_for_tier(tier)?;
        Some((pack.id.clone(), pack.tier))
    }

    fn summaries(&self) -> Vec<TranslationModelSummary> {
        self.catalog
            .packs
            .iter()
            .map(|pack| {
                pack.summary(
                    self.installer
                        .is_installed(&pack.as_bundle())
                        .unwrap_or(false),
                    self.selected_catalog_id.as_deref() == Some(pack.id.as_str()),
                    &self.locale,
                )
            })
            .collect()
    }

    fn ensure_runtime(
        &self,
        writer: &EventWriter,
        catalog_id: &str,
        preparation_id: u64,
    ) -> Result<()> {
        self.fetch_runtime(&self.fetcher, writer, catalog_id, preparation_id, || true)
    }

    fn fetch_runtime(
        &self,
        fetcher: &HttpFetcher,
        writer: &EventWriter,
        catalog_id: &str,
        preparation_id: u64,
        is_current: impl Fn() -> bool,
    ) -> Result<()> {
        let cancellation = fetcher.cancellation();
        let result = self.runtime.ensure_installed(fetcher, |progress| {
            if !is_current() {
                cancellation.cancel();
                return;
            }
            let _ = writer.send(&TranslationWorkerEvent::ModelDownloadProgress {
                catalog_id: catalog_id.to_owned(),
                downloaded_bytes: progress.bytes_received,
                total_bytes: RUNTIME_DOWNLOAD_BYTES,
                preparation_id: Some(preparation_id),
            });
        });
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        result?;
        Ok(())
    }

    fn load_engine(
        &mut self,
        writer: &EventWriter,
        catalog_id: &str,
        warm: bool,
    ) -> Result<(String, u64)> {
        let started = Instant::now();
        let pack = self.pack(catalog_id)?.clone();
        let root = self.installer.bundle_path(&pack.as_bundle());
        if pack.backend.requires_llama_runtime() && !self.runtime.is_installed() {
            return Err(anyhow!("llama.cpp translation runtime is not installed"));
        }
        let runtime_path = self.runtime.runtime_path();
        let released_catalog_id = self
            .engine
            .as_ref()
            .map(|engine| engine.catalog_id().to_owned());
        replace_resident_resource(
            &mut self.engine,
            || {
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: released_catalog_id,
                    loaded: false,
                    idle_release: false,
                    compact_pivot_loaded: None,
                })
            },
            || {
                let mut engine = TranslationEngine::new(pack.clone(), root, runtime_path);
                if warm {
                    engine.warm()?;
                    // The initial clock already records warmup below.
                    engine.take_runtime_accessed();
                }
                Ok::<_, anyhow::Error>(engine)
            },
        )?;
        self.engine_last_used = Some(Instant::now());
        Ok((
            pack.id,
            started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        ))
    }

    /// A short phrase can be read as a language no local pack speaks: an
    /// English phrase detected as German. With both languages automatic, use
    /// a language of an installed pack written in the same script instead of
    /// failing with "model missing".
    fn local_direction(
        &self,
        detected: (TranslationLanguage, TranslationLanguage),
        source_confirmed: bool,
        target_named: Option<TranslationLanguage>,
        policy: TranslationLanguagePolicy,
    ) -> (TranslationLanguage, TranslationLanguage) {
        if source_confirmed {
            return detected;
        }
        local_direction_fallback(
            &self.catalog,
            self.selected_tier,
            self.selected_catalog_id.as_deref(),
            detected,
            target_named,
            policy,
            |candidate| self.model_installed(candidate),
        )
    }

    fn local_screen_direction(
        &self,
        blocks: &[ScreenTextBlock],
        detected: (TranslationLanguage, TranslationLanguage),
        source_named: bool,
        target_named: Option<TranslationLanguage>,
        policy: TranslationLanguagePolicy,
    ) -> (TranslationLanguage, TranslationLanguage) {
        // Once the prose identifies the source, report a missing package for
        // that language. The installed same-script fallback is for ambiguous text.
        let source_confirmed = source_named
            || reliable_latin_language(&screen_language_evidence(blocks).0) == Some(detected.0)
            || target_named.is_some_and(|target| {
                confirmed_non_target_screen_source(blocks, target, policy) == Some(detected.0)
            });
        self.local_direction(detected, source_confirmed, target_named, policy)
    }

    /// The engine for a request and the time when the request ends. A model of
    /// many gigabytes may take longer from a slow disk than a whole request,
    /// so it gets its own time and the request begins after it.
    fn started_request_engine(
        &mut self,
        writer: &EventWriter,
        source: TranslationLanguage,
        target: TranslationLanguage,
        limit: Duration,
        is_current: &impl Fn() -> bool,
    ) -> Result<(RequestEngine<'_>, Instant)> {
        let mut deadline = Instant::now() + limit;
        let mut engine = self.request_engine(writer, source, target, deadline, is_current)?;
        if let RequestEngine::Direct(engine) = &mut engine
            && engine.needs_long_start()
        {
            // The desktop waits longer for a request behind a preparation.
            let _preparation = ModelPreparation::begin(writer);
            engine.start(is_current)?;
            deadline = Instant::now() + limit;
        }
        Ok((engine, deadline))
    }

    fn request_engine(
        &mut self,
        writer: &EventWriter,
        source: TranslationLanguage,
        target: TranslationLanguage,
        deadline: Instant,
        is_current: &impl Fn() -> bool,
    ) -> Result<RequestEngine<'_>> {
        if self.selected_tier == Some(TranslationTier::Compact)
            && let Some((first, second)) = compact_pivot_packs(&self.catalog, source, target)
        {
            compact_pivot::check_active(deadline, is_current)?;
            if !self.local_model_enabled {
                bail!("the local translation engine is disabled");
            }
            let installation = require_installed_pivot((first, second), |id| {
                is_current() && Instant::now() < deadline && self.model_installed(id)
            });
            compact_pivot::check_active(deadline, is_current)?;
            if let Err(error) = installation {
                if let LocalPackSelectionError::Missing { catalog_id } = &error
                    && self
                        .compact_pivot
                        .as_ref()
                        .is_some_and(|pivot| pivot.uses_pack(catalog_id))
                {
                    self.compact_pivot = None;
                }
                return Err(error.into());
            }
            if self
                .compact_pivot
                .as_ref()
                .is_none_or(|pivot| !pivot.matches(source, target, &first.id, &second.id))
            {
                // Load only the directions used by these two legs. The selected
                // pack and the identity shown in Settings stay independent.
                let leg = |pack: &TranslationPackDescriptor, from, to| {
                    let root = self.installer.bundle_path(&pack.as_bundle());
                    let mut pack = pack.clone();
                    if let rust_translation_engine::TranslationBackendDescriptor::Firefox {
                        directions,
                    } = &mut pack.backend
                    {
                        directions
                            .retain(|direction| direction.source == from && direction.target == to);
                    }
                    TranslationEngine::new(pack, root, self.runtime.runtime_path())
                };
                let english = TranslationLanguage::English;
                self.compact_pivot = Some(compact_pivot::CompactPivot::new(
                    leg(first, source, english),
                    leg(second, english, target),
                    source,
                    target,
                ));
            }
            return self
                .compact_pivot
                .as_mut()
                .map(RequestEngine::ViaEnglish)
                .ok_or_else(|| anyhow!("compact translation pair failed to initialize"));
        }
        self.ensure_engine(writer, source, target, deadline, is_current)?;
        Ok(RequestEngine::Direct(self.engine.as_mut().ok_or_else(
            || anyhow!("translation engine failed to initialize"),
        )?))
    }

    /// The installed contextual model for rewriting: the one selected for
    /// translation, so two models never share the memory, otherwise the largest.
    fn rewrite_pack(&self) -> Option<&TranslationPackDescriptor> {
        if !self.runtime.is_installed() {
            return None;
        }
        choose_rewrite_pack(&self.catalog, self.selected_catalog_id.as_deref(), |id| {
            self.model_installed(id)
        })
    }

    /// Uses the same place as the translation engine. An idle model is released
    /// from there, and the next translation loads its own model again.
    fn rewrite_engine(&mut self, writer: &EventWriter) -> Result<&mut TranslationEngine> {
        let Some(catalog_id) = self.rewrite_pack().map(|pack| pack.id.clone()) else {
            return Err(request_failure(
                TranslationFailureKind::LocalModelMissing,
                "no installed model can rewrite text",
                Vec::new(),
            ));
        };
        if self
            .engine
            .as_ref()
            .is_none_or(|engine| engine.catalog_id() != catalog_id)
        {
            self.load_engine(writer, &catalog_id, false)?;
            writer.send(&TranslationWorkerEvent::LocalModelState {
                catalog_id: Some(catalog_id),
                loaded: true,
                idle_release: false,
                compact_pivot_loaded: None,
            })?;
        }
        self.engine
            .as_mut()
            .ok_or_else(|| anyhow!("translation engine failed to initialize"))
    }

    fn ensure_engine(
        &mut self,
        writer: &EventWriter,
        source: TranslationLanguage,
        target: TranslationLanguage,
        deadline: Instant,
        is_current: &impl Fn() -> bool,
    ) -> Result<TranslationTier> {
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        if Instant::now() >= deadline {
            bail!("translation exceeded its operation deadline");
        }
        if !self.local_model_enabled {
            return Err(anyhow!("the local translation engine is disabled"));
        }
        let catalog_id = select_local_catalog_id(
            &self.catalog,
            self.selected_tier,
            self.selected_catalog_id.as_deref(),
            source,
            target,
            |candidate| self.model_installed(candidate),
        )?;
        let pack = self.pack(&catalog_id)?;
        let tier = pack.tier;
        let needs_runtime = pack.backend.requires_llama_runtime();
        if self.selected_catalog_id.as_deref() != Some(catalog_id.as_str()) {
            self.selected_catalog_id = Some(catalog_id.clone());
            writer.send(&TranslationWorkerEvent::ModelSelected {
                catalog_id: catalog_id.clone(),
                tier,
            })?;
        }
        if self
            .engine
            .as_ref()
            .is_none_or(|engine| engine.catalog_id() != catalog_id)
        {
            let preparation = ModelPreparation::begin(writer);
            if needs_runtime && !self.runtime.is_installed() {
                let fetcher = HttpFetcher::https_only("translation")?;
                // A request owns its cancellation token. A pending install may
                // have a separate cancellation while it waits for this state.
                self.fetch_runtime(
                    &fetcher,
                    writer,
                    &catalog_id,
                    preparation.operation_id,
                    is_current,
                )?;
            }
            let (catalog_id, load_duration_ms) = self.load_engine(writer, &catalog_id, false)?;
            writer.send(&TranslationWorkerEvent::ModelReady {
                catalog_id: catalog_id.clone(),
                tier,
                load_duration_ms,
            })?;
            writer.send(&TranslationWorkerEvent::LocalModelState {
                catalog_id: Some(catalog_id),
                loaded: true,
                idle_release: false,
                compact_pivot_loaded: None,
            })?;
        }
        Ok(tier)
    }
}

fn main() -> Result<()> {
    rust_platform_windows::configure_safe_dll_search()?;
    // Asked by the release check, which otherwise has no way to find out what a
    // packaged worker speaks short of driving a whole handshake.
    if std::env::args().any(|argument| argument == "--build-id") {
        println!("{}", rust_protocol::BUILD_COMMIT);
        return Ok(());
    }
    if std::env::args().any(|argument| argument == "--protocol-version") {
        println!("{PROTOCOL_VERSION}");
        return Ok(());
    }
    let root = data_root();
    let (history, history_thread) =
        TranslationHistoryActor::start(root.join("translation-history.json"))?;
    let (glossary, glossary_thread) = GlossaryActor::start(root.join("translation-glossary.json"))?;
    let state = Arc::new(Mutex::new(WorkerState::new(history.clone())?));
    // Its own lock, not the worker's. A translation out on the network holds
    // this one for as long as the walk takes; nothing else in the worker should
    // have to wait for that.
    // Taken before any installation can hold the lock: cancelling must not
    // have to wait for the operation it is cancelling.
    let cancellation = recover_lock(&state).fetcher.cancellation();
    let stdin = io::stdin();
    let (writer, output_thread) = EventWriter::start()?;
    let (installs, install_thread) =
        InstallActor::start(Arc::clone(&state), writer.clone(), cancellation)?;
    let idle_release = start_idle_release(Arc::clone(&state), writer.clone())?;
    let coordinator = ProviderActorHandle::start(Providers::new(
        data_root().join("translation-credentials.dat"),
    ))?;
    let rewriting = Arc::new(Mutex::new(RewriteServices::new(
        data_root().join("rewrite-credentials.dat"),
    )));
    for line in BufReader::new(stdin.lock()).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let command = match serde_json::from_str::<TranslationWorkerCommand>(&line) {
            Ok(command) => command,
            Err(error) => {
                writer.send(&TranslationWorkerEvent::Failed {
                    request_id: None,
                    catalog_id: None,
                    code: "invalid_command".to_owned(),
                    message: error.to_string(),
                    retryable: false,
                })?;
                continue;
            }
        };
        if reject_invalid_bounded_command(&command, &writer)? {
            continue;
        }
        if matches!(command, TranslationWorkerCommand::Shutdown) {
            break;
        }
        if let Err(error) = handle_command(
            command,
            Arc::clone(&state),
            &writer,
            &coordinator,
            &installs,
            &history,
            &glossary,
            &rewriting,
        ) {
            writer.send(&TranslationWorkerEvent::Failed {
                request_id: None,
                catalog_id: None,
                code: "translation_worker".to_owned(),
                message: format!("{error:#}"),
                retryable: true,
            })?;
        }
    }
    // Let an active installation stop before waiting for any worker threads.
    installs.cancel();
    let provider_stopped = coordinator.shutdown();
    idle_release.stop();
    installs.send(InstallCommand::Shutdown);
    drop(installs);
    let _ = install_thread.join();
    history.shutdown();
    let _ = history_thread.join();
    glossary.shutdown();
    let _ = glossary_thread.join();
    drop(writer);
    if provider_stopped {
        let _ = output_thread.join();
    } else {
        // A blocked provider still owns an EventWriter. Joining its output
        // thread would reintroduce the same unbounded shutdown wait.
        drop(output_thread);
    }
    Ok(())
}

fn reject_invalid_bounded_command(
    command: &TranslationWorkerCommand,
    writer: &EventWriter,
) -> Result<bool> {
    let Err(error) = command.validate_limits() else {
        return Ok(false);
    };
    match command {
        TranslationWorkerCommand::SaveGlossaryEntry { operation_id, .. }
        | TranslationWorkerCommand::ListGlossary { operation_id, .. }
        | TranslationWorkerCommand::UpdateGlossaryEntry { operation_id, .. }
        | TranslationWorkerCommand::DeleteGlossaryEntry { operation_id, .. } => {
            writer.send(&TranslationWorkerEvent::GlossaryFailed {
                operation_id: *operation_id,
                code: "invalid_command".to_owned(),
                message: error.to_string(),
                retryable: false,
            })?;
        }
        TranslationWorkerCommand::TranslateBlocks { request_id, .. } => {
            writer.send(&TranslationWorkerEvent::Failed {
                request_id: Some(*request_id),
                catalog_id: None,
                code: "invalid_command".to_owned(),
                message: error.to_string(),
                retryable: false,
            })?;
        }
        _ => unreachable!("only bounded extension commands are validated"),
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn handle_command(
    command: TranslationWorkerCommand,
    state: Arc<Mutex<WorkerState>>,
    writer: &EventWriter,
    coordinator: &ProviderActorHandle,
    installs: &InstallActor,
    history: &TranslationHistoryActor,
    glossary: &GlossaryActor,
    rewriting: &Arc<Mutex<RewriteServices>>,
) -> Result<()> {
    match command {
        TranslationWorkerCommand::Initialize {
            selected_catalog_id,
            selected_tier,
            keep_warm,
            history_enabled,
            prepare_local_model,
            defer_local_prepare,
        } => {
            coordinator.cancel_all();
            history.set_enabled(history_enabled);
            installs.send(InstallCommand::Initialize {
                selected_catalog_id,
                selected_tier,
                keep_warm,
                prepare_local_model,
                skip_local_prepare: defer_local_prepare,
            });
        }
        TranslationWorkerCommand::EnsureModel { catalog_id } => {
            coordinator.cancel_all();
            installs.send(InstallCommand::EnsureModel { catalog_id });
        }
        TranslationWorkerCommand::RemoveModel { catalog_id } => {
            coordinator.cancel_all();
            installs.cancel();
            installs.send(InstallCommand::RemoveModel { catalog_id });
        }
        TranslationWorkerCommand::CancelModelInstall => installs.cancel(),
        TranslationWorkerCommand::SelectModel {
            catalog_id,
            keep_warm,
        } => {
            coordinator.cancel_all();
            // Choosing another tier abandons an installation still running for
            // the previous one.
            installs.cancel();
            installs.send(InstallCommand::SelectModel {
                catalog_id,
                keep_warm,
            });
        }
        TranslationWorkerCommand::Translate {
            request_id,
            text,
            source_language,
            target_language,
            language_policy,
        } => {
            coordinator.submit(
                state,
                writer.clone(),
                Asked::Text {
                    request_id,
                    text,
                    source_language,
                    target_language,
                    language_policy,
                    glossary: Some(glossary.clone()),
                    history: history.clone(),
                },
            )?;
        }
        TranslationWorkerCommand::Rewrite { request_id, text } => coordinator.submit(
            state,
            writer.clone(),
            Asked::Rewrite {
                request_id,
                text,
                services: Arc::clone(rewriting),
            },
        )?,
        TranslationWorkerCommand::ListRewriteModels {
            operation_id,
            provider_id,
            endpoint,
            secret,
        } => coordinator.submit(
            state,
            writer.clone(),
            Asked::RewriteModels {
                operation_id,
                provider_id,
                endpoint,
                secret,
                services: Arc::clone(rewriting),
            },
        )?,
        TranslationWorkerCommand::SetRewriteProviders { providers } => {
            let (trouble, statuses) = {
                let mut services = recover_lock(rewriting);
                services.set_chain(&providers);
                (services.recovery_message(), services.statuses())
            };
            if let Some(trouble) = trouble {
                writer.send(&TranslationWorkerEvent::Failed {
                    request_id: None,
                    catalog_id: None,
                    code: "credential_store".to_owned(),
                    message: trouble,
                    retryable: false,
                })?;
            }
            writer.send(&TranslationWorkerEvent::RewriteProviders { statuses })?;
        }
        TranslationWorkerCommand::SetRewriteProviderCredential {
            operation_id,
            provider_id,
            endpoint,
            secret,
        } => {
            let (outcome, statuses) = {
                let mut services = recover_lock(rewriting);
                let outcome =
                    services.set_credential(&provider_id, endpoint.as_deref(), secret.as_deref());
                (outcome, services.statuses())
            };
            writer.send(&TranslationWorkerEvent::CredentialSaved {
                operation_id,
                provider_id,
                error: outcome.err().unwrap_or_default(),
            })?;
            writer.send(&TranslationWorkerEvent::RewriteProviders { statuses })?;
        }
        TranslationWorkerCommand::TranslateBlocks {
            request_id,
            base_revision,
            blocks,
            context,
            source_language,
            target_language,
            language_policy,
        } => coordinator.submit(
            state,
            writer.clone(),
            Asked::Blocks {
                request_id,
                base_revision,
                blocks,
                context,
                source_language,
                target_language,
                language_policy,
                glossary: glossary.clone(),
            },
        )?,
        TranslationWorkerCommand::SaveGlossaryEntry {
            operation_id,
            request_id,
            block_id,
            expected_revision,
            entry,
        } => match entry.origin {
            GlossaryOrigin::Confirmed => glossary.confirm(
                operation_id,
                request_id,
                block_id,
                expected_revision,
                entry,
                writer.clone(),
            ),
            GlossaryOrigin::Corrected => glossary.save_correction(
                operation_id,
                request_id,
                block_id,
                expected_revision,
                entry,
                writer.clone(),
            ),
        },
        TranslationWorkerCommand::ListGlossary {
            operation_id,
            query,
            limit,
        } => glossary.list(operation_id, query, limit, writer.clone()),
        TranslationWorkerCommand::UpdateGlossaryEntry {
            operation_id,
            entry_id,
            entry,
        } => glossary.update(operation_id, entry_id, entry, writer.clone()),
        TranslationWorkerCommand::DeleteGlossaryEntry {
            operation_id,
            entry_id,
        } => glossary.delete(operation_id, entry_id, writer.clone()),
        TranslationWorkerCommand::Cancel { request_id } => {
            coordinator.cancel(request_id);
        }
        TranslationWorkerCommand::UnloadLocalModel => {
            installs.cancel();
            installs.send(InstallCommand::UnloadResident);
        }
        TranslationWorkerCommand::SetTranslationProviders { providers: entries } => {
            let local_enabled = local_translation_enabled(&entries);
            writer.send(&TranslationWorkerEvent::TranslationProviders {
                statuses: coordinator.set_entries(&entries),
            })?;
            if !local_enabled {
                installs.cancel();
            }
            installs.send(InstallCommand::SetLocalEnabled {
                enabled: local_enabled,
            });
        }
        TranslationWorkerCommand::SetTranslationProviderCredential {
            operation_id,
            provider_id,
            secret,
        } => {
            let (outcome, statuses) = coordinator.set_credential(&provider_id, secret.as_deref());
            // Answered either way, because a window is waiting on it and a
            // silence is indistinguishable from a success.
            writer.send(&TranslationWorkerEvent::CredentialSaved {
                operation_id,
                provider_id: provider_id.clone(),
                error: outcome.err().unwrap_or_default(),
            })?;
            writer.send(&TranslationWorkerEvent::TranslationProviders { statuses })?;
        }
        TranslationWorkerCommand::GetTranslationProviders => {
            let (trouble, statuses) = coordinator.statuses();
            // A key file this account cannot decrypt is a thing the user has to
            // be told about: it means the profile moved, every key is gone, and
            // the rows will simply say they need one.
            if let Some(trouble) = trouble {
                writer.send(&TranslationWorkerEvent::Failed {
                    request_id: None,
                    catalog_id: None,
                    code: "credential_store".to_owned(),
                    message: trouble,
                    retryable: false,
                })?;
            }
            writer.send(&TranslationWorkerEvent::TranslationProviders { statuses })?;
        }
        TranslationWorkerCommand::GetHistory { limit } => {
            history.recent(limit, writer.clone());
        }
        TranslationWorkerCommand::SetHistoryEnabled { enabled } => {
            history.set_enabled(enabled);
        }
        TranslationWorkerCommand::ClearHistory => {
            history.clear(writer.clone());
        }
        TranslationWorkerCommand::Shutdown => {}
    }
    Ok(())
}

fn local_translation_enabled(entries: &[TranslationProviderEntry]) -> bool {
    entries.is_empty()
        || entries
            .iter()
            .any(|entry| entry.id == "local" && entry.enabled)
}

/// Runs one installation command. Called only from the installer thread, which
/// is why it may hold the worker lock for minutes.
/// Which model an install command is about, when it is about one.
///
/// A failure has to name the row it belongs to. Without it the desktop guessed
/// from whatever happened to be downloading, and a download that died of a
/// network fault left its row offering a Cancel for something already over.
fn installing_catalog_id(command: &InstallCommand) -> Option<String> {
    match command {
        InstallCommand::Initialize {
            selected_catalog_id,
            ..
        } => selected_catalog_id.clone(),
        InstallCommand::EnsureModel { catalog_id }
        | InstallCommand::RemoveModel { catalog_id }
        | InstallCommand::SelectModel { catalog_id, .. } => Some(catalog_id.clone()),
        InstallCommand::SetLocalEnabled { .. }
        | InstallCommand::UnloadResident
        | InstallCommand::Shutdown => None,
    }
}

fn commit_installed_model(
    cancellation: &CancelToken,
    commit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // The installer holds WorkerState here, so no newer command can clear the
    // token. Cancellation after this decision comes after the selection commit.
    if cancellation.is_cancelled() {
        return Err(ModelInstallError::Cancelled.into());
    }
    commit()
}

fn run_install(
    command: InstallCommand,
    state: &mut WorkerState,
    writer: &EventWriter,
    preparation_id: u64,
) -> Result<()> {
    match command {
        InstallCommand::Initialize {
            selected_catalog_id,
            selected_tier,
            keep_warm,
            prepare_local_model,
            skip_local_prepare,
        } => {
            state.keep_warm = keep_warm;
            state.clear_compact_pivot(writer)?;
            let offered = state.catalog.packs.iter().map(|pack| pack.id.as_str());
            if let Err(error) = state.installer.remove_abandoned_downloads(offered) {
                eprintln!("translation_model_cleanup result=failed error={error}");
            }
            state.local_model_enabled = prepare_local_model;
            let selection = state.initial_selection(selected_catalog_id.as_deref(), selected_tier);
            state.selected_catalog_id = selection.as_ref().map(|(id, _)| id.clone());
            state.selected_tier = selection.map(|(_, tier)| tier);
            writer.send(&TranslationWorkerEvent::Ready {
                protocol_version: PROTOCOL_VERSION,
                selected_catalog_id: state.selected_catalog_id.clone(),
                selected_tier: state.selected_tier,
                models: state.summaries(),
            })?;
            if state.local_model_enabled
                && !skip_local_prepare
                && let Some(catalog_id) = state.selected_catalog_id.clone()
            {
                let tier = state.pack(&catalog_id)?.tier;
                if state.pack(&catalog_id)?.backend.requires_llama_runtime() {
                    state.ensure_runtime(writer, &catalog_id, preparation_id)?;
                }
                let (catalog_id, load_duration_ms) =
                    state.load_engine(writer, &catalog_id, keep_warm)?;
                writer.send(&TranslationWorkerEvent::ModelReady {
                    catalog_id: catalog_id.clone(),
                    tier,
                    load_duration_ms,
                })?;
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: Some(catalog_id),
                    loaded: true,
                    idle_release: false,
                    compact_pivot_loaded: None,
                })?;
            } else {
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: None,
                    loaded: false,
                    idle_release: false,
                    compact_pivot_loaded: None,
                })?;
            }
        }
        InstallCommand::EnsureModel { catalog_id } => {
            let cancellation = state.fetcher.cancellation();
            if cancellation.is_cancelled() {
                return Err(ModelInstallError::Cancelled.into());
            }
            let pack = state.pack(&catalog_id)?.clone();
            // The install may repair a mapped leg and selects a model on success.
            state.clear_compact_pivot(writer)?;
            let tier = pack.tier;
            let bundle = pack.as_bundle();
            let runtime_download =
                if !pack.backend.requires_llama_runtime() || state.runtime.is_installed() {
                    0
                } else {
                    RUNTIME_DOWNLOAD_BYTES
                };
            let model_download = bundle.total_bytes();
            let combined_total = runtime_download.saturating_add(model_download);
            if pack.backend.requires_llama_runtime() {
                let runtime = state.runtime.ensure_installed(&state.fetcher, |progress| {
                    if !cancellation.is_cancelled() {
                        let _ = writer.send(&TranslationWorkerEvent::ModelDownloadProgress {
                            catalog_id: pack.id.clone(),
                            downloaded_bytes: progress.bytes_received.min(runtime_download),
                            total_bytes: combined_total,
                            preparation_id: Some(preparation_id),
                        });
                    }
                });
                if cancellation.is_cancelled() {
                    return Err(ModelInstallError::Cancelled.into());
                }
                runtime?;
            }
            let installed = state
                .installer
                .ensure_installed(&bundle, &state.fetcher, |progress| {
                    if !cancellation.is_cancelled() {
                        let _ = writer.send(&TranslationWorkerEvent::ModelDownloadProgress {
                            catalog_id: pack.id.clone(),
                            downloaded_bytes: runtime_download
                                .saturating_add(progress.bytes_received),
                            total_bytes: combined_total,
                            preparation_id: Some(preparation_id),
                        });
                    }
                });
            if cancellation.is_cancelled() {
                // A verified bundle may already be on disk. Keep it available
                // for the next inventory refresh, without selecting the model.
                return Err(ModelInstallError::Cancelled.into());
            }
            let path = installed?;

            commit_installed_model(&cancellation, || {
                writer.send(&TranslationWorkerEvent::ModelInstalled {
                    catalog_id: pack.id.clone(),
                    tier,
                    path: path.to_string_lossy().into_owned(),
                })?;
                state.selected_catalog_id = Some(pack.id.clone());
                state.selected_tier = Some(tier);
                writer.send(&TranslationWorkerEvent::ModelSelected {
                    catalog_id: pack.id.clone(),
                    tier,
                })
            })?;

            if state.local_model_enabled {
                let keep_warm = state.keep_warm;
                let (catalog_id, load_duration_ms) =
                    state.load_engine(writer, &pack.id, keep_warm)?;
                writer.send(&TranslationWorkerEvent::ModelReady {
                    catalog_id: catalog_id.clone(),
                    tier,
                    load_duration_ms,
                })?;
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: Some(catalog_id),
                    loaded: true,
                    idle_release: false,
                    compact_pivot_loaded: None,
                })?;
            }
        }
        InstallCommand::RemoveModel { catalog_id } => {
            let pack = state.pack(&catalog_id)?.clone();
            let tier = pack.tier;
            if state.selected_catalog_id.as_deref() == Some(pack.id.as_str())
                && state.local_model_enabled
            {
                bail!(
                    "switch off the local translation provider before removing its selected model"
                );
            }
            // Rewriting may have loaded a model that is not the selected one.
            if state
                .engine
                .as_ref()
                .is_some_and(|engine| engine.catalog_id() == pack.id)
            {
                state.engine_last_used = None;
                release_engine(&mut state.engine, writer, false)?;
            }
            if state.selected_catalog_id.as_deref() == Some(pack.id.as_str()) {
                state.selected_catalog_id = None;
                state.selected_tier = None;
            }
            // A cached mapped model must close before Windows can remove its files.
            state.clear_compact_pivot(writer)?;
            let mut removed = state.installer.remove_complete(&pack.as_bundle())?;
            let last_llama_pack_removed = !state
                .catalog
                .packs
                .iter()
                .filter(|candidate| candidate.backend.requires_llama_runtime())
                .any(|candidate| state.model_installed(&candidate.id));
            if last_llama_pack_removed {
                let runtime = state.runtime.remove()?;
                removed.removed_files = removed.removed_files.saturating_add(runtime.removed_files);
                removed.removed_bytes = removed.removed_bytes.saturating_add(runtime.removed_bytes);
            }
            writer.send(&TranslationWorkerEvent::ModelRemoved {
                catalog_id: pack.id,
                tier,
                removed_bytes: removed.removed_bytes,
                runtime_removed: last_llama_pack_removed,
                models: state.summaries(),
            })?;
        }
        InstallCommand::SelectModel {
            catalog_id,
            keep_warm,
        } => {
            if !state.model_installed(&catalog_id) {
                return Err(anyhow!("translation model is not installed"));
            }
            let pack = state.pack(&catalog_id)?.clone();
            let tier = pack.tier;
            state.keep_warm = keep_warm;
            state.clear_compact_pivot(writer)?;
            state.selected_catalog_id = Some(pack.id.clone());
            state.selected_tier = Some(tier);
            writer.send(&TranslationWorkerEvent::ModelSelected {
                catalog_id: pack.id.clone(),
                tier,
            })?;
            if state.local_model_enabled {
                if pack.backend.requires_llama_runtime() {
                    state.ensure_runtime(writer, &pack.id, preparation_id)?;
                }
                let (catalog_id, load_duration_ms) =
                    state.load_engine(writer, &pack.id, keep_warm)?;
                writer.send(&TranslationWorkerEvent::ModelReady {
                    catalog_id: catalog_id.clone(),
                    tier,
                    load_duration_ms,
                })?;
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: Some(catalog_id),
                    loaded: true,
                    idle_release: false,
                    compact_pivot_loaded: None,
                })?;
            }
        }
        InstallCommand::SetLocalEnabled { enabled } => {
            if state.local_model_enabled == enabled {
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: state
                        .engine
                        .as_ref()
                        .map(|engine| engine.catalog_id().to_owned()),
                    loaded: state.engine.is_some(),
                    idle_release: false,
                    compact_pivot_loaded: None,
                })?;
                return Ok(());
            }
            state.local_model_enabled = enabled;
            if !enabled {
                state.clear_compact_pivot(writer)?;
                state.engine_last_used = None;
                let unloaded = state
                    .engine
                    .take()
                    .map(|engine| engine.catalog_id().to_owned());
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: unloaded,
                    loaded: false,
                    idle_release: false,
                    compact_pivot_loaded: None,
                })?;
            } else if let Some(catalog_id) = state.selected_catalog_id.clone() {
                let tier = state.pack(&catalog_id)?.tier;
                if state.pack(&catalog_id)?.backend.requires_llama_runtime() {
                    state.ensure_runtime(writer, &catalog_id, preparation_id)?;
                }
                let keep_warm = state.keep_warm;
                let (catalog_id, load_duration_ms) =
                    state.load_engine(writer, &catalog_id, keep_warm)?;
                writer.send(&TranslationWorkerEvent::ModelReady {
                    catalog_id: catalog_id.clone(),
                    tier,
                    load_duration_ms,
                })?;
                writer.send(&TranslationWorkerEvent::LocalModelState {
                    catalog_id: Some(catalog_id),
                    loaded: true,
                    idle_release: false,
                    compact_pivot_loaded: None,
                })?;
            }
        }
        InstallCommand::UnloadResident => {
            state.clear_compact_pivot(writer)?;
            state.engine_last_used = None;
            let catalog_id = state
                .engine
                .as_ref()
                .map(|engine| engine.catalog_id().to_owned());
            let _ = release_resident_resource(&mut state.engine);
            writer.send(&TranslationWorkerEvent::LocalModelState {
                catalog_id,
                loaded: false,
                idle_release: false,
                compact_pivot_loaded: None,
            })?;
        }
        InstallCommand::Shutdown => {}
    }
    Ok(())
}

fn choose_initial_tier(
    requested: Option<TranslationTier>,
    compact_installed: bool,
    fast_installed: bool,
    quality_installed: bool,
) -> Option<TranslationTier> {
    if requested == Some(TranslationTier::Compact) && compact_installed {
        return Some(TranslationTier::Compact);
    }
    if requested == Some(TranslationTier::Teacher) && quality_installed {
        return Some(TranslationTier::Teacher);
    }
    if requested == Some(TranslationTier::Tiny) && fast_installed {
        return Some(TranslationTier::Tiny);
    }
    match requested {
        // A stale Qwen choice stays in the contextual-model family when the
        // other Qwen pack is still present. This avoids silently changing an
        // existing user's quality/coverage expectations after an update.
        Some(TranslationTier::Tiny) if quality_installed => Some(TranslationTier::Teacher),
        Some(TranslationTier::Teacher) if fast_installed => Some(TranslationTier::Tiny),
        Some(TranslationTier::Compact) if quality_installed => Some(TranslationTier::Teacher),
        Some(TranslationTier::Compact) if fast_installed => Some(TranslationTier::Tiny),
        _ if compact_installed => Some(TranslationTier::Compact),
        _ if quality_installed => Some(TranslationTier::Teacher),
        _ if fast_installed => Some(TranslationTier::Tiny),
        _ => None,
    }
}

/// One translation the worker has been asked for.
///
/// The four of them travel together through the coordinator and into the
/// request, which is clearer than four more parameters on two signatures that
/// already carry a state, a list and a writer.
enum Asked {
    Text {
        request_id: RequestId,
        text: String,
        /// `None` for either language means "read it from the text", which is what
        /// the desktop sends for every selection.
        source_language: Option<TranslationLanguage>,
        target_language: Option<TranslationLanguage>,
        language_policy: TranslationLanguagePolicy,
        glossary: Option<GlossaryActor>,
        /// The actor of `WorkerState`, for results that must not wait for it.
        history: TranslationHistoryActor,
    },
    Blocks {
        request_id: RequestId,
        base_revision: u64,
        blocks: Vec<ScreenTextBlock>,
        context: SourceContext,
        source_language: Option<TranslationLanguage>,
        target_language: Option<TranslationLanguage>,
        language_policy: TranslationLanguagePolicy,
        glossary: GlossaryActor,
    },
    Rewrite {
        request_id: RequestId,
        text: String,
        services: Arc<Mutex<RewriteServices>>,
    },
    RewriteModels {
        operation_id: RequestId,
        provider_id: String,
        endpoint: Option<String>,
        secret: Option<String>,
        services: Arc<Mutex<RewriteServices>>,
    },
}

impl Asked {
    fn request_id(&self) -> RequestId {
        match self {
            Self::Text { request_id, .. }
            | Self::Blocks { request_id, .. }
            | Self::Rewrite { request_id, .. }
            | Self::RewriteModels {
                operation_id: request_id,
                ..
            } => *request_id,
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum DirectionError {
    #[error("primary and secondary translation languages are the same")]
    PolicyLanguagesSame,
    #[error("source and target languages are the same")]
    SourceAndTargetSame,
}

/// The direction one request will actually be translated in.
///
/// Resolve the local source and the shared target. Cloud routes can detect
/// their own source when the caller leaves it automatic.
fn resolve_direction(
    text: &str,
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
    language_policy: TranslationLanguagePolicy,
) -> Result<(TranslationLanguage, TranslationLanguage), DirectionError> {
    if !language_policy.is_valid() {
        return Err(DirectionError::PolicyLanguagesSame);
    }
    let source =
        source_language.unwrap_or_else(|| detect_language_with_policy(text, language_policy));
    let target = target_language.unwrap_or_else(|| language_policy.target_for(source));
    if source == target {
        return Err(DirectionError::SourceAndTargetSame);
    }
    Ok((source, target))
}

#[cfg(test)]
fn resolve_screen_direction(
    blocks: &[ScreenTextBlock],
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
    language_policy: TranslationLanguagePolicy,
) -> Result<(TranslationLanguage, TranslationLanguage), DirectionError> {
    resolve_screen_direction_with_evidence(
        blocks,
        source_language,
        target_language,
        language_policy,
    )
    .map(|(direction, _)| direction)
}

fn resolve_screen_direction_with_evidence(
    blocks: &[ScreenTextBlock],
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
    language_policy: TranslationLanguagePolicy,
) -> Result<((TranslationLanguage, TranslationLanguage), bool), DirectionError> {
    use TranslationLanguage::{English, Russian};
    if source_language.is_none()
        && matches!(target_language, None | Some(Russian))
        && matches!(
            (language_policy.primary, language_policy.secondary),
            (English, Russian) | (Russian, English)
        )
        && screen_has_english_interface_labels(blocks)
    {
        return Ok(((English, Russian), false));
    }
    if source_language.is_some() {
        return resolve_direction("", source_language, target_language, language_policy)
            .map(|direction| (direction, false));
    }
    let (evidence, has_literals) = screen_language_evidence(blocks);
    let source_language = if !has_literals {
        None
    } else if evidence.chars().any(char::is_alphabetic) {
        Some(detect_screen_prose_language(&evidence, language_policy))
    } else {
        // A capture containing only paths or commands cannot identify a language.
        Some(if target_language == Some(language_policy.primary) {
            language_policy.secondary
        } else {
            language_policy.primary
        })
    };
    match resolve_direction(&evidence, source_language, target_language, language_policy) {
        Ok(direction) => Ok((direction, short_latin_screen_evidence(&evidence))),
        Err(error @ DirectionError::SourceAndTargetSame) => {
            // The dominant text can already be in the requested language.
            // Independently identify foreign prose instead of losing the capture.
            let target = target_language.ok_or(error)?;
            let source = confirmed_non_target_screen_source(blocks, target, language_policy)
                .ok_or(DirectionError::SourceAndTargetSame)?;
            Ok(((source, target), false))
        }
        Err(error) => Err(error),
    }
}

fn confirmed_non_target_screen_source(
    blocks: &[ScreenTextBlock],
    target: TranslationLanguage,
    policy: TranslationLanguagePolicy,
) -> Option<TranslationLanguage> {
    blocks
        .iter()
        .filter_map(|block| {
            let (evidence, _) = screen_language_evidence(std::slice::from_ref(block));
            let source = if let Some(latin) = reliable_latin_language(&evidence) {
                latin
            } else {
                let source = detect_screen_prose_language(&evidence, policy);
                if same_script(source, TranslationLanguage::English)
                    || !screen_text_already_in_target(&evidence, target, source)
                {
                    return None;
                }
                source
            };
            (source != target).then_some((source, evidence.len()))
        })
        .max_by_key(|(_, length)| *length)
        .map(|(language, _)| language)
}

fn short_latin_screen_evidence(text: &str) -> bool {
    let words = text
        .split(|ch: char| !ch.is_alphabetic())
        .filter(|word| !word.is_empty())
        .take(3)
        .count();
    (1..=2).contains(&words)
        && text
            .chars()
            .filter(|ch| ch.is_alphabetic())
            .all(|ch| ch.is_ascii_alphabetic())
        && latin_function_word_language(text).is_none()
}

fn screen_language_evidence(blocks: &[ScreenTextBlock]) -> (String, bool) {
    use rust_app_core::text_values::technical_literal_spans;

    // Only the detector sees the masked text. Provider and local requests
    // retain the complete original blocks, including every technical literal.
    let mut evidence = String::new();
    let mut has_literals = false;
    for (index, block) in blocks.iter().enumerate() {
        let row_start = evidence.len();
        if index != 0 {
            evidence.push('\n');
        }
        let text = &block.source_text;
        let spans = technical_literal_spans(text);
        if spans.is_empty() {
            evidence.push_str(text);
            continue;
        }
        has_literals = true;
        let mut cursor = 0;
        for (start, end) in spans {
            evidence.push_str(&text[cursor..start]);
            evidence.push(' ');
            cursor = end;
        }
        evidence.push_str(&text[cursor..]);
        if !evidence[row_start..].chars().any(char::is_alphabetic) {
            evidence.truncate(row_start);
        }
    }
    (evidence, has_literals)
}

fn translate_request(
    state: &Arc<Mutex<WorkerState>>,
    providers: Option<&mut providers::ProvidersSnapshot>,
    writer: &EventWriter,
    asked: Asked,
    is_current: impl Fn() -> bool,
) -> Result<()> {
    match asked {
        Asked::Text {
            request_id,
            text,
            source_language,
            target_language,
            language_policy,
            glossary,
            history,
        } => translate_text_request(
            state,
            providers,
            writer,
            request_id,
            text,
            source_language,
            target_language,
            language_policy,
            glossary.as_ref(),
            &history,
            is_current,
        ),
        Asked::Blocks {
            request_id,
            base_revision,
            blocks,
            context,
            source_language,
            target_language,
            language_policy,
            glossary,
        } => translate_blocks_request(
            state,
            providers,
            writer,
            request_id,
            base_revision,
            blocks,
            context,
            source_language,
            target_language,
            language_policy,
            &glossary,
            is_current,
        ),
        Asked::Rewrite {
            request_id,
            text,
            services,
        } => rewrite_request(state, &services, writer, request_id, &text, is_current),
        Asked::RewriteModels {
            operation_id,
            provider_id,
            endpoint,
            secret,
            services,
        } => {
            let before = recover_lock(&services).statuses();
            let answer = rewriting::list_models(
                &services,
                &provider_id,
                endpoint.as_deref(),
                secret,
                &is_current,
            );
            let (models, failure) = match answer {
                Some(Ok(models)) => (models, None),
                Some(Err(failure)) => (Vec::new(), Some(failure)),
                None => return Err(TranslationCancelled.into()),
            };
            let after = recover_lock(&services).statuses();
            if after != before {
                writer.send(&TranslationWorkerEvent::RewriteProviders { statuses: after })?;
            }
            writer.send(&TranslationWorkerEvent::RewriteModels {
                operation_id,
                provider_id,
                models,
                failure,
            })
        }
    }
}

/// The contextual model on this computer that rewrites text. A model made only
/// for translation would translate the text instead.
fn choose_rewrite_pack<'a>(
    catalog: &'a TranslationCatalog,
    selected: Option<&str>,
    installed: impl Fn(&str) -> bool,
) -> Option<&'a TranslationPackDescriptor> {
    let usable = |pack: &&TranslationPackDescriptor| {
        pack.backend.follows_instructions() && installed(&pack.id)
    };
    selected
        .and_then(|id| catalog.by_id(id))
        .filter(usable)
        .or_else(|| {
            catalog
                .packs
                .iter()
                .filter(usable)
                .max_by_key(|pack| pack.as_bundle().total_bytes())
        })
}

fn is_free_in_time<T>(state: &Mutex<T>, limit: Duration, is_current: &dyn Fn() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if !matches!(state.try_lock(), Err(TryLockError::WouldBlock)) {
            return true;
        }
        if !is_current() || Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Rewrites text with the first usable row of the rewriting list.
///
/// It has nothing to do with the translation route, and the local model works
/// here with local translation switched off, because the user asked for this
/// one text by pressing the shortcut.
fn rewrite_request(
    state: &Mutex<WorkerState>,
    services: &Mutex<RewriteServices>,
    writer: &EventWriter,
    request_id: RequestId,
    text: &str,
    is_current: impl Fn() -> bool,
) -> Result<()> {
    let started = Instant::now();
    if text.trim().is_empty() {
        return Err(request_failure(
            TranslationFailureKind::NoText,
            "there is no text to rewrite",
            Vec::new(),
        ));
    }
    let before = recover_lock(services).statuses();
    let outcome = rewriting::rewrite(services, text, &is_current).map_err(|error| {
        request_failure(
            TranslationFailureKind::UnsupportedRequest,
            error.to_string(),
            Vec::new(),
        )
    })?;
    let after = recover_lock(services).statuses();
    if after != before {
        writer.send(&TranslationWorkerEvent::RewriteProviders { statuses: after })?;
    }
    let attempts = match outcome {
        rust_cloud_rewrite::Outcome::Rewritten {
            provider_id, text, ..
        } => {
            if !is_current() {
                return Err(TranslationCancelled.into());
            }
            return writer.send(&TranslationWorkerEvent::Rewritten {
                request_id,
                text,
                provider_id: Some(provider_id),
                processing_duration_ms: elapsed_ms(started),
            });
        }
        rust_cloud_rewrite::Outcome::UseLocal { attempts } => attempts,
        rust_cloud_rewrite::Outcome::Cancelled => return Err(TranslationCancelled.into()),
        rust_cloud_rewrite::Outcome::Exhausted { attempts } => {
            return Err(TranslationRequestFailure(rewriting::failure_report(&attempts)).into());
        }
    };
    // The local model is the reserve now. When it cannot help, the user needs to
    // know what is wrong with the service.
    let service_failure = || TranslationRequestFailure(rewriting::failure_report(&attempts)).into();
    if !attempts.is_empty()
        && !is_free_in_time(
            state,
            rust_app_core::rewrite_services::LOCAL_MODEL_WAIT,
            &is_current,
        )
    {
        return Err(service_failure());
    }
    let rewritten = with_request_engine(state, writer, |state| {
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        if !attempts.is_empty() && state.rewrite_pack().is_none() {
            return Err(service_failure());
        }
        // A translation may have had the model until now.
        let deadline = Instant::now() + translation_operation_timeout(text.chars().count());
        let engine = state.rewrite_engine(writer)?;
        engine.rewrite(text, deadline, &is_current)
    })
    .map_err(|error| {
        if error.is::<RewriteRefused>() {
            request_failure(
                TranslationFailureKind::Rejected,
                format!("{error:#}"),
                Vec::new(),
            )
        } else if error.is::<TranslationRequestFailure>() {
            error
        } else {
            local_engine_failure(error, TranslationFailureKind::Internal, Vec::new())
        }
    })?;
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    writer.send(&TranslationWorkerEvent::Rewritten {
        request_id,
        text: rewritten,
        provider_id: None,
        processing_duration_ms: elapsed_ms(started),
    })
}

#[allow(clippy::too_many_arguments)]
fn translate_text_request(
    state: &Arc<Mutex<WorkerState>>,
    providers: Option<&mut providers::ProvidersSnapshot>,
    writer: &EventWriter,
    request_id: RequestId,
    text: String,
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
    language_policy: TranslationLanguagePolicy,
    glossary: Option<&GlossaryActor>,
    history: &TranslationHistoryActor,
    is_current: impl Fn() -> bool,
) -> Result<()> {
    let started = Instant::now();
    // One direction, worked out once, used by whichever path takes the request.
    //
    // The desktop sends no languages at all: it does not know what the user
    // selected, and the local engine has always read the text and translated
    // into the other language. A service cannot do that for us — it is told
    // what to translate into — and `None` was quietly becoming
    // `TranslationLanguage::default()`, which is English. So an English
    // selection was sent to DeepL to be translated from English into English,
    // and the result claimed to be exactly that.
    // Nothing to translate is refused here rather than sent to a service, which
    // would spend an allowance to be told the same thing.
    if text.trim().is_empty() {
        return Err(request_failure(
            TranslationFailureKind::NoText,
            "there is no text to translate",
            Vec::new(),
        ));
    }
    let (source, target) =
        resolve_direction(&text, source_language, target_language, language_policy).map_err(
            |error| {
                request_failure(
                    TranslationFailureKind::UnsupportedRequest,
                    format!("{error:#}"),
                    Vec::new(),
                )
            },
        )?;

    // The list decides first, and the local engine is one row in it. When it is
    // the only row switched on — the default — this costs one comparison and
    // the request goes straight down the path it always did, without so much as
    // building a client.
    //
    // The control actor already captured this immutable provider snapshot. It
    // remains responsive to credentials and status requests while this thread
    // performs network I/O, and later adopts the request ledger only if its
    // configuration revision is still current.
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    // When the entire selection is an approved global phrase, it is safe to
    // return that translation without sending the selection to a provider.
    let approved = glossary.and_then(|glossary| {
        glossary
            .approved_whole_blocks(
                vec![text.clone()],
                source,
                target,
                &SourceContext::default(),
            )
            .ok()?
            .remove(text.trim())
            .filter(|translated| rust_translation_engine::protected_values_match(&text, translated))
    });
    if let Some(translated_text) = approved {
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        return finish(
            history,
            writer,
            TranslationResult {
                request_id,
                source_text: text,
                translated_text,
                source_language: source,
                target_language: target,
                tier: None,
                provider: None,
                attempts: Vec::new(),
                processing_duration_ms: elapsed_ms(started),
                first_token_duration_ms: 0,
                backend_request_count: 0,
                tokenize_duration_ms: 0,
                chunk_count: 1,
                protected_values_changed: false,
            },
            &is_current,
        );
    }
    let requested_direction = (source, target);
    let selection_mask = selection_glossary_mask(glossary, &text, source, target);
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    // The mask and approved terms belong to one language pair. Let the provider
    // autodetect only for an unmodified selection.
    let provider_source = if selection_mask.is_some() {
        Some(source)
    } else {
        source_language
    };
    let routed = providers.map(|snapshot| {
        route_selection(&text, selection_mask.as_ref(), |input| {
            snapshot.translate(
                input,
                provider_source.map(|language| language.code()),
                target.code(),
                &is_current,
            )
        })
    });
    let mut provider_attempts = Vec::new();
    if let Some((routed, discarded_answers)) = routed {
        match routed {
            Routed::Translated {
                provider,
                text: translated,
                attempts,
            } => {
                let backend_request_count = attempts
                    .len()
                    .saturating_add(1)
                    .try_into()
                    .unwrap_or(u32::MAX)
                    .saturating_add(discarded_answers);
                let protected_values_changed =
                    !rust_translation_engine::protected_values_match(&text, &translated);
                // Never waits for the worker's state: a model download can
                // hold it for minutes.
                return finish(
                    history,
                    writer,
                    TranslationResult {
                        request_id,
                        source_text: text,
                        translated_text: translated,
                        source_language: source,
                        target_language: target,
                        tier: None,
                        provider: Some(provider),
                        attempts,
                        processing_duration_ms: elapsed_ms(started),
                        first_token_duration_ms: 0,
                        backend_request_count,
                        tokenize_duration_ms: 0,
                        chunk_count: 1,
                        protected_values_changed,
                    },
                    &is_current,
                );
            }
            Routed::Cancelled => return Err(TranslationCancelled.into()),
            Routed::Exhausted { failure } | Routed::ProtectedValuesChanged { failure } => {
                // Nobody in the list could answer, and the local engine was not
                // in it or was switched off. Saying which service said what is
                // the only way the user can fix it.
                return Err(TranslationRequestFailure(failure).into());
            }
            // The walk reached the local engine. Below is what it does.
            Routed::UseLocalEngine { attempts } => provider_attempts = attempts,
        }
    }

    // The engine, and only now the worker's state.
    with_request_engine(state, writer, |state| {
        let local_failure_kind = if state.selected_tier.is_some() {
            TranslationFailureKind::Internal
        } else {
            TranslationFailureKind::LocalModelMissing
        };
        let (source, target) = state.local_direction(
            (source, target),
            source_language.is_some() || reliable_latin_language(&text) == Some(source),
            target_language,
            language_policy,
        );
        let mask = if requested_direction == (source, target) {
            selection_mask
        } else {
            selection_glossary_mask(glossary, &text, source, target)
        };
        // A rewrite may have had the model until now.
        let limit = translation_operation_timeout(text.chars().count());
        let (mut engine, deadline) = state
            .started_request_engine(writer, source, target, limit, &is_current)
            .map_err(|error| {
                local_engine_failure(error, local_failure_kind.clone(), provider_attempts.clone())
            })?;
        let tier = match &engine {
            RequestEngine::Direct(engine) => engine.tier(),
            RequestEngine::ViaEnglish(_) => TranslationTier::Compact,
        };
        let mut last_partial_at = None;
        let mut last_partial_text = String::new();
        let output = translate_selection(&text, mask.as_ref(), |input| match &mut engine {
            RequestEngine::ViaEnglish(pivot) => pivot.translate(input, deadline, &is_current),
            RequestEngine::Direct(engine) => engine.translate_streaming_until(
                input,
                Some(source),
                Some(target),
                deadline,
                &is_current,
                |partial, progress| {
                    if !is_current() {
                        return false;
                    }
                    // A partial may not contain the complete placeholder. Publish
                    // only the final validated result for a glossary substitution.
                    if mask.is_some() {
                        return true;
                    }
                    let now = Instant::now();
                    let should_emit = last_partial_at.is_none()
                        || last_partial_at.is_some_and(|last: Instant| {
                            now.duration_since(last) >= Duration::from_millis(30)
                        })
                        || partial.ends_with(['\n', '.', '!', '?']);
                    if should_emit && partial != last_partial_text {
                        if writer
                            .send(&TranslationWorkerEvent::Partial {
                                request_id,
                                translated_text: partial.to_owned(),
                                first_token_duration_ms: progress.first_token_duration_ms,
                                tokenize_duration_ms: progress.tokenize_duration_ms,
                                chunk_index: progress.chunk_index,
                                chunk_count: progress.chunk_count,
                            })
                            .is_err()
                        {
                            return false;
                        }
                        last_partial_at = Some(now);
                        partial.clone_into(&mut last_partial_text);
                    }
                    true
                },
            ),
        })
        .map_err(|error| {
            local_engine_failure(
                error,
                TranslationFailureKind::Internal,
                provider_attempts.clone(),
            )
        })?;
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        let result = TranslationResult {
            request_id,
            source_text: text,
            translated_text: output.text,
            source_language: output.source_language,
            target_language: output.target_language,
            tier: Some(tier),
            provider: None,
            attempts: provider_attempts,
            processing_duration_ms: elapsed_ms(started),
            first_token_duration_ms: output.first_token_duration_ms,
            backend_request_count: output.backend_request_count,
            tokenize_duration_ms: output.tokenize_duration_ms,
            chunk_count: output.chunk_count,
            protected_values_changed: output.protected_values_changed,
        };
        finish(&state.history, writer, result, &is_current)
    })
}

/// Asks the providers for one selection with its approved terms masked. When the
/// answer lost a mark, asks once more for the plain text: a translation without
/// the approved wording is better than none.
///
/// Also returns the number of answers that were thrown away.
fn route_selection(
    text: &str,
    mask: Option<&compact_glossary::MaskedTerm>,
    mut route: impl FnMut(&str) -> Routed,
) -> (Routed, u32) {
    let Some(mask) = mask else {
        return (route(text), 0);
    };
    let (provider, translated, mut earlier) = match route(&mask.input) {
        Routed::Translated {
            provider,
            text,
            attempts,
        } => (provider, text, attempts),
        other => return (other, 0),
    };
    if let Some(text) = mask.restore_text(translated) {
        return (
            Routed::Translated {
                provider,
                text,
                attempts: earlier,
            },
            0,
        );
    }
    eprintln!("selection_glossary route=provider result=values_changed retry=unmasked");
    let mut routed = route(text);
    if let Routed::Translated { attempts, .. } | Routed::UseLocalEngine { attempts } = &mut routed {
        earlier.append(attempts);
        *attempts = earlier;
    }
    (routed, 1)
}

/// The same for the local engine.
fn translate_selection(
    text: &str,
    mask: Option<&compact_glossary::MaskedTerm>,
    mut translate: impl FnMut(&str) -> Result<TranslationOutput>,
) -> Result<TranslationOutput> {
    let Some(mask) = mask else {
        return translate(text);
    };
    let requests = match translate(&mask.input) {
        Ok(mut output) => {
            if let Some(restored) = mask.restore_text(std::mem::take(&mut output.text)) {
                output.text = restored;
                return Ok(output);
            }
            output.backend_request_count
        }
        // The route via English checks the marks after its first leg.
        Err(error)
            if matches!(
                error.downcast_ref(),
                Some(block_translation::BlockContentError::ProtectedValuesChanged)
            ) =>
        {
            0
        }
        Err(error) => return Err(error),
    };
    eprintln!("selection_glossary route=local result=values_changed retry=unmasked");
    let mut output = translate(text)?;
    output.backend_request_count = output.backend_request_count.saturating_add(requests);
    Ok(output)
}

fn selection_glossary_mask(
    glossary: Option<&GlossaryActor>,
    text: &str,
    source: TranslationLanguage,
    target: TranslationLanguage,
) -> Option<compact_glossary::MaskedTerm> {
    // Include all matching entries so a broader term can protect a nested
    // phrase from substitution. The store already bounds its entry count.
    let entries = glossary?
        .lookup(
            text.to_owned(),
            source,
            target,
            SourceContext::default(),
            usize::MAX,
        )
        .ok()?;
    compact_glossary::mask_selection(text, &entries)
}

#[allow(clippy::too_many_arguments)]
fn translate_blocks_request(
    state: &Arc<Mutex<WorkerState>>,
    providers: Option<&mut providers::ProvidersSnapshot>,
    writer: &EventWriter,
    request_id: RequestId,
    base_revision: u64,
    blocks: Vec<ScreenTextBlock>,
    context: SourceContext,
    source_language: Option<TranslationLanguage>,
    target_language: Option<TranslationLanguage>,
    language_policy: TranslationLanguagePolicy,
    glossary: &GlossaryActor,
    is_current: impl Fn() -> bool,
) -> Result<()> {
    let started = Instant::now();
    let ((source, target), source_uncertain) = resolve_screen_direction_with_evidence(
        &blocks,
        source_language,
        target_language,
        language_policy,
    )
    .map_err(|error| {
        eprintln!(
            "{}",
            screen_diagnostics::direction_failure_diagnostic(request_id, &error)
        );
        request_failure(
            TranslationFailureKind::UnsupportedRequest,
            error.to_string(),
            Vec::new(),
        )
    })?;
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    eprintln!(
        "screen_translation request={request_id} stage=direction source={} target={} blocks={}",
        source.code(),
        target.code(),
        blocks.len()
    );

    let mut published = HashMap::new();

    let plan = BlockTranslationPlan::new(
        blocks,
        context,
        Vec::new(),
        TranslationBackendCapabilities::structured(),
    )?;

    let publication_context = ScreenBlockPublicationContext {
        request_id,
        base_revision,
        direction: Some(ScreenTranslationDirection {
            source_language: source,
            target_language: target,
        }),
        source_is_explicit: source_language.is_some(),
        source_uncertain,
        started,
    };
    publish_language_independent_screen_blocks(
        &plan,
        writer,
        publication_context,
        &mut published,
        &is_current,
    )?;
    let preserved_independent_count = published.len();
    if preserved_independent_count == plan.blocks.len() {
        let translated = merge_screen_blocks(&plan, Vec::new(), &published)?;
        return publish_screen_blocks(
            writer,
            publication_context,
            translated,
            TranslationBackendCapabilities::limited(),
            &mut published,
            &is_current,
        );
    }

    if let Some(snapshot) = providers {
        publish_approved_provider_blocks(
            &plan,
            writer,
            publication_context,
            &mut published,
            glossary,
            &is_current,
        )?;
        if let Some(translated) = translate_provider_batches(
            &plan,
            writer,
            publication_context,
            &mut published,
            &is_current,
            16,
            |blocks, started| {
                let texts = blocks
                    .iter()
                    .map(|block| block.source_text.as_str())
                    .collect::<Vec<_>>();
                snapshot.translate_screen_batch(
                    &texts,
                    source_language.map(TranslationLanguage::code),
                    target.code(),
                    started,
                    &is_current,
                )
            },
        )? {
            let translated = validate_completed_blocks(&plan, translated)?;
            publish_screen_blocks(
                writer,
                publication_context,
                translated,
                TranslationBackendCapabilities::limited(),
                &mut published,
                &is_current,
            )?;
            return Ok(());
        }
    }

    let retained_directional_blocks = published.len() > preserved_independent_count;
    with_request_engine(state, writer, |state| {
        let failure_kind = if state.selected_tier.is_some() {
            TranslationFailureKind::Internal
        } else {
            TranslationFailureKind::LocalModelMissing
        };
        // Once a provider or approved translation has been shown, keep its pair.
        // Copied numbers and technical literals do not bind the language of a later translation.
        let (source, target) = if retained_directional_blocks {
            (source, target)
        } else {
            state.local_screen_direction(
                &plan.blocks,
                (source, target),
                source_language.is_some(),
                target_language,
                language_policy,
            )
        };
        let publication_context = ScreenBlockPublicationContext {
            direction: Some(ScreenTranslationDirection {
                source_language: source,
                target_language: target,
            }),
            ..publication_context
        };
        publish_screen_passthrough(
            &plan,
            writer,
            publication_context,
            &mut published,
            |text| publication_context.is_already_in_target(text),
            &is_current,
        )?;
        if published.len() == plan.blocks.len() {
            let rows = merge_screen_blocks(&plan, Vec::new(), &published)?;
            return publish_screen_blocks(
                writer,
                publication_context,
                rows,
                TranslationBackendCapabilities::limited(),
                &mut published,
                &is_current,
            );
        }
        let compact =
            state.local_model_enabled && state.selected_tier == Some(TranslationTier::Compact);
        if compact {
            return translate_compact_screen_plan(
                state,
                writer,
                publication_context,
                &plan,
                &mut published,
                glossary,
                &is_current,
            );
        }
        let model_blocks = unpublished_screen_blocks(&plan, &published);
        let mut guidance = Vec::new();
        let mut guidance_ids = HashSet::new();
        for block in &model_blocks {
            if !is_current() {
                return Err(TranslationCancelled.into());
            }
            let entries = glossary.lookup(
                block.source_text.clone(),
                source,
                target,
                plan.context.clone(),
                8,
            );
            guidance.extend(
                entries?
                    .into_iter()
                    .filter(|entry| guidance_ids.insert(entry.entry_id.clone())),
            );
        }
        let limit = screen_operation_timeout(&model_blocks);
        let (engine, local_deadline) = state
            .started_request_engine(writer, source, target, limit, &is_current)
            .map_err(|error| local_engine_failure(error, failure_kind, Vec::new()))?;
        let local_plan = BlockTranslationPlan::new(
            model_blocks,
            plan.context.clone(),
            guidance,
            plan.backend_capabilities,
        )?;
        let mut publication_error = None;
        let on_block = |block: &TranslatedScreenBlock| {
            let result = validate_partial_block(&plan, block).and_then(|()| {
                publish_screen_block(
                    writer,
                    publication_context,
                    block,
                    &mut published,
                    &is_current,
                )
            });
            if let Err(error) = result {
                publication_error = Some(error);
                false
            } else {
                true
            }
        };
        let output = match engine {
            RequestEngine::ViaEnglish(pivot) => {
                pivot.translate_blocks(&local_plan.blocks, local_deadline, &is_current, on_block)
            }
            RequestEngine::Direct(engine) => engine.translate_blocks_streaming_until(
                &local_plan.blocks,
                &local_plan.context,
                &local_plan.glossary_matches,
                Some(source),
                Some(target),
                local_deadline,
                &is_current,
                on_block,
            ),
        };
        if let Some(error) = publication_error {
            return Err(error);
        }
        let output = output?;
        let translated = validate_completed_blocks(&local_plan, output.blocks)?;
        let translated = merge_screen_blocks(&plan, translated, &published)?;
        publish_screen_blocks(
            writer,
            publication_context,
            translated,
            if retained_directional_blocks {
                TranslationBackendCapabilities::limited()
            } else {
                output.capabilities
            },
            &mut published,
            &is_current,
        )?;
        release_engine_unless_warm(state.keep_warm, &mut state.engine, writer)
    })
}

fn screen_operation_timeout<'a>(blocks: impl IntoIterator<Item = &'a ScreenTextBlock>) -> Duration {
    translation_operation_timeout(
        blocks
            .into_iter()
            .map(|block| block.source_text.chars().count())
            .sum(),
    )
}

fn translate_compact_screen_plan(
    state: &mut WorkerState,
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    plan: &BlockTranslationPlan,
    published: &mut HashMap<ScreenBlockId, String>,
    glossary: &GlossaryActor,
    is_current: &impl Fn() -> bool,
) -> Result<()> {
    use compact_glossary::CompactRow;
    let direction = context
        .direction
        .ok_or_else(|| anyhow!("missing compact screen direction"))?;
    let keep_timeless = has_timeless_screen_context(direction, plan);
    let mut pending = Vec::new();
    let mut rows = Vec::new();
    for block in unpublished_screen_blocks(plan, published) {
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        let prepared = glossary.compact_row(
            &block,
            direction.source_language,
            direction.target_language,
            &plan.context,
        )?;
        let prepared = if keep_timeless
            && matches!(&prepared, CompactRow::Plain)
            && block.source_text.trim().eq_ignore_ascii_case("Timeless")
        {
            CompactRow::Fixed(unchanged_screen_block(&block))
        } else {
            prepared
        };
        if let CompactRow::Fixed(row) = prepared {
            if row.completion == BlockCompletion::Completed {
                validate_partial_block(plan, &row)?;
            }
            publish_screen_block(writer, context, &row, published, is_current)?;
            rows.push(row);
        } else {
            pending.push((block, prepared));
        }
    }
    if !pending.is_empty() {
        let deadline =
            Instant::now() + screen_operation_timeout(pending.iter().map(|(block, _)| block));
        let mut engine = state
            .request_engine(
                writer,
                direction.source_language,
                direction.target_language,
                deadline,
                is_current,
            )
            .map_err(|error| {
                local_engine_failure(error, TranslationFailureKind::Internal, Vec::new())
            })?;
        for (block, prepared) in pending {
            if !is_current() {
                return Err(TranslationCancelled.into());
            }
            // Glossary matching uses the original bytes. Keep the full block as
            // local context when an approved sentence has split the model input.
            let original_block =
                matches!(&prepared, CompactRow::Sentences(_)).then_some(block.source_text.as_str());
            let mut input = block.clone();
            let mut translate = |text: &str| {
                let source = direction.source_language;
                let target = direction.target_language;
                let model_input =
                    compact_spanish::screen_model_input(text, source, target, original_block);
                input.source_text.clear();
                input
                    .source_text
                    .push_str(model_input.as_deref().unwrap_or(text));
                let mut row = translate_compact_screen_fragment(
                    &mut engine,
                    &input,
                    direction,
                    deadline,
                    is_current,
                )?;
                if row.completion == BlockCompletion::Completed
                    && let Some(repaired) = compact_spanish::repair_screen_translation(
                        text,
                        &row.translated_text,
                        source,
                        target,
                        original_block,
                    )
                {
                    row.translated_text = repaired;
                }
                Ok(row)
            };
            let row = match prepared {
                CompactRow::Sentences(sentences) => sentences.translate(&block, translate)?,
                CompactRow::Masked(mask) => mask.restore(translate(&mask.input)?),
                CompactRow::Plain => {
                    // Older captures can contain a stat and its caption in one OCR row.
                    if keep_timeless
                        && let Some((stat, title_first)) =
                            split_timeless_spell_stat(&block.source_text)
                    {
                        let mut row = translate(stat)?;
                        if row.completion == BlockCompletion::Completed {
                            row.translated_text = if title_first {
                                format!("Timeless\n{}", row.translated_text)
                            } else {
                                format!("{}\nTimeless", row.translated_text)
                            };
                        }
                        row
                    } else {
                        translate(&block.source_text)?
                    }
                }
                CompactRow::Fixed(_) => {
                    unreachable!("approved rows were published before inference")
                }
            };
            if row.completion == BlockCompletion::Completed {
                validate_partial_block(plan, &row)?;
            }
            publish_screen_block(writer, context, &row, published, is_current)?;
            rows.push(row);
        }
    }
    let rows = merge_screen_blocks(plan, rows, published)?;
    publish_screen_blocks(
        writer,
        context,
        rows,
        TranslationBackendCapabilities::limited(),
        published,
        is_current,
    )
}

fn has_timeless_screen_context(
    direction: ScreenTranslationDirection,
    plan: &BlockTranslationPlan,
) -> bool {
    use TranslationLanguage::{English, Russian};

    if (direction.source_language, direction.target_language) != (English, Russian) {
        return false;
    }
    // The title can also appear on a stream or in a capture opened from history.
    // A selected retry can carry only the caption along with the original context.
    let recognized_rows = || {
        plan.blocks
            .iter()
            .map(|row| row.source_text.as_str())
            .chain(
                plan.context
                    .nearby_text
                    .as_deref()
                    .into_iter()
                    .flat_map(str::lines),
            )
    };
    let from_game = plan
        .context
        .executable_name
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case("dota2.exe"));
    let has_duration =
        recognized_rows().any(|text| is_named_game_percentage(text, " Debuff Duration"));
    let has_amplification = recognized_rows().any(|text| {
        is_named_game_percentage(text, " Spell Amplification")
            || split_timeless_spell_stat(text).is_some()
    });
    if from_game {
        has_duration || has_amplification
    } else {
        has_duration && has_amplification
    }
}

fn split_timeless_spell_stat(text: &str) -> Option<(&str, bool)> {
    let text = text.trim();
    let (stat, title_first) = text
        .strip_prefix("Timeless")
        .filter(|stat| stat.starts_with(char::is_whitespace))
        .map(|stat| (stat.trim(), true))
        .or_else(|| {
            text.strip_suffix("Timeless")
                .filter(|stat| stat.ends_with(char::is_whitespace))
                .map(|stat| (stat.trim(), false))
        })?;
    is_named_game_percentage(stat, " Spell Amplification").then_some((stat, title_first))
}

fn is_named_game_percentage(text: &str, label: &str) -> bool {
    text.trim()
        .strip_suffix(label)
        .and_then(|amount| amount.trim_end().strip_suffix('%'))
        .is_some_and(rust_app_core::text_values::is_numeric_only_text)
}

fn translate_compact_screen_fragment(
    engine: &mut RequestEngine<'_>,
    block: &ScreenTextBlock,
    direction: ScreenTranslationDirection,
    deadline: Instant,
    is_current: &impl Fn() -> bool,
) -> Result<TranslatedScreenBlock> {
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    let expired = || TranslatedScreenBlock {
        block_id: block.block_id.clone(),
        translated_text: String::new(),
        completion: BlockCompletion::Failed,
        failure_message: Some("operation_deadline".into()),
    };
    if Instant::now() >= deadline {
        return Ok(expired());
    }
    let blocks = std::slice::from_ref(block);
    // A fragment is internal to this OCR block. Only the assembled block is published.
    let result = match engine {
        RequestEngine::ViaEnglish(pivot) => {
            pivot.translate_blocks(blocks, deadline, is_current, |_| is_current())
        }
        RequestEngine::Direct(engine) => engine.translate_blocks_streaming_until(
            blocks,
            &SourceContext::default(),
            &[],
            Some(direction.source_language),
            Some(direction.target_language),
            deadline,
            is_current,
            |_| is_current(),
        ),
    };
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    if Instant::now() >= deadline {
        return Ok(expired());
    }
    let mut rows = result?.blocks.into_iter();
    let row = rows
        .next()
        .ok_or_else(|| anyhow!("translation omitted a screen block id"))?;
    anyhow::ensure!(
        row.block_id == block.block_id && rows.next().is_none(),
        "translation returned unexpected screen block IDs"
    );
    Ok(row)
}

fn publish_language_independent_screen_blocks(
    plan: &BlockTranslationPlan,
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    published: &mut HashMap<ScreenBlockId, String>,
    is_current: &impl Fn() -> bool,
) -> Result<()> {
    publish_screen_passthrough(
        plan,
        writer,
        ScreenBlockPublicationContext {
            direction: None,
            ..context
        },
        published,
        |text| {
            use rust_app_core::text_values::{is_numeric_only_text, is_technical_only_text};

            is_numeric_only_text(text) || is_technical_only_text(text)
        },
        is_current,
    )
}

fn publish_screen_passthrough(
    plan: &BlockTranslationPlan,
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    published: &mut HashMap<ScreenBlockId, String>,
    keep_source: impl Fn(&str) -> bool,
    is_current: &impl Fn() -> bool,
) -> Result<()> {
    for block in &plan.blocks {
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        if !published.contains_key(&block.block_id) && keep_source(&block.source_text) {
            let preserved = unchanged_screen_block(block);
            validate_partial_block(plan, &preserved)?;
            publish_screen_block(writer, context, &preserved, published, is_current)?;
        }
    }
    Ok(())
}

fn unchanged_screen_block(block: &ScreenTextBlock) -> TranslatedScreenBlock {
    TranslatedScreenBlock {
        block_id: block.block_id.clone(),
        translated_text: block.source_text.clone(),
        completion: BlockCompletion::Completed,
        failure_message: None,
    }
}

fn unpublished_screen_blocks(
    plan: &BlockTranslationPlan,
    published: &HashMap<ScreenBlockId, String>,
) -> Vec<ScreenTextBlock> {
    plan.blocks
        .iter()
        .filter(|block| !published.contains_key(&block.block_id))
        .cloned()
        .collect()
}

fn local_engine_failure(
    error: anyhow::Error,
    fallback: TranslationFailureKind,
    attempts: Vec<TranslationAttemptReport>,
) -> anyhow::Error {
    if error.downcast_ref::<TranslationCancelled>().is_some() {
        return error;
    }
    if let Some(LocalPackSelectionError::Missing { catalog_id }) =
        error.downcast_ref::<LocalPackSelectionError>()
    {
        return TranslationRequestFailure(TranslationFailureReport {
            kind: TranslationFailureKind::LocalModelMissing,
            provider_id: None,
            retry_after_ms: None,
            required_catalog_id: Some(catalog_id.clone()),
            detail: format!("{error:#}"),
            attempts,
        })
        .into();
    }
    let kind = if error.is::<compact_pivot::PivotDeadline>()
        || error.is::<rust_translation_engine::TranslationTimedOut>()
    {
        TranslationFailureKind::Timeout
    } else if let Some(content) = error.downcast_ref::<block_translation::BlockContentError>() {
        match content {
            block_translation::BlockContentError::Empty => TranslationFailureKind::EmptyResponse,
            block_translation::BlockContentError::ProtectedValuesChanged => {
                TranslationFailureKind::Rejected
            }
        }
    } else if error.is::<rust_translation_engine::TranslationInputTooLong>() {
        TranslationFailureKind::UnsupportedRequest
    } else if error.is::<rust_translation_engine::TranslationIncomplete>() {
        TranslationFailureKind::Rejected
    } else if error
        .downcast_ref::<LocalPackSelectionError>()
        .is_some_and(|error| matches!(error, LocalPackSelectionError::UnsupportedPair))
    {
        TranslationFailureKind::UnsupportedRequest
    } else {
        fallback
    };
    request_failure(kind, format!("{error:#}"), attempts)
}

fn merge_screen_blocks(
    plan: &BlockTranslationPlan,
    mut translated: Vec<TranslatedScreenBlock>,
    published: &HashMap<ScreenBlockId, String>,
) -> Result<Vec<TranslatedScreenBlock>> {
    for (block_id, text) in published {
        if let Some(block) = translated.iter().find(|block| &block.block_id == block_id) {
            if block.completion != BlockCompletion::Completed || &block.translated_text != text {
                bail!("translation attempted to replace an accepted screen block");
            }
        } else {
            translated.push(TranslatedScreenBlock {
                block_id: block_id.clone(),
                translated_text: text.clone(),
                completion: BlockCompletion::Completed,
                failure_message: None,
            });
        }
    }
    validate_completed_blocks(plan, translated)
}

fn with_request_engine<T>(
    state: &Mutex<WorkerState>,
    writer: &EventWriter,
    operation: impl FnOnce(&mut WorkerState) -> Result<T>,
) -> Result<T> {
    let mut state = recover_lock(state);
    let pivot_was_loaded = state.compact_pivot_loaded();
    let attempt = catch_unwind(AssertUnwindSafe(|| operation(&mut state)));
    if state
        .engine
        .as_mut()
        .is_some_and(TranslationEngine::take_runtime_accessed)
    {
        state.engine_last_used = Some(Instant::now());
    }
    let result = match attempt {
        Ok(result) => result,
        Err(panic) => {
            // The process keeps serving requests, but not with an engine that a
            // panic may have left half way through a change.
            state.compact_pivot = None;
            if pivot_was_loaded {
                let _ = state.report_compact_pivot(writer, false);
            }
            let _ = release_engine(&mut state.engine, writer, false);
            resume_unwind(panic);
        }
    };
    let keep_warm = state.keep_warm;
    if !keep_warm {
        state.compact_pivot = None;
    }
    // Hold the worker lock through cleanup and the corresponding residency report.
    let cleanup = release_engine_unless_warm(keep_warm, &mut state.engine, writer);
    let pivot_loaded = state.compact_pivot_loaded();
    let pivot_report = if pivot_loaded == pivot_was_loaded {
        Ok(())
    } else {
        state.report_compact_pivot(writer, pivot_loaded)
    };
    result.and_then(|value| cleanup.and(pivot_report).map(|()| value))
}

fn publish_approved_provider_blocks(
    plan: &BlockTranslationPlan,
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    published: &mut HashMap<ScreenBlockId, String>,
    glossary: &GlossaryActor,
    is_current: &impl Fn() -> bool,
) -> Result<()> {
    let direction = context
        .direction
        .ok_or_else(|| anyhow!("missing provider screen direction"))?;
    let sources = plan
        .blocks
        .iter()
        .filter(|block| !published.contains_key(&block.block_id))
        .map(|block| block.source_text.clone())
        .collect();
    let approved = match glossary.approved_whole_blocks(
        sources,
        direction.source_language,
        direction.target_language,
        &plan.context,
    ) {
        Ok(approved) => approved,
        Err(_) => {
            eprintln!(
                "screen_translation request={} stage=glossary result=unavailable",
                context.request_id
            );
            return Ok(());
        }
    };
    for block in &plan.blocks {
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        let Some(text) = approved.get(block.source_text.trim()) else {
            continue;
        };
        if published.contains_key(&block.block_id)
            || context.is_already_in_target(&block.source_text)
        {
            continue;
        }
        let row = TranslatedScreenBlock {
            block_id: block.block_id.clone(),
            translated_text: text.clone(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        };
        // An unsafe saved candidate cannot replace a verified provider translation.
        // The ordinary route sees only the original source of this block.
        if validate_partial_block(plan, &row).is_ok() {
            publish_screen_block(writer, context, &row, published, is_current)?;
        }
    }
    Ok(())
}

#[cfg(test)]
fn translate_provider_blocks(
    plan: &BlockTranslationPlan,
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    published: &mut HashMap<ScreenBlockId, String>,
    is_current: &impl Fn() -> bool,
    mut route: impl FnMut(&ScreenTextBlock, Instant) -> Routed,
) -> Result<Option<Vec<TranslatedScreenBlock>>> {
    translate_provider_batches(
        plan,
        writer,
        context,
        published,
        is_current,
        1,
        |blocks, started| blocks.iter().map(|block| route(block, started)).collect(),
    )
}

fn translate_provider_batches(
    plan: &BlockTranslationPlan,
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    published: &mut HashMap<ScreenBlockId, String>,
    is_current: &impl Fn() -> bool,
    max_blocks: usize,
    mut route: impl FnMut(&[&ScreenTextBlock], Instant) -> Vec<Routed>,
) -> Result<Option<Vec<TranslatedScreenBlock>>> {
    let already_in_target = |text: &str| context.is_already_in_target(text);
    let mut translated = vec![None; plan.blocks.len()];
    let mut pending = Vec::new();
    for (index, block) in plan.blocks.iter().enumerate() {
        if let Some(accepted) = published.get(&block.block_id) {
            translated[index] = Some(TranslatedScreenBlock {
                block_id: block.block_id.clone(),
                translated_text: accepted.clone(),
                completion: BlockCompletion::Completed,
                failure_message: None,
            });
        } else if already_in_target(&block.source_text) {
            // Re-evaluate the local target before publishing these rows if the
            // route changes languages while falling back to the local engine.
            translated[index] = Some(unchanged_screen_block(block));
        } else {
            pending.push((index, block));
        }
    }
    let mut pending = pending.as_slice();
    let mut use_local = false;
    while !pending.is_empty() {
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        // Bounded network and publication latency. Even worst-case JSON escaping
        // for this many raw UTF-8 bytes fits DeepL's 128 KiB body limit.
        const MAX_BATCH_SOURCE_BYTES: usize = 12 * 1024;
        let mut bytes = 0;
        let count = pending
            .iter()
            .take(max_blocks)
            .take_while(|(_, block)| {
                bytes += block.source_text.len();
                bytes <= MAX_BATCH_SOURCE_BYTES
            })
            .count()
            .max(1);
        let (batch, remaining) = pending.split_at(count);
        pending = remaining;
        let inputs = batch.iter().map(|(_, block)| *block).collect::<Vec<_>>();
        let outcomes = route(&inputs, Instant::now());
        if !is_current() {
            return Err(TranslationCancelled.into());
        }
        if outcomes.len() != batch.len() {
            bail!("screen translation route returned an unexpected number of translations");
        }
        let mut terminal_failure = None;
        for (&(index, block), outcome) in batch.iter().zip(outcomes) {
            match outcome {
                Routed::Translated { text, .. } => {
                    let mut translated_block = TranslatedScreenBlock {
                        block_id: block.block_id.clone(),
                        translated_text: text,
                        completion: BlockCompletion::Completed,
                        failure_message: None,
                    };
                    if let Err(error) = validate_partial_block(plan, &translated_block) {
                        let Some(content_error) =
                            error.downcast_ref::<block_translation::BlockContentError>()
                        else {
                            return Err(error);
                        };
                        let code = content_error.code();
                        eprintln!(
                            "screen_translation_block request_id={} ordinal={} block_id={:?} code={code}",
                            context.request_id,
                            index + 1,
                            translated_block.block_id.diagnostic_id()
                        );
                        translated_block.translated_text.clear();
                        translated_block.completion = BlockCompletion::Failed;
                        translated_block.failure_message = Some(code.to_owned());
                    } else {
                        publish_screen_block(
                            writer,
                            context,
                            &translated_block,
                            published,
                            is_current,
                        )?;
                    }
                    translated[index] = Some(translated_block);
                }
                Routed::UseLocalEngine { .. } => use_local = true,
                Routed::Cancelled => return Err(TranslationCancelled.into()),
                Routed::ProtectedValuesChanged { .. } => {
                    translated[index] = Some(TranslatedScreenBlock {
                        block_id: block.block_id.clone(),
                        translated_text: String::new(),
                        completion: BlockCompletion::Failed,
                        failure_message: Some(
                            block_translation::BlockContentError::ProtectedValuesChanged
                                .code()
                                .into(),
                        ),
                    });
                }
                Routed::Exhausted { failure } => {
                    let provider = failure
                        .provider_id
                        .as_deref()
                        .filter(|id| rust_cloud_translation::ProviderId::KNOWN.contains(id))
                        .unwrap_or("unknown");
                    eprintln!(
                        "screen_translation request={} stage=provider ordinal={} block_id={:?} result=failed kind={:?} provider={provider:?}",
                        context.request_id,
                        index + 1,
                        block.block_id.diagnostic_id(),
                        failure.kind,
                    );
                    // Row-specific failures leave the rest of the capture eligible for translation.
                    let code = match failure.kind {
                        TranslationFailureKind::Timeout => "operation_deadline",
                        TranslationFailureKind::EmptyResponse => {
                            block_translation::BlockContentError::Empty.code()
                        }
                        _ => {
                            terminal_failure.get_or_insert(failure);
                            continue;
                        }
                    };
                    translated[index] = Some(TranslatedScreenBlock {
                        block_id: block.block_id.clone(),
                        translated_text: String::new(),
                        completion: BlockCompletion::Failed,
                        failure_message: Some(code.into()),
                    });
                }
            }
        }
        // Publish any accepted siblings in this batch before reporting a
        // terminal error or falling back. The next route sees only the rest.
        if let Some(failure) = terminal_failure {
            publish_screen_passthrough(
                plan,
                writer,
                context,
                published,
                already_in_target,
                is_current,
            )?;
            return Err(TranslationRequestFailure(failure).into());
        }
    }
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    // Let every cloud batch finish first. The local engine gets only the rows
    // that were not already published.
    if use_local {
        return Ok(None);
    }
    translated
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .map(Some)
        .ok_or_else(|| anyhow!("screen translation route omitted a screen block"))
}

#[derive(Debug, Clone, Copy)]
struct ScreenBlockPublicationContext {
    request_id: RequestId,
    base_revision: u64,
    direction: Option<ScreenTranslationDirection>,
    source_is_explicit: bool,
    source_uncertain: bool,
    started: Instant,
}

impl ScreenBlockPublicationContext {
    fn is_already_in_target(self, text: &str) -> bool {
        self.direction.is_some_and(|direction| {
            screen_text_already_in_target(
                text,
                direction.source_language,
                direction.target_language,
            ) || !self.source_is_explicit
                && same_script(direction.source_language, direction.target_language)
                && reliable_latin_language(text) == Some(direction.target_language)
        })
    }
}

fn publish_screen_blocks(
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    blocks: Vec<TranslatedScreenBlock>,
    capabilities: TranslationBackendCapabilities,
    published: &mut HashMap<ScreenBlockId, String>,
    is_current: &impl Fn() -> bool,
) -> Result<()> {
    let direction = context
        .direction
        .ok_or_else(|| anyhow!("screen translation completion has no language pair"))?;
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    for block in &blocks {
        publish_screen_block(writer, context, block, published, is_current)?;
    }
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    let outcome = match published.len() {
        0 => "empty",
        ready if ready == blocks.len() => "complete",
        _ => "partial",
    };
    screen_diagnostics::log_terminal_failures(context.request_id, &blocks);
    eprintln!(
        "screen_translation_completed request_id={} outcome={outcome} partial_count={} total_count={} elapsed_ms={}",
        context.request_id,
        published.len(),
        blocks.len(),
        elapsed_ms(context.started)
    );
    writer.send(&TranslationWorkerEvent::ScreenBlocksCompleted {
        request_id: context.request_id,
        base_revision: context.base_revision,
        blocks,
        source_language: direction.source_language,
        target_language: direction.target_language,
        source_uncertain: context.source_uncertain,
        capabilities,
        processing_duration_ms: elapsed_ms(context.started),
    })
}

fn publish_screen_block(
    writer: &EventWriter,
    context: ScreenBlockPublicationContext,
    block: &TranslatedScreenBlock,
    published: &mut HashMap<ScreenBlockId, String>,
    is_current: &impl Fn() -> bool,
) -> Result<()> {
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    if block.completion != BlockCompletion::Completed {
        return Ok(());
    }
    if let Some(previous) = published.get(&block.block_id) {
        if previous != &block.translated_text {
            bail!("translation attempted to replace an accepted screen block");
        }
        return Ok(());
    }
    writer.send(&TranslationWorkerEvent::ScreenBlockPartial {
        request_id: context.request_id,
        base_revision: context.base_revision,
        block_id: block.block_id.clone(),
        translated_text: block.translated_text.clone(),
        direction: context.direction,
    })?;
    published.insert(block.block_id.clone(), block.translated_text.clone());
    if published.len() == 1 {
        eprintln!(
            "screen_translation_first_partial request_id={} elapsed_ms={}",
            context.request_id,
            elapsed_ms(context.started)
        );
    }
    Ok(())
}

#[cfg(test)]
mod screen_progress_tests {
    use super::*;

    mod approved_provider;

    fn write_stub_compact_pack(worker: &mut WorkerState, id: &str) {
        // Verified one-byte artifacts exercise routing without real model weights.
        let pack = worker
            .catalog
            .packs
            .iter_mut()
            .find(|pack| pack.id == id)
            .unwrap();
        let path = worker.installer.bundle_path(&pack.as_bundle());
        for artifact in &mut pack.artifacts {
            artifact.bytes = 1;
            artifact.sha256 =
                "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb".into();
            artifact.compression = None;
            artifact.expanded_bytes = None;
            artifact.expanded_sha256 = None;
            let file = path.join(&artifact.relative_path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"a").unwrap();
        }
    }

    #[test]
    fn a_translation_only_model_never_rewrites_text() {
        let catalog = TranslationCatalog::load().unwrap();
        let choose = |selected: &str, installed: &[&str]| {
            super::choose_rewrite_pack(&catalog, Some(selected), |id| installed.contains(&id))
                .map(|pack| pack.id.as_str())
        };
        // The largest installed model is one of them, and still not taken.
        let installed = ["qwen35-4b-q4", "hy-mt3-7b-q4", "hy-mt3-30b-a3b-q4"];
        assert_eq!(
            choose("hy-mt3-30b-a3b-q4", &installed),
            Some("qwen35-4b-q4")
        );
        assert_eq!(choose("qwen35-4b-q4", &installed), Some("qwen35-4b-q4"));
        assert_eq!(choose("qingqiu-mt-9b-q4", &["qingqiu-mt-9b-q4"]), None);
        assert_eq!(choose("firefox-de-en-v3", &["firefox-de-en-v3"]), None);
    }

    #[test]
    fn compact_pivot_requires_verified_bundles_and_preserves_the_selected_model() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut worker = WorkerState::new(history.clone()).unwrap();
        worker.installer = BundleInstaller::new(root.path().join("models"));
        worker.runtime = LlamaRuntimeManager::new(root.path().join("runtimes"));
        worker.selected_tier = Some(TranslationTier::Compact);
        worker.selected_catalog_id = Some("firefox-de-en-v3".into());
        let spanish = TranslationLanguage::Spanish;
        let russian = TranslationLanguage::Russian;
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let deadline = Instant::now() + Duration::from_secs(60);

        for id in ["firefox-es-en-v3", "firefox-ru-en-v3.1"] {
            let error = worker
                .request_engine(&writer, spanish, russian, deadline, &|| true)
                .err()
                .expect("the next leg has no installed package yet");
            let failure = local_engine_failure(error, TranslationFailureKind::Internal, Vec::new());
            let failure = &failure
                .downcast_ref::<TranslationRequestFailure>()
                .unwrap()
                .0;
            assert_eq!(failure.kind, TranslationFailureKind::LocalModelMissing);
            assert_eq!(failure.required_catalog_id.as_deref(), Some(id));

            write_stub_compact_pack(&mut worker, id);
        }
        let worker = Arc::new(Mutex::new(worker));
        let translate = |state: &mut WorkerState| {
            let RequestEngine::ViaEnglish(pivot) =
                state.request_engine(&writer, spanish, russian, deadline, &|| true)?
            else {
                panic!("the Spanish and Russian packages must supply two legs")
            };
            // Acronyms exercise the real engine entry points without valid model weights.
            pivot.translate("USB", deadline, &|| true)
        };
        let result = with_request_engine(&worker, &writer, translate).unwrap();
        assert_eq!(result.text, "USB");
        assert_eq!(
            (result.source_language, result.target_language),
            (spanish, russian)
        );
        {
            let state = recover_lock(&worker);
            assert_eq!(
                state.selected_catalog_id.as_deref(),
                Some("firefox-de-en-v3")
            );
            assert_eq!(state.selected_tier, Some(TranslationTier::Compact));
            assert!(state.engine.is_none());
            assert!(
                state.compact_pivot.is_some(),
                "a warm pivot must survive without a direct model"
            );
        }
        assert!(
            received.try_iter().next().is_none(),
            "the acronym required no model load"
        );

        let missing = run_install(
            InstallCommand::SelectModel {
                catalog_id: "uninstalled-test-model".into(),
                keep_warm: false,
            },
            &mut recover_lock(&worker),
            &writer,
            1,
        );
        assert!(missing.is_err());
        {
            let state = recover_lock(&worker);
            assert!(state.keep_warm);
            assert!(state.compact_pivot.is_some());
        }

        run_install(
            InstallCommand::UnloadResident,
            &mut recover_lock(&worker),
            &writer,
            2,
        )
        .unwrap();
        {
            let mut state = recover_lock(&worker);
            assert!(state.compact_pivot.is_none());
            assert_eq!(
                state.selected_catalog_id.as_deref(),
                Some("firefox-de-en-v3")
            );
            state.keep_warm = false;
        }
        with_request_engine(&worker, &writer, translate).unwrap();
        assert!(recover_lock(&worker).compact_pivot.is_none());
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn automatic_compact_review_reports_missing_direct_pack_instead_of_changing_languages() {
        use TranslationLanguage::{English, Russian, Spanish};

        let text = "Las instrucciones, tal como explican en la descripción.";
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("glossary.json");
        let context = SourceContext::default();
        // This entry can incorrectly complete the request only if the language
        // pair changes to EN→RU. Neither branch needs real model weights.
        let mut store = glossary::GlossaryStore::empty(path.clone());
        store
            .save(
                rust_protocol::GlossaryEntryDraft {
                    source_phrase: text.into(),
                    approved_translation: "Подтверждено для другой пары.".into(),
                    source_language: English,
                    target_language: Russian,
                    context: context.clone(),
                    example: text.into(),
                    origin: GlossaryOrigin::Confirmed,
                },
                1,
            )
            .unwrap();
        let (glossary, glossary_thread) = GlossaryActor::start(path).unwrap();
        let (history, history_thread) =
            TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut worker = WorkerState::new(history.clone()).unwrap();
        worker.selected_tier = Some(TranslationTier::Compact);
        worker.selected_catalog_id = Some("firefox-ru-en-v3.1".into());
        worker.installer = BundleInstaller::new(root.path().join("models"));
        write_stub_compact_pack(&mut worker, "firefox-ru-en-v3.1");
        let mut block = provider_plan().blocks.remove(0);
        block.source_text = text.into();
        let policy = TranslationLanguagePolicy::default();
        // "Gift" occurs in both English and German. With no grammatical
        // evidence for a provisional German reading, keep the installed fallback.
        let ambiguous = ScreenTextBlock {
            source_text: "Gift".into(),
            ..block.clone()
        };
        assert_eq!(
            worker.local_screen_direction(
                &[ambiguous],
                (TranslationLanguage::German, English),
                false,
                None,
                policy,
            ),
            (English, Russian)
        );
        let path = "C:/les/leur/avec/pour/sous/sans/elles/elle/aux/ce/cette/note.txt";
        let path_block = ScreenTextBlock {
            source_text: path.into(),
            ..block.clone()
        };
        assert_eq!(
            latin_function_word_language(path),
            Some(TranslationLanguage::French)
        );
        assert_eq!(
            worker.local_screen_direction(
                std::slice::from_ref(&path_block),
                (TranslationLanguage::French, English),
                false,
                None,
                policy,
            ),
            (English, Russian)
        );
        assert_ne!(
            latin_function_word_language(&format!("{text}\n{path}")),
            Some(Spanish)
        );
        assert_eq!(
            worker.local_screen_direction(
                &[block.clone(), path_block],
                (Spanish, English),
                false,
                None,
                policy
            ),
            (Spanish, English)
        );
        assert_eq!(
            resolve_screen_direction(std::slice::from_ref(&block), None, None, policy).unwrap(),
            (Spanish, English)
        );
        let (events, received) = mpsc::channel();
        let result = translate_blocks_request(
            &Arc::new(Mutex::new(worker)),
            None,
            &EventWriter { events },
            RequestId::new(),
            1,
            vec![block],
            context,
            None,
            None,
            policy,
            &glossary,
            || true,
        );
        glossary.shutdown();
        glossary_thread.join().unwrap();
        history.shutdown();
        history_thread.join().unwrap();
        let error = result.expect_err("a Spanish review requires its missing Spanish package");
        let failure = &error.downcast_ref::<TranslationRequestFailure>().unwrap().0;
        assert_eq!(failure.kind, TranslationFailureKind::LocalModelMissing);
        assert_eq!(
            failure.required_catalog_id.as_deref(),
            Some("firefox-es-en-v3")
        );
        assert!(!received.try_iter().any(|event| matches!(
            event,
            TranslationWorkerEvent::ScreenBlockPartial { .. }
                | TranslationWorkerEvent::ScreenBlocksCompleted { .. }
        )));
    }

    #[test]
    fn confirmed_new_screen_languages_request_the_right_missing_compact_pack() {
        use TranslationLanguage::{Czech, English, Polish, Russian, Turkish};

        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut worker = WorkerState::new(history.clone()).unwrap();
        worker.selected_tier = Some(TranslationTier::Compact);
        worker.selected_catalog_id = Some("firefox-ru-en-v3.1".into());
        worker.installer = BundleInstaller::new(root.path().join("models"));
        write_stub_compact_pack(&mut worker, "firefox-ru-en-v3.1");
        let policy = TranslationLanguagePolicy::default();

        for (language, expected_pack, text) in [
            (
                Polish,
                "firefox-pl-en-v3",
                "Proszę sprawdzić, czy najnowsza wersja dokumentu została zapisana w odpowiednim folderze. Jutro pójdziemy na spacer, jeśli pogoda będzie dobra.",
            ),
            (
                Czech,
                "firefox-cs-en-v3",
                "Otevřete nastavení a vyberte položku, kterou chcete změnit. Příští týden navštívíme přátele, kteří bydlí nedaleko náměstí.",
            ),
            (
                Turkish,
                "firefox-tr-en-v3",
                "Değişiklikleri görmek için uygulamanın ayarlarını açın ve sayfayı yeniden yükleyin. Gelecek hafta arkadaşlarımızla birlikte kıyıya gideceğiz.",
            ),
        ] {
            let mut block = provider_plan().blocks.remove(0);
            block.source_text = text.into();
            let blocks = [block];
            let detected = resolve_screen_direction(&blocks, None, None, policy).unwrap();
            assert_eq!(detected, (language, English));
            assert_eq!(
                worker.local_screen_direction(&blocks, detected, false, None, policy),
                detected
            );
            assert_eq!(
                select_local_catalog_id(
                    &worker.catalog,
                    worker.selected_tier,
                    worker.selected_catalog_id.as_deref(),
                    language,
                    English,
                    |id| worker.model_installed(id),
                ),
                Err(LocalPackSelectionError::Missing {
                    catalog_id: expected_pack.into()
                })
            );
            let pivot = compact_pivot_packs(&worker.catalog, language, Russian).unwrap();
            assert_eq!(
                (pivot.0.id.as_str(), pivot.1.id.as_str()),
                (expected_pack, "firefox-ru-en-v3.1")
            );
        }
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn compact_pivot_emits_only_one_assembled_partial_for_a_glossary_sentence() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("glossary.json");
        let context = SourceContext {
            document_name: Some("GGBEE keyboard".into()),
            ..Default::default()
        };
        let (source, target) = (TranslationLanguage::Spanish, TranslationLanguage::Russian);
        let phrase = "Aunque el soft algo limitado.";
        let approved = "Хотя возможности ПО ограничены.";
        let mut store = glossary::GlossaryStore::empty(path.clone());
        store
            .save(
                rust_protocol::GlossaryEntryDraft {
                    source_phrase: phrase.into(),
                    approved_translation: approved.into(),
                    source_language: source,
                    target_language: target,
                    context: context.clone(),
                    example: phrase.into(),
                    origin: GlossaryOrigin::Confirmed,
                },
                1,
            )
            .unwrap();
        let (glossary, glossary_thread) = GlossaryActor::start(path).unwrap();
        let (history, history_thread) =
            TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut worker = WorkerState::new(history.clone()).unwrap();
        worker.selected_tier = Some(TranslationTier::Compact);
        worker.selected_catalog_id = Some("firefox-ru-en-v3.1".into());
        worker.installer = BundleInstaller::new(root.path().join("models"));
        worker.runtime = LlamaRuntimeManager::new(root.path().join("runtimes"));
        for id in ["firefox-es-en-v3", "firefox-ru-en-v3.1"] {
            write_stub_compact_pack(&mut worker, id);
        }
        let mut block = provider_plan().blocks.remove(0);
        block.source_text = format!("{phrase}  USB");
        let block_id = block.block_id.clone();
        let (events, received) = mpsc::channel();
        let state = Arc::new(Mutex::new(worker));
        let result = translate_blocks_request(
            &state,
            None,
            &EventWriter { events },
            RequestId::new(),
            17,
            vec![block],
            context,
            Some(source),
            Some(target),
            TranslationLanguagePolicy::default(),
            &glossary,
            || true,
        );
        glossary.shutdown();
        glossary_thread.join().unwrap();
        history.shutdown();
        history_thread.join().unwrap();
        result.unwrap();
        let events = received.try_iter().collect::<Vec<_>>();
        let [
            TranslationWorkerEvent::ScreenBlockPartial {
                block_id: id,
                translated_text,
                base_revision: 17,
                ..
            },
            TranslationWorkerEvent::ScreenBlocksCompleted {
                blocks,
                base_revision: 17,
                ..
            },
        ] = events.as_slice()
        else {
            panic!("expected only the assembled block, then completion");
        };
        assert_eq!(id, &block_id);
        assert_eq!(translated_text, &format!("{approved}  USB"));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].block_id, block_id);
        assert_eq!(blocks[0].translated_text, *translated_text);
    }

    #[test]
    fn compact_glossary_sentence_keeps_program_context_for_its_neighbor() {
        use compact_glossary::CompactRow;

        let root = tempfile::tempdir().unwrap();
        let mut store = glossary::GlossaryStore::empty(root.path().join("glossary.json"));
        let context = SourceContext {
            document_name: Some("Keyboard review".into()),
            ..Default::default()
        };
        let (source, target) = (TranslationLanguage::Spanish, TranslationLanguage::Russian);
        let phrase = "Aunque el soft algo limitado.";
        let instruction = r#"Ejecutar "Tools 2.exe" en \Release."#;
        let approved = r#"Запустите "Tools 2.exe" из \Release."#;
        store
            .save(
                rust_protocol::GlossaryEntryDraft {
                    source_phrase: instruction.into(),
                    approved_translation: approved.into(),
                    source_language: source,
                    target_language: target,
                    context: context.clone(),
                    example: instruction.into(),
                    origin: GlossaryOrigin::Confirmed,
                },
                1,
            )
            .unwrap();
        let mut block = provider_plan().blocks.remove(0);
        block.source_text = format!("{phrase} {instruction}");
        let candidates = store.ranked_matches(&block.source_text, source, target, &context);
        let CompactRow::Sentences(plan) =
            compact_glossary::prepare_row_for_pair(&block, candidates, source, target)
        else {
            panic!("the program instruction should be approved separately");
        };

        let mut requests = Vec::new();
        let translated = "Хотя программное обеспечение несколько ограничено.";
        let result = plan
            .translate(&block, |fragment| {
                let model_input = compact_spanish::screen_model_input(
                    fragment,
                    source,
                    target,
                    Some(&block.source_text),
                );
                requests.push(model_input.unwrap_or_else(|| fragment.to_owned()));
                Ok(TranslatedScreenBlock {
                    block_id: block.block_id.clone(),
                    translated_text: translated.into(),
                    completion: BlockCompletion::Completed,
                    failure_message: None,
                })
            })
            .unwrap();
        assert_eq!(requests, ["Aunque el software algo limitado."]);
        assert_eq!(result.completion, BlockCompletion::Completed);
        assert_eq!(result.translated_text, format!("{translated} {approved}"));
    }

    #[test]
    fn approved_compact_blocks_publish_only_verified_rows_without_a_model() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("glossary.json");
        let context = SourceContext {
            document_name: Some("GGBEE keyboard".into()),
            ..Default::default()
        };
        let mut store = glossary::GlossaryStore::empty(path.clone());
        let mut blocks = provider_plan().blocks;
        let (source, target) = (TranslationLanguage::Spanish, TranslationLanguage::Russian);
        for (block, (text, translation)) in blocks
            .iter_mut()
            .zip([("Precio 25%", "Цена 52%"), ("El teclado", "Клавиатура")])
        {
            block.source_text = text.into();
            store
                .save(
                    rust_protocol::GlossaryEntryDraft {
                        source_phrase: text.into(),
                        approved_translation: translation.into(),
                        source_language: source,
                        target_language: target,
                        context: context.clone(),
                        example: text.into(),
                        origin: rust_protocol::GlossaryOrigin::Confirmed,
                    },
                    1,
                )
                .unwrap();
        }
        let (glossary, glossary_thread) = GlossaryActor::start(path).unwrap();
        let (history, history_thread) =
            TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut worker = WorkerState::new(history.clone()).unwrap();
        worker.selected_tier = Some(TranslationTier::Compact);
        worker.selected_catalog_id = Some("firefox-ru-en-v3.1".into());
        worker.installer = BundleInstaller::new(root.path().join("missing-models"));
        worker.runtime = LlamaRuntimeManager::new(root.path().join("missing-runtime"));
        let state = Arc::new(Mutex::new(worker));
        let (events, received) = mpsc::channel();
        let request = RequestId::new();
        let result = translate_blocks_request(
            &state,
            None,
            &EventWriter { events },
            request,
            7,
            blocks,
            context,
            Some(source),
            Some(target),
            TranslationLanguagePolicy::default(),
            &glossary,
            || true,
        );
        glossary.shutdown();
        glossary_thread.join().unwrap();
        history.shutdown();
        history_thread.join().unwrap();
        result.unwrap();
        let events = received.try_iter().collect::<Vec<_>>();
        let [
            TranslationWorkerEvent::ScreenBlockPartial {
                request_id,
                base_revision: 7,
                block_id,
                translated_text,
                direction: Some(direction),
            },
            TranslationWorkerEvent::ScreenBlocksCompleted {
                blocks,
                base_revision: 7,
                ..
            },
        ] = events.as_slice()
        else {
            panic!("expected one verified partial followed by completion");
        };
        assert_eq!(*request_id, request);
        assert_eq!(
            (direction.source_language, direction.target_language),
            (source, target)
        );
        assert_eq!(block_id.as_str(), "b");
        assert_eq!(translated_text, "Клавиатура");
        assert_eq!(blocks[0].completion, BlockCompletion::Failed);
        assert_eq!(
            blocks[0].failure_message.as_deref(),
            Some("protected_values_changed")
        );
        assert!(blocks[0].translated_text.is_empty());
        assert_eq!(blocks[1].translated_text, *translated_text);
        assert!(recover_lock(&state).engine.is_none());
    }

    #[test]
    fn independent_blocks_finish_without_model_and_cancellation_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let (glossary, glossary_thread) =
            GlossaryActor::start(root.path().join("glossary.json")).unwrap();
        let mut worker = WorkerState::new(history.clone()).unwrap();
        worker.local_model_enabled = false;
        worker.installer = BundleInstaller::new(root.path().join("missing-models"));
        worker.runtime = LlamaRuntimeManager::new(root.path().join("missing-runtime"));
        let state = Arc::new(Mutex::new(worker));
        let mut plan = provider_plan();
        plan.blocks[0].source_text = "198-5130".into();
        plan.blocks[1].source_text = "+25 35% 002-03".into();
        plan.blocks.push(ScreenTextBlock {
            block_id: ScreenBlockId::from("c"),
            source_text: "GET /v1/openFile".into(),
            ..plan.blocks[0].clone()
        });
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let result = translate_blocks_request(
            &state,
            None,
            &writer,
            RequestId::new(),
            0,
            plan.blocks.clone(),
            plan.context.clone(),
            Some(TranslationLanguage::English),
            Some(TranslationLanguage::Russian),
            TranslationLanguagePolicy::default(),
            &glossary,
            || true,
        );
        let emitted = received.try_iter().collect::<Vec<_>>();
        let cancelled = translate_blocks_request(
            &state,
            None,
            &writer,
            RequestId::new(),
            0,
            plan.blocks.clone(),
            plan.context.clone(),
            Some(TranslationLanguage::English),
            Some(TranslationLanguage::Russian),
            TranslationLanguagePolicy::default(),
            &glossary,
            || false,
        );
        glossary.shutdown();
        glossary_thread.join().unwrap();
        history.shutdown();
        history_thread.join().unwrap();
        result.unwrap();
        assert!(recover_lock(&state).engine.is_none());
        assert_eq!(emitted.len(), 4, "three partials and final completion only");
        assert!(emitted[..3].iter().all(|event| matches!(
            event,
            TranslationWorkerEvent::ScreenBlockPartial {
                direction: None,
                ..
            }
        )));
        let TranslationWorkerEvent::ScreenBlocksCompleted { blocks, .. } = emitted.last().unwrap()
        else {
            panic!("language-independent rows must complete without any backend");
        };
        for (source, translated) in plan.blocks.iter().zip(blocks) {
            assert_eq!(source.block_id, translated.block_id);
            assert_eq!(source.source_text, translated.translated_text);
            assert_eq!(translated.completion, BlockCompletion::Completed);
        }
        assert!(
            cancelled
                .unwrap_err()
                .downcast_ref::<TranslationCancelled>()
                .is_some()
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn numeric_passthrough_never_routes_to_provider_but_mixed_text_stays_validated() {
        let mut plan = provider_plan();
        plan.blocks[0].source_text = "198-5130".into();
        for mixed_result in ["Урон 25", "Урон 26"] {
            let (events, received) = mpsc::channel();
            let writer = EventWriter { events };
            let mut published = HashMap::new();
            let mut routed = Vec::new();
            publish_language_independent_screen_blocks(
                &plan,
                &writer,
                context(),
                &mut published,
                &|| true,
            )
            .unwrap();
            let result = translate_provider_blocks(
                &plan,
                &writer,
                context(),
                &mut published,
                &|| true,
                |block, _| {
                    routed.push(block.block_id.clone());
                    Routed::Translated {
                        provider: "fixture".into(),
                        text: mixed_result.into(),
                        attempts: Vec::new(),
                    }
                },
            );
            assert_eq!(routed, vec![ScreenBlockId::from("b")]);
            assert_eq!(
                published.get(&ScreenBlockId::from("a")).map(String::as_str),
                Some("198-5130")
            );
            let output = validate_completed_blocks(&plan, result.unwrap().unwrap()).unwrap();
            assert_eq!(output[0].completion, BlockCompletion::Completed);
            assert_eq!(output[0].translated_text, "198-5130");
            if mixed_result == "Урон 25" {
                assert_eq!(output[1].completion, BlockCompletion::Completed);
                assert_eq!(output[1].translated_text, mixed_result);
                assert_eq!(received.try_iter().count(), 2);
            } else {
                assert_eq!(output[1].completion, BlockCompletion::Failed);
                assert!(output[1].translated_text.is_empty());
                assert_eq!(
                    output[1].failure_message.as_deref(),
                    Some("protected_values_changed")
                );
                assert_eq!(received.try_iter().count(), 1);
            }
        }
    }

    fn provider_plan() -> BlockTranslationPlan {
        BlockTranslationPlan::new(
            ["a", "b"]
                .into_iter()
                .map(|id| ScreenTextBlock {
                    block_id: id.into(),
                    source_text: "Damage 25".into(),
                    bounds: rust_protocol::PhysicalRect {
                        x: 0,
                        y: 0,
                        width: 100,
                        height: 20,
                    },
                    quad: None,
                    fragment_quads: Vec::new(),
                    fragments: Vec::new(),
                    confidence_milli: 900,
                    ocr_readings_disagree: false,
                })
                .collect(),
            SourceContext::default(),
            Vec::new(),
            TranslationBackendCapabilities::limited(),
        )
        .unwrap()
    }

    #[test]
    fn brand_only_screen_capture_has_weak_source_evidence() {
        use TranslationLanguage::{English, Spanish};

        assert!(short_latin_screen_evidence("ideal\nDepo"));
        assert!(!short_latin_screen_evidence("Click here to save."));
        assert!(!short_latin_screen_evidence("Перезарядка"));

        let rows = ["ideal", "Depo"].map(|text| ScreenTextBlock {
            block_id: ScreenBlockId::from(text),
            source_text: text.into(),
            bounds: rust_protocol::PhysicalRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            quad: None,
            fragments: Vec::new(),
            fragment_quads: Vec::new(),
            confidence_milli: 999,
            ocr_readings_disagree: false,
        });
        let policy = TranslationLanguagePolicy::default();
        let ((_, target), uncertain) = resolve_screen_direction_with_evidence(
            &rows,
            None,
            Some(TranslationLanguage::Russian),
            policy,
        )
        .unwrap();
        assert_eq!(target, TranslationLanguage::Russian);
        assert!(uncertain);
        assert_eq!(
            resolve_screen_direction_with_evidence(&rows, Some(Spanish), Some(English), policy)
                .unwrap(),
            ((Spanish, English), false)
        );
    }

    #[test]
    fn protected_screen_literals_do_not_choose_the_source_language() {
        use TranslationLanguage::{English, French, German, Russian};

        let mut plan = provider_plan();
        plan.blocks.truncate(1);
        let block = &mut plan.blocks[0];
        let policy = TranslationLanguagePolicy::default();
        for (text, expected_source, target) in [
            (
                r"Open C:\Program Files\app.exe and keep D:/test suite/Config.JSON.",
                English,
                Russian,
            ),
            ("GET /v1/openFile", English, Russian),
            (
                "HEAD https://api.example.test/v1/ping?q=a",
                English,
                Russian,
            ),
            (
                r"Ouvrez C:\Program Files\app.exe et gardez D:/test suite/Config.JSON.",
                French,
                Russian,
            ),
            (
                "Verwenden Sie GET /v1/openFile und PATCH /v1/updateFile.",
                German,
                Russian,
            ),
            (
                "Use GET /v1/openFile and PATCH /v1/updateFile.",
                English,
                Russian,
            ),
            (
                "Ouvrez les paramètres avant de lancer GET /v1/openFile.",
                French,
                Russian,
            ),
            (
                "Öffnen Sie zuerst die Einstellungen für GET /v1/openFile.",
                German,
                Russian,
            ),
            (
                "Проверьте настройки и запустите GET /v1/openFile.",
                Russian,
                English,
            ),
        ] {
            block.source_text = text.into();
            assert_eq!(
                resolve_screen_direction(std::slice::from_ref(block), None, Some(target), policy)
                    .unwrap(),
                (expected_source, target),
                "{text}"
            );
            assert_eq!(
                resolve_screen_direction(std::slice::from_ref(block), None, None, policy).unwrap(),
                (expected_source, policy.target_for(expected_source)),
                "{text}"
            );
        }
        for text in [
            "Проверьте настройки и запустите GET /v1/openFile.",
            "25 февраля 2025 GET /v1/openFile",
        ] {
            block.source_text = text.into();
            assert!(matches!(
                resolve_screen_direction(std::slice::from_ref(block), None, Some(Russian), policy),
                Err(DirectionError::SourceAndTargetSame)
            ));
        }
        block.source_text = "GET /v1/openFile".into();
        assert_eq!(
            resolve_screen_direction(
                std::slice::from_ref(block),
                Some(French),
                Some(Russian),
                policy
            )
            .unwrap(),
            (French, Russian)
        );
        assert_eq!(
            resolve_screen_direction(std::slice::from_ref(block), Some(French), None, policy)
                .unwrap(),
            (French, English)
        );
        assert_eq!(
            resolve_screen_direction(std::slice::from_ref(block), None, Some(English), policy)
                .unwrap(),
            (Russian, English)
        );
        block.source_text = "Use GET /v1/openFile and PATCH /v1/updateFile.".into();
        let german_first = TranslationLanguagePolicy {
            primary: German,
            secondary: English,
        };
        assert_eq!(
            resolve_screen_direction(
                std::slice::from_ref(block),
                None,
                Some(German),
                german_first
            )
            .unwrap(),
            (English, German)
        );
    }

    #[test]
    fn a_fixed_target_can_translate_foreign_prose_on_a_mostly_target_language_page() {
        use TranslationLanguage::{English, Russian, Spanish};
        let policy = TranslationLanguagePolicy::default();
        let template = provider_plan().blocks.remove(0);
        let mut blocks = [
            "На странице собрана информация о настройках, обновлениях и поддержке. +             Здесь можно прочитать описание и выбрать нужное действие."
                .repeat(4),
            "Para abrir el menú, haga clic en el botón y siga las instrucciones de la página."
                .to_owned(),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, source_text)| ScreenTextBlock {
            block_id: format!("mixed-row-{index}").into(),
            source_text,
            ..template.clone()
        })
        .collect::<Vec<_>>();

        assert_eq!(
            resolve_screen_direction(&blocks, None, None, policy).unwrap(),
            (Russian, English)
        );
        assert_eq!(
            resolve_screen_direction(&blocks, None, Some(Russian), policy).unwrap(),
            (Spanish, Russian)
        );
        assert!(matches!(
            resolve_screen_direction(&blocks, Some(Russian), Some(Russian), policy),
            Err(DirectionError::SourceAndTargetSame)
        ));

        blocks[1].source_text = "Save Changes".into();
        assert!(matches!(
            resolve_screen_direction(&blocks, None, Some(Russian), policy),
            Err(DirectionError::SourceAndTargetSame)
        ));
    }

    #[test]
    fn isolated_numeric_counter_keeps_mixed_menu_direction_and_unchanged_partial() {
        use TranslationLanguage::{English, Russian};
        let policy = TranslationLanguagePolicy::default();
        let mut plan = provider_plan();
        let template = plan.blocks[0].clone();
        plan.blocks = [
            "New Game",
            "Save Changes",
            "Damage",
            "Анонимный пользователь",
            "25 февраля 2025",
            "Читать ещё",
            "2",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, text)| ScreenTextBlock {
            block_id: format!("screen-block-{index:04}").into(),
            source_text: text.into(),
            ..template.clone()
        })
        .collect();
        for target in [Some(Russian), None] {
            assert_eq!(
                resolve_screen_direction(&plan.blocks, None, target, policy).unwrap(),
                (English, Russian)
            );
        }
        assert_eq!(
            resolve_screen_direction(&plan.blocks, Some(Russian), Some(English), policy).unwrap(),
            (Russian, English)
        );
        let (events, received) = mpsc::channel();
        let mut published = HashMap::new();
        publish_language_independent_screen_blocks(
            &plan,
            &EventWriter { events },
            context(),
            &mut published,
            &|| true,
        )
        .unwrap();
        let counter_id = &plan.blocks[6].block_id;
        assert_eq!(published.get(counter_id).map(String::as_str), Some("2"));
        let emitted = received.try_iter().collect::<Vec<_>>();
        assert!(matches!(emitted.as_slice(),
            [TranslationWorkerEvent::ScreenBlockPartial { block_id, translated_text, direction: None, .. }]
                if block_id == counter_id && translated_text == "2"));

        plan.blocks[0].source_text = "Я сохранил игру и начал проходить следующий уровень.".into();
        assert_eq!(
            resolve_screen_direction(&plan.blocks, None, Some(English), policy).unwrap(),
            (Russian, English)
        );
        assert!(matches!(
            resolve_screen_direction(&plan.blocks, None, Some(Russian), policy),
            Err(DirectionError::SourceAndTargetSame)
        ));
        assert!(!screen_has_english_interface_labels(&plan.blocks[6..]));
    }

    #[test]
    fn a_game_window_without_stats_does_not_identify_a_title() {
        use TranslationLanguage::{English, Russian};

        let mut plan = provider_plan();
        plan.blocks.truncate(1);
        plan.blocks[0].source_text = "Timeless".into();
        plan.context.executable_name = Some("dota2.exe".into());
        let direction = ScreenTranslationDirection {
            source_language: English,
            target_language: Russian,
        };

        assert!(!has_timeless_screen_context(direction, &plan));
        plan.context.nearby_text = Some("+ 10% Spell Amplification".into());
        assert!(has_timeless_screen_context(direction, &plan));
    }

    #[test]
    fn timeless_context_accepts_both_stats_and_historical_merged_rows() {
        use TranslationLanguage::{English, Russian, Spanish};

        let mut plan = provider_plan();
        let row = ScreenTextBlock {
            source_text: "Timeless".into(),
            ..plan.blocks[0].clone()
        };
        let direction = ScreenTranslationDirection {
            source_language: English,
            target_language: Russian,
        };
        plan.blocks.clear();
        plan.blocks.push(row.clone());
        assert!(!has_timeless_screen_context(direction, &plan));

        plan.blocks.push(ScreenTextBlock {
            block_id: "duration".into(),
            source_text: "+ 15% Debuff Duration".into(),
            ..row.clone()
        });
        assert!(!has_timeless_screen_context(direction, &plan));
        plan.blocks.push(ScreenTextBlock {
            block_id: "amplification".into(),
            source_text: "+ 10% Spell Amplification".into(),
            ..row.clone()
        });
        assert!(has_timeless_screen_context(direction, &plan));
        assert!(!has_timeless_screen_context(
            ScreenTranslationDirection {
                target_language: Spanish,
                ..direction
            },
            &plan,
        ));

        plan.blocks[2].source_text = "+ 10% Spell Amplification Timeless".into();
        assert!(has_timeless_screen_context(direction, &plan));
        assert_eq!(
            split_timeless_spell_stat(&plan.blocks[2].source_text),
            Some(("+ 10% Spell Amplification", false)),
        );
        assert_eq!(
            split_timeless_spell_stat("Timeless + 10% Spell Amplification"),
            Some(("+ 10% Spell Amplification", true)),
        );
        assert_eq!(split_timeless_spell_stat("Timeless design"), None);

        plan.blocks.truncate(1);
        plan.context.nearby_text = Some("+ 15% Debuff Duration\n+ 10% Spell Amplification".into());
        assert!(has_timeless_screen_context(direction, &plan));
    }

    #[test]
    fn automatic_game_labels_choose_english_before_provider_routing_with_or_without_russian_chrome()
    {
        use TranslationLanguage::{English, Russian, Spanish};

        let template = provider_plan().blocks[0].clone();
        let blocks = |texts: &[&str]| -> Vec<_> {
            texts
                .iter()
                .enumerate()
                .map(|(index, text)| ScreenTextBlock {
                    block_id: format!("row-{index}").into(),
                    source_text: (*text).to_owned(),
                    ..template.clone()
                })
                .collect()
        };
        let mixed = blocks(&[
            "New Game",
            "Save Changes",
            "Damage",
            "Анонимный пользователь",
            "25 февраля 2025",
            "Читать ещё",
        ]);
        for policy in [
            TranslationLanguagePolicy {
                primary: English,
                secondary: Russian,
            },
            TranslationLanguagePolicy {
                primary: Russian,
                secondary: English,
            },
        ] {
            for rows in [
                blocks(&["New Game"]),
                blocks(&["Save Changes"]),
                blocks(&["Damage", "Cooldown", "Mana Cost"]),
                blocks(&["+ 15% Debuff Duration"]),
                blocks(&[
                    "+ 15% Debuff Duration",
                    "+ 10% Spell Amplification Timeless",
                ]),
                mixed.clone(),
            ] {
                assert_eq!(
                    resolve_screen_direction(&rows, None, None, policy).unwrap(),
                    (English, Russian),
                    "{rows:?}"
                );
                let fixed = resolve_screen_direction(&rows, None, Some(Russian), policy);
                assert!(
                    matches!(fixed, Ok((English, Russian))),
                    "expected EN→RU with a fixed Russian target, got {fixed:?} for {rows:?}",
                );
            }
            let russian = blocks(&[
                "New Game",
                "Анонимный пользователь",
                "Сегодня я сохранил игру и начал проходить следующий уровень.",
                "Читать ещё",
            ]);
            assert_eq!(
                resolve_screen_direction(&russian, None, None, policy).unwrap(),
                (Russian, English)
            );
            assert!(matches!(
                resolve_screen_direction(&russian, None, Some(Russian), policy),
                Err(DirectionError::SourceAndTargetSame)
            ));
            assert_eq!(
                resolve_screen_direction(&mixed, Some(Russian), Some(English), policy).unwrap(),
                (Russian, English)
            );
            assert_eq!(
                resolve_screen_direction(&mixed, Some(Russian), None, policy).unwrap(),
                (Russian, English)
            );
            assert_eq!(
                resolve_screen_direction(&mixed, Some(Spanish), Some(Russian), policy).unwrap(),
                (Spanish, Russian)
            );
            let explicit_target =
                resolve_screen_direction(&mixed, None, Some(English), policy).unwrap();
            assert_eq!(explicit_target, (Russian, English));
        }
        let policy = TranslationLanguagePolicy::default();
        let other_pair = TranslationLanguagePolicy {
            primary: Spanish,
            secondary: English,
        };
        assert_eq!(
            resolve_screen_direction(&mixed, None, None, other_pair).unwrap(),
            resolve_direction(
                &mixed
                    .iter()
                    .map(|row| row.source_text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None,
                None,
                other_pair
            )
            .unwrap()
        );
        for texts in [
            &["Новая игра", "Сохранить изменения", "Урон"][..],
            &["Анонимный пользователь", "25 февраля 2025", "Читать ещё"][..],
            &["Nueva partida", "Guardar cambios", "Daño"][..],
            &[
                "New Game",
                "El juego tiene un modo nuevo para jugar con tus amigos.",
            ][..],
            &["Damage"][..],
            &["Damage", "Damage", "Cooldown"][..],
            &["The game will save changes automatically."][..],
            &["5x% Debuff Duration"][..],
        ] {
            let rows = blocks(texts);
            assert!(!screen_has_english_interface_labels(&rows), "{texts:?}");
            assert_eq!(
                resolve_screen_direction(&rows, None, None, policy).unwrap(),
                resolve_direction(&texts.join("\n"), None, None, policy).unwrap(),
                "{texts:?}"
            );
        }
        // An unquoted name with spaces can also be prose. It must not be
        // recognized as the exact "New Game" menu command.
        let ambiguous_file_name = blocks(&["New Game.exe", "25 февраля 2025"]);
        assert!(!screen_has_english_interface_labels(&ambiguous_file_name));
        for (texts, source) in [
            (&[r#""New Game.exe""#, "25 февраля 2025"][..], Russian),
            (
                &[r#""New Game.exe""#, "25 лютого 2025"][..],
                TranslationLanguage::Ukrainian,
            ),
            (&["https://example.com/10% Debuff Duration"][..], English),
        ] {
            let rows = blocks(texts);
            assert!(!screen_has_english_interface_labels(&rows), "{texts:?}");
            assert_eq!(
                resolve_screen_direction(&rows, None, None, policy).unwrap(),
                (source, policy.target_for(source)),
                "{texts:?}"
            );
        }
    }

    #[test]
    fn automatic_mixed_latin_screen_preserves_confirmed_target_rows() {
        let mut plan = provider_plan();
        let existing = "Click on the button and follow the instructions in the window.";
        plan.blocks[0].source_text = existing.into();
        plan.blocks[1].source_text =
            "Para abrir el menú, haga clic en el botón y siga las instrucciones.".into();
        let (events, _received) = mpsc::channel();
        let writer = EventWriter { events };
        let context = ScreenBlockPublicationContext {
            direction: Some(ScreenTranslationDirection {
                source_language: TranslationLanguage::Spanish,
                target_language: TranslationLanguage::English,
            }),
            ..context()
        };
        let mut routed = Vec::new();
        let rows = translate_provider_blocks(
            &plan,
            &writer,
            context,
            &mut HashMap::new(),
            &|| true,
            |block, _| {
                routed.push(block.block_id.clone());
                Routed::Translated {
                    provider: "fixture".into(),
                    text: "Open the menu and follow the instructions.".into(),
                    attempts: Vec::new(),
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(routed, [plan.blocks[1].block_id.clone()]);
        assert_eq!(rows[0].translated_text, existing);
        assert_eq!(rows[0].completion, BlockCompletion::Completed);

        assert!(
            !ScreenBlockPublicationContext {
                source_is_explicit: true,
                ..context
            }
            .is_already_in_target(existing)
        );
    }

    #[test]
    fn screen_provider_preserves_already_translated_chrome_with_its_original_block_ids() {
        let mut plan = provider_plan();
        let template = plan.blocks[0].clone();
        let source_rows = [
            ("author", "Анонимный пользователь"),
            ("date", "25 февраля 2025"),
            ("review", "Me gustó la compra."),
            ("more", "Читать ещё"),
            ("update", "Дополнен 12 марта 2025"),
            ("other", "Натисніть, щоб відкрити"),
            ("mixed", "Читать ещё: Leer más"),
            ("instruction", "Поворачивайте регулятор вправо."),
        ];
        plan.blocks = source_rows
            .iter()
            .map(|(id, text)| ScreenTextBlock {
                block_id: ScreenBlockId::from(*id),
                source_text: (*text).to_owned(),
                ..template.clone()
            })
            .collect();
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let context = ScreenBlockPublicationContext {
            direction: Some(ScreenTranslationDirection {
                source_language: TranslationLanguage::Spanish,
                target_language: TranslationLanguage::Russian,
            }),
            ..context()
        };
        let mut published = HashMap::new();
        let mut routed = Vec::new();
        let result = translate_provider_blocks(
            &plan,
            &writer,
            context,
            &mut published,
            &|| true,
            |block, _| {
                routed.push(block.block_id.as_str().to_owned());
                Routed::Translated {
                    provider: "fixture".into(),
                    text: "Текст отзыва".into(),
                    attempts: Vec::new(),
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(routed, ["review", "other", "mixed"]);
        let rows = validate_completed_blocks(&plan, result).unwrap();
        publish_screen_blocks(
            &writer,
            context,
            rows,
            TranslationBackendCapabilities::limited(),
            &mut published,
            &|| true,
        )
        .unwrap();

        let messages = received.try_iter().collect::<Vec<_>>();
        assert_eq!(messages.len(), source_rows.len() + 1);
        let TranslationWorkerEvent::ScreenBlocksCompleted { blocks, .. } = messages.last().unwrap()
        else {
            panic!("expected the complete screen document");
        };
        for (row, (id, source)) in blocks.iter().zip(source_rows) {
            assert_eq!(row.block_id.as_str(), id);
            let text = if matches!(id, "review" | "other" | "mixed") {
                "Текст отзыва"
            } else {
                source
            };
            assert_eq!(row.translated_text, text);
            assert_eq!(row.completion, BlockCompletion::Completed);
        }
    }

    #[test]
    fn hard_screen_provider_failure_preserves_confirmed_target_language_rows() {
        let mut plan = provider_plan();
        let template = plan.blocks[0].clone();
        let inputs = [
            ("date", "25 февраля 2025"),
            ("review", "Calibrate the green dial before saving."),
            ("updated", "Дополнен 12 марта 2025"),
        ];
        plan.blocks = inputs
            .iter()
            .map(|(id, text)| ScreenTextBlock {
                block_id: ScreenBlockId::from(*id),
                source_text: (*text).to_owned(),
                ..template.clone()
            })
            .collect();
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let context = context();
        let mut published = HashMap::new();
        let mut routed = Vec::new();

        let error = translate_provider_blocks(
            &plan,
            &writer,
            context,
            &mut published,
            &|| true,
            |block, _| {
                routed.push(block.block_id.clone());
                Routed::Exhausted {
                    failure: TranslationFailureReport {
                        kind: TranslationFailureKind::Unavailable,
                        provider_id: Some("azure".into()),
                        retry_after_ms: None,
                        required_catalog_id: None,
                        detail: "the service could not be reached".into(),
                        attempts: Vec::new(),
                    },
                }
            },
        )
        .unwrap_err();
        let error = error.downcast_ref::<TranslationRequestFailure>().unwrap();
        assert_eq!(error.0.kind, TranslationFailureKind::Unavailable);
        assert_eq!(routed, [ScreenBlockId::from("review")]);

        let ready = received
            .try_iter()
            .map(|event| {
                let TranslationWorkerEvent::ScreenBlockPartial {
                    request_id,
                    base_revision,
                    block_id,
                    translated_text,
                    direction,
                    ..
                } = event
                else {
                    panic!("expected an unchanged target-language row");
                };
                assert_eq!(request_id, context.request_id);
                assert_eq!(base_revision, context.base_revision);
                assert_eq!(direction, context.direction);
                (block_id, translated_text)
            })
            .collect::<Vec<_>>();
        let expected = [inputs[0], inputs[2]].map(|(id, text)| (id.into(), text.to_owned()));
        assert_eq!(ready, expected);
        assert_eq!(published, HashMap::from(expected));
    }

    #[test]
    fn mixed_screen_provider_rows_retain_each_failure_and_translate_the_tail() {
        const TRANSLATED_LINK: &str = "См. (https://example.test/wiki/Thing_(game))!";
        let mut plan = provider_plan();
        for (id, source) in [
            ("c", "Damage 25"),
            ("d", "Damage 25"),
            ("percent", "Damage: 15%. Speed: 10%."),
            ("url", "Read (https://example.test/wiki/Thing_(game))."),
            ("e", "Damage 25"),
        ] {
            let mut block = plan.blocks[0].clone();
            block.block_id = id.into();
            block.source_text = source.into();
            plan.blocks.push(block);
        }
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut published = HashMap::new();
        let mut routed = Vec::new();
        let context = context();
        let translated = translate_provider_blocks(
            &plan,
            &writer,
            context,
            &mut published,
            &|| true,
            |block, _| {
                routed.push(block.block_id.clone());
                let failure_kind = match block.block_id.as_str() {
                    "c" => Some(TranslationFailureKind::Timeout),
                    "d" => Some(TranslationFailureKind::EmptyResponse),
                    _ => None,
                };
                if let Some(kind) = failure_kind {
                    return Routed::Exhausted {
                        failure: TranslationFailureReport {
                            kind,
                            provider_id: Some("deepl".into()),
                            retry_after_ms: None,
                            required_catalog_id: None,
                            detail: "private provider response".into(),
                            attempts: Vec::new(),
                        },
                    };
                }
                Routed::Translated {
                    provider: "deepl".into(),
                    text: match block.block_id.as_str() {
                        "b" => "Урон 26",
                        "percent" => "Урон: 10%. Скорость: 15%.",
                        "url" => TRANSLATED_LINK,
                        _ => "Урон 25",
                    }
                    .into(),
                    attempts: Vec::new(),
                }
            },
        )
        .unwrap()
        .unwrap();
        let translated = validate_completed_blocks(&plan, translated).unwrap();
        publish_screen_blocks(
            &writer,
            context,
            translated,
            TranslationBackendCapabilities::limited(),
            &mut published,
            &|| true,
        )
        .unwrap();
        assert_eq!(
            routed.iter().map(ScreenBlockId::as_str).collect::<Vec<_>>(),
            ["a", "b", "c", "d", "percent", "url", "e"]
        );
        for id in ["a", "url", "e"] {
            assert!(matches!(
                received.try_recv(),
                Ok(TranslationWorkerEvent::ScreenBlockPartial { request_id, block_id, .. })
                    if request_id == context.request_id && block_id.as_str() == id
            ));
        }
        let TranslationWorkerEvent::ScreenBlocksCompleted {
            request_id, blocks, ..
        } = received.try_recv().unwrap()
        else {
            panic!("expected a terminal screen document");
        };
        assert_eq!(request_id, context.request_id);
        let rows: Vec<_> = blocks
            .iter()
            .map(|row| {
                (
                    row.block_id.as_str(),
                    row.completion,
                    row.failure_message.as_deref(),
                    row.translated_text.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("a", BlockCompletion::Completed, None, "Урон 25"),
                (
                    "b",
                    BlockCompletion::Failed,
                    Some("protected_values_changed"),
                    ""
                ),
                ("c", BlockCompletion::Failed, Some("operation_deadline"), ""),
                ("d", BlockCompletion::Failed, Some("empty_response"), ""),
                (
                    "percent",
                    BlockCompletion::Failed,
                    Some("protected_values_changed"),
                    "",
                ),
                ("url", BlockCompletion::Completed, None, TRANSLATED_LINK),
                ("e", BlockCompletion::Completed, None, "Урон 25"),
            ]
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn cloud_success_is_published_before_the_next_route_and_survives_later_failure() {
        for global_failure in [
            None,
            Some(TranslationFailureKind::Internal),
            Some(TranslationFailureKind::Credential),
            Some(TranslationFailureKind::QuotaExhausted),
            Some(TranslationFailureKind::RateLimited),
            Some(TranslationFailureKind::Unavailable),
        ] {
            let (events, received) = mpsc::channel();
            let writer = EventWriter { events };
            let mut published = HashMap::new();
            let result = translate_provider_blocks(
                &provider_plan(),
                &writer,
                context(),
                &mut published,
                &|| true,
                |block, _| {
                    if block.block_id.as_str() == "a" {
                        Routed::Translated {
                            provider: "fixture".into(),
                            text: "Урон 25".into(),
                            attempts: Vec::new(),
                        }
                    } else {
                        assert!(
                            matches!(received.try_recv(), Ok(TranslationWorkerEvent::ScreenBlockPartial { block_id, .. }) if block_id.as_str() == "a")
                        );
                        if let Some(kind) = &global_failure {
                            Routed::Exhausted {
                                failure: TranslationFailureReport {
                                    kind: kind.clone(),
                                    provider_id: Some("fixture".into()),
                                    retry_after_ms: None,
                                    required_catalog_id: None,
                                    detail: "fixture provider failure".into(),
                                    attempts: Vec::new(),
                                },
                            }
                        } else {
                            Routed::Cancelled
                        }
                    }
                },
            );
            let error = result.unwrap_err();
            if let Some(kind) = global_failure {
                assert_eq!(
                    error
                        .downcast_ref::<TranslationRequestFailure>()
                        .unwrap()
                        .0
                        .kind,
                    kind
                );
            } else {
                assert!(error.is::<TranslationCancelled>());
            }
            assert_eq!(
                published.get(&ScreenBlockId::from("a")).map(String::as_str),
                Some("Урон 25")
            );
        }
    }

    #[test]
    fn slow_screen_provider_gets_per_block_time_and_resumes_after_timeout_or_cancel() {
        use rust_cloud_translation::{
            Chain, ProviderEntry, ProviderFailure, ProviderId, RequestExecutor, RequestPlan,
            RouteOutcome, Router, TOTAL_DEADLINE, Translation,
        };
        use std::cell::Cell;

        struct SlowProvider<'a> {
            calls: Cell<usize>,
            cancelled: &'a Cell<bool>,
        }

        impl RequestExecutor for SlowProvider<'_> {
            fn execute(
                &self,
                _plan: &RequestPlan,
                budget: Duration,
            ) -> Result<String, ProviderFailure> {
                assert!(!budget.is_zero());
                std::thread::sleep(Duration::from_millis(5));
                let call = self.calls.get();
                self.calls.set(call + 1);
                if call == 1 {
                    return Err(ProviderFailure::Timeout("fixture timed out".into()));
                }
                if call == 4 {
                    self.cancelled.set(true);
                }
                Ok("Урон 25".into())
            }
        }

        let mut plan = provider_plan();
        for name in ["c", "d"] {
            let mut block = plan.blocks[0].clone();
            block.block_id = name.into();
            plan.blocks.push(block);
        }
        let mut context = context();
        // Simulate a document already older than the original cloud deadline
        // without spending twelve seconds wall-clock waiting in a unit test.
        context.started -= TOTAL_DEADLINE + Duration::from_secs(1);
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut published = HashMap::new();
        let cancelled = Cell::new(false);
        let executor = SlowProvider {
            calls: Cell::new(0),
            cancelled: &cancelled,
        };
        let mut router = Router::new(Chain::new(vec![
            ProviderEntry {
                id: ProviderId::new(ProviderId::DEEPL),
                enabled: true,
                region: None,
            },
            ProviderEntry {
                id: ProviderId::new(ProviderId::LOCAL),
                enabled: false,
                region: None,
            },
        ]));
        let mut routed = Vec::new();
        let mut route = |block: &ScreenTextBlock, started| {
            routed.push(block.block_id.clone());
            match router.translate(
                Translation {
                    text: &block.source_text,
                    source: Some("en"),
                    target: "ru",
                },
                started,
                &|_: &ProviderId| Some("fixture-key:fx".into()),
                &executor,
                &|| cancelled.get(),
            ) {
                RouteOutcome::Translated { provider, text, .. } => Routed::Translated {
                    provider: provider.as_str().to_owned(),
                    text,
                    attempts: Vec::new(),
                },
                RouteOutcome::Cancelled { .. } => Routed::Cancelled,
                RouteOutcome::Exhausted { attempts } => {
                    assert!(matches!(
                        attempts.last().map(|attempt| &attempt.outcome),
                        Some(rust_cloud_translation::AttemptOutcome::Failed(
                            ProviderFailure::Timeout(_)
                        ))
                    ));
                    Routed::Exhausted {
                        failure: TranslationFailureReport {
                            kind: TranslationFailureKind::Timeout,
                            provider_id: Some(ProviderId::DEEPL.into()),
                            retry_after_ms: None,
                            required_catalog_id: None,
                            detail: "fixture timed out".into(),
                            attempts: Vec::new(),
                        },
                    }
                }
                other => panic!("unexpected fixture route: {other:?}"),
            }
        };
        let is_current = || !cancelled.get();
        let first = translate_provider_blocks(
            &plan,
            &writer,
            context,
            &mut published,
            &is_current,
            &mut route,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            first[1].failure_message.as_deref(),
            Some("operation_deadline")
        );
        for id in ["a", "c", "d"] {
            assert!(
                matches!(received.try_recv(), Ok(TranslationWorkerEvent::ScreenBlockPartial { block_id, .. }) if block_id.as_str() == id)
            );
        }
        assert!(received.try_recv().is_err());

        let stopped = translate_provider_blocks(
            &plan,
            &writer,
            context,
            &mut published,
            &is_current,
            &mut route,
        );
        assert!(
            stopped
                .unwrap_err()
                .downcast_ref::<TranslationCancelled>()
                .is_some()
        );
        assert!(!published.contains_key(&ScreenBlockId::from("b")));
        assert!(received.try_recv().is_err());

        cancelled.set(false);
        let completed = translate_provider_blocks(
            &plan,
            &writer,
            context,
            &mut published,
            &is_current,
            &mut route,
        )
        .unwrap()
        .unwrap();
        assert_eq!(completed.len(), plan.blocks.len());
        assert!(
            completed
                .iter()
                .all(|row| row.completion == BlockCompletion::Completed)
        );
        assert!(
            matches!(received.try_recv(), Ok(TranslationWorkerEvent::ScreenBlockPartial { block_id, .. }) if block_id.as_str() == "b")
        );
        assert!(received.try_recv().is_err());
        assert_eq!(
            routed.iter().map(ScreenBlockId::as_str).collect::<Vec<_>>(),
            ["a", "b", "c", "d", "b", "b"]
        );
    }

    #[test]
    fn cloud_success_survives_local_fallback_and_invalid_rows_are_not_published() {
        for last_route in ["local", "invalid"] {
            let (events, received) = mpsc::channel();
            let writer = EventWriter { events };
            let mut published = HashMap::new();
            let result = translate_provider_blocks(
                &provider_plan(),
                &writer,
                context(),
                &mut published,
                &|| true,
                |block, _| {
                    if block.block_id.as_str() == "a" {
                        Routed::Translated {
                            provider: "fixture".into(),
                            text: "Урон 25".into(),
                            attempts: Vec::new(),
                        }
                    } else if last_route == "local" {
                        Routed::UseLocalEngine {
                            attempts: Vec::new(),
                        }
                    } else {
                        Routed::Translated {
                            provider: "fixture".into(),
                            text: "Урон 26".into(),
                            attempts: Vec::new(),
                        }
                    }
                },
            );
            if last_route == "local" {
                assert!(matches!(result, Ok(None)));
            } else {
                let completed = result.unwrap().unwrap();
                assert_eq!(completed[0].completion, BlockCompletion::Completed);
                assert_eq!(completed[1].completion, BlockCompletion::Failed);
                assert_eq!(
                    completed[1].failure_message.as_deref(),
                    Some("protected_values_changed")
                );
            }
            assert_eq!(
                published.get(&ScreenBlockId::from("a")).map(String::as_str),
                Some("Урон 25")
            );
            assert!(!published.contains_key(&ScreenBlockId::from("b")));
            assert_eq!(received.try_iter().count(), 1);
        }
    }

    #[test]
    fn a_local_fallback_row_does_not_skip_the_next_cloud_batch() {
        let mut plan = provider_plan();
        let template = plan.blocks[1].clone();
        for index in 2..17 {
            plan.blocks.push(ScreenTextBlock {
                block_id: ScreenBlockId::from(format!("block-{index}")),
                ..template.clone()
            });
        }
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut published = HashMap::new();
        let mut batch_sizes = Vec::new();
        let result = super::translate_provider_batches(
            &plan,
            &writer,
            context(),
            &mut published,
            &|| true,
            16,
            |blocks, _| {
                batch_sizes.push(blocks.len());
                blocks
                    .iter()
                    .map(|block| {
                        if block.block_id.as_str() == "a" {
                            Routed::UseLocalEngine {
                                attempts: Vec::new(),
                            }
                        } else {
                            Routed::Translated {
                                provider: "fixture".into(),
                                text: "Урон 25".into(),
                                attempts: Vec::new(),
                            }
                        }
                    })
                    .collect()
            },
        )
        .unwrap();

        assert!(result.is_none(), "one row still requires the local engine");
        assert_eq!(batch_sizes, [16, 1]);
        let pending = unpublished_screen_blocks(&plan, &published);
        assert!(matches!(pending.as_slice(), [block] if block.block_id.as_str() == "a"));
        assert_eq!(received.try_iter().count(), 16);
    }

    #[test]
    fn local_fallback_only_requests_pending_rows_and_merges_without_replacing_cloud_success() {
        let plan = provider_plan();
        let published = HashMap::from([(ScreenBlockId::from("a"), "Урон 25".to_owned())]);
        let pending = unpublished_screen_blocks(&plan, &published);
        assert_eq!(
            pending
                .iter()
                .map(|block| block.block_id.as_str())
                .collect::<Vec<_>>(),
            ["b"]
        );
        let local = TranslatedScreenBlock {
            block_id: "b".into(),
            translated_text: "Повреждение 25".into(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        };
        let merged = merge_screen_blocks(&plan, vec![local], &published).unwrap();
        assert_eq!(
            merged
                .iter()
                .map(|block| (block.block_id.as_str(), block.translated_text.as_str()))
                .collect::<Vec<_>>(),
            [("a", "Урон 25"), ("b", "Повреждение 25")]
        );
        let replaced = TranslatedScreenBlock {
            block_id: "a".into(),
            translated_text: "Замена 25".into(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        };
        assert!(merge_screen_blocks(&plan, vec![replaced], &published).is_err());
    }

    fn context() -> ScreenBlockPublicationContext {
        ScreenBlockPublicationContext {
            request_id: RequestId::new(),
            base_revision: 3,
            direction: Some(ScreenTranslationDirection {
                source_language: TranslationLanguage::English,
                target_language: TranslationLanguage::Russian,
            }),
            source_is_explicit: false,
            source_uncertain: false,
            started: Instant::now(),
        }
    }

    fn translated() -> TranslatedScreenBlock {
        TranslatedScreenBlock {
            block_id: ScreenBlockId::from("a"),
            translated_text: "Урон 25".to_owned(),
            completion: BlockCompletion::Completed,
            failure_message: None,
        }
    }

    #[test]
    fn screen_final_completion_keeps_streamed_rows_without_duplicate_partials() {
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut published = HashMap::new();
        let context = context();
        let accepted = translated();
        let failed = TranslatedScreenBlock {
            block_id: ScreenBlockId::from("b"),
            translated_text: String::new(),
            completion: BlockCompletion::Failed,
            failure_message: Some("screen translation interrupted (backend_failure)".to_owned()),
        };
        publish_screen_block(&writer, context, &accepted, &mut published, &|| true).unwrap();
        assert!(matches!(
            received.try_recv().unwrap(),
            TranslationWorkerEvent::ScreenBlockPartial { direction, .. }
                if direction == context.direction
        ));
        publish_screen_blocks(
            &writer,
            context,
            vec![accepted, failed],
            TranslationBackendCapabilities::structured(),
            &mut published,
            &|| true,
        )
        .unwrap();
        match received.try_recv().unwrap() {
            TranslationWorkerEvent::ScreenBlocksCompleted {
                blocks,
                source_language,
                target_language,
                ..
            } => {
                assert_eq!(blocks.len(), 2);
                assert_eq!(blocks[0].translated_text, "Урон 25");
                assert_eq!(blocks[1].completion, BlockCompletion::Failed);
                assert_eq!(source_language, TranslationLanguage::English);
                assert_eq!(target_language, TranslationLanguage::Russian);
            }
            event => panic!("expected terminal completion, got {event:?}"),
        }
        assert_eq!(received.try_iter().count(), 0);
    }

    #[test]
    fn screen_partial_writer_failure_is_returned_without_recording_publication() {
        let (events, received) = mpsc::channel();
        drop(received);
        let writer = EventWriter { events };
        let mut published = HashMap::new();
        assert!(
            publish_screen_block(&writer, context(), &translated(), &mut published, &|| true)
                .is_err()
        );
        assert!(published.is_empty());
    }

    #[test]
    fn screen_partial_is_sent_once_and_cannot_be_replaced() {
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut published = HashMap::new();
        let context = context();
        let mut block = translated();
        publish_screen_block(&writer, context, &block, &mut published, &|| true).unwrap();
        publish_screen_block(&writer, context, &block, &mut published, &|| true).unwrap();
        assert_eq!(received.try_iter().count(), 1);
        block.translated_text = "Иной текст 25".to_owned();
        assert!(publish_screen_block(&writer, context, &block, &mut published, &|| true).is_err());
        assert_eq!(received.try_iter().count(), 0);
    }

    #[test]
    fn screen_partial_never_publishes_failed_or_stale_rows() {
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut published = HashMap::new();
        let context = context();
        let mut block = translated();
        assert!(publish_screen_block(&writer, context, &block, &mut published, &|| false).is_err());
        block.completion = BlockCompletion::Failed;
        publish_screen_block(&writer, context, &block, &mut published, &|| true).unwrap();
        assert_eq!(received.try_iter().count(), 0);
    }
}

/// With keep-warm off the engine lives for one request. Dropping it without a
/// word left the desktop showing the model as loaded (Resources, Models) long
/// after its memory was returned.
fn release_engine_unless_warm(
    keep_warm: bool,
    engine: &mut Option<TranslationEngine>,
    writer: &EventWriter,
) -> Result<()> {
    if keep_warm {
        return Ok(());
    }
    release_engine(engine, writer, false)
}

fn release_engine(
    engine: &mut Option<TranslationEngine>,
    writer: &EventWriter,
    idle_release: bool,
) -> Result<()> {
    let Some(engine) = engine.take() else {
        return Ok(());
    };
    let catalog_id = engine.catalog_id().to_owned();
    drop(engine);
    writer.send(&TranslationWorkerEvent::LocalModelState {
        catalog_id: Some(catalog_id),
        loaded: false,
        idle_release,
        compact_pivot_loaded: None,
    })
}

/// Commits a current text result after any wait for model work. History and
/// completion belong to the same decision.
fn finish(
    history: &TranslationHistoryActor,
    writer: &EventWriter,
    result: TranslationResult,
    is_current: &impl Fn() -> bool,
) -> Result<()> {
    if !is_current() {
        return Err(TranslationCancelled.into());
    }
    let created_unix_ms = unix_ms();
    history.append(TranslationHistoryEntry {
        result: result.clone(),
        created_unix_ms,
    });
    writer.send(&TranslationWorkerEvent::Completed {
        result,
        created_unix_ms,
    })
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn data_root() -> PathBuf {
    rust_app_core::product::data_root()
}

fn system_language() -> String {
    sys_locale::get_locale()
        .unwrap_or_else(|| "en".to_owned())
        .split(['-', '_'])
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase()
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn recover_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod selection_tests {
    use rust_protocol::TranslationTier;

    use super::choose_initial_tier;

    #[test]
    fn preserves_an_installed_explicit_selection() {
        assert_eq!(
            choose_initial_tier(Some(TranslationTier::Tiny), true, true, true),
            Some(TranslationTier::Tiny)
        );
        assert_eq!(
            choose_initial_tier(Some(TranslationTier::Teacher), true, true, true),
            Some(TranslationTier::Teacher)
        );
        assert_eq!(
            choose_initial_tier(Some(TranslationTier::Compact), true, true, true),
            Some(TranslationTier::Compact)
        );
    }

    #[test]
    fn recovers_to_best_installed_model_when_selection_is_missing_or_stale() {
        assert_eq!(
            choose_initial_tier(None, true, true, true),
            Some(TranslationTier::Compact)
        );
        assert_eq!(
            choose_initial_tier(Some(TranslationTier::Tiny), true, false, true),
            Some(TranslationTier::Teacher)
        );
        assert_eq!(
            choose_initial_tier(Some(TranslationTier::Teacher), true, true, false),
            Some(TranslationTier::Tiny)
        );
        assert_eq!(
            choose_initial_tier(Some(TranslationTier::Compact), false, true, true),
            Some(TranslationTier::Teacher)
        );
    }

    #[test]
    fn leaves_translation_unselected_when_no_model_is_installed() {
        assert_eq!(choose_initial_tier(None, false, false, false), None);
    }
}

#[cfg(test)]
mod selection_glossary_tests {
    use rust_protocol::{
        GlossaryEntryDraft, GlossaryOrigin, SourceContext, TranslationAttemptReport,
        TranslationFailureKind, TranslationLanguage,
    };
    use rust_translation_engine::TranslationOutput;

    use super::{
        Routed, block_translation::BlockContentError, compact_glossary::MaskedTerm,
        route_selection, translate_selection,
    };

    const SOURCE: &str = "The software uses 25 MB";
    const PLAIN: &str = "Программа использует 25 МБ";

    fn mask() -> MaskedTerm {
        let directory = tempfile::tempdir().unwrap();
        let entry = super::glossary::GlossaryStore::empty(
            directory.path().join("translation-glossary.json"),
        )
        .save(
            GlossaryEntryDraft {
                source_phrase: "software".into(),
                approved_translation: "ПО".into(),
                source_language: TranslationLanguage::English,
                target_language: TranslationLanguage::Russian,
                example: "The software".into(),
                context: SourceContext::default(),
                origin: GlossaryOrigin::Confirmed,
            },
            1,
        )
        .unwrap();
        super::compact_glossary::mask_selection(SOURCE, &[entry]).unwrap()
    }

    fn output(text: &str) -> TranslationOutput {
        TranslationOutput {
            text: text.into(),
            source_language: TranslationLanguage::English,
            target_language: TranslationLanguage::Russian,
            first_token_duration_ms: 0,
            tokenize_duration_ms: 0,
            backend_request_count: 1,
            chunk_count: 1,
            protected_values_changed: false,
        }
    }

    fn attempt(provider_id: &str) -> TranslationAttemptReport {
        TranslationAttemptReport {
            provider_id: provider_id.into(),
            kind: TranslationFailureKind::Timeout,
            retry_after_ms: None,
            detail: String::new(),
        }
    }

    #[test]
    fn a_dense_screen_gets_more_time_than_a_short_one() {
        let block = |characters: usize| rust_protocol::ScreenTextBlock {
            block_id: "a".into(),
            source_text: "я".repeat(characters),
            bounds: rust_protocol::PhysicalRect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            quad: None,
            fragment_quads: Vec::new(),
            fragments: Vec::new(),
            confidence_milli: 900,
            ocr_readings_disagree: false,
        };
        let short = super::screen_operation_timeout(&[block(100), block(100)]);
        assert_eq!(short, super::translation_operation_timeout(0));
        // The rows count together, in characters.
        let dense = vec![block(1_000); 8];
        assert_eq!(
            super::screen_operation_timeout(&dense),
            super::translation_operation_timeout(8_000)
        );
        assert!(super::screen_operation_timeout(&dense) > short);
    }

    #[test]
    fn a_kept_mark_needs_one_request() {
        let mask = mask();
        let mut asked = Vec::new();
        let local = translate_selection(SOURCE, Some(&mask), |input| {
            asked.push(input.to_owned());
            Ok(output("{0} использует 25 MB"))
        })
        .unwrap();
        assert_eq!(local.text, "ПО использует 25 MB");
        assert_eq!(local.backend_request_count, 1);
        assert_eq!(asked, ["The {0} uses 25 MB"]);

        let (routed, discarded) = route_selection(SOURCE, Some(&mask), |_| Routed::Translated {
            provider: "deepl".into(),
            text: "{0} использует 25 MB".into(),
            attempts: Vec::new(),
        });
        assert!(matches!(routed, Routed::Translated { text, .. } if text == "ПО использует 25 MB"));
        assert_eq!(discarded, 0);
    }

    #[test]
    fn a_local_translation_that_lost_the_mark_is_repeated_once_without_it() {
        let mask = mask();
        for lost_in_first_leg in [false, true] {
            let mut asked = Vec::new();
            let translated = translate_selection(SOURCE, Some(&mask), |input| {
                asked.push(input.to_owned());
                match (asked.len(), lost_in_first_leg) {
                    (1, true) => Err(BlockContentError::ProtectedValuesChanged.into()),
                    _ => Ok(output(PLAIN)),
                }
            })
            .unwrap();
            assert_eq!(translated.text, PLAIN);
            assert_eq!(
                translated.backend_request_count,
                if lost_in_first_leg { 1 } else { 2 }
            );
            assert_eq!(asked, ["The {0} uses 25 MB", SOURCE]);
        }

        let mut calls = 0;
        let failed = translate_selection(SOURCE, Some(&mask), |_| {
            calls += 1;
            Err(rust_translation_engine::TranslationCancelled.into())
        });
        assert!(failed.is_err());
        assert_eq!(calls, 1, "other failures are not repeated");
    }

    #[test]
    fn a_provider_translation_that_lost_the_mark_is_repeated_once_without_it() {
        let mask = mask();
        for local_next in [false, true] {
            let mut asked = Vec::new();
            let (routed, discarded) = route_selection(SOURCE, Some(&mask), |input| {
                asked.push(input.to_owned());
                if asked.len() == 2 && local_next {
                    return Routed::UseLocalEngine {
                        attempts: vec![attempt("second")],
                    };
                }
                Routed::Translated {
                    provider: "deepl".into(),
                    text: PLAIN.into(),
                    attempts: vec![attempt(if asked.len() == 1 { "first" } else { "second" })],
                }
            });
            let attempts = match routed {
                Routed::Translated { text, attempts, .. } if !local_next => {
                    assert_eq!(text, PLAIN);
                    attempts
                }
                Routed::UseLocalEngine { attempts } if local_next => attempts,
                _ => panic!("unexpected route"),
            };
            assert_eq!(attempts, [attempt("first"), attempt("second")]);
            assert_eq!(discarded, 1);
            assert_eq!(asked, ["The {0} uses 25 MB", SOURCE]);
        }
    }
}

#[cfg(test)]
mod direction_tests {
    use rust_protocol::{
        TranslationFailureKind, TranslationLanguage, TranslationLanguagePolicy, TranslationTier,
    };
    use rust_translation_engine::TranslationCatalog;

    use super::{
        LocalPackSelectionError, TranslationRequestFailure, local_direction_fallback,
        local_engine_failure, resolve_direction, select_local_catalog_id,
    };

    #[test]
    fn a_request_that_names_nothing_is_read_from_the_text() {
        // The failure this replaces: the desktop names neither language for
        // every selection the user translates, and a service was therefore
        // told to translate English into English.
        assert_eq!(
            resolve_direction(
                "The quick brown fox",
                None,
                None,
                TranslationLanguagePolicy::default(),
            )
            .unwrap(),
            (TranslationLanguage::English, TranslationLanguage::Russian)
        );
        assert_eq!(
            resolve_direction(
                "Проверка связи",
                None,
                None,
                TranslationLanguagePolicy::default(),
            )
            .unwrap(),
            (TranslationLanguage::Russian, TranslationLanguage::English)
        );
    }

    #[test]
    fn a_named_source_uses_the_language_policy() {
        assert_eq!(
            resolve_direction(
                "anything",
                Some(TranslationLanguage::Russian),
                None,
                TranslationLanguagePolicy::default(),
            )
            .unwrap(),
            (TranslationLanguage::Russian, TranslationLanguage::English)
        );
    }

    #[test]
    fn ukrainian_is_in_the_current_policy_not_a_future_fallback() {
        assert_eq!(
            resolve_direction(
                "Українська мова має власну історію",
                None,
                None,
                TranslationLanguagePolicy::default(),
            )
            .unwrap(),
            (TranslationLanguage::Ukrainian, TranslationLanguage::English)
        );
    }

    #[test]
    fn short_russian_and_ukrainian_sentences_keep_their_source_language() {
        use TranslationLanguage::{English, Russian, Ukrainian};

        for (text, expected) in [
            ("Синяя кнопка запускает таймер.", Russian),
            ("Красная кнопка выключает экран.", Russian),
            ("Синя кнопка запускає таймер.", Ukrainian),
            ("Червона кнопка вимикає екран.", Ukrainian),
            ("Команда завершила роботу.", Ukrainian),
        ] {
            assert_eq!(
                resolve_direction(
                    text,
                    None,
                    Some(English),
                    TranslationLanguagePolicy::default(),
                )
                .unwrap(),
                (expected, English),
                "{text}"
            );
        }
    }

    #[test]
    fn the_request_that_would_leave_the_machine_carries_the_right_direction() {
        // Not a unit test of the arithmetic: this builds the request a service
        // would actually receive, from exactly what the desktop sends for every
        // selection — neither language named. It used to arrive asking for
        // English into English.
        use rust_cloud_translation::{ProviderEntry, ProviderId, plan_request};

        let deepl = ProviderEntry::new(ProviderId::new(ProviderId::DEEPL));
        // DeepL's own names: a plain language to read, a regional variant to
        // write into.
        for (text, source, target) in [
            ("The quick brown fox", "EN", "RU"),
            ("Проверка связи, это тестовая диктовка", "RU", "EN-GB"),
            ("Синяя кнопка запускает таймер.", "RU", "EN-GB"),
            ("Синя кнопка запускає таймер.", "UK", "EN-GB"),
        ] {
            let (from, to) =
                resolve_direction(text, None, None, TranslationLanguagePolicy::default()).unwrap();
            let plan = plan_request(&deepl, "key", text, Some(from.code()), to.code())
                .expect("the plan is buildable");

            assert!(
                plan.body.contains(&format!("\"target_lang\":\"{target}\"")),
                "asked {text:?} to become {target}: {}",
                plan.body
            );
            assert!(
                plan.body.contains(&format!("\"source_lang\":\"{source}\"")),
                "told the service the text is {source}: {}",
                plan.body
            );
        }
    }

    #[test]
    fn nothing_named_reaches_the_service_as_the_right_direction() {
        // The whole path the defect lived on, in one test: the desktop names
        // neither language, the worker resolves the pair, the router walks the
        // list, and this is the body the service receives. The two halves were
        // covered separately and the join between them was not.
        use rust_cloud_translation::{
            Chain, ProviderEntry, ProviderFailure, ProviderId, RequestExecutor, RequestPlan,
            RouteOutcome, Router, Translation,
        };
        use std::cell::RefCell;

        struct Capture(RefCell<Vec<String>>);
        impl RequestExecutor for Capture {
            fn execute(
                &self,
                plan: &RequestPlan,
                _budget: std::time::Duration,
            ) -> Result<String, ProviderFailure> {
                self.0.borrow_mut().push(plan.body.clone());
                Ok("answered".to_owned())
            }
        }

        for (text, expect_source, expect_target) in [
            (
                "The quick brown fox",
                "\"source_lang\":\"EN\"",
                "\"target_lang\":\"RU\"",
            ),
            (
                "Проверка связи",
                "\"source_lang\":\"RU\"",
                "\"target_lang\":\"EN-GB\"",
            ),
        ] {
            // Exactly what `TranslationWorkerCommand::Translate` carries for a
            // selection: no languages at all.
            let (source, target) =
                resolve_direction(text, None, None, TranslationLanguagePolicy::default()).unwrap();

            let mut router = Router::new(Chain::new(vec![
                ProviderEntry::new(ProviderId::new(ProviderId::DEEPL)),
                ProviderEntry::new(ProviderId::local()),
            ]));
            router
                .chain_mut()
                .set_enabled(&ProviderId::new(ProviderId::DEEPL), true);
            let executor = Capture(RefCell::new(Vec::new()));

            let outcome = router.translate(
                Translation {
                    text,
                    source: Some(source.code()),
                    target: target.code(),
                },
                std::time::Instant::now(),
                &|_: &ProviderId| Some("key".to_owned()),
                &executor,
                &|| false,
            );

            assert!(
                matches!(outcome, RouteOutcome::Translated { .. }),
                "{text}: {outcome:?}"
            );
            let bodies = executor.0.borrow();
            let body = bodies.first().expect("one request went out");
            assert!(body.contains(expect_source), "{text}: {body}");
            assert!(body.contains(expect_target), "{text}: {body}");
        }
    }

    #[test]
    fn a_direction_that_goes_nowhere_is_refused_rather_than_sent() {
        assert!(
            resolve_direction(
                "anything",
                Some(TranslationLanguage::English),
                Some(TranslationLanguage::English),
                TranslationLanguagePolicy::default(),
            )
            .is_err(),
            "translating a language into itself spends an allowance for nothing"
        );
    }

    #[test]
    fn english_specification_table_routes_to_installed_compact_without_french_pivot() {
        use TranslationLanguage::{English, French, Russian, Spanish};

        let text = "Interface: Type-C\nApplication: Desktop, laptop\nWire length: 1 meter\nDimensions: 148*117*72*35mm\nColor: white";
        let french = "Interface : Type-C\nApplication : ordinateur de bureau, portable\nLongueur du câble : 1 mètre\nDimensions : 148*117*72*35mm\nCouleur : blanc";
        let policy = TranslationLanguagePolicy {
            primary: Russian,
            secondary: English,
        };
        let catalog = TranslationCatalog::load().unwrap();
        let installed = |id: &str| id == "firefox-ru-en-v3.1";
        let tier = Some(TranslationTier::Compact);
        let selected = Some("firefox-ru-en-v3.1");
        let direction = |text| {
            let detected = resolve_direction(text, None, None, policy).unwrap();
            local_direction_fallback(&catalog, tier, selected, detected, None, policy, installed)
        };
        let (source, target) = direction(text);
        assert_eq!((source, target), (English, Russian));
        assert_eq!(
            select_local_catalog_id(&catalog, tier, selected, source, target, installed).unwrap(),
            "firefox-ru-en-v3.1",
        );
        assert_eq!(direction(french), (French, Russian));
        assert_eq!(
            direction(
                "Para configurar el teclado hay que asignar tecla por tecla y guardar el perfil."
            ),
            (Spanish, Russian),
        );
        assert_eq!(
            resolve_direction(text, Some(French), None, policy).unwrap(),
            (French, Russian),
        );
    }

    #[test]
    fn compact_mode_routes_each_request_to_its_installed_language_package() {
        let catalog = TranslationCatalog::load().unwrap();
        let installed = ["firefox-ru-en-v3.1", "firefox-de-en-v3"];

        assert_eq!(
            select_local_catalog_id(
                &catalog,
                Some(rust_protocol::TranslationTier::Compact),
                Some("firefox-ru-en-v3.1"),
                TranslationLanguage::German,
                TranslationLanguage::English,
                |id| installed.contains(&id),
            )
            .unwrap(),
            "firefox-de-en-v3"
        );
    }

    #[test]
    fn compact_does_not_relabel_a_detected_language_when_a_pivot_leg_is_missing() {
        let catalog = TranslationCatalog::load().unwrap();
        let policy = TranslationLanguagePolicy {
            primary: TranslationLanguage::Russian,
            secondary: TranslationLanguage::English,
        };
        let only_ru_en = |id: &str| id == "firefox-ru-en-v3.1";
        assert_eq!(
            super::local_direction_fallback(
                &catalog,
                Some(rust_protocol::TranslationTier::Compact),
                Some("firefox-ru-en-v3.1"),
                (TranslationLanguage::German, TranslationLanguage::Russian),
                None,
                policy,
                only_ru_en,
            ),
            (TranslationLanguage::German, TranslationLanguage::Russian)
        );
        // An installed German pack still handles a direct German request.
        assert_eq!(
            super::local_direction_fallback(
                &catalog,
                Some(rust_protocol::TranslationTier::Compact),
                Some("firefox-ru-en-v3.1"),
                (TranslationLanguage::German, TranslationLanguage::English),
                None,
                policy,
                |id| id == "firefox-ru-en-v3.1" || id == "firefox-de-en-v3",
            ),
            (TranslationLanguage::German, TranslationLanguage::English)
        );
        // An unrelated script also keeps the original pair.
        assert_eq!(
            super::local_direction_fallback(
                &catalog,
                Some(rust_protocol::TranslationTier::Compact),
                Some("firefox-ru-en-v3.1"),
                (TranslationLanguage::Japanese, TranslationLanguage::Russian),
                None,
                policy,
                only_ru_en,
            ),
            (TranslationLanguage::Japanese, TranslationLanguage::Russian)
        );
    }

    #[test]
    fn noisy_english_screen_text_uses_the_installed_english_russian_package() {
        let catalog = TranslationCatalog::load().unwrap();
        for text in [
            "Wrapped up past your usage limit Resets at 5:40 PM Learn more\n2\nGet more usage\nX\nc",
            "Wrapped up past your usage limit  Resets at 5:40 PM О Learn more\nGet more usage\nХ\nо,",
            "Wrappedup past your usage limit  Resets at 5:40 PM Learn more\nGet more usage\nХ",
            "Wrappedup past your usage limit\nResets at 5:40 PM\nLearn more\nGet more usage\nХ",
        ] {
            let (source, target) =
                resolve_direction(text, None, None, TranslationLanguagePolicy::default()).unwrap();
            assert_eq!(
                (source, target),
                (TranslationLanguage::English, TranslationLanguage::Russian),
                "{text}",
            );
            assert_eq!(
                select_local_catalog_id(
                    &catalog,
                    Some(rust_protocol::TranslationTier::Compact),
                    Some("firefox-ru-en-v3.1"),
                    source,
                    target,
                    |id| id == "firefox-ru-en-v3.1",
                )
                .unwrap(),
                "firefox-ru-en-v3.1",
            );
        }
    }

    #[test]
    fn an_ambiguous_word_uses_the_configured_pair_instead_of_an_unrelated_language() {
        assert_eq!(
            resolve_direction(
                "hello",
                None,
                None,
                TranslationLanguagePolicy {
                    primary: TranslationLanguage::German,
                    secondary: TranslationLanguage::French,
                },
            )
            .unwrap(),
            (TranslationLanguage::German, TranslationLanguage::French),
        );
    }

    #[test]
    fn explicit_languages_override_screen_detection_and_the_configured_pair() {
        assert_eq!(
            resolve_direction(
                "Wrapped up past your usage limit Resets at 5:40 PM Learn more",
                Some(TranslationLanguage::French),
                Some(TranslationLanguage::German),
                TranslationLanguagePolicy::default(),
            )
            .unwrap(),
            (TranslationLanguage::French, TranslationLanguage::German),
        );
    }

    #[test]
    fn a_fixed_russian_target_never_relabels_spanish_to_fit_an_installed_pack() {
        let catalog = TranslationCatalog::load().unwrap();
        let russian = TranslationLanguage::Russian;
        let policy = TranslationLanguagePolicy::default();
        let direction = resolve_direction(
            "Recomiendo este teclado porque funciona bien y se puede configurar.",
            None,
            Some(russian),
            policy,
        )
        .unwrap();
        assert_eq!(direction, (TranslationLanguage::Spanish, russian));
        let installed = |id: &str| id == "firefox-ru-en-v3.1";
        assert_eq!(
            local_direction_fallback(
                &catalog,
                Some(TranslationTier::Compact),
                Some("firefox-ru-en-v3.1"),
                direction,
                Some(russian),
                policy,
                installed,
            ),
            direction
        );
        let legs = super::compact_pivot_packs(&catalog, direction.0, direction.1).unwrap();
        let missing_direction = super::require_installed_pivot(legs, installed).unwrap_err();
        let failure = local_engine_failure(
            missing_direction.into(),
            TranslationFailureKind::Internal,
            Vec::new(),
        );
        let failure = failure.downcast_ref::<TranslationRequestFailure>().unwrap();
        assert_eq!(failure.0.kind, TranslationFailureKind::LocalModelMissing);
        assert_eq!(
            failure.0.required_catalog_id.as_deref(),
            Some("firefox-es-en-v3")
        );
    }

    #[test]
    fn compact_pivot_prefers_direct_and_preflights_both_named_packs_before_inference() {
        use TranslationLanguage::{English, French, Russian, Spanish};
        let catalog = TranslationCatalog::load().unwrap();
        for (source, target) in [(English, Russian), (Spanish, English), (Spanish, Spanish)] {
            assert!(super::compact_pivot_packs(&catalog, source, target).is_none());
        }
        for (source, target, first, second) in [
            (Spanish, Russian, "firefox-es-en-v3", "firefox-ru-en-v3.1"),
            (Russian, Spanish, "firefox-ru-en-v3.1", "firefox-es-en-v3"),
            (French, Russian, "firefox-fr-en-v3", "firefox-ru-en-v3.1"),
        ] {
            let legs = super::compact_pivot_packs(&catalog, source, target).unwrap();
            assert_eq!((legs.0.id.as_str(), legs.1.id.as_str()), (first, second));
            for (present, missing) in [(None, first), (Some(first), second), (Some(second), first)]
            {
                assert_eq!(
                    super::require_installed_pivot(legs, |id| Some(id) == present),
                    Err(LocalPackSelectionError::Missing {
                        catalog_id: missing.to_owned()
                    })
                );
            }
            let mut checked = Vec::new();
            super::require_installed_pivot(legs, |id| {
                checked.push(id.to_owned());
                true
            })
            .unwrap();
            assert_eq!(checked, [first, second]);
        }
    }

    #[test]
    fn real_languages_outside_the_configured_pair_keep_their_direction() {
        for (text, expected) in [
            ("Bonjour tout le monde", TranslationLanguage::French),
            ("En savoir plus", TranslationLanguage::French),
            ("Guten Morgen", TranslationLanguage::German),
            ("Mehr erfahren", TranslationLanguage::German),
            ("Hola mundo", TranslationLanguage::Spanish),
            (
                "Це повне українське речення.",
                TranslationLanguage::Ukrainian,
            ),
        ] {
            assert_eq!(
                resolve_direction(text, None, None, TranslationLanguagePolicy::default()).unwrap(),
                (expected, TranslationLanguage::English),
                "{text}",
            );
        }
    }

    #[test]
    fn compact_mode_names_the_exact_package_that_is_missing() {
        let catalog = TranslationCatalog::load().unwrap();

        assert_eq!(
            select_local_catalog_id(
                &catalog,
                Some(rust_protocol::TranslationTier::Compact),
                Some("firefox-ru-en-v3.1"),
                TranslationLanguage::German,
                TranslationLanguage::English,
                |id| id == "firefox-ru-en-v3.1",
            )
            .unwrap_err(),
            LocalPackSelectionError::Missing {
                catalog_id: "firefox-de-en-v3".to_owned()
            }
        );
    }
}

#[cfg(test)]
mod local_model_policy_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use rust_model_manager::CancelToken;
    use rust_protocol::{TranslationProviderEntry, TranslationTier};

    use super::{
        InstallCommand, QueuedInstallCommand, command_after_queued_cancellation,
        install_failure_code, local_translation_enabled, release_resident_resource,
        replace_resident_resource,
    };

    fn entry(id: &str, enabled: bool) -> TranslationProviderEntry {
        TranslationProviderEntry {
            id: id.to_owned(),
            enabled,
            region: None,
        }
    }

    #[test]
    fn cloud_only_does_not_prepare_the_local_translation_model() {
        assert!(
            local_translation_enabled(&[]),
            "an old empty setting is the local default"
        );
        assert!(local_translation_enabled(&[
            entry("deepl", true),
            entry("local", true),
        ]));
        assert!(!local_translation_enabled(&[
            entry("deepl", true),
            entry("local", false),
        ]));
    }

    #[test]
    fn a_remove_failure_can_release_the_desktop_removing_state() {
        assert_eq!(
            install_failure_code(&InstallCommand::RemoveModel {
                catalog_id: "firefox-de-en-v3".to_owned(),
            }),
            "model_remove"
        );
        assert_eq!(
            install_failure_code(&InstallCommand::EnsureModel {
                catalog_id: "firefox-ru-en-v3.1".to_owned(),
            }),
            "translation_worker"
        );
    }

    #[test]
    fn cancellation_after_bundle_preparation_prevents_the_selection_commit() {
        let cancellation = CancelToken::default();
        let mut selected = false;

        // A final download and verification can succeed after cancellation.
        cancellation.cancel();
        let result = super::commit_installed_model(&cancellation, || {
            selected = true;
            Ok(())
        });
        assert!(matches!(
            result
                .unwrap_err()
                .downcast_ref::<rust_model_manager::ModelInstallError>(),
            Some(rust_model_manager::ModelInstallError::Cancelled)
        ));
        assert!(!selected);

        cancellation.reset();
        super::commit_installed_model(&cancellation, || {
            // Cancellation after the decision does not interrupt publication.
            cancellation.cancel();
            selected = true;
            Ok(())
        })
        .unwrap();
        assert!(selected);
    }

    #[test]
    fn cancellation_after_sampling_install_generation_remains_latched() {
        let cancellation = CancelToken::default();
        cancellation.cancel();
        let queued = QueuedInstallCommand {
            command: InstallCommand::EnsureModel {
                catalog_id: "firefox-ru-en-v3.1".to_owned(),
            },
            cancels_at_send: 4,
        };
        let command = queued.begin(&cancellation, || {
            assert!(
                !cancellation.is_cancelled(),
                "stale cancellation was cleared"
            );
            let sampled_generation = 4;
            cancellation.cancel();
            sampled_generation
        });
        assert!(matches!(command, Some(InstallCommand::EnsureModel { .. })));
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn shutdown_preserves_the_pending_install_cancellation() {
        let cancellation = CancelToken::default();
        cancellation.cancel();
        let queued = QueuedInstallCommand {
            command: InstallCommand::Shutdown,
            cancels_at_send: 4,
        };
        let command = queued.begin(&cancellation, || panic!("shutdown has no generation gate"));
        assert!(matches!(command, Some(InstallCommand::Shutdown)));
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn a_failed_preparation_still_emits_its_terminal_marker() {
        use super::{EventWriter, ModelPreparation};
        use rust_protocol::TranslationWorkerEvent;

        let (events, received) = std::sync::mpsc::channel();
        let writer = EventWriter { events };
        let result = (|| -> anyhow::Result<()> {
            let _preparation = ModelPreparation::begin(&writer);
            anyhow::bail!("native load failed");
        })();
        assert!(result.is_err());
        let TranslationWorkerEvent::ModelPreparationStarted { operation_id } =
            received.try_recv().unwrap()
        else {
            panic!("expected model preparation start");
        };
        assert_eq!(
            received.try_recv().unwrap(),
            TranslationWorkerEvent::ModelPreparationFinished { operation_id }
        );
    }

    #[test]
    fn a_cancel_supersedes_expensive_work_that_was_still_queued() {
        for command in [
            InstallCommand::EnsureModel {
                catalog_id: "firefox-ru-en-v3.1".to_owned(),
            },
            InstallCommand::SelectModel {
                catalog_id: "qwen35-9b-q4".to_owned(),
                keep_warm: true,
            },
            InstallCommand::SetLocalEnabled { enabled: true },
        ] {
            assert!(
                command_after_queued_cancellation(command, 4, 5).is_none(),
                "stale work must not download or reload a model after cloud-only was requested"
            );
        }
    }

    #[test]
    fn a_cancelled_initialization_still_becomes_ready_without_loading_local() {
        let command = command_after_queued_cancellation(
            InstallCommand::Initialize {
                selected_catalog_id: Some("qwen35-9b-q4".to_owned()),
                selected_tier: Some(TranslationTier::Teacher),
                keep_warm: true,
                prepare_local_model: true,
                skip_local_prepare: false,
            },
            9,
            10,
        )
        .expect("initialization still owns the Ready handshake");

        assert!(matches!(
            command,
            InstallCommand::Initialize {
                prepare_local_model: true,
                skip_local_prepare: true,
                ..
            }
        ));
    }

    #[test]
    fn a_start_deletes_the_partial_download_of_a_model_that_is_no_longer_offered() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut state = super::WorkerState::new(history.clone()).unwrap();
        let models = root.path().join("models");
        state.installer = rust_model_manager::BundleInstaller::new(models.clone());
        let offered = models.join(format!(".{}.download", state.catalog.packs[0].id));
        let retired = models.join(".retired-model.download");
        for partial in [&offered, &retired] {
            std::fs::create_dir_all(partial).unwrap();
        }
        let (events, _received) = std::sync::mpsc::channel();

        super::run_install(
            InstallCommand::Initialize {
                selected_catalog_id: None,
                selected_tier: None,
                keep_warm: false,
                prepare_local_model: false,
                skip_local_prepare: true,
            },
            &mut state,
            &super::EventWriter { events },
            0,
        )
        .unwrap();

        assert!(offered.exists());
        assert!(!retired.exists());
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn cancellation_never_erases_disable_or_confirmed_removal() {
        assert!(matches!(
            command_after_queued_cancellation(
                InstallCommand::SetLocalEnabled { enabled: false },
                1,
                2,
            ),
            Some(InstallCommand::SetLocalEnabled { enabled: false })
        ));
        assert!(matches!(
            command_after_queued_cancellation(
                InstallCommand::RemoveModel {
                    catalog_id: "firefox-de-en-v3".to_owned(),
                },
                1,
                2,
            ),
            Some(InstallCommand::RemoveModel {
                catalog_id,
            })
            if catalog_id == "firefox-de-en-v3"
        ));
    }

    #[test]
    fn model_replacement_drops_the_old_resident_before_loading_the_new_one() {
        struct Resident(Arc<AtomicUsize>);
        impl Drop for Resident {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let resident_count = Arc::new(AtomicUsize::new(1));
        let mut slot = Some(Resident(Arc::clone(&resident_count)));
        let release_announced = Arc::new(AtomicUsize::new(0));
        replace_resident_resource(
            &mut slot,
            || {
                assert_eq!(resident_count.load(Ordering::SeqCst), 0);
                release_announced.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(())
            },
            || {
                assert_eq!(release_announced.load(Ordering::SeqCst), 1);
                resident_count.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ()>(Resident(Arc::clone(&resident_count)))
            },
        )
        .unwrap();

        assert_eq!(resident_count.load(Ordering::SeqCst), 1);
        assert_eq!(release_announced.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_model_replacement_still_announces_that_the_old_model_was_released() {
        let mut slot = Some("old");
        let release_announced = AtomicUsize::new(0);

        let result = replace_resident_resource(
            &mut slot,
            || {
                release_announced.fetch_add(1, Ordering::SeqCst);
                Ok::<_, &'static str>(())
            },
            || Err("new model failed"),
        );

        assert_eq!(result, Err("new model failed"));
        assert!(slot.is_none());
        assert_eq!(release_announced.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn manual_memory_release_drops_only_the_resident_engine_slot() {
        let mut slot = Some(String::from("resident"));

        assert_eq!(
            release_resident_resource(&mut slot),
            Some(String::from("resident"))
        );
        assert!(slot.is_none());
        assert_eq!(release_resident_resource(&mut slot), None);
    }
}

#[cfg(test)]
mod keep_warm_release_tests {
    use std::{sync::mpsc, time::Duration};

    use rust_protocol::{TranslationLanguage, TranslationWorkerEvent};
    use rust_translation_engine::{TranslationCatalog, TranslationEngine};

    use super::{EventWriter, release_engine_unless_warm};

    fn engine() -> TranslationEngine {
        let catalog = TranslationCatalog::load().unwrap();
        let pack = catalog.packs.first().unwrap().clone();
        let root = tempfile::tempdir().unwrap();
        TranslationEngine::new(
            pack,
            root.path().join("models"),
            root.path().join("runtimes"),
        )
    }

    fn engine_for(requires_llama: bool) -> TranslationEngine {
        let catalog = TranslationCatalog::load().unwrap();
        let pack = catalog
            .packs
            .iter()
            .find(|pack| pack.backend.requires_llama_runtime() == requires_llama)
            .unwrap()
            .clone();
        let root = tempfile::tempdir().unwrap();
        TranslationEngine::new(
            pack,
            root.path().join("models"),
            root.path().join("runtimes"),
        )
    }

    #[test]
    fn only_an_idle_contextual_model_is_released_while_warm() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut state = super::WorkerState::new(history.clone()).unwrap();
        state.keep_warm = true;
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        // Forward, not back: an Instant ten minutes before now does not exist
        // on a machine that started less than ten minutes ago (a CI runner).
        let long_ago = std::time::Instant::now();
        let now = long_ago + super::CONTEXTUAL_MODEL_IDLE_RELEASE;

        state.engine = Some(engine_for(false));
        state.engine_last_used = Some(long_ago);
        state.release_idle_contextual_engine(&writer, now).unwrap();
        assert!(state.engine.is_some(), "the compact model stays warm");

        state.engine = Some(engine_for(true));
        state.engine_last_used = Some(now);
        state.release_idle_contextual_engine(&writer, now).unwrap();
        assert!(state.engine.is_some(), "a recently used model stays");

        state.engine_last_used = Some(long_ago);
        state.release_idle_contextual_engine(&writer, now).unwrap();
        assert!(
            state.engine.is_none(),
            "an idle contextual model is released"
        );
        assert!(received.try_iter().any(|event| matches!(
            event,
            TranslationWorkerEvent::LocalModelState {
                loaded: false,
                idle_release: true,
                ..
            }
        )));
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn requests_without_runtime_work_do_not_keep_a_contextual_model_warm() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut state = super::WorkerState::new(history.clone()).unwrap();
        let loaded_at = std::time::Instant::now();
        state.engine = Some(engine_for(true));
        state.engine_last_used = Some(loaded_at);
        let state = super::Mutex::new(state);
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };

        super::with_request_engine(&state, &writer, |_| Ok(())).unwrap();
        assert_eq!(state.lock().unwrap().engine_last_used, Some(loaded_at));
        let translate = |text| {
            super::with_request_engine(&state, &writer, |state| {
                state.engine.as_mut().unwrap().translate_streaming_until(
                    text,
                    Some(TranslationLanguage::English),
                    Some(TranslationLanguage::Russian),
                    loaded_at + super::CONTEXTUAL_MODEL_IDLE_RELEASE,
                    || true,
                    |_, _| true,
                )
            })
        };
        assert!(translate("").is_err());
        let passthrough = translate("CPU").unwrap();
        assert_eq!(passthrough.text, "CPU");
        assert_eq!(passthrough.backend_request_count, 0);
        assert_eq!(state.lock().unwrap().engine_last_used, Some(loaded_at));

        let release_at = loaded_at + super::CONTEXTUAL_MODEL_IDLE_RELEASE;
        assert!(super::poll_idle_release(&state, &writer, release_at));
        assert!(state.lock().unwrap().engine.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(TranslationWorkerEvent::LocalModelState {
                loaded: false,
                idle_release: true,
                ..
            })
        ));
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn idle_release_does_not_wait_for_busy_worker_state() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let state = super::Mutex::new(super::WorkerState::new(history.clone()).unwrap());
        let (events, _received) = mpsc::channel();
        let writer = EventWriter { events };
        let completed = std::thread::scope(|scope| {
            let held = state.lock().unwrap();
            let state = &state;
            let (done, completion) = mpsc::channel();
            scope.spawn(move || {
                let keep_ticking =
                    super::poll_idle_release(state, &writer, std::time::Instant::now());
                let _ = done.send(keep_ticking);
            });
            let result = completion.recv_timeout(Duration::from_secs(5));
            drop(held);
            result
        });
        history.shutdown();
        history_thread.join().unwrap();
        assert_eq!(completed, Ok(true));
    }

    #[test]
    fn the_idle_release_thread_lets_go_of_its_writer_when_stopped() {
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let ticking = writer.clone();
        let periodic =
            super::Periodic::start("test-periodic", Duration::from_secs(3600), move || {
                let _ = &ticking;
                true
            })
            .unwrap();
        drop(writer);

        let started = std::time::Instant::now();
        periodic.stop();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stopping waits for no period"
        );
        // Every writer is gone, so the output side sees the end, as the
        // worker's output thread must at shutdown.
        assert!(matches!(
            received.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn the_idle_release_thread_ends_when_its_check_fails() {
        let (done, finished) = mpsc::channel();
        let periodic =
            super::Periodic::start("test-periodic", Duration::from_millis(5), move || {
                let _ = done.send(());
                false
            })
            .unwrap();
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
        periodic.thread.join().unwrap();
    }

    #[test]
    fn a_cold_engine_is_released_after_the_request_and_the_desktop_is_told() {
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut slot = Some(engine());
        let catalog_id = slot.as_ref().unwrap().catalog_id().to_owned();

        release_engine_unless_warm(false, &mut slot, &writer).unwrap();

        assert!(slot.is_none());
        match received.try_recv().unwrap() {
            TranslationWorkerEvent::LocalModelState {
                catalog_id: released,
                loaded,
                idle_release,
                ..
            } => {
                assert_eq!(released.as_deref(), Some(catalog_id.as_str()));
                assert!(!loaded);
                assert!(!idle_release);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn a_warm_engine_stays_and_nothing_is_announced() {
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let mut slot = Some(engine());

        release_engine_unless_warm(true, &mut slot, &writer).unwrap();

        assert!(slot.is_some());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn local_request_failure_releases_its_engine_without_masking_the_failure() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut state = super::WorkerState::new(history.clone()).unwrap();
        state.keep_warm = false;
        state.engine = Some(engine());
        state.selected_tier = None;
        let state = std::sync::Arc::new(std::sync::Mutex::new(state));
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let result = super::translate_request(
            &state,
            None,
            &writer,
            super::Asked::Text {
                request_id: rust_protocol::RequestId::new(),
                text: "Hello".into(),
                source_language: Some(rust_protocol::TranslationLanguage::English),
                target_language: Some(rust_protocol::TranslationLanguage::Russian),
                language_policy: rust_protocol::TranslationLanguagePolicy::default(),
                glossary: None,
                history: history.clone(),
            },
            || true,
        );
        history.shutdown();
        history_thread.join().unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("no translation model")
        );
        assert!(super::recover_lock(&state).engine.is_none());
        assert!(received.try_iter().any(|event| matches!(
            event,
            TranslationWorkerEvent::LocalModelState { loaded: false, .. }
        )));
    }

    #[test]
    fn request_cleanup_covers_success_failure_and_cancel_while_holding_the_owner_lock() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        for warm in [false, true] {
            for outcome in ["success", "failure", "cancelled"] {
                let mut state = super::WorkerState::new(history.clone()).unwrap();
                state.keep_warm = warm;
                state.engine = Some(engine());
                let state = std::sync::Mutex::new(state);
                let (events, received) = mpsc::channel();
                let result = super::with_request_engine(&state, &EventWriter { events }, |_| {
                    assert!(
                        state.try_lock().is_err(),
                        "the request must retain exclusive ownership"
                    );
                    match outcome {
                        "success" => Ok(()),
                        "failure" => Err(anyhow::anyhow!("fixture failure")),
                        _ => Err(rust_translation_engine::TranslationCancelled.into()),
                    }
                });
                assert_eq!(result.is_ok(), outcome == "success");
                if outcome == "cancelled" {
                    assert!(
                        result
                            .unwrap_err()
                            .downcast_ref::<rust_translation_engine::TranslationCancelled>()
                            .is_some()
                    );
                }
                assert_eq!(
                    super::recover_lock(&state).engine.is_some(),
                    warm,
                    "{outcome}, warm={warm}"
                );
                assert_eq!(received.try_iter().count(), usize::from(!warm));
            }
        }
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn a_request_panic_drops_every_engine_before_unwinding() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut state = super::WorkerState::new(history.clone()).unwrap();
        state.engine = Some(engine());
        let state = std::sync::Mutex::new(state);
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            super::with_request_engine::<()>(&state, &writer, |state| {
                state.compact_pivot = Some(super::compact_pivot::CompactPivot::new(
                    engine_for(false),
                    engine_for(false),
                    rust_protocol::TranslationLanguage::Spanish,
                    rust_protocol::TranslationLanguage::Russian,
                ));
                panic!("fixture request panic");
            })
        }));
        assert_eq!(
            panic.unwrap_err().downcast_ref::<&str>(),
            Some(&"fixture request panic")
        );
        {
            let state = super::recover_lock(&state);
            assert!(state.compact_pivot.is_none());
            assert!(state.engine.is_none());
        }
        assert!(matches!(
            received.try_recv(),
            Ok(TranslationWorkerEvent::LocalModelState { loaded: false, .. })
        ));
        assert!(received.try_recv().is_err());
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn expired_or_cancelled_worker_request_never_initializes_a_model() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut state = super::WorkerState::new(history.clone()).unwrap();
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        for cancelled in [false, true] {
            let error = state
                .ensure_engine(
                    &writer,
                    rust_protocol::TranslationLanguage::English,
                    rust_protocol::TranslationLanguage::Russian,
                    std::time::Instant::now(),
                    &|| !cancelled,
                )
                .unwrap_err();
            if cancelled {
                assert!(
                    error
                        .downcast_ref::<rust_translation_engine::TranslationCancelled>()
                        .is_some(),
                    "{error:#}"
                );
            } else {
                assert!(error.to_string().contains("deadline"), "{error:#}");
            }
            assert!(state.engine.is_none());
            assert!(received.try_recv().is_err());
        }
        history.shutdown();
        history_thread.join().unwrap();
    }

    #[test]
    fn a_finished_result_does_not_wait_for_a_download_and_a_cancelled_one_is_not_published() {
        use std::cell::Cell;

        let root = tempfile::tempdir().unwrap();
        let glossary_path = root.path().join("glossary.json");
        crate::glossary::GlossaryStore::empty(glossary_path.clone())
            .save(
                rust_protocol::GlossaryEntryDraft {
                    source_phrase: "cooldown".into(),
                    approved_translation: "время перезарядки".into(),
                    source_language: TranslationLanguage::English,
                    target_language: TranslationLanguage::Russian,
                    example: "Reduces the cooldown".into(),
                    context: rust_protocol::SourceContext::default(),
                    origin: rust_protocol::GlossaryOrigin::Confirmed,
                },
                1,
            )
            .unwrap();
        let (glossary, glossary_thread) = super::GlossaryActor::start(glossary_path).unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let state = super::Arc::new(super::Mutex::new(
            super::WorkerState::new(history.clone()).unwrap(),
        ));
        let (events, received) = mpsc::channel();
        let writer = EventWriter { events };
        let translate = |is_current: &dyn Fn() -> bool| {
            super::translate_text_request(
                &state,
                None,
                &writer,
                rust_protocol::RequestId::new(),
                "cooldown".into(),
                Some(TranslationLanguage::English),
                Some(TranslationLanguage::Russian),
                rust_protocol::TranslationLanguagePolicy::default(),
                Some(&glossary),
                &history,
                is_current,
            )
        };
        // A model installation holds this for as long as its download takes.
        // Waiting for it here would never end.
        let held = state.lock().unwrap();

        let checks = Cell::new(0);
        let cancelled = translate(&|| {
            checks.set(checks.get() + 1);
            checks.get() <= 2
        });
        assert!(cancelled.unwrap_err().is::<super::TranslationCancelled>());
        assert_eq!(checks.get(), 3, "cancelled only when it was complete");
        history.recent(1, writer.clone());
        assert!(matches!(
            received.recv_timeout(Duration::from_secs(5)),
            Ok(TranslationWorkerEvent::History { entries }) if entries.is_empty()
        ));

        translate(&|| true).unwrap();
        assert!(matches!(
            received.recv_timeout(Duration::from_secs(5)),
            Ok(TranslationWorkerEvent::Completed { result, .. })
                if result.translated_text == "время перезарядки"
        ));
        history.recent(1, writer.clone());
        assert!(matches!(
            received.recv_timeout(Duration::from_secs(5)),
            Ok(TranslationWorkerEvent::History { entries }) if entries.len() == 1
        ));
        drop(held);
        glossary.shutdown();
        history.shutdown();
        glossary_thread.join().unwrap();
        history_thread.join().unwrap();
    }

    #[test]
    fn closed_completion_stream_still_releases_a_cold_engine() {
        let root = tempfile::tempdir().unwrap();
        let (history, history_thread) =
            super::TranslationHistoryActor::start(root.path().join("history.json")).unwrap();
        let mut state = super::WorkerState::new(history.clone()).unwrap();
        state.keep_warm = false;
        state.engine = Some(engine());
        let (events, received) = mpsc::channel();
        drop(received);
        let state = super::Mutex::new(state);
        let writer = EventWriter { events };
        let translated = rust_protocol::TranslationResult {
            request_id: rust_protocol::RequestId::new(),
            source_text: "Hello".into(),
            translated_text: "Привет".into(),
            source_language: rust_protocol::TranslationLanguage::English,
            target_language: rust_protocol::TranslationLanguage::Russian,
            tier: None,
            provider: Some("fixture".into()),
            attempts: Vec::new(),
            processing_duration_ms: 1,
            first_token_duration_ms: 0,
            backend_request_count: 1,
            tokenize_duration_ms: 0,
            chunk_count: 1,
            protected_values_changed: false,
        };
        let result = super::with_request_engine(&state, &writer, |state| {
            super::finish(&state.history, &writer, translated, &|| true)
        });
        history.shutdown();
        history_thread.join().unwrap();
        assert!(result.is_err());
        assert!(super::recover_lock(&state).engine.is_none());
    }
}
